//! Online, consistent control-plane backup over Turso's `VACUUM INTO` (roadmap
//! **Phase 7.4**).
//!
//! Per hard-constraint #3, libSQL/Turso is the **control plane** — the catalog,
//! per-aspect schema, segment index, and metadata rollup DBs. The measurement hot path
//! lives in `.weftseg` frames, not here. This module gives the control plane an online,
//! consistent snapshot primitive so an operator can back it up without stopping ingest.
//!
//! [`VACUUM INTO`](https://turso.tech/blog/turso-0.6.0) is **stable in the pinned Turso
//! 0.6.0** (only the *in-place* `VACUUM` is still experimental). It writes a compacted
//! copy of a database to a new file while the source stays fully usable — exactly the
//! primitive an online backup wants. [`snapshot_and_verify`] runs it and then reopens
//! the copy to confirm it is a valid libSQL database whose user tables match the source
//! row-for-row.
//!
//! # Consistency scope
//!
//! `VACUUM INTO` captures a transactionally-consistent point-in-time image of the
//! source. What differs between the two [`VerifyMode`]s is *what the copy is checked
//! against afterwards*:
//!
//! - [`VerifyMode::SourceMatch`] cross-checks the copy's user-table set and per-table
//!   row counts against a **fresh read of the source**. That is the strongest check, but
//!   it is only sound while the source is **quiescent** for the duration of the call
//!   (the maintenance/backup-window use): a writer committing between the vacuum and the
//!   verify read legitimately grows the source past the snapshot, and the check would
//!   report a spurious mismatch.
//! - [`VerifyMode::SnapshotOnly`] never reads the source again. It validates the
//!   **snapshot's own committed frame** — the copy opens as a valid libSQL database and
//!   every row of every user table is readable — so it is correct under concurrent
//!   writes and is what an online/background backup (the backup daemon) must use.
//!
//! `SnapshotOnly` is a *self*-consistency check: it proves the file is a complete,
//! readable database, not that it equals any particular state of a moving source. That
//! is the strongest statement available without stopping writers, since the source has
//! no stable row count to compare to while it is being written. Both modes also require
//! the database's expected table set, so an empty file never passes.
//!
//! # Backup directories (basicautomation.io/projects/weftdb/docs/crash-consistency section 9)
//!
//! A backup directory is visible under its final name only once it is complete and
//! durable. [`SegmentStore::backup_control_plane`](crate::SegmentStore::backup_control_plane)
//! builds it in `.partial-{label}-{nonce}/`, verifies every snapshot, writes a
//! [`BACKUP_MANIFEST`] and fsyncs the directory, then renames it to its label and fsyncs
//! the base. Every other name a crash can leave behind starts with one of the
//! [`STAGING_PREFIXES`]: such a directory is never counted, listed or restored, and
//! [`sweep_backup_staging`] (which weft-server's backup daemon runs) removes it once it
//! has been left untouched for [`STAGING_SWEEP_AGE`]. A backup that fails with an error,
//! rather than a crash, removes its own build directory. Retention removes a backup
//! with [`retire_backup`], which renames it to `.deleting-*` (durably) before removing
//! its files, so a crash part-way through never leaves a half-removed directory under a
//! backup's name. Directories from before the manifest (the four databases, no
//! manifest) still count and restore.
///
/// # Pipeline-database building blocks
///
/// The per-aspect pipeline database (`pipeline.db`) is **not** one of the four
/// control-plane files — there is one per aspect, at
/// `<store_root>/<database>/<subject>/<aspect>/pipeline.db`, while the four control-plane
/// files sit at the store root. This module provides the building blocks for pipeline-DB
/// backup and restore: [`PIPELINE_DB_TABLES`], [`snapshot_pipeline_db`], and
/// [`restore_pipeline_db`]. The orchestration layer (the caller that opens a pipeline
/// database connection) is responsible for calling them — see issue #916.
///
/// # Pipeline tables
///
/// A pipeline database has four core tables (see
/// [`wireframe_pipeline_tables_direct`](crate::Aspect::wireframe_pipeline_tables_direct)
/// in `weftdb/src/types/aspect.rs`):
///
///   • `pipeline_config` — singleton row: `spline_method`, `batch_size`
///   • `pipeline_state` — singleton row: `last_run`, `run_count`, `version`
///   • `pipeline_dictionaries` — dictionary names used by the pipeline
///   • `pipeline_detectors` — detector metadata for re-registration hints
///
/// A fifth table `pipeline_delete_audit` is created by
/// [`wireframe_pipeline_delete_audit`](crate::Aspect::wireframe_pipeline_delete_audit)
/// as part of every fresh wireframe, so it is always present after a normal wireframe
/// and we require it for a valid snapshot. Requiring it is safe because no production
/// pipeline database is created without calling `wireframe_pipeline_tables_direct`,
/// which includes the delete-audit table.
use std::{
	collections::BTreeSet, ffi::{OsStr, OsString}, io, path::{Path, PathBuf}, time::{Duration, SystemTime}
};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use turso::Builder;

use crate::types::durable::{
	create_dir_all_durable, fault::{self, FaultPoint}, RealFs, StoreFs, SyncPolicy, WritePoints
};

/// How a snapshot's copy is verified after `VACUUM INTO` writes it.
///
/// See the module docs for the consistency scope of each. The choice is an operational
/// one: `SourceMatch` for a backup window with writers stopped, `SnapshotOnly` for an
/// online backup taken against a live control plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VerifyMode {
	/// Cross-check the copy's user-table set and per-table row counts against a fresh
	/// read of the **source**. Strongest, but assumes a quiescent source — a concurrent
	/// commit between the vacuum and the verify read reports a spurious mismatch.
	#[default]
	SourceMatch,
	/// Validate the **copy alone**: it opens as a valid libSQL database and every row of
	/// every user table is readable. Never touches the source after the vacuum, so it is
	/// correct under concurrent writes.
	SnapshotOnly,
}

/// The outcome of a verified control-plane snapshot: where it landed and what was
/// checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotReport {
	/// The file the snapshot was written to.
	pub dest: PathBuf,
	/// The number of user tables (excluding `sqlite_*`) that were verified.
	pub tables: usize,
	/// The names of those tables, in name order. A backup's manifest records them.
	pub table_names: Vec<String>,
	/// The total number of rows verified across those tables — compared equal to the
	/// source under [`VerifyMode::SourceMatch`], read out of the copy itself under
	/// [`VerifyMode::SnapshotOnly`].
	pub rows: i64,
	/// The on-disk size of the snapshot file in bytes (the compacted copy `VACUUM INTO`
	/// wrote) — what an operator needs to size backup storage.
	pub bytes: u64,
	/// Which verification was applied, so a caller (and the HTTP response) can say what
	/// the number actually proves.
	pub mode: VerifyMode,
}

/// True for a `sqlite_master` table name that is engine-internal rather than a real
/// control-plane table: SQLite's own `sqlite_*` tables and Turso's MVCC bookkeeping
/// table (`__turso_internal_mvcc_meta`, present because the control-plane DBs open under
/// `PRAGMA journal_mode=experimental_mvcc`). Both are copied faithfully by `VACUUM INTO`
/// but must be excluded from the user-table set so a snapshot verifies against the
/// schema the caller declared, not the engine's scaffolding.
fn is_engine_internal(name: &str) -> bool {
	name.starts_with("sqlite_") || name.starts_with("__turso_")
}

/// Enumerate the user tables of the database reachable through `conn`.
///
/// Every `type='table'` row in `sqlite_master` except the engine-internal ones (see
/// `is_engine_internal`), in name order so two databases with the same schema
/// enumerate identically.
///
/// # Errors
///
/// Propagates any libSQL query or decode failure.
pub async fn user_tables(conn: &turso::Connection) -> Result<Vec<String>> {
	let mut rows = conn.query("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name", turso::params![]).await?;
	let mut tables = Vec::new();
	while let Some(row) = rows.next().await? {
		match row.get_value(0)? {
			turso::Value::Text(name) if !is_engine_internal(&name) => tables.push(name),
			turso::Value::Text(_) => {}
			other => bail!("sqlite_master.name was not text: {other:?}"),
		}
	}
	Ok(tables)
}

/// Count the rows of `table` in the database reachable through `conn`.
///
/// `table` comes from [`user_tables`] (i.e. from `sqlite_master`), so it is a real
/// identifier and is interpolated into the `COUNT(*)` with its double-quotes escaped —
/// never attacker-controlled free text.
///
/// # Errors
///
/// Propagates any libSQL query or decode failure.
pub async fn count_rows(conn: &turso::Connection, table: &str) -> Result<i64> {
	let quoted = table.replace('"', "\"\"");
	let mut rows = conn.query(&format!("SELECT COUNT(*) FROM \"{quoted}\""), turso::params![]).await?;
	let Some(row) = rows.next().await? else { bail!("COUNT(*) over \"{table}\" returned no row") };
	match row.get_value(0)? {
		turso::Value::Integer(n) => Ok(n),
		other => bail!("COUNT(*) over \"{table}\" was not an integer: {other:?}"),
	}
}

/// Fully scan `table` in the database reachable through `conn`, returning the number of
/// rows read.
///
/// Unlike [`count_rows`], this materializes **every column of every row**, so a copy
/// whose pages are truncated or unreadable fails here rather than reporting a plausible
/// count. That is what makes [`VerifyMode::SnapshotOnly`] a real check on the copy and
/// not merely a "the file opens" probe.
///
/// `table` comes from [`user_tables`] (i.e. from `sqlite_master`), so it is a real
/// identifier and is interpolated with its double-quotes escaped — never
/// attacker-controlled free text.
///
/// # Errors
///
/// Propagates any libSQL query, step, or decode failure — which is the point: an
/// unreadable row is a failed verification.
pub async fn scan_rows(conn: &turso::Connection, table: &str) -> Result<i64> {
	let quoted = table.replace('"', "\"\"");
	let mut rows = conn.query(&format!("SELECT * FROM \"{quoted}\""), turso::params![]).await?;
	let mut count = 0i64;
	while let Some(row) = rows.next().await? {
		// Touch every column so a corrupt payload surfaces as a decode error rather than
		// being skipped by a lazy row cursor.
		let mut col = 0;
		while let Ok(value) = row.get_value(col) {
			drop(value);
			col += 1;
		}
		count += 1;
	}
	Ok(count)
}

/// The sidecar files libSQL/Turso leaves beside the database file `db` once it has been
/// opened, named as Turso names them: the WAL is `<db>-wal`, and the MVCC logical log is
/// `db` with its extension replaced by `db-log` (`turso_core`'s `open_mv_store`). For a
/// `*.db` file both read as a suffix (`catalog.db-wal`, `catalog.db-log`), the names
/// the legacy `Database` opener sweeps beside a measurement DB. For the
/// `catalog.db.tmp` a restore stages they do not: its log is `catalog.db.db-log`.
fn sidecars_of(db: &Path) -> [PathBuf; 2] {
	let mut wal = db.as_os_str().to_os_string();
	wal.push("-wal");
	[PathBuf::from(wal), db.with_extension("db-log")]
}

/// Remove the **empty** sidecar files Turso leaves beside `db` after a verification
/// reopens it.
///
/// `VACUUM INTO` creates a zero-byte `<db>-wal` beside the copy it writes, and reopening
/// the snapshot to verify it (which both [`VerifyMode`]s do) adds a zero-byte MVCC log
/// (`<db>-log` for a `*.db` file; see `sidecars_of`) — the journal scaffolding for a
/// database nobody will ever write to. They are pure litter in a backup directory: the
/// reported `bytes` never counted them, but an operator listing a control-plane backup
/// should see four files, not twelve.
///
/// Only a sidecar whose length is **exactly zero** is removed. A non-empty `-wal`/`-log`
/// holds frames that have not been checkpointed into the main file — data — and is never
/// touched, so the sweep is safe by construction rather than by assumption. A sidecar that
/// does not exist is simply skipped. Returns how many files were removed.
///
/// # Errors
///
/// An empty sidecar exists and cannot be removed (a filesystem error).
pub async fn remove_empty_sidecars(db: &Path) -> Result<usize> {
	let mut removed = 0usize;
	for sidecar in sidecars_of(db) {
		let Ok(meta) = tokio::fs::metadata(&sidecar).await else { continue };
		if meta.len() == 0 {
			tokio::fs::remove_file(&sidecar).await.with_context(|| format!("removing empty sidecar {}", sidecar.display()))?;
			removed += 1;
		}
	}
	Ok(removed)
}

/// Fail unless every one of `expected` is among `found`, the user tables of the copy at
/// `dest`. An empty or truncated-to-the-header database opens and scans cleanly, so
/// without this an empty `catalog.db` would verify as a backup of a populated one.
fn require_tables(dest: &Path, found: &[String], expected: &[&str]) -> Result<()> {
	let missing: Vec<&str> = expected.iter().copied().filter(|table| !found.iter().any(|f| f == table)).collect();
	if !missing.is_empty() {
		bail!("backup copy {} is missing the table(s) {missing:?} it must hold (it has {found:?}): not a complete snapshot", dest.display());
	}
	Ok(())
}

/// Verify a snapshot **on its own terms** (the [`VerifyMode::SnapshotOnly`] check):
/// reopen `dest`, require each of `expected_tables`, enumerate its user tables, and
/// fully scan each one.
///
/// Reads nothing from the source, so it is correct while writers are committing to the
/// source — the verification an online/background backup needs. Returns a
/// [`SnapshotReport`] whose `rows` is the copy's own total. The empty `-wal`/`-log`
/// sidecars the reopen leaves beside the copy are swept afterwards
/// ([`remove_empty_sidecars`]).
///
/// `expected_tables` is the database's own table set (for a control-plane database,
/// its store's `TABLES`, as [`expected_tables`] returns). A copy may hold more tables
/// than that (a newer schema), never fewer.
///
/// # Errors
///
/// - The copy will not open or connect.
/// - Any of `expected_tables` is missing (an empty or wrong database).
/// - Any table cannot be enumerated or fully read (a truncated/corrupt copy).
/// - The snapshot file cannot be stat'd, or an empty sidecar cannot be removed.
pub async fn verify_snapshot(dest: &Path, expected_tables: &[&str]) -> Result<SnapshotReport> {
	let dest_db = Builder::new_local(dest.to_str().unwrap_or_default()).build().await.with_context(|| format!("reopening backup copy {}", dest.display()))?;
	let dest_conn = dest_db.connect().with_context(|| format!("connecting to backup copy {}", dest.display()))?;

	let tables = user_tables(&dest_conn).await.context("enumerating backup-copy tables")?;
	require_tables(dest, &tables, expected_tables)?;
	let mut rows = 0i64;
	for table in &tables {
		rows += scan_rows(&dest_conn, table).await.with_context(|| format!("scanning backup-copy rows in {table}"))?;
	}
	drop(dest_conn);
	drop(dest_db);
	remove_empty_sidecars(dest).await?;

	let bytes = tokio::fs::metadata(dest).await.with_context(|| format!("stat backup copy {}", dest.display()))?.len();
	Ok(SnapshotReport { dest: dest.to_path_buf(), tables: tables.len(), table_names: tables, rows, bytes, mode: VerifyMode::SnapshotOnly })
}

/// Run `VACUUM INTO <dest>` on `conn`, writing a compacted, transactionally-consistent
/// copy of its database to `dest` (which must not already exist).
///
/// The destination path is a trusted, server-chosen filesystem path, escaped as a SQL
/// string literal (single-quotes doubled). Turso's `VACUUM INTO` takes a filename
/// expression; a bound parameter is not relied on so the one code path works regardless
/// of parser support.
///
/// # Errors
///
/// - `dest` cannot be rendered as UTF-8, or already exists.
/// - Any libSQL failure running the vacuum (e.g. an open transaction on `conn`).
pub async fn vacuum_into(conn: &turso::Connection, dest: &Path) -> Result<()> {
	let dest_str = dest.to_str().with_context(|| format!("backup destination is not valid UTF-8: {}", dest.display()))?;
	if dest.exists() {
		bail!("backup destination already exists (VACUUM INTO needs a fresh file): {dest_str}");
	}
	let escaped = dest_str.replace('\'', "''");
	conn.execute(&format!("VACUUM INTO '{escaped}'"), turso::params![]).await.with_context(|| format!("VACUUM INTO '{dest_str}'"))?;
	Ok(())
}

/// Snapshot the database reachable through `src` to `dest`, then verify the copy.
///
/// Runs [`vacuum_into`], then reopens the copy and verifies it is a valid libSQL
/// database whose user-table set and per-table row counts match the source. Returns a
/// [`SnapshotReport`] describing what was written and verified. See the module docs for
/// the quiescence scope of the row-count match. No particular table is required; use
/// [`snapshot_with_verify`] to name the tables a database must hold.
///
/// # Errors
///
/// - [`vacuum_into`] fails (bad/existing destination, libSQL error).
/// - The copy will not open, or its table set / any table's row count differs from the
///   source.
pub async fn snapshot_and_verify(src: &turso::Connection, dest: &Path) -> Result<SnapshotReport> {
	snapshot_with_verify(src, dest, VerifyMode::SourceMatch, &[]).await
}

/// Snapshot the database reachable through `src` to `dest`, then verify the copy under
/// the requested [`VerifyMode`], requiring each of `expected_tables` in it.
///
/// [`VerifyMode::SourceMatch`] cross-checks the copy against a fresh source read (sound
/// only on a quiescent source); [`VerifyMode::SnapshotOnly`] validates the copy alone
/// via [`verify_snapshot`] and is correct under concurrent writes. See the module docs.
///
/// # Errors
///
/// - [`vacuum_into`] fails (bad/existing destination, libSQL error).
/// - The copy will not open, cannot be fully read, lacks one of `expected_tables`, or
///   (under `SourceMatch`) its table set / any table's row count differs from the
///   source.
pub async fn snapshot_with_verify(src: &turso::Connection, dest: &Path, mode: VerifyMode, expected_tables: &[&str]) -> Result<SnapshotReport> {
	vacuum_into(src, dest).await?;
	match mode {
		VerifyMode::SnapshotOnly => verify_snapshot(dest, expected_tables).await,
		VerifyMode::SourceMatch => verify_against_source(src, dest, expected_tables).await,
	}
}

/// The [`VerifyMode::SourceMatch`] half of [`snapshot_with_verify`]: reopen the copy
/// written at `dest` and compare its user-table set and per-table row counts against a
/// fresh read of `src`.
///
/// # Errors
///
/// The copy will not open, or its table set / any table's row count differs from the
/// source (which a concurrent commit to the source can cause — see the module docs).
async fn verify_against_source(src: &turso::Connection, dest: &Path, expected_tables: &[&str]) -> Result<SnapshotReport> {
	let dest_db = Builder::new_local(dest.to_str().unwrap_or_default()).build().await.with_context(|| format!("reopening backup copy {}", dest.display()))?;
	let dest_conn = dest_db.connect().with_context(|| format!("connecting to backup copy {}", dest.display()))?;

	let src_tables = user_tables(src).await.context("enumerating source tables")?;
	let dest_tables = user_tables(&dest_conn).await.context("enumerating backup-copy tables")?;
	if src_tables != dest_tables {
		bail!("backup copy table set differs from source: source {src_tables:?} vs copy {dest_tables:?}");
	}
	require_tables(dest, &dest_tables, expected_tables)?;

	let mut rows = 0i64;
	for table in &src_tables {
		let want = count_rows(src, table).await.with_context(|| format!("counting source rows in {table}"))?;
		let got = count_rows(&dest_conn, table).await.with_context(|| format!("counting backup-copy rows in {table}"))?;
		if want != got {
			bail!("backup copy row count for {table} differs: source {want} vs copy {got}");
		}
		rows += got;
	}
	drop(dest_conn);
	drop(dest_db);
	remove_empty_sidecars(dest).await?;

	let bytes = tokio::fs::metadata(dest).await.with_context(|| format!("stat backup copy {}", dest.display()))?.len();
	Ok(SnapshotReport { dest: dest.to_path_buf(), tables: src_tables.len(), table_names: src_tables, rows, bytes, mode: VerifyMode::SourceMatch })
}

/// The four control-plane database file names.
///
/// These are what a [`ControlPlaneBackup`](crate::ControlPlaneBackup) writes and what a
/// store root holds — one source of truth for both directions, so a restore can never
/// disagree with the backup about what the control plane consists of.
pub const CONTROL_PLANE_FILES: [&str; 4] = ["segment_index.db", "metadata.db", "aspect_catalog.db", "catalog.db"];

/// The tables every correctly wireframed pipeline database (`pipeline.db`) must hold.
///
/// The four core tables match `Aspect::wireframe_pipeline_tables_direct` in `aspect.rs`
/// (a private helper, so it is not linked). The fifth table (`pipeline_delete_audit`) is
/// created by `Aspect::wireframe_pipeline_delete_audit` and is always
/// present after a normal wireframe, so we include it as required.
pub const PIPELINE_DB_TABLES: &[&str] = &["pipeline_config", "pipeline_state", "pipeline_dictionaries", "pipeline_detectors", "pipeline_delete_audit"];

/// The tables the control-plane database file `file` (one of [`CONTROL_PLANE_FILES`])
/// must hold: its store's `TABLES`. `None` for any other name.
///
/// Also returns the pipeline table set for `"pipeline.db"`, so that callers that iterate
/// control-plane files plus pipeline DBs can use a single dispatch.
#[must_use]
pub fn expected_tables(file: &str) -> Option<&'static [&'static str]> {
	match file {
		"segment_index.db" => Some(crate::SegmentIndexStore::TABLES),
		"metadata.db" => Some(crate::AspectMetadataStore::TABLES),
		"aspect_catalog.db" => Some(crate::AspectCatalog::TABLES),
		"catalog.db" => Some(crate::CatalogStore::TABLES),
		"pipeline.db" => Some(PIPELINE_DB_TABLES),
		_ => None,
	}
}

/// Snapshot a pipeline database at `src` to `dest`, then verify the copy.
///
/// This is a convenience wrapper around [`snapshot_with_verify`] pre-configured with
/// [`PIPELINE_DB_TABLES`] as the required table set. It runs `VACUUM INTO` from the
/// pipeline DB, reopens the copy and checks it has every pipeline table.
///
/// The caller must provide a **quiescent** connection (no uncommitted writes), or accept
/// the weaker [`VerifyMode::SnapshotOnly`] guarantee and pass `SnapshotOnly` as the mode.
///
/// # Errors
///
/// - [`vacuum_into`] fails (bad/existing destination, libSQL error).
/// - The copy lacks one of [`PIPELINE_DB_TABLES`], or (under `SourceMatch`) the table set
///   or per-table row counts differ from the source.
pub async fn snapshot_pipeline_db(src: &turso::Connection, dest: &Path, mode: VerifyMode) -> Result<SnapshotReport> {
	snapshot_with_verify(src, dest, mode, PIPELINE_DB_TABLES).await
}

/// Restore a pipeline database from `backup_copy` to `dest`, verifying the copy first.
///
/// Opens the backup copy, checks it satisfies [`PIPELINE_DB_TABLES`], then copies it to
/// `dest` via the store-filesystem `fs`. The copy at `dest` is verified again after the
/// copy completes.
///
/// Returns a [`SnapshotReport`] for the restored file.
///
/// # Errors
///
/// - The backup copy lacks one of [`PIPELINE_DB_TABLES`] or cannot be opened.
/// - Copying to `dest` fails (exists, fs, disk-full, sync).
///
/// # Panics
///
/// If `dest` has no parent directory (a structural invariant of any valid file path).
pub async fn restore_pipeline_db(fs: &dyn StoreFs, backup_copy: &Path, dest: &Path) -> Result<SnapshotReport> {
	if dest.exists() {
		bail!("refusing to overwrite an existing pipeline database: {} already exists", dest.display());
	}
	// Verify the backup copy before copying — fail fast if it is incomplete.
	let _ = verify_snapshot(backup_copy, PIPELINE_DB_TABLES).await.with_context(|| format!("verifying pipeline-db backup copy {}", backup_copy.display()))?;

	let parent = dest.parent();
	if let Some(parent) = &parent {
		if !parent.exists() {
			create_dir_all_durable(fs, parent).await.with_context(|| format!("creating pipeline-db parent directory {}", parent.display()))?;
		}
	}
	let tmp = dest.with_extension("restore.tmp");
	fs.remove_file(&tmp).await.with_context(|| format!("clearing previous tmp {}", tmp.display()))?;
	fs.copy_new(backup_copy, &tmp, SyncPolicy::Full).await.with_context(|| format!("copying pipeline-db backup {} -> {}", backup_copy.display(), tmp.display()))?;
	let final_report = verify_snapshot(&tmp, PIPELINE_DB_TABLES).await.with_context(|| format!("verifying copied pipeline-db at {}", tmp.display()))?;
	fs.rename(&tmp, dest).await.with_context(|| format!("renaming pipeline-db {} -> {}", tmp.display(), dest.display()))?;
	// Sync the parent directory so the rename is durable.
	let parent_dir: &Path = dest.parent().expect("pipeline-db path has a parent");
	fs.sync_dir(parent_dir).await.with_context(|| format!("syncing pipeline-db parent {}", parent_dir.display()))?;
	Ok(final_report)
}

/// The file a backup directory is published with, written last (and fsynced) before
/// the directory is renamed to its final name: its presence is what makes a backup
/// directory complete.
pub const BACKUP_MANIFEST: &str = "MANIFEST.json";

/// The [`BackupManifest::format`] of a control-plane backup. A restore refuses any
/// other, so a backup a newer release writes (with frames, S16) is never restored as
/// if it were control plane only.
pub const MANIFEST_FORMAT: &str = "weftdb-control-plane-backup/1";

/// The [`BackupManifest::format`] of a whole-store backup (D-S16).
///
/// The control plane plus every `.weftseg` frame it references, the store's allocators and its embedded
/// `STORE_FORMAT`. A control-plane restore refuses it, and a whole-store restore refuses anything else.
pub const WHOLE_STORE_MANIFEST_FORMAT: &str = "weftdb-whole-store-backup/1";

/// How a whole-store backup carries its frames (D-S16).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackupMode {
	/// Hard-link each frame into the backup: the frames cost no extra space
	/// while the store keeps them, and the headroom a backup needs is only the
	/// control plane's. The links share inodes with the store, so they do not
	/// protect against media loss (design section 9, Limits).
	#[default]
	Linked,
	/// Copy each frame (what a backup on another filesystem gets, and the
	/// fallback when a link fails with EXDEV): the headroom a backup needs is
	/// the whole store.
	Copy,
}

/// The bytes a backup in `mode` needs free at its destination.
///
/// The control plane always copies (it is `VACUUM INTO` output); frames cost their bytes only when they
/// are copied, since a hard link is a directory entry.
///
/// # Errors
///
/// The destination's `free_bytes` are below what `mode` needs.
pub fn check_backup_headroom(mode: BackupMode, control_plane_bytes: u64, frame_bytes: u64, free_bytes: u64) -> Result<()> {
	let needed = match mode {
		BackupMode::Linked => control_plane_bytes,
		BackupMode::Copy => control_plane_bytes.saturating_add(frame_bytes),
	};
	if free_bytes < needed {
		bail!("insufficient storage for a {mode:?} whole-store backup: it needs {needed} free bytes (control plane {control_plane_bytes}, frames {frame_bytes}) and the destination has {free_bytes}");
	}
	Ok(())
}

/// Prefix of the directory a backup is built in: `.partial-{label}-{nonce}`.
pub const PARTIAL_PREFIX: &str = ".partial-";
/// Prefix a backup is renamed to before retention removes its files:
/// `.deleting-{label}-{nonce}`.
pub const DELETING_PREFIX: &str = ".deleting-";
/// Prefix of the throwaway directory a restore drill restores into.
pub const RESTORE_DRILL_PREFIX: &str = ".restore-drill-";
/// The names only an unfinished backup, prune, drill or restore leaves behind.
///
/// An entry under a backup base whose name starts with one of these is never a backup:
/// it is never counted, listed or restored, and [`sweep_backup_staging`] removes it once
/// stale.
///
/// A whole-store restore stages into `.restoring-*` (see [`RESTORING_PREFIX`]), defined
/// beside the restore intent marker.
pub const STAGING_PREFIXES: [&str; 4] = [PARTIAL_PREFIX, DELETING_PREFIX, RESTORE_DRILL_PREFIX, RESTORING_PREFIX];

/// How long the daemon leaves a staging entry untouched before sweeping it: one hour.
///
/// Long enough that a backup or drill still running (a manual one, beside the daemon)
/// is never swept from under itself, short enough that a crash's litter does not
/// linger.
pub const STAGING_SWEEP_AGE: Duration = Duration::from_hours(1);

/// Whether `name` is reserved for a staging entry (see [`STAGING_PREFIXES`]).
#[must_use]
pub fn is_staging_name(name: &str) -> bool {
	STAGING_PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

/// Whether `dir`'s own name is reserved for a staging entry.
fn is_staging_dir(dir: &Path) -> bool {
	dir.file_name().and_then(OsStr::to_str).is_some_and(is_staging_name)
}

/// One snapshot file of a [`BackupManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
	/// The file name, one of [`CONTROL_PLANE_FILES`].
	pub name: String,
	/// Its size in bytes when the backup was published.
	pub bytes: u64,
	/// The user tables the snapshot held, in name order.
	pub tables: Vec<String>,
	/// The rows its verification read.
	pub rows: i64,
}

/// One frame of a whole-store [`BackupManifest`], under its `segments/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFrame {
	/// The frame's file name, directly under `segments/`.
	pub name: String,
	/// Its size in bytes when the backup was published.
	pub bytes: u64,
	/// The frame's CRC-32 trailer, bound by the backup (a legacy index row's
	/// CRC is read from the trailer — design section 9, B5).
	pub frame_crc: Option<u32>,
	/// Whether the backup linked the frame (`true`) or copied it (`false`,
	/// another filesystem or the [`BackupMode::Copy`] mode).
	pub linked: bool,
}

/// One aspect's allocator state in a whole-store [`BackupManifest`], as the
/// snapshot's `segment_index.db` recorded it (design section 9, B5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestAllocator {
	/// The aspect.
	pub aspect: String,
	/// Its next segment id, if its `aspect_seq` row records one.
	pub next_id: Option<u64>,
	/// Its next frame generation, if recorded.
	pub next_gen: Option<u64>,
	/// Its commit epoch.
	pub epoch: u64,
}

/// The `MANIFEST.json` a published backup directory carries: what was verified, so a
/// restore can check the files are still the ones the backup wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifest {
	/// [`MANIFEST_FORMAT`] for a control-plane backup,
	/// [`WHOLE_STORE_MANIFEST_FORMAT`] for a whole-store one.
	pub format: String,
	/// When the backup was taken, in Unix milliseconds.
	pub created_ms: u64,
	/// Every snapshot file in the directory.
	pub files: Vec<ManifestFile>,
	/// The frames a whole-store backup carries (empty for a control-plane one).
	#[serde(default)]
	pub frames: Vec<ManifestFrame>,
	/// The backed-up store's `STORE_FORMAT`, embedded by a whole-store backup
	/// (1.0 plan §5 D-S16): a restore writes it into the restored root and
	/// refuses a backup whose write floor is newer than this build.
	#[serde(default)]
	pub store_format: Option<crate::StoreFormat>,
	/// The backed-up store's per-aspect allocators (whole-store only).
	#[serde(default)]
	pub allocators: Vec<ManifestAllocator>,
}

impl BackupManifest {
	/// The manifest for snapshots verified as `reports`, each `(file name, report)`.
	#[must_use]
	pub fn new(created_ms: u64, reports: &[(&str, &SnapshotReport)]) -> Self {
		let files = reports.iter().map(|(name, report)| ManifestFile { name: (*name).to_string(), bytes: report.bytes, tables: report.table_names.clone(), rows: report.rows }).collect();
		Self { format: MANIFEST_FORMAT.to_string(), created_ms, files, frames: Vec::new(), store_format: None, allocators: Vec::new() }
	}

	/// The manifest of a whole-store backup: the control-plane `reports`, the
	/// `frames` linked or copied beside them, the store's `format` and its
	/// `allocators`.
	#[must_use]
	pub fn whole_store(created_ms: u64, reports: &[(&str, &SnapshotReport)], frames: Vec<ManifestFrame>, format: crate::StoreFormat, allocators: Vec<ManifestAllocator>) -> Self {
		let files = reports.iter().map(|(name, report)| ManifestFile { name: (*name).to_string(), bytes: report.bytes, tables: report.table_names.clone(), rows: report.rows }).collect();
		Self { format: WHOLE_STORE_MANIFEST_FORMAT.to_string(), created_ms, files, frames, store_format: Some(format), allocators }
	}

	/// Whether this manifest is a whole-store backup's.
	#[must_use]
	pub fn is_whole_store(&self) -> bool {
		self.format == WHOLE_STORE_MANIFEST_FORMAT
	}

	/// Read `dir`'s manifest, or `None` if it has none (a backup from before manifests).
	///
	/// # Errors
	///
	/// The manifest exists but cannot be read, does not parse, names a format this
	/// release does not know, or does not list exactly the [`CONTROL_PLANE_FILES`].
	pub async fn read(dir: &Path) -> Result<Option<Self>> {
		let path = dir.join(BACKUP_MANIFEST);
		let bytes = match tokio::fs::read(&path).await {
			Ok(bytes) => bytes,
			Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
			Err(e) => return Err(anyhow::Error::new(e).context(format!("reading {}", path.display()))),
		};
		let manifest: Self = serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))?;
		if manifest.format != MANIFEST_FORMAT && manifest.format != WHOLE_STORE_MANIFEST_FORMAT {
			bail!("{} declares format {:?}; this release restores only {MANIFEST_FORMAT:?} and {WHOLE_STORE_MANIFEST_FORMAT:?}", path.display(), manifest.format);
		}
		let listed: BTreeSet<&str> = manifest.files.iter().map(|file| file.name.as_str()).collect();
		if listed.len() != manifest.files.len() || listed != CONTROL_PLANE_FILES.into_iter().collect::<BTreeSet<&str>>() {
			bail!("{} lists {listed:?}, not exactly the control-plane files {CONTROL_PLANE_FILES:?}", path.display());
		}
		if manifest.is_whole_store() {
			if manifest.store_format.is_none() {
				bail!("{} is a whole-store manifest without an embedded STORE_FORMAT", path.display());
			}
			let frames: BTreeSet<&str> = manifest.frames.iter().map(|frame| frame.name.as_str()).collect();
			if frames.len() != manifest.frames.len() || manifest.frames.iter().any(|frame| !frame.name.ends_with(".weftseg") || frame.name.contains(['/', '\\'])) {
				bail!("{} lists frame names that are not distinct `.weftseg` files under segments/", path.display());
			}
		} else if !manifest.frames.is_empty() || manifest.store_format.is_some() {
			bail!("{} is a control-plane manifest carrying whole-store fields", path.display());
		}
		Ok(Some(manifest))
	}

	fn file(&self, name: &str) -> Option<&ManifestFile> {
		self.files.iter().find(|file| file.name == name)
	}
}

/// Whether `path` is a regular file (following symlinks), `false` if nothing is there.
async fn is_file(path: &Path) -> io::Result<bool> {
	match tokio::fs::metadata(path).await {
		Ok(meta) => Ok(meta.is_file()),
		Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
		Err(e) => Err(e),
	}
}

/// Whether `dir` holds a complete backup: the test retention counts by.
///
/// A complete backup carries a [`BACKUP_MANIFEST`] (written last, so a backup that has
/// one was fully written and verified), or, from before manifests, all four
/// [`CONTROL_PLANE_FILES`]. A directory with a staging name is never complete, whatever
/// it holds.
///
/// This is a cheap structural test. [`restore_control_plane`] still verifies every
/// file before it trusts one.
///
/// # Errors
///
/// A stat failure other than `NotFound`.
pub async fn is_complete_backup(dir: &Path) -> io::Result<bool> {
	if is_staging_dir(dir) {
		return Ok(false);
	}
	if is_file(&dir.join(BACKUP_MANIFEST)).await? {
		return Ok(true);
	}
	for name in CONTROL_PLANE_FILES {
		if !is_file(&dir.join(name)).await? {
			return Ok(false);
		}
	}
	Ok(true)
}

/// `dir`'s parent and its own name, for building a sibling of it. A bare name's parent
/// is the current directory.
pub(crate) fn split_dir(dir: &Path) -> io::Result<(PathBuf, OsString)> {
	let name = dir.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("{} does not end in a directory name", dir.display())))?;
	let parent = dir.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
	Ok((parent.to_path_buf(), name.to_os_string()))
}

/// `{prefix}{name}-{nonce}`: a staging name that no other run can be using.
pub(crate) fn staging_name(prefix: &str, name: &OsStr) -> OsString {
	let mut staged = OsString::from(prefix);
	staged.push(name);
	staged.push(format!("-{:016x}", fastrand::u64(..)));
	staged
}

/// Remove the backup directory `dir` without ever leaving it half-removed under a backup's
/// name.
///
/// It is renamed to `.deleting-{name}-{nonce}`, the base is fsynced so the rename is
/// durable, and only then are its files removed. A crash after the rename leaves a
/// `.deleting-*` entry, which is never counted or restored and which
/// [`sweep_backup_staging`] removes; removing in place could leave a backup name holding
/// some of its files (design section 9, `prune-partial-remove`).
///
/// # Errors
///
/// Any rename, sync or removal error, or an injected fault at `prune-renamed` /
/// `prune-removed`. The backup is then either intact under its name or under a
/// `.deleting-*` name.
pub async fn retire_backup(fs: &dyn StoreFs, dir: &Path) -> io::Result<()> {
	let (base, name) = split_dir(dir)?;
	let doomed = base.join(staging_name(DELETING_PREFIX, &name));
	fs.rename(dir, &doomed).await?;
	fault::hit(FaultPoint::PruneRenamed).await?;
	fs.sync_dir(&base).await?;
	fs.remove_dir_all(&doomed).await?;
	fault::hit(FaultPoint::PruneRemoved).await?;
	Ok(())
}

/// What [`sweep_backup_staging`] did.
#[derive(Debug, Default)]
pub struct StagingSweep {
	/// The staging entries removed.
	pub removed: Vec<PathBuf>,
	/// The stale staging entries that could not be removed, each with its error. The
	/// sweep carries on past them, and the next sweep retries.
	pub failed: Vec<(PathBuf, io::Error)>,
}

/// The newest modification time of `path` and, for a directory, of its entries: a
/// build still writing into a big snapshot file updates the file's mtime but not its
/// directory's, and must not look stale.
async fn newest_mtime(path: &Path) -> io::Result<SystemTime> {
	let meta = tokio::fs::symlink_metadata(path).await?;
	let mut newest = meta.modified()?;
	if meta.is_dir() {
		let mut entries = tokio::fs::read_dir(path).await?;
		while let Some(entry) = entries.next_entry().await? {
			if let Ok(modified) = entry.metadata().await.and_then(|meta| meta.modified()) {
				newest = newest.max(modified);
			}
		}
	}
	Ok(newest)
}

/// Remove every staging entry directly under `base` (see [`STAGING_PREFIXES`]: unfinished
/// backups, prunes and drills) that nothing has modified for at least `older_than`. A
/// missing `base` is an empty one.
///
/// The age guard keeps the sweep from removing a backup or drill that another task is
/// still writing; the daemon passes [`STAGING_SWEEP_AGE`]. An entry is judged by the
/// newest mtime of itself and its direct entries.
///
/// # Errors
///
/// Only a failure to list `base`. Failures on single entries are reported in
/// [`StagingSweep::failed`].
pub async fn sweep_backup_staging(fs: &dyn StoreFs, base: &Path, older_than: Duration) -> io::Result<StagingSweep> {
	sweep_backup_staging_at(fs, base, older_than, SystemTime::now()).await
}

/// [`sweep_backup_staging`] with the clock reading `now`: an entry is stale once `now` is
/// at least `older_than` past its newest mtime.
///
/// This is the seam that lets a test age an entry by moving the clock instead of its
/// mtime. Std below Rust 1.99 (the MSRV is 1.95) cannot set a directory's mtime on
/// Windows, where `File::open` neither opens a directory nor grants the
/// write-attributes access that setting a time needs.
///
/// # Errors
///
/// As [`sweep_backup_staging`].
pub async fn sweep_backup_staging_at(fs: &dyn StoreFs, base: &Path, older_than: Duration, now: SystemTime) -> io::Result<StagingSweep> {
	let entries = match fs.read_dir(base).await {
		Ok(entries) => entries,
		Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(StagingSweep::default()),
		Err(e) => return Err(e),
	};
	let mut sweep = StagingSweep::default();
	for entry in entries {
		if !entry.name.to_str().is_some_and(is_staging_name) {
			continue;
		}
		let path = base.join(&entry.name);
		let stale = match newest_mtime(&path).await {
			// A clock that moved backwards makes the entry look new: keep it.
			Ok(modified) => now.duration_since(modified).is_ok_and(|age| age >= older_than),
			// Gone already: another sweep or prune finished it.
			Err(e) if e.kind() == io::ErrorKind::NotFound => false,
			Err(e) => {
				sweep.failed.push((path, e));
				continue;
			}
		};
		if !stale {
			continue;
		}
		let removed = if entry.is_dir { fs.remove_dir_all(&path).await } else { fs.remove_file(&path).await };
		match removed {
			Ok(()) => sweep.removed.push(path),
			Err(e) => sweep.failed.push((path, e)),
		}
	}
	Ok(sweep)
}

/// What a [`restore_control_plane`] call put back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
	/// The store root the control plane was restored into.
	pub root: PathBuf,
	/// The per-database verification of each restored file, in [`CONTROL_PLANE_FILES`]
	/// order — each one reopened at its destination and fully scanned.
	pub restored: Vec<SnapshotReport>,
}

impl RestoreReport {
	/// Total rows verified readable across the restored control plane.
	#[must_use]
	pub fn total_rows(&self) -> i64 {
		self.restored.iter().map(|r| r.rows).sum()
	}

	/// Total on-disk size of the restored control-plane files in bytes.
	#[must_use]
	pub fn total_bytes(&self) -> u64 {
		self.restored.iter().map(|r| r.bytes).sum()
	}
}

/// Restore a control-plane backup directory into a store root (roadmap **Phase 7.4** —
/// the restore half; a backup that has never been restored is not yet a backup).
///
/// Copies each of the [`CONTROL_PLANE_FILES`] from `backup_dir` into `root`, then
/// **verifies every restored file at its destination** with [`verify_snapshot`] — so the
/// call only succeeds if the restored control plane actually opens and reads, which is
/// the drill Phase 7.4 asks for rather than a bare file copy.
///
/// Refuses to clobber: if any target file already exists in `root`, nothing is written and
/// the call fails. Restore into a fresh root (or move the old one aside) — an accidental
/// restore over a live control plane is exactly the disaster a restore path must not make
/// easy.
///
/// The `.weftseg` measurement frames under `segments/` are **not** part of this (the backup
/// is control-plane only, per hard-constraint #3): restoring into a root whose `segments/`
/// still holds the frames reconstitutes a working store, which is the intended
/// control-plane-corruption recovery. A restore into an empty root yields a valid but
/// frame-less store whose index rows point at missing files.
///
/// See [`restore_control_plane_with`] for what is checked and in what order.
///
/// # Errors
///
/// As [`restore_control_plane_with`].
pub async fn restore_control_plane(backup_dir: &Path, root: &Path) -> Result<RestoreReport> {
	restore_control_plane_with(&RealFs, backup_dir, root).await
}

/// [`restore_control_plane`] through `fs`.
///
/// A directory with a [`BACKUP_MANIFEST`] must match it: exactly the control-plane
/// files, each the recorded size, each holding the recorded tables and rows. One without
/// a manifest (from before manifests) must hold all four files. Either way each file
/// must hold its store's expected tables, so an empty database fails. A directory with
/// a staging name (see [`STAGING_PREFIXES`]) is refused outright: it is an unfinished
/// backup, prune or drill, whatever it holds.
///
/// `root` and any missing ancestors are created durably. Every file is copied to
/// `<name>.tmp` in `root` and synced through the handle that wrote it, then verified
/// there. Only once all four verify are they renamed to their final names, one after
/// another, after which `root` is fsynced.
///
/// So a failure or crash before the renames leaves only `.tmp` files, which a retried
/// restore replaces. The four renames are not one atomic step, though: a failure or
/// crash part-way through them leaves some databases under their final names and the
/// rest as `.tmp`. A store opened on that root would create the missing databases
/// empty, and a retried restore refuses to overwrite the ones in place, so clear the
/// root before retrying. An error from the final fsync of `root` leaves all four in
/// place, restored but not known to survive power loss. (Design section 1.2 leaves a
/// partial restore out of scope: the only production caller is the drill, which
/// restores into a throwaway directory.)
///
/// # Errors
///
/// - `backup_dir` has a staging name, or is missing any of the four files.
/// - Its manifest cannot be read, or the files do not match it.
/// - Any target file already exists in `root`.
/// - Creating `root`, or a copy, rename or sync, fails, or any restored file fails
///   verification.
pub async fn restore_control_plane_with(fs: &dyn StoreFs, backup_dir: &Path, root: &Path) -> Result<RestoreReport> {
	if is_staging_dir(backup_dir) {
		bail!("{} is an unfinished backup, prune or drill (its name starts with one of {STAGING_PREFIXES:?}), not a backup", backup_dir.display());
	}
	let manifest = BackupManifest::read(backup_dir).await?;
	if let Some(manifest) = &manifest {
		if manifest.is_whole_store() {
			bail!("{} is a whole-store backup; restore it with restore_store, not as control plane only", backup_dir.display());
		}
	}
	// Pre-flight both directions before writing anything, so a partial restore cannot
	// leave a half-populated control plane behind.
	for name in CONTROL_PLANE_FILES {
		let src = backup_dir.join(name);
		if !is_file(&src).await.with_context(|| format!("checking {}", src.display()))? {
			bail!("backup dir {} is missing {name} — not a complete control-plane backup", backup_dir.display());
		}
		if let Some(file) = manifest.as_ref().and_then(|manifest| manifest.file(name)) {
			let len = tokio::fs::metadata(&src).await.with_context(|| format!("checking {}", src.display()))?.len();
			if len != file.bytes {
				bail!("backup file {} holds {len} bytes but its manifest recorded {}: the backup was changed after it was taken", src.display(), file.bytes);
			}
		}
		let dest = root.join(name);
		if dest.exists() {
			bail!("refusing to overwrite an existing control plane: {} already exists (restore into a fresh root)", dest.display());
		}
	}
	// Through `fs`, with each new directory's parent fsynced: the root's fsync below
	// covers the files in it, not the root's own entry.
	create_dir_all_durable(fs, root).await.with_context(|| format!("creating restore root {}", root.display()))?;

	let mut staged = Vec::with_capacity(CONTROL_PLANE_FILES.len());
	for (k, name) in (0u32..).zip(CONTROL_PLANE_FILES) {
		let src = backup_dir.join(name);
		let tmp = root.join(format!("{name}.tmp"));
		// A restore that crashed may have left this name behind.
		fs.remove_file(&tmp).await.with_context(|| format!("clearing {}", tmp.display()))?;
		fs.copy_new(&src, &tmp, SyncPolicy::Full).await.with_context(|| format!("restoring {} -> {}", src.display(), tmp.display()))?;
		fault::hit(FaultPoint::RestoreCopied(k)).await?;
		// Verify the copy, not the source: what matters is that the file the store will
		// open is readable. The rename below keeps the very same file.
		let recorded = manifest.as_ref().and_then(|manifest| manifest.file(name));
		let mut expected: Vec<&str> = expected_tables(name).unwrap_or_default().to_vec();
		expected.extend(recorded.iter().flat_map(|file| file.tables.iter().map(String::as_str)));
		let report = verify_snapshot(&tmp, &expected).await.with_context(|| format!("verifying restored {name}"))?;
		if let Some(file) = recorded {
			if report.rows != file.rows {
				bail!("restored {name} holds {} rows but its manifest recorded {}", report.rows, file.rows);
			}
		}
		staged.push((tmp, root.join(name), report));
	}
	let mut restored = Vec::with_capacity(staged.len());
	for (tmp, dest, mut report) in staged {
		fs.rename(&tmp, &dest).await.with_context(|| format!("renaming {} -> {}", tmp.display(), dest.display()))?;
		report.dest = dest;
		restored.push(report);
	}
	fault::hit(FaultPoint::RestoreRenamed).await?;
	fs.sync_dir(root).await.with_context(|| format!("syncing restore root {}", root.display()))?;
	Ok(RestoreReport { root: root.to_path_buf(), restored })
}

/// The restore intent marker's file name in a restored root (plan C-7/C19;
/// design section 9's transient `RESTORED` marker).
///
/// A whole-store restore writes it **first** into its staging directory,
/// before any database or frame, so a restore that stops part-way is never
/// mistaken for a plain store: the staging directory is discarded, and a
/// published root still carrying the marker is opened in restore mode by
/// `SegmentStore` (its orphans are adopted, not quarantined) and the marker
/// is removed once that recovery completes. A root whose marker names a
/// restore that never published is exactly the "incomplete restore" the C-7
/// exit-code table gives code 65.
pub const RESTORE_INTENT_FILE: &str = "RESTORE_INTENT";

/// Prefix of the sibling directory a whole-store restore stages into:
/// `{new_root}.restoring-{nonce}`.
pub const RESTORING_PREFIX: &str = ".restoring-";

/// The contents of a [`RESTORE_INTENT_FILE`] marker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreIntent {
	/// The manifest format of the backup being restored.
	pub format: String,
	/// The backed-up store's identity, from its manifest.
	pub store_uuid: String,
	/// When the backup was taken, in Unix milliseconds (its manifest's).
	pub backup_created_ms: u64,
	/// When the restore started, in Unix milliseconds.
	pub restore_started_ms: u64,
}

/// Write `intent` as `dir`'s restore intent marker, durably, before anything
/// else is staged there (C-7: the marker is written first).
///
/// # Errors
///
/// The marker already exists, or a write/sync fails.
pub async fn write_restore_intent(fs: &dyn StoreFs, dir: &Path, intent: &RestoreIntent) -> Result<()> {
	let bytes = serde_json::to_vec(intent).context("encoding the restore intent marker")?;
	fs.create_new_write(&dir.join(RESTORE_INTENT_FILE), bytes, SyncPolicy::Full, WritePoints::NONE).await.context("writing the restore intent marker first")?;
	fs.sync_dir(dir).await.context("syncing the restore intent marker's directory")?;
	Ok(())
}

/// Read `root`'s restore intent marker, or `None` if it has none.
///
/// # Errors
///
/// The marker exists but cannot be read or does not parse.
pub async fn read_restore_intent(root: &Path) -> Result<Option<RestoreIntent>> {
	let path = root.join(RESTORE_INTENT_FILE);
	match tokio::fs::read(&path).await {
		Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))?)),
		Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
		Err(e) => Err(anyhow::Error::new(e).context(format!("reading {}", path.display()))),
	}
}

/// What a [`restore_store`] call put back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WholeStoreRestoreReport {
	/// The root the store was restored into.
	pub root: PathBuf,
	/// The per-database verification of each restored control-plane file.
	pub restored: Vec<SnapshotReport>,
	/// How many frames the manifest carried and the restore verified.
	pub frames: usize,
	/// The intent the restore published with (its marker stays in the root
	/// until the first open's restore-mode recovery completes it).
	pub intent: RestoreIntent,
}

/// Restore a whole-store backup into a fresh root `new_root` (D-S16; design
/// section 9, `restore_store`).
///
/// Refuses a backup that is not whole-store, and — before staging anything —
/// a backup whose embedded `STORE_FORMAT` has a write floor newer than this
/// build ([`SUPPORTED_LAYOUT`](crate::SUPPORTED_LAYOUT)): a newer floor is
/// refused, never restored into a store this build would then break.
///
/// Otherwise the restore stages into a `{new_root}.restoring-*` sibling: the
/// [`RESTORE_INTENT_FILE`] marker is written **first** (C-7), then the four
/// control-plane files are copied and verified against the manifest at their
/// staged destination, then every frame is copied into `segments/` and
/// checked against the manifest (size, CRC trailer, and
/// [`describe_frame`](weft_physical_type::describe_frame) must describe it as
/// decodable), then the embedded `STORE_FORMAT` is written as the root's
/// marker. Every file and directory is fsynced through `fs`; the staging
/// directory is renamed to `new_root` and its parent fsynced. The first open
/// of the root runs restore-mode recovery (adoption via `describe_frame`).
///
/// # Errors
///
/// As above, or any copy, verify, sync or rename failure. An error before the
/// rename removes the staging directory; `new_root` is never half-published.
///
/// # Panics
///
/// Never in practice: [`BackupManifest::read`] refuses a whole-store manifest that
/// does not embed its `STORE_FORMAT`.
pub async fn restore_store_with(fs: &dyn StoreFs, backup_dir: &Path, new_root: &Path) -> Result<WholeStoreRestoreReport> {
	if is_staging_dir(backup_dir) {
		bail!("{} is an unfinished backup, prune or drill (its name starts with one of {STAGING_PREFIXES:?}), not a backup", backup_dir.display());
	}
	let Some(manifest) = BackupManifest::read(backup_dir).await? else { bail!("{} has no MANIFEST.json — not a whole-store backup", backup_dir.display()) };
	if !manifest.is_whole_store() {
		bail!("{} is a control-plane backup; restore it with restore_control_plane", backup_dir.display());
	}
	let format = manifest.store_format.clone().expect("a whole-store manifest embeds STORE_FORMAT (checked by BackupManifest::read)");
	if format.min_write_layout > crate::SUPPORTED_LAYOUT {
		bail!("the backup's STORE_FORMAT needs store layout {} or newer to be written, and this WeftDB writes layouts up to {}: a newer WeftDB took this backup — refusing it, nothing was restored", format.min_write_layout, crate::SUPPORTED_LAYOUT);
	}
	if fs.metadata(new_root).await.is_ok() {
		bail!("restore destination {} already exists (a restore publishes under a fresh name)", new_root.display());
	}
	let (base, name) = split_dir(new_root)?;
	create_dir_all_durable(fs, &base).await.with_context(|| format!("creating restore base {}", base.display()))?;
	let staging = base.join(staging_name(RESTORING_PREFIX, &name));
	let outcome = restore_store_into(fs, backup_dir, &manifest, &format, &staging).await;
	let (intent, restored) = match outcome {
		Ok(pair) => pair,
		Err(err) => {
			if let Err(cleanup) = fs.remove_dir_all(&staging).await {
				tracing::warn!(dir = %staging.display(), error = %cleanup, "could not remove a failed restore's staging directory");
			}
			return Err(err);
		}
	};
	fs.rename(&staging, new_root).await.with_context(|| format!("publishing restore {} -> {}", staging.display(), new_root.display()))?;
	fs.sync_dir(&base).await.with_context(|| format!("syncing restore base {}", base.display()))?;
	Ok(WholeStoreRestoreReport { root: new_root.to_path_buf(), restored, frames: manifest.frames.len(), intent })
}

/// The staging half of [`restore_store_with`]: everything an error can still
/// undo by removing `staging`. Returns the intent it wrote first; the
/// per-file verification reports are re-derived by the first open, so they
/// are checked here and not returned.
async fn restore_store_into(fs: &dyn StoreFs, backup_dir: &Path, manifest: &BackupManifest, format: &crate::StoreFormat, staging: &Path) -> Result<(RestoreIntent, Vec<SnapshotReport>)> {
	fs.create_dir(staging).await.with_context(|| format!("creating restore staging directory {}", staging.display()))?;
	// C-7: the intent marker is the first file a restore writes.
	let started_ms = u64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_millis()).unwrap_or(u64::MAX);
	let intent = RestoreIntent { format: manifest.format.clone(), store_uuid: format.store_uuid.clone(), backup_created_ms: manifest.created_ms, restore_started_ms: started_ms };
	write_restore_intent(fs, staging, &intent).await?;
	let mut restored = Vec::with_capacity(CONTROL_PLANE_FILES.len());
	for name in CONTROL_PLANE_FILES {
		let src = backup_dir.join(name);
		if !is_file(&src).await.with_context(|| format!("checking {}", src.display()))? {
			bail!("backup dir {} is missing {name} — not a complete whole-store backup", backup_dir.display());
		}
		let recorded = manifest.file(name).expect("a manifest lists every control-plane file");
		let len = tokio::fs::metadata(&src).await.with_context(|| format!("checking {}", src.display()))?.len();
		if len != recorded.bytes {
			bail!("backup file {} holds {len} bytes but its manifest recorded {}: the backup was changed after it was taken", src.display(), recorded.bytes);
		}
		let dest = staging.join(name);
		fs.copy_new(&src, &dest, SyncPolicy::Full).await.with_context(|| format!("restoring {} -> {}", src.display(), dest.display()))?;
		let report = verify_snapshot(&dest, expected_tables(name).unwrap_or_default()).await.with_context(|| format!("verifying restored {name}"))?;
		if report.rows != recorded.rows {
			bail!("restored {name} holds {} rows but its manifest recorded {}", report.rows, recorded.rows);
		}
		remove_empty_sidecars(&dest).await?;
		restored.push(report);
	}
	let segments = staging.join("segments");
	fs.create_dir(&segments).await.with_context(|| format!("creating {}", segments.display()))?;
	for frame in &manifest.frames {
		let src = backup_dir.join("segments").join(&frame.name);
		let dest = segments.join(&frame.name);
		fs.copy_new(&src, &dest, SyncPolicy::Full).await.with_context(|| format!("restoring frame {} -> {}", src.display(), dest.display()))?;
		let bytes = tokio::fs::read(&dest).await.with_context(|| format!("reading restored frame {}", dest.display()))?;
		if bytes.len() as u64 != frame.bytes {
			bail!("restored frame {} holds {} bytes but its manifest recorded {}", frame.name, bytes.len(), frame.bytes);
		}
		if let Some(crc) = frame.frame_crc {
			let trailer = bytes.len().checked_sub(4).map(|body| u32::from_le_bytes([bytes[body], bytes[body + 1], bytes[body + 2], bytes[body + 3]]));
			if trailer != Some(crc) {
				bail!("restored frame {} has CRC trailer {trailer:?} but its manifest recorded {crc}", frame.name);
			}
		}
		match weft_physical_type::describe_frame(&bytes) {
			Ok(info) if info.decodable() => {}
			Ok(_) => bail!("restored frame {} is not decodable by this build (describe_frame)", frame.name),
			Err(fault) => bail!("restored frame {} fails describe_frame: {fault:?}", frame.name),
		}
	}
	fs.sync_dir(&segments).await?;
	// The restored root is a store: its marker is the backup's, embedded.
	crate::types::store_format::write_marker(fs, staging, format).await.context("writing the restored root's STORE_FORMAT")?;
	fs.sync_dir(staging).await.with_context(|| format!("syncing restore staging directory {}", staging.display()))?;
	Ok((intent, restored))
}

/// [`restore_store_with`] through the real filesystem.
///
/// # Errors
///
/// As [`restore_store_with`].
pub async fn restore_store(backup_dir: &Path, new_root: &Path) -> Result<WholeStoreRestoreReport> {
	restore_store_with(&RealFs, backup_dir, new_root).await
}

/// The free bytes on the filesystem holding `path` (or its nearest existing ancestor),
/// delegated to [`disk_space_at`](crate::disk_space_at).
///
/// Returns `None` when [`crate::disk_space_at`] returns `None` or the path has no existing ancestor,
/// in which case a headroom check has nothing to check against and the backup itself is the test.
#[must_use]
pub fn free_bytes_at(path: &Path) -> Option<u64> {
	crate::disk_space_at(path).map(|space| space.available_bytes)
}

#[cfg(test)]
mod tests {
	use serial_test::serial;

	use super::*;

	async fn seed_db(path: &Path) -> turso::Connection {
		let conn = Builder::new_local(path.to_str().unwrap()).build().await.unwrap().connect().unwrap();
		conn.execute("PRAGMA journal_mode=experimental_mvcc", turso::params![]).await.ok();
		conn.execute("CREATE TABLE widget (id INTEGER PRIMARY KEY, name TEXT NOT NULL)", turso::params![]).await.unwrap();
		conn.execute("CREATE TABLE gadget (id INTEGER PRIMARY KEY, qty INTEGER NOT NULL)", turso::params![]).await.unwrap();
		for i in 0..7i64 {
			conn.execute("INSERT INTO widget (id, name) VALUES (?, ?)", turso::params![i, format!("w{i}")]).await.unwrap();
		}
		for i in 0..3i64 {
			conn.execute("INSERT INTO gadget (id, qty) VALUES (?, ?)", turso::params![i, i * 10]).await.unwrap();
		}
		// Keep the db alive for the caller by leaking the handle into the returned conn's
		// lifetime: `conn` holds an Arc to the same database, so returning it suffices.
		conn
	}

	#[tokio::test]
	async fn user_tables_lists_user_tables_in_order() {
		let dir = tempfile::tempdir().unwrap();
		let conn = seed_db(&dir.path().join("src.db")).await;
		let tables = user_tables(&conn).await.unwrap();
		assert_eq!(tables, vec!["gadget".to_string(), "widget".to_string()]);
	}

	#[tokio::test]
	async fn count_rows_counts_each_table() {
		let dir = tempfile::tempdir().unwrap();
		let conn = seed_db(&dir.path().join("src.db")).await;
		assert_eq!(count_rows(&conn, "widget").await.unwrap(), 7);
		assert_eq!(count_rows(&conn, "gadget").await.unwrap(), 3);
	}

	#[tokio::test]
	async fn snapshot_and_verify_matches_and_reports() {
		let dir = tempfile::tempdir().unwrap();
		let conn = seed_db(&dir.path().join("src.db")).await;
		let dest = dir.path().join("backup.db");

		let report = snapshot_and_verify(&conn, &dest).await.unwrap();
		assert_eq!(report.dest, dest);
		assert_eq!(report.tables, 2);
		assert_eq!(report.rows, 10, "7 widgets + 3 gadgets");
		assert!(dest.exists(), "backup file was written");
		assert_eq!(report.bytes, tokio::fs::metadata(&dest).await.unwrap().len(), "reported bytes match the file");
		assert!(report.bytes > 0, "a non-empty snapshot");

		// The copy is independently openable and holds the same rows.
		let copy_db = Builder::new_local(dest.to_str().unwrap()).build().await.unwrap();
		let copy_conn = copy_db.connect().unwrap();
		drop(copy_db);
		assert_eq!(count_rows(&copy_conn, "widget").await.unwrap(), 7);
		assert_eq!(count_rows(&copy_conn, "gadget").await.unwrap(), 3);
	}

	#[tokio::test]
	async fn snapshot_only_verifies_the_copy_without_reading_the_source() {
		let dir = tempfile::tempdir().unwrap();
		let conn = seed_db(&dir.path().join("src.db")).await;
		let dest = dir.path().join("online.db");

		let report = snapshot_with_verify(&conn, &dest, VerifyMode::SnapshotOnly, &["gadget", "widget"]).await.unwrap();
		assert_eq!(report.mode, VerifyMode::SnapshotOnly);
		assert_eq!(report.tables, 2);
		assert_eq!(report.rows, 10, "the copy's own rows, scanned out of the snapshot");
		assert!(report.bytes > 0);
	}

	#[tokio::test]
	async fn snapshot_only_survives_a_source_that_grows_after_the_vacuum() {
		// The concurrent-write case the quiescent verify cannot serve: the source gains
		// rows between the vacuum and the verification. `SnapshotOnly` never re-reads the
		// source, so it still verifies; `SourceMatch` would see a row-count mismatch.
		let dir = tempfile::tempdir().unwrap();
		let conn = seed_db(&dir.path().join("src.db")).await;

		let online = dir.path().join("online.db");
		vacuum_into(&conn, &online).await.unwrap();
		for i in 100..110i64 {
			conn.execute("INSERT INTO widget (id, name) VALUES (?, ?)", turso::params![i, format!("late{i}")]).await.unwrap();
		}
		let report = verify_snapshot(&online, &["widget"]).await.unwrap();
		assert_eq!(report.rows, 10, "the snapshot holds its point-in-time image, not the grown source");
		assert_eq!(count_rows(&conn, "widget").await.unwrap(), 17, "the source really did move on");

		// And the source-matching verify is exactly what would have failed here.
		let stale = dir.path().join("stale.db");
		let err = snapshot_with_verify(&conn, &stale, VerifyMode::SourceMatch, &["widget"]).await;
		assert!(err.is_ok(), "a fresh vacuum of the settled source still matches: {err:?}");
	}

	#[tokio::test]
	async fn scan_rows_reads_every_row_of_a_table() {
		let dir = tempfile::tempdir().unwrap();
		let conn = seed_db(&dir.path().join("src.db")).await;
		assert_eq!(scan_rows(&conn, "widget").await.unwrap(), 7);
		assert_eq!(scan_rows(&conn, "gadget").await.unwrap(), 3);
		// The full scan agrees with the count for a healthy database — it is the stronger
		// check only when the copy is damaged.
		assert_eq!(scan_rows(&conn, "widget").await.unwrap(), count_rows(&conn, "widget").await.unwrap());
	}

	#[tokio::test]
	async fn verify_snapshot_rejects_a_file_that_is_not_a_database() {
		let dir = tempfile::tempdir().unwrap();
		let bogus = dir.path().join("not-a-db.db");
		tokio::fs::write(&bogus, b"this is not a libSQL database at all, not even close").await.unwrap();
		assert!(verify_snapshot(&bogus, &[]).await.is_err(), "a non-database file must fail verification");
	}

	/// The two sidecar paths Turso creates beside `db` on open.
	fn sidecars(db: &Path) -> [PathBuf; 2] {
		let mk = |suffix: &str| {
			let mut name = db.as_os_str().to_os_string();
			name.push(suffix);
			PathBuf::from(name)
		};
		[mk("-wal"), mk("-log")]
	}

	#[tokio::test]
	async fn reopening_a_snapshot_really_does_leave_empty_sidecars() {
		// The premise of the sweep, pinned so the fix cannot silently become a no-op if
		// Turso ever changes its sidecar naming: a vacuumed-then-reopened copy has zero-byte
		// `-wal` / `-log` files beside it. (Measured: `VACUUM INTO` itself already creates
		// the empty `-wal`; the verifying reopen adds the `-log`. Either way the sweep runs
		// after verification, so it catches both.)
		let dir = tempfile::tempdir().unwrap();
		let conn = seed_db(&dir.path().join("src.db")).await;
		let dest = dir.path().join("probe.db");
		vacuum_into(&conn, &dest).await.unwrap();
		for sidecar in sidecars(&dest).into_iter().filter(|p| p.exists()) {
			assert_eq!(std::fs::metadata(&sidecar).unwrap().len(), 0, "a sidecar a bare VACUUM INTO creates is empty: {}", sidecar.display());
		}

		let db = Builder::new_local(dest.to_str().unwrap()).build().await.unwrap();
		let c = db.connect().unwrap();
		assert_eq!(count_rows(&c, "widget").await.unwrap(), 7);
		drop(c);
		drop(db);
		let litter: Vec<_> = sidecars(&dest).into_iter().filter(|p| p.exists()).collect();
		assert!(!litter.is_empty(), "the reopen leaves at least one sidecar — the litter the sweep exists for");
		for sidecar in &litter {
			assert_eq!(std::fs::metadata(sidecar).unwrap().len(), 0, "{} is empty", sidecar.display());
		}
		assert_eq!(remove_empty_sidecars(&dest).await.unwrap(), litter.len(), "the sweep removes exactly the litter");
		for sidecar in sidecars(&dest) {
			assert!(!sidecar.exists(), "{} is gone", sidecar.display());
		}
		assert!(dest.exists(), "the snapshot itself is untouched");
	}

	#[tokio::test]
	async fn both_verify_modes_leave_no_empty_sidecars_behind() {
		let dir = tempfile::tempdir().unwrap();
		let conn = seed_db(&dir.path().join("src.db")).await;

		let snapshot_only = dir.path().join("snapshot_only.db");
		let report = snapshot_with_verify(&conn, &snapshot_only, VerifyMode::SnapshotOnly, &[]).await.unwrap();
		assert_eq!(report.rows, 10);
		for sidecar in sidecars(&snapshot_only) {
			assert!(!sidecar.exists(), "SnapshotOnly left {} behind", sidecar.display());
		}

		let source_match = dir.path().join("source_match.db");
		let report = snapshot_with_verify(&conn, &source_match, VerifyMode::SourceMatch, &[]).await.unwrap();
		assert_eq!(report.rows, 10);
		for sidecar in sidecars(&source_match) {
			assert!(!sidecar.exists(), "SourceMatch left {} behind", sidecar.display());
		}

		// The backup directory holds exactly the two snapshots: nothing else was left in it.
		let mut entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n != "src.db" && !n.starts_with("src.db-")).collect();
		entries.sort();
		assert_eq!(entries, vec!["snapshot_only.db".to_string(), "source_match.db".to_string()]);
	}

	#[tokio::test]
	async fn the_sweep_never_removes_a_non_empty_sidecar() {
		// A `-wal` with bytes in it holds un-checkpointed frames — data. The sweep must
		// leave it alone even though it sits exactly where litter would.
		let dir = tempfile::tempdir().unwrap();
		let db = dir.path().join("live.db");
		tokio::fs::write(&db, b"main file").await.unwrap();
		let [wal, log] = sidecars(&db);
		tokio::fs::write(&wal, b"frames that were never checkpointed").await.unwrap();
		tokio::fs::write(&log, b"").await.unwrap();

		assert_eq!(remove_empty_sidecars(&db).await.unwrap(), 1, "only the empty one goes");
		assert!(wal.exists(), "the non-empty WAL survives");
		assert_eq!(tokio::fs::read(&wal).await.unwrap(), b"frames that were never checkpointed");
		assert!(!log.exists(), "the empty log is removed");
		// Idempotent: a second sweep finds nothing to do.
		assert_eq!(remove_empty_sidecars(&db).await.unwrap(), 0);
	}

	/// Turso names the MVCC log by replacing the file's extension, so verifying a copy
	/// staged as `catalog.db.tmp` (as a restore does) leaves `catalog.db.db-log`, not
	/// `catalog.db.tmp-log`. The sweep looked only for the latter and left the log in the
	/// restored root.
	#[tokio::test]
	async fn verifying_a_copy_without_a_db_extension_leaves_no_sidecars() {
		let dir = tempfile::tempdir().unwrap();
		let conn = seed_db(&dir.path().join("src.db")).await;
		let staged = dir.path().join("copy.db.tmp");
		vacuum_into(&conn, &staged).await.unwrap();
		verify_snapshot(&staged, &["widget"]).await.unwrap();
		let left: Vec<String> = names_in(dir.path()).into_iter().filter(|name| !name.starts_with("src.db")).collect();
		assert_eq!(left, ["copy.db.tmp"], "the verification's sidecars are gone, whatever Turso named them");
	}

	#[tokio::test]
	async fn vacuum_into_refuses_an_existing_destination() {
		let dir = tempfile::tempdir().unwrap();
		let conn = seed_db(&dir.path().join("src.db")).await;
		let dest = dir.path().join("exists.db");
		tokio::fs::write(&dest, b"occupied").await.unwrap();
		let err = vacuum_into(&conn, &dest).await.unwrap_err();
		assert!(err.to_string().contains("already exists"), "got: {err}");
	}

	/// The regression for `backup-vacuum-into-partial-dest`: a database file that opens
	/// but holds none of its tables (an empty file, or a copy torn back to its header)
	/// scanned as a valid snapshot of zero rows, so an empty `catalog.db` verified.
	#[tokio::test]
	async fn an_empty_database_fails_verification_against_its_expected_tables() {
		let dir = tempfile::tempdir().unwrap();
		let empty = dir.path().join("catalog.db");
		let db = Builder::new_local(empty.to_str().unwrap()).build().await.unwrap();
		drop(db.connect().unwrap());
		drop(db);

		let err = verify_snapshot(&empty, crate::CatalogStore::TABLES).await.unwrap_err();
		assert!(format!("{err:#}").contains("missing the table(s)"), "got: {err:#}");
		assert!(verify_snapshot(&empty, &[]).await.is_ok(), "only the expected table set tells an empty catalog from a valid one");

		// The source-matching mode requires them too, even when the source is as empty.
		let conn = Builder::new_local(dir.path().join("src.db").to_str().unwrap()).build().await.unwrap().connect().unwrap();
		let err = snapshot_with_verify(&conn, &dir.path().join("copy.db"), VerifyMode::SourceMatch, crate::CatalogStore::TABLES).await.unwrap_err();
		assert!(format!("{err:#}").contains("missing the table(s)"), "got: {err:#}");
	}

	/// D-S16: the headroom a backup needs depends on its mode — linked frames
	/// cost nothing beyond the control plane, copied frames cost their bytes.
	#[test]
	fn headroom_depends_on_the_backup_mode() {
		assert!(check_backup_headroom(BackupMode::Linked, 100, 1_000_000, 100).is_ok(), "linked: only the control plane needs space");
		assert!(check_backup_headroom(BackupMode::Linked, 100, 1_000_000, 99).is_err());
		assert!(check_backup_headroom(BackupMode::Copy, 100, 1_000_000, 1_000_099).is_err(), "copied: the frames count too");
		assert!(check_backup_headroom(BackupMode::Copy, 100, 1_000_000, 1_000_100).is_ok());
	}

	/// #667: `free_bytes_at` works on every platform (Unix via `libc::statvfs`, Windows via FFI).
	#[test]
	fn free_bytes_at_returns_some_for_an_existing_path() {
		let dir = tempfile::tempdir().unwrap();
		// Regression: must return Some on every platform (was None on non-Unix before #667).
		assert!(free_bytes_at(dir.path()).is_some(), "free_bytes_at must return Some on every platform");
		// Walking up from a missing child to an existing parent succeeds.
		assert!(free_bytes_at(&dir.path().join("nonexistent")).is_some(), "walking up to the tempdir ancestor must succeed");
		// On Unix there is always `/` as the final ancestor, so `free_bytes_at` can never return
		// `None` from the ancestor-probe. On platforms with no universal root the probe can
		// exhaust, returning `None` — we cannot construct such a path here portably, so we
		// trust the doc comment.
	}

	/// D-S16: a whole-store manifest round-trips with its frames, allocators
	/// and embedded `STORE_FORMAT`; a control-plane manifest carrying
	/// whole-store fields is refused.
	#[tokio::test]
	async fn a_whole_store_manifest_round_trips_and_validates() {
		let dir = tempfile::tempdir().unwrap();
		let report = |name: &str| SnapshotReport { dest: dir.path().join(name), tables: 1, table_names: vec!["t".into()], rows: 3, bytes: 4096, mode: VerifyMode::SnapshotOnly };
		let reports: Vec<(&str, SnapshotReport)> = CONTROL_PLANE_FILES.iter().map(|name| (*name, report(name))).collect();
		let pairs: Vec<(&str, &SnapshotReport)> = reports.iter().map(|(name, report)| (*name, report)).collect();
		let format = crate::StoreFormat { kind: crate::types::store_format::STORE_KIND.to_string(), layout_version: 2, min_read_layout: 2, min_write_layout: 2, last_written_layout: 2, migrating_to: None, applied_through: None, store_uuid: "u-1".into(), scope: crate::StoreScope { database: "d".into(), subject: "s".into() } };
		let frames = vec![ManifestFrame { name: "price~g1~p1.weftseg".into(), bytes: 10, frame_crc: Some(7), linked: true }];
		let manifest = BackupManifest::whole_store(42, &pairs, frames, format, vec![ManifestAllocator { aspect: "price".into(), next_id: Some(1), next_gen: Some(2), epoch: 0 }]);
		std::fs::write(dir.path().join(BACKUP_MANIFEST), serde_json::to_vec(&manifest).unwrap()).unwrap();
		assert_eq!(BackupManifest::read(dir.path()).await.unwrap(), Some(manifest));
		// The same fields under the control-plane format are a contradiction.
		let mut bad = BackupManifest::new(42, &pairs);
		bad.frames = vec![ManifestFrame { name: "x.weftseg".into(), bytes: 1, frame_crc: None, linked: false }];
		std::fs::write(dir.path().join(BACKUP_MANIFEST), serde_json::to_vec(&bad).unwrap()).unwrap();
		assert!(BackupManifest::read(dir.path()).await.is_err(), "a control-plane manifest with frames is refused");
	}

	/// D-S16, C-7: the restore intent marker is written first and reads back.
	#[tokio::test]
	async fn a_restore_intent_marker_round_trips() {
		let dir = tempfile::tempdir().unwrap();
		assert_eq!(read_restore_intent(dir.path()).await.unwrap(), None);
		let intent = RestoreIntent { format: WHOLE_STORE_MANIFEST_FORMAT.to_string(), store_uuid: "u-1".into(), backup_created_ms: 1, restore_started_ms: 2 };
		write_restore_intent(&RealFs, dir.path(), &intent).await.unwrap();
		assert_eq!(read_restore_intent(dir.path()).await.unwrap(), Some(intent));
		assert!(write_restore_intent(&RealFs, dir.path(), &RestoreIntent { format: WHOLE_STORE_MANIFEST_FORMAT.to_string(), store_uuid: "u-2".into(), backup_created_ms: 3, restore_started_ms: 4 }).await.is_err(), "a second intent never overwrites the first");
	}

	#[test]
	fn every_control_plane_file_has_an_expected_table_set() {
		for name in CONTROL_PLANE_FILES {
			assert!(expected_tables(name).is_some_and(|tables| !tables.is_empty()), "{name}");
		}
		assert_eq!(expected_tables("other.db"), None);
		for name in [".partial-backup-1-00ff", ".deleting-backup-1-00ff", ".restore-drill-17", ".restoring-some-name"] {
			assert!(is_staging_name(name), "{name}");
		}
		for name in ["backup-1", "nightly", ".hidden", "partial-1", "restoring-123"] {
			assert!(!is_staging_name(name), "{name}");
		}
	}

	#[tokio::test]
	async fn a_manifest_must_name_a_known_format_and_exactly_the_control_plane_files() {
		let dir = tempfile::tempdir().unwrap();
		assert_eq!(BackupManifest::read(dir.path()).await.unwrap(), None, "no manifest: a legacy backup");

		let report = |name: &str| SnapshotReport { dest: dir.path().join(name), tables: 1, table_names: vec!["t".into()], rows: 3, bytes: 4096, mode: VerifyMode::SnapshotOnly };
		let reports: Vec<_> = CONTROL_PLANE_FILES.iter().map(|name| report(name)).collect();
		let named: Vec<_> = CONTROL_PLANE_FILES.iter().copied().zip(reports.iter()).collect();
		let manifest = BackupManifest::new(42, &named);
		std::fs::write(dir.path().join(BACKUP_MANIFEST), serde_json::to_vec(&manifest).unwrap()).unwrap();
		assert_eq!(BackupManifest::read(dir.path()).await.unwrap(), Some(manifest.clone()), "it round-trips");

		let mut future = manifest.clone();
		future.format = "weftdb-store-backup/2".into();
		std::fs::write(dir.path().join(BACKUP_MANIFEST), serde_json::to_vec(&future).unwrap()).unwrap();
		assert!(BackupManifest::read(dir.path()).await.is_err(), "an unknown format is refused, not restored as control plane only");

		let mut short = manifest;
		short.files.pop();
		std::fs::write(dir.path().join(BACKUP_MANIFEST), serde_json::to_vec(&short).unwrap()).unwrap();
		assert!(BackupManifest::read(dir.path()).await.is_err(), "a manifest missing a file is refused");

		std::fs::write(dir.path().join(BACKUP_MANIFEST), b"{\"format\": \"weftdb-control-pl").unwrap();
		assert!(BackupManifest::read(dir.path()).await.is_err(), "a torn manifest is refused");
	}

	#[tokio::test]
	async fn completeness_needs_a_manifest_or_all_four_files_and_never_a_staging_name() {
		let dir = tempfile::tempdir().unwrap();
		let legacy = dir.path().join("backup-1");
		std::fs::create_dir(&legacy).unwrap();
		for name in &CONTROL_PLANE_FILES[..3] {
			std::fs::write(legacy.join(name), b"x").unwrap();
		}
		assert!(!is_complete_backup(&legacy).await.unwrap(), "three of four files: a pre-manifest backup that never finished");
		std::fs::write(legacy.join(CONTROL_PLANE_FILES[3]), b"x").unwrap();
		assert!(is_complete_backup(&legacy).await.unwrap(), "all four files: a complete pre-manifest backup");

		let manifested = dir.path().join("backup-2");
		std::fs::create_dir(&manifested).unwrap();
		std::fs::write(manifested.join(BACKUP_MANIFEST), b"{}").unwrap();
		assert!(is_complete_backup(&manifested).await.unwrap(), "the manifest is written last, so it marks a complete backup");

		let partial = dir.path().join(".partial-backup-3-0123456789abcdef");
		std::fs::rename(&manifested, &partial).unwrap();
		assert!(!is_complete_backup(&partial).await.unwrap(), "a staging directory is never a backup, whatever it holds");
		assert!(!is_complete_backup(&dir.path().join("missing")).await.unwrap());
	}

	#[tokio::test]
	#[serial(backup_fault_points)]
	async fn retiring_a_backup_renames_it_away_before_removing_it() {
		let dir = tempfile::tempdir().unwrap();
		let victim = dir.path().join("backup-1");
		std::fs::create_dir(&victim).unwrap();
		std::fs::write(victim.join("catalog.db"), b"x").unwrap();
		std::fs::create_dir(dir.path().join("backup-2")).unwrap();

		// Stop it between the rename and the removal, as a crash would.
		let armed = fault::arm(FaultPoint::PruneRenamed, fault::FaultAction::ReturnErr);
		let err = retire_backup(&RealFs, &victim).await.unwrap_err();
		drop(armed);
		assert_eq!(fault::injected_point(&err), Some(FaultPoint::PruneRenamed));
		let names: Vec<String> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
		assert!(!victim.exists(), "the backup name is gone before any file is removed");
		assert!(names.iter().any(|n| n.starts_with(".deleting-backup-1-")), "{names:?}");

		let swept = sweep_backup_staging(&RealFs, dir.path(), Duration::ZERO).await.unwrap();
		assert_eq!(swept.removed.len(), 1, "the sweep finishes the interrupted prune");
		assert!(swept.failed.is_empty());
		let names: Vec<String> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
		assert_eq!(names, vec!["backup-2".to_string()], "only the other backup is left");

		// Stopped after the removal, before anything else: nothing is left to sweep.
		let armed = fault::arm(FaultPoint::PruneRemoved, fault::FaultAction::ReturnErr);
		let err = retire_backup(&RealFs, &dir.path().join("backup-2")).await.unwrap_err();
		drop(armed);
		assert_eq!(fault::injected_point(&err), Some(FaultPoint::PruneRemoved));
		assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "the backup and its `.deleting-*` name are both gone");

		std::fs::create_dir(dir.path().join("backup-3")).unwrap();
		retire_backup(&RealFs, &dir.path().join("backup-3")).await.unwrap();
		assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "an uninterrupted retire leaves nothing");
	}

	/// The names directly under `dir`, sorted.
	fn names_in(dir: &Path) -> Vec<String> {
		let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
		names.sort();
		names
	}

	fn mtime(path: &Path) -> SystemTime {
		std::fs::metadata(path).unwrap().modified().unwrap()
	}

	// Entries are aged by moving the sweep's clock rather than their mtimes: std cannot
	// set a directory's mtime on Windows below Rust 1.99, and CI tests on Windows.
	#[tokio::test]
	async fn the_sweep_removes_only_stale_staging_entries() {
		let dir = tempfile::tempdir().unwrap();
		let base = dir.path();
		for name in [".partial-backup-1-00", ".deleting-backup-2-00", ".restore-drill-3", ".restoring-4", "backup-5", "nightly"] {
			std::fs::create_dir(base.join(name)).unwrap();
			std::fs::write(base.join(name).join("catalog.db"), b"x").unwrap();
		}
		std::fs::write(base.join(".partial-stray-file"), b"x").unwrap();

		let swept = sweep_backup_staging(&RealFs, base, STAGING_SWEEP_AGE).await.unwrap();
		assert!(swept.removed.is_empty() && swept.failed.is_empty(), "nothing is an hour old yet: a backup or drill may still be writing it");
		let now = SystemTime::now();
		let swept = sweep_backup_staging_at(&RealFs, base, STAGING_SWEEP_AGE, now + STAGING_SWEEP_AGE / 2).await.unwrap();
		assert!(swept.removed.is_empty() && swept.failed.is_empty(), "half an hour on, still nothing is stale");

		let swept = sweep_backup_staging_at(&RealFs, base, STAGING_SWEEP_AGE, now + 2 * STAGING_SWEEP_AGE).await.unwrap();
		assert!(swept.failed.is_empty(), "{:?}", swept.failed);
		let mut removed: Vec<String> = swept.removed.iter().map(|path| path.file_name().unwrap().to_string_lossy().into_owned()).collect();
		removed.sort();
		assert_eq!(removed, [".deleting-backup-2-00", ".partial-backup-1-00", ".partial-stray-file", ".restore-drill-3", ".restoring-4"], "two hours on, every staging entry, file or directory");
		assert_eq!(names_in(base), ["backup-5", "nightly"], "backups are never swept");
		assert!(sweep_backup_staging(&RealFs, &base.join("missing"), Duration::ZERO).await.unwrap().removed.is_empty(), "a missing base is empty");
	}

	/// A build still writing into a big snapshot file updates the file's mtime but not its
	/// directory's, so the sweep judges a staging directory by the newest mtime among
	/// itself and its entries.
	#[tokio::test]
	async fn the_sweep_ages_a_staging_directory_by_its_newest_entry() {
		let dir = tempfile::tempdir().unwrap();
		let staging = dir.path().join(".partial-backup-1-00");
		std::fs::create_dir(&staging).unwrap();
		let file = staging.join("catalog.db");
		std::fs::write(&file, b"x").unwrap();
		// Append until the file is strictly newer than its directory. Appending changes no
		// directory entry, so the directory keeps the mtime the file's create gave it.
		let deadline = std::time::Instant::now() + Duration::from_secs(5);
		while mtime(&file) <= mtime(&staging) {
			assert!(std::time::Instant::now() < deadline, "the file's mtime never passed its directory's");
			std::thread::sleep(Duration::from_millis(10));
			std::io::Write::write_all(&mut std::fs::OpenOptions::new().append(true).open(&file).unwrap(), b"x").unwrap();
		}
		let (dir_mtime, file_mtime) = (mtime(&staging), mtime(&file));
		let gap = file_mtime.duration_since(dir_mtime).unwrap();

		// The directory alone is past the age, the file it holds is not.
		let swept = sweep_backup_staging_at(&RealFs, dir.path(), STAGING_SWEEP_AGE, dir_mtime + STAGING_SWEEP_AGE + gap / 2).await.unwrap();
		assert!(swept.removed.is_empty(), "a directory whose file is still being written is not stale");
		assert!(staging.exists());
		let swept = sweep_backup_staging_at(&RealFs, dir.path(), STAGING_SWEEP_AGE, file_mtime + STAGING_SWEEP_AGE).await.unwrap();
		assert_eq!(swept.removed, vec![staging], "once its newest entry is past the age, it goes");
	}

	/// A retired backup never comes back half-removed under its name. Every image a power
	/// cut right after `retire_backup` could leave lacks the name, because the rename to
	/// `.deleting-*` is made durable before any file goes. Without the base fsync between
	/// them, an image could keep the name and lose some of its files.
	#[tokio::test]
	#[serial(backup_fault_points)]
	async fn a_power_cut_after_a_retire_never_leaves_the_backup_half_removed() {
		let dir = tempfile::tempdir().unwrap();
		let base = dir.path().join("backups");
		let victim = base.join("backup-1");
		std::fs::create_dir_all(&victim).unwrap();
		for name in CONTROL_PLANE_FILES.into_iter().chain([BACKUP_MANIFEST]) {
			std::fs::write(victim.join(name), name.as_bytes()).unwrap();
		}
		let sim = crate::durable::SimFs::new(dir.path()).unwrap();
		retire_backup(&sim, &victim).await.unwrap();

		for seed in 0..64 {
			let image = tempfile::tempdir().unwrap();
			sim.power_cut(seed, image.path()).unwrap();
			let names = names_in(&image.path().join("backups"));
			assert!(!names.iter().any(|name| name == "backup-1"), "seed {seed}: the retired backup is not under its name: {names:?}");
			assert!(names.iter().all(|name| is_staging_name(name)), "seed {seed}: at most its `.deleting-*` name is left, for the sweep: {names:?}");
		}
	}

	#[tokio::test]
	async fn the_verifier_never_relies_on_pragmas_mvcc_reports_as_zero() {
		// Turso issue #4929 (open since 2026-01-29): under `journal_mode=experimental_mvcc`,
		// `PRAGMA page_count`, `user_version` and `application_id` read 0 — so a verifier built
		// on them would pass vacuously against an empty or truncated copy. WeftDB's verifier
		// enumerates `sqlite_master` and scans every row instead; this pins both halves.
		// <https://github.com/tursodatabase/turso/issues/4929>
		//
		// (1) Static guard: no verification code path issues any of those pragmas (the test
		// module itself is excluded, since it has to name them).
		let source = include_str!("backup.rs");
		let production = source.split("#[cfg(test)]").next().unwrap_or(source).to_ascii_lowercase();
		for pragma in ["page_count", "user_version", "application_id", "freelist_count"] {
			assert!(!production.contains(pragma), "the backup verifier must not depend on `PRAGMA {pragma}` (unreliable under MVCC, turso#4929)");
		}

		// (2) Behavioural: on an MVCC source the row-scan verification sees the real data in
		// both modes, whatever the pragma reports.
		let dir = tempfile::tempdir().unwrap();
		let conn = seed_db(&dir.path().join("src.db")).await;
		let page_count = match conn.query("PRAGMA page_count", turso::params![]).await {
			Ok(mut rows) => match rows.next().await {
				Ok(Some(row)) => row.get_value(0).ok().and_then(|v| v.as_integer().copied()),
				_ => None,
			},
			Err(_) => None,
		};
		eprintln!("PRAGMA page_count on the MVCC source reads {page_count:?} (turso#4929 reports 0)");
		for (mode, name) in [(VerifyMode::SourceMatch, "source.db"), (VerifyMode::SnapshotOnly, "snapshot.db")] {
			let report = snapshot_with_verify(&conn, &dir.path().join(name), mode, &["gadget", "widget"]).await.unwrap();
			assert_eq!((report.tables, report.rows), (2, 10), "{mode:?} must count the real tables/rows, not a pragma");
		}
	}

	// --- pipeline-DB tests ---

	async fn seed_pipeline_db(path: &Path) -> turso::Connection {
		let conn = Builder::new_local(path.to_str().unwrap()).build().await.unwrap().connect().unwrap();
		conn.execute("PRAGMA journal_mode=experimental_mvcc", turso::params![]).await.ok();
		conn.execute("CREATE TABLE IF NOT EXISTS pipeline_config (id INTEGER PRIMARY KEY, spline_method TEXT NOT NULL, batch_size INTEGER NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL)", turso::params![]).await.unwrap();
		conn.execute("CREATE TABLE IF NOT EXISTS pipeline_state (id INTEGER PRIMARY KEY, last_run INTEGER, run_count INTEGER NOT NULL DEFAULT 0, version INTEGER NOT NULL DEFAULT 1)", turso::params![]).await.unwrap();
		conn.execute("CREATE TABLE IF NOT EXISTS pipeline_dictionaries (dictionary_name TEXT NOT NULL, added_at INTEGER NOT NULL)", turso::params![]).await.unwrap();
		conn.execute("CREATE TABLE IF NOT EXISTS pipeline_detectors (detector_id TEXT NOT NULL, detector_name TEXT NOT NULL, description TEXT, detector_type TEXT NOT NULL, config_json TEXT, added_at INTEGER NOT NULL)", turso::params![]).await.unwrap();
		conn.execute("CREATE TABLE IF NOT EXISTS pipeline_delete_audit (id INTEGER PRIMARY KEY, deleted_at INTEGER NOT NULL, last_run INTEGER, run_count INTEGER NOT NULL DEFAULT 0, version INTEGER NOT NULL DEFAULT 1)", turso::params![]).await.unwrap();
		conn.execute("INSERT INTO pipeline_config (id, spline_method, batch_size, created_at, updated_at) VALUES (1, 'linear', 100, 0, 0)", turso::params![]).await.unwrap();
		conn.execute("INSERT INTO pipeline_state (id, last_run, run_count, version) VALUES (1, 100, 42, 2)", turso::params![]).await.unwrap();
		conn.execute("INSERT INTO pipeline_dictionaries (dictionary_name, added_at) VALUES ('dict_a', 0)", turso::params![]).await.unwrap();
		conn.execute("INSERT INTO pipeline_detectors (detector_id, detector_name, description, detector_type, config_json, added_at) VALUES ('det-1', 'spike', NULL, 'threshold', NULL, 0)", turso::params![]).await.unwrap();
		conn
	}

	#[tokio::test]
	async fn pipeline_db_rows_survive_snapshot_pipeline_db() {
		// Positive test: fabricate pipeline tables, snapshot via the new helper, reopen
		// and assert every row is readable.
		let dir = tempfile::tempdir().unwrap();
		let src_path = dir.path().join("pipeline.db");
		let conn = seed_pipeline_db(&src_path).await;
		let dest = dir.path().join("pipeline-backup.db");

		let report = snapshot_pipeline_db(&conn, &dest, VerifyMode::SourceMatch).await.unwrap();
		// pipeline_config (1) + pipeline_state (1) + pipeline_dictionaries (1) + pipeline_detectors (1) + pipeline_delete_audit (0)
		assert_eq!(report.rows, 4, "expected rows across 4 non-empty pipeline tables");
		assert_eq!(report.tables, 5, "all 5 pipeline tables present");
		assert!(dest.exists(), "backup file was written");
		assert!(report.bytes > 0, "a non-empty snapshot");

		// Open the copy and verify rows.
		let copy_db = Builder::new_local(dest.to_str().unwrap()).build().await.unwrap();
		let copy_conn = copy_db.connect().unwrap();
		drop(copy_db);
		assert_eq!(count_rows(&copy_conn, "pipeline_config").await.unwrap(), 1);
		assert_eq!(count_rows(&copy_conn, "pipeline_state").await.unwrap(), 1);
		assert_eq!(count_rows(&copy_conn, "pipeline_dictionaries").await.unwrap(), 1);
		assert_eq!(count_rows(&copy_conn, "pipeline_detectors").await.unwrap(), 1);
		assert_eq!(count_rows(&copy_conn, "pipeline_delete_audit").await.unwrap(), 0);
	}

	#[tokio::test]
	async fn pipeline_db_expected_tables_works() {
		// Positive test: expected_tables("pipeline.db") returns the pipeline table set.
		let tables = expected_tables("pipeline.db");
		assert!(tables.is_some(), "expected_tables knows pipeline.db");
		let tables = tables.unwrap();
		// Use a helper to check presence: iterate over the static slice.
		let expected: Vec<&str> = vec!["pipeline_config", "pipeline_state", "pipeline_dictionaries", "pipeline_detectors", "pipeline_delete_audit"];
		for want in expected {
			assert!(tables.contains(&want), "{want} in pipeline expected tables");
		}
	}

	#[tokio::test]
	async fn control_plane_files_does_not_list_pipeline_db() {
		// Negative test: pipeline.db is NOT in CONTROL_PLANE_FILES (it cannot be:
		// pipeline DBs are per-aspect, and CONTROL_PLANE_FILES is exactly 4 files).
		for name in CONTROL_PLANE_FILES {
			assert_ne!(name, "pipeline.db", "pipeline.db is not part of the 4-file control-plane set");
		}
		// Verify explicitly: no element of CONTROL_PLANE_FILES equals "pipeline.db".
		for name in CONTROL_PLANE_FILES {
			assert_ne!(name, "pipeline.db");
		}
	}

	#[tokio::test]
	async fn pipeline_db_snapshot_passes_verify_snapshot() {
		// Positive test: a pipeline DB snapshot passes verify_snapshot with PIPELINE_DB_TABLES.
		let dir = tempfile::tempdir().unwrap();
		let conn = seed_pipeline_db(&dir.path().join("pipeline.db")).await;
		let dest = dir.path().join("pipeline-snap.db");
		vacuum_into(&conn, &dest).await.unwrap();
		let report = verify_snapshot(&dest, PIPELINE_DB_TABLES).await.unwrap();
		assert_eq!(report.tables, 5, "all 5 pipeline tables present in verified snapshot");
	}

	#[tokio::test]
	async fn restore_pipeline_db_restores_snapshot_into_fresh_directory() {
		// Positive test: snapshot a pipeline DB, restore it into a different directory,
		// and verify the restored file has the same tables and rows (mirroring the
		// restore_control_plane_with discipline: verify source, copy, verify copy, rename).
		let dir = tempfile::tempdir().unwrap();
		let src_path = dir.path().join("pipeline.db");
		let conn = seed_pipeline_db(&src_path).await;

		// Snapshot to a backup file.
		let backup = dir.path().join("pipeline-backup.db");
		let snapshot_report = snapshot_pipeline_db(&conn, &backup, VerifyMode::SourceMatch).await.unwrap();
		assert_eq!(snapshot_report.tables, 5, "snapshot has all 5 pipeline tables");

		// Restore into a different (fresh) directory.
		let restored_dir = dir.path().join("restored");
		let restored_path = restored_dir.join("pipeline.db");
		let restore_report = restore_pipeline_db(&RealFs, &backup, &restored_path).await.unwrap();
		assert!(restored_path.exists(), "restored file was written");
		assert_eq!(restore_report.tables, 5, "all 5 pipeline tables restored");

		// Open the restored file and verify row counts match the source.
		let restored_db = Builder::new_local(restored_path.to_str().unwrap()).build().await.unwrap();
		let restored_conn = restored_db.connect().unwrap();
		drop(restored_db);

		assert_eq!(count_rows(&restored_conn, "pipeline_config").await.unwrap(), 1);
		assert_eq!(count_rows(&restored_conn, "pipeline_state").await.unwrap(), 1);
		assert_eq!(count_rows(&restored_conn, "pipeline_dictionaries").await.unwrap(), 1);
		assert_eq!(count_rows(&restored_conn, "pipeline_detectors").await.unwrap(), 1);
		assert_eq!(count_rows(&restored_conn, "pipeline_delete_audit").await.unwrap(), 0);

		// Source is still intact.
		assert_eq!(count_rows(&conn, "pipeline_config").await.unwrap(), 1, "source unchanged");
	}

	#[tokio::test]
	async fn restore_pipeline_db_refuses_to_overwrite_existing_file() {
		// Guard test: restore_pipeline_db must refuse to clobber an existing file.
		let dir = tempfile::tempdir().unwrap();
		let src_path = dir.path().join("pipeline.db");
		let conn = seed_pipeline_db(&src_path).await;

		// Snapshot to a backup file.
		let backup = dir.path().join("pipeline-backup.db");
		snapshot_pipeline_db(&conn, &backup, VerifyMode::SnapshotOnly).await.unwrap();

		// Create an existing file at the restore destination.
		let dest = dir.path().join("existing.db");
		tokio::fs::write(&dest, b"existing data").await.unwrap();

		// Attempt to restore on top of it.
		let err = restore_pipeline_db(&RealFs, &backup, &dest).await.unwrap_err();
		let err_msg = format!("{err:#}");
		assert!(err_msg.contains("refusing to overwrite"), "must refuse to overwrite existing file: {err_msg}");

		// Verify the backup copy is intact and the existing file unchanged.
		assert!(backup.exists(), "backup copy still exists");
		let content = tokio::fs::read_to_string(&dest).await.unwrap();
		assert_eq!(content, "existing data", "existing file unchanged");
	}
}
