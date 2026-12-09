#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]
#![allow(clippy::multiple_crate_versions)]
//! The checked-in **tagged** store fixture (TAG-12, issue #341).
//!
//! [`tests/fixtures/tagged_v2_store/root`](tests/fixtures/tagged_v2_store/) is a segment
//! store root as WeftDB 0.4 wrote it through the public [`SegmentStore::ingest`], at
//! store layout 2 with every migration through `0008_upsert_keys` applied. It holds two
//! aspects with several tagged series each, beside rows in series 0, so the tagged
//! on-disk shapes are all on it: the series-key frame envelope, the `series` catalog,
//! `segment_index.series_id`, a paged tagged frame, a nullable tagged frame and a tagged
//! series whose second batch overlaps its first.
//!
//! `expected_reads.txt` is what [`fixture_reads`] returned on the build that wrote the
//! fixture. Two tests hold it:
//!
//! - [`the_checked_in_tagged_store_reads_what_its_writer_read`] opens a copy of the
//!   checked-in root three times. Every open must read exactly that text, and no open may
//!   rewrite a frame. A later build that changes how a tagged store is laid out or read,
//!   without a migration that keeps this store readable, fails here.
//! - [`a_fresh_store_written_the_same_way_reads_the_same`] writes a new store with
//!   [`write_tagged_layout`] and requires the same text. It ties the checked-in text to
//!   the writer below, so a change in read semantics fails both tests, and a change only
//!   in the on-disk shape fails the first alone.
//!
//! The fixture is not meant to be regenerated. [`regenerate_the_tagged_store_fixture`]
//! (ignored) writes a new one under [`REGENERATE_DIR`], for
//! the one case where an on-disk change is deliberate and recorded in `DECISIONS.md` and
//! `UPGRADING.md`.

use std::{
	collections::BTreeMap, fmt::Write as _, path::{Path, PathBuf}, str::FromStr
};

use bigdecimal::BigDecimal;
use weft_physical_type::{AspectSchema, PhysicalType, TimeUnit};
use weft_reduce::Aggregation;
use weftdb::{IngestBatch, Resolution, SegmentStore, SeriesId, SeriesSelector, StoreError, TagSet, STORE_FORMAT_FILE, SUPPORTED_LAYOUT};

fn bd(s: &str) -> BigDecimal {
	BigDecimal::from_str(s).expect("parses")
}

fn tags(pairs: &[(&str, &str)]) -> TagSet {
	TagSet::from_pairs(pairs.iter().copied()).expect("valid tags")
}

/// The aspects the fixture holds, in the order their reads are rendered.
const ASPECTS: [&str; 2] = ["cpu", "mem"];

/// Each aspect's series, as the tag pairs that name them; the empty set is series 0.
fn series_of(aspect: &str) -> Vec<Vec<(&'static str, &'static str)>> {
	match aspect {
		"cpu" => vec![vec![], vec![("dc", "x"), ("host", "a")], vec![("dc", "x"), ("host", "b")], vec![("dc", "y"), ("host", "c")]],
		"mem" => vec![vec![("host", "a")], vec![("host", "b")]],
		other => panic!("no such fixture aspect {other}"),
	}
}

/// The writes the fixture was made from, every one through the public `ingest`:
///
/// - `cpu`: series 0 with six dense rows; `{dc=x,host=a}` with a dense batch and then a
///   paged one (4 rows a page) after it; `{dc=x,host=b}` with a dense batch and a second
///   batch that rewrites two of its instants and adds one past its end; `{dc=y,host=c}`
///   with a nullable batch.
/// - `mem`: `{host=a}` and `{host=b}`, one dense batch each, at the same instants.
async fn write_tagged_layout(store: &SegmentStore) {
	let schema = AspectSchema::new(PhysicalType::F64, bd("0"), TimeUnit::Seconds);
	for aspect in ASPECTS {
		store.declare(aspect, &schema).await.expect("declares");
	}
	let ingest = |aspect: &'static str, batch: IngestBatch| async move { store.ingest(aspect, &batch).await.unwrap_or_else(|e| panic!("ingests {} into {aspect}: {e:#}", batch.key)) };
	let tens = |n: i64, from: i64| (0..n).map(|i| from + i * 10).collect::<Vec<_>>();

	ingest("cpu", IngestBatch::dense("u-1", tens(6, 0), (0..6).map(|i| bd(&format!("{i}.25"))).collect())).await;
	ingest("cpu", IngestBatch::dense("a-1", tens(10, 0), (0..10).map(|i| bd(&format!("{}.5", 10 + i))).collect()).with_groups(tags(&[("host", "a"), ("dc", "x")]))).await;
	ingest("cpu", IngestBatch::dense("a-2", tens(12, 100), (0..12).map(|i| BigDecimal::from(50 - i * 3)).collect()).with_groups(tags(&[("host", "a"), ("dc", "x")])).with_rows_per_page(Some(4))).await;
	ingest("cpu", IngestBatch::dense("b-1", tens(10, 0), (0..10).map(|i| BigDecimal::from(100 + i)).collect()).with_groups(tags(&[("host", "b"), ("dc", "x")]))).await;
	ingest("cpu", IngestBatch::dense("b-2", vec![40, 50, 100], vec![bd("-1.5"), bd("-2.5"), bd("110")]).with_groups(tags(&[("host", "b"), ("dc", "x")]))).await;
	ingest("cpu", IngestBatch::new("c-1", vec![0, 30, 60, 90, 120, 150], vec![Some(bd("7.75")), None, Some(bd("-3")), None, Some(bd("12")), Some(bd("0.125"))]).with_groups(tags(&[("host", "c"), ("dc", "y")]))).await;
	ingest("mem", IngestBatch::dense("ma-1", tens(7, 0), (0..7).map(|i| BigDecimal::from(1024 + i * 16)).collect()).with_groups(tags(&[("host", "a")]))).await;
	ingest("mem", IngestBatch::dense("mb-1", tens(7, 0), (0..7).map(|i| BigDecimal::from(2048 - i * 32)).collect()).with_groups(tags(&[("host", "b")]))).await;
}

/// The selector that names exactly the series `pairs` names: series 0 for no pairs.
fn selector_for(pairs: &[(&str, &str)]) -> SeriesSelector {
	if pairs.is_empty() {
		SeriesSelector::untagged()
	} else {
		SeriesSelector::exact(pairs.iter().map(|&(k, v)| (k, Some(v)))).expect("a valid selector")
	}
}

/// Every read the store serves over [`write_tagged_layout`]'s series, rendered as text.
///
/// For each series: the id its exact selector resolves to and the tags the catalog gives
/// back for that id, the whole range, single and batched points, the latest row, a
/// downsample its sidecars can answer and one only the frames can (P50), and a value
/// range. Then the selectors that must not resolve to one series: an ambiguous one, and
/// one that matches nothing.
async fn fixture_reads(store: &SegmentStore) -> String {
	let show = |vs: &[Option<BigDecimal>]| vs.iter().map(|v| v.as_ref().map_or_else(|| "null".to_string(), BigDecimal::to_plain_string)).collect::<Vec<_>>().join(",");
	let instants = [0_i64, 40, 50, 55, 90, 100, 110, 150, 210, 999];
	let mut out = String::new();
	for aspect in ASPECTS {
		writeln!(out, "{aspect} segments {}", store.segment_count(aspect).await.expect("counts segments")).expect("formats");
		for pairs in series_of(aspect) {
			let label = if pairs.is_empty() { "{}".to_string() } else { format!("{{{}}}", pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",")) };
			let id = store.resolve_series(aspect, &selector_for(&pairs)).await.expect("resolves").unwrap_or_else(|| panic!("{aspect} {label} resolves to a series"));
			let tags_back = store.series_tags(aspect, id).await.expect("reads the catalog").expect("the id is registered");
			assert_eq!(tags_back, tags(&pairs), "{aspect} {label}: the catalog gives back the tags the series was written with");
			writeln!(out, "{aspect} {label} id={}", id.0).expect("formats");

			let (ts, vs) = store.read_time_range_of(aspect, id, i64::MIN, i64::MAX).await.expect("reads the range");
			writeln!(out, "{aspect} {label} range {ts:?} [{}]", show(&vs)).expect("formats");
			let mut points = Vec::new();
			for &t in &instants {
				points.push(store.read_point_of(aspect, id, t).await.expect("reads a point"));
			}
			writeln!(out, "{aspect} {label} points {instants:?} [{}]", show(&points)).expect("formats");
			let batch = store.read_points_of(aspect, id, &instants).await.expect("reads points");
			writeln!(out, "{aspect} {label} batch [{}]", show(&batch)).expect("formats");
			let latest = store.read_latest_of(aspect, id).await.expect("reads the latest row");
			writeln!(out, "{aspect} {label} latest {}", latest.map_or_else(|| "none".to_string(), |(t, v)| format!("{t} {}", show(&[v])))).expect("formats");
			for aggregations in [&[Aggregation::Min, Aggregation::Max, Aggregation::Sum, Aggregation::Last][..], &[Aggregation::P50][..]] {
				for bucket in store.downsample_range_of(aspect, id, i64::MIN, i64::MAX, Resolution::Minutes, aggregations).await.expect("downsamples") {
					write!(out, "{aspect} {label} bucket {} n={}", bucket.timestamp.timestamp(), bucket.count).expect("formats");
					for (name, value) in &bucket.values {
						write!(out, " {name}={}", value.to_plain_string()).expect("formats");
					}
					writeln!(out).expect("formats");
				}
			}
			let (vts, vvs) = store.read_value_range_of(aspect, id, &bd("-5"), &bd("50")).await.expect("reads a value range");
			writeln!(out, "{aspect} {label} values {vts:?} [{}]", vvs.iter().map(BigDecimal::to_plain_string).collect::<Vec<_>>().join(",")).expect("formats");
		}
	}
	let loose = SeriesSelector::new([("dc", Some("x"))]).expect("a valid selector");
	let err = store.resolve_series("cpu", &loose).await.expect_err("two series carry dc=x");
	writeln!(out, "cpu {{dc=x}} resolves to {:?}", err.downcast_ref::<StoreError>()).expect("formats");
	let none = SeriesSelector::exact([("host", Some("z"))]).expect("a valid selector");
	writeln!(out, "mem {{host=z}} resolves to {:?}", store.resolve_series("mem", &none).await.expect("resolves")).expect("formats");
	out
}

/// Where [`regenerate_the_tagged_store_fixture`] writes. The index records every frame
/// by an absolute path, so a fixed, host-neutral root keeps the checked-in index free of
/// the machine it was written on; the checked-in fixture's paths point here.
const REGENERATE_DIR: &str = "/var/tmp/weft-tagged-v2-fixture";

/// The checked-in fixture's directory.
fn fixture_dir() -> PathBuf {
	Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tagged_v2_store")
}

/// Copy the directory `src` to `dst`, recursively.
fn copy_tree(src: &Path, dst: &Path) {
	std::fs::create_dir_all(dst).expect("creates the copy");
	for entry in std::fs::read_dir(src).unwrap_or_else(|e| panic!("lists {}: {e}", src.display())) {
		let entry = entry.expect("reads an entry");
		let to = dst.join(entry.file_name());
		if entry.file_type().expect("reads the entry type").is_dir() {
			copy_tree(&entry.path(), &to);
		} else {
			std::fs::copy(entry.path(), &to).unwrap_or_else(|e| panic!("copies {}: {e}", entry.path().display()));
		}
	}
}

/// Every file under `dir` with its bytes, keyed by its path below `dir`.
fn tree_bytes(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
	fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
		for entry in std::fs::read_dir(dir).expect("lists") {
			let path = entry.expect("reads an entry").path();
			if path.is_dir() {
				walk(base, &path, out);
			} else {
				out.insert(path.strip_prefix(base).expect("under the base").to_path_buf(), std::fs::read(&path).expect("reads a file"));
			}
		}
	}
	let mut out = BTreeMap::new();
	walk(dir, dir, &mut out);
	out
}

/// A copy of the checked-in tagged store, opened three times, reads exactly what the
/// build that wrote it read, and no open rewrites a frame or a sidecar. The store is at
/// a layout this build reads, and its opens neither create it nor fall back to
/// report-only recovery.
#[tokio::test]
async fn the_checked_in_tagged_store_reads_what_its_writer_read() {
	let fixture = fixture_dir();
	let expected = std::fs::read_to_string(fixture.join("expected_reads.txt")).expect("reads the expected reads");
	let dir = tempfile::TempDir::new().expect("tempdir");
	let root = dir.path().join("store");
	copy_tree(&fixture.join("root"), &root);
	assert!(root.join(STORE_FORMAT_FILE).exists(), "the fixture carries its layout marker");
	let frames_before = tree_bytes(&root.join("segments"));
	assert!(frames_before.keys().any(|p| p.extension().is_some_and(|e| e == "weftseg")), "the fixture holds frames");

	for open in 1..=3 {
		let store = SegmentStore::open(&root).await.unwrap_or_else(|e| panic!("open {open}: {e:#}"));
		let report = store.open_report().clone();
		assert!(!report.created_new, "open {open} found the store, it did not make one: {report:?}");
		assert!(!report.recovery_report_only, "open {open}: the fixture's layout is not newer than this build's: {report:?}");
		let format = store.store_format();
		assert!(format.min_read_layout <= SUPPORTED_LAYOUT, "open {open}: this build may read the store: {format:?}");
		let reads = fixture_reads(&store).await;
		drop(store);
		assert_eq!(reads, expected, "open {open} reads what the build that wrote the fixture read");
	}
	assert_eq!(tree_bytes(&root.join("segments")), frames_before, "no open rewrites a frame or a sidecar");
}

/// A store written now with [`write_tagged_layout`] reads the checked-in text too, so the
/// text is the writer's, not a stale copy.
#[tokio::test]
async fn a_fresh_store_written_the_same_way_reads_the_same() {
	let expected = std::fs::read_to_string(fixture_dir().join("expected_reads.txt")).expect("reads the expected reads");
	let dir = tempfile::TempDir::new().expect("tempdir");
	let store = SegmentStore::open(dir.path()).await.expect("opens");
	write_tagged_layout(&store).await;
	let reads = fixture_reads(&store).await;
	drop(store);
	assert_eq!(reads, expected, "the writer and the checked-in reads agree");
}

/// Writes a new fixture (`root/` and `expected_reads.txt`) under
/// [`REGENERATE_DIR`], whose `root/` must not exist yet. Ignored: the checked-in fixture is kept as written, and a
/// new one replaces it only with a recorded on-disk change. The store's `LOCK` files are
/// left out, as a closed store's would be.
#[tokio::test]
#[ignore = "writes a new fixture; run only to replace the checked-in one deliberately"]
async fn regenerate_the_tagged_store_fixture() {
	let out = PathBuf::from(REGENERATE_DIR);
	let root = out.join("root");
	assert!(!root.exists(), "{} already exists", root.display());
	std::fs::create_dir_all(&out).expect("creates the output directory");
	let store = SegmentStore::open(&root).await.expect("opens");
	write_tagged_layout(&store).await;
	let reads = fixture_reads(&store).await;
	drop(store);
	for lock in ["LOCK", "LOCK.holder"] {
		let path = root.join(lock);
		if path.exists() {
			std::fs::remove_file(&path).expect("removes the lock file");
		}
	}
	std::fs::write(out.join("expected_reads.txt"), reads).expect("writes the expected reads");
}

/// The series ids the fixture's catalog gave out are the ones a fresh store gives out
/// for the same writes, in write order: ids are allocated per aspect from 1 and series 0
/// is the empty set. Pinned apart from the reads so an allocation change names itself.
#[tokio::test]
async fn series_ids_are_allocated_in_write_order() {
	let dir = tempfile::TempDir::new().expect("tempdir");
	let store = SegmentStore::open(dir.path()).await.expect("opens");
	write_tagged_layout(&store).await;
	let mut got = Vec::new();
	for aspect in ASPECTS {
		for pairs in series_of(aspect) {
			got.push((aspect, store.resolve_series(aspect, &selector_for(&pairs)).await.expect("resolves").expect("one series")));
		}
	}
	drop(store);
	let want = [("cpu", SeriesId::UNTAGGED), ("cpu", SeriesId(1)), ("cpu", SeriesId(2)), ("cpu", SeriesId(3)), ("mem", SeriesId(1)), ("mem", SeriesId(2))];
	assert_eq!(got, want);
}
