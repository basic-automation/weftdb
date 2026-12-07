#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]
#![allow(clippy::multiple_crate_versions)]
//! The per-stage timing spans a `Pipeline::run` emits, asserted through a real subscriber.
//!
//! This test lives in its own integration-test binary on purpose. It installs a tracing
//! subscriber with `tracing::subscriber::set_default`, which is **thread-local**, while several
//! other tests in this crate install **process-global** subscribers with `try_init()`
//! (`src/lib.rs`: `test_api`, `test_pipeline_api`, `test_api_precise`,
//! `test_pipeline_api_precise`, `test_pipeline_api_with_fake_db`). Tracing evaluates a callsite's
//! interest once per process and caches it, so whatever state a sibling test leaves in the global
//! subscriber set can silently drop one stage span, and the assertion below then fails for a
//! reason that has nothing to do with the instrumentation. That is exactly how this test came to
//! fail on `main`: run 47788502970 (ubuntu-latest) and the windows-latest leg both reported
//! `missing span 'pipeline.detect_events'` while every other stage span was present.
//!
//! The control flow cannot explain it — `Pipeline::run` (`src/pipeline.rs`) awaits all five
//! stages unconditionally and in order, so a missing span means the subscriber did not record a
//! span that was definitely created. Running this test in a fresh process removes the entire
//! class of cross-test interference instead of guessing at which sibling caused it, and the
//! assertions are unchanged from when the test lived in `src/lib.rs`.

use std::{
	io, sync::{Arc, Mutex}
};

use anyhow::Result;
use bigdecimal::{BigDecimal, FromPrimitive};
use chrono::{TimeZone, Utc};
use splimes::Spline;
use tracing_subscriber::fmt::{format::FmtSpan, MakeWriter};
use uuid::Uuid;
use weft_orchestration::Pipeline;
use weftdb::{
	database::traits::{AspectStructure, DatabaseStructure, Inputs}, Database, DatasetId, DictionaryConstraints, InputMeasurement, Resolution, Steps, Variability, VariablilityType
};

/// Shared buffer that the span subscriber writes into.
#[derive(Clone)]
struct SpanLog(Arc<Mutex<Vec<u8>>>);

impl<'a> MakeWriter<'a> for SpanLog {
	type Writer = Self;

	fn make_writer(&'a self) -> Self::Writer {
		self.clone()
	}
}

impl io::Write for SpanLog {
	fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
		self.0.lock().expect("log buffer").extend_from_slice(buf);
		Ok(buf.len())
	}

	fn flush(&mut self) -> io::Result<()> {
		Ok(())
	}
}

/// Points `WEFT_DATA_DIR` at one temp dir for this test binary, the same way the other
/// integration tests in this crate do. It replaces the `remove_database` helper the
/// in-crate version of this test used, and it keeps the run's database out of the real data
/// directory entirely rather than cleaning up after it.
fn isolate_data_dir() -> Result<()> {
	static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
	let dir = if let Some(dir) = DIR.get() {
		dir
	} else {
		let _ = DIR.set(tempfile::tempdir()?);
		DIR.get().ok_or_else(|| anyhow::anyhow!("temp data dir was not set"))?
	};
	let path = dir.path().to_str().ok_or_else(|| anyhow::anyhow!("temp data dir is not valid UTF-8"))?;
	std::env::set_var("WEFT_DATA_DIR", path);
	std::env::set_var("WEFT_LEGACY_DEFAULT_STORAGE", "rows");
	Ok(())
}

/// A small pipeline run emits the expected per-stage timing spans.
///
/// The test captures every `FmtSpan::CLOSE` event into a shared buffer and then asserts that the
/// expected stage-span names and their field keys appear in text form. Stage spans that
/// short-circuit (no dictionaries registered, no detectors) still emit a span, so this is really
/// a test of the instrumentation wiring rather than a soak of each stage's logic.
///
/// Single-threaded on purpose: the subscriber below is installed with
/// `tracing::subscriber::set_default`, which is thread-local, so every stage must run on the
/// thread that installed it.
#[tokio::test(flavor = "current_thread")]
async fn pipeline_stage_spans_are_emitted() -> Result<()> {
	// ── set up a span collector ────────────────────────────────────────
	let log = SpanLog(Arc::new(Mutex::new(Vec::new())));
	let subscriber = tracing_subscriber::fmt().with_writer(log.clone()).with_ansi(false).with_span_events(FmtSpan::CLOSE).with_max_level(tracing::Level::DEBUG).finish();
	let _guard = tracing::subscriber::set_default(subscriber);

	// ── set up a small real pipeline ───────────────────────────────────
	isolate_data_dir()?;
	let db_name = format!("pipeline_spans_{}", Uuid::new_v4());
	let db = Database::new(&db_name).await?;
	let subject = db.observe_subject("spans_test").await?;
	let aspect = db.track_aspect(&subject.id(), "test_aspect", &Resolution::Minutes, None).await?;

	let start_time = Utc.with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap();
	for i in 0..10 {
		let ts = start_time + chrono::Duration::hours(i);
		let v = if i % 4 == 1 { BigDecimal::from(1) } else { BigDecimal::from(0) };
		db.capture_measurement(&aspect.id(), &DatasetId::new(), &InputMeasurement::new(ts, v)).await?;
	}

	let mut pipeline = Pipeline::builder(db.clone(), aspect.id()).batch_size(4).spline_method(Spline::Linear).add_dictionary("test_dict", "test dictionary", DictionaryConstraints::new(Some(Steps::new(10, Spline::Linear)), Some(vec![VariablilityType::MaximumStatic(Variability::new(BigDecimal::from_f64(0.1).unwrap()))]))).with_peak_detector("Spans Test Peaks").build().await?;

	pipeline.run().await?;

	// Read the buffer after the drops: dropping the pipeline triggers `Span::drop` →
	// `try_close` → `on_close`, which writes the CLOSE events for any span still held open, so
	// those must reach the buffer before it is read.
	drop(aspect);
	drop(pipeline);
	drop(db);

	let raw = String::from_utf8(log.0.lock().expect("log buffer").clone()).expect("utf-8");
	let lines: Vec<&str> = raw.lines().collect();

	let check_span = |name: &str, fields: &[&str]| {
		assert!(lines.iter().any(|l| l.contains(name)), "missing span '{name}'");
		for field in fields {
			assert!(lines.iter().any(|l| l.contains(name) && l.contains(*field)), "span '{name}' missing field '{field}'");
		}
	};

	check_span("pipeline.run", &["aspect_id"]);
	check_span("pipeline.prepare_data", &["aspect_id", "batch_size", "resolution"]);
	check_span("pipeline.extract_patterns", &["aspect_id", "dictionary_count"]);
	check_span("pipeline.detect_events", &["aspect_id", "detector_count"]);
	check_span("pipeline.correlate_events", &["aspect_id", "dictionary_count"]);
	check_span("pipeline.generate_signals", &["aspect_id"]);

	Ok(())
}
