//! Regression test for #803 / #967: callers that reuse one `DatasetId` across
//! multiple legacy-seal writes can lose byte-identical payloads because the
//! seal ledger key (`legacy:{dataset_id}:{payload_digest}:{count}`) is
//! consulted before every write.
//!
//! The test creates a seal-backed aspect and drives `capture_measurement`
//! calls (the same single-row pattern the fanctl soak uses) with
//! byte-identical payloads, first reusing the same `DatasetId` and then
//! using a fresh one per call, asserting that only the fresh-id calls
//! preserve every expected row.

use anyhow::Result;
use bigdecimal::BigDecimal;
use chrono::{Duration, TimeZone, Utc};
use futures::StreamExt;
use serial_test::serial;
use tempfile::TempDir;
use uuid::Uuid;
use weftdb::{
	database::traits::{AspectStructure, DatabaseStructure, Inputs, Outputs}, Database, DatasetId, InputMeasurement, Resolution,
};

/// Own temp dir so this test does not depend on [`test_support`]'s WEFT_DATA_DIR
/// or its `WEFT_LEGACY_DEFAULT_STORAGE=rows` default.  The `TempDir` is returned
/// and held for the test's lifetime; its `Drop` removes all files.
fn seal_backed_setup() -> (TempDir, String) {
	// `for_new_aspect` reads this env var at aspect creation time; set before
	// the first `track_aspect`.
	std::env::set_var("WEFT_LEGACY_DEFAULT_STORAGE", "segments");

	let dir = tempfile::tempdir().expect("a temp test dir");
	std::env::set_var("WEFT_DATA_DIR", dir.path().to_str().expect("utf-8 path"));
	let db_name = format!("legacy_cid_{}", Uuid::new_v4());
	(dir, db_name)
}

/// A reused `DatasetId` with an identical (timestamp, value) payload returns
/// `Ok` from `capture_measurement` but stores nothing — the seal ledger
/// absorbs it.  A fresh `DatasetId` with the same payload, at a different
/// timestamp, lands both rows properly.
#[serial]
#[tokio::test]
async fn same_dataset_id_absorbs_identical_payload() -> Result<()> {
	let (_dir, db_name) = seal_backed_setup();

	let db = Database::new(&db_name).await?;
	let subject = db.observe_subject("s").await?;
	let aspect = db
		.track_aspect(&subject.id(), "legacy_id_one", &Resolution::Milliseconds, None)
		.await?;
	let aspect_id = aspect.id();
	assert_eq!(
		aspect.storage_mode(),
		weftdb::StorageMode::Segments,
		"the aspect must be seal-backed"
	);

	let base = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();

	// ── Same DatasetId, same payload → absorbed ─────────────────────────
	let reused = DatasetId::new();

	let tx1 = db
		.capture_measurement(
			&aspect_id,
			&reused,
			&InputMeasurement::new(base, BigDecimal::from(10)),
		)
		.await?;

	// Second call: byte-identical payload, same DatasetId → absorbed.
	let tx2 = db
		.capture_measurement(
			&aspect_id,
			&reused,
			&InputMeasurement::new(base, BigDecimal::from(10)),
		)
		.await?;
	assert_eq!(tx1, tx2, "reusing DatasetId with identical payload returns the same TxId");
	assert_eq!(
		db.get_measurements_count(&aspect_id).await?,
		1,
		"the second identical call added nothing"
	);

	// ── Fresh DatasetId, different timestamp → both stored ──────────
	db.capture_measurement(
		&aspect_id,
		&DatasetId::new(),
		&InputMeasurement::new(base + Duration::milliseconds(1), BigDecimal::from(20)),
	)
	.await?;
	assert_eq!(
		db.get_measurements_count(&aspect_id).await?,
		2,
		"fresh DatasetId with new data stored a second row"
	);

	// ── Fresh DatasetId with the SAME (ts, value) → SEAL-DUP replaces ──
	db.capture_measurement(
		&aspect_id,
		&DatasetId::new(),
		&InputMeasurement::new(base, BigDecimal::from(30)),
	)
	.await?;
	assert_eq!(
		db.get_measurements_count(&aspect_id).await?,
		2,
		"SEAL-DUP counts 2 timestamps: base (replaced) and base+1ms"
	);

	// Read back: both timestamps present, base value is 30 (the last write at that ts).
	let raw: Vec<_> = db
		.get_raw_measurements(&aspect_id, None, None, 100, 0)
		.await?
		.collect::<Vec<_>>()
		.await
		.into_iter()
		.collect::<Result<Vec<_>>>()?;
	assert_eq!(raw.len(), 2);
	let base_row = raw.iter().find(|m| m.timestamp() == base).expect("base row");
	assert_eq!(
		*base_row.value(),
		BigDecimal::from(30),
		"fresh DatasetId let the replacement through"
	);

	drop(db);
	std::env::remove_var("WEFT_LEGACY_DEFAULT_STORAGE");
	Ok(())
}

/// A-B-A shape with fresh `DatasetId` per write: every call lands.  The row
/// count stays at 1 because SEAL-DUP (#802) replaces rows at the same
/// timestamp, but every overwrite produces the correct final value.
#[serial]
#[tokio::test]
async fn aba_with_fresh_dataset_id_lands_all_writes() -> Result<()> {
	let (_dir, db_name) = seal_backed_setup();

	let db = Database::new(&db_name).await?;
	let subject = db.observe_subject("s").await?;
	let aspect = db
		.track_aspect(&subject.id(), "legacy_aba", &Resolution::Milliseconds, None)
		.await?;
	let aspect_id = aspect.id();

	let base = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();

	// A: write v=100 at ts+10
	let tx_a = db
		.capture_measurement(
			&aspect_id,
			&DatasetId::new(),
			&InputMeasurement::new(base + Duration::milliseconds(10), BigDecimal::from(100)),
		)
		.await?;
	assert_eq!(db.get_measurements_count(&aspect_id).await?, 1);

	// B: overwrite same timestamp with v=200, fresh DatasetId — must succeed
	let tx_b = db
		.capture_measurement(
			&aspect_id,
			&DatasetId::new(),
			&InputMeasurement::new(base + Duration::milliseconds(10), BigDecimal::from(200)),
		)
		.await?;
	assert_ne!(tx_b, tx_a, "fresh DatasetId ⇒ new TxId");
	assert_eq!(db.get_measurements_count(&aspect_id).await?, 1, "SEAL-DUP: count unchanged");

	// A again: overwrite with v=150, another fresh DatasetId
	let tx_c = db
		.capture_measurement(
			&aspect_id,
			&DatasetId::new(),
			&InputMeasurement::new(base + Duration::milliseconds(10), BigDecimal::from(150)),
		)
		.await?;
	assert_ne!(tx_c, tx_b, "another fresh DatasetId ⇒ new TxId");

	// Last value reads back as v=150.
	let raw: Vec<_> = db
		.get_raw_measurements(&aspect_id, None, None, 100, 0)
		.await?
		.collect::<Vec<_>>()
		.await
		.into_iter()
		.collect::<Result<Vec<_>>>()?;
	assert_eq!(raw.len(), 1, "one timestamp → one row even after three writes");
	let at_ts = raw
		.iter()
		.find(|m| m.timestamp() == base + Duration::milliseconds(10))
		.expect("ts+10 must be present");
	assert_eq!(
		*at_ts.value(),
		BigDecimal::from(150),
		"the last write's value reads back"
	);

	drop(db);
	std::env::remove_var("WEFT_LEGACY_DEFAULT_STORAGE");
	Ok(())
}

/// A reused `DatasetId` with a byte-identical (timestamp, value) pair causes
/// the second (and third) writes to be silently absorbed — `Ok` returned but
/// no data stored.  This is the observable bug #803 / #967 fix.
#[serial]
#[tokio::test]
async fn reused_dataset_id_absorbs_byte_identical_payload() -> Result<()> {
	let (_dir, db_name) = seal_backed_setup();

	let db = Database::new(&db_name).await?;
	let subject = db.observe_subject("s").await?;
	let aspect = db
		.track_aspect(&subject.id(), "legacy_reused_absorbs", &Resolution::Milliseconds, None)
		.await?;
	let aspect_id = aspect.id();

	let base = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
	let reused = DatasetId::new();

	// Write at ts+20, v=500
	let tx_a = db
		.capture_measurement(
			&aspect_id,
			&reused,
			&InputMeasurement::new(base + Duration::milliseconds(20), BigDecimal::from(500)),
		)
		.await?;
	assert_eq!(db.get_measurements_count(&aspect_id).await?, 1);

	// Same DatasetId, same (ts+20, v=500) → silently absorbed
	let tx_b = db
		.capture_measurement(
			&aspect_id,
			&reused,
			&InputMeasurement::new(base + Duration::milliseconds(20), BigDecimal::from(500)),
		)
		.await?;
	assert_eq!(tx_b, tx_a, "byte-identical payload with same DatasetId absorbed");
	assert_eq!(db.get_measurements_count(&aspect_id).await?, 1, "the second identical call was absorbed");

	// A third one: still absorbed
	let tx_c = db
		.capture_measurement(
			&aspect_id,
			&reused,
			&InputMeasurement::new(base + Duration::milliseconds(20), BigDecimal::from(500)),
		)
		.await?;
	assert_eq!(tx_c, tx_a, "third identical call also absorbed");

	// Only one stored row, value 500.
	let raw: Vec<_> = db
		.get_raw_measurements(&aspect_id, None, None, 100, 0)
		.await?
		.collect::<Vec<_>>()
		.await
		.into_iter()
		.collect::<Result<Vec<_>>>()?;
	assert_eq!(raw.len(), 1);
	assert_eq!(*raw[0].value(), BigDecimal::from(500));

	// ── A DIFFERENT timestamp with the reused DatasetId → goes through ──
	db.capture_measurement(
		&aspect_id,
		&reused,
		&InputMeasurement::new(base + Duration::milliseconds(21), BigDecimal::from(600)),
	)
	.await?;
	assert_eq!(
		db.get_measurements_count(&aspect_id).await?,
		2,
		"different payload (ts+21) with same DatasetId stores"
	);

	drop(db);
	std::env::remove_var("WEFT_LEGACY_DEFAULT_STORAGE");
	Ok(())
}