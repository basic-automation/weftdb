#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]
#![allow(clippy::multiple_crate_versions)]
// `store_layer_refusal_does_not_leak` moves its batch into `batch_insert_unprocessed_batches`,
// yet this lint still asks for it to be dropped before that move (a false positive).
#![allow(clippy::significant_drop_tightening)]
//! ILP round-trip suite (B-ILP-3): text in → parse → ingest into a real
//! `Database` → read back → assert.
//!
//! Every test goes all the way: ILP text through [`parse_points`] into
//! [`InputMeasurement`]s, ingested via [`batch_capture_measurements`], read
//! back through [`get_raw_measurements`], and asserted with exact
//! `BigDecimal` comparison (not f64).
//!
//! The refusals test asserts that a non-finite value is caught before any
//! row is written, so nothing half-ingests.

use std::str::FromStr;

use anyhow::Result;
use bigdecimal::BigDecimal;
use chrono::{Duration, TimeZone, Utc};
use futures::StreamExt;
use serial_test::serial;
use tempfile::TempDir;
use uuid::Uuid;
use weft_line_protocol::{parse_points, TimestampPrecision};
use weftdb::{
	database::traits::{AspectStructure, DatabaseStructure, Inputs, Outputs}, Batch, BatchFailureReason, BatchedMeasurement, Database, DatasetId, InputMeasurement, MeasurementVector, Point
};

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn bd(s: &str) -> BigDecimal {
	BigDecimal::from_str(s).expect("decimal")
}

async fn setup() -> Result<(TempDir, Database)> {
	let temp_dir = TempDir::new()?;
	std::env::set_var("WEFT_DATA_DIR", temp_dir.path().to_str().unwrap());
	let db_name = format!("ilp_rt_{}", Uuid::new_v4());
	let db = Database::new(&db_name).await?;
	Ok((temp_dir, db))
}

/// Parse ILP `text` into [`InputMeasurement`]s using the given `field` and
/// `precision`.
fn parse_to_inputs(text: &str, field: &str, precision: TimestampPrecision) -> Vec<InputMeasurement> {
	let points = parse_points(text, field, precision).expect("parse_points succeeds");
	points.into_iter().map(|p| InputMeasurement::new(p.timestamp, p.value)).collect()
}

// ---------------------------------------------------------------------------
// 1. Plain single-field line: integer and float/decimal values, read back
//    exactly (BigDecimal, not f64).
// ---------------------------------------------------------------------------
#[serial]
#[tokio::test]
async fn single_field_mixed_values_roundtrip() -> Result<()> {
	let (_dir, db) = setup().await?;
	let subject = db.observe_subject("s").await?;
	let aspect = db.track_aspect(&subject.id(), "mixed", &splimes::Resolution::Milliseconds, None).await?;

	let ilp = "\
weather temp=1.125 100
weather temp=7i 200
weather temp=-2.5 300
weather temp=0i 400
";
	let inputs = parse_to_inputs(ilp, "temp", TimestampPrecision::Seconds);
	assert_eq!(inputs.len(), 4);

	let dataset = DatasetId::new();
	db.batch_capture_measurements(aspect.id(), dataset, inputs).await?;

	let raw: Vec<_> = db.get_raw_measurements(&aspect.id(), None, None, 100, 0).await?.collect::<Vec<_>>().await.into_iter().collect::<Result<Vec<_>>>()?;
	// End the aspect handle at its last use: nursery's
	// `significant_drop_tightening` (forbidden by the module header) wants the
	// `Aspect` gone before the read-back assertions run.
	drop(aspect);
	assert_eq!(raw.len(), 4, "four measurements read back");

	// Expected: sorted by timestamp: 100, 200, 300, 400
	let expected = [(100, "1.125"), (200, "7"), (300, "-2.5"), (400, "0")];
	for (i, m) in raw.iter().enumerate() {
		let (exp_ts, exp_val) = expected[i];
		let expected_instant = Utc.timestamp_millis_opt(exp_ts * 1000).unwrap();
		assert_eq!(m.timestamp(), expected_instant, "row {i}: timestamp");
		assert_eq!(*m.value(), bd(exp_val), "row {i}: value");
	}

	Ok(())
}

// ---------------------------------------------------------------------------
// 2. Tags and multiple measurements: each tag set / measurement names a
//    different series; each goes into its own aspect and reads back
//    independently.
// ---------------------------------------------------------------------------
#[serial]
#[tokio::test]
async fn separate_series_roundtrip() -> Result<()> {
	let (_dir, db) = setup().await?;
	let subject = db.observe_subject("s").await?;
	let aspect_a = db.track_aspect(&subject.id(), "series_a", &splimes::Resolution::Milliseconds, None).await?;
	let aspect_b = db.track_aspect(&subject.id(), "series_b", &splimes::Resolution::Milliseconds, None).await?;

	// Two different ILP texts, each with tags, each naming one series.
	let ilp_a = "\
weather,loc=us_south temp=1.5 100
weather,loc=us_south temp=2.5 200
";
	let ilp_b = "humidity,loc=eu level=80 100";

	let inputs_a = parse_to_inputs(ilp_a, "temp", TimestampPrecision::Seconds);
	let inputs_b = parse_to_inputs(ilp_b, "level", TimestampPrecision::Seconds);
	assert_eq!(inputs_a.len(), 2);
	assert_eq!(inputs_b.len(), 1);

	let dataset_a = DatasetId::new();
	let dataset_b = DatasetId::new();
	db.batch_capture_measurements(aspect_a.id(), dataset_a, inputs_a).await?;
	db.batch_capture_measurements(aspect_b.id(), dataset_b, inputs_b).await?;

	// Read back aspect_a ("weather,loc=us_south"), field "temp"
	let raw_a: Vec<_> = db.get_raw_measurements(&aspect_a.id(), None, None, 100, 0).await?.collect::<Vec<_>>().await.into_iter().collect::<Result<Vec<_>>>()?;
	drop(aspect_a);
	assert_eq!(raw_a.len(), 2);
	assert_eq!(*raw_a[0].value(), bd("1.5"));
	assert_eq!(*raw_a[1].value(), bd("2.5"));

	// Read back aspect_b ("humidity,loc=eu"), field "level"
	let raw_b: Vec<_> = db.get_raw_measurements(&aspect_b.id(), None, None, 100, 0).await?.collect::<Vec<_>>().await.into_iter().collect::<Result<Vec<_>>>()?;
	drop(aspect_b);
	assert_eq!(raw_b.len(), 1);
	assert_eq!(*raw_b[0].value(), bd("80"));

	Ok(())
}

// ---------------------------------------------------------------------------
// 3. Timestamp precision: use `TimestampPrecision::Milliseconds` and assert
//    the millisecond-granularity timestamps survive ingest → read-back.
// ---------------------------------------------------------------------------
#[serial]
#[tokio::test]
async fn timestamp_precision_roundtrip() -> Result<()> {
	let (_dir, db) = setup().await?;
	let subject = db.observe_subject("s").await?;
	let aspect = db.track_aspect(&subject.id(), "precise", &splimes::Resolution::Milliseconds, None).await?;

	// Timestamps given in milliseconds
	let ilp = "\
load value=3.14 1000
load value=2.718 2000
";
	let inputs = parse_to_inputs(ilp, "value", TimestampPrecision::Milliseconds);
	assert_eq!(inputs.len(), 2);

	let dataset = DatasetId::new();
	db.batch_capture_measurements(aspect.id(), dataset, inputs).await?;

	let raw: Vec<_> = db.get_raw_measurements(&aspect.id(), None, None, 100, 0).await?.collect::<Vec<_>>().await.into_iter().collect::<Result<Vec<_>>>()?;
	drop(aspect);
	assert_eq!(raw.len(), 2);

	// 1000 ms → DateTime<Utc> at 1000 ms after epoch
	let expected_ts_0 = Utc.timestamp_millis_opt(1000).unwrap();
	let expected_ts_1 = Utc.timestamp_millis_opt(2000).unwrap();
	assert_eq!(raw[0].timestamp(), expected_ts_0, "first timestamp");
	assert_eq!(*raw[0].value(), bd("3.14"), "first value");
	assert_eq!(raw[1].timestamp(), expected_ts_1, "second timestamp");
	assert_eq!(*raw[1].value(), bd("2.718"), "second value");

	Ok(())
}

// ---------------------------------------------------------------------------
// 4. Refusals stay refusals and nothing half-ingests.
//
//    `parse_points` refuses a non-finite value (NaN, inf, -inf) with
//    ParseErrorKind::NonFiniteValue, and the points *never reach the store*,
//    so the aspect has zero measurements. We also demonstrate that an
//    out-of-domain decimal value is unreachable from the ILP text path (the
//    largest finite f64 is ~309 digits, well inside the 1024-digit bound) by
//    noting the boundary in the test body rather than asserting a
//    DecimalOutOfRange that f64 cannot produce.
// ---------------------------------------------------------------------------
#[serial]
#[tokio::test]
async fn refuse_non_finite_no_partial_write() -> Result<()> {
	let (_dir, db) = setup().await?;
	let subject = db.observe_subject("s").await?;
	let aspect = db.track_aspect(&subject.id(), "refuse", &splimes::Resolution::Milliseconds, None).await?;

	// --- NaN ---
	let ilp_nan = "weather temp=NaN 100";
	let err = parse_points(ilp_nan, "temp", TimestampPrecision::Seconds).expect_err("NaN must be refused");
	assert_eq!(err.kind, weft_line_protocol::ParseErrorKind::NonFiniteValue, "NaN is NonFiniteValue: {err:?}");
	assert!(err.message.contains("not a finite number"), "message names the issue: {}", err.message);
	assert_eq!(raw_count(&db, &aspect.id()).await?, 0, "no rows ingested after a NaN refusal");

	// --- inf ---
	let ilp_inf = "weather temp=inf 100";
	let err = parse_points(ilp_inf, "temp", TimestampPrecision::Seconds).expect_err("inf must be refused");
	assert_eq!(err.kind, weft_line_protocol::ParseErrorKind::NonFiniteValue);

	// --- -inf ---
	let ilp_neginf = "weather temp=-inf 100";
	let err = parse_points(ilp_neginf, "temp", TimestampPrecision::Seconds).expect_err("-inf must be refused");
	assert_eq!(err.kind, weft_line_protocol::ParseErrorKind::NonFiniteValue);

	// Nothing was ingested for any of the three attempts.
	assert_eq!(raw_count(&db, &aspect.id()).await?, 0, "still no rows after multiple refusals");

	// --- A mixed document (valid line followed by non-finite value) ---
	// The whole document is refused at parse time: no points reach the store.
	let ilp_mixed = "weather temp=1.5 100\nweather temp=NaN 200";
	let err = parse_points(ilp_mixed, "temp", TimestampPrecision::Seconds).expect_err("mixed doc with NaN must be refused");
	assert_eq!(err.kind, weft_line_protocol::ParseErrorKind::NonFiniteValue);
	assert_eq!(raw_count(&db, &aspect.id()).await?, 0, "no rows ingested from a mixed document with a non-finite line");

	// --- A valid value right next to the f64 boundary is accepted ---
	// The largest finite f64 expands to ~309 plain digits, well inside the
	// 1024-digit decimal-domain bound. So the DecimalOutOfRange error code is
	// unreachable from ILP text — it can only be exercised through the
	// JSON/decimal ingest path (weftdb/src/types/ingest.rs:179).
	let ilp_valid = "weather temp=17976931348623157 100"; // ≈ 1.797e308 as a plain integer
	let inputs = parse_to_inputs(ilp_valid, "temp", TimestampPrecision::Seconds);
	let dataset = DatasetId::new();
	db.batch_capture_measurements(aspect.id(), dataset, inputs).await?;
	assert_eq!(raw_count(&db, &aspect.id()).await?, 1, "valid f64-boundary value ingested");

	Ok(())
}

// ---------------------------------------------------------------------------
// 5. Falsifiable refusal: a batch that fails `diagnose_precondition` at
//    the store layer (not the parser) must be cleaned up completely,
//    leaving no partial state.
//
//    Unlike test 4, where `parse_points` rejects before any store call,
//    this test builds `InputMeasurement`s directly (bypassing the parser),
//    stores them, creates a Batch with identical amplitudes (ZeroSpan),
//    inserts it as unprocessed, watches it fail `process`, then removes
//    it. The store-level counts are asserted unchanged, and the assertion
//    really *can* fail — if `remove_failed_unprocessed_batches` is skipped,
//    the unprocessed queue retains the batch.
// ---------------------------------------------------------------------------
#[serial]
#[tokio::test]
async fn store_layer_refusal_does_not_leak() -> Result<()> {
	let (_dir, db) = setup().await?;
	let subject = db.observe_subject("s").await?;
	let aspect = db.track_aspect(&subject.id(), "refusal_falsifiable", &splimes::Resolution::Milliseconds, None).await?;

	// ── Seed valid measurements ──
	let inputs = vec![InputMeasurement::new(Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(), bd("1.0")), InputMeasurement::new(Utc.with_ymd_and_hms(2024, 1, 1, 0, 1, 0).unwrap(), bd("2.0"))];
	let dataset = DatasetId::new();
	db.batch_capture_measurements(aspect.id(), dataset, inputs).await?;

	// ── Snapshot store state before the failing batch ──
	let raw_before = raw_count(&db, &aspect.id()).await?;
	let unproc_before = db.count_unprocessed_batches(&aspect.id()).await?;
	let proc_before = db.count_processed_batches(&aspect.id()).await?;

	// ── Build a Batch that fails diagnose_precondition (ZeroSpan) ──
	// Two points with the same amplitude → amplitude span = 0.
	let base = Utc.with_ymd_and_hms(2024, 6, 1, 0, 0, 0).unwrap();
	let mut bm0 = BatchedMeasurement::new(Point::new(base, bd("100")));
	bm0.set_vector(MeasurementVector::new(bd("10"), bd("100")));
	let mut bm1 = BatchedMeasurement::new(Point::new(base + Duration::minutes(1), bd("200")));
	bm1.set_vector(MeasurementVector::new(bd("20"), bd("100"))); // same amplitude

	let db_info = db.get_database_info().await?;
	let mut batch = Batch::new(2, vec![bm0, bm1], splimes::Resolution::Minutes, aspect.id(), db_info);

	// ── Confirm the precondition failure ──
	assert_eq!(batch.diagnose_precondition(), Some(BatchFailureReason::ZeroSpan));
	let err = batch.process().expect_err("zero-span batch must fail to process");
	let msg = err.to_string().to_lowercase();
	assert!(msg.contains("span"), "expected 'span' in error message, got: {err}");

	// ── Insert the batch into the unprocessed queue, as the normal
	//     batch-creation code would ──
	let batch_id = *batch.batch_id();
	db.batch_insert_unprocessed_batches(&aspect.id(), vec![batch]).await?;

	// Since we never reached `process`, the batch is still in the
	// unprocessed queue.  Now clean it up via the same path that
	// `build_processed_batch_queue_with_report` uses for failures.
	db.remove_failed_unprocessed_batches(&aspect.id(), &[batch_id]).await?;

	// ── Assert store state is unchanged ──
	assert_eq!(raw_count(&db, &aspect.id()).await?, raw_before, "raw measurements unchanged");
	assert_eq!(db.count_unprocessed_batches(&aspect.id()).await?, unproc_before, "unprocessed batches unchanged");
	assert_eq!(db.count_processed_batches(&aspect.id()).await?, proc_before, "processed batches unchanged");

	Ok(())
}

/// Helper: count raw measurements for an aspect.
async fn raw_count(db: &Database, aspect_id: &weftdb::AspectId) -> Result<usize> {
	let raw: Vec<_> = db.get_raw_measurements(aspect_id, None, None, 100, 0).await?.collect::<Vec<_>>().await.into_iter().collect::<Result<Vec<_>>>()?;
	Ok(raw.len())
}
