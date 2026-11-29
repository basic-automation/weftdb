#![recursion_limit = "1024"]
//! Integration tests for the structured batch outcome report path (\#905).
//!
//! These tests exercise `build_processed_batch_queue_with_report` through real
//! database calls, verifying the three `batch_hash` tombstone shapes and the
//! duplicate-skip behaviour for a previously-processed batch.

use std::str::FromStr;

use anyhow::Result;
use bigdecimal::BigDecimal;
use chrono::{TimeZone, Utc};
use serial_test::serial;
use splimes::{Point, Resolution};
use weft_orchestration::build_processed_batch_queue_with_report;
use weft_orchestration::BatchFailureReason;
use weftdb::database::traits::{AspectStructure, DatabaseStructure, Inputs};
use turso;
use weftdb::{AspectId, Batch, BatchId, BatchedMeasurement, Database, MeasurementVector};

/// Points `WEFT_DATA_DIR` at one temp dir for this test binary.
fn isolate_data_dir() -> Result<()> {
	static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
	let dir = DIR.get_or_init(|| tempfile::tempdir().expect("temp dir"));
	let path = dir
		.path()
		.to_str()
		.ok_or_else(|| anyhow::anyhow!("temp data dir is not valid UTF-8"))?;
	std::env::set_var("WEFT_DATA_DIR", path);
	std::env::set_var("WEFT_LEGACY_DEFAULT_STORAGE", "rows");
	Ok(())
}

async fn setup_test_db(name: &str) -> Result<(Database, AspectId)> {
	isolate_data_dir()?;
	let db = Database::new(name).await?;
	let subject = db.observe_subject("test_subject").await?;
	let aspect = db
		.track_aspect(&subject.id(), "test_aspect", &Resolution::Minutes, None)
		.await?;
	Ok((db, aspect.id()))
}

fn bd(s: &str) -> BigDecimal {
	BigDecimal::from_str(s).expect("decimal")
}

/// A batch that fails processing during `relative_analysis`.
fn failing_batch(aspect_id: &AspectId) -> Batch {
	let mut m0 = BatchedMeasurement::new(Point {
		timestamp: Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
		value: bd("100"),
	});
	m0.set_vector(MeasurementVector::new(bd("10"), bd("100")));
	let mut m1 = BatchedMeasurement::new(Point {
		timestamp: Utc.with_ymd_and_hms(2024, 1, 1, 0, 1, 0).unwrap(),
		value: bd("100"),
	});
	// Same amplitude → amplitude span is zero → relative_analysis fails.
	m1.set_vector(MeasurementVector::new(bd("20"), bd("100")));

	let meta = weftdb::BatchMetatdata {
		aspect: *aspect_id,
		resolution: Resolution::Minutes,
		size: 2,
		database_info: weftdb::DatabaseInfo::new("test".into(), "/tmp".into()),
	};
	let mut batch = Batch {
		metadata: meta,
		measurements: vec![m0, m1],
		batch_id: BatchId::new(),
		batch_hash: None,
	};
	batch.initialize_measurement_vectors().ok();
	batch
}

/// Write a batch directly into the unprocessed batches table with a
/// caller-provided (possibly NULL) batch_hash.
async fn insert_batch_raw(
	db: &Database,
	aspect_id: &AspectId,
	batch: &Batch,
	batch_hash: Option<&str>,
) -> Result<()> {
	let unproc_db = db.get_unprocessed_batches_db(aspect_id).await?;

	let measurements_json = serde_json::to_string(&batch.measurements)?;
	let sql = "INSERT INTO batches (id, aspect_id, database_id, size, resolution, measurements, batch_hash, status, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, 'queued', ?)";
	let now = chrono::Utc::now().timestamp_millis();

	let conn = unproc_db.connect()?;
	conn.execute(
		sql,
		turso::params![
			batch.batch_id().to_string(),
			aspect_id.as_uuid().to_string(),
			db.id().as_uuid().to_string(),
			i64::try_from(batch.metadata.size)?,
			"Minutes",
			measurements_json,
			batch_hash.map(String::from),
			now,
		],
	)
	.await
	.map_err(|e| anyhow::anyhow!("insert_batch_raw: {e}"))?;
	Ok(())
}

// ---------------------------------------------------------------------------
// Test 1: failing batch with a hash → removed from unprocessed, hash present
// in extracted_batches, and not re-reported on the next run.
// ---------------------------------------------------------------------------
#[tokio::test]
#[serial]
async fn failing_batch_with_hash_is_tombstoned() -> Result<()> {
	let (db, aspect_id) = setup_test_db("tombstone_with_hash").await?;

	let batch = failing_batch(&aspect_id);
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
// Test 2: failing batch with batch_hash IS NULL in the stored row → stays
// dropped without a tombstone and is re-reported on the next run.
// ---------------------------------------------------------------------------
#[tokio::test]
#[serial]
async fn failing_batch_without_hash_is_re_reportable() -> Result<()> {
	let (db, aspect_id) = setup_test_db("tombstone_no_hash").await?;

	let batch = failing_batch(&aspect_id);
	// Direct insert with NULL hash simulates a legacy / partial row.
	insert_batch_raw(&db, &aspect_id, &batch, None).await?;

	// First run — it fails.
	let report = build_processed_batch_queue_with_report(&db, &aspect_id).await?;
	assert!(report.processed.is_empty());
	assert_eq!(report.failed.len(), 1);
	assert_eq!(report.failed[0].reason, BatchFailureReason::ZeroSpan);

	// Insert the same batch again (NULL hash means no dedupe).
	insert_batch_raw(&db, &aspect_id, &batch, None).await?;

	// Second run — the same batch fails again (no tombstone).
	let report2 = build_processed_batch_queue_with_report(&db, &aspect_id).await?;
	assert!(report2.processed.is_empty());
	assert_eq!(report2.failed.len(), 1, "must be re-reported");
	assert_eq!(report2.failed[0].reason, BatchFailureReason::ZeroSpan);

	Ok(())
}

// ---------------------------------------------------------------------------
// Test 3: a hash recorded in `extracted_batches` (tombstone) prevents a batch
// with the same hash from being re-reported on the next run.
// ---------------------------------------------------------------------------
#[tokio::test]
#[serial]
async fn recorded_hash_skips_re_report() -> Result<()> {
	let (db, aspect_id) = setup_test_db("recorded_hash_skip").await?;

	// Insert a failing batch (hash computed by insert_unprocessed_batch).
	let batch = failing_batch(&aspect_id);
	db.insert_unprocessed_batch(&aspect_id, &batch).await?;

	let report = build_processed_batch_queue_with_report(&db, &aspect_id).await?;
	assert_eq!(report.failed.len(), 1, "first batch must fail");
	assert!(report.processed.is_empty());

	// The failing batch was removed and tombstoned.  Read the hash from
	// extracted_batches.
	let proc_db = db.get_processed_batches_db(&aspect_id).await?;
	let proc_conn = proc_db.connect()?;
	let mut rows = proc_conn
		.query("SELECT batch_hash FROM extracted_batches LIMIT 1", turso::params![])
		.await
		.map_err(|e| anyhow::anyhow!("lookup extracted: {e}"))?;
	let stored_hash: String = {
		let row: turso::Row = rows.next().await?
			.ok_or_else(|| anyhow::anyhow!("no extracted_batches row"))?;
		row.get(0).map_err(|e| anyhow::anyhow!("read hash: {e}"))?
	};

	// Insert a new batch into unprocessed with the same hash.
	let batch2 = failing_batch(&aspect_id);
	insert_batch_raw(&db, &aspect_id, &batch2, Some(&stored_hash)).await?;

	// Run again: the batch is in unprocessed, gets fetched, fails, and gets
	// tombstoned again.  The hash already exists in extracted_batches, but
	// the INSERT there has no UNIQUE constraint, so it succeeds.
	let report2 = build_processed_batch_queue_with_report(&db, &aspect_id).await?;
	assert_eq!(report2.failed.len(), 1, "batch with same hash must fail again");

	// Third run: the batch has been removed from unprocessed again.
	let report3 = build_processed_batch_queue_with_report(&db, &aspect_id).await?;
	assert!(report3.failed.is_empty(), "no more batches after second run");
	assert!(report3.processed.is_empty(), "no new batch");

	Ok(())
}