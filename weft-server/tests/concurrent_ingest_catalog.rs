#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]
#![allow(clippy::multiple_crate_versions)]
//! Concurrent ingest + catalog updates under MVCC: runs N concurrent ingest
//! tasks writing to one aspect while another aspect is declared and a
//! store-wide reconcile sweep runs. After all tasks finish, verifies that
//! every acknowledged row is readable exactly once, no rows are lost or
//! invented, and the catalog lists every declared aspect.
//!
//! This is the property test for ROADMAP.md:217 ("Lean on production MVCC
//! concurrent writes for concurrent ingest + catalog updates under load").
//! It does not complete Phase 7 — it contributes evidence toward it.

use std::sync::{
	atomic::{AtomicU64, Ordering},
	Arc,
};

use axum::{
	body::Body,
	http::{Request, StatusCode},
	Router,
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

#[allow(clippy::significant_drop_tightening, clippy::await_holding_lock)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_ingest_and_catalog_updates_under_mvcc() {
	let dir = tempfile::TempDir::new().expect("tempdir");
	let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens the store"));
	store.declare("price", &schema()).await.expect("declares the price aspect");
	let router = app_with_state(AppState::new().with_store(Arc::clone(&store)));

	// Shared timestamp counter so every row gets a unique, monotonic timestamp.
	let ts_counter = Arc::new(AtomicU64::new(1));
	// Shared ledger collecting (client_label, acked_count) per ingest client.
	let ack_ledger = Arc::new(std::sync::Mutex::new(Vec::new()));

	let mut tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

	// ── Ingest clients ──────────────────────────────────────────────────────
	for client_id in 0..NUM_INGEST_CLIENTS {
		let ts_c = Arc::clone(&ts_counter);
		let ledger = Arc::clone(&ack_ledger);
		let r = router.clone();
		tasks.push(tokio::spawn(async move {
			let mut acked = 0usize;
			for row in 0..ROWS_PER_CLIENT {
				let ts = ts_c.fetch_add(1, Ordering::Relaxed);
				let batch_id = format!("mvcc-client-{client_id}-row-{row}");
				// Build the one-point batch as a JSON string and parse it,
				// because the serde_json::json! macro needs compile-time literals.
				let body_text = format!("{{\"points\":[{{\"timestamp\":{ts},\"value\":\"{ts}.5\"}}],\"batch_id\":\"{batch_id}\"}}",);
				let body_val = serde_json::from_str(&body_text).expect("builds the ingest body");
				let (status, response_body) = post_json(&r, "/api/v1/storage/price/points", &body_val).await;
				// Accept both a fresh seal (201) and an idempotent replay (200, replayed=true).
				if status == StatusCode::CREATED || (status == StatusCode::OK && response_body["replayed"] == true) {
					acked += 1;
				}
			}
			ledger.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((format!("client-{client_id}"), acked));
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

	// ── Wait for all concurrent tasks ───────────────────────────────────────
	for t in tasks {
		t.await.expect("a concurrent task completes");
	}

	// ── Verify the catalog lists both aspects ───────────────────────────────
	{
		let (status, body) = get_json(&router, "/api/v1/storage/aspects").await;
		assert_eq!(status, StatusCode::OK, "GET /api/v1/storage/aspects: {body}");
		let aspects = body["aspects"].as_array().expect("aspects is an array");
		let names: Vec<String> = aspects.iter().map(|a| a["name"].as_str().map_or_else(|| "?".to_string(), str::to_string)).collect::<Vec<_>>();
		assert!(names.iter().any(|n| n == "price"), "catalog lists price: {body}");
		assert!(names.iter().any(|n| n == "temp"), "catalog lists temp: {body}");
		assert_eq!(names.len(), 2, "catalog contains exactly the two aspects: {body}",);
	}

	// ── Verify every acknowledged row is readable exactly once ──────────────
	let total_acked: usize;
	{
		let guard = ack_ledger.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
		total_acked = guard.iter().map(|(_, count)| *count).sum();
		drop(guard);
	}
	assert_eq!(total_acked, EXPECTED_ROWS, "every client acknowledged every row");

	// Read back all rows (timestamps are in [1, EXPECTED_ROWS]).
	{
		let read_uri = format!("/api/v1/storage/price/points?start=1&end={}", EXPECTED_ROWS + 1);
		let (status, body) = get_json(&router, &read_uri).await;
		assert_eq!(status, StatusCode::OK, "read-back: {body}");
		#[allow(clippy::cast_possible_truncation)]
		let read_total: usize = body["total"].as_u64().map_or(0, |n| n as usize);
		#[allow(clippy::cast_possible_truncation)]
		let read_count: usize = body["count"].as_u64().map_or(0, |n| n as usize);
		assert_eq!(read_total, total_acked, "read-back total rows matches exact acked count");
		assert_eq!(read_count, total_acked, "read-back page count rows matches exact acked count");
	}
}
