//! The stored-range query endpoints (roadmap Phase 2 — raw range / stored
//! queries), serving WeftDB's on-disk Storage v2 segments as **Apache Arrow IPC
//! stream bytes**.
//!
//! These are the first endpoints that read persisted measurement data rather than
//! operating on a request-supplied series: a client asks for the rows of an aspect
//! in a time (or value) window, and the server prunes the segment index, opens only
//! the overlapping `.weftseg` files, and streams the result back in the portable,
//! self-describing Arrow IPC wire form (`application/vnd.apache.arrow.stream`) —
//! ready for `DataFusion`, pandas/`PyArrow`, Arrow Flight, or a `.arrow` file.
//!
//! ## Where the bytes come from (and the dependency boundary)
//!
//! The handler is a thin shell over
//! [`weft_arrow_store::read_time_range_to_ipc_bytes`] /
//! [`read_value_range_to_ipc_bytes`](weft_arrow_store::read_value_range_to_ipc_bytes).
//! That bridge crate is the only place allowed to depend on **both** `database`
//! (the segment store) and `weft-arrow` (the Arrow tree), so the heavy `arrow-*`
//! dependency never reaches the lean hot-path core — `weft-server` pulls it in only
//! transitively, here at the API surface, which is its proper home.
//!
//! ## The store is optional
//!
//! When the operator has not configured a store root the [`AppState`] carries no
//! [`SegmentStore`](weftdb::SegmentStore), and these endpoints answer
//! `503 Service Unavailable`. An aspect that was never declared in the store is a
//! `404 Not Found` (its timestamp unit / encoding is unknown, so there is nothing
//! to read), and any other read failure is a `500`.
//!
//! Every read here is bounded (ROB-12, decision 12): a window wider than
//! `WEFT_MAX_READ_ROWS` rows, a page over `WEFT_MAX_PAGE_ROWS`, a grid over
//! `WEFT_MAX_DOWNSAMPLE_BUCKETS` or an `at-multi` batch over `WEFT_MAX_AT_MULTI_INSTANTS` is
//! a `422 result_too_large` carrying the limit, and a read the server is still waiting on when
//! `WEFT_READ_TIMEOUT_SECS` elapses is a `504 query_timeout`. A paginated read naming no page
//! size gets [`read_limits::DEFAULT_PAGE_ROWS`] rows and pages with `next_cursor`.

use axum::{
	body::Body, extract::{Path, State}, http::header, response::{IntoResponse, Response}, Json
};
use bigdecimal::BigDecimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::Instrument as _;

use crate::{
	error::{self, ApiError, SelectorQuery}, memory_budget::{MemoryBudget, Reservation}, read_limits, state::AppState
};

/// The tags of the series a stored read served, as the JSON bodies report them (TAG-10).
///
/// `{}` for the untagged series 0, `{key: value}` for a tagged one, and `null` when the
/// selector matched no series (the body is then empty).
///
/// Reserve memory for a read result of `row_count` rows against the
/// container memory budget (ROB-14 cut 2).
///
/// The per-row cost is a conservative estimate ([`ESTIMATED_BYTES_PER_ROW`])
/// covering a timestamp (i64, 8 bytes) and a `BigDecimal` value (~32 bytes)
/// plus `Vec` and growth overhead. The real response memory is format-dependent
/// (Arrow, CSV, JSON) and would be more expensive to compute than the budget
/// it guards.
///
/// Returns `Ok(None)` for an empty result set (no reservation needed).
/// Returns `Err(ApiError)` with `Code::OverBudget` and `Retry-After` when
/// the budget is exhausted.
fn reserve_read_memory(budget: &MemoryBudget, row_count: usize) -> Result<Option<Reservation>, ApiError> {
	let wanted = (row_count as u64).saturating_mul(read_limits::ESTIMATED_BYTES_PER_ROW);
	if wanted == 0 {
		return Ok(None);
	}
	match budget.try_reserve(wanted) {
		Ok(guard) => {
			tracing::trace!(row_count, wanted, "read memory reserved");
			Ok(Some(guard))
		}
		Err(_err) => {
			tracing::warn!(row_count, wanted, "read memory budget exhausted");
			Err(ApiError::new(error::Code::OverBudget, "the memory budget is exhausted; retry after in-flight requests complete").with_retry_after(1))
		}
	}
}

pub type SeriesTags = Option<std::collections::BTreeMap<String, String>>;

/// The one series a stored read targets, resolved once from the request's selector.
struct Target {
	/// The series to read, or `None` when the selector matched none: the read is empty.
	series: Option<weftdb::SeriesId>,
	/// What the JSON bodies report as `tags`.
	tags: SeriesTags,
}

/// Resolve the request's [`SeriesSelector`](weftdb::SeriesSelector) against `aspect`
/// (TAG-10, tags D4): no `tag.*` parameter is series 0 without a catalog read; otherwise
/// [`resolve_series`](weftdb::SegmentStore::resolve_series) picks the one matching series
/// (`400 ambiguous_series` for two or more), and its tags are read for the body.
async fn resolve_target(store: &weftdb::SegmentStore, aspect: &str, selector: &weftdb::SeriesSelector) -> Result<Target, ApiError> {
	let series = store.resolve_series(aspect, selector).await.map_err(|err| error::classify_read(&err))?;
	let tags = match series {
		Some(id) => {
			let tags = store.series_tags(aspect, id).await.map_err(|err| error::classify_read(&err))?;
			// The id came from the catalog a moment ago and ids are never reused, so a missing
			// row for a tagged id means the catalog changed under the read. Reporting `{}` would
			// name the untagged series for rows read from another, so it is a server fault.
			match tags {
				Some(tags) => Some(tags.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()),
				None if id == weftdb::SeriesId::UNTAGGED => Some(std::collections::BTreeMap::new()),
				None => return Err(ApiError::server(error::Code::SeriesBindingMismatch, format!("series {id:?} of aspect `{aspect}` has no catalog row"))),
			}
		}
		None => None,
	};
	Ok(Target { series, tags })
}

/// Parse a `lo`/`hi` value-range bound into the one decimal domain (ROB-6):
/// not-a-decimal is the caller's `400 bad_request` as before, and a decimal
/// whose plain form is over the bound is `400 decimal_out_of_range`.
fn parse_value_bound(name: &str, text: &str) -> Result<BigDecimal, ApiError> {
	weft_physical_type::parse_decimal(text).map_err(|e| error::decimal_error(&e, ApiError::bad_request(format!("`{name}` is not a decimal: {text:?}"))))
}

/// The Arrow IPC stream content type, per the Apache Arrow conventions.
const ARROW_STREAM_CONTENT_TYPE: &str = "application/vnd.apache.arrow.stream";

/// The Apache Parquet file content type.
const PARQUET_CONTENT_TYPE: &str = "application/vnd.apache.parquet";

/// The CSV content type (RFC 4180), UTF-8.
const CSV_CONTENT_TYPE: &str = "text/csv; charset=utf-8";

/// Query parameters for the time-range read.
///
/// An inclusive `[start, end]` window of integer epoch timestamps **in the
/// aspect's declared `TimeUnit`** (the store keeps timestamps as integers; the
/// unit travels in the response schema metadata).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimeRangeParams {
	/// Inclusive window start (epoch integer in the aspect's declared unit).
	pub start: i64,
	/// Inclusive window end (epoch integer in the aspect's declared unit).
	pub end: i64,
}

/// Query parameters for the value-range read: the inclusive `[lo, hi]` value band,
/// each parsed losslessly as a `BigDecimal` (WeftDB's logical numeric type — no
/// float round-trip on the wire).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValueRangeParams {
	/// Inclusive lower value bound (decimal text).
	pub lo: String,
	/// Inclusive upper value bound (decimal text).
	pub hi: String,
}

/// Build the `200 OK` Arrow-IPC-stream response from the serialized bytes.
fn arrow_stream_response(bytes: Vec<u8>) -> Response {
	([(header::CONTENT_TYPE, ARROW_STREAM_CONTENT_TYPE)], Body::from(bytes)).into_response()
}

/// Build the `200 OK` Parquet-file response from the serialized bytes.
fn parquet_response(bytes: Vec<u8>) -> Response {
	([(header::CONTENT_TYPE, PARQUET_CONTENT_TYPE)], Body::from(bytes)).into_response()
}

/// Build the `200 OK` CSV response from the rendered document.
fn csv_response(body: String) -> Response {
	([(header::CONTENT_TYPE, CSV_CONTENT_TYPE)], body).into_response()
}

/// Render `(timestamp, value)` rows as a two-column CSV document with a
/// `timestamp,value` header.
///
/// This is the universal, dependency-free interchange beside the typed
/// Arrow/Parquet exports: any spreadsheet, `DuckDB` `read_csv`, or pandas
/// `read_csv` consumes it. A null value is an empty field; present values are
/// lossless decimal text (the same no-float-round-trip guarantee the JSON read
/// gives — hard constraint #4). The two columns are a plain integer and a
/// `BigDecimal` `Display` form, neither of which can contain a comma, quote, or
/// newline, so no RFC-4180 field escaping is ever required (which is exactly why
/// hand-rolling the writer is safe here).
fn render_csv<I>(rows: I) -> String
where
	I: IntoIterator<Item = (i64, Option<BigDecimal>)>,
{
	use std::fmt::Write as _;
	let mut out = String::from("timestamp,value\n");
	for (timestamp, value) in rows {
		match value {
			Some(value) => {
				let _ = writeln!(out, "{timestamp},{value}");
			}
			None => {
				let _ = writeln!(out, "{timestamp},");
			}
		}
	}
	out
}

/// Resolve an aspect's declared schema or map its absence to a clean `404` (the
/// CSV reads go straight to the store rather than through the bridge, so they
/// reproduce the bridge's not-found semantics explicitly).
async fn require_schema(store: &weftdb::SegmentStore, aspect: &str) -> Result<weft_physical_type::AspectSchema, ApiError> {
	let schema = store.schema_for(aspect).await.map_err(|err| error::classify_read(&err))?;
	schema.ok_or_else(|| ApiError::aspect_not_found(format!("aspect `{aspect}` has no declared schema in the segment store")))
}

/// Handle `GET /api/v1/storage/{aspect}/range.csv?start&end`.
///
/// The CSV counterpart of [`storage_time_range`] / [`storage_time_range_json`]:
/// reads the rows of `aspect` in the inclusive `[start, end]` timestamp window and
/// serves them as a `timestamp,value` CSV document (lossless decimal-text values,
/// empty field for a null row) — the lowest-common-denominator interchange a design
/// partner can load into a spreadsheet, `DuckDB`, or pandas without speaking Arrow.
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached,
/// [`ApiError::aspect_not_found`] when the aspect is undeclared, and
/// [`ApiError::internal`] on a read failure.
pub async fn storage_time_range_csv(State(state): State<AppState>, Path(aspect): Path<String>, SelectorQuery(params, selector): SelectorQuery<TimeRangeParams>) -> Result<Response, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	let limits = state.read_limits();
	let budget = state.memory_budget().clone();
	drop(state);
	require_schema(&store, &aspect).await?;
	let target = resolve_target(&store, &aspect, &selector).await?;
	let (timestamps, values) = read_limits::within_deadline(&limits, async {
		match target.series {
			Some(series) => store.read_time_range_of(&aspect, series, params.start, params.end).instrument(tracing::info_span!("storage.range.read", %aspect, start = params.start, end = params.end, format = "csv")).await,
			None => Ok((Vec::new(), Vec::new())),
		}
		.map_err(|err| error::classify_read(&err))
	})
	.await?;
	limits.check_rows(timestamps.len(), "this range export", None)?;
	let _mem_guard = reserve_read_memory(&budget, timestamps.len())?;
	drop(store);
	let body = tracing::info_span!("storage.range.serialize", format = "csv").in_scope(|| render_csv(timestamps.into_iter().zip(values)));
	Ok(csv_response(body))
}

/// Handle `GET /api/v1/storage/{aspect}/value-range.csv?lo&hi`.
///
/// The CSV counterpart of [`storage_value_range`] / [`storage_value_range_json`]:
/// reads the present rows of `aspect` whose value falls in the inclusive `[lo, hi]`
/// band and serves them as a `timestamp,value` CSV document. Value-range reads
/// return only present rows, so every value field is populated.
///
/// # Errors
///
/// As [`storage_time_range_csv`], plus [`ApiError::bad_request`] when a value
/// bound does not parse as a decimal.
pub async fn storage_value_range_csv(State(state): State<AppState>, Path(aspect): Path<String>, SelectorQuery(params, selector): SelectorQuery<ValueRangeParams>) -> Result<Response, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	let limits = state.read_limits();
	let budget = state.memory_budget().clone();
	drop(state);
	let lo = parse_value_bound("lo", &params.lo)?;
	let hi = parse_value_bound("hi", &params.hi)?;
	require_schema(&store, &aspect).await?;
	let target = resolve_target(&store, &aspect, &selector).await?;
	let (timestamps, values) = read_limits::within_deadline(&limits, async {
		match target.series {
			Some(series) => store.read_value_range_of(&aspect, series, &lo, &hi).instrument(tracing::info_span!("storage.value_range.read", %aspect, %lo, %hi, format = "csv")).await,
			None => Ok((Vec::new(), Vec::new())),
		}
		.map_err(|err| error::classify_read(&err))
	})
	.await?;
	limits.check_rows(timestamps.len(), "this value-range export", None)?;
	let _mem_guard = reserve_read_memory(&budget, timestamps.len())?;
	drop(store);
	let body = tracing::info_span!("storage.value_range.serialize", format = "csv").in_scope(|| render_csv(timestamps.into_iter().zip(values.into_iter().map(Some))));
	Ok(csv_response(body))
}

/// Handle `GET /api/v1/storage/{aspect}/range?start&end`.
///
/// Reads the rows of `aspect` in the inclusive `[start, end]` timestamp window and
/// streams them as Arrow IPC bytes (typed value column for the aspect's declared
/// encoding).
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached,
/// [`ApiError::aspect_not_found`] when the aspect is undeclared, and
/// [`ApiError::internal`] on a read/serialization failure.
pub async fn storage_time_range(State(state): State<AppState>, Path(aspect): Path<String>, SelectorQuery(params, selector): SelectorQuery<TimeRangeParams>) -> Result<Response, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	let limits = state.read_limits();
	let budget = state.memory_budget().clone();
	drop(state);
	let schema = require_schema(&store, &aspect).await?;
	let target = resolve_target(&store, &aspect, &selector).await?;
	let batch = read_limits::within_deadline(&limits, async {
		match target.series {
			Some(series) => weft_arrow_store::read_time_range_to_record_batch_typed_of(&store, &aspect, series, params.start, params.end).instrument(tracing::info_span!("storage.range.read", %aspect, start = params.start, end = params.end, format = "arrow")).await,
			None => weft_arrow::columns_to_record_batch_typed(schema.timestamp_unit, schema.value, &[], &[]).map_err(anyhow::Error::from),
		}
		.map_err(|err| error::classify_read(&err))
	})
	.await?;
	limits.check_rows(batch.num_rows(), "this range export", None)?;
	let _mem_guard = reserve_read_memory(&budget, batch.num_rows())?;
	drop(store);
	let bytes = tracing::info_span!("storage.range.serialize", format = "arrow").in_scope(|| weft_arrow::write_ipc_stream(std::slice::from_ref(&batch))).map_err(|err| error::classify_read(&anyhow::Error::from(err)))?;
	Ok(arrow_stream_response(bytes))
}

/// Handle `GET /api/v1/storage/{aspect}/value-range?lo&hi`.
///
/// Reads the present rows of `aspect` whose value falls in the inclusive `[lo, hi]`
/// band and streams them as Arrow IPC bytes (lossless decimal-text value column).
///
/// # Errors
///
/// As [`storage_time_range`], plus [`ApiError::bad_request`] when a value bound
/// does not parse as a decimal.
pub async fn storage_value_range(State(state): State<AppState>, Path(aspect): Path<String>, SelectorQuery(params, selector): SelectorQuery<ValueRangeParams>) -> Result<Response, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	let limits = state.read_limits();
	let budget = state.memory_budget().clone();
	drop(state);
	let lo = parse_value_bound("lo", &params.lo)?;
	let hi = parse_value_bound("hi", &params.hi)?;
	let schema = require_schema(&store, &aspect).await?;
	let target = resolve_target(&store, &aspect, &selector).await?;
	let batch = read_limits::within_deadline(&limits, async {
		match target.series {
			Some(series) => weft_arrow_store::read_value_range_to_record_batch_of(&store, &aspect, series, &lo, &hi).instrument(tracing::info_span!("storage.value_range.read", %aspect, %lo, %hi, format = "arrow")).await,
			None => weft_arrow::columns_to_record_batch(schema.timestamp_unit, &[], &[]).map_err(anyhow::Error::from),
		}
		.map_err(|err| error::classify_read(&err))
	})
	.await?;
	limits.check_rows(batch.num_rows(), "this value-range export", None)?;
	let _mem_guard = reserve_read_memory(&budget, batch.num_rows())?;
	drop(store);
	let bytes = tracing::info_span!("storage.value_range.serialize", format = "arrow").in_scope(|| weft_arrow::write_ipc_stream(std::slice::from_ref(&batch))).map_err(|err| error::classify_read(&anyhow::Error::from(err)))?;
	Ok(arrow_stream_response(bytes))
}

/// Handle `GET /api/v1/storage/{aspect}/range.parquet?start&end`.
///
/// The Parquet counterpart of [`storage_time_range`]: reads the rows of `aspect`
/// in the inclusive `[start, end]` timestamp window and serves them as an Apache
/// Parquet file (typed value column for the aspect's declared encoding), ready to
/// load straight into `DuckDB`/pandas/`Polars`.
///
/// # Errors
///
/// As [`storage_time_range`] (unconfigured store, undeclared aspect, or a
/// read/serialization failure).
pub async fn storage_time_range_parquet(State(state): State<AppState>, Path(aspect): Path<String>, SelectorQuery(params, selector): SelectorQuery<TimeRangeParams>) -> Result<Response, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	let limits = state.read_limits();
	let budget = state.memory_budget().clone();
	drop(state);
	let schema = require_schema(&store, &aspect).await?;
	let target = resolve_target(&store, &aspect, &selector).await?;
	let batch = read_limits::within_deadline(&limits, async {
		match target.series {
			Some(series) => weft_arrow_store::read_time_range_to_record_batch_typed_of(&store, &aspect, series, params.start, params.end).instrument(tracing::info_span!("storage.range.read", %aspect, start = params.start, end = params.end, format = "parquet")).await,
			None => weft_arrow::columns_to_record_batch_typed(schema.timestamp_unit, schema.value, &[], &[]).map_err(anyhow::Error::from),
		}
		.map_err(|err| error::classify_read(&err))
	})
	.await?;
	limits.check_rows(batch.num_rows(), "this range export", None)?;
	let _mem_guard = reserve_read_memory(&budget, batch.num_rows())?;
	drop(store);
	let bytes = tracing::info_span!("storage.range.serialize", format = "parquet").in_scope(|| weft_arrow::write_parquet(std::slice::from_ref(&batch))).map_err(|err| error::classify_read(&anyhow::Error::from(err)))?;
	Ok(parquet_response(bytes))
}

/// Handle `GET /api/v1/storage/{aspect}/value-range.parquet?lo&hi`.
///
/// The Parquet counterpart of [`storage_value_range`]: reads the present rows of
/// `aspect` whose value falls in the inclusive `[lo, hi]` band and serves them as
/// an Apache Parquet file (lossless decimal-text value column).
///
/// # Errors
///
/// As [`storage_value_range`], including [`ApiError::bad_request`] when a value
/// bound does not parse as a decimal.
pub async fn storage_value_range_parquet(State(state): State<AppState>, Path(aspect): Path<String>, SelectorQuery(params, selector): SelectorQuery<ValueRangeParams>) -> Result<Response, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	let limits = state.read_limits();
	let budget = state.memory_budget().clone();
	drop(state);
	let lo = parse_value_bound("lo", &params.lo)?;
	let hi = parse_value_bound("hi", &params.hi)?;
	let schema = require_schema(&store, &aspect).await?;
	let target = resolve_target(&store, &aspect, &selector).await?;
	let batch = read_limits::within_deadline(&limits, async {
		match target.series {
			Some(series) => weft_arrow_store::read_value_range_to_record_batch_of(&store, &aspect, series, &lo, &hi).instrument(tracing::info_span!("storage.value_range.read", %aspect, %lo, %hi, format = "parquet")).await,
			None => weft_arrow::columns_to_record_batch(schema.timestamp_unit, &[], &[]).map_err(anyhow::Error::from),
		}
		.map_err(|err| error::classify_read(&err))
	})
	.await?;
	limits.check_rows(batch.num_rows(), "this value-range export", None)?;
	let _mem_guard = reserve_read_memory(&budget, batch.num_rows())?;
	drop(store);
	let bytes = tracing::info_span!("storage.value_range.serialize", format = "parquet").in_scope(|| weft_arrow::write_parquet(std::slice::from_ref(&batch))).map_err(|err| error::classify_read(&anyhow::Error::from(err)))?;
	Ok(parquet_response(bytes))
}

/// One stored row in the JSON range response: an integer timestamp and its value
/// as lossless decimal text, or `null` for a null row.
#[derive(Debug, Clone, Serialize)]
pub struct StoredPoint {
	/// Row timestamp (epoch integer in the aspect's declared unit).
	pub timestamp: i64,
	/// The stored value as decimal text, or `null` for a null row. Decimal text
	/// keeps every digit (no float round-trip — hard constraint #4).
	pub value: Option<String>,
}

/// Query parameters for the JSON points read: the inclusive `[start, end]` window
/// plus optional **pagination** (backlog B-rest — declarative `take`/`page` query
/// params over the REST facade).
///
/// `offset` skips that many rows of the window (in segment-seal then in-segment
/// order); `limit` caps how many are returned. Both are applied after the
/// (page-pruned) read, so a paginated request still only opens the segments the
/// window overlaps.
///
/// Two declarative aliases mirror the legacy `DSM-Database` REST surface:
/// `take` is an alias for `limit` (the page size — `limit` wins if both are
/// given), and `page` is a **1-based** page number that derives the offset from
/// the page size (`offset = (page - 1) * page_size`). When `page` is present it
/// supersedes any explicit `offset`.
///
/// A request that names no page size gets this server's default page
/// ([`DEFAULT_PAGE_ROWS`](read_limits::DEFAULT_PAGE_ROWS)) rather than the whole
/// window, and follows `next_cursor` for the rest (ROB-12, decision 12).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointsRangeParams {
	/// Inclusive window start (epoch integer in the aspect's declared unit).
	pub start: i64,
	/// Inclusive window end (epoch integer in the aspect's declared unit).
	pub end: i64,
	/// Skip this many leading rows of the window before returning (default 0).
	#[serde(default)]
	pub offset: Option<usize>,
	/// Return at most this many rows (default: this server's page size, `MAX_PAGE_ROWS`
	/// is the ceiling and is answered `422 result_too_large`).
	#[serde(default)]
	pub limit: Option<usize>,
	/// Declarative alias for `limit` (the page size). `limit` takes precedence if
	/// both are supplied.
	#[serde(default)]
	pub take: Option<usize>,
	/// 1-based page number. With a page size (`limit`/`take`) it derives the
	/// offset and supersedes `offset`.
	#[serde(default)]
	pub page: Option<usize>,
	/// Opaque forward-iteration cursor (from a prior response's `next_cursor`). When
	/// present it supersedes `offset`/`page` as the start position; a malformed token
	/// is a `400`.
	#[serde(default)]
	pub cursor: Option<String>,
}

/// Response body for `GET /api/v1/storage/{aspect}/points` — the JSON (non-Arrow)
/// stored-range read.
#[derive(Debug, Clone, Serialize)]
pub struct StoredRangeResponse {
	/// The aspect read.
	pub aspect: String,
	/// The tags of the series read (TAG-10): `{}` for the untagged series 0, `null` when
	/// the `tag.*` selector matched no series.
	pub tags: SeriesTags,
	/// The aspect's declared timestamp unit token (e.g. `"seconds"`), so a consumer
	/// can interpret the integer timestamps.
	pub time_unit: &'static str,
	/// Total rows in the window **before** pagination — the count a client pages
	/// through (so it knows whether more pages remain). `None` on cursor-following
	/// pages (the first page always carries it, cursor-based pages omit it).
	pub total: Option<usize>,
	/// Number of rows returned in this page (after `offset`/`limit`).
	pub count: usize,
	/// The number of leading rows skipped (the applied `offset`, 0 if none).
	pub offset: usize,
	/// The effective page size applied (the resolved `limit`/`take`, or the server's
	/// default page when the request named neither).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub limit: Option<usize>,
	/// The 1-based page number served, present only for a page-based request
	/// (`page` supplied).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub page: Option<usize>,
	/// Opaque forward-iteration cursor for the **next** page (roadmap B-rest): present
	/// when more rows remain past this page, absent at the end of the window. A client
	/// pages by re-issuing the request with `?cursor=<next_cursor>` until it is absent.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub next_cursor: Option<String>,
	/// The rows in this page, in segment-seal then in-segment order.
	pub points: Vec<StoredPoint>,
}

/// Hash a [`SeriesSelector`](weftdb::SeriesSelector) into a u64 for cursor binding.
/// Uses SHA-256 of the canonical matcher sequence and exactness flag.
fn hash_selector(selector: &weftdb::SeriesSelector) -> u64 {
	let mut hasher = Sha256::new();
	for (key, value) in selector.matchers() {
		hasher.update(key.as_bytes());
		hasher.update(b"\0");
		match value {
			Some(v) => hasher.update(v.as_bytes()),
			None => hasher.update(b"\xff"),
		}
		hasher.update(b"\0");
	}
	hasher.update([u8::from(selector.is_exact())]);
	let hash = hasher.finalize();
	u64::from_le_bytes(hash[..8].try_into().unwrap())
}

/// Fingerprint the rows of a read window as a u64 for cursor staleness detection.
/// SHA-256 of the binary-encoded timestamps and decimal-text values.
fn fingerprint_rows(timestamps: &[i64], values: &[Option<BigDecimal>]) -> u64 {
	let mut hasher = Sha256::new();
	for (&ts, val) in timestamps.iter().zip(values.iter()) {
		hasher.update(ts.to_le_bytes());
		match val {
			Some(v) => hasher.update(v.to_string().as_bytes()),
			None => hasher.update(b"\xff"),
		}
	}
	let hash = hasher.finalize();
	u64::from_le_bytes(hash[..8].try_into().unwrap())
}

/// Encode a cursor v1 token: `01{selector_hash:016x}{high_water:016x}{fingerprint:016x}{offset:016x}`.
///
/// The token binds the selector, records the high-water mark (max timestamp) and a data
/// fingerprint, and encodes the next page offset. Returns `None` when there are no rows
/// to cursor over, or when `next_offset` is past the end.
fn encode_cursor_v1(selector: &weftdb::SeriesSelector, timestamps: &[i64], values: &[Option<BigDecimal>], next_offset: usize, total: usize) -> Option<String> {
	if timestamps.is_empty() || next_offset >= total {
		return None;
	}
	let high_water = timestamps.iter().max().copied().unwrap_or(0).cast_unsigned();
	let s_hash = hash_selector(selector);
	let fp = fingerprint_rows(timestamps, values);
	Some(format!("01{s_hash:016x}{high_water:016x}{fp:016x}{:016x}", next_offset as u64))
}

/// Decode and verify a cursor v1 token against the current selector and data.
///
/// Returns the start offset to resume from, or [`ApiError::bad_request`] for a malformed
/// token, or [`Code::CursorStale`](crate::error::Code::CursorStale) (410) when the selector,
/// high-water mark or data fingerprint no longer match. Staleness is built with
/// [`ApiError::new`], not [`ApiError::server`]: `server` is reserved for `5xx` codes and
/// swallows the sentence into the log, while a stale cursor has to reach the caller, who is
/// the only one that can restart the walk.
fn decode_cursor_v1(cursor: &str, selector: &weftdb::SeriesSelector, timestamps: &[i64], values: &[Option<BigDecimal>]) -> Result<usize, ApiError> {
	let trimmed = cursor.trim();
	if trimmed.len() != 66 || !trimmed.starts_with("01") {
		return Err(ApiError::bad_request(format!("`cursor` is not a valid v1 cursor: {cursor:?}")));
	}
	let parse_hex = |start: usize| u64::from_str_radix(&trimmed[start..start + 16], 16).map_err(|_| ApiError::bad_request(format!("`cursor` is not a valid v1 cursor: {cursor:?}")));
	let s_hash = parse_hex(2)?;
	let high_water = parse_hex(18)?;
	let fp = parse_hex(34)?;
	// A cursor offset too large for `usize` cannot address a row on a 32-bit host,
	// which is the truncation this cast admits to.
	#[allow(clippy::cast_possible_truncation)]
	let offset = parse_hex(50)? as usize;

	if s_hash != hash_selector(selector) {
		return Err(ApiError::new(crate::error::Code::CursorStale, "`cursor` was issued for a different selector than this request — start the walk again from the first page"));
	}
	let current_high_water = timestamps.iter().max().copied().unwrap_or(0).cast_unsigned();
	if high_water != current_high_water {
		return Err(ApiError::new(crate::error::Code::CursorStale, "this window has been written to since the cursor was issued — start the walk again from the first page"));
	}
	let current_fp = fingerprint_rows(timestamps, values);
	if fp != current_fp {
		return Err(ApiError::new(crate::error::Code::CursorStale, "the rows in this window changed since the cursor was issued — start the walk again from the first page"));
	}
	Ok(offset)
}

/// Handle `GET /api/v1/storage/{aspect}/points?start&end&offset&limit&take&page`.
///
/// The JSON counterpart of the Arrow [`storage_time_range`] read, for clients that
/// do not speak Arrow IPC: returns the rows of `aspect` in the inclusive
/// `[start, end]` window as a lossless decimal-text point list, tagged with the
/// aspect's declared timestamp unit. Optional `offset`/`limit` paginate the window
/// (backlog B-rest), with the declarative `take` (alias for `limit`) and `page`
/// (1-based, derives the offset) aliases also accepted; `total` reports the
/// pre-pagination row count (first page only). For stable forward iteration a client
/// follows the opaque `next_cursor` (v1: selector-hashed, high-water + fingerprint,
/// re-issuing with `?cursor=…` until it is absent) instead of managing offsets; a
/// cursor supersedes `offset`/`page`. A cursor bound to stale data, a different tag
/// selector, or whose high-water mark does not match returns `410 cursor_stale`.
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached,
/// [`ApiError::aspect_not_found`] when the aspect is undeclared (its timestamp unit is
/// unknown), and [`ApiError::internal`] (or `410 cursor_stale`) on a read failure.
pub async fn storage_time_range_json(State(state): State<AppState>, Path(aspect): Path<String>, SelectorQuery(params, selector): SelectorQuery<PointsRangeParams>) -> Result<Json<StoredRangeResponse>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	let limits = state.read_limits();
	let budget = state.memory_budget().clone();
	drop(state);
	let schema = store.schema_for(&aspect).await.map_err(|err| ApiError::internal(err.to_string()))?;
	let Some(schema) = schema else {
		return Err(ApiError::aspect_not_found(format!("aspect `{aspect}` has no declared schema in the segment store")));
	};
	let target = resolve_target(&store, &aspect, &selector).await?;
	let (timestamps, values) = read_limits::within_deadline(&limits, async {
		match target.series {
			Some(series) => store.read_time_range_of(&aspect, series, params.start, params.end).instrument(tracing::info_span!("storage.range.read", %aspect, start = params.start, end = params.end, format = "json")).await,
			None => Ok((Vec::new(), Vec::new())),
		}
		.map_err(|err| error::classify_read(&err))
	})
	.await?;
	let _mem_guard = reserve_read_memory(&budget, timestamps.len())?;
	drop(store);
	let total = timestamps.len();
	limits.check_rows(total, "this range read", Some("limit"))?;
	// Cursor v1: decode and verify staleness when present; resolve offset/limit/page.
	let cursor_offset: Option<usize> = match params.cursor.as_deref() {
		Some(c) => Some(decode_cursor_v1(c, &selector, &timestamps, &values)?),
		None => None,
	};
	let (offset, page_size, page) = resolve_pagination_with_cursor(params.offset, params.limit, params.take, params.page, cursor_offset, &limits)?;
	// Paginate + stringify under a serialize span: skip `offset` rows of the window,
	// take at most `page_size`.  Borrow timestamps/values so they remain available
	// for the cursor functions below.
	let points: Vec<StoredPoint> = tracing::info_span!("storage.range.serialize", total, offset).in_scope(|| timestamps.iter().zip(values.iter()).skip(offset).take(page_size).map(|(timestamp, value)| StoredPoint { timestamp: *timestamp, value: value.as_ref().map(std::string::ToString::to_string) }).collect());
	let total_response = cursor_offset.is_none().then_some(total);
	let next_cursor = encode_cursor_v1(&selector, &timestamps, &values, offset + points.len(), total);
	Ok(Json(StoredRangeResponse { aspect, tags: target.tags, time_unit: schema.timestamp_unit.name(), total: total_response, count: points.len(), offset, limit: Some(page_size), page, next_cursor, points }))
}

/// Resolve the declarative B-rest pagination params shared by the JSON range reads
/// into `(offset, page_size, page_echo)`.
///
/// The page size is `limit` if present else the `take` alias, and, when the request
/// names neither, this server's default page
/// ([`read_limits::DEFAULT_PAGE_ROWS`]) — a range read is paged whether or not the
/// client asked for pages, so no request can ask for a whole window (ROB-12). A named
/// page size over [`read_limits::MAX_PAGE_ROWS`] is a `422 result_too_large` naming the
/// cap, not a silently smaller page. `page` (1-based) derives the offset
/// (`(page - 1) * page_size`) from a page size the request **named**, and supersedes an
/// explicit `offset`; a `page` with no page size names a page of unknown size, so it is
/// echoed and the first page is served.
fn resolve_pagination(offset: Option<usize>, limit: Option<usize>, take: Option<usize>, page: Option<usize>, limits: &read_limits::ReadLimits) -> Result<(usize, usize, Option<usize>), ApiError> {
	let named = limit.or(take);
	let page_size = limits.page_size(named, "limit")?;
	// A `page` derives its offset from the page size **the request named**. This
	// server's default page is not something the client chose to page by, so a
	// `page` with no page size keeps the meaning it had before ROB-12: the number
	// is echoed back, and the first page is served. Deriving an offset from the
	// default would move a client that asked for nothing of the kind to row
	// `(page - 1) * 10_000` of a window it never tried to skip.
	let offset = match (page, named) {
		(Some(page), Some(_)) => page.saturating_sub(1).saturating_mul(page_size),
		_ => offset.unwrap_or(0),
	};
	Ok((offset, page_size, page.map(|page| page.max(1))))
}

/// Resolve the effective start offset and the `page`/`next_cursor` echoes from the
/// declarative pagination params plus an optional forward-iteration `cursor`.
///
/// A present `cursor` supersedes `offset`/`page` (it *is* the resolved start position,
/// so the `page` echo is cleared); a malformed `cursor` is a `400`. Returns the
/// `(offset, page_size, page_echo)` triple that drives the slice.
fn resolve_pagination_with_cursor(offset: Option<usize>, limit: Option<usize>, take: Option<usize>, page: Option<usize>, cursor: Option<usize>, limits: &read_limits::ReadLimits) -> Result<(usize, usize, Option<usize>), ApiError> {
	let (pagination_offset, page_size, page) = resolve_pagination(offset, limit, take, page, limits)?;
	Ok(cursor.map_or((pagination_offset, page_size, page), |cursor_offset| (cursor_offset, page_size, None)))
}

/// Query parameters for the JSON value-range read: the inclusive `[lo, hi]` value
/// band (as decimal text) plus the same declarative B-rest pagination as the time
/// read.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValuePointsParams {
	/// Inclusive lower value bound (decimal text).
	pub lo: String,
	/// Inclusive upper value bound (decimal text).
	pub hi: String,
	/// Skip this many leading rows before returning (default 0).
	#[serde(default)]
	pub offset: Option<usize>,
	/// Return at most this many rows (default: this server's page size,
	/// `DEFAULT_PAGE_ROWS`; over `MAX_PAGE_ROWS` is a `422 result_too_large`).
	#[serde(default)]
	pub limit: Option<usize>,
	/// Declarative alias for `limit` (the page size). `limit` wins if both are given.
	#[serde(default)]
	pub take: Option<usize>,
	/// 1-based page number; it derives the offset from the resolved page size.
	#[serde(default)]
	pub page: Option<usize>,
	/// Opaque forward-iteration cursor (from a prior response's `next_cursor`);
	/// supersedes `offset`/`page`, malformed → `400`.
	#[serde(default)]
	pub cursor: Option<String>,
}

/// Handle `GET /api/v1/storage/{aspect}/value-points?lo&hi&offset&limit&take&page`.
///
/// The JSON counterpart of the Arrow [`storage_value_range`] read, for clients that
/// do not speak Arrow IPC: returns the **present** rows of `aspect` whose value
/// falls in the inclusive `[lo, hi]` band as a lossless decimal-text point list,
/// tagged with the aspect's declared timestamp unit. Value-range reads return only
/// present rows, so every row carries a value. Pagination matches the time read
/// (B-rest `offset`/`limit`/`take`/`page`).
///
/// # Errors
///
/// [`ApiError::unconfigured`] (no store), [`ApiError::aspect_not_found`] (aspect
/// undeclared), [`ApiError::bad_request`] when a value bound does not parse as a
/// decimal, and [`ApiError::internal`] on a read failure.
pub async fn storage_value_range_json(State(state): State<AppState>, Path(aspect): Path<String>, SelectorQuery(params, selector): SelectorQuery<ValuePointsParams>) -> Result<Json<StoredRangeResponse>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	let limits = state.read_limits();
	let budget = state.memory_budget().clone();
	drop(state);
	let lo = parse_value_bound("lo", &params.lo)?;
	let hi = parse_value_bound("hi", &params.hi)?;
	let schema = store.schema_for(&aspect).await.map_err(|err| ApiError::internal(err.to_string()))?;
	let Some(schema) = schema else {
		return Err(ApiError::aspect_not_found(format!("aspect `{aspect}` has no declared schema in the segment store")));
	};
	let target = resolve_target(&store, &aspect, &selector).await?;
	// read_value_range_of returns non-optional BigDecimal values; wrap them into
	// Option for the cursor functions (which share the same fingerprinting logic
	// as the time-range read that uses Option<BigDecimal>).
	let (raw_timestamps, raw_values) = read_limits::within_deadline(&limits, async {
		match target.series {
			Some(series) => store.read_value_range_of(&aspect, series, &lo, &hi).instrument(tracing::info_span!("storage.value_range.read", %aspect, %lo, %hi, format = "json")).await,
			None => Ok((Vec::new(), Vec::new())),
		}
		.map_err(|err| error::classify_read(&err))
	})
	.await?;
	let _mem_guard = reserve_read_memory(&budget, raw_timestamps.len())?;
	drop(store);
	// Convert the raw non-optional values to Option<BigDecimal> so cursor functions
	// share the same type as the time-range read.
	let timestamps = raw_timestamps;
	let values: Vec<Option<BigDecimal>> = raw_values.into_iter().map(Some).collect();
	let total = timestamps.len();
	limits.check_rows(total, "this value-range read", Some("limit"))?;
	// Cursor v1: decode and verify staleness when present; resolve offset/limit/page.
	let cursor_offset: Option<usize> = match params.cursor.as_deref() {
		Some(c) => Some(decode_cursor_v1(c, &selector, &timestamps, &values)?),
		None => None,
	};
	let (offset, page_size, page) = resolve_pagination_with_cursor(params.offset, params.limit, params.take, params.page, cursor_offset, &limits)?;
	let points: Vec<StoredPoint> = tracing::info_span!("storage.value_range.serialize", total, offset).in_scope(|| timestamps.iter().zip(values.iter()).skip(offset).take(page_size).map(|(timestamp, value)| StoredPoint { timestamp: *timestamp, value: value.as_ref().map(std::string::ToString::to_string) }).collect());
	let total_response = cursor_offset.is_none().then_some(total);
	let next_cursor = encode_cursor_v1(&selector, &timestamps, &values, offset + points.len(), total);
	Ok(Json(StoredRangeResponse { aspect, tags: target.tags, time_unit: schema.timestamp_unit.name(), total: total_response, count: points.len(), offset, limit: Some(page_size), page, next_cursor, points }))
}

/// Query parameters for the single-instant point lookup: the instant `t` to read
/// (an epoch integer in the aspect's declared `TimeUnit`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointParams {
	/// The instant to look up (epoch integer in the aspect's declared unit).
	pub t: i64,
}

/// Response body for `GET /api/v1/storage/{aspect}/at` — a single-instant point
/// lookup against the stored segments.
#[derive(Debug, Clone, Serialize)]
pub struct StoredPointResponse {
	/// The aspect read.
	pub aspect: String,
	/// The tags of the series read (TAG-10): `{}` for the untagged series 0, `null` when
	/// the `tag.*` selector matched no series.
	pub tags: SeriesTags,
	/// The aspect's declared timestamp unit token (e.g. `"seconds"`), so a consumer
	/// can interpret the integer timestamp.
	pub time_unit: &'static str,
	/// The instant queried (echoed back, epoch integer in the declared unit).
	pub timestamp: i64,
	/// The present value at `timestamp` as lossless decimal text, or `null` when no
	/// present row carries it (no row at the instant, or the row(s) there are null).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub value: Option<String>,
	/// Whether a present value was found at the instant — `false` distinguishes a
	/// genuine miss from a present-but-serialization-omitted `value`.
	pub found: bool,
}

/// Handle `GET /api/v1/storage/{aspect}/at?t=<epoch>`.
///
/// The single-instant counterpart of the range reads (roadmap Phase 4.6
/// read-planner): returns the present value of `aspect` at exactly timestamp `t`,
/// or a `found: false` miss. The store prunes the segment index to the files whose
/// span covers `t`, opens only those, and resolves the instant with each segment's
/// persisted order signal — a `time_sorted` segment binary-searches, an
/// out-of-order one linear-scans (see
/// [`SegmentStore::read_point`](weftdb::SegmentStore::read_point)). Values are
/// lossless decimal text (no float round-trip — hard constraint #4).
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached,
/// [`ApiError::aspect_not_found`] when the aspect is undeclared (its timestamp unit is
/// unknown), a `504 query_timeout` when the lookup outlasts `WEFT_READ_TIMEOUT_SECS`,
/// and [`ApiError::internal`] on a read failure.
pub async fn storage_point(State(state): State<AppState>, Path(aspect): Path<String>, SelectorQuery(params, selector): SelectorQuery<PointParams>) -> Result<Json<StoredPointResponse>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	let limits = state.read_limits();
	let budget = state.memory_budget().clone();
	drop(state);
	let schema = require_schema(&store, &aspect).await?;
	let target = resolve_target(&store, &aspect, &selector).await?;
	let value = read_limits::within_deadline(&limits, async {
		match target.series {
			Some(series) => store.read_point_of(&aspect, series, params.t).instrument(tracing::info_span!("storage.point.read", %aspect, t = params.t, format = "json")).await,
			None => Ok(None),
		}
		.map_err(|err| error::classify_read(&err))
	})
	.await?;
	let _mem_guard = reserve_read_memory(&budget, 1)?;
	drop(store);
	let body = tracing::info_span!("storage.point.serialize", format = "json").in_scope(|| {
		let found = value.is_some();
		StoredPointResponse { aspect, tags: target.tags, time_unit: schema.timestamp_unit.name(), timestamp: params.t, value: value.map(|v| v.to_string()), found }
	});
	Ok(Json(body))
}

/// Query parameters for the batch point lookup: a comma-separated list of instants.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MultiPointParams {
	/// Comma-separated epoch integers in the aspect's declared unit (e.g. `1000,2000,3000`).
	pub t: String,
}

/// One instant's result in a [`StoredPointsResponse`], echoed in the query order.
#[derive(Debug, Clone, Serialize)]
pub struct StoredPointEntry {
	/// The instant queried (epoch integer in the declared unit).
	pub timestamp: i64,
	/// The present value as lossless decimal text, or omitted on a miss.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub value: Option<String>,
	/// Whether a present value was found at the instant.
	pub found: bool,
}

/// Response body for `GET /api/v1/storage/{aspect}/at-multi` — a batch point lookup, one
/// entry per queried instant in query order.
#[derive(Debug, Clone, Serialize)]
pub struct StoredPointsResponse {
	/// The aspect read.
	pub aspect: String,
	/// The tags of the series read (TAG-10): `{}` for the untagged series 0, `null` when
	/// the `tag.*` selector matched no series.
	pub tags: SeriesTags,
	/// The aspect's declared timestamp unit token (e.g. `"seconds"`).
	pub time_unit: &'static str,
	/// One result per queried instant, aligned to the `t` list.
	pub points: Vec<StoredPointEntry>,
}

/// Handle `GET /api/v1/storage/{aspect}/at-multi?t=<epoch>,<epoch>,…`.
///
/// The batch counterpart of [`storage_point`] (roadmap Phase 4/6): resolves many instants in
/// one pass through [`SegmentStore::read_points`](weftdb::SegmentStore::read_points), which
/// prunes the index once by the batch's whole span and decodes each surviving segment's
/// timestamp column once for the whole batch. Results are returned in the query order (an
/// instant may repeat). Values are lossless decimal text.
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached, [`ApiError::aspect_not_found`] when
/// the aspect is undeclared, [`ApiError::bad_request`] when the `t` list has a non-integer
/// entry, a `422 result_too_large` naming the limit when the list names more instants than
/// `WEFT_MAX_AT_MULTI_INSTANTS` (refused before a segment is opened), a `504 query_timeout`
/// when the batch outlasts `WEFT_READ_TIMEOUT_SECS`, and [`ApiError::internal`] on a read failure.
pub async fn storage_points(State(state): State<AppState>, Path(aspect): Path<String>, SelectorQuery(params, selector): SelectorQuery<MultiPointParams>) -> Result<Json<StoredPointsResponse>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	let limits = state.read_limits();
	let budget = state.memory_budget().clone();
	drop(state);
	let schema = require_schema(&store, &aspect).await?;
	// Parse the comma-separated instants; a non-integer (or otherwise malformed) entry is a 400.
	let ts: Vec<i64> = params.t.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::parse::<i64>).collect::<Result<_, _>>().map_err(|e| ApiError::bad_request(format!("invalid `t` list {:?}: {e}", params.t)))?;
	// The batch is the read: over the cap it is refused before a single segment opens.
	limits.check_at_multi_instants(ts.len())?;
	let target = resolve_target(&store, &aspect, &selector).await?;
	let values = read_limits::within_deadline(&limits, async {
		match target.series {
			Some(series) => store.read_points_of(&aspect, series, &ts).instrument(tracing::info_span!("storage.points.read", %aspect, count = ts.len(), format = "json")).await,
			None => Ok(vec![None; ts.len()]),
		}
		.map_err(|err| error::classify_read(&err))
	})
	.await?;
	let _mem_guard = reserve_read_memory(&budget, ts.len())?;
	drop(store);
	let body = tracing::info_span!("storage.points.serialize", count = ts.len(), format = "json").in_scope(|| {
		let points = ts.iter().zip(values).map(|(&timestamp, v)| StoredPointEntry { timestamp, found: v.is_some(), value: v.map(|v| v.to_string()) }).collect();
		StoredPointsResponse { aspect, tags: target.tags, time_unit: schema.timestamp_unit.name(), points }
	});
	Ok(Json(body))
}

/// One declared aspect's identity in the [`AspectListResponse`].
#[derive(Debug, Clone, Serialize)]
pub struct AspectInfo {
	/// The aspect name (unique within the store's `(database, subject)` scope).
	pub name: String,
	/// The declared physical encoding token (e.g. `"f64"`, `"scaled_i64"`).
	pub physical_type: &'static str,
	/// The declared fractional-decimal-digit scale, present only for the
	/// fixed-point encodings (`scaled_i64`, `scaled_i128`) — the read-back of
	/// a declaration carries the scale it was declared with (FRE-7b), so a
	/// client can reconstruct the declared schema from this shape alone.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub scale: Option<u8>,
	/// The declared per-value error tolerance (decimal text — `"0"` for an exact
	/// encoding).
	pub value_tolerance: String,
	/// The declared timestamp unit token (e.g. `"seconds"`, `"millis"`).
	pub timestamp_unit: &'static str,
	/// The declared upsert keys (roadmap Phase 4.6): `"timestamp"` first, then the tag
	/// keys every row's tags must fall inside. Absent when the aspect declares none, whose
	/// identity is the timestamp and the full tag set. Carried by the schema endpoint and
	/// the declare response; the aspect list leaves it out.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub upsert_keys: Option<Vec<String>>,
}

impl AspectInfo {
	/// The read-back DTO for one aspect's declared schema: every field the
	/// declaration fixed, scale included (FRE-7b schema read-back).
	#[must_use]
	pub fn declared(name: String, schema: &weft_physical_type::AspectSchema) -> Self {
		Self { name, physical_type: schema.value.name(), scale: schema.value.scale(), value_tolerance: schema.value_tolerance.to_string(), timestamp_unit: schema.timestamp_unit.name(), upsert_keys: None }
	}

	/// This read-back with the aspect's declared upsert keys, in their wire form.
	#[must_use]
	pub fn with_upsert_keys(mut self, upsert_keys: Option<&weftdb::UpsertKeys>) -> Self {
		self.upsert_keys = upsert_keys.map(weftdb::UpsertKeys::to_wire);
		self
	}
}

/// Response body for `GET /api/v1/storage/aspects`.
#[derive(Debug, Clone, Serialize)]
pub struct AspectListResponse {
	/// The declared aspects, in store order.
	pub aspects: Vec<AspectInfo>,
}

/// Response body for `GET /api/v1/storage/{aspect}/stats` — the materialized
/// segment-set rollup, including the north-star storage cost in bytes per point.
#[derive(Debug, Clone, Serialize)]
pub struct AspectStatsResponse {
	/// The aspect this rollup describes.
	pub aspect: String,
	/// Number of sealed segments.
	pub segment_count: usize,
	/// Total rows (present and null) across every segment.
	pub total_rows: u64,
	/// Total null rows across every segment.
	pub total_nulls: u64,
	/// Total realized on-disk bytes across every `.weftseg` frame.
	pub total_bytes: u64,
	/// The north-star cost term: total framed bytes over total rows (0 when empty).
	pub bytes_per_point: f64,
	/// The number of sealed segments whose timestamps are not monotonic
	/// non-decreasing — an order-health signal (a growing count predicts rising
	/// read-scan cost, since an out-of-order segment cannot be binary-searched). Zero
	/// when every segment admits ordered access.
	pub unsorted_segments: usize,
	/// The number of sealed segments whose time window overlaps at least one other
	/// segment's — the *cross-segment* order-health signal (roadmap Phase 4.6),
	/// distinct from `unsorted_segments` (intra-segment disorder). Non-zero means late
	/// data re-entered an already-covered window; these are the cross-segment
	/// reconciliation candidates. Computed by an index scan (not the O(1) rollup).
	pub overlapping_segments: usize,
	/// Inclusive `[min, max]` timestamp span, or `null` when the aspect holds no
	/// non-empty segment.
	pub time_range: Option<[i64; 2]>,
	/// Inclusive `[min, max]` value span as decimal text, or `null` when the aspect
	/// holds no value-bearing segment.
	pub value_range: Option<[String; 2]>,
}

/// Response body for `GET /api/v1/storage/stats` — the store-wide aggregate.
#[derive(Debug, Clone, Serialize)]
pub struct StoreStatsResponse {
	/// Number of aspects with a materialized rollup.
	pub aspect_count: usize,
	/// Total sealed segments across every aspect.
	pub segment_count: usize,
	/// Total rows (present and null) across every aspect.
	pub total_rows: u64,
	/// Total null rows across every aspect.
	pub total_nulls: u64,
	/// Total realized on-disk bytes across every aspect's `.weftseg` frames.
	pub total_bytes: u64,
	/// The store-wide north-star cost term: total framed bytes over total rows.
	pub bytes_per_point: f64,
	/// Total out-of-order segments across every aspect — the store-wide order-health
	/// signal (0 when every sealed segment admits ordered access).
	pub unsorted_segments: usize,
	/// Total segments across every aspect whose time window overlaps another segment
	/// in the same aspect — the store-wide *cross-segment* order-health signal (roadmap
	/// Phase 4.6). Computed by an index scan per aspect (not the O(1) rollup).
	pub overlapping_segments: usize,
	/// Inclusive `[min, max]` timestamp span across the union of aspects, or `null`.
	pub time_range: Option<[i64; 2]>,
}

/// One registered database in the [`CatalogResponse`]: its name and the subjects
/// registered under it.
#[derive(Debug, Clone, Serialize)]
pub struct CatalogDatabase {
	/// The database name.
	pub name: String,
	/// The subjects registered under this database, in name order.
	pub subjects: Vec<String>,
}

/// Response body for `GET /api/v1/storage/catalog` — the control-plane hierarchy
/// the configured store sits in.
#[derive(Debug, Clone, Serialize)]
pub struct CatalogResponse {
	/// The database namespace this server's store is **scoped** to (its declares /
	/// seals / reads all happen here).
	pub database: String,
	/// The subject namespace this server's store is scoped to.
	pub subject: String,
	/// Every database registered in the store's `catalog.db`, each with its
	/// subjects — the full hierarchy a root holds, not just the active scope.
	pub databases: Vec<CatalogDatabase>,
}

/// Collect the registered `(database, subject)` hierarchy from a store's registry.
/// Kept as a free async fn taking `&SegmentStore` so the handler can drop the store
/// handle before building its response.
async fn collect_catalog(store: &weftdb::SegmentStore) -> anyhow::Result<Vec<CatalogDatabase>> {
	let database_names = store.registry().list_databases().await?;
	let mut databases = Vec::with_capacity(database_names.len());
	for name in database_names {
		let subjects = store.registry().list_subjects(&name).await?;
		databases.push(CatalogDatabase { name, subjects });
	}
	Ok(databases)
}

/// Handle `GET /api/v1/storage/catalog`: report the database/subject scope the
/// configured store is bound to, plus the full registered DB/subject hierarchy.
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached, or
/// [`ApiError::internal`] on a control-plane read failure.
pub async fn storage_catalog(State(state): State<AppState>) -> Result<Json<CatalogResponse>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	drop(state);
	let scope_database = store.database().to_string();
	let scope_subject = store.subject().to_string();
	let result = collect_catalog(&store).await;
	drop(store);
	let databases = result.map_err(|err| ApiError::internal(err.to_string()))?;
	Ok(Json(CatalogResponse { database: scope_database, subject: scope_subject, databases }))
}

/// Collect the declared aspects and their schemas into the response DTO. Kept as a
/// free async fn taking `&SegmentStore` so the handler can drop the store handle
/// before building its response.
async fn collect_aspects(store: &weftdb::SegmentStore) -> anyhow::Result<Vec<AspectInfo>> {
	let names = store.list_declared_aspects().await?;
	let mut aspects = Vec::with_capacity(names.len());
	for name in names {
		if let Some(schema) = store.schema_for(&name).await? {
			aspects.push(AspectInfo::declared(name, &schema));
		}
	}
	Ok(aspects)
}

/// Handle `GET /api/v1/storage/aspects`: list the store's declared aspects and the
/// physical encoding / timestamp unit each was declared under.
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached, or
/// [`ApiError::internal`] on a control-plane read failure.
pub async fn storage_aspects(State(state): State<AppState>) -> Result<Json<AspectListResponse>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	drop(state);
	let result = collect_aspects(&store).await;
	drop(store);
	let aspects = result.map_err(|err| ApiError::internal(err.to_string()))?;
	Ok(Json(AspectListResponse { aspects }))
}

/// Response body for `GET /api/v1/storage/{aspect}/schema` — a single aspect's
/// declared schema (the read counterpart of the `POST …/aspects` declaration).
#[derive(Debug, Clone, Serialize)]
pub struct AspectSchemaResponse {
	/// The declared aspect and its physical encoding / tolerance / timestamp unit.
	pub aspect: AspectInfo,
}

/// Handle `GET /api/v1/storage/{aspect}/schema`: return one aspect's declared
/// schema, the single-aspect read counterpart of `GET …/aspects` (which lists all)
/// and of the `POST …/aspects` declaration.
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached,
/// [`ApiError::aspect_not_found`] when the aspect is undeclared, and
/// [`ApiError::internal`] on a control-plane read failure.
pub async fn storage_aspect_schema(State(state): State<AppState>, Path(aspect): Path<String>) -> Result<Json<AspectSchemaResponse>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	drop(state);
	let result = store.schema_for(&aspect).await;
	let keys = store.upsert_keys(&aspect).await;
	drop(store);
	let schema = result.map_err(|err| ApiError::internal(err.to_string()))?;
	let Some(schema) = schema else {
		return Err(ApiError::aspect_not_found(format!("aspect `{aspect}` has no declared schema in the segment store")));
	};
	let keys = keys.map_err(|err| ApiError::internal(err.to_string()))?;
	let aspect = AspectInfo::declared(aspect, &schema).with_upsert_keys(keys.as_ref());
	Ok(Json(AspectSchemaResponse { aspect }))
}

/// Handle `GET /api/v1/storage/{aspect}/stats`.
///
/// Returns the aspect's materialized segment-set rollup, including the north-star
/// bytes/point. An aspect with no sealed segments reports the empty rollup (all
/// zeros), not an error.
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached, or
/// [`ApiError::internal`] on a control-plane read failure.
pub async fn storage_aspect_stats(State(state): State<AppState>, Path(aspect): Path<String>) -> Result<Json<AspectStatsResponse>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	drop(state);
	// The O(1) rollup carries every field except the cross-segment overlap count,
	// which has no incremental fold — a second, index-scanning `aspect_stats` supplies
	// it (this is an operator stats endpoint, not the measurement hot path).
	let meta_result = store.aspect_metadata(&aspect).await;
	let overlap_result = store.aspect_stats(&aspect).await;
	drop(store);
	let meta = meta_result.map_err(|err| ApiError::internal(err.to_string()))?;
	let overlapping_segments = overlap_result.map_err(|err| ApiError::internal(err.to_string()))?.overlapping_segments;
	// Read the borrowing accessor and the Copy fields before moving `value_range` out.
	let bytes_per_point = meta.bytes_per_point();
	let time_range = meta.time_range.map(Into::into);
	let value_range = meta.value_range.map(|(lo, hi)| [lo.to_string(), hi.to_string()]);
	Ok(Json(AspectStatsResponse { aspect, segment_count: meta.segment_count, total_rows: meta.total_rows, total_nulls: meta.total_nulls, total_bytes: meta.total_bytes, bytes_per_point, unsorted_segments: meta.unsorted_segments, overlapping_segments, time_range, value_range }))
}

/// Handle `GET /api/v1/storage/stats`: the store-wide aggregate over every aspect's
/// rollup — the subject-wide north-star bytes/point.
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached, or
/// [`ApiError::internal`] on a control-plane read failure.
pub async fn storage_stats(State(state): State<AppState>) -> Result<Json<StoreStatsResponse>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	drop(state);
	// The O(1) rollup carries every field except the cross-segment overlap total,
	// which has no incremental fold — a separate index-scanning aggregate supplies it.
	let result = store.store_stats().await;
	let overlap_result = store.store_overlapping_segments().await;
	drop(store);
	let summary = result.map_err(|err| ApiError::internal(err.to_string()))?;
	let overlapping_segments = overlap_result.map_err(|err| ApiError::internal(err.to_string()))?;
	let bytes_per_point = summary.bytes_per_point();
	let time_range = summary.time_range.map(Into::into);
	Ok(Json(StoreStatsResponse { aspect_count: summary.aspect_count, segment_count: summary.segment_count, total_rows: summary.total_rows, total_nulls: summary.total_nulls, total_bytes: summary.total_bytes, bytes_per_point, unsorted_segments: summary.unsorted_segments, overlapping_segments, time_range }))
}

/// Response body for `GET /api/v1/storage/headroom` (ROB-17): the filesystem holding
/// the store and the margin the disk guard leaves on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct HeadroomResponse {
	/// The filesystem's size in bytes.
	pub total_bytes: u64,
	/// The bytes an unprivileged writer can still use.
	pub available_bytes: u64,
	/// The reserve every ingest or seal must leave (`WEFT_DISK_RESERVE_BYTES`; `0`: the
	/// guard is off).
	pub reserve_bytes: u64,
	/// What a write may still take before the guard refuses it.
	pub writable_bytes: u64,
	/// Whether the guard refuses every write now (`507 insufficient_storage`).
	pub refusing: bool,
}

impl From<weftdb::Headroom> for HeadroomResponse {
	fn from(headroom: weftdb::Headroom) -> Self {
		Self { total_bytes: headroom.total_bytes, available_bytes: headroom.available_bytes, reserve_bytes: headroom.reserve_bytes, writable_bytes: headroom.writable_bytes, refusing: headroom.refusing() }
	}
}

/// Response body for `GET /api/v1/storage/{aspect}/series` — the resolved series id and its tags.
#[derive(Debug, Clone, Serialize)]
pub struct SeriesResolveResponse {
	/// The resolved series id, or `null` when the selector matched no series.
	pub series_id: Option<u64>,
	/// The aspect name.
	pub aspect: String,
	/// The series' tags: `{}` for the untagged series, `{key: value}` for a tagged one,
	/// and `null` when the selector matched no series.
	pub tags: SeriesTags,
}

/// Handle `GET /api/v1/storage/{aspect}/series`: resolve the tag selector to one series
/// (TAG-8) and return its id plus tags (TAG-10).
///
/// The query parameters use the same `tag.<key>=value` and `tag_match` syntax every other
/// stored read route uses (reusing [`SelectorQuery`]). When the selector matches no series
/// the response carries `series_id: null` and `tags: null`.
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached,
/// [`ApiError::aspect_not_found`] when the aspect is undeclared,
/// [`ApiError::bad_request`] for an invalid tag key or value, and
/// [`error::Code::AmbiguousSeries`] when two or more series match the selector.
pub async fn storage_resolve_series(State(state): State<AppState>, Path(aspect): Path<String>, SelectorQuery(_empty, selector): SelectorQuery<()>) -> Result<Json<SeriesResolveResponse>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	drop(state);
	// An undeclared aspect resolves to nothing at all: the catalog has no row, and asking it to
	// resolve a selector would answer the untagged series id 0 for a name that was never
	// declared. `schema_for` is the same catalog probe `GET /{aspect}/schema` uses, so the two
	// endpoints agree on what "exists" means.
	if store.schema_for(&aspect).await.map_err(|err| ApiError::internal(err.to_string()))?.is_none() {
		return Err(ApiError::aspect_not_found(format!("aspect `{aspect}` has no declared schema in the segment store")));
	}
	let target = resolve_target(&store, &aspect, &selector).await?;
	drop(store);
	Ok(Json(SeriesResolveResponse { series_id: target.series.map(|id| id.0), aspect, tags: target.tags }))
}

/// Handle `GET /api/v1/storage/headroom` (ROB-17): the store's free-space margin.
///
/// These are the numbers the disk guard decides on. `503 unconfigured` without a store;
/// a `500` on a platform that cannot describe the filesystem.
///
/// # Errors
///
/// As above.
pub async fn storage_headroom(State(state): State<AppState>) -> Result<Json<HeadroomResponse>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	drop(state);
	let headroom = tokio::task::spawn_blocking(move || store.headroom()).await.map_err(|err| ApiError::internal(err.to_string()))?;
	headroom.map(|headroom| Json(headroom.into())).ok_or_else(|| ApiError::internal("this platform cannot describe the store's filesystem"))
}

/// Query parameters for the stored-range downsample.
///
/// The `[start, end]` window is inclusive and expressed as integer epochs **in the
/// aspect's declared `TimeUnit`** (as every other stored-range read here), while the
/// resolution and aggregation list use the same tokens the compute downsample
/// endpoint accepts.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageDownsampleParams {
	/// Inclusive window start (epoch integer in the aspect's declared unit).
	/// Defaults to the whole stored history when omitted.
	#[serde(default)]
	pub start: Option<i64>,
	/// Inclusive window end (epoch integer in the aspect's declared unit).
	/// Defaults to the whole stored history when omitted.
	#[serde(default)]
	pub end: Option<i64>,
	/// Resolution token (`seconds`..`years`) or bucket width (`5s`, `15m`); defaults to minutes.
	#[serde(default)]
	pub resolution: Option<String>,
	/// Comma-separated reductions (e.g. `min,max,sketch_p99`); defaults to `min,max,avg`.
	#[serde(default)]
	pub agg: Option<String>,
	/// Gap fill method (`null`, `prev`, `linear`, `quadratic`, `cubic` or a constant): every
	/// grid step between the bounds is emitted, the empty ones with `count == 0`. Without
	/// bounds the grid runs from the first stored bucket to the last.
	#[serde(default)]
	pub fill: Option<String>,
}

/// Reduce an aspect's **stored** segments over `[start, end]` into grid-aligned
/// buckets, shared by this endpoint's four output formats.
///
/// This is the bounded-memory path: [`weftdb::SegmentStore::downsample_range`]
/// prunes the segment index by time and folds each surviving segment into its own
/// mergeable `PartialReduction`, so only one segment's rows are ever resident and a
/// range far larger than RAM still reduces — and with a `sketch_p*` reduction the
/// per-bucket state is bounded too. An omitted bound spans the whole stored history.
///
/// The grid itself is capped (ROB-12): more than `WEFT_MAX_DOWNSAMPLE_BUCKETS` buckets is a
/// `422 result_too_large` naming the limit — refused from the request's own bounds when it
/// names both, and from the grid actually produced otherwise, since a window naming no bounds
/// is as wide as the stored history. The read is also the one a `WEFT_READ_TIMEOUT_SECS` wait
/// answers `504 query_timeout` for.
///
/// Traced as `downsample.range` so a `RUST_LOG`/OTLP run attributes the stored
/// reduction apart from the compute endpoints' `downsample.reduce`.
pub(crate) async fn storage_downsample_inner(state: AppState, aspect: &str, params: &StorageDownsampleParams, selector: &weftdb::SeriesSelector) -> Result<crate::downsample::DownsampleResponse, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	let limits = state.read_limits();
	let budget = state.memory_budget().clone();
	let max_fill_buckets = state.interpolate_config().max_output_points();
	drop(state);
	let width = crate::downsample::parse_width_token(params.resolution.as_deref())?;
	let aggregations = crate::downsample::parse_aggregations(params.agg.as_deref())?;
	let method = crate::downsample::parse_fill(params.fill.as_deref())?;
	// An undeclared aspect is a 404 before any read work, matching the sibling reads.
	let schema = require_schema(&store, aspect).await?;
	// A bound that cannot be placed in time at the aspect's unit is the same `422` the
	// fill path already returns for it.
	let bound_nanos = |epoch: i64| schema.timestamp_unit.to_nanos(epoch).ok_or_else(|| ApiError::new(error::Code::ValueNotRepresentable, format!("the bound {epoch} cannot be placed in time at the aspect's timestamp unit")));
	// An omitted bound means "all of stored history" — the index prune is inclusive,
	// so the saturating bounds simply select every segment.
	let start = params.start.unwrap_or(i64::MIN);
	let end = params.end.unwrap_or(i64::MAX);
	if end < start {
		return Err(ApiError::bad_request(format!("`end` ({end}) must not be before `start` ({start})")));
	}
	// A request that names both bounds states its own grid, so an impossible one is
	// refused before any segment is opened (ROB-12). A request that names neither is
	// not refusals on a number it never gave: its grid is checked on the count the
	// reduction actually produces, below.
	// A request that names both bounds states its own grid, so an impossible one is
	// refused before any segment is opened (ROB-12), and that same number is what the
	// container memory budget reserves against (ROB-14 cut 2): the guard is taken
	// before the read and held until the response is handed back, so the buckets are
	// accounted while they are built and while they are serialized. A request that
	// names neither bound is not refused on a number it never gave: its grid is
	// checked, and reserved, on the count the reduction actually produces, below.
	let mem_guard = if let (Some(start), Some(end)) = (params.start, params.end) {
		let grid = read_limits::grid_buckets(i128::from(bound_nanos(start)?), i128::from(bound_nanos(end)?), width.step_nanos());
		limits.check_downsample_buckets(grid)?;
		reserve_read_memory(&budget, usize::try_from(grid).unwrap_or(usize::MAX))?
	} else {
		None
	};

	let target = resolve_target(&store, aspect, selector).await?;
	let span = tracing::info_span!("downsample.range", %aspect, start, end, resolution = %width, buckets = tracing::field::Empty);
	let mut buckets = read_limits::within_deadline(&limits, async {
		match target.series {
			Some(series) => store.downsample_range_width_of(aspect, series, start, end, width, &aggregations).instrument(span.clone()).await,
			None => Ok(Vec::new()),
		}
		.map_err(|err| error::classify_read(&err))
	})
	.await?;
	drop(store);
	// A selector that matched no series reads empty: no fill grid is synthesised for it.
	if let (Some(method), Some(_)) = (&method, target.series) {
		// The fill bounds are the window's, as instants; an omitted bound is the stored data's.
		let instant = |epoch: Option<i64>| epoch.map(|e| bound_nanos(e).map(chrono::DateTime::from_timestamp_nanos)).transpose();
		buckets = crate::downsample::apply_fill(&buckets, width, instant(params.start)?, instant(params.end)?, method, max_fill_buckets)?;
	}
	let mut response = crate::downsample::buckets_to_response(buckets, width, &aggregations)?;
	response.fill = method.is_some().then(|| params.fill.as_deref().unwrap_or_default().trim().to_string());
	response.tags = Some(target.tags);
	span.record("buckets", response.buckets);
	// The grid that was actually produced, which is what an unbounded window's cap has
	// to go on — and the last chance to refuse before the buckets are serialized.
	limits.check_downsample_buckets(u128::try_from(response.buckets).unwrap_or(u128::MAX))?;
	let _mem_guard = mem_guard.map_or_else(|| reserve_read_memory(&budget, response.buckets), |guard| Ok(Some(guard)))?;
	Ok(response)
}

/// Handle `GET|POST /api/v1/storage/{aspect}/downsample?start&end&resolution&agg`.
///
/// The stored-data counterpart of `POST /api/v1/downsample`: where that endpoint
/// reduces a series the caller supplies in the request body, this one reduces the
/// aspect's **persisted** `.weftseg` segments in place — the surface that puts the
/// bounded-memory cross-segment reduction (including the mergeable `sketch_p*`
/// percentiles) in front of a client without the client first fetching the range.
/// Registered on both verbs: it is a read (hence `GET`, as every sibling stored
/// read) that the roadmap named as a `POST`; it takes no body either way.
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached, [`ApiError::aspect_not_found`]
/// for an undeclared aspect, [`ApiError::bad_request`] for an unknown
/// resolution/aggregation token or an inverted window, and [`ApiError::internal`]
/// on a read or reduction failure.
pub async fn storage_downsample(State(state): State<AppState>, Path(aspect): Path<String>, SelectorQuery(params, selector): SelectorQuery<StorageDownsampleParams>) -> Result<Json<crate::downsample::DownsampleResponse>, ApiError> {
	Ok(Json(storage_downsample_inner(state, &aspect, &params, &selector).await?))
}

/// Handle `GET|POST /api/v1/storage/{aspect}/downsample.csv`: the CSV-output
/// sibling of [`storage_downsample`], serving the identical reduction as a
/// `timestamp,count,<agg>…` document.
///
/// # Errors
///
/// As [`storage_downsample`].
pub async fn storage_downsample_csv(State(state): State<AppState>, Path(aspect): Path<String>, SelectorQuery(params, selector): SelectorQuery<StorageDownsampleParams>) -> Result<Response, ApiError> {
	let response = storage_downsample_inner(state, &aspect, &params, &selector).await?;
	Ok(crate::downsample::downsample_response_to_csv(&response))
}

/// Handle `GET|POST /api/v1/storage/{aspect}/downsample.arrow`: the Arrow-IPC-output
/// sibling of [`storage_downsample`], serving the identical reduction as a
/// self-describing reduction-table batch.
///
/// # Errors
///
/// As [`storage_downsample`], plus [`ApiError::internal`] on an Arrow-encoding
/// failure.
pub async fn storage_downsample_arrow(State(state): State<AppState>, Path(aspect): Path<String>, SelectorQuery(params, selector): SelectorQuery<StorageDownsampleParams>) -> Result<Response, ApiError> {
	let response = storage_downsample_inner(state, &aspect, &params, &selector).await?;
	crate::downsample::downsample_response_to_arrow(&response)
}

/// Handle `GET|POST /api/v1/storage/{aspect}/downsample.parquet`: the Parquet-output
/// sibling of [`storage_downsample`].
///
/// # Errors
///
/// As [`storage_downsample`], plus [`ApiError::internal`] on a Parquet-encoding
/// failure.
pub async fn storage_downsample_parquet(State(state): State<AppState>, Path(aspect): Path<String>, SelectorQuery(params, selector): SelectorQuery<StorageDownsampleParams>) -> Result<Response, ApiError> {
	let response = storage_downsample_inner(state, &aspect, &params, &selector).await?;
	crate::downsample::downsample_response_to_parquet(&response)
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use axum::{
		body::Body, http::{Request, StatusCode}
	};
	use bigdecimal::BigDecimal;
	use tempfile::TempDir;
	use tower::ServiceExt;
	use weft_arrow::{read_ipc_stream, record_batches_to_columns};
	use weft_physical_type::{AspectSchema, PhysicalType, TimeUnit};
	use weftdb::SegmentStore;

	use super::{decode_cursor_v1, encode_cursor_v1, hash_selector};
	use crate::{app_with_state, memory_budget::MemoryBudget, test_support::*, AppState};

	/// Open a store under `dir`, declare `price` (F64, seconds), seal one batch, and
	/// hand back the ready store. The significant-`Drop` `SegmentStore` lives only
	/// until the tail `Arc::new` here, so it never trips the drop-tightening lint in
	/// the caller.
	async fn sealed_price_store(dir: &TempDir) -> Arc<SegmentStore> {
		let store = SegmentStore::open(dir.path()).await.expect("opens store");
		store.declare("price", &AspectSchema::new(PhysicalType::F64, bd("0"), TimeUnit::Seconds)).await.expect("declares aspect");
		store.seal_declared("price", &[100_i64, 110, 120, 130, 140], &[bd("1.5"), bd("2.5"), bd("3.5"), bd("4.5"), bd("5.5")]).await.expect("seals");
		Arc::new(store)
	}

	/// Build a router whose state carries a fresh segment store with one declared,
	/// sealed aspect (`price`, F64, seconds), returning the temp dir so it outlives
	/// the test.
	async fn router_with_sealed_price() -> (TempDir, axum::Router) {
		let dir = TempDir::new().expect("temp dir");
		let store = sealed_price_store(&dir).await;
		(dir, app_with_state(AppState::new().with_store(store)))
	}

	#[tokio::test]
	async fn time_range_streams_arrow_ipc_bytes() {
		let (_dir, router) = router_with_sealed_price().await;
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/price/range?start=110&end=130").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::OK);
		assert_eq!(response.headers().get("content-type").unwrap(), "application/vnd.apache.arrow.stream");

		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let batches = read_ipc_stream(&bytes).expect("reads stream");
		let (ts, vs) = record_batches_to_columns(&batches).expect("reads back columns");
		assert_eq!(ts, vec![110, 120, 130]);
		assert_eq!(vs, vec![Some(bd("2.5")), Some(bd("3.5")), Some(bd("4.5"))]);
	}

	#[tokio::test]
	async fn value_range_streams_only_in_band_rows() {
		let (_dir, router) = router_with_sealed_price().await;
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/price/value-range?lo=2.5&hi=4.5").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::OK);
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let batches = read_ipc_stream(&bytes).expect("reads stream");
		let (_ts, vs) = record_batches_to_columns(&batches).expect("reads back columns");
		assert_eq!(vs, vec![Some(bd("2.5")), Some(bd("3.5")), Some(bd("4.5"))]);
	}

	#[tokio::test]
	async fn point_lookup_returns_the_value_at_an_exact_instant() {
		let (_dir, router) = router_with_sealed_price().await;
		// A hit at a stored grid point.
		let (status, body) = get_json(router, "/api/v1/storage/price/at?t=120").await;
		assert_eq!(status, StatusCode::OK);
		assert_eq!(body["aspect"], "price");
		assert_eq!(body["time_unit"], "seconds");
		assert_eq!(body["timestamp"], 120);
		assert_eq!(body["value"], "3.5");
		assert_eq!(body["found"], true);
	}

	#[tokio::test]
	async fn point_lookup_off_grid_instant_is_a_miss() {
		let (_dir, router) = router_with_sealed_price().await;
		// An instant between stored points: found=false, and value is omitted.
		let (status, body) = get_json(router, "/api/v1/storage/price/at?t=125").await;
		assert_eq!(status, StatusCode::OK);
		assert_eq!(body["found"], false);
		assert_eq!(body["timestamp"], 125);
		assert!(body.get("value").is_none() || body["value"].is_null(), "a miss omits the value: {body}");
	}

	#[tokio::test]
	async fn point_lookup_undeclared_aspect_is_not_found() {
		let (_dir, router) = router_with_sealed_price().await;
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/never_declared/at?t=100").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::NOT_FOUND);
	}

	#[tokio::test]
	async fn point_lookup_without_store_is_unavailable() {
		let router = app_with_state(AppState::new());
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/price/at?t=100").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
	}

	#[tokio::test]
	async fn multi_point_lookup_returns_values_in_query_order() {
		let (_dir, router) = router_with_sealed_price().await;
		// A scrambled batch: hits, an off-grid miss (125), a repeat (120), and out-of-range (500).
		let (status, body) = get_json(router, "/api/v1/storage/price/at-multi?t=120,100,125,120,500,140").await;
		assert_eq!(status, StatusCode::OK);
		assert_eq!(body["aspect"], "price");
		assert_eq!(body["time_unit"], "seconds");
		let points = body["points"].as_array().expect("points array");
		assert_eq!(points.len(), 6);
		assert_eq!(points[0]["timestamp"], 120);
		assert_eq!(points[0]["value"], "3.5");
		assert_eq!(points[0]["found"], true);
		assert_eq!(points[1]["value"], "1.5"); // t=100
		assert_eq!(points[2]["found"], false); // t=125 off-grid
		assert!(points[2].get("value").is_none() || points[2]["value"].is_null());
		assert_eq!(points[3]["value"], "3.5"); // t=120 repeat
		assert_eq!(points[4]["found"], false); // t=500 out of range
		assert_eq!(points[5]["value"], "5.5"); // t=140
	}

	#[tokio::test]
	async fn multi_point_lookup_rejects_a_non_integer_instant() {
		let (_dir, router) = router_with_sealed_price().await;
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/price/at-multi?t=100,abc").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::BAD_REQUEST);
	}

	#[tokio::test]
	async fn time_range_serves_a_parquet_file() {
		use weft_arrow::read_parquet;
		let (_dir, router) = router_with_sealed_price().await;
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/price/range.parquet?start=110&end=130").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::OK);
		assert_eq!(response.headers().get("content-type").unwrap(), "application/vnd.apache.parquet");

		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		assert_eq!(&bytes[..4], b"PAR1");
		let batches = read_parquet(&bytes).expect("reads parquet");
		let (ts, vs) = record_batches_to_columns(&batches).expect("reads back columns");
		assert_eq!(ts, vec![110, 120, 130]);
		assert_eq!(vs, vec![Some(bd("2.5")), Some(bd("3.5")), Some(bd("4.5"))]);
	}

	#[tokio::test]
	async fn value_range_serves_a_parquet_file() {
		use weft_arrow::read_parquet;
		let (_dir, router) = router_with_sealed_price().await;
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/price/value-range.parquet?lo=2.5&hi=4.5").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::OK);
		assert_eq!(response.headers().get("content-type").unwrap(), "application/vnd.apache.parquet");
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let batches = read_parquet(&bytes).expect("reads parquet");
		let (_ts, vs) = record_batches_to_columns(&batches).expect("reads back columns");
		assert_eq!(vs, vec![Some(bd("2.5")), Some(bd("3.5")), Some(bd("4.5"))]);
	}

	#[tokio::test]
	async fn parquet_export_without_store_is_unavailable() {
		let router = app_with_state(AppState::new());
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/price/range.parquet?start=0&end=100").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
	}

	#[tokio::test]
	async fn empty_window_is_a_valid_zero_row_stream() {
		let (_dir, router) = router_with_sealed_price().await;
		// A window past every stored point still streams a valid one-batch stream.
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/price/range?start=1000&end=2000").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::OK);
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let batches = read_ipc_stream(&bytes).expect("reads stream");
		assert_eq!(batches.len(), 1);
		assert_eq!(batches[0].num_rows(), 0);
	}

	#[tokio::test]
	async fn undeclared_aspect_is_not_found() {
		let (_dir, router) = router_with_sealed_price().await;
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/never_declared/range?start=0&end=100").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::NOT_FOUND);
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert!(body["error"].as_str().unwrap().contains("no declared schema"));
	}

	#[tokio::test]
	async fn unparseable_value_bound_is_bad_request() {
		let (_dir, router) = router_with_sealed_price().await;
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/price/value-range?lo=abc&hi=10").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::BAD_REQUEST);
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert!(body["error"].as_str().unwrap().contains("not a decimal"));
	}

	#[tokio::test]
	async fn storage_endpoint_without_store_is_unavailable() {
		// A router with no configured store (the default) answers 503.
		let router = app_with_state(AppState::new());
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/price/range?start=0&end=100").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
	}

	#[tokio::test]
	async fn aspects_lists_the_declared_aspect_with_its_schema() {
		let (_dir, router) = router_with_sealed_price().await;
		let (status, body) = get_json(router, "/api/v1/storage/aspects").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		let aspects = body["aspects"].as_array().unwrap();
		assert_eq!(aspects.len(), 1);
		assert_eq!(aspects[0]["name"], "price");
		assert_eq!(aspects[0]["physical_type"], "f64");
		assert_eq!(aspects[0]["timestamp_unit"], "seconds");
	}

	#[tokio::test]
	async fn aspect_stats_reports_rows_span_and_bytes_per_point() {
		let (_dir, router) = router_with_sealed_price().await;
		let (status, body) = get_json(router, "/api/v1/storage/price/stats").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["aspect"], "price");
		assert!(body["segment_count"].as_u64().unwrap() >= 1);
		assert_eq!(body["total_rows"], 5);
		// Five points were sealed across [100, 140].
		assert_eq!(body["time_range"][0], 100);
		assert_eq!(body["time_range"][1], 140);
		// The north-star cost term is a positive, finite bytes/point.
		let bpp = body["bytes_per_point"].as_f64().unwrap();
		assert!(bpp > 0.0 && bpp.is_finite(), "bytes_per_point = {bpp}");
		// The sole sealed segment is in order, so the order-health signal is clean.
		assert_eq!(body["unsorted_segments"], 0);
	}

	#[tokio::test]
	async fn aspect_stats_reports_unsorted_segments_after_an_out_of_order_seal() {
		let dir = TempDir::new().expect("temp dir");
		let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens store"));
		store.declare("price", &AspectSchema::new(PhysicalType::F64, bd("0"), TimeUnit::Seconds)).await.expect("declares");
		// One ordered segment, then one whose timestamps step backwards.
		store.seal_declared("price", &[0_i64, 10, 20], &[bd("1"), bd("2"), bd("3")]).await.expect("ordered");
		store.seal_declared("price", &[100_i64, 130, 110], &[bd("4"), bd("5"), bd("6")]).await.expect("out of order");
		let router = app_with_state(AppState::new().with_store(Arc::clone(&store)));
		drop(store);
		let (status, body) = get_json(router, "/api/v1/storage/price/stats").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["segment_count"], 2);
		// The seal's rollup fold surfaced the out-of-order segment at the endpoint.
		assert_eq!(body["unsorted_segments"], 1, "body: {body}");
		// The two segments cover disjoint windows, so there is no cross-segment overlap.
		assert_eq!(body["overlapping_segments"], 0, "body: {body}");
	}

	#[tokio::test]
	async fn aspect_stats_reports_cross_segment_overlap() {
		let dir = TempDir::new().expect("temp dir");
		let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens store"));
		store.declare("price", &AspectSchema::new(PhysicalType::F64, bd("0"), TimeUnit::Seconds)).await.expect("declares");
		// Two internally-sorted segments whose time windows overlap ([0,20] and [10,30]).
		store.seal_declared("price", &[0_i64, 10, 20], &[bd("1"), bd("2"), bd("3")]).await.expect("first");
		store.seal_declared("price", &[10_i64, 20, 30], &[bd("4"), bd("5"), bd("6")]).await.expect("overlapping");
		let router = app_with_state(AppState::new().with_store(Arc::clone(&store)));
		drop(store);
		let (status, body) = get_json(router, "/api/v1/storage/price/stats").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		// Both segments are internally sorted, but their windows overlap.
		assert_eq!(body["unsorted_segments"], 0, "body: {body}");
		assert_eq!(body["overlapping_segments"], 2, "body: {body}");
	}

	#[tokio::test]
	async fn store_stats_aggregates_over_aspects() {
		let (_dir, router) = router_with_sealed_price().await;
		let (status, body) = get_json(router, "/api/v1/storage/stats").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["aspect_count"], 1);
		assert_eq!(body["total_rows"], 5);
		assert!(body["bytes_per_point"].as_f64().unwrap() > 0.0);
		// The store's sole segment is in order — store-wide order health is clean.
		assert_eq!(body["unsorted_segments"], 0);
		// A single segment overlaps nothing.
		assert_eq!(body["overlapping_segments"], 0);
	}

	#[tokio::test]
	async fn stats_without_store_is_unavailable() {
		let router = app_with_state(AppState::new());
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/stats").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
	}

	#[tokio::test]
	async fn points_endpoint_returns_lossless_json_rows() {
		let (_dir, router) = router_with_sealed_price().await;
		let (status, body) = get_json(router, "/api/v1/storage/price/points?start=110&end=130").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["aspect"], "price");
		assert_eq!(body["time_unit"], "seconds");
		assert_eq!(body["count"], 3);
		let points = body["points"].as_array().unwrap();
		assert_eq!(points.len(), 3);
		assert_eq!(points[0]["timestamp"], 110);
		// Values are lossless decimal text, not floats.
		assert_eq!(points[0]["value"], "2.5");
		assert_eq!(points[1]["value"], "3.5");
		assert_eq!(points[2]["value"], "4.5");
	}

	#[tokio::test]
	async fn points_endpoint_undeclared_aspect_is_not_found() {
		let (_dir, router) = router_with_sealed_price().await;
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/never_declared/points?start=0&end=100").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::NOT_FOUND);
	}

	#[tokio::test]
	async fn points_endpoint_empty_window_returns_zero_rows() {
		let (_dir, router) = router_with_sealed_price().await;
		let (status, body) = get_json(router, "/api/v1/storage/price/points?start=1000&end=2000").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["count"], 0);
		assert_eq!(body["points"].as_array().unwrap().as_slice(), [] as [serde_json::Value; 0]);
	}

	#[tokio::test]
	async fn catalog_reports_scope_and_registered_hierarchy() {
		let (_dir, router) = router_with_sealed_price().await;
		let (status, body) = get_json(router, "/api/v1/storage/catalog").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		// A store opened with `SegmentStore::open` is scoped to default/default.
		assert_eq!(body["database"], "default");
		assert_eq!(body["subject"], "default");
		let databases = body["databases"].as_array().unwrap();
		assert!(databases.iter().any(|d| d["name"] == "default" && d["subjects"].as_array().unwrap().iter().any(|s| s == "default")));
	}

	#[tokio::test]
	async fn catalog_without_store_is_unavailable() {
		let router = app_with_state(AppState::new());
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/catalog").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
	}

	#[tokio::test]
	async fn aspect_schema_returns_one_declared_aspect() {
		let (_dir, router) = router_with_sealed_price().await;
		let (status, body) = get_json(router, "/api/v1/storage/price/schema").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["aspect"]["name"], "price");
		assert_eq!(body["aspect"]["physical_type"], "f64");
		assert_eq!(body["aspect"]["timestamp_unit"], "seconds");
		assert_eq!(body["aspect"]["value_tolerance"], "0");
	}

	#[tokio::test]
	async fn aspect_schema_undeclared_is_not_found() {
		let (_dir, router) = router_with_sealed_price().await;
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/never_declared/schema").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::NOT_FOUND);
	}

	#[tokio::test]
	async fn points_pagination_offset_and_limit_page_the_window() {
		// The sealed `price` aspect holds five rows at ts 100..=140.
		let (_dir, router) = router_with_sealed_price().await;
		// Page: skip 1, take 2 over the full window.
		let (status, body) = get_json(router, "/api/v1/storage/price/points?start=100&end=140&offset=1&limit=2").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		// `total` is the whole window (5); this page returns 2 starting at offset 1.
		assert_eq!(body["total"], 5);
		assert_eq!(body["count"], 2);
		assert_eq!(body["offset"], 1);
		let points = body["points"].as_array().unwrap();
		assert_eq!(points.len(), 2);
		// Offset 1 skips ts 100; the page is ts 110, 120.
		assert_eq!(points[0]["timestamp"], 110);
		assert_eq!(points[1]["timestamp"], 120);
	}

	#[tokio::test]
	async fn points_cursor_iterates_the_window_forward() {
		// The sealed `price` aspect holds five rows at ts 100..=140.
		let (_dir, router) = router_with_sealed_price().await;
		let mut seen: Vec<i64> = Vec::new();
		let mut uri = "/api/v1/storage/price/points?start=100&end=140&limit=2".to_string();
		let mut pages = 0;
		loop {
			pages += 1;
			assert!(pages <= 6, "cursor iteration did not terminate");
			let (status, body) = get_json(router.clone(), &uri).await;
			assert_eq!(status, StatusCode::OK, "body: {body}");
			for p in body["points"].as_array().unwrap() {
				seen.push(p["timestamp"].as_i64().unwrap());
			}
			match body.get("next_cursor").and_then(serde_json::Value::as_str) {
				Some(cursor) => uri = format!("/api/v1/storage/price/points?start=100&end=140&limit=2&cursor={cursor}"),
				None => break,
			}
		}
		// Three pages of 2/2/1 walk every row exactly once, in read order; no next_cursor
		// on the final page.
		assert_eq!(seen, vec![100, 110, 120, 130, 140]);
		assert_eq!(pages, 3);
	}

	#[tokio::test]
	async fn points_cursor_supersedes_offset_and_clears_page_echo() {
		let (_dir, router) = router_with_sealed_price().await;
		// Take the token from the server rather than hand-writing one: a cursor is only
		// meaningful against the selector and the data that produced it, and a literal here
		// silently rots the moment either changes.
		let (status, first) = get_json(router.clone(), "/api/v1/storage/price/points?start=100&end=140&limit=2").await;
		assert_eq!(status, StatusCode::OK, "body: {first}");
		let cursor = first["next_cursor"].as_str().expect("a non-final page hands back a cursor").to_owned();
		// Ask for the same page again, but lie about the offset: the cursor wins.
		let (status, body) = get_json(router, &format!("/api/v1/storage/price/points?start=100&end=140&limit=2&offset=0&cursor={cursor}")).await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["offset"], 2, "the cursor position supersedes the explicit offset");
		assert!(body.get("page").is_none(), "a cursor read clears the page echo");
		assert!(body["total"].is_null(), "a cursor read does not echo a total the caller is not paginating by");
		let points = body["points"].as_array().unwrap();
		assert_eq!(points.len(), 2, "rows 120 and 130 remain from offset 2");
		assert_eq!(points[0]["timestamp"], 120);
		assert_eq!(points[1]["timestamp"], 130);
		assert!(body.get("next_cursor").is_some(), "one row is left, so the walk continues");
	}

	#[tokio::test]
	async fn points_malformed_cursor_is_a_bad_request() {
		let (_dir, router) = router_with_sealed_price().await;
		let (status, _body) = get_json(router, "/api/v1/storage/price/points?start=100&end=140&cursor=zzzz").await;
		assert_eq!(status, StatusCode::BAD_REQUEST);
	}

	#[tokio::test]
	async fn points_pagination_offset_past_end_returns_empty_page() {
		let (_dir, router) = router_with_sealed_price().await;
		let (status, body) = get_json(router, "/api/v1/storage/price/points?start=100&end=140&offset=100").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["total"], 5);
		assert_eq!(body["count"], 0);
		assert_eq!(body["points"].as_array().unwrap().as_slice(), [] as [serde_json::Value; 0]);
	}

	#[tokio::test]
	async fn points_without_pagination_returns_whole_window() {
		let (_dir, router) = router_with_sealed_price().await;
		let (status, body) = get_json(router, "/api/v1/storage/price/points?start=100&end=140").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		// No offset/limit -> total == count, offset 0.
		assert_eq!(body["total"], 5);
		assert_eq!(body["count"], 5);
		assert_eq!(body["offset"], 0);
		// ROB-12: a read that names no page size is a paged read at the default page,
		// so `limit` reports the page that was applied; a read that named no `page`
		// still omits the `page` echo.
		assert_eq!(body["limit"], 10_000, "the applied page is reported even when it was not asked for");
		assert!(body.get("page").is_none());
	}

	#[tokio::test]
	async fn points_take_alias_is_an_alias_for_limit() {
		let (_dir, router) = router_with_sealed_price().await;
		// `take=2` with no `limit` behaves like `limit=2`.
		let (status, body) = get_json(router, "/api/v1/storage/price/points?start=100&end=140&take=2").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["total"], 5);
		assert_eq!(body["count"], 2);
		assert_eq!(body["offset"], 0);
		assert_eq!(body["limit"], 2);
		// `take` alone is not page-based, so no `page` echo.
		assert!(body.get("page").is_none());
		let points = body["points"].as_array().unwrap();
		assert_eq!(points[0]["timestamp"], 100);
		assert_eq!(points[1]["timestamp"], 110);
	}

	#[tokio::test]
	async fn points_limit_wins_over_take_alias() {
		let (_dir, router) = router_with_sealed_price().await;
		// When both are given, `limit` takes precedence over `take`.
		let (status, body) = get_json(router, "/api/v1/storage/price/points?start=100&end=140&limit=1&take=4").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["count"], 1);
		assert_eq!(body["limit"], 1);
	}

	#[tokio::test]
	async fn points_page_derives_offset_from_page_size() {
		let (_dir, router) = router_with_sealed_price().await;
		// page 2 with size 2 -> offset (2-1)*2 = 2: rows ts 120, 130.
		let (status, body) = get_json(router, "/api/v1/storage/price/points?start=100&end=140&page=2&take=2").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["total"], 5);
		assert_eq!(body["count"], 2);
		assert_eq!(body["offset"], 2);
		assert_eq!(body["limit"], 2);
		assert_eq!(body["page"], 2);
		let points = body["points"].as_array().unwrap();
		assert_eq!(points[0]["timestamp"], 120);
		assert_eq!(points[1]["timestamp"], 130);
	}

	#[tokio::test]
	async fn points_page_supersedes_explicit_offset() {
		let (_dir, router) = router_with_sealed_price().await;
		// `page=1` forces offset 0 even though `offset=3` is also supplied.
		let (status, body) = get_json(router, "/api/v1/storage/price/points?start=100&end=140&page=1&limit=2&offset=3").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["offset"], 0);
		assert_eq!(body["page"], 1);
		let points = body["points"].as_array().unwrap();
		assert_eq!(points[0]["timestamp"], 100);
	}

	#[tokio::test]
	async fn points_page_without_page_size_falls_back_to_page_one() {
		let (_dir, router) = router_with_sealed_price().await;
		// `page` with no `limit`/`take` -> offset 0, whole window returned.
		let (status, body) = get_json(router, "/api/v1/storage/price/points?start=100&end=140&page=5").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["offset"], 0);
		assert_eq!(body["count"], 5);
		assert_eq!(body["page"], 5);
		// ROB-12: `page` without a page size takes the default page, and that page is
		// what `limit` now reports.
		assert_eq!(body["limit"], 10_000, "a `page` with no page size still gets the default page");
	}

	#[tokio::test]
	async fn value_points_returns_only_in_band_rows_as_json() {
		let (_dir, router) = router_with_sealed_price().await;
		// price values are 1.5..5.5 at ts 100..140; band [2.5, 4.5] keeps three rows.
		let (status, body) = get_json(router, "/api/v1/storage/price/value-points?lo=2.5&hi=4.5").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["aspect"], "price");
		assert_eq!(body["time_unit"], "seconds");
		assert_eq!(body["total"], 3);
		assert_eq!(body["count"], 3);
		let points = body["points"].as_array().unwrap();
		assert_eq!(points[0]["timestamp"], 110);
		assert_eq!(points[0]["value"], "2.5");
		assert_eq!(points[2]["value"], "4.5");
	}

	#[tokio::test]
	async fn value_points_paginates_with_take_and_page() {
		let (_dir, router) = router_with_sealed_price().await;
		// Whole band [1.5, 5.5] = 5 rows; page 2 of size 2 -> ts 120, 130.
		let (status, body) = get_json(router, "/api/v1/storage/price/value-points?lo=1.5&hi=5.5&take=2&page=2").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["total"], 5);
		assert_eq!(body["count"], 2);
		assert_eq!(body["offset"], 2);
		assert_eq!(body["limit"], 2);
		assert_eq!(body["page"], 2);
		let points = body["points"].as_array().unwrap();
		assert_eq!(points[0]["timestamp"], 120);
		assert_eq!(points[1]["timestamp"], 130);
	}

	#[tokio::test]
	async fn value_points_unparseable_bound_is_bad_request() {
		let (_dir, router) = router_with_sealed_price().await;
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/price/value-points?lo=abc&hi=5").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::BAD_REQUEST);
	}

	#[tokio::test]
	async fn value_points_undeclared_aspect_is_not_found() {
		let (_dir, router) = router_with_sealed_price().await;
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/never_declared/value-points?lo=0&hi=100").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::NOT_FOUND);
	}

	/// Fetch a GET response and return `(status, content-type, body text)`.
	async fn get_text(router: axum::Router, uri: &str) -> (StatusCode, String, String) {
		let response = router.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		let content_type = response.headers().get("content-type").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		(status, content_type, String::from_utf8(bytes.to_vec()).unwrap())
	}

	#[tokio::test]
	async fn time_range_serves_a_csv_document() {
		let (_dir, router) = router_with_sealed_price().await;
		let (status, content_type, body) = get_text(router, "/api/v1/storage/price/range.csv?start=110&end=130").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(content_type, "text/csv; charset=utf-8");
		// Header row plus the three in-window rows, lossless decimal text.
		assert_eq!(body, "timestamp,value\n110,2.5\n120,3.5\n130,4.5\n");
	}

	#[tokio::test]
	async fn value_range_serves_a_csv_document() {
		let (_dir, router) = router_with_sealed_price().await;
		let (status, _content_type, body) = get_text(router, "/api/v1/storage/price/value-range.csv?lo=2.5&hi=4.5").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body, "timestamp,value\n110,2.5\n120,3.5\n130,4.5\n");
	}

	#[tokio::test]
	async fn time_range_csv_empty_window_is_header_only() {
		let (_dir, router) = router_with_sealed_price().await;
		let (status, _content_type, body) = get_text(router, "/api/v1/storage/price/range.csv?start=1000&end=2000").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		// No rows in the window -> just the header.
		assert_eq!(body, "timestamp,value\n");
	}

	/// Open a store under `dir`, declare `price` (F64, seconds), seal one *nullable*
	/// batch (middle row null), and hand back the ready store. Mirrors
	/// [`sealed_price_store`]'s tail-`Arc::new` shape so the significant-`Drop`
	/// `SegmentStore` never trips the drop-tightening lint.
	async fn sealed_nullable_price_store(dir: &TempDir) -> Arc<SegmentStore> {
		let schema = AspectSchema::new(PhysicalType::F64, bd("0"), TimeUnit::Seconds);
		let store = SegmentStore::open(dir.path()).await.expect("opens store");
		store.declare("price", &schema).await.expect("declares aspect");
		store.seal_nullable("price", &schema, &[100_i64, 110, 120], &[Some(bd("1.5")), None, Some(bd("3.5"))]).await.expect("seals nullable");
		Arc::new(store)
	}

	#[tokio::test]
	async fn time_range_csv_renders_null_rows_as_empty_fields() {
		// A nullable seal lets us confirm a null value is an empty CSV field. Inline the
		// store into `with_store` (no intermediate binding) so the significant-`Drop`
		// handle never trips the drop-tightening lint.
		let dir = TempDir::new().unwrap();
		let router = app_with_state(AppState::new().with_store(sealed_nullable_price_store(&dir).await));
		let (status, _content_type, body) = get_text(router, "/api/v1/storage/price/range.csv?start=100&end=120").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body, "timestamp,value\n100,1.5\n110,\n120,3.5\n");
	}

	#[tokio::test]
	async fn csv_export_undeclared_aspect_is_not_found() {
		let (_dir, router) = router_with_sealed_price().await;
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/never_declared/range.csv?start=0&end=100").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::NOT_FOUND);
	}

	#[tokio::test]
	async fn csv_export_without_store_is_unavailable() {
		let router = app_with_state(AppState::new());
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/price/range.csv?start=0&end=100").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
	}

	#[tokio::test]
	async fn value_range_csv_unparseable_bound_is_bad_request() {
		let (_dir, router) = router_with_sealed_price().await;
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/price/value-range.csv?lo=abc&hi=10").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::BAD_REQUEST);
	}

	/// Open a store and seal `load` (F64, seconds) as **three separate segments**, one
	/// per minute bucket, each carrying values 1..=3 of that minute. Three seals mean
	/// three `.weftseg` files, so a reduction over the whole span can only be right if it
	/// actually folds across segments — which is what this endpoint exists to do.
	async fn sealed_three_segment_load_store(dir: &TempDir) -> Arc<SegmentStore> {
		let store = SegmentStore::open(dir.path()).await.expect("opens store");
		store.declare("load", &AspectSchema::new(PhysicalType::F64, bd("0"), TimeUnit::Seconds)).await.expect("declares aspect");
		for minute in 0..3_i64 {
			// Minute `m` holds samples at m*60+{0,20,40} with values m*10+{1,2,3}.
			let ts: Vec<i64> = (0..3).map(|i| minute * 60 + i * 20).collect();
			let vs: Vec<BigDecimal> = (0..3).map(|i| bd(&format!("{}", minute * 10 + i + 1))).collect();
			store.seal_declared("load", &ts, &vs).await.expect("seals");
		}
		Arc::new(store)
	}

	async fn router_with_three_segment_load() -> (TempDir, axum::Router) {
		let dir = TempDir::new().expect("temp dir");
		let store = sealed_three_segment_load_store(&dir).await;
		(dir, app_with_state(AppState::new().with_store(store)))
	}

	#[tokio::test]
	async fn stored_downsample_reduces_across_segments() {
		let (_dir, router) = router_with_three_segment_load().await;
		// Each minute is its own segment AND its own bucket, so a correct answer needs
		// every segment opened and folded — a single-segment read would lose two buckets.
		let (status, body) = get_json(router, "/api/v1/storage/load/downsample?resolution=minutes&agg=min,max,sum").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["resolution"], "minutes");
		assert_eq!(body["buckets"], 3, "one bucket per sealed segment: {body}");
		assert_eq!(body["input_points"], 9);
		let series = body["series"].as_array().unwrap();
		// Minute 0: values 1,2,3 · minute 1: 11,12,13 · minute 2: 21,22,23.
		assert_eq!(series[0]["timestamp"], "1970-01-01T00:00:00Z");
		assert_eq!(series[0]["aggregations"]["min"], 1.0);
		assert_eq!(series[0]["aggregations"]["max"], 3.0);
		assert_eq!(series[0]["aggregations"]["sum"], 6.0);
		assert_eq!(series[1]["aggregations"]["min"], 11.0);
		assert_eq!(series[1]["aggregations"]["sum"], 36.0);
		assert_eq!(series[2]["aggregations"]["max"], 23.0);
		assert_eq!(series[2]["aggregations"]["sum"], 66.0);
	}

	#[tokio::test]
	async fn stored_downsample_fills_the_window_and_marks_what_it_made() {
		let (_dir, router) = router_with_three_segment_load().await;
		// Minutes 0–2 are stored; a window to minute 4 (in the aspect's seconds) adds two.
		let (status, body) = get_json(router.clone(), "/api/v1/storage/load/downsample?start=0&end=299&resolution=minutes&agg=max&fill=prev").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!((body["buckets"].as_u64(), body["fill"].as_str()), (Some(5), Some("prev")));
		let series = body["series"].as_array().unwrap();
		assert_eq!(series.iter().map(|b| b["count"].as_u64().unwrap()).collect::<Vec<_>>(), [3, 3, 3, 0, 0]);
		assert_eq!(series[4]["aggregations"]["max"], 23.0, "carried forward from minute 2");
		let (status, body) = get_json(router, "/api/v1/storage/load/downsample?resolution=minutes&agg=max&fill=linear").await;
		assert_eq!((status, body["buckets"].as_u64()), (StatusCode::OK, Some(3)), "without bounds the grid is the stored data's: {body}");
	}

	#[tokio::test]
	async fn stored_downsample_takes_a_width_and_merges_across_segments() {
		let (_dir, router) = router_with_three_segment_load().await;
		// Minutes 0 and 1 are two segments and one 2-minute bucket; minute 2 starts the next.
		let (status, body) = get_json(router, "/api/v1/storage/load/downsample?resolution=2m&agg=min,max,sum").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["resolution"], "2 minutes");
		let series = body["series"].as_array().unwrap();
		assert_eq!(series.iter().map(|b| b["count"].as_u64().unwrap()).collect::<Vec<_>>(), [6, 3]);
		assert_eq!((series[0]["aggregations"]["min"].as_f64(), series[0]["aggregations"]["max"].as_f64(), series[0]["aggregations"]["sum"].as_f64()), (Some(1.0), Some(13.0), Some(42.0)));
		assert_eq!(series[1]["timestamp"], "1970-01-01T00:02:00Z");
	}

	#[tokio::test]
	async fn stored_downsample_window_prunes_segments() {
		let (_dir, router) = router_with_three_segment_load().await;
		// The window covers only minute 1's segment; the other two must be pruned out.
		let (status, body) = get_json(router, "/api/v1/storage/load/downsample?start=60&end=119&resolution=minutes&agg=sum").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["buckets"], 1);
		assert_eq!(body["input_points"], 3);
		assert_eq!(body["series"][0]["aggregations"]["sum"], 36.0);
	}

	#[tokio::test]
	async fn stored_downsample_omitted_bounds_span_all_history() {
		let (_dir, router) = router_with_three_segment_load().await;
		// No start/end at all — the whole stored history reduces into one hour bucket.
		let (status, body) = get_json(router, "/api/v1/storage/load/downsample?resolution=hours&agg=sum,first,last").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["buckets"], 1);
		assert_eq!(body["input_points"], 9);
		assert_eq!(body["series"][0]["aggregations"]["sum"], 108.0);
		assert_eq!(body["series"][0]["aggregations"]["first"], 1.0);
		assert_eq!(body["series"][0]["aggregations"]["last"], 23.0);
	}

	#[tokio::test]
	async fn stored_downsample_defaults_to_min_max_avg_minutes() {
		let (_dir, router) = router_with_three_segment_load().await;
		let (status, body) = get_json(router, "/api/v1/storage/load/downsample").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["resolution"], "minutes");
		assert_eq!(body["aggregations"], serde_json::json!(["min", "max", "avg"]));
		assert_eq!(body["series"][0]["aggregations"]["avg"], 2.0);
	}

	#[tokio::test]
	async fn stored_downsample_sketch_percentile_is_reachable() {
		let (_dir, router) = router_with_three_segment_load().await;
		// The bounded-memory mergeable reduction is the reason this surface exists: it
		// must survive the per-segment partial-reduce + merge and stay inside its bound.
		let (status, body) = get_json(router, "/api/v1/storage/load/downsample?resolution=hours&agg=sketch_p99,p99").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		let aggs = &body["series"][0]["aggregations"];
		let exact = aggs["p99"].as_f64().unwrap();
		let sketch = aggs["sketch_p99"].as_f64().unwrap();
		assert!((exact - 23.0).abs() < 1e-9, "exact p99 of 1..=23 is 23, got {exact}");
		// SKETCH_ALPHA is 1%, so the sketch must name the same sample within its bound.
		assert!((sketch - exact).abs() / exact < 0.01, "sketch_p99 {sketch} must be within 1% of exact {exact}");
	}

	#[tokio::test]
	async fn stored_downsample_post_matches_get() {
		// The roadmap named this endpoint a POST; the stored-read family is GET. Both
		// are registered and must answer identically (it takes no body either way).
		let (_dir, router) = router_with_three_segment_load().await;
		let (get_status, get_body) = get_json(router, "/api/v1/storage/load/downsample?resolution=minutes&agg=sum").await;
		let (_dir2, router2) = router_with_three_segment_load().await;
		let response = router2.oneshot(Request::builder().method("POST").uri("/api/v1/storage/load/downsample?resolution=minutes&agg=sum").body(Body::empty()).unwrap()).await.unwrap();
		let post_status = response.status();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let post_body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(get_status, StatusCode::OK);
		assert_eq!(post_status, StatusCode::OK);
		assert_eq!(get_body, post_body, "GET and POST must serve the identical reduction");
	}

	#[tokio::test]
	async fn stored_downsample_csv_serves_bucketed_rows() {
		let (_dir, router) = router_with_three_segment_load().await;
		let (status, content_type, text) = get_text(router, "/api/v1/storage/load/downsample.csv?resolution=minutes&agg=min,max").await;
		assert_eq!(status, StatusCode::OK, "body: {text}");
		assert_eq!(content_type, "text/csv; charset=utf-8");
		let lines: Vec<&str> = text.lines().collect();
		assert_eq!(lines[0], "timestamp,count,min,max");
		assert_eq!(lines[1], "1970-01-01T00:00:00+00:00,3,1,3");
		assert_eq!(lines[3], "1970-01-01T00:02:00+00:00,3,21,23");
		assert_eq!(lines.len(), 4);
	}

	#[tokio::test]
	async fn stored_downsample_arrow_serves_a_reduction_table() {
		let (_dir, router) = router_with_three_segment_load().await;
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/load/downsample.arrow?resolution=minutes&agg=min,max").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::OK);
		assert_eq!(response.headers().get("content-type").unwrap(), "application/vnd.apache.arrow.stream");
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let batches = read_ipc_stream(&bytes).expect("valid arrow ipc");
		let (unit, _ts, counts, aggs) = weft_arrow::reduction_table_from_record_batch(&batches[0]).expect("reads back");
		assert_eq!(unit, TimeUnit::Nanos);
		assert_eq!(counts, vec![3, 3, 3]);
		assert_eq!(aggs[0], ("min".to_string(), vec![1.0, 11.0, 21.0]));
		assert_eq!(aggs[1], ("max".to_string(), vec![3.0, 13.0, 23.0]));
	}

	#[tokio::test]
	async fn stored_downsample_parquet_serves_a_file() {
		let (_dir, router) = router_with_three_segment_load().await;
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/load/downsample.parquet?resolution=minutes&agg=sum").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::OK);
		assert_eq!(response.headers().get("content-type").unwrap(), "application/vnd.apache.parquet");
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		assert_eq!(&bytes[..4], b"PAR1");
		let batches = weft_arrow::read_parquet(&bytes).expect("valid parquet");
		let (_unit, _ts, counts, aggs) = weft_arrow::reduction_table_from_record_batch(&batches[0]).expect("reads back");
		assert_eq!(counts, vec![3, 3, 3]);
		assert_eq!(aggs[0], ("sum".to_string(), vec![6.0, 36.0, 66.0]));
	}

	#[tokio::test]
	async fn stored_downsample_undeclared_aspect_is_not_found() {
		let (_dir, router) = router_with_three_segment_load().await;
		let (status, _body) = get_json(router, "/api/v1/storage/never_declared/downsample").await;
		assert_eq!(status, StatusCode::NOT_FOUND);
	}

	#[tokio::test]
	async fn stored_downsample_without_store_is_unavailable() {
		let router = app_with_state(AppState::new());
		let (status, _body) = get_json(router, "/api/v1/storage/load/downsample").await;
		assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
	}

	#[tokio::test]
	async fn stored_downsample_rejects_bad_tokens_and_inverted_window() {
		let (_dir, router) = router_with_three_segment_load().await;
		let (status, body) = get_json(router, "/api/v1/storage/load/downsample?resolution=fortnights").await;
		assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");

		let (_dir, router) = router_with_three_segment_load().await;
		let (status, body) = get_json(router, "/api/v1/storage/load/downsample?agg=bogus").await;
		assert_eq!(status, StatusCode::BAD_REQUEST);
		assert!(body["error"].as_str().unwrap().contains("unknown aggregation"));

		let (_dir, router) = router_with_three_segment_load().await;
		let (status, body) = get_json(router, "/api/v1/storage/load/downsample?start=200&end=100").await;
		assert_eq!(status, StatusCode::BAD_REQUEST);
		assert!(body["error"].as_str().unwrap().contains("end"));
	}

	#[tokio::test]
	async fn stored_downsample_empty_window_is_an_empty_series() {
		let (_dir, router) = router_with_three_segment_load().await;
		// A window past every sealed segment reduces to nothing — not an error.
		let (status, body) = get_json(router, "/api/v1/storage/load/downsample?start=100000&end=200000").await;
		assert_eq!(status, StatusCode::OK, "body: {body}");
		assert_eq!(body["buckets"], 0);
		assert_eq!(body["input_points"], 0);
		assert_eq!(body["series"], serde_json::json!([]));
	}

	/// Every `fmt` line a request writes, read back from a shared buffer, so a test can see
	/// which spans the handler closed.
	#[derive(Clone, Default)]
	struct SpanLog(Arc<std::sync::Mutex<Vec<u8>>>);

	impl std::io::Write for SpanLog {
		fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
			self.0.lock().expect("log buffer").extend_from_slice(buf);
			Ok(buf.len())
		}

		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}

	impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SpanLog {
		type Writer = Self;

		fn make_writer(&'a self) -> Self::Writer {
			self.clone()
		}
	}

	/// tracing-core caches, per span callsite, whether any subscriber wants it. While exactly one
	/// dispatcher is live it works that out from the *calling thread's* default alone, so a
	/// parallel test with no subscriber that reaches a callsite first caches "never" for every
	/// thread, and the span this test installs a subscriber to see is then disabled (seen once in
	/// 25 runs, and on the Windows runner). Keeping a second dispatcher alive for the process turns
	/// that shortcut off for good: interest is then taken across every live dispatcher.
	fn keep_callsite_interest_process_wide() {
		static SECOND_DISPATCH: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
		SECOND_DISPATCH.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
	}

	/// Every stored read closes a `serialize` span beside its `read` span, tagged with the same
	/// `format`, so the encode is timed apart from the read it follows (roadmap Phase 3).
	#[tokio::test]
	async fn every_stored_read_format_closes_its_serialize_span() {
		keep_callsite_interest_process_wide();
		let (_dir, router) = router_with_sealed_price().await;
		let cases = [("/api/v1/storage/price/range?start=110&end=130", "storage.range.serialize", "arrow"), ("/api/v1/storage/price/range.parquet?start=110&end=130", "storage.range.serialize", "parquet"), ("/api/v1/storage/price/range.csv?start=110&end=130", "storage.range.serialize", "csv"), ("/api/v1/storage/price/value-range?lo=2.5&hi=4.5", "storage.value_range.serialize", "arrow"), ("/api/v1/storage/price/value-range.parquet?lo=2.5&hi=4.5", "storage.value_range.serialize", "parquet"), ("/api/v1/storage/price/value-range.csv?lo=2.5&hi=4.5", "storage.value_range.serialize", "csv"), ("/api/v1/storage/price/at?t=110", "storage.point.serialize", "json"), ("/api/v1/storage/price/at-multi?t=110,120", "storage.points.serialize", "json")];
		for (uri, span, format) in cases {
			let log = SpanLog::default();
			let subscriber = tracing_subscriber::fmt().with_writer(log.clone()).with_ansi(false).with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE).with_max_level(tracing::Level::DEBUG).finish();
			let _guard = tracing::subscriber::set_default(subscriber);
			let response = router.clone().oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
			assert_eq!(response.status(), StatusCode::OK, "{uri}");
			let _ = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
			let text = String::from_utf8(log.0.lock().expect("log buffer").clone()).expect("utf-8 log");
			assert!(text.lines().any(|line| line.contains(span) && line.contains(&format!("format=\"{format}\""))), "{uri} closed no `{span}` span for format `{format}`:\n{text}");
		}
	}

	// ── TAG-10: `tag.<k>=v` selectors on the stored reads ─────────────────────────────

	/// One series' tags and its `(timestamp, value)` rows.
	type TaggedRows<'a> = (&'a [(&'a str, &'a str)], &'a [(i64, &'a str)]);

	/// `price` with the untagged rows of [`sealed_price_store`] (100..=140) plus three
	/// tagged series: `{host=a}` at 200 and 210, `{host=a, region=eu}` at 300, and
	/// `{host=b}` at 400.
	async fn router_with_tagged_price() -> (TempDir, axum::Router) {
		let dir = TempDir::new().expect("temp dir");
		let store = sealed_price_store(&dir).await;
		let series: [TaggedRows<'_>; 3] = [(&[("host", "a")], &[(200, "7"), (210, "8")]), (&[("host", "a"), ("region", "eu")], &[(300, "9")]), (&[("host", "b")], &[(400, "10")])];
		for (n, (tags, rows)) in series.into_iter().enumerate() {
			let groups = weftdb::TagSet::from_pairs(tags.iter().copied()).expect("valid tags");
			let (ts, vs): (Vec<i64>, Vec<BigDecimal>) = rows.iter().map(|(t, v)| (*t, bd(v))).unzip();
			store.ingest("price", &weftdb::IngestBatch::dense(format!("tagged-{n}"), ts, vs).with_groups(groups)).await.expect("ingests a tagged batch");
		}
		let result = (dir, app_with_state(AppState::new().with_store(std::sync::Arc::clone(&store))));
		drop(store);
		result
	}

	/// GET `uri` and parse the body as JSON.
	async fn get_json(router: axum::Router, uri: &str) -> (StatusCode, serde_json::Value) {
		let response = router.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		(status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
	}

	/// The timestamps of a JSON points body.
	fn timestamps_of(body: &serde_json::Value) -> Vec<i64> {
		body["points"].as_array().expect("a points array").iter().map(|p| p["timestamp"].as_i64().expect("an integer timestamp")).collect()
	}

	#[tokio::test]
	async fn a_tag_query_reads_only_that_series() {
		let (_dir, router) = router_with_tagged_price().await;
		let (status, body) = get_json(router.clone(), "/api/v1/storage/price/points?start=0&end=1000&tag.host=a").await;
		assert_eq!(status, StatusCode::OK, "{body}");
		assert_eq!(timestamps_of(&body), vec![200, 210], "exact by default: {{host=a, region=eu}} is not read");
		assert_eq!(body["tags"], serde_json::json!({ "host": "a" }));
		let (_, body) = get_json(router.clone(), "/api/v1/storage/price/points?start=0&end=1000&tag.region=eu&tag.host=a").await;
		assert_eq!((timestamps_of(&body), &body["tags"]), (vec![300], &serde_json::json!({ "host": "a", "region": "eu" })));
		let (_, body) = get_json(router.clone(), "/api/v1/storage/price/value-points?lo=0&hi=100&tag.host=b").await;
		assert_eq!(timestamps_of(&body), vec![400]);
		let (_, body) = get_json(router.clone(), "/api/v1/storage/price/at?t=210&tag.host=a").await;
		assert_eq!((&body["value"], &body["found"], &body["tags"]), (&serde_json::json!("8"), &serde_json::json!(true), &serde_json::json!({ "host": "a" })));
		let (_, body) = get_json(router.clone(), "/api/v1/storage/price/at?t=110&tag.host=a").await;
		assert_eq!(body["found"], false, "series 0's row is not the tagged series' row");
		let (_, body) = get_json(router.clone(), "/api/v1/storage/price/at-multi?t=110,200,400&tag.host=a").await;
		assert_eq!(body["points"].as_array().unwrap().iter().map(|p| p["found"].as_bool().unwrap()).collect::<Vec<_>>(), vec![false, true, false]);
		let (_, body) = get_json(router.clone(), "/api/v1/storage/price/downsample?resolution=seconds&agg=sum&tag.host=a").await;
		assert_eq!((&body["input_points"], &body["tags"]), (&serde_json::json!(2), &serde_json::json!({ "host": "a" })), "{body}");
		// POST takes the same selector as GET.
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/price/downsample?resolution=seconds&agg=sum&tag.host=a").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::OK);
		let body: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
		assert_eq!((&body["input_points"], &body["tags"]), (&serde_json::json!(2), &serde_json::json!({ "host": "a" })), "{body}");
	}

	#[tokio::test]
	async fn a_tag_query_reads_only_that_series_in_arrow_parquet_and_csv() {
		use weft_arrow::read_parquet;
		let (_dir, router) = router_with_tagged_price().await;
		for uri in ["/api/v1/storage/price/range?start=0&end=1000&tag.host=a", "/api/v1/storage/price/value-range?lo=0&hi=100&tag.host=a"] {
			let response = router.clone().oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
			assert_eq!(response.status(), StatusCode::OK, "{uri}");
			let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
			let (ts, vs) = record_batches_to_columns(&read_ipc_stream(&bytes).expect("reads stream")).expect("columns");
			assert_eq!((ts, vs), (vec![200, 210], vec![Some(bd("7")), Some(bd("8"))]), "{uri}");
		}
		for uri in ["/api/v1/storage/price/range.parquet?start=0&end=1000&tag.host=a", "/api/v1/storage/price/value-range.parquet?lo=0&hi=100&tag.host=a"] {
			let response = router.clone().oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
			assert_eq!(response.status(), StatusCode::OK, "{uri}");
			let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
			let (ts, _) = record_batches_to_columns(&read_parquet(&bytes).expect("reads parquet")).expect("columns");
			assert_eq!(ts, vec![200, 210], "{uri}");
		}
		let (status, _, body) = get_text(router.clone(), "/api/v1/storage/price/range.csv?start=0&end=1000&tag.host=a").await;
		assert_eq!((status, body.as_str()), (StatusCode::OK, "timestamp,value\n200,7\n210,8\n"));
		let (_, _, body) = get_text(router.clone(), "/api/v1/storage/price/value-range.csv?lo=0&hi=100&tag.host=b").await;
		assert_eq!(body, "timestamp,value\n400,10\n");
		let (status, _, body) = get_text(router, "/api/v1/storage/price/downsample.csv?resolution=seconds&agg=sum&tag.host=a").await;
		assert_eq!((status, body.lines().count()), (StatusCode::OK, 3), "a header and two buckets: {body}");
	}

	#[tokio::test]
	async fn no_tag_query_reads_series_zero() {
		let (_dir, router) = router_with_tagged_price().await;
		let (status, body) = get_json(router.clone(), "/api/v1/storage/price/points?start=0&end=1000").await;
		assert_eq!(status, StatusCode::OK);
		assert_eq!(timestamps_of(&body), vec![100, 110, 120, 130, 140], "tagged rows never reach an untagged read");
		assert_eq!(body["tags"], serde_json::json!({}));
		let (_, _, csv) = get_text(router.clone(), "/api/v1/storage/price/range.csv?start=0&end=1000").await;
		assert_eq!(csv.lines().count(), 6);
		// `tag_match=exact` with no `tag.*` parameter is the same untagged read.
		let (_, body) = get_json(router, "/api/v1/storage/price/points?start=0&end=1000&tag_match=exact").await;
		assert_eq!(timestamps_of(&body), vec![100, 110, 120, 130, 140]);
	}

	#[tokio::test]
	async fn tag_subset_with_two_matches_is_ambiguous_series() {
		let (_dir, router) = router_with_tagged_price().await;
		let (status, body) = get_json(router.clone(), "/api/v1/storage/price/points?start=0&end=1000&tag.host=a&tag_match=subset").await;
		assert_eq!((status, &body["code"]), (StatusCode::BAD_REQUEST, &serde_json::json!("ambiguous_series")), "{body}");
		// An absent matcher (`tag.region=`) narrows the subset to one series.
		let (status, body) = get_json(router.clone(), "/api/v1/storage/price/points?start=0&end=1000&tag.host=a&tag.region=&tag_match=subset").await;
		assert_eq!((status, timestamps_of(&body)), (StatusCode::OK, vec![200, 210]), "{body}");
		let (_, body) = get_json(router.clone(), "/api/v1/storage/price/points?start=0&end=1000&tag.region=eu&tag_match=subset").await;
		assert_eq!((timestamps_of(&body), &body["tags"]), (vec![300], &serde_json::json!({ "host": "a", "region": "eu" })));
		let (status, body) = get_json(router, "/api/v1/storage/price/points?start=0&end=1000&tag_match=fuzzy").await;
		assert_eq!((status, &body["code"]), (StatusCode::BAD_REQUEST, &serde_json::json!("bad_request")), "{body}");
	}

	#[tokio::test]
	async fn an_unmatched_selector_reads_empty() {
		let (_dir, router) = router_with_tagged_price().await;
		let (status, body) = get_json(router.clone(), "/api/v1/storage/price/points?start=0&end=1000&tag.host=zzz").await;
		assert_eq!((status, &body["count"], &body["tags"]), (StatusCode::OK, &serde_json::json!(0), &serde_json::Value::Null), "{body}");
		let (_, body) = get_json(router.clone(), "/api/v1/storage/price/at-multi?t=200,210&tag.host=zzz").await;
		assert_eq!(body["points"].as_array().unwrap().len(), 2);
		let (_, body) = get_json(router.clone(), "/api/v1/storage/price/downsample?resolution=seconds&tag.host=zzz").await;
		assert_eq!((&body["buckets"], &body["tags"]), (&serde_json::json!(0), &serde_json::Value::Null), "{body}");
		// A fill over given bounds synthesises no grid for a selector that matched nothing.
		let (status, body) = get_json(router.clone(), "/api/v1/storage/price/downsample?resolution=seconds&fill=0&start=0&end=1000&tag.host=zzz").await;
		assert_eq!((status, &body["buckets"], &body["tags"]), (StatusCode::OK, &serde_json::json!(0), &serde_json::Value::Null), "{body}");
		for uri in ["/api/v1/storage/price/range?start=0&end=1000&tag.host=zzz", "/api/v1/storage/price/value-range?lo=0&hi=100&tag.host=zzz"] {
			let response = router.clone().oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
			assert_eq!(response.status(), StatusCode::OK, "{uri}");
			let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
			assert_eq!(record_batches_to_columns(&read_ipc_stream(&bytes).expect("reads stream")).expect("columns").0, Vec::<i64>::new(), "{uri}");
		}
		for uri in ["/api/v1/storage/price/range.parquet?start=0&end=1000&tag.host=zzz", "/api/v1/storage/price/value-range.parquet?lo=0&hi=100&tag.host=zzz"] {
			let response = router.clone().oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
			assert_eq!(response.status(), StatusCode::OK, "{uri}");
			let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
			assert_eq!(record_batches_to_columns(&weft_arrow::read_parquet(&bytes).expect("reads parquet")).expect("columns").0, Vec::<i64>::new(), "{uri}");
		}
		for uri in ["/api/v1/storage/price/range.csv?start=0&end=1000&tag.host=zzz", "/api/v1/storage/price/value-range.csv?lo=0&hi=100&tag.host=zzz"] {
			let (status, _, body) = get_text(router.clone(), uri).await;
			assert_eq!((status, body.as_str()), (StatusCode::OK, "timestamp,value\n"), "{uri}");
		}
		// An undeclared aspect stays a 404 whatever the selector.
		let (status, _) = get_json(router, "/api/v1/storage/never_declared/points?start=0&end=1&tag.host=a").await;
		assert_eq!(status, StatusCode::NOT_FOUND);
	}

	#[tokio::test]
	async fn an_invalid_tag_key_is_invalid_tag() {
		let (_dir, router) = router_with_tagged_price().await;
		for (query, key) in [("tag.9host=a", "9host"), ("tag.__sys=a", "__sys"), ("tag.host=a%01b", "host"), ("tag.=a", "")] {
			let (status, body) = get_json(router.clone(), &format!("/api/v1/storage/price/points?start=0&end=1000&{query}")).await;
			assert_eq!((status, &body["code"], &body["details"]["tag"]), (StatusCode::BAD_REQUEST, &serde_json::json!("invalid_tag"), &serde_json::json!(key)), "{query}: {body}");
		}
		let matchers: Vec<String> = (0..=weftdb::tags::MAX_TAGS).map(|n| format!("tag.k{n}=v")).collect();
		let (status, body) = get_json(router, &format!("/api/v1/storage/price/points?start=0&end=1000&{}", matchers.join("&"))).await;
		assert_eq!((status, &body["code"], &body["details"]), (StatusCode::BAD_REQUEST, &serde_json::json!("invalid_tag"), &serde_json::json!({ "count": weftdb::tags::MAX_TAGS + 1, "limit": weftdb::tags::MAX_TAGS })), "{body}");
	}

	#[tokio::test]
	async fn a_repeated_tag_param_is_invalid_tag() {
		let (_dir, router) = router_with_tagged_price().await;
		for query in ["tag.host=a&tag.host=b", "tag.host=a&tag.host=", "tag.host=a&tag%2Ehost=a"] {
			let (status, body) = get_json(router.clone(), &format!("/api/v1/storage/price/points?start=0&end=1000&{query}")).await;
			assert_eq!((status, &body["code"], &body["details"]["tag"]), (StatusCode::BAD_REQUEST, &serde_json::json!("invalid_tag"), &serde_json::json!("host")), "{query}: {body}");
		}
		let (status, body) = get_json(router, "/api/v1/storage/price/points?start=0&end=1000&tag_match=subset&tag_match=exact").await;
		assert_eq!((status, &body["code"]), (StatusCode::BAD_REQUEST, &serde_json::json!("bad_request")));
	}

	#[tokio::test]
	async fn a_percent_encoded_tag_param_is_decoded() {
		let (_dir, router) = router_with_tagged_price().await;
		let (status, body) = get_json(router, "/api/v1/storage/price/points?start=0&end=1000&tag%2Ehost=%61").await;
		assert_eq!((status, timestamps_of(&body)), (StatusCode::OK, vec![200, 210]), "{body}");
	}

	#[tokio::test]
	async fn an_unknown_non_tag_param_is_still_bad_request() {
		let (_dir, router) = router_with_tagged_price().await;
		let (status, body) = get_json(router.clone(), "/api/v1/storage/price/points?start=0&end=1000&tag.host=a&strat=1").await;
		assert_eq!((status, &body["code"]), (StatusCode::BAD_REQUEST, &serde_json::json!("bad_request")), "{body}");
		assert!(body["error"].as_str().unwrap().contains("unknown field `strat`"), "{body}");
		// `tags.host` is not the `tag.` prefix: it is an unknown parameter, not a matcher.
		let (status, _) = get_json(router.clone(), "/api/v1/storage/price/points?start=0&end=1000&tags.host=a").await;
		assert_eq!(status, StatusCode::BAD_REQUEST);
		let (status, body) = get_json(router, "/api/v1/storage/price/points?end=1000&tag.host=a").await;
		assert_eq!((status, &body["code"]), (StatusCode::BAD_REQUEST, &serde_json::json!("bad_request")), "a missing `start` is still refused: {body}");
	}

	#[tokio::test]
	async fn tag_api_key_is_not_a_credential_param() {
		let (_dir, router) = router_with_tagged_price().await;
		let (status, body) = get_json(router.clone(), "/api/v1/storage/price/points?start=0&end=1000&tag.api_key=a").await;
		assert_eq!((status, &body["tags"]), (StatusCode::OK, &serde_json::Value::Null), "a tag named `api_key` is a matcher, not a credential: {body}");
		let (status, body) = get_json(router, "/api/v1/storage/price/points?start=0&end=1000&api_key=a").await;
		assert_eq!((status, &body["code"]), (StatusCode::BAD_REQUEST, &serde_json::json!("credentials_in_query")), "{body}");
	}

	// ── cursor v1 pure-function tests ──────────────────────────────────────

	#[test]
	fn hash_selector_is_deterministic() {
		let sel = weftdb::SeriesSelector::new([("host", Some("a"))]).expect("valid");
		let h1 = hash_selector(&sel);
		let h2 = hash_selector(&sel);
		assert_eq!(h1, h2, "same selector → same hash");
		let sel_diff = weftdb::SeriesSelector::new([("host", Some("b"))]).expect("valid");
		assert_ne!(h1, hash_selector(&sel_diff), "different value → different hash");
		let sel_exact = weftdb::SeriesSelector::exact([("host", Some("a"))]).expect("valid");
		assert_ne!(h1, hash_selector(&sel_exact), "exact flag changes the hash");
		// `all()` and `untagged()` carry no matchers either, but they are different queries, so
		// a cursor issued for one must not resume the other. The exactness byte is what makes
		// them differ here — the same byte the assertion above proves is hashed.
		let sel_empty = weftdb::SeriesSelector::all();
		let sel_empty_exact = weftdb::SeriesSelector::untagged();
		assert_ne!(hash_selector(&sel_empty), hash_selector(&sel_empty_exact), "no matchers does not mean the same query — the exactness byte separates them");
	}

	#[test]
	fn cursor_v1_round_trip() {
		let sel = weftdb::SeriesSelector::new([("host", Some("price1"))]).expect("valid");
		let timestamps = vec![100i64, 110, 120, 130];
		let values: Vec<Option<bigdecimal::BigDecimal>> = vec![Some(bd("1.0")), Some(bd("2.0")), Some(bd("3.0")), Some(bd("4.0"))];

		// Encode at offset 2 (rows 0,1 consumed), total 4.
		let token = encode_cursor_v1(&sel, &timestamps, &values, 2, 4).expect("non-last page encodes");
		// Decode must succeed with the same data.
		let decoded = decode_cursor_v1(&token, &sel, &timestamps, &values).expect("round-trip decodes");
		assert_eq!(decoded, 2, "decoded offset matches what was encoded");

		// Encoding at offset 4 (past the end = last page) must return None.
		assert!(encode_cursor_v1(&sel, &timestamps, &values, 4, 4).is_none(), "past-end offset returns None");
		// Encoding with empty timestamps returns None.
		assert!(encode_cursor_v1(&sel, &[], &[], 0, 0).is_none(), "empty window returns None");
	}

	#[test]
	fn cursor_v1_wrong_selector_returns_cursor_stale() {
		let sel = weftdb::SeriesSelector::new([("host", Some("price1"))]).expect("valid");
		let timestamps = vec![100i64, 110, 120, 130];
		let values: Vec<Option<bigdecimal::BigDecimal>> = vec![Some(bd("1.0")), Some(bd("2.0")), Some(bd("3.0")), Some(bd("4.0"))];
		let token = encode_cursor_v1(&sel, &timestamps, &values, 2, 4).expect("non-last page encodes");

		// A different selector must fail with CursorStale (410 GONE).
		let wrong_sel = weftdb::SeriesSelector::new([("host", Some("other"))]).expect("valid");
		let err = decode_cursor_v1(&token, &wrong_sel, &timestamps, &values).expect_err("wrong selector rejects");
		assert_eq!(err.code().status(), StatusCode::GONE, "wrong selector → 410 GONE");
	}

	#[test]
	fn cursor_v1_changed_data_returns_cursor_stale() {
		let sel = weftdb::SeriesSelector::new([("host", Some("price1"))]).expect("valid");
		let timestamps = vec![100i64, 110, 120, 130];
		let values: Vec<Option<bigdecimal::BigDecimal>> = vec![Some(bd("1.0")), Some(bd("2.0")), Some(bd("3.0")), Some(bd("4.0"))];
		let token = encode_cursor_v1(&sel, &timestamps, &values, 2, 4).expect("non-last page encodes");

		// Different data (different values at first timestamp) must fail with CursorStale.
		let changed_values: Vec<Option<bigdecimal::BigDecimal>> = vec![Some(bd("9.0")), Some(bd("2.0")), Some(bd("3.0")), Some(bd("4.0"))];
		let err = decode_cursor_v1(&token, &sel, &timestamps, &changed_values).expect_err("changed data rejects");
		assert_eq!(err.code().status(), StatusCode::GONE, "changed data → 410 GONE");
	}

	#[test]
	fn cursor_v1_malformed_token_is_bad_request() {
		let sel = weftdb::SeriesSelector::new([("host", Some("price1"))]).expect("valid");
		let timestamps = vec![100i64];
		let values: Vec<Option<bigdecimal::BigDecimal>> = vec![Some(bd("1.0"))];

		// Wrong version prefix.
		let err = decode_cursor_v1("02deadbeef", &sel, &timestamps, &values).expect_err("wrong version rejects");
		assert_eq!(err.code().status(), StatusCode::BAD_REQUEST, "wrong version → 400");

		// Too short.
		let err = decode_cursor_v1("01", &sel, &timestamps, &values).expect_err("too short rejects");
		assert_eq!(err.code().status(), StatusCode::BAD_REQUEST, "too short → 400");

		// Non-hex content in selector hash field.
		let err = decode_cursor_v1("01zzzzzzzzzzzzzzzz000000000000000000000000000000000000000000000000000000000000000000", &sel, &timestamps, &values).expect_err("non-hex rejects");
		assert_eq!(err.code().status(), StatusCode::BAD_REQUEST, "non-hex → 400");
	}
	// -- Memory budget enforcement on read paths (ROB-14 cut 2) ---------------

	/// Build a router whose state carries a sealed price store **and** a tiny
	/// memory budget. We use state construction (not env mutation) so the test
	/// does not need the `WEFT_MEMORY_BUDGET_BYTES` override or a process env.
	async fn router_with_tight_budget() -> (TempDir, axum::Router, MemoryBudget) {
		let dir = TempDir::new().expect("temp dir");
		let store = sealed_price_store(&dir).await;
		// A 64-byte budget means a single point read (1 row x 64 bytes/row) just
		// fits, and nothing else does: a multi-point read with 2+ rows, or any
		// read taken while the budget is already held, is refused.
		let budget = MemoryBudget::new(Some(64));
		let state = AppState::new().with_store(store).with_memory_budget(budget.clone());
		(dir, app_with_state(state), budget)
	}

	#[tokio::test]
	async fn read_refuses_when_budget_exhausted_and_recovers_after_drop() {
		let (_dir, router, budget) = router_with_tight_budget().await;

		// First read: a single point at t=120 fits in 64 bytes (1 x 64), and its
		// guard is released when the handler returns — the counter says so.
		let (status, body) = get_json(router.clone(), "/api/v1/storage/price/at?t=120").await;
		assert_eq!(status, StatusCode::OK, "first read within budget should succeed");
		assert_eq!(body["value"], "3.5");
		assert_eq!(budget.reserved(), 0, "a completed read releases its reservation");

		// Second read: a multi-point of 3 rows (3 x 64 = 192) exceeds the
		// 64-byte budget, and a reservation of our own holds the whole budget as
		// well, so the refusal cannot be a fluke of the limit alone. The
		// reservation is made *before* the check_rows / drop(store), so the route
		// answers 503 over_budget.
		let hold = budget.try_reserve(64).expect("the hold is the whole budget");
		let response = router.clone().oneshot(Request::builder().uri("/api/v1/storage/price/at-multi?t=100,110,120").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "over-budget read must refuse");
		assert_eq!(budget.reserved(), 64, "the refused read must leave only the hold accounted — its own reservation rolled back");
		assert!(response.headers().contains_key("retry-after"), "over-budget refusal must carry Retry-After");
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
		assert_eq!(json["code"], "over_budget", "refusal must use the over_budget wire code");

		// Third read: the hold is released, so the budget is available again.
		drop(hold);
		assert_eq!(budget.reserved(), 0, "releasing the hold empties the accounting");
		let (status, body) = get_json(router.clone(), "/api/v1/storage/price/at?t=140").await;
		assert_eq!(status, StatusCode::OK, "after the guard drops the next read must succeed");
		assert_eq!(body["value"], "5.5");
	}

	#[tokio::test]
	async fn read_succeeds_with_unbounded_budget() {
		let (_dir, router) = router_with_sealed_price().await;
		// The default state has an unbounded budget (MemoryBudget::default).
		// A large multi-point read must succeed as it always did.
		let (status, _body) = get_json(router, "/api/v1/storage/price/at-multi?t=100,110,120,130,140").await;
		assert_eq!(status, StatusCode::OK, "unbounded budget must not refuse");
	}

	#[tokio::test]
	async fn budget_exhaustion_is_distinct_from_admission_shed() {
		let (_dir, router, budget) = router_with_tight_budget().await;

		// Hold the whole budget from outside the request path, so the next read
		// must refuse on memory. The admission shedder is not involved: its own
		// limits are nowhere near exhausted here, and it reports `overloaded`.
		let _hold = budget.try_reserve(64).expect("the hold is the whole budget");
		let response = router.clone().oneshot(Request::builder().uri("/api/v1/storage/price/at?t=110").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
		assert_eq!(json["code"], "over_budget", "the refusal must be over_budget, not overloaded");
	}
}
