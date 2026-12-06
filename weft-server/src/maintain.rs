//! Keeping what is already written readable: the reconcile, squash and compact
//! endpoints, and the sweep that runs them across every aspect.
//!
//! These are the only endpoints that rewrite segments in place, so they are also
//! the only ones that can take the store's single writer lock: the response
//! carries whether a contended pass waited (`200` with `waited_millis`) or was
//! skipped (`409`, roadmap D-S7), never both.

use axum::{
	extract::{Path, State}, http::StatusCode, response::{IntoResponse, Response}, Json
};
use serde::{Deserialize, Serialize};
use weftdb::{ExpirySweep, MaintenanceBusy, MaintenanceWait};

use crate::{
	error::{self, ApiError, StrictQuery}, memory_budget::{MemoryBudget, ReserveError}, state::AppState
};

/// Classify a per-aspect maintenance error (reconcile, squash, compact): another
/// maintenance operation holding the aspect for longer than the store's maintenance wait
/// ([`MaintenanceBusy`]) is a `409`, to retry once it is done; an aspect whose name is not
/// safe as a file name, declared before names were checked, is a `400`, as on ingest and
/// read; anything else (a damaged frame, a filesystem or control-plane failure) is a
/// `500`.
fn maintenance_error(err: &anyhow::Error) -> ApiError {
	if err.downcast_ref::<MaintenanceBusy>().is_some() {
		return ApiError::busy(format!("{err:#}"));
	}
	// Everything else is classified by its type: the §4 table's own code for an unsafe name or
	// an unusable store root, and a logged `500` for the rest.
	error::classify_typed(err).unwrap_or_else(|| ApiError::internal(err))
}

/// Check whether the memory budget can cover a maintenance pass.
///
/// Mirrors [`reconcile_daemon::has_budget_for_pass`], but returns an [`ApiError`]
/// for the manual operator-triggered endpoints instead of a bool, so the caller
/// returns the refusal as an HTTP `503 over_budget` with `Retry-After: 1` when
/// the budget is bounded and exhausted. Returns `None` when the pass can proceed
/// (budget unbounded or has headroom). The reservation is probe-sized (1 byte)
/// and released before returning: the pass allocates through the store's own
/// accounting afterwards, and the budget tracks container-level pressure, not
/// bytes written by a particular pass.
fn check_budget_for_pass(budget: &MemoryBudget, kind: &str, wanted: u64) -> Option<ApiError> {
	let Some(limit) = budget.limit() else {
		// Unbounded: the pass always runs.
		return None;
	};
	match budget.try_reserve(wanted) {
		Ok(reservation) => {
			tracing::debug!(budget_limit = limit, reserved = %budget.reserved(), wanted, kind, "pass: the budget has headroom");
			// Released on purpose: the probe covers the decision point only, and a pass
			// that runs allocates through the store's own accounting afterwards.
			drop(reservation);
			None
		}
		Err(ReserveError::OverBudget { limit, reserved, wanted }) => {
			tracing::warn!(budget_limit = limit, reserved, wanted, kind, "operator-triggered pass refused: memory budget exhausted");
			Some(ApiError::new(error::Code::OverBudget, "the memory budget is exhausted; retry after in-flight requests complete").with_retry_after(1))
		}
	}
}

/// Query parameters for `POST /api/v1/storage/{aspect}/reconcile`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReconcileParams {
	/// Optional order-health trigger threshold (roadmap Phase 4.6). When present,
	/// the pass runs **only** if the aspect's `unsorted_segments` backlog is at or
	/// above this many — the QuestDB-style split-count squash trigger, so a caller
	/// can poll cheaply and pay the rewrite only once the backlog is worth it. A
	/// value of 0 clamps to 1. When absent, the pass runs unconditionally (the
	/// original operator-trigger behaviour).
	pub threshold: Option<usize>,
	/// When `true`, reconcile in **hot/cold** mode (roadmap Phase 4.6): rewrite the
	/// aspect's cold (sealed, no-longer-appended) out-of-order segments regardless of
	/// the threshold, and defer only the hot tail (the most-recently-sealed segment)
	/// until the backlog reaches `threshold`. When absent/`false`, use the
	/// all-or-nothing threshold sweep. The response carries the cold/hot rewrite split.
	#[serde(default)]
	pub hot_cold: bool,
	/// When `true`, run the **cross-segment overlap merge** (roadmap Phase 4.6):
	/// collapse each group of time-overlapping segments into one (newer-wins),
	/// resolving late data that re-entered an already-covered window. Takes precedence
	/// over `hot_cold`/`threshold` (a distinct axis from intra-segment disorder);
	/// `reconciled` in the response is then the number of segments merged away. Only
	/// meaningful on the per-aspect endpoint.
	#[serde(default)]
	pub overlaps: bool,
	/// Split-not-rewrite floor in **bytes** for the overlap merge (roadmap Phase 4.6),
	/// paired with `overlaps=true`. When present, an overlap component whose cold prefix
	/// clears this many bytes *and* outweighs its hot suffix is **split** — the cold
	/// prefix carved into its own segment and only the hot suffix merged — instead of
	/// fully rewritten, so later late arrivals never rewrite the cold prefix again. When
	/// absent, the merge uses `SplitPolicy::questdb_default()` (a 50 MiB floor), under
	/// which small components always full-rewrite. Ignored unless `overlaps` is set.
	pub split_min_bytes: Option<u64>,
}

/// Response body for `POST /api/v1/storage/{aspect}/reconcile` — the outcome of an
/// out-of-order reconciliation pass.
#[derive(Debug, Clone, Serialize)]
pub struct ReconcileResponse {
	/// The aspect reconciled.
	pub aspect: String,
	/// The sweep mode applied — `"threshold"` (all-or-nothing) or `"hot_cold"`.
	pub mode: &'static str,
	/// Whether the pass actually ran. Always `true` for an unconditional or hot/cold
	/// call; `false` when a `threshold` was given (threshold mode) and the backlog
	/// held below it (nothing read or rewritten).
	pub triggered: bool,
	/// Number of out-of-order segments rewritten sorted by this call (0 when the
	/// aspect was already fully ordered, or when the pass did not trigger).
	pub reconciled: usize,
	/// Cold (non-hot-tail) segments rewritten (hot/cold mode only; 0 in threshold mode).
	pub cold_reconciled: usize,
	/// Hot-tail segments rewritten (hot/cold mode only; 0 in threshold mode).
	pub hot_reconciled: usize,
	/// The intra-segment order-health count *after* the pass — zero once every segment
	/// admits ordered (binary-search) access.
	pub unsorted_segments: usize,
	/// The cross-segment overlap count *after* the pass — zero once no two segments'
	/// time windows intersect (the `overlaps` mode drives this to zero by merging).
	pub overlapping_segments: usize,
}

/// Handle `POST /api/v1/storage/{aspect}/reconcile`: rewrite every out-of-order
/// segment of `aspect` into a time-sorted one (roadmap Phase 4.6).
///
/// This is the operator trigger for the reconciliation pass the
/// `unsorted_segments` order-health signal motivates. With no `threshold` query
/// param it delegates to [`SegmentStore::reconcile_aspect`](weftdb::SegmentStore::reconcile_aspect)
/// unconditionally; with `?threshold=N` it delegates to the threshold-gated
/// [`reconcile_aspect_if_unsorted_exceeds`](weftdb::SegmentStore::reconcile_aspect_if_unsorted_exceeds),
/// so the rewrite runs only when the backlog is at or above `N`. Either way each
/// out-of-order segment is stable-sorted by timestamp and re-sealed in place at its
/// own id, so afterward point lookups over the aspect binary-search. A pass that
/// actually runs is counted in `weft_reconcile_passes_total` (holds below the
/// threshold are not). Returns `200 OK` with whether it triggered, the number
/// rewritten, and the post-pass order-health count.
///
/// Maintenance operations on one aspect take turns: while another one (a daemon pass,
/// another request) holds the aspect, this waits for it up to the store's maintenance
/// wait (30 s by default) and then answers `409 Conflict` without touching the aspect.
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached,
/// [`ApiError::aspect_not_found`] when the aspect is undeclared,
/// [`ApiError::bad_request`] when its name is not safe as a file name (declared
/// before names were checked),
/// [`ApiError::busy`] when another maintenance operation held the aspect for the
/// whole wait, and [`ApiError::internal`] on a read/seal/control-plane failure.
pub async fn reconcile_aspect(State(state): State<AppState>, Path(aspect): Path<String>, StrictQuery(params): StrictQuery<ReconcileParams>) -> Result<Response, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	let metrics = state.metrics().clone();
	let budget = state.memory_budget().clone();
	drop(state);
	let result = reconcile_aspect_inner(&store, &aspect, &params, &metrics, &budget).await;
	drop(store);
	result
}

/// The body of [`reconcile_aspect`], split out so the significant-`Drop`
/// [`SegmentStore`](weftdb::SegmentStore) handle is dropped in the caller after
/// the last use rather than held across the response construction.
async fn reconcile_aspect_inner(store: &weftdb::SegmentStore, aspect: &str, params: &ReconcileParams, metrics: &crate::metrics::SharedMetrics, budget: &MemoryBudget) -> Result<Response, ApiError> {
	if let Some(err) = check_budget_for_pass(budget, "reconcile_aspect", 1) {
		return Err(err);
	}
	// Undeclared aspect → 404 (mirrors the read surface's not-found semantics).
	if store.schema_for(aspect).await.map_err(|err| error::classify_read(&err))?.is_none() {
		return Err(ApiError::aspect_not_found(format!("aspect `{aspect}` has no declared schema in the segment store")));
	}
	// Three modes, in precedence order:
	// - overlaps: merge cross-segment time-overlap groups (a distinct axis from the
	//   intra-segment sort — `reconciled` is the number of segments merged away).
	// - hot/cold: always reconcile cold segments (the pass always runs), deferring the
	//   hot tail until the backlog reaches the threshold.
	// - threshold: all-or-nothing — `Some(threshold)` gates the whole pass, `None` runs
	//   it unconditionally; a gated call that holds is `false` (not a counted pass).
	let (mode, triggered, reconciled, cold_reconciled, hot_reconciled) = if params.overlaps {
		// `split_min_bytes` selects the split-not-rewrite floor; absent → the default
		// 50 MiB QuestDB floor (small components always full-rewrite).
		let removed = match params.split_min_bytes {
			Some(min) => store.reconcile_overlaps_with_policy(aspect, weft_physical_type::SplitPolicy::new(min)).await.map_err(|err| maintenance_error(&err))?,
			None => store.reconcile_overlaps(aspect).await.map_err(|err| maintenance_error(&err))?,
		};
		("overlaps", true, removed, 0, 0)
	} else if params.hot_cold {
		let outcome = store.reconcile_aspect_hot_cold(aspect, params.threshold.unwrap_or(1)).await.map_err(|err| maintenance_error(&err))?;
		("hot_cold", true, outcome.total(), outcome.cold_reconciled, outcome.hot_reconciled)
	} else {
		let (triggered, reconciled) = match params.threshold {
			Some(threshold) => store.reconcile_aspect_if_unsorted_exceeds(aspect, threshold).await.map_err(|err| maintenance_error(&err))?.map_or((false, 0), |reconciled| (true, reconciled)),
			None => (true, store.reconcile_aspect(aspect).await.map_err(|err| maintenance_error(&err))?),
		};
		("threshold", triggered, reconciled, 0, 0)
	};
	match (mode, triggered, reconciled) {
		// overlaps / hot/cold: record a pass only when it actually changed something
		// (matches the background daemon / store-wide sweep semantics).
		("threshold", true, n) => metrics.record_reconcile_pass(u64::try_from(n).unwrap_or(u64::MAX)),
		("threshold", false, _) => {}
		(_, _, n) if n > 0 => metrics.record_reconcile_pass(u64::try_from(n).unwrap_or(u64::MAX)),
		(_, _, _) => {}
	}
	let stats = store.aspect_stats(aspect).await.map_err(|err| ApiError::internal(err.to_string()))?;
	Ok((StatusCode::OK, Json(ReconcileResponse { aspect: aspect.to_string(), mode, triggered, reconciled, cold_reconciled, hot_reconciled, unsorted_segments: stats.unsorted_segments, overlapping_segments: stats.overlapping_segments })).into_response())
}

/// One aspect a store-wide sweep could not maintain, as listed in
/// [`ReconcileStoreResponse::failed`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SweepFailure {
	/// The aspect whose pass failed.
	pub aspect: String,
	/// The failure with its full cause chain (for a damaged frame, the decode error and
	/// the frame's path).
	pub error: String,
}

impl SweepFailure {
	/// Render a sweep's `failed` list for the response body, keeping the whole cause
	/// chain (`{:#}`) so an operator sees *which* frame is damaged, not just that a
	/// decode failed.
	fn list(failed: &[(String, anyhow::Error)]) -> Vec<Self> {
		failed.iter().map(|(aspect, err)| Self { aspect: aspect.clone(), error: format!("{err:#}") }).collect()
	}
}

/// Response body for `POST /api/v1/storage/reconcile` — the outcome of a store-wide
/// threshold reconciliation sweep across every declared aspect.
#[derive(Debug, Clone, Serialize)]
pub struct ReconcileStoreResponse {
	/// The order-health backlog threshold applied (an absent `?threshold=` defaults
	/// to 1 — reconcile any aspect with at least one out-of-order segment).
	pub threshold: usize,
	/// The sweep mode applied — `"threshold"` (all-or-nothing) or `"hot_cold"`.
	pub mode: &'static str,
	/// Number of declared aspects the sweep visited.
	pub aspects_scanned: usize,
	/// Number of aspects that were reconciled (met the threshold in threshold mode, or
	/// rewrote at least one cold/hot segment in hot/cold mode).
	pub aspects_reconciled: usize,
	/// Total out-of-order segments rewritten sorted across the sweep.
	pub segments_reconciled: usize,
	/// Total cold (non-hot-tail) segments rewritten (hot/cold mode only; 0 in threshold mode).
	pub cold_reconciled: usize,
	/// Total hot-tail segments rewritten (hot/cold mode only; 0 in threshold mode).
	pub hot_reconciled: usize,
	/// The store-wide order-health count *after* the sweep — zero once every segment
	/// in the store admits ordered (binary-search) access.
	pub unsorted_segments: usize,
	/// The store-wide cross-segment overlap count *after* the sweep — zero once no two
	/// segments' windows intersect (the `overlaps` mode drives this to zero).
	pub overlapping_segments: usize,
	/// The aspects whose pass failed, each `{aspect, error}`, in the order the sweep
	/// visited them (declared-name order). Empty when every aspect succeeded.
	///
	/// **Response change (crash-consistency S4):** a per-aspect failure used to fail the
	/// whole request with a `500` at the first failing aspect, leaving every aspect after
	/// it in name order unswept. The sweep now visits every aspect and answers `200` with
	/// the failures listed here, so a caller must check this list (or
	/// `weft_reconcile_failed_passes_total`) to tell a partial sweep from a clean one. A
	/// failed aspect is counted in `aspects_scanned` only. Failing to list the aspects at
	/// all is still a `500`.
	pub failed: Vec<SweepFailure>,
	/// The aspects the sweep did not attempt because their per-aspect maintenance
	/// circuit breaker is tripped (ROB-19, [`weftdb::MaintenanceBreaker`]): each has
	/// failed enough consecutive sweep passes that sweeps leave it alone until its
	/// cooldown passes. A tripped aspect counts in `aspects_scanned` only; the
	/// per-aspect endpoints are never gated, so an operator can still reconcile it
	/// directly. Empty when no breaker is tripped.
	pub tripped: Vec<String>,
}

/// Handle `POST /api/v1/storage/reconcile`: sweep **every** declared aspect,
/// reconciling those whose out-of-order backlog is at or above `?threshold=N`
/// (roadmap Phase 4.6).
///
/// The manual, store-wide operator counterpart to the per-aspect
/// [`reconcile_aspect`] endpoint and the background reconcile daemon — the same
/// [`SegmentStore::reconcile_all_over_threshold`](weftdb::SegmentStore::reconcile_all_over_threshold)
/// sweep, on demand. An absent `threshold` defaults to 1 (reconcile any aspect with
/// out-of-order data). Each aspect actually reconciled is counted in
/// `weft_reconcile_passes_total`, exactly like the per-aspect trigger and the daemon.
///
/// With `?hot_cold=true` it instead runs the
/// [`SegmentStore::reconcile_all_hot_cold`](weftdb::SegmentStore::reconcile_all_hot_cold)
/// sweep: every aspect's cold segments are reconciled unconditionally and only the
/// hot tail is gated on the threshold. The response then carries the cold/hot split.
///
/// With `?overlaps=true` it runs the store-wide cross-segment overlap merge
/// ([`SegmentStore::reconcile_all_overlaps`](weftdb::SegmentStore::reconcile_all_overlaps)),
/// merging each aspect's time-overlap groups; `segments_reconciled` is then the number
/// of segments merged away. `overlaps` takes precedence over `hot_cold`/`threshold`.
///
/// An aspect whose pass fails (a damaged frame, an I/O error) does not stop the sweep:
/// it is listed in [`ReconcileStoreResponse::failed`], counted in
/// `weft_reconcile_failed_passes_total`, and the remaining aspects are still swept; the
/// response is a `200` either way. The sweep itself is recorded in the
/// `weft_maintenance_*` counters (ROB-21), exactly like a daemon tick — a manual
/// trigger counts as a sweep run, including when it leaves busy aspects behind.
///
/// An aspect another maintenance operation holds (a daemon pass, another request) is
/// waited for, with one maintenance wait (the store's, 30 s by default) shared by the
/// whole sweep. If an aspect is still held when that runs out, the sweep leaves it alone,
/// maintains the rest, and answers `409 Conflict` naming the aspects it left, so the
/// caller knows to retry.
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached,
/// [`ApiError::busy`] when other maintenance operations held some aspects for
/// the whole wait, and [`ApiError::internal`] when the aspect list or the post-sweep
/// store stats cannot be read.
pub async fn reconcile_store(State(state): State<AppState>, StrictQuery(params): StrictQuery<ReconcileParams>) -> Result<Response, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	let metrics = state.metrics().clone();
	let budget = state.memory_budget().clone();
	drop(state);
	let result = reconcile_store_inner(&store, params.threshold, params.hot_cold, params.overlaps, params.split_min_bytes, &metrics, &budget).await;
	drop(store);
	result
}

/// The body of [`reconcile_store`], split out so the significant-`Drop`
/// [`SegmentStore`](weftdb::SegmentStore) handle is dropped in the caller.
async fn reconcile_store_inner(store: &weftdb::SegmentStore, threshold: Option<usize>, hot_cold: bool, overlaps: bool, split_min_bytes: Option<u64>, metrics: &crate::metrics::SharedMetrics, budget: &MemoryBudget) -> Result<Response, ApiError> {
	if let Some(err) = check_budget_for_pass(budget, "reconcile_store", 1) {
		return Err(err);
	}
	let threshold = threshold.unwrap_or(1).max(1);
	// Wait out a daemon pass (or another request) on an aspect rather than skip it.
	let wait = MaintenanceWait::Wait(store.maintenance_wait());
	let (mode, aspects_scanned, aspects_reconciled, segments_reconciled, cold_reconciled, hot_reconciled, failed, busy, tripped, cancelled, breaker_trips) = if overlaps {
		// `split_min_bytes` selects the store-wide split-not-rewrite floor; absent → the
		// default 50 MiB floor (every aspect's small components full-rewrite).
		let sweep = match split_min_bytes {
			Some(min) => store.reconcile_all_overlaps_with_policy(weft_physical_type::SplitPolicy::new(min), wait).await.map_err(|err| ApiError::internal(err.to_string()))?,
			None => store.reconcile_all_overlaps(wait).await.map_err(|err| ApiError::internal(err.to_string()))?,
		};
		if sweep.aspects_reconciled > 0 {
			metrics.record_reconcile_sweep(u64::try_from(sweep.aspects_reconciled).unwrap_or(u64::MAX), u64::try_from(sweep.segments_removed).unwrap_or(u64::MAX));
		}
		("overlaps", sweep.aspects_scanned, sweep.aspects_reconciled, sweep.segments_removed, 0, 0, SweepFailure::list(&sweep.failed), sweep.busy, sweep.tripped, sweep.cancelled, sweep.breaker_trips)
	} else if hot_cold {
		let sweep = store.reconcile_all_hot_cold(threshold, wait).await.map_err(|err| ApiError::internal(err.to_string()))?;
		if sweep.aspects_reconciled > 0 {
			metrics.record_reconcile_sweep(u64::try_from(sweep.aspects_reconciled).unwrap_or(u64::MAX), u64::try_from(sweep.segments_reconciled()).unwrap_or(u64::MAX));
		}
		("hot_cold", sweep.aspects_scanned, sweep.aspects_reconciled, sweep.segments_reconciled(), sweep.cold_reconciled, sweep.hot_reconciled, SweepFailure::list(&sweep.failed), sweep.busy, sweep.tripped, sweep.cancelled, sweep.breaker_trips)
	} else {
		let sweep = store.reconcile_all_over_threshold(threshold, wait).await.map_err(|err| ApiError::internal(err.to_string()))?;
		if sweep.aspects_reconciled > 0 {
			metrics.record_reconcile_sweep(u64::try_from(sweep.aspects_reconciled).unwrap_or(u64::MAX), u64::try_from(sweep.segments_reconciled).unwrap_or(u64::MAX));
		}
		("threshold", sweep.aspects_scanned, sweep.aspects_reconciled, sweep.segments_reconciled, 0, 0, SweepFailure::list(&sweep.failed), sweep.busy, sweep.tripped, sweep.cancelled, sweep.breaker_trips)
	};
	// The sweep ran (ROB-21): record its maintenance outcome — a manual trigger
	// counts exactly like a daemon tick, and it counts even when the sweep left
	// busy aspects behind (the 409 below) since those aspects are in the count.
	metrics.record_maintenance_sweep(cancelled, u64::try_from(breaker_trips).unwrap_or(u64::MAX), u64::try_from(tripped.len()).unwrap_or(u64::MAX), u64::try_from(busy.len()).unwrap_or(u64::MAX));
	if !failed.is_empty() {
		metrics.record_reconcile_failures(u64::try_from(failed.len()).unwrap_or(u64::MAX));
	}
	if !busy.is_empty() {
		return Err(ApiError::busy(format!("aspects {busy:?} were held by other maintenance operations for the whole {:?} wait and were not swept; the other {} aspects were swept; retry", store.maintenance_wait(), aspects_scanned.saturating_sub(busy.len()))));
	}
	let unsorted_segments = store.store_stats().await.map_err(|err| ApiError::internal(err.to_string()))?.unsorted_segments;
	let overlapping_segments = store.store_overlapping_segments().await.map_err(|err| ApiError::internal(err.to_string()))?;
	Ok((StatusCode::OK, Json(ReconcileStoreResponse { threshold, mode, aspects_scanned, aspects_reconciled, segments_reconciled, cold_reconciled, hot_reconciled, unsorted_segments, overlapping_segments, failed, tripped })).into_response())
}

/// Query parameters for `POST /api/v1/storage/{aspect}/squash`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SquashParams {
	/// Optional segment-count cap (roadmap Phase 4.6): squash **only** when the aspect
	/// has more than this many segments — the `QuestDB`-`max.splits`-style trigger that
	/// bounds split-path fragmentation. A value of 0 clamps to 1. When absent, the
	/// squash runs unconditionally.
	pub max_segments: Option<usize>,
}

/// Response body for `POST /api/v1/storage/{aspect}/squash` — the outcome of a
/// segment squash pass.
#[derive(Debug, Clone, Serialize)]
pub struct SquashResponse {
	/// The aspect squashed.
	pub aspect: String,
	/// Whether the squash actually ran. `false` only when a `max_segments` cap was
	/// given and the aspect's segment count held at or below it (nothing rewritten).
	pub triggered: bool,
	/// Number of segments removed by folding the aspect into one (0 when it already had
	/// fewer than two segments, or the pass did not trigger).
	pub removed: usize,
	/// The aspect's segment count *after* the pass — 1 once a squash has folded it.
	pub segment_count: usize,
}

/// Handle `POST /api/v1/storage/{aspect}/squash`: fold an aspect's segments into one
/// (roadmap Phase 4.6 — the squash half of the split-not-rewrite path).
///
/// With no `max_segments` query param it squashes unconditionally
/// ([`SegmentStore::squash_aspect`](weftdb::SegmentStore::squash_aspect)); with
/// `?max_segments=N` it delegates to the threshold-gated
/// [`squash_aspect_if_exceeds`](weftdb::SegmentStore::squash_aspect_if_exceeds), so
/// the rewrite runs only when the segment count exceeds `N` — the trigger that bounds
/// the fragmentation repeated split carve-offs create. Returns `200 OK` with whether
/// it triggered, how many segments it removed, and the post-pass segment count. Like
/// the reconcile endpoint, it waits for an aspect another maintenance operation holds up
/// to the store's maintenance wait (30 s by default), then answers `409 Conflict`.
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached,
/// [`ApiError::aspect_not_found`] when the aspect is undeclared,
/// [`ApiError::bad_request`] when its name is not safe as a file name (declared
/// before names were checked),
/// [`ApiError::busy`] when another maintenance operation held the aspect for the
/// whole wait, and [`ApiError::internal`] on a read/seal/control-plane failure.
pub async fn squash_aspect(State(state): State<AppState>, Path(aspect): Path<String>, StrictQuery(params): StrictQuery<SquashParams>) -> Result<Response, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	let budget = state.memory_budget().clone();
	drop(state);
	if let Some(err) = check_budget_for_pass(&budget, "squash_aspect", 1) {
		return Err(err);
	}
	// Undeclared aspect → 404 (mirrors the reconcile/read surfaces).
	if store.schema_for(&aspect).await.map_err(|err| error::classify_read(&err))?.is_none() {
		return Err(ApiError::aspect_not_found(format!("aspect `{aspect}` has no declared schema in the segment store")));
	}
	let (triggered, removed) = match params.max_segments {
		Some(max) => store.squash_aspect_if_exceeds(&aspect, max).await.map_err(|err| maintenance_error(&err))?.map_or((false, 0), |removed| (true, removed)),
		None => (true, store.squash_aspect(&aspect).await.map_err(|err| maintenance_error(&err))?),
	};
	let segment_count = store.segment_count(&aspect).await.map_err(|err| ApiError::internal(err.to_string()))?;
	drop(store);
	Ok((StatusCode::OK, Json(SquashResponse { aspect, triggered, removed, segment_count })).into_response())
}

/// Query parameters for `POST /api/v1/storage/{aspect}/compact`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompactParams {
	/// The target segment size in **rows** (required). The aspect's segments are
	/// coalesced toward ~this many rows per segment, leaving already-large segments
	/// untouched — holding fragmentation near the read-optimal size rather than folding
	/// to one (which `squash` does). Absent → `400`.
	pub target_rows: Option<usize>,
}

/// Response body for `POST /api/v1/storage/{aspect}/compact` — the outcome of a
/// size-targeted compaction pass.
#[derive(Debug, Clone, Serialize)]
pub struct CompactResponse {
	/// The aspect compacted.
	pub aspect: String,
	/// Number of segments removed by coalescing groups toward the target size (0 when
	/// nothing coalesced — fewer than two segments, or every segment already ≥ target).
	pub removed: usize,
	/// The aspect's segment count *after* the pass.
	pub segment_count: usize,
}

/// Handle `POST /api/v1/storage/{aspect}/compact?target_rows=N`: coalesce an aspect's
/// segments toward ~`N` rows per segment (roadmap Phase 4.6 — the size-aware
/// counterpart of `squash`, which folds to one).
///
/// The manual counterpart of the `WEFT_COMPACT_TARGET_ROWS` daemon pass, delegating to
/// [`SegmentStore::squash_aspect_to_target_rows`](weftdb::SegmentStore::squash_aspect_to_target_rows).
/// Returns `200 OK` with how many segments it removed and the post-pass segment count.
/// Like the reconcile endpoint, it waits for an aspect another maintenance operation holds
/// up to the store's maintenance wait (30 s by default), then answers `409 Conflict`.
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached,
/// [`ApiError::bad_request`] when `target_rows` is absent or the aspect's name is not
/// safe as a file name (declared before names were checked),
/// [`ApiError::aspect_not_found`] when the aspect is undeclared,
/// [`ApiError::busy`] when another maintenance operation held the aspect for the
/// whole wait, and [`ApiError::internal`] on a read/seal/control-plane failure.
pub async fn compact_aspect(State(state): State<AppState>, Path(aspect): Path<String>, StrictQuery(params): StrictQuery<CompactParams>) -> Result<Response, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	let budget = state.memory_budget().clone();
	drop(state);
	if let Some(err) = check_budget_for_pass(&budget, "compact_aspect", 1) {
		return Err(err);
	}
	let target_rows = params.target_rows.ok_or_else(|| ApiError::bad_request("compact requires a target_rows query parameter".to_string()))?;
	// Undeclared aspect → 404 (mirrors the reconcile/squash surfaces).
	if store.schema_for(&aspect).await.map_err(|err| error::classify_read(&err))?.is_none() {
		return Err(ApiError::aspect_not_found(format!("aspect `{aspect}` has no declared schema in the segment store")));
	}
	let removed = store.squash_aspect_to_target_rows(&aspect, target_rows).await.map_err(|err| maintenance_error(&err))?;
	let segment_count = store.segment_count(&aspect).await.map_err(|err| ApiError::internal(err.to_string()))?;
	drop(store);
	Ok((StatusCode::OK, Json(CompactResponse { aspect, removed, segment_count })).into_response())
}

/// Query parameters for `POST /api/v1/storage/{aspect}/split`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplitParams {
	/// The segment id to split (required).
	pub segment: Option<u64>,
	/// The boundary timestamp (epoch integer in the aspect's declared unit). Rows with
	/// timestamp < `at` stay in the prefix segment; rows with timestamp >= `at` are carved
	/// into a new suffix segment.
	pub at: Option<i64>,
}

/// Response body for `POST /api/v1/storage/{aspect}/split` — the outcome of a
/// manual segment split.
#[derive(Debug, Clone, Serialize)]
pub struct SplitResponse {
	/// The aspect split.
	pub aspect: String,
	/// Whether the split produced a new segment (`true`) or was a no-op because the
	/// boundary fell outside the segment's row range (`false`).
	pub split: bool,
	/// The newly-carved suffix segment's id (absent when the split was a no-op).
	pub suffix_id: Option<u64>,
}

/// Handle `POST /api/v1/storage/{aspect}/split`: carve a segment at a timestamp
/// boundary into a prefix and a suffix (roadmap B-rest split-not-rewrite carve-off).
///
/// The caller names the segment to split (`?segment=<id>`) and the boundary timestamp
/// (`?at=<epoch>`). Rows strictly before `at` stay in the original segment (the prefix),
/// and rows at or after `at` are sealed into a new suffix segment with a fresh id.
/// When the boundary falls outside the segment's row range (before its earliest row or
/// at or after its latest row), the split is a no-op: no new segment is created, the
/// response carries `split: false` and no `suffix_id`.
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached,
/// [`ApiError::bad_request`] when `segment` or `at` is absent or the aspect's name is
/// not safe as a file name (declared before names were checked),
/// [`ApiError::aspect_not_found`] when the aspect is undeclared,
/// [`ApiError::busy`] when another maintenance operation held the aspect for the
/// whole wait, `404 segment_not_found` when the segment id does not exist
/// in the aspect (#997), `409 segment_not_sorted` when the segment is not
/// time-sorted (#1017), and [`ApiError::internal`] on a read/seal/control-plane
/// failure.
pub async fn split_segment(State(state): State<AppState>, Path(aspect): Path<String>, StrictQuery(params): StrictQuery<SplitParams>) -> Result<Json<SplitResponse>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	let budget = state.memory_budget().clone();
	drop(state);
	if let Some(err) = check_budget_for_pass(&budget, "split_segment", 1) {
		return Err(err);
	}
	let id = params.segment.ok_or_else(|| ApiError::bad_request("split requires a segment query parameter".to_string()))?;
	let boundary = params.at.ok_or_else(|| ApiError::bad_request("split requires an at query parameter".to_string()))?;
	// Undeclared aspect → 404 (mirrors the reconcile/squash/compact surfaces).
	if store.schema_for(&aspect).await.map_err(|err| error::classify_read(&err))?.is_none() {
		return Err(ApiError::aspect_not_found(format!("aspect `{aspect}` has no declared schema in the segment store")));
	}
	let suffix_id = store.split_segment(&aspect, id, boundary).await.map_err(|err| maintenance_error(&err))?;
	drop(store);
	Ok(Json(SplitResponse { aspect, split: suffix_id.is_some(), suffix_id }))
}

/// Query parameters for `GET /api/v1/storage/quarantine`: restrict the listing to
/// one aspect when present, list every aspect when absent.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuarantineParams {
	/// The aspect to list, when present.
	pub aspect: Option<String>,
}

/// Handle `POST /api/v1/storage/fsck`: run the recovery pass now, with repair
/// (never report-only: an operator asking for fsck is asking for the repair),
/// and answer with its counts.
///
/// The same pass runs at startup, where a
/// newer-layout store gets the report-only form instead.
///
/// # Errors
///
/// The unconfigured-store refusal when no store is configured; otherwise the store's refusal, mapped
/// by `maintenance_error`.
pub async fn fsck_store(State(state): State<AppState>) -> Result<Json<weftdb::RecoveryReport>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	drop(state);
	let report = store.fsck(false).await.map_err(|err| maintenance_error(&err))?;
	drop(store);
	Ok(Json(report))
}

/// Handle `GET /api/v1/storage/quarantine`: list the quarantine records, of one
/// aspect for `?aspect=` or of every aspect without it.
///
/// Records, not segment
/// contents: the listing names what recovery removed and why, and the file
/// under `segments/quarantine/` is what an operator inspects.
///
/// # Errors
///
/// The unconfigured-store refusal when no store is configured; otherwise the store's refusal, mapped
/// by `maintenance_error`.
pub async fn quarantine_list(State(state): State<AppState>, StrictQuery(params): StrictQuery<QuarantineParams>) -> Result<Json<Vec<weftdb::QuarantineRecord>>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	drop(state);
	let records = store.quarantine_list(params.aspect.as_deref()).await.map_err(|err| maintenance_error(&err))?;
	drop(store);
	Ok(Json(records))
}

/// Handle `POST /api/v1/storage/quarantine/{aspect}/{id}/{gen}/release`: put one
/// quarantined segment back into reads, exactly as quarantine recorded it.
///
/// A
/// record that does not exist is a 404, following the backup routes' precedent
/// for a missing named resource.
///
/// # Errors
///
/// The unconfigured-store refusal when no store is configured, a 404 when no such quarantine record
/// exists; otherwise the store's refusal, mapped by `maintenance_error`.
pub async fn quarantine_release(State(state): State<AppState>, Path((aspect, id, gen)): Path<(String, u64, u64)>) -> Result<Json<weftdb::QuarantineRecord>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	drop(state);
	let record = store.quarantine_release(&aspect, id, gen).await.map_err(|err| if err.to_string().starts_with("no quarantine record") { ApiError::aspect_not_found(err.to_string()) } else { maintenance_error(&err) })?;
	drop(store);
	Ok(Json(record))
}

/// Handle `POST /api/v1/storage/quarantine/{aspect}/{id}/{gen}/purge`: delete one
/// quarantine record and unlink its file, of either class.
///
/// The operator's
/// explicit purge is the only purge a suspect record ever gets.
///
/// # Errors
///
/// The unconfigured-store refusal when no store is configured, a 404 when no such quarantine record
/// exists; otherwise the store's refusal, mapped by `maintenance_error`.
pub async fn quarantine_purge(State(state): State<AppState>, Path((aspect, id, gen)): Path<(String, u64, u64)>) -> Result<Json<weftdb::QuarantineRecord>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	drop(state);
	let record = store.quarantine_purge(&aspect, id, gen).await.map_err(|err| if err.to_string().starts_with("no quarantine record") { ApiError::aspect_not_found(err.to_string()) } else { maintenance_error(&err) })?;
	drop(store);
	Ok(Json(record))
}

/// Response body for `POST /api/v1/storage/quarantine/purge-expired`: how many
/// corrupt records passed their TTL and were purged. Suspect records are never
/// counted here, however old they are.
#[derive(Debug, Clone, Serialize)]
pub struct PurgeExpiredResponse {
	/// Corrupt quarantine records purged by this call.
	pub purged: usize,
}

/// Handle `POST /api/v1/storage/quarantine/purge-expired`: purge every corrupt
/// quarantine record whose TTL has passed, and report how many went.
///
/// # Errors
///
/// The unconfigured-store refusal when no store is configured; otherwise the store's refusal, mapped
/// by `maintenance_error`.
pub async fn purge_expired_quarantine(State(state): State<AppState>) -> Result<Json<PurgeExpiredResponse>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	drop(state);
	let purged = store.purge_expired_quarantine().await.map_err(|err| maintenance_error(&err))?;
	drop(store);
	Ok(Json(PurgeExpiredResponse { purged }))
}

/// Response body for `POST /api/v1/storage/{aspect}/expire` — the outcome of an
/// expiry sweep and purge on the store.
///
/// The endpoint validates the aspect but runs the store-wide purge, so the
/// response carries the full [`ExpirySweep`] for every aspect touched. Fields
/// map directly to [`weftdb::ExpirySweep`] fields.
#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct ExpireResponse {
	/// Aspects whose expired rows were counted and their wholly-expired segments
	/// dropped.
	pub aspects_cleaned: Vec<String>,
	/// Aspects that were busy (another maintenance operation held the lock).
	pub busy: Vec<String>,
	/// Aspects whose sweep produced an error, each `{aspect, error}`.
	pub failed: Vec<SweepFailure>,
	/// Total rows counted as expired across all aspects.
	pub rows_expired: u64,
	/// Total segments removed across all aspects.
	pub segments_dropped: u64,
	/// Total segments holding both expired and live rows across all aspects.
	pub partial_segments: u64,
	/// Segments wholly expired but kept on disk because they overlapped a
	/// surviving segment of the same series.
	pub shadowed_and_kept: u64,
}

impl From<ExpirySweep> for ExpireResponse {
	fn from(sweep: ExpirySweep) -> Self {
		Self { aspects_cleaned: sweep.aspects_cleaned, busy: sweep.busy, failed: SweepFailure::list(&sweep.failed), rows_expired: sweep.rows_expired, segments_dropped: sweep.segments_dropped, partial_segments: sweep.partial_segments, shadowed_and_kept: sweep.shadowed_and_kept }
	}
}

/// Nanoseconds since the Unix epoch at the moment the handler runs.
fn now_ns() -> i64 {
	std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// Handle `POST /api/v1/storage/{aspect}/expire`: run the store-wide expiry sweep
/// and purge, returning a report of what was found and dropped.
///
/// Validates that `aspect` has a declared schema before running the sweep,
/// returning `404` for an undeclared aspect. The sweep runs on **every**
/// declared aspect (the library provides only store-wide sweep), not only
/// the named aspect, because the maintenance-lock cost has been incurred.
/// The response carries the full report.
///
/// # Errors
///
/// The unconfigured-store refusal when no store is configured; otherwise the
/// store's refusal, mapped by `maintenance_error`.
pub async fn expire_aspect(State(state): State<AppState>, Path(aspect): Path<String>) -> Result<Json<ExpireResponse>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	let budget = state.memory_budget().clone();
	drop(state);
	// Undeclared aspect → 404 (mirrors the read surface's not-found semantics).
	if store.schema_for(&aspect).await.map_err(|err| maintenance_error(&err))?.is_none() {
		return Err(ApiError::aspect_not_found(format!("aspect `{aspect}` has no declared schema in the segment store")));
	}
	if let Some(err) = check_budget_for_pass(&budget, "expire_aspect", 1) {
		return Err(err);
	}
	let now = now_ns();
	let sweep = store.purge_expired(now).await.map_err(|err| maintenance_error(&err))?;
	drop(store);
	Ok(Json(ExpireResponse::from(sweep)))
}

// ── B-REST-3 (#880): metadata repair and rollup backfill endpoints ────────

/// Response body for `POST /api/v1/storage/metadata/rebuild` — the store-wide
/// aspect-metadata rebuild.
#[derive(Debug, Clone, Serialize)]
pub struct RebuildAllMetadataResponse {
	/// Number of aspects whose rollup was rebuilt from the segment index.
	pub aspects_rebuilt: usize,
}

/// Handle `POST /api/v1/storage/metadata/rebuild`: re-derive **every** aspect's
/// rollup from the durable segment index (roadmap #880).
///
/// Delegates to [`SegmentStore::rebuild_all_metadata`](weftdb::SegmentStore::rebuild_all_metadata).
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached, or
/// [`ApiError::internal`] when the store reports a read or write failure.
pub async fn rebuild_all_metadata(State(state): State<AppState>) -> Result<Json<RebuildAllMetadataResponse>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	drop(state);
	let aspects_rebuilt = store.rebuild_all_metadata().await.map_err(|err| ApiError::internal(err))?;
	drop(store);
	Ok(Json(RebuildAllMetadataResponse { aspects_rebuilt }))
}

/// Serializable representation of a rebuilt aspect's metadata.
#[derive(Debug, Clone, Serialize)]
pub struct AspectMetadataResponse {
	/// Number of sealed segments recorded for the aspect.
	pub segment_count: usize,
	/// Total rows (present and null) across every segment.
	pub total_rows: u64,
	/// Total null rows across every segment.
	pub total_nulls: u64,
	/// Total realized on-disk bytes across every `.weftseg` frame.
	pub total_bytes: u64,
	/// The number of sealed segments whose timestamps are **not** monotonic
	/// non-decreasing.
	pub unsorted_segments: usize,
	/// The inclusive `(min, max)` timestamp span, or `null` when the aspect
	/// holds no non-empty segment.
	pub time_range: Option<(i64, i64)>,
	/// The inclusive `(min, max)` value span as decimal strings, or `null`
	/// when the aspect holds no value-bearing segment.
	pub value_range: Option<(String, String)>,
}

impl From<weftdb::AspectMetadata> for AspectMetadataResponse {
	fn from(meta: weftdb::AspectMetadata) -> Self {
		Self { segment_count: meta.segment_count, total_rows: meta.total_rows, total_nulls: meta.total_nulls, total_bytes: meta.total_bytes, unsorted_segments: meta.unsorted_segments, time_range: meta.time_range, value_range: meta.value_range.map(|(lo, hi)| (lo.to_string(), hi.to_string())) }
	}
}

/// Handle `POST /api/v1/storage/{aspect}/metadata/rebuild`: recompute one
/// aspect's rollup from its segment index (roadmap #880).
///
/// Delegates to [`SegmentStore::rebuild_aspect_metadata`](weftdb::SegmentStore::rebuild_aspect_metadata).
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached,
/// [`ApiError::aspect_not_found`] when the aspect is undeclared, or
/// [`ApiError::internal`] when the store reports a read or write failure.
pub async fn rebuild_aspect_metadata(State(state): State<AppState>, Path(aspect): Path<String>) -> Result<Json<AspectMetadataResponse>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	drop(state);
	// Undeclared aspect → 404 (mirrors the read surface's not-found semantics).
	if store.schema_for(&aspect).await.map_err(|err| error::classify_read(&err))?.is_none() {
		return Err(ApiError::aspect_not_found(format!("aspect `{aspect}` has no declared schema in the segment store")));
	}
	let meta = store.rebuild_aspect_metadata(&aspect).await.map_err(|err| ApiError::internal(err))?;
	drop(store);
	Ok(Json(AspectMetadataResponse::from(meta)))
}

/// Response body for `POST /api/v1/storage/rollups/backfill` — the number of
/// missing rollup rows materialized.
#[derive(Debug, Clone, Serialize)]
pub struct BackfillRollupsResponse {
	/// Number of rollup rows that were missing and have now been rebuilt.
	pub rollups_backfilled: usize,
}

/// Handle `POST /api/v1/storage/rollups/backfill`: backfill the materialized
/// rollup rows that are missing (roadmap #880).
///
/// Delegates to [`SegmentStore::backfill_missing_rollups`](weftdb::SegmentStore::backfill_missing_rollups).
///
/// # Errors
///
/// [`ApiError::unconfigured`] when no store is attached, or
/// [`ApiError::internal`] when the store reports a read or write failure.
pub async fn backfill_missing_rollups(State(state): State<AppState>) -> Result<Json<BackfillRollupsResponse>, ApiError> {
	let store = state.store().cloned().ok_or_else(ApiError::unconfigured)?;
	drop(state);
	let rollups_backfilled = store.backfill_missing_rollups().await.map_err(|err| ApiError::internal(err))?;
	drop(store);
	Ok(Json(BackfillRollupsResponse { rollups_backfilled }))
}

#[cfg(test)]
mod tests {

	use std::sync::Arc;

	use axum::{
		body::Body, http::{Request, StatusCode}
	};
	use tempfile::TempDir;
	use tower::ServiceExt;
	use weft_physical_type::{AspectSchema, PhysicalType, TimeUnit};
	use weftdb::SegmentStore;

	use crate::{app_with_state, test_support::*, AppState};

	#[tokio::test]
	async fn reconcile_endpoint_orders_an_out_of_order_aspect() {
		let dir = TempDir::new().unwrap();
		// Ingest an out-of-order batch (no require_sorted) — it seals unsorted.
		let router = router_with_declared_price(&dir).await;
		let ooo = serde_json::json!({ "points": [
			{ "timestamp": 100, "value": "1.5" },
			{ "timestamp": 130, "value": "4.5" },
			{ "timestamp": 110, "value": "2.5" },
		] });
		let (status, body) = post_json(router, "/api/v1/storage/price/points", &ooo).await;
		assert_eq!(status, StatusCode::CREATED, "body: {body}");
		assert_eq!(body["time_sorted"], false, "an out-of-order batch seals unsorted");

		// Before reconciliation the aspect reports one out-of-order segment.
		let router = router_with_declared_price_reopened(&dir).await;
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/price/stats").body(Body::empty()).unwrap()).await.unwrap();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let before: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(before["unsorted_segments"], 1);

		// Reconcile via the endpoint: one segment rewritten, order-health now clean.
		let router = router_with_declared_price_reopened(&dir).await;
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/price/reconcile").body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(status, StatusCode::OK, "body: {json}");
		assert_eq!(json["aspect"], "price");
		assert_eq!(json["reconciled"], 1);
		assert_eq!(json["unsorted_segments"], 0);

		// The rows read back in timestamp order after reconciliation.
		let router = router_with_declared_price_reopened(&dir).await;
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/price/points?start=0&end=1000").body(Body::empty()).unwrap()).await.unwrap();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let read: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		let timestamps: Vec<i64> = read["points"].as_array().unwrap().iter().map(|p| p["timestamp"].as_i64().unwrap()).collect();
		assert_eq!(timestamps, vec![100, 110, 130]);
	}

	#[tokio::test]
	async fn reconcile_endpoint_threshold_gates_the_pass() {
		let dir = TempDir::new().unwrap();
		// Ingest one out-of-order batch — the backlog is a single unsorted segment.
		let router = router_with_declared_price(&dir).await;
		let ooo = serde_json::json!({ "points": [
			{ "timestamp": 100, "value": "1.5" },
			{ "timestamp": 130, "value": "4.5" },
			{ "timestamp": 110, "value": "2.5" },
		] });
		let (status, _body) = post_json(router, "/api/v1/storage/price/points", &ooo).await;
		assert_eq!(status, StatusCode::CREATED);

		// threshold=2 is not met by a backlog of 1: the pass holds, nothing rewritten.
		let router = router_with_declared_price_reopened(&dir).await;
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/price/reconcile?threshold=2").body(Body::empty()).unwrap()).await.unwrap();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let held: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(held["triggered"], false, "below the threshold the pass does not run");
		assert_eq!(held["reconciled"], 0);
		assert_eq!(held["unsorted_segments"], 1, "the backlog is left out of order");

		// threshold=1 is met: the pass fires and clears the backlog.
		let router = router_with_declared_price_reopened(&dir).await;
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/price/reconcile?threshold=1").body(Body::empty()).unwrap()).await.unwrap();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let fired: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(fired["triggered"], true, "at the threshold the pass runs");
		assert_eq!(fired["reconciled"], 1);
		assert_eq!(fired["unsorted_segments"], 0);
	}

	#[tokio::test]
	async fn reconcile_store_endpoint_sweeps_every_aspect() {
		let dir = TempDir::new().unwrap();
		let sc = weft_physical_type::AspectSchema::new(weft_physical_type::PhysicalType::F64, "0".parse().unwrap(), weft_physical_type::TimeUnit::Seconds);
		let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens"));
		store.declare("a", &sc).await.expect("declares a");
		store.declare("b", &sc).await.expect("declares b");
		// One out-of-order segment in each aspect.
		store.seal("a", &sc, &[100_i64, 130, 110], &["1".parse().unwrap(), "3".parse().unwrap(), "2".parse().unwrap()]).await.expect("seal a");
		store.seal("b", &sc, &[200_i64, 240, 210], &["4".parse().unwrap(), "6".parse().unwrap(), "5".parse().unwrap()]).await.expect("seal b");

		// Store-wide sweep with no threshold (defaults to 1): both aspects reconciled.
		let router = app_with_state(AppState::new().with_store(store.clone()));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/reconcile").body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		drop(store);
		assert_eq!(status, StatusCode::OK, "body: {json}");
		assert_eq!(json["threshold"], 1);
		assert_eq!(json["aspects_scanned"], 2);
		assert_eq!(json["aspects_reconciled"], 2);
		assert_eq!(json["segments_reconciled"], 2);
		assert_eq!(json["unsorted_segments"], 0);
		assert_eq!(json["overlapping_segments"], 0, "the reconciled segments cover disjoint windows");
		assert_eq!(json["failed"], serde_json::json!([]), "a clean sweep lists no failures");
	}

	/// Crash-consistency S4: six aspects (`s1`..`s6`), each with three out-of-order,
	/// time-overlapping segments, and `s2`'s lowest-id frame truncated to half its length.
	/// Every store-wide reconcile mode must answer `200`, sweep the five healthy aspects and
	/// list `s2` (with the damaged frame in its error) in `failed`; before S4 the request
	/// failed with a `500` at `s2` and `s3`..`s6` were never swept.
	#[tokio::test]
	async fn reconcile_store_endpoint_lists_a_failed_aspect_and_sweeps_the_rest() {
		let sc = weft_physical_type::AspectSchema::new(weft_physical_type::PhysicalType::F64, "0".parse().unwrap(), weft_physical_type::TimeUnit::Seconds);
		let v = |s: &str| -> bigdecimal::BigDecimal { s.parse().unwrap() };
		for uri in ["/api/v1/storage/reconcile", "/api/v1/storage/reconcile?hot_cold=true", "/api/v1/storage/reconcile?overlaps=true", "/api/v1/storage/reconcile?overlaps=true&split_min_bytes=1"] {
			let dir = TempDir::new().unwrap();
			let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens"));
			let mut damaged_frame: Option<String> = None;
			for aspect in ["s1", "s2", "s3", "s4", "s5", "s6"] {
				store.declare(aspect, &sc).await.expect("declares");
				let first = store.seal(aspect, &sc, &[100_i64, 130, 110], &[v("1"), v("3"), v("2")]).await.expect("seal 0");
				store.seal(aspect, &sc, &[120_i64, 150, 125], &[v("4"), v("6"), v("5")]).await.expect("seal 1");
				store.seal(aspect, &sc, &[140_i64, 170, 145], &[v("7"), v("9"), v("8")]).await.expect("seal 2");
				if aspect == "s2" {
					damaged_frame = Some(first.path.clone());
					let file = std::fs::OpenOptions::new().write(true).open(&first.path).expect("opens frame");
					let len = file.metadata().expect("stats frame").len();
					file.set_len(len / 2).expect("truncates frame");
				}
			}
			let router = app_with_state(AppState::new().with_store(store.clone()));
			let response = router.oneshot(Request::builder().method("POST").uri(uri).body(Body::empty()).unwrap()).await.unwrap();
			let status = response.status();
			let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
			let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
			let s6 = store.aspect_stats("s6").await.unwrap();
			drop(store);
			assert_eq!(status, StatusCode::OK, "{uri}: a failed aspect does not fail the request: {json}");
			assert_eq!(json["aspects_scanned"], 6, "{uri}");
			assert_eq!(json["aspects_reconciled"], 5, "{uri}: every healthy aspect is swept: {json}");
			let failed = json["failed"].as_array().unwrap_or_else(|| panic!("{uri}: failed is a list: {json}"));
			assert_eq!(failed.len(), 1, "{uri}: only the damaged aspect fails: {json}");
			assert_eq!(failed[0]["aspect"], "s2", "{uri}");
			assert!(failed[0]["error"].as_str().unwrap_or_default().contains(std::path::Path::new(damaged_frame.as_ref().unwrap()).file_name().and_then(|name| name.to_str()).unwrap_or_default()), "{uri}: the error names the damaged frame: {json}");
			let reached = if uri.contains("overlaps") { s6.overlapping_segments == 0 } else { s6.unsorted_segments == 0 };
			assert!(reached, "{uri}: the last aspect in name order is still reached: {s6:?}");
		}
	}

	/// ROB-19: once an aspect's maintenance circuit breaker has tripped, the
	/// store-wide sweep response lists it in `tripped` and records no new
	/// failure for it, while the healthy aspects are still swept.
	#[tokio::test]
	async fn reconcile_store_endpoint_lists_a_tripped_aspect() {
		let dir = TempDir::new().unwrap();
		let sc = weft_physical_type::AspectSchema::new(weft_physical_type::PhysicalType::F64, "0".parse().unwrap(), weft_physical_type::TimeUnit::Seconds);
		let v = |s: &str| -> bigdecimal::BigDecimal { s.parse().unwrap() };
		let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens").with_maintenance_breaker(weftdb::MaintenanceBreaker { failure_threshold: 1, cooldown: std::time::Duration::from_secs(60) }));
		store.declare("bad", &sc).await.expect("declares bad");
		store.declare("good", &sc).await.expect("declares good");
		let first = store.seal("bad", &sc, &[100_i64, 130, 110], &[v("1"), v("3"), v("2")]).await.expect("seal bad");
		store.seal("good", &sc, &[100_i64, 130, 110], &[v("1"), v("3"), v("2")]).await.expect("seal good");
		let file = std::fs::OpenOptions::new().write(true).open(&first.path).expect("opens frame");
		let len = file.metadata().expect("stats frame").len();
		file.set_len(len / 2).expect("truncates frame");
		drop(file);

		// First sweep: the damaged aspect fails (and trips its breaker); the
		// healthy one reconciles. Nothing is tripped yet.
		let router = app_with_state(AppState::new().with_store(store.clone()));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/reconcile").body(Body::empty()).unwrap()).await.unwrap();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(json["failed"].as_array().map(Vec::len), Some(1), "the damaged aspect fails: {json}");
		assert_eq!(json["tripped"], serde_json::json!([]), "nothing tripped on the first sweep: {json}");

		// Second sweep: the tripped aspect is listed in `tripped` and no new
		// failure is recorded for it.
		let router = app_with_state(AppState::new().with_store(store.clone()));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/reconcile").body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		drop(store);
		assert_eq!(status, StatusCode::OK, "body: {json}");
		assert_eq!(json["tripped"], serde_json::json!(["bad"]), "the tripped aspect is listed: {json}");
		assert_eq!(json["failed"], serde_json::json!([]), "a tripped aspect records no new failure: {json}");
	}

	#[tokio::test]
	async fn compact_endpoint_coalesces_toward_target_and_requires_the_param() {
		let dir = TempDir::new().unwrap();
		let sc = weft_physical_type::AspectSchema::new(weft_physical_type::PhysicalType::F64, "0".parse().unwrap(), weft_physical_type::TimeUnit::Seconds);
		let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens"));
		store.declare("load", &sc).await.expect("declares");
		// Six disjoint 2-row segments; target 6 coalesces them in triples → two segments.
		for seg in 0..6_i64 {
			let base = seg * 100;
			store.seal("load", &sc, &[base, base + 10], &["1".parse().unwrap(), "2".parse().unwrap()]).await.expect("seals");
		}

		// Missing target_rows → 400.
		let router = app_with_state(AppState::new().with_store(store.clone()));
		let bad = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/load/compact").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(bad.status(), StatusCode::BAD_REQUEST, "compact needs a target_rows param");

		// target_rows=6 coalesces six 2-row segments → two 6-row segments (4 removed).
		let router = app_with_state(AppState::new().with_store(store.clone()));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/load/compact?target_rows=6").body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		drop(store);
		assert_eq!(status, StatusCode::OK, "body: {json}");
		assert_eq!(json["aspect"], "load");
		assert_eq!(json["removed"], 4, "six segments coalesced to two (two triples)");
		assert_eq!(json["segment_count"], 2, "held near the target size, not folded to one");
	}

	#[tokio::test]
	async fn reconcile_store_endpoint_overlaps_merges_across_aspects() {
		let dir = TempDir::new().unwrap();
		let sc = weft_physical_type::AspectSchema::new(weft_physical_type::PhysicalType::F64, "0".parse().unwrap(), weft_physical_type::TimeUnit::Seconds);
		let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens"));
		store.declare("a", &sc).await.expect("declares a");
		store.declare("b", &sc).await.expect("declares b");
		// a: an overlapping pair. b: disjoint segments (untouched).
		store.seal("a", &sc, &[0_i64, 10, 20], &["1".parse().unwrap(), "2".parse().unwrap(), "3".parse().unwrap()]).await.expect("a older");
		store.seal("a", &sc, &[10_i64, 20, 30], &["4".parse().unwrap(), "5".parse().unwrap(), "6".parse().unwrap()]).await.expect("a newer");
		store.seal("b", &sc, &[0_i64, 10, 20], &["7".parse().unwrap(), "8".parse().unwrap(), "9".parse().unwrap()]).await.expect("b lo");
		store.seal("b", &sc, &[100_i64, 110, 120], &["1".parse().unwrap(), "2".parse().unwrap(), "3".parse().unwrap()]).await.expect("b hi");

		let router = app_with_state(AppState::new().with_store(store.clone()));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/reconcile?overlaps=true").body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		drop(store);
		assert_eq!(status, StatusCode::OK, "body: {json}");
		assert_eq!(json["mode"], "overlaps");
		assert_eq!(json["aspects_reconciled"], 1, "only a had an overlap to merge");
		assert_eq!(json["segments_reconciled"], 1, "one segment merged away");
		assert_eq!(json["overlapping_segments"], 0, "no cross-segment overlap remains store-wide");
	}

	#[tokio::test]
	async fn reconcile_store_endpoint_split_min_bytes_carves_cold_prefixes() {
		let dir = TempDir::new().unwrap();
		let sc = weft_physical_type::AspectSchema::new(weft_physical_type::PhysicalType::F64, "0".parse().unwrap(), weft_physical_type::TimeUnit::Seconds);
		let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens"));
		store.declare("a", &sc).await.expect("declares a");
		// A dominant cold base + a small late tail that re-enters it.
		let base_ts: Vec<i64> = (0..=10).map(|i| i * 10).collect();
		let base_values: Vec<bigdecimal::BigDecimal> = (0..=10).map(|i| i.to_string().parse().unwrap()).collect();
		store.seal("a", &sc, &base_ts, &base_values).await.expect("base");
		store.seal("a", &sc, &[90_i64, 100, 110], &["900".parse().unwrap(), "1000".parse().unwrap(), "1100".parse().unwrap()]).await.expect("late");

		let router = app_with_state(AppState::new().with_store(store.clone()));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/reconcile?overlaps=true&split_min_bytes=1").body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		let segments_after = store.segment_count("a").await.unwrap();
		drop(store);
		assert_eq!(status, StatusCode::OK, "body: {json}");
		assert_eq!(json["aspects_reconciled"], 1, "a carried overlap and was split");
		assert_eq!(json["overlapping_segments"], 0);
		assert_eq!(segments_after, 2, "the store-wide split carved the cold prefix off (vs 1 under the default floor)");
	}

	#[tokio::test]
	async fn reconcile_store_endpoint_hot_cold_defers_hot_tails() {
		let dir = TempDir::new().unwrap();
		let sc = weft_physical_type::AspectSchema::new(weft_physical_type::PhysicalType::F64, "0".parse().unwrap(), weft_physical_type::TimeUnit::Seconds);
		let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens"));
		store.declare("a", &sc).await.expect("declares a");
		store.declare("b", &sc).await.expect("declares b");
		// aspect a: a cold + a hot out-of-order segment (backlog 2). aspect b: a lone
		// out-of-order segment, which is itself the hot tail (backlog 1).
		store.seal("a", &sc, &[100_i64, 130, 110], &["1".parse().unwrap(), "3".parse().unwrap(), "2".parse().unwrap()]).await.expect("a cold");
		store.seal("a", &sc, &[200_i64, 240, 210], &["4".parse().unwrap(), "6".parse().unwrap(), "5".parse().unwrap()]).await.expect("a hot");
		store.seal("b", &sc, &[100_i64, 130, 110], &["7".parse().unwrap(), "9".parse().unwrap(), "8".parse().unwrap()]).await.expect("b hot only");

		// Hot/cold sweep at threshold 2: a's cold segment reconciles, a's hot tail fires
		// (backlog 2), b's lone hot tail is deferred (backlog 1 < 2).
		let router = app_with_state(AppState::new().with_store(store.clone()));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/reconcile?hot_cold=true&threshold=2").body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		let b_after = store.aspect_stats("b").await.unwrap().unsorted_segments;
		drop(store);
		assert_eq!(status, StatusCode::OK, "body: {json}");
		assert_eq!(json["mode"], "hot_cold");
		assert_eq!(json["threshold"], 2);
		assert_eq!(json["aspects_scanned"], 2);
		assert_eq!(json["aspects_reconciled"], 1, "only a rewrote a segment");
		assert_eq!(json["cold_reconciled"], 1, "a's cold segment");
		assert_eq!(json["hot_reconciled"], 1, "a's hot tail at threshold 2");
		assert_eq!(json["segments_reconciled"], 2);
		assert_eq!(json["unsorted_segments"], 1, "b's deferred hot tail remains out of order");
		assert_eq!(b_after, 1);
	}

	#[tokio::test]
	async fn reconcile_aspect_endpoint_hot_cold_reconciles_cold_defers_hot() {
		let dir = TempDir::new().unwrap();
		let sc = weft_physical_type::AspectSchema::new(weft_physical_type::PhysicalType::F64, "0".parse().unwrap(), weft_physical_type::TimeUnit::Seconds);
		let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens"));
		store.declare("a", &sc).await.expect("declares a");
		store.seal("a", &sc, &[100_i64, 130, 110], &["1".parse().unwrap(), "3".parse().unwrap(), "2".parse().unwrap()]).await.expect("a cold");
		store.seal("a", &sc, &[200_i64, 240, 210], &["4".parse().unwrap(), "6".parse().unwrap(), "5".parse().unwrap()]).await.expect("a hot");

		// Per-aspect hot/cold at threshold 3 (above the backlog of 2): cold reconciled,
		// hot tail deferred.
		let router = app_with_state(AppState::new().with_store(store.clone()));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/a/reconcile?hot_cold=true&threshold=3").body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		drop(store);
		assert_eq!(status, StatusCode::OK, "body: {json}");
		assert_eq!(json["mode"], "hot_cold");
		assert_eq!(json["triggered"], true, "a hot/cold pass always runs the cold reconciliation");
		assert_eq!(json["cold_reconciled"], 1);
		assert_eq!(json["hot_reconciled"], 0, "the hot tail is deferred below threshold 3");
		assert_eq!(json["reconciled"], 1);
		assert_eq!(json["unsorted_segments"], 1, "the hot tail remains out of order");
	}

	#[tokio::test]
	async fn reconcile_aspect_endpoint_overlaps_merges_overlapping_segments() {
		let dir = TempDir::new().unwrap();
		let sc = weft_physical_type::AspectSchema::new(weft_physical_type::PhysicalType::F64, "0".parse().unwrap(), weft_physical_type::TimeUnit::Seconds);
		let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens"));
		store.declare("a", &sc).await.expect("declares a");
		// Two internally-sorted but time-overlapping segments ([0,20] and [10,30]).
		store.seal("a", &sc, &[0_i64, 10, 20], &["1".parse().unwrap(), "2".parse().unwrap(), "3".parse().unwrap()]).await.expect("older");
		store.seal("a", &sc, &[10_i64, 20, 30], &["4".parse().unwrap(), "5".parse().unwrap(), "6".parse().unwrap()]).await.expect("newer");

		let router = app_with_state(AppState::new().with_store(store.clone()));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/a/reconcile?overlaps=true").body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		let segments_after = store.segment_count("a").await.unwrap();
		drop(store);
		assert_eq!(status, StatusCode::OK, "body: {json}");
		assert_eq!(json["mode"], "overlaps");
		assert_eq!(json["reconciled"], 1, "one segment merged away");
		assert_eq!(json["overlapping_segments"], 0, "no cross-segment overlap remains");
		assert_eq!(segments_after, 1, "the overlapping pair collapsed to one segment");
	}

	#[tokio::test]
	async fn reconcile_aspect_endpoint_split_min_bytes_carves_the_cold_prefix() {
		let dir = TempDir::new().unwrap();
		let sc = weft_physical_type::AspectSchema::new(weft_physical_type::PhysicalType::F64, "0".parse().unwrap(), weft_physical_type::TimeUnit::Seconds);
		let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens"));
		store.declare("a", &sc).await.expect("declares a");
		// A long cold base [0..100] plus a small late tail [90,100,110] that re-enters it.
		let base_ts: Vec<i64> = (0..=10).map(|i| i * 10).collect();
		let base_values: Vec<bigdecimal::BigDecimal> = (0..=10).map(|i| i.to_string().parse().unwrap()).collect();
		store.seal("a", &sc, &base_ts, &base_values).await.expect("base");
		store.seal("a", &sc, &[90_i64, 100, 110], &["900".parse().unwrap(), "1000".parse().unwrap(), "1100".parse().unwrap()]).await.expect("late");

		let router = app_with_state(AppState::new().with_store(store.clone()));
		// A tiny split floor forces the dominant cold prefix to split off.
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/a/reconcile?overlaps=true&split_min_bytes=1").body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		let segments_after = store.segment_count("a").await.unwrap();
		drop(store);
		assert_eq!(status, StatusCode::OK, "body: {json}");
		assert_eq!(json["mode"], "overlaps");
		assert_eq!(json["overlapping_segments"], 0, "the two halves are disjoint");
		assert_eq!(segments_after, 2, "cold prefix split off from the hot suffix (vs 1 under the default floor)");
	}

	#[tokio::test]
	async fn squash_endpoint_folds_segments_into_one() {
		let dir = TempDir::new().unwrap();
		let sc = weft_physical_type::AspectSchema::new(weft_physical_type::PhysicalType::F64, "0".parse().unwrap(), weft_physical_type::TimeUnit::Seconds);
		let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens"));
		store.declare("a", &sc).await.expect("declares a");
		// Three time-disjoint segments (as repeated split carve-offs leave behind).
		store.seal("a", &sc, &[0_i64, 10], &["0".parse().unwrap(), "1".parse().unwrap()]).await.expect("s0");
		store.seal("a", &sc, &[20_i64, 30], &["2".parse().unwrap(), "3".parse().unwrap()]).await.expect("s1");
		store.seal("a", &sc, &[40_i64, 50], &["4".parse().unwrap(), "5".parse().unwrap()]).await.expect("s2");

		let router = app_with_state(AppState::new().with_store(store.clone()));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/a/squash").body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		let count_after = store.segment_count("a").await.unwrap();
		drop(store);
		assert_eq!(status, StatusCode::OK, "body: {json}");
		assert_eq!(json["triggered"], true);
		assert_eq!(json["removed"], 2, "three segments folded to one");
		assert_eq!(json["segment_count"], 1);
		assert_eq!(count_after, 1);
	}

	#[tokio::test]
	async fn squash_endpoint_max_segments_gates_the_pass() {
		let dir = TempDir::new().unwrap();
		let sc = weft_physical_type::AspectSchema::new(weft_physical_type::PhysicalType::F64, "0".parse().unwrap(), weft_physical_type::TimeUnit::Seconds);
		let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens"));
		store.declare("a", &sc).await.expect("declares a");
		store.seal("a", &sc, &[0_i64, 10], &["0".parse().unwrap(), "1".parse().unwrap()]).await.expect("s0");
		store.seal("a", &sc, &[20_i64, 30], &["2".parse().unwrap(), "3".parse().unwrap()]).await.expect("s1");

		// Cap 5 → holds (2 segments not > 5).
		let router = app_with_state(AppState::new().with_store(store.clone()));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/a/squash?max_segments=5").body(Body::empty()).unwrap()).await.unwrap();
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(json["triggered"], false, "held below the cap");
		assert_eq!(json["removed"], 0);
		assert_eq!(json["segment_count"], 2, "nothing rewritten");
		drop(store);
	}

	#[tokio::test]
	async fn squash_undeclared_aspect_is_not_found() {
		let dir = TempDir::new().unwrap();
		let router = router_with_empty_store(&dir).await;
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/never_declared/squash").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::NOT_FOUND);
	}

	#[tokio::test]
	async fn reconcile_store_without_store_is_unavailable() {
		let router = app_with_state(AppState::new());
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/reconcile").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
	}

	#[tokio::test]
	async fn reconcile_undeclared_aspect_is_not_found() {
		let dir = TempDir::new().unwrap();
		let router = router_with_empty_store(&dir).await;
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/never_declared/reconcile").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::NOT_FOUND);
	}

	#[tokio::test]
	async fn reconcile_without_store_is_unavailable() {
		let router = app_with_state(AppState::new());
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/price/reconcile").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
	}

	/// D-S12, end to end: a newer-format frame quarantines as suspect at startup,
	/// `/ready` answers 503 with the store report, reads carry `Weft-Incomplete`,
	/// and an operator release puts the segment back.
	#[tokio::test]
	async fn ready_reports_incompatible_store_and_reads_carry_weft_incomplete() {
		use std::str::FromStr as _;

		use bigdecimal::BigDecimal;
		let dir = TempDir::new().unwrap();
		let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens"));
		store.declare("price", &weft_physical_type::AspectSchema::new(weft_physical_type::PhysicalType::F64, BigDecimal::from_str("0").unwrap(), weft_physical_type::TimeUnit::Seconds)).await.expect("declares");
		let descriptor = store.seal("price", &weft_physical_type::AspectSchema::new(weft_physical_type::PhysicalType::F64, BigDecimal::from_str("0").unwrap(), weft_physical_type::TimeUnit::Seconds), &[0, 10], &[BigDecimal::from_str("1").unwrap(), BigDecimal::from_str("2").unwrap()]).await.expect("seals");
		let frame = std::path::PathBuf::from(&descriptor.path);
		drop(store);
		// Re-stamp the version with a valid trailer: CRC verifies, version fails.
		let mut bytes = std::fs::read(&frame).unwrap();
		bytes[7..9].copy_from_slice(&99u16.to_le_bytes());
		let body = bytes.len() - 4;
		let checksum = weft_physical_type::crc32(&bytes[..body]);
		bytes[body..].copy_from_slice(&checksum.to_le_bytes());
		std::fs::write(&frame, &bytes).unwrap();
		let store = Arc::new(SegmentStore::open(dir.path()).await.expect("reopens"));
		let router = app_with_state(AppState::new().with_store(store.clone()));
		let (status, body) = crate::test_support::get_json(router.clone(), "/ready").await;
		assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "a newer-format store is not ready");
		assert_eq!(body["ready"], false);
		assert_eq!(body["incompatible_store"], true);
		assert_eq!(body["suspect"], 1);
		assert_eq!(body["segment_store"], true);
		// The durability class is platform-defined: "full" where a seal can
		// fsync its directory entry, "process-crash-only" on Windows, where
		// directory fsync is a no-op. A hard-coded "full" fails Windows CI.
		let expected_class = if cfg!(windows) { "process-crash-only" } else { "full" };
		assert_eq!(body["durability_class"], expected_class);
		assert_eq!(body["previous_clean_shutdown"], false);
		assert!(body["store_uuid"].is_string(), "the report carries the store identity");
		let (status, body) = crate::test_support::get_json(router.clone(), "/api/v1/storage/quarantine").await;
		assert_eq!(status, StatusCode::OK);
		assert_eq!(body.as_array().map(Vec::len), Some(1));
		assert_eq!(body[0]["class"], "suspect");
		// The suspect segment is removed from reads, so the range answer carries
		// the incomplete header.
		let response = router.clone().oneshot(Request::builder().uri("/api/v1/storage/price/range?start=0&end=100").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::OK);
		assert_eq!(response.headers().get("Weft-Incomplete").and_then(|value| value.to_str().ok()), Some("true"));
		// Release puts the row back: the record is gone, and the next read no
		// longer carries the header — though this build still cannot decode the
		// newer-format frame itself, which is the operator's bargain in
		// releasing a suspect segment.
		let (status, _) = crate::test_support::post_empty(router.clone(), "/api/v1/storage/quarantine/price/0/1/release").await;
		assert_eq!(status, StatusCode::OK, "release restores the segment");
		let (status, body) = crate::test_support::get_json(router.clone(), "/api/v1/storage/quarantine").await;
		assert_eq!(status, StatusCode::OK);
		assert_eq!(body.as_array().map(Vec::len), Some(0), "the record is gone after release");
		let response = router.oneshot(Request::builder().uri("/api/v1/storage/price/range?start=0&end=100").body(Body::empty()).unwrap()).await.unwrap();
		assert!(response.headers().get("Weft-Incomplete").is_none(), "no suspect record, no header");
		drop(store);
	}

	/// D-S12: the fsck endpoint repairs a damaged frame on demand, and the
	/// quarantine listing then names it.
	#[tokio::test]
	async fn fsck_endpoint_quarantines_a_damaged_frame() {
		use std::str::FromStr as _;

		use bigdecimal::BigDecimal;
		let dir = TempDir::new().unwrap();
		let store = Arc::new(SegmentStore::open(dir.path()).await.expect("opens"));
		let schema = weft_physical_type::AspectSchema::new(weft_physical_type::PhysicalType::F64, BigDecimal::from_str("0").unwrap(), weft_physical_type::TimeUnit::Seconds);
		store.declare("price", &schema).await.expect("declares");
		let descriptor = store.seal("price", &schema, &[0, 10], &[BigDecimal::from_str("1").unwrap(), BigDecimal::from_str("2").unwrap()]).await.expect("seals");
		let frame = std::path::PathBuf::from(&descriptor.path);
		let router = app_with_state(AppState::new().with_store(store.clone()));
		let mut bytes = std::fs::read(&frame).unwrap();
		let middle = bytes.len() / 2;
		bytes[middle] ^= 0xff;
		std::fs::write(&frame, &bytes).unwrap();
		let (status, body) = crate::test_support::post_empty(router.clone(), "/api/v1/storage/fsck").await;
		assert_eq!(status, StatusCode::OK);
		assert_eq!(body["quarantined"], 1, "fsck quarantines the damaged frame");
		assert_eq!(body["report_only"], false, "the endpoint repairs, never report-only");
		let (status, body) = crate::test_support::get_json(router.clone(), "/api/v1/storage/quarantine?aspect=price").await;
		assert_eq!(status, StatusCode::OK);
		assert_eq!(body.as_array().map(Vec::len), Some(1));
		assert_eq!(body[0]["class"], "corrupt");
		let (status, _) = crate::test_support::post_empty(router, "/api/v1/storage/quarantine/price/0/1/purge").await;
		assert_eq!(status, StatusCode::OK, "an operator purge removes a corrupt record");
		drop(store);
	}

	/// D-S12: fsck and quarantine routes without a store are unavailable, and a
	/// release of a record that does not exist is a 404.
	#[tokio::test]
	async fn quarantine_routes_without_store_are_unavailable_and_missing_release_is_not_found() {
		let router = app_with_state(AppState::new());
		let response = router.clone().oneshot(Request::builder().method("POST").uri("/api/v1/storage/fsck").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
		let response = router.clone().oneshot(Request::builder().uri("/api/v1/storage/quarantine").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
		let dir = TempDir::new().unwrap();
		let router = router_with_empty_store(&dir).await;
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/quarantine/price/0/1/release").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::NOT_FOUND);
	}

	/// ROB-14 cut 4: a reconcile-aspect request with an exhausted memory budget
	/// is refused `503 over_budget` with `Retry-After: 1`.
	///
	/// Mutant check: remove the `check_budget_for_pass` call from
	/// `reconcile_aspect_inner` and this test fails (the endpoint answers `200`
	/// instead of `503`).
	#[tokio::test]
	async fn reconcile_aspect_is_refused_when_memory_budget_is_exhausted() {
		let dir = TempDir::new().unwrap();
		let store = store_with_declared_f64(&dir, "price").await;
		// An exhausted budget: limit 0 means the probe-sized reservation fails.
		let budget = crate::memory_budget::MemoryBudget::new(Some(0u64));
		let router = app_with_state(AppState::new().with_store(store).with_memory_budget(budget));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/price/reconcile").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
		assert_eq!(response.headers().get("retry-after").unwrap(), "1");
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(json["code"], "over_budget", "body: {json}");
	}

	/// Counter-assertion: a reconcile-aspect request with an unbounded (default)
	/// budget proceeds normally, even when the store has out-of-order data to fix.
	#[tokio::test]
	async fn reconcile_aspect_succeeds_when_memory_budget_is_unbounded() {
		let dir = TempDir::new().unwrap();
		let router = router_with_declared_price(&dir).await;
		let ooo = serde_json::json!({ "points": [
			{ "timestamp": 100, "value": "1.5" },
			{ "timestamp": 130, "value": "4.5" },
			{ "timestamp": 110, "value": "2.5" },
		] });
		let (status, body) = post_json(router, "/api/v1/storage/price/points", &ooo).await;
		assert_eq!(status, StatusCode::CREATED, "body: {body}");
		let router = router_with_declared_price_reopened(&dir).await;
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/price/reconcile").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::OK, "unbounded budget: the pass runs");
	}

	/// ROB-14 cut 4: a reconcile-store request with an exhausted memory budget
	/// is refused `503 over_budget` with `Retry-After: 1`.
	#[tokio::test]
	async fn reconcile_store_is_refused_when_memory_budget_is_exhausted() {
		let dir = TempDir::new().unwrap();
		let store = store_with_declared_f64(&dir, "price").await;
		let budget = crate::memory_budget::MemoryBudget::new(Some(0u64));
		let router = app_with_state(AppState::new().with_store(store).with_memory_budget(budget));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/reconcile").body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
		let retry_after = response.headers().get("retry-after").map(|v| v.to_str().unwrap().to_string());
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(json["code"], "over_budget", "body: {json}");
		assert_eq!(retry_after, Some("1".to_string()));
	}

	/// ROB-14 cut 4: a squash-aspect request with an exhausted memory budget
	/// is refused `503 over_budget` with `Retry-After: 1`.
	#[tokio::test]
	async fn squash_aspect_is_refused_when_memory_budget_is_exhausted() {
		let dir = TempDir::new().unwrap();
		let store = store_with_declared_f64(&dir, "price").await;
		let budget = crate::memory_budget::MemoryBudget::new(Some(0u64));
		let router = app_with_state(AppState::new().with_store(store).with_memory_budget(budget));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/price/squash").body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
		let retry_after = response.headers().get("retry-after").map(|v| v.to_str().unwrap().to_string());
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(json["code"], "over_budget", "body: {json}");
		assert_eq!(retry_after, Some("1".to_string()));
	}

	/// ROB-14 cut 4: a compact-aspect request with an exhausted memory budget
	/// is refused `503 over_budget` with `Retry-After: 1`.
	#[tokio::test]
	async fn compact_aspect_is_refused_when_memory_budget_is_exhausted() {
		let dir = TempDir::new().unwrap();
		let store = store_with_declared_f64(&dir, "price").await;
		let budget = crate::memory_budget::MemoryBudget::new(Some(0u64));
		let router = app_with_state(AppState::new().with_store(store).with_memory_budget(budget));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/price/compact?target_rows=100").body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
		let retry_after = response.headers().get("retry-after").map(|v| v.to_str().unwrap().to_string());
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(json["code"], "over_budget", "body: {json}");
		assert_eq!(retry_after, Some("1".to_string()));
	}

	/// ROB-14 cut 4: the expired-purge daemon tick is deferred when the
	/// memory budget is exhausted, and the pending expired rows survive the
	/// deferral.
	#[tokio::test]
	async fn expired_purge_tick_is_deferred_when_budget_is_exhausted() {
		use crate::metrics::Metrics;
		let dir = TempDir::new().unwrap();
		let store = SegmentStore::open_with_options(dir.path(), weftdb::SegmentStoreOptions::default().with_expiry(weftdb::RowExpiryPolicy::Ttl { ttl: 10, unit: TimeUnit::Seconds })).await.unwrap();
		let schema = AspectSchema::new(PhysicalType::F64, "0".parse().unwrap(), TimeUnit::Seconds);
		store.declare("a", &schema).await.unwrap();
		// Seal an expired frame: timestamps from 1970 fall well outside the
		// 10-second TTL under any wall clock.
		store.seal("a", &schema, &[60_i64, 70, 79], &["1".parse().unwrap(), "2".parse().unwrap(), "3".parse().unwrap()]).await.unwrap();
		let metrics: Arc<Metrics> = Arc::new(Metrics::default());
		let budget = crate::memory_budget::MemoryBudget::new(Some(0u64));
		let sweep = crate::reconcile_daemon::reconcile_tick_purge_expired(&store, &metrics, &budget).await;
		assert_eq!(sweep.segments_dropped, 0, "the tick is deferred when the budget is exhausted");
		// A deferred tick still records a maintenance sweep (the daemon's tick loop
		// records the outcome; the function itself only logs and returns default).
		// The pending expired rows survive the deferral.
		assert_eq!(store.segment_count("a").await.unwrap(), 1, "pending work is not dropped by deferral");
		drop(store);
		dir.close().unwrap();
	}

	/// B-REST-1 (#878): the expire endpoint purges old TTL rows and returns the
	/// correct counts. Old rows (timestamps from 1970, far outside a 10-second
	/// TTL) are dropped; recent rows (within the TTL) survive.
	#[tokio::test]
	async fn expire_aspect_endpoint_expires_old_ttl_rows() {
		let dir = TempDir::new().unwrap();
		let store = Arc::new(SegmentStore::open_with_options(dir.path(), weftdb::SegmentStoreOptions::default().with_expiry(weftdb::RowExpiryPolicy::Ttl { ttl: 10, unit: TimeUnit::Seconds })).await.unwrap());
		let schema = AspectSchema::new(PhysicalType::F64, "0".parse().unwrap(), TimeUnit::Seconds);
		store.declare("price", &schema).await.unwrap();
		// Seal old rows from 1970 — well outside a 10-second TTL under any wall clock.
		store.seal("price", &schema, &[60, 70, 79], &["1".parse().unwrap(), "2".parse().unwrap(), "3".parse().unwrap()]).await.unwrap();
		// Seal recent rows 3—1 seconds ago — inside the 10-second TTL.
		let now_s = i64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()).expect("seconds since the epoch fit in i64");
		store.seal("price", &schema, &[now_s - 3, now_s - 2, now_s - 1], &["4".parse().unwrap(), "5".parse().unwrap(), "6".parse().unwrap()]).await.unwrap();
		let router = app_with_state(AppState::new().with_store(store.clone()));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/price/expire").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::OK);
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		// The old segment was dropped, the recent segment lives.
		assert_eq!(body["aspects_cleaned"], serde_json::json!(["price"]), "{body}");
		assert_eq!(body["rows_expired"], 3, "{body}");
		assert_eq!(body["segments_dropped"], 1, "{body}");
		assert_eq!(body["partial_segments"], 0, "{body}");
		assert_eq!(body["shadowed_and_kept"], 0, "{body}");
		assert_eq!(body["busy"], serde_json::json!([]), "{body}");
		assert_eq!(body["failed"], serde_json::json!([]), "{body}");
		drop(store);
		dir.close().unwrap();
	}

	/// B-REST-1 (#878): the expire endpoint on a store with no TTL still answers
	/// (the sweep visits every aspect and reports nothing expired).
	#[tokio::test]
	async fn expire_aspect_endpoint_on_non_ttl_store_reports_no_rows_expired() {
		let dir = TempDir::new().unwrap();
		let store = store_with_declared_f64(&dir, "price").await;
		store.seal("price", &weft_physical_type::AspectSchema::new(weft_physical_type::PhysicalType::F64, "0".parse().unwrap(), weft_physical_type::TimeUnit::Seconds), &[60, 70, 79], &["1".parse().unwrap(), "2".parse().unwrap(), "3".parse().unwrap()]).await.unwrap();
		let router = app_with_state(AppState::new().with_store(store.clone()));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/price/expire").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response.status(), StatusCode::OK);
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(body["rows_expired"], 0, "{body}");
		assert_eq!(body["segments_dropped"], 0, "{body}");
		let cleaned = body["aspects_cleaned"].as_array().cloned().unwrap_or_default();
		assert!(cleaned.is_empty(), "no TTL, no aspect is reported as cleaned: {body}");
		drop(store);
		dir.close().unwrap();
	}

	/// B-REST-1 (#878): the expire endpoint is refused when the memory budget
	/// is exhausted.
	#[tokio::test]
	async fn expire_aspect_endpoint_refused_when_budget_exhausted() {
		let dir = TempDir::new().unwrap();
		let store = store_with_declared_f64(&dir, "price").await;
		let budget = crate::memory_budget::MemoryBudget::new(Some(0u64));
		let router = app_with_state(AppState::new().with_store(store).with_memory_budget(budget));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/price/expire").body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
		let retry_after = response.headers().get("retry-after").map(|v| v.to_str().unwrap().to_string());
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(json["code"], "over_budget", "body: {json}");
		assert_eq!(retry_after, Some("1".to_string()));
	}

	/// B-REST-1 (#878): the expire endpoint returns 404 for an undeclared aspect.
	#[tokio::test]
	async fn expire_aspect_endpoint_undeclared_aspect_is_not_found() {
		let dir = TempDir::new().unwrap();
		let store = store_with_declared_f64(&dir, "price").await;
		let router = app_with_state(AppState::new().with_store(store.clone()));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/nope/expire").body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		assert_eq!(status, StatusCode::NOT_FOUND);
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(json["code"], "aspect_not_found", "body: {json}");
		drop(store);
		dir.close().unwrap();
	}

	/// B-REST-2 (#879): a real split returns the new suffix segment id without data loss.
	#[tokio::test]
	async fn split_segment_endpoint_carves_a_prefix_and_suffix() {
		let dir = TempDir::new().unwrap();
		let store = store_with_declared_f64(&dir, "price").await;
		let d = store.seal("price", &AspectSchema::new(PhysicalType::F64, bd("0"), TimeUnit::Seconds), &[10_i64, 20, 30, 40, 50], &[bd("1"), bd("2"), bd("3"), bd("4"), bd("5")]).await.unwrap();
		let router = app_with_state(AppState::new().with_store(store.clone()));
		let uri = format!("/api/v1/storage/price/split?segment={}&at=35", d.id);
		let response = router.clone().oneshot(Request::builder().method("POST").uri(uri).body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		assert_eq!(status, StatusCode::OK);
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(json["aspect"], "price");
		assert_eq!(json["split"], true);
		let suffix_id = json["suffix_id"].as_u64().expect("suffix_id is present");
		assert!(suffix_id > d.id, "the suffix gets a fresh id");
		// Every row survives, in order.
		let (ts, vs) = store.read_time_range("price", 0, 1000).await.unwrap();
		assert_eq!(ts, vec![10_i64, 20, 30, 40, 50]);
		assert_eq!(vs, vec![Some(bd("1")), Some(bd("2")), Some(bd("3")), Some(bd("4")), Some(bd("5"))]);
		// Two segments now.
		assert_eq!(store.segment_count("price").await.unwrap(), 2);
		// The body is exactly these three fields: nothing else leaks out of the handler.
		let mut keys: Vec<String> = json.as_object().expect("an object response").keys().cloned().collect();
		keys.sort();
		assert_eq!(keys, vec!["aspect".to_string(), "split".to_string(), "suffix_id".to_string()], "the response shape: {json}");
		drop(store);
		dir.close().unwrap();
	}

	/// B-REST-2 (#879): a split at the boundary edge (before the first or after the
	/// last row) is a no-op: no new segment, `split: false`, no `suffix_id`.
	#[tokio::test]
	async fn split_segment_endpoint_is_a_noop_at_the_edges() {
		let dir = TempDir::new().unwrap();
		let store = store_with_declared_f64(&dir, "price").await;
		let d = store.seal("price", &AspectSchema::new(PhysicalType::F64, bd("0"), TimeUnit::Seconds), &[10_i64, 20, 30], &[bd("1"), bd("2"), bd("3")]).await.unwrap();
		// Before first row.
		{
			let router = app_with_state(AppState::new().with_store(store.clone()));
			let uri_before = format!("/api/v1/storage/price/split?segment={}&at=5", d.id);
			let response = router.oneshot(Request::builder().method("POST").uri(uri_before).body(Body::empty()).unwrap()).await.unwrap();
			let status = response.status();
			assert_eq!(status, StatusCode::OK);
			let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
			let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
			assert_eq!(json["split"], false);
			assert_eq!(json["suffix_id"].as_u64(), None);
		}
		assert_eq!(store.segment_count("price").await.unwrap(), 1, "no new segment created");
		// At first row (boundary == first timestamp makes the whole segment a suffix → degenerate).
		{
			let router = app_with_state(AppState::new().with_store(store.clone()));
			let uri_at = format!("/api/v1/storage/price/split?segment={}&at=10", d.id);
			let response = router.oneshot(Request::builder().method("POST").uri(uri_at).body(Body::empty()).unwrap()).await.unwrap();
			let status = response.status();
			assert_eq!(status, StatusCode::OK);
			let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
			let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
			assert_eq!(json["split"], false);
		}
		drop(store);
		dir.close().unwrap();
	}

	/// B-REST-2 (#879): missing required query params `segment` or `at` → 400.
	#[tokio::test]
	async fn split_segment_endpoint_refuses_missing_params() {
		let dir = TempDir::new().unwrap();
		let store = store_with_declared_f64(&dir, "price").await;
		let d = store.seal("price", &AspectSchema::new(PhysicalType::F64, bd("0"), TimeUnit::Seconds), &[10_i64, 20, 30], &[bd("1"), bd("2"), bd("3")]).await.unwrap();
		// No params at all.
		{
			let router = app_with_state(AppState::new().with_store(store.clone()));
			let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/price/split").body(Body::empty()).unwrap()).await.unwrap();
			assert_eq!(response.status(), StatusCode::BAD_REQUEST);
			let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
			let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
			assert_eq!(json["code"], "bad_request", "body: {json}");
		}
		// Only segment, no at.
		{
			let router = app_with_state(AppState::new().with_store(store.clone()));
			let uri_only_seg = format!("/api/v1/storage/price/split?segment={}", d.id);
			let response = router.oneshot(Request::builder().method("POST").uri(uri_only_seg).body(Body::empty()).unwrap()).await.unwrap();
			assert_eq!(response.status(), StatusCode::BAD_REQUEST);
		}
		// Only at, no segment.
		{
			let router = app_with_state(AppState::new().with_store(store.clone()));
			let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/price/split?at=35").body(Body::empty()).unwrap()).await.unwrap();
			assert_eq!(response.status(), StatusCode::BAD_REQUEST);
		}
		drop(store);
		dir.close().unwrap();
	}

	/// B-REST-2 (#879): an undeclared aspect → 404 `aspect_not_found`.
	#[tokio::test]
	async fn split_segment_endpoint_undeclared_aspect_is_not_found() {
		let dir = TempDir::new().unwrap();
		let store = store_with_declared_f64(&dir, "price").await;
		let router = app_with_state(AppState::new().with_store(store.clone()));
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/nope/split?segment=1&at=35").body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		assert_eq!(status, StatusCode::NOT_FOUND);
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(json["code"], "aspect_not_found", "body: {json}");
		drop(store);
		dir.close().unwrap();
	}

	/// B-REST-2 (#879, #997): a segment id the aspect does not have is refused with
	/// `404 segment_not_found` and leaves the store untouched. The library's refusal is
	/// now a typed [`StoreError::UnknownSegment`], so `classify_typed` maps it to the §4
	/// code. The separate out-of-order refusal stays a bare `anyhow!` (#997 left it for
	/// a follow-up slice).
	#[tokio::test]
	async fn split_segment_endpoint_unknown_segment_is_refused() {
		let dir = TempDir::new().unwrap();
		let store = store_with_declared_f64(&dir, "price").await;
		let d = store.seal("price", &AspectSchema::new(PhysicalType::F64, bd("0"), TimeUnit::Seconds), &[10_i64, 20, 30], &[bd("1"), bd("2"), bd("3")]).await.unwrap();
		let router = app_with_state(AppState::new().with_store(store.clone()));
		let uri = format!("/api/v1/storage/price/split?segment={}&at=25", d.id + 1000);
		let response = router.clone().oneshot(Request::builder().method("POST").uri(uri).body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		assert_eq!(status, StatusCode::NOT_FOUND);
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(json["code"], "segment_not_found", "body: {json}");
		assert!(json["error"].as_str().unwrap().contains("has no segment"), "body: {json}");
		assert_eq!(store.segment_count("price").await.unwrap(), 1, "a refused split leaves the store untouched");
		// An undeclared aspect still yields `404 aspect_not_found`, proving the two
		// 404s are distinguishable.
		let response2 = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/nope/split?segment=1&at=35").body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(response2.status(), StatusCode::NOT_FOUND);
		let bytes2 = axum::body::to_bytes(response2.into_body(), usize::MAX).await.unwrap();
		let json2: serde_json::Value = serde_json::from_slice(&bytes2).unwrap();
		assert_eq!(json2["code"], "aspect_not_found", "body: {json2}");
		drop(store);
		dir.close().unwrap();
	}

	/// B-REST-2 (#879): the split endpoint is refused when the memory budget is exhausted.
	#[tokio::test]
	async fn split_segment_endpoint_refused_when_budget_exhausted() {
		let dir = TempDir::new().unwrap();
		let store = store_with_declared_f64(&dir, "price").await;
		let d = store.seal("price", &AspectSchema::new(PhysicalType::F64, bd("0"), TimeUnit::Seconds), &[10_i64, 20, 30], &[bd("1"), bd("2"), bd("3")]).await.unwrap();
		let budget = crate::memory_budget::MemoryBudget::new(Some(0u64));
		let router = app_with_state(AppState::new().with_store(store.clone()).with_memory_budget(budget));
		let uri = format!("/api/v1/storage/price/split?segment={}&at=25", d.id);
		let response = router.oneshot(Request::builder().method("POST").uri(uri).body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(json["code"], "over_budget", "body: {json}");
		drop(store);
		dir.close().unwrap();
	}

	/// B-REST-2 (#879): the split endpoint refuses an out-of-order segment with
	/// the typed `409 segment_not_sorted` (#1017).
	#[tokio::test]
	async fn split_segment_endpoint_refuses_an_out_of_order_segment() {
		let dir = TempDir::new().unwrap();
		let store = store_with_declared_f64(&dir, "price").await;
		// An out-of-order batch seals unsorted.
		let d = store.seal("price", &AspectSchema::new(PhysicalType::F64, bd("0"), TimeUnit::Seconds), &[30_i64, 10, 20], &[bd("3"), bd("1"), bd("2")]).await.unwrap();
		let router = app_with_state(AppState::new().with_store(store.clone()));
		let uri = format!("/api/v1/storage/price/split?segment={}&at=15", d.id);
		let response = router.oneshot(Request::builder().method("POST").uri(uri).body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		// The library now returns a typed `StoreError::UnsortedSegment`, so
		// `maintenance_error` → `classify_typed` maps it to `409 segment_not_sorted`.
		assert_eq!(status, StatusCode::CONFLICT);
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(json["code"], "segment_not_sorted", "body: {json}");
		assert!(json["error"].as_str().unwrap().contains("out of order"), "body: {json}");
		assert_eq!(store.segment_count("price").await.unwrap(), 1, "a rejected split leaves the store untouched");
		drop(store);
		dir.close().unwrap();
	}

	/// B-REST-2 (#879): the split endpoint with no store returns unconfigured.
	#[tokio::test]
	async fn split_segment_endpoint_refused_without_store() {
		let router = app_with_state(AppState::new());
		let response = router.oneshot(Request::builder().method("POST").uri("/api/v1/storage/price/split?segment=1&at=35").body(Body::empty()).unwrap()).await.unwrap();
		let status = response.status();
		assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
		let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(json["code"], "unconfigured", "body: {json}");
	}
}
