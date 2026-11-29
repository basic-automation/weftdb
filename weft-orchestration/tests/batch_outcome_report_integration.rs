#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]
#![allow(clippy::multiple_crate_versions)]
//! Integration tests for the structured batch outcome report path (\#905).
//!
//! These tests exercise `build_processed_batch_queue_with_report` through real
//! database calls, verifying the three `batch_hash` tombstone shapes and the
//! duplicate-skip behaviour for a previously-processed batch.

use std::str::FromStr;

use anyhow::Result;
use bigdecimal::BigDecimal;
use chrono::{Duration, TimeZone, Utc};
use serial_test::serial;
use splimes::{Point, Resolution, Spline};
use weft_orchestration::{
	build_processed_batch_queue_with_report, BatchFailure, BatchFailureReason, BatchProcessReport
};
use weftdb::{
	database::traits::{AspectStructure, DatabaseStructure, Inputs, Outputs},
	AspectId, Batch, BatchId, BatchedMeasurement, Database, MeasurementVector,
};

/// Points `WEFT_DATA_DIR` at one temp dir for this test binary.
fn isolate_data_dir() -> Result<()> {
	static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
	let dir = DIR.get_or_init(|| tempfile::tempdir().expect("temp dir"));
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

/// A batch that fails processing during `relative_analysis` (zero amplitude span
/// after level transform — both measurements end up with the same amplitude).
///
/// Constructed manually to bypass the `Batch::new()` assertions so we control
/// the exact failure mode.
fn failing_batch(aspect_id: &AspectId, hash: Option<&str>) -> Batch {
	let mut m0 = BatchedMeasurement::new(Point {
		timestamp: Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
		value: bd("100"),
	});
	m0.set_vector(MeasurementVector::new(bd("10"), bd("100")));
	let mut m1 = BatchedMeasurement::new(Point {
		timestamp: Utc.with_ymd_and_hms(2024, 1, 1, 0, 1, 0).unwrap(),
		value: bd("100"),
	});
	// Same amplitude as m0 → amplitude span is zero → relative_analysis fails.
	m1.set_vector(MeasurementVector::new(bd("20"), bd("100")));

	let metadata = weftdb::BatchMetatdata {
		aspect: *aspect_id,
		resolution: Resolution::Minutes,
		size: 2,
		database_info: weftdb::DatabaseInfo::new("test".into(), "/tmp".into()),
	};
	let mut batch = Batch {
		metadata,
		measurements: vec![m0, m1],
		batch_id: BatchId::new(),
		batch_hash: hash.map(String::from),
	};
	// Run the two initialisation steps that Batch::new() would, but not
	// initialize_distances (which requires distinct locations for first/last).
	batch.initialize_measurement_vectors().ok();
	batch
}

/// A batch that succeeds processing (distinct locations and amplitudes).
fn succeeding_batch(aspect_id: &AspectId, hash: Option<&str>) -> Batch {
	let mut m0 = BatchedMeasurement::new(Point {
		timestamp: Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
		value: bd("100"),
	});
	m0.set_vector(MeasurementVector::new(bd("10"), bd("100")));
	let mut m1 = BatchedMeasurement::new(Point {
		timestamp: Utc.with_ymd_and_hms(2024, 1, 1, 0, 1, 0).unwrap(),
		value: bd("300"),
	});
	m1.set_vector(MeasurementVector::new(bd("30"), bd("300")));

	let metadata = weftdb::BatchMetatdata {
		aspect: *aspect_id,
		resolution: Resolution::Minutes,
		size: 2,
		database_info: weftdb::DatabaseInfo::new("test".into(), "/tmp".into()),
	};
	let mut batch = Batch {
		metadata,
		measurements: vec![m0, m1],
		batch_id: BatchId::new(),
		batch_hash: hash.map(String::from),
	};
	batch.initialize_measurement_vectors().ok();
	batch.initialize_distances().ok();
	batch
}

// ---------------------------------------------------------------------------
// Test 1: failing batch with a hash → removed from unprocessed, hash present
// in extracted_batches, and not re-reported on the next run.
// ---------------------------------------------------------------------------
#[tokio::test]
#[serial]
async fn failing_batch_with_hash_is_tombstoned() -> Result<()> {
	let (db, aspect_id) = setup_test_db("tombstone_with_hash").await?;

	let mut batch = failing_batch(&aspect_id, Some("hash-fail-1"));
	db.insert_unprocessed_batch(&aspect_id, &batch).await?;

	let report = build_processed_batch_queue_with_report(&db, &aspect_id).await?;

	assert!(report.processed.is_empty(), "no batch should succeed");
	assert_eq!(report.failed.len(), 1, "one failure expected");
	assert_eq!(
		report.failed[0].reason,
		BatchFailureReason::ZeroSpan,
		"failure reason must be ZeroSpan"
	);

	// Re-run: the hash tombstone prevents re-processing.
	let report2 = build_processed_batch_queue_with_report(&db, &aspect_id).await?;
	assert!(report2.failed.is_empty(), "no re-failures expected");
	assert!(report2.processed.is_empty(), "no re-processed batches expected");

	Ok(())
}

// ---------------------------------------------------------------------------
// Test 2: failing batch with batch_hash = None → stays dropped without a
// tombstone and is re-reported on the next run.
// ---------------------------------------------------------------------------
#[tokio::test]
#[serial]
async fn failing_batch_without_hash_is_re_reportable() -> Result<()> {
	let (db, aspect_id) = setup_test_db("tombstone_no_hash").await?;

	let mut batch = failing_batch(&aspect_id, None);
	db.insert_unprocessed_batch(&aspect_id, &batch).await?;

	// First run — it fails.
	let report = build_processed_batch_queue_with_report(&db, &aspect_id).await?;
	assert!(report.processed.is_empty());
	assert_eq!(report.failed.len(), 1);
	assert_eq!(report.failed[0].reason, BatchFailureReason::ZeroSpan);

	// Re-insert the same batch (no hash → no dedupe).
	db.insert_unprocessed_batch(&aspect_id, &batch).await?;

	// Second run — the same batch fails again (no tombstone).
	let report2 = build_processed_batch_queue_with_report(&db, &aspect_id).await?;
	assert!(report2.processed.is_empty());
	assert_eq!(report2.failed.len(), 1, "must be re-reported");
	assert_eq!(report2.failed[0].reason, BatchFailureReason::ZeroSpan);

	Ok(())
}

// ---------------------------------------------------------------------------
// Test 3: a batch that succeeded earlier and fails later → skipped by the
// recorded hash (the processed-batch dedupe).
// ---------------------------------------------------------------------------
#[tokio::test]
#[serial]
async fn succeeded_then_failed_batch_is_skipped() -> Result<()> {
	let (db, aspect_id) = setup_test_db("skip_recorded_hash").await?;

	// First insert the succeeding version with hash "abc".
	let batch_ok = succeeding_batch(&aspect_id, Some("abc"));
	db.insert_unprocessed_batch(&aspect_id, &batch_ok).await?;

	let report = build_processed_batch_queue_with_report(&db, &aspect_id).await?;
	assert_eq!(report.processed.len(), 1, "first batch must succeed");
	assert!(report.failed.is_empty());

	// Now try to insert the failing version with the same hash.
	// `insert_unprocessed_batch` should skip it because the hash is already
	// in the processed batches table.
	let mut batch_bad = failing_batch(&aspect_id, Some("abc"));
	// insert_unprocessed_batch returns Ok even if skipped (the dedupe returns Ok).
	// So we just check that the report has nothing to process.
	db.insert_unprocessed_batch(&aspect_id, &batch_bad).await?;

	let report2 = build_processed_batch_queue_with_report(&db, &aspect_id).await?;
	assert!(report2.failed.is_empty(), "hash-identical batch must be skipped");
	assert!(report2.processed.is_empty(), "no new batch must appear");

	Ok(())
}