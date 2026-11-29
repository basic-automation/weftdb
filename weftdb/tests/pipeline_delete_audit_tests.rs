//! Pipeline delete audit tests (issue #917, H1 only):
//!
//! - after `delete_pipeline`, the four pipeline tables are empty;
//! - exactly one audit row captures the erased `last_run` (as epoch millis),
//!   `run_count` and `version`;
//! - when there was no `pipeline_state` row, the delete still succeeds and
//!   no audit row is written.
//!
//! The turso and `Database` handles in these tests have a significant `Drop`, so each
//! one ends at its last use: this file forbids `clippy::nursery`, which otherwise fails CI
//! on `significant_drop_tightening`.

#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]

use anyhow::Result;
use chrono::Utc;
use serial_test::serial;
use tempfile::TempDir;
use uuid::Uuid;
use weftdb::{
	database::traits::{AspectStructure, DatabaseStructure, PipelineInputs}, Database, PipelineConfig, PipelineState
};

#[serial]
#[tokio::test]
async fn delete_pipeline_empties_all_pipeline_tables() -> Result<()> {
	let dir = TempDir::new()?;
	let db_name = format!("test_audit_{}", Uuid::new_v4());
	std::env::set_var("WEFT_DATA_DIR", dir.path().to_str().unwrap());

	let db = Database::new(&db_name).await?;
	let subject = db.observe_subject("test_subject").await?;
	let aspect = db.track_aspect(&subject.id(), "test_aspect", &splimes::Resolution::Milliseconds, None).await?;

	// Set up pipeline config and state so the tables exist
	db.save_pipeline_config(&aspect.id(), &PipelineConfig::default()).await?;
	db.save_pipeline_state(&aspect.id(), &PipelineState::new()).await?;

	// Delete the pipeline — writes audit row then erases the four tables
	db.delete_pipeline(&aspect.id()).await?;

	// Open the pipeline DB directly to verify emptiness
	let pipeline_path = db.get_pipeline_db_path(&aspect.id()).await?;
	let pipeline_db = turso::Builder::new_local(&pipeline_path).build().await.map_err(|e| anyhow::anyhow!("Failed to open pipeline.db at {pipeline_path}: {e}"))?;

	let conn = pipeline_db.connect().map_err(|e| anyhow::anyhow!("Failed to connect to pipeline.db: {e}"))?;
	drop(db);
	drop(aspect);
	drop(pipeline_db);

	for table in ["pipeline_config", "pipeline_state", "pipeline_dictionaries", "pipeline_detectors"] {
		let sql = format!("SELECT COUNT(*) FROM {table}");
		let mut rows = conn.query(sql, ()).await.map_err(|e| anyhow::anyhow!("Query failed on {table}: {e}"))?;
		let row = rows.next().await.map_err(|e| anyhow::anyhow!("Next row failed on {table}: {e}"))?;
		assert!(row.is_some(), "expected a COUNT row from {table}");
		let count: i64 = row.unwrap().get(0).map_err(|e| anyhow::anyhow!("Failed to get count for {table}: {e}"))?;
		assert_eq!(count, 0_i64, "{table} should be empty after delete_pipeline");
	}

	Ok(())
}

#[serial]
#[tokio::test]
async fn delete_pipeline_writes_one_audit_row_with_snapshot() -> Result<()> {
	let dir = TempDir::new()?;
	let db_name = format!("test_audit_{}", Uuid::new_v4());
	std::env::set_var("WEFT_DATA_DIR", dir.path().to_str().unwrap());

	let db = Database::new(&db_name).await?;
	let subject = db.observe_subject("test_subject").await?;
	let aspect = db.track_aspect(&subject.id(), "test_aspect", &splimes::Resolution::Milliseconds, None).await?;

	// Save pipeline state with known values
	let state = PipelineState { last_run: Some(Utc::now()), run_count: 42, version: 1 };
	let expected_last_run: i64 = state.last_run.unwrap().timestamp_millis();
	db.save_pipeline_state(&aspect.id(), &state).await?;

	// Delete the pipeline — audit captures the state snapshot
	db.delete_pipeline(&aspect.id()).await?;

	// Open the pipeline DB directly to verify the audit row
	let pipeline_path = db.get_pipeline_db_path(&aspect.id()).await?;
	let pipeline_db = turso::Builder::new_local(&pipeline_path).build().await.map_err(|e| anyhow::anyhow!("Failed to open pipeline.db: {e}"))?;

	let conn = pipeline_db.connect().map_err(|e| anyhow::anyhow!("Failed to connect: {e}"))?;
	drop(db);
	drop(aspect);
	drop(pipeline_db);

	// Exactly one audit row
	let mut rows = conn.query("SELECT COUNT(*) FROM pipeline_delete_audit", ()).await.map_err(|e| anyhow::anyhow!("Count query failed: {e}"))?;
	let row = rows.next().await.map_err(|e| anyhow::anyhow!("Next row failed: {e}"))?;
	assert!(row.is_some(), "expected a COUNT row from pipeline_delete_audit");
	let count: i64 = row.unwrap().get(0).map_err(|e| anyhow::anyhow!("Failed to get count: {e}"))?;
	assert_eq!(count, 1_i64, "exactly one audit row");

	// Read the audit row's captured values
	let mut rows = conn.query("SELECT deleted_at, last_run, run_count, version FROM pipeline_delete_audit ORDER BY id DESC LIMIT 1", ()).await.map_err(|e| anyhow::anyhow!("Audit query failed: {e}"))?;

	let audit = rows.next().await.map_err(|e| anyhow::anyhow!("Next audit row failed: {e}"))?;
	assert!(audit.is_some(), "expected an audit row");
	let r = audit.unwrap();

	// deleted_at must be a positive timestamp
	let deleted_at: i64 = r.get(0).map_err(|e| anyhow::anyhow!("Failed to get deleted_at: {e}"))?;
	assert!(deleted_at > 0, "deleted_at must be set to a positive epoch millis");
	assert!(deleted_at >= expected_last_run, "deleted_at must be at or after last_run");

	// last_run must match the erased state (as epoch millis, nullable)
	let last_run: Option<i64> = r.get(1).ok();
	assert_eq!(last_run, Some(expected_last_run), "last_run should match the erased state");

	// run_count must match
	let run_count: i64 = r.get(2).map_err(|e| anyhow::anyhow!("Failed to get run_count: {e}"))?;
	assert_eq!(run_count, 42_i64, "run_count should match the erased state");

	// version must match
	let version: i64 = r.get(3).map_err(|e| anyhow::anyhow!("Failed to get version: {e}"))?;
	assert_eq!(version, 1_i64, "version should match the erased state");

	Ok(())
}

#[serial]
#[tokio::test]
async fn delete_pipeline_without_state_writes_no_audit() -> Result<()> {
	let dir = TempDir::new()?;
	let db_name = format!("test_audit_{}", Uuid::new_v4());
	std::env::set_var("WEFT_DATA_DIR", dir.path().to_str().unwrap());

	let db = Database::new(&db_name).await?;
	let subject = db.observe_subject("test_subject").await?;
	let aspect = db.track_aspect(&subject.id(), "test_aspect", &splimes::Resolution::Milliseconds, None).await?;

	// Save pipeline config but NOT pipeline state
	db.save_pipeline_config(&aspect.id(), &PipelineConfig::default()).await?;

	// Delete should succeed even with no pipeline_state row
	db.delete_pipeline(&aspect.id()).await?;

	// Open the pipeline DB directly to verify no audit row was written
	let pipeline_path = db.get_pipeline_db_path(&aspect.id()).await?;
	let pipeline_db = turso::Builder::new_local(&pipeline_path).build().await.map_err(|e| anyhow::anyhow!("Failed to open pipeline.db: {e}"))?;

	let conn = pipeline_db.connect().map_err(|e| anyhow::anyhow!("Failed to connect: {e}"))?;
	drop(db);
	drop(aspect);
	drop(pipeline_db);

	// The audit table should exist (created by ensure_pipeline_delete_audit)
	// but contain zero rows
	let mut rows = conn.query("SELECT COUNT(*) FROM pipeline_delete_audit", ()).await.map_err(|e| anyhow::anyhow!("Count query failed: {e}"))?;
	let row = rows.next().await.map_err(|e| anyhow::anyhow!("Next row failed: {e}"))?;
	assert!(row.is_some(), "expected a COUNT row from pipeline_delete_audit");
	let count: i64 = row.unwrap().get(0).map_err(|e| anyhow::anyhow!("Failed to get count: {e}"))?;
	assert_eq!(count, 0_i64, "no audit row should exist when there was no pipeline_state");

	// The pipeline_config table should be empty
	let mut rows = conn.query("SELECT COUNT(*) FROM pipeline_config", ()).await.map_err(|e| anyhow::anyhow!("Config count query failed: {e}"))?;
	let row = rows.next().await.map_err(|e| anyhow::anyhow!("Next row failed: {e}"))?;
	let count: i64 = row.unwrap().get(0).map_err(|e| anyhow::anyhow!("Failed to get config count: {e}"))?;
	assert_eq!(count, 0_i64, "pipeline_config should be empty after delete");

	Ok(())
}
