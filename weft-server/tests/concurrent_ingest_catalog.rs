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
//! so a hang fails the test instead of wedging CI.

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
use weft_server::{app_with_state, AppState};
use weftdb::SegmentStore;

/// How many concurrent ingest clients to run.
const NUM_INGEST_CLIENTS: usize = 8;
/// How many rows each client writes (each row as its own POST, so the server
/// handles concurrent commit requests per client too).
const ROWS_PER_CLIENT: usize = 25;
/// Total expected rows across all clients.
const EXPECTED_ROWS: usize = NUM_INGEST_CLIENTS * ROWS_PER_CLIENT;
/// Wall-clock timeout: a hang fails the test instead of wedging CI.
/// `#[tokio::test]` does not support `timeout =` on tokio-macros 2.7.2
/// (the version cargo 1.99.0 resolves), so we use a task-join guard.
const TEST_TIMEOUT_SECS: u64 = 120;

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

/// How many times one ingest POST is retried when admission control refuses it.
///
/// The server's write gate answers a refused request `503 overloaded` with
/// `Retry-After` (`weft-server/src/admission.rs:18`, `weft-server/src/error.rs:159`,
/// `:250`): it does not queue. A caller that wants every row sealed must retry, which is
/// the documented client contract (`clients/python/weftdb/client.py:153-154` — "Writes are
/// never retried by the client: send them with an `idempotency_key` and retry yourself if
/// you need to"). This test runs eight concurrent writers, so refusal is expected, and the
/// retry loop is what makes "every client acknowledged every row" a real assertion rather
/// than a race against the gate.
const INGEST_ATTEMPTS: usize = 12;

/// POST one ingest batch, retrying a refusal (`503`, or `409 busy` from the same gate)
/// for as long as the server's `Retry-After` asks, up to `INGEST_ATTEMPTS` tries. Returns
/// `(acked, status, body)`: `acked` is true for a fresh seal (`201`) or an idempotent
/// replay (`200` with `replayed`); otherwise the last status and body are returned for the
/// caller to name in its failure message.
async fn ingest_with_retry(router: &Router, uri: &str, body: &serde_json::Value) -> (bool, StatusCode, serde_json::Value) {
	let mut status = StatusCode::INTERNAL_SERVER_ERROR;
	let mut response_body = serde_json::Value::Null;
	for attempt in 0..INGEST_ATTEMPTS {
		let response = router.clone().oneshot(Request::builder().method("POST").uri(uri).header("content-type", "application/json").body(Body::from(serde_json::to_vec(body).expect("serialises the body"))).expect("builds the request")).await.expect("the router answers");
		status = response.status();
		// Split the response before consuming the body: `into_body()` moves the whole
		// response, so the headers (which carry `Retry-After`) must be taken first.
		let (headers, body_stream) = response.into_parts();
		let bytes = axum::body::to_bytes(body_stream, usize::MAX).await.expect("reads the body");
		response_body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
		if status == StatusCode::CREATED || (status == StatusCode::OK && response_body["replayed"] == serde_json::Value::Bool(true)) {
			return (true, status, response_body);
		}
		if status != StatusCode::SERVICE_UNAVAILABLE && status != StatusCode::CONFLICT {
			return (false, status, response_body);
		}
		if attempt + 1 == INGEST_ATTEMPTS {
			break;
		}
		let wait_ms = headers.headers.get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok()).map_or(50, |secs| secs.saturating_mul(1000).max(10));
		tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
	}
	(false, status, response_body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_ingest_and_catalog_updates_under_mvcc() {
	let dir = tempfile::TempDir::new().expect("tempdir");
	let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens the store"));
	// `dir` must stay alive for the whole test: dropping it deletes the store
	// root, and the first seal then fails creating its frame file under the
	// deleted `segments/` directory (the control-plane databases stay usable
	// through their open handles, so `declare` below would still succeed and
	// only the seal fails, with a bare 500).
	store.declare("price", &schema()).await.expect("declares the price aspect");
	let router = app_with_state(AppState::new().with_store(Arc::clone(&store)));
	// `store` is deliberately kept alive for the whole test: the router holds its own
	// clone, but dropping this handle early would make the test depend on that detail.
	assert!(Arc::strong_count(&store) >= 2, "the router holds a store handle");

	// Shared timestamp counter so every row gets a unique, monotonic timestamp.
	let ts_counter = Arc::new(AtomicU64::new(1));
	// Shared ledger collecting (client_label, acked_count, acked_timestamps)
	// per ingest client. Collecting the actual timestamps enables per-point
	// value verification (pass 2).
	let ack_ledger = Arc::new(std::sync::Mutex::new(Vec::new()));

	let mut tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

	// ── Ingest clients ──────────────────────────────────────────────────────
	for client_id in 0..NUM_INGEST_CLIENTS {
		let ts_c = Arc::clone(&ts_counter);
		let ledger = Arc::clone(&ack_ledger);
		let r = router.clone();
		tasks.push(tokio::spawn(async move {
			let mut acked = 0usize;
			let mut acked_ts = Vec::new();
			for row in 0..ROWS_PER_CLIENT {
				let ts = ts_c.fetch_add(1, Ordering::Relaxed);
				let batch_id = format!("mvcc-client-{client_id}-row-{row}");
				// Build the one-point batch as a JSON string and parse it,
				// because the serde_json::json! macro needs compile-time literals.
				let body_text = format!("{{\"points\":[{{\"timestamp\":{ts},\"value\":\"{ts}.5\"}}],\"batch_id\":\"{batch_id}\"}}");
				let body_val = serde_json::from_str(&body_text).expect("builds the ingest body");
				let (acked_row, status, response_body) = ingest_with_retry(&r, "/api/v1/storage/price/points", &body_val).await;
				assert!(acked_row, "client-{client_id} row-{row} at ts={ts} was never sealed after {INGEST_ATTEMPTS} attempts: {status} {response_body}");
				acked += 1;
				acked_ts.push(ts);
			}
			ledger.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((format!("client-{client_id}"), acked, acked_ts));
		}));
	}

	// ── Catalog: declare a second aspect concurrently ───────────────────────
	let r2 = router.clone();
	tasks.push(tokio::spawn(async move {
		let body = serde_json::json!({ "name": "temp", "physical_type": "f64", "timestamp_unit": "seconds" });
		let (status, response_body) = post_json(&r2, "/api/v1/storage/aspects", &body).await;
		// 201 (fresh) or 409 (schema_conflict if another caller raced ahead) are both valid.
		assert!(status == StatusCode::CREATED || status == StatusCode::CONFLICT, "declaring second aspect: {status} {response_body:?}");
	}));

	// ── Catalog: store-wide reconcile sweep concurrently ────────────────────
	let r3 = router.clone();
	tasks.push(tokio::spawn(async move {
		let response = r3.clone().oneshot(Request::builder().method("POST").uri("/api/v1/storage/reconcile").body(Body::empty()).expect("builds the request")).await.expect("the router answers");
		let status = response.status();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("reads the body");
		let response_body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
		// 200 (swept), 409 (busy), 503 (over budget) are all valid concurrent outcomes.
		assert!(status == StatusCode::OK || status == StatusCode::CONFLICT || status == StatusCode::SERVICE_UNAVAILABLE, "store-wide reconcile: {status} {response_body:?}");
	}));

	// ── Wait for all concurrent tasks with a wall-clock timeout ─────────────
	tokio::time::timeout(std::time::Duration::from_secs(TEST_TIMEOUT_SECS), async {
		for t in tasks {
			t.await.expect("a concurrent task completes");
		}
	})
	.await
	.expect("all concurrent tasks finish within the wall-clock timeout");

	// ── Verify the catalog lists both aspects ───────────────────────────────
	{
		let (status, body) = get_json(&router, "/api/v1/storage/aspects").await;
		assert_eq!(status, StatusCode::OK, "GET /api/v1/storage/aspects: {body}");
		let aspects = body["aspects"].as_array().expect("aspects is an array");
		let names: Vec<String> = aspects.iter().map(|a| a["name"].as_str().map_or_else(|| "?".to_string(), str::to_string)).collect::<Vec<_>>();
		assert!(names.iter().any(|n| n == "price"), "catalog lists price: {body}");
		assert!(names.iter().any(|n| n == "temp"), "catalog lists temp: {body}");
		assert_eq!(names.len(), 2, "catalog contains exactly the two aspects: {body}");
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
	assert_eq!(total_acked, EXPECTED_ROWS, "every client acknowledged every row");

	// Read back all rows (timestamps are in [1, EXPECTED_ROWS]).
	{
		let read_uri = format!("/api/v1/storage/price/points?start=1&end={}", EXPECTED_ROWS + 1);
		let (status, body) = get_json(&router, &read_uri).await;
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
