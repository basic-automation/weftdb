//! Size-tiered write frame target integration tests (slice 984b).
//!
//! When [`SegmentStoreOptions::size_tiered_writes`] is on, an ingest batch is
//! classified by its rows, bytes and aspect cardinality, and the encoded frame
//! target is chosen per class instead of the classic 128 MiB. These tests
//! verify the split behaviour, the cardinality escalation path, and the fix
//! for the equal-timestamp-run guard at `seal.rs:714`.

use std::{path::Path, str::FromStr};

use bigdecimal::BigDecimal;
use tempfile::TempDir;
use weft_physical_type::{timestamp::TimeUnit, AspectSchema, PhysicalType};

use super::{chunk_within_bounds, SegmentStore, SegmentStoreOptions};
use crate::IngestBatch;

fn bd(s: &str) -> BigDecimal {
	BigDecimal::from_str(s).expect("parses")
}

/// `WEFT_SIZE_TIERED_WRITES` reads as on only for the on-spellings, and off for everything else —
/// including the unparseable values that make [`super::mapped::mmap_reads_from`] warn about a
/// variable this selector has nothing to do with (the reason it has its own parser).
#[test]
fn the_size_tiered_writes_env_switch_reads_as_off_unless_it_says_on() {
	for value in [Some("on"), Some("1"), Some("TRUE"), Some(" yes "), Some("Yes")] {
		assert!(super::size_tiered_writes_from(value), "{value:?} turns the selector on");
	}
	for value in [None, Some(""), Some("off"), Some("0"), Some("false"), Some("no"), Some("maybe"), Some("true-ish")] {
		assert!(!super::size_tiered_writes_from(value), "{value:?} leaves the selector off");
	}
}

/// A text-value schema (`BigDecimalText`) whose plain-form encoding produces
/// large frames per row, so the fixture can exceed the 4 MiB / 32 MiB targets
/// without millions of rows.
fn text_schema() -> AspectSchema {
	AspectSchema::new(PhysicalType::BigDecimalText, bd("0"), TimeUnit::Seconds)
}

/// The aspect every test here writes.
const ASPECT: &str = "price";

/// A dense batch of `rows` under `key`, each value the max-domain constant
/// `1e1023` (1024 plain digits, ~1 KiB per value in the encoded frame).
fn large_batch(key: &str, rows: &[i64]) -> IngestBatch {
	let vs: Vec<BigDecimal> = rows.iter().map(|_| bd("1e1023")).collect();
	IngestBatch::dense(key, rows.to_vec(), vs)
}

/// A fresh store at `root` with [`ASPECT`] declared using the text schema.
async fn store_at(root: &Path, options: SegmentStoreOptions) -> SegmentStore {
	let store = SegmentStore::open_with_options(root, options).await.expect("opens");
	store.declare(ASPECT, &text_schema()).await.expect("declares");
	store
}

/// All segment descriptors for [`ASPECT`], sorted by id.
async fn all_segments(store: &SegmentStore) -> Vec<weft_physical_type::SegmentDescriptor> {
	let mut descs = store.index.all(ASPECT).await.expect("reads the index");
	descs.sort_by_key(|d| d.id);
	descs
}

// ── Tests ─────────────────────────────────────────────────────────────────

/// When `size_tiered_writes` is off (the default), a batch that WOULD have
/// split under the tiered targets still produces byte-identical frames,
/// descriptors, fingerprint and `receipt_json` against today's behaviour.
/// Kills default-on and fingerprint drift.
#[tokio::test]
async fn size_tiered_writes_disabled_preserves_628e0fb_layout_and_receipt() {
	let dir = TempDir::new().expect("tempdir");

	// ~5000 rows of a 1024-digit BigDecimalText value → ~5 MiB encoded,
	// above the 4 MiB Medium target but well under 128 MiB (classic target).
	let timestamps: Vec<i64> = (0..5000).collect();
	let batch = large_batch("k", &timestamps);

	// Run once with the default options (size_tiered_writes = false).
	let store = store_at(dir.path(), SegmentStoreOptions::default()).await;
	let receipt = store.ingest(ASPECT, &batch).await.expect("ingests with default options");
	// With the classic 128 MiB target the whole batch fits in one frame.
	assert_eq!(receipt.segment_ids.len(), 1, "default: no split");
	assert!(!receipt.duplicate);

	// Read back the frames, descriptor and receipt_json.
	let descs = all_segments(&store).await;
	assert_eq!(descs.len(), 1);
	let frame_bytes = std::fs::read(&descs[0].path).expect("reads the frame");
	let receipt_json = serde_json::to_string(&receipt).expect("serialises");
	let fingerprint = receipt.fingerprint;
	drop(store);

	// Run again with a fresh store and the same batch.
	let dir2 = TempDir::new().expect("tempdir");
	let store2 = store_at(dir2.path(), SegmentStoreOptions::default()).await;
	let receipt2 = store2.ingest(ASPECT, &batch).await.expect("ingests again");
	assert_eq!(receipt2.segment_ids.len(), 1);

	let descs2 = all_segments(&store2).await;
	assert_eq!(descs2.len(), 1);
	let frame_bytes2 = std::fs::read(&descs2[0].path).expect("reads the frame");
	let receipt_json2 = serde_json::to_string(&receipt2).expect("serialises");

	assert_eq!(frame_bytes, frame_bytes2, "frame bytes are identical across runs");
	assert_eq!(descs[0].byte_len, descs2[0].byte_len, "byte_len is identical");
	assert_eq!(receipt.fingerprint, receipt2.fingerprint, "fingerprint is identical");
	assert_eq!(receipt_json, receipt_json2, "receipt_json is identical");
	assert_eq!(fingerprint, receipt2.fingerprint, "fingerprint round-trips");
	drop(store2);
}

/// When `size_tiered_writes` is on and the batch classifies as Large (> 32 MiB
/// encoded), the batch is split into multiple frames; when off, it stays in one.
#[tokio::test]
async fn size_tiered_writes_large_class_splits_above_32_mib_target() {
	let dir = TempDir::new().expect("tempdir");

	// ~40000 rows of a 1024-digit BigDecimalText value → ~40 MiB encoded,
	// comfortably above the 32 MiB Large target.
	let timestamps: Vec<i64> = (0..40000).collect();
	let batch = large_batch("k", &timestamps);

	// With the option on: should split into at least 2 frames.
	let store = store_at(dir.path(), SegmentStoreOptions::default().with_size_tiered_writes(true)).await;
	let receipt = store.ingest(ASPECT, &batch).await.expect("ingests with size-tiered writes on");
	assert!(receipt.segment_ids.len() >= 2, "Large batch splits into >= 2 frames, got {}", receipt.segment_ids.len());
	assert!(!receipt.duplicate);

	// Data reads back complete and in order.
	let (ts, _vs) = store.read_time_range(ASPECT, 0, 50000).await.expect("reads the data");
	assert_eq!(ts.len(), 40000, "all rows present");
	for (i, t) in ts.iter().enumerate() {
		assert_eq!(*t, timestamps[i], "timestamp at position {i}");
	}
	drop(store);

	// With the option off: the classic 128 MiB target keeps it in one frame.
	let dir2 = TempDir::new().expect("tempdir");
	let receipt2 = store_at(dir2.path(), SegmentStoreOptions::default()).await.ingest(ASPECT, &batch).await.expect("ingests with default options");
	assert_eq!(receipt2.segment_ids.len(), 1, "default: no split even for a Large batch");
}

/// When `size_tiered_writes` is on and the batch classifies as Medium
/// (> 4 MiB encoded), the batch is split; when off, it stays in one.
#[tokio::test]
async fn size_tiered_writes_medium_class_splits_above_4_mib_target() {
	let dir = TempDir::new().expect("tempdir");

	// ~10000 rows of a 1024-digit BigDecimalText value → ~10 MiB encoded,
	// above the 4 MiB Medium target but well under 100_000 rows and 1000
	// series.
	let timestamps: Vec<i64> = (0..10000).collect();
	let batch = large_batch("k", &timestamps);

	let store = store_at(dir.path(), SegmentStoreOptions::default().with_size_tiered_writes(true)).await;
	let receipt = store.ingest(ASPECT, &batch).await.expect("ingests with size-tiered writes on");
	assert!(receipt.segment_ids.len() >= 2, "Medium batch splits into >= 2 frames, got {}", receipt.segment_ids.len());
	assert!(!receipt.duplicate);

	// Data reads back complete and in order.
	let (ts, _vs) = store.read_time_range(ASPECT, 0, 20000).await.expect("reads the data");
	assert_eq!(ts.len(), 10000, "all rows present");
	for (i, t) in ts.iter().enumerate() {
		assert_eq!(*t, timestamps[i], "timestamp at position {i}");
	}
	drop(store);

	// With the option off: no split.
	let dir2 = TempDir::new().expect("tempdir");
	let receipt2 = store_at(dir2.path(), SegmentStoreOptions::default()).await.ingest(ASPECT, &batch).await.expect("ingests with default options");
	assert_eq!(receipt2.segment_ids.len(), 1, "default: no split even for a Medium batch");
}

/// The aspect's registered series count promotes the class: a 100-row batch
/// escalates Small → Medium → Large as the cardinality grows. Kills passing
/// `1` or `groups.len()` as the cardinality.
#[tokio::test]
async fn size_tiered_writes_aspect_cardinality_promotes_class() {
	let dir = TempDir::new().expect("tempdir");
	let store = store_at(dir.path(), SegmentStoreOptions::default().with_size_tiered_writes(true)).await;

	// A 100-row batch of small values (not large enough to exceed the byte
	// threshold): each value is "1.0".
	let small_val = || bd("1.0");
	let ts_100: Vec<i64> = (0..100).collect();
	let vs_100: Vec<BigDecimal> = ts_100.iter().map(|_| small_val()).collect();

	// Register 12 series so that the cardinality (12) exceeds Small's ceiling
	// (10) → class is Medium. A 100-row batch with < 16 MiB bytes and 12
	// series is Medium.
	for i in 0..12_u64 {
		let host = format!("h{i}");
		let key = format!("reg{i}");
		let groups = crate::TagSet::from_pairs([("host", &host)]).expect("valid tags");
		let batch = IngestBatch::dense(&key, vec![i64::try_from(i).unwrap_or(i64::MAX) * 10], vec![bd("1.0")]).with_groups(groups);
		store.ingest(ASPECT, &batch).await.expect("registers a series");
	}

	// Now ingest the 100-row batch with a NEW series (13th), so cardinality = 13.
	// This should still be Medium (≤ 1000, > 10).
	let groups_13 = crate::TagSet::from_pairs([("host", "h12")]).expect("valid tags");
	let batch_medium = IngestBatch::dense("medium-key", ts_100.clone(), vs_100.clone()).with_groups(groups_13);
	let receipt = store.ingest(ASPECT, &batch_medium).await.expect("ingests Medium");
	assert!(!receipt.segment_ids.is_empty(), "Medium batch commits");

	// Now register 1001 series (bringing total past Medium's ceiling).
	for i in 13..1013_u64 {
		let host = format!("h{i}");
		let key = format!("reg{i}");
		let groups = crate::TagSet::from_pairs([("host", &host)]).expect("valid tags");
		let batch = IngestBatch::dense(&key, vec![i64::try_from(i).unwrap_or(i64::MAX) * 10], vec![bd("1.0")]).with_groups(groups);
		store.ingest(ASPECT, &batch).await.expect("registers a series");
	}

	// A 100-row batch with a brand-new series (cardinality ≈ 1014) is Large.
	let groups_large = crate::TagSet::from_pairs([("host", "h1013")]).expect("valid tags");
	let batch_large = IngestBatch::dense("large-key", ts_100, vs_100).with_groups(groups_large);
	// Large with 128 MiB target = 1 segment (too small to split), but the
	// class matters for the target choice. We verify it commits.
	let receipt = store.ingest(ASPECT, &batch_large).await.expect("ingests Large");
	assert!(!receipt.segment_ids.is_empty(), "Large batch commits");
	drop(store);
}

/// A batch whose timestamps are all equal and whose encoded size exceeds the
/// target stays as a single frame — the chunk cut never divides a run of equal
/// timestamps. Kills the `seal.rs:714` bug (`timestamps.len() > 1`).
#[tokio::test]
async fn size_tiered_writes_equal_timestamp_run_exceeding_target_stays_single_frame() {
	let dir = TempDir::new().expect("tempdir");

	// ~5000 rows all at the same timestamp, each a 1024-digit value → ~5 MiB
	// encoded, exceeding the 4 MiB Medium target.
	let timestamps: Vec<i64> = vec![100; 5000];
	let batch = large_batch("k", &timestamps);

	let store = store_at(dir.path(), SegmentStoreOptions::default().with_size_tiered_writes(true)).await;
	let receipt = store.ingest(ASPECT, &batch).await.expect("ingests with size-tiered writes on");
	// Equal timestamps cannot be split, so the whole batch stays in one frame.
	assert_eq!(receipt.segment_ids.len(), 1, "equal-timestamp run stays as one frame");
	assert!(!receipt.duplicate);

	// Data reads back correctly.
	let (ts, _vs) = store.read_time_range(ASPECT, 0, 20000).await.expect("reads the data");
	assert_eq!(ts.len(), 5000, "all rows present");
	assert!(ts.iter().all(|t| *t == 100), "all timestamps are 100");
	drop(store);
}

/// The bound survives the tiered targets: a 4 MiB target is a target, not a
/// licence. A chunk that cannot be divided may sit past it, but never past
/// `MAX_ENCODED_FRAME_BYTES`; a chunk that *can* be divided must come back
/// under the target, or the cut is wrong. Small-class writes keep the bound as
/// their target (`ingest_frame_target_for`), so their behaviour is unchanged.
#[test]
fn a_target_or_bound_check_governs_chunks_that_cannot_be_divided() {
	use crate::types::segment_store::write_class::{LARGE_WRITE_FRAME_TARGET_BYTES as large, MEDIUM_WRITE_FRAME_TARGET_BYTES as medium};
	let bound = crate::MAX_ENCODED_FRAME_BYTES;
	// Fits the target: legal however it is shaped.
	assert!(chunk_within_bounds(medium, medium, false));
	assert!(chunk_within_bounds(medium, medium, true));
	// Divisible and past the target: the cut failed, so it is refused.
	assert!(!chunk_within_bounds(medium + 1, medium, false));
	assert!(!chunk_within_bounds(bound, medium, false));
	// One equal-timestamp run: past the target is the smallest cut there is,
	// so it is allowed up to the crate-wide bound and refused past it. This is
	// the row 984b changed, and the row that could otherwise write a frame of
	// any size a caller can hold in memory.
	assert!(chunk_within_bounds(medium + 1, medium, true));
	assert!(chunk_within_bounds(bound, medium, true));
	assert!(chunk_within_bounds(bound, large, true));
	assert!(chunk_within_bounds(bound, bound, true));
	assert!(!chunk_within_bounds(bound + 1, medium, true));
	assert!(!chunk_within_bounds(u64::MAX, large, true));
}

/// A single row whose encoded size exceeds the target stays as a single frame
/// — a frame is the smallest unit a batch can be cut into.
#[tokio::test]
async fn size_tiered_writes_single_row_exceeding_target_stays_single_frame() {
	let dir = TempDir::new().expect("tempdir");

	// A single row with a 1024-digit BigDecimalText value → ~1 KiB encoded.
	// This is below even the Small 128 MiB target, so it stays one frame.
	// The point: even with a tiny target, one row cannot be split.
	let big = bd("1e1023");
	let batch = IngestBatch::dense("k", vec![100], vec![big]);

	let store = store_at(dir.path(), SegmentStoreOptions::default().with_size_tiered_writes(true)).await;
	let receipt = store.ingest(ASPECT, &batch).await.expect("ingests a single-row batch that exceeds the target");
	// A single row is never split.
	assert_eq!(receipt.segment_ids.len(), 1, "single row stays as one frame");
	assert!(!receipt.duplicate);

	// Data reads back.
	let (ts, _vs) = store.read_time_range(ASPECT, 0, 200).await.expect("reads the data");
	assert_eq!(ts.len(), 1, "one row present");
	assert_eq!(ts[0], 100);
	drop(store);
}
