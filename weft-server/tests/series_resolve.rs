#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]
#![allow(clippy::multiple_crate_versions)]
//! `GET /api/v1/storage/{aspect}/series` (B-REST-4, #881): resolve a tag selector
//! to one series and return its id plus tags.
//!
//! Uses the same `tag.<key>=value` / `tag_match` query syntax every other stored read
//! uses, via [`SelectorQuery`](weft_server::error::SelectorQuery). The response shape
//! is `{ series_id, aspect, tags }`; a selector that matches no series yields `null`
//! for both `series_id` and `tags`.

use std::sync::Arc;

use axum::{
	body::Body, http::{Request, StatusCode}
};
use bigdecimal::BigDecimal;
use tempfile::TempDir;
use tower::ServiceExt as _;
use weft_physical_type::{AspectSchema, PhysicalType, TimeUnit};
use weft_server::{app_with_state, AppState};
use weftdb::{IngestBatch, SegmentStore, TagSet};

/// Open a store under `dir`, declare `price` (F64, seconds), seal the untagged batch
/// (100..=140), and ingest three tagged series: `{host=a}` (200, 210), `{host=a, region=eu}` (300),
/// and `{host=b}` (400).
async fn tagged_price_store(dir: &TempDir) -> Arc<SegmentStore> {
	// Named because the fixture's inline type trips `clippy::type_complexity`, which
	// `#![forbid(clippy::all)]` at the top of this file makes impossible to allow.
	type TagPairs = &'static [(&'static str, &'static str)];
	type Rows = &'static [(i64, &'static str)];
	let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens store"));
	store.declare("price", &AspectSchema::new(PhysicalType::F64, BigDecimal::from(0), TimeUnit::Seconds)).await.expect("declares");
	store.seal_declared("price", &[100_i64, 110, 120, 130, 140], &[bd("1.5"), bd("2.5"), bd("3.5"), bd("4.5"), bd("5.5")]).await.expect("seals untagged");
	let tagged: [(TagPairs, Rows); 3] = [(&[("host", "a")], &[(200, "7"), (210, "8")]), (&[("host", "a"), ("region", "eu")], &[(300, "9")]), (&[("host", "b")], &[(400, "10")])];
	for (n, (tags, rows)) in tagged.into_iter().enumerate() {
		let groups = TagSet::from_pairs(tags.iter().copied()).expect("valid tags");
		let (ts, vs): (Vec<i64>, Vec<BigDecimal>) = rows.iter().map(|(t, v)| (*t, bd(v))).unzip();
		store.ingest("price", &IngestBatch::dense(format!("tagged-{n}"), ts, vs).with_groups(groups)).await.expect("ingests a tagged batch");
	}
	store
}

/// Build a router over a tagged price store.
async fn router_with_tagged_price() -> (TempDir, axum::Router) {
	let dir = TempDir::new().expect("temp dir");
	let store = tagged_price_store(&dir).await;
	(dir, app_with_state(AppState::new().with_store(Arc::clone(&store))))
}

fn bd(s: &str) -> BigDecimal {
	s.parse().expect("test literal parses")
}

/// GET `uri` on `router`, returning the status and parsed JSON body.
async fn get(router: axum::Router, uri: &str) -> (StatusCode, serde_json::Value) {
	let response = router.oneshot(Request::builder().uri(uri).body(Body::empty()).expect("builds request")).await.expect("answers");
	let status = response.status();
	let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("reads body");
	(status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
}

#[tokio::test]
async fn series_resolve_finds_tagged_series_by_exact_match() {
	let (_dir, router) = router_with_tagged_price().await;
	let (status, body) = get(router, "/api/v1/storage/price/series?tag.host=a").await;
	assert_eq!(status, StatusCode::OK, "body: {body}");
	// `{host=a}` is the first tagged series; it should resolve to some non-zero id.
	let sid = body["series_id"].as_u64().expect("series_id must be a u64");
	assert_ne!(sid, 0, "tagged series must have a non-zero id");
	assert_eq!(body["aspect"], "price");
	assert_eq!(body["tags"], serde_json::json!({"host": "a"}), "body: {body}");
}

#[tokio::test]
async fn series_resolve_finds_multi_tag_series() {
	let (_dir, router) = router_with_tagged_price().await;
	let (status, body) = get(router, "/api/v1/storage/price/series?tag.host=a&tag.region=eu").await;
	assert_eq!(status, StatusCode::OK, "body: {body}");
	let sid = body["series_id"].as_u64().expect("series_id must be a u64");
	assert_ne!(sid, 0);
	assert_eq!(body["aspect"], "price");
	assert_eq!(body["tags"], serde_json::json!({"host": "a", "region": "eu"}), "body: {body}");
}

#[tokio::test]
async fn series_resolve_returns_untagged_when_no_tags_given() {
	let (_dir, router) = router_with_tagged_price().await;
	let (status, body) = get(router, "/api/v1/storage/price/series").await;
	assert_eq!(status, StatusCode::OK, "body: {body}");
	// No tag.* parameters = untagged = series id 0.
	assert_eq!(body["series_id"], 0, "untagged series must have id 0");
	assert_eq!(body["aspect"], "price");
	assert_eq!(body["tags"], serde_json::json!({}), "body: {body}");
}

#[tokio::test]
async fn series_resolve_returns_null_for_non_matching_selector() {
	let (_dir, router) = router_with_tagged_price().await;
	let (status, body) = get(router, "/api/v1/storage/price/series?tag.host=nonexistent").await;
	assert_eq!(status, StatusCode::OK, "body: {body}");
	assert!(body["series_id"].is_null(), "no match must give null series_id: {body}");
	assert!(body["tags"].is_null(), "no match must give null tags: {body}");
	assert_eq!(body["aspect"], "price");
}

#[tokio::test]
async fn series_resolve_undeclared_aspect_is_not_found() {
	let (_dir, router) = router_with_tagged_price().await;
	let (status, body) = get(router, "/api/v1/storage/never_declared/series").await;
	assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
	assert_eq!(body["code"], "aspect_not_found", "body: {body}");
}

#[tokio::test]
async fn series_resolve_without_store_is_unavailable() {
	let router = app_with_state(AppState::new());
	let (status, body) = get(router, "/api/v1/storage/price/series").await;
	assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body: {body}");
	assert_eq!(body["code"], "unconfigured", "body: {body}");
}

#[tokio::test]
async fn series_resolve_supports_subset_match() {
	let (_dir, router) = router_with_tagged_price().await;
	// tag_match=subset with one tag matches {host=a} and {host=a, region=eu} → ambiguous.
	let (status, body) = get(router, "/api/v1/storage/price/series?tag.host=a&tag_match=subset").await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
	assert_eq!(body["code"], "ambiguous_series", "subset match with multiple candidates must be ambiguous: {body}");
}

#[tokio::test]
async fn series_resolve_subset_match_finds_single() {
	let (_dir, router) = router_with_tagged_price().await;
	// subset match for {host=b} finds only {host=b} — unambiguous.
	let (status, body) = get(router, "/api/v1/storage/price/series?tag.host=b&tag_match=subset").await;
	assert_eq!(status, StatusCode::OK, "body: {body}");
	let sid = body["series_id"].as_u64().expect("series_id must be a u64");
	assert_ne!(sid, 0);
	assert_eq!(body["aspect"], "price");
	assert_eq!(body["tags"], serde_json::json!({"host": "b"}), "body: {body}");
}
