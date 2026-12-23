#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]
#![allow(clippy::multiple_crate_versions)]
//! The layout-2 upgrade gate (FRE-18): open what the **v1.0.0-beta.4** and
//! **v1.0.0-rc.1** releases wrote with **this** build.
//!
//! `compat/fixtures/<release>/` holds a layout-2 store each release's `weft-server`
//! wrote — beta.4's built from its tag, rc.1's the published release archive's own
//! binary — plus every read that server answered while it owned the files
//! (`expected_reads.txt`) and the series ids its catalog gave each tag set
//! (`aspect_stats.txt`). `scripts/compat/make-layout2-fixtures.sh` regenerates a set,
//! and `provenance.txt`/`binaries.sha256`/`MANIFEST.sha256` say who wrote what. Both
//! sets stay: beta.4 is the older layout-2 baseline, rc.1 the frozen surface's.
//!
//! The v0.1.0 set (`compat_v010.rs`) proves the layout-1 → layout-2 migration. This one
//! proves the step after it: a store a layout-2 release wrote opens on this build without
//! a migration, answers every recorded read exactly — overlapping batches with newer-wins,
//! a reconciled and a squashed aspect, nulls in a scaled column, three tagged series — and
//! keeps doing so after this build writes to it.

use std::{
	collections::BTreeMap, path::{Path, PathBuf}
};

use bigdecimal::BigDecimal;
use weft_physical_type::{PhysicalType, TimeUnit};
use weftdb::{IngestBatch, SegmentStore, SeriesId, SeriesSelector, StoreFormat, STORE_FORMAT_FILE, SUPPORTED_LAYOUT};

/// The releases whose stores this gate reads, as `compat/releases.toml` pins them.
const RELEASES: [&str; 2] = ["v1.0.0-beta.4", "v1.0.0-rc.1"];

fn fixture(release: &str) -> PathBuf {
	Path::new(env!("CARGO_MANIFEST_DIR")).join("../compat/fixtures").join(release)
}

/// Copy the checked-in store into a writable directory: an open writes to a store (the
/// lock, at least), and the committed tree must stay as the release left it.
fn copy_tree(from: &Path, to: &Path) {
	std::fs::create_dir_all(to).expect("creating the copy root");
	for entry in std::fs::read_dir(from).unwrap_or_else(|err| panic!("reading {}: {err}", from.display())) {
		let entry = entry.expect("a readable directory entry");
		let target = to.join(entry.file_name());
		if entry.file_type().expect("a file type").is_dir() {
			copy_tree(&entry.path(), &target);
		} else {
			std::fs::copy(entry.path(), &target).unwrap_or_else(|err| panic!("copying {}: {err}", entry.path().display()));
		}
	}
}

/// A decimal as canonical text, so `102.0000` (a scale-4 column over HTTP) and `102` (a
/// `BigDecimal` that dropped trailing zeros) compare as the same number.
fn canonical(text: &str) -> String {
	let text = text.trim();
	match text.split_once('.') {
		Some((int, frac)) => {
			let frac = frac.trim_end_matches('0');
			if frac.is_empty() {
				int.to_string()
			} else {
				format!("{int}.{frac}")
			}
		}
		None => text.to_string(),
	}
}

/// One `# kind aspect query` section of a record file and the lines under it.
struct Section {
	kind: String,
	aspect: String,
	query: BTreeMap<String, String>,
	body: Vec<String>,
}

fn sections(release: &str, file: &str) -> Vec<Section> {
	let text = std::fs::read_to_string(fixture(release).join(file)).unwrap_or_else(|err| panic!("{file} is part of the fixture: {err}"));
	let mut out: Vec<Section> = Vec::new();
	for line in text.lines() {
		if let Some(header) = line.strip_prefix("# ") {
			let mut fields = header.splitn(3, ' ');
			let (kind, aspect, query) = (fields.next().unwrap_or_default(), fields.next().unwrap_or_default(), fields.next().unwrap_or_default());
			let query = query.split('&').filter_map(|pair| pair.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
			out.push(Section { kind: kind.to_string(), aspect: aspect.to_string(), query, body: Vec::new() });
		} else if !line.is_empty() {
			if let Some(section) = out.last_mut() {
				section.body.push(line.to_string());
			}
		}
	}
	out
}

/// A `timestamp,value` CSV body as rows, an empty value being a null.
fn csv_rows(body: &[String]) -> Vec<(i64, Option<String>)> {
	body.iter()
		.filter(|line| !line.starts_with("timestamp,"))
		.map(|line| {
			let (ts, value) = line.split_once(',').unwrap_or_else(|| panic!("a recorded row is `timestamp,value`: {line:?}"));
			(ts.parse().expect("a recorded timestamp"), (!value.is_empty()).then(|| canonical(value)))
		})
		.collect()
}

/// The series a recorded query names: its `tag.*` matchers exactly, or series 0.
async fn series_of(store: &SegmentStore, aspect: &str, query: &BTreeMap<String, String>) -> Option<SeriesId> {
	let tags: Vec<(&str, Option<&str>)> = query.iter().filter_map(|(k, v)| k.strip_prefix("tag.").map(|k| (k, Some(v.as_str())))).collect();
	let selector = if tags.is_empty() { SeriesSelector::untagged() } else { SeriesSelector::exact(tags).expect("a valid recorded selector") };
	store.resolve_series(aspect, &selector).await.unwrap_or_else(|err| panic!("resolving {query:?} in {aspect}: {err:#}"))
}

fn rendered(timestamps: &[i64], values: &[Option<BigDecimal>]) -> Vec<(i64, Option<String>)> {
	timestamps.iter().zip(values).map(|(ts, value)| (*ts, value.as_ref().map(|v| canonical(&v.to_string())))).collect()
}

/// Replay every recorded `range.csv`, `value-range.csv` and `at` read against `store` and
/// require the release's answer exactly. Returns how many reads were compared.
async fn replay_recorded_reads(release: &str, store: &SegmentStore) -> usize {
	let mut compared = 0;
	for section in sections(release, "expected_reads.txt") {
		let (aspect, query) = (section.aspect.as_str(), &section.query);
		match section.kind.as_str() {
			"range.csv" => {
				let want = csv_rows(&section.body);
				let (start, end) = (query["start"].parse().expect("a recorded start"), query["end"].parse().expect("a recorded end"));
				let got = match series_of(store, aspect, query).await {
					Some(series) => {
						let (timestamps, values) = store.read_time_range_of(aspect, series, start, end).await.unwrap_or_else(|err| panic!("reading {aspect} {query:?}: {err:#}"));
						rendered(&timestamps, &values)
					}
					// The release answered an empty body for a series it never held (`cpu`
					// has no untagged series); this build must not invent one.
					None => Vec::new(),
				};
				assert_eq!(got, want, "`GET /api/v1/storage/{aspect}/range.csv?{query:?}` as {release} answered it");
			}
			"value-range.csv" => {
				let want = csv_rows(&section.body);
				let (lo, hi): (BigDecimal, BigDecimal) = (query["lo"].parse().expect("a recorded lo"), query["hi"].parse().expect("a recorded hi"));
				let (timestamps, values) = store.read_value_range(aspect, &lo, &hi).await.unwrap_or_else(|err| panic!("reading {aspect} values [{lo},{hi}]: {err:#}"));
				let got: Vec<(i64, Option<String>)> = timestamps.iter().zip(&values).map(|(ts, value)| (*ts, Some(canonical(&value.to_string())))).collect();
				assert_eq!(got, want, "`GET /api/v1/storage/{aspect}/value-range.csv?{query:?}` as {release} answered it");
			}
			"at" => {
				let recorded: serde_json::Value = serde_json::from_str(&section.body.join("\n")).expect("a recorded `at` body is JSON");
				let t = query["t"].parse().expect("a recorded t");
				let got = store.read_point(aspect, t).await.unwrap_or_else(|err| panic!("reading {aspect} @ {t}: {err:#}")).map(|v| canonical(&v.to_string()));
				let want = recorded["found"].as_bool().expect("`found` is recorded").then(|| canonical(recorded["value"].as_str().expect("a found value is text")));
				assert_eq!(got, want, "`GET /api/v1/storage/{aspect}/at?t={t}` as {release} answered it");
			}
			// The bucket sweep is the HTTP layer's rendering (RFC 3339 buckets, its own number
			// format); it stays in the set as the release's record, not replayed here.
			"downsample.csv" => continue,
			other => panic!("expected_reads.txt holds a `{other}` section this gate does not know"),
		}
		compared += 1;
	}
	compared
}

fn marker(root: &Path) -> StoreFormat {
	serde_json::from_str(&std::fs::read_to_string(root.join(STORE_FORMAT_FILE)).expect("the store has a format marker")).expect("the marker parses")
}

#[tokio::test]
async fn a_layout2_release_store_opens_and_reads_what_the_release_answered() {
	for release in RELEASES {
		let dir = tempfile::tempdir().expect("tempdir for the copied store");
		copy_tree(&fixture(release).join("store"), dir.path());
		let before = marker(dir.path());
		assert_eq!((before.layout_version, before.applied_through.as_deref()), (2, Some("0008_upsert_keys")), "{release} wrote a layout-2 store through 0008_upsert_keys");

		let store = SegmentStore::open(dir.path()).await.expect("this build opens a store the release wrote");
		let report = store.open_report().clone();
		assert!(!report.created_new, "an existing store's open does not create it: {report:?}");
		assert!(!report.recovery_report_only, "a layout-2 store is not newer than this build: {report:?}");
		// Today layout 2 is the current layout and the store opens as it is. A layout bump must
		// carry this store forward from 2, and this assertion then says so.
		let expected_from = (SUPPORTED_LAYOUT != 2).then_some(2);
		assert_eq!(report.migrated_from, expected_from, "{release}'s layout-2 store against a layout-{SUPPORTED_LAYOUT} build: {report:?}");
		assert_eq!(marker(dir.path()).layout_version, SUPPORTED_LAYOUT, "after the open the marker names this build's layout");

		let mut aspects = store.list_declared_aspects().await.expect("listing the declared aspects");
		aspects.sort();
		assert_eq!(aspects, ["cpu", "flow", "price", "temp"], "{release} declared four aspects");

		let compared = replay_recorded_reads(release, &store).await;
		assert_eq!(compared, 11, "eight ranges, a value range and two points are recorded; a record that stopped being compared must fail here");

		// The catalog keeps the ids the release gave each tag set.
		for section in sections(release, "aspect_stats.txt").into_iter().filter(|s| s.kind == "series") {
			let recorded: serde_json::Value = serde_json::from_str(&section.body.join("\n")).expect("a recorded series body is JSON");
			let query = &section.query;
			let got = series_of(&store, &section.aspect, query).await.map(|id| id.0);
			assert_eq!(got, recorded["series_id"].as_u64(), "`GET /api/v1/storage/{}/series?{query:?}` as {release} answered it", section.aspect);
		}

		// The reopen moves nothing: no migration twice, the same answers.
		drop(store);
		let reopened = SegmentStore::open(dir.path()).await.expect("the store reopens");
		let second = reopened.open_report().clone();
		assert_eq!((second.migrated_from, second.applied.is_empty()), (None, true), "a second open migrates nothing: {second:?}");
		assert_eq!(replay_recorded_reads(release, &reopened).await, compared);
		drop(reopened);
	}
}

#[tokio::test]
async fn a_layout2_release_aspect_keeps_its_declared_schema() {
	for release in RELEASES {
		let dir = tempfile::tempdir().expect("tempdir for the copied store");
		copy_tree(&fixture(release).join("store"), dir.path());
		let store = SegmentStore::open(dir.path()).await.expect("this build opens the release's store");

		let price = store.schema_for("price").await.expect("reading a schema").expect("`price` is declared");
		assert_eq!((price.value, price.timestamp_unit, price.value_tolerance.to_string()), (PhysicalType::ScaledI64 { scale: 4 }, TimeUnit::Seconds, "0".to_string()), "{release} declared `price` as exact scaled_i64:4 in seconds");
		let cpu = store.schema_for("cpu").await.expect("reading a schema").expect("`cpu` is declared");
		assert_eq!(cpu.value, PhysicalType::ScaledI64 { scale: 2 }, "{release} declared `cpu` as scaled_i64:2");
		for aspect in ["temp", "flow"] {
			let schema = store.schema_for(aspect).await.expect("reading a schema").unwrap_or_else(|| panic!("`{aspect}` is declared"));
			assert_eq!(schema.value, PhysicalType::F64, "{release} declared `{aspect}` as f64");
		}
		drop(store);
	}
}

#[tokio::test]
async fn this_build_writes_beside_a_layout2_release_store_and_keeps_its_reads() {
	for release in RELEASES {
		let dir = tempfile::tempdir().expect("tempdir for the copied store");
		copy_tree(&fixture(release).join("store"), dir.path());
		let store = SegmentStore::open(dir.path()).await.expect("this build opens the release's store");

		// A batch past the end of the release's `price` window, and one that rewrites two of
		// its instants: the rest of what the release answered must not move.
		let after: Vec<i64> = (0..5).map(|i| 1_767_240_000 + i * 60).collect();
		let values: Vec<BigDecimal> = (0..5).map(|i| format!("200.{i:04}").parse().expect("a decimal")).collect();
		store.ingest("price", &IngestBatch::dense("compat-layout2-after", after.clone(), values.clone())).await.expect("this build appends to the release's aspect");
		let rewrites = vec![1_767_225_600, 1_767_225_660];
		store.ingest("price", &IngestBatch::dense("compat-layout2-rewrite", rewrites.clone(), vec!["1.5".parse().expect("a decimal"), "2.5".parse().expect("a decimal")])).await.expect("this build rewrites two of the release's instants");

		let (timestamps, read) = store.read_time_range("price", 1_767_240_000, 1_767_240_240).await.expect("reading the appended rows");
		assert_eq!(rendered(&timestamps, &read), after.iter().zip(&values).map(|(t, v)| (*t, Some(canonical(&v.to_string())))).collect::<Vec<_>>());
		assert_eq!(store.read_point("price", rewrites[0]).await.expect("a point").map(|v| canonical(&v.to_string())), Some("1.5".to_string()), "the newer write wins over the release's");

		// Every other recorded price row reads as the release answered it.
		let recorded = sections(release, "expected_reads.txt").into_iter().find(|s| s.kind == "range.csv" && s.aspect == "price").expect("a recorded price window");
		let want: Vec<(i64, Option<String>)> = csv_rows(&recorded.body).into_iter().filter(|(t, _)| !rewrites.contains(t)).collect();
		let (timestamps, read) = store.read_time_range("price", 1_767_225_600, 1_767_239_999).await.expect("re-reading the release's window");
		drop(store);
		let got: Vec<(i64, Option<String>)> = rendered(&timestamps, &read).into_iter().filter(|(t, _)| !rewrites.contains(t)).collect();
		assert_eq!(got, want, "a write by this build moved rows of {release}'s window it did not touch");
	}
}
