#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]
#![allow(clippy::multiple_crate_versions)]
//! B-ILP-3: An ILP round-trip suite.
//!
//! Posts each fixture from `weft-server/tests/fixtures/ilp/` through
//! `POST /api/v1/storage/{aspect}/ilp`, then reads the rows back through the aspect's
//! read endpoint (`GET /api/v1/storage/{aspect}/points?start=…&end=…`) and asserts that
//! the values, tags, timestamps and types survived.
//!
//! The declarations match the fixtures: one aspect per fixture, declared with an f64
//! physical type and seconds timestamp unit.  For fixtures that must be refused the
//! test asserts the refusal envelope (code, status, message shape) and does not attempt
//! a read-back.
//!
//! This is a test-only slice: no `src/` behaviour was changed.  Gaps in what can be
//! read back through the points endpoint are noted inline with `// not covered:`.

use std::{path::PathBuf, sync::Arc};

use axum::{
	body::Body, http::{Request, StatusCode}, Router
};
use bigdecimal::BigDecimal;
use tempfile::TempDir;
use tower::ServiceExt as _;
use weft_physical_type::{AspectSchema, PhysicalType, TimeUnit};
use weft_server::{app_with_state, AppState};
use weftdb::SegmentStore;

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// The workspace root, derived from `CARGO_MANIFEST_DIR`.
fn repo_root() -> PathBuf {
	std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("weft-server/tests, so parent is the workspace root").to_path_buf()
}

/// The ILP fixture directory.
fn fixture_dir() -> PathBuf {
	repo_root().join("weft-server/tests/fixtures/ilp")
}

/// Read a fixture file by name.
fn read_fixture(name: &str) -> String {
	std::fs::read_to_string(fixture_dir().join(name)).expect("fixture exists")
}

/// A store rooted at `<dir>/store` behind a router, plus the store itself.
async fn store_and_state(dir: &TempDir) -> (Arc<SegmentStore>, AppState) {
	let store = Arc::new(SegmentStore::open(dir.path().join("store")).await.expect("opens the store"));
	let state = AppState::new().with_store(store.clone());
	(store, state)
}

/// Send one request to a router, returning the status and parsed JSON body.
async fn call(router: Router, method: &str, uri: &str, body: Option<(&str, String)>) -> (StatusCode, serde_json::Value) {
	let mut builder = Request::builder().method(method).uri(uri);
	let payload = match body {
		Some((content_type, text)) => {
			builder = builder.header("content-type", content_type);
			Body::from(text)
		}
		None => Body::empty(),
	};
	let response = router.oneshot(builder.body(payload).expect("builds the request")).await.expect("the router answers");
	let status = response.status();
	let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("reads the body");
	(status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
}

/// Declare an aspect with the given name, f64, and seconds unit.
async fn declare(store: &Arc<SegmentStore>, name: &str) {
	store.declare(name, &AspectSchema::new(PhysicalType::F64, BigDecimal::from(0), TimeUnit::Seconds)).await.expect("declares aspect");
}

/// Ingest ILP text into `aspect` (already declared) through the ILP endpoint.
/// `measurement` and `field` are the ILP measurement and field key.
/// Always passes `precision=s` because the fixtures use second-granularity timestamps
/// and the default ILP precision is nanoseconds.
async fn ingest_ilp(router: Router, aspect: &str, measurement: &str, field: &str, body: &str) -> (StatusCode, serde_json::Value) {
	let uri = format!("/api/v1/storage/{aspect}/ilp?measurement={measurement}&field={field}&precision=s");
	call(router, "POST", &uri, Some(("text/plain", body.to_string()))).await
}

/// Read back the points in `[start, end]` from an aspect.
async fn read_points(router: Router, aspect: &str, start: i64, end: i64) -> (StatusCode, serde_json::Value) {
	let uri = format!("/api/v1/storage/{aspect}/points?start={start}&end={end}");
	call(router, "GET", &uri, None).await
}

// ---------------------------------------------------------------------------
// Numeric round-trip
// ---------------------------------------------------------------------------
#[tokio::test]
async fn numeric_fields_roundtrip() {
	let dir = TempDir::new().unwrap();
	let (store, state) = store_and_state(&dir).await;
	let router = app_with_state(state);

	declare(&store, "numeric").await;

	let ilp = read_fixture("numeric.ilp");
	// Ilp: weather temp=1.125 100, temp=7i 200, temp=-2.5 300, temp=0i 400
	let (status, body) = ingest_ilp(router.clone(), "numeric", "weather", "temp", &ilp).await;
	assert_eq!(status, StatusCode::CREATED, "numeric ingest: {body}");

	// Read back the full window
	let (status, body) = read_points(router.clone(), "numeric", 0, 1000).await;
	assert_eq!(status, StatusCode::OK, "numeric read: {body}");
	assert_eq!(body["count"].as_u64().unwrap_or(0), 4, "four points read back");

	let points = body["points"].as_array().unwrap();
	assert_eq!(points.len(), 4);

	// Points are sorted by timestamp, so the first is 1.125@100, then 7@200, -2.5@300, 0@400.
	let expected = &[(100, "1.125"), (200, "7"), (300, "-2.5"), (400, "0")];
	for i in 0..4 {
		let ts = points[i]["timestamp"].as_i64().unwrap_or(-1);
		let val = points[i]["value"].as_str().unwrap_or("");
		let (exp_ts, exp_val) = expected[i];
		assert_eq!(ts, exp_ts, "row {i}: timestamp");
		assert_eq!(val, exp_val, "row {i}: value");
	}

	assert_eq!(body["time_unit"].as_str(), Some("seconds"), "time unit is seconds");
	assert_eq!(body["tags"], serde_json::json!({}), "empty tag set (untagged series 0)");
	assert_eq!(body["aspect"].as_str(), Some("numeric"), "aspect name");
}

// ---------------------------------------------------------------------------
// Precision round-trip
// ---------------------------------------------------------------------------
#[tokio::test]
async fn precisions_roundtrip() {
	let dir = TempDir::new().unwrap();
	let (store, state) = store_and_state(&dir).await;
	let router = app_with_state(state);

	// The aspect is declared with seconds unit; the fixture sends timestamps
	// that are already seconds.
	declare(&store, "precisions").await;

	let ilp = read_fixture("precisions.ilp");
	// weather temp=1.5 100, 2.5 200, 3.5 300
	let (status, body) = ingest_ilp(router.clone(), "precisions", "weather", "temp", &ilp).await;
	assert_eq!(status, StatusCode::CREATED, "precisions ingest: {body}");

	let (status, body) = read_points(router.clone(), "precisions", 0, 1000).await;
	assert_eq!(status, StatusCode::OK, "precisions read: {body}");
	let points = body["points"].as_array().unwrap();
	assert_eq!(points.len(), 3, "three points");

	let expected = &[(100, "1.5"), (200, "2.5"), (300, "3.5")];
	for i in 0..3 {
		let ts = points[i]["timestamp"].as_i64().unwrap_or(-1);
		let val = points[i]["value"].as_str().unwrap_or("");
		let (exp_ts, exp_val) = expected[i];
		assert_eq!(ts, exp_ts, "row {i}: timestamp");
		assert_eq!(val, exp_val, "row {i}: value");
	}
}

// ---------------------------------------------------------------------------
// String and bool fields
// ---------------------------------------------------------------------------
#[tokio::test]
async fn string_and_bool_fields_roundtrip() {
	let dir = TempDir::new().unwrap();
	let (store, state) = store_and_state(&dir).await;
	let router = app_with_state(state);

	// String and bool fields are not stored by the aspect shape (we store the
	// float field only), but the fixture tests that the ILP parser handles
	// them without error and the numeric field round-trips correctly.
	declare(&store, "string_bool").await;

	let ilp = read_fixture("string-bool.ilp");
	// weather temp=1.5,label="warm",flag=t 100
	// weather temp=2.0,label="cold",flag=f 200
	// The ILP endpoint extracts only the `temp` field; label and flag are
	// present in the body but not projected into the aspect.
	let (status, body) = ingest_ilp(router.clone(), "string_bool", "weather", "temp", &ilp).await;
	assert_eq!(status, StatusCode::CREATED, "string-bool ingest: {body}");

	let (status, body) = read_points(router.clone(), "string_bool", 0, 1000).await;
	assert_eq!(status, StatusCode::OK, "string-bool read: {body}");
	let points = body["points"].as_array().unwrap();
	assert_eq!(points.len(), 2, "two numeric points");

	let expected = &[(100, "1.5"), (200, "2")];
	for i in 0..2 {
		let ts = points[i]["timestamp"].as_i64().unwrap_or(-1);
		let val = points[i]["value"].as_str().unwrap_or("");
		let (exp_ts, exp_val) = expected[i];
		assert_eq!(ts, exp_ts, "row {i}: timestamp");
		assert_eq!(val, exp_val, "row {i}: value");
	}

	// not covered: string and bool column values are not stored by this
	// aspect shape — the f64 aspect only stores the `temp` field.
}

// ---------------------------------------------------------------------------
// Escaped characters in measurement/tag/field names — tag key is refused
// ---------------------------------------------------------------------------
#[tokio::test]
async fn escaped_names_refused() {
	let dir = TempDir::new().unwrap();
	let (store, state) = store_and_state(&dir).await;
	let router = app_with_state(state);

	declare(&store, "escaped").await;

	let ilp = read_fixture("escaped.ilp");
	// my\ measurement,tag\=key=tag\,val field\ name=1 100
	// After ILP unescaping: measurement = "my measurement", tag key = "tag=key",
	// tag value = "tag,val", field key = "field name".
	//
	// The tag key "tag=key" is grammatically invalid (the tag grammar allows
	// only ASCII letters, digits, `_`, `.`, `-`; `=` is not one of them), so
	// TagSet::from_pairs returns TagError::InvalidKey and the ingest is refused
	// with code `invalid_tag`.
	//
	// Because the measurement name contains a space, it must be URL-encoded
	// in the query parameter.
	let (status, body) = ingest_ilp(router.clone(), "escaped", "my%20measurement", "field%20name", &ilp).await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "escaped ingest: {body}");
	assert_eq!(body["code"], "invalid_tag", "code is invalid_tag: {body}");
	assert!(body["error"].as_str().unwrap_or("").contains("tag=key"), "error names the tag key: {body}");

	// not covered: the escaped measurement and field-name portions are correct
	// (the ILP parser unescapes them properly), but the test is stopped by the
	// tag-grammar rejection before they reach the store.  A full round-trip
	// through ILP for a *valid* escaped tag key would need a key whose
	// unescaped form passes the tag grammar (e.g. `tag\\backslash` → `tag\`,
	// which is valid — but Rust string escaping makes that fixture awkward).
}

// ---------------------------------------------------------------------------
// Repeated tag keys — refused at the line-protocol parser
// ---------------------------------------------------------------------------
#[tokio::test]
async fn repeated_tags_refused() {
	let dir = TempDir::new().unwrap();
	let (store, state) = store_and_state(&dir).await;
	let router = app_with_state(state);

	declare(&store, "repeated_tags").await;

	let ilp = read_fixture("repeated-tags.ilp");
	// weather,loc=a,loc=b temp=1 100 — repeated tag key `loc`
	let (status, body) = ingest_ilp(router.clone(), "repeated_tags", "weather", "temp", &ilp).await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "repeated tags refused: {body}");
	// The repeated-tag refusal comes from weftdb::TagSet::from_pairs which
	// returns TagError::DuplicateKey. The error message says
	// "the tag key {key:?} appears more than once".
	let err = body["error"].as_str().unwrap_or("");
	assert!(err.contains("appears more than once"), "error mentions repeated: {body}");
	assert!(err.contains("loc"), "error names the tag: {body}");
}

// ---------------------------------------------------------------------------
// Disagreeing tag sets — refused (TAG-11)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn disagreeing_tags_refused() {
	let dir = TempDir::new().unwrap();
	let (store, state) = store_and_state(&dir).await;
	let router = app_with_state(state);

	declare(&store, "disagreeing_tags").await;

	let ilp = read_fixture("disagreeing-tags.ilp");
	// weather,loc=a temp=1 100
	// weather,loc=b temp=2 110
	// Two records, same measurement, same field, different tag value — must be refused.
	let (status, body) = ingest_ilp(router.clone(), "disagreeing_tags", "weather", "temp", &ilp).await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "disagreeing tags refused: {body}");
	// project_ilp_series detects that the same-measurement, same-field records
	// have different tag sets and returns AmbiguousSeries.
	assert_eq!(body["code"], "ambiguous_series", "code is ambiguous_series: {body}");
	assert!(body["error"].as_str().unwrap_or("").contains("loc"), "error names tags: {body}");
}

// ---------------------------------------------------------------------------
// Maximal-acceptable-finite-float inside domain
// ---------------------------------------------------------------------------
#[tokio::test]
async fn large_finite_float_accepted() {
	let dir = TempDir::new().unwrap();
	let (store, state) = store_and_state(&dir).await;
	let router = app_with_state(state);

	declare(&store, "max_float").await;

	// The fixture contains the value 1234567890123456, which is < 2^53 and
	// exactly representable in f64.  It is well inside the 1024-digit bound.
	let ilp = read_fixture("out-of-domain.ilp");
	let (status, body) = ingest_ilp(router.clone(), "max_float", "weather", "temp", &ilp).await;
	assert_eq!(status, StatusCode::CREATED, "max float ingest: {body}");

	let (status, body) = read_points(router.clone(), "max_float", 0, 1000).await;
	assert_eq!(status, StatusCode::OK, "max float read: {body}");
	let points = body["points"].as_array().unwrap();
	assert_eq!(points.len(), 1, "one point");
	assert_eq!(points[0]["timestamp"].as_i64().unwrap_or(-1), 100, "timestamp");
	let val = points[0]["value"].as_str().unwrap_or("");
	assert_eq!(val, "1234567890123456", "value round-trips exactly: {val}");
}

// ---------------------------------------------------------------------------
// NaN and inf are refused at parse time
// ---------------------------------------------------------------------------
#[tokio::test]
async fn nan_and_inf_refused() {
	let dir = TempDir::new().unwrap();
	let (store, state) = store_and_state(&dir).await;
	let router = app_with_state(state);

	declare(&store, "non_finite").await;

	for (ilp, label) in [("weather temp=nan 100", "nan"), ("weather temp=inf 100", "inf"), ("weather temp=-inf 100", "-inf")] {
		let (status, body) = ingest_ilp(router.clone(), "non_finite", "weather", "temp", ilp).await;
		assert_eq!(status, StatusCode::BAD_REQUEST, "{label} refused: {body}");
		assert_eq!(body["code"], "not_finite", "{label} code: {body}");
	}
}
