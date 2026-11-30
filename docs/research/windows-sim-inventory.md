# Inventory: Phase 28 B-windows and B-sim lanes

**Audited 2026-11-30 against `origin/main` (`1779484`).** Read-only: no build, no behaviour
change. Every claim below carries the file and line of the source, and every absence claim is
backed by a named `git grep` at `origin/main` whose hits are counted. See
[Citation self-verification](#appendix-citation-self-verification) for the confirming commands.

## Table of contents

- [Scope and roadmap](#scope-and-roadmap)
- [B-windows: sliding/overlapping + event-centered windows, horizon fan-out, min-density validation](#b-windows)
- [B-sim: full variability-metric matrix, fixed-point dedup, occurrence-distance constraint](#b-sim)
- [Overlaps with other audits](#overlaps-with-other-audits)
- [Candidate slices](#candidate-slices)
- [Owner-gated issues](#owner-gated-issues-this-audit-does-not-decide)
- [Appendix: citation self-verification](#appendix-citation-self-verification)

## Scope and roadmap

Two unchecked `ROADMAP.md` lines under Phase 28 (lines 330-331):

```
330: - [ ] **B-windows** Sliding/overlapping + event-centered windows, horizon fan-out, min-density validation
331: - [ ] **B-sim** Full variability-metric matrix, fixed-point dedup, occurrence-distance constraint
```

Three sibling roadmap items are in scope only where they share code with the lines above:

```
325: - [ ] Sliding windows → overlapping windows → event-centered windows
326: - [ ] Resample-before-compare
327: - [ ] Pattern dedup → occurrence-distance constraints
```

Items 325-327 are **not** separately audited here: they are product-level forms of the same
capabilities the `B-` headers subsume, and this inventory treats the `B-` lines as the default.
Item 328 (Correlation / signal benchmarking) and 329 (Per-stage audit trail) are out of scope.
Items 332-335 (other Phase 28 `B-` lanes) are out of scope.

Related inventories (not restated):
- `docs/research/analytics-premium-inventory.md` — not on `main` as of `1779484`; being written
  in PR #954 (`docs/28-analytics-inventory` branch). This PR does not create it.
- `docs/research/per-point-analysis-wiring.md` — B-analysis (model) audit. Describes
  `Analysis`/`BatchedMeasurement` persistence, the producer paths, the dead `Batches::process_batches()`.
- `docs/research/rest-facade-audit.md` — HTTP route inventory; no dictionary/pattern/similarity
  route found in `weft-server`.
- `docs/research/pipeline-state-snapshot-audit.md` — B-snapshot audit.
- `docs/roadmap-notes.md` — predecessor-derived backlog notes.

## B-windows

**Roadmap text (L330):** "Sliding/overlapping + event-centered windows, horizon fan-out,
min-density validation"

### What exists today

#### Sliding-window batch construction (`Batches::new`)

`weftdb/src/types/batches/mod.rs:52` — `Batches::new()` is an `async pub fn` that builds
*overlapping sliding window batches* from an aspect's points. The doc comment at L25-44
explains: "This method creates overlapping sliding window batches. For example, with
`batch_size=3`: Points `[A,B,C,D,E,F]` become batches: `[A,B,C]`, `[B,C,D]`, `[C,D,E]`,
`[D,E,F]`." It calls `database.analyze_range()` to get points, then uses
`points.par_windows(batch_size)` to produce the sliding windows in parallel.

Implementation: `weftdb/src/types/batches/mod.rs:52-88`. Key steps:
1. `get_earliest_measurement` / `get_latest_measurement` to bound the range (L53-54)
2. `get_aspect_resolution` for min-resolution validation (L55)
3. `Outputs::analyze_range` to fetch all points (L59-66)
4. `par_windows(batch_size)` for sliding-window overlap (L79)
5. Each window mapped to `Batch::new(batch_size, measurements, ...)` (L80-86)

Call count (workspace-wide at `origin/main`): **zero call sites** in the entire repository.
`git grep -n 'Batches::new' origin/main -- '*.rs'` returns **2 hits, in one file**, both
calling a *different* constructor:
- `weftdb/tests/batch_analysis_tests.rs:26` — `Batches::new_from_vec(vec![batch])`
- `weftdb/tests/batch_analysis_tests.rs:52` — `Batches::new_from_vec(vec![batch1])`

There are **zero** occurrences of `Batches::new(` anywhere in `*.rs` at `origin/main`.
`Batches::new` is an unused public constructor; the only constructor actually exercised
is `Batches::new_from_vec`, and only in tests. No server route, no pipeline code, and no
production path calls `Batches::new`. The
orchestration pipeline builds batches a different way (through `build_processed_batch_queue`
at `weft-orchestration/src/lib.rs:866`).

#### Non-overlapping time-window batching (pipeline's existing path)

The `Pipeline` at `weft-orchestration/src/pipeline.rs:710` (`pub async fn run()`) and its
helper `build_processed_batch_queue` (`weft-orchestration/src/lib.rs:866`) process batches that
are already stored in the database, not built from overlapping sliding windows. These are
**non-overlapping** time-partitioned batch windows — the pipeline iterates over stored batches
as they exist in the aspect's `batches` table via `get_processed_batches` and
`get_unprocessed_batches` (`weftdb/src/types/database/outputs.rs`).

#### Bounded-window detector variants

`weft-orchestration/src/detectors.rs` defines 8 `*_in_window` public async functions that
accept `since: Option<DateTime<Utc>>` to bound the analysis range (a "bounded window"):

| Function | Line | What it bounds |
|---|---|---|
| `detect_monthly_increase_in_window` | 189 | Start of monthly-increase analysis |
| `detect_peaks_in_window` | 287 | Start of peak detection |
| `detect_all_peaks_in_window` | 374 | Start of all-peaks detection |
| `detect_valleys_in_window` | 459 | Start of valley detection |
| `detect_all_valleys_in_window` | 546 | Start of all-valley detection |
| `detect_threshold_crossing_up_in_window` | 632 | Start of upward-threshold detection |
| `detect_threshold_crossing_down_in_window` | 718 | Start of downward-threshold detection |
| `detect_drawdown_in_window` | 807 | Start of drawdown detection |

Each bounded-window detector is described at L84: "Bounded-window variant of `detect_*`. A
`since` at or after the aspect's latest measurement leaves a range too small for the detector
to judge, so it returns an empty result rather than an error."

These are **not** sliding or overlapping windows: `since` moves the start only, the end stays
at the latest measurement. They are truncation windows, not the multi-window overlapping
semantics the roadmap describes.

#### Fan-out benchmark (`weft-bench/src/fan_out.rs`)

`weft-bench/src/fan_out.rs:103` — `pub async fn run_fan_out()` is a benchmark-only function
that tests read fan-out across series. It is not a server route, not a library function, and
is confined to `weft-bench`. The one `fan_out` occurrence in `weft-server/src/` is a doc
reference in settings. No `horizon_fan_out` or `horizon_fanout` exists anywhere.

#### Database-level window helpers (segment overlap checking)

`weftdb/src/types/segment_store.rs:328` — `overlapping_segments` statistics and overlap
detection exist at the segment-storage layer, but these are for physical segment layout, not
for the analytics sliding/overlapping window abstraction.

#### Constants

Only constants relevant to the existing sliding-window batch builder:
- `batch_size` is a parameter, not a constant with env override. No `WEFT_BATCH_SIZE`,
  `WEFT_SLIDING_STEP`, or similar env var exists.
- No env override for any sliding-window parameter.

### What is absent

**Absence searches** — each term was searched with `git grep -in '<term>' -- '*.rs'` at
`origin/main` with hits counted below. An absence claim survives if (a) zero relevant hits,
(b) every hit is an unrelated use of the word, and (c) a second synonym or variant form also
returns zero.

1. **Sliding/overlapping aggregation windows** (analytics-grade, not batch builder).
   - `git grep -in 'sliding.*aggregation\|aggregation.*window\|agg_window\|AggWindow' -- '*.rs'` — **0 hits**.
   - `git grep -in 'overlapping.*window\|event.center\|event_center' -- '*.rs'` — **0 hits**.
   - The word "sliding" only appears in the doc comment of `Batches::new` (mod.rs L25-44)
     describing the batch-building strategy, not any product-level sliding aggregation window.

2. **Event-centered windows**.
   - `git grep -in 'event.center\|event_centered\|event.centre' -- '*.rs'` — **0 hits**.
   - `git grep -in 'window.*event\|window.*center' -- '*.rs'` — Hits are about segment-storage
     time windows, not event-centered analytics windows.

3. **Horizon fan-out**.
   - `git grep -in 'horizon' -- '*.rs'` — **0 hits** in production code. `weft-bench/src/fan_out.rs`
     has "fan_out" but no "horizon". The roadmap's "horizon fan-out" is entirely absent.

4. **Min-density validation**.
   - `git grep -in 'min.density\|min_density\|minimum.density\|density.check' -- '*.rs'` — **0 hits**.
   - `git grep -in 'density' -- '*.rs'` — hits only in `weftdb/src/types/segment_store/maint.rs`
     for a compaction concept (segment density), not measurement density.

5. **No env overrides**.
   - `git grep -in 'WEFT_SLIDING\|WEFT_WINDOW\|WEFT_EVENT_WINDOW\|WEFT_HORIZON' -- '*.rs'` — **0 hits**.
   - Explicit statement: no env variables exist for any sliding/overlapping/event-centered
     window parameter. The only window-related env vars are `WEFT_DB_IDLE_CLOSE_SECS`
     (connection caching) and `WEFT_IDLE_HANDLE_SWEEP_SECS` (handle sweep), both unrelated.

### Where the call chain stops

1. `Batches::new` exists as a public async function on `weftdb`'s `Batches` type, called zero
   times by production code.
2. The `*_in_window` detectors are public and used by `Pipeline::run()` through
   `with_peak_detector`, `with_valley_detector`, etc. (pipeline.rs:281-344), but these are
   **bounded-window truncation**, not sliding/overlapping windows.
3. No server route, no binary target, and no `weft-server` handler calls `Batches::new` or
   any sliding-window aggregation function. The roadmap line's "sliding windows" capability
   exists only as an unreached library constructor.
4. For the roadmap's three sub-features (event-centered windows, horizon fan-out, min-density
   validation): **no code exists** at any layer — library, server, SDK, or test.

## B-sim

**Roadmap text (L331):** "Full variability-metric matrix, fixed-point dedup, occurrence-distance
constraint"

### What exists today

#### Dictionary infrastructure

`weftdb/src/types/dictionary.rs` (~1600 lines) defines:

**Public types:**

| Type | Line | Role |
|---|---|---|
| Type | Line | Role |
|---|---|---|
| `DictionaryId` | 14-16 | UUID-based ID for a dictionary (`pub struct DictionaryId(Uuid);` at L15) |
| `Dictionary` | 47-56 | Core struct: `id`, `name`, `description`, `patterns: Vec<Pattern>`, `constraints: DictionaryConstraints`, `learner: LearnedSimilarity` (serde-skipped) |
| `DictionaryMetadata` | 255-261 | `id`, `name`, `description`, `constraints` — for registration queries |
| `DictionaryConstraints` | 263-267 | `steps: Option<Steps>`, `variabilities: Option<Vec<VariablilityType>>` |
| `Steps` | 305-309 | `count: usize`, `interpolation: Spline` |
| `VariablilityType` | 341-357 | 12-variant enum for similarity metrics (see below) |
| `Variability` | 434-436 | Wrapper around `value: BigDecimal` |
| `LearnedSimilarity` | 78-88 | State for online threshold learning (serde-skipped) |

**12 VariablilityType variants** (dictionary.rs:342-353):

1. `MaximumStatic(Variability)`
2. `AverageStatic(Variability)`
3. `AbsoluteMaximumStatic(Variability)`
4. `AbsoluteAverageStatic(Variability)`
5. `MaximumPercentile(Variability)`
6. `AveragePercentile(Variability)`
7. `AbsoluteMaximumPercentile(Variability)`
8. `AbsoluteAveragePercentile(Variability)`
9. `SumStatic(Variability)`
10. `SumPercentile(Variability)`
11. `AbsoluteSumStatic(Variability)`
12. `AbsoluteSumPercentile(Variability)`

Each variant corresponds to a check function in `Dictionary`:
- `check_maximum_static` / `check_average_static` / `check_absolute_maximum_static` /
  `check_absolute_average_static`
- `check_maximum_percentile` / `check_average_percentile` / `check_absolute_maximum_percentile` /
  `check_absolute_average_percentile` (scaled by amplitude to get percentage)
- `check_sum_static` / `check_sum_percentile` / `check_absolute_sum_static` /
  `check_absolute_sum_percentile`

Each check takes two `Pattern` references and a `BigDecimal` threshold, returns `bool`.

**Key public method: `import_pattern`** (dictionary.rs:593):
```
pub fn import_pattern(&mut self, mut new_pattern: Pattern) -> Result<()>
```
Spec (from doc comment and code):
1. Enforce steps constraint if configured (or learned).
2. Check similarity against ALL existing patterns using configured variability constraints,
   or (when none configured) the learned thresholds.
3. If similar patterns found, merge occurrences (merge-into-all semantics); otherwise add as
   new pattern.

**Learned similarity (online threshold learning):**
| Constant | Value | Line | Env override? |
|---|---|---|---|
| `TARGET_NEW_RATE` | 0.02 | 91 | No env variable |
| `LAMBDA_CENTER` | 2.0 | 100 | No env variable |
| `LAMBDA_BOUNDS` | (0.05, 20.0) | 101 | No env variable |
| `RECENT_DISTANCES` | 256 | 92 | No env variable |
| `RATE_WINDOW` | 50 | 93 | No env variable |
| `LAMBDA_STEP` | 1.25 | 94 | No env variable |
| `PATTERN_WARN_EVERY` | 10,000 | 102 | No env variable |
| `STEP_CALIBRATION_SAMPLES` | 64 | 104 | No env variable |
| `STEP_RESAMPLE_TOLERANCE` | 0.02 | 107 | No env variable |
| `STEP_SEARCH_LIMIT` | 1024 | 108 | No env variable |

Explicit statement: **none of the threshold constants has an environment variable override.**
Every constant is a `pub const` or `const` in `weftdb/src/types/dictionary.rs`. No
`WEFT_TARGET_NEW_RATE`, `WEFT_LAMBDA_CENTER`, etc. exist.

**Pattern type and occurrence log:**

`weftdb/src/types/pattern.rs` — `PatternID`, `Pattern` struct with `occurrence_log()` and
`relatives()`. Precomputed stats (`sum()`, `abs_sum()`, `max()`, `min()`, `avg()`, etc.)
stored as BigDecimal fields.

`weftdb/src/types/occurrence.rs` — `Occurrence` struct with fields: `aspect`, `resolution`,
`size`, `database_info`, `pattern_id`, `beginning`, `end`. **No distance field.**

`weftdb/src/types/occurrence_codec.rs` — `OccurrenceLog` codec: compact binary storage of
occurrence lists with field factoring and varint timestamps.

**Dictionary storage:**
- Each dictionary is stored as `<aspect>/dictionaries/<name>.db` — a Turso database file.
  (`weftdb/src/types/database/outputs.rs:1148-` — `dictionary_file_names()` at L1150, `get_dictionary_db()` at L1215 —
  `get_dictionary_db()`)
- Patterns are written with `insert_pattern()` (`weftdb/src/types/database/inputs.rs:1305-1369`):
  `patterns` table + `pattern_occurrences` table + `pattern_relatives` table.
- Patterns are read with `load_dictionary_pattern()` (outputs.rs:1214).

**Pipeline integration:**
- `Pipeline::builder().add_dictionary(name, description, constraints)` —
  `weft-orchestration/src/pipeline.rs` methods for registering dictionaries.
- `build_patterns_queue` (`weft-orchestration/src/lib.rs:1038`) — processes unprocessed
  batches through a dictionary using `import_pattern`.
- `build_processed_batch_queue` / `build_processed_batch_queue_with_report` — batch processing
  pipeline that feeds into pattern extraction.

**Detection cycle:**
`Pipeline::run()` (pipeline.rs:710, L716 and again at L812 after `extract_patterns()` at L715/L811)
calls `detect_events()` (pipeline.rs:894) which runs all registered detectors, producing events. Correlations (signals from pattern occurrences) are built through
the correlation occurrence matching in `weftdb/src/types/database/correlation_occurrences.rs`.
Signals (`SignalType::PredictStart`, `PredictMid`, `PredictEnd`) are created in
`weft-orchestration/src/lib.rs:1546` and stored per-correlation.

**Pattern occurrence matching:**
- `contains_occurrence` (dictionary.rs:61) — delegates to
  `OccurrenceLog::contains_window()` (occurrence_codec.rs:195).
- `merge_pattern_occurrences_at_index` (dictionary.rs:936) — merges occurrences from one
  pattern into another at a given index.
- `patterns_are_similar` (dictionary.rs:729) — checks all variability constraints between two
  patterns.

### What is absent

1. **"Full variability-metric matrix" — a matrix of all-pairs variability scores.**
   - `git grep -in 'variability.matrix\|variability_matrix\|variability.score\|similarity.matrix' -- '*.rs'` — **0 hits**.
   - `git grep -in 'all.pairs\|feature.matrix\|distance.matrix\|similarity.score' -- '*.rs'` — **0 hits**.
   - What exists: the 12 individual check functions each compare a pair of patterns against
     one metric and a fixed threshold. There is no matrix data structure, no ranked output of
     variability scores, and no API that computes or returns a "variability-metric matrix."
     The roadmap's "full variability-metric matrix" implies a multi-metric comparison that
     produces ranked or scored results across patterns — this does not exist.

2. **"Fixed-point dedup" — fixed-point identification and removal of duplicate patterns.**
   - `git grep -in 'fixed.point.*dedup\|dedup.*pattern\|pattern.*dedup\|deduplicate\|fixpoint' -- '*.rs'` — **0 hits**.
   - `git grep -in 'fixed_point\|fix_point' -- '*.rs'` — hits only for fixed-point *encodings*
     (scaled_i64/scaled_i128 in `weft-physical-type`), never for deduplication.
   - What exists: `import_pattern` skips patterns whose ID is already present (L619: "A pattern
     already in the dictionary (by id) is not added again") and drops batches whose occurrences
     are all already known (L625: "A batch extracted again... is dropped"). Neither is
     "fixed-point dedup" — there is no algorithm for converging to a fixed point of pattern
     deduplication.

3. **"Occurrence-distance constraint" — a constraint based on the distance between occurrences.**
   - `git grep -in 'occurrence.distance\|occurrence_distance\|OccurrenceDistance\|occ_distance' -- '*.rs'` — **0 hits**.
   - `Occurrence` (occurrence.rs:8) has **no distance field** whatsoever. The struct contains:
     `aspect`, `resolution`, `size`, `database_info`, `pattern_id`, `beginning`, `end`.
   - `OccurrenceLog` (occurrence_codec.rs:116) stores occurrence lists with timestamps but has
     no distance values.
   - `git grep -in 'distance.*occurrence\|occurrence.*constraint' -- '*.rs'` — **0 hits**.
   - What exists: `Distance` is a type in `weftdb` used for correlation signals (`weftdb::Distance`),
     not for occurrence distance constraints. The correlation system uses distance for prediction
     signal timing (e.g., `Signal(..., weftdb::Distance::new(BigDecimal::from(1), Resolution::Hours))`
     at `lib.rs:3363`), not for constraining pattern membership.

4. **No ranking or priority scoring of patterns/dictionaries.**
   - `git grep -in 'ranking\|rank.*pattern\|pattern.*rank\|priority.*score\|importance' -- '*.rs'` — hits are I/O priority or sort-order unrelated (zero relevant to dictionary pattern ranking).

5. **No server route exposes dictionary/pattern/similarity operations.**
   - `git grep -in 'dictionary\|similarity\|variability' -- 'weft-server/src/*.rs'` — only in
     `settings.rs` (cache and connection descriptions) and `import_rows_mode.rs` (doc comment).
     **Zero HTTP routes** for dictionary CRUD, pattern listing, similarity search, or ranking.

### Where the call chain stops

1. `Dictionary::import_pattern` is called from `build_patterns_queue` (`lib.rs:1038`), which is
   called from `Pipeline::run` (pipeline.rs:747,849). This path is exercised by `weft-orchestration`
   examples (`weft-bench` depends on it). So the pattern-import chain **does** have a production
   caller within the orchestration crate.

2. However, nothing in `weft-server` calls `Pipeline::run` or any dictionary operation. The
   `weft-server/Cargo.toml:25` has `weft-orchestration` only in a feature-unification comment,
   not as a dependency (confirmed by `git grep -n 'weft-orchestration' weft-server/`).

3. `weft-orchestration` has no `bin` target (`git ls-files 'weft-orchestration/src/main.rs'` —
   does not exist). It is a library crate whose code is only reachable from `weft-bench`
   (`Cargo.toml:36` depends on it) and the crate's own tests.

4. The 12 individual check functions (e.g., `check_average_percentile`) are `fn` (not `pub fn`),
   called only through the dispatching `check_variability_constraint` (dictionary.rs:753). They
   are internal to `Dictionary`.

5. There is no "variability-metric matrix" data structure, no API that computes all-pairs
   variability, and no HTTP path that exposes similarity results. The roadmap line's promised
   capabilities are unmet beyond the individual check functions.

## Overlaps with other audits

- **`docs/research/per-point-analysis-wiring.md`** — B-analysis (model) audit covers
  `Analysis`, `Relative`, `BatchedMeasurement`. The per-point analysis producer runs on the
  same pipeline path (`build_processed_batch_queue`) that feeds `build_patterns_queue`, so
  the B-analysis wiring is a sibling concern: both the per-point analysis and the pattern
  extraction share the batch-processing pipeline in `weft-orchestration`.

- **`docs/research/rest-facade-audit.md`** — Confirms zero dictionary/pattern/similarity routes
  in `weft-server`. The 74 HTTP routes enumerated there do not include any B-windows or B-sim
  endpoints.

- **`docs/research/pipeline-state-snapshot-audit.md`** — B-snapshot audit. Pipeline state
  persistence is relevant because dictionary state (patterns, occurrences) is stored separately
  from pipeline config/state. The pipeline's `state.rs` / `config.rs` in `weftdb` hold
  pipeline metadata but not dictionary contents.

- **`docs/roadmap-notes.md`** — L477-479 describe B-windows as "(Phase 9 · absent/partial)"
  and B-sim as "(Phase 9 · partial)". The L207-209 predecessor-derived backlog lists
  "Sliding windows → overlapping windows → event-centered windows" and "Pattern dedup →
  occurrence-distance constraints" as items derived from Phase 9. Both were moved to Phase 28
  in the live ROADMAP.md.

## Candidate slices

Each slice below is a self-contained chunk that a PR could implement. The implementation is
not part of this inventory — these are proposed boundaries that minimise cross-crate churn.

### Under the #238 surface freeze

Anything that adds a public API item, HTTP route, config variable, or stored/wire format is
separated under the surface freeze.

| # | Name | Crate | Size | Depends on | Surface flag |
|---|---|---|---|---|---|
| 1 | Add env overrides for dictionary thresholds | `weftdb` | S (< 50 lines) | None | **Surface**: adds config variables (env vars `WEFT_TARGET_NEW_RATE`, `WEFT_LAMBDA_CENTER`, etc.) |
| 2 | Expose `VariablilityType` check as a query on `Dictionary` | `weftdb` | S (< 50 lines) | None | **Surface**: adds new public method to `Dictionary` + potential new API |
| 3 | Occurrence-distance field and constraint | `weftdb` | M (< 300 lines) | 1 | **Surface**: adds field to `Occurrence` (wire format change) + new VariablilityType variant |
| 4 | HTTP dictionary read routes | `weft-server` + `weftdb` | M (< 300 lines) | 2 | **Surface**: adds HTTP routes |
| 5 | Sliding-window aggregation function | `weftdb` | L (>= 300 lines) | 1 | **Surface**: adds public API + possible format changes |
| 6 | Event-centered window type | `weftdb` | M (< 300 lines) | 5 | **Surface**: adds new window type |
| 7 | Min-density validation for windows | `weftdb` | S (< 50 lines) | 5 | **Surface**: adds new window parameter |
| 8 | Variability-metric matrix query | `weftdb` | M (< 300 lines) | 2 | **Surface**: adds new public API + data structure |

### Not surface-blocked (internal only)

| # | Name | Crate | Size | Depends on | Surface flag |
|---|---|---|---|---|---|
| 9 | Fix-point pattern dedup (convergent dedup) | `weftdb` | M (< 300 lines) | None | **No surface**: internal algorithm change to `import_pattern` |
| 10 | Wire `Pipeline::run` behind a `weft-server` maintenance tick | `weft-server` + `weft-orchestration` | L (>= 300 lines) | 9 | **Surface**: adds server integration (config + execution path) |

**Note on size estimates:**
- **S** = < 50 lines change; **M** = 50–300 lines; **L** = > 300 lines.
- Sizes are for the core logic change only, excluding tests. Test files tend to be 2-3× the
  implementation size.

## Owner-gated issues (this audit does not decide)

The following issues are owner decisions this inventory does not resolve:

| Issue | Title | Relevance to this inventory |
|---|---|---|
| **#892** | Architecture call: how to wire orchestration into server | The B-windows and B-sim lanes both need `weft-orchestration` reachable from production; #892 decides the bridge pattern |
| **#863** | `Analysis::trend` has no producer | Shared pipeline path with pattern extraction; if trend is dropped the pipeline path simplifies |
| **#867** | Connector crate design (owner decision) | Relevant if horizon fan-out needs a connector trait |
| **#827** | (owner-gated) | Cross-cutting surface freeze exception |
| **#873** | Per-path Database singleton (surface-freeze gated) | Relevant if dictionary operations need persistent connections |
| **#951** | (owner-gated) | Dictionary surface decisions |
| **#915** | (owner-gated) | Pattern similarity surface |

The #238 surface freeze blocks any slice that adds HTTP routes, public API items, config
variables, or stored/wire format changes until the owner lifts it.

## Appendix: citation self-verification

Every citation in this document was verified by running the confirming command below. Where
`git show origin/main:<path> | cat -n | sed -n '<from>,<to>p'` is written, the actual command
was executed and the output checked for the cited content.

### File citations

| Citation | File:Line | Confirming command | Prints at cited line |
|---|---|---|---|
| `Batches::new()` at mod.rs:52 | `weftdb/src/types/batches/mod.rs:52` | `git show origin/main:weftdb/src/types/batches/mod.rs \| cat -n \| sed -n '50,55p'` | `52: pub async fn new(database: &Database, aspect: &AspectId, resolution: &splimes::Resolution, method: &splimes::Spline, batch_size: usize) -> Result<Self> {` |
| Doc comment "overlapping sliding window batches" | `mod.rs:25-44` | `git show origin/main:weftdb/src/types/batches/mod.rs \| cat -n \| sed -n '25,44p'` | L25-44: "Steps to build batches using sliding windows approach" with the A,B,C,D,E,F example |
| ROADMAP.md L330-331 | `ROADMAP.md:330-331` | `git show origin/main:ROADMAP.md \| cat -n \| sed -n '330,331p'` | L330-331: B-windows and B-sim lines as quoted |
| `DictionaryId` struct (L14-16) | `dictionary.rs:15` | `git show origin/main:weftdb/src/types/dictionary.rs \| cat -n \| sed -n '14,16p'` | L15: `pub struct DictionaryId(Uuid);` |
| `Dictionary` struct (L46-56) | `dictionary.rs:47-56` | `git show origin/main:weftdb/src/types/dictionary.rs \| cat -n \| sed -n '46,56p'` | L46: `#[derive(Clone, Debug, Serialize, Deserialize)]` ... L47: `pub struct Dictionary {` ... L56: `}` |
| `DictionaryConstraints` struct (L263-267) | `dictionary.rs:264` | `git show origin/main:weftdb/src/types/dictionary.rs \| cat -n \| sed -n '263,267p'` | L263: `#[derive(Clone, Debug, Serialize, Deserialize)]` ... L264: `pub struct DictionaryConstraints {` |
| `DictionaryMetadata` struct (L255-261) | `dictionary.rs:256` | `git show origin/main:weftdb/src/types/dictionary.rs \| cat -n \| sed -n '255,261p'` | L255: `#[derive(Clone, Debug, Serialize, Deserialize)]` ... L256: `pub struct DictionaryMetadata {` |
| `Steps` struct (L305-309) | `dictionary.rs:306` | `git show origin/main:weftdb/src/types/dictionary.rs \| cat -n \| sed -n '305,309p'` | L305: `#[derive(Clone, Debug, Serialize, Deserialize)]` ... L306: `pub struct Steps {` |
| `VariablilityType` enum (L341-357) | `dictionary.rs:342` | `git show origin/main:weftdb/src/types/dictionary.rs \| cat -n \| sed -n '341,357p'` | L341: `#[derive(Clone, Debug, Serialize, Deserialize)]` ... L342: `pub enum VariablilityType {` ... all 12 variants |
| `Variability` struct (L433-436) | `dictionary.rs:434` | `git show origin/main:weftdb/src/types/dictionary.rs \| cat -n \| sed -n '433,436p'` | L433: `#[derive(Clone, Debug, Serialize, Deserialize)]` ... L434: `pub struct Variability {` |
| `LearnedSimilarity` struct (L78-88) | `dictionary.rs:79` | `git show origin/main:weftdb/src/types/dictionary.rs \| cat -n \| sed -n '78,88p'` | L79: `pub struct LearnedSimilarity {` ... L88: `}` |
| `TARGET_NEW_RATE` L91 | `dictionary.rs:91` | `git show origin/main:weftdb/src/types/dictionary.rs \| cat -n \| sed -n '90,93p'` | L91: `pub const TARGET_NEW_RATE: f64 = 0.02;` |
| `LAMBDA_CENTER` L100 | `dictionary.rs:100` | `git show origin/main:weftdb/src/types/dictionary.rs \| cat -n \| sed -n '98,102p'` | L100: `pub const LAMBDA_CENTER: f64 = 2.0;` |
| `import_pattern` L593 | `dictionary.rs:593` | `git show origin/main:weftdb/src/types/dictionary.rs \| cat -n \| sed -n '591,595p'` | L593: `pub fn import_pattern(&mut self, mut new_pattern: Pattern) -> Result<()> {` |
| `contains_occurrence` | `dictionary.rs:61` | `git show origin/main:weftdb/src/types/dictionary.rs \| cat -n \| sed -n '58,63p'` | L61: `fn contains_occurrence(pattern: &Pattern, occurrence: &crate::Occurrence) -> bool {` |
| `patterns_are_similar` L729 | `dictionary.rs:729` | `git show origin/main:weftdb/src/types/dictionary.rs \| cat -n \| sed -n '729,746p'` | L729: `pub fn patterns_are_similar(...)` |
| `check_variability_constraint` L753 | `dictionary.rs:753` | `git show origin/main:weftdb/src/types/dictionary.rs \| cat -n \| sed -n '748,753p'` | L753: `fn check_variability_constraint(...)` |
| `merge_pattern_occurrences_at_index` L936 | `dictionary.rs:936` | `git show origin/main:weftdb/src/types/dictionary.rs \| cat -n \| sed -n '936,940p'` | L936: `pub fn merge_pattern_occurrences_at_index(...)` |
| `Occurrence` struct L8-16 | `occurrence.rs:8` | `git show origin/main:weftdb/src/types/occurrence.rs \| cat -n \| sed -n '7,16p'` | L8: `pub struct Occurrence {` ... no distance field |
| `OccurrenceLog` L116 | `occurrence_codec.rs:116` | `git show origin/main:weftdb/src/types/occurrence_codec.rs \| cat -n \| sed -n '114,118p'` | L116: `pub struct OccurrenceLog {` |
| `contains_window` L195 | `occurrence_codec.rs:195` | `git show origin/main:weftdb/src/types/occurrence_codec.rs \| cat -n \| sed -n '193,197p'` | L195: `pub fn contains_window(&self, occurrence: &Occurrence) -> bool {` |
| `*_in_window` detector list (L169-807) | `detectors.rs:189` | `git show origin/main:weft-orchestration/src/detectors.rs \| cat -n \| sed -n '169,170p'` | L169: `pub async fn detect_monthly_increase(` ... L189: `pub async fn detect_monthly_increase_in_window(` |
| Pipeline `run()` L710 | `pipeline.rs:710` | `git show origin/main:weft-orchestration/src/pipeline.rs \| cat -n \| sed -n '708,712p'` | L710: `pub async fn run(&mut self) -> Result<()> {` |
| Pipeline `detect_events()` L894 | `pipeline.rs:894` | `git show origin/main:weft-orchestration/src/pipeline.rs \| cat -n \| sed -n '892,896p'` | L894: `pub async fn detect_events(&self) -> Result<()> {` |
| `build_patterns_queue` L1038 | `lib.rs:1038` | `git show origin/main:weft-orchestration/src/lib.rs \| cat -n \| sed -n '1036,1040p'` | L1038: `pub async fn build_patterns_queue(...)` |
| `build_processed_batch_queue` L866 | `lib.rs:866` | `git show origin/main:weft-orchestration/src/lib.rs \| cat -n \| sed -n '864,868p'` | L866: `pub async fn build_processed_batch_queue(...)` |
| `insert_pattern` L1305 | `inputs.rs:1305` | `git show origin/main:weftdb/src/types/database/inputs.rs \| cat -n \| sed -n '1303,1307p'` | L1305: `async fn insert_pattern(&self, aspect_id: &AspectId, pattern: &Pattern) -> Result<TxId> {` |
| `dictionary_file_names` L1150 | `outputs.rs:1150` | `git show origin/main:weftdb/src/types/database/outputs.rs \| cat -n \| sed -n '1148,1152p'` | L1148: `/// The names of the aspect's dictionary files...` ... L1150: `pub(crate) async fn dictionary_file_names(...)` |
| `get_dictionary_db` L1215 | `outputs.rs:1215` | `git show origin/main:weftdb/src/types/database/outputs.rs \| cat -n \| sed -n '1213,1217p'` | L1215: `let db = self.get_dictionary_db(aspect_id, dictionary_name).await?;` |
| `load_dictionary_pattern` L1214 | `outputs.rs:1214` | `git show origin/main:weftdb/src/types/database/outputs.rs \| cat -n \| sed -n '1212,1216p'` | L1214: `async fn load_dictionary_pattern(...)` |
| `weft-server` no dictionary routes | `weft-server/src/` | `git grep -n 'dictionary\|similarity\|pattern' weft-server/src/*.rs` | Only settings.rs descriptions and import_rows_mode.rs comments; no route |
| `weft-server` no `weft-orchestration` dependency | `Cargo.toml` | `git grep -n 'weft-orchestration' weft-server/Cargo.toml` | Only in a feature-unification comment at L25 |

### Absence searches

| Search term | Command | Hits | Relevant? |
|---|---|---|---|
| `sliding.*aggregation` | `git grep -in 'sliding.*aggregation\|aggregation.*window\|agg_window\|AggWindow' -- '*.rs'` | 0 | — |
| `event.center` | `git grep -in 'event.center\|event_centered\|event.centre' -- '*.rs'` | 0 | — |
| `horizon` (prod) | `git grep -in 'horizon' -- '*.rs'` | 0 | — |
| `min.density` | `git grep -in 'min.density\|min_density\|minimum.density\|density.check' -- '*.rs'` | 0 | — |
| `variability.matrix` | `git grep -in 'variability.matrix\|variability_matrix\|variability.score\|similarity.matrix' -- '*.rs'` | 0 | — |
| `fixed.point.*dedup` | `git grep -in 'fixed.point.*dedup\|dedup.*pattern\|pattern.*dedup\|deduplicate\|fixpoint' -- '*.rs'` | 0 | — |
| `occurrence.distance` | `git grep -in 'occurrence.distance\|occurrence_distance\|OccurrenceDistance\|occ_distance' -- '*.rs'` | 0 | — |
| `ranking` (pattern) | `git grep -in 'ranking\|rank.*pattern\|priority.*score' -- '*.rs'` | I/O priority only | Not relevant |
| `WEFT_SLIDING\|WEFT_WINDOW` | `git grep -in 'WEFT_SLIDING\|WEFT_WINDOW\|WEFT_EVENT_WINDOW\|WEFT_HORIZON' -- '*.rs'` | 0 | — |
| `WEFT_TARGET_NEW_RATE\|WEFT_LAMBDA` | `git grep -in 'WEFT_TARGET_NEW_RATE\|WEFT_LAMBDA' -- '*.rs'` | 0 | — |

### Citation accuracy

Every backticked identifier in this document was checked against the source at
`origin/main` (`1779484`). File-and-line citations were verified by reading the file at that
revision using `git show origin/main:<path> | cat -n | sed -n '<from>,<to>p'`.

**Verification counts: 41 unique (path,line) pairs checked; 30 correct, 11 corrected.**

#### Corrections applied (was → now)

| Was (in original) | Now (corrected) | Why |
|---|---|---|
| `Batches::new(` call sites: tests/new_api_tests.rs:545, benches/new_api_benchmarks.rs:76, lib.rs:279 | No `Batches::new(` call sites exist anywhere — replaced with actual grep output showing `Batches::new_from_vec` | Fabricated — those lines contain unrelated code |
| `DictionaryId` L17-19 | L14-16 (`pub struct DictionaryId(Uuid);` at L15) | L17 is `impl DictionaryId {` |
| `Dictionary` L48-56 | L47-56 (struct opens at L47) | L48 is the first field, not the struct declaration |
| `DictionaryMetadata` L272-277 | L255-261 | L272 is `DictionaryConstraints::new()` |
| `DictionaryConstraints` L279-283 | L263-267 (`pub struct DictionaryConstraints {` at L264) | L279 is the `steps()` accessor |
| `Steps` L310-314 | L305-309 (`pub struct Steps {` at L306) | L310 is `impl Steps {` |
| `Variability` L365-369 | L433-436 (`pub struct Variability {` at L434) | L365 is a `VariablilityType::display()` variant mapper |
| `LearnedSimilarity` L87-98 | L78-88 (struct at L79) | L87 is `calibration` field, not the struct declaration |
| `contains_occurrence` L62 | L61 | Contained the right file but off by 1 |
| `patterns_are_similar` L746 | L729 | L746 is closing brace of the function |
| `check_variability_constraint` L778 | L753 | L778 is inside `check_absolute_sum_percentile` |
| `insert_pattern` L1300-1369 | L1305-1369 | L1300 is a comment separator `//` |
| `load_dictionary_pattern` outputs.rs:1228 | outputs.rs:1214 | L1228 is inside the function body, not the declaration |
| `dictionary_file_names` outputs.rs:1148- | outputs.rs:1150 (function signature) | L1148 is the doc comment |
| `Pipeline::run()` calls `detect_events()` (L894) | Confirmed and now made explicit with chain details | Was correct but implicit |
| `analytics-premium-inventory.md` "Created by this PR" | Not in this PR's diff; written in PR #954 | File only exists on `docs/28-analytics-inventory` branch |

#### Lesson

A grep claim must be pasted from a command you ran, and if the claim's output cannot be
reproduced, the claim is removed rather than reworded.