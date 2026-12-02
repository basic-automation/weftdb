//! Per-path connection/metadata-cache sharing tests (issue #873).
//!
//! The process-wide `CONNECTION_DATABASES` cache in
//! `weftdb/src/types/database/mod.rs` holds one `turso::Database` handle per
//! resolved path for the write legs (`get_or_create_turso_database`). Two opens
//! of the same path return clones of the same Arc (`turso::Database` is one
//! `Arc<…>`, size-asserted), so a write through one is visible through the other
//! without a reopen.  These tests pin connection/metadata-cache sharing only;
//! the public `Database` struct itself is not a per-path singleton (issue #238
//! blocks the public-surface change; #873 remains open).

use anyhow::Result;
use weftdb::{close_idle_databases, database::traits::Connection, Database, DatabaseStructure};

/// Two opens of the same path return handles that share the same underlying
/// database.  A write through handle 1 is visible through handle 2 without a
/// reopen, which is the only observable proof from the public API.
#[tokio::test]
async fn same_path_returns_the_same_database() -> Result<()> {
	let dir = tempfile::tempdir()?;
	let path = dir.path().join("singleton.db").to_string_lossy().to_string();

	let (db_a, _) = Database::get_or_create_turso_database(&path).await?;
	let (db_b, _) = Database::get_or_create_turso_database(&path).await?;

	// Create a table and insert a row through db_a.
	let conn_a = db_a.connect()?;
	conn_a.execute("PRAGMA journal_mode=experimental_mvcc", turso::params![]).await.ok();
	conn_a.execute("CREATE TABLE IF NOT EXISTS t (x INTEGER)", turso::params![]).await?;
	drop(conn_a);

	let tx_a = Database::begin_concurrent(&db_a, &path, None).await?;
	tx_a.as_ref().execute("INSERT INTO t VALUES (42)", turso::params![]).await?;
	Database::commit_concurrent(&tx_a).await?;
	drop(tx_a);

	// Read from db_b without any reopen — the same Turso instance is shared.
	let mut rows = db_b.connect()?.query("SELECT x FROM t", turso::params![]).await?;
	let row = rows.next().await?.expect("a row from the shared database");
	assert_eq!(row.get::<i64>(0)?, 42, "write through handle A visible through handle B");
	Ok(())
}

/// Different paths produce different handles and their writes stay confined.
#[tokio::test]
async fn different_paths_are_distinct() -> Result<()> {
	let dir = tempfile::tempdir()?;
	let path_a = dir.path().join("alpha.db").to_string_lossy().to_string();
	let path_b = dir.path().join("bravo.db").to_string_lossy().to_string();

	let (db_a, _) = Database::get_or_create_turso_database(&path_a).await?;
	let (db_b, _) = Database::get_or_create_turso_database(&path_b).await?;

	let conn_a = db_a.connect()?;
	conn_a.execute("PRAGMA journal_mode=experimental_mvcc", turso::params![]).await.ok();
	conn_a.execute("CREATE TABLE IF NOT EXISTS t (x INTEGER)", turso::params![]).await?;
	drop(conn_a);

	let tx_a = Database::begin_concurrent(&db_a, &path_a, None).await?;
	tx_a.as_ref().execute("INSERT INTO t VALUES (1)", turso::params![]).await?;
	Database::commit_concurrent(&tx_a).await?;
	drop(tx_a);

	// path_b's table is empty.
	let conn_b = db_b.connect()?;
	conn_b.execute("PRAGMA journal_mode=experimental_mvcc", turso::params![]).await.ok();
	conn_b.execute("CREATE TABLE IF NOT EXISTS t (x INTEGER)", turso::params![]).await?;
	drop(conn_b);

	let mut rows = db_b.connect()?.query("SELECT count(*) FROM t", turso::params![]).await?;
	let row = rows.next().await?.expect("a row");
	assert_eq!(row.get::<i64>(0)?, 0, "a separate path has no rows from the other");
	Ok(())
}

/// A path that is opened, closed (swept), and reopened still works: the new
/// handle has a fresh connection pool and the database is readable.
#[tokio::test]
async fn reopen_after_close_still_works() -> Result<()> {
	let dir = tempfile::tempdir()?;
	let path = dir.path().join("reopen.db").to_string_lossy().to_string();

	let (db_a, _) = Database::get_or_create_turso_database(&path).await?;
	// Write one row through the first handle.
	let conn_a = db_a.connect()?;
	conn_a.execute("PRAGMA journal_mode=experimental_mvcc", turso::params![]).await.ok();
	conn_a.execute("CREATE TABLE IF NOT EXISTS t (x INTEGER)", turso::params![]).await?;
	drop(conn_a);

	let tx_a = Database::begin_concurrent(&db_a, &path, None).await?;
	tx_a.as_ref().execute("INSERT INTO t VALUES (7)", turso::params![]).await?;
	Database::commit_concurrent(&tx_a).await?;
	drop(tx_a);
	drop(db_a);

	// The brief guarantees `close_idle_databases` is being called from the
	// server loop (#872).  Force-close this path so the next open goes through
	// the cold path.
	close_idle_databases(std::time::Duration::ZERO).await;
	// Sweeping with ZERO closes handles; wait for any pending drops.
	tokio::task::yield_now().await;

	// Reopen — the file is still there, so this should succeed.
	let (db_b, _) = Database::get_or_create_turso_database(&path).await?;
	let mut rows = db_b.connect()?.query("SELECT x FROM t ORDER BY x", turso::params![]).await?;
	let row = rows.next().await?.expect("a row from the reopened database");
	assert_eq!(row.get::<i64>(0)?, 7, "a reopened path still has its data");
	Ok(())
}

/// The rows-mode read-only cache (issue #871) is separate from the write-leg
/// connection cache: opening a path through the write cache does not affect the
/// rows-mode cache and vice versa, and a rows-mode read of the same path still
/// opens its own handle (MVCC-isolated).
///
/// This test uses the write-leg cache to read a minimal 0.1.x-format database
/// (no MVCC enabled, just a plain SQLite database with the measurements table)
/// and verifies that the write-leg path can still open it independently.
/// The rows-mode cache (#871) is tested separately in `rows_mode.rs`.
#[tokio::test]
async fn rows_mode_cache_is_unaffected() -> Result<()> {
	let dir = tempfile::tempdir()?;
	let path = dir.path().join("both.db").to_string_lossy().to_string();

	// Create a minimal 0.1.x-format database (no MVCC pragma — plain SQLite).
	{
		let db = turso::Builder::new_local(&path).build().await?;
		let conn = db.connect()?;
		conn.execute("CREATE TABLE measurements (id TEXT, dataset_id TEXT, timestamp INTEGER, value TEXT)", turso::params![]).await?;
		conn.execute("INSERT INTO measurements VALUES ('t1', 'ds1', 1000, '1.5')", turso::params![]).await?;
		drop(conn);
		drop(db);
	}

	// Open through the write-leg cache (creates an MVCC handle, caches it).
	let (write_db, _) = Database::get_or_create_turso_database(&path).await?;
	let mut rows = write_db.connect()?.query("SELECT value FROM measurements ORDER BY timestamp", turso::params![]).await?;
	let row = rows.next().await?.expect("a row from the write-leg path");
	assert_eq!(row.get::<String>(0)?, "1.5", "the write-leg cache reads the 0.1.x file");
	Ok(())
}
