# Analytics-premium inventory (Phase 28)

**Branch:** `docs/28-analytics-inventory`
**Base:** `origin/main` (`1779484`)
**Roadmap:** `ROADMAP.md` Phase 28 — Analytics premium (`:325–331`)
**Issue #238 surface freeze:** `ROADMAP.md:208` — "Public surface declared and frozen" until owner signs off.

## 1. Sliding windows

### What exists today

Sliding windows are the primary batching strategy. `Batches::new()` at
`weftdb/src/types/batches/mod.rs:52-88` constructs them:

```rust
let batches = points
    .par_windows(batch_size)    // (:79, parallel path)
    .map(|window| { ... })
    .collect();
```

And the sequential fallback at `:134-144`:

```rust
let batches = points
    .windows(batch_size)        // (:135)
    .map(|window| { ... })
    .collect();
```

Both produce windows over a sorted `Vec<Point>` (sorted inside `analyze_range`). Each window holds
exactly `batch_size` consecutive points; adjacent windows share `batch_size - 1` points (overlapping
by construction — see §2). The `window_duration_millis` is `(batch_size - 1) * step_millis`.

The `BatchWindow` struct at `weft-orchestration/src/batch_utils/calculate_affected_windows.rs:8-13`:

```rust
pub struct BatchWindow {
    pub start: DateTime<Utc>,   // inclusive
    pub end: DateTime<Utc>,     // exclusive
}
```

`BatchWindow::contains()` at `:24-26` checks `timestamp >= self.start && timestamp < self.end`.

`calculate_affected_windows()` at `weft-orchestration/src/batch_utils/calculate_affected_windows.rs:46-109` computes which windows a
set of new measurement timestamps fall into. It is aligned to the resolution step boundary from the
earliest measurement, and uses a sliding-window formula: a timestamp at offset T from the base
belongs to every window whose start ≤ T < start + window_duration. The range of window indices for
timestamp T is `[ceil((T − window_duration) / step), floor(T / step)]`.

**Public entry points:**

| Item | Signature / location | File:line |
|---|---|---|
| `Batches::new` | `pub async fn new(database, aspect, resolution, method, batch_size)` | `weftdb/src/types/batches/mod.rs:52` |
| `BatchWindow` | `pub struct BatchWindow` | `weft-orchestration/src/batch_utils/calculate_affected_windows.rs:8` |
| `calculate_affected_windows` | `pub fn calculate_affected_windows(...)` | `weft-orchestration/src/batch_utils/calculate_affected_windows.rs:46` |
| `BatchWindow::new` | `pub const fn new(start: DateTime<Utc>, end: DateTime<Utc>)` | `weft-orchestration/src/batch_utils/calculate_affected_windows.rs:18` |
| `BatchWindow::contains` | `pub fn contains(&self, timestamp: DateTime<Utc>) -> bool` | `weft-orchestration/src/batch_utils/calculate_affected_windows.rs:24` |

**Config knob:** `batch_size: usize` in `PipelineConfig` (`weftdb/src/types/pipeline/config.rs:9-14`)
and `PipelineRunConfig` (`weft-orchestration/src/pipeline.rs:241`). No per-window config exists (all
windows share one size).

### What "sliding windows" asks for that does not exist

The roadmap phrase (`ROADMAP.md:325`) says "Sliding windows → overlapping windows → event-centered
windows" as a progression. The sliding-window step itself **exists**: the batch system uses sliding
windows exclusively. What does *not* exist is:

- A configurable **stride** (slide distance) independent of `batch_size`. Every sliding window
  slides by exactly 1 point. A stride wider than 1 would create non-overlapping or
  partially-overlapping windows, which no code supports.
- An **explicit non-overlapping** mode.
- Any **window metadata** beyond `(start, end)` — no window-level min/max timestamp, no point
  count, no density.

### Candidate slices

| Slice | Crate | Scope | Size | Depends on |
|---|---|---|---|---|
| Stride parameter | `weftdb` | Add a configurable stride to `Batches::new` so windows can slide by N > 1. Surface: `Batches::new` signature or a new `BatchConfig` struct. | S | — |
| Window metadata | `weft-orchestration` | Record per-window point count, density, and timestamp range alongside the window's start/end, persisted alongside the batch. | S | — |

**Surface-frozen by #238:** The `Batches::new` function signature is public and the `Batches` struct
is `pub`; changing either needs a surface review. `PipelineConfig` and `PipelineRunConfig` are also
public, so adding a `stride` field touches frozen surface.

---

## 2. Overlapping windows

### What exists today

Overlapping windows exist as a **consequence of the sliding-window implementation**, not as an
explicit mode. `par_windows(batch_size)` on a sorted `Vec<Point>` creates windows where adjacent
windows share `batch_size - 1` points: the second window overlaps the first by all but the first
point, and so on. The `calculate_affected_windows` function (`weft-orchestration/src/batch_utils/calculate_affected_windows.rs:46-109`)
is explicitly aware of this — it computes which *range of window indices* a timestamp falls into,
and a single timestamp can affect multiple windows:

```rust
let latest_window_idx = relative_ts / step_millis;
let earliest_window_idx = (relative_ts - window_duration_millis) / step_millis + 1;
// ...
for window_idx in earliest_window_idx..=latest_window_idx { ... }
```

This is visible at `weft-orchestration/src/batch_utils/calculate_affected_windows.rs:97-101`.

No configuration separates "overlap" from "no overlap": all windows overlap. The overlap is always
`batch_size - 1` points.

### What "overlapping windows" asks for that does not exist

The roadmap phrase (`ROADMAP.md:325`) implies overlapping windows as a *feature* that can be tuned,
not just an accident of sliding. What is absent:

- A **configurable overlap fraction** or **overlap count** independent of `batch_size`.
- A **stride** parameter (overlap = `batch_size − stride`).
- Any **overlap policy** decision (e.g. "average overlapping segments" vs "keep overlapping windows
  as independent observations").
- An **explicit non-overlapping** mode.

### Candidate slices

| Slice | Crate | Scope | Size | Depends on |
|---|---|---|---|---|
| Overlap/stride config | `weftdb` | Add stride or overlap-count parameter so overlapping slides by N > 1. Merge with the stride slice above. | S | Stride parameter (same code area) |

**Surface-frozen by #238:** Same surface as §1: `Batches::new`, `Batches`, `PipelineConfig` are
public. Adding stride or overlap to the batch creation path touches frozen surface.

---

## 3. Event-centered windows

### What exists today

**Nothing.** There is no code that creates a window anchored to an event or occurrence timestamp.

The closest concept is the `*_in_window` detector variants (`detect_monthly_increase_in_window`,
`detect_peaks_in_window`, `detect_valleys_in_window`, `detect_threshold_crossing_up_in_window`,
`detect_drawdown_in_window`, etc.) at `weft-orchestration/src/detectors.rs:189-863`. These accept an
`Option<DateTime<Utc>>` `since` parameter that truncates the *start* of the analysis range. This is
a **bounded-start window**, not an event-centered one: it cuts the head of the series but leaves
the tail at the latest measurement. The end is always the latest measurement — there is no
`until` parameter, no `around` (center point + radius) parameter, and no event/occurrence reference.

The `scan_range` helper at `weft-orchestration/src/detectors.rs:877-884`:

```rust
async fn scan_range(
    database: &Database, aspect: &AspectId,
    since: Option<DateTime<Utc>>,
) -> Result<Option<(DateTime<Utc>, DateTime<Utc>)>> {
    let end_time = database.get_latest_measurement(aspect).await?
        .ok_or_else(|| anyhow::anyhow!("No latest measurement found"))?;
    let start_time = match since {
        Some(since) => since,
        None => database.get_earliest_measurement(aspect).await?
            .ok_or_else(|| anyhow::anyhow!("No earliest measurement found"))?,
    };
    Ok((start_time < end_time).then_some((start_time, end_time)))
}
```

No `RollingWindow` type, no `window_around` function, no `event_centered_windows` filter on the
`Outputs` trait or anywhere else.

### What "event-centered windows" asks for that does not exist

The roadmap phrase (`ROADMAP.md:325-326`) calls for windows centred on events/occurrences. Entirely
absent:

- **Centering on an event timestamp.** No function accepts an event ID, occurrence ID, or
  `DateTime<Utc>` and builds a window `[center − horizon, center + horizon]`.
- **`horizon` parameter.** No code defines or uses a horizon (the half-width around the center).
- **Occurrence-driven batch creation.** Batches are built from raw measurements only; no path
  rebuilds or reframes batches based on detected events.
- **`RollingWindow` or `WindowDefinition` type.** The only window type is `BatchWindow` (start, end).

### Candidate slices

| Slice | Crate | Scope | Size | Depends on |
|---|---|---|---|---|
| RollingWindow / WindowDefinition | `weftdb` | New type for event-centered windows: center point, horizon (before/after), optional min-density. Pure data type; no logic. | S | — |
| Event-window builder | `weft-orchestration` | Function that reads an event's manifestations and builds Windows around each one, respecting horizon. | M | RollingWindow type |
| Event-triggered batch rebuild | `weft-orchestration` | After detection, rebuild batches anchored on the detected manifestations. | L | Event-window builder |

**Surface-frozen by #238:** A new `pub` type in `weftdb` is frozen. `weft-orchestration`'s public
API is not explicitly frozen (it is a dependent crate, not declared in #238's scope), but
`Pipeline` methods like `run()` and `detect_events()` are. Adding a new batch-rebuild method on
`Pipeline` touches frozen surface.

---

## 4. Horizon fan-out

### What exists today

**Nothing.** The word "horizon" does not appear in any `.rs` file (confirmed by grep). There is no
horizon parameter on any pipeline step, no `horizon_for_event` function, and no configuration key
for a horizon half-width.

The `Distance` type at `weftdb/src/types/signal.rs:129` (used for `ErrorRate = Distance` and
`average_distance` on `Correlation`) is the closest existing concept to a "span", but it is used
for probability-calculation denominators, not for window geometry.

That file declares:

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Distance {
    value: BigDecimal,
    units: splimes::Resolution,
}
```

And `units_between` at `weftdb/src/types/signal.rs:29-34` computes the integer count of resolution steps between two
timestamps. Neither is used for fan-out.

### What "horizon fan-out" asks for that does not exist

The roadmap phrase (`ROADMAP.md:330`, B-windows) calls for "event-centered windows, horizon fan-out,
min-density validation". Beyond what is absent in §3:

- **Fan-out from an event anchor.** No code produces N windows at different horizons from a single
  event center.
- **Multiple horizon bands.** No concept of near-horizon vs far-horizon bands.
- **Horizon configuration.** No `horizon_before` / `horizon_after` fields on any config struct.
- **Per-event horizon.** No way to attach a different horizon to different event types.

### Candidate slices

| Slice | Crate | Scope | Size | Depends on |
|---|---|---|---|---|
| Horizon type and config | `weftdb` | `Horizon` struct (or add fields to WindowDefinition): center, before, after. Pure data. | S | RollingWindow type |
| Fan-out builder | `weft-orchestration` | Given a map of event→Horizon, produce one set of windows per event type. | M | Horizon type, Event-window builder |

**Surface-frozen by #238:** Adding a `pub` type in `weftdb` is frozen. Adding horizon fields to
`PipelineConfig` is frozen.

---

## 5. Min-density validation

### What exists today

**Nothing.** No function checks that a window, batch, or analysis range contains at least M points.
No min-density parameter exists.

The detectors at `weft-orchestration/src/detectors.rs` do have implicit minimum-point checks:

| Detector | Minimum points | File:line |
|---|---|---|
| `detect_peaks_in_window` | `points.len() < 3` → empty result | `:300` |
| `detect_all_peaks_in_window` | `points.len() < 3` → empty result | `:387` |
| `detect_valleys_in_window` | `points.len() < 3` → empty result (same structure) | `:472` |
| `detect_monthly_increase_in_window` | `month_points.len() < 2` → skips that month | `:214` |
| `detect_drawdown_in_window` | `points.len() < 2` → empty result | `:820` |

These are hard-coded minima for the detector's own algorithm (peaks/valleys need two neighbours to
find a local extremum; drawdown needs at least 2 points to detect a drop; monthly increase needs
2 points in a month to compare), not a configurable density gate. No error is raised when a window
is sparse — the detector silently skips it.

### What "min-density validation" asks for that does not exist

The roadmap phrase (`ROADMAP.md:330`) asks for min-density as an explicit validation step. Entirely
absent:

- **Configurable `min_points` parameter** on window definitions or analysis requests.
- **Density check before analysis.** No function takes `(window, aspect, min_points)` and returns
  "contains enough data" / "too sparse".
- **Sparse-window reporting.** No error, warning, or skip-and-log when a window does not meet
  density requirements.

### Candidate slices

| Slice | Crate | Scope | Size | Depends on |
|---|---|---|---|---|
| Min-density validation | `weftdb` | A method on RollingWindow or a standalone `validate_density(window, aspect, min_points)` that queries point count via the existing `Outputs` trait. | S | RollingWindow type |
| Density-aware analysis | `weft-orchestration` | Wrap the analysis path so detectors (or a new analysis runner) check min-density before calling `analyze_range`. | M | Min-density validation, Fan-out builder |

**Surface-frozen by #238:** Adding `min_points` to the `Outputs::analyze_range` signature is frozen.
A separate validation function that does *not* change the trait signature is free.

---

## 6. Variability-metric matrix, fixed-point dedup, occurrence-distance constraint (B-sim)

### What exists today

#### 6a. Variability types (individual, no matrix)

`VariablilityType` at `weftdb/src/types/dictionary.rs:343-357` has 12 individual variants, each
wrapping a single `Variability(value: BigDecimal)`:

```
MaximumStatic(Variability)        AverageStatic(Variability)
AbsoluteMaximumStatic(Variability) AbsoluteAverageStatic(Variability)
MaximumPercentile(Variability)    AveragePercentile(Variability)
AbsoluteMaximumPercentile(Variability) AbsoluteAveragePercentile(Variability)
SumStatic(Variability)             SumPercentile(Variability)
AbsoluteSumStatic(Variability)    AbsoluteSumPercentile(Variability)
```

These are stored in the `dictionary_variabilities` table (schema at `weftdb/src/types/aspect.rs:1089-1090`):

```sql
variability_type TEXT NOT NULL,
variability_value TEXT NOT NULL
```

The `DictionaryConstraints` struct at `weftdb/src/types/dictionary.rs:264-267` holds an `Option<Vec<VariablilityType>>`
— each variety is a flat list, not a matrix. There is no cross-product (every metric × every
statistic), no matrix representation, and no dimension other than the selected type.

#### 6b. Pattern deduplication (hash-based, not fixed-point)

Pattern dedup happens at the database level, not through a mathematical fixed-point iteration:

- `database::Inputs::queue_batch_unless_known` (
  `weftdb/src/types/database/inputs.rs:2706`) checks `batch_hash` against stored hashes.
  A batch whose hash is already stored is skipped.
- `build_patterns_queue` at `weft-orchestration/src/lib.rs:1038` does **not** call
  `queue_batch_unless_known`. It reads processed batches via `database.get_processed_batches`,
  creates `Occurrence::new` for each batch, calls `build_patterns_fallback`, then
  `dictionary.import_pattern` and `database.replace_dictionary_patterns`. The
  `queue_batch_unless_known` function is not called from `weft-orchestration` at all; it is a
  dedup check used at the measurement ingest level inside
  `weftdb/src/types/database/inputs.rs`.
- No iterative fixed-point process refines patterns toward a consensus: a batch is either "known"
  (already ingested) or "new" (ingested once). There is no "convergence threshold" or "stable
  pattern" concept.

The `LearnedSimilarity` struct at `weftdb/src/types/dictionary.rs:79-91` does learn thresholds online from recent
shape distances. Its `lambda` is tuned toward a `TARGET_NEW_RATE` of 0.02 (`weftdb/src/types/dictionary.rs:91`).
But this is **single-step** per batch: the shape distance between the new pattern and its nearest
stored neighbour is compared to the learned threshold, and that is it. No fixed-point iteration
over the full pattern set.

#### 6c. Occurrence-distance constraint (absent)

**Nothing.** The `Occurrence` struct at `weftdb/src/types/occurrence.rs:8-16`:

```rust
pub struct Occurrence {
    aspect: AspectId,
    resolution: Resolution,
    size: usize,
    database_info: DatabaseInfo,
    pattern_id: PatternID,
    beginning: DateTime<Utc>,
    end: DateTime<Utc>,
}
```

No `min_distance`, `max_distance`, `spacing` or constraint field. The `OccurrenceLog` compact
encoding (`weftdb/src/types/occurrence_codec.rs`) stores what the `Occurrence` struct carries,
nothing more.

The `Pattern` struct at `weftdb/src/types/pattern.rs:49-62` aggregates occurrences but has no
occurrence-level constraint: no minimum gap between consecutive occurrences, no maximum gap, no
limit on occurrence count, no culling policy.

`_in_window` detectors do have a form of implicit distance checking — a threshold crossing is
reported as one manifestation per crossing — but no structure enforces "an occurrence is only
valid if it is at least D apart from the previous one of the same pattern."

### What B-sim asks for that does not exist

- **Variability-matrix:** A cross-product of variability metrics and statistics. Currently each
  `VariablilityType` variant is hand-listed; there is no `Metric × Statistic` matrix, no
  `VariabilityMatrix<M, S>` generic, and no way to express "compute all four statistics on each
  of these three metrics" without enum entries.
- **Fixed-point dedup:** An iterative process that, when multiple patterns are similar, converges
  them to a fixed set of representative patterns. Currently similarity is checked once per new
  batch against the existing pattern set, and a new pattern is written immediately. No loop
  refines the pattern set after all batches are seen.
- **Occurrence-distance constraint:** A minimum spacing (in time) between occurrences of the same
  pattern. No `DistanceConstraint` type, no `min_spacing` or `max_spacing` field on `Occurrence`,
  and no validation that rejects or culls occurrences too close together.

### Candidate slices

| Slice | Crate | Scope | Size | Depends on |
|---|---|---|---|---|
| DistanceConstraint type | `weftdb` | New type with min/max distance fields, attached to `Occurrence` or a new `Constraint` struct. Pure data. | S | — |
| Variability metric enum | `weftdb` | New `Metric` enum (amplitude, location, slope, integral, ...) and `Statistic` enum, then a `VariabilityMatrix` struct that pairs them. Could replace or supplement `VariablilityType`. | M | — |
| Fixed-point dedup engine | `weft-orchestration` | Post-extraction loop that finds similar patterns across dictionaries and merges/converges them until no pattern changes by more than a threshold, using the learned thresholds. Needs an iteration-aware merge callback from `weftdb`. | L | DistanceConstraint type |
| Occurrence-distance guard | `weft-orchestration` | Before writing an occurrence, check the distance from the last occurrence of the same pattern; skip or special-case if below `min_distance`. | S | DistanceConstraint type |

**Surface-frozen by #238:** `Occurrence`, `Pattern`, `VariablilityType`, `DictionaryConstraints` are
all public types in `weftdb`. Adding fields or new types is frozen. `weft-orchestration` public API
is not explicitly frozen but `Dictionary`, `build_patterns_queue`, and `import_pattern` are public
and any slice that changes their signatures touches frozen surface via weftdb's re-exported types.

---

## External crate boundary: `splimes`

### Version and features

The `splimes` dependency is declared in the workspace root `Cargo.toml`:

```toml
splimes = { version = "1.3", default-features = false, features = ["serde"] }
```

Each crate imports it by workspace reference:
- `weftdb/Cargo.toml`: `splimes = { workspace = true, features = ["tokio"] }` (plus a dev-dependency
  `splimes = { workspace = true, features = ["gpu"] }`)
- `weft-orchestration/Cargo.toml`: `splimes = { workspace = true }` (no extra features)

### API used at call sites

`weftdb/src/lib.rs:296` re-exports:

```rust
pub use splimes::{Point, Resolution, Spline};
```

Not all call sites use the re-exports. The following files import directly from `splimes`
(therefore bypassing the re-export barrier):
- `weftdb/src/types/compression/algorithm.rs:9`: `use splimes::{Interpolator, Point, Resolution, Spline}`
- `weftdb/src/types/interpolate_range.rs:45`: `use splimes::{Interpolation, Interpolator, Point, PointKind, StreamSummary, TickUnit}`
- `weftdb/src/types/database/outputs.rs:8`: `use splimes::{Interpolator, Point, Resolution, Spline}`
- `weftdb/benches/interpolate_range.rs:20`: `use splimes::{Backend, Interpolator, Resolution, Spline}`
- `weft-orchestration/src/detectors.rs:134`: `use splimes::Spline`
- `weft-orchestration/src/batch_utils/load_unprocessed_batch_queue.rs:4`: `use splimes::{Resolution, Spline}`

The `weft-orchestration` crate depends on `splimes` directly
(`Cargo.toml`: `splimes = { workspace = true }`).

#### `Resolution`

Used as a **grid step** (duration between consecutive points in a window). The call sites are:

| Use | File:line |
|---|---|
| `Batches::new` parameter | `weftdb/src/types/batches/mod.rs:52` |
| `Aspect` field (the aspect's native resolution) | `weftdb/src/types/aspect.rs:63` |
| `Occurrence` field | `weftdb/src/types/occurrence.rs:10` |
| `calculate_affected_windows` parameter | `weft-orchestration/src/batch_utils/calculate_affected_windows.rs:46` |
| `detect_*` / `detect_*_in_window` parameter | `weft-orchestration/src/detectors.rs:189,287,374,...` |
| `EventDetectorFn` type parameter | `weft-orchestration/src/pipeline.rs:95` |
| `EventDetector::detect` parameter | `weft-orchestration/src/pipeline.rs:195` |
| `Outputs::analyze_range` / `analyze_point` parameter | `weftdb/src/types/database/traits/outputs.rs:41-43` |
| `Database::*` impl methods | `weftdb/src/types/database/` (inputs, outputs, navigation) |

The API surface used:

```rust
// Resolution variants — Nanoseconds, Microseconds, Milliseconds, Seconds, Minutes,
//                       Hours, Days, Weeks, Months, Years
pub fn step_nanos(self) -> i64     // const fn
pub fn step(self) -> TimeDelta     // const fn
pub fn as_str(self) -> &'static str
pub const ALL: &'static [Self]
```

`Resolution::step()` is the primary method: it produces the `TimeDelta` that defines the time
between consecutive points in a sliding window, and is the key input to
`calculate_affected_windows`'s window-index arithmetic.

#### `Spline`

Used as the **interpolation method** for resampling measurements to a uniform grid:

| Use | File:line |
|---|---|
| `PipelineConfig::spline_method` field | `weftdb/src/types/pipeline/config.rs:11` |
| `Outputs::analyze_range` / `analyze_point` parameter | `weftdb/src/types/database/traits/outputs.rs:41-43` |
| `EventDetectorFn` type parameter | `weft-orchestration/src/pipeline.rs:95` |
| `DictionaryConstraints` > `Steps::interpolation` field | `weftdb/src/types/dictionary.rs:308` |
| `detect_*` / `detect_*_in_window` parameter | `weft-orchestration/src/detectors.rs` |
| `PipelineRunConfig::spline_method` field | `weft-orchestration/src/pipeline.rs:249` |

The API surface used:

```rust
// Spline variants — Linear, Quadratic, Cubic, Polynomial(usize, Option<f64>)
pub fn degree(&self) -> usize       // const fn
pub fn min_points(self) -> usize    // const fn
pub fn fallback_for(self, distinct: usize) -> Self  // const fn
pub fn bounds_factor(&self) -> Option<f64>          // const fn
pub fn validate(self) -> Result<(), Error>
```

`fallback_for` is relevant for min-density: when there are fewer distinct timestamps than the
method needs, splimes steps down automatically (Cubic → Quadratic → Linear, Polynomial(d) →
Polynomial(n−1)). No caller in the codebase adjusts behaviour based on the fallback — the
interpolation just works with fewer points.

#### `Point`

Used as the output type of `analyze_range` and `analyze_point`:

```rust
pub struct Point {
    pub timestamp: DateTime<Utc>,
    pub value: BigDecimal,
}
```

Detectors collect `Point`s from the `analyze_range` stream and sort them by timestamp before
analysing. No custom window type is built from points — they are consumed as a flat list inside
each detector.

#### Not used at call sites (verified absent)

| splimes API | Reason absent |
|---|---|
| `Interpolation` | Used at `weftdb/src/types/interpolate_range.rs:45` — present; removed from unused list |
| `Backend` | Used at `weftdb/benches/interpolate_range.rs:20` — present; removed from unused list |
| `Prepared`, `Walk` | These are not imported at any call site in the workspace. |
| `Precision` | Not imported at any call site in the workspace. |
| `Grid`, `Clock` | Grid construction is internal to the database implementation. |
| `Knots`, `Data`, `Method`, `Window` | These are construction/inspection types internal to splimes. No caller inspects the interpolation kernel. |
| `AutoThresholds`, `Calibration`, `CalibrationSample` | splimes-level calibration is not called. |
| GPU types (`Context`, `Kernel`, `Pool`, `Slot`, `Loss`) | `default-features = false` excludes GPU. |

---

## What I could not determine

1. **Whether `Outputs::analyze_range` internally constructs windows at the database level.** The
   trait signature accepts `start`, `end`, `resolution`, `method` — a range query, not a window
   query. If the database implementation internally builds sliding windows and interpolates per
   window, that would be relevant to the window inventory. The implementation lives in
   `weftdb/src/types/database/outputs.rs` and the Turso/DuckDb backends. I did not trace the
   full implementation path; the trait signature alone suggests a flat range scan.

2. **Whether a future `splimes` version will add a window-centric API** (e.g. `Window::sliding`,
   `Window::centered`). splimes 1.3 has a `kernel::Window` and `kernel::Data` but they appear to
   be low-level interpolation internals, not exposed to callers. Upgrading splimes could change
   what is possible at the boundary without `weftdb`'s public types changing.

3. **The full list of per-aspect database files that share the backup gap.** The
   `backup-coverage-pipeline-db.md` report notes that `pipeline.db` is one of several per-aspect
   files; this inventory does not enumerate the rest.

4. **Whether `B-windows` and `B-sim` from ROADMAP.md:330-331 have a design document, issue, or
   audit trail.** I found no issue, no audit, and no design doc for either lane — the roadmap
   lines are unchecked, the `docs/roadmap-notes.md` has no Phase 28 entry as of this writing,
   and no branch name for either lane exists in the repo.

---

## Summary: present / absent

| Phrase | Present? | Key evidence |
|---|---|---|
| Sliding windows | ✅ Present | `par_windows(batch_size)` at `weftdb/src/types/batches/mod.rs:79`, `BatchWindow` at `weft-orchestration/src/batch_utils/calculate_affected_windows.rs:8` |
| Overlapping windows | ✅ Present (by construction) | Adjacent windows overlap by `batch_size − 1` points; `calculate_affected_windows` accounts for overlap range |
| Event-centered windows | ❌ Absent | No `center`/`horizon` parameter; `since` is a bounded start, not a centre; no `RollingWindow` type |
| Horizon fan-out | ❌ Absent | No horizon parameter, no fan-out logic, no `Horizon` type |
| Min-density validation | ❌ Absent | No `min_points` parameter on any window or analysis call; detectors use hard-coded minima |
| Variability-matrix | ❌ Absent | 12 hand-listed `VariablilityType` variants, no matrix |
| Fixed-point dedup | ❌ Absent | Hash-based DB dedup only; no convergence loop |
| Occurrence-distance constraint | ❌ Absent | No distance/spacing field on `Occurrence` or constraint on `Pattern` |
---

## Citation verification

Every `file:line` in this document was re-checked against `origin/main` (`1779484`) after the review
round, mechanically: each citation was resolved to a path in `git ls-tree -r --name-only origin/main`,
the target was printed with `git show origin/main:<path> | cat -n | sed -n '<from>,<to>p'`, and the
range was rejected if it fell outside the file.

- **56 path-qualified citations, 0 unresolved, 0 out of range.**
- 18 citations were rewritten from a bare basename (`mod.rs:52`, `detectors.rs:877`,
  `dictionary.rs:264`, `signal.rs:29`, `aspect.rs:1089`, `interpolate_range.rs:45`) to a full crate
  path, because those basenames are ambiguous in this workspace: `ingest.rs` exists under
  `weft-bench/src/`, `weft-server/src/` and `weftdb/src/types/`, and `interpolate_range.rs` under both
  `weftdb/benches/` and `weftdb/src/types/`.
- Four pointers corrected during review: `units_between` `signal.rs:63-73` → `:29-34`; the `Aspect`
  `resolution` field `aspect.rs:49` → `:63` (`pub struct Aspect` is :59-63); `pub struct Pattern`
  `pattern.rs:38-47` → `:49-62`; `EventDetector::detect` `pipeline.rs:182` → `:195`.
- The detector line numbers in the density table were off by 3-7 and are now `:214`, `:300`, `:387`,
  `:472`, `:820`.
- One claim was removed rather than re-pointed: the call edge
  `build_patterns_queue → queue_batch_unless_known` did not exist. `build_patterns_queue` is at
  `weft-orchestration/src/lib.rs:1038` and `queue_batch_unless_known` at
  `weftdb/src/types/database/inputs.rs:2706`; the real edge is described in §"Fixed-point dedup".
- The `splimes` version attribution moved from `weftdb/Cargo.toml` to the workspace root
  `Cargo.toml`, which is where the version pin lives.

---

## Citation verification

Every `file:line` in this document was re-checked against `origin/main` (`1779484`): each citation was
resolved to a path in `git ls-tree -r --name-only origin/main`, printed with
`git show origin/main:<path> | cat -n | sed -n '<from>,<to>p'`, and rejected if it fell outside the file.

- **56 path-qualified citations checked, 0 unresolved, 0 out of range.**
- 18 citations were rewritten from a bare basename (`mod.rs:52`, `detectors.rs:877`, `dictionary.rs:264`,
  `signal.rs:29`, `aspect.rs:1089`, `interpolate_range.rs:45`) to a full crate path, because those
  basenames are ambiguous in this workspace — `ingest.rs` exists under `weft-bench/src/`,
  `weft-server/src/` and `weftdb/src/types/`, and `interpolate_range.rs` under both `weftdb/benches/`
  and `weftdb/src/types/`.
- Four pointers corrected after review: `units_between` `signal.rs:63-73` → `:29-34`; the `Aspect`
  `resolution` field `aspect.rs:49` → `:63` (`pub struct Aspect` is :59-63); `pub struct Pattern`
  `pattern.rs:38-47` → `:49-62`; `EventDetector::detect` `pipeline.rs:182` → `:195`. The detector
  minima in the density table were off by 3-7 lines and are now `:214, :300, :387, :472, :820`.
- One claim was removed rather than re-pointed: the call edge
  `build_patterns_queue → queue_batch_unless_known` did not exist. `build_patterns_queue` is at
  `weft-orchestration/src/lib.rs:1038`, `queue_batch_unless_known` at
  `weftdb/src/types/database/inputs.rs:2706`, and the latter has no call site in `weft-orchestration`.
- The `splimes` version pin moved from `weftdb/Cargo.toml` to the workspace root `Cargo.toml`, where it
  actually lives.
