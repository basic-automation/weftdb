//! Pipeline dictionary unique constraint tests (issue #918):
//!
//! - a second `add_pipeline_dictionary` with the same name does not create a second row
//!   (`list_pipeline_dictionaries` length stays 1);
//! - a **direct** duplicate `INSERT` into `pipeline_dictionaries` fails rather than
//!   duplicating — this proves the store, not the guard, is doing the work;
//! - a pre-existing duplicate is collapsed by the migration and the index still gets
//!   created: create the table the old way with raw SQL, insert two rows with the same
//!   name, run the migration path, then assert one row and that a third insert fails.
//!
//! The turso and `Database` handles in these tests have a significant `Drop`, so each
//! one ends at its last use: this file forbids `clippy::nursery`, so
//! `significant_drop_tightening` is a hard error here, and a handle that outlives its
//! last use fails CI.

#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]

use anyhow::Result;
use serial_test::serial;
use tempfile::TempDir;
use uuid::Uuid;
use weftdb::{
	database::traits::{AspectStructure, DatabaseStructure, PipelineInputs, PipelineOutputs}, AspectId, Database, PipelineConfig, PipelineState
};

/// Helper: create a fresh database + aspect with pipeline tables established.
async fn setup() -> Result<(TempDir, Database, AspectId)> {
	let dir = TempDir::new()?;
	let db_name = format!("test_dict_{}", Uuid::new_v4());
	std::env::set_var("WEFT_DATA_DIR", dir.path().to_str().unwrap());

	let db = Database::new(&db_name).await?;
	let subject = db.observe_subject("test_subject").await?;
	let aspect = db.track_aspect(&subject.id(), "test_aspect", &splimes::Resolution::Milliseconds, None).await?;
	let aspect_id = aspect.id();
	// End the aspect handle at its last use: nursery's `significant_drop_tightening`
	// (forbidden by the module header) wants the `Aspect` gone before the save calls run.

	// Set up pipeline config and state so the pipeline tables exist
	db.save_pipeline_config(&aspect_id, &PipelineConfig::default()).await?;
	db.save_pipeline_state(&aspect_id, &PipelineState::new()).await?;

	Ok((dir, db, aspect_id))
}

#[serial]
#[tokio::test]
async fn second_add_same_dictionary_is_idempotent() -> Result<()> {
	let (_dir, db, aspect_id) = setup().await?;

	// First add
	db.add_pipeline_dictionary(&aspect_id, "my_dict").await?;
	let names = db.list_pipeline_dictionaries(&aspect_id).await?;
	assert_eq!(names.len(), 1, "one dictionary after first add");
	assert_eq!(names[0], "my_dict");

	// Second add with same name
	db.add_pipeline_dictionary(&aspect_id, "my_dict").await?;
	let names = db.list_pipeline_dictionaries(&aspect_id).await?;
	assert_eq!(names.len(), 1, "still one dictionary after duplicate add");
	assert_eq!(names[0], "my_dict");

	Ok(())
}

#[serial]
#[tokio::test]
async fn second_add_different_name_creates_separate_row() -> Result<()> {
	let (_dir, db, aspect_id) = setup().await?;

	db.add_pipeline_dictionary(&aspect_id, "dict_one").await?;
	db.add_pipeline_dictionary(&aspect_id, "dict_two").await?;
	let names = db.list_pipeline_dictionaries(&aspect_id).await?;
	assert_eq!(names.len(), 2, "two different dictionaries");
	assert!(names.contains(&"dict_one".to_string()));
	assert!(names.contains(&"dict_two".to_string()));

	Ok(())
}

#[serial]
#[tokio::test]
async fn direct_duplicate_insert_fails_at_store_level() -> Result<()> {
	let (_dir, db, aspect_id) = setup().await?;

	// First add via the API (which also runs the migration)
	db.add_pipeline_dictionary(&aspect_id, "my_dict").await?;

	// Try a direct duplicate INSERT — this must fail because the unique index exists
	let pipeline_path = db.get_pipeline_db_path(&aspect_id).await?;
	let pipeline_db = turso::Builder::new_local(&pipeline_path).build().await.map_err(|e| anyhow::anyhow!("Failed to open pipeline.db at {pipeline_path}: {e}"))?;

	let conn = pipeline_db.connect().map_err(|e| anyhow::anyhow!("Failed to connect to pipeline.db: {e}"))?;
	drop(db);
	drop(pipeline_db);

	let result = conn.execute("INSERT INTO pipeline_dictionaries (dictionary_name, added_at) VALUES ('my_dict', 100)", ()).await;
	assert!(result.is_err(), "direct duplicate INSERT should fail at the store level");

	Ok(())
}

#[serial]
#[tokio::test]
async fn migration_collapses_pre_existing_duplicates() -> Result<()> {
	let dir = TempDir::new()?;
	let db_name = format!("test_migrate_{}", Uuid::new_v4());
	std::env::set_var("WEFT_DATA_DIR", dir.path().to_str().unwrap());

	// Create a fresh database and set up pipeline tables WITHOUT the unique constraint
	let db = Database::new(&db_name).await?;
	let subject = db.observe_subject("test_subject").await?;
	let aspect = db.track_aspect(&subject.id(), "test_aspect", &splimes::Resolution::Milliseconds, None).await?;
	let aspect_id = aspect.id();

	db.save_pipeline_config(&aspect_id, &PipelineConfig::default()).await?;
	db.save_pipeline_state(&aspect_id, &PipelineState::new()).await?;

	// Reproduce the pre-migration shape: dropping the table takes the unique index with it,
	// and recreating it keyless is what a file opened before this change looks like
	let pipeline_path = db.get_pipeline_db_path(&aspect_id).await?;
	let pipeline_db = turso::Builder::new_local(&pipeline_path).build().await.map_err(|e| anyhow::anyhow!("Failed to open pipeline.db: {e}"))?;
	let conn = pipeline_db.connect().map_err(|e| anyhow::anyhow!("Failed to connect: {e}"))?;
	drop(db);
	drop(aspect);
	drop(pipeline_db);

	conn.execute("DROP TABLE pipeline_dictionaries", ()).await?;
	conn.execute("CREATE TABLE pipeline_dictionaries (dictionary_name TEXT NOT NULL, added_at INTEGER NOT NULL)", ()).await?;
	conn.execute("INSERT INTO pipeline_dictionaries (dictionary_name, added_at) VALUES ('dup_dict', 100)", ()).await?;
	conn.execute("INSERT INTO pipeline_dictionaries (dictionary_name, added_at) VALUES ('dup_dict', 200)", ()).await?;

	// Verify there are currently 2 rows
	let mut rows = conn.query("SELECT COUNT(*) FROM pipeline_dictionaries", ()).await?;
	let row = rows.next().await?.unwrap();
	let count: i64 = row.get(0)?;
	assert_eq!(count, 2, "two duplicate rows before the migration runs");

	// Drop everything to let the aspect be reacquired
	drop(conn);

	// Now run the migration by calling add_pipeline_dictionary (which triggers
	// ensure_pipeline_dictionary_constraint) with a different name. This is a cold
	// reopen of the database created above, so it must be `existing`: `new` refuses
	// a folder that already exists.
	let db = Database::existing(&db_name).await?;
	db.add_pipeline_dictionary(&aspect_id, "different").await?;

	// After the migration: duplicate collapsed, index exists, third insert of 'dup_dict' fails
	let names = db.list_pipeline_dictionaries(&aspect_id).await?;
	assert_eq!(names.len(), 2, "two dictionaries after migration: 'dup_dict' and 'different'");
	assert!(names.contains(&"dup_dict".to_string()), "dup_dict survived");
	assert!(names.contains(&"different".to_string()), "different was added");

	// The index should reject a new 'dup_dict' insert
	let pipeline_path = db.get_pipeline_db_path(&aspect_id).await?;
	let pipeline_db = turso::Builder::new_local(&pipeline_path).build().await.map_err(|e| anyhow::anyhow!("Failed to open pipeline.db: {e}"))?;
	let conn = pipeline_db.connect().map_err(|e| anyhow::anyhow!("Failed to connect: {e}"))?;
	drop(db);
	drop(pipeline_db);

	let result = conn.execute("INSERT INTO pipeline_dictionaries (dictionary_name, added_at) VALUES ('dup_dict', 300)", ()).await;
	assert!(result.is_err(), "INSERT of duplicate dict should fail after migration");

	Ok(())
}
