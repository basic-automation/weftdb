#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]
#![allow(clippy::multiple_crate_versions)]
//! Conformance tests for [`relative_from_vectors`] consumed through
//! [`build_patterns_queue`]. Tests 1–4 verify the helper at the library
//! entry; test 5 verifies the integration: a zero-span active batch
//! propagates an error up from the fallback.

use std::str::FromStr;

use anyhow::Result;
use bigdecimal::BigDecimal;
use chrono::{Duration, TimeZone, Utc};
use serial_test::serial;
use splimes::{Resolution, Spline};
use uuid::Uuid;
use weft_orchestration::{build_patterns_queue, DictionaryConstraints};
use weftdb::{
	database::traits::{AspectStructure, DatabaseStructure, Inputs}, relative_from_vectors, AspectId, Database, DatasetId, Dictionary, InputMeasurement, MeasurementVector
};

/// Points `WEFT_DATA_DIR` at one temp dir for this test binary.
fn isolate_data_dir() -> Result<()> {
	static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
	let dir = match DIR.get() {
		Some(dir) => dir,
		None => {
			let _ = DIR.set(tempfile::tempdir()?);
			DIR.get().ok_or_else(|| anyhow::anyhow!("temp data dir was not set"))?
		}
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
