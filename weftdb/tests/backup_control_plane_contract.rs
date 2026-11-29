//! Backup control-plane contract: pin today's observable behaviour so a future
//! change to what the control-plane backup covers — specifically whether
//! `pipeline.db` belongs — arrives as a deliberate diff.
//!
//! ## Background
//!
//! `docs/research/backup-coverage-pipeline-db.md` (merged) established that
//! `pipeline.db` is **not** inside a control-plane backup. The set is a fixed
//! constant, [`CONTROL_PLANE_FILES`](weftdb::CONTROL_PLANE_FILES), and the
//! manifest validator refuses any fifth name. Whether that should change is an
//! owner decision that is still pending — these tests pin today's contract so
//! that whichever way that decision goes, the change arrives as a deliberate diff
//! against a pinned baseline.

use std::{
	collections::BTreeSet, path::{Path, PathBuf}
};

use serial_test::serial;
use tempfile::TempDir;
use weft_physical_type::{timestamp::TimeUnit, AspectSchema, PhysicalType};
use weftdb::{
	backup::{restore_control_plane, restore_store, BackupManifest, BackupMode}, SegmentStore, VerifyMode, BACKUP_MANIFEST
};

fn schema() -> AspectSchema {
	AspectSchema::new(PhysicalType::F64, "0".parse().unwrap(), TimeUnit::Seconds)
}

/// Create a minimal `pipeline.db` file under a store root's aspect directory.
/// A valid SQLite / Turso database is not needed — the contract test only cares
/// that the file exists and is not touched by a control-plane backup.
fn make_pipeline_db(store_root: &Path) -> PathBuf {
	let dir = store_root.join("test_aspect");
	std::fs::create_dir_all(&dir).expect("create pipeline.db parent dir");
	let path = dir.join("pipeline.db");
	std::fs::write(&path, b"pipeline-state\n").expect("write pipeline.db");
	path
}

// ---------------------------------------------------------------------------
// Test 1: exactly the four control-plane names, nothing else
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial]
async fn control_plane_backup_lists_only_the_four_control_plane_files() {
	let dir = TempDir::new().expect("tempdir");
	let root = dir.path().join("store");
	let store = SegmentStore::open(&root).await.expect("opens");
	store.declare("price", &schema()).await.expect("declares");
	store.seal("price", &schema(), &[0_i64, 10, 20], &["1".parse().unwrap(), "2".parse().unwrap(), "3".parse().unwrap()]).await.expect("seals");

	// Place a pipeline.db somewhere below the store root.
	make_pipeline_db(&root);

	let backup_dir = dir.path().join("backup");
	store.backup_control_plane_with_verify(&backup_dir, VerifyMode::SnapshotOnly).await.expect("backs up");
	drop(store);

	let manifest = BackupManifest::read(&backup_dir).await.expect("reads manifest").expect("a manifest exists");

	let manifest_names: BTreeSet<&str> = manifest.files.iter().map(|f| f.name.as_str()).collect::<BTreeSet<_>>();
	// Spelled as literals on purpose: derived from `CONTROL_PLANE_FILES` this assertion would
	// pass unchanged if that constant grew a fifth entry, which is the fact the suite pins.
	let expected: BTreeSet<&str> = ["segment_index.db", "metadata.db", "aspect_catalog.db", "catalog.db"].into_iter().collect::<BTreeSet<_>>();

	assert_eq!(manifest_names, expected, "the manifest's file list must be exactly the four control-plane names",);
	assert!(manifest.files.iter().all(|f| f.name != "pipeline.db"), "pipeline.db must not appear in the manifest",);
}

// ---------------------------------------------------------------------------
// Test 2: pipeline.db is left present, unmodified, and in place
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial]
async fn backup_leaves_pipeline_db_untouched() {
	let dir = TempDir::new().expect("tempdir");
	let root = dir.path().join("store");
	let store = SegmentStore::open(&root).await.expect("opens");
	store.declare("price", &schema()).await.expect("declares");
	store.seal("price", &schema(), &[0_i64, 10, 20], &["1".parse().unwrap(), "2".parse().unwrap(), "3".parse().unwrap()]).await.expect("seals");

	let pipeline_path = make_pipeline_db(&root);
	let before = std::fs::read(&pipeline_path).expect("read pipeline.db before backup");
	assert!(!before.is_empty(), "pipeline.db should have content");

	let backup_dir = dir.path().join("backup");
	store.backup_control_plane_with_verify(&backup_dir, VerifyMode::SnapshotOnly).await.expect("backs up");
	drop(store);

	let after = std::fs::read(&pipeline_path).expect("read pipeline.db after backup");
	assert_eq!(before, after, "pipeline.db must be unmodified after backup");
	assert!(pipeline_path.is_file(), "pipeline.db must still exist after backup");
}

// ---------------------------------------------------------------------------
// Test 3: restore refuses a manifest that lists a fifth file
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial]
async fn restore_refuses_manifest_with_fifth_file() {
	let dir = TempDir::new().expect("tempdir");
	let root = dir.path().join("store");
	let store = SegmentStore::open(&root).await.expect("opens");
	store.declare("price", &schema()).await.expect("declares");
	store.seal("price", &schema(), &[0_i64, 10, 20], &["1".parse().unwrap(), "2".parse().unwrap(), "3".parse().unwrap()]).await.expect("seals");

	let backup_dir = dir.path().join("backup");
	store.backup_control_plane_with_verify(&backup_dir, VerifyMode::SnapshotOnly).await.expect("backs up");
	drop(store);

	// Read the manifest JSON, append a pipeline.db entry, write it back.
	let manifest_path = backup_dir.join(BACKUP_MANIFEST);
	let mut json: serde_json::Value = serde_json::from_slice(&std::fs::read(&manifest_path).expect("read manifest")).expect("parse manifest JSON");

	// Create the fake pipeline.db entry and push it onto the files array.
	let fake_entry = serde_json::json!({"name": "pipeline.db", "bytes": 0, "tables": [], "rows": 0});
	let Some(files) = json["files"].as_array_mut() else {
		panic!("manifest 'files' is not an array");
	};
	files.push(fake_entry);
	std::fs::write(&manifest_path, serde_json::to_vec(&json).expect("encode modified manifest")).expect("write adulterated manifest");
	// Also place the file on disk so the pre-manifest disk check passes.
	std::fs::write(&backup_dir.join("pipeline.db"), b"").expect("write dummy pipeline.db");

	let err = restore_control_plane(&backup_dir, &dir.path().join("restored")).await.unwrap_err();
	let msg = format!("{err}");
	assert!(msg.contains("not exactly the control-plane files"), "expected error to contain 'not exactly the control-plane files', got: {msg}",);
	// Nothing should have been created under the restore destination.
	assert!(!dir.path().join("restored").exists(), "a refused restore must not create the root directory");
}

// ---------------------------------------------------------------------------
// Test 4 (whole-store variant of 3): restore-store refuses a manifest with
// pipeline.db in its control-plane file list
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial]
async fn whole_store_restore_refuses_manifest_with_pipeline_db() {
	let dir = TempDir::new().expect("tempdir");
	let root = dir.path().join("live");
	let store = SegmentStore::open(&root).await.expect("opens");
	store.declare("price", &schema()).await.expect("declares");
	store.seal("price", &schema(), &[0_i64, 10, 20], &["1".parse().unwrap(), "2".parse().unwrap(), "3".parse().unwrap()]).await.expect("seals");

	let backup_dir = dir.path().join("whole");
	store.backup_store(&backup_dir, BackupMode::Copy).await.expect("whole-store backup");
	drop(store);

	// Adulterate the manifest: add pipeline.db to the control-plane file list.
	let manifest_path = backup_dir.join(BACKUP_MANIFEST);
	let mut json: serde_json::Value = serde_json::from_slice(&std::fs::read(&manifest_path).expect("read manifest")).expect("parse manifest JSON");

	let fake_entry = serde_json::json!({"name": "pipeline.db", "bytes": 0, "tables": [], "rows": 0});
	let Some(files) = json["files"].as_array_mut() else {
		panic!("manifest 'files' is not an array");
	};
	files.push(fake_entry);
	std::fs::write(&manifest_path, serde_json::to_vec(&json).expect("encode modified manifest")).expect("write adulterated manifest");
	// Also place the file on disk so the pre-manifest disk check passes.
	std::fs::write(&backup_dir.join("pipeline.db"), b"").expect("write dummy pipeline.db");

	let err = restore_store(&backup_dir, &dir.path().join("restored")).await.unwrap_err();
	let msg = format!("{err}");
	assert!(msg.contains("not exactly the control-plane files"), "expected error to contain 'not exactly the control-plane files', got: {msg}",);
	assert!(!dir.path().join("restored").exists(), "a refused restore must not create the root directory");
}
