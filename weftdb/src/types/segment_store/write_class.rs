//! Size-tiered write class selector (B-resilience, slice 984a).
//!
//! A pure function that maps observable write metrics to a named size class.
//!
//! The class is **advisory only** until a later slice consumes it: nothing in
//! the ingest or compaction path changes behaviour based on it yet. The
//! thresholds are the audit's best estimate (see the constant citations below)
//! and may be tuned once the selector is wired.

// `write_class` and its thresholds are consumed by slice 984b (the size-tiered
// write wiring in `seal.rs` and its integration tests), so dead_code is no
// longer needed here.

/// A size class for an ingest batch.
///
/// The class is **advisory only** — a later slice (984b) will wire the selector
/// into the ingest path, but in this slice no code reads the class to choose a
/// different write path, encoding, frame target, or concurrency level. The
/// class exists so the wiring slice can decide how to use it without changing
/// the classification logic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteClass {
	/// A small batch: low row count, low bytes, and few series. A later slice
	/// may choose a simpler write path, a smaller frame target, or a lower
	/// concurrency level.
	Small,
	/// A medium batch: moderate row count, moderate bytes, and moderate series
	/// cardinality. A later slice may use the standard write path with tuned
	/// parameters.
	Medium,
	/// A large batch: at or approaching [`MAX_ENCODED_FRAME_BYTES`](crate::MAX_ENCODED_FRAME_BYTES)
	/// in one dimension, or very high cardinality. A later slice may split the
	/// batch across frames, use a higher concurrency level, or apply a
	/// cardinality-aware batching strategy.
	Large,
}

// ── Threshold constants ──────────────────────────────────────────────────
// All thresholds are sourced from the 2026-12-02 B-resilience audit
// (`docs/research/write-retry-audit.md`). The audit verified that no size-tier
// dispatch exists anywhere in the codebase; these thresholds define where one
// would be useful. Each constant's doc comment cites the audit finding it
// supports.

/// The row-count ceiling for a [`Small`](WriteClass::Small) batch.
///
/// Audit: the default compaction target is 65,536 rows per segment
/// (`DEFAULT_COMPACT_TARGET_ROWS`, `weft-server/src/startup/daemons.rs`).
/// A batch at or below 10,000 rows fits well inside that target, so a
/// small-batch write path could seal it without triggering compaction soon.
pub const SMALL_WRITE_THRESHOLD_ROWS: usize = 10_000;

/// The byte-count ceiling for a [`Small`](WriteClass::Small) batch.
///
/// Audit: [`MAX_ENCODED_FRAME_BYTES`](crate::MAX_ENCODED_FRAME_BYTES) is
/// 128 MiB (`weftdb/src/types/ingest.rs:53`). 1 MiB is well below that
/// target and represents a batch that fits in a single small frame without
/// chunking.
pub const SMALL_WRITE_THRESHOLD_BYTES: usize = 1_048_576;

/// The cardinality ceiling for a [`Small`](WriteClass::Small) batch.
///
/// Audit: no per-batch cardinality-based dispatch exists; the only
/// cardinality ceiling is [`DEFAULT_MAX_SERIES_PER_ASPECT`](crate::DEFAULT_MAX_SERIES_PER_ASPECT)
/// at 100,000 series per aspect (TAG-11). A batch with 10 or fewer series
/// is low-cardinality and imposes little series-key overhead in the segment
/// envelope.
pub const SMALL_WRITE_THRESHOLD_CARDINALITY: usize = 10;

/// The row-count ceiling for a [`Medium`](WriteClass::Medium) batch.
///
/// Audit: the default compaction target is 65,536 rows per segment. A batch
/// up to 100,000 rows is still a single-segment candidate but may trigger
/// compaction sooner than a Small batch.
pub const MEDIUM_WRITE_THRESHOLD_ROWS: usize = 100_000;

/// The byte-count ceiling for a [`Medium`](WriteClass::Medium) batch.
///
/// Audit: [`MAX_ENCODED_FRAME_BYTES`](crate::MAX_ENCODED_FRAME_BYTES) is
/// 128 MiB. 16 MiB is ⅛ of that target, well within a single frame but
/// large enough that chunking may be needed for high-cardinality series.
pub const MEDIUM_WRITE_THRESHOLD_BYTES: usize = 16_777_216;

/// The cardinality ceiling for a [`Medium`](WriteClass::Medium) batch.
///
/// Audit: no per-batch cardinality-based dispatch exists. A batch with up to
/// 1,000 series is moderate cardinality — the series-key envelope overhead is
/// non-trivial but still manageable within a single frame.
pub const MEDIUM_WRITE_THRESHOLD_CARDINALITY: usize = 1_000;

/// The encoded-frame target for a [`Medium`](WriteClass::Medium) batch when
/// size-tiered writes are on: 4 MiB. The audit at
/// `docs/research/write-retry-audit.md:115` confirms "no per-tier override of
/// MAX_ENCODED_FRAME_BYTES", so this target exists here, not on the option
/// struct.
///
/// **Why below the classification ceiling.** [`MEDIUM_WRITE_THRESHOLD_BYTES`]
/// is 16 MiB. A target equal to the ceiling can never be exceeded, so the
/// tier would be observably dead: every Medium batch would fit in one frame
/// and never split. Setting the target at 4 MiB ensures a Medium batch whose
/// encoded frame exceeds 4 MiB is split into multiple frames while a batch
/// below 4 MiB stays in one.
pub(crate) const MEDIUM_WRITE_FRAME_TARGET_BYTES: u64 = 4 * 1024 * 1024;

/// The encoded-frame target for a [`Large`](WriteClass::Large) batch when
/// size-tiered writes are on: 32 MiB. The audit at
/// `docs/research/write-retry-audit.md:121` confirms "no per-tier override of
/// MAX_ENCODED_FRAME_BYTES", so this target exists here, not on the option
/// struct.
///
/// **Why below the classification ceiling.** [`MEDIUM_WRITE_THRESHOLD_BYTES`]
/// is 16 MiB, but the Large class catches everything above the Medium
/// thresholds. Without a distinct target, Large batches would keep the classic
/// 128 MiB target and never split. Setting the target at 32 MiB is below
/// `MAX_ENCODED_FRAME_BYTES` (128 MiB) and above `MEDIUM_WRITE_THRESHOLD_BYTES`
/// (16 MiB), so a Large batch between 16 MiB and 32 MiB stays in one frame
/// while one above 32 MiB splits. A [`Small`](WriteClass::Small) batch keeps
/// [`crate::MAX_ENCODED_FRAME_BYTES`] (128 MiB) — small writes never fragment.
pub(crate) const LARGE_WRITE_FRAME_TARGET_BYTES: u64 = 32 * 1024 * 1024;

/// The encoded-frame target for an ingest of `groups` when the batch is
/// classified as `class`: the class-specific target less
/// [`series_envelope_overhead`] for a tagged batch, matching the shape of
/// [`ingest_frame_target`](crate::ingest_frame_target).
///
/// A [`Small`](WriteClass::Small) batch keeps the classic 128 MiB target:
/// small writes never fragment. [`Medium`](WriteClass::Medium) uses
/// [`MEDIUM_WRITE_FRAME_TARGET_BYTES`] and [`Large`](WriteClass::Large) uses
/// [`LARGE_WRITE_FRAME_TARGET_BYTES`].
#[must_use]
pub(crate) fn ingest_frame_target_for(groups: &crate::TagSet, class: WriteClass) -> u64 {
	let base = match class {
		WriteClass::Small => crate::MAX_ENCODED_FRAME_BYTES,
		WriteClass::Medium => MEDIUM_WRITE_FRAME_TARGET_BYTES,
		WriteClass::Large => LARGE_WRITE_FRAME_TARGET_BYTES,
	};
	if groups.is_empty() {
		base
	} else {
		base.saturating_sub(super::series_envelope_overhead(groups.series_key()))
	}
}

/// Classify an ingest batch into a [`WriteClass`].
///
/// The classification is based on three observable metrics:
/// - `batch_rows`: the number of rows in the batch.
/// - `batch_bytes`: the encoded byte size of the batch (may be estimated
///   before sealing).
/// - `cardinality`: the number of distinct series the batch names (for a
///   tagged batch; `0` or `1` for an untagged batch).
///
/// A batch is classified as the highest class that **any** of its metrics
/// meets or exceeds — this is the "cardinality dominance" rule: a batch with
/// few rows and few bytes but many distinct series still classifies as Large
/// because high-cardinality batches impose disproportionate per-series overhead
/// in the segment envelope and index.
///
/// # Classification rules
///
/// | Condition | Class |
/// |-----------|-------|
/// | `batch_rows <= SMALL_WRITE_THRESHOLD_ROWS` **and** `batch_bytes <= SMALL_WRITE_THRESHOLD_BYTES` **and** `cardinality <= SMALL_WRITE_THRESHOLD_CARDINALITY` | [`Small`](WriteClass::Small) |
/// | `batch_rows <= MEDIUM_WRITE_THRESHOLD_ROWS` **and** `batch_bytes <= MEDIUM_WRITE_THRESHOLD_BYTES` **and** `cardinality <= MEDIUM_WRITE_THRESHOLD_CARDINALITY` | [`Medium`](WriteClass::Medium) |
/// | Everything else | [`Large`](WriteClass::Large) |
///
/// # Advisory only
///
/// The class is **advisory** — nothing in the ingest or compaction path
/// currently reads it. This function exists so the wiring slice (984b) can
/// consume it without redefining the classification logic.
#[must_use]
pub const fn write_class(batch_rows: usize, batch_bytes: usize, cardinality: usize) -> WriteClass {
	if batch_rows <= SMALL_WRITE_THRESHOLD_ROWS && batch_bytes <= SMALL_WRITE_THRESHOLD_BYTES && cardinality <= SMALL_WRITE_THRESHOLD_CARDINALITY {
		return WriteClass::Small;
	}

	if batch_rows <= MEDIUM_WRITE_THRESHOLD_ROWS && batch_bytes <= MEDIUM_WRITE_THRESHOLD_BYTES && cardinality <= MEDIUM_WRITE_THRESHOLD_CARDINALITY {
		return WriteClass::Medium;
	}

	WriteClass::Large
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A batch exactly at every Small threshold is still Small.
	#[test]
	fn exactly_at_small_threshold_is_small() {
		assert_eq!(write_class(SMALL_WRITE_THRESHOLD_ROWS, SMALL_WRITE_THRESHOLD_BYTES, SMALL_WRITE_THRESHOLD_CARDINALITY), WriteClass::Small);
	}

	/// A batch one row above the Small threshold is Medium (if within Medium).
	#[test]
	fn one_row_above_small_is_medium() {
		assert_eq!(write_class(SMALL_WRITE_THRESHOLD_ROWS + 1, SMALL_WRITE_THRESHOLD_BYTES, SMALL_WRITE_THRESHOLD_CARDINALITY), WriteClass::Medium);
	}

	/// A batch one byte above the Small threshold is Medium (if within Medium).
	#[test]
	fn one_byte_above_small_is_medium() {
		assert_eq!(write_class(SMALL_WRITE_THRESHOLD_ROWS, SMALL_WRITE_THRESHOLD_BYTES + 1, SMALL_WRITE_THRESHOLD_CARDINALITY), WriteClass::Medium);
	}

	/// A batch with one more series than the Small cardinality threshold is
	/// Medium (if within Medium).
	#[test]
	fn one_cardinality_above_small_is_medium() {
		assert_eq!(write_class(SMALL_WRITE_THRESHOLD_ROWS, SMALL_WRITE_THRESHOLD_BYTES, SMALL_WRITE_THRESHOLD_CARDINALITY + 1), WriteClass::Medium);
	}

	/// A batch exactly at every Medium threshold is Medium.
	#[test]
	fn exactly_at_medium_threshold_is_medium() {
		assert_eq!(write_class(MEDIUM_WRITE_THRESHOLD_ROWS, MEDIUM_WRITE_THRESHOLD_BYTES, MEDIUM_WRITE_THRESHOLD_CARDINALITY), WriteClass::Medium);
	}

	/// A batch one row above the Medium threshold is Large.
	#[test]
	fn one_row_above_medium_is_large() {
		assert_eq!(write_class(MEDIUM_WRITE_THRESHOLD_ROWS + 1, MEDIUM_WRITE_THRESHOLD_BYTES, MEDIUM_WRITE_THRESHOLD_CARDINALITY), WriteClass::Large);
	}

	/// A batch one byte above the Medium threshold is Large.
	#[test]
	fn one_byte_above_medium_is_large() {
		assert_eq!(write_class(MEDIUM_WRITE_THRESHOLD_ROWS, MEDIUM_WRITE_THRESHOLD_BYTES + 1, MEDIUM_WRITE_THRESHOLD_CARDINALITY), WriteClass::Large);
	}

	/// A batch with one more series than the Medium cardinality threshold is
	/// Large (cardinality dominance).
	#[test]
	fn one_cardinality_above_medium_is_large() {
		assert_eq!(write_class(MEDIUM_WRITE_THRESHOLD_ROWS, MEDIUM_WRITE_THRESHOLD_BYTES, MEDIUM_WRITE_THRESHOLD_CARDINALITY + 1), WriteClass::Large);
	}

	/// A zero-row batch is Small (no rows, no bytes, no series).
	#[test]
	fn zero_rows_is_small() {
		assert_eq!(write_class(0, 0, 0), WriteClass::Small);
	}

	/// A batch larger than `MAX_ENCODED_FRAME_BYTES` is Large (approaching
	/// the frame target).
	#[test]
	fn batch_larger_than_max_frame_is_large() {
		let big = usize::try_from(crate::MAX_ENCODED_FRAME_BYTES + 1).expect("the frame target fits a usize");
		// Even with Small rows and cardinality, the byte count dominates.
		assert_eq!(write_class(1, big, 0), WriteClass::Large);
	}

	/// Cardinality dominance: a batch with few rows and few bytes but many
	/// series classifies as Large.
	#[test]
	fn cardinality_dominance_makes_large() {
		assert_eq!(write_class(5, 1_000, MEDIUM_WRITE_THRESHOLD_CARDINALITY + 1), WriteClass::Large);
	}

	/// Cardinality dominance: a batch with few rows and few bytes but moderate
	/// series classifies as Medium.
	#[test]
	fn cardinality_dominance_makes_medium() {
		assert_eq!(write_class(5, 1_000, SMALL_WRITE_THRESHOLD_CARDINALITY + 1), WriteClass::Medium);
	}
}
