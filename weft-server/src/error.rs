//! One error contract for the whole HTTP surface (1.0 plan **X-ERR**, resolution **C6**).
//!
//! Before this module, each endpoint group rendered its own shape: the storage endpoints
//! had [`StorageError`](crate::storage) with a `code` on two variants only, the compute
//! endpoints had a two-variant `ApiError` with no `code` at all, and the loopback guard
//! wrote its `{"error": …}` by hand. The same mistake therefore looked different
//! depending on which route it came from, and a client could not branch on anything
//! machine-readable. This module replaces all three with one type and one table.
//!
//! **The envelope** is `{error, code, details?, limit?, request_id?, committed?}`:
//!
//! - `error` — a message written for the operator of the *caller*: what to change. For a
//!   `5xx` it is one fixed sentence per code, never the cause (see redaction below).
//! - `code` — always present, always from [`Code`]. This is what a client branches on;
//!   the message is allowed to change, the code is not.
//! - `details` — optional structured facts (a rejected tag, an offending row index).
//! - `limit` — the cap a `413`/`422` hit, as a number rather than buried in prose.
//! - `request_id` — the same id the `x-request-id` header carries, injected by
//!   [`trace::request_span`](crate::trace) so an error body and a log line name each other.
//! - `committed` — present on a write whose outcome the server can state: `false` on
//!   `commit_failed`, so a caller knows a retry is safe.
//!
//! **The code table** is the contract, not this module's opinion: [`Code`] is the table in
//! `basicautomation.io/projects/weftdb/docs/release-plan` §4 (C6), and a test asserts every code's status against it.
//! The set is *open* — later slices (SEC, ROB, TAG) add codes for conditions that have no
//! route yet — and `#[non_exhaustive]` says so to downstream matches. Codes the tracks used
//! for the same condition (`invalid_request`, `unauthorized`, `store_unconfigured`,
//! `maintenance_busy`, `limit_exceeded`, `panic`, `segment_invalid`) are gone; the table
//! has one name per condition, and `tests/error_contract.rs` keeps them out.
//!
//! **`5xx` details are logged, not sent.** A `500` body used to carry the underlying
//! libSQL, filesystem or Arrow message, which names absolute paths and internal shapes to
//! anyone who can send a request, and tells the operator nothing they can act on. A `5xx`
//! through this module writes the real cause to `tracing::error!` with the code and keeps
//! the id-linkable generic sentence on the wire. The plan's exception — full detail on
//! `operator_detail` routes — needs the route registry that SEC-3 owns (W3), so until that
//! exists the redaction is unconditional.
//!
//! **Classification is by type, not by message.** The previous code matched
//! `err.to_string()` against substrings (`"seal failed"`, `"no declared schema"`,
//! `"parquet error"`) to guess a status class, which meant an unrelated message that
//! happened to contain one of those words was reclassified, and a wording change in another
//! crate silently moved a status code. [`classify_read`] and [`classify_ingest`] downcast
//! instead, and say which direction they are classifying. The few substring rules that
//! remain each name the slice that replaces them.

use std::borrow::Cow;

use axum::{
	body::Bytes, extract::{rejection::JsonRejection, FromRequest, FromRequestParts, Query, Request}, http::{request::Parts, HeaderName, StatusCode}, response::{IntoResponse, Response}, Json
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;

/// A machine-readable error condition, from the single table in `basicautomation.io/projects/weftdb/docs/release-plan` §4 (C6).
///
/// Every HTTP error this server produces names exactly one of these, and the status comes from
/// the code rather than from the call site, so one condition cannot be a `409` on one route and
/// a `503` on another.
///
/// `#[non_exhaustive]` because the set is open by design: the security, durability and tags
/// lanes add codes for conditions their slices introduce. A client matches on the string
/// form, not on this enum, so adding a code is not a breaking change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Code {
	// ── 400 ────────────────────────────────────────────────────────────────────────
	/// The request is malformed in a way none of the more specific codes describes.
	BadRequest,
	/// A JSON body did not parse, or was not an object of the expected shape.
	InvalidJson,
	/// The aspect name is not one the store can address as a file name.
	InvalidAspectName,
	/// A decimal literal is outside the plain-form domain the store accepts.
	DecimalOutOfRange,
	/// A value that must be finite (`NaN`, `inf`) was supplied or produced.
	NotFinite,
	/// Credentials were put in the query string, where they land in logs and proxies.
	CredentialsInQuery,
	/// A tag name or value is outside the tag grammar.
	InvalidTag,
	/// A selector matched more than one series where exactly one was required.
	AmbiguousSeries,
	/// Reserved: the request asked for tags where they cannot be stored. Since TAG-11
	/// every ingest route accepts tags, so nothing answers with it today; the code stays
	/// in the table so a later refusal of this kind keeps its documented name.
	TagsUnsupported,
	/// The request would create or touch more series than the configured cap allows.
	SeriesLimit,
	// ── 401 ────────────────────────────────────────────────────────────────────────
	/// No credentials, or credentials this server does not accept (`WWW-Authenticate`).
	Unauthenticated,
	// ── 403 ────────────────────────────────────────────────────────────────────────
	/// Authenticated, but not permitted for this route or role.
	Forbidden,
	/// The `Host` header names something this loopback-bound server will not answer to.
	HostNotAllowed,
	/// A state-changing request from a web origin the server does not trust.
	CrossOriginWrite,
	/// A request that arrived through a proxy without the authentication that requires.
	ProxiedRequestRequiresAuth,
	// ── 404 ────────────────────────────────────────────────────────────────────────
	/// No route matches the method and path.
	RouteNotFound,
	/// The addressed aspect does not exist in this store.
	AspectNotFound,
	/// No benchmark run manifest has the addressed run id (`GET /bench/runs/{id}`).
	RunNotFound,
	/// The segment id the maintenance route named does not exist in the aspect.
	SegmentNotFound,
	// ── 405 ────────────────────────────────────────────────────────────────────────
	/// The path is a route but the method is not one it serves (`Allow` header).
	MethodNotAllowed,
	// ── 408 ────────────────────────────────────────────────────────────────────────
	/// The request body did not arrive within the body deadline.
	BodyTimeout,
	// ── 409 ────────────────────────────────────────────────────────────────────────
	/// The request contradicts the aspect's declared schema.
	SchemaConflict,
	/// The name the request would create is already taken.
	AlreadyExists,
	/// Another operation holds the resource; retry later (`Retry-After`).
	Busy,
	/// An `Idempotency-Key` was reused with a different request body.
	IdempotencyConflict,
	/// The segment the maintenance route named is not time-sorted (#1017).
	SegmentNotSorted,
	// ── 410 ────────────────────────────────────────────────────────────────────────
	/// A cursor refers to a snapshot the server no longer holds.
	CursorStale,
	// ── 413 ────────────────────────────────────────────────────────────────────────
	/// The body exceeds the ingest byte cap (`limit`).
	PayloadTooLarge,
	/// The body carries more rows than the row cap allows.
	TooManyRows,
	// ── 415 ────────────────────────────────────────────────────────────────────────
	/// The body's content type is not one this route decodes.
	UnsupportedMediaType,
	// ── 422 ────────────────────────────────────────────────────────────────────────
	/// The request is well-formed but its result would exceed a response cap (`limit`).
	ResultTooLarge,
	/// A value cannot be represented in the aspect's physical type.
	ValueNotRepresentable,
	// ── 500 ────────────────────────────────────────────────────────────────────────
	/// A server-side failure with no more specific code; the cause is logged, not sent.
	Internal,
	/// A write did not commit, so the store was not modified and retrying is safe
	/// (`committed: false`).
	CommitFailed,
	/// A stored frame could not be decoded (the store's data, not the caller's request).
	FrameUndecodable,
	/// A stored row's series identity does not match the aspect's binding.
	SeriesBindingMismatch,
	// ── 503 ────────────────────────────────────────────────────────────────────────
	/// The route needs a subsystem this server was started without.
	Unconfigured,
	/// The process is up but has not finished becoming able to serve.
	NotReady,
	/// The store on disk uses a format this binary will not open.
	IncompatibleStore,
	/// The audit log could not be written, and the route requires that it was.
	AuditUnavailable,
	/// Admission control rejected the request to protect the store (`Retry-After`).
	Overloaded,
	/// The server cannot say whether a write committed; retrying needs care.
	OutcomeUnknown,
	/// The store is poisoned and refuses work until an operator intervenes.
	Poisoned,
	// A maintenance pass’s own output plan exceeded the operator’s per-operation byte
	// budget (`WEFT_MAINTENANCE_MAX_OUTPUT_BYTES`), so the pass was refused before it read
	// anything and the aspect kept the segments it had. A 5xx because nothing about the request
	// is wrong: the ceiling is operator configuration, and only raising it or splitting the group
	// by hand lets the same call through. Unlike `overloaded` this carries no `Retry-After` —
	// waiting changes nothing, so a delay would only send the caller back into the identical refusal.
	OverBudget,
	// ── 504 ────────────────────────────────────────────────────────────────────────
	/// The query or ingest exceeded its deadline.
	QueryTimeout,
	// ── 507 ────────────────────────────────────────────────────────────────────────
	/// The filesystem cannot accept the write without risking a full disk.
	InsufficientStorage,
}
impl Code {
	/// The wire form of the code: the string a client branches on, exactly as the §4 table
	/// spells it.
	#[must_use]
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::BadRequest => "bad_request",
			Self::InvalidJson => "invalid_json",
			Self::InvalidAspectName => "invalid_aspect_name",
			Self::DecimalOutOfRange => "decimal_out_of_range",
			Self::NotFinite => "not_finite",
			Self::CredentialsInQuery => "credentials_in_query",
			Self::InvalidTag => "invalid_tag",
			Self::AmbiguousSeries => "ambiguous_series",
			Self::TagsUnsupported => "tags_unsupported",
			Self::SeriesLimit => "series_limit",
			Self::Unauthenticated => "unauthenticated",
			Self::Forbidden => "forbidden",
			Self::HostNotAllowed => "host_not_allowed",
			Self::CrossOriginWrite => "cross_origin_write",
			Self::ProxiedRequestRequiresAuth => "proxied_request_requires_auth",
			Self::RouteNotFound => "route_not_found",
			Self::AspectNotFound => "aspect_not_found",
			Self::RunNotFound => "run_not_found",
			Self::SegmentNotFound => "segment_not_found",
			Self::MethodNotAllowed => "method_not_allowed",
			Self::BodyTimeout => "body_timeout",
			Self::SchemaConflict => "schema_conflict",
			Self::AlreadyExists => "already_exists",
			Self::Busy => "busy",
			Self::IdempotencyConflict => "idempotency_conflict",
			Self::SegmentNotSorted => "segment_not_sorted",
			Self::CursorStale => "cursor_stale",
			Self::PayloadTooLarge => "payload_too_large",
			Self::TooManyRows => "too_many_rows",
			Self::UnsupportedMediaType => "unsupported_media_type",
			Self::ResultTooLarge => "result_too_large",
			Self::ValueNotRepresentable => "value_not_representable",
			Self::Internal => "internal",
			Self::CommitFailed => "commit_failed",
			Self::FrameUndecodable => "frame_undecodable",
			Self::SeriesBindingMismatch => "series_binding_mismatch",
			Self::Unconfigured => "unconfigured",
			Self::NotReady => "not_ready",
			Self::IncompatibleStore => "incompatible_store",
			Self::AuditUnavailable => "audit_unavailable",
			Self::Overloaded => "overloaded",
			Self::OutcomeUnknown => "outcome_unknown",
			Self::Poisoned => "poisoned",
			Self::QueryTimeout => "query_timeout",
			Self::OverBudget => "over_budget",
			Self::InsufficientStorage => "insufficient_storage",
		}
	}

	/// The status this code is sent with. The pairing is fixed by the §4 table and asserted
	/// by `the_table_pairs_every_code_with_the_status_the_plan_gives_it`, so a call site
	/// cannot pick its own status: choosing the code chooses the status.
	#[must_use]
	pub const fn status(self) -> StatusCode {
		match self {
			Self::BadRequest | Self::InvalidJson | Self::InvalidAspectName | Self::DecimalOutOfRange | Self::NotFinite | Self::CredentialsInQuery | Self::InvalidTag | Self::AmbiguousSeries | Self::TagsUnsupported | Self::SeriesLimit => StatusCode::BAD_REQUEST,
			Self::Unauthenticated => StatusCode::UNAUTHORIZED,
			Self::Forbidden | Self::HostNotAllowed | Self::CrossOriginWrite | Self::ProxiedRequestRequiresAuth => StatusCode::FORBIDDEN,
			Self::RouteNotFound | Self::AspectNotFound | Self::RunNotFound | Self::SegmentNotFound => StatusCode::NOT_FOUND,
			Self::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
			Self::BodyTimeout => StatusCode::REQUEST_TIMEOUT,
			Self::SchemaConflict | Self::AlreadyExists | Self::Busy | Self::IdempotencyConflict | Self::SegmentNotSorted => StatusCode::CONFLICT,
			Self::CursorStale => StatusCode::GONE,
			Self::PayloadTooLarge | Self::TooManyRows => StatusCode::PAYLOAD_TOO_LARGE,
			Self::UnsupportedMediaType => StatusCode::UNSUPPORTED_MEDIA_TYPE,
			Self::ResultTooLarge | Self::ValueNotRepresentable => StatusCode::UNPROCESSABLE_ENTITY,
			Self::Internal | Self::CommitFailed | Self::FrameUndecodable | Self::SeriesBindingMismatch => StatusCode::INTERNAL_SERVER_ERROR,
			Self::Unconfigured | Self::NotReady | Self::IncompatibleStore | Self::AuditUnavailable | Self::Overloaded | Self::OutcomeUnknown | Self::Poisoned | Self::OverBudget => StatusCode::SERVICE_UNAVAILABLE,
			Self::QueryTimeout => StatusCode::GATEWAY_TIMEOUT,
			Self::InsufficientStorage => StatusCode::INSUFFICIENT_STORAGE,
		}
	}

	/// The one sentence a `5xx` client is allowed to see for this code. The real cause goes
	/// to the log; this is what the body carries. Kept free of anything that names a path,
	/// a subsystem version, or an internal type.
	pub(crate) const fn redacted_message(self) -> &'static str {
		match self {
			Self::Internal => "the server could not complete the request",
			Self::CommitFailed => "the write did not commit and the store was not modified",
			Self::FrameUndecodable => "the server could not decode data it has on disk",
			Self::SeriesBindingMismatch => "the server found stored rows that do not match their series",
			Self::Unconfigured => "a subsystem this route needs is not configured on this server",
			Self::NotReady => "the server is not ready to serve requests yet",
			Self::IncompatibleStore => "the store on disk uses a format this server cannot open",
			Self::AuditUnavailable => "the server could not record the request in its audit log",
			Self::Overloaded => "the server is at its admission limit",
			Self::OutcomeUnknown => "the server cannot say whether the write committed",
			Self::Poisoned => "the store is quarantined and needs an operator",
			Self::QueryTimeout => "the server gave up on the operation at its deadline",
			Self::OverBudget => "the server could not admit this request without exceeding a resource budget",
			Self::InsufficientStorage => "the server's filesystem cannot take the write safely",
			// A 4xx message is written for the caller and is never a cause string, so it is
			// sent as the call site wrote it.
			_ => "the request was refused",
		}
	}
}

/// The `request_id` carrier between [`ApiError::into_response`] and
/// [`trace::request_span`](crate::trace), which is the only place that knows the id. The
/// marker is set on the response, consumed (and removed) by the middleware, which adds
/// `request_id` to the JSON body. It is internal: it never survives the middleware, so a
/// client sees the envelope and the `x-request-id` header, not this.
pub(crate) const ENVELOPE_MARKER: HeaderName = HeaderName::from_static("x-weft-error-envelope");

/// One error on the HTTP surface: a [`Code`], a message, and the optional envelope fields.
///
/// Handlers return it (`Result<…, ApiError>`) and axum renders it. The four constructors
/// cover almost every call site; the `with_*` builders add the envelope's optional fields.
#[derive(Debug)]
pub struct ApiError {
	code: Code,
	message: String,
	details: Option<Value>,
	limit: Option<u64>,
	committed: Option<bool>,
	retry_after: Option<u32>,
	/// A `5xx` cause to log, kept off the wire by [`redacted_message`](Code::redacted_message).
	cause: Option<String>,
}

impl ApiError {
	/// An error with the code's status and a message written for the caller.
	#[must_use]
	pub fn new(code: Code, message: impl Into<String>) -> Self {
		Self { code, message: message.into(), details: None, limit: None, committed: None, retry_after: None, cause: None }
	}

	/// Attach structured facts to the envelope (`details`) — a rejected name, a row index.
	#[must_use]
	pub fn with_details(mut self, details: impl Into<Value>) -> Self {
		self.details = Some(details.into());
		self
	}

	/// Name the cap the request hit (`limit`), so a client reads the number instead of
	/// parsing it out of the sentence.
	#[must_use]
	pub const fn with_limit(mut self, limit: u64) -> Self {
		self.limit = Some(limit);
		self
	}

	/// Send `Retry-After`. The §4 table pairs it with `busy` and `overloaded`; the value is
	/// the waiting budget the handler actually used, not an invented backoff.
	#[must_use]
	pub const fn with_retry_after(mut self, seconds: u32) -> Self {
		self.retry_after = Some(seconds);
		self
	}

	/// A write that did not commit: the body says `committed: false`, which is what makes a
	/// retry obviously safe without the caller reasoning about the store.
	#[must_use]
	pub fn commit_failed(message: impl Into<String>) -> Self {
		let mut err = Self::new(Code::CommitFailed, message);
		err.committed = Some(false);
		err
	}

	/// A server-side failure: `detail` is the cause (an `anyhow` chain, a driver message).
	/// It is logged under its code and never reaches the client, which gets the fixed sentence
	/// its code carries (`Code::redacted_message`).
	#[must_use]
	pub fn internal(detail: impl std::fmt::Display) -> Self {
		Self::server(Code::Internal, detail)
	}

	/// A server-side failure under a specific `5xx` code — for the cases the table names more
	/// precisely than `internal` (`incompatible_store`, `frame_undecodable`, `poisoned`). As
	/// with [`internal`](Self::internal), `detail` is logged and the client gets the code's
	/// fixed sentence.
	#[must_use]
	pub fn server(code: Code, detail: impl std::fmt::Display) -> Self {
		debug_assert!(code.status().is_server_error(), "ApiError::server is for the 5xx codes; {code:?} answers {}", code.status().as_u16());
		let detail = detail.to_string();
		tracing::error!(code = code.as_str(), cause = %detail, "request failed on the server side");
		Self { code, message: String::new(), details: None, limit: None, committed: None, retry_after: None, cause: Some(detail) }
	}

	/// A caller-side problem the table has no more specific name for.
	/// [`server`](Self::server) without its per-request error line, for a `5xx` whose
	/// condition is logged where it changes state rather than per request — the disk
	/// guard's refusal, which a retrying client would otherwise turn into one error line
	/// per attempt. The cause still reaches an operator-detail route.
	#[must_use]
	pub fn server_logged_elsewhere(code: Code, detail: impl std::fmt::Display) -> Self {
		debug_assert!(code.status().is_server_error(), "ApiError::server_logged_elsewhere is for the 5xx codes; {code:?} answers {}", code.status().as_u16());
		Self { code, message: String::new(), details: None, limit: None, committed: None, retry_after: None, cause: Some(detail.to_string()) }
	}

	pub fn bad_request(message: impl Into<String>) -> Self {
		Self::new(Code::BadRequest, message)
	}

	/// The aspect in the path is not one this store has.
	pub fn aspect_not_found(message: impl Into<String>) -> Self {
		Self::new(Code::AspectNotFound, message)
	}

	/// The route asked for the segment store and this server was started without one.
	#[must_use = "a refusal is returned to the caller; constructing and dropping one does nothing"]
	pub fn unconfigured() -> Self {
		Self::unconfigured_subsystem("segment_store", "WEFT_SEGMENT_STORE_ROOT")
	}

	/// The route asked for `subsystem` and this server was started without it. The
	/// `5xx` sentence is the code's fixed one, so which subsystem, and the variable that
	/// enables it, travel in `details`.
	#[must_use = "a refusal is returned to the caller; constructing and dropping one does nothing"]
	pub fn unconfigured_subsystem(subsystem: &'static str, enabled_by: &'static str) -> Self {
		Self::new(Code::Unconfigured, format!("{subsystem} is not configured on this server; set {enabled_by} to enable it")).with_details(serde_json::json!({ "subsystem": subsystem, "enabled_by": enabled_by }))
	}

	/// No benchmark run manifest has the addressed run id.
	pub fn run_not_found(message: impl Into<String>) -> Self {
		Self::new(Code::RunNotFound, message)
	}

	/// The request collides with the same thing existing, under a different definition.
	pub fn schema_conflict(message: impl Into<String>) -> Self {
		Self::new(Code::SchemaConflict, message)
	}

	/// The thing the request would create is already there.
	pub fn already_exists(message: impl Into<String>) -> Self {
		Self::new(Code::AlreadyExists, message)
	}

	/// Another operation held what this request needed for longer than it would wait.
	pub fn busy(message: impl Into<String>) -> Self {
		Self::new(Code::Busy, message)
	}

	/// The code this error will be sent with.
	#[must_use]
	pub const fn code(&self) -> Code {
		self.code
	}

	/// The message as the call site wrote it (for a `5xx`, the cause that the body does not
	/// carry) — for logs and tests.
	#[must_use]
	pub fn message(&self) -> &str {
		self.cause.as_deref().unwrap_or(&self.message)
	}

	/// The message that goes on the wire: the call site's for a `4xx`, the code's fixed
	/// sentence for a `5xx`.
	#[must_use]
	fn wire_message(&self) -> Cow<'static, str> {
		if self.code.status().is_server_error() {
			Cow::Borrowed(self.code.redacted_message())
		} else {
			Cow::Owned(self.message.clone())
		}
	}
}

/// The envelope as it goes on the wire. Field order matches the plan's envelope; absent
/// optional fields are absent, not `null`, so a client can tell "no limit applies" from
/// "the limit is zero".
#[derive(Debug, Serialize)]
struct Envelope {
	error: Cow<'static, str>,
	code: &'static str,
	#[serde(skip_serializing_if = "Option::is_none")]
	details: Option<Value>,
	#[serde(skip_serializing_if = "Option::is_none")]
	limit: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	committed: Option<bool>,
}

impl IntoResponse for ApiError {
	fn into_response(self) -> Response {
		let status = self.code.status();
		let body = Envelope { error: self.wire_message(), code: self.code.as_str(), details: self.details, limit: self.limit, committed: self.committed };
		let mut response = (status, Json(body)).into_response();
		if let Some(seconds) = self.retry_after {
			response.headers_mut().insert(axum::http::header::RETRY_AFTER, axum::http::HeaderValue::from(seconds));
		}
		// Tell the request middleware this body is ours, so it can add `request_id`.
		response.headers_mut().insert(&ENVELOPE_MARKER, axum::http::HeaderValue::from_static("1"));
		response
	}
}

/// A JSON body extractor that answers a bad body with the envelope.
///
/// axum's own `Json` rejection is already JSON, but it is a different shape (no `code`), and
/// its text is a serde message with column offsets. Handlers take
/// `StrictJson(body): StrictJson<MyBody>` so the extracted value binds exactly as before.
#[derive(Debug)]
pub struct StrictJson<T>(pub T);

impl<T, S> FromRequest<S> for StrictJson<T>
where
	T: DeserializeOwned,
	S: Send + Sync,
{
	type Rejection = ApiError;

	async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
		let rejection = match Json::<T>::from_request(request, state).await {
			Ok(Json(value)) => return Ok(Self(value)),
			Err(rejection) => rejection,
		};
		// Three different complaints from one extractor, and the table keeps them apart: the
		// client either sent the wrong kind of document, sent a document it cannot read —
		// or sent more document than the route accepts.
		//
		// `JsonRejection` is a non-exhaustive composite enum upstream, so every case that is not
		// a content-type complaint — a syntax error, a body that does not match this endpoint's
		// shape, a body the connection cut short — is reported as a bad body. The length-limit
		// case is D-S14's: the ingest routes' `WEFT_MAX_INGEST_BYTES` cap (the one body cap,
		// C11) rides on them as a body limit, and §4 pairs an over-limit body with
		// `413 payload_too_large` and the limit that refused it.
		if let JsonRejection::BytesRejection(bytes) = &rejection {
			if error_chain_has_length_limit(bytes) {
				let limit = request_limit(&rejection);
				let mut error = ApiError::new(Code::PayloadTooLarge, rejection.body_text());
				if let Some(limit) = limit {
					error = error.with_limit(limit);
				}
				return Err(error);
			}
		}
		let code = match rejection {
			JsonRejection::MissingJsonContentType(_) => Code::UnsupportedMediaType,
			_ => Code::InvalidJson,
		};
		Err(ApiError::new(code, rejection.body_text()))
	}
}

/// Whether a body rejection's error chain bottoms out in axum's
/// length-limit rejection (the composite rejections wrap it two levels
/// deep: `BytesRejection` → `FailedToBufferBody` → `LengthLimitError`).
fn error_chain_has_length_limit(error: &(dyn std::error::Error + 'static)) -> bool {
	let mut current = Some(error);
	while let Some(link) = current {
		if link.is::<axum::extract::rejection::LengthLimitError>() {
			return true;
		}
		current = link.source();
	}
	false
}

/// The byte limit a length-limit rejection names, when the rejection's
/// own text carries it (axum renders the limit into the message). The
/// envelope's `limit` field is optional in §4, so an unparseable text
/// simply omits it rather than inventing a number.
fn request_limit(rejection: &JsonRejection) -> Option<u64> {
	let text = rejection.body_text();
	let start = text.find("maximum of ")? + "maximum of ".len();
	let digits: String = text[start..].chars().take_while(char::is_ascii_digit).collect();
	digits.parse().ok()
}

/// Whether `err`'s chain contains an [`io::Error`] that signals a disk-full condition:
/// [`ErrorKind::StorageFull`] (stable; what `ENOSPC`/`ERROR_DISK_FULL` map to) or, when
/// the error arrived through a kind-less wrapper, a raw OS error of 28 (`ENOSPC`).
fn error_chain_is_disk_full(err: &anyhow::Error) -> bool {
	err.chain().any(|cause| cause.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::StorageFull || io.raw_os_error() == Some(28)))
}

/// A raw-body extractor that answers an unbufferable body with the
/// envelope (D-S14).
///
/// The CSV/ILP/Parquet ingest handlers take the body raw, and axum's own
/// `Bytes`/`String` rejection is plain text — including its `413` for a
/// body over the route's limit, which under X-ERR must be the
/// `413 payload_too_large` envelope like every other refusal on the
/// surface. Handlers take `StrictBody(bytes): StrictBody` (or
/// [`StrictText`] for a text body) so the refusal binds exactly as
/// before, in the envelope.
#[derive(Debug)]
pub struct StrictBody(pub Bytes);

impl<S> FromRequest<S> for StrictBody
where
	S: Send + Sync,
{
	type Rejection = ApiError;

	async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
		Bytes::from_request(request, state).await.map(Self).map_err(|rejection| if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE { ApiError::new(Code::PayloadTooLarge, "the request body exceeds this route's byte limit (the ingest routes' limit is `WEFT_MAX_INGEST_BYTES`)".to_string()) } else { ApiError::new(Code::BadRequest, rejection.body_text()) })
	}
}

/// A UTF-8 text body extractor with [`StrictBody`]'s envelope refusals,
/// plus the envelope for a body that is not UTF-8 text.
#[derive(Debug)]
pub struct StrictText(pub String);

impl<S> FromRequest<S> for StrictText
where
	S: Send + Sync,
{
	type Rejection = ApiError;

	async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
		let StrictBody(bytes) = StrictBody::from_request(request, state).await?;
		String::from_utf8(bytes.to_vec()).map(Self).map_err(|_| ApiError::new(Code::BadRequest, "the request body is not valid UTF-8 text".to_string()))
	}
}

/// A query-string extractor that answers an unreadable parameter with the envelope.
///
/// Thirty-one routes take a typed `Query<T>`, and until now a parameter the endpoint could
/// not read — `?start=soon` on a read that wants an integer, or a window with the `end`
/// left out — came back as axum's plain-text `400`: not JSON, no `code`, no `request_id`.
/// Those are the most-travelled routes in the API, so the hole mattered more than the
/// `Json` one. Handlers take `StrictQuery(params): StrictQuery<MyParams>` and the value
/// binds exactly as before; the message stays axum's, because it already names the
/// offending parameter and what was wrong with it.
///
/// Like axum's `Query`, this reads the request parts rather than the body: a text endpoint
/// such as the ILP one takes a query *and* a body, and a route may only have one extractor
/// that consumes the request.
#[derive(Debug)]
pub struct StrictQuery<T>(pub T);

impl<T, S> FromRequestParts<S> for StrictQuery<T>
where
	T: DeserializeOwned,
	S: Send + Sync,
{
	type Rejection = ApiError;

	async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
		Query::<T>::from_request_parts(parts, state).await.map(|Query(value)| Self(value)).map_err(|rejection| ApiError::bad_request(rejection.body_text()))
	}
}

/// The query-string prefix that names a series tag on a stored read (TAG-10, tags D6):
/// `tag.<key>=<value>` matches tag `key` equal to `value`, and `tag.<key>=` (an empty
/// value) matches series without tag `key`.
pub const TAG_PARAM_PREFIX: &str = "tag.";

/// The query parameter that picks the selector's matching mode.
///
/// This is absent or `exact` matches
/// the series whose tags equal the valued `tag.*` parameters, `subset` matches every series
/// that carries them (other tags allowed).
///
pub const TAG_MATCH_PARAM: &str = "tag_match";

/// [`StrictQuery`] for a stored read that also takes a series selector (TAG-10).
///
/// The raw query is split before anything is bound: every `tag.<key>` parameter and the
/// one `tag_match` parameter build the [`SeriesSelector`](weftdb::SeriesSelector), and the
/// rest bind `T` exactly as [`StrictQuery`] binds it, so `deny_unknown_fields` still refuses
/// a misspelt parameter with the same message.
///
/// - No `tag.*` parameter and no `tag_match` is [`SeriesSelector::untagged`](weftdb::SeriesSelector::untagged):
///   series 0, the read every untagged client already makes.
/// - `tag.<key>=` with an empty value means the tag is absent.
/// - Matching is exact by default; `tag_match=subset` matches loosely
///   ([`SeriesSelector::new`](weftdb::SeriesSelector::new)). Any other `tag_match`, or a
///   repeated one, is `400 bad_request`.
/// - A repeated `tag.<key>`, a key or value the tag grammar refuses, and more than
///   [`MAX_TAGS`](weftdb::tags::MAX_TAGS) matchers are `400 invalid_tag` with
///   `details.tag` naming the key where there is one.
///
/// Names and values are percent-decoded as `application/x-www-form-urlencoded`, so
/// `tag%2Ehost=a` is `tag.host=a`.
#[derive(Debug)]
pub struct SelectorQuery<T>(pub T, pub weftdb::SeriesSelector);

impl<T, S> FromRequestParts<S> for SelectorQuery<T>
where
	T: DeserializeOwned + Send,
	S: Send + Sync,
{
	type Rejection = ApiError;

	fn from_request_parts(parts: &mut Parts, _state: &S) -> impl std::future::Future<Output = Result<Self, Self::Rejection>> + Send {
		std::future::ready(Self::from_parts(parts))
	}
}

impl<T: DeserializeOwned> SelectorQuery<T> {
	/// The extraction itself, which reads only the request's query string.
	fn from_parts(parts: &Parts) -> Result<Self, ApiError> {
		let (rest, selector) = split_selector(parts.uri.query().unwrap_or_default())?;
		let uri: axum::http::Uri = format!("/?{rest}").parse().map_err(|_| ApiError::bad_request("the query string is not a valid URI query".to_string()))?;
		let Query(params) = Query::<T>::try_from_uri(&uri).map_err(|rejection| ApiError::bad_request(rejection.body_text()))?;
		Ok(Self(params, selector))
	}
}

/// The `tag.*` / `tag_match` parameters of a raw query, taken apart from the rest.
struct TagParams<'q> {
	/// The pieces that are not tag parameters, still encoded.
	rest: Vec<&'q str>,
	/// Every `tag.<key>` parameter in request order: an empty value is `None`.
	matchers: Vec<(String, Option<String>)>,
	/// The one `tag_match` value, if given.
	mode: Option<String>,
}

/// Split a raw query into its tag parameters and the rest (TAG-10, shared by the
/// read-side [`SelectorQuery`] and the ingest-side [`TaggedQuery`]).
///
/// # Errors
///
/// `400 bad_request` for a repeated `tag_match`, and `400 invalid_tag` with
/// `details: {count, limit}` for more than [`MAX_TAGS`](weftdb::tags::MAX_TAGS) tag
/// parameters. A repeated key is left to the tag builder, which refuses it as
/// `TagError::DuplicateKey` (the empty-value spelling included).
fn split_tag_params(query: &str) -> Result<TagParams<'_>, ApiError> {
	let mut params = TagParams { rest: Vec::new(), matchers: Vec::new(), mode: None };
	for piece in query.split('&') {
		let (raw_name, raw_value) = piece.split_once('=').unwrap_or((piece, ""));
		let name = form_decode(raw_name);
		if name == TAG_MATCH_PARAM {
			if params.mode.is_some() {
				return Err(ApiError::bad_request(format!("`{TAG_MATCH_PARAM}` is given more than once")));
			}
			params.mode = Some(form_decode(raw_value));
		} else if let Some(key) = name.strip_prefix(TAG_PARAM_PREFIX) {
			let value = form_decode(raw_value);
			params.matchers.push((key.to_string(), (!value.is_empty()).then_some(value)));
		} else {
			params.rest.push(piece);
		}
	}
	if params.matchers.len() > weftdb::tags::MAX_TAGS {
		return Err(ApiError::new(Code::InvalidTag, format!("{} tag matchers given; a selector holds at most {}", params.matchers.len(), weftdb::tags::MAX_TAGS)).with_details(serde_json::json!({ "count": params.matchers.len(), "limit": weftdb::tags::MAX_TAGS })));
	}
	Ok(params)
}

/// Split a raw query into the pieces that are not selector parameters (rejoined, still
/// encoded) and the selector the `tag.*` / `tag_match` parameters build.
fn split_selector(query: &str) -> Result<(String, weftdb::SeriesSelector), ApiError> {
	let TagParams { rest, matchers, mode } = split_tag_params(query)?;
	let selector = match mode.as_deref() {
		None | Some("exact") if matchers.is_empty() => weftdb::SeriesSelector::untagged(),
		None | Some("exact") => weftdb::SeriesSelector::exact(matchers).map_err(|e| from_tag_error(&e))?,
		Some("subset") => weftdb::SeriesSelector::new(matchers).map_err(|e| from_tag_error(&e))?,
		Some(other) => return Err(ApiError::bad_request(format!("`{TAG_MATCH_PARAM}` must be `exact` or `subset`, not {other:?}"))),
	};
	Ok((rest.join("&"), selector))
}

/// [`StrictQuery`] for an ingest route whose body carries no tags of its own (CSV, Parquet).
///
/// The `tag.<key>=value` parameters name the one series the batch writes
/// (TAG-11), and the rest bind `T` exactly as [`StrictQuery`] binds it.
///
/// - No `tag.*` parameter is the empty [`TagSet`](weftdb::TagSet): series 0, the write
///   every untagged client already makes.
/// - The parameters are split by the same code as [`SelectorQuery`]'s, so the encoding,
///   the repeated-key refusal and the [`MAX_TAGS`](weftdb::tags::MAX_TAGS) cap read
///   the same on both sides.
/// - A write names a series, it does not match one: an empty value (`tag.k=`), a reserved
///   `__` key, or any key or value the grammar refuses is `400 invalid_tag`, and
///   `tag_match` is `400 bad_request`.
#[derive(Debug)]
pub struct TaggedQuery<T>(pub T, pub weftdb::TagSet);

impl<T, S> FromRequestParts<S> for TaggedQuery<T>
where
	T: DeserializeOwned + Send,
	S: Send + Sync,
{
	type Rejection = ApiError;

	fn from_request_parts(parts: &mut Parts, _state: &S) -> impl std::future::Future<Output = Result<Self, Self::Rejection>> + Send {
		std::future::ready(Self::from_parts(parts))
	}
}

impl<T: DeserializeOwned> TaggedQuery<T> {
	/// The extraction itself, which reads only the request's query string.
	fn from_parts(parts: &Parts) -> Result<Self, ApiError> {
		let TagParams { rest, matchers, mode } = split_tag_params(parts.uri.query().unwrap_or_default())?;
		if mode.is_some() {
			return Err(ApiError::bad_request(format!("`{TAG_MATCH_PARAM}` is a read option; an ingest names its series exactly with `{TAG_PARAM_PREFIX}<key>=value`")));
		}
		// An empty value reaches the builder as `""`, which it refuses as
		// `TagError::EmptyValue` naming the key.
		let tags = weftdb::TagSet::from_pairs(matchers.iter().map(|(key, value)| (key.as_str(), value.as_deref().unwrap_or_default()))).map_err(|e| from_tag_error(&e))?;
		let uri: axum::http::Uri = format!("/?{}", rest.join("&")).parse().map_err(|_| ApiError::bad_request("the query string is not a valid URI query".to_string()))?;
		let Query(params) = Query::<T>::try_from_uri(&uri).map_err(|rejection| ApiError::bad_request(rejection.body_text()))?;
		Ok(Self(params, tags))
	}
}

/// Decode one `application/x-www-form-urlencoded` component: `+` is a space and `%XX` a
/// byte; a malformed escape stays as written, and bytes that are not UTF-8 are replaced
/// with U+FFFD (which the tag grammar then refuses as a key, and a value keeps).
fn form_decode(raw: &str) -> String {
	/// The value of one hex digit, or `None` for any other byte.
	const fn hex(byte: u8) -> Option<u8> {
		match byte {
			b'0'..=b'9' => Some(byte - b'0'),
			b'a'..=b'f' => Some(byte - b'a' + 10),
			b'A'..=b'F' => Some(byte - b'A' + 10),
			_ => None,
		}
	}
	let bytes = raw.as_bytes();
	let mut out = Vec::with_capacity(bytes.len());
	let mut i = 0;
	while let Some(&byte) = bytes.get(i) {
		match byte {
			b'+' => out.push(b' '),
			b'%' => {
				if let (Some(high), Some(low)) = (bytes.get(i + 1).copied().and_then(hex), bytes.get(i + 2).copied().and_then(hex)) {
					out.push(high << 4 | low);
					i += 3;
					continue;
				}
				out.push(b'%');
			}
			other => out.push(other),
		}
		i += 1;
	}
	String::from_utf8_lossy(&out).into_owned()
}

/// Map a [`TagError`](weftdb::TagError) to the §4 envelope (TAG-10).
///
/// A variant that only a request can produce — a key or value the grammar refuses, a key
/// given twice, too many tags — is the caller's `400 invalid_tag`, with `details.tag`
/// naming the key where the variant has one (the shape `ingest` refusals already use).
/// [`UnsortedKeys`](weftdb::TagError::UnsortedKeys),
/// [`MissingSeparator`](weftdb::TagError::MissingSeparator) and
/// [`ValueNotUtf8`](weftdb::TagError::ValueNotUtf8) can only come from canonical bytes the
/// store read back, so they are the server's `500 series_binding_mismatch`. A variant a
/// later version adds is treated as input.
#[must_use]
pub fn from_tag_error(error: &weftdb::TagError) -> ApiError {
	use weftdb::TagError as E;
	let key = match error {
		E::UnsortedKeys { .. } | E::MissingSeparator { .. } | E::ValueNotUtf8 { .. } => return ApiError::server(Code::SeriesBindingMismatch, error.to_string()),
		E::KeyTooLong { key, .. } | E::InvalidKey { key, .. } | E::ReservedKey { key, .. } | E::EmptyValue { key, .. } | E::ValueTooLong { key, .. } | E::ControlCharacter { key, .. } | E::DuplicateKey { key, .. } => Some(key.as_str()),
		E::EmptyKey => Some(""),
		_ => None,
	};
	let refusal = ApiError::new(Code::InvalidTag, error.to_string());
	match key {
		Some(key) => refusal.with_details(serde_json::json!({ "tag": key })),
		None => refusal,
	}
}

// ── classification: a library failure mapped by type, never by its message ────────

/// Map a library failure from a **read or export** route to the envelope its condition has
/// in the §4 table.
///
/// The direction is the caller's to state, because one library error means different things
/// in the two directions: a [`weft_arrow::ConvertError`] on an ingest route is a body the
/// caller sent us (their problem, `400`), and the same variant on an export route is our own
/// encoder failing (ours, `500`). Everything direction-free — a name the store cannot
/// address, a batch that will not seal, a store this binary cannot open — is decided by
/// `classify_typed`, which both classifiers consult first.
#[must_use]
pub fn classify_read(err: &anyhow::Error) -> ApiError {
	if let Some(api) = classify_typed(err) {
		return api;
	}
	// The last message-matching rule on the read path. `SegmentStore::require_schema`
	// is typed since D-S13 (`StoreError::UnknownAspect`, classified above), so this
	// line remains only for `weft-arrow-store`'s schema lookup, which still reports
	// an undeclared aspect as an `anyhow` sentence rather than a typed error.
	if err.to_string().contains("no declared schema") {
		return ApiError::aspect_not_found(err.to_string());
	}
	// A filesystem write that failed because the disk is full.
	if error_chain_is_disk_full(err) {
		return ApiError::server(Code::InsufficientStorage, err);
	}
	// Anything else here failed inside the server — a decoder on our own frame, a driver
	// message, an Arrow write. The cause is logged and the client keeps the generic sentence.
	ApiError::internal(err)
}

/// A value in an ingest body that has no decimal form (ROB-7).
///
/// The same word the read side uses (`downsample`, `interpolate`) for the same
/// condition, so one client-side fix — drop or replace the sample — serves both
/// directions. `what` says which value, in the format's own terms.
#[must_use]
pub fn non_finite_value(what: impl std::fmt::Display) -> ApiError {
	ApiError::new(Code::NotFinite, format!("{what} is not a finite number; WeftDB values are exact decimals, so NaN and infinity have no representation to store"))
}

/// A decoded ingest body over the row cap (`WEFT_MAX_INGEST_ROWS`, ROB-7 / plan C11).
///
/// Counted on the decoded columns rather than the body, because the cap bounds the
/// rows the seal has to write, not the bytes that arrived.
#[must_use]
pub fn too_many_ingest_rows(rows: usize, limit: usize) -> ApiError {
	ApiError::new(Code::TooManyRows, format!("this body decodes to {rows} rows, over the {limit}-row ingest limit; split it into smaller batches or raise `WEFT_MAX_INGEST_ROWS`")).with_limit(u64::try_from(limit).unwrap_or(u64::MAX))
}

/// A decoded ingest body over the decoded-byte cap (`WEFT_MAX_INGEST_DECODED_BYTES`,
/// ROB-7 / plan C11). A body cap cannot bound this: a Parquet body is compressed.
#[must_use]
pub fn decoded_too_large(decoded: u64, limit: u64) -> ApiError {
	ApiError::new(Code::PayloadTooLarge, format!("this body decodes to about {} MiB of columns, over the {} MiB decoded limit; split it into smaller batches or raise `WEFT_MAX_INGEST_DECODED_BYTES`", decoded / (1024 * 1024), limit / (1024 * 1024))).with_limit(limit)
}

/// Map a library failure from an **ingest** route: the bytes being refused came from the
/// caller, so a decode failure is theirs (`4xx`) rather than ours.
#[must_use]
pub fn classify_ingest(err: &anyhow::Error) -> ApiError {
	if let Some(api) = classify_typed(err) {
		return api;
	}
	// A batch we could not read names what to fix, variant by variant.
	if let Some(e) = err.downcast_ref::<weft_arrow::ConvertError>() {
		return match e {
			weft_arrow::ConvertError::MissingColumn(c) => ApiError::bad_request(format!("the record batch has no `{c}` column; a WeftDB batch carries `timestamp` and `value`")),
			weft_arrow::ConvertError::WrongType { column, expected } => ApiError::bad_request(format!("column `{column}` is not the Arrow type WeftDB reads here ({expected})")),
			weft_arrow::ConvertError::MissingMetadata(k) => ApiError::bad_request(format!("the batch schema carries no `{k}` metadata, which says how to read its timestamps")),
			weft_arrow::ConvertError::UnknownTimeUnit(s) => ApiError::bad_request(format!("the batch schema names time unit `{s}`, which WeftDB does not use (the units are s, ms, us, ns)")),
			weft_arrow::ConvertError::DecimalOutOfRange { digits } => decimal_out_of_range_refusal(*digits),
			// A `NaN` or infinity in a Parquet body: the strict decode (ROB-7) names
			// the row, and the code says why the row cannot be stored at all.
			weft_arrow::ConvertError::NonFinite { column, row } => ApiError::new(Code::NotFinite, format!("row {row} of column `{column}` is not a finite number; WeftDB values are exact decimals, so NaN and infinity have no representation to store")),
			// An empty batch set is a request that carried a schema-less body, and a failed
			// segment rebuild means the two columns disagreed — both are the batch's doing.
			_ => ApiError::bad_request(e.to_string()),
		};
	}
	let message = err.to_string();
	if message.contains("no declared schema") {
		return ApiError::aspect_not_found(message);
	}
	// `weft-arrow-store`'s own `require_sorted` check bails with a sentence where the seal path
	// produces the typed `SealError::OutOfOrder`. Same condition, so the same code — and the
	// ingest lane types it (D-S10/D-S14) rather than the router lane rewriting a library call.
	if message.contains("out-of-order timestamp") {
		return ApiError::bad_request(message);
	}
	// A filesystem write that failed because the disk is full (ENOSPC / ERROR_DISK_FULL)
	// is the §4 507 `insufficient_storage` — the only 5xx code for a condition the
	// caller's next action (free space or move the store) determines.
	if error_chain_is_disk_full(err) {
		return ApiError::server(Code::InsufficientStorage, err);
	}
	ApiError::internal(err)
}

/// The §4 `decimal_out_of_range` refusal (ROB-6): a decimal whose plain form
/// exceeds the one decimal domain ([`weft_physical_type::MAX_PLAIN_DIGITS`]
/// digits). The digit count travels in `details` and the bound in `limit`,
/// so a client fixes the value without parsing a sentence.
pub(crate) fn decimal_out_of_range_refusal(digits: usize) -> ApiError {
	ApiError::new(Code::DecimalOutOfRange, format!("a decimal's plain form has {digits} digits, over the {}-digit bound", weft_physical_type::MAX_PLAIN_DIGITS)).with_details(serde_json::json!({ "digits": digits })).with_limit(u64::try_from(weft_physical_type::MAX_PLAIN_DIGITS).unwrap_or(u64::MAX))
}

/// Map a failed [`weft_physical_type::parse_decimal`] at a parse site: the
/// caller's own `invalid` error for text that is not a decimal at all, and
/// the `decimal_out_of_range` refusal for a decimal outside the domain.
pub(crate) fn decimal_error(error: &weft_physical_type::ParseDecimalError, invalid: ApiError) -> ApiError {
	match error {
		weft_physical_type::ParseDecimalError::Invalid => invalid,
		weft_physical_type::ParseDecimalError::OutOfRange(e) => decimal_out_of_range_refusal(e.digits),
	}
}

/// The §4 `invalid_aspect_name` refusal: the offending name and the rule it broke travel in
/// `details`, so a client fixes the name without parsing a sentence. This is also what the
/// declare route raises directly, before the store is involved at all.
pub(crate) fn aspect_name_refusal(error: &weftdb::InvalidAspectName) -> ApiError {
	ApiError::new(Code::InvalidAspectName, error.to_string()).with_details(serde_json::json!({ "aspect": error.name(), "reason": error.reason().to_string() }))
}

/// The classification both directions share: downcast the chain for each error type whose
/// condition the §4 table names, and answer `None` when nothing typed matched. The control
/// plane (declare) uses this pass alone, because a route that never looked a schema up must
/// not be sent a `404` by the one message rule the read path still carries.
pub(crate) fn classify_typed(err: &anyhow::Error) -> Option<ApiError> {
	// A name the store cannot address as a file.
	if let Some(e) = err.downcast_ref::<weftdb::InvalidAspectName>() {
		return Some(aspect_name_refusal(e));
	}
	// A frame on disk that this build could not decode. The fault class decides the status,
	// not the decoder's words: a frame written by a newer build is a store this binary must
	// refuse (C5 sends `incompatible_store`, and the operator's next step is the binary, not
	// the file), while damage or a frame needing an extension or codec this build lacks is
	// `frame_undecodable`. Neither is ever derived from the message, which is kept
	// byte-for-byte what these sites have always logged.
	if let Some(e) = err.downcast_ref::<weftdb::FrameFaultError>() {
		return Some(from_frame_fault(e));
	}
	// The store's typed errors (X-ERR, with D-S13's ingest variants). The
	// ingest conditions have their own §4 codes; what remains is a store on
	// disk this binary cannot open: exit `65` for a CLI, `503
	// incompatible_store` here, and the same code for every such reason
	// (newer layout, unreadable `STORE_FORMAT`).
	if let Some(e) = err.downcast_ref::<weftdb::StoreError>() {
		return Some(match e {
			weftdb::StoreError::UnknownAspect { .. } => ApiError::aspect_not_found(e.to_string()),
			weftdb::StoreError::UnknownSegment { .. } => ApiError::new(Code::SegmentNotFound, e.to_string()),
			weftdb::StoreError::UnsortedSegment { .. } => ApiError::new(Code::SegmentNotSorted, e.to_string()),
			weftdb::StoreError::DeclarationConflict { .. } | weftdb::StoreError::UpsertKeysConflict { .. } => ApiError::new(Code::SchemaConflict, e.to_string()),
			weftdb::StoreError::IdempotencyConflict { .. } => ApiError::new(Code::IdempotencyConflict, e.to_string()),
			weftdb::StoreError::GroupsUnsupported { .. } => ApiError::new(Code::TagsUnsupported, e.to_string()),
			weftdb::StoreError::SeriesLimit { .. } => ApiError::new(Code::SeriesLimit, e.to_string()),
			weftdb::StoreError::AmbiguousSeries { .. } => ApiError::new(Code::AmbiguousSeries, e.to_string()),
			weftdb::StoreError::ReservedTagKey { .. } => ApiError::new(Code::InvalidTag, e.to_string()),
			// A tag outside the aspect's declared upsert keys is the caller's tag to fix.
			weftdb::StoreError::NotAnUpsertKey { key, .. } => ApiError::new(Code::InvalidTag, e.to_string()).with_details(serde_json::json!({ "tag": key, "reason": "not an upsert key" })),
			weftdb::StoreError::IngestValueOutOfRange { digits, .. } => decimal_out_of_range_refusal(*digits),
			// The store's own decision 12 read bounds (ROB-13): the same
			// `422 result_too_large` the read ceilings answer with (ROB-12),
			// carrying the cap — the store's refusal is the one an unbounded
			// stored downsample meets, since its grid cannot be counted from
			// the request alone.
			weftdb::StoreError::DownsampleTooLarge { limit, .. } | weftdb::StoreError::PointBatchTooLarge { limit, .. } => ApiError::new(Code::ResultTooLarge, e.to_string()).with_limit(u64::try_from(*limit).unwrap_or(u64::MAX)),
			weftdb::StoreError::EmptyIngestBatch { .. } | weftdb::StoreError::IngestLengthMismatch { .. } => ApiError::bad_request(e.to_string()),
			// The disk guard (ROB-17): the write would have left the store's filesystem
			// below its reserve, and nothing was written. A `5xx` with the cause kept for
			// the operator, since the numbers describe the host, not the request.
			// The store logs the refusal once per change of state, so this answer does not
			// log again per request (ROB-17).
			// ROB-20: a refused plan is logged per request here because the store raises it with no log
			// of its own, and a maintenance pass is operator- or daemon-initiated, not something a client
			// can provoke at will. The two byte counts go out in `details`: the sentence a 5xx sends
			// cannot carry them, and `limit` stays unset because §4 defines it as the single ceiling
			// that refused an answer, not a pair.
			weftdb::StoreError::OverBudget { aspect, budget_bytes, planned_bytes } => ApiError::server(Code::OverBudget, e.to_string()).with_details(serde_json::json!({"aspect": aspect, "budget_bytes": budget_bytes, "planned_bytes": planned_bytes})),
			weftdb::StoreError::InsufficientStorage { .. } => ApiError::server_logged_elsewhere(Code::InsufficientStorage, e.to_string()),
			_ => ApiError::server(Code::IncompatibleStore, e.to_string()),
		});
	}
	// A tag the request named (400) or a series key read back from the catalog (500).
	if let Some(e) = err.downcast_ref::<weftdb::TagError>() {
		return Some(from_tag_error(e));
	}
	if let Some(e) = err.downcast_ref::<weft_physical_type::SealError>() {
		return Some(from_seal_error(e));
	}
	if let Some(e) = err.downcast_ref::<weft_reduce::ReduceError>() {
		return Some(from_reduce_error(e));
	}
	if let Some(e) = err.downcast_ref::<weft_reduce::SketchError>() {
		return Some(from_sketch_error(e));
	}
	None
}

/// A frame whose bytes this build could not turn into rows.
///
/// `503 incompatible_store` only for `newer_format`, because that is the one case where the
/// file is fine and the running binary is the thing that is wrong: the same store answers once
/// the server is updated, so it is reported as a store/version condition and `/ready` says so
/// too. Damage stays `500 frame_undecodable` — the request was not the problem, but the store as
/// a whole is not unusable either, and C5's quarantine of the file happens in the storage layer.
/// A frame needing a critical extension or an off-by-default codec also stays `500`: the build is
/// behind on a feature, not on the format, and the message names what to enable.
#[must_use]
pub fn from_frame_fault(e: &weftdb::FrameFaultError) -> ApiError {
	use weft_physical_type::FrameFault;

	let fault = e.fault();
	let code = if matches!(fault, FrameFault::Undecodable { newer_format: true }) { Code::IncompatibleStore } else { Code::FrameUndecodable };
	ApiError::server(code, e.to_string()).with_details(serde_json::json!({ "fault": fault.fault_class() }))
}

/// A batch that will not seal under the aspect's declared schema.
///
/// This is where the old code's `400 bad_request` for every seal failure splits apart, as the
/// table requires: a batch whose two columns disagree, a zero page height, or a backwards
/// timestamp is a malformed request (`400`), while a value that the declared encoding cannot
/// hold — overflow, or a loss beyond the declared tolerance — is a well-formed request whose
/// *content* cannot be represented (`422 value_not_representable`), which is the same call the
/// interpolate route already makes for a value outside the physical type's range.
#[must_use]
pub fn from_seal_error(e: &weft_physical_type::SealError) -> ApiError {
	use weft_physical_type::{ColumnEncodeError, EncodeError, SealError};
	match e {
		SealError::LengthMismatch { timestamps, values } => ApiError::bad_request(format!("the batch carries {timestamps} timestamps and {values} values, so they cannot be paired")).with_details(serde_json::json!({ "timestamps": timestamps, "values": values })),
		SealError::Encode(ColumnEncodeError { index, source }) => match source {
			EncodeError::NotFinite => ApiError::new(Code::NotFinite, format!("the value at row {index} is not a finite number, and this aspect stores values as floats")).with_details(serde_json::json!({ "row": index })),
			EncodeError::Overflow => ApiError::new(Code::ValueNotRepresentable, format!("the value at row {index} does not fit this aspect's declared encoding")).with_details(serde_json::json!({ "row": index })),
			EncodeError::DecimalOutOfRange { digits } => ApiError::new(Code::DecimalOutOfRange, format!("the value at row {index} has a plain form of {digits} digits, over the {}-digit decimal bound", weft_physical_type::MAX_PLAIN_DIGITS)).with_details(serde_json::json!({ "row": index, "digits": digits })).with_limit(u64::try_from(weft_physical_type::MAX_PLAIN_DIGITS).unwrap_or(u64::MAX)),
			// No wildcard arm: `EncodeError` names every way a value can fail to encode, and a new
			// one is meant to stop the build here, where someone has to decide which §4 code it is.
		},
		SealError::ToleranceExceeded { max_abs_error, tolerance } => ApiError::new(Code::ValueNotRepresentable, format!("this aspect's declared encoding would lose up to {max_abs_error} per value, more than the {tolerance} its schema allows: send values the encoding holds exactly, or declare a wider encoding")).with_details(serde_json::json!({ "max_abs_error": max_abs_error.to_string(), "tolerance": tolerance.to_string() })),
		SealError::EmptyPageSize => ApiError::bad_request("`rows_per_page` must be at least 1 row"),
		SealError::OutOfOrder { index, previous, current } => ApiError::bad_request(format!("the timestamps step backwards at row {index}: {current} follows {previous}")).with_details(serde_json::json!({ "row": index, "previous": previous, "current": current })),
	}
}

/// A reduction the library could not produce, by variant (all three are a request whose
/// window or content cannot be represented, not a server fault — which is what this route
/// answered with before X-ERR).
#[must_use]
pub fn from_reduce_error(e: &weft_reduce::ReduceError) -> ApiError {
	match e {
		weft_reduce::ReduceError::TimestampRange => ApiError::new(Code::ValueNotRepresentable, "a timestamp in the requested window cannot be placed in a bucket at the resolution you asked for"),
		weft_reduce::ReduceError::BucketStartOverflow => ApiError::new(Code::ValueNotRepresentable, "the requested resolution puts a bucket start outside the range WeftDB can name in time"),
		weft_reduce::ReduceError::SketchValue => ApiError::new(Code::NotFinite, "a `sketch_*` reduction cannot be taken because a value in the window has no finite representation"),
		// A reason the table has no name for stays a server fault: it is logged, and guessing a
		// `4xx` for it would invent a code a client cannot branch on.
		_ => ApiError::internal(e.to_string()),
	}
}

/// A line-protocol payload the shared parser refused, by kind (TAG-0).
///
/// A
/// malformed line is the generic `400 bad_request`, and a payload whose
/// projected field spans more than one series is the table's
/// `400 ambiguous_series` — the ILP compute and ingest routes project a
/// single series, so pooling the points (the pre-TAG-0 behaviour) would
/// silently merge distinct series into one stream.
///
#[must_use]
pub fn from_line_protocol_error(e: &weft_line_protocol::ParseError) -> ApiError {
	match e.kind {
		weft_line_protocol::ParseErrorKind::AmbiguousSeries => ApiError::new(Code::AmbiguousSeries, e.to_string()),
		// The read side already answers `not_finite` for this condition (downsample,
		// interpolate); ROB-7 gives the write side the same word in every format.
		weft_line_protocol::ParseErrorKind::NonFiniteValue => ApiError::new(Code::NotFinite, e.to_string()),
		_ => ApiError::bad_request(e.to_string()),
	}
}

/// A quantile sketch that could not be built or fed. An accuracy or bucket budget came from
/// the request; two sketches the server built disagreeing is the server's.
#[must_use]
pub fn from_sketch_error(e: &weft_reduce::SketchError) -> ApiError {
	match e {
		weft_reduce::SketchError::InvalidAccuracy => ApiError::bad_request("a sketch's relative accuracy must be inside (0, 1)"),
		weft_reduce::SketchError::InvalidMaxBins => ApiError::bad_request("a sketch needs a bucket budget of at least 1"),
		weft_reduce::SketchError::ValueRange => ApiError::new(Code::NotFinite, "a value here is not finite, or lies outside the range the sketch can cover"),
		_ => ApiError::internal(e.to_string()),
	}
}

#[cfg(test)]
mod tests {
	use axum::{body::Body, http::StatusCode, response::Response};
	use serde::Deserialize;
	use serde_json::Value;

	/// Parse a response body as JSON, for the assertions that care about the wire shape.
	async fn response_json(response: Response) -> Value {
		let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024).await.expect("the envelope fits");
		serde_json::from_slice(&bytes).expect("the body is JSON")
	}

	use super::*;

	/// Every code in the table, with the status and the wire name the plan's §4 table gives
	/// it. A new code is added to the plan's table and here together — that pairing is the
	/// contract, and `the_table_is_the_plan_table` is what enforces it.
	const TABLE: &[(Code, StatusCode, &str)] = &[(Code::BadRequest, StatusCode::BAD_REQUEST, "bad_request"), (Code::InvalidJson, StatusCode::BAD_REQUEST, "invalid_json"), (Code::InvalidAspectName, StatusCode::BAD_REQUEST, "invalid_aspect_name"), (Code::DecimalOutOfRange, StatusCode::BAD_REQUEST, "decimal_out_of_range"), (Code::NotFinite, StatusCode::BAD_REQUEST, "not_finite"), (Code::CredentialsInQuery, StatusCode::BAD_REQUEST, "credentials_in_query"), (Code::InvalidTag, StatusCode::BAD_REQUEST, "invalid_tag"), (Code::AmbiguousSeries, StatusCode::BAD_REQUEST, "ambiguous_series"), (Code::TagsUnsupported, StatusCode::BAD_REQUEST, "tags_unsupported"), (Code::SeriesLimit, StatusCode::BAD_REQUEST, "series_limit"), (Code::Unauthenticated, StatusCode::UNAUTHORIZED, "unauthenticated"), (Code::Forbidden, StatusCode::FORBIDDEN, "forbidden"), (Code::HostNotAllowed, StatusCode::FORBIDDEN, "host_not_allowed"), (Code::CrossOriginWrite, StatusCode::FORBIDDEN, "cross_origin_write"), (Code::ProxiedRequestRequiresAuth, StatusCode::FORBIDDEN, "proxied_request_requires_auth"), (Code::RouteNotFound, StatusCode::NOT_FOUND, "route_not_found"), (Code::AspectNotFound, StatusCode::NOT_FOUND, "aspect_not_found"), (Code::RunNotFound, StatusCode::NOT_FOUND, "run_not_found"), (Code::SegmentNotFound, StatusCode::NOT_FOUND, "segment_not_found"), (Code::MethodNotAllowed, StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed"), (Code::BodyTimeout, StatusCode::REQUEST_TIMEOUT, "body_timeout"), (Code::SchemaConflict, StatusCode::CONFLICT, "schema_conflict"), (Code::AlreadyExists, StatusCode::CONFLICT, "already_exists"), (Code::Busy, StatusCode::CONFLICT, "busy"), (Code::IdempotencyConflict, StatusCode::CONFLICT, "idempotency_conflict"), (Code::SegmentNotSorted, StatusCode::CONFLICT, "segment_not_sorted"), (Code::CursorStale, StatusCode::GONE, "cursor_stale"), (Code::PayloadTooLarge, StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"), (Code::TooManyRows, StatusCode::PAYLOAD_TOO_LARGE, "too_many_rows"), (Code::UnsupportedMediaType, StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type"), (Code::ResultTooLarge, StatusCode::UNPROCESSABLE_ENTITY, "result_too_large"), (Code::ValueNotRepresentable, StatusCode::UNPROCESSABLE_ENTITY, "value_not_representable"), (Code::Internal, StatusCode::INTERNAL_SERVER_ERROR, "internal"), (Code::CommitFailed, StatusCode::INTERNAL_SERVER_ERROR, "commit_failed"), (Code::FrameUndecodable, StatusCode::INTERNAL_SERVER_ERROR, "frame_undecodable"), (Code::SeriesBindingMismatch, StatusCode::INTERNAL_SERVER_ERROR, "series_binding_mismatch"), (Code::Unconfigured, StatusCode::SERVICE_UNAVAILABLE, "unconfigured"), (Code::NotReady, StatusCode::SERVICE_UNAVAILABLE, "not_ready"), (Code::IncompatibleStore, StatusCode::SERVICE_UNAVAILABLE, "incompatible_store"), (Code::AuditUnavailable, StatusCode::SERVICE_UNAVAILABLE, "audit_unavailable"), (Code::Overloaded, StatusCode::SERVICE_UNAVAILABLE, "overloaded"), (Code::OutcomeUnknown, StatusCode::SERVICE_UNAVAILABLE, "outcome_unknown"), (Code::Poisoned, StatusCode::SERVICE_UNAVAILABLE, "poisoned"), (Code::OverBudget, StatusCode::SERVICE_UNAVAILABLE, "over_budget"), (Code::QueryTimeout, StatusCode::GATEWAY_TIMEOUT, "query_timeout"), (Code::InsufficientStorage, StatusCode::INSUFFICIENT_STORAGE, "insufficient_storage")];

	async fn json_of(response: Response) -> Value {
		let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024).await.expect("the envelope fits");
		serde_json::from_slice(&bytes).expect("the envelope is JSON")
	}

	/// The table is the plan's table: 44 codes, each with §4's status and §4's spelling
	/// (`run_not_found` joined the 42 with the Phase 3 bench-run routes).
	#[test]
	fn the_table_is_the_plan_table() {
		assert_eq!(TABLE.len(), 46, "§4 lists 46 codes; a new code goes into the plan's table and here together");
		for &(code, status, name) in TABLE {
			assert_eq!(code.status(), status, "`{name}` must be sent with {status}");
			assert_eq!(code.as_str(), name, "the wire name is the plan's spelling");
		}
		let mut names: Vec<&str> = TABLE.iter().map(|&(_, _, name)| name).collect();
		names.sort_unstable();
		names.dedup();
		assert_eq!(names.len(), TABLE.len(), "two codes share a wire name");
	}

	/// The store's series cap (TAG-7) is the plan's `400 series_limit`, read from the type,
	/// never the sentence.
	#[test]
	fn the_store_series_cap_is_series_limit() {
		let err = anyhow::Error::new(weftdb::StoreError::SeriesLimit { aspect: "price".to_string(), limit: 2 }).context("ingest of aspect \"price\" failed while committing");
		let refusal = classify_typed(&err).expect("a typed store error");
		assert_eq!((refusal.code(), refusal.code().status()), (Code::SeriesLimit, StatusCode::BAD_REQUEST));
	}

	/// The store's decision 12 read bounds (ROB-13) are the plan's
	/// `422 result_too_large`, carrying the cap in the envelope's `limit`,
	/// read from the type — the same answer the read ceilings give (ROB-12).
	#[test]
	fn the_store_read_bounds_are_result_too_large() {
		let downsample = anyhow::Error::new(weftdb::StoreError::DownsampleTooLarge { aspect: "price".to_string(), buckets: 5, limit: 4 }).context("downsampling \\\"price\\\"");
		let refusal = classify_typed(&downsample).expect("a typed store error");
		assert_eq!((refusal.code(), refusal.code().status()), (Code::ResultTooLarge, StatusCode::UNPROCESSABLE_ENTITY));
		let batch = anyhow::Error::new(weftdb::StoreError::PointBatchTooLarge { aspect: "price".to_string(), instants: 10_001, limit: 10_000 });
		let refusal = classify_typed(&batch).expect("a typed store error");
		assert_eq!((refusal.code(), refusal.code().status()), (Code::ResultTooLarge, StatusCode::UNPROCESSABLE_ENTITY));
	}

	/// The unknown-segment refusal (#997) is the plan's `404 segment_not_found`,
	/// read from the type through any context the maintenance route added.
	#[test]
	fn unknown_segment_is_segment_not_found() {
		let err = anyhow::Error::new(weftdb::StoreError::UnknownSegment { aspect: "price".to_string(), segment: 999 }).context("split of aspect \"price\" failed");
		let refusal = classify_typed(&err).expect("a typed store error");
		assert_eq!((refusal.code(), refusal.code().status()), (Code::SegmentNotFound, StatusCode::NOT_FOUND));
		assert!(refusal.message.contains("has no segment"), "the message keeps the store's wording: {}", refusal.message);
	}

	/// The unsorted-segment refusal (#1017) is the plan's `409 segment_not_sorted`,
	/// read from the type through any context the maintenance route added.
	#[test]
	fn unsorted_segment_is_segment_not_sorted() {
		let err = anyhow::Error::new(weftdb::StoreError::UnsortedSegment { aspect: "price".into(), segment: 7 }).context("split of aspect \"price\" failed");
		let refusal = classify_typed(&err).expect("a typed store error");
		assert_eq!((refusal.code(), refusal.code().status()), (Code::SegmentNotSorted, StatusCode::CONFLICT));
		assert!(refusal.message.contains("out of order"), "the message keeps the store's wording: {}", refusal.message);
	}

	/// The disk guard's refusal (ROB-17) is the plan's `507 insufficient_storage`,
	/// read from the type through any context the ingest added; the numbers stay
	/// in the operator-only cause, not the client's message.
	#[test]
	fn the_disk_guard_refusal_is_insufficient_storage() {
		let refused = anyhow::Error::new(weftdb::StoreError::InsufficientStorage { available_bytes: 10, reserve_bytes: 100, need_bytes: 5 }).context("ingest of aspect \"price\" failed while encoding");
		let refusal = classify_typed(&refused).expect("a typed store error");
		assert_eq!((refusal.code(), refusal.code().status()), (Code::InsufficientStorage, StatusCode::INSUFFICIENT_STORAGE));
		assert!(refusal.message.is_empty(), "a 5xx carries no host numbers to the client: {:?}", refusal.message);
	}

	/// ROB-20’s maintenance budget answers for itself (#764). Before the code existed the
	/// classifier’s fall-through made a refused plan read as a damaged store, which sends an
	/// operator to the source rather than to the two numbers that disagree.
	#[tokio::test]
	async fn over_budget_names_its_ceiling_and_its_plan() {
		let refused = anyhow::Error::new(weftdb::StoreError::OverBudget { aspect: "cpu.util".to_string(), budget_bytes: 4096, planned_bytes: 900_000 }).context("maintenance reconcile of aspect \"cpu.util\"");
		let refusal = classify_typed(&refused).expect("the maintenance budget has its own code");
		assert_eq!((refusal.code(), refusal.code().status()), (Code::OverBudget, StatusCode::SERVICE_UNAVAILABLE));
		let response = refusal.into_response();
		// No `Retry-After` by design: the plan fails identically until an operator moves the ceiling,
		// and §4 pairs the header with `busy` and `overloaded`, where waiting can help.
		assert!(!response.headers().contains_key("retry-after"), "a refused plan is not a busy server");
		let body = json_of(response).await;
		assert_eq!(body["code"], "over_budget");
		assert_eq!(body["error"], "the server could not admit this request without exceeding a resource budget", "a 5xx sends its sentence, never the cause string");
		assert_eq!(body["details"]["budget_bytes"], 4096, "the ceiling the operator set is the point of the answer");
		assert_eq!(body["details"]["planned_bytes"], 900_000, "and so is the size the pass would have needed");
		assert_eq!(body["details"]["aspect"], "cpu.util", "the route already names the aspect in its path");
	}

	/// A store read whose selector matched several series (TAG-8) is the plan's
	/// `400 ambiguous_series`, and an ingest naming a reserved `__` tag key is
	/// `400 invalid_tag`, both read from the type.
	#[test]
	fn store_tag_refusals_map_to_their_codes() {
		let ambiguous = anyhow::Error::new(weftdb::StoreError::AmbiguousSeries { aspect: "price".to_string(), matched: 2 }).context("resolving a series of \"price\"");
		let refusal = classify_typed(&ambiguous).expect("a typed store error");
		assert_eq!((refusal.code(), refusal.code().status()), (Code::AmbiguousSeries, StatusCode::BAD_REQUEST));
		let reserved = anyhow::Error::new(weftdb::StoreError::ReservedTagKey { aspect: "price".to_string(), key: "__dim".to_string() });
		let refusal = classify_typed(&reserved).expect("a typed store error");
		assert_eq!((refusal.code(), refusal.code().status()), (Code::InvalidTag, StatusCode::BAD_REQUEST));
	}

	/// The synonyms C6 dropped stay dropped: a client that coded against the old vocabulary
	/// gets a code it can map, not a second name for a condition the table already has.
	#[test]
	fn the_dropped_synonyms_stay_dropped() {
		let names: Vec<&str> = TABLE.iter().map(|&(_, _, name)| name).collect();
		for dropped in ["invalid_request", "unauthorized", "store_unconfigured", "maintenance_busy", "limit_exceeded", "panic", "segment_invalid", "not_found", "too_large"] {
			assert!(!names.contains(&dropped), "`{dropped}` is a dropped synonym (C6) and must not come back");
		}
	}

	/// Every 5xx needs its own sentence, because the sentence is all a 5xx caller gets: two
	/// codes sharing one would leave the code as the only difference, and the sentence is
	/// what an operator reads off a terminal.
	#[test]
	fn every_server_error_has_its_own_sentence() {
		let mut seen: Vec<&str> = Vec::new();
		for &(code, status, name) in TABLE {
			if !status.is_server_error() {
				continue;
			}
			let sentence = code.redacted_message();
			assert!(!sentence.is_empty(), "`{name}` has no redacted sentence");
			assert!(!seen.contains(&sentence), "`{name}` shares its sentence with another code");
			seen.push(sentence);
			assert!(!sentence.contains('/') && !sentence.contains(':'), "`{name}`'s sentence names a path or subsystem: {sentence}");
		}
		assert_eq!(seen.len(), 14, "14 of the table's codes are 5xx");
	}

	#[tokio::test]
	async fn a_caller_error_keeps_its_message_and_gains_a_code() {
		let response = ApiError::new(Code::InvalidTag, "the tag `unit` may not be empty").with_details(serde_json::json!({ "tag": "unit" })).into_response();
		assert_eq!(response.status(), StatusCode::BAD_REQUEST);
		let body = json_of(response).await;
		assert_eq!(body["error"], "the tag `unit` may not be empty");
		assert_eq!(body["code"], "invalid_tag");
		assert_eq!(body["details"]["tag"], "unit");
		assert!(body.get("limit").is_none(), "no limit was given, so the field is absent rather than null");
		assert!(body.get("committed").is_none(), "a non-write error says nothing about commit state");
	}

	#[tokio::test]
	async fn a_server_error_sends_a_sentence_and_keeps_the_cause_for_the_log() {
		let cause = "libSQL returned `no such table: main.segment_index` while opening /srv/weft/control.db";
		let err = ApiError::internal(cause);
		assert_eq!(err.message(), cause, "the cause is still reachable for logging and tests");
		let response = err.into_response();
		assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
		let body = json_of(response).await;
		assert_eq!(body["code"], "internal");
		let text = body["error"].as_str().unwrap();
		assert_eq!(text, "the server could not complete the request");
		assert!(!text.contains("libSQL") && !text.contains("srv"), "the cause leaked into the body: {text}");
	}

	#[tokio::test]
	async fn a_write_that_did_not_commit_says_the_store_is_unchanged() {
		let body = json_of(ApiError::commit_failed("the seal was rejected after the journal was fsynced").into_response()).await;
		assert_eq!(body["code"], "commit_failed");
		assert_eq!(body["committed"], false, "a retry is safe, and the body says so");
	}

	#[tokio::test]
	async fn a_cap_names_its_number_rather_than_burying_it_in_prose() {
		let body = json_of(ApiError::new(Code::ResultTooLarge, "the grid would hold 12000 points").with_limit(5000).into_response()).await;
		assert_eq!(body["code"], "result_too_large");
		assert_eq!(body["limit"], 5000);
		assert_eq!(body["error"], "the grid would hold 12000 points", "422 is a caller error, so its message is kept");
	}

	#[tokio::test]
	async fn retry_after_appears_only_when_the_handler_knew_a_wait() {
		let plain = ApiError::new(Code::Busy, "another maintenance run holds `price`").into_response();
		assert!(plain.headers().get(axum::http::header::RETRY_AFTER).is_none(), "an invented wait would be a lie");
		let told = ApiError::new(Code::Busy, "another maintenance run holds `price`").with_retry_after(30).into_response();
		assert_eq!(told.headers().get(axum::http::header::RETRY_AFTER).map(|value| value.to_str().unwrap()), Some("30"));
	}

	/// The marker is how `trace::request_span` finds the bodies to stamp with a `request_id`.
	/// It is consumed there and must never reach a client; asserting it here keeps both halves
	/// of the handshake described in one file.
	#[tokio::test]
	async fn every_envelope_is_marked_for_the_request_id_stamp() {
		let response = ApiError::new(Code::RouteNotFound, "no route serves POST /api/v1/nope").into_response();
		assert_eq!(response.headers().get(&ENVELOPE_MARKER).map(|value| value.to_str().unwrap()), Some("1"));
	}

	/// A JSON-typed route with the wrong `Content-Type` is a different complaint from a body
	/// that will not parse: the client sent the wrong kind of document.
	fn json_request(body: &str) -> Request {
		let mut request = Request::new(Body::from(body.to_string()));
		request.headers_mut().insert(axum::http::header::CONTENT_TYPE, axum::http::HeaderValue::from_static("application/json"));
		request
	}

	#[tokio::test]
	async fn a_json_body_that_does_not_parse_comes_back_as_the_envelope() {
		let err = StrictJson::<Value>::from_request(json_request("{\"aspect\": price,}"), &()).await.expect_err("that body is not JSON");
		assert_eq!(err.code(), Code::InvalidJson);
		assert_eq!(err.code().status(), StatusCode::BAD_REQUEST);
		let body = json_of(err.into_response()).await;
		assert_eq!(body["code"], "invalid_json");
		assert!(!body["error"].as_str().unwrap().is_empty(), "the caller is told what would not parse");
	}

	#[tokio::test]
	async fn a_body_that_is_not_json_at_all_is_a_refusal_not_a_parse_failure() {
		let mut request = Request::new(Body::from("aspect=price"));
		request.headers_mut().insert(axum::http::header::CONTENT_TYPE, axum::http::HeaderValue::from_static("application/x-www-form-urlencoded"));
		let err = StrictJson::<Value>::from_request(request, &()).await.expect_err("that body is not a JSON document");
		assert_eq!(err.code(), Code::UnsupportedMediaType);
		let body = json_of(err.into_response()).await;
		assert_eq!(body["code"], "unsupported_media_type");
	}

	/// The shape one read endpoint expects, used to exercise the query extractor.
	#[derive(Debug, Deserialize)]
	struct Window {
		start: i64,
		end: i64,
	}

	/// Bind the query of `uri` as a `Window`, the way a handler would.
	async fn bind_window(uri: &str) -> Result<Window, ApiError> {
		let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
		let (mut parts, _body) = request.into_parts();
		let StrictQuery(window) = StrictQuery::<Window>::from_request_parts(&mut parts, &()).await?;
		Ok(window)
	}

	/// Bind the query of `uri` as a `Window` plus its series selector (TAG-10).
	async fn bind_selected_window(uri: &str) -> Result<(Window, weftdb::SeriesSelector), ApiError> {
		let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
		let (mut parts, _body) = request.into_parts();
		let SelectorQuery(window, selector) = SelectorQuery::<Window>::from_request_parts(&mut parts, &()).await?;
		Ok((window, selector))
	}

	#[tokio::test]
	async fn the_selector_query_splits_tag_params_from_the_strict_ones() {
		let (window, selector) = bind_selected_window("/x?start=1&tag.host=a&end=2&tag.rack=").await.expect("binds");
		assert_eq!((window.start, window.end), (1, 2));
		assert_eq!(selector, weftdb::SeriesSelector::exact([("host", Some("a")), ("rack", None)]).unwrap());
		let (_, selector) = bind_selected_window("/x?start=1&end=2").await.expect("binds");
		assert_eq!(selector, weftdb::SeriesSelector::untagged(), "no tag parameter is series 0");
		let (_, selector) = bind_selected_window("/x?start=1&end=2&tag_match=subset").await.expect("binds");
		assert_eq!(selector, weftdb::SeriesSelector::all());
		let (_, selector) = bind_selected_window("/x?start=1&end=2&tag.host=a+b&tag_match=subset").await.expect("binds");
		assert_eq!(selector, weftdb::SeriesSelector::new([("host", Some("a b"))]).unwrap(), "`+` decodes to a space");
		let refusal = bind_selected_window("/x?start=soon&end=2&tag.host=a").await.expect_err("a word is not an integer");
		assert_eq!(response_json(refusal.into_response()).await["error"], "Failed to deserialize query string: start: invalid digit found in string", "the strict message is unchanged");
	}

	#[test]
	fn tag_errors_from_input_are_invalid_tag_and_from_stored_bytes_are_a_server_fault() {
		let input = weftdb::SeriesSelector::exact([("9", Some("a"))]).expect_err("a key starts with a letter");
		let refusal = from_tag_error(&input);
		assert_eq!((refusal.code(), refusal.code().status()), (Code::InvalidTag, StatusCode::BAD_REQUEST));
		for stored in [&b"b\x1f1\x1ea\x1f1"[..], b"a", b"a\x1f\xff"] {
			let fault = weftdb::SeriesKey::from_canonical(stored).expect_err("not canonical");
			let refusal = from_tag_error(&fault);
			assert_eq!((refusal.code(), refusal.code().status()), (Code::SeriesBindingMismatch, StatusCode::INTERNAL_SERVER_ERROR), "{fault}");
		}
		// The read classifier finds a `TagError` anywhere in the chain.
		let chained = anyhow::Error::new(input).context("resolving a series");
		assert_eq!(classify_read(&chained).code(), Code::InvalidTag);
	}

	#[tokio::test]
	async fn a_query_the_endpoint_cannot_read_becomes_the_envelope() {
		// `?start=soon` used to be axum's plain-text 400. The text is kept — it names the
		// parameter — but it arrives as JSON with a code now.
		let rejection = bind_window("/api/v1/storage/temperature/points?start=soon&end=2").await.expect_err("a word is not an integer");
		assert_eq!(rejection.code(), Code::BadRequest);
		let body = response_json(rejection.into_response()).await;
		assert_eq!(body["code"], "bad_request", "{body}");
		assert_eq!(body["error"], "Failed to deserialize query string: start: invalid digit found in string", "{body}");
	}

	#[tokio::test]
	async fn a_query_missing_a_required_parameter_is_the_same_refusal() {
		let rejection = bind_window("/api/v1/storage/temperature/points?start=1").await.expect_err("the window needs both bounds");
		assert_eq!(rejection.code(), Code::BadRequest);
		assert!(rejection.message().contains("end"), "the message names what is missing: {}", rejection.message());
	}

	#[tokio::test]
	async fn a_query_the_endpoint_can_read_still_binds() {
		let window = bind_window("/api/v1/storage/temperature/points?start=1&end=2").await.expect("a readable window");
		assert_eq!((window.start, window.end), (1, 2));
	}

	#[tokio::test]
	async fn a_well_formed_body_still_extracts() {
		let request = json_request("{\"aspect\":\"price\"}");
		let StrictJson(value) = StrictJson::<Value>::from_request(request, &()).await.expect("the body is fine");
		assert_eq!(value["aspect"], "price");
	}

	// ── classification: the type under the context, not the context's sentence ────

	/// A library failure arrives inside `anyhow` with its own sentence wrapped around it. The
	/// classifier reads the type underneath, so rewording the wrapper cannot move a status.
	#[test]
	fn a_refused_seal_is_classified_by_its_variant() {
		let sealed = |error: weft_physical_type::SealError| {
			let shown = error.to_string();
			anyhow::Error::from(error).context(format!("seal failed: {shown}"))
		};
		// A declared encoding that loses more than the schema's tolerance: the request was
		// well-formed and its content cannot be represented.
		let api = classify_ingest(&sealed(weft_physical_type::SealError::ToleranceExceeded { max_abs_error: "0.5".parse().unwrap(), tolerance: "0".parse().unwrap() }));
		assert_eq!(api.code(), Code::ValueNotRepresentable);
		let details = api.details.expect("the tolerance figures travel as details, not inside a sentence");
		assert_eq!(details["max_abs_error"], "0.5");
		assert_eq!(details["tolerance"], "0");
		// A backwards timestamp is a malformed batch: a different condition, and a different
		// answer, although both used to send the client the words "seal failed".
		let api = classify_ingest(&sealed(weft_physical_type::SealError::OutOfOrder { index: 3, previous: 90, current: 80 }));
		assert_eq!(api.code(), Code::BadRequest);
		assert!(api.message().contains("row 3"), "the message names the row: {}", api.message());
		// A value with no finite representation, at the row that carries it.
		let api = classify_ingest(&sealed(weft_physical_type::SealError::Encode(weft_physical_type::ColumnEncodeError { index: 7, source: weft_physical_type::EncodeError::NotFinite })));
		assert_eq!(api.code(), Code::NotFinite);
		assert!(api.message().contains("row 7"), "{}", api.message());
	}

	/// The direction of a `ConvertError` is the caller's to state, because it changes the answer:
	/// the bytes are theirs when ingesting and ours when encoding a response.
	#[test]
	fn the_same_convert_error_is_theirs_ingesting_and_ours_reading() {
		let failure = || anyhow::Error::from(weft_arrow::ConvertError::Parquet("file truncated at row 4000".into()));
		let api = classify_ingest(&failure());
		assert_eq!(api.code(), Code::BadRequest, "a body we could not read is the caller's");
		let api = classify_read(&failure());
		assert_eq!(api.code(), Code::Internal, "our own encoder failing is not");
		assert_eq!(api.wire_message(), "the server could not complete the request", "a server fault sends its fixed sentence, not the parquet detail: {:?}", api.wire_message());
		assert!(api.cause.as_deref().expect("the cause is kept for the log").contains("truncated"));
	}

	/// A name the store cannot address is reported with the name and the reason beside it, so a
	/// client does not parse a sentence to find out which rule it broke.
	#[test]
	fn an_aspect_name_the_store_cannot_address_carries_its_reason() {
		let refused = weftdb::aspect_name::validate("../escape").expect_err("traversal is not an aspect name");
		let api = classify_read(&anyhow::Error::from(refused).context("could not address the aspect"));
		assert_eq!(api.code(), Code::InvalidAspectName);
		assert_eq!(api.code().status(), StatusCode::BAD_REQUEST);
		let details = api.details.expect("the name and its reason travel as details");
		assert_eq!(details["aspect"], "../escape");
		assert!(details["reason"].as_str().is_some_and(|reason| !reason.is_empty()), "the reason names the rule: {details}");
	}

	/// A store on disk this binary will not open is the `65` a CLI exits with, as a `503`: the
	/// server is fine, this root is not, and the numbers are logged rather than sent.
	#[test]
	fn a_store_this_binary_will_not_open_is_incompatible_store() {
		let refused = weftdb::StoreError::IncompatibleLayout { min_write: 7, supported: 2 };
		let api = classify_read(&anyhow::Error::from(refused).context("could not open the store root"));
		assert_eq!(api.code(), Code::IncompatibleStore);
		assert_eq!(api.code().status(), StatusCode::SERVICE_UNAVAILABLE);
		assert!(api.cause.as_deref().unwrap().contains("layout 7"), "the layout numbers are logged");
		assert_eq!(api.wire_message(), "the store on disk uses a format this server cannot open", "the root's numbers stay in the log: {:?}", api.message());
	}

	/// The library's own reduction failures are typed at the call site, and none of them is a
	/// server fault — which is what this route answered with before the table existed.
	#[test]
	fn a_reduction_that_could_not_be_taken_says_why() {
		assert_eq!(from_reduce_error(&weft_reduce::ReduceError::TimestampRange).code(), Code::ValueNotRepresentable);
		assert_eq!(from_reduce_error(&weft_reduce::ReduceError::BucketStartOverflow).code(), Code::ValueNotRepresentable);
		assert_eq!(from_reduce_error(&weft_reduce::ReduceError::SketchValue).code(), Code::NotFinite);
		assert_eq!(from_sketch_error(&weft_reduce::SketchError::InvalidAccuracy).code(), Code::BadRequest);
		assert_eq!(from_sketch_error(&weft_reduce::SketchError::InvalidMaxBins).code(), Code::BadRequest);
		// Two sketches the server built disagreeing is the server's, and a reason the table has
		// no name for stays a server fault rather than inventing a code a client cannot branch on.
		assert_eq!(from_sketch_error(&weft_reduce::SketchError::AccuracyMismatch).code(), Code::Internal);
	}

	/// An unnamed failure is a server fault, and the driver's wording never reaches the client.
	#[test]
	fn an_unnamed_failure_stays_internal() {
		let api = classify_read(&anyhow::anyhow!("libSQL: no such table: segment_index"));
		assert_eq!(api.code(), Code::Internal);
		assert_eq!(api.wire_message(), "the server could not complete the request", "the driver's sentence is logged, not sent: {:?}", api.wire_message());
		assert_eq!(api.cause.as_deref().unwrap(), "libSQL: no such table: segment_index");
		// The one message rule the read path still has, kept until D-S13 types the schema
		// lookup's absence: an aspect with no declared schema is still the caller's 404.
		let api = classify_read(&anyhow::anyhow!("aspect `price` has no declared schema in default/default"));
		assert_eq!(api.code(), Code::AspectNotFound);
		assert!(api.message().contains("no declared schema"), "a 4xx keeps its detail: {}", api.message());
	}

	#[test]
	fn the_ingest_surface_names_non_finite_and_the_two_new_caps() {
		// ROB-7: a Parquet body's `NaN` reaches this layer as an anyhow-wrapped
		// `ConvertError`, so the mapping onto the 400 `not_finite` code lives here — and
		// the two new ceilings have to answer with their own codes rather than the
		// generic bad-request one every malformed body gets.
		let api = classify_ingest(&anyhow::Error::new(weft_arrow::ConvertError::NonFinite { column: weft_arrow::VALUE_COLUMN, row: 3 }));
		assert_eq!(api.code(), Code::NotFinite);
		assert_eq!(api.code().status(), axum::http::StatusCode::BAD_REQUEST, "a value with no decimal form is the sender's error");
		assert!(api.wire_message().contains("row 3"), "the refusal names the row: {}", api.wire_message());
		let api = classify_ingest(&anyhow::Error::new(weft_arrow::ConvertError::BadValue("not a number".to_string())));
		assert_eq!(api.code(), Code::BadRequest, "an unparseable value keeps the code it always had");
		assert_eq!(too_many_ingest_rows(20, 10).code(), Code::TooManyRows);
		assert_eq!(too_many_ingest_rows(20, 10).code().status(), axum::http::StatusCode::PAYLOAD_TOO_LARGE);
		assert!(too_many_ingest_rows(20, 10).wire_message().contains("WEFT_MAX_INGEST_ROWS"), "an operator ceiling names itself: {}", too_many_ingest_rows(20, 10).wire_message());
		assert_eq!(decoded_too_large(2048, 1024).code(), Code::PayloadTooLarge);
		assert!(decoded_too_large(2048, 1024).wire_message().contains("WEFT_MAX_INGEST_DECODED_BYTES"));
		assert_eq!(non_finite_value("a `value` cell").code(), Code::NotFinite);
	}

	/// A disk-full IO error anywhere in the chain maps to `507 insufficient_storage`.
	#[test]
	fn a_disk_full_io_error_maps_to_insufficient_storage() {
		// 1. Direct `ErrorKind::StorageFull`.
		let direct = std::io::Error::new(std::io::ErrorKind::StorageFull, "no space left on device");
		let api = classify_ingest(&anyhow::Error::from(direct).context("ingest of aspect \"price\" failed while WritingFrames"));
		assert_eq!(api.code(), Code::InsufficientStorage);
		assert_eq!(api.code().status(), StatusCode::INSUFFICIENT_STORAGE);

		// 2. `io::Error` with `raw_os_error == 28` (ENOSPC) but kind `Other`.
		let raw = std::io::Error::from_raw_os_error(28);
		let api2 = classify_ingest(&anyhow::Error::from(raw).context("writing segment"));
		assert_eq!(api2.code(), Code::InsufficientStorage);
		assert_eq!(api2.code().status(), StatusCode::INSUFFICIENT_STORAGE);

		// 3. Plain `ErrorKind::Other` with no OS error still produces 500 Internal.
		let plain = std::io::Error::other("some other IO error");
		let api3 = classify_ingest(&anyhow::Error::from(plain).context("writing segment"));
		assert_eq!(api3.code(), Code::Internal);
		assert_eq!(api3.code().status(), StatusCode::INTERNAL_SERVER_ERROR);

		// 4. The read classifier also maps StorageFull.
		let read_disk = std::io::Error::new(std::io::ErrorKind::StorageFull, "no space left");
		let api4 = classify_read(&anyhow::Error::from(read_disk).context("serialising a read response"));
		assert_eq!(api4.code(), Code::InsufficientStorage);
		assert_eq!(api4.code().status(), StatusCode::INSUFFICIENT_STORAGE);
	}
}
