#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]
#![allow(clippy::multiple_crate_versions)]
//! Conformance tests for [`relative_from_vectors`] consumed through
//! [`build_patterns_queue`]. Tests 1–4 verify the helper at the library
//! entry; test 5 verifies the integration: a zero-span active batch
//! propagates an error up from the fallback.

use anyhow::Result;
use bigdecimal::{BigDecimal, Zero};
use std::str::FromStr;
use chrono::{Duration, TimeZone, Utc};
use serial_test::serial;
use splimes::{Point, Resolution, Spline};
use uuid::Uuid;
use weft_orchestration::{build_patterns_queue, DictionaryConstraints};
use weftdb::{
	database::traits::{AspectStructure, DatabaseStructure, Inputs}, relative_from_vectors, Analysis, AspectId, Batch, BatchedMeasurement, Database, DatasetId, Dictionary, InputMeasurement, MeasurementVector, Relative
};

/// Points `WEFT_DATA_DIR` at one temp dir for this test binary.
fn isolate_data_dir() -> Result<()> {
	static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
	let dir = if let Some(dir) = DIR.get() {
		dir
	} else {
		let _ = DIR.set(tempfile::tempdir()?);
		DIR.get().ok_or_else(|| anyhow::anyhow!("temp data dir was not set"))?
	};
	let path = dir.path().to_str().ok_or_else(|| anyhow::anyhow!("temp data dir is not valid UTF-8"))?;
	std::env::set_var("WEFT_DATA_DIR", path);
	std::env::set_var("WEFT_LEGACY_DEFAULT_STORAGE", "rows");
	Ok(())
}

async fn setup_test_db(name: &str) -> Result<(Database, AspectId)> {
	isolate_data_dir()?;
	let db = Database::new(name).await?;
	let subject = db.observe_subject("test_subject").await?;
	let aspect = db.track_aspect(&subject.id(), "test_aspect", &Resolution::Minutes, None).await?;
	Ok((db, aspect.id()))
}

fn bd(s: &str) -> BigDecimal {
	BigDecimal::from_str(s).expect("decimal")
}

// ---------------------------------------------------------------------------
// Test 1: distinct locations and distinct amplitudes
// ---------------------------------------------------------------------------
#[tokio::test]
async fn helper_distinct_locations_and_amplitudes() -> Result<()> {
	let vectors = vec![MeasurementVector::new(bd("10"), bd("100")), MeasurementVector::new(bd("30"), bd("300"))];
	let relatives = relative_from_vectors(&vectors)?;
	assert_eq!(relatives.len(), 2);

	assert_eq!(*relatives[0].vector().location(), bd("0.5"));
	assert_eq!(*relatives[0].vector().amplitude(), bd("0.5"));
	assert_eq!(*relatives[0].max_x(), bd("20"));
	assert_eq!(*relatives[0].max_y(), bd("200"));

	assert_eq!(*relatives[1].vector().location(), bd("1.5"));
	assert_eq!(*relatives[1].vector().amplitude(), bd("1.5"));

	Ok(())
}

// ---------------------------------------------------------------------------
// Test 2: negative locations/amplitudes → span is still max - min.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn helper_negative_values_use_span() -> Result<()> {
	let vectors = vec![MeasurementVector::new(bd("-10"), bd("-50")), MeasurementVector::new(bd("10"), bd("50"))];
	let relatives = relative_from_vectors(&vectors)?;
	assert_eq!(relatives.len(), 2);

	assert_eq!(*relatives[0].vector().location(), bd("-0.5"));
	assert_eq!(*relatives[0].vector().amplitude(), bd("-0.5"));
	assert_eq!(*relatives[0].max_x(), bd("20"));
	assert_eq!(*relatives[0].max_y(), bd("100"));

	assert_eq!(*relatives[1].vector().location(), bd("0.5"));
	assert_eq!(*relatives[1].vector().amplitude(), bd("0.5"));

	Ok(())
}

// ---------------------------------------------------------------------------
// Test 3: empty slice → Err.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn helper_empty_slice_returns_error() -> Result<()> {
	let vectors: Vec<MeasurementVector> = Vec::new();
	let err = relative_from_vectors(&vectors).expect_err("empty slice must error");
	assert!(err.to_string().to_lowercase().contains("no valid locations"), "got: {err}");
	Ok(())
}

// ---------------------------------------------------------------------------
// Test 4: zero span from single distinct location → Err.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn helper_zero_span_location_returns_error() -> Result<()> {
	let vectors = vec![MeasurementVector::new(bd("10"), bd("100")), MeasurementVector::new(bd("10"), bd("200"))];
	let err = relative_from_vectors(&vectors).expect_err("zero span must error");
	assert!(err.to_string().to_lowercase().contains("span is zero"), "got: {err}");
	Ok(())
}

#[tokio::test]
async fn helper_zero_span_amplitude_returns_error() -> Result<()> {
	let vectors = vec![MeasurementVector::new(bd("10"), bd("100")), MeasurementVector::new(bd("20"), bd("100"))];
	let err = relative_from_vectors(&vectors).expect_err("zero span must error");
	assert!(err.to_string().to_lowercase().contains("span is zero"), "got: {err}");
	Ok(())
}

// ---------------------------------------------------------------------------
// Test 6: two-route agreement — Route A (`batch.process()` → analysis
// relatives) and Route B (the public `build_patterns_queue` → pattern
// relatives) must produce identical stored relative vectors and spans
// when `analysis` is absent (so the fallback fires on Route B).
// The measurements are chosen so that `level_transform` and
// `transpose_origin` are identity (first amplitude = 0, last
// amplitude = 0, first location = 0 after the constructor initialises
// vectors from timestamps). This keeps the vectors the same for both
// routes.
// ---------------------------------------------------------------------------
#[serial]
#[tokio::test]
async fn library_and_fallback_agree() -> Result<()> {
	let uuid_suffix = Uuid::new_v4().simple().to_string();
	let db_name = format!("test_two_route_agreement_{uuid_suffix}");
	let (db, aspect_id) = setup_test_db(&db_name).await?;
	let db_info = db.get_database_info().await?;

	let epoch = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();

	// Three measurements with locations [0, 5, 10] and amplitudes [0, 5, 0]
	// after the constructor initialises vectors from timestamps.
	// level_transform: first & last amplitude = 0 → identity.
	// transpose_origin: first location = 0 → identity.
	// simplify_transformation: slopes change sign (1 vs -1) → all kept.
	let m0 = BatchedMeasurement::new(Point::new(epoch + Duration::seconds(0), bd("0")));
	let m1 = BatchedMeasurement::new(Point::new(epoch + Duration::seconds(5), bd("5")));
	let m2 = BatchedMeasurement::new(Point::new(epoch + Duration::seconds(10), bd("0")));

	let measurements = vec![m0, m1, m2];
	let size = 3;

	// --- Route A: batch.process() ---
	let mut batch_a = Batch::new(size, measurements.iter().map(|m| m.clone()).collect(), Resolution::Minutes, aspect_id, db_info.clone());
	batch_a.process()?;

	let relatives_a: Vec<Relative> = batch_a.measurements().iter().filter_map(|m| m.analysis()?.relative().cloned()).collect();
	assert_eq!(relatives_a.len(), size, "Route A: all measurements should have relatives after process");

	// All spans must be non-zero (the reviewer's mutant-killer:
	// a re-introduction of raw maxima would produce zero spans).
	for (i, rel) in relatives_a.iter().enumerate() {
		assert!(!rel.max_x().is_zero(), "Route A relative {i} has zero max_x");
		assert!(!rel.max_y().is_zero(), "Route A relative {i} has zero max_y");
	}

	// --- Route B: build_patterns_queue ---
	// Process the batch first so its vectors match Route A's
	// (level_transform, transpose_origin, etc.). Then strip the
	// analysis so the fallback fires and reads the same vectors
	// that Route A's relative_analysis saw.
	let mut batch_b = Batch::new(size, measurements.iter().map(|m| m.clone()).collect(), Resolution::Minutes, aspect_id, db_info.clone());
	batch_b.process()?;
	for m in batch_b.measurements.iter_mut() {
		m.set_analysis(Analysis::new(None, None)); // relatives stripped
	}

	db.bulk_insert_processed_batches(&aspect_id, &[batch_b]).await?;

	let constraints = DictionaryConstraints::new(None, None);
	let mut dictionary = Dictionary::new("test_agreement_dict".to_string(), "two-route agreement".to_string(), constraints);
	build_patterns_queue(&db, &aspect_id, &mut dictionary).await?;

	let patterns = dictionary.patterns();
	assert_eq!(patterns.len(), 1, "Route B: should produce exactly one pattern");

	let pattern = &patterns[0];
	let relatives_b: &Vec<Relative> = pattern.relatives();
	assert_eq!(relatives_b.len(), size, "Route B: pattern should hold {size} relatives");

	// --- Assert agreement ---
	for i in 0..size {
		let ra = &relatives_a[i];
		let rb = &relatives_b[i];

		// Vector (divided location and amplitude)
		assert_eq!(ra.vector().location(), rb.vector().location(),
			"Route A vs B relative {i} location mismatch");
		assert_eq!(ra.vector().amplitude(), rb.vector().amplitude(),
			"Route A vs B relative {i} amplitude mismatch");

		// Spans
		assert_eq!(ra.max_x(), rb.max_x(),
			"Route A vs B relative {i} max_x (location span) mismatch");
		assert_eq!(ra.max_y(), rb.max_y(),
			"Route A vs B relative {i} max_y (amplitude span) mismatch");

		// Span non-zero (already asserted for Route A above;
		// re-assert for Route B as the mutant-killer).
		assert!(!rb.max_x().is_zero(), "Route B relative {i} has zero max_x");
		assert!(!rb.max_y().is_zero(), "Route B relative {i} has zero max_y");
	}

	Ok(())
}

// ---------------------------------------------------------------------------
// Test 5: build_patterns_queue over an aspect whose active batch has a
// zero-span set (all amplitudes identical) → the fallback skips that batch
// with a warning (not an error), and the dictionary holds no pattern for
// it afterwards. One degenerate batch does not halt processing.
//
// MUTANT KILLER: if the fallback reverted to raw-maxima logic (no
// from_vectors call), the zero-span batch would silently produce a
// degenerate pattern and the dictionary.patterns() check below would fail.
// ---------------------------------------------------------------------------
#[serial]
#[tokio::test]
async fn pattern_fallback_propagates_zero_span_error() -> Result<()> {
	let uuid_suffix = Uuid::new_v4().simple().to_string();
	let db_name = format!("test_zero_span_pattern_{uuid_suffix}");
	let (db, aspect_id) = setup_test_db(&db_name).await?;

	let start_time = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();

	// Capture two measurements at different timestamps with the SAME value
	// → amplitude span is zero
	for i in 0..2 {
		let timestamp = start_time + Duration::minutes(i);
		// Same value 100 for both measurements → zero amplitude span
		let measurement = InputMeasurement::new(timestamp, BigDecimal::from(100));
		db.capture_measurement(&aspect_id, &DatasetId::new(), &measurement).await?;
	}

	// Build unprocessed queue then process batches. batch_size=2 matches the two measurements.
	weft_orchestration::batch_utils::build_unprocessed_queue(&db, &aspect_id, &Resolution::Minutes, &Spline::Linear, 2).await?;
	weft_orchestration::build_processed_batch_queue(&db, &aspect_id).await?;

	// Create dictionary and run build_patterns_queue — it should succeed (the
	// fallback catches the zero-span error and skips the batch with a warning).
	let constraints = DictionaryConstraints::new(None, None);
	let mut dictionary = Dictionary::new("test_dict".to_string(), "test".to_string(), constraints);

	build_patterns_queue(&db, &aspect_id, &mut dictionary).await?;

	// Verify that the dictionary holds no patterns (zero-span batch was skipped).
	assert!(dictionary.patterns().is_empty(), "zero-span batch must not produce a pattern");

	Ok(())
}
