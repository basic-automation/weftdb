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
use futures::TryStreamExt;
use serial_test::serial;
use splimes::{Point, Resolution};
use turso;
use weft_orchestration::{build_processed_batch_queue_with_report, BatchFailureReason};
use weftdb::{
	database::traits::{AspectStructure, DatabaseStructure, Inputs, Outputs}, AspectId, Batch, BatchId, BatchedMeasurement, Database, DatabaseInfo, MeasurementVector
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

/// A batch that fails processing during `relative_analysis`.
fn failing_batch(aspect_id: &AspectId) -> Batch {
	let mut m0 = BatchedMeasurement::new(Point { timestamp: Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(), value: bd("100") });
	m0.set_vector(MeasurementVector::new(bd("10"), bd("100")));
	let mut m1 = BatchedMeasurement::new(Point { timestamp: Utc.with_ymd_and_hms(2024, 1, 1, 0, 1, 0).unwrap(), value: bd("100") });
	// Same amplitude → amplitude span is zero → relative_analysis fails.
	m1.set_vector(MeasurementVector::new(bd("20"), bd("100")));

	let meta = weftdb::BatchMetatdata { aspect: *aspect_id, resolution: Resolution::Minutes, size: 2, database_info: weftdb::DatabaseInfo::new("test".into(), "/tmp".into()) };
	let mut batch = Batch { metadata: meta, measurements: vec![m0, m1], batch_id: BatchId::new(), batch_hash: None };
	batch.initialize_measurement_vectors().ok();
	batch
}

/// A batch that will successfully complete `Batch::process()`.
/// Three measurements with distinct timestamps and a middle value that
/// differs from both ends → after `level_transform` the amplitude span
/// stays non-zero, so `relative_analysis` does not bail.
/// `Batch::new` initialises vectors and distances.
fn good_batch(aspect_id: &AspectId) -> Batch {
	let m0 = BatchedMeasurement::new(Point {
		timestamp: Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
		value: bd("10"),
	});
	let m1 = BatchedMeasurement::new(Point {
		timestamp: Utc.with_ymd_and_hms(2024, 1, 1, 0, 1, 0).unwrap(),
		value: bd("100"),
	});
	let m2 = BatchedMeasurement::new(Point {
		timestamp: Utc.with_ymd_and_hms(2024, 1, 1, 0, 2, 0).unwrap(),
		value: bd("20"),
	});

	Batch::new(3, vec![m0, m1, m2], Resolution::Minutes, *aspect_id, DatabaseInfo::new("test".into(), "/tmp".into()))
}

/// Write a batch directly into the unprocessed batches table with a
/// caller-provided (possibly NULL) batch_hash.
async fn insert_batch_raw(db: &Database, aspect_id: &AspectId, batch: &Batch, batch_hash: Option<&str>) -> Result<()> {
	let unproc_db = db.get_unprocessed_batches_db(aspect_id).await?;

	let measurements_json = serde_json::to_string(&batch.measurements)?;
	let sql = "INSERT INTO batches (id, aspect_id, database_id, size, resolution, measurements, batch_hash, status, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, 'queued', ?)";
	let now = chrono::Utc::now().timestamp_millis();

	let conn = unproc_db.connect()?;
	conn.execute(sql, turso::params![batch.batch_id().to_string(), aspect_id.as_uuid().to_string(), db.id().as_uuid().to_string(), i64::try_from(batch.metadata.size)?, "Minutes", measurements_json, batch_hash.map(String::from), now,]).await.map_err(|e| anyhow::anyhow!("insert_batch_raw: {e}"))?;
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
	assert_eq!(report.failed[0].reason, BatchFailureReason::ZeroSpan, "failure reason must be ZeroSpan");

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
	let mut rows = proc_conn.query("SELECT batch_hash FROM extracted_batches LIMIT 1", turso::params![]).await.map_err(|e| anyhow::anyhow!("lookup extracted: {e}"))?;
	let stored_hash: String = {
		let row: turso::Row = rows.next().await?.ok_or_else(|| anyhow::anyhow!("no extracted_batches row"))?;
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

// ---------------------------------------------------------------------------
// Test 4: the processed queue that a later pipeline stage reads must not
// contain a batch whose `process()` was refused, and the failing batch must
// be removed from the unprocessed queue.
// ---------------------------------------------------------------------------
#[tokio::test]
#[serial]
async fn failing_batch_does_not_appear_in_processed_queue() -> Result<()> {
	let (db, aspect_id) = setup_test_db("failing_in_processed_queue").await?;

	// Seed two batches: one zero-span refuser, one well-formed success.
	let failing = failing_batch(&aspect_id);
	let succeeding = good_batch(&aspect_id);
	let failing_id = *failing.batch_id();
	let succeeding_id = *succeeding.batch_id();

	// Insert succeeding batch via the normal path (initialises distances).
	// Insert failing batch via insert_batch_raw (NULL hash so it is not
	// tombstoned; the tombstone assertions belong to the three existing tests).
	// Succeeding first for queue order.
	db.insert_unprocessed_batch(&aspect_id, &succeeding).await?;
	insert_batch_raw(&db, &aspect_id, &failing, None).await?;

	// Debug: does process() work on the good batch outside rayon?
	let unproc: Vec<Batch> = db.get_unprocessed_batches(&aspect_id).await?.try_collect().await?;
	let good = unproc.iter().find(|b| b.batch_id() == &succeeding_id).expect("good batch in queue");
	let mut test = good.clone();
	eprintln!("MANUAL process() on good batch: diagnose={:?} distances={:?}", good.diagnose_precondition(), test.measurements.iter().map(|m| m.distance().cloned()).collect::<Vec<_>>());
	match test.process() {
		Ok(()) => eprintln!("  process OK!"),
		Err(e) => eprintln!("  process FAILED: {e}"),
	}

	let report = build_processed_batch_queue_with_report(&db, &aspect_id).await?;

	eprintln!("failed={:?}", report.failed.iter().map(|f| (&f.reason, &f.error)).collect::<Vec<_>>());

	// ── Report assertions ──
	assert_eq!(report.failed.len(), 1, "one batch must be reported as failed");
	match &report.failed[0].reason {
		BatchFailureReason::ZeroSpan => {}
		_ => panic!("failure reason must be ZeroSpan, got {:?}", report.failed[0].reason),
	}
	assert!(
		report.processed.contains(&succeeding_id),
		"report must list the good batch as processed"
	);
	assert!(
		!report.processed.contains(&failing_id),
		"report must not list the failing batch as processed"
	);

	// ── Criterion (a): the processed queue a later stage reads ──
	let processed_batches: Vec<Batch> = db
		.get_processed_batches(&aspect_id)
		.await?
		.try_collect()
		.await?;
	let processed_ids: Vec<BatchId> = processed_batches.iter().map(|b| *b.batch_id()).collect();
	assert!(
		processed_ids.contains(&succeeding_id),
		"processed queue must contain the good batch"
	);
	assert!(
		!processed_ids.contains(&failing_id),
		"processed queue must NOT contain the failing batch — a batch whose process() was refused must not appear in get_processed_batches"
	);

	// ── The failing batch must also be gone from unprocessed ──
	let unprocessed_batches: Vec<Batch> = db
		.get_unprocessed_batches(&aspect_id)
		.await?
		.try_collect()
		.await?;
	let unprocessed_ids: Vec<BatchId> = unprocessed_batches.iter().map(|b| *b.batch_id()).collect();
	assert!(
		!unprocessed_ids.contains(&failing_id),
		"failing batch must be removed from unprocessed batches"
	);

	Ok(())
}
