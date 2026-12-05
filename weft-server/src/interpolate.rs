//! The interpolation endpoint (`POST /api/v1/interpolate`).
//!
//! This is the first benchmark-grade *capability* endpoint on the Phase-2 API:
//! it drives WeftDB's flagship interpolation-on-read path (splimes' [`Interpolator`],
//! whose default `Backend::Auto` picks the serial, rayon or — once calibrated at
//! startup — GPU backend by grid size) through plain HTTP + JSON, exactly the surface
//! Weft-Bench and external clients need so they no longer have to embed the Rust API
//! to exercise the engine.
//!
//! splimes is synchronous and CPU-bound, so every call runs on tokio's blocking pool
//! (`Interpolator::run_async`), never on an async worker. The output grid comes from the
//! request (`start`, `end`, `resolution`), so it is capped by [`InterpolateConfig`]: at
//! [`MAX_INTERPOLATE_OUTPUT_POINTS`] unless the operator sets
//! [`MAX_INTERPOLATE_POINTS_ENV`]. A larger grid is a `400`, refused before anything is
//! allocated.
//!
//! ## GPU configuration, provenance and metrics (ROB-16)
//!
//! The compute backend is operator configuration, not a hardcoded default:
//! [`GPU_BACKEND_ENV`] (`WEFT_GPU_BACKEND`) selects `auto` (the default — splimes
//! chooses per grid size, using the thresholds the startup calibration in
//! [`crate::gpu`] measures), `cpu`, `parallel` or `gpu` (an explicit GPU request
//! surfaces GPU failures as errors instead of falling back). The same
//! [`InterpolateConfig`] output cap also bounds the downsample endpoints' gap-fill
//! grids, so one compute limit governs every grid a client can size.
//!
//! Every response carries its provenance: each point's `kind` is the open
//! [`weftdb::ValueKind`] vocabulary (the wire tokens are the ones splimes'
//! `PointKind` already sent — `raw` / `interpolated` / `extrapolated`), and the
//! envelope names the `backend` that actually produced the values plus whether
//! `auto` tried the GPU and fell back (`gpu_fallback`). The handlers feed the same
//! facts to [`SharedMetrics`], which exports per-kind output-point counters and
//! per-backend request counters on `/metrics`.
//!
//! ## Numeric boundary (deliberate, documented)
//!
//! The wire DTOs carry values as JSON `f64`. WeftDB's logical/API numeric type is
//! `BigDecimal` and stays that way internally (the request value is widened to
//! `BigDecimal` before the engine sees it); the `f64` on the wire is a transport
//! convenience for this slice, not a precision decision. Schema-declared physical
//! encodings (Phase 4) replace this with explicit, lossless-by-default types — at
//! which point this endpoint gains a precision-preserving value representation.
//!
//! ## The `f64` engine path (roadmap Phase 5)
//!
//! Every range output this module serves — JSON, CSV, Arrow and Parquet, from the JSON
//! body and from line protocol alike — carries the value as an `f64`, so none of them
//! needs the exact `BigDecimal` series. They run splimes' `run_f64`, which computes the
//! same `f64` kernel values but skips building one `BigDecimal` per output point (the
//! shortest-decimal formatting) and narrowing it straight back, by far the largest
//! per-point cost of the old path. Decided per format: no format here is exact, so all
//! four take it; a future lossless format (Storage v2 physical types) would take
//! `run` and keep the `BigDecimal`s. `/interpolate/point` still runs `run`: it produces
//! one value, so there is nothing to save.
//!
//! The wire values are bit-identical to the `BigDecimal` path's for values of
//! magnitude below `2^53` (about `9.0e15`; a differential test over `1e-19..1e15` pins
//! it): an interpolated `f64` became its shortest round-trip decimal and that decimal
//! narrowed back to the same `f64`, a raw sample came back as the `f64` it was sent
//! as, and a negative zero became `0` (which `wire_f64` keeps). Above that the old
//! answer could be the artefact: once a value's shortest decimal has an integer part
//! wider than `2^53`, `BigDecimal::to_f64` can round twice and land one ulp off the
//! kernel's value (observed at about `2.0e19`: `...146e19` computed, `...142e19`
//! served), which this path returns as computed; and a value near `f64::MAX` that the
//! old narrowing could overflow into a `not_finite` refusal is now returned, since it
//! is finite. Both are documented wire changes, one ulp at most, only at those
//! magnitudes.

use std::num::NonZeroUsize;

use axum::{
	extract::State, http::header, response::{IntoResponse, Response}, Json
};
use bigdecimal::ToPrimitive;
use chrono::{DateTime, Utc};
use crate::clock::now_utc;
use serde::{Deserialize, Serialize};
/// The engine's own provenance type: `raw` (the grid point coincides with an input
/// observation), `interpolated` (strictly inside the observed span) or `extrapolated`
/// (outside it). Splimes reports it for every output point; the wire carries the
/// open [`ValueKind`] vocabulary instead (identical tokens today), so a future
/// kind cannot break a client the way a new variant of this closed enum would.
/// Retained as a re-export for callers that drive splimes directly.
pub use splimes::PointKind;
use splimes::{Backend, Interpolator, Point, Resolution, Spline};
use tracing::Instrument as _;
use weft_line_protocol::TimestampPrecision;
use weftdb::ValueKind;

use crate::{
	downsample::wire_value, error::{ApiError, Code, StrictJson, StrictQuery}, metrics::SharedMetrics
};

/// One input sample on the wire.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputPoint {
	/// Sample timestamp (RFC 3339).
	pub timestamp: DateTime<Utc>,
	/// Sample value. Widened to `BigDecimal` (the shortest decimal that round-trips to
	/// it, `crate::downsample::widen_json_value`) before the engine sees it.
	pub value: f64,
}

/// One interpolated sample in the response.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OutputPoint {
	/// Output-grid timestamp.
	pub timestamp: DateTime<Utc>,
	/// Interpolated value (the engine's `f64`; a value that is not finite fails the
	/// request with `not_finite` — no silent substitute).
	pub value: f64,
	/// Provenance of this value, in the open [`ValueKind`] vocabulary: `raw`
	/// (the grid point coincides with an input observation), `interpolated`
	/// (within the observed span), or `extrapolated` (outside it). The wire
	/// tokens are unchanged from the splimes kinds they replace.
	pub kind: ValueKind,
}

/// The default for the most output points one interpolation request may produce
/// ([`InterpolateConfig::max_output_points`]).
///
/// The grid is `start..=end` at `resolution`, all three from the request, so without a
/// cap a nanosecond grid over a day (86 trillion points) would try to allocate itself.
/// Ten million points is about 0.7 GB of JSON, far beyond any interactive query; larger
/// reconstructions belong in several requests over sub-ranges. An operator changes it
/// with [`MAX_INTERPOLATE_POINTS_ENV`].
pub const MAX_INTERPOLATE_OUTPUT_POINTS: usize = 10_000_000;

/// Environment variable that sets [`InterpolateConfig::max_output_points`]: a positive
/// integer, read once at startup. Unset means [`MAX_INTERPOLATE_OUTPUT_POINTS`].
pub const MAX_INTERPOLATE_POINTS_ENV: &str = "WEFT_MAX_INTERPOLATE_POINTS";

/// Environment variable that sets the compute backend ([`InterpolateConfig::backend`]):
/// `auto`, `cpu`, `parallel` or `gpu`, read once at startup. Unset means `auto`.
pub const GPU_BACKEND_ENV: &str = "WEFT_GPU_BACKEND";

/// The interpolation settings every `/api/v1/interpolate*` handler applies.
///
/// Read once at startup ([`InterpolateConfig::from_env_value`]) and held in
/// [`AppState`](crate::AppState), from which the handlers extract it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterpolateConfig {
	/// The most output points one request may produce.
	max_output_points: NonZeroUsize,
	/// The compute backend every interpolation runs on.
	backend: Backend,
}

impl InterpolateConfig {
	/// The defaults: at most [`MAX_INTERPOLATE_OUTPUT_POINTS`] output points per
	/// request, on [`Backend::Auto`].
	pub const DEFAULT: Self = Self { max_output_points: NonZeroUsize::new(MAX_INTERPOLATE_OUTPUT_POINTS).expect("the default cap is positive"), backend: Backend::Auto };

	/// Settings that allow at most `max_output_points` output points per request,
	/// on [`Backend::Auto`].
	#[must_use]
	pub const fn new(max_output_points: NonZeroUsize) -> Self {
		Self { max_output_points, backend: Backend::Auto }
	}

	/// These settings with the compute backend every interpolation runs on.
	#[must_use]
	pub const fn with_backend(mut self, backend: Backend) -> Self {
		self.backend = backend;
		self
	}

	/// These settings with the backend named by a value of [`GPU_BACKEND_ENV`]
	/// (`None` when it is unset, which keeps the current backend).
	///
	/// # Errors
	///
	/// A message naming the variable when the value is none of `auto`, `cpu`,
	/// `parallel` or `gpu` (case and surrounding whitespace are ignored), so a
	/// malformed setting fails startup instead of silently falling back to
	/// `auto` — a typo that quietly moved every reconstruction off the GPU
	/// would otherwise look exactly like a slow machine.
	pub fn with_backend_from_env_value(self, value: Option<&str>) -> Result<Self, String> {
		let Some(raw) = value else { return Ok(self) };
		let backend = match raw.trim().to_ascii_lowercase().as_str() {
			"auto" => Backend::Auto,
			"cpu" => Backend::Cpu,
			"parallel" => Backend::Parallel,
			"gpu" => Backend::Gpu,
			_ => return Err(format!("{GPU_BACKEND_ENV}={raw:?} is not a compute backend: use auto, cpu, parallel or gpu")),
		};
		Ok(self.with_backend(backend))
	}

	/// The compute backend every interpolation runs on.
	#[must_use]
	pub const fn backend(self) -> Backend {
		self.backend
	}

	/// The settings for a value of [`MAX_INTERPOLATE_POINTS_ENV`] (`None` when it is
	/// unset, which gives [`DEFAULT`](Self::DEFAULT)).
	///
	/// # Errors
	///
	/// A message naming the variable when the value is not a positive integer (`0`, a
	/// negative or fractional number, or text), so a malformed setting fails startup
	/// instead of silently falling back to the default.
	pub fn from_env_value(value: Option<&str>) -> Result<Self, String> {
		value.map_or(Ok(Self::DEFAULT), |raw| raw.parse().map(Self::new).map_err(|e| format!("{MAX_INTERPOLATE_POINTS_ENV}={raw:?} is not a positive integer: {e}")))
	}

	/// The most output points one request may produce; a larger grid is a `400`.
	#[must_use]
	pub const fn max_output_points(self) -> usize {
		self.max_output_points.get()
	}

	/// The interpolator every endpoint here runs: `spline` onto a `resolution` grid on
	/// the configured [`backend`](Self::backend), refusing grids above
	/// [`max_output_points`](Self::max_output_points).
	pub(crate) const fn interpolator(self, spline: Spline, resolution: Resolution) -> Interpolator {
		Interpolator::new(spline, resolution).backend(self.backend).max_points(self.max_output_points())
	}
}

impl Default for InterpolateConfig {
	fn default() -> Self {
		Self::DEFAULT
	}
}

/// Spline method selector. Mirrors [`splimes::Spline`] but with stable,
/// vendor-neutral JSON tokens (unit variants serialize as a string, e.g.
/// `"cubic"`; `polynomial` carries its parameters).
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
#[serde(deny_unknown_fields)]
pub enum SplineSpec {
	/// Piecewise-linear.
	Linear,
	/// Quadratic spline.
	Quadratic,
	/// Cubic spline (default; WeftDB's strongest smooth reconstruction).
	#[default]
	Cubic,
	/// Polynomial of the given degree, with an optional extrapolation
	/// bounds factor.
	Polynomial {
		/// Polynomial degree.
		degree: usize,
		/// Optional extrapolation bounds factor.
		#[serde(default)]
		bounds_factor: Option<f64>,
	},
}

impl From<SplineSpec> for Spline {
	fn from(spec: SplineSpec) -> Self {
		match spec {
			SplineSpec::Linear => Self::Linear,
			SplineSpec::Quadratic => Self::Quadratic,
			SplineSpec::Cubic => Self::Cubic,
			SplineSpec::Polynomial { degree, bounds_factor } => Self::Polynomial(degree, bounds_factor),
		}
	}
}

/// Output-grid resolution selector. Mirrors [`splimes::Resolution`] with stable
/// lowercase JSON tokens.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResolutionSpec {
	/// 1 ns grid.
	Nanoseconds,
	/// 1 µs grid.
	Microseconds,
	/// 1 ms grid.
	Milliseconds,
	/// 1 s grid.
	Seconds,
	/// 1 min grid (default).
	#[default]
	Minutes,
	/// 1 h grid.
	Hours,
	/// 1 day grid.
	Days,
	/// 1 week grid.
	Weeks,
	/// 1 month grid.
	Months,
	/// 1 year grid.
	Years,
}

impl From<ResolutionSpec> for Resolution {
	fn from(spec: ResolutionSpec) -> Self {
		match spec {
			ResolutionSpec::Nanoseconds => Self::Nanoseconds,
			ResolutionSpec::Microseconds => Self::Microseconds,
			ResolutionSpec::Milliseconds => Self::Milliseconds,
			ResolutionSpec::Seconds => Self::Seconds,
			ResolutionSpec::Minutes => Self::Minutes,
			ResolutionSpec::Hours => Self::Hours,
			ResolutionSpec::Days => Self::Days,
			ResolutionSpec::Weeks => Self::Weeks,
			ResolutionSpec::Months => Self::Months,
			ResolutionSpec::Years => Self::Years,
		}
	}
}

/// Request body for `POST /api/v1/interpolate`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterpolateRequest {
	/// Spline method (default cubic).
	#[serde(default)]
	pub spline: SplineSpec,
	/// Output-grid resolution (default minutes).
	#[serde(default)]
	pub resolution: ResolutionSpec,
	/// Optional inclusive range start; defaults to the earliest input timestamp.
	#[serde(default)]
	pub start: Option<DateTime<Utc>>,
	/// Optional inclusive range end; defaults to the latest input timestamp.
	#[serde(default)]
	pub end: Option<DateTime<Utc>>,
	/// Input samples (must be non-empty).
	pub points: Vec<InputPoint>,
}

/// Response body for `POST /api/v1/interpolate`.
#[derive(Debug, Clone, Serialize)]
pub struct InterpolateResponse {
	/// Spline method actually used (`Display` form): the requested one, or the simpler
	/// one splimes stepped down to because there were too few distinct input timestamps
	/// (e.g. `Quadratic` when `cubic` was asked for with three).
	pub spline: String,
	/// Output-grid resolution actually used.
	pub resolution: String,
	/// Number of input samples accepted.
	pub input_points: usize,
	/// Number of interpolated samples produced.
	pub output_points: usize,
	/// The compute backend that actually produced the values: `cpu`, `parallel`
	/// or `gpu` (never the configured `auto` — the one that ran). The GPU
	/// provenance lane (ROB-16): a value's `kind` says how it was derived, this
	/// says what derived it.
	pub backend: String,
	/// Whether the configured `auto` backend tried the GPU for this request and
	/// fell back to the CPU pool when it failed. Always `false` on an explicit
	/// backend: `gpu` surfaces its failures as errors instead.
	pub gpu_fallback: bool,
	/// The interpolated series on the output grid.
	pub points: Vec<OutputPoint>,
}

/// Map an interpolation failure to a code by its variant: a request the engine cannot serve
/// as asked (a grid over the cap, bad polynomial parameters, a value or an extrapolation
/// outside the representable range) is the caller's, and the table says which code; anything
/// else is a `500`. `config` supplies the cap that an oversized grid's message names, and the
/// `limit` the envelope carries with it so a client can size its next request without parsing
/// the sentence.
pub(crate) fn engine_error(err: &splimes::Error, config: InterpolateConfig) -> ApiError {
	use splimes::Error as E;
	match err {
		E::OutputTooLarge { points } => ApiError::new(Code::ResultTooLarge, format!("the output grid would have {points} points, more than the {} one request may produce; narrow `start`..`end` or use a coarser `resolution`", config.max_output_points())).with_limit(config.max_output_points() as u64),
		E::NoPoints => ApiError::bad_request("`points` must not be empty"),
		E::InvalidTimeRange { .. } => ApiError::bad_request("`end` must not be before `start`"),
		E::InvalidDegree { .. } | E::InvalidBoundsFactor(_) | E::InsufficientPoints { .. } => ApiError::bad_request(err.to_string()),
		// A value, or an extrapolation of one, that does not survive the range this numeric
		// type can hold: the request asked for something the type cannot answer with.
		E::ValueOutOfRange { .. } => ApiError::new(Code::ValueNotRepresentable, err.to_string()),
		E::NonFiniteResult { .. } => ApiError::new(Code::NotFinite, err.to_string()),
		// GPU failures (only an explicit `Backend::Gpu` surfaces them), a panicked blocking
		// task (`Task`), the variants `run` never returns, and any variant added after
		// splimes 1.0 (`Error` is `#[non_exhaustive]`).
		_ => ApiError::internal(err.to_string()),
	}
}

/// Handle `POST /api/v1/interpolate`: reconstruct an irregular series onto a
/// regular output grid using WeftDB's interpolation engine.
///
/// Records request / error / output-point counters on [`SharedMetrics`] around
/// the core work, so `/metrics` reflects the engine load this endpoint drives.
///
/// # Errors
///
/// Returns `bad_request` (`400`) for an empty point set, a non-finite value,
/// an inverted range, an output grid above [`InterpolateConfig::max_output_points`], or
/// parameters the engine rejects, and `internal` (`500`) if the engine fails.
pub async fn interpolate(State(metrics): State<SharedMetrics>, State(config): State<InterpolateConfig>, StrictJson(request): StrictJson<InterpolateRequest>) -> Result<Json<InterpolateResponse>, ApiError> {
	let start = std::time::Instant::now();
	metrics.record_interpolate_request();
	let result = interpolate_inner(request, config).await;
	record_outcome(&metrics, &result);
	// Latency of every request — success and error alike — feeds the p95 target.
	metrics.observe_interpolate_latency(start.elapsed());
	result
}

/// Update the interpolation counters from a finished request's outcome, so both
/// the JSON and ILP handlers account identically. A success also records its
/// provenance — the backend that ran and the per-kind output counts — so
/// `/metrics` can answer "how much of what we served was GPU work, and how
/// much of it was reconstructed rather than raw" (ROB-16).
fn record_outcome(metrics: &SharedMetrics, result: &Result<Json<InterpolateResponse>, ApiError>) {
	match result {
		Ok(response) => {
			metrics.add_output_points(response.0.output_points as u64);
			metrics.record_interpolate_output(&response.0.backend, response.0.gpu_fallback, response.0.points.iter().map(|point| &point.kind));
		}
		Err(_) => metrics.record_interpolate_error(),
	}
}

/// The core JSON-request handling: validate, split the samples into the timestamp and
/// `f64` value columns the engine's `f64` path takes, derive the range, then delegate
/// to [`run_interpolation`].
async fn interpolate_inner(request: InterpolateRequest, config: InterpolateConfig) -> Result<Json<InterpolateResponse>, ApiError> {
	if request.points.is_empty() {
		return Err(ApiError::bad_request("`points` must not be empty"));
	}

	let input_points = request.points.len();
	// `interpolate.parse` child span (roadmap Phase 3): the split of every input sample
	// into the engine's timestamp and value columns, timed apart from the engine call so
	// a `RUST_LOG` run attributes input shaping separately from the kernel. The value
	// stays the `f64` it arrived as (the `f64` engine path, see the module docs).
	let mut timestamps: Vec<DateTime<Utc>> = Vec::with_capacity(input_points);
	let mut values: Vec<f64> = Vec::with_capacity(input_points);
	{
		let _parse = tracing::info_span!("interpolate.parse", input_points).entered();
		for sample in &request.points {
			if !sample.value.is_finite() {
				return Err(ApiError::bad_request("a point value is not a finite number"));
			}
			timestamps.push(sample.timestamp);
			values.push(sample.value);
		}
	}

	let start = request.start.unwrap_or_else(|| timestamps.iter().copied().min().unwrap_or_else(now_utc));
	let end = request.end.unwrap_or_else(|| timestamps.iter().copied().max().unwrap_or_else(now_utc));

	run_interpolation(timestamps, values, start, end, request.spline.into(), request.resolution.into(), input_points, config).await
}

/// Run the engine over a prepared point set and shape the response. Shared by
/// the JSON and ILP entry points so both produce identical result envelopes.
///
/// Traced as the `interpolate.engine` span (roadmap Phase 3): it records the input
/// point count, the requested spline (`spline`), and resolution at entry, and on
/// completion the produced output-point count and the spline splimes actually ran
/// (`effective_spline`, which the response reports), so a `RUST_LOG`-enabled run
/// attributes the dominant compute cost of an interpolate request to the engine call.
/// Decomposed into `interpolate.compute` (the spline kernel) and
/// `interpolate.serialize` (the wire-f64 + provenance shaping) child spans; the input
/// column split is timed by the sibling `interpolate.parse` span in
/// [`interpolate_inner`].
///
/// Runs splimes' `f64` path (`run_f64`): every output format these results feed carries
/// an `f64`, so no per-point `BigDecimal` is built (see the module docs).
#[tracing::instrument(name = "interpolate.engine", skip_all, fields(input_points = input_points, spline = %spline, resolution = ?resolution, effective_spline = tracing::field::Empty, output_points = tracing::field::Empty))]
#[allow(clippy::too_many_arguments)] // the two input columns travel separately, as `run_f64` takes them
async fn run_interpolation(timestamps: Vec<DateTime<Utc>>, values: Vec<f64>, start: DateTime<Utc>, end: DateTime<Utc>, spline: Spline, resolution: Resolution, input_points: usize, config: InterpolateConfig) -> Result<Json<InterpolateResponse>, ApiError> {
	if end < start {
		return Err(ApiError::bad_request("`end` must not be before `start`"));
	}

	let resolution_label = format!("{resolution:?}");

	// `interpolate.compute` child span (roadmap Phase 3): the spline engine kernel
	// itself, on tokio's blocking pool, isolated from the result shaping so the
	// dominant compute cost is attributable on its own. splimes labels every output
	// point raw / interpolated / extrapolated as it goes.
	let output = config.interpolator(spline, resolution).run_f64_async(timestamps, values, start, end).instrument(tracing::info_span!("interpolate.compute")).await.map_err(|err| engine_error(&err, config))?;

	// `interpolate.serialize` child span (roadmap Phase 3): the shaping of every output
	// grid point into its wire form, with its provenance — the result-shaping stage
	// timed apart from the kernel. splimes' `f64` path refuses a non-finite value itself
	// (`NonFiniteResult`, mapped to `not_finite` above), so every value here is finite.
	let points: Vec<OutputPoint> = tracing::info_span!("interpolate.serialize", output_points = output.len()).in_scope(|| output.iter().map(|(timestamp, &value, kind)| OutputPoint { timestamp, value: wire_f64(value), kind: ValueKind::from(kind) }).collect());

	// The method splimes ran, which is simpler than the requested one when there were
	// too few distinct input timestamps for it.
	let effective_spline = output.spline().to_string();
	let span = tracing::Span::current();
	span.record("effective_spline", effective_spline.as_str());
	span.record("output_points", points.len());
	Ok(Json(InterpolateResponse { spline: effective_spline, resolution: resolution_label, output_points: points.len(), input_points, backend: output.backend().to_string(), gpu_fallback: output.gpu_fallback().is_some(), points }))
}

/// The wire form of an engine `f64`: the value itself, except that a negative zero is
/// sent as `0`.
///
/// The `BigDecimal` path this replaced had no signed zero (`-0.0` became the decimal
/// `0`, which narrows to `0.0`), so a JSON body said `0.0` and a CSV said `0` where
/// serialising the `f64` as-is would say `-0.0`. Adding `0.0` maps `-0.0` to `0.0`
/// (IEEE 754 round-to-nearest) and leaves every other value, including `0.0`,
/// unchanged, so the wire bytes stay what they were.
#[inline]
fn wire_f64(value: f64) -> f64 {
	value + 0.0
}

/// Render an [`InterpolateResponse`] as a `timestamp,value,kind` CSV document.
///
/// The CSV counterpart of the JSON interpolate response, for a client that wants
/// the reconstructed series straight into a spreadsheet / `DuckDB` / pandas without
/// parsing JSON. The timestamp is RFC 3339, the value is the same `f64` the JSON
/// body carries (the documented wire-numeric boundary of this endpoint — Storage v2
/// physical types replace it with a lossless representation later), and `kind` is
/// the raw/interpolated/extrapolated provenance token. None of the three columns
/// can contain a comma, so no field escaping is required.
fn interpolate_response_to_csv(response: &InterpolateResponse) -> Response {
	points_to_csv(&response.points)
}

/// The `timestamp,value,kind` CSV document for a reconstructed series, shared by the compute
/// endpoints and the stored-range interpolation (`stored_interpolate`).
pub(crate) fn points_to_csv(points: &[OutputPoint]) -> Response {
	use std::fmt::Write as _;
	let mut out = String::from("timestamp,value,kind\n");
	for point in points {
		let _ = writeln!(out, "{},{},{}", point.timestamp.to_rfc3339(), point.value, point.kind.as_str());
	}
	([(header::CONTENT_TYPE, "text/csv; charset=utf-8")], out).into_response()
}

/// The Arrow IPC stream content type, per the Apache Arrow conventions.
const ARROW_STREAM_CONTENT_TYPE: &str = "application/vnd.apache.arrow.stream";

/// The Apache Parquet file content type.
const PARQUET_CONTENT_TYPE: &str = "application/vnd.apache.parquet";

/// Decompose an [`InterpolateResponse`] into the primitive columns the
/// reconstructed-series Arrow/Parquet interchange consumes: nanosecond epochs, the
/// `f64` values (the endpoint's documented wire-numeric boundary), and the
/// provenance tokens.
///
/// Kept private and primitive-typed so no `arrow-*` type appears in this module's
/// signatures — all Arrow knowledge stays inside `weft-arrow`.
fn points_columns(points: &[OutputPoint]) -> (Vec<i64>, Vec<f64>, Vec<&str>) {
	let mut timestamps = Vec::with_capacity(points.len());
	let mut values = Vec::with_capacity(points.len());
	let mut kinds = Vec::with_capacity(points.len());
	for point in points {
		timestamps.push(point.timestamp.timestamp_nanos_opt().unwrap_or_default());
		values.push(point.value);
		kinds.push(point.kind.as_str());
	}
	(timestamps, values, kinds)
}

/// Render an [`InterpolateResponse`] as an **Arrow IPC stream**
/// (`application/vnd.apache.arrow.stream`).
///
/// Shared by the JSON and ILP Arrow handlers so both emit the identical
/// self-describing `timestamp`/`value`/`kind` batch. All `arrow-*` knowledge stays
/// inside `weft-arrow`; this hands it only primitive columns.
///
/// # Errors
///
/// Returns `internal` (`500`) if the Arrow encoding fails.
fn interpolate_response_to_arrow(response: &InterpolateResponse) -> Result<Response, ApiError> {
	points_to_arrow(&response.points)
}

/// The Arrow IPC stream for a reconstructed series (see [`interpolate_response_to_arrow`]),
/// shared with the stored-range interpolation.
///
/// # Errors
///
/// Returns `internal` (`500`) if the Arrow encoding fails.
pub(crate) fn points_to_arrow(points: &[OutputPoint]) -> Result<Response, ApiError> {
	let (timestamps, values, kinds) = points_columns(points);
	let bytes = weft_arrow::reconstructed_series_to_ipc_bytes(weft_physical_type::TimeUnit::Nanos, &timestamps, &values, &kinds).map_err(|err| ApiError::internal(err.to_string()))?;
	Ok(([(header::CONTENT_TYPE, ARROW_STREAM_CONTENT_TYPE)], bytes).into_response())
}

/// Render an [`InterpolateResponse`] as an **Apache Parquet** file
/// (`application/vnd.apache.parquet`). The Parquet counterpart of
/// [`interpolate_response_to_arrow`], shared by the JSON and ILP handlers.
///
/// # Errors
///
/// Returns `internal` (`500`) if the Parquet encoding fails.
fn interpolate_response_to_parquet(response: &InterpolateResponse) -> Result<Response, ApiError> {
	points_to_parquet(&response.points)
}

/// The Parquet file for a reconstructed series (see [`interpolate_response_to_parquet`]),
/// shared with the stored-range interpolation.
///
/// # Errors
///
/// Returns `internal` (`500`) if the Parquet encoding fails.
pub(crate) fn points_to_parquet(points: &[OutputPoint]) -> Result<Response, ApiError> {
	let (timestamps, values, kinds) = points_columns(points);
	let bytes = weft_arrow::reconstructed_series_to_parquet_bytes(weft_physical_type::TimeUnit::Nanos, &timestamps, &values, &kinds).map_err(|err| ApiError::internal(err.to_string()))?;
	Ok(([(header::CONTENT_TYPE, PARQUET_CONTENT_TYPE)], bytes).into_response())
}

/// Handle `POST /api/v1/interpolate/arrow`: the Arrow-IPC-output sibling of
/// [`interpolate`].
///
/// Takes the identical JSON request body and runs the identical engine path, then
/// serves the reconstructed series as an **Arrow IPC stream**
/// (`application/vnd.apache.arrow.stream`) — a self-describing, columnar
/// `timestamp`/`value`/`kind` batch ready for `DataFusion`, pandas/`PyArrow`, Arrow
/// Flight, or a `.arrow` file. The columnar counterpart of the JSON/CSV interpolate
/// outputs, and the compute-side mirror of the storage Arrow range exports; the
/// heavy `arrow-*` conversion lives entirely in `weft-arrow`.
///
/// # Errors
///
/// As [`interpolate`]: `bad_request` (`400`) for an empty point set, a
/// non-finite value, or an inverted range, and `internal` (`500`) on an engine
/// or Arrow-encoding failure.
pub async fn interpolate_arrow(State(metrics): State<SharedMetrics>, State(config): State<InterpolateConfig>, StrictJson(request): StrictJson<InterpolateRequest>) -> Result<Response, ApiError> {
	metrics.record_interpolate_request();
	let result = interpolate_inner(request, config).await;
	record_outcome(&metrics, &result);
	interpolate_response_to_arrow(&result?.0)
}

/// Handle `POST /api/v1/interpolate/parquet`: the Parquet-output sibling of
/// [`interpolate`].
///
/// Identical request body and engine path as [`interpolate`], but serves the
/// reconstructed series as an **Apache Parquet** file
/// (`application/vnd.apache.parquet`) — the on-disk columnar interchange `DuckDB`,
/// Spark, pandas/`Polars`, and the `InfluxDB`-3 FDAP stack read natively. The
/// Parquet counterpart of [`interpolate_arrow`]; the self-describing Arrow schema
/// (time unit, value encoding) is embedded in the file.
///
/// # Errors
///
/// As [`interpolate`]: `bad_request` (`400`) for an empty point set, a
/// non-finite value, or an inverted range, and `internal` (`500`) on an engine
/// or Parquet-encoding failure.
pub async fn interpolate_parquet(State(metrics): State<SharedMetrics>, State(config): State<InterpolateConfig>, StrictJson(request): StrictJson<InterpolateRequest>) -> Result<Response, ApiError> {
	metrics.record_interpolate_request();
	let result = interpolate_inner(request, config).await;
	record_outcome(&metrics, &result);
	interpolate_response_to_parquet(&result?.0)
}

/// Handle `POST /api/v1/interpolate/csv`: the CSV-output sibling of
/// [`interpolate`].
///
/// Takes the identical JSON request body and runs the identical engine path, then
/// serves the reconstructed series as a `timestamp,value,kind` CSV document
/// (`text/csv; charset=utf-8`) instead of JSON — the output-format counterpart of
/// the storage CSV range exports, so a benchmark or client can pull an interpolated
/// series in the same universal format.
///
/// # Errors
///
/// As [`interpolate`]: `bad_request` (`400`) for an empty point set, a
/// non-finite value, or an inverted range, and `internal` (`500`) on an engine
/// failure.
pub async fn interpolate_csv(State(metrics): State<SharedMetrics>, State(config): State<InterpolateConfig>, StrictJson(request): StrictJson<InterpolateRequest>) -> Result<Response, ApiError> {
	metrics.record_interpolate_request();
	let result = interpolate_inner(request, config).await;
	record_outcome(&metrics, &result);
	Ok(interpolate_response_to_csv(&result?.0))
}

/// Request body for `POST /api/v1/interpolate/point`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointRequest {
	/// Spline method (default cubic).
	#[serde(default)]
	pub spline: SplineSpec,
	/// The single instant to evaluate the reconstructed signal at.
	pub instant: DateTime<Utc>,
	/// Input samples (must be non-empty).
	pub points: Vec<InputPoint>,
}

/// Response body for `POST /api/v1/interpolate/point`.
#[derive(Debug, Clone, Serialize)]
pub struct PointResponse {
	/// Spline method actually used (`Display` form): the requested one, or the simpler
	/// one splimes stepped down to because there were too few distinct input timestamps.
	pub spline: String,
	/// The instant evaluated, echoed back.
	pub instant: DateTime<Utc>,
	/// Number of input samples accepted.
	pub input_points: usize,
	/// The reconstructed value at the instant (narrowed from `BigDecimal`; a value
	/// with no finite `f64` representation fails the request).
	pub value: f64,
	/// The value's provenance, in the open [`ValueKind`] vocabulary: raw
	/// (coincides with an input), interpolated (in-range), or extrapolated
	/// (out-of-range).
	pub kind: ValueKind,
	/// The compute backend that actually produced the value: `cpu`, `parallel`
	/// or `gpu`.
	pub backend: String,
	/// Whether the configured `auto` backend tried the GPU for this request and
	/// fell back to the CPU pool when it failed.
	pub gpu_fallback: bool,
}

/// Handle `POST /api/v1/interpolate/point`: evaluate the reconstructed signal at
/// a single instant (point query / single-instant lookup), labelling the result
/// interpolated vs extrapolated.
///
/// # Errors
///
/// Returns `bad_request` (`400`) for an empty point set, a non-finite value, or
/// parameters the engine rejects, and `internal` (`500`) if the engine fails.
pub async fn interpolate_point(State(metrics): State<SharedMetrics>, State(config): State<InterpolateConfig>, StrictJson(request): StrictJson<PointRequest>) -> Result<Json<PointResponse>, ApiError> {
	metrics.record_interpolate_request();
	let result = interpolate_point_inner(request, config).await;
	match &result {
		Ok(response) => {
			metrics.add_output_points(1);
			metrics.record_interpolate_output(&response.0.backend, response.0.gpu_fallback, std::iter::once(&response.0.kind));
		}
		Err(_) => metrics.record_interpolate_error(),
	}
	result
}

async fn interpolate_point_inner(request: PointRequest, config: InterpolateConfig) -> Result<Json<PointResponse>, ApiError> {
	let PointRequest { spline, instant, points: input } = request;
	if input.is_empty() {
		return Err(ApiError::bad_request("`points` must not be empty"));
	}

	let mut points: Vec<Point> = Vec::with_capacity(input.len());
	for sample in &input {
		let value = crate::downsample::json_point_value(sample.value)?;
		points.push(Point::new(sample.timestamp, value));
	}

	let spline: Spline = spline.into();

	// Evaluate the fitted spline at the single instant: a grid with `start == end` is
	// exactly that one instant, and splimes labels it raw / interpolated / extrapolated
	// against the inputs. (The resolution only sets the step, which a one-point grid
	// never takes.)
	let output = config.interpolator(spline, Resolution::Nanoseconds).run_async(points, instant, instant).await.map_err(|err| engine_error(&err, config))?;
	let (_, value, kind) = output.iter().next().ok_or_else(|| ApiError::internal("interpolation produced no value at the instant"))?;

	// The method splimes ran, which may be simpler than the requested one.
	Ok(Json(PointResponse { spline: output.spline().to_string(), instant, input_points: input.len(), value: wire_value(value, &format!("the interpolated value at {instant}"))?, kind: ValueKind::from(kind), backend: output.backend().to_string(), gpu_fallback: output.gpu_fallback().is_some() }))
}

/// Query parameters for the ILP interpolation endpoint.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IlpParams {
	/// Numeric field to project each line-protocol record onto (required).
	pub field: String,
	/// Timestamp precision token (`ns`/`us`/`ms`/`s`); defaults to nanoseconds
	/// (ILP's own default).
	#[serde(default)]
	pub precision: Option<String>,
	/// Spline token (`linear`/`quadratic`/`cubic`); defaults to cubic. Polynomial
	/// is only reachable via the JSON endpoint (it needs structured parameters).
	#[serde(default)]
	pub spline: Option<String>,
	/// Alias for [`spline`](IlpParams::spline) (B-rest) — accepts the same tokens, so
	/// a client speaking the `interpolation=…` vocabulary of other TSDBs reaches the
	/// same method. `spline` takes precedence when both are supplied.
	#[serde(default)]
	pub interpolation: Option<String>,
	/// Resolution token (`seconds`..`years`); defaults to minutes.
	#[serde(default)]
	pub resolution: Option<String>,
}

impl IlpParams {
	/// The effective spline token: the canonical `spline` when present, else the
	/// `interpolation` alias (both default to cubic downstream).
	fn spline_token(&self) -> Option<&str> {
		self.spline.as_deref().or(self.interpolation.as_deref())
	}
}

/// Interpolate an `InfluxDB` Line Protocol payload onto a regular grid.
///
/// Handles `POST /api/v1/interpolate/ilp`: parses the body as ILP (the wire
/// format TSBS / `InfluxDB` / `QuestDB` speak), projects the chosen numeric
/// field into a series, and interpolates it.
///
/// The payload is the request body (`text/plain`); the field, precision, spline,
/// and resolution are query parameters. The series range is the data's own
/// timestamp span. Parsing uses the shared, vendor-neutral `weft-line-protocol`
/// crate, so the server and the benchmark harness accept the exact same dialect.
///
/// # Errors
///
/// Returns `bad_request` (`400`) for an unknown precision/spline/resolution
/// token, a malformed payload, fewer than two usable points, a zero-span series,
/// or an output grid above [`InterpolateConfig::max_output_points`];
/// `ambiguous_series` (`400`) when the field's points span more than one
/// series (TAG-0: the projection is a single series and never pools); and
/// `internal` (`500`) if the engine fails.
pub async fn interpolate_ilp(State(metrics): State<SharedMetrics>, State(config): State<InterpolateConfig>, StrictQuery(params): StrictQuery<IlpParams>, body: String) -> Result<Json<InterpolateResponse>, ApiError> {
	let start = std::time::Instant::now();
	metrics.record_interpolate_request();
	let result = interpolate_ilp_inner(&params, &body, config).await;
	record_outcome(&metrics, &result);
	// The ILP path is what a TSBS-style harness drives — its latency feeds p95 too.
	metrics.observe_interpolate_latency(start.elapsed());
	result
}

/// Handle `POST /api/v1/interpolate/ilp/csv`: the CSV-output sibling of
/// [`interpolate_ilp`].
///
/// Identical ILP parsing, projection, and engine path as [`interpolate_ilp`], but
/// serves the reconstructed series as a `timestamp,value,kind` CSV document. Rounds
/// the ILP compute path out to the same output-format set the JSON path offers
/// (JSON / CSV / Arrow / Parquet), so a TSBS-style harness feeding line protocol can
/// pull results in any of them.
///
/// # Errors
///
/// As [`interpolate_ilp`].
pub async fn interpolate_ilp_csv(State(metrics): State<SharedMetrics>, State(config): State<InterpolateConfig>, StrictQuery(params): StrictQuery<IlpParams>, body: String) -> Result<Response, ApiError> {
	metrics.record_interpolate_request();
	let result = interpolate_ilp_inner(&params, &body, config).await;
	record_outcome(&metrics, &result);
	Ok(interpolate_response_to_csv(&result?.0))
}

/// Handle `POST /api/v1/interpolate/ilp/arrow`: the Arrow-IPC-output sibling of
/// [`interpolate_ilp`].
///
/// Identical ILP path as [`interpolate_ilp`], serving the reconstructed series as an
/// **Arrow IPC stream** (`application/vnd.apache.arrow.stream`). The line-protocol
/// on-ramp to columnar interpolation output.
///
/// # Errors
///
/// As [`interpolate_ilp`], plus `internal` (`500`) on an Arrow-encoding failure.
pub async fn interpolate_ilp_arrow(State(metrics): State<SharedMetrics>, State(config): State<InterpolateConfig>, StrictQuery(params): StrictQuery<IlpParams>, body: String) -> Result<Response, ApiError> {
	metrics.record_interpolate_request();
	let result = interpolate_ilp_inner(&params, &body, config).await;
	record_outcome(&metrics, &result);
	interpolate_response_to_arrow(&result?.0)
}

/// Handle `POST /api/v1/interpolate/ilp/parquet`: the Parquet-output sibling of
/// [`interpolate_ilp`].
///
/// Identical ILP path as [`interpolate_ilp`], serving the reconstructed series as an
/// **Apache Parquet** file (`application/vnd.apache.parquet`).
///
/// # Errors
///
/// As [`interpolate_ilp`], plus `internal` (`500`) on a Parquet-encoding failure.
pub async fn interpolate_ilp_parquet(State(metrics): State<SharedMetrics>, State(config): State<InterpolateConfig>, StrictQuery(params): StrictQuery<IlpParams>, body: String) -> Result<Response, ApiError> {
	metrics.record_interpolate_request();
	let result = interpolate_ilp_inner(&params, &body, config).await;
	record_outcome(&metrics, &result);
	interpolate_response_to_parquet(&result?.0)
}

async fn interpolate_ilp_inner(params: &IlpParams, body: &str, config: InterpolateConfig) -> Result<Json<InterpolateResponse>, ApiError> {
	let precision = parse_precision_token(params.precision.as_deref())?;
	let spline = parse_spline_token(params.spline_token())?;
	let resolution = parse_resolution_token(params.resolution.as_deref())?;

	let points = weft_line_protocol::parse_points(body, &params.field, precision).map_err(|err| crate::error::from_line_protocol_error(&err))?;

	// `parse_points` returns points sorted ascending by timestamp, and the range is their
	// own span: ILP has no `start`/`end` parameters. splimes 1.0 itself accepts one point
	// or `start == end` (it returns a one-point `raw` series, as the JSON endpoint does for
	// one input and no explicit range), but here that could only echo a single input back.
	// With no range of its own to fill, a payload with fewer than two points or a single
	// distinct timestamp is far more likely a mistake (the field on only one line, every
	// line at one timestamp) than a request for that echo, so it stays a `400` that names
	// the field and the count, as the README documents for this endpoint.
	if points.len() < 2 {
		return Err(ApiError::bad_request(format!("need at least two points carrying field `{}` with a timestamp, found {}", params.field, points.len())));
	}
	let start = points.first().map_or_else(now_utc, |p| p.timestamp);
	let end = points.last().map_or_else(now_utc, |p| p.timestamp);
	if end <= start {
		return Err(ApiError::bad_request("the line-protocol series spans zero time"));
	}

	// Into the `f64` engine path's columns. A line-protocol value is a finite `f64`, an
	// `i64` or a `u64` (`FieldValue::as_big_decimal`), and `BigDecimal::to_f64` gives each
	// of those its correctly rounded `f64` — the value the `BigDecimal` path fed the
	// kernel and narrowed a `raw` point back to — so the output is unchanged.
	let input_points = points.len();
	let mut timestamps: Vec<DateTime<Utc>> = Vec::with_capacity(input_points);
	let mut values: Vec<f64> = Vec::with_capacity(input_points);
	for point in &points {
		let value = point.value.to_f64().filter(|v| v.is_finite()).ok_or_else(|| ApiError::new(Code::ValueNotRepresentable, format!("the field `{}` value at {} has no finite f64 representation", params.field, point.timestamp)))?;
		timestamps.push(point.timestamp);
		values.push(value);
	}
	run_interpolation(timestamps, values, start, end, spline, resolution, input_points, config).await
}

/// Map an optional precision token to [`TimestampPrecision`] (default ns).
pub(crate) fn parse_precision_token(token: Option<&str>) -> Result<TimestampPrecision, ApiError> {
	match token.map(str::to_ascii_lowercase).as_deref() {
		None | Some("ns" | "nanoseconds" | "nanos") => Ok(TimestampPrecision::Nanoseconds),
		Some("us" | "µs" | "microseconds" | "micros") => Ok(TimestampPrecision::Microseconds),
		Some("ms" | "milliseconds" | "millis") => Ok(TimestampPrecision::Milliseconds),
		Some("s" | "sec" | "secs" | "seconds") => Ok(TimestampPrecision::Seconds),
		Some(other) => Err(ApiError::bad_request(format!("unknown precision `{other}` (use ns/us/ms/s)"))),
	}
}

/// Map an optional spline token to [`Spline`] (default cubic).
pub(crate) fn parse_spline_token(token: Option<&str>) -> Result<Spline, ApiError> {
	match token.map(str::to_ascii_lowercase).as_deref() {
		Some("linear") => Ok(Spline::Linear),
		Some("quadratic") => Ok(Spline::Quadratic),
		None | Some("cubic") => Ok(Spline::Cubic),
		Some(other) => Err(ApiError::bad_request(format!("unknown spline `{other}` (use linear/quadratic/cubic; polynomial via the JSON endpoint)"))),
	}
}

/// Map an optional resolution token to [`Resolution`] (default minutes).
pub(crate) fn parse_resolution_token(token: Option<&str>) -> Result<Resolution, ApiError> {
	match token.map(str::to_ascii_lowercase).as_deref() {
		Some("nanoseconds") => Ok(Resolution::Nanoseconds),
		Some("microseconds") => Ok(Resolution::Microseconds),
		Some("milliseconds") => Ok(Resolution::Milliseconds),
		Some("seconds") => Ok(Resolution::Seconds),
		None | Some("minutes") => Ok(Resolution::Minutes),
		Some("hours") => Ok(Resolution::Hours),
		Some("days") => Ok(Resolution::Days),
		Some("weeks") => Ok(Resolution::Weeks),
		Some("months") => Ok(Resolution::Months),
		Some("years") => Ok(Resolution::Years),
		Some(other) => Err(ApiError::bad_request(format!("unknown resolution `{other}`"))),
	}
}

#[cfg(test)]
mod tests {
	use axum::{
		body::Body, http::{Request, StatusCode}
	};
	use bigdecimal::{BigDecimal, FromPrimitive};
	use chrono::{TimeZone, Utc};
	use tower::ServiceExt;

	use super::*;
	use crate::app;

	async fn post_json(uri: &str, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
		let response = app().oneshot(Request::builder().method("POST").uri(uri).header("content-type", "application/json").body(Body::from(serde_json::to_vec(&body).unwrap())).unwrap()).await.unwrap();
		let status = response.status();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let value = serde_json::from_slice(&bytes).unwrap();
		(status, value)
	}

	fn ts(secs: i64) -> String {
		Utc.timestamp_opt(secs, 0).unwrap().to_rfc3339()
	}

	#[tokio::test]
	async fn linear_interpolation_fills_the_grid() {
		// Two points one minute apart, value 0 → 60; a linear reconstruction on a
		// 10-second grid must pass through the midpoint at value 30.
		let body = serde_json::json!({
			"spline": "linear",
			"resolution": "seconds",
			"points": [
				{ "timestamp": ts(0), "value": 0.0 },
				{ "timestamp": ts(60), "value": 60.0 },
			],
		});
		let (status, body) = post_json("/api/v1/interpolate", body).await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["spline"], "Linear");
		assert_eq!(body["input_points"], 2);
		assert!(body["output_points"].as_u64().unwrap() >= 2);
		let pts = body["points"].as_array().unwrap();
		assert_ne!(pts.as_slice(), [] as [serde_json::Value; 0]);
		// Monotonic, in-range values for a linear fill between 0 and 60.
		for p in pts {
			let v = p["value"].as_f64().unwrap();
			assert!((0.0..=60.0).contains(&v), "value {v} out of [0,60]");
		}
	}

	#[tokio::test]
	async fn range_points_carry_provenance() {
		// On a 10s grid the endpoints t=0 and t=60 coincide with inputs (raw); the
		// interior grid points are synthetic (interpolated). Nothing is out of range
		// because the grid spans exactly the input range.
		let body = serde_json::json!({
			"spline": "linear",
			"resolution": "seconds",
			"points": [
				{ "timestamp": ts(0), "value": 0.0 },
				{ "timestamp": ts(60), "value": 60.0 },
			],
		});
		let (status, body) = post_json("/api/v1/interpolate", body).await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		let pts = body["points"].as_array().unwrap();
		let first = &pts[0];
		assert_eq!(first["timestamp"], "1970-01-01T00:00:00Z");
		assert_eq!(first["kind"], "raw");
		let last = pts.last().unwrap();
		assert_eq!(last["timestamp"], "1970-01-01T00:01:00Z");
		assert_eq!(last["kind"], "raw");
		// An interior synthetic point is interpolated.
		assert!(pts.iter().any(|p| p["kind"] == "interpolated"));
		// No point is extrapolated (the grid stays within the input span).
		assert!(!pts.iter().any(|p| p["kind"] == "extrapolated"));
	}

	#[tokio::test]
	async fn default_spline_is_cubic() {
		// Four points: the fewest a cubic needs, so it is the method that runs.
		let body = serde_json::json!({
			"points": [
				{ "timestamp": ts(0), "value": 1.0 },
				{ "timestamp": ts(120), "value": 2.0 },
				{ "timestamp": ts(240), "value": 1.5 },
				{ "timestamp": ts(360), "value": 1.0 },
			],
		});
		let (status, body) = post_json("/api/v1/interpolate", body).await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["spline"], "Cubic");
	}

	#[tokio::test]
	async fn too_few_points_report_the_method_splimes_stepped_down_to() {
		// `spline` is the method actually used. Cubic needs four distinct timestamps, so
		// with three splimes runs a quadratic, and the response says so (it used to echo
		// the requested `Cubic`).
		let three = serde_json::json!([
			{ "timestamp": ts(0), "value": 1.0 },
			{ "timestamp": ts(60), "value": 2.0 },
			{ "timestamp": ts(120), "value": 1.5 },
		]);
		let (status, body) = post_json("/api/v1/interpolate", serde_json::json!({ "spline": "cubic", "points": three })).await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["spline"], "Quadratic");
		// The point query reports it the same way.
		let (status, body) = post_json("/api/v1/interpolate/point", serde_json::json!({ "spline": "cubic", "instant": ts(30), "points": three })).await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["spline"], "Quadratic");
		// A polynomial steps down to degree n - 1, keeping its bounds factor.
		let (status, body) = post_json("/api/v1/interpolate", serde_json::json!({ "spline": { "polynomial": { "degree": 5, "bounds_factor": 1.5 } }, "points": three })).await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["spline"], "Polynomial(degree: 2, bounds_factor: 1.5)");
		// The ILP JSON response too: a cubic over two rows is linear.
		let (status, body) = post_text("/api/v1/interpolate/ilp?field=load&precision=s&spline=cubic&resolution=seconds", "cpu load=0 0\ncpu load=60 60\n").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["spline"], "Linear");
	}

	#[test]
	fn gpu_backend_env_values_parse() {
		// Unset keeps the current backend (Auto by default); the four tokens map
		// case-insensitively; anything else is a startup error naming the variable.
		assert_eq!(InterpolateConfig::DEFAULT.with_backend_from_env_value(None).unwrap().backend(), Backend::Auto);
		for (token, want) in [("auto", Backend::Auto), ("CPU", Backend::Cpu), (" parallel ", Backend::Parallel), ("gpu", Backend::Gpu)] {
			assert_eq!(InterpolateConfig::DEFAULT.with_backend_from_env_value(Some(token)).unwrap().backend(), want, "{token:?}");
		}
		let err = InterpolateConfig::DEFAULT.with_backend_from_env_value(Some("tpu")).unwrap_err();
		assert!(err.contains("WEFT_GPU_BACKEND"), "{err}");
	}

	#[tokio::test]
	async fn responses_name_the_backend_that_ran() {
		// ROB-16's GPU provenance lane: with the backend pinned to the CPU, the
		// envelope says so, and no fallback is reported.
		let config = InterpolateConfig::DEFAULT.with_backend(Backend::Cpu);
		let router = crate::app_with_state(crate::AppState::new().with_interpolate_config(config));
		let body = serde_json::json!({
			"spline": "linear",
			"resolution": "seconds",
			"points": [
				{ "timestamp": ts(0), "value": 0.0 },
				{ "timestamp": ts(60), "value": 60.0 },
			],
		});
		let response = router.clone().oneshot(Request::builder().method("POST").uri("/api/v1/interpolate").header("content-type", "application/json").body(Body::from(serde_json::to_vec(&body).unwrap())).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::OK);
		let body: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
		assert_eq!(body["backend"], "cpu", "body: {body}");
		assert_eq!(body["gpu_fallback"], false, "body: {body}");
		// The point endpoint reports the same provenance.
		let body = serde_json::json!({
			"spline": "linear",
			"instant": ts(30),
			"points": [
				{ "timestamp": ts(0), "value": 0.0 },
				{ "timestamp": ts(60), "value": 60.0 },
			],
		});
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/interpolate/point").header("content-type", "application/json").body(Body::from(serde_json::to_vec(&body).unwrap())).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::OK);
		let body: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
		assert_eq!(body["backend"], "cpu", "body: {body}");
		assert_eq!(body["kind"], "interpolated", "body: {body}");
	}

	#[tokio::test]
	async fn provenance_reaches_the_metrics() {
		// The same facts the response carries land in the shared metrics:
		// per-kind output points and a per-backend request count.
		let metrics = crate::SharedMetrics::default();
		let router = crate::app_with_metrics(metrics.clone());
		let body = serde_json::json!({
			"spline": "linear",
			"resolution": "seconds",
			"points": [
				{ "timestamp": ts(0), "value": 0.0 },
				{ "timestamp": ts(60), "value": 60.0 },
			],
		});
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/interpolate").header("content-type", "application/json").body(Body::from(serde_json::to_vec(&body).unwrap())).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::OK);
		let snap = metrics.snapshot();
		// The two grid endpoints coincide with inputs (raw); the 59 interior
		// seconds are interpolated; nothing is extrapolated.
		assert_eq!(snap.interpolate.output_raw_points, 2);
		assert_eq!(snap.interpolate.output_interpolated_points, 59);
		assert_eq!(snap.interpolate.output_extrapolated_points, 0);
		assert_eq!(snap.interpolate.backend_cpu_requests + snap.interpolate.backend_parallel_requests + snap.interpolate.backend_gpu_requests, 1);
		assert_eq!(snap.interpolate.gpu_fallbacks, 0);
	}

	#[tokio::test]
	async fn empty_points_is_bad_request() {
		let (status, body) = post_json("/api/v1/interpolate", serde_json::json!({ "points": [] })).await;
		assert_eq!(status, StatusCode::BAD_REQUEST);
		assert!(body["error"].as_str().unwrap().contains("points"));
	}

	#[tokio::test]
	async fn inverted_range_is_bad_request() {
		let body = serde_json::json!({
			"start": ts(100),
			"end": ts(0),
			"points": [ { "timestamp": ts(50), "value": 1.0 } ],
		});
		let (status, body) = post_json("/api/v1/interpolate", body).await;
		assert_eq!(status, StatusCode::BAD_REQUEST);
		assert!(body["error"].as_str().unwrap().contains("end"));
	}

	#[test]
	fn spline_spec_maps_to_engine() {
		assert!(matches!(Spline::from(SplineSpec::Linear), Spline::Linear));
		assert!(matches!(Spline::from(SplineSpec::default()), Spline::Cubic));
		assert!(matches!(Spline::from(SplineSpec::Polynomial { degree: 3, bounds_factor: Some(1.5) }), Spline::Polynomial(3, Some(1.5))));
	}

	#[test]
	fn resolution_spec_maps_to_engine() {
		assert!(matches!(Resolution::from(ResolutionSpec::default()), Resolution::Minutes));
		assert!(matches!(Resolution::from(ResolutionSpec::Hours), Resolution::Hours));
	}

	async fn post_text(uri: &str, body: &str) -> (StatusCode, serde_json::Value) {
		let response = app().oneshot(Request::builder().method("POST").uri(uri).header("content-type", "text/plain").body(Body::from(body.to_string())).unwrap()).await.unwrap();
		let status = response.status();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let value = serde_json::from_slice(&bytes).unwrap();
		(status, value)
	}

	#[tokio::test]
	async fn ilp_endpoint_interpolates_a_line_protocol_payload() {
		// Two cpu rows a minute apart (seconds precision); linear fill on a 10s grid.
		let payload = "cpu,host=a load=0 1000000000\ncpu,host=a load=60 1000000060\n";
		let (status, body) = post_text("/api/v1/interpolate/ilp?field=load&precision=s&spline=linear&resolution=seconds", payload).await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["spline"], "Linear");
		assert_eq!(body["input_points"], 2);
		assert!(body["output_points"].as_u64().unwrap() >= 2);
		for p in body["points"].as_array().unwrap() {
			let v = p["value"].as_f64().unwrap();
			assert!((0.0..=60.0).contains(&v), "value {v} out of [0,60]");
		}
	}

	#[tokio::test]
	async fn ilp_endpoint_accepts_the_interpolation_alias() {
		// `interpolation=` is the B-rest alias for `spline=` — same tokens, same result.
		let payload = "cpu,host=a load=0 1000000000\ncpu,host=a load=60 1000000060\n";
		let (status, body) = post_text("/api/v1/interpolate/ilp?field=load&precision=s&interpolation=linear&resolution=seconds", payload).await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["spline"], "Linear");
	}

	#[tokio::test]
	async fn ilp_endpoint_spline_takes_precedence_over_the_alias() {
		// When both are given, the canonical `spline` wins over `interpolation`. Three rows,
		// so a quadratic has the points it needs and is what runs.
		let payload = "cpu,host=a load=0 1000000000\ncpu,host=a load=60 1000000060\ncpu,host=a load=30 1000000120\n";
		let (status, body) = post_text("/api/v1/interpolate/ilp?field=load&precision=s&spline=quadratic&interpolation=linear", payload).await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["spline"], "Quadratic");
	}

	#[tokio::test]
	async fn ilp_endpoint_rejects_an_unknown_interpolation_alias() {
		let payload = "cpu,host=a load=0 1000000000\ncpu,host=a load=60 1000000060\n";
		let (status, body) = post_text("/api/v1/interpolate/ilp?field=load&precision=s&interpolation=sinc", payload).await;
		assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
		assert!(body["error"].as_str().unwrap().contains("unknown spline"));
	}

	#[tokio::test]
	async fn ilp_endpoint_observes_latency() {
		use axum::body::Body;
		use tower::ServiceExt;

		let metrics = crate::SharedMetrics::default();
		let router = crate::app_with_metrics(metrics.clone());
		let payload = "cpu,host=a load=0 1000000000\ncpu,host=a load=60 1000000060\n";
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/interpolate/ilp?field=load&precision=s&spline=linear&resolution=seconds").header("content-type", "text/plain").body(Body::from(payload)).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::OK);
		// The ILP path feeds the same interpolate latency histogram as the JSON path.
		let snap = metrics.interpolate_latency.snapshot();
		assert_eq!(snap.count, 1);
	}

	#[tokio::test]
	async fn ilp_endpoint_rejects_too_few_points() {
		let payload = "cpu,host=a load=1 1000000000\n";
		let (status, body) = post_text("/api/v1/interpolate/ilp?field=load&precision=s", payload).await;
		assert_eq!(status, StatusCode::BAD_REQUEST);
		assert!(body["error"].as_str().unwrap().contains("at least two"));
	}

	#[tokio::test]
	async fn ilp_endpoint_rejects_a_zero_span_series() {
		// Two rows at one timestamp: splimes would return a one-point series, but the ILP
		// range is the data's own span, so the endpoint keeps refusing it.
		let (status, body) = post_text("/api/v1/interpolate/ilp?field=load&precision=s", "cpu load=1 5\ncpu load=2 5\n").await;
		assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
		assert!(body["error"].as_str().unwrap().contains("spans zero time"), "body: {body}");
	}

	#[tokio::test]
	async fn ilp_endpoint_rejects_unknown_spline_token() {
		let payload = "cpu load=1 1\ncpu load=2 2\n";
		let (status, body) = post_text("/api/v1/interpolate/ilp?field=load&spline=bogus", payload).await;
		assert_eq!(status, StatusCode::BAD_REQUEST);
		assert!(body["error"].as_str().unwrap().contains("unknown spline"));
	}

	#[tokio::test]
	async fn ilp_endpoint_rejects_malformed_payload() {
		let (status, body) = post_text("/api/v1/interpolate/ilp?field=load", "this is not line protocol\n").await;
		assert_eq!(status, StatusCode::BAD_REQUEST);
		// A parse error carries a line number.
		assert!(body["error"].as_str().unwrap().contains("line 1"));
	}

	#[tokio::test]
	async fn ilp_endpoint_refuses_a_multi_series_payload() {
		// TAG-0 regression: interleaved host=a / host=b rows used to be pooled
		// into one fictitious series and interpolated. The projection is a
		// single series, so the answer is the table's `ambiguous_series`.
		let payload = "cpu,host=a load=0 1000000000\ncpu,host=b load=30 1000000030\ncpu,host=a load=60 1000000060\ncpu,host=b load=90 1000000090\n";
		let (status, body) = post_text("/api/v1/interpolate/ilp?field=load&precision=s&spline=linear&resolution=seconds", payload).await;
		assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
		assert_eq!(body["code"], "ambiguous_series", "body: {body}");
		assert!(body["error"].as_str().unwrap().contains("cpu,host=b"), "body: {body}");
	}

	#[test]
	fn precision_token_parsing() {
		assert!(matches!(parse_precision_token(None), Ok(TimestampPrecision::Nanoseconds)));
		assert!(matches!(parse_precision_token(Some("MS")), Ok(TimestampPrecision::Milliseconds)));
		assert!(parse_precision_token(Some("fortnights")).is_err());
	}

	#[tokio::test]
	async fn point_query_interpolates_at_an_instant() {
		// Linear 0→60 over a minute; the value at the 30s midpoint is 30, in-range.
		let body = serde_json::json!({
			"spline": "linear",
			"instant": ts(30),
			"points": [
				{ "timestamp": ts(0), "value": 0.0 },
				{ "timestamp": ts(60), "value": 60.0 },
			],
		});
		let (status, body) = post_json("/api/v1/interpolate/point", body).await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["spline"], "Linear");
		assert_eq!(body["input_points"], 2);
		assert_eq!(body["kind"], "interpolated");
		let v = body["value"].as_f64().unwrap();
		assert!((v - 30.0).abs() < 1e-6, "value {v} != 30");
	}

	#[tokio::test]
	async fn point_query_passes_through_a_knot() {
		// Evaluating exactly at an input timestamp returns that input's value and
		// is marked `raw` (it coincides with an observation, not a synthetic point).
		let body = serde_json::json!({
			"spline": "linear",
			"instant": ts(60),
			"points": [
				{ "timestamp": ts(0), "value": 0.0 },
				{ "timestamp": ts(60), "value": 60.0 },
			],
		});
		let (status, body) = post_json("/api/v1/interpolate/point", body).await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["kind"], "raw");
		let v = body["value"].as_f64().unwrap();
		assert!((v - 60.0).abs() < 1e-6, "value {v} != 60");
	}

	#[tokio::test]
	async fn point_query_flags_extrapolation() {
		// An instant past the last sample is labelled extrapolated.
		let body = serde_json::json!({
			"spline": "linear",
			"instant": ts(120),
			"points": [
				{ "timestamp": ts(0), "value": 0.0 },
				{ "timestamp": ts(60), "value": 60.0 },
			],
		});
		let (status, body) = post_json("/api/v1/interpolate/point", body).await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["kind"], "extrapolated");
		assert!(body["value"].as_f64().is_some());
	}

	#[tokio::test]
	async fn point_query_empty_points_is_bad_request() {
		let body = serde_json::json!({ "instant": ts(0), "points": [] });
		let (status, body) = post_json("/api/v1/interpolate/point", body).await;
		assert_eq!(status, StatusCode::BAD_REQUEST);
		assert!(body["error"].as_str().unwrap().contains("points"));
	}

	/// POST a JSON body and return `(status, content-type, text body)`.
	async fn post_json_for_text(uri: &str, body: serde_json::Value) -> (StatusCode, String, String) {
		let response = app().oneshot(Request::builder().method("POST").uri(uri).header("content-type", "application/json").body(Body::from(serde_json::to_vec(&body).unwrap())).unwrap()).await.unwrap();
		let status = response.status();
		let content_type = response.headers().get("content-type").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		(status, content_type, String::from_utf8(bytes.to_vec()).unwrap())
	}

	#[tokio::test]
	async fn interpolate_csv_serves_a_timestamped_series() {
		// Linear 0->60 over a minute on a 10s grid; the CSV carries the raw endpoints
		// and the interpolated interior, with a header row.
		let body = serde_json::json!({
			"spline": "linear",
			"resolution": "seconds",
			"points": [
				{ "timestamp": ts(0), "value": 0.0 },
				{ "timestamp": ts(60), "value": 60.0 },
			],
		});
		let (status, content_type, text) = post_json_for_text("/api/v1/interpolate/csv", body).await;
		assert_eq!(status, StatusCode::OK, "body: {text}");
		assert_eq!(content_type, "text/csv; charset=utf-8");
		let lines: Vec<&str> = text.lines().collect();
		assert_eq!(lines[0], "timestamp,value,kind");
		// The first row is the raw observation at t=0.
		assert!(lines[1].starts_with("1970-01-01T00:00:00+00:00,0,raw"), "row: {}", lines[1]);
		// Some interior row is interpolated.
		assert!(lines.iter().any(|l| l.contains(",interpolated")));
		// The closing observation at t=60 is raw.
		assert!(lines.last().unwrap().contains(",raw"));
	}

	#[tokio::test]
	async fn interpolate_csv_empty_points_is_bad_request() {
		let (status, _content_type, text) = post_json_for_text("/api/v1/interpolate/csv", serde_json::json!({ "points": [] })).await;
		assert_eq!(status, StatusCode::BAD_REQUEST, "body: {text}");
	}

	#[test]
	fn provenance_tokens_are_unchanged() {
		// splimes' `PointKind` replaced WeftDB's own enum; the wire tokens (JSON `kind`,
		// the CSV and Arrow/Parquet `kind` column) must be exactly the ones it had.
		for (kind, token) in [(PointKind::Raw, "raw"), (PointKind::Interpolated, "interpolated"), (PointKind::Extrapolated, "extrapolated")] {
			assert_eq!(kind.as_str(), token);
			assert_eq!(serde_json::to_value(kind).unwrap(), serde_json::json!(token));
		}
	}

	#[tokio::test]
	async fn oversized_grid_is_refused_with_the_cap() {
		// A nanosecond grid over a minute is 60 billion points: refused up front with a
		// `422 result_too_large` naming the cap, not allocated. The cap is also a machine
		// field, so a client that wants a smaller grid does not parse the sentence.
		let body = serde_json::json!({
			"spline": "linear",
			"resolution": "nanoseconds",
			"points": [
				{ "timestamp": ts(0), "value": 0.0 },
				{ "timestamp": ts(60), "value": 60.0 },
			],
		});
		for uri in ["/api/v1/interpolate", "/api/v1/interpolate/csv", "/api/v1/interpolate/arrow", "/api/v1/interpolate/parquet"] {
			let (status, _content_type, text) = post_json_for_text(uri, body.clone()).await;
			assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{uri}: {text}");
			let error: serde_json::Value = serde_json::from_str(&text).unwrap();
			assert_eq!(error["code"], "result_too_large", "{uri}: {error}");
			assert_eq!(error["limit"], MAX_INTERPOLATE_OUTPUT_POINTS as u64, "{uri}: the cap is a field, not only prose");
			let message = error["error"].as_str().unwrap();
			assert!(message.contains("60000000001 points") && message.contains(&MAX_INTERPOLATE_OUTPUT_POINTS.to_string()), "{uri}: {message}");
		}
		// The ILP path derives its range from the data, and is capped the same way.
		let (status, body) = post_text("/api/v1/interpolate/ilp?field=load&precision=s&resolution=nanoseconds", "cpu load=0 0\ncpu load=60 60\n").await;
		assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {body}");
		assert_eq!(body["code"], "result_too_large", "body: {body}");
		assert!(body["error"].as_str().unwrap().contains("more than the"));
	}

	/// A cap of ten points, for exercising the exact boundary without a large grid.
	fn ten_point_cap() -> InterpolateConfig {
		InterpolateConfig::new(NonZeroUsize::new(10).unwrap())
	}

	#[test]
	fn the_interpolator_allows_exactly_the_cap_and_refuses_one_more() {
		// splimes allows a grid of exactly `max_points` points and refuses one more,
		// before allocating anything.
		let points = [Point::new(Utc.timestamp_opt(0, 0).unwrap(), BigDecimal::from(0))];
		let start = Utc.timestamp_opt(0, 0).unwrap();
		let at_cap = ten_point_cap().interpolator(Spline::Linear, Resolution::Seconds).run(&points, start, start + chrono::TimeDelta::seconds(9));
		assert_eq!(at_cap.map(|o| o.len()).ok(), Some(10), "a 10-point grid fits a 10-point cap");
		let over = ten_point_cap().interpolator(Spline::Linear, Resolution::Seconds).run(&points, start, start + chrono::TimeDelta::seconds(10));
		assert!(matches!(over, Err(splimes::Error::OutputTooLarge { points: 11 })), "{over:?}");
		// The default cap is the same check at ten million: one over is refused.
		let over_default = InterpolateConfig::DEFAULT.interpolator(Spline::Linear, Resolution::Nanoseconds).run(&points, start, start + chrono::TimeDelta::nanoseconds(i64::try_from(MAX_INTERPOLATE_OUTPUT_POINTS).unwrap()));
		assert!(matches!(over_default, Err(splimes::Error::OutputTooLarge { points }) if points == MAX_INTERPOLATE_OUTPUT_POINTS as u128 + 1), "{over_default:?}");
	}

	#[tokio::test]
	async fn every_endpoint_applies_the_configured_cap() {
		// With the cap set to 10, a 10-point grid (0..=9 s) is served and an 11-point grid
		// (0..=10 s) is a 422 naming both sizes, on every grid-producing endpoint.
		let router = || crate::app_with_state(crate::AppState::new().with_interpolate_config(ten_point_cap()));
		let request = |uri: &str, content_type: &str, body: Vec<u8>| Request::builder().method("POST").uri(uri).header("content-type", content_type).body(Body::from(body)).unwrap();
		let json_body = |end: i64| serde_json::to_vec(&serde_json::json!({ "spline": "linear", "resolution": "seconds", "points": [ { "timestamp": ts(0), "value": 0.0 }, { "timestamp": ts(end), "value": 1.0 } ] })).unwrap();
		for uri in ["/api/v1/interpolate", "/api/v1/interpolate/csv", "/api/v1/interpolate/arrow", "/api/v1/interpolate/parquet"] {
			let at_cap = router().oneshot(request(uri, "application/json", json_body(9))).await.unwrap();
			assert_eq!(at_cap.status(), StatusCode::OK, "{uri}: exactly at the cap");
			let over = router().oneshot(request(uri, "application/json", json_body(10))).await.unwrap();
			assert_eq!(over.status(), StatusCode::UNPROCESSABLE_ENTITY, "{uri}: one over the cap");
			let error: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(over.into_body(), usize::MAX).await.unwrap()).unwrap();
			assert_eq!(error["code"], "result_too_large", "{uri}: {error}");
			assert_eq!(error["limit"], 10, "{uri}: the cap the client may still ask for");
			assert!(error["error"].as_str().unwrap().contains("would have 11 points, more than the 10 one request"), "{uri}: {error}");
		}
		let response = router().oneshot(request("/api/v1/interpolate", "application/json", json_body(9))).await.unwrap();
		let body: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
		assert_eq!(body["output_points"], 10);
		// ILP derives its range from the data: 0 and 9 or 10 seconds.
		for uri in ["/api/v1/interpolate/ilp", "/api/v1/interpolate/ilp/csv", "/api/v1/interpolate/ilp/arrow", "/api/v1/interpolate/ilp/parquet"] {
			let uri = format!("{uri}?field=load&precision=s&spline=linear&resolution=seconds");
			let at_cap = router().oneshot(request(&uri, "text/plain", b"cpu load=0 0\ncpu load=1 9\n".to_vec())).await.unwrap();
			assert_eq!(at_cap.status(), StatusCode::OK, "{uri}: exactly at the cap");
			let over = router().oneshot(request(&uri, "text/plain", b"cpu load=0 0\ncpu load=1 10\n".to_vec())).await.unwrap();
			assert_eq!(over.status(), StatusCode::UNPROCESSABLE_ENTITY, "{uri}: one over the cap");
		}
	}

	#[test]
	fn the_cap_is_read_from_its_environment_variable() {
		assert_eq!(InterpolateConfig::from_env_value(None), Ok(InterpolateConfig::DEFAULT), "unset is the default");
		assert_eq!(InterpolateConfig::DEFAULT.max_output_points(), 10_000_000);
		assert_eq!(InterpolateConfig::from_env_value(Some("10")).map(InterpolateConfig::max_output_points), Ok(10));
		assert_eq!(InterpolateConfig::from_env_value(Some("50000000")).map(InterpolateConfig::max_output_points), Ok(50_000_000));
		for invalid in ["0", "-1", "1.5", "ten", "", " 10"] {
			let error = InterpolateConfig::from_env_value(Some(invalid)).expect_err(invalid);
			assert!(error.starts_with(&format!("WEFT_MAX_INTERPOLATE_POINTS={invalid:?} is not a positive integer: ")), "{invalid:?}: {error}");
		}
	}

	#[test]
	fn engine_errors_map_to_status_by_variant() {
		let at = Utc.timestamp_opt(0, 0).unwrap();
		// The code is the contract; the status is derived from it, so both are pinned.
		// `engine_error` is a total function, and the `_` arm is what keeps it total across
		// a splimes release that adds a variant.
		let cases = [(splimes::Error::OutputTooLarge { points: 1 << 40 }, Code::ResultTooLarge), (splimes::Error::NoPoints, Code::BadRequest), (splimes::Error::InvalidTimeRange { start: at, end: at }, Code::BadRequest), (splimes::Error::InvalidDegree { degree: 9, max: 8 }, Code::BadRequest), (splimes::Error::InvalidBoundsFactor(-1.0), Code::BadRequest), (splimes::Error::InsufficientPoints { spline: splimes::Spline::Cubic, required: 4, available: 2 }, Code::BadRequest), (splimes::Error::ValueOutOfRange { timestamp: at }, Code::ValueNotRepresentable), (splimes::Error::NonFiniteResult { timestamp: at }, Code::NotFinite), (splimes::Error::GpuUnavailable("no adapter".into()), Code::Internal), (splimes::Error::Gpu("device lost".into()), Code::Internal), (splimes::Error::Task("panicked".into()), Code::Internal)];
		for (err, code) in cases {
			let mapped = engine_error(&err, InterpolateConfig::DEFAULT);
			assert_eq!(mapped.code(), code, "{err}");
			assert_eq!(mapped.into_response().status(), code.status(), "{err}: the status follows the code");
		}
	}

	#[tokio::test]
	async fn polynomial_degree_above_the_maximum_is_bad_request() {
		// splimes 1.0 rejects a degree above 8 (0.1 capped it silently); the request is
		// the caller's to fix, so it is a 400 naming the limit.
		let body = serde_json::json!({
			"spline": { "polynomial": { "degree": 9 } },
			"resolution": "seconds",
			"points": [
				{ "timestamp": ts(0), "value": 0.0 },
				{ "timestamp": ts(10), "value": 10.0 },
			],
		});
		let (status, body) = post_json("/api/v1/interpolate", body).await;
		assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
		assert!(body["error"].as_str().unwrap().contains("between 1 and 8"), "body: {body}");
	}

	#[tokio::test]
	async fn invalid_polynomial_parameters_are_bad_requests() {
		// 0.1 accepted all of these and answered 200 (a degree above 8 was capped at 8);
		// splimes 1.0 rejects them before computing anything.
		for (spline, message) in [(serde_json::json!({ "polynomial": { "degree": 0 } }), "invalid polynomial degree 0: must be between 1 and 8"), (serde_json::json!({ "polynomial": { "degree": 9 } }), "invalid polynomial degree 9: must be between 1 and 8"), (serde_json::json!({ "polynomial": { "degree": 2, "bounds_factor": -1.5 } }), "invalid bounds factor -1.5: must be finite and not negative")] {
			let body = serde_json::json!({ "spline": spline, "resolution": "seconds", "points": [ { "timestamp": ts(0), "value": 0.0 }, { "timestamp": ts(10), "value": 10.0 }, { "timestamp": ts(20), "value": 5.0 } ] });
			for uri in ["/api/v1/interpolate", "/api/v1/interpolate/csv"] {
				let (status, _content_type, text) = post_json_for_text(uri, body.clone()).await;
				assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} {spline}: {text}");
				assert!(text.contains(message), "{uri} {spline}: {text}");
			}
			let point = serde_json::json!({ "spline": spline, "instant": ts(5), "points": body["points"] });
			let (status, body) = post_json("/api/v1/interpolate/point", point).await;
			assert_eq!(status, StatusCode::BAD_REQUEST, "point {spline}: {body}");
		}
	}

	#[tokio::test]
	async fn a_single_input_point_reconstructs_to_that_point() {
		// One sample and no explicit range makes `start == end`; splimes 1.0 returns the
		// one-point grid (0.1 refused a zero-span range, which surfaced as a 500).
		let body = serde_json::json!({ "points": [ { "timestamp": ts(30), "value": 4.5 } ] });
		let (status, body) = post_json("/api/v1/interpolate", body).await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["output_points"], 1);
		assert_eq!(body["points"][0]["timestamp"], "1970-01-01T00:00:30Z");
		assert_eq!(body["points"][0]["value"], 4.5);
		assert_eq!(body["points"][0]["kind"], "raw");
	}

	#[tokio::test]
	async fn provenance_folds_a_leap_second_onto_the_next_second() {
		// The one case where splimes' `PointKind` differs from the `classify` WeftDB used
		// before: time is on the POSIX scale, so an input at 23:59:60.5 is the same instant
		// as 00:00:00.5 the next day, and a grid point there is `raw` (with that input's
		// value). `classify` compared chrono values, which differ, and since chrono orders
		// the leap second before midnight it called the point `extrapolated`.
		let body = serde_json::json!({
			"spline": "linear",
			"instant": "2017-01-01T00:00:00.5Z",
			"points": [
				{ "timestamp": "2016-12-31T23:59:59Z", "value": 0.0 },
				{ "timestamp": "2016-12-31T23:59:60.5Z", "value": 7.0 },
			],
		});
		let (status, body) = post_json("/api/v1/interpolate/point", body).await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["kind"], "raw", "body: {body}");
		assert_eq!(body["value"], 7.0);
	}

	/// POST a JSON body and return `(status, content-type, raw bytes)`.
	async fn post_json_for_bytes(uri: &str, body: serde_json::Value) -> (StatusCode, String, Vec<u8>) {
		let response = app().oneshot(Request::builder().method("POST").uri(uri).header("content-type", "application/json").body(Body::from(serde_json::to_vec(&body).unwrap())).unwrap()).await.unwrap();
		let status = response.status();
		let content_type = response.headers().get("content-type").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		(status, content_type, bytes.to_vec())
	}

	fn linear_ramp_body() -> serde_json::Value {
		serde_json::json!({
			"spline": "linear",
			"resolution": "seconds",
			"points": [
				{ "timestamp": ts(0), "value": 0.0 },
				{ "timestamp": ts(60), "value": 60.0 },
			],
		})
	}

	#[tokio::test]
	async fn interpolate_arrow_serves_a_reconstructed_series_batch() {
		let (status, content_type, bytes) = post_json_for_bytes("/api/v1/interpolate/arrow", linear_ramp_body()).await;
		assert_eq!(status, StatusCode::OK);
		assert_eq!(content_type, "application/vnd.apache.arrow.stream");

		// The bytes are a real Arrow IPC stream carrying the three-column
		// reconstructed-series batch (timestamp/value/kind), with the raw endpoints.
		let batches = weft_arrow::read_ipc_stream(&bytes).expect("valid arrow ipc");
		assert_eq!(batches.len(), 1);
		let (unit, timestamps, values, kinds) = weft_arrow::reconstructed_series_from_record_batch(&batches[0]).expect("reads back");
		assert_eq!(unit, weft_physical_type::TimeUnit::Nanos);
		assert_ne!(timestamps, [] as [i64; 0]);
		assert_eq!(timestamps.len(), values.len());
		assert_eq!(timestamps.len(), kinds.len());
		// First and last grid points coincide with input observations.
		assert_eq!(kinds.first().map(String::as_str), Some("raw"));
		assert_eq!(kinds.last().map(String::as_str), Some("raw"));
		assert!(kinds.iter().any(|k| k == "interpolated"));
		for v in &values {
			assert!((0.0..=60.0).contains(v), "value {v} out of [0,60]");
		}
	}

	#[tokio::test]
	async fn interpolate_parquet_serves_a_parquet_file() {
		let (status, content_type, bytes) = post_json_for_bytes("/api/v1/interpolate/parquet", linear_ramp_body()).await;
		assert_eq!(status, StatusCode::OK);
		assert_eq!(content_type, "application/vnd.apache.parquet");
		// Parquet magic.
		assert_eq!(&bytes[..4], b"PAR1");

		let batches = weft_arrow::read_parquet(&bytes).expect("valid parquet");
		let (unit, timestamps, values, kinds) = weft_arrow::reconstructed_series_from_record_batch(&batches[0]).expect("reads back");
		assert_eq!(unit, weft_physical_type::TimeUnit::Nanos);
		assert_eq!(timestamps.len(), values.len());
		assert_eq!(timestamps.len(), kinds.len());
		assert_eq!(kinds.first().map(String::as_str), Some("raw"));
	}

	#[tokio::test]
	async fn interpolate_arrow_empty_points_is_bad_request() {
		let (status, _content_type, _bytes) = post_json_for_bytes("/api/v1/interpolate/arrow", serde_json::json!({ "points": [] })).await;
		assert_eq!(status, StatusCode::BAD_REQUEST);
	}

	/// POST a text (ILP) body and return `(status, content-type, raw bytes)`.
	async fn post_text_for_bytes(uri: &str, body: &str) -> (StatusCode, String, Vec<u8>) {
		let response = app().oneshot(Request::builder().method("POST").uri(uri).header("content-type", "text/plain").body(Body::from(body.to_string())).unwrap()).await.unwrap();
		let status = response.status();
		let content_type = response.headers().get("content-type").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		(status, content_type, bytes.to_vec())
	}

	const ILP_RAMP: &str = "cpu,host=a load=0 1000000000\ncpu,host=a load=60 1000000060\n";

	#[tokio::test]
	async fn interpolate_ilp_csv_serves_a_series() {
		let (status, content_type, bytes) = post_text_for_bytes("/api/v1/interpolate/ilp/csv?field=load&precision=s&spline=linear&resolution=seconds", ILP_RAMP).await;
		assert_eq!(status, StatusCode::OK);
		assert_eq!(content_type, "text/csv; charset=utf-8");
		let text = String::from_utf8(bytes).unwrap();
		assert_eq!(text.lines().next(), Some("timestamp,value,kind"));
		assert!(text.contains(",raw"));
	}

	#[tokio::test]
	async fn interpolate_ilp_arrow_serves_a_batch() {
		let (status, content_type, bytes) = post_text_for_bytes("/api/v1/interpolate/ilp/arrow?field=load&precision=s&spline=linear&resolution=seconds", ILP_RAMP).await;
		assert_eq!(status, StatusCode::OK);
		assert_eq!(content_type, "application/vnd.apache.arrow.stream");
		let batches = weft_arrow::read_ipc_stream(&bytes).expect("valid arrow ipc");
		let (unit, timestamps, values, kinds) = weft_arrow::reconstructed_series_from_record_batch(&batches[0]).expect("reads back");
		assert_eq!(unit, weft_physical_type::TimeUnit::Nanos);
		assert_eq!(timestamps.len(), values.len());
		assert_eq!(kinds.first().map(String::as_str), Some("raw"));
		for v in &values {
			assert!((0.0..=60.0).contains(v), "value {v} out of [0,60]");
		}
	}

	#[tokio::test]
	async fn interpolate_ilp_parquet_serves_a_file() {
		let (status, content_type, bytes) = post_text_for_bytes("/api/v1/interpolate/ilp/parquet?field=load&precision=s&spline=linear&resolution=seconds", ILP_RAMP).await;
		assert_eq!(status, StatusCode::OK);
		assert_eq!(content_type, "application/vnd.apache.parquet");
		assert_eq!(&bytes[..4], b"PAR1");
		let batches = weft_arrow::read_parquet(&bytes).expect("valid parquet");
		let (_unit, timestamps, _values, kinds) = weft_arrow::reconstructed_series_from_record_batch(&batches[0]).expect("reads back");
		assert_ne!(timestamps, [] as [i64; 0]);
		assert_eq!(kinds.first().map(String::as_str), Some("raw"));
	}

	#[tokio::test]
	async fn interpolate_ilp_arrow_rejects_too_few_points() {
		let (status, _content_type, _bytes) = post_text_for_bytes("/api/v1/interpolate/ilp/arrow?field=load&precision=s", "cpu load=1 1000000000\n").await;
		assert_eq!(status, StatusCode::BAD_REQUEST);
	}

	#[tokio::test]
	async fn extrapolated_value_beyond_f64_range_is_refused_not_zeroed() {
		// A linear series rising 0 -> 1e307 in one minute, extrapolated twenty
		// minutes past its span, reaches ~2e308: a finite BigDecimal with no
		// finite f64 form. FRE-5 (no silent narrowing): the endpoint refuses
		// with not_finite instead of returning a substitute 0.0.
		let body = serde_json::json!({
			"spline": "linear",
			"resolution": "minutes",
			"start": ts(0),
			"end": ts(1200),
			"points": [
				{ "timestamp": ts(0), "value": 0.0 },
				{ "timestamp": ts(60), "value": 1e307 },
			],
		});
		let (status, body) = post_json("/api/v1/interpolate", body).await;
		assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
		assert_eq!(body["code"], "not_finite", "body: {body}");
	}

	/// The `BigDecimal` path every range endpoint ran before the `f64` engine path:
	/// widen each sample, run `run`, narrow each output value with [`wire_value`]. Kept
	/// here only as the reference the differential tests below hold the new path to.
	async fn legacy_response(request: InterpolateRequest, config: InterpolateConfig) -> Result<InterpolateResponse, ApiError> {
		let input_points = request.points.len();
		let points: Vec<Point> = request.points.iter().map(|s| Point::new(s.timestamp, BigDecimal::from_f64(s.value).unwrap())).collect();
		let start = request.start.unwrap_or_else(|| points.iter().map(|p| p.timestamp).min().unwrap());
		let end = request.end.unwrap_or_else(|| points.iter().map(|p| p.timestamp).max().unwrap());
		let spline: Spline = request.spline.into();
		let resolution: Resolution = request.resolution.into();
		let output = config.interpolator(spline, resolution).run_async(points, start, end).await.map_err(|err| engine_error(&err, config))?;
		let points = output.iter().map(|(timestamp, value, kind)| wire_value(value, "the test value").map(|value| OutputPoint { timestamp, value, kind: kind.into() })).collect::<Result<Vec<_>, _>>()?;
		Ok(InterpolateResponse { spline: output.spline().to_string(), resolution: format!("{resolution:?}"), input_points, output_points: points.len(), backend: output.backend().to_string(), gpu_fallback: output.gpu_fallback().is_some(), points })
	}

	async fn body_bytes(response: Response) -> Vec<u8> {
		axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec()
	}

	/// Assert the `f64` path and the legacy `BigDecimal` path give byte-identical JSON,
	/// CSV, Arrow and Parquet for `request`, or the same error code and message.
	async fn assert_paths_agree(request: serde_json::Value) {
		let request: InterpolateRequest = serde_json::from_value(request).unwrap();
		let config = InterpolateConfig::DEFAULT;
		let new = interpolate_inner(request.clone(), config).await.map(|json| json.0);
		let old = legacy_response(request, config).await;
		match (new, old) {
			(Ok(new), Ok(old)) => {
				for (n, o) in new.points.iter().zip(&old.points) {
					assert_eq!(n.value.to_bits(), o.value.to_bits(), "value at {} ({:?}): f64 path {:e}, BigDecimal path {:e}", n.timestamp, n.kind, n.value, o.value);
				}
				assert_eq!(serde_json::to_vec(&new).unwrap(), serde_json::to_vec(&old).unwrap(), "JSON bytes differ");
				assert_eq!(body_bytes(interpolate_response_to_csv(&new)).await, body_bytes(interpolate_response_to_csv(&old)).await, "CSV bytes differ");
				assert_eq!(body_bytes(interpolate_response_to_arrow(&new).unwrap()).await, body_bytes(interpolate_response_to_arrow(&old).unwrap()).await, "Arrow bytes differ");
				assert_eq!(body_bytes(interpolate_response_to_parquet(&new).unwrap()).await, body_bytes(interpolate_response_to_parquet(&old).unwrap()).await, "Parquet bytes differ");
			}
			(Err(new), Err(old)) => {
				assert_eq!(new.code(), old.code());
				assert_eq!(new.message(), old.message());
			}
			(new, old) => panic!("the paths disagree on success: f64 path {:?}, BigDecimal path {:?}", new.map(|r| r.output_points), old.map(|r| r.output_points)),
		}
	}

	#[tokio::test]
	async fn the_f64_path_matches_the_bigdecimal_path_on_every_fixture() {
		// The request bodies the tests in this module send to the range endpoints.
		let fixtures = [
			linear_ramp_body(),
			serde_json::json!({ "spline": "linear", "resolution": "seconds", "points": [{ "timestamp": ts(0), "value": 0.0 }, { "timestamp": ts(60), "value": 60.0 }] }),
			serde_json::json!({ "resolution": "minutes", "points": [{ "timestamp": ts(0), "value": 1.0 }, { "timestamp": ts(60), "value": 4.0 }, { "timestamp": ts(120), "value": 9.0 }, { "timestamp": ts(180), "value": 16.0 }] }),
			serde_json::json!({ "spline": "cubic", "resolution": "seconds", "points": [{ "timestamp": ts(0), "value": 1.0 }, { "timestamp": ts(10), "value": 3.0 }, { "timestamp": ts(20), "value": 2.0 }] }),
			serde_json::json!({ "resolution": "minutes", "points": [{ "timestamp": ts(0), "value": 42.5 }] }),
			serde_json::json!({ "spline": { "polynomial": { "degree": 2 } }, "resolution": "seconds", "points": [{ "timestamp": ts(0), "value": 0.0 }, { "timestamp": ts(10), "value": 1.0 }, { "timestamp": ts(20), "value": 4.0 }] }),
			serde_json::json!({ "spline": { "polynomial": { "degree": 2, "bounds_factor": 1.5 } }, "resolution": "seconds", "start": ts(-30), "end": ts(50), "points": [{ "timestamp": ts(0), "value": 0.0 }, { "timestamp": ts(10), "value": 1.0 }, { "timestamp": ts(20), "value": 4.0 }] }),
			serde_json::json!({ "spline": "linear", "resolution": "minutes", "start": ts(0), "end": ts(1200), "points": [{ "timestamp": ts(0), "value": 0.0 }, { "timestamp": ts(60), "value": 1e307 }] }),
			// Signed zeros: the legacy path had none, so neither may the new one.
			serde_json::json!({ "spline": "linear", "resolution": "seconds", "start": ts(-20), "end": ts(80), "points": [{ "timestamp": ts(0), "value": -0.0 }, { "timestamp": ts(30), "value": -0.0 }, { "timestamp": ts(60), "value": 1.0 }] }),
			// Cubic holds its edge values when extrapolating.
			serde_json::json!({ "spline": "cubic", "resolution": "seconds", "start": ts(-30), "end": ts(90), "points": [{ "timestamp": ts(0), "value": 0.1 }, { "timestamp": ts(20), "value": 0.7 }, { "timestamp": ts(40), "value": -0.3 }, { "timestamp": ts(60), "value": 0.2 }] }),
		];
		for fixture in fixtures {
			assert_paths_agree(fixture).await;
		}
	}

	#[tokio::test]
	async fn the_f64_path_matches_the_bigdecimal_path_on_random_series() {
		// A fixed xorshift stream, so a failure reproduces. Magnitudes stay below 1e16,
		// inside the `2^53` bound the module docs give for bit-identical values (above
		// it the old narrowing can be one ulp off; see the module docs).
		let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
		let mut next = move || {
			state ^= state << 13;
			state ^= state >> 7;
			state ^= state << 17;
			state
		};
		let splines = [serde_json::json!("linear"), serde_json::json!("quadratic"), serde_json::json!("cubic"), serde_json::json!({ "polynomial": { "degree": 3 } })];
		for case in 0..64 {
			let knots = 1 + (next() % 12).cast_signed();
			let exponent = (next() % 35) as i32 - 19; // 1e-19 ..= 1e15
			let mut t = 0_i64;
			let mut points = Vec::new();
			for _ in 0..knots {
				t += 1 + (next() % 90).cast_signed();
				let unit = (crate::num::u64_to_f64(next() >> 11) / crate::num::u64_to_f64(1_u64 << 53)).mul_add(2.0, -1.0);
				points.push(serde_json::json!({ "timestamp": ts(t), "value": unit * 10_f64.powi(exponent) }));
			}
			let body = serde_json::json!({
				"spline": splines[case % splines.len()],
				"resolution": "seconds",
				"start": ts(-(next() % 60).cast_signed()),
				"end": ts(t + (next() % 60).cast_signed()),
				"points": points,
			});
			assert_paths_agree(body).await;
		}
	}

	#[tokio::test]
	async fn ilp_values_feed_the_f64_path_unchanged() {
		// Float, integer and unsigned fields, including an integer above 2^53 that the f64
		// column must round exactly as the BigDecimal path's narrowing did.
		let payload = "m v=1.5 0\nm v=9007199254740993i 30000000000\nm v=7u 60000000000\nm v=-0.25 90000000000\n";
		let (status, json) = post_text("/api/v1/interpolate/ilp?field=v&spline=linear&resolution=seconds", payload).await;
		assert_eq!(status, StatusCode::OK, "body: {json}");
		let points = json["points"].as_array().unwrap();
		let raw: Vec<f64> = points.iter().filter(|p| p["kind"] == "raw").map(|p| p["value"].as_f64().unwrap()).collect();
		assert_eq!(raw, [1.5, 9_007_199_254_740_992.0, 7.0, -0.25]);

		// And every value, raw or not, is the one the BigDecimal path served.
		let parsed = weft_line_protocol::parse_points(payload, "v", TimestampPrecision::Nanoseconds).unwrap();
		let (start, end) = (parsed[0].timestamp, parsed[parsed.len() - 1].timestamp);
		let legacy = InterpolateConfig::DEFAULT.interpolator(Spline::Linear, Resolution::Seconds).run(&parsed, start, end).unwrap();
		let legacy: Vec<f64> = legacy.iter().map(|(_, v, _)| wire_value(v, "the test value").unwrap()).collect();
		let served: Vec<f64> = points.iter().map(|p| p["value"].as_f64().unwrap()).collect();
		assert_eq!(served.iter().map(|v| v.to_bits()).collect::<Vec<_>>(), legacy.iter().map(|v| v.to_bits()).collect::<Vec<_>>());
	}

	#[test]
	fn wire_f64_drops_only_the_sign_of_zero() {
		assert_eq!(wire_f64(-0.0).to_bits(), 0.0_f64.to_bits());
		for v in [0.0, 1.5, -1.5, f64::MIN_POSITIVE, -f64::MIN_POSITIVE, 5e-324, -5e-324, f64::MAX, f64::MIN] {
			assert_eq!(wire_f64(v).to_bits(), v.to_bits(), "{v}");
		}
	}
}
