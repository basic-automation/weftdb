//! One-time rewrite of a bloated, unindexed `correlations.db`.
//!
//! Before 0.4.0 an aspect's correlation step could insert a new copy of a (pattern, event)
//! correlation on every run, each with its own copy of the pattern's occurrences. The fanctl
//! store this was found on had 13.0M correlations for 401k distinct pairs and 95.3M copied
//! occurrence rows in one 42.7 GB file, with no index on either table.
//!
//! 0.4.0 indexes those tables and cleans duplicates up in place, and neither survives a file
//! like that: Turso builds an index on an MVCC database, and runs a delete, as row versions
//! held in memory until the transaction commits, so the first open of that file grew to over
//! 32 GB without finishing. Nothing committed, so every later open started it again.
//!
//! So a correlations file that is large and has no index is rewritten before it is opened:
//! one streaming pass per table into a new file in WAL mode, which keeps one correlation per
//! (pattern, event) chosen as the correlation step's `keep_best_copy` chooses (the copy with the
//! most signal types with an error rate, the first on a tie) and only the error-rate and occurrence rows of the
//! correlations kept. The new file has its indexes from the start, so they grow row by row
//! on disk instead of being built in memory. Copied occurrences of kept correlations stay; the
//! usual retirement (`Database::retire_correlation_occurrences`) then removes them through the
//! index, in small transactions.
//!
//! Memory is bounded by the distinct pairs, the ids of the correlations kept and the ids with
//! error-rate rows, never by the rows themselves. The swap survives a crash at any point: the
//! new file is only renamed to `<db>.compacted` once it is complete and checkpointed, and an
//! open that finds `<db>.compacted` finishes the swap before anything else.

use std::{
	collections::{HashMap, HashSet}, path::{Path, PathBuf}, sync::{Arc, LazyLock, Mutex, PoisonError}, time::Instant
};

use anyhow::{Context, Result};

/// A correlations file at least this large (with its `-log` and `-wal`) and without an index
/// is rewritten before it is opened. Smaller files are indexed in place by the usual DDL:
/// Turso's in-memory index build of a file this size stays in the hundreds of megabytes.
pub const COMPACT_MIN_BYTES: u64 = 64 * 1024 * 1024;

/// The indexes every correlations file carries. `aspect.rs` creates them when it wireframes a
/// file, and a rewritten file gets them before its first row.
pub const CORRELATION_INDEXES: [(&str, &str); 3] = [("idx_correlations_id", "CREATE INDEX IF NOT EXISTS idx_correlations_id ON correlations(id)"), ("idx_correlation_error_rates_correlation", "CREATE INDEX IF NOT EXISTS idx_correlation_error_rates_correlation ON correlation_error_rates(correlation_id)"), ("idx_correlation_occurrences_correlation", "CREATE INDEX IF NOT EXISTS idx_correlation_occurrences_correlation ON correlation_occurrences(correlation_id, occurrence_index)")];

/// Rows written per transaction of the new file.
const COMMIT_EVERY: usize = 50_000;

/// Sidecars Turso keeps next to a database file.
const SIDECARS: [&str; 3] = ["-log", "-wal", "-shm"];

/// What a rewrite did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CompactReport {
	pub correlations_read: u64,
	pub correlations_kept: u64,
	pub error_rates_kept: u64,
	pub occurrences_read: u64,
	pub occurrences_kept: u64,
	pub bytes_before: u64,
	pub bytes_after: u64,
}

/// One lock per file, so two opens of the same aspect never rewrite it together and the
/// second waits for the first's result.
static LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn lock_for(path: &str) -> Arc<tokio::sync::Mutex<()>> {
	LOCKS.lock().unwrap_or_else(PoisonError::into_inner).entry(path.to_string()).or_default().clone()
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
	let mut name = path.as_os_str().to_owned();
	name.push(suffix);
	PathBuf::from(name)
}

/// The file and its sidecars, in bytes.
fn on_disk_bytes(path: &Path) -> u64 {
	std::iter::once(path.to_path_buf()).chain(SIDECARS.iter().map(|s| with_suffix(path, s))).filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum()
}

fn remove_if_present(path: &Path) -> Result<()> {
	match std::fs::remove_file(path) {
		Ok(()) => Ok(()),
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
		Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
	}
}

fn sync_dir(path: &Path) {
	if let Some(dir) = path.parent() {
		if let Ok(dir) = std::fs::File::open(dir) {
			let _ = dir.sync_all();
		}
	}
}

/// Rewrite `db_path` if it is a bloated, unindexed correlations file (see the module docs), and
/// finish a swap an earlier process left half done. The caller holds the lock [`lock_for`] returns for `db_path`
/// and has checked that the file is not open in this process: an open file is never touched.
///
/// A rewrite that fails leaves the old file as it was and records why in
/// `<db>.compact-failed`. While that record names the file's current size, later opens fail
/// at once with that error instead of spending hours on the same pass again (or indexing the
/// file in place, which is what runs out of memory). Deleting the record retries.
///
/// # Errors
/// When the rewrite fails now or failed before (see above), or a finished rewrite cannot be
/// swapped in.
pub async fn compact_if_bloated(db_path: &str) -> Result<Option<CompactReport>> {
	let path = Path::new(db_path);
	finish_swap(path)?;
	if !path.exists() {
		return Ok(None);
	}
	let bytes = on_disk_bytes(path);
	if bytes < COMPACT_MIN_BYTES {
		return Ok(None);
	}
	let failed = with_suffix(path, ".compact-failed");
	if let Ok(record) = std::fs::read_to_string(&failed) {
		let main_bytes = std::fs::metadata(path).map_or(0, |m| m.len());
		if record.lines().next() == Some(main_bytes.to_string().as_str()) {
			anyhow::bail!("rewriting {db_path} failed before and the file has not changed since; delete {} to try again. The recorded error: {}", failed.display(), record.lines().skip(1).collect::<Vec<_>>().join(" "));
		}
		remove_if_present(&failed)?;
	}
	if has_correlation_index(db_path).await? {
		return Ok(None);
	}
	tracing::warn!(path = db_path, bytes, "Rewriting an unindexed correlations database before its first open (one time; see weftdb UPGRADING.md)");
	match rewrite(path).await {
		Ok(report) => {
			tracing::warn!(path = db_path, ?report, "Rewrote the correlations database");
			Ok(Some(report))
		}
		Err(e) => {
			// The half-written file is removed now, not left for the next open.
			let _ = finish_swap(path);
			let main_bytes = std::fs::metadata(path).map_or(0, |m| m.len());
			let _ = std::fs::write(&failed, format!("{main_bytes}\n{e:#}\n"));
			Err(e.context(format!("rewriting the bloated correlations database {db_path}")))
		}
	}
}

/// Complete a rewrite whose new file is ready (`<db>.compacted`): drop the old file's
/// sidecars, which describe the old file only, then rename the new file over it. Each step can
/// run again, so a crash anywhere in here is finished by the next open. A `<db>.compacting`
/// file was never finished and is removed.
fn finish_swap(path: &Path) -> Result<()> {
	let compacting = with_suffix(path, ".compacting");
	for p in std::iter::once(compacting.clone()).chain(SIDECARS.iter().map(|s| with_suffix(&compacting, s))) {
		remove_if_present(&p)?;
	}
	let compacted = with_suffix(path, ".compacted");
	if !compacted.exists() {
		return Ok(());
	}
	for suffix in SIDECARS {
		remove_if_present(&with_suffix(path, suffix))?;
	}
	std::fs::rename(&compacted, path).with_context(|| format!("renaming {} over {}", compacted.display(), path.display()))?;
	sync_dir(path);
	Ok(())
}

/// Opens `path` the way the rest of WeftDB does (MVCC), so rows still in its `-log` are read.
async fn open_mvcc(path: &str) -> Result<(turso::Database, turso::Connection)> {
	let db = turso::Builder::new_local(path).build().await.with_context(|| format!("opening {path}"))?;
	let conn = db.connect()?;
	conn.execute("PRAGMA journal_mode=experimental_mvcc", ()).await.ok();
	conn.execute("PRAGMA cache_size=-2048", ()).await.ok();
	Ok((db, conn))
}

async fn has_correlation_index(path: &str) -> Result<bool> {
	let (db, conn) = open_mvcc(path).await?;
	let mut rows = conn.query("SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = 'idx_correlations_id'", ()).await?;
	let found = rows.next().await?.is_some();
	drop(rows);
	drop(conn);
	drop(db);
	Ok(found)
}

/// The `CREATE TABLE` statement and column names of each table the old file has.
async fn table_shapes(conn: &turso::Connection) -> Result<HashMap<String, (String, Vec<String>)>> {
	let mut shapes = HashMap::new();
	for table in ["correlations", "correlation_error_rates", "correlation_occurrences"] {
		let mut rows = conn.query("SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?", [table]).await?;
		let Some(row) = rows.next().await? else { continue };
		let Some(sql) = row.get_value(0)?.as_text().cloned() else { continue };
		drop(rows);
		let mut columns = Vec::new();
		let mut rows = conn.query(format!("PRAGMA table_info({table})"), ()).await?;
		while let Some(row) = rows.next().await? {
			if let Some(name) = row.get_value(1)?.as_text() {
				columns.push(name.clone());
			}
		}
		shapes.insert(table.to_string(), (sql, columns));
	}
	Ok(shapes)
}

fn column(columns: &[String], name: &str) -> Result<usize> {
	columns.iter().position(|c| c == name).with_context(|| format!("correlations table has no {name} column"))
}

fn text(row: &turso::Row, index: usize) -> Option<String> {
	row.get_value(index).ok().and_then(|v| v.as_text().cloned())
}

/// Copies the rows `keep` accepts from `table` of `from` into `to`, committing every
/// [`COMMIT_EVERY`] rows. Returns (rows read, rows kept).
async fn copy_rows(from: &turso::Connection, to: &turso::Connection, table: &str, width: usize, mut keep: impl FnMut(&turso::Row) -> bool) -> Result<(u64, u64)> {
	let placeholders = vec!["?"; width].join(", ");
	let mut insert = to.prepare(format!("INSERT INTO {table} VALUES ({placeholders})")).await?;
	let mut rows = from.query(format!("SELECT * FROM {table}"), ()).await?;
	let (mut read, mut kept, mut pending) = (0u64, 0u64, 0usize);
	let started = Instant::now();
	to.execute("BEGIN", ()).await?;
	while let Some(row) = rows.next().await? {
		read += 1;
		if read % 10_000_000 == 0 {
			tracing::info!(table, read, kept, elapsed = ?started.elapsed(), "Rewriting correlations database");
		}
		if !keep(&row) {
			continue;
		}
		let values = (0..width).map(|i| row.get_value(i)).collect::<turso::Result<Vec<turso::Value>>>()?;
		insert.execute(values).await?;
		insert.reset()?;
		kept += 1;
		pending += 1;
		if pending >= COMMIT_EVERY {
			to.execute("COMMIT", ()).await?;
			to.execute("BEGIN", ()).await?;
			pending = 0;
		}
	}
	to.execute("COMMIT", ()).await?;
	Ok((read, kept))
}

async fn rewrite(path: &Path) -> Result<CompactReport> {
	let mut report = CompactReport { bytes_before: on_disk_bytes(path), ..CompactReport::default() };
	let old_path = path.to_str().context("correlations path is not UTF-8")?;
	let (old_db, old) = open_mvcc(old_path).await?;
	let shapes = table_shapes(&old).await?;
	let Some((_, corr_columns)) = shapes.get("correlations") else {
		anyhow::bail!("{old_path} has no correlations table");
	};
	let (id_col, pattern_col, event_col) = (column(corr_columns, "id")?, column(corr_columns, "pattern_id")?, column(corr_columns, "event_id")?);

	// The signal types each correlation has an error rate for, which decide the copy kept:
	// `keep_best_copy` keeps the copy whose `error_rate()` map, keyed by signal type, is largest.
	let mut rates: HashMap<String, HashSet<String>> = HashMap::new();
	if shapes.contains_key("correlation_error_rates") {
		let mut rows = old.query("SELECT correlation_id, signal_type FROM correlation_error_rates", ()).await?;
		while let Some(row) = rows.next().await? {
			if let (Some(id), Some(signal)) = (text(&row, 0), text(&row, 1)) {
				rates.entry(id).or_default().insert(signal);
			}
		}
	}

	// The copy kept for each (pattern, event): most error-rate rows, the first on a tie.
	let mut best: HashMap<(String, String), (String, u32)> = HashMap::new();
	{
		let mut rows = old.query(format!("SELECT {}, {}, {} FROM correlations", corr_columns[id_col], corr_columns[pattern_col], corr_columns[event_col]), ()).await?;
		while let Some(row) = rows.next().await? {
			report.correlations_read += 1;
			let (Some(id), Some(pattern), Some(event)) = (text(&row, 0), text(&row, 1), text(&row, 2)) else { continue };
			let count = rates.get(&id).map_or(0, |types| u32::try_from(types.len()).unwrap_or(u32::MAX));
			match best.entry((pattern, event)) {
				std::collections::hash_map::Entry::Vacant(slot) => {
					slot.insert((id, count));
				}
				std::collections::hash_map::Entry::Occupied(mut slot) => {
					if count > slot.get().1 {
						slot.insert((id, count));
					}
				}
			}
		}
	}
	drop(rates);
	let kept: HashSet<String> = best.into_values().map(|(id, _)| id).collect();

	let compacting = with_suffix(path, ".compacting");
	finish_swap(path)?; // clears any stale `.compacting`
	let new_path = compacting.to_str().context("correlations path is not UTF-8")?;
	let new_db = turso::Builder::new_local(new_path).build().await.with_context(|| format!("creating {new_path}"))?;
	let new = new_db.connect()?;
	new.execute("PRAGMA cache_size=-2048", ()).await.ok();
	for table in ["correlations", "correlation_error_rates", "correlation_occurrences"] {
		if let Some((sql, _)) = shapes.get(table) {
			new.execute(sql, ()).await.with_context(|| format!("creating {table} in {new_path}"))?;
		}
	}
	for (name, sql) in CORRELATION_INDEXES {
		let table_present = if name.contains("occurrences") {
			shapes.contains_key("correlation_occurrences")
		} else if name.contains("error_rates") {
			shapes.contains_key("correlation_error_rates")
		} else {
			true
		};
		if table_present {
			new.execute(sql, ()).await.with_context(|| format!("creating {name} in {new_path}"))?;
		}
	}

	let (_, kept_correlations) = copy_rows(&old, &new, "correlations", corr_columns.len(), |row| text(row, id_col).is_some_and(|id| kept.contains(&id))).await?;
	report.correlations_kept = kept_correlations;
	if let Some((_, columns)) = shapes.get("correlation_error_rates") {
		let at = column(columns, "correlation_id")?;
		report.error_rates_kept = copy_rows(&old, &new, "correlation_error_rates", columns.len(), |row| text(row, at).is_some_and(|id| kept.contains(&id))).await?.1;
	}
	if let Some((_, columns)) = shapes.get("correlation_occurrences") {
		let at = column(columns, "correlation_id")?;
		(report.occurrences_read, report.occurrences_kept) = copy_rows(&old, &new, "correlation_occurrences", columns.len(), |row| text(row, at).is_some_and(|id| kept.contains(&id))).await?;
	}
	drop(old);
	drop(old_db);

	// Everything into the main file, so `<db>.compacted` alone is the whole new database.
	let mut rows = new.query("PRAGMA wal_checkpoint(TRUNCATE)", ()).await?;
	while rows.next().await?.is_some() {}
	drop(rows);
	drop(new);
	drop(new_db);
	for suffix in SIDECARS {
		let sidecar = with_suffix(&compacting, suffix);
		if std::fs::metadata(&sidecar).is_ok_and(|m| m.len() > 0) {
			anyhow::bail!("{} still holds data after the checkpoint; leaving the old file in place", sidecar.display());
		}
		remove_if_present(&sidecar)?;
	}
	// A handle opened for writing: Windows will not flush one opened read-only.
	std::fs::OpenOptions::new().write(true).open(&compacting).and_then(|f| f.sync_all()).with_context(|| format!("syncing {}", compacting.display()))?;
	std::fs::rename(&compacting, with_suffix(path, ".compacted")).with_context(|| format!("renaming {} to .compacted", compacting.display()))?;
	sync_dir(path);
	finish_swap(path)?;
	report.bytes_after = on_disk_bytes(path);
	Ok(report)
}

#[cfg(test)]
mod tests {
	use super::*;

	async fn exec(conn: &turso::Connection, sql: &str) {
		conn.execute(sql, ()).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
	}

	async fn count(conn: &turso::Connection, sql: &str) -> i64 {
		let mut rows = conn.query(sql, ()).await.expect("query");
		let row = rows.next().await.expect("step").expect("a row");
		*row.get_value(0).expect("value").as_integer().expect("integer")
	}

	/// A correlations file shaped like a pre-0.4.0 one: three copies of pair A (the second has
	/// error rates for two signal types and the first two rows of one, so the second is kept), one copy of pair B, every copy with two
	/// occurrence rows, no indexes, written through MVCC as WeftDB writes it.
	async fn bloated(path: &str) {
		let (db, conn) = open_mvcc(path).await.expect("opens");
		exec(&conn, "CREATE TABLE correlations (id TEXT NOT NULL, dictionary_id TEXT NOT NULL, subject_id TEXT NOT NULL, aspect_id TEXT NOT NULL, pattern_id TEXT NOT NULL, event_id TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, average_distance_value TEXT, average_distance_units TEXT)").await;
		exec(&conn, "CREATE TABLE correlation_error_rates (id INTEGER PRIMARY KEY, correlation_id TEXT NOT NULL, signal_type TEXT NOT NULL, error_rate_value TEXT NOT NULL, error_rate_units TEXT NOT NULL)").await;
		exec(&conn, "CREATE TABLE correlation_occurrences (id INTEGER PRIMARY KEY, correlation_id TEXT NOT NULL, occurrence_index INTEGER NOT NULL, aspect_id TEXT NOT NULL, resolution TEXT NOT NULL, size INTEGER NOT NULL, database_info TEXT NOT NULL, pattern_id TEXT NOT NULL, beginning_timestamp INTEGER NOT NULL, end_timestamp INTEGER NOT NULL)").await;
		for (id, pattern, event) in [("c1", "pA", "eA"), ("c2", "pA", "eA"), ("c3", "pA", "eA"), ("c4", "pB", "eA")] {
			exec(&conn, &format!("INSERT INTO correlations VALUES ('{id}', 'd', 's', 'a', '{pattern}', '{event}', 1, 2, '3', 'Minutes')")).await;
			for index in 0..2 {
				exec(&conn, &format!("INSERT INTO correlation_occurrences (correlation_id, occurrence_index, aspect_id, resolution, size, database_info, pattern_id, beginning_timestamp, end_timestamp) VALUES ('{id}', {index}, 'a', 'Minutes', 5, 'x', '{pattern}', 10, 20)")).await;
			}
		}
		for (id, signal) in [("c1", "spike"), ("c1", "spike"), ("c2", "spike"), ("c2", "drop")] {
			exec(&conn, &format!("INSERT INTO correlation_error_rates (correlation_id, signal_type, error_rate_value, error_rate_units) VALUES ('{id}', '{signal}', '0.1', 'Ratio')")).await;
		}
		drop(conn);
		drop(db);
	}

	#[tokio::test]
	async fn rewrite_keeps_the_best_copy_of_each_pair_and_its_rows() {
		let dir = tempfile::tempdir().expect("tempdir");
		let path = dir.path().join("correlations.db");
		let path_str = path.to_str().expect("utf-8");
		bloated(path_str).await;

		let report = rewrite(&path).await.expect("rewrites");
		assert_eq!((report.correlations_read, report.correlations_kept, report.error_rates_kept, report.occurrences_read, report.occurrences_kept), (4, 2, 2, 8, 4));
		assert!(!with_suffix(&path, ".compacted").exists() && !with_suffix(&path, ".compacting").exists(), "the swap finished");

		// Opened as WeftDB opens it, the rewritten file reads back and carries its indexes.
		let (db, conn) = open_mvcc(path_str).await.expect("reopens");
		assert_eq!(count(&conn, "SELECT count(*) FROM correlations").await, 2);
		assert_eq!(count(&conn, "SELECT count(*) FROM correlations WHERE id = 'c2'").await, 1, "the copy with the most signal types is kept, not the one with the most rows");
		assert_eq!(count(&conn, "SELECT count(*) FROM correlation_occurrences WHERE correlation_id IN ('c2', 'c4')").await, 4);
		assert_eq!(count(&conn, "SELECT count(*) FROM correlation_error_rates").await, 2, "only the kept copy's error rates");
		assert_eq!(count(&conn, "SELECT count(*) FROM sqlite_schema WHERE type = 'index'").await, 3);
		assert_eq!(count(&conn, "SELECT count(*) FROM correlations WHERE average_distance_units = 'Minutes'").await, 2, "every column is copied");
		// And it takes MVCC writes afterwards.
		exec(&conn, "BEGIN CONCURRENT").await;
		exec(&conn, "INSERT INTO correlations VALUES ('c5', 'd', 's', 'a', 'pC', 'eA', 1, 2, NULL, NULL)").await;
		exec(&conn, "COMMIT").await;
		assert_eq!(count(&conn, "SELECT count(*) FROM correlations").await, 3);
		drop(conn);
		drop(db);
		assert!(has_correlation_index(path_str).await.expect("reads schema"), "a rewritten file is never rewritten again");
	}

	#[tokio::test]
	async fn a_finished_rewrite_left_unswapped_is_swapped_on_the_next_open() {
		let dir = tempfile::tempdir().expect("tempdir");
		let path = dir.path().join("correlations.db");
		std::fs::write(&path, b"old").expect("writes");
		std::fs::write(with_suffix(&path, "-log"), b"old log").expect("writes");
		std::fs::write(with_suffix(&path, ".compacted"), b"new").expect("writes");
		std::fs::write(with_suffix(&path, ".compacting"), b"stale").expect("writes");

		finish_swap(&path).expect("finishes");
		assert_eq!(std::fs::read(&path).expect("reads"), b"new");
		assert!(!with_suffix(&path, "-log").exists(), "the old file's log does not outlive it");
		assert!(!with_suffix(&path, ".compacted").exists() && !with_suffix(&path, ".compacting").exists());
	}

	#[tokio::test]
	async fn small_files_are_left_alone() {
		let dir = tempfile::tempdir().expect("tempdir");
		let path = dir.path().join("correlations.db");
		let path_str = path.to_str().expect("utf-8");
		bloated(path_str).await;
		assert_eq!(compact_if_bloated(path_str).await.expect("checks"), None, "under the size floor");
	}

	#[tokio::test]
	async fn a_recorded_failure_refuses_at_once_until_the_file_changes() {
		let dir = tempfile::tempdir().expect("tempdir");
		let path = dir.path().join("correlations.db");
		let path_str = path.to_str().expect("utf-8");
		let file = std::fs::File::create(&path).expect("creates");
		file.set_len(COMPACT_MIN_BYTES).expect("sizes");
		drop(file);
		std::fs::write(with_suffix(&path, ".compact-failed"), format!("{COMPACT_MIN_BYTES}\nNo space left on device\n")).expect("writes");
		let error = compact_if_bloated(path_str).await.expect_err("refuses");
		assert!(format!("{error:#}").contains("No space left on device"), "{error:#}");

		// Once the file changes, the record no longer applies and is dropped.
		std::fs::OpenOptions::new().write(true).open(&path).expect("opens").set_len(COMPACT_MIN_BYTES + 1).expect("grows");
		let _ = compact_if_bloated(path_str).await;
		assert!(!with_suffix(&path, ".compact-failed").exists() || std::fs::read_to_string(with_suffix(&path, ".compact-failed")).is_ok_and(|r| r.starts_with(&(COMPACT_MIN_BYTES + 1).to_string())), "a stale record is replaced");
	}
}
