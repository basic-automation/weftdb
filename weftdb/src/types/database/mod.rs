use std::{
	collections::HashMap, fmt, fmt::{Display, Formatter}, path::Path, sync::{Arc, LazyLock}, time::SystemTime
};

use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use splimes::Resolution;
use tokio::sync::Mutex;
use turso::Builder;
use uuid::Uuid;

pub use crate::types::database::traits::config::Config;
use crate::{
	cache, database::traits::Connection, types::{
		database::traits::{aspect_structure::AspectStructure, database_structure::DatabaseStructure}, durable::{fault, FaultPoint}, Transaction, TxId
	}, Aspect, AspectId, Error, Subject, SubjectId
};

pub type DatabaseMap = Arc<Mutex<HashMap<DatabaseId, DatabaseInfo>>>;
pub static DATABASES: LazyLock<DatabaseMap> = LazyLock::new(|| Arc::new(Mutex::new(HashMap::new())));

// Add connection manager for Turso with connection pools
static CONNECTION_DATABASES: LazyLock<Arc<Mutex<HashMap<String, turso::Database>>>> = LazyLock::new(|| Arc::new(Mutex::new(HashMap::new())));

/// A lock-free-to-wait-on mirror of [`CONNECTION_DATABASES`] for the hot path of
/// `Database::get_*_db`. The map's async mutex is held across a whole cold open (file open,
/// pragmas), so a getter for a file that is already open would otherwise queue behind the
/// open of an unrelated one. Every insert into and removal from the map is mirrored here,
/// inside the map's guard; a reader that races a removal gets a clone of a just-swept
/// handle, which stays usable (Turso keeps the file open until the clone drops).
static OPEN_LEGACY: LazyLock<std::sync::RwLock<HashMap<String, turso::Database>>> = LazyLock::new(|| std::sync::RwLock::new(HashMap::new()));

/// Paths whose table-creation DDL has committed in this process (recorded by
/// [`Database::mark_wireframed`] after the caller's `commit_immediate`). A reopen after an
/// idle close reports `was_new = false` for them (unless the file is gone), so it does not
/// rerun the DDL. A path whose open or DDL failed is never recorded, so the next cold open
/// reports `was_new = true` again and retries the DDL.
static WIREFRAMED: LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> = LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

impl Database {
	/// Records that `db_path`'s table-creation DDL committed, so a reopen after an idle close
	/// does not rerun it. See [`WIREFRAMED`].
	pub(crate) fn mark_wireframed(db_path: &str) {
		WIREFRAMED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(db_path.to_string());
	}
}

fn mirror_insert(path: &str, db: &turso::Database) {
	OPEN_LEGACY.write().unwrap_or_else(std::sync::PoisonError::into_inner).insert(path.to_string(), db.clone());
}

fn mirror_remove(path: &str) {
	OPEN_LEGACY.write().unwrap_or_else(std::sync::PoisonError::into_inner).remove(path);
}

/// The open database at `path` if the process-wide cache holds it, without waiting on the
/// cache's async mutex. `None` also when an idle sweep is due, so the caller takes the slow
/// path (`get_or_create_turso_database`), which runs it: sweeps run only from there.
fn cached_legacy(path: &str) -> Option<turso::Database> {
	if sweep_due(std::time::Instant::now()) {
		return None;
	}
	let db = OPEN_LEGACY.read().unwrap_or_else(std::sync::PoisonError::into_inner).get(path).cloned()?;
	touch_cached(path);
	Some(db)
}

/// When each cached handle in [`CONNECTION_DATABASES`] was last handed out, by path.
/// Kept beside the map (same lock order: map first) so the map's type stays put.
static LAST_USED: LazyLock<std::sync::Mutex<HashMap<String, std::time::Instant>>> = LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Paths this process has opened at least once. A reopen after an idle close must not run
/// the cold-open sidecar sweep: a clone of the evicted handle may still be alive, and Turso
/// would hand the reopen that same live database (its registry is keyed by inode), so an
/// unlinked empty log would orphan the commits that follow.
static OPENED_ONCE: LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> = LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// Metadata paths whose open-time [`Database::prune_metadata`] already ran in this process.
/// The prune scans the whole queue and transaction log, and `existing()` is called per
/// chunk of work, so running it on every open made reads grow with the queue. Once per
/// path per process keeps the first open identical; [`Database::prune_unread_queues`]
/// handles queues that age later. [`Database::close`] forgets the path.
static PRUNED_ON_OPEN: LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> = LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// Whether this open should run the prune: true the first time a path is seen.
fn claim_open_prune(metadata_path: &str) -> bool {
	PRUNED_ON_OPEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(metadata_path.to_string())
}

/// When the last idle sweep ran; sweeps are rate-limited to one per [`IDLE_SWEEP_EVERY`].
static LAST_SWEEP: LazyLock<std::sync::Mutex<std::time::Instant>> = LazyLock::new(|| std::sync::Mutex::new(std::time::Instant::now()));
const IDLE_SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a cached database file may go unused before its handle is dropped
/// (`WEFT_DB_IDLE_CLOSE_SECS`, default 300; `0` keeps every file open, the old behaviour).
/// Each open file costs a fixed ~3 MB Turso buffer arena, so a store with hundreds of
/// aspect files otherwise holds gigabytes it is not using.
fn idle_close_after() -> Option<std::time::Duration> {
	static AFTER: std::sync::OnceLock<Option<std::time::Duration>> = std::sync::OnceLock::new();
	let after = AFTER.get_or_init(|| idle_close_from(std::env::var("WEFT_DB_IDLE_CLOSE_SECS").ok().as_deref()));
	*after
}

fn idle_close_from(raw: Option<&str>) -> Option<std::time::Duration> {
	raw.map(str::trim).filter(|v| !v.is_empty()).map_or_else(
		|| Some(std::time::Duration::from_secs(300)),
		|v| match v.parse::<u64>() {
			Ok(0) => None,
			Ok(secs) => Some(std::time::Duration::from_secs(secs)),
			Err(_) => {
				tracing::warn!(value = v, "WEFT_DB_IDLE_CLOSE_SECS is not a whole number of seconds; using 300");
				Some(std::time::Duration::from_secs(300))
			}
		},
	)
}

fn touch_cached(path: &str) {
	let now = std::time::Instant::now();
	let mut last_used = LAST_USED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
	// The hot path touches a path that is already there; skip the key allocation then.
	if let Some(t) = last_used.get_mut(path) {
		*t = now;
	} else {
		last_used.insert(path.to_string(), now);
	}
}

/// Whether this cold open is the process's first open of `path` (and record it).
/// Whether `path` is open in the process-wide cache (a rewrite must never replace a file
/// that has live handles).
pub(crate) async fn is_open_cached(path: &str) -> bool {
	CONNECTION_DATABASES.lock().await.contains_key(path)
}

fn first_open_of(path: &str) -> bool {
	OPENED_ONCE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(path.to_string())
}

/// Drop cached handles idle for longer than `after`, except `metadata.db` files, which
/// every `Database` handle holds for its whole life anyway, and files whose pool handed out
/// a connection within `after`. Dropping a handle is safe while clones are still in use:
/// Turso keeps the file open until the last clone drops, and a reopen in the meantime gets
/// that same live database back (its registry is keyed by inode), under a new pool.
/// Returns how many handles were dropped.
///
/// This cache is the only long-lived owner of a legacy aspect file: `Database::get_*_db`
/// caches the file's path per handle, not a clone, and `Aspect` keeps no handles. So once
/// the short-lived clones of in-flight work drop, the sweep frees the core database, its fd,
/// its MVCC state and its buffer arena. Control-plane stores (catalog, segment index) own
/// their databases and are not in this cache.
fn sweep_idle(cache: &mut HashMap<String, turso::Database>, after: std::time::Duration, now: std::time::Instant) -> usize {
	let mut last_used = LAST_USED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
	let candidates: Vec<String> = cache
		.iter()
		.filter(|(path, _)| !path.ends_with("metadata.db"))
		.filter(|(path, _)| last_used.get(*path).is_none_or(|t| now.saturating_duration_since(*t) >= after))
		// `LAST_USED` only sees lookups through this cache; most work runs on clones held
		// elsewhere (the short-lived clones of in-flight work). Every transaction
		// checks a connection out of the pool, so a recent checkout means the file is busy.
		// Sweeping a busy file closed nothing (the clones keep it open) and only threw its
		// pool away, so each later transaction opened a fresh cold connection.
		.filter(|(_, db)| !conn_pool::used_within(db, conn_pool::Role::Legacy, after, now))
		.map(|(path, _)| path.clone())
		.collect();
	let mut closed = 0usize;
	for path in &candidates {
		let Some(db) = cache.get(path) else { continue };
		if !conn_pool::unregister_if_idle(db, conn_pool::Role::Legacy, after, std::time::Instant::now()) {
			continue;
		}
		cache.remove(path);
		mirror_remove(path);
		last_used.remove(path);
		closed += 1;
	}
	drop(last_used);
	if closed > 0 {
		release_freed_heap();
		tracing::debug!(closed = closed, open = cache.len(), "Closed idle database files");
	}
	closed
}

/// Hand freed heap pages back to the OS after closing files. glibc keeps a closed file's
/// arena pages mapped otherwise: on a 558-file store, closing every file freed 1.15 GB of
/// 2.44 GB RSS, and `malloc_trim` released the other 1.28 GB. Other allocators (mimalloc in
/// `weft-server`) return pages themselves, and there the call finds nothing to trim.
fn release_freed_heap() {
	#[cfg(all(target_os = "linux", target_env = "gnu"))]
	// SAFETY: `malloc_trim` only releases free heap memory; it touches no live allocation.
	unsafe {
		libc::malloc_trim(0);
	}
}

/// Whether the rate-limited idle sweep is due (it runs on the next slow-path lookup).
fn sweep_due(now: std::time::Instant) -> bool {
	idle_close_after().is_some() && now.saturating_duration_since(*LAST_SWEEP.lock().unwrap_or_else(std::sync::PoisonError::into_inner)) >= IDLE_SWEEP_EVERY
}

fn maybe_sweep_idle(cache: &mut HashMap<String, turso::Database>) {
	let Some(after) = idle_close_after() else { return };
	let now = std::time::Instant::now();
	{
		let mut last = LAST_SWEEP.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
		if now.saturating_duration_since(*last) < IDLE_SWEEP_EVERY {
			return;
		}
		*last = now;
	}
	sweep_idle(cache, after, now);
}

/// Drop every cached database handle idle for at least `after`, now.
///
/// This ignores `WEFT_DB_IDLE_CLOSE_SECS` and the sweep rate limit. Returns how many were dropped.
/// Long-running hosts can call this from a timer; the cache also sweeps itself on use.
pub async fn close_idle_databases(after: std::time::Duration) -> usize {
	let mut cache = CONNECTION_DATABASES.lock().await;
	sweep_idle(&mut cache, after, std::time::Instant::now())
}

/// How many database files this process currently holds open through the cache.
pub async fn open_database_count() -> usize {
	CONNECTION_DATABASES.lock().await.len()
}

/// The seal store open over each legacy database's `segments_v2/` root, by
/// root path (slice D-S20): a root can be open only once in a process, but
/// several `Database` handles of one database coexist — `analyze_range`
/// reopens the database by name for every chunk it fetches — so the one
/// open is shared through this registry rather than held per handle. The
/// registry holds the store weakly: when the last handle's store drops,
/// the next open goes back to disk.
static SEAL_STORES: LazyLock<Mutex<HashMap<std::path::PathBuf, std::sync::Weak<crate::SegmentStore>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub use config::{data_dir, default_data_dir};

/// Run a legacy (turso) metadata write inside the control-plane write scope (ROB-2), so a
/// panic anywhere in it is known to the process's panic hook as a write in flight and takes
/// the same abort an [`IndexTxn`](crate::types::index_txn::IndexTxn) op takes, instead of
/// unwinding out of a queue consumer with a half-written metadata file and a live connection.
///
/// The scope is applied at the method boundary rather than at `begin_concurrent` or
/// `commit_concurrent`: a legacy write spans the `BEGIN`/`COMMIT` pair and the statements
/// between them, so a scope that covered only the connection would end in the middle of the
/// write (ROB-5, constraint C22: "ROB-5 wraps legacy metadata writes").
pub(crate) async fn legacy_metadata_write<F: std::future::Future>(fut: F) -> F::Output {
	// A test records whether the write really ran inside the scope; the wrapper is
	// polled by `control_plane_write`, so it observes from within it.
	#[cfg(test)]
	let fut = async {
		crate::types::exec::observe_scope();
		fut.await
	};
	crate::types::exec::control_plane_write(fut).await
}

/// Clear all cached connections that contain the given name in their path.
/// This is useful for test cleanup to ensure database connections are released
/// before deleting the database files.
pub async fn clear_connection_cache_by_name(name: &str) {
	let removed: Vec<String> = {
		let mut cache = CONNECTION_DATABASES.lock().await;
		let keys: Vec<String> = cache.keys().filter(|path| path.contains(name)).cloned().collect();
		for key in &keys {
			if let Some(db) = cache.remove(key) {
				conn_pool::unregister(&db, conn_pool::Role::Legacy);
			}
			mirror_remove(key);
		}
		keys
	};
	// An explicit release means the caller holds no clones either, so the next open is a
	// true cold open and runs the sidecar sweep again.
	OPENED_ONCE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|path| !removed.contains(path));
	WIREFRAMED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|path| !removed.contains(path));
	LAST_USED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|path, _| !removed.contains(path));
	// A restart prunes on open again.
	PRUNED_ON_OPEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|path| !path.contains(name));
}

mod batching_marker;
pub mod config;
pub(crate) mod conn_pool;
pub mod connection;
pub mod correlation_occurrences;
pub(crate) mod correlations_compact;
mod creation;
pub mod helpers;
pub mod inputs;
pub mod navigation;
pub mod outputs;
pub mod pipeline;
pub mod traits;

#[derive(Clone)]
pub struct Database {
	id: DatabaseId,
	name: String,
	metadata: turso::Database,
	metadata_path: String,
	cache: Arc<Mutex<cache::DatabaseCache>>,
	/// The lazily opened seal store of this database's seal-backed aspects
	/// (slice D-S19, see [`crate::legacy_seal`]): opened on first use and
	/// held for the handle's life, because a store root is owned by one
	/// open at a time.
	seal_store: Arc<Mutex<Option<Arc<crate::SegmentStore>>>>,
}

impl fmt::Debug for Database {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Database").field("id", &self.id).field("name", &self.name).field("metadata_path", &self.metadata_path).finish_non_exhaustive()
	}
}

#[async_trait::async_trait]
impl DatabaseStructure for Database {
	/// Create a Turso database for reuse with concurrent writes enabled
	async fn create_turso_database(db_path: &str) -> Result<turso::Database> {
		// Use get_or_create_turso_database for consistency and proper race condition handling
		let (db, _was_new) = Self::get_or_create_turso_database(db_path).await?;
		Ok(db)
	}

	/// Get a Turso database for reuse with concurrent writes enabled
	async fn get_turso_database(db_path: &str) -> Result<turso::Database> {
		// Hold the cache guard for the whole cold path (log sweep, build, pragmas, insert), as
		// `get_or_create_turso_database` does. The sweep below is only safe while no
		// in-process handle to this database can exist: if two cold opens of the same path
		// interleaved, the second could unlink the fresh log the first one's Turso open had
		// just created, and Turso (whose process-wide registry is keyed by the DB file's
		// inode) would hand the second caller that same live database, so every later commit
		// would be fsynced into an unlinked file. Nothing below re-enters this map, so
		// holding it cannot deadlock.
		let mut cache = CONNECTION_DATABASES.lock().await;
		maybe_sweep_idle(&mut cache);

		// Check if the database is already in the cache, if so return it
		if let Some(turso_db) = cache.get(db_path) {
			touch_cached(db_path);
			return Ok(turso_db.clone());
		}

		// If not in cache check if the database file exists on disk
		if Path::new(db_path).exists() {
			// A reopen after an idle close skips the sidecar sweep (see `OPENED_ONCE`).
			let first_open = first_open_of(db_path);
			let log_path = format!("{db_path}-log");
			let wal_path = format!("{db_path}-wal");

			// The MVCC logical log is where every committed transaction lives until a
			// checkpoint copies it into the main file, and Turso replays it at open. WeftDB's
			// PASSIVE checkpoints are rejected under MVCC and Turso only checkpoints by itself
			// once the log passes ~4 MB, so for metadata.db the log is usually the *only* copy
			// of acknowledged commits: deleting a non-empty log here threw away the subjects,
			// aspects and unbatched queue written before the restart. A non-empty log is
			// therefore always kept.
			//
			// A zero-length log holds no commits (Turso treats it as absent, and it is what a
			// TRUNCATE checkpoint leaves), so it is removed as litter, the same rule
			// `backup::remove_empty_sidecars` applies. That is only safe when no handle has the
			// log open, which holds here because the guard above keeps any other WeftDB open of
			// this path out and the cache miss means WeftDB has no cached handle to it.
			// Residual cases this cannot see (crash-consistency design §12):
			// - a clone of a `turso::Database` evicted by `close()` or
			//   `clear_connection_cache_by_name` that is still alive in this process;
			// - another process that has the database open. Its exclusive fcntl lock makes our
			//   Turso open fail, but only after this sweep has run.
			// In both cases unlinking a live, empty log would orphan the commits that follow.
			match std::fs::metadata(&log_path) {
				_ if !first_open => {}
				Ok(meta) if meta.len() == 0 => match std::fs::remove_file(&log_path) {
					Ok(()) => tracing::debug!("Removed empty MVCC log file: {}", log_path),
					Err(e) => tracing::warn!("Could not remove empty MVCC log file {}: {}", log_path, e),
				},
				Ok(meta) => tracing::info!("Keeping MVCC log file {} ({} bytes): it holds committed transactions that Turso replays on open", log_path, meta.len()),
				Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
				Err(e) => tracing::warn!("Could not stat MVCC log file {}: {}; leaving it in place", log_path, e),
			}
			// Only remove WAL files if they're empty (indicating incomplete transactions)
			if first_open && Path::new(&wal_path).exists() && std::fs::metadata(&wal_path).is_ok_and(|m| m.len() == 0) {
				match std::fs::remove_file(&wal_path) {
					Ok(()) => tracing::debug!("Removed empty WAL file: {}", wal_path),
					Err(e) => tracing::warn!("Could not remove WAL file {}: {}", wal_path, e),
				}
			}

			// Open database (MVCC is now enabled via PRAGMA journal_mode=experimental_mvcc in 0.4.0)
			let turso_db = Builder::new_local(db_path).build().await?;

			// Configure database for MVCC concurrent writes
			{
				let conn = turso_db.connect()?;

				// Enable MVCC mode - required for BEGIN CONCURRENT transactions (Turso 0.4.0+)
				conn.execute("PRAGMA journal_mode=experimental_mvcc", turso::params![]).await.ok();

				// Set busy timeout for handling transient locks
				conn.execute("PRAGMA busy_timeout = 30000", turso::params![]).await.ok();

				// No `PRAGMA synchronous` here: it is per connection, so setting it on this
				// throwaway connection would change nothing. Every Turso connection starts in
				// `SyncMode::Full` (turso_core-0.8.1 database.rs:2591), which fsyncs the MVCC
				// log on every COMMIT, and WeftDB relies on that for its durability.

				// Explicitly drop connection to ensure it's closed
				drop(conn);
			}

			conn_pool::register_with_cache(&turso_db, conn_pool::Role::Legacy, conn_pool::cache_kib_for_path(db_path));
			cache.insert(db_path.to_string(), turso_db.clone());
			mirror_insert(db_path, &turso_db);
			touch_cached(db_path);
			drop(cache);
			return Ok(turso_db);
		}

		bail!("Database not found")
	}

	/// Get or create a Turso database with proper MVCC configuration and connection pooling.
	/// Returns (database, `was_new`): `was_new` is true on a cold open of a file that is new or
	/// whose DDL has not committed in this process. Callers that run DDL when `was_new` must
	/// call `Database::mark_wireframed` after it commits.
	async fn get_or_create_turso_database(db_path: &str) -> Result<(turso::Database, bool)> {
		// Use a critical section to prevent race conditions during database creation
		let mut cache = CONNECTION_DATABASES.lock().await;
		maybe_sweep_idle(&mut cache);

		// Check if the database is already in the cache, if so return it
		if let Some(turso_db) = cache.get(db_path) {
			touch_cached(db_path);
			return Ok((turso_db.clone(), false)); // From cache, not newly created
		}
		first_open_of(db_path);
		// A reopen after an idle close of a file whose DDL already ran here is not new: the
		// tables are on disk. A file that is gone (deleted since) is new again.
		let existed = Path::new(db_path).exists();
		let was_new = !existed || !WIREFRAMED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(db_path);

		// Create the database (file will be created if it doesn't exist)
		// MVCC is now enabled via PRAGMA journal_mode in Turso 0.4.0+
		let turso_db = Builder::new_local(db_path).build().await?;

		// Configure database for MVCC concurrent writes (enables MVCC via PRAGMA)
		Self::configure_database_for_mvcc(&turso_db).await?;

		// Allow connection to fully close before returning
		tokio::task::yield_now().await;

		conn_pool::register_with_cache(&turso_db, conn_pool::Role::Legacy, conn_pool::cache_kib_for_path(db_path));
		cache.insert(db_path.to_string(), turso_db.clone());
		mirror_insert(db_path, &turso_db);
		touch_cached(db_path);
		drop(cache);
		Ok((turso_db, was_new))
	}

	async fn record_transaction(&self, message: &str) -> Result<TxId> {
		legacy_metadata_write(async move {
			let tx = Transaction::new(None, message.to_string());
			let tx_id = tx.id();

			// Since transaction logging is just for auditing and not critical to the operation,
			// spawn it as a background task to avoid blocking the main thread
			let tx_clone = tx.clone();

			// Use a more aggressive timeout and fewer retries since this is background logging
			let id_str = tx_clone.id().as_uuid().to_string();
			let msg = tx_clone.message().to_string();
			let created_at = tx_clone.created_at().timestamp_millis();

			let conn = Self::begin_concurrent(&self.metadata.clone(), self.metadata_path(), Some(self.cache.clone())).await?;

			// Simple INSERT - duplicates are unlikely with UUID ids
			let res = conn.as_ref().execute("INSERT INTO transactions (id, message, created_at) VALUES (?, ?, ?)", turso::params![id_str.clone(), msg.clone(), created_at]).await;

			match res {
				Ok(_) => tracing::trace!("Background logged transaction id={id_str}"),
				Err(e) => {
					tracing::trace!("Background transaction logging attempt failed: {e}");
					let _ = Self::rollback_concurrent(&conn).await;
					return Err(anyhow::anyhow!("Failed to log transaction {id_str}: {e}"));
				}
			}

			Self::commit_concurrent(&conn).await?;

			// Return immediately without waiting for the logging to complete
			Ok(tx_id)
		})
		.await
	}

	async fn log_transaction(&self, transaction: &Transaction) -> Result<()> {
		legacy_metadata_write(async move {
			// Since transaction logging is just for auditing, make it non-blocking
			let tx_clone = transaction.clone();
			let id_str = tx_clone.id().as_uuid().to_string();
			let msg = tx_clone.message().to_string();
			let created_at = tx_clone.created_at().timestamp_millis();

			let conn = Self::begin_concurrent(&self.metadata, self.metadata_path(), Some(self.cache.clone())).await?;

			// Create a fresh connection for each attempt

			// Simple INSERT - duplicates are unlikely with UUID ids
			let res = conn.as_ref().execute("INSERT INTO transactions (id, message, created_at) VALUES (?, ?, ?)", turso::params![id_str.clone(), msg.clone(), created_at]).await;

			match res {
				Ok(_) => tracing::trace!("Logged transaction id={id_str}"),
				Err(e) => {
					tracing::trace!("Transaction logging attempt failed: {e}");
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to log transaction {id_str}: {e}"));
				}
			}

			Self::commit_concurrent(&conn).await?;

			// Return immediately without waiting for the logging to complete
			Ok(())
		})
		.await
	}

	async fn metadata_database_create_transactions_table(conn: &cache::Connection) -> Result<Transaction> {
		let res = conn
			.as_ref()
			.execute(
				r"
                        CREATE TABLE IF NOT EXISTS transactions (
        			id TEXT NOT NULL,
        			message TEXT NOT NULL,
        			created_at INTEGER NOT NULL
        		)",
				turso::params![],
			)
			.await;

		match res {
			Ok(_) => tracing::debug!("Transactions table created or already exists"),
			Err(e) => {
				tracing::debug!("Failed to create transactions table: {e}");
				return Err(anyhow::anyhow!("SQL execution failure 5: `{e}`"));
			}
		}

		Ok(Transaction::new(None, "Create transactions table".to_string()))
	}

	async fn metadata_database_create_database_table(conn: &cache::Connection) -> Result<Transaction> {
		let res = conn
			.as_ref()
			.execute(
				r"
        		        CREATE TABLE IF NOT EXISTS database (
        				id TEXT NOT NULL,
        				name TEXT NOT NULL,
        				created_at INTEGER NOT NULL,
        				metadata_path TEXT NOT NULL
        		        )
        		",
				turso::params![],
			)
			.await;

		match res {
			Ok(_) => tracing::debug!("Database table created or already exists"),
			Err(e) => {
				return Err(anyhow::anyhow!("SQL execution failure 6: `{e}`"));
			}
		}

		Ok(Transaction::new(None, "Create database table".to_string()))
	}

	async fn metadata_database_create_subjects_table(conn: &cache::Connection) -> Result<Transaction> {
		let res = conn
			.as_ref()
			.execute(
				r"
        			CREATE TABLE IF NOT EXISTS subjects (
        				id TEXT NOT NULL,
        				database_id TEXT NOT NULL,
        				name TEXT NOT NULL,
        				created_at INTEGER NOT NULL
        			)
			",
				turso::params![],
			)
			.await;

		match res {
			Ok(_) => tracing::debug!("Subjects table created or already exists"),
			Err(e) => {
				tracing::debug!("Failed to create subjects table: {e}");
				return Err(anyhow::anyhow!("SQL execution failure 7: `{e}`"));
			}
		}

		Ok(Transaction::new(None, "Create subjects table".to_string()))
	}

	async fn metadata_database_create_aspects_table(conn: &cache::Connection) -> Result<Transaction> {
		let res = conn
			.as_ref()
			.execute(
				r"
                	CREATE TABLE IF NOT EXISTS aspects (
                        		id TEXT NOT NULL,
                        		subject_id TEXT NOT NULL,
                        		database_id TEXT NOT NULL,
                        		name TEXT NOT NULL,
                        		table_name TEXT NOT NULL,
                        		resolution TEXT NOT NULL,
                        		created_at INTEGER NOT NULL,
                        		earliest_measurement TEXT,
                        		latest_measurement TEXT,
                        		compression_config TEXT,
                        		storage_mode TEXT
                        	)
                	",
				turso::params![],
			)
			.await;

		match res {
			Ok(_) => tracing::debug!("Aspects table created or already exists"),
			Err(e) => {
				tracing::debug!("Failed to create aspects table: {e}");
				return Err(anyhow::anyhow!("SQL execution failure 8: `{e}`"));
			}
		}

		Ok(Transaction::new(None, "Create aspects table".to_string()))
	}

	async fn wireframe_metadata_database(conn: &cache::Connection) -> Result<Vec<Transaction>> {
		tracing::debug!("Connecting to database for table creation...");
		tracing::debug!("Creating transactions table...");
		let create_transactions_table_transaction = Self::metadata_database_create_transactions_table(conn).await?;
		tracing::debug!("Creating database table...");
		let create_database_table_transaction = Self::metadata_database_create_database_table(conn).await?;
		tracing::debug!("Creating subjects table...");
		let create_subjects_table_transaction = Self::metadata_database_create_subjects_table(conn).await?;
		tracing::debug!("Creating aspects table...");
		let create_aspects_table_transaction = Self::metadata_database_create_aspects_table(conn).await?;
		tracing::debug!("All tables created successfully");

		Ok(vec![create_transactions_table_transaction, create_database_table_transaction, create_subjects_table_transaction, create_aspects_table_transaction])
	}

	/// Creates a new database instance. Creates folder /{`data_dir}/{name`}.
	/// Keeps count of instances of `DB::existing({name`}) and manages read / write access as necessary.
	///
	/// Creation is atomic (crash-consistency design, S18): the database is built in a hidden
	/// `.{name}.creating-{nonce}` directory beside the target, its schema and `database` row
	/// are committed there, and only then is it renamed to `{name}` and the data directory
	/// fsynced. An error, or a crash, before that rename leaves no `{name}` folder, so
	/// retrying `new(name)` works; the build directory of a crashed call is removed by the
	/// next `new` or [`Database::list_stored_databases`]. Once the rename has happened the
	/// database is complete, so `existing(name)` opens it, and nothing undoes it (see
	/// `database/creation.rs`).
	///
	/// # Errors
	/// - if folder /data/{name} already exists, including when a concurrent `new(name)`
	///   published it first;
	/// - if `name` has the form of a build directory (`.{x}.creating-{32 hex digits}`);
	/// - if the build or the rename fails. The database was then not created;
	/// - if the data directory cannot be fsynced after the rename, or the published
	///   database cannot be opened at its final path. It was then created and is complete
	///   (after a failed fsync its creation may not survive a power loss), and the error
	///   says to open it with `existing`, since `new(name)` would now report that it
	///   already exists.
	async fn new(name: &str) -> Result<Self> {
		tracing::debug!("Creating new database: {name}");
		let data_dir = Self::get_data_dir();
		let db_path = format!("{data_dir}/{name}");
		tracing::debug!("Database path: {db_path}");
		let target = Path::new(&db_path);

		// A database under a build directory's name would be swept as crash litter.
		if target.file_name().and_then(|leaf| leaf.to_str()).is_some_and(creation::is_build_dir_name) {
			bail!("Database name is reserved for the build folders of Database::new: {name}");
		}

		// Remove the build directories of earlier calls that crashed. Best-effort: a
		// leftover build directory takes space but never a name.
		if let Some(parent) = target.parent() {
			if let Err(e) = creation::sweep_stale_build_dirs(parent).await {
				tracing::warn!("Could not sweep stale database build directories in {}: {e}", parent.display());
			}
		}

		// Check if folder already exists
		if target.exists() {
			bail!("Database folder already exists: {db_path}");
		}

		let db_id = DatabaseId::new();
		tracing::debug!("Generated database ID: {}", db_id.as_uuid());

		// The `database` row records the final path, not the build directory's: aspects
		// resolve their own paths from it.
		let metadata_db_path = format!("{db_path}/metadata.db");

		let mut build = creation::Build::begin(target).await?;
		tracing::debug!("Building database {name} in {}", build.dir().display());
		Self::build_metadata_database(&build.dir().join("metadata.db"), db_id, name, &metadata_db_path).await?;
		fault::hit(FaultPoint::LNewCreated).await?;
		let published = build.publish().await;
		// Sweeps may run again from here; the database is no longer under a build name.
		drop(build);
		match published {
			Ok(()) => {}
			Err(creation::PublishError::NotPublished(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => bail!("Database folder already exists: {db_path}"),
			Err(creation::PublishError::NotPublished(e)) => return Err(anyhow::anyhow!("Could not publish database {name} at {db_path}: {e}")),
			// Past the rename, the commit point: the database exists and may already be open
			// elsewhere, so it stays, and a retried `new` would only report that it exists.
			Err(creation::PublishError::NotDurable(e)) => return Err(anyhow::anyhow!("Database {name} was created at {db_path}, but the data directory could not be synced afterwards, so its creation may not survive a power loss; it is complete: open it with Database::existing: {e}")),
		}
		tracing::debug!("Published database {name} at {db_path}");

		// Open it at its final path: a cold open, exactly as `existing` does. The database
		// exists from here on, so an error must say so: a retried `new` would only report
		// that it already exists.
		let metadata_turso_db = Self::get_turso_database(&metadata_db_path).await.map_err(|e| anyhow::anyhow!("Database {name} was created at {db_path} but could not be opened; open it with Database::existing: {e}"))?;

		let mut db_info = DatabaseInfo::new(name.to_string(), db_path);
		db_info.set_metadata(Some(metadata_turso_db.clone()));
		DATABASES.lock().await.insert(db_id, db_info);

		let db = Self { id: db_id, name: name.to_string(), metadata: metadata_turso_db, metadata_path: metadata_db_path, cache: Arc::new(Mutex::new(cache::DatabaseCache::new())), seal_store: Arc::new(Mutex::new(None)) };

		// Fold the build's log into the database file. Best-effort, as after every commit:
		// the schema and the `database` row are durable once committed (the commit fsyncs
		// the log), and failing here would hand back an error for a database that exists.
		if let Err(e) = Self::checkpoint_wal_passive(&db.metadata).await {
			tracing::debug!("Failed to checkpoint the new database {name}; it is created and committed: {e}");
		}

		Ok(db)
	}

	/// Helper function to convert Turso values to strings, handling different storage formats
	async fn value_to_string(value: &turso::Value, field_name: &str) -> Result<String> {
		match value {
			turso::Value::Text(s) => Ok(s.clone()),
			turso::Value::Blob(bytes) => {
				// Try to interpret as UUID bytes
				if bytes.len() == 16 {
					let uuid = uuid::Uuid::from_bytes(bytes.as_slice().try_into().map_err(|_| anyhow::anyhow!("{field_name} blob is not 16 bytes"))?);
					Ok(uuid.to_string())
				} else {
					String::from_utf8(bytes.clone()).map_err(|e| anyhow::anyhow!("{field_name} blob is not valid UTF-8: {e}"))
				}
			}
			turso::Value::Integer(i) => Ok(i.to_string()),
			turso::Value::Real(r) => Ok(r.to_string()),
			turso::Value::Null => Err(anyhow::anyhow!("{field_name} is null")),
		}
	}

	fn id(&self) -> DatabaseId {
		self.id
	}

	fn name(&self) -> &str {
		&self.name
	}

	fn metadata(&self) -> &turso::Database {
		&self.metadata
	}

	fn metadata_path(&self) -> &str {
		&self.metadata_path
	}

	/// Loads an instance of DB from /{`data_dir}/{name`}.
	/// Maps Subjects and loads cache.
	/// Keeps count of instances of `DB::existing({name`}) and manages read / write access as necessary.
	///
	/// # Errors
	/// - if folder /data/{name} does not exist
	/// - if database connection fails
	/// - if unable to query existing tables
	async fn existing(name: &str) -> Result<Self> {
		let data_dir = Self::get_data_dir();
		let db_path = format!("{data_dir}/{name}");

		// Check if folder exists
		if !Path::new(&db_path).exists() {
			bail!("Database folder does not exist: {db_path}");
		}

		// Use shared connection database
		let metadata_db_path = &format!("{db_path}/metadata.db");
		let metadata_turso_db = Self::get_turso_database(metadata_db_path).await?;

		// Query database ID from metadata
		let conn = Self::begin_concurrent(&metadata_turso_db, metadata_db_path, None).await?;

		let mut rows = conn.as_ref().query("SELECT id, name FROM database LIMIT 1", ()).await?;
		let row = rows.next().await?.ok_or_else(|| anyhow::anyhow!("No database record found in metadata.db"))?;

		let db_id_str = Self::value_to_string(&row.get_value(0)?, "DB ID").await?;
		let _stored_name = Self::value_to_string(&row.get_value(1)?, "DB Name").await?;
		let db_id = DatabaseId::from_uuid(Uuid::parse_str(&db_id_str)?);

		let mut subject_rows = conn.as_ref().query("SELECT id, database_id, name, created_at FROM subjects", ()).await?;

		// Use the folder name for the DatabaseInfo, but the stored name is available if needed
		let mut db_info = DatabaseInfo::new(name.to_string(), db_path.clone());
		db_info.set_id(db_id);
		db_info.set_metadata(Some(metadata_turso_db.clone()));
		let () = db_info.set_metadata_path(Some(metadata_db_path.clone()));

		// Manually construct subjects from rows
		loop {
			let Some(row) = subject_rows.next().await? else {
				break;
			};
			let subject_id_str = Self::value_to_string(&row.get_value(0)?, "Subject ID").await?;
			let subject_name = Self::value_to_string(&row.get_value(2)?, "Subject name").await?;
			let subject_id = SubjectId::from_uuid(Uuid::parse_str(&subject_id_str)?);
			let mut subject = Subject::new(Some(subject_id), subject_name.clone(), db_id, metadata_db_path.clone()).await?;

			// Load aspects for this subject
			let mut aspect_rows = conn.as_ref().query("SELECT id, name, table_name, resolution FROM aspects WHERE subject_id = ?", turso::params![subject_id.as_uuid().to_string()]).await?;

			loop {
				let Some(aspect_row) = aspect_rows.next().await? else {
					break;
				};
				let aspect_id_str = Self::value_to_string(&aspect_row.get_value(0)?, "Aspect ID").await?;
				let aspect_name = Self::value_to_string(&aspect_row.get_value(1)?, "Aspect name").await?;
				let resolution_str = Self::value_to_string(&aspect_row.get_value(3)?, "Resolution").await?;
				let aspect_id = AspectId::from_uuid(Uuid::parse_str(&aspect_id_str)?);
				let resolution: Resolution = serde_json::from_str(&resolution_str)?;

				let aspect = Aspect::new(Some(aspect_id), &aspect_name, &subject_id, &resolution, &conn).await?;
				subject.add_aspect(aspect);
			}

			db_info.add_subject(subject);
		}

		Self::commit_concurrent(&conn).await?;

		DATABASES.lock().await.insert(db_id, db_info);

		let database = Self { id: db_id, name: name.to_string(), metadata: metadata_turso_db, metadata_path: metadata_db_path.clone(), cache: Arc::new(Mutex::new(cache::DatabaseCache::new())), seal_store: Arc::new(Mutex::new(None)) };
		// A store written before 0.3.3 can hold millions of rows that are now never written;
		// pruning them is best effort and never blocks the open.
		// Only on the first open of this file in the process: see [`PRUNED_ON_OPEN`].
		if claim_open_prune(metadata_db_path) {
			if let Err(e) = database.prune_metadata().await {
				tracing::warn!("Pruning the metadata database failed; it is left as it was: {e}");
				// Let the next open try again.
				PRUNED_ON_OPEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(metadata_db_path.as_str());
			}
		}
		Ok(database)
	}

	async fn get_database_info(&self) -> Result<DatabaseInfo> {
		DATABASES.lock().await.get(&self.id).cloned().ok_or_else(|| anyhow::anyhow!("Database info not found for ID: {}", self.id.as_uuid()))
	}

	/// Closes the database, releasing all resources and removing from global map
	///
	/// # Errors
	///
	/// Returns an error if there are issues closing connection pools or removing resources.
	async fn close(&self) -> Result<()> {
		// Checkpoint metadata WAL before closing to ensure all data is persisted
		Self::checkpoint_wal_passive(&self.metadata).await.ok();

		{
			let mut databases = DATABASES.lock().await;
			if let Some(_db_info) = databases.remove(&self.id) {
				// Turso databases don't need explicit closing like SQLx pools
				// The connections will be closed when dropped
			}
		}

		// Also remove from connection databases
		let db_path = format!("{}/{}/metadata.db", Self::get_data_dir(), self.name);
		{
			let mut connection_databases = CONNECTION_DATABASES.lock().await;
			if let Some(db) = connection_databases.remove(&db_path) {
				conn_pool::unregister(&db, conn_pool::Role::Legacy);
			}
			mirror_remove(&db_path);
		}
		PRUNED_ON_OPEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&db_path);

		// Wait for database files to be actually released
		self.wait_for_database_release().await?;

		Ok(())
	}

	/// Wait for the database files to be released by checking if we can delete them
	async fn wait_for_database_release(&self) -> Result<()> {
		const MAX_ATTEMPTS: u32 = 50; // 5 seconds total
		const DELAY_MS: u64 = 100;

		let db_dir = format!("{}/{}", <Self as Config>::get_data_dir(), self.name);
		let metadata_db_path = format!("{db_dir}/metadata.db");

		for attempt in 0..MAX_ATTEMPTS {
			// Try to open the database file exclusively to check if it's still locked
			if let Err(e) = std::fs::OpenOptions::new().write(true).truncate(false).open(&metadata_db_path) {
				if e.kind() == std::io::ErrorKind::PermissionDenied {
					// File is still locked, wait and retry
					if attempt == MAX_ATTEMPTS - 1 {
						// Last attempt failed, but don't error - just log
						tracing::warn!("Database may still be locked after {MAX_ATTEMPTS} attempts: {metadata_db_path}");
						return Ok(());
					}
					tokio::time::sleep(std::time::Duration::from_millis(DELAY_MS)).await;
				} else {
					// Other error (file doesn't exist, etc.) - consider it released
					return Ok(());
				}
			} else {
				// File is accessible, database is released
				return Ok(());
			}
		}

		Ok(())
	}

	/// Helper to establish database connection with retry logic
	async fn connect_with_retry(turso_db: &turso::Database, attempts: i32, max_attempts: i32) -> Result<turso::Connection> {
		match turso_db.connect() {
			Ok(c) => Ok(c),
			Err(e) if attempts < max_attempts => {
				let error_msg = e.to_string().to_lowercase();
				if error_msg.contains("i/o error") || error_msg.contains("unexpected end of file") {
					if attempts == 1 {
						tracing::warn!("Database appears to be locked by another application (like DB Browser). Retrying...");
					}
					tokio::time::sleep(std::time::Duration::from_secs(2)).await;
				} else {
					tokio::time::sleep(std::time::Duration::from_millis(200)).await;
				}
				Err(anyhow::anyhow!("Retry needed"))
			}
			Err(e) => {
				let error_msg = e.to_string().to_lowercase();
				if error_msg.contains("i/o error") || error_msg.contains("unexpected end of file") {
					tracing::warn!("Database locked after {max_attempts} attempts. Close DB Browser and try again.");
				}
				Err(Error::DatabaseError(format!("Failed to connect after {max_attempts} attempts: {e}")).into())
			}
		}
	}

	/// Observe a subject by name, creating if it doesn't exist
	///
	/// 1. Create subject folder.
	/// 2. Add subject to database metadata.
	///
	/// # Errors
	/// 1. Returns error if the subject already exists
	async fn observe_subject(&self, name: &str) -> Result<Subject> {
		tracing::debug!("Observing subject: {name}");
		// Check if subject already exists
		match self.get_subject_by_name(name).await {
			Ok(_) => {
				tracing::warn!("Subject '{name}' already exists");
				return Err(anyhow::anyhow!("Subject '{name}' already exists"));
			}
			Err(e) => {
				tracing::debug!("Subject check (expected not found): {}", e);
			}
		}

		// Create subject folder
		let subject_path = format!("{}/{}/{}", Self::get_data_dir(), self.name, name);
		tracing::debug!("Creating subject folder: {subject_path}");
		match tokio::fs::create_dir_all(&subject_path).await {
			Ok(()) => tracing::debug!("Subject folder created successfully"),
			Err(e) => {
				tracing::error!("Failed to create subject folder: {}", e);
				return Err(e.into());
			}
		}

		// Add subject to database metadata
		let metadata_db = &self.metadata;
		let metadata_db_path = self.metadata_path.clone();

		// create subject
		tracing::debug!("Creating Subject instance...");
		let subject = Subject::new(None, name.to_string(), self.id, self.metadata_path.clone()).await?;
		tracing::debug!("Subject created with ID: {}", subject.id().as_uuid());

		// Add subject to metadata database
		tracing::debug!("Inserting subject into database...");
		let id_str = subject.id().as_uuid().to_string();
		let name_str = name.to_string();
		let db_id_str = self.id.as_uuid().to_string();
		let created_at = i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX);

		let conn = Self::begin_concurrent(metadata_db, &metadata_db_path, Some(self.cache.clone())).await?;
		let res = conn.as_ref().execute("INSERT INTO subjects (id, name, database_id, created_at) VALUES (?, ?, ?, ?)", turso::params![id_str.clone(), name_str.clone(), db_id_str.clone(), created_at]).await;
		match res {
			Ok(_) => tracing::debug!("Subject inserted successfully"),
			Err(e) => {
				Self::rollback_after_error(&conn).await;
				return Err(anyhow::anyhow!("SQL execution failure 10: `{e}`"));
			}
		}

		Self::commit_concurrent(&conn).await?;
		tracing::debug!("Subject inserted successfully");

		// Update in-memory cache so subsequent operations don't need metadata DB
		{
			let mut dbs = DATABASES.lock().await;
			if let Some(info) = dbs.get_mut(&self.id) {
				info.add_subject(subject.clone());
			}
		}

		// Log the transaction
		self.record_transaction(&format!("Added subject '{name}'")).await?;

		// Checkpoint metadata WAL to ensure subject is persisted
		Self::checkpoint_wal_passive(&self.metadata).await?;

		Ok(subject)
	}

	/// Get a subject by its ID
	async fn get_subject(&self, id: &SubjectId) -> Result<Subject> {
		// Read-only subject lookup with busy_timeout and retry; avoid transactions to reduce lock contention
		tracing::debug!("Getting subject by ID: {}", id.as_uuid());

		let conn = Self::begin_concurrent(&self.metadata, &self.metadata_path, Some(self.cache.clone())).await?;
		tracing::debug!("Connected to metadata DB, querying for subject ID {}", id.as_uuid());
		let res = conn.as_ref().query("SELECT id, name, database_id FROM subjects WHERE id = ?", turso::params![id.as_uuid().to_string()]).await;

		let subject = match res {
			Ok(mut rows) => {
				let next_row = rows.next().await?;
				if let Some(row) = next_row {
					tracing::debug!("Found subject row for ID {}", id.as_uuid());
					let subject_id_str = Self::value_to_string(&row.get_value(0)?, "Subject ID").await?;
					let name = Self::value_to_string(&row.get_value(1)?, "Subject name").await?;
					let database_id_str = Self::value_to_string(&row.get_value(2)?, "Database ID").await?;

					let subject_id = SubjectId::from_uuid(Uuid::parse_str(&subject_id_str)?);
					let database_id = DatabaseId::from_uuid(Uuid::parse_str(&database_id_str)?);
					Subject::new(Some(subject_id), name, database_id, self.metadata_path.clone()).await?
				} else {
					tracing::debug!("Subject ID {} not found in database", id.as_uuid());
					return Err(anyhow::anyhow!("Subject not found"));
				}
			}
			Err(e) => {
				Self::rollback_after_error(&conn).await;
				return Err(anyhow::anyhow!("SQL execution failure 12: in get_subject: `{e}`"));
			}
		};

		Self::commit_concurrent(&conn).await?;
		Ok(subject)
	}

	/// Get a subject by its name
	async fn get_subject_by_name(&self, name: &str) -> Result<Subject> {
		// Read-only subject lookup with busy_timeout and retry; avoid transactions to reduce lock contention
		let conn = Self::begin_concurrent(&self.metadata, &self.metadata_path, Some(self.cache.clone())).await?;
		let mut rows = conn.as_ref().query("SELECT id, name, database_id FROM subjects WHERE name = ?", turso::params![name]).await?;
		let next_row = rows.next().await?;
		if let Some(row) = next_row {
			let subject_id_str = Self::value_to_string(&row.get_value(0)?, "Subject ID").await?;
			let name = Self::value_to_string(&row.get_value(1)?, "Subject name").await?;
			let database_id_str = Self::value_to_string(&row.get_value(2)?, "Database ID").await?;

			let subject_id = SubjectId::from_uuid(Uuid::parse_str(&subject_id_str)?);
			let database_id = DatabaseId::from_uuid(Uuid::parse_str(&database_id_str)?);

			Self::commit_concurrent(&conn).await?;

			return Subject::new(Some(subject_id), name, database_id, self.metadata_path.clone()).await;
		}
		Self::rollback_after_error(&conn).await;
		return Err(anyhow::anyhow!("Subject not found"));
	}

	/// Remove a subject from observation
	///
	/// 1. Delete the subject folder and all child files and folders.
	/// 2. Remove subject from database metadata.
	///
	/// # Errors
	/// Returns an error if the subject does not exist
	async fn remove_subject(&self, id: &SubjectId) -> Result<()> {
		legacy_metadata_write(async move {
			// Retrieve subject from metadata database
			let subject = self.get_subject(id).await?;
			let metadata_db_path = self.metadata_path.clone();

			// Delete the subject folder and all child files and folders
			let subject_path = format!("{}/{}/{}", Self::get_data_dir(), self.name, subject.name());
			tokio::fs::remove_dir_all(&subject_path).await?;

			// Remove subject from database metadata
			let id_str = id.as_uuid().to_string();

			let conn = Self::begin_concurrent(&self.metadata, &metadata_db_path, Some(self.cache.clone())).await?;
			let res = conn.as_ref().execute("DELETE FROM subjects WHERE id = ?", turso::params![id_str.clone()]).await;
			match res {
				Ok(_) => tracing::debug!("Deleted subject with ID {}", id.as_uuid()),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("SQL execution failure 13: `{e}`"));
				}
			}
			Self::commit_concurrent(&conn).await?;

			// Log the transaction
			self.record_transaction(&format!("Removed subject '{}'", subject.name())).await?;
			drop(subject);

			// Checkpoint metadata WAL to ensure deletion is persisted
			Self::checkpoint_wal_passive(&self.metadata).await?;

			Ok(())
		})
		.await
	}

	/// List all subjects in the database
	async fn list_subjects(&self) -> Result<Vec<Subject>> {
		let conn = Self::begin_concurrent(&self.metadata, &self.metadata_path, Some(self.cache.clone())).await?;
		let res = conn.as_ref().query("SELECT id, name, database_id FROM subjects WHERE database_id = ?", turso::params![self.id.as_uuid().to_string()]).await;
		let mut rows = match res {
			Ok(rows) => rows,
			Err(e) => {
				Self::rollback_after_error(&conn).await;
				return Err(anyhow::anyhow!("SQL execution failure 14: `{e}`"));
			}
		};

		Self::commit_concurrent(&conn).await?;

		let mut raw_rows: Vec<(String, String, String)> = Vec::new();
		loop {
			let Some(row) = rows.next().await? else {
				break;
			};
			let subject_id_str = Self::value_to_string(&row.get_value(0)?, "Subject ID").await?;
			let name = Self::value_to_string(&row.get_value(1)?, "Subject name").await?;
			let database_id_str = Self::value_to_string(&row.get_value(2)?, "Database ID").await?;
			raw_rows.push((subject_id_str, name, database_id_str));
		}

		let mut subjects = Vec::new();
		for (subject_id_str, name, database_id_str) in raw_rows {
			let subject_id = SubjectId::from_uuid(Uuid::parse_str(&subject_id_str)?);
			let database_id = DatabaseId::from_uuid(Uuid::parse_str(&database_id_str)?);
			subjects.push(Subject::new(Some(subject_id), name, database_id, self.metadata_path.clone()).await?);
		}

		Ok(subjects)
	}

	/// List all tracked aspects of a subject
	async fn list_aspects(&self, subject_id: &SubjectId) -> Result<Vec<Aspect>> {
		let conn = Self::begin_concurrent(&self.metadata, &self.metadata_path, Some(self.cache.clone())).await?;
		let result = conn.as_ref().query("SELECT id, name, subject_id, resolution FROM aspects WHERE subject_id = ?", turso::params![subject_id.as_uuid().to_string()]).await;

		match result {
			Ok(mut rows) => {
				let mut raw_rows: Vec<(String, String, String, String)> = Vec::new();
				loop {
					let Some(row) = rows.next().await? else {
						break;
					};
					let aspect_id_str = Self::value_to_string(&row.get_value(0)?, "Aspect ID").await?;
					let name = Self::value_to_string(&row.get_value(1)?, "Aspect name").await?;
					let subject_id_str = Self::value_to_string(&row.get_value(2)?, "Subject ID").await?;
					let resolution_str = Self::value_to_string(&row.get_value(3)?, "Resolution").await?;
					raw_rows.push((aspect_id_str, name, subject_id_str, resolution_str));
				}

				let mut aspects = Vec::new();
				for (aspect_id_str, name, subject_id_str, resolution_str) in raw_rows {
					let aspect_id = AspectId::from_uuid(Uuid::parse_str(&aspect_id_str)?);
					let subject_id_parsed = SubjectId::from_uuid(Uuid::parse_str(&subject_id_str)?);
					let resolution: Resolution = serde_json::from_str(&resolution_str)?;
					aspects.push(Aspect::from_metadata(Some(aspect_id), name, &subject_id_parsed, &resolution, self.metadata_path.clone(), None).await?);
				}

				Self::commit_concurrent(&conn).await?;

				return Ok(aspects);
			}
			Err(e) => {
				Self::rollback_after_error(&conn).await;
				return Err(anyhow::anyhow!("SQL execution failure 15: in list_aspects: `{e}`"));
			}
		}
	}

	/// Track a new aspect for a subject
	///
	/// 1. Create a new aspect folder.
	/// 2. Add aspect to database metadata.
	/// 3. Initialize and wireframe aspect data stores.
	///
	/// # Errors
	/// Returns an error if the subject does not exist or aspect creation fails or the aspect already exists.
	async fn track_aspect(&self, subject_id: &SubjectId, name: &str, resolution: &Resolution, compression_config: Option<crate::CompressionConfig>) -> Result<Aspect> {
		legacy_metadata_write(async move {
			tracing::debug!("Tracking aspect '{}' for subject {}", name, subject_id.as_uuid());
			// Check if subject exists
			tracing::debug!("Retrieving subject with ID: {}", subject_id.as_uuid());
			let subject = self.get_subject(subject_id).await?;

			// Check if aspect already exists for the subject
			tracing::debug!("Checking existing aspects for subject '{}'", subject.name());
			let existing_aspects = self.list_aspects(subject_id).await?;
			if existing_aspects.iter().any(|a| a.name() == name) {
				return Err(anyhow::anyhow!("Aspect '{}' already exists for subject '{}'", name, subject.name()));
			}

			// Create a new aspect folder
			let aspect_path = format!("{}/{}/{}/{}", Self::get_data_dir(), self.name, subject.name(), name);
			tracing::debug!("Creating aspect folder: {aspect_path}");
			tokio::fs::create_dir_all(&aspect_path).await?;

			// Add aspect to database metadata
			let aspect_id = AspectId::new();
			tracing::debug!("Generated aspect ID: {}", aspect_id.as_uuid());

			let table_name = format!("aspect_{}_{}", subject_id.as_uuid().to_string().replace('-', "_"), name.replace([' ', '-'], "_"));
			tracing::debug!("Inserting aspect into database with table_name: {table_name}");

			let aspect_id_str = aspect_id.as_uuid().to_string();
			let name_str = name.to_string();
			let subj_id_str = subject_id.as_uuid().to_string();
			let db_id_str = self.id.as_uuid().to_string();
			let resolution_json = serde_json::to_string(&resolution)?;
			let compression_config_json = compression_config.as_ref().map(serde_json::to_string).transpose()?;
			let created_at = i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX);

			// The aspect's storage mode is chosen here, at creation, and never
			// switched afterwards (slice D-S19): a compression config forces
			// rows mode, and since #768 made an unset WEFT_LEGACY_DEFAULT_STORAGE
			// leave a new aspect seal-backed, `rows` is the explicit opt-out. A database created before D-S19 gains the
			// column first, following the compression_config pattern.
			self.ensure_storage_mode_column().await;
			let storage_mode = crate::StorageMode::for_new_aspect(compression_config.is_some(), std::env::var(crate::legacy_seal::LEGACY_DEFAULT_STORAGE_ENV).ok().as_deref());

			// Establish a fresh connection for this attempt while holding the mutex
			let metadata_db_conn = self.metadata();
			let metadata_db_path = self.metadata_path.clone();

			// Begin transaction on this connection
			let conn = Self::begin_concurrent(metadata_db_conn, &metadata_db_path, Some(self.cache.clone())).await?;
			tracing::trace!("About to execute INSERT INTO aspects (aspect_id={aspect_id_str} table_name={table_name})");

			// Execute the INSERT while holding the mutex
			conn.as_ref().execute("INSERT INTO aspects (id, name, subject_id, database_id, table_name, resolution, created_at, compression_config, storage_mode) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)", turso::params![aspect_id_str.clone(), name_str.clone(), subj_id_str.clone(), db_id_str.clone(), table_name.clone(), resolution_json.clone(), created_at, compression_config_json, storage_mode.as_str()]).await?;

			tracing::debug!("Aspect inserted successfully");

			// At this point the metadata INSERT succeeded and we've dropped the metadata connection.
			// Release the aspect creation mutex (it was locked above) implicitly by letting the
			// earlier guard drop (we only held it across the insertion). Now perform the
			// heavier wireframing without holding the metadata lock.
			let mut aspect = Aspect::new(Some(aspect_id), name, subject_id, resolution, &conn).await?;

			// Set compression config on the created aspect
			aspect.set_compression_config_local(compression_config);
			aspect.set_storage_mode_local(storage_mode);

			Self::commit_concurrent(&conn).await?;

			// Update in-memory cache with the newly created aspect to avoid future metadata reads
			{
				let mut dbs = DATABASES.lock().await;
				if let Some(info) = dbs.get_mut(&self.id) {
					// Ensure subject exists in cache; use the subject we already loaded above
					if !info.subjects().contains_key(subject_id) {
						info.add_subject(subject.clone());
					}
					if let Some(subj) = info.subjects_mut().get_mut(subject_id) {
						subj.add_aspect(aspect.clone());
					}
				}
			}

			tracing::debug!("Aspect created and wireframed successfully: {}", aspect.name());

			// Log the transaction
			self.record_transaction(&format!("Tracking new aspect '{}' for subject '{}'", name, subject.name())).await?;

			// Checkpoint metadata WAL to ensure aspect is persisted
			Self::checkpoint_wal_passive(&self.metadata).await?;

			tracing::debug!("Transaction recorded successfully for aspect creation.");

			Ok(aspect)
		})
		.await
	}

	async fn get_aspect(&self, id: &AspectId) -> Result<Aspect> {
		let cache_key = format!("aspect_{}", id.as_uuid());
		// Check cache first (cleanup is done periodically, not on every call)
		if let Some(cached) = self.cache.lock().await.get(&cache_key).await {
			return Ok(cached);
		}

		let conn = Self::begin_concurrent(&self.metadata, &self.metadata_path, Some(self.cache.clone())).await?;

		let res = conn
			.as_ref()
			.query(
				"SELECT a.id, a.name, a.subject_id, a.resolution, s.name AS subject_name, a.compression_config \
			        FROM aspects a JOIN subjects s ON s.id = a.subject_id \
			        WHERE a.id = ?",
				turso::params![id.as_uuid().to_string()],
			)
			.await;

		let aspect = match res {
			Ok(mut rows) => {
				let next_row = rows.next().await?;
				if let Some(row) = next_row {
					let aspect_id_str = Self::value_to_string(&row.get_value(0)?, "Aspect ID").await?;
					let name = Self::value_to_string(&row.get_value(1)?, "Aspect name").await?;
					let subject_id_str = Self::value_to_string(&row.get_value(2)?, "Subject ID").await?;
					let resolution_str = Self::value_to_string(&row.get_value(3)?, "Resolution").await?;
					let compression_config_json: Option<String> = row.get(5).ok();
					let aspect_id = AspectId::from_uuid(Uuid::parse_str(&aspect_id_str)?);
					let subject_id = SubjectId::from_uuid(Uuid::parse_str(&subject_id_str)?);
					let resolution: Resolution = serde_json::from_str(&resolution_str)?;
					let compression_config: Option<crate::CompressionConfig> = compression_config_json.filter(|s| !s.is_empty()).map(|s| serde_json::from_str(&s)).transpose()?;

					let mut aspect = Aspect::from_metadata(Some(aspect_id), name, &subject_id, &resolution, self.metadata_path.clone(), None).await?;
					aspect.set_compression_config_local(compression_config);
					aspect
				} else {
					bail!("Aspect not found");
				}
			}
			Err(e) => {
				Self::rollback_after_error(&conn).await;
				return Err(anyhow::anyhow!("SQL execution failure 16: in get_aspect: `{e}`"));
			}
		};
		Self::commit_concurrent(&conn).await?;
		self.cache.lock().await.store(&cache_key, aspect.clone()).await;
		Ok(aspect)
	}

	async fn get_aspect_by_name(&self, name: &str) -> Result<Aspect> {
		let conn = Self::begin_concurrent(&self.metadata, &self.metadata_path, Some(self.cache.clone())).await?;

		let query_res = conn
			.as_ref()
			.query(
				"SELECT a.id, a.name, a.subject_id, a.resolution, s.name AS subject_name, a.compression_config \
				FROM aspects a JOIN subjects s ON s.id = a.subject_id \
				WHERE a.name = ?",
				turso::params![name],
			)
			.await;

		let aspect = match query_res {
			Ok(mut rows) => {
				let next_row = rows.next().await?;
				if let Some(row) = next_row {
					let aspect_id_str = Self::value_to_string(&row.get_value(0)?, "Aspect ID").await?;
					let name = Self::value_to_string(&row.get_value(1)?, "Aspect name").await?;
					let subject_id_str = Self::value_to_string(&row.get_value(2)?, "Subject ID").await?;
					let resolution_str = Self::value_to_string(&row.get_value(3)?, "Resolution").await?;
					let compression_config_json: Option<String> = row.get(5).ok();

					let aspect_id = AspectId::from_uuid(Uuid::parse_str(&aspect_id_str)?);
					let subject_id = SubjectId::from_uuid(Uuid::parse_str(&subject_id_str)?);
					let resolution: Resolution = serde_json::from_str(&resolution_str)?;
					let compression_config: Option<crate::CompressionConfig> = compression_config_json.filter(|s| !s.is_empty()).map(|s| serde_json::from_str(&s)).transpose()?;

					let mut aspect = Aspect::from_metadata(Some(aspect_id), name, &subject_id, &resolution, self.metadata_path.clone(), None).await?;
					aspect.set_compression_config_local(compression_config);
					aspect
				} else {
					bail!("Aspect not found");
				}
			}
			Err(e) => {
				Self::rollback_after_error(&conn).await;
				return Err(anyhow::anyhow!("SQL execution failure in 17: get_aspect_by_name: `{e}`"));
			}
		};
		Self::commit_concurrent(&conn).await?;
		Ok(aspect)
	}

	async fn get_earliest_measurement(&self, aspect_id: &AspectId) -> Result<Option<DateTime<Utc>>> {
		let cache_key = Self::earliest_measurement_cache_key(aspect_id);
		self.cache.lock().await.cleanup_expired().await;
		if let Some(cached) = self.cache.lock().await.get(&cache_key).await {
			return Ok(Some(cached));
		}

		let earliest = self.get_earliest_measurement_uncached(aspect_id).await?;
		if let Some(ts) = earliest {
			self.cache.lock().await.store(&cache_key, ts).await;
		}
		Ok(earliest)
	}

	async fn get_latest_measurement(&self, aspect_id: &AspectId) -> Result<Option<DateTime<Utc>>> {
		if self.is_seal_backed(aspect_id).await? {
			return Ok(self.seal_time_range(aspect_id).await?.1);
		}
		let db = self.get_measurement_db(aspect_id).await?;
		let db_path = self.get_measurement_db_path(aspect_id).await?;
		let _cache_key = format!("measurement_db_{aspect_id}");
		let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
		drop(db);
		let res = conn.as_ref().query("SELECT MAX(timestamp) FROM measurements", turso::params![]).await;
		match res {
			Ok(mut rows) => {
				if let Some(row) = rows.next().await? {
					Self::commit_concurrent(&conn).await?;
					// Check if the value is null (empty table)
					let value = row.get_value(0)?;
					if matches!(value, turso::Value::Null) {
						return Ok(None);
					}
					let timestamp_str = Self::value_to_string(&value, "Latest Measurement Timestamp").await?;
					if timestamp_str.is_empty() {
						return Ok(None);
					}
					// Parse as milliseconds (i64) instead of RFC3339
					let timestamp_millis: i64 = timestamp_str.parse().map_err(|e| anyhow::anyhow!("Invalid timestamp format: {e}"))?;
					let timestamp = DateTime::from_timestamp_millis(timestamp_millis).ok_or_else(|| anyhow::anyhow!("Invalid timestamp"))?;
					Ok(Some(timestamp))
				} else {
					Ok(None)
				}
			}
			Err(e) => {
				let _ = Self::rollback_concurrent(&conn).await;
				return Err(anyhow::anyhow!("SQL execution failure 19: in get_latest_measurement: `{e}`"));
			}
		}
	}

	async fn get_aspect_resolution(&self, aspect_id: &AspectId) -> Result<Resolution> {
		let resolution = self.get_aspect(aspect_id).await?.resolution();

		Ok(resolution)
	}

	async fn update_aspect_timestamps(&self, aspect_id: &AspectId, min_new: DateTime<Utc>, max_new: DateTime<Utc>) -> Result<()> {
		legacy_metadata_write(async move {
			let metadata_db_path = self.metadata_path.clone();

			let conn = Self::begin_concurrent(&self.metadata, &metadata_db_path, Some(self.cache.clone())).await?;
			let res = conn.as_ref().execute("UPDATE aspects SET earliest_measurement = ?, latest_measurement = ? WHERE id = ?", turso::params![min_new.to_rfc3339(), max_new.to_rfc3339(), aspect_id.as_uuid().to_string()]).await;
			match res {
				Ok(_) => tracing::debug!("Updated aspect timestamps for aspect {aspect_id}"),
				Err(e) => {
					let _ = Self::rollback_concurrent(&conn).await;
					return Err(anyhow::anyhow!("SQL execution failure 20: `{e}`"));
				}
			}
			Self::commit_concurrent(&conn).await?;
			Ok(())
		})
		.await
	}

	async fn get_measurement_db(&self, aspect_id: &AspectId) -> Result<turso::Database> {
		// Only the path is cached per handle; the open database lives in the process-wide cache
		// alone, so the idle sweep can really close it (see `cached_legacy`).
		let path = self.get_measurement_db_path(aspect_id).await?;
		if let Some(db) = cached_legacy(&path) {
			return Ok(db);
		}
		self.get_aspect(aspect_id).await?.measurements().await
	}

	async fn get_measurement_db_path(&self, aspect_id: &AspectId) -> Result<String> {
		let cache_key = format!("measurements_db_path_{aspect_id}");
		if let Some(path) = self.cache.lock().await.get::<String>(&cache_key).await {
			return Ok(path);
		}

		let measurements_path = self.get_aspect(aspect_id).await?.measurements_path();

		self.cache.lock().await.store(&cache_key, measurements_path.clone()).await;
		Ok(measurements_path)
	}

	async fn get_unprocessed_batches_db(&self, aspect_id: &AspectId) -> Result<turso::Database> {
		// Only the path is cached per handle; the open database lives in the process-wide cache
		// alone, so the idle sweep can really close it (see `cached_legacy`).
		let path = self.get_unprocessed_batches_db_path(aspect_id).await?;
		if let Some(db) = cached_legacy(&path) {
			return Ok(db);
		}
		self.get_aspect(aspect_id).await?.unprocessed_batches().await
	}

	async fn get_unprocessed_batches_db_path(&self, aspect_id: &AspectId) -> Result<String> {
		let cache_key = format!("unprocessed_batches_db_path_{aspect_id}");
		if let Some(path) = self.cache.lock().await.get::<String>(&cache_key).await {
			return Ok(path);
		}

		let unprocessed_batches_path = self.get_aspect(aspect_id).await?.unprocessed_batches_path();

		self.cache.lock().await.store(&cache_key, unprocessed_batches_path.clone()).await;
		Ok(unprocessed_batches_path)
	}

	async fn get_processed_batches_db(&self, aspect_id: &AspectId) -> Result<turso::Database> {
		// Only the path is cached per handle; the open database lives in the process-wide cache
		// alone, so the idle sweep can really close it (see `cached_legacy`).
		let path = self.get_processed_batches_db_path(aspect_id).await?;
		if let Some(db) = cached_legacy(&path) {
			return Ok(db);
		}
		self.get_aspect(aspect_id).await?.processed_batches().await
	}

	async fn get_processed_batches_db_path(&self, aspect_id: &AspectId) -> Result<String> {
		let cache_key = format!("processed_batches_db_path_{aspect_id}");
		if let Some(path) = self.cache.lock().await.get::<String>(&cache_key).await {
			return Ok(path);
		}

		let processed_batches_path = self.get_aspect(aspect_id).await?.processed_batches_path();

		self.cache.lock().await.store(&cache_key, processed_batches_path.clone()).await;
		Ok(processed_batches_path)
	}

	async fn get_patterns_db(&self, aspect_id: &AspectId) -> Result<turso::Database> {
		// Only the path is cached per handle; the open database lives in the process-wide cache
		// alone, so the idle sweep can really close it (see `cached_legacy`).
		let path = self.get_patterns_db_path(aspect_id).await?;
		if let Some(db) = cached_legacy(&path) {
			return Ok(db);
		}
		self.get_aspect(aspect_id).await?.patterns().await
	}

	async fn get_patterns_db_path(&self, aspect_id: &AspectId) -> Result<String> {
		let cache_key = format!("patterns_db_path_{aspect_id}");
		if let Some(path) = self.cache.lock().await.get::<String>(&cache_key).await {
			return Ok(path);
		}

		let patterns_path = self.get_aspect(aspect_id).await?.patterns_path();

		self.cache.lock().await.store(&cache_key, patterns_path.clone()).await;
		Ok(patterns_path)
	}

	async fn get_events_db(&self, aspect_id: &AspectId) -> Result<turso::Database> {
		// Only the path is cached per handle; the open database lives in the process-wide cache
		// alone, so the idle sweep can really close it (see `cached_legacy`).
		let path = self.get_events_db_path(aspect_id).await?;
		if let Some(db) = cached_legacy(&path) {
			return Ok(db);
		}
		self.get_aspect(aspect_id).await?.events().await
	}

	async fn get_events_db_path(&self, aspect_id: &AspectId) -> Result<String> {
		let cache_key = format!("events_db_path_{aspect_id}");
		if let Some(path) = self.cache.lock().await.get::<String>(&cache_key).await {
			return Ok(path);
		}

		let events_db_path = self.get_aspect(aspect_id).await?.events_path();

		self.cache.lock().await.store(&cache_key, events_db_path.clone()).await;
		Ok(events_db_path)
	}

	async fn get_unprocessed_events_db(&self, aspect_id: &AspectId) -> Result<turso::Database> {
		// Only the path is cached per handle; the open database lives in the process-wide cache
		// alone, so the idle sweep can really close it (see `cached_legacy`).
		let path = self.get_unprocessed_events_db_path(aspect_id).await?;
		if let Some(db) = cached_legacy(&path) {
			return Ok(db);
		}
		self.get_aspect(aspect_id).await?.unprocessed_events().await
	}

	async fn get_unprocessed_events_db_path(&self, aspect_id: &AspectId) -> Result<String> {
		let cache_key = format!("unprocessed_events_db_path_{aspect_id}");
		if let Some(path) = self.cache.lock().await.get::<String>(&cache_key).await {
			return Ok(path);
		}

		let events_db_path = self.get_aspect(aspect_id).await?.unprocessed_events_path();

		self.cache.lock().await.store(&cache_key, events_db_path.clone()).await;
		Ok(events_db_path)
	}

	async fn get_processed_events_db(&self, aspect_id: &AspectId) -> Result<turso::Database> {
		// Only the path is cached per handle; the open database lives in the process-wide cache
		// alone, so the idle sweep can really close it (see `cached_legacy`).
		let path = self.get_processed_events_db_path(aspect_id).await?;
		if let Some(db) = cached_legacy(&path) {
			return Ok(db);
		}
		self.get_aspect(aspect_id).await?.processed_events().await
	}

	async fn get_processed_events_db_path(&self, aspect_id: &AspectId) -> Result<String> {
		let cache_key = format!("processed_events_db_path_{aspect_id}");
		if let Some(path) = self.cache.lock().await.get::<String>(&cache_key).await {
			return Ok(path);
		}

		let events_db_path = self.get_aspect(aspect_id).await?.processed_events_path();

		self.cache.lock().await.store(&cache_key, events_db_path.clone()).await;
		Ok(events_db_path)
	}

	async fn get_correlations_db(&self, aspect_id: &AspectId) -> Result<turso::Database> {
		// Only the path is cached per handle; the open database lives in the process-wide cache
		// alone, so the idle sweep can really close it (see `cached_legacy`).
		let path = self.get_correlations_db_path(aspect_id).await?;
		if let Some(db) = cached_legacy(&path) {
			return Ok(db);
		}
		self.get_aspect(aspect_id).await?.correlations().await
	}

	async fn get_correlations_db_path(&self, aspect_id: &AspectId) -> Result<String> {
		let cache_key = format!("correlations_db_path_{aspect_id}");
		if let Some(path) = self.cache.lock().await.get::<String>(&cache_key).await {
			return Ok(path);
		}

		let correlations_path = self.get_aspect(aspect_id).await?.correlations_path();

		self.cache.lock().await.store(&cache_key, correlations_path.clone()).await;
		Ok(correlations_path)
	}

	async fn get_dictionary_db(&self, aspect_id: &AspectId, dictionary_name: &str) -> Result<turso::Database> {
		let cache_key = format!("dictionary_db_path_{aspect_id}_{dictionary_name}");
		if let Some(path) = self.cache.lock().await.get::<String>(&cache_key).await {
			if let Some(db) = cached_legacy(&path) {
				return Ok(db);
			}
		}
		let mut aspect = self.get_aspect(aspect_id).await?;
		let db = aspect.dictionary(dictionary_name).await?;
		let path = Self::aspect_dictionaries_db_path(&self.name, aspect.subject_name(), aspect.name(), dictionary_name)?;
		self.cache.lock().await.store(&cache_key, path).await;
		Ok(db)
	}

	/// Check if database is currently locked
	/// Returns true if locked, false if available
	/// Uses a minimal timeout (100ms) to avoid blocking
	async fn is_locked(&self) -> bool {
		// Try to get a connection and begin a transaction with minimal timeout
		match self.metadata.connect() {
			Ok(conn) => {
				// Set minimal busy timeout for this check
				let _ = conn.execute("PRAGMA busy_timeout=100", turso::params![]).await;

				// Try to begin a concurrent transaction
				match conn.execute("BEGIN CONCURRENT", turso::params![]).await {
					Ok(_) => {
						// Successfully got lock, clean up and return false (not locked)
						let _ = conn.execute("ROLLBACK", turso::params![]).await;
						drop(conn);
						false
					}
					Err(e) => {
						// Lock contention surfaces as `Busy`; under MVCC an aborted commit
						// dependency surfaces as `BusySnapshot` (turso 0.8+). Match the variants,
						// not the message text, which changes between releases.
						drop(conn);
						matches!(e, turso::Error::Busy(_) | turso::Error::BusySnapshot(_))
					}
				}
			}
			Err(_) => {
				// Connection failed, treat as locked
				true
			}
		}
	}

	/// Check if a specific measurement database is locked
	/// This is more accurate for plot updates since `analyze_range` queries the measurement DB
	/// CRITICAL: This must NOT load/initialize the aspect database as that's expensive!
	/// Instead, we check the database file directly.
	async fn is_measurement_db_locked(&self, aspect_id: &AspectId) -> bool {
		// Build the measurement database path directly from aspect_id (without loading metadata)
		let _data_dir = Self::get_data_dir();

		// Get aspect details from cache to find the database path
		// If not cached, we can't check it, so return false to allow the import to proceed
		let Ok(measurement_db_path) = self.get_measurement_db_path(aspect_id).await else {
			// Can't determine path, assume not locked to avoid blocking
			return false;
		};

		// Try to create a fresh connection to just this measurement database
		match turso::Builder::new_local(&measurement_db_path).build().await {
			Ok(measurement_db) => {
				// Try to get a connection with minimal timeout
				match measurement_db.connect() {
					Ok(conn) => {
						// Set minimal busy timeout for this check (100ms)
						let _ = conn.execute("PRAGMA busy_timeout=100", turso::params![]).await;

						// Try to begin a concurrent transaction
						match conn.execute("BEGIN CONCURRENT", turso::params![]).await {
							Ok(_) => {
								// Successfully got lock, clean up and return false (not locked)
								let _ = conn.execute("ROLLBACK", turso::params![]).await;
								drop(conn);
								false
							}
							Err(e) => {
								// Lock contention surfaces as `Busy`; under MVCC an aborted commit
								// dependency surfaces as `BusySnapshot` (turso 0.8+). Match the variants,
								// not the message text, which changes between releases.
								drop(conn);
								matches!(e, turso::Error::Busy(_) | turso::Error::BusySnapshot(_))
							}
						}
					}
					Err(_) => {
						// Connection failed, treat as locked
						true
					}
				}
			}
			Err(_) => {
				// Couldn't build database, assume not locked to avoid blocking
				false
			}
		}
	}
}

impl Database {
	/// Ensure `aspects.storage_mode` exists on this database's metadata
	/// (slice D-S19): the column is in the wireframe for new databases, and
	/// a database created before it gains it here, following the
	/// `compression_config` pattern — the duplicate-column error of a
	/// database that already has it is ignored.
	async fn ensure_storage_mode_column(&self) {
		if let Ok(conn) = Self::begin_concurrent(&self.metadata, &self.metadata_path, Some(self.cache.clone())).await {
			conn.as_ref().execute("ALTER TABLE aspects ADD COLUMN storage_mode TEXT", turso::params![]).await.ok();
			Self::commit_concurrent(&conn).await.ok();
		}
	}

	/// The storage mode recorded for `aspect_id` at its creation (slice
	/// D-S19): seal-backed aspects read and write through the seal store,
	/// every other aspect through its `measurements.db`. A missing row or a
	/// pre-S19 database (no column, or a `NULL` value) is rows mode.
	///
	/// # Errors
	///
	/// If the metadata database cannot be queried for a reason other than
	/// the aspect or the column being absent.
	pub async fn aspect_storage_mode(&self, aspect_id: &AspectId) -> Result<crate::StorageMode> {
		// The storage mode decides which write guards apply, so a lookup that
		// merely failed must not answer "rows mode": every guard would then be
		// skippable on a seal-backed aspect (#801). Only two shapes honestly mean
		// rows mode: the column is absent (a database created before D-S19), and
		// the row or its value is missing. Anything else propagates.
		let conn = Self::begin_concurrent(&self.metadata, &self.metadata_path, Some(self.cache.clone())).await?;
		let probe = conn.as_ref().query("SELECT COUNT(*) FROM pragma_table_info('aspects') WHERE name = 'storage_mode'", turso::params![]).await;
		let has_column = match probe {
			Ok(mut rows) => match rows.next().await {
				Ok(Some(row)) => matches!(row.get_value(0)?, turso::Value::Integer(count) if count > 0),
				Ok(None) => false,
				Err(error) => {
					Self::commit_concurrent(&conn).await.ok();
					return Err(anyhow::anyhow!("the storage-mode column probe failed: {error}"));
				}
			},
			Err(error) => {
				Self::commit_concurrent(&conn).await.ok();
				return Err(anyhow::anyhow!("the storage-mode column probe failed: {error}"));
			}
		};
		if !has_column {
			Self::commit_concurrent(&conn).await.ok();
			return Ok(crate::StorageMode::Rows);
		}
		let res = conn.as_ref().query("SELECT storage_mode FROM aspects WHERE id = ?", turso::params![aspect_id.as_uuid().to_string()]).await;
		let mode = match res {
			Ok(mut rows) => {
				let value = match rows.next().await? {
					Some(row) => match row.get_value(0)? {
						turso::Value::Text(text) => Some(text),
						_ => None,
					},
					None => None,
				};
				value.as_deref().map_or(crate::StorageMode::Rows, |text| crate::StorageMode::parse(Some(text)))
			}
			Err(error) => {
				Self::commit_concurrent(&conn).await.ok();
				return Err(anyhow::anyhow!("the storage-mode lookup for aspect {aspect_id} failed: {error}"));
			}
		};
		Self::commit_concurrent(&conn).await.ok();
		Ok(mode)
	}

	/// `true` when `aspect_id` is seal-backed (slice D-S19).
	///
	/// # Errors
	///
	/// As [`aspect_storage_mode`](Self::aspect_storage_mode).
	pub async fn is_seal_backed(&self, aspect_id: &AspectId) -> Result<bool> {
		Ok(self.aspect_storage_mode(aspect_id).await?.is_seal_backed())
	}

	/// This database's seal store (slice D-S19), opened on first use and
	/// held by this handle: the root at `{db}/segments_v2/`, scoped
	/// `(db, 'legacy')`. Clones of this handle share the one open, and so
	/// do the other handles of the same database in this process (slice
	/// D-S20, see `SEAL_STORES`): a root can be open only once, and
	/// `analyze_range`'s per-chunk reopened handles must reach the store
	/// the ingest handle opened, not refuse it as locked.
	///
	/// # Errors
	///
	/// As [`crate::legacy_seal::open_store`].
	pub async fn seal_store(&self) -> Result<Arc<crate::SegmentStore>> {
		let mut held = self.seal_store.lock().await;
		if let Some(store) = held.as_ref() {
			return Ok(store.clone());
		}
		let db_dir = Path::new(&self.metadata_path).parent().ok_or_else(|| anyhow::anyhow!("metadata path {} has no parent directory", self.metadata_path))?;
		// The registry lock is held across the open, so two handles racing
		// their first use share the one open instead of the second failing
		// on the root's LOCK.
		let mut registry = SEAL_STORES.lock().await;
		let root = crate::legacy_seal::segments_root(db_dir);
		if let Some(store) = registry.get(&root).and_then(std::sync::Weak::upgrade) {
			*held = Some(store.clone());
			return Ok(store);
		}
		let store = Arc::new(crate::legacy_seal::open_store(&self.name, db_dir).await?);
		registry.insert(root, Arc::downgrade(&store));
		*held = Some(store.clone());
		Ok(store)
	}

	/// The `(earliest, latest)` timestamps a seal-backed aspect holds, from
	/// its seal store's rollup (slice D-S19): both `None` when it holds no
	/// rows.
	///
	/// # Errors
	///
	/// If the seal store cannot answer for the aspect.
	pub async fn seal_time_range(&self, aspect_id: &AspectId) -> Result<(Option<DateTime<Utc>>, Option<DateTime<Utc>>)> {
		let store = self.seal_store().await?;
		let stats = store.aspect_stats(&crate::legacy_seal::aspect_key(aspect_id)).await?;
		drop(store);
		Ok(match stats.time_range {
			Some((min, max)) => (DateTime::from_timestamp_millis(min), DateTime::from_timestamp_millis(max)),
			None => (None, None),
		})
	}

	/// The pending change-log rows of a seal-backed aspect (slice D-S20):
	/// one row per seal-store commit not yet acknowledged by the batch
	/// consumer, in epoch order, each carrying the commit's time span (in
	/// milliseconds, the legacy timestamp unit) and its row count. This replaces the per-timestamp
	/// unbatched queue for seal-backed aspects; a rows-mode aspect has no
	/// change log and reads as no changes (its consumer uses the queue).
	///
	/// # Errors
	///
	/// If the seal store cannot answer for the aspect.
	pub async fn seal_changes(&self, aspect_id: &AspectId) -> Result<Vec<crate::SegmentChange>> {
		if !self.is_seal_backed(aspect_id).await? {
			return Ok(Vec::new());
		}
		let store = self.seal_store().await?;
		store.changes_since(&crate::legacy_seal::aspect_key(aspect_id), 0).await
	}

	/// Acknowledge a seal-backed aspect's change-log rows at or below
	/// `through_epoch` (slice D-S20): the batch consumer calls this once
	/// it has batched the changes it read, as a queue consumer dequeues
	/// what it batched. A no-op for a rows-mode aspect.
	///
	/// # Errors
	///
	/// If the seal store's acknowledgement commit fails.
	pub async fn ack_seal_changes(&self, aspect_id: &AspectId, through_epoch: u64) -> Result<()> {
		if !self.is_seal_backed(aspect_id).await? {
			return Ok(());
		}
		let store = self.seal_store().await?;
		store.ack_changes(&crate::legacy_seal::aspect_key(aspect_id), through_epoch).await
	}

	/// The cache key of an aspect's earliest measurement timestamp.
	fn earliest_measurement_cache_key(aspect_id: &AspectId) -> String {
		format!("metadata_earliest_measurement_{}", aspect_id.as_uuid())
	}

	/// Forget the cached earliest measurement of `aspect_id`, after rows were committed
	/// that may be earlier (crash-consistency design, S18).
	///
	/// The cache belongs to this `Database` (and its clones): another instance, such as
	/// the one a weft-tui action or another pipeline opened, keeps its own copy, which
	/// this does not reach, for up to its lifetime of 10 minutes. The queue consumer does
	/// not rely on it: it reads the earliest measurement with
	/// [`get_earliest_measurement_uncached`](Self::get_earliest_measurement_uncached).
	pub(crate) async fn forget_cached_earliest_measurement(&self, aspect_id: &AspectId) {
		self.cache.lock().await.invalidate(&Self::earliest_measurement_cache_key(aspect_id)).await;
	}

	/// The earliest stored measurement of `aspect_id`, read from the rows (one `MIN`
	/// query), bypassing and leaving untouched the cache that
	/// [`get_earliest_measurement`](DatabaseStructure::get_earliest_measurement) reads.
	///
	/// The queue consumer aligns its windows on this value (crash-consistency design,
	/// S18). A stale one, cached before a backfill committed rows earlier than it (by this
	/// or another `Database` instance, which each cache on their own), put the backfill's
	/// timestamps before the consumer's base, where they have no window, and the consumer
	/// cleared them from the queue: the backfilled rows were never batched.
	///
	/// # Errors
	///
	/// If the aspect's measurement database cannot be opened or queried.
	pub async fn get_earliest_measurement_uncached(&self, aspect_id: &AspectId) -> Result<Option<DateTime<Utc>>> {
		if self.is_seal_backed(aspect_id).await? {
			return Ok(self.seal_time_range(aspect_id).await?.0);
		}
		let db = self.get_measurement_db(aspect_id).await?;
		let db_path = self.get_measurement_db_path(aspect_id).await?;
		let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
		drop(db);
		let res = conn.as_ref().query("SELECT MIN(timestamp) FROM measurements", turso::params![]).await;

		let timestamp = match res {
			Ok(mut rows) => {
				if let Some(row) = rows.next().await? {
					// Check if the value is null (empty table)
					let value = row.get_value(0)?;
					if matches!(value, turso::Value::Null) {
						None
					} else {
						let timestamp_str = Self::value_to_string(&value, "Earliest Measurement Timestamp").await?;
						if timestamp_str.is_empty() {
							return Ok(None);
						}
						// Parse as milliseconds (i64) instead of RFC3339
						let timestamp_millis: i64 = timestamp_str.parse().map_err(|e| anyhow::anyhow!("Invalid timestamp format: {e}"))?;
						let timestamp = DateTime::from_timestamp_millis(timestamp_millis).ok_or_else(|| anyhow::anyhow!("Invalid timestamp"))?;
						Some(timestamp)
					}
				} else {
					None
				}
			}
			Err(e) => {
				let _ = Self::rollback_concurrent(&conn).await;
				return Err(anyhow::anyhow!("SQL execution failure 18: in get_earliest_measurement: `{e}`"));
			}
		};

		Self::commit_concurrent(&conn).await?;
		Ok(timestamp)
	}

	/// DDL-safe version that uses a direct `turso::Connection` for schema creation
	/// DDL operations (CREATE TABLE) may not work well with BEGIN CONCURRENT transactions
	/// Note: Tables have no indexes to support MVCC (turso MVCC doesn't support indexes yet)
	async fn wireframe_metadata_database_direct(conn: &turso::Connection) -> Result<Vec<Transaction>> {
		tracing::debug!("Connecting to database for table creation...");

		tracing::debug!("Creating transactions table...");
		conn.execute(
			r"CREATE TABLE IF NOT EXISTS transactions (
				id TEXT NOT NULL,
				message TEXT NOT NULL,
				created_at INTEGER NOT NULL
			)",
			turso::params![],
		)
		.await
		.map_err(|e| anyhow::anyhow!("Failed to create transactions table: {e}"))?;
		tracing::debug!("Transactions table created");

		tracing::debug!("Creating database table...");
		conn.execute(
			r"CREATE TABLE IF NOT EXISTS database (
				id TEXT NOT NULL,
				name TEXT NOT NULL,
				created_at INTEGER NOT NULL,
				metadata_path TEXT NOT NULL
			)",
			turso::params![],
		)
		.await
		.map_err(|e| anyhow::anyhow!("Failed to create database table: {e}"))?;
		tracing::debug!("Database table created");

		tracing::debug!("Creating subjects table...");
		conn.execute(
			r"CREATE TABLE IF NOT EXISTS subjects (
				id TEXT NOT NULL,
				database_id TEXT NOT NULL,
				name TEXT NOT NULL,
				created_at INTEGER NOT NULL
			)",
			turso::params![],
		)
		.await
		.map_err(|e| anyhow::anyhow!("Failed to create subjects table: {e}"))?;
		tracing::debug!("Subjects table created");

		tracing::debug!("Creating aspects table...");
		conn.execute(
			r"CREATE TABLE IF NOT EXISTS aspects (
				id TEXT NOT NULL,
				subject_id TEXT NOT NULL,
				database_id TEXT NOT NULL,
				name TEXT NOT NULL,
				table_name TEXT NOT NULL,
				resolution TEXT NOT NULL,
				created_at INTEGER NOT NULL,
				earliest_measurement TEXT,
				latest_measurement TEXT,
				compression_config TEXT,
				storage_mode TEXT
			)",
			turso::params![],
		)
		.await
		.map_err(|e| anyhow::anyhow!("Failed to create aspects table: {e}"))?;
		tracing::debug!("Aspects table created");

		// Add compression_config column for existing databases (migration)
		conn.execute("ALTER TABLE aspects ADD COLUMN compression_config TEXT", turso::params![]).await.ok(); // Ignore error if column already exists

		// Add storage_mode column for existing databases (migration, slice D-S19)
		conn.execute("ALTER TABLE aspects ADD COLUMN storage_mode TEXT", turso::params![]).await.ok(); // Ignore error if column already exists

		tracing::debug!("Creating unbatched_measurements table...");
		conn.execute(
			r"CREATE TABLE IF NOT EXISTS unbatched_measurements (
				aspect_id TEXT NOT NULL,
				data_timestamp INTEGER NOT NULL,
				queued_at INTEGER NOT NULL,
				UNIQUE(aspect_id, data_timestamp)
			)",
			turso::params![],
		)
		.await
		.map_err(|e| anyhow::anyhow!("Failed to create unbatched_measurements table: {e}"))?;
		tracing::debug!("Unbatched measurements table created");

		tracing::debug!("All tables created successfully");

		Ok(vec![Transaction::new(None, "Create transactions table".to_string()), Transaction::new(None, "Create database table".to_string()), Transaction::new(None, "Create subjects table".to_string()), Transaction::new(None, "Create aspects table".to_string()), Transaction::new(None, "Create unbatched_measurements table".to_string())])
	}

	/// Build a new database's `metadata.db` at `path` (inside its build directory): run
	/// the DDL, then commit the `database` row, recording `metadata_path` (the final path),
	/// together with the audit rows for the DDL and the insert.
	///
	/// The Turso database is opened directly, not through the connection cache, and every
	/// handle is dropped before this returns, so the build directory can be renamed (Windows
	/// refuses to rename a directory with open files) and the database is next opened, cold,
	/// at its final path.
	async fn build_metadata_database(path: &Path, db_id: DatabaseId, name: &str, metadata_path: &str) -> Result<()> {
		let path = path.to_str().ok_or_else(|| anyhow::anyhow!("database path {} is not UTF-8", path.display()))?;
		tracing::debug!("Creating Turso database at: {path}");
		let turso_db = Builder::new_local(path).build().await?;
		Self::configure_database_for_mvcc(&turso_db).await?;

		// For DDL operations (CREATE TABLE), use a direct connection without BEGIN CONCURRENT
		// DDL operations may not be compatible with MVCC concurrent transactions
		let schema_conn = turso_db.connect()?;
		let mut transactions = Self::wireframe_metadata_database_direct(&schema_conn).await.map_err(|e| anyhow::anyhow!("Failed to create metadata tables: {e}"))?;
		drop(schema_conn);
		transactions.push(Transaction::new(None, "Insert database metadata".to_string()));

		// Now use BEGIN CONCURRENT for data operations (INSERT)
		let conn = Self::begin_concurrent(&turso_db, path, None).await?;
		let mut written = conn.as_ref().execute("INSERT INTO database (id, name, created_at, metadata_path) VALUES (?, ?, ?, ?)", turso::params![db_id.as_uuid().to_string(), name.to_string(), i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX), metadata_path.to_string()]).await.map(drop);
		for transaction in &transactions {
			if written.is_err() {
				break;
			}
			written = conn.as_ref().execute("INSERT INTO transactions (id, message, created_at) VALUES (?, ?, ?)", turso::params![transaction.id().as_uuid().to_string(), transaction.message().to_string(), transaction.created_at().timestamp_millis()]).await.map(drop);
		}
		if let Err(e) = written {
			Self::rollback_after_error(&conn).await;
			return Err(anyhow::anyhow!("SQL execution failure 9: `{e}`"));
		}
		Self::commit_concurrent(&conn).await?;
		drop(conn);
		drop(turso_db);
		Ok(())
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DatabaseId(Uuid);

impl DatabaseId {
	#[must_use]
	pub fn new() -> Self {
		Self(Uuid::new_v4())
	}

	#[must_use]
	pub const fn from_uuid(uuid: Uuid) -> Self {
		Self(uuid)
	}

	#[must_use]
	pub const fn as_uuid(&self) -> Uuid {
		self.0
	}
}

impl Display for DatabaseId {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		write!(f, "{}", self.0)
	}
}

impl Default for DatabaseId {
	fn default() -> Self {
		Self::new()
	}
}

/// One entry of an aspect's unbatched-measurements queue, as a queue consumer read it.
///
/// `queued_at` is part of the entry's identity: enqueuing a timestamp that is already
/// queued moves its `queued_at` strictly forward, and
/// [`dequeue_unbatched_entries`](traits::Inputs::dequeue_unbatched_entries) removes an
/// entry only while it still has the `queued_at` it was read with. So a timestamp queued
/// again after a consumer read it, such as by ingest once the timestamp's row is
/// committed, stays queued for the consumer's next run (crash-consistency design, S18).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UnbatchedEntry {
	/// The measurement timestamp the entry queues.
	pub data_timestamp: DateTime<Utc>,
	/// When the timestamp was (last) queued, in Unix milliseconds; see the type docs.
	pub queued_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseInfo {
	id: DatabaseId,
	name: String,
	path: String,
	subjects: HashMap<SubjectId, Subject>,
	#[serde(skip)]
	metadata: Option<turso::Database>,
	metadata_path: Option<String>,
}

impl PartialEq for DatabaseInfo {
	fn eq(&self, other: &Self) -> bool {
		self.id == other.id && self.name == other.name && self.path == other.path && self.subjects == other.subjects
		// Skip metadata comparison since it doesn't implement PartialEq
	}
}

impl Eq for DatabaseInfo {}

#[derive(Debug, Clone, Default)]
pub struct DatabaseStats {
	pub subject_count: usize,
	pub aspect_count: usize,
}

impl DatabaseInfo {
	#[must_use]
	pub fn new(name: String, path: String) -> Self {
		Self { id: DatabaseId::default(), name, path, subjects: HashMap::new(), metadata: None, metadata_path: None }
	}

	#[must_use]
	pub const fn id(&self) -> DatabaseId {
		self.id
	}

	pub const fn set_id(&mut self, id: DatabaseId) {
		self.id = id;
	}

	#[must_use]
	pub fn name(&self) -> &str {
		&self.name
	}

	#[must_use]
	pub fn path(&self) -> &str {
		&self.path
	}

	pub fn add_subject(&mut self, subject: Subject) {
		self.subjects.insert(subject.id(), subject);
	}

	#[must_use]
	pub const fn subjects(&self) -> &HashMap<SubjectId, Subject> {
		&self.subjects
	}

	#[must_use]
	pub const fn metadata(&self) -> Option<&turso::Database> {
		self.metadata.as_ref()
	}

	pub fn set_metadata(&mut self, turso_db: Option<turso::Database>) {
		self.metadata = turso_db;
	}

	#[must_use]
	pub const fn metadata_path(&self) -> &Option<String> {
		&self.metadata_path
	}

	pub fn set_metadata_path(&mut self, path: Option<String>) {
		self.metadata_path = path;
	}

	pub const fn subjects_mut(&mut self) -> &mut HashMap<SubjectId, Subject> {
		&mut self.subjects
	}

	/// Get subject by name
	#[must_use]
	pub fn get_subject_by_name(&self, name: &str) -> Option<&Subject> {
		self.subjects.values().find(|s| s.name() == name)
	}

	/// Get total number of aspects across all subjects
	#[must_use]
	pub fn total_aspects(&self) -> usize {
		self.subjects.values().map(|s| s.aspects().len()).sum()
	}

	/// Check if database is empty (no subjects)
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.subjects.is_empty()
	}

	/// Get creation timestamp if available
	///
	/// # Errors
	/// - If database connection fails
	/// - If timestamp parsing fails
	pub async fn get_creation_time(&self) -> Result<Option<DateTime<Utc>>> {
		if let Some(turso_db) = &self.metadata {
			if let Some(cache_key) = &self.metadata_path {
				let conn = Database::begin_concurrent(turso_db, cache_key, None).await?;
				let res = conn.as_ref().query("SELECT created_at FROM database WHERE name = ?", turso::params![self.name.clone()]).await;
				let timestamp = match res {
					Ok(mut rows) => {
						tracing::debug!("Querying creation time for database '{}'", self.name);
						if let Some(row) = rows.next().await? {
							let timestamp_str = Database::value_to_string(&row.get_value(0)?, "Creation Timestamp").await?;
							if timestamp_str.is_empty() {
								Database::commit_concurrent(&conn).await?;
								return Ok(None);
							}
							DateTime::parse_from_rfc3339(&timestamp_str)?.with_timezone(&Utc)
						} else {
							Database::commit_concurrent(&conn).await?;
							return Ok(None);
						}
					}
					Err(e) => {
						Database::rollback_after_error(&conn).await;
						return Err(anyhow::anyhow!("SQL execution failure 21: in get_creation_time: `{e}`"));
					}
				};

				Database::commit_concurrent(&conn).await?;
				return Ok(Some(timestamp));
			}
		}
		Ok(None)
	}

	/// Get database size statistics
	///
	/// # Errors
	/// - If database connection fails
	/// - If count parsing fails
	pub async fn get_size_stats(&self) -> Result<DatabaseStats> {
		let Some(metadata_db) = &self.metadata else {
			bail!("Metadata database connection not available");
		};

		let Some(metadata_db_path) = &self.metadata_path else {
			bail!("Metadata database path not found");
		};

		let mut stats = DatabaseStats::default();

		let conn = Database::begin_concurrent(metadata_db, metadata_db_path, None).await?;

		let mut subject_rows = conn.as_ref().query("SELECT COUNT(*) as count FROM subjects", ()).await;
		match subject_rows {
			Ok(ref mut rows) => {
				if let Some(row) = rows.next().await? {
					let count_str = Database::value_to_string(&row.get_value(0)?, "Count").await?;
					stats.subject_count = count_str.parse::<usize>()?;
				}
			}
			Err(e) => {
				Database::rollback_after_error(&conn).await;
				return Err(anyhow::anyhow!("SQL execution failure 22: in get_size_stats: `{e}`"));
			}
		}

		// Count aspects
		let mut aspect_rows = conn.as_ref().query("SELECT COUNT(*) as count FROM aspects", ()).await;
		match aspect_rows {
			Ok(ref mut rows) => {
				if let Some(row) = rows.next().await? {
					let count_str = Database::value_to_string(&row.get_value(0)?, "Count").await?;
					stats.aspect_count = count_str.parse::<usize>()?;
				}
			}
			Err(e) => {
				Database::rollback_after_error(&conn).await;
				return Err(anyhow::anyhow!(" 13: in get_size_stats: `{e}`"));
			}
		}

		Database::commit_concurrent(&conn).await?;
		Ok(stats)
	}

	/// Converts the database to a JSON string representation.
	///
	/// # Errors
	///
	/// Returns an error if the serialization fails.
	pub fn to_json_str(&self) -> Result<String> {
		Ok(serde_json::to_string_pretty(self)?)
	}
}

#[cfg(test)]
mod idle_close_tests {
	use std::time::Duration;

	use super::idle_close_from;

	#[test]
	fn idle_close_defaults_to_five_minutes_and_zero_disables() {
		assert_eq!(idle_close_from(None), Some(Duration::from_secs(300)));
		assert_eq!(idle_close_from(Some("")), Some(Duration::from_secs(300)));
		assert_eq!(idle_close_from(Some("0")), None);
		assert_eq!(idle_close_from(Some(" 60 ")), Some(Duration::from_secs(60)));
		assert_eq!(idle_close_from(Some("soon")), Some(Duration::from_secs(300)));
	}

	use super::{conn_pool, sweep_idle, CONNECTION_DATABASES};
	use crate::{database::traits::Connection as _, Database, DatabaseStructure};

	/// Sweep only `path`'s cache entry, so tests running beside this one keep theirs.
	async fn sweep_one(path: &str, after: Duration) -> bool {
		let mut cache = CONNECTION_DATABASES.lock().await;
		let mut mine: std::collections::HashMap<String, turso::Database> = cache.remove(path).into_iter().map(|db| (path.to_string(), db)).collect();
		let swept = sweep_idle(&mut mine, after, std::time::Instant::now()) == 1;
		cache.extend(mine);
		swept
	}

	async fn insert(db: &turso::Database, x: i64) -> anyhow::Result<()> {
		let conn = Database::begin_concurrent(db, "idle", None).await?;
		conn.as_ref().execute("INSERT INTO t VALUES (?1)", turso::params![x]).await?;
		Database::commit_concurrent(&conn).await?;
		Ok(())
	}

	async fn count(db: &turso::Database) -> anyhow::Result<i64> {
		let conn = db.connect()?;
		let mut rows = conn.query("SELECT COUNT(*) FROM t", ()).await?;
		let row = rows.next().await?.ok_or_else(|| anyhow::anyhow!("no row"))?;
		Ok(row.get::<i64>(0)?)
	}

	async fn open_with_table(path: &str) -> anyhow::Result<turso::Database> {
		let (db, _) = Database::get_or_create_turso_database(path).await?;
		let conn = Database::begin_immediate(&db).await?;
		conn.as_ref().execute("CREATE TABLE IF NOT EXISTS t (x INTEGER)", ()).await?;
		Database::commit_immediate(&conn).await?;
		Ok(db)
	}

	/// A cold open whose DDL never committed reports `was_new` again after an idle sweep, so
	/// the caller retries the DDL; once it is marked as wireframed, a reopen does not.
	/// The 2-second window (2.2 s sleeps, not the original 200/300 ms) is deliberate:
	/// `sweep_one` waits on the process-wide `CONNECTION_DATABASES` async mutex, which other
	/// tests hold across cold opens and a `yield_now();` 200 ms measured the scheduler, not
	/// the invariant.
	#[tokio::test]
	async fn a_reopen_retries_ddl_until_it_is_marked_wireframed() -> anyhow::Result<()> {
		let dir = tempfile::tempdir()?;
		let path = dir.path().join("ddl.db").to_string_lossy().to_string();
		let (db, was_new) = Database::get_or_create_turso_database(&path).await?;
		assert!(was_new);
		// The caller's DDL fails here: nothing is marked.
		drop(db);
		tokio::time::sleep(Duration::from_millis(2200)).await;
		assert!(sweep_one(&path, Duration::from_secs(2)).await);
		assert!(std::path::Path::new(&path).exists());
		let (db, was_new) = Database::get_or_create_turso_database(&path).await?;
		assert!(was_new, "a file whose DDL never committed was reported as wireframed");
		Database::mark_wireframed(&path);
		drop(db);
		tokio::time::sleep(Duration::from_millis(2200)).await;
		assert!(sweep_one(&path, Duration::from_secs(2)).await);
		let (db, was_new) = Database::get_or_create_turso_database(&path).await?;
		assert!(!was_new, "a wireframed file reran its DDL after an idle sweep");
		drop(db);
		super::clear_connection_cache_by_name(&path).await;
		Ok(())
	}

	/// A file used only through a clone (never through the handle cache, as `DatabaseCache`
	/// clones are) is busy, and the sweep must leave it and its pool alone. It used to be
	/// swept on the first pass, and every later transaction opened a cold connection.
	///
	/// The 2-second window (2.2 s sleeps, not the original 200/300 ms) is deliberate:
	/// `sweep_one` waits on the process-wide `CONNECTION_DATABASES` async mutex, which other
	/// tests hold across cold opens and a `yield_now();` 200 ms measured the scheduler, not
	/// the invariant.
	#[tokio::test]
	async fn a_file_used_through_a_clone_is_not_swept() -> anyhow::Result<()> {
		let dir = tempfile::tempdir()?;
		let path = dir.path().join("busy.db").to_string_lossy().to_string();
		let clone = open_with_table(&path).await?;
		tokio::time::sleep(Duration::from_millis(2200)).await;
		for x in 0..20 {
			insert(&clone, x).await?;
		}
		assert!(!sweep_one(&path, Duration::from_secs(2)).await, "a busy file was swept");
		assert!(conn_pool::is_pooled(&clone, conn_pool::Role::Legacy), "the busy file lost its pool");
		assert_eq!(conn_pool::idle_count(&clone, conn_pool::Role::Legacy), Some(1), "transactions did not share one connection");

		tokio::time::sleep(Duration::from_millis(2200)).await;
		assert!(sweep_one(&path, Duration::from_secs(2)).await, "a genuinely idle file was kept");
		assert!(!conn_pool::is_pooled(&clone, conn_pool::Role::Legacy));
		super::clear_connection_cache_by_name(&path).await;
		Ok(())
	}

	/// Reopening a swept file while an old clone is alive gives the same live database (no
	/// second instance) with a working pool, and transactions on it reuse one connection.
	/// The 2-second window (2.2 s sleeps, not the original 200/300 ms) is deliberate:
	/// `sweep_one` waits on the process-wide `CONNECTION_DATABASES` async mutex, which other
	/// tests hold across cold opens and a `yield_now();` 200 ms measured the scheduler, not
	/// the invariant.
	#[tokio::test]
	async fn a_reopen_after_a_sweep_shares_the_live_database_and_pools_again() -> anyhow::Result<()> {
		let dir = tempfile::tempdir()?;
		let path = dir.path().join("reopen.db").to_string_lossy().to_string();
		let old = open_with_table(&path).await?;
		insert(&old, 1).await?;
		tokio::time::sleep(Duration::from_millis(2200)).await;
		assert!(sweep_one(&path, Duration::from_secs(2)).await);

		let (new, _) = Database::get_or_create_turso_database(&path).await?;
		assert!(conn_pool::is_pooled(&new, conn_pool::Role::Legacy), "the reopen is not pooled");
		assert!(!conn_pool::is_pooled(&old, conn_pool::Role::Legacy), "the stale clone should have lost its pool");
		for x in 2..52 {
			insert(&new, x).await?;
		}
		assert_eq!(conn_pool::idle_count(&new, conn_pool::Role::Legacy), Some(1), "50 transactions after the reopen did not reuse one connection");
		// One instance: a commit through either handle is visible through the other at once.
		insert(&old, 100).await?;
		assert_eq!(count(&new).await?, 52);
		assert_eq!(count(&old).await?, 52);
		drop(old);
		super::clear_connection_cache_by_name(&path).await;
		Ok(())
	}
}

#[cfg(test)]
mod open_prune_tests {
	use super::{claim_open_prune, Config, PRUNED_ON_OPEN};
	use crate::{Database, DatabaseStructure};

	fn claimed(path: &str) -> bool {
		PRUNED_ON_OPEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(path)
	}

	#[test]
	fn a_path_claims_the_open_prune_once() {
		let path = "/nonexistent/open-prune-claim/metadata.db";
		assert!(claim_open_prune(path));
		assert!(!claim_open_prune(path));
	}

	#[tokio::test]
	#[serial_test::serial]
	async fn only_the_first_open_prunes_and_close_forgets_it() -> anyhow::Result<()> {
		crate::types::database::config::use_temp_data_dir();
		let name = format!("open_prune_{}", uuid::Uuid::new_v4().simple());
		let db = Database::new(&name).await?;
		let path = format!("{}/{name}/metadata.db", <Database as Config>::get_data_dir());
		drop(Database::existing(&name).await?);
		assert!(claimed(&path), "the first open did not prune");
		// The second open finds the path claimed, so it skips the prune.
		drop(Database::existing(&name).await?);
		assert!(!claim_open_prune(&path));
		db.close().await?;
		drop(db);
		assert!(!claimed(&path), "close kept the claim");
		Ok(())
	}
}
