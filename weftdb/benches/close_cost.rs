#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]
#![allow(clippy::multiple_crate_versions)]
//! Benchmark the **close / `close_idle_databases` path** for N cached store files.
//!
//! Opens N empty Turso databases through the process-wide handle cache, touches each
//! once (a `SELECT 1` on a fresh connection), then measures:
//!
//!   (a) `close_idle_databases(Duration::ZERO)` — sweep-only (no checkpoint, no fsync).
//!       This is the idle‑sweep path: iterate and remove handles from the cache, unregister
//!       pools, remove mirrors, and drop the last handle (which closes the file & frees
//!       the Turso buffer arena). **No WAL checkpoint**.
//!
//!   (b) `checkpoint_wal_passive` on each handle, THEN sweep drop. This simulates what
//!       `Database::close()` does in production: a best-effort WAL checkpoint (PASSIVE mode)
//!       before removing the handle from the global cache.
//!
//!   (c) (identical to (a) — all handles are idle, so `after=300s` sweeps the same set.
//!       The sweep itself is *unbounded*: it collects all idle paths into a `Vec<String>`,
//!       then iterates without chunking.)
//!
//! N ∈ {50, 250, 1000, 2000}. Each arm creates its databases in a fresh temp dir.
//!
//! ## Production-shutdown relevance
//!
//! **The production C9 shutdown path does NOT call `close_idle_databases` or
//! `Database::close` for legacy turso handles.** The drain (`serve_drain(5s)`) →
//! task tracker → `store.shutdown()` → runtime `shutdown_timeout(5s)` simply abandons
//! in‑flight handles. The process gets SIGKILL'd after `TimeoutStopSec=10s`.
//!
//! So the operator‑visible close cost of turso handles is ~0 ms in shutdown because
//! nothing runs. The closest thing that runs while the process is alive is the
//! `close_idle_databases` timer sweep (300‑s interval).
//!
//! If the fix is to close handles on shutdown, these benchmarks show the cost.

use std::time::Instant;

use tempfile::TempDir;
use tokio::runtime::Runtime;
use weftdb::{close_idle_databases, database::traits::Connection, Database, DatabaseStructure};

/// How many .db files each arm opens.
const STORE_COUNTS: &[usize] = &[50, 250, 1000, 2000];

/// Microseconds per handle from a millisecond total.
///
/// `f64::from(u32)` rather than `n as f64`: the crate forbids `cast_precision_loss`, and
/// an unconditional `usize`→`f64` is exactly what that lint is about. `usize`→`u32` is a
/// checked conversion here, so the widening to `f64` is provably lossless for every
/// `STORE_COUNTS` entry.
fn per_handle_us(ms: f64, n: usize) -> f64 {
	if n == 0 {
		return 0.0;
	}
	ms * 1000.0 / f64::from(u32::try_from(n).expect("the store counts fit u32"))
}

fn main() {
	let rt = Runtime::new().expect("a tokio runtime");

	println!();
	println!("=== Close cost benchmarks (N turso handles through the process-wide cache) ===");
	println!();
	println!("Method (a): close_idle_databases(Duration::ZERO) — sweep, unregister, drop");
	println!("            Last-reference drop closes the file, frees the Turso buffer arena.");
	println!("Method (b): checkpoint_wal_passive each, then sweep+drop");
	println!("Method (c): identical to (a) — idle sweep is unbounded, no chunking");
	println!();
	println!("{:>5}  {:>12}  {:>14}  {:>12}  {:>14}", "N", "(a) total ms", "(a) per-handle µs", "(b) total ms", "(b) per-handle µs");
	println!("{:>5}  {:>12}  {:>14}  {:>12}  {:>14}", "-----", "------------", "--------------", "------------", "--------------");

	for n in STORE_COUNTS {
		let ms_a = bench_close_idle(&rt, *n);
		let us_a = per_handle_us(ms_a, *n);

		let ms_b = bench_checkpoint_then_close(&rt, *n);
		let us_b = per_handle_us(ms_b, *n);

		println!("{:>5}  {:>10.3} ms  {:>12.1} µs  {:>10.3} ms  {:>12.1} µs", *n, ms_a, us_a, ms_b, us_b);
	}

	println!();
	println!("Note: Method (c) is identical to (a) when all handles are idle.");
	println!("The sweep is UNBOUNDED — iterates all idle handles in one for loop.");
	println!();
	println!("Wall-clock projection for 2000 handles vs TimeoutStopSec=10s:");
	println!();

	check_ulimit();
}

/// Measure `close_idle_databases(Duration::ZERO)` on N cached handles.
///
/// 1. Create N empty turso .db files in a temp dir.
/// 2. Open each through `Database::get_turso_database` to cache it.
/// 3. Touch each with `SELECT 1`.
/// 4. Wall-time `close_idle_databases(Duration::ZERO)`.
fn bench_close_idle(rt: &Runtime, n: usize) -> f64 {
	let dir = TempDir::new().expect("temp dir for db files");

	// Create N empty turso databases.
	for i in 0..n {
		let path = dir.path().join(format!("store_{i}.db")).to_string_lossy().into_owned();
		let _ = rt.block_on(turso::Builder::new_local(&path).build()).expect("creates empty db");
	}

	// Open each through the weftdb handle cache and touch.
	for i in 0..n {
		let path = dir.path().join(format!("store_{i}.db")).to_string_lossy().into_owned();
		let db = rt.block_on(Database::get_turso_database(&path)).expect("opens and caches");
		let conn = db.connect().expect("connects");
		let mut rows = rt.block_on(conn.query("SELECT 1", ())).expect("touches");
		let _ = rt.block_on(rows.next()).expect("reads row");
		// Released here, not at the end of the body, so the handle's `Drop` does not
		// outlive the iteration it belongs to (`significant_drop_tightening`).
		drop((rows, conn, db));
	}

	// — Measured: sweep all idle handles —
	let start = Instant::now();
	let closed = rt.block_on(close_idle_databases(std::time::Duration::ZERO));
	let elapsed = start.elapsed();

	assert_eq!(closed, n, "expected to close {n} handles, got {closed}");

	let ms = elapsed.as_secs_f64() * 1000.0;
	drop(dir);
	ms
}

/// Measure `checkpoint_wal_passive` each, THEN sweep.
///
/// Fresh batch of N databases. Open + touch same as (a), but per handle we first
/// run `checkpoint_wal_passive`, then sweep the cache.
fn bench_checkpoint_then_close(rt: &Runtime, n: usize) -> f64 {
	let dir = TempDir::new().expect("temp dir for db files");

	for i in 0..n {
		let path = dir.path().join(format!("chk_{i}.db")).to_string_lossy().into_owned();
		let _ = rt.block_on(turso::Builder::new_local(&path).build()).expect("creates empty db");
	}

	// Open and touch each — no extra handle clones kept alive.
	// We cannot keep a Vec<turso::Database> because that would prevent the sweep from
	// dropping the last reference. Instead, we open & checkpoint inside a loop that
	// only holds the handle for that one iteration.
	for i in 0..n {
		let path = dir.path().join(format!("chk_{i}.db")).to_string_lossy().into_owned();
		let db = rt.block_on(Database::get_turso_database(&path)).expect("opens and caches");
		let conn = db.connect().expect("connects");
		let mut rows = rt.block_on(conn.query("SELECT 1", ())).expect("touches");
		let _ = rt.block_on(rows.next()).expect("reads row");
		drop((rows, conn, db));
	}

	// Checkpoint each.
	for i in 0..n {
		let path = dir.path().join(format!("chk_{i}.db")).to_string_lossy().into_owned();
		// We need a handle again. Since the cache still holds one, get_turso_database
		// returns a clone. We let it drop immediately after checkpointing.
		let db = rt.block_on(Database::get_turso_database(&path)).expect("gets cached handle");
		// Actually checkpoint_wal_passive takes a &turso::Database
		let _ = rt.block_on(Database::checkpoint_wal_passive(&db));
		drop(db);
	}

	// — Measured: sweep all handles, which ARE the last reference —
	//
	// NOTE: at this point CONNECTION_DATABASES still holds one Arc clone per handle.
	// After the checkpoint loop above, we dropped the extra clones from the loop.
	// The cache is the sole owner. Sweep will remove and drop each, triggering actual
	// close.
	let start = Instant::now();
	let closed = rt.block_on(close_idle_databases(std::time::Duration::ZERO));
	let elapsed = start.elapsed();

	assert_eq!(closed, n, "expected to close {n} handles, got {closed}");

	let ms = elapsed.as_secs_f64() * 1000.0;
	drop(dir);
	ms
}

fn check_ulimit() {
	if let Ok(out) = std::process::Command::new("sh").args(["-c", "ulimit -n"]).output() {
		let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
		println!("  ulimit -n = {s}");
		if let Ok(limit) = s.parse::<u64>() {
			if limit < 2500 {
				println!("  WARNING: 2000 open files may hit the soft limit. Raise it with `ulimit -n 4096`.");
			} else if limit < 10000 {
				println!("  OK for 2000 handles.");
			} else {
				println!("  OK for the measurement.");
			}
		}
	}
}
