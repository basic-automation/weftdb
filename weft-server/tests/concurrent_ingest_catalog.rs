#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]
#![allow(clippy::multiple_crate_versions)]
// The test keeps its `SegmentStore` handle alive for the whole test (see the
// comment in `concurrent_ingest_and_catalog_updates_under_mvcc`), so the
// early-drop suggestion this lint makes is unwanted here.
#![allow(clippy::significant_drop_tightening)]
//! Concurrent ingest + catalog updates under MVCC: runs N concurrent ingest
//! tasks writing to one aspect while another aspect is declared and a
//! store-wide reconcile sweep runs. After all tasks finish, verifies that
//! every acknowledged row is readable exactly once, no rows are lost or
//! invented, and the catalog lists every declared aspect.
//!
//! This is the property test for ROADMAP.md:217 ("Lean on production MVCC
//! concurrent writes for concurrent ingest + catalog updates under load").
//! It does not complete Phase 7 — it contributes evidence toward it.
//!
//! Pass 2 adds per-point value verification and a wall-clock timeout guard
//! so a hang fails the test instead of wedging CI. Pass 3 runs the same
//! assertions "under load" (`concurrent_ingest_and_catalog_updates_under_load`,
//! `#[ignore]`d for its wall-clock cost): sixteen times the writers, four
//! concurrent declarations and back-to-back sweeps.

use std::{
	collections::BTreeSet, sync::{
		atomic::{AtomicU64, Ordering}, Arc
	}
};

use axum::{
	body::Body, http::{Request, StatusCode}, Router
};
use bigdecimal::BigDecimal;
use tower::ServiceExt as _;
use weft_physical_type::{AspectSchema, PhysicalType, TimeUnit};
use weft_server::{app_with_state, ingest::IngestConfig, AppState};
use weftdb::SegmentStore;

/// The shape of one concurrent run: how many writers, how much each writes, and
/// how much catalog and maintenance traffic runs beside them.
#[derive(Debug, Clone, Copy)]
struct LoadShape {
	/// How many concurrent ingest clients to run.
	clients: usize,
	/// How many rows each client writes (each row as its own POST, so the server
	/// handles concurrent commit requests per client too).
	rows_per_client: usize,
	/// How many extra aspects (`temp0`, `temp1`, …) are declared concurrently.
	declares: usize,
	/// Whether the store-wide reconcile sweep repeats until every writer is done,
	/// instead of running once.
	reconcile_until_done: bool,
	/// How many times one ingest POST is tried before the test gives up on it.
	ingest_attempts: usize,
	/// The write class's in-flight byte budget, when the shape narrows it from the
	/// 256 MiB default so the admission gate refuses (and the writers retry).
	inflight_bytes: Option<u64>,
	/// Wall-clock timeout: a hang fails the test instead of wedging CI.
	/// `#[tokio::test]` does not support `timeout =` on tokio-macros 2.7.2
	/// (the version cargo 1.99.0 resolves), so we use a task-join guard.
	timeout_secs: u64,
}

impl LoadShape {
	const fn expected_rows(self) -> usize {
		self.clients * self.rows_per_client
	}
}

/// The default-suite shape: eight writers, one declaration, one sweep (#982).
const PROPERTY: LoadShape = LoadShape { clients: 8, rows_per_client: 25, declares: 1, reconcile_until_done: false, ingest_attempts: 12, inflight_bytes: None, timeout_secs: 120 };

/// The load shape: sixteen times the writers, four concurrent declarations and a
/// reconcile sweep repeated for as long as any writer runs. It is `#[ignore]`d in
/// the default suite for its wall-clock cost, not for flakiness.
const UNDER_LOAD: LoadShape = LoadShape { clients: 128, rows_per_client: 25, declares: 4, reconcile_until_done: true, ingest_attempts: 60, inflight_bytes: None, timeout_secs: 600 };

/// The load shape behind a narrow write budget: 2 KiB in flight admits about two
/// dozen of the ~85-byte one-point bodies at once, so most of the 128 writers are
/// refused `503 overloaded` at some point and must retry through `Retry-After`
/// while sweeps and declarations run. Exactly-once must still hold: a refused
/// POST commits nothing, and its retry seals once.
const UNDER_LOAD_ADMISSION: LoadShape = LoadShape { inflight_bytes: Some(2048), ingest_attempts: 240, timeout_secs: 900, ..UNDER_LOAD };

/// What one run saw, for the assertions and for the load test's summary line.
#[derive(Debug, Default)]
struct LoadReport {
	/// Ingest POSTs refused `503` and retried.
	refused_503: u64,
	/// Ingest POSTs refused `409` and retried.
	refused_409: u64,
	/// Store-wide reconcile sweeps answered `200`, `409` and `503`.
	sweeps: [u64; 3],
	/// Wall-clock time from the first spawn to the last join.
	elapsed: std::time::Duration,
}

fn schema() -> AspectSchema {
	AspectSchema::new(PhysicalType::F64, BigDecimal::from(0), TimeUnit::Seconds)
}

/// `POST uri` on `router` with a JSON body, returning status and parsed body.
async fn post_json(router: &Router, uri: &str, body: &serde_json::Value) -> (StatusCode, serde_json::Value) {
	let response = router.clone().oneshot(Request::builder().method("POST").uri(uri).header("content-type", "application/json").body(Body::from(serde_json::to_vec(body).expect("serialises the body"))).expect("builds the request")).await.expect("the router answers");
	let status = response.status();
	let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("reads the body");
	(status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
}

/// `GET uri` on `router`, returning status and parsed JSON body.
async fn get_json(router: &Router, uri: &str) -> (StatusCode, serde_json::Value) {
	let response = router.clone().oneshot(Request::builder().uri(uri).body(Body::empty()).expect("builds the request")).await.expect("the router answers");
	let status = response.status();
	let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("reads the body");
	(status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
}

/// POST one ingest batch, retrying a refusal (`503`, or `409 busy` from the same gate)
/// for as long as the server's `Retry-After` asks, up to `attempts` tries.
///
/// The server's write gate answers a refused request `503 overloaded` with
/// `Retry-After` (`weft-server/src/admission.rs:18`, `weft-server/src/error.rs:159`,
/// `:250`): it does not queue. A caller that wants every row sealed must retry, which is
/// the documented client contract (`clients/python/weftdb/client.py:153-154` — "Writes are
/// never retried by the client: send them with an `idempotency_key` and retry yourself if
/// you need to"). These tests run many concurrent writers, so refusal is expected, and the
/// retry loop is what makes "every client acknowledged every row" a real assertion rather
/// than a race against the gate. Each refusal is counted into `refusals`
/// (`[503, 409]`). Returns
/// `(acked, status, body)`: `acked` is true for a fresh seal (`201`) or an idempotent
/// replay (`200` with `replayed`); otherwise the last status and body are returned for the
/// caller to name in its failure message.
async fn ingest_with_retry(router: &Router, uri: &str, body: &serde_json::Value, attempts: usize, refusals: &[AtomicU64; 2]) -> (bool, StatusCode, serde_json::Value) {
	let mut status = StatusCode::INTERNAL_SERVER_ERROR;
	let mut response_body = serde_json::Value::Null;
	let bytes = serde_json::to_vec(body).expect("serialises the body");
	for attempt in 0..attempts {
		// `Content-Length` as a real HTTP client sends it: the write gate charges the
		// in-flight budget by it, and a request without one is charged a single byte
		// (`weft-server/src/routes.rs:263`), so the budget would never refuse.
		let response = router.clone().oneshot(Request::builder().method("POST").uri(uri).header("content-type", "application/json").header("content-length", bytes.len()).body(Body::from(bytes.clone())).expect("builds the request")).await.expect("the router answers");
		status = response.status();
		// Split the response before consuming the body: `into_body()` moves the whole
		// response, so the headers (which carry `Retry-After`) must be taken first.
		let (headers, body_stream) = response.into_parts();
		let response_bytes = axum::body::to_bytes(body_stream, usize::MAX).await.expect("reads the body");
		response_body = serde_json::from_slice(&response_bytes).unwrap_or(serde_json::Value::Null);
		if status == StatusCode::CREATED || (status == StatusCode::OK && response_body["replayed"] == serde_json::Value::Bool(true)) {
			return (true, status, response_body);
		}
		if status != StatusCode::SERVICE_UNAVAILABLE && status != StatusCode::CONFLICT {
			return (false, status, response_body);
		}
		refusals[usize::from(status == StatusCode::CONFLICT)].fetch_add(1, Ordering::Relaxed);
		if attempt + 1 == attempts {
			break;
		}
		let wait_ms = headers.headers.get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok()).map_or(50, |secs| secs.saturating_mul(1000).max(10));
		tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
	}
	(false, status, response_body)
}

/// One store-wide reconcile sweep; `200` (swept), `409` (busy) and `503` (over
/// budget) are all valid concurrent outcomes. Returns the outcome's index into
/// [`LoadReport::sweeps`].
async fn reconcile_once(router: &Router) -> usize {
	let response = router.clone().oneshot(Request::builder().method("POST").uri("/api/v1/storage/reconcile").body(Body::empty()).expect("builds the request")).await.expect("the router answers");
	let status = response.status();
	let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("reads the body");
	let response_body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
	match status {
		StatusCode::OK => 0,
		StatusCode::CONFLICT => 1,
		StatusCode::SERVICE_UNAVAILABLE => 2,
		_ => panic!("store-wide reconcile: {status} {response_body:?}"),
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_ingest_and_catalog_updates_under_mvcc() {
	let report = run(PROPERTY).await;
	assert!(report.sweeps.iter().sum::<u64>() == 1, "the property shape sweeps once: {report:?}");
}

/// ROADMAP Phase 22's "under load": 128 writers (3,200 one-point POSTs), four
/// concurrent declarations and back-to-back store-wide sweeps, with the same
/// exactly-once and catalog assertions as the property test. Run it with
/// `cargo test -p weft-server --test concurrent_ingest_catalog -- --ignored --nocapture`;
/// it prints one `under-load:` summary line.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "load run (128 writers, repeated sweeps): too slow for the default suite; run with --ignored"]
async fn concurrent_ingest_and_catalog_updates_under_load() {
	let report = run(UNDER_LOAD).await;
	summarise("under-load", UNDER_LOAD, &report);
}

/// The same load behind a 2 KiB write budget, so the admission gate's refusals
/// and the writers' retries are part of the run. The test also requires that the
/// gate refused at least once, or it would not be exercising what it names.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "load run (128 writers behind a 2 KiB write budget): too slow for the default suite; run with --ignored"]
async fn concurrent_ingest_and_catalog_updates_under_load_behind_the_write_gate() {
	let report = run(UNDER_LOAD_ADMISSION).await;
	assert!(report.refused_503 > 0, "the 2 KiB budget refused no write, so the gate was not exercised: {report:?}");
	summarise("under-load-admission", UNDER_LOAD_ADMISSION, &report);
}

/// Require that a sweep ran beside the writers, then print the run's one summary line.
fn summarise(label: &str, shape: LoadShape, report: &LoadReport) {
	assert!(report.sweeps.iter().sum::<u64>() >= 1, "at least one sweep ran beside the writers: {report:?}");
	eprintln!("{label}: clients={} rows={} declares={} inflight_bytes={:?} elapsed_ms={} refused_503={} refused_409={} sweeps_ok={} sweeps_busy={} sweeps_overloaded={}", shape.clients, shape.expected_rows(), shape.declares, shape.inflight_bytes, report.elapsed.as_millis(), report.refused_503, report.refused_409, report.sweeps[0], report.sweeps[1], report.sweeps[2]);
}

async fn run(shape: LoadShape) -> LoadReport {
	let dir = tempfile::TempDir::new().expect("tempdir");
	let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens the store"));
	// `dir` must stay alive for the whole test: dropping it deletes the store
	// root, and the first seal then fails creating its frame file under the
	// deleted `segments/` directory (the control-plane databases stay usable
	// through their open handles, so `declare` below would still succeed and
	// only the seal fails, with a bare 500).
	store.declare("price", &schema()).await.expect("declares the price aspect");
	let state = AppState::new().with_store(Arc::clone(&store));
	let router = app_with_state(match shape.inflight_bytes {
		Some(budget) => state.with_ingest_config(IngestConfig::with_max_inflight_bytes(budget)),
		None => state,
	});
	// `store` is deliberately kept alive for the whole test: the router holds its own
	// clone, but dropping this handle early would make the test depend on that detail.
	assert!(Arc::strong_count(&store) >= 2, "the router holds a store handle");

	// Shared timestamp counter so every row gets a unique, monotonic timestamp.
	let ts_counter = Arc::new(AtomicU64::new(1));
	// Shared ledger collecting (client_label, acked_count, acked_timestamps)
	// per ingest client. Collecting the actual timestamps enables per-point
	// value verification (pass 2).
	let ack_ledger = Arc::new(std::sync::Mutex::new(Vec::new()));
	let refusals = Arc::new([AtomicU64::new(0), AtomicU64::new(0)]);
	let writers_left = Arc::new(AtomicU64::new(u64::try_from(shape.clients).expect("the client count fits in u64")));
	let sweeps = Arc::new([AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)]);
	let started = std::time::Instant::now();

	let mut tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

	// ── Ingest clients ──────────────────────────────────────────────────────
	for client_id in 0..shape.clients {
		let ts_c = Arc::clone(&ts_counter);
		let ledger = Arc::clone(&ack_ledger);
		let refused = Arc::clone(&refusals);
		let left = Arc::clone(&writers_left);
		let r = router.clone();
		tasks.push(tokio::spawn(async move {
			let mut acked = 0usize;
			let mut acked_ts = Vec::new();
			for row in 0..shape.rows_per_client {
				let ts = ts_c.fetch_add(1, Ordering::Relaxed);
				let batch_id = format!("mvcc-client-{client_id}-row-{row}");
				// Build the one-point batch as a JSON string and parse it,
				// because the serde_json::json! macro needs compile-time literals.
				let body_text = format!("{{\"points\":[{{\"timestamp\":{ts},\"value\":\"{ts}.5\"}}],\"batch_id\":\"{batch_id}\"}}");
				let body_val = serde_json::from_str(&body_text).expect("builds the ingest body");
				let (acked_row, status, response_body) = ingest_with_retry(&r, "/api/v1/storage/price/points", &body_val, shape.ingest_attempts, &refused).await;
				assert!(acked_row, "client-{client_id} row-{row} at ts={ts} was never sealed after {} attempts: {status} {response_body}", shape.ingest_attempts);
				acked += 1;
				acked_ts.push(ts);
			}
			ledger.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((format!("client-{client_id}"), acked, acked_ts));
			left.fetch_sub(1, Ordering::Release);
		}));
	}

	// ── Catalog: declare more aspects concurrently ──────────────────────────
	for n in 0..shape.declares {
		let r2 = router.clone();
		tasks.push(tokio::spawn(async move {
			let body = serde_json::json!({ "name": format!("temp{n}"), "physical_type": "f64", "timestamp_unit": "seconds" });
			let (status, response_body) = post_json(&r2, "/api/v1/storage/aspects", &body).await;
			// 201 (fresh) or 409 (schema_conflict if another caller raced ahead) are both valid.
			assert!(status == StatusCode::CREATED || status == StatusCode::CONFLICT, "declaring temp{n}: {status} {response_body:?}");
		}));
	}

	// ── Catalog: store-wide reconcile sweeps concurrently ───────────────────
	let r3 = router.clone();
	let left = Arc::clone(&writers_left);
	let swept = Arc::clone(&sweeps);
	tasks.push(tokio::spawn(async move {
		loop {
			swept[reconcile_once(&r3).await].fetch_add(1, Ordering::Relaxed);
			if !shape.reconcile_until_done || left.load(Ordering::Acquire) == 0 {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
		}
	}));

	// ── Wait for all concurrent tasks with a wall-clock timeout ─────────────
	tokio::time::timeout(std::time::Duration::from_secs(shape.timeout_secs), async {
		for t in tasks {
			t.await.expect("a concurrent task completes");
		}
	})
	.await
	.expect("all concurrent tasks finish within the wall-clock timeout");
	let elapsed = started.elapsed();

	verify(&router, shape, &ack_ledger).await;
	LoadReport { refused_503: refusals[0].load(Ordering::Relaxed), refused_409: refusals[1].load(Ordering::Relaxed), sweeps: [sweeps[0].load(Ordering::Relaxed), sweeps[1].load(Ordering::Relaxed), sweeps[2].load(Ordering::Relaxed)], elapsed }
}

/// The exactly-once and catalog assertions every shape must pass once its tasks
/// have joined.
async fn verify(router: &Router, shape: LoadShape, ack_ledger: &std::sync::Mutex<Vec<(String, usize, Vec<u64>)>>) {
	let expected_rows = shape.expected_rows();
	// ── Verify the catalog lists every declared aspect ──────────────────────
	{
		let (status, body) = get_json(router, "/api/v1/storage/aspects").await;
		assert_eq!(status, StatusCode::OK, "GET /api/v1/storage/aspects: {body}");
		let aspects = body["aspects"].as_array().expect("aspects is an array");
		let names: BTreeSet<String> = aspects.iter().map(|a| a["name"].as_str().map_or_else(|| "?".to_string(), str::to_string)).collect();
		let expected: BTreeSet<String> = std::iter::once("price".to_string()).chain((0..shape.declares).map(|n| format!("temp{n}"))).collect();
		assert_eq!(names, expected, "catalog contains exactly the declared aspects: {body}");
		assert_eq!(aspects.len(), expected.len(), "catalog lists each aspect once: {body}");
	}

	// ── Verify every acknowledged row is readable exactly once ──────────────
	let total_acked: usize;
	let acked_timestamps: BTreeSet<u64>;
	{
		let guard = ack_ledger.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
		total_acked = guard.iter().map(|(_, count, _)| *count).sum();
		acked_timestamps = guard.iter().flat_map(|(_, _, ts)| ts.iter().copied()).collect();
		drop(guard);
	}
	assert_eq!(total_acked, expected_rows, "every client acknowledged every row");

	// Read back all rows (timestamps are in [1, expected_rows]).
	{
		let read_uri = format!("/api/v1/storage/price/points?start=1&end={}", expected_rows + 1);
		let (status, body) = get_json(router, &read_uri).await;
		assert_eq!(status, StatusCode::OK, "read-back: {body}");
		let read_total: usize = body["total"].as_u64().and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
		let read_count: usize = body["count"].as_u64().and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
		assert_eq!(read_total, total_acked, "read-back total rows matches exact acked count");
		assert_eq!(read_count, total_acked, "read-back page count rows matches exact acked count");

		// ── Per-point value verification (pass 2) ────────────────────────────
		let points = body["points"].as_array().expect("response has a points array");
		assert_eq!(points.len(), total_acked, "every acked row appears as a point");

		let mut seen_ts = BTreeSet::new();
		for point in points {
			let ts = point["timestamp"].as_i64().expect("point timestamp is an integer").unsigned_abs();
			let val = point["value"].as_str().expect("point value is a string");
			// The value format used in the ingest body is "{ts}.5" (see ingest loop above).
			let expected_val = format!("{ts}.5");
			assert_eq!(val, expected_val, "point at ts={ts}: expected value {expected_val}, got {val:?}");

			// Check uniqueness within the read-back.
			assert!(seen_ts.insert(ts), "duplicate timestamp {ts} in read-back points");
		}

		// Check that every acked timestamp appears in the read-back.
		let missing: Vec<u64> = acked_timestamps.difference(&seen_ts).copied().collect();
		assert!(missing.is_empty(), "{} acked timestamps missing from read-back: {missing:?}", missing.len());

		// Check that no extra timestamp appears in the read-back.
		let extra: Vec<u64> = seen_ts.difference(&acked_timestamps).copied().collect();
		assert!(extra.is_empty(), "{} extra timestamps in read-back not in ack ledger: {extra:?}", extra.len());
	}
}
