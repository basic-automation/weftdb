#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]
#![allow(clippy::multiple_crate_versions)]
//! Integration tests for B-REST-3 (#880): metadata repair and rollup backfill endpoints.
//!
//! Run with `cargo test -p weft-server --test metadata_repair`.

use std::sync::Arc;

use axum::{
	body::Body, http::{Request, StatusCode}, Router
};
use bigdecimal::BigDecimal;
use tower::ServiceExt;
use weft_physical_type::{AspectSchema, PhysicalType, TimeUnit};
use weft_server::{app_with_state, AppState};
use weftdb::SegmentStore;

/// How long the store under test waits for a busy aspect.
const WAIT: std::time::Duration = std::time::Duration::from_millis(200);

fn schema() -> AspectSchema {
	AspectSchema::new(PhysicalType::F64, BigDecimal::from(0), TimeUnit::Seconds)
}

/// POST `uri` on `router`, returning the status and the JSON body.
async fn post(router: Router, uri: &str) -> (StatusCode, serde_json::Value) {
	let response = router.oneshot(Request::builder().method("POST").uri(uri).body(Body::empty()).expect("builds the request")).await.expect("answers");
	let status = response.status();
	let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("reads the body");
	(status, serde_json::from_slice(&bytes).expect("a JSON body"))
}

/// Open a fresh store under `dir` with `price` and `temp` declared and some sealed data.
async fn store_with_aspects(dir: &std::path::Path) -> Arc<SegmentStore> {
	let store = SegmentStore::open(dir).await.expect("opens the store").with_maintenance_wait(WAIT);
	for aspect in ["price", "temp"] {
		store.declare(aspect, &schema()).await.expect("declares");
		store.seal(aspect, &schema(), &[10, 20, 30], &[BigDecimal::from(1), BigDecimal::from(2), BigDecimal::from(3)]).await.expect("seals");
		store.seal(aspect, &schema(), &[40, 50, 60], &[BigDecimal::from(4), BigDecimal::from(5), BigDecimal::from(6)]).await.expect("seals");
	}
	Arc::new(store)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rebuild_all_metadata_returns_200_with_aspects_rebuilt() {
	let dir = tempfile::TempDir::new().expect("tempdir");
	let store = store_with_aspects(dir.path()).await;
	let router = app_with_state(AppState::new().with_store(store.clone()));

	let (status, body) = post(router, "/api/v1/storage/metadata/rebuild").await;
	assert_eq!(status, StatusCode::OK, "body: {body}");
	assert_eq!(body["aspects_rebuilt"], serde_json::json!(2), "two aspects rebuilt: {body}");

	drop(store);
	dir.close().expect("closes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rebuild_aspect_metadata_returns_200_with_metadata() {
	let dir = tempfile::TempDir::new().expect("tempdir");
	let store = store_with_aspects(dir.path()).await;
	let router = app_with_state(AppState::new().with_store(store.clone()));

	let (status, body) = post(router, "/api/v1/storage/price/metadata/rebuild").await;
	assert_eq!(status, StatusCode::OK, "body: {body}");
	assert_eq!(body["segment_count"], 2, "two segments: {body}");
	assert_eq!(body["total_rows"], 6, "six rows: {body}");
	assert_eq!(body["unsorted_segments"], 0, "sorted: {body}");
	assert!(body["time_range"].is_array(), "time_range is present: {body}");

	drop(store);
	dir.close().expect("closes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backfill_missing_rollups_returns_200_with_rollups_backfilled() {
	let dir = tempfile::TempDir::new().expect("tempdir");
	let store = store_with_aspects(dir.path()).await;
	let router = app_with_state(AppState::new().with_store(store.clone()));

	let (status, body) = post(router, "/api/v1/storage/rollups/backfill").await;
	assert_eq!(status, StatusCode::OK, "body: {body}");
	// The rollup rows were written by the seal, so backfill finds nothing to do.
	assert_eq!(body["rollups_backfilled"], 0, "no missing rollups: {body}");

	drop(store);
	dir.close().expect("closes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rebuild_aspect_metadata_undeclared_aspect_is_not_found() {
	let dir = tempfile::TempDir::new().expect("tempdir");
	let store = store_with_aspects(dir.path()).await;
	let router = app_with_state(AppState::new().with_store(store.clone()));

	let (status, body) = post(router, "/api/v1/storage/nope/metadata/rebuild").await;
	assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
	assert_eq!(body["code"], "aspect_not_found", "body: {body}");

	drop(store);
	dir.close().expect("closes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn endpoints_refused_without_store() {
	let router = app_with_state(AppState::new());

	for uri in ["/api/v1/storage/metadata/rebuild", "/api/v1/storage/price/metadata/rebuild", "/api/v1/storage/rollups/backfill"] {
		let (status, body) = post(router.clone(), uri).await;
		assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{uri}: {body}");
		assert_eq!(body["code"], "unconfigured", "{uri}: {body}");
	}
}
