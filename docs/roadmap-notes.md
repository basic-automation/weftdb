# WeftDB roadmap notes

[`ROADMAP.md`](../ROADMAP.md) is the work queue: a phase-ordered checklist, one line per item, and the only place an item's status is kept. This file holds the prose that used to sit beside those checkboxes: phase records, measurements, wave narratives, audit notes, research notes and run handoffs. It was moved here verbatim on 2026-11-12, with the checkboxes turned into plain bullets, so nothing here is a status.

The text below uses the numbering the roadmap had before 2026-11-12: Phases 0–9 and execution waves W0–W15. Item IDs (`7.2`, `6.1`, `S17`, `FRE-9b`, `TAG-12`, …) did not change, so search for an ID to move between the two files.

| Old label | Phase in `ROADMAP.md` |
| --- | --- |
| Phase 0, Phase 2 core, 4.1, Turso adoption, compression codecs shipped, read-path and reduction arcs | Phase 1 |
| W0 | Phase 2 |
| W1 | Phase 3 |
| W2 | Phase 4 |
| W3 | Phase 5 |
| W4 | Phase 6 |
| W5 | Phase 7 |
| W6 | Phase 8 (power-loss validation: Phase 12) |
| W7, Phase 1 (Weft-Bench), Phase 2 SDKs, Phase 3, Phase 5 | Phase 9 |
| W8, 4.3 tag pruning, 4.6 | Phase 10 (open items: Phase 12) |
| W9 (shipped lanes), W10, B-tags, 0.3.x fixes | Phase 11 |
| W9 (open lanes), W6/W8 leftovers | Phase 12 |
| W11 | Phases 13–15 |
| W12 (Phase 7 acceptance) | Phase 16 |
| W13 (freeze) | Phases 16–18 |
| W14 | Phases 19–20 |
| W15 (1.0.0) | Phases 20–21 |
| Post-1.0: 7.1, S17, predecessor connectors, Prometheus remote write | Phases 22–23 |
| Phase 8 (commercial hardening), backup residues, Turso features | Phase 24 |
| Immediate next actions: reduction, sketch and benchmark research | Phase 25 |
| Phase 6 (Compression v2) | Phases 26–27 |
| Phase 9 (Analytics premium) | Phase 28 |
| SQL surface, Flight SQL, ML/AI | Phases 29–30 |

## Honesty pages

- Ship honesty pages

## Phase notes (old numbering 0–9)

### Phase 0 — Benchmark thesis & buyer wedge · *Immediate*

Phase 0 produced a written record but no market evidence. Five open datasets with interpolation-heavy workloads stand in for design partners until Basic Automation is incorporated. They are listed in [DESIGN-PARTNERS.md](DESIGN-PARTNERS.md), and no partner has been contacted. The willingness-to-pay hypotheses are in [WILLINGNESS-TO-PAY.md](WILLINGNESS-TO-PAY.md). Every one of them stays untested until buyer calls happen.

### Phase 1 — Build `Weft-Bench` · *Highest priority*

Every Phase 1 line was in place by 2026-11-02 (DECISIONS 2026-11-02). Two tools do the measuring. `weft-bench` runs WeftDB's own workloads: gap fill, bulk-ingest growth, online ingest plus query, compressed query, the analytics pipeline, post-compaction reads (`--compressed-query-compact`), failure tests (`--failure kill-ingest|kill-compaction|corrupt-segment`), saturation sweeps and a seeded query mix. `weft-xbench` measures DuckDB, ClickHouse, TimescaleDB, QuestDB, InfluxDB 3 and IoTDB, plus TSBS `cpu-only` data through `--tsbs`. Where an engine supports it, it is measured in three interpolation classes: native fill, portable SQL and client-side. A native fill that computes a different answer is gated on shape and never raced. VictoriaMetrics was not built, because the plan conditions it on monitoring, and kdb+ is excluded by its licence. TSBS's tag-grouped queries moved to TAG-12. The fair protocol covers:

- raw `samples_ns` (at least 10 per short test)
- answer digests (`result_sha256`, `answer_sha256`)
- pooled runs through `combine`, which runs first and reports `between_run`
- OS-cold and post-restart runs (`--cold-hook`)
- a run manifest with binary and container image digests

Reports also come out as Markdown, CSV and Prometheus text, and there is a Grafana dashboard under `bench/grafana/`. `scripts/bench/check-separation.py` enforces anti-Goodhart separation in CI.

The key measurements:

- **Ingest:** 64k-row batches hold 3.9M → 3.2M rows/s up to 1B rows. 1,024-row batches fall from 141k to 107k rows/s by 100M.
- **Compressed query:** in-store downsample is 2.2–2.9× faster than decode-then-reduce over a year window.
- **Spline fill (NOAA NDBC buoy data):** cubic beats linear on 7 of 9 series at a two-hour outage and loses on 8 of 9 at a day. It does not beat linear on real prices.
- **Fixes the benchmarks drove:**
  - Analytics `prepare_data` dropped from ~420 s to 204 s (#505).
  - Squash compaction dropped from 694 s to 31–43 s (#507), with checkpointing and 4,096-row pages bringing small-window reads back to 0.18 → 0.25 ms.
  - Open-time recovery caught all 143 byte flips of a probe frame.
- **Pooled cross-engine run** (`bench/reports/phase1-pooled/`, #508): 319 of 320 gates pass. 105 of 112 verdicts hold across both runs and none flips. That gives 17 wins (all against portable SQL), 85 losses (every load, the stored downsample and every comparison with client-side interpolation) and 3 within noise.

Details are in #140–#150, #393 and #505–#508.

### Phase 2 — Benchmark-grade server/API · *Very high*

The `axum` server is in place with the flagship `POST /api/v1/interpolate` over the `splimes` engine, every point marked raw, interpolated or extrapolated. InfluxDB Line Protocol ingest, downsample/aggregation and single-instant point queries work, and so do stored-range and single-instant reads, storage maintenance, and HTTP catalog management with batch ingest.

Interchange and output are covered too: Parquet and CSV in, columnar Arrow/Parquet out of the compute endpoints, and cursor paging on the stored-range reads. Observability is wired in at the API, with Prometheus latency histograms and OpenTelemetry trace export alongside `/metrics`.

- Python SDK → Rust SDK → Arrow Flight / Flight SQL → SQL surface / DataFusion (later)
  - **Python SDK** (2026-11-03): `clients/python` (package `weftdb`), standard-library only with `pyarrow` as the optional `arrow` extra. It covers every route: compute, catalog, the four ingest formats with `Idempotency-Key`, stored reads with cursor-following iterators, maintenance, backup and the bench runs. Storage values travel as `Decimal`/text and a `float` is refused at that boundary. The unit tests run against an in-process fake; `tests/test_live.py` is the contract test against a real `weft-server`, which CI runs on Linux after the build.
  - **Rust SDK** (2026-11-04): `weft-client`, async on `reqwest`, covering the same routes. Stored values are written from any `StoredValue` (decimal text, `BigDecimal`, integers) and read back as `BigDecimal`; `f64` does not implement `StoredValue`, so the float boundary is a compile error rather than a runtime refusal. Cursor-following reads are `Stream`s, refusals are one `Error` carrying the whole envelope, and an overloaded read is retried after `Retry-After`. Features: `rustls` (ring provider, platform or supplied roots) and `arrow` (Arrow IPC and Parquet to `RecordBatch`). `tests/fake.rs` pins the client's own behaviour against a fake server; `tests/live.rs` is the contract test against a real `weft-server`, which CI runs on Linux after the build.
  - **Arrow Flight** (2026-11-04): an opt-in, read-only gRPC listener (`WEFT_FLIGHT_ADDR`, experimental, loopback only since it is plaintext). `DoGet` takes a JSON ticket (`aspect` with `start`/`end`, or `lo`/`hi`) and streams the same typed record batch the Arrow range routes encode; `GetFlightInfo`, `GetSchema` and `ListFlights` describe the declared aspects. Keys and the `read` scope apply as on HTTP, denials are audited, a query gate sheds load as `UNAVAILABLE`, and refusals keep their envelope code in `x-weft-error-code`. `weft-server/tests/flight.rs` drives it with the Arrow project's `FlightClient`. Writes stay on HTTP.
  - **Flight SQL**: waits for the SQL surface (DataFusion, later): Flight SQL is SQL statements over Flight, and there is no SQL engine to answer them yet.
- Grafana → Prometheus remote write/read (if monitoring) → R/Arrow workflows
  - **Grafana** (2026-11-04): `GET /api/v1/grafana`, `POST …/metrics` and `POST …/query` answer the community JSON datasource (`simpod-json-datasource`), experimental and in the `read` scope. A panel's targets are aspects; each is the stored downsample over the panel's range at its interval (capped at `maxDataPoints`), the reduction picked per target (`agg`, default `avg`). `packaging/grafana/weftdb-datasource.yaml` provisions it; the unit test in `weft-server/src/grafana.rs` charts a stored aspect through the router.
  - **Prometheus remote write/read**: a remote-write series is a metric plus a label set (DECISIONS 2026-11-04).
    *Unblocked 2026-11-05: B-tags landed (TAG-5..TAG-11, #552-#570), so a label set can map to tags on one aspect. Not started: there is no remote-write/read route yet.*
  - **R/Arrow workflows** (2026-11-04): `clients/r` (package `weftdb`) reads stored windows, value bands and server-side downsamples as Arrow tables, pages the exact JSON rows, and writes data frames or Arrow tables as one Parquet batch with `Idempotency-Key`. Refusals are `weft_<code>` conditions. `tests/testthat/test-live.R` is the contract against a running server. It found that Parquet ingest refused Snappy, the default codec of R's arrow, pyarrow, pandas and Spark; the workspace's `parquet` now reads it.

### Phase 3 — Instrument everything · *Very high*

The three remaining instrumentation items closed between 2026-10-27 and 2026-11-03.

- **Stored-read spans:** every stored read now closes a `.serialize` span tagged with its `format`, and Arrow/Parquet encoding is timed as its own stage. `every_stored_read_format_closes_its_serialize_span` in `weft-server/src/storage.rs` pins this.
- **Seal-path accounting:** `publish_seal` records its index insert in a `control_plane.index.insert` span carrying `rows_changed`, asserted by `weftdb/tests/seal_index_span.rs`.
- **Bench-run routes:** the `/bench/runs` routes were first deferred because nothing named a run, and serving provenance before SEC-6/SEC-8 would have exposed it. They shipped in `weft-server/src/bench_runs.rs` with a content-addressed run id, the SHA-256 of the manifest file. With `WEFT_BENCH_RUNS_DIR` set, `GET /bench/runs/{id}` serves the manifest byte for byte with the id as its `ETag`. The routes sit in the `metrics` scope at the experimental tier, outside the 1.0 freeze.

### Phase 4 — Hot path: physical types & Storage v2 · *High*

**Time policy (4.1).** The tz and leap-second policy is stated on `TimeUnit` (`weft-physical-type/src/timestamp.rs`). Timestamps are POSIX UTC ticks, no zone is stored and no leap second is modelled. The policy also brought `TimeUnit::{nanos_per_unit, to_nanos, from_nanos}`.

**Quality pruning (4.3).** Point reads and downsample now skip all-null segments and pages:

- `SegmentIndexStore::prune_present_descriptors` drops an all-null segment before its file opens.
- `read_segment_point(s)` drops null frames and pages using persisted stats.
- Range reads and the last-writer-wins `read_segment_instant` are deliberately not pruned. A null row is part of a range answer, and skipping a segment can change which segment wins.

**Tag pruning (4.3, #158).** A single-series read now prunes in SQL through migration `0007_series_time_index`. That migration adds `idx_segment_index_series_time`, and each series keeps its own span bound. Series are resolved through a per-aspect catalog cache.

**Reconciliation (4.6).** Skip-identical reconciliation turns a replay whose fold matches its kept member into a delete-only `SwapPlan::keep`, so no frame is written. It is covered in the swap crash matrix as `Op::SkipIdentical`. Upsert keys ship in narrowed form, `timestamp + K`, via migration `0008_upsert_keys`. The keys are immutable and part of declare equality. `value` as a key and dedup-off are not offered, and DECISIONS.md gives the reason.

### Phase 5 — GPU interpolation flagship · *High (parallel w/ Phase 4)*

Every Phase 5 item merged by 2026-11-05. On 2026-11-04 the owner lifted the gates on multi-GPU, memory-mapped GPU I/O and the post-1.0 HTTP route, and splimes 1.3.0 was released, which WeftDB depends on.

Changes in WeftDB:

- **Streamed stored interpolation:** `GET /api/v1/storage/{aspect}/interpolate` (#572) amends decision 18. It streams JSON/CSV through splimes `stream_epoch` in bounded chunks, overlapping CPU and GPU work (#585). Arrow/Parquet stay buffered.
- **Hardware calibration:** `weft-server/src/gpu.rs` calibrates the hardware at startup for `Backend::Auto`.
- **Float handling:** the compute endpoints widen JSON `f64` through the shortest round-trip decimal (#553) and use `run_f64` for range output (#575).
- **New benches:** `--gpu-economics` (#569), the conformance matrix with tolerances in `docs/gpu-conformance.md` (#573) and the end-to-end p50/p95/p99 benchmark `weft-e2e-interp` (#586).
- **Opt-in features:** multi-GPU through `WEFT_GPU_ADAPTER`/`WEFT_GPU_DEVICES` (#584) and mmap segment reads through `WEFT_SEGMENT_MMAP_READS` (#587).
- **Memory soak:** `weft-bench --gpu-memory` records device memory and fails the run on monotonic growth (#583).

Measured in splimes on an RTX 4070 Ti SUPER, with results that led to dropping or demoting features:

- **5.1 command batching:** batched GPU beat per-call GPU 7–24×, but rayon across series beat it 3.5–19×, so the batching API was removed again (#12).
- **5.2 async handles:** they did no better than the existing `spawn_f64` (0.72–1.28× under load), so they were dropped too (#16).
- **Multi-GPU:** slower than one device in every case, `f64` by up to 3.6×, which is why it ships opt-in (#14).

None of the WeftDB-side code had been built when it merged, because of the owner's no-builds-before-merge rule. The build, tests, CI and every WeftDB measurement still run after the merge: 5.3, 5.5, 5.6, the E2E benchmark, mmap, the device-memory soak and the widening/`run_f64` benches. Until then no number is claimed for any of them. Details are in splimes #11–#16 and WeftDB #553–#587.

### Phase 6 — Compression v2 · *High*

The value and timestamp codecs have all been through the adopt-or-drop gate and the winners are realised on disk. Gorilla with RLE, dynamic per-block adaptive bit-packing, a scaled-integer value bit-pack and frame-of-reference (FOR, adopted for the value column with owner sign-off) are shipped, and per-block adaptive packing won on the BTC corpus. The f64 codecs (Gorilla, Chimp, Chimp128 and an Elf-style one) sit behind a best-of selector, delta-then-pack cascades are composed, and the FastLanes transposed layout is written to disk. The Sprintz-style FIRE predictor was measured and dropped, `pco` was benchmarked on both columns, and the headline bytes/point now reports the realised figure rather than the estimate.

The read-path work found where decode time actually goes: the scalar FOR/blocked decode at wide widths, the per-bit loops in the f64 codecs, and a ~2.4 ms floor under every read that turned out to be the CRC. Elf, FIRE and the other advisory f64 codecs are gated behind features, the bit-sliced value codec is gated pending counsel, and adapted code carries its attribution.

- **6.1 Lossless typed codecs**
  - **Codec patent/licence gate (owner decisions 2026-10-08).**
    - **Default FOR codec and the Tiger Data family: with counsel.**
    - **The 2026-10-08 routine's advisory codecs: not yet reviewed, and ungated.**
    - **SAP family: review before the Phase 6.2 design.**
    - **Possible future: a patent-clear codec in a new crate.**
    - **Package licence metadata: mitigated by the relicense; the expression is with
  - **Evaluate Pcodec as an integer/f64 codec + bench baseline — now with the upstream numbers
    - **SCOPE CORRECTION (research 2026-09-23): evaluate pco for the COLD TIER and as a
    - **The real prize in pco may be its MODE DETECTION, not its format.**
    - **DONE (2026-10-08, advisory) — factor a timestamp column's common multiple (pco's `IntMult`) before DoD
      - **NEXT — realize the common-multiple factor as a timestamp codec flag (owner sign-off:
  - **f64-codec adopt: target ALP, not Chimp128/Elf — the state of the art.**
  - **ALP now has a FROZEN wire layout to mirror — do not invent a container (research
  - **DONE (2026-10-08) — Use the `alp` crate to get the ALP adopt benchmarked, rather than hand-rolling it first.**
    - **ALP adopt as `VAL_CODEC_ALP` — owner sign-off (headline change).**
    - **NEXT — realize the decimal-exponent FOR as `VAL_CODEC_DFOR` (owner sign-off: headline
    - **Re-decide the transposed layout now that the linear baseline is honest — RECOMMEND
    - **Next read-path floor: every point read still CRCs the whole frame** (real-data evidence
  - **Set the ALP acceptance bar from upstream's own ablation, and be willing to DECLINE.**
  - **GPU-decode ALP — retarget to G-ALP (DaMoN'25), and decide the exception layout BEFORE the
  - **Fuse decompression INTO the GPU interpolation kernel — with a number behind the wedge.**
  - **Evaluate Vortex as a columnar interchange + benchmark reference (Phase 1/4):**
- **6.2 Model-based compression** (leverages WeftDB's spline DNA, NeaTS-like)
- **6.3 Late/compressed-domain execution**
- **6.4 Quality benchmarks**

### Phase 7 — Online perf, durability, correctness · *High for beta*

Durability slices S1 to S9 and S18 have landed: legacy MVCC logs preserved and no-op sync pragmas dropped, a durable I/O layer with fault points and a power-cut simulator, hardened store open, store-wide sweep isolation, atomic publish of backup directories with a manifest and retention, schema v2 with `IndexTxn` and write poison, a persistent per-aspect id allocator with per-aspect commit and maintenance locks, both write-once maintenance slices, and legacy rows-mode hygiene.

Backups are online: control-plane snapshots over `VACUUM INTO` with per-database verification, a background daemon (`WEFT_BACKUP_INTERVAL_SECS`) that prunes generated snapshots (`WEFT_BACKUP_KEEP`), and a verify mode that is safe under concurrent writes. Restore and a backup/restore drill exist, and the drill is exposed at the API.

- **7.1 Online ingest**
- **7.2 WAL & crash consistency.**
  - **S10** Write-once durable seal with id assigned at commit *(~8 h; after S9)*
  - **S11** Rollup into segment_index.db, folded in the seal and swap transactions *(~7 h; after S10)*
  - **S12** Startup recovery, quarantine with TTL, fsck endpoint, /ready report *(~8 h; after S11)*
  - **S13** Idempotent atomic ingest entry point (library) *(~7 h; after S12)*
  - **S14** HTTP ingest wiring
  - **S15** Partial sidecar v4
  - **S16** Whole-store backup with hard-linked frames
  - **S17** Relaxed durability mode with synced_epoch watermark (optional for 1.0) *(~6 h; after S12)*
  - **S19** Seal-backed legacy aspects
  - **S20** Change log replaces the per-timestamp unbatched queue for seal-backed aspects *(~7 h; after S19)*
  - **S21** Crash-matrix CI, subprocess SIGKILL soak, durability benchmark and ROADMAP re-baseline *(~7 h; after S14, S16)*
- **7.3 Corruption detection**
  - Restoring *into a chosen new root* over HTTP
    *Landed 2026-11-14 (#213): `POST /api/v1/storage/restore/into?label=...&name=...` restores a whole store into `WEFT_RESTORE_BASE_DIR/<name>`. The offline drill at `weft-server/src/restore.rs:65` is unchanged — the HTTP route delegates to the same `restore_store` library call.*
  - Whole-store backup manifest (fold the `.weftseg` frames in beside the control plane)
    *Closed 2026-11-05 (audit): done 2026-11-01 (D-S16, #483). The `weftdb-whole-store-backup/1` manifest (`weftdb/src/types/backup.rs:412`) lists the hard-linked `.weftseg` frames beside the four control-plane databases; `restore_store` and `weft-server restore` read it.*
  - Document RPO/RTO against the measured snapshot cadence
    *Closed 2026-11-05 (audit): `docs/RPO-RTO.md` (EVI-19, #545); the soak backup lane records RPO/RTO by those formulas (SOA-11, #578).*
- **7.5 Compaction**
- **7.6 Quotas/limits**

### Phase 8 — Commercial hardening · *Required for paid beta*

The licensing decisions are made. Every WeftDB crate is `MIT OR Apache-2.0`, Justin Icenhour is the sole copyright holder, kdb+/KDB-X is excluded from published benchmarks unless KX consents in writing, and the flagged opt-in codecs are gated until counsel signs off.

- Security
- Compliance readiness
- Packaging
- Observability
- SDKs — Rust → Python → TypeScript → R/Arrow
- Licensing/legal
  - **Contribution terms: DCO or CLA, the contributor's choice.**
    - **Enforce it (owner, once on main):**
  - **With counsel:**
  - Still open

### Phase 9 — Analytics premium · *Medium, after benchmark foundation*

- Sliding windows → overlapping windows → event-centered windows
- Resample-before-compare
- Pattern dedup → occurrence-distance constraints
- Correlation / signal benchmarking
- Per-stage audit trail
- *(Future)* ML/AI

## 1.0 release criteria

### Durability & correctness *(the beta bar — Phase 7)*

- **7.2 WAL & crash consistency**
- **7.3 Corruption detection**
  *Closed 2026-11-20 (audit): every component named by the roadmap line is on main. D-S12 (2026-10-29, `DECISIONS.md:3570`) gave startup recovery, quarantine with a TTL (`weftdb/src/types/quarantine.rs`) and the fsck route (`weft-server/src/routes.rs:967`); ROB-8 (#265), ROB-9 (#315) and ROB-22 (#446 frame-fault policy verification, #720 suspect-frame policy and background-decode crash-loop breaker) are closed; restore into a chosen new root over HTTP landed 2026-11-14 (#213). The offline drill at `weft-server/src/restore.rs:65` is unchanged.*
- **7.4 Whole-store backup manifest**
  *Closed 2026-11-05 (audit): whole-store manifest `weftdb-whole-store-backup/1` shipped in D-S16 (#483).*
- **7.4 Documented RPO/RTO** against the measured snapshot cadence
- **7.5 Compaction** with query consistency, cancellation, and resource limits
- **7.6 Quotas/limits**
- **Phase 7 acceptance run**

### Hot path & data model *(must land before the freeze)*

`splimes` 1.0 is released and WeftDB depends on it, and the control-plane engine decision is made.

- **Measurement bulk ingest routed through the `.weftseg` seal**
  *Audit 2026-11-16 (#232, part 1): the two legacy bulk writers that do not read the stored
  range first — `capture_new_measurement` and `batch_capture_new_measurements` in
  `weftdb/src/types/database/inputs.rs` — now route through the seal store for a seal-backed
  aspect, the way the D-S19 paths already did. Before this they wrote the per-aspect rows-mode
  `measurements.db`, which no seal-backed read consults, so the write was invisible: the count
  answered 0 after a batch that had returned `Ok`. Rows mode is unchanged, and
  `capture_new_measurement_chunk` is now documented rows-mode-only because its caller supplies
  the rows-mode handle. The line stays unticked: new aspects are still created in rows mode
  (`StorageMode::for_new_aspect`, `weftdb/src/types/legacy_seal.rs:126-135`), and flipping that
  default is **#768**, which carries the ingest/read cost figure the flip needs.*

  *Audit 2026-11-16, #768 (the flip): it shipped, and the figure named above is not a
  gate at all. `float_roundtrip` prices the JSON body of an ingest or interpolate request, not
  where a new aspect puts its rows, and the seal path's real costs, one-row ingest as a full
  seal commit, the fragmentation gate, read fan-out, were already characterised in S19 and S20.
  What the flip does need stating is the one-way door: an unset variable now leaves a new aspect
  seal-backed, and 0.3.7 or earlier read zero measurements from such an aspect instead of
  refusing it. The gate was the downgrade note in `docs/upgrade-notes.md`, not a benchmark.*
- **B-tags**

### Security & packaging *(Phase 8 minimum)*

- TLS on `weft-server`
  - *Audit 2026-11-04 (SEC-13): checked — the acceptance suite (`weft-server/tests/security_acceptance.rs`) boots the real binary with a TLS certificate and a mounted keys file and serves the whole secured surface over HTTPS, with plaintext to the same port unserved.*
- API-key/token auth + basic RBAC + audit log
  - *Audit 2026-11-04 (SEC-13): checked — the same suite pins the full role × scope matrix (SEC-3's six roles × eight scopes, enforced by SEC-6's keys), live key reload, and SEC-9's audit trail for a mixed run of denials and mutations, in-process and over the wire.*
- Packaging
- Upgrade/rollback procedure, exercised against the previous release

### Release engineering

Dependencies were brought current and audited on 2026-10-05, `SECURITY.md` is on main, and `cargo deny check advisories bans licenses sources` runs in CI.

- **CI**
- **Public surface declared and frozen**
- **Compatibility tests**
- **Semver policy + `CHANGELOG.md`**, starting from the first tagged pre-release
  *Closed 2026-11-20 (audit): 11 tags, 11 changelog sections, 11 compare links, baseline v0.1.0 2026-10-08. Pre-release policy at `docs/stability.md:47`.*
- **Crate publishing split**
- **Panic audit on server paths**
- **Security process**
  - **Private vulnerability reporting is off**
    - *Audit 2026-10-27: checked — `gh api repos/basic-automation/weftdb/private-vulnerability-reporting` now returns `{"enabled":true}` (the heading text is historical). The other children hold: SECURITY.md routes reports to GitHub private reporting, and the `deny` job in ci.yml runs advisories, bans, licenses and sources.*

### Claims & documentation

- [x] Every performance claim in the README links to a benchmark artifact (the [governing rule](#weftdb-roadmap))
  — ticked by [CLAIMS-243](https://github.com/basic-automation/weftdb/pull/832): the README has no bare numeric figures; its qualitative claims point at the committed pooled report at `bench/reports/phase1-pooled/`. Registry entry `cross-engine-2026-11-02` added.
- First cross-engine report
- Honesty pages shipped (see [Commercial thesis](https://basicautomation.io/projects/weftdb/docs/commercial-thesis))
- Legal review of competitor benchmark-publication terms + codec licenses (see [Legal review](#legal-review))
- README *Project status* table updated to reflect 1.0 and the status badge changed from `pre-beta`

### Execution waves (W0–W15)

Later waves landed the v0.1.0 baseline release (PAC-4, a GitHub release only) with one fixture set written by that binary (X-FX), and the stale draft prerelease was deleted. The server and store lanes followed: the `manage.rs` and `main.rs` split (X-SPLIT-SRV), write-once maintenance II (D-S9), the configuration registry skeleton (PAC-5a), the single error envelope and code table (X-ERR), `aspect_name::encode` and `validate_new` at declare (X-NAME), storage-engine panic fail-stop (ROB-2), and the frame registry with its v7 envelope (X-FRAME).

On packaging, PAC-1b added the stripped dist profile with a third-party licence bundle, and PAC-3 stopped the library crates imposing a global allocator or wgpu features on their users. The remaining waves and open lanes are listed below.

- **W0 · Land in-flight work and lock the shapes S6/S7 depend on**

  In-flight work is merged: INT-0 landed the splimes-1, legal and durability branches into main. The store lane's shapes are locked and implemented: Storage-v2 open hardening (D-S3), atomic backup publish with manifest, retention and drill hygiene plus the backup-label grammar (D-S5, SEC-1), legacy rows-mode hygiene (D-S18), schema v2 with `IndexTxn`, write poison and root-relative frame paths (D-S6), and the persistent per-aspect id allocator with commit and maintenance locks and plain INSERT for seals (D-S7). Decision 1 records the store shapes S6 and S7 rely on.

  On the release and identity side, the release pipeline (PAC-1a) and the canonical `TagSet`, `SeriesKey` and `SeriesSelector` types with their frozen caps (TAG-1) are in, and GitHub private vulnerability reporting is turned on (owner step).

- **W1 · Baseline release, server split, goldens**

  Release truth is settled: per-crate versions, a single edition, the publish split and package hygiene (FRE-1). Golden frames, sidecars and persisted-encoding goldens, gated codecs included, are committed (FRE-3), and weftdb's `ValueKind` is open with a provenance scope (TAG-3). The README's commands, flags, endpoints and links were checked against the code on 2026-10-25 and its one over-claim reworded (EVI-1). Bench runs carry a manifest at schema v23 (EVI-3). `weft-bench --sparse` measures a seeded nullable grid and records the observed missingness, and `--scale tiny|small|medium|large` sizes the sparse, gap-fill and downsample workloads and names the preset in the profile (EVI-9). The soak harness skeleton is in (SOA-1).

- **W2 · Error contract, frame format, portable builds**

  The legacy lane closed FRE-14c: `weft-server import-rows-mode` streams one 0.1.x subject into a Storage v2 store, migrates `metadata.db`'s non-row state, reports what stays behind and refuses a second run. Linux binaries are portable on a glibc 2.28 baseline (PAC-2). A nightly regression workflow and `weft-bench compare` watch performance (EVI-5). `bench/claims.json` vouches for every README figure and `tools/check_claims.py` enforces the markers, sources and links in CI (EVI-2), with the artifact pipeline behind it (EVI-4). The ingest workload over SegmentStore with the UCI loader (EVI-6) and benchmark adapter v2 I (EVI-8A) landed. On the soak side: preflight, device resolution, run metadata and secret redaction (SOA-2); the open-loop scheduler, HDR interval logs, self-monitoring and null server (SOA-3); and the deterministic workload model with format-exact value grids and body encoders (SOA-4).

- **W3 · Gate, serve path, input domain**

  The store lane added library stored-range interpolation with input caps (EVI-10A) and the rollup in `segment_index.db`, folded into the seal and swap transactions (D-S11). Routes live in a sealed registry with a frozen scope table and a fail-closed gate (SEC-3), served by one HTTP/1.1 path with pre-auth listener limits that absorb ROB-23's caps (SEC-4). Decimals are bounded (ROB-6). Benchmark adapter v2 II (EVI-8B), the soak ingest client (SOA-5) and the Linux system samplers with contamination flags and the strict-mode flush check (SOA-12) round it out.
- **W4 · Auth, config, ILP fix**

  The store gained an idempotent atomic ingest entry point with `groups`, ledger `series_ids` and typed errors (D-S13). The server got a rustls/ring TLS listener on the shared serve path (SEC-5), API keys with Bearer auth, a keys file and keygen (SEC-6), panic containment with daemon supervision, the Daemons registry and `weftdb::exec` (ROB-3), and strict configuration with a store filesystem check (PAC-5b; the bind guard moved to SEC-8). ILP series merging is fixed (TAG-0) and frame decoding hardened (ROB-8). The stored WeftDB benchmark adapter (EVI-11) and the soak oracle core (SOA-6) landed.
- **W5 · Ingest wiring, whole-store backup, legacy seal**

  The store lane added the partial sidecar v4 (D-S15) and seal-backed legacy aspects (D-S19), and L-INGEST wired ingest through. The no-panic lint, asserts included, is enforced and weft-arrow exposes a `Result` API (ROB-4); admission I is in (ROB-10). Startup ordering, the exposure matrix, the auth-off guard and metrics auth (SEC-8) shipped with exposure and secrets hygiene (SEC-10). The compute vocabulary uses exact-case tokens with no silent narrowing (FRE-5), and declarations are immutable with scale rules and schema read-back (FRE-7b). DuckDB adapter I (EVI-13), the report renderer with generated honesty sections (EVI-15R) and honesty pages I (EVI-16) landed, as did soak window digests with an oracle self-test (SOA-7) and the failure deck with phases, recovery windows, the SIGTERM verdict and the maintenance driver (SOA-8).

- **W6 · Durability CI, store split, scheduler**
  - **D-S21** Crash-matrix CI, subprocess SIGKILL soak, durability benchmark and re-baseline, with **SOA-9** (`crash_kill9`)
  - Run D-S21's privileged power-loss validation (sudo: dm-log-writes or a QEMU hard reset) *(owner)*
  - Store: **X-SPLIT-STORE** Split segment_store.rs into `open`/`read`/`seal`/`maint`/`stats` submodules
  - → **TAG-4** weftdb read sites on the frame-reader API with typed errors
  - **FRE-6b** Strict request parsing and caller updates
  - **SEC-7** Key reload
  - **SEC-9** Audit
  - **SEC-11** Aspect-name traversal HTTP regression tests
  - **PAC-7** Operator CLI, exit-code contract and store identity at startup
  - → **ROB-11** Admission II
  - **ROB-19** Maintenance scheduler, compaction on by default, per-aspect circuit breaker
  - **SOA-10** Derived-read checks
  - **SOA-14** Server hooks

  - **EVI-14** DuckDB adapter II
  - **EVI-18** Backup health metrics and catch-up-free ticking
  - **EVI-25** Backup, restore and recovery cost measurement (RTO inputs and backup duration)
- **W7 · Post-split lanes open; security and packaging close**

  The open lane pinned the store scope: a start whose `WEFT_STORE_DATABASE`/`WEFT_STORE_SUBJECT` differ from the root's `STORE_FORMAT` exits 65 unless `WEFT_STORE_SCOPE_PIN=off`, and `GET /api/v1/version` answers build, layout, scope-pin and exit-code state from process state alone (FRE-12b; DECISIONS 2026-11-03). The read lane bounded stored downsample and point lookups (ROB-13). Ingest rejects non-finite input as `400 not_finite` in every format and enforces `WEFT_MAX_INGEST_ROWS` and `WEFT_MAX_INGEST_DECODED_BYTES` before the seal (ROB-7, #551). GPU configuration, compute limits, interpolation provenance and metrics (ROB-16), the probe-only admin listener (ROB-23r) and the legacy queue-consumer panic fix (ROB-5) landed. Security acceptance closed (SEC-13). Packaging shipped the offline `weft-server restore` CLI (PAC-13), the Docker image with a container smoke test (PAC-9), and the systemd unit with host-install CI (PAC-11). The first cross-engine report and its owner-approved narrative (EVI-15), documented RPO/RTO (EVI-19) and the soak backup lane with final restore verification (SOA-11) close the wave.
- **W8 · Tags core, memory budget**
  - open lane
  - → **TAG-9** Frame error classes in recovery
    *Closed 2026-11-05 (audit): #556 (2026-11-04). Recovery and fsck adopt series-key frames into their series, class a malformed/empty/duplicate SERIES_KEY after a passing CRC as suspect (C5), rebind mismatched keys (`series_rebound`), and settle every held row (`held_cleared`).*
  - → **TAG-5** Tags core: series table, catalog, and the layout marker
    *Closed 2026-11-07 by audit (#619): the series catalog and its time index are registered
    migrations `0006_tag5_series` and `0007_series_time_index`, and the rest of the C1 columns
    landed earlier in the same registry (`0002_s6_s7`, `0004_d_s12`, `0005_d_s13`). No
    `0009_*` and no bump: `SUPPORTED_LAYOUT` stays 2 and layout 3 stays unassigned, because every
    shape of a marker-only migration either makes 0.3.x binaries refuse a store that differs only
    by a re-run of `CREATE TABLE IF NOT EXISTS series` or teaches that a layout number can move
    without meaning anything. DECISIONS 2026-11-07; the owner still owes the ruling on whether the
    literal `layout_version = 3` is a hard 1.0 gate.*
  - seal lane *Closed: TAG-7, #554.*
  - → **ROB-17** Disk guard, headroom API and space gauges
    - Log the `507 insufficient_storage` refusal once per transition into and out of refusing, not once per request: today every refused ingest logs at ERROR, so a client retrying against a full disk floods the log (the `weft_disk_guard_refusing` gauge already carries the state).
    - Report the guard's state on `/ready` (a `disk_refusing` field, still `200`) so a balancer or ingest router can steer writes elsewhere while reads keep being served — VictoriaMetrics' `vmstorage` does exactly this: it switches to read-only below `-storage.minFreeDiskSpaceBytes` and `vminsert` re-routes data to the remaining nodes (https://github.com/VictoriaMetrics/VictoriaMetrics/blob/master/docs/victoriametrics/Cluster-VictoriaMetrics.md#readonly-mode).
    - ROB-18 phase 1: call `weftdb::DiskGuard::admit` with the reserved body size, so a request is refused `507` before its body is read (plan C11; the guard is public for it). *(#681)*
    *Closed 2026-11-14 (#721): contract tests pin the five admission behaviours over HTTP (413 declared-over-cap and 507 reserve-before-body-read) and per-phase unit tests cover 408 body timeout, 507 decoded top-up, and the two-code panic split.*
  - maint lane
  - read lane
  - **ROB-14** Cgroup-aware memory budget with per-request reservations
  - **FRE-8b** Stored-value text and one float-input rule across every ingest format
  - **FRE-9a** OpenAPI generated from the route table, committed, drift-checked in CI
    *Closed 2026-11-07 (#615): generated from the real `RouteTable` via
    `openapi::from_table`, wired as the `weft-server openapi` subcommand
    (PAC-7 exit-code contract), committed at `compat/openapi/weftdb.json`,
    drift-gated by `generated_spec_matches_committed_file`, and structurally
    validated by `generated_spec_passes_structural_validation`.*
  - **ROB-9** Mutation harness for frames, sidecars and Parquet
    - Report the three `parquet` 60.0.0 decoder panics upstream to apache/arrow-rs (`offset + len out of bounds`, `column start and length should not be negative`, `Decoder for dict should have been set`; reproducers are one-byte edits found by `weft-arrow-store/tests/parquet_mutation.rs`), plus an `arrow-buffer` 60.0.0 panic at `util/bit_chunk_iterator.rs:235` seen when 4,070 one-bit mutants were posted to a running server *(owner: outward-facing)*. WeftDB contains them in `weft_arrow::read_parquet` meanwhile (DECISIONS 2026-11-05). Before filing, check them against the two malformed-file panics upstream already closed in 2026 — a compact-Thrift bool `unwrap` (https://github.com/apache/arrow-rs/issues/9839, closed 2026-04-28) and a row-count/column-data mismatch index panic (https://github.com/apache/arrow-rs/issues/9992, closed 2026-05-22) — since ours were seen on 60.0.0 and are different messages.
  - **SEC-14** Security documentation, config schema and upgrade notes
    *Closed 2026-11-09: `docs/security.md` rewritten with source citations, full role table,
    credential-in-query guard, proxy guard, exit status table, startup enforcement, and
    known limitations. `docs/upgrade-notes.md` already existed; `docs/config-schema.md`
    updated by a concurrent PR.
  - **PAC-10** Publish the multi-arch image (only after API auth)
  - Make the ghcr.io weftdb package public after PAC-10's first push *(owner)*
  - **EVI-17** Honesty pages II
  - Write or approve the honesty-page narrative *(owner)*
  - **FRE-13** Layout-1 to layout-2 upgrade test
    *Closed 2026-11-09 (#666): `weftdb/tests/layout_upgrade.rs` covers the [layout 1 → 2 upgrade contract](https://github.com/basic-automation/weftdb/pull/666) through the public API.*
  - **SOA-13** SoakReport, SLO evaluator R1–R8, coverage floors, honesty section
    *Closed 2026-11-07 (#603): `SoakReport`, the R1–R8 evaluator, the coverage floors and the
    honesty section are on main; the report is what #616's nightly comparison reads.*
  - → **SOA-15** soak.yml nightly workflow, TTL lane and nightly-to-nightly comparison
    *Updated 2026-11-09: parts 1 (nightly workflow with active cron `0 7 * * *`) and 3
    (nightly-to-nightly comparison with first-night-no-baseline path) shipped in #616 and
    verified present on `origin/main`. Part 2 (TTL lane) is active on this branch —
    `WEFT_ROW_TTL` reaches `SegmentStoreOptions::from_env` (`#784` on main), and the soak
    drives a store-side TTL lane (`weft-bench/src/soak_ttl.rs`) that exercises
    `read_time_range_of_with_expiry`, `expiry_sweep` and `purge_expired`. The honesty
    section renders the verdict. The lane opens its own temporary store (the soak uses
    `NullServer`, so no server endpoint is exercised). It proves the expiry-aware read
    filter, the sweep and purge plumbing, and that a `NoExpiry` store reports 0 expired
    rows while a TTL store with aged rows reports >0. Still not covered: HTTP-level
    expiry, cross-restart TTL persistence, and concurrent expiry with other
    maintenance operations.*
- **W9 · Read semantics, limits, upgrade legs**
  - read lane
  - maint lane
  - open lane
  - L-INGEST
    ROB-18 closed (#721): #681 shipped the phase 1 disk-guard admit and the deadline/decoded-top-up/panic-mapping wiring; contract coverage pins it.
  - storage read handlers lane (TAG-10)
  - **FRE-10a** Contract tests
  - **PAC-14a** UPGRADING.md and compat legs A (upgrade) and C (rollback after writes) (absorbs FRE-19)
  - **SOA-16** Soak upgrade lane
- **W10 · Tag gate flip, compaction closes**
  - **TAG-11** HTTP ingest with tags and the tagged-write gate flip
  - **ROB-21** Maintenance cancellation, RAII cleanup guards, minimal maintenance metrics
  - read lane
  - **FRE-15** STABILITY.md, semver policy and the release-criteria wording
    *Closed 2026-11-08: [`docs/stability.md`](docs/stability.md) documents the semver
    policy, surface stability table, compat-suite coverage and named gaps; linked from
    README.md and docs/reference.md.*
  - **PAC-15** Operator documentation
- **W11 · Contract candidate, beta tag, calibration**
  - Move the T7 reference drive (`/mnt/weftbench`) to a 10 Gbps port before calibration *(owner)*
  - **FRE-9b** OpenAPI
    - Extend the release tag grammar to `vX.Y.Z-beta.N` (`TAG_RE` in `scripts/release/verify.sh` accepts only `vX.Y.Z` and `vX.Y.Z-rc.N` today, so a beta …
    - Approve and push the **v1.0.0-beta.1** tag on FRE-9b's merge *(owner)*
  - → **SOA-17** Calibration on a pre-grown store, frozen acceptance profiles, `scripts/crash-soak.sh`
  - **FRE-10b** Contract tests
  - → **FRE-16** CI compatibility gates
  - **TAG-12** Multi-series crash cell landed (issue #341); the fan-out arm landed in #809; TSBS benchmarks, fixtures, freeze docs still outstanding
  - **ROB-24** Limits and overload evidence
- **W12 · Phase 7 acceptance**
  - **SOA-18** 24 h acceptance run on the reference SSD, published as an artifact
  - Run the privileged power-loss validation on the acceptance commit *(owner)*
- **W13 · Freeze**
  - Settle the [Phase 8](#phase-8--commercial-hardening--required-for-paid-beta) counsel items (codec patents, **WEFTDB** trademark, benchmark policy) before rc.1 *(owner)*
  - **FRE-18** rc.1 freeze cut and layout-2 baseline fixtures
    - Approve and push the **v1.0.0-rc.1** tag on FRE-18's merge *(owner)*
- **W14 · RC verification on release artifacts**
  - **SOA-19** RC soak on the rc release artifact in the shipped default config (8 h, or 24 h)
  - **EVI-21** 1.0 evidence run at the rc
  - **PAC-18** Dress rehearsal
- **W15 · 1.0.0**
  - Write or approve the 1.0 release notes and upgrade notes before the cut *(owner)*
  - **ROADMAP-236** The upgrade/rollback line was split (issue #236, PR #833). The upgrade half is exercised by the `compat` job's upgrade leg against the only pinned release, `v0.1.0` — the sole release whose store needs a layout migration. The rollback half was dropped from the line because FRE-16 (2026-11-10) declared rollback-after-writes unsupported for 1.0; only the `SUBSTITUTE_RUNNERS` stand-in covers it, which is explicitly not the leg.
  - **EVI-22** README 1.0 project status, badge and versions
  - → **PAC-18** Cut 1.0.0
    - Approve and push the **v1.0.0** tag *(owner)*

## Predecessor-derived backlog

The interpolation item (B-interp, Phase 5) is done.

- **B-tags** *(Phase 2/4 · done: TAG-5..TAG-11)*
- **B-conn** *(Phase 2/7 · absent)*
- **B-ilp** *(Phase 2 · partial)*
  - 2026-11-22: audited end to end (PR #865, `docs/research/ilp-interop-audit.md`). Present: the
    `weft-line-protocol` parser crate (`parse` at `src/lib.rs:289`, `parse_points` at `:332`),
    `POST /api/v1/storage/{aspect}/ilp` (`weft-server/src/routes.rs:947`), the interpolate and
    downsample ILP routes (`:891-894`, `:900-903`), `write_ilp` in both the Rust and the Python
    SDKs, and `TimestampPrecision` to `TimeUnit` rescaling (`weft-server/src/ingest.rs:1296`).
    Absent: an ILP writer, any InfluxDB client dependency, a connector trait, UDP ingress, and an
    ILP round-trip suite. The line stays unchecked, because an audit answers what exists and does
    not implement the missing half. Follow-ups #866 (writer), #867 (connector crate), #868
    (round-trip suite), #869 (docs and examples); prerequisite #358 (connector trait) is filed but
    unassigned. Two owner decisions gate #867: which InfluxDB API to target (v1, v2, or InfluxDB 3,
    whose protocol is not ILP at all), and which repository and tier a vendor connector lives in,
    since `DECISIONS.md:2165` places historian connectors in the paid tier.
- **B-rest** *(Phase 2 · partial)*
- **B-poll / B-retry / B-register** *(Phase 23 · absent — see docs/research/client-poll-retry-register-audit.md; all three are not needed or already present)*
  - 2026-11-22: REST facade audit produced (`docs/research/rest-facade-audit.md`) — **four gaps remain**: row TTL expiry (#878), manual segment split (#879), metadata repair and rollup backfill (#880), series resolution and tag lookup (#881). The `interpolate_range_f64` optimization is deliberately library-only (already documented); `changes_since`/`ack_changes` overlap with B-conncache (#871). `ROADMAP.md` line stays unchecked (#360).
- **B-poll / B-retry / B-register** *(Phase 7 · absent)*
- **B-analysis** *(Phase 4/9 · verify)*
  - 2026-11-22: wiring audit produced (`docs/research/per-point-analysis-wiring.md`) — **not wired** end-to-end: no producer on any product path (`Batch::process()` is called only from `weft-orchestration` and two `weftdb` tests; `process_batches()` has zero call sites), ~~never persisted and every read path resets it~~ **superseded the same day: `analysis` IS
    persisted and read back** — `weftdb/src/types/database/inputs.rs:993` serialises the whole
    measurement vector into the processed-batches table and `outputs.rs:1721` deserialises it, so the
    surviving defect is that no product path *populates* it (retracted in #901; the `BatchCollection`
    naming in the same bullet is also wrong — the type is `Batches`, corrected in #904), no `weft-server` surface, and the `trend` half has no producer. Defects filed as #862/#863; the `ROADMAP.md` line stays unchecked (#362)
- **B-object** *(Phase 28 · absent)*
  - 2026-11-22: object-store audit produced (`docs/research/object-store-audit.md`) — **does not exist** anywhere in the codebase; every PhysicalType variant is numeric, every ingest path parses BigDecimal, the segment frame has no non-numeric column model, and the HTTP surface has no object/annotation route. The freeze (#238, Phase 18) blocks adding routes. Defer to post-1.0; the ROADMAP.md line stays unchecked (#363). Label corrected from Phase 4 to Phase 28 to match the live ROADMAP.md position.

  - 2026-11-22 correction: two claims in the entry above are retracted — `analysis` **is** persisted (`weftdb/src/types/database/inputs.rs:993` serialises `batch.measurements`; `outputs.rs:1721` reads it back into `Vec<BatchedMeasurement>`) and the producer **does** run on a live path (`weft-orchestration/src/pipeline.rs:747,849` call `build_processed_batch_queue`, `weft-orchestration/src/lib.rs:773`, which holds the `batch.process()` call at `lib.rs:795`). Surviving defects: `BatchCollection::process_batches()` dead and skipping `relative_analysis`, `let _ = batch.process();` swallowing transform errors, no `trend` producer, no `weft-server` surface. #862 re-titled to the verified defect; #892 filed for the absent production caller of the whole crate, and #893 for the raw-maxima fallback in `build_patterns_queue` (#862, #892, #893)
  - 2026-11-28: #893 fixed — the pattern fallback (`build_patterns_queue`) now calls `relative_from_vectors`, the same span-and-divide function used by `Batch::relative_analysis`. Pre-fix pattern rows need a re-extraction run; no automatic backfill. Details in `CHANGELOG.md` and `DECISIONS.md` entries under 2026-11-28. (#893, PR #908)
- **B-object** *(Phase 4 · absent)*
- **B-windows** *(Phase 9 · absent/partial)*
- **B-dedup** *(Phase 7 · partial)*
- **B-sim** *(Phase 9 · partial)*
- **B-precision** *(Phase 4/6 · partial)*
  - 2026-11-20: BigDecimal precision-boundary inventory produced (`docs/research/bigdecimal-inventory.md`) (#840)
- **B-resilience** *(Phase 4/7 · partial)*
- **B-conncache** *(Phase 4/7 · partial)*
  - 2026-11-22: cached-connection audit produced (`docs/research/cached-connection-audit.md`, PR #870, issue #369). Two cache layers are in place — the process-wide `CONNECTION_DATABASES` map (`weftdb/src/types/database/mod.rs:24`) with `close_idle_databases` (`mod.rs:122`), and the per-`Database` aspect cache (`mod.rs:143`). Remaining, filed as #871 (read-only cache for `rows_mode` opens, which must never share the MVCC-enabling cache), #872 (the idle sweep exists but is not called from the server loop) and #873 (no per-path `Database` singleton). Not taken by the loop: #871/#872 overlap the owner's `p12/fanctl-correlation-growth` lane, and #873 is a public-surface change while #238 is open.
- **B-msgpack** *(Phase 6 · absent)*
- **B-snapshot** *(Phase 3/9 · absent)*

## Control-plane engine: Turso/libSQL 0.6 adoption

Turso is migrated from 0.4 to 0.6 and then to 0.8.1 (2026-10-05), with the control-plane schemas moved to plain `INTEGER PRIMARY KEY` for MVCC. The 0.7 upgrade evaluation is settled. Online backups use `VACUUM INTO` with a concurrent-write-safe verify and a background daemon, and snapshot directories no longer accumulate empty `.db-log` and `.db-wal` sidecars. `Statement::n_change()` affected-row accounting is shipped for the aspect-metadata write and the seal's index write (Phase 3).

The backup cost was measured on 2026-09-23, and the diagnosis on record at the time turned out to be wrong; the corrected one is in the docs. Everything still listed below is control-plane-only by design: none of it turns Turso into the measurement backend.

- Lean on production MVCC concurrent writes for concurrent ingest + catalog updates under load *(Phase 7)*
- Encryption at rest (AEAD pager) for catalog/metadata/pipeline-state DBs *(Phase 8)*
- **Backup 7.4 residue (b) — incremental / WAL-streaming backup** beyond the full `VACUUM INTO`
- **Backup 7.4 residue (d) — whole-store backup manifest**
  *Closed 2026-11-05 (audit): shipped in D-S16 (#483) with hard-linked frames (`weftdb/src/types/backup.rs:412`).*
- **Backup cost residue (a) — the root cause is documented upstream, and it is per-call
- **Backup cost residue (b) — (i) MEASURED 2026-10-08: `synchronous=OFF` is NOT a material win.**
- **Backup cost residue (c) — DO NOT reach for Turso's experimental passive checkpoint.**
- **Backup 7.4 residue (b) is UPSTREAM-GATED, not an open design question (research 2026-09-23):**
- **Backup cost residue (d) — evaluate an `sqlite3_rsync`-style page-delta replica.**
- **Confirm the snapshot verifier does not depend on MVCC-broken pragmas.**
  - *Audit 2026-10-27: checked — `the_verifier_never_relies_on_pragmas_mvcc_reports_as_zero` (weftdb/src/types/backup.rs:1250) statically asserts no verifier code names `page_count`/`user_version`/`application_id`/`freelist_count` and behaviourally checks both `VerifyMode`s count real tables/rows on an MVCC source.*
- Triggers (`BEFORE/AFTER/INSTEAD OF` + `WHEN`)
- Dynamic auth tokens as closures
- `UPDATE … FROM`, aggregate `FILTER`, `INDEXED BY`, `NULLS FIRST/LAST`
- Evaluate (don't rush)

## Six-month execution plan

The bodies of these six lines were cut off in #99. The text below is restored from the version of the roadmap before that change.

- **Month 1 — Benchmark truth:** external-engine adapters (WeftDB + DuckDB minimum, then ClickHouse/InfluxDB 3/QuestDB/TimescaleDB); first cross-engine report (no aggressive claims); methodology + anti-Goodhart policy + hardware-reporting template + correctness rules published
  - Closed 2026-11-12. All of the adapters live in `weft-xbench/src` and were run in the pooled Phase 1 report (`bench/reports/phase1-pooled`, #508, 2026-11-02), which also includes IoTDB. The first cross-engine report is EVI-15 (`bench/reports/evi-15`). The methodology, hardware reporting and correctness rules are in `docs/methodology.md`, and the anti-Goodhart policy is in `HONESTY.md`.
- **Month 2 — Public API & observability:** OTel; Parquet bench output; cold/warm separation; GPU timing breakdown *(server, REST, ILP, Prometheus, p50/p95/p99 shipped)*
  - Closed 2026-11-12. `weft-server` exports OTel. Bench output goes to Parquet through `weft-bench/src/parquet_report.rs`. Cross-engine phases are marked `os-cold`, `restarted` or warm. The GPU benches (`gpu_economics`, `e2e_interpolation`) time device open and kernel compilation separately from the timed cells.
- **Months 3–4 — Hot-path optimization:** batch-ingest rewrite; minimized `BigDecimal` hot-loop use; typed-array interpolation streaming; nightly benchmark-regression CI. *Goal: establish whether storage or conversion is the dominant bottleneck.*
- **Months 4–5 — GPU flagship:** command batching; true async handles; CPU/GPU overlap; hardware auto-tuning; end-to-end interpolation benchmarks; CPU-only vs GPU cost/performance report; portability/determinism matrix. *Publish only if strong and reproducible.*
  - Closed 2026-11-12. Command batching (5.1) and async handles (5.2) were measured and dropped rather than built. The rest shipped:
    - CPU/GPU overlap: streamed interpolation (#585)
    - Hardware auto-tuning: startup calibration for `Backend::Auto`
    - End-to-end interpolation benchmarks: `weft-e2e-interp` (#586)
    - CPU vs GPU cost/performance report: `--gpu-economics` (#569)
    - Portability/determinism matrix: the conformance matrix (#573)
- **Month 5 — Compression v2 prototype:** scaled-int compression; f64 codec prototype; random-access blocks; model-based prototype; accuracy benchmarks
- **Month 6 — Commercial beta:** Docker image; API keys/TLS; backup/restore MVP; Python SDK; Grafana dashboard; benchmark report; customer-runnable Weft-Bench; design-partner onboarding docs. *Goal: a "WeftDB Performance Preview" for 3–5 partners.*

## Legal review

Three decisions are made and recorded: kdb+/KDB-X is excluded from every published benchmark unless KX consents in writing, WeftDB's own terms are `MIT OR Apache-2.0` with contributions by DCO sign-off or the CLA, and the flagged opt-in codecs stay off unless a build asks for them — with **no licence acknowledgement recorded anywhere**, which is the gap #386 exists to close. The counsel items are still open below.

- Review each competitor's benchmark-publication terms (kdb+ especially)
  - **Done 2026-11-15 as a terms inventory, not a legal opinion** — [docs/legal-review.md](legal-review.md)
    records what each vendor's terms say about publishing a benchmark, with a
    verification level stamped on every row (Read / Recorded / Inherited), and
    what WeftDB's own terms oblige us to do about reproducing our own published
    numbers. The premise it corrects: the free Kdb+ On Demand licence forbids
    running benchmarks *for publication* (§1.2) and publishing benchmark reports
    (§1.3) outright, so excluding kdb+ is a licence term and not a conservative
    reading of inherited claims. The commercial KDB On Demand clause binds *our
    customers* and never us, so it cannot be the source of an exclusion for our
    own runs. The KX Benchmarking Agreement page the roadmap notes cited is a 404;
    the consent instrument has to be found through KX sales before any kdb+
    number is published.
  - **Done 2026-11-15 as a draft policy** — [docs/benchmark-policy.md](benchmark-policy.md)
    states the rules in force for engineers: self-hosted open-source servers
    only, the replication set every published comparison must carry, the
    `NOT_IN_SCOPE` gate treated as a legal surface (changing an entry needs a
    citation with a fetch date in the same PR), kdb+ and AVEVA PI excluded until
    their vendors respond, and no competitor run under an evaluation or
    non-commercial licence without a recorded counsel sign-off. Marked **draft
    for counsel review**: it gives counsel something concrete to correct, and it
    settles none of the counsel items.
  - **Open with counsel:** the codec patents and licences (#386 and the ungated
    advisory codecs at `ROADMAP.md:138`), the missing `NOTICE` and
    third-party-terms file for the Elastic-licensed `aggs-for-timeseries` pin,
    DuckDB's trademark policy, a re-read of the live ClickHouse Acceptable Use
    Policy before the first public ClickHouse number, and the licence reason
    inside `NOT_IN_SCOPE` entry 5, which cites a `WILLINGNESS-TO-PAY.md` this
    repository does not contain.

## Immediate next actions

The decimal-versus-f64 gap was measured at about 43x rather than 2x, which set the course for the integer-native path: `weft_reduce::reduce_scaled` and the scaled partials, the `avg` division floor, per-bucket bookkeeping off the integer path, time-weighted averages on integers, exact percentiles by selection, and sketch improvements. All of it is wired into `SegmentStore::downsample_range`. The bench harness times the integer path too and runs the compression, point-lookup, range-fetch and downsample workloads on real corpora, and the storage generators were found to flatter, so they now carry realism knobs.

Around that, the read-path arc is done: streaming and batch point lookup (also at the API), closed-form and block-random-access timestamp search, and windowed range reads. The `weft-reduce` crate has mergeable DDSketch quantiles, cross-segment downsample at the store layer and the API (4.7x with concurrent segments), per-segment `.weftpart` partials with a hierarchy of materialised tiers, and size-targeted compaction with a fragmentation gate in the reconcile daemon. Test infrastructure is healthy: the flaky GPU tests, the rustc ICE and the link OOM were root-caused and fixed, `cargo test --workspace` completes (969 passed), and the BTC bulk-load test is runnable. The codec and reconciliation items from Phases 2 to 6 that were tracked here are summarised in those phases.

- **START HERE (filed 2026-11-11 for the next run).** The 2026-11-11 run stopped inside an hour, after three `weft-reduce` slices (the UDDSketch item below) because the host could not carry more: load average 90 to 120 on 16 cores, 4 to 5 GB of 124 GB available with a 76 GB model server resident, a `git status` that took over four minutes, and other sessions' `cargo` runs in flight. Builds ran inside `systemd-run --user --scope -p MemoryMax=6G` so an overrun would kill the build and nothing else; that worked and is worth keeping. `cargo test --workspace` was not run. Next, in order: (1) on a quiet host, the timing rerun filed under the UDDSketch item; (2) the real-filesystem ENOSPC test for #656, on top of the injectable space source once #694 merges; (3) "select on the mantissas when a partial is not merged" (#401), which is a pure speed item and needs the same quiet host. The two `weft-orchestration` test items below ("three unguarded … failures" and "Bound the seven slow … tests") are closed on GitHub (#402, #404) as not actionable as written; read those threads before picking either up.
- **README `## Status` is stale (noticed 2026-11-05, fixed 2026-11-10 by #682):** it said v0.2.1 (the release is 0.3.0) and lists tags and client SDKs as "Not started", but B-tags (TAG-5..TAG-11) and the Python, Rust and R clients have shipped. Owner-facing wording; EVI-22 rewrites the table at 1.0, but it is wrong today.
- **START HERE (rewritten 2026-11-11 for the next run).** The 2026-11-05 list below is kept as a record and is stale: every item it named has since been ticked, merged, or taken by the nightly routine loop. Check #125 and the open PRs for claims first. The unclaimed queue is: the dictionary occurrence footprint (`:485`), the memory-per-database-file RSS question (`:492`), the GPU-contention flake (`:456`), and the one measured figure still missing under the `float_roundtrip` entry (`:453`). Per-pipeline signal state (`:482`) is ticked below — it shipped in #673 and only the board forgot. The bounded-window detector entry (`:484`) is ticked below as merged by #692. The `weft-orchestration` slow-test items below it are now ticked, with why. `PAC-10` itself is ticked (#680); what is left is the owner item under it (`:322`), making the ghcr.io package public — that line needs a human, and a worker cannot even verify it: listing the org's packages answers `You need at least read:packages scope`. Builds: the shared `Cargo Target` lock was held for 30+ min by other projects' tests on 2026-11-05; the warm `/mnt/weftbench/target-ci` worked, and clippy needs `RUSTC_WRAPPER=` because the global nightly-threads wrapper breaks `clippy-driver`.
- **Two `weft-server` bit-exactness tests failed under `cargo test -p weft-server` (found and fixed 2026-11-05):** `interpolate::tests::ilp_values_feed_the_f64_path_unchanged` and `stored_interpolate::tests::a_multi_chunk_stream_is_the_library_result` were 1 ULP off because serde_json's default float parser is not correctly rounded, and only a whole-workspace build (where bigdecimal's `serde-json` feature turns on serde_json's `arbitrary_precision`) parsed correctly. The release workflow and the Docker image build `-p weft-server`, so the shipped binary read some client JSON floats 1 ULP off. Fixed by serde_json's `float_roundtrip` workspace-wide, pinned by `num::json_float_parse_tests`.
  - Measure what `float_roundtrip` costs the float parse itself: on 1,000,000 values of the compute routes' shape (magnitudes 1e-19..1e15, ryu-formatted, a 20.7 MB body), serde_json 1.0.151 release build pinned to one core of a Ryzen 9 7950X3D under load: 40.0–41.7 ns/value without the feature and 57.0–59.2 with it (≈ +17 ns, ≈ 1.42×, 8 runs each), against 175,103 → 0 values that failed to round-trip. The harness was a scratch crate; the correctness half is committed as `num::json_float_parse_tests::a_seeded_sample_of_json_floats_round_trips_exactly`.
  - What that costs a whole JSON compute or ingest request: a request-level benchmark (`weft-server/benches/json_body_cost.rs`) drives POST /api/v1/interpolate through the real axum router and reports p50/p95 + ns/value — the same metric at a different stack level. The number itself has **not been measured** yet: the A/B still has to complete on a hosted runner. Three dispatches of the first version died around the 11th minute with `The runner has received a shutdown signal` / exit 143 while still compiling, and the logs show why it could not make progress: the rust-cache restore took 0 s and its post step was skipped, so nothing was ever restored or saved (the action saves only on job success, and the job never succeeded), while `CARGO_BUILD_JOBS=2` doubled the wall time of that always-cold ~600-crate graph. `.github/workflows/float-roundtrip-ab.yml` now runs one arm per job on a matrix (`on`, `off`), keys the cache per arm with `save-always: true`, and leaves cargo's default job count alone, so a re-dispatch resumes warm. `values`/`reps` inputs are exported as `WEFT_JBC_VALUES`/`WEFT_JBC_REPS` — the bench reads its knobs from the environment, and the inputs did nothing before. Run it on demand via:

    ```
    gh workflow run float-roundtrip-ab.yml --repo basic-automation/weftdb --ref main \
      --field values=100000 --field reps=20
    ```

    Triggered only by `workflow_dispatch`. The parse-only figures are the cost statement, and were the only numbers on record until the arms below: 40.0–41.7 ns/value without the feature, 57.0–59.2 with it (≈ +17 ns, ≈ 1.42×, on a Ryzen 9 7950X3D).
  - Measured 2026-11-16 on that workflow, two dispatches at `values=20000 reps=20` (the generated body is 1,414,482 bytes, inside axum's 2 MB default request-body limit, so this bench cannot be widened to the 20.7 MB shape the parse figure used): run **43995374130** `on` p50 15.689 ms / p95 15.983 ms / 784.5 ns/value and `off` p50 16.273 ms / p95 16.508 ms / 813.6 ns/value; run **44003339510** `on` p50 13.660 ms / p95 14.213 ms / 683.0 ns/value and `off` p50 19.728 ms / p95 20.191 ms / 986.4 ns/value. Bench profile is `opt-level=3` with `lto=false`, `codegen-units=16`, not the shipped `[profile.bench]` (`lto = true`, `codegen-units = 1`), which a hosted runner does not finish compiling; both arms share it, so the arms are comparable. The smoke step's 8-value numbers (`8845.6` / `996.4` ns/value) are a path check, not a measurement.    **The whole-request arms do not resolve the cost.** The parse figure predicts an effect of about 20,000 x 17 ns = **0.34 ms** on a request of this size, while the arm-to-arm swing measured was 0.58 ms and 6.07 ms, and in both samples the `off` arm came out the *faster* one — the wrong sign for a feature that only adds work to the parse. So the spread is runner and allocator noise, and the honest answer to the roadmap line is that a whole JSON request does not show a `float_roundtrip` cost at the resolution CI can reach. Reaching better than that needs a self-hosted runner with a warm target directory, which the owner has not provided.
  - Run `cargo test -p weft-server` standalone in CI next to the workspace run (`features` job in `ci.yml`, `--lib`): the release binary is built per package, and feature unification across the workspace hid this bug from every workspace-wide test.
  - Also test `weftdb`'s lib standalone there: 570 passed in 132 s locally with `SKIP_SLOW_TESTS=1`, including the per-package compile.
- **Flaky under GPU contention:** `weft-bench` `gpu_memory::tests::the_pool_stays_bounded_and_stable_on_a_real_gpu` failed in the 2026-11-05 full suite (`stable: false`, one buffer created after round one while 14 GB of the GPU was in use by other work) and passed alone.
- **START HERE (filed 2026-10-11 for the next run).**
- **Research (2026-10-11) — the exact TWA is now a measurable differentiator.**
- **START HERE (filed 2026-10-09 for the next run).**
- **(2026-10-08 list.)** The 2026-10-08 run (PR `routine/dsp-2026-10-08`)
- **(2026-09-23 list; item 3 shipped 2026-10-08.)** The 2026-09-23 run closed both cheap backup
- **POSITIONING ALERT — WeftDB's precision wedge now has a direct competitor (research 2026-09-23).**
  - **NEXT — the remaining 6.3×:**
    - **DONE (2026-10-09, sub-items below) — the `avg` division was the biggest piece of `reduce_scaled`:**

      One idea, 19 digits per `u128` division, was tried and gave no win. What worked was a single `BigUint` multiply and one division per non-terminating average.

  - **NEXT — the sidecar build.**
  - *(original item)* **a `ScaledI64`-native reduction fast path in `weft-reduce`:**
- **DONE (2026-11-02) — External-engine adapter fairness — three concrete rules from the 2026 landscape** (#393): (a) QuestDB over QWP both ways; (b) each ASOF strategy run and published (`clickhouse-double-merge`, `questdb-double-linear`); (c) a precedent, no work
- **Adopt the TSM-Bench QUERY SPEC (not the repo) as Weft-Bench's external comparison workload.**
- **BENCHMARK HYGIENE — the synthetic ingest corpus flatters WeftDB, by a lot (measured 2026-07-23).**
  - Audit the other `weft-bench` workloads' generators for the same class of flattery (the shape
    - **NEXT — a representative storage generator, or real-corpus defaults.**
    - **FOUND (2026-10-09) — `sketch_p99`'s published ~2.6× speed-up over exact `p99` was the
      - **Research (2026-10-09) — a cheaper sketch index, if the sketch format is ever revised.**
      - **Positioning (2026-10-09) — exact percentiles are a differentiator against QuestDB.**
      - **NEXT — select on the mantissas when a partial is not merged.**
- **DONE (2026-11-20) — Audit the other `weft-bench` workloads' generators for the same class of flattery (#396, PR #834).**
  Generated corpus shapes for every generator were read from source and assessed against
  the same flattery classes identified in #395 (2-decimal scale, regular timestamps,
  FOR-friendly repetition, clean analytic signals).  The full write-up is at
  `docs/research/bench-generator-audit.md`.  10 generators were audited (plus the
  real-corpora entry points and size presets); 5 claims in `bench/claims.json` are
  flagged **suspect**, 1 claim (`sketch-claim-corrected`) was already corrected by #398,
  and the remaining claims are `unaffected` — 5 outright, plus the BTC arm of
  `interp-latency`, which splits — because they run on real data or a different code path.  **No claim was withdrawn in this PR** — the suspect verdicts await a
  coordinator decision, and #397 (a representative generator or real-corpus defaults)
  stays open.
- **The seven slow `weft-orchestration` tests are bounded, and the three failures #402 recorded have no subject left (closed 2026-11-11).** Two entries sat here, and `4de2c691` ("the roadmap is a phased checklist; the prose moves to basicautomation.io") cut both mid-sentence, which is why they read as open work: the second, "Re-measured 2026-10-09 — still unbounded", was the tail of the bound-the-seven-tests item, and the first was the note that three failures were hiding behind the `SKIP_SLOW_TESTS` guard.
  - The bound exists. Seven `timed out after 1200s (#404)` guards now sit in the harnesses — `test_api` (`weft-orchestration/src/lib.rs:1772`), `test_pipeline_api` (`:1983`), `test_api_precise` (`:2166`), `test_pipeline_api_precise` (`:2348`), `test_batch_processing` (`:2467`), `test_specific_process_batch` (`:2537`), `test_pipeline_api_with_fake_db` (`:2732`) — at 3x the 357 s in which all seven finished for real on a runner, with push and pull-request runs skipping them so the nightly schedule is what exercises them (`CHANGELOG.md:266`, #404 and #646).
  - #402 is closed as completed (2026-11-10) and recorded here as **closed on erasure, not on a fix**: `test_api_precise`, `test_pipeline_api_with_fake_db` and `test_pipeline_api_precise` exist on `main` only as runner names in `weft-orchestration/src/lib.rs`, the `Invalid time range: start time must be before end time` failure has no fix behind it, and the close-out's own words were "none can be identified — every CI run where the slow weft-orchestration tests actually execute shows all of them passing". The real defect that was fixed is the dictionary one: schema creation now runs in an exclusive transaction before the concurrent one opens, in `weftdb/src/types/database/inputs.rs:1426-1440`, which also restores the three dictionary tables the inline DDL omitted. If those test names turn up again, reopen #402 against the names rather than this entry — that is where the evidence lives.
- **`weft-orchestration`: per-pipeline signal state, not the global `SIGNALS_QUEUE` (filed 2026-11-06, from the fan-controller build).** `SIGNALS_QUEUE` is a process-wide static (`lib.rs:662`); `Pipeline::generate_signals` and `filter_signals_at` clone the whole queue into each pipeline (`pipeline.rs:964`, `:982`). With several sensor pipelines in one process, one sensor's signals reach another's probability queries. Fix: key the queue by aspect (or move it onto `Pipeline`), and add a two-pipeline isolation test. Check whether `create_signals` clears the queue; if not, even running the pipelines one at a time leaks.
  - Done by `929c34a3` [ORCH-SIG] Isolate prediction signals per aspect (#402) (#673): the queue is `static SIGNALS_QUEUE: LazyLock<Mutex<HashMap<AspectId, Signals>>>` (`weft-orchestration/src/lib.rs:667`) and `signals_for` copies out one aspect's queue (`:671`), so `Pipeline::generate_signals` and `filter_signals_at` (`weft-orchestration/src/pipeline.rs:964`, `:980`) pick up their own signals only. The requested two-pipeline isolation test is `signals_are_isolated_per_aspect`, which queues a signal for aspect A, then creates, filters and loads a pipeline over B and asserts A still holds exactly one. The item's last sub-question, whether `create_signals` clears the queue: it does not — it takes `queue.entry(*aspect_id).or_default()` (`lib.rs:1369`) and accumulates, which is the design rather than the leak the item feared, since it reads only unprocessed events and `filter_expired_signals` drains what has expired.
- **`weft-orchestration`: bounded-window threshold detectors (filed 2026-11-06, from the fan-controller build).** `detect_threshold_crossing_up` (`detectors.rs:504`), and probably its sibling detectors, analyse the aspect from its earliest to its latest measurement on every call, then collect and sort every point. For a 1 Hz daemon that runs for weeks, each tick costs O(history). Fix: an optional `since` start time (or an incremental cursor from the last evaluated point), so a live caller only scans new data. Add a test that the windowed and full-history runs find the same crossings in the window. *Closed 2026-11-11 (#692, `cfefb688`): eight `*_in_window` variants take `since: Option<DateTime<Utc>>` and bound the analysed range at its start while its end stays the aspect's latest measurement; `scan_range` turns a window that opens at or after the latest measurement into an empty scan instead of a reversed range; every family now has a test whose `since` falls inside its fixture, so an implementation that ignored `since` fails. What a window costs: it can only miss a feature, never invent one — `detect_drawdown` re-bases its running high on the window's first point, so a windowed decline is never larger than the full-history one.*
- **`weftdb` dictionaries: shrink the occurrence footprint without dropping any occurrence (filed 2026-11-06, after the Fan Control 112 GB incident).** Every occurrence must be kept, because the statistics need them all. No `max_patterns` or `max_occurrences` caps: if the dictionary needs a cap, it is under-constrained. The duplicate-on-every-run bug is **fixed 2026-11-07 (#612, 0.3.2)**: `Pipeline::import_windows` rewrites every id, so the old `if exists { continue }` test could not fire and each run re-inserted every occurrence. What remains: *Done in 0.3.3 (#699): `OccurrenceLog` keeps every occurrence losslessly at about 3 bytes each, in memory and on disk.*
  - **Lossless compact encoding.** Each `pattern_occurrences` row now repeats `pattern_id`, `aspect_id`, `resolution`, `size`, a JSON `database_info` and two timestamps. Store the per-dictionary constants once. Derive `end` from `start + size·resolution` and store it only when it differs. Store `start` as delta-of-delta varints, reusing the `weft-physical-type` timestamp codecs. Keep each pattern's occurrences in an append-only log on disk.
  - **Lean patterns in memory.** A pattern in RAM holds its shape, `count` and `first_seen`/`last_seen`. Occurrences are never loaded for matching; statistics and correlation read them as a stream. First check what `correlation.rs` needs from them.
  - **Restore on reload.** `load_dictionary` restores the stored patterns verbatim, with no re-matching through `import_pattern` and no occurrence load.
  - **Keep merging into every matching pattern**, as today. Any statistic should be computed per window, not by summing pattern counts.
  - **Learn the constraints when they are unset.** One shared radius λ, adjusted toward a target rate of new patterns. Each variability kind gets T_k = λ·(online median of that kind's nearest-neighbour distance). Steps and interpolation are learned together once, then frozen. `Steps.Enforced` defaults to true. Sum kinds are derived as N·avg. Percentile kinds are used only when |mean| ≫ noise. The packing number bounds the pattern count; warn if it keeps climbing.
  - **Tests:** replay the incident (1 window per minute) and check that `preamble.db` grows only linearly, at the compressed rate. Check that save then reload restores the dictionary exactly, and that there are zero duplicate occurrence rows.
- **`weftdb` memory per database file: RSS keeps climbing across many small stores (filed 2026-11-08, from the Fan Control daemon on 0.3.2).** The daemon's store holds 529 database files, and its RSS keeps rising after the dictionary-doubling fix. Measure before changing anything; two hypotheses: *Done in 0.3.3 (#699): idle store files close after `WEFT_DB_IDLE_CLOSE_SECS` and the heap is trimmed; 2.44 GB to 21 MB on a copy of that store.*
  - **Page cache.** `configure_database_for_mvcc` (`database/connection.rs:119`) sets `PRAGMA cache_size=-256000` (~256 MB). If Turso applies it per *database*, 529 files allow about 135 GB, filled as pages are touched and never evicted below that. But it runs on a throwaway connection, and the comment above it says per-connection pragmas set there change nothing, so it may not apply at all. Confirm how `turso_core` scopes `cache_size`.
  - **MVCC version store.** Every file opens in `journal_mode=experimental_mvcc`, which keeps row versions in memory until a checkpoint. Many files that are written often and checkpointed rarely would show the same slow climb.
  - **Fix direction:** a process-wide memory budget split across open databases, not a fixed size per file. A small default `cache_size` (a few MB) on every working connection, raised only for bulk loads. Close or idle out databases that are not in use. Checkpoint the MVCC store on a schedule. Also question why one aspect-heavy app needs 529 files (one per aspect × dictionary): consolidating them is the bigger lever.
  - **Test:** open N=500 stores, write to each at 1/min for a simulated day, and assert that RSS stays under a configured budget and does not grow with N × cache_size.
- **DONE (2026-11-10) — `weft-orchestration` is published, current at 0.3.2, verified through the crates.io sparse index (filed 2026-11-06).** `publish = false` would be a regression: it would withdraw a crate people already depend on. The remaining risk is the path/crates.io mixing hazard — two copies of `weftdb` in one binary, so the types do not unify — now documented in `weft-orchestration/README.md`: depend on **both** `weftdb` and `weft-orchestration` from crates.io, or vendor **both** by path, never one of each. `weft-physical-type`, `weft-reduce`, `weft-line-protocol` and `weft-arrow` sit at 0.3.0 while `weftdb`, `weft-arrow-store` and `weft-orchestration` are at 0.3.2; that lag is release hygiene, not a reason to unpublish.
- **Historical note — the LNK1102 research that produced the `[profile.test] debug = 1` fix:**
  - *Audit 2026-10-27: checked — this is a historical note and its fix shipped: `[profile.test] debug = 1` is at Cargo.toml:128.*
- **DONE (2026-11-13) — Guard the `#[serial]`-above-`#[test]` ordering (#726).** The keyed form is what
  the guard was missing: its regex was `#\[\s*serial\s*\]`, which matches only the plain attribute, so the
  28 `#[serial(key)]` sites — the ones that guard the process-global fault injectors — were outside it
  entirely. What the guard now enforces is "a `#[serial]` shares an attribute block with `#[test]` or
  `#[tokio::test]`", not "immediately above". `#[tokio::test]` re-emits the item's outer attributes before
  the `#[test]` it generates (`tokio-macros/src/entry.rs`), so `#[tokio::test]` + `#[serial(k)]` expands to
  `#[serial(k)]` + `#[test]` over a sync body and serialises through `local_serial_core`; `#[serial]` above
  `#[tokio::test]` serialises through `local_async_serial_core`. The old docstring's "silently loses the
  serialisation" was therefore wrong. The real silent failure is a `#[serial]` in a block with no test
  attribute at all — it compiles, passes, and runs concurrently — and that is what fails CI now. Scan of
  all 355 tracked `.rs` files: no violations, so no site needed moving.
- **DONE (2026-11-14) — ROB-22 Suspect-frame policy and background-decode crash-loop breaker (#720).**
  The slice adds three things. First, `SuspectFramePolicy` (`weftdb/src/types/quarantine.rs`): an enum
  with three variants (`Skip`, `Quarantine`, `Fail`), parsed from `WEFT_SUSPECT_FRAME_POLICY`, and a
  `decode_failure_action` function that applies the policy to a C5-classified failure — corrupt frames
  are always quarantined, suspect frames follow the policy. Second, a decode circuit breaker alongside
  the existing maintenance breaker: `SegmentStoreOptions::decode_breaker`, the
  `decode_breaker_state` map on `SegmentStore`, `decode_breaker_permits`,
  `decode_breaker_record`, and `decode_breaker_count_failure` methods on the maintain impl, plus
  `WEFT_DECODE_BREAKER_FAILURES` / `WEFT_DECODE_BREAKER_COOLDOWN_SECS` in the registry. Third, the
  env-var registration: `WEFT_DECODE_BREAKER_COOLDOWN_SECS`, `WEFT_DECODE_BREAKER_FAILURES`, and
  `WEFT_SUSPECT_FRAME_POLICY` are all registered in `weft-server/src/settings.rs` (in sorted position
  with PAC-5b strict validation), documented in `docs/config-schema.md` (forty-nine Tuning variables,
  112 total) and ticked in `ROADMAP.md:92`. The breaker methods replicate the maintenance breaker's
  tripping logic on a separate state map with its own threshold and cooldown, so decode failures on a
  damaged frame do not contaminate the sweep-level tripped-aspect list.
  What is **deliberately left out**: the integration of the decode breaker into the daemon sweep entry
  points and the interactive read path — those call sites are in `weft-server/src/*daemon*.rs` and the
  maintenance code path, and wiring them was the part the first worker stopped on. The policy type and
  breaker API are ready for those callers; which daemon loop checks `decode_breaker_permits` before
  decoding and calls `decode_breaker_record` after is the next slice's decision, and was too speculative
  to commit to without the daemon author's input.
- **NEXT — UDDSketch (uniform guarantee under collapse):**
  - The sketch itself, as a library type (2026-11-11): `weft_reduce::UddSketch` (`weft-reduce/src/uniform.rs`). Tests pin the uniform bound after collapse against an exact sort, the closed form of the bound, and exact merging under collapse.
  - A bench for the cost against `DdSketch` (2026-11-11): `cargo bench -p weft-reduce --bench sketch_collapse`, two seeded synthetic inputs of 100,000 samples at 1%. First figures, criterion medians on a Ryzen 9 7950X3D **while the host ran at a load average near 100**, so they are indicative and not a claim. `add`, random walk, no collapse at 2048 buckets: `DdSketch` 0.65 ms, `UddSketch` 0.44 ms (three runs each, within 1%); `UddSketch` took 1.83 ms in the one run before it had `DdSketch`'s last-bucket cache. `add`, eighteen decades at a 256-bucket budget, both collapsing: 6.7 to 9.6 ms against 6.2 to 7.0 ms over five runs, no clear difference. `merge` of 64 collapsed sketches: 0.67 to 0.75 ms against 78 to 101 µs. What the speed buys on that input: `UddSketch` collapsed four times and reports a 15.9% bound on every quantile, where `DdSketch` keeps 1% on the quantiles above its folded buckets and no bound below.
  - The accuracy each collapse costs on real data (2026-11-11; deterministic, so the host load does not touch it). Every BTC/USD one-minute close in `database/datasets/btc_1min.csv` (7,146,457 samples, 3.8 to 123,236, about 520 buckets wide at 1%), relative error against an exact sort at p1 / p50 / p99, printed by the same bench. 256 buckets: `DdSketch` 151× / 0.75% / 0.81%, `UddSketch` 3.7% / 0.17% / 2.2% (2 collapses, bound 4.0%). 64 buckets: 7,092× / 412% / 0.81% against 15.5% / 4.9% / 8.9% (4 collapses, bound 15.9%). 16 buckets: 18,525× / 1,236% / 0.81% against 13.3% / 50.8% / 47.1% (6 collapses, bound 56.5%). So `DdSketch` holds p99 at every budget and loses everything below its folded buckets; `UddSketch` is never unbounded and is worse at p99. For a p99-only reduction the lowest-bucket collapse is the better trade.
  - Repeat the timing figures on a quiet host with pinned cores before citing any of them.
  - **DONE (2026-11-14) — TimescaleDB's default percentile aggregate is a UDDSketch, so it is the like-for-like comparison.** `percentile_agg()` "calls `uddsketch` with 200 buckets and a maximum error rate of 0.001" (<https://www.tigerdata.com/docs/reference/toolkit/percentile-approximation/uddsketch/percentile_agg>); the `uddsketch()` page says "the true error may exceed this if too few buckets are provided for the data distribution" (<https://www.tigerdata.com/docs/reference/toolkit/percentile-approximation/uddsketch/uddsketch>); and `error()` returns the bound actually reached (<https://www.tigerdata.com/docs/reference/toolkit/percentile-approximation/uddsketch/error>). That page's own sample, `uddsketch(100, 0.001)` over 0..100, returns 0.007999832004199894, which is `tanh(8·atanh 0.001)` to the last digit: the closed form `UddSketch::relative_accuracy` uses, at three collapses. The full research document is at `docs/research/timescale-percentile.md` (#732). Two things to do with it: (a) when the TimescaleDB adapter lands (line "Add ClickHouse, InfluxDB 3, QuestDB, TimescaleDB adapters"), run its percentile at those defaults and record `error()` beside the timing, since comparing its speed against `sketch_p99` at 1% and 2048 buckets without the achieved error would flatter one side; (b) run `UddSketch::new(0.001, 200)` over the BTC closes in `sketch_collapse` and print the bound. By the closed form that corpus (about 5,190 buckets wide at 0.1%) needs five collapses and lands near 3.2%, against the 1% `sketch_p99` holds without collapsing; that figure is computed, not measured.
  - Decide whether the `sketch_p*` reductions take it. At `SKETCH_MAX_BINS` = 2048 a realistic column never collapses, so the two differ only on pathological ranges; switching changes the `.weftpart` sidecar bytes (postcard is not self-describing), so it needs a sidecar version step. Owner-gated, like the other default-codec changes.
- **DONE (2026-07-18) — materialize per-segment partials at seal time (the highest-value

  Per-segment `.weftpart` sidecars are written at seal time at a declared base resolution. `downsample_range` merges the sidecars instead of decoding whenever every requested reduction allows it, a fine base can be re-bucketed to a coarser resolution, and the sidecars stay consistent across segment rewrites.

- **NEXT — (3c) materialized tiers, remaining:**
- **Positioning — WeftDB's `.weftpart` sidecar IS the "incremental materialized view", and mergeable
- **NEXT — materialize the sidecar at a coarser DEFAULT + adopt sketches:**
- **NEXT — default target for the compaction daemon:**
- Add the **DuckDB** adapter
  - **Research (2026-10-09) — DuckDB has a native linear-interpolation arm:**
- Add ClickHouse, InfluxDB 3, QuestDB, TimescaleDB adapters
- Add end-to-end timing spans *(harness-level spans shipped; per-pipeline-stage spans = Phase 3 tracing item)*
- **NEXT — upstream FastLanes does NOT make the transposed layout its default either, and
- **DONE (2026-10-08) — Cross-check WeftDB's hand-rolled bit-plane decoder against the `fastlanes` crate (0.7.2,
  - **Residue — still 2.4–7× behind `fastlanes` (0.33 ms flat across widths).**
- **Track the FastLanes SPEC, not the CWI reference implementation.**
- **Next slice — evaluate Vortex as interchange + bench baseline (Phase 1/4):**
  - **GO on both counts, and the governance question is settled (research 2026-09-23):**
  - **Do NOT take a build dependency on `vortex-gpu`.**
- **Evaluate the FastLanes *File Format* (not just the layout) as a bench baseline + a
  - **It publishes a random-access target WeftDB can mirror exactly (research 2026-09-23):**
  - **Two honesty corrections from the same paper.**
- **Point-lookup positioning — WeftDB's block-random-access read is a genuine columnar mitigation
- **GPU-decode the `.weftseg` transposed layout rather than adopting a new format (Phase 5/6):**
- **Correlation-aware column compression as a post-B-tags codec direction (Phase 6):**
- **Cascade adopt-or-drop into the DEFAULT selector — owner-gated (headline change, as FOR/ALP):**
- **NEXT — checkpoint index adopt-or-drop into the DEFAULT policy — owner-gated (bytes/point
- **NEXT — a random-access-capable Gorilla/RLE would widen the checkpoint index's reach:**
- Publish a methodology document **before** any performance claim

## Panic audit (2026-11-14, P242, #242)

**Phase 14 item ticked.** Static-grep audit of every panic-capable construct in
`weft-server/src/` and `weftdb/src/` reachable from HTTP request handlers. Methodology:
searched for `unwrap`, `expect`, `panic!`, `unreachable!`, `todo!`, `assert!`, fallible
array indexing, `Mutex`/`RwLock` poisoning, and `SystemTime` arithmetic, then verified
each site's reachability and triggerability.

**Catch boundary:** `panic_catch::catch_panic` middleware wraps all request handlers
(lib.rs). Non-ingest panics → `ApiError::internal` (500). Ingest panics →
`map_ingest_panic` per-phase retry or 400/500. Control-plane writes aborted by ROB-2
hook before catch layer; daemon panics restart via `daemons.rs` supervisor.

**Result: 13 OK-safe, 1 unreachable, ~18 test-only, 0 NEEDS-FIX.**

**Cleared on review:** `weftdb/src/types/database/outputs.rs` in `analyze_point` was
first filed as NEEDS-FIX because `bail!("No measurements found for aspect")` was taken to
expand to `panic!()`. It is `anyhow::bail`, which expands to `return Err(anyhow!(…))`
(`anyhow-1.0.104/src/macros.rs:58`), and the function already returns
`anyhow::Result<Point>` — so an empty result set propagates an `Err` and the
`.last().unwrap()` at line 402 is guarded by that same early return. Issue #748, filed from
the mistaken premise, is closed as not-a-bug.

**Other production panics are safe by construction:**
- `hash[..8].try_into().unwrap()` — SHA-256 output guaranteed 32 bytes.
- `NonZeroUsize::new(10_000_000).expect(...)` — literal > 0.
- `permit.expect("the semaphore is never closed")` — accept loop semaphore never closed.
- All `unwrap_or_else(PoisonError::into_inner)` — converts poison to `Err`, no panic.
- All `SystemTime::now().duration_since(...)` — use `map_or(0)` or `?`, never bare unwrap.
- Array index `[0]` in `simplify_transformation` — guarded by early returns.
- `last().unwrap()` in compaction/simplification — guarded by `len() <= 2` early returns.

**Not audited** (out of scope): `compat/`, `weft-client/`, `weft-tui/`, `weft-bench/`,
`weft-xbench/`, `benches/` directories, `clients/`, test-only files.
## Host probe (run 2026-11-14 on DeepThought, before the worker starts)

```
$ unshare -Um true
exit=1
unshare: unshare failed: Operation not permitted
$ unshare -rm true
exit=1
unshare: unshare failed: Operation not permitted
$ df -h /tmp
/dev/nvme0n1p2  3.7T  2.8T  729G  80% /tmp
```

Conclusion for this host: **user and mount namespaces are unavailable** (`unshare -Um true` fails with
EPERM), so Strategy A (`mount -t tmpfs -o size=1m` inside a namespace) cannot run here and must skip
honestly with that reason printed. The figure the guard compares against is injectable through the
public `weftdb::DiskSpace` / `DiskGuard::admit` pair (`weftdb/src/types/disk_guard.rs:29`, `:138`), so
Strategy B pins the refusal without privileges. There is no `WEFT_DISK_USAGE_COMMAND` or any other
command/env seam for filesystem usage anywhere in this repository — the only operator knob is
`WEFT_DISK_RESERVE_BYTES`, and the library-side injectable figure is the `Option<DiskSpace>` argument
of `admit`.

## ROB-20 G5 — per-operation wall-clock budget for maintenance sweeps

Code: `weftdb/src/types/segment_store/maint.rs` — the `maintenance_deadline()` helper computes an
`Option<Instant>` once per sweep and each held path (`reconcile_overlaps_held`,
`squash_series_held`, `squash_aspect_to_target_rows_held`) checks it between components/groups;
the four store-wide sweep loops (`reconcile_all_over_threshold_with_cancel`,
`reconcile_all_hot_cold_with_cancel`, `squash_all_over_threshold_with_cancel`,
`squash_all_to_target_rows_with_cancel`, `squash_all_to_target_rows_if_fragmented_with_cancel`)
check it between aspects.

Test: `maintenance_budget_tests::a_maintenance_sweep_stops_at_its_time_budget_before_any_swap`
— sets `with_max_maintenance_op_seconds(0)` so the deadline is `Some(Instant::now())` and the
loop breaks before any swap. The converse (unset ⇒ proceeds) is covered by every existing sweep
test that completes normally without setting the env var.

Env var: `WEFT_MAINTENANCE_MAX_OP_SECONDS` (`Tier::Experimental`), parsed at
`SegmentStoreOptions::from_env()` in `segment_store.rs:538-539`. Unset = unbounded.

## Routine 2026-11-19 — Phase 12 wrapper reconcile, Turso re-check, handoff

**Wrapper reconcile.** The six empty wrapper lines at the top of Phase 12 in `ROADMAP.md` were removed: the four `START HERE` lines (2026-11-11 filed, 2026-11-11 rewritten, 2026-10-11, 2026-10-09) and the two dated routine lists (2026-10-08, 2026-09-23). They had no sub-items left. Each item their prose (under "Immediate next actions" above) still names was checked against `ROADMAP.md` before the delete:

- UDDSketch timing rerun on a quiet host: the open sub-item under **NEXT — UDDSketch** in Phase 25.
- Real-filesystem ENOSPC test for #656: ticked in Phase 12.
- Select on the mantissas when a partial is not merged (#401): the open item in Phase 25.
- Dictionary occurrence footprint: shipped in 0.3.3 (#699), as recorded above.
- The GPU-contention flake and the `float_roundtrip` whole-request figure: both ticked in Phase 12.
- Memory per database file (the RSS question filed 2026-11-08): no `ROADMAP.md` line. It stays as prose above, because the owner's `p12/fanctl-correlation-growth` lane is working on it now (per-row memory probe, connection reuse). No item was added, to avoid claiming it.

The matching empty bold headers in this file ("START HERE (filed 2026-10-11 …)", "(2026-10-08 list.)" and so on, under "Immediate next actions") are left as they are. They are a record, and this run did not change those lines.

**Research: Turso MVCC checkpoint fix, re-checked 2026-11-19.** All primary sources:

- [tursodatabase/turso#7480](https://github.com/tursodatabase/turso/issues/7480) is still **open**.
- The fix, [turso#9770](https://github.com/tursodatabase/turso/pull/9770), is still **unmerged**. A stale-bot warning on 2026-11-16 said it would close after 7 days without activity. The author rebased it onto current `main` on 2026-11-17, with the regression test moved to `tests/integration/mvcc/database.rs`. Turso's automated reviewer marked it "looks good to merge" on 2026-11-18, but no maintainer has approved it.
- [Releases](https://github.com/tursodatabase/turso/releases): stable is still **0.8.3** (2026-10-12). The newest prerelease is 0.8.4-pre.3 (2026-11-12), and its notes have no MVCC checkpoint or logical-log line. The workspace pins `turso = "0.8"` (resolved 0.8.1).
- Conclusion: nothing has changed for this repo. The non-Linux SIGKILL exclusion stands. Watch #9770 for a merge before the stale window closes again, and then for the first release that carries it.

**Handoff for the next run.** Phase 12's open items are all held: ROB-14 (the `p787` and `p810` lanes, active 2026-11-17; cut 2 merged in #805), TTL-PURGE and TTL-UNIT (#810, the `p799` worktree), and SEAL-* (#811–#819). The rest are owner-gated. In Phase 13, the TAG-12 fan-out arm is held by #809. TAG-12's TSBS half (`single-groupby-1-1-1` and `lastpoint` over the whole TSBS file tagged by `hostname`) still needs a quiet host. On 2026-11-19 the host had a load average of 36 and 9 GB of 124 GB available, with a 59 GB `strata` process resident.

## 2026-11-20 — OpenAPI breaking-change check wired (FRE-18a, #838)

The rc.1 wire-compatibility baseline was cut at `compat/openapi/baseline/weftdb.json`
(a byte-identical copy of the committed spec at the freeze cut).
`scripts/ci/check-openapi-breaking.py` compares the live committed spec against the
baseline and classifies every difference against the six rule families in
`docs/stability.md:27-40`. The check and its unit tests run in the `claims` CI job.
## Routine run (2026-11-17): 7.3/7.5 reconcile, TAG-12 multi-series crash cell, Turso and TSBS research

**Reconcile.** 7.3 and 7.5 were ticked from their parts, each pinned by a test re-run on `435553e` (47 passed); see DECISIONS 2026-11-17. The six empty routine wrappers at the top of Phase 12 were deleted; their prose stays above under *Immediate next actions*.

**TAG-12, the multi-series crash matrix.** Three new cells in `Failure::ALL` (now six), so `--crash-matrix`, `scripts/crash-matrix.sh` and `crash-matrix.yml` pick them up with no wiring. All three use three series `host=s0..s2` of one aspect, each storing corpus value + series number, so a row from the wrong series reads wrong. The checks are per series (`resolve_series` + `read_time_range_of`).
- `kill-ingest-tagged`: SIGKILL after a seeded number of acknowledged tagged ingests. Each series holds exactly its acknowledged rows (only the in-flight series may hold one batch more), then everything resumes to whole.
- `kill-compaction-tagged`: SIGKILL a seeded number of ms into compacting interleaved series. `fsck` is clean, every series is exact, and a rerun stays exact.
- `corrupt-segment-tagged`: one flipped byte. Served rows are right, losses are quarantined, and at most one series loses rows. Every observed run quarantined the flipped segment and lost 5 rows from one series only.
- Each cell fails a wrong-series mutant (`crash_matrix_tests` for the ingest cell; the real CLI for the other two).
- **Not measured:** the matrix's CI wall-clock. The tagged cells do about 3× the ingest work of their untagged twins, and `scripts/crash-matrix.sh` defaults to `--rows 100000 --reps 2 --seeds 3`. The first `crash-matrix.yml` run after merge is the measurement; if it runs long, lower `--rows` for the tagged cells instead of dropping them.
- **Runtime evidence:** this run's scratch dir `/mnt/deepmem/Development/weftdb-routine/runs/20261117-025714/` (logs `test-weft-bench-full-3.log`, `good-compaction.log`, `mutant-compaction.log`, `good-corrupt.log`, `mutant-corrupt.log`). The reopen times in those logs come from spinning disk on a box at load 24–33, so they are not a performance figure.

**Research: the non-Linux SIGKILL exclusion still stands.** [tursodatabase/turso#7480](https://github.com/tursodatabase/turso/issues/7480) (an MVCC checkpoint truncates the logical log before the WAL, and the store then refuses to open with `Corrupt("WAL has committed frames but logical log header is missing")`) is **open**, last updated 2026-11-13. A commenter confirmed that a plain SIGKILL during an ordinary `wal_checkpoint(TRUNCATE)` reaches the state. The candidate fix, [turso#9770](https://github.com/tursodatabase/turso/pull/9770) ("complete an interrupted TRUNCATE checkpoint when the log is empty"), is **open and unmerged** (updated 2026-11-16). A maintainer's interim advice is to open such databases in experimental passive-checkpoint mode ([turso#9749](https://github.com/tursodatabase/turso/issues/9749), also open). `crash_matrix_tests.rs` deliberately does not take that route. The [release list](https://github.com/tursodatabase/turso/releases) has v0.8.3 as latest stable and v0.8.4-pre.3 (2026-11-12) and v0.9.0-pre.2 as pre-releases; this workspace pins `turso` 0.8.1. Nothing here clears the exclusion. Re-check when #9770 merges and ships in a stable release.

**Research: what the TSBS half of TAG-12 has to run.** The [TSBS README](https://github.com/timescale/tsbs) (repo active, pushed 2026-11-16) defines the devops/cpu-only queries over the `hostname` tag: `single-groupby-{1,5}-{1,8}-{1,12}` (MAX of 1 or 5 metrics for 1 or 8 hosts, every 5 min, over 1 or 12 h), `double-groupby-{1,5,all}` (mean per host per hour over 24 h), `high-cpu-{1,all}`, `lastpoint` and `groupby-orderby-limit`. `weft-xbench --tsbs` keeps only `host_0`'s `usage_user` today, so the suite needs the whole file ingested tagged by `hostname`. That is now possible (TAG-11), and the `8`-host variants are the fan-out case.

**Next (tomorrow).** Every TAG-12 sub-item left needs either a quiet host or a spec:
1. TSBS `single-groupby-1-1-1` and `lastpoint` as the first two tag-grouped queries in `weft-xbench`, after ingesting the whole TSBS file tagged by `hostname`.
2. The fan-out benchmark. Both (1) and (2) are benchmarks, so they need a quiet host; this run's load average was 24–33 on 16 cores with the model server resident.
3. "Tagged fixtures and freeze docs" needs the owner to say what it means. The tagged frame golden already exists (`weft-physical-type/tests/golden/frame_v7_envelope_series_key.bin`); a tagged whole-store compat fixture beside `weftdb/tests/fixtures/pre_v2_store` is the likely reading.

**TSM-Bench query spec adoption (P394, 2026-11-20).** ROADMAP.md:246 ticked.
`docs/research/tsm-bench-query-spec.md` published: Q1–Q7 canonical SQL extracted from the
Khelifati et al. PVLDB 2023 paper; Garcia/Seltzer 2015 source unverifiable behind Cloudflare.
Gap analysis: Q5 (`--gap-fill`) is the only existing arm that explicitly identifies itself as a
TSM-Bench query; Q1 (`--range-fetch`) is the next closest; Q2/Q3/Q6/Q7 need new arms.
Staged adoption plan with five stages (Q5 formalization → Q1 adaptation → Q4 stored-data path
→ Q2/Q3/Q6/Q7 new arms → cross-engine gate). No cargo / no Rust files touched.
## FRE-18c (2026-11-21) — OpenAPI gate fixes

Issue #843: fixed requestBody.required deltas (P0), combinator descent for allOf/oneOf/anyOf (P1), non-tautological baseline control via gh api (P1), corrected declared gaps in docs/stability.md, declared top-level docs out of scope (P2). All changes are Python + docs + CI yml only; no Rust touched. PR #?? opened but not merged.

## 2026-11-21 — Row-TTL purge defects line ticked (#846)

`ROADMAP.md:90` was unchecked with all three sub-items (`#797`, `#798`, `#799`) already ticked
and a parenthetical claiming nothing on `main` calls `purge_expired`. Both halves were stale:
#797 and #798 closed through PR #810 (2026-11-19), #799 through PR #822 (`1de54350a`,
2026-11-20), and the daemon gate they blocked landed as PR #786 (`5572e6f`, merged
2026-11-19T22:19:23Z, issue #785). `reconcile_tick_purge_expired`
(`weft-server/src/reconcile_daemon.rs:409`) calls `store.purge_expired(now)` (`:412`) from the
daemon loop (`:552`), pinned by `purge_expired_drops_wholly_expired_frames_and_leaves_straddling_ones`
(`:917`). The line is now `[x]` and its parenthetical names those PRs and that call site.
`ROADMAP.md:94` (Legacy seal routing defects) stays open because SEAL-IDEM (#803) is unticked.

## 2026-11-22 — Four roadmap lines asserted gates that had already shipped (#849, #803)

A read-only audit of every unchecked `ROADMAP.md` line's prose against `origin/main` at `ecb0744`
(`roadmap-claim-findings.md`) found seven stale claims. Four lines are rewritten here rather than
ticked, because the work they describe is partly done and partly genuinely open: `:94` (the seal
routing defects *gated* the default in #768, which landed as PR #777 on 2026-11-17), `:98` (SEAL-IDEM
split: the CRC-32 collision half is issue #849, the caller-identity half deferred past 1.0), `:127`
(the fan-out arm landed as PR #809 — `weft-bench/src/fan_out.rs`, CLI wiring at
`weft-bench/src/main.rs:539` — but there is no ladder run, no `bench/claims.json` entry and no report),
and `:163` (the OpenAPI breaking-change checker shipped as PR #839 on 2026-11-20; what is left of
FRE-18 is the rc.1 freeze cut and the layout-2 baseline fixtures). `:83` (ROB-14) and `:137`
(Quotas and limits) are also stale but belong to the owner, so they are reported and left alone.

## 2026-11-22 — Python test wiring guard (#853, CI-GATES)

`ROADMAP.md` keeps no line for CI hygiene, so this note exists because the defect class does.
`ci.yml` discovers Python tests through narrow `-p` patterns (`:143`, `:155`), so a `test_*.py`
added to `scripts/ci` is invisible to CI until a step names it: the guard now proves every
`test_*.py` under `scripts/` and `tools/` is named directly or matched by a `unittest discover`
directory/pattern pair, and runs in the `claims` job. It was written against issue #853 after a
worker for this slice imported two unmerged files from PR #845's branch, which is how the gap
became visible: a missing step and a duplicated file look identical from a diff of one branch.
`OK: 13 test script(s) wired by 13 workflow(s)` against `main`.
## 2026-11-22 — Legacy ledger key digest widened from CRC-32 to 128 bits (#849, SEAL-HASH1) to 128-bit SHA-256 prefix (#849)
## 2026-11-22 — Legacy ledger key digest widened from CRC-32 to a 128-bit SHA-256 prefix (#849, SEAL-HASH1)

The key format changed from `legacy:{dataset_id}:{payload_crc:08x}:{n}` to
`legacy:{dataset_id}:{payload_digest (32 hex)}:{n}`. The change is migration-free because the lookup
is `(aspect, key)`; rows written under the old key are orphaned (no corruption, no layout bump).
A blind retry from a pre-change client re-writes instead of replaying, which on an append-only
store is the safer direction. `payload_crc` kept public and behaviourally unchanged.
`payload_digest` is a SHA-256 prefix truncated to 128 bits. SHA-2 was already a workspace
dependency (`sha2 = "0.10.9"`), used by `weft-bench`, `weft-client`, `weft-server`, `weft-xbench`.
## 2026-11-22 — Roadmap truth pass 3: three lines corrected, none ticked (#855, ROADMAP-TRUTH-3)

`ROADMAP.md:94` now says these defects *gated* the seal-backed default that #768 landed as
PR #777 on 2026-11-17, and that the group is closed except SEAL-IDEM. `:98` records the
#803 split: the collision half closed by #849 / PR #850 (squash `c3379fc`, 128-bit
`payload_digest` replacing CRC-32 in `legacy:{dataset_id}:{payload_digest}:{count}`), the
lost-write half open behind an after-1.0 API decision about a caller token in
`weftdb/src/types/database/inputs.rs:336,445,2454`. `:119` no longer claims "shipped" and
"[ ]" at once: EVI-16 (#277) and EVI-17 (#319) are closed and `HONESTY.md` is on main, so
only the owner narrative is outstanding and the box stays unchecked for that reason.
No box moved in this change.

## Routine 2026-11-21 — xbench lock, TSBS reference queries, Turso #9770

**Fixed: the nightly cross-engine smoke was red on `main`.** Every scheduled `xbench-smoke.yml` run from 2026-11-17 to 2026-11-20 failed in about 90 s at `cargo build --locked --manifest-path weft-xbench/Cargo.toml`: `weft-xbench/Cargo.lock` never recorded `tempfile`, which `weft-bench` depends on. `scripts/xbench/check-lock.py` compares only the packages the two locks share, so the per-push `xbench-lock` job stayed green. The lock gained the one line, and that job now also runs `cargo metadata --locked` against `weft-xbench` (exit 101 on main's lock, 0 on the fixed one). `cargo clippy --all-targets` for `weft-xbench` was also failing on main, on an `Option::map` with a unit closure in a `render.rs` test, and that is fixed too.

**TAG-12, the TSBS half: answers before timings.** `weft-xbench/src/tsbs.rs` reads every host's ten `cpu` fields (`load_cpu`) and answers the six `single-groupby-*` variants and `lastpoint` in process (`TsbsCpu`, `TsbsQuery`). `weft-xbench/src/weft.rs` `TsbsWeft` stores the same data tagged by `hostname` and answers both query types from the store, and a test pins its answers equal to the reference over 10 hosts × 720 readings. Nothing is timed and no number exists. See DECISIONS 2026-11-21 for why the buckets are one minute.

**Research.**
- TSBS (repo head `c08b6b9`, 2026-11-17). Read: `cmd/tsbs_generate_queries/main.go`, which registers the six `single-groupby` variants; `uses/devops/common.go` (`cpuMetrics`, in order); and the `GroupByTime`/`LastPointPerHost` generators in `databases/{timescaledb,clickhouse,influx,questdb}/devops.go`. All four bucket `single-groupby` by one minute (`time_bucket('60 seconds')`, `toStartOfMinute`, `group by time(1m)`, `SAMPLE BY 1m`). `lastpoint` is the last row per host in every one: QuestDB `latest by hostname`, InfluxDB `group by "hostname" order by time desc limit 1`. The README's "every 5 mins" is [timescale/tsbs#214](https://github.com/timescale/tsbs/issues/214) (open since 2022-11-23, no comments). Sources: https://github.com/timescale/tsbs/blob/master/cmd/tsbs_generate_queries/databases/timescaledb/devops.go, https://github.com/timescale/tsbs/blob/master/cmd/tsbs_generate_queries/main.go, https://github.com/timescale/tsbs/issues/214.
- Turso: [tursodatabase/turso#9770](https://github.com/tursodatabase/turso/pull/9770) ("complete an interrupted TRUNCATE checkpoint when the log is empty") **merged 2026-11-19**, and [#7480](https://github.com/tursodatabase/turso/issues/7480) is **closed**. The fix is in `v0.9.0-pre.6` (2026-11-20; the compare API reports the tag 110 commits ahead of the merge commit), but **not** in the new stable [`v0.8.4`](https://github.com/tursodatabase/turso/releases/tag/v0.8.4) (2026-11-20). That tag diverged from `main` before the merge, and its 36 commits carry two other MVCC logical-log fixes ("keep late commits in the logical log on passive-flag TRUNCATE", "publish upgraded logical-log header only after its write succeeds") but not #9770. This workspace pins `turso` 0.8.1. So the non-Linux SIGKILL exclusion in the crash matrix stands until a stable release with #9770 ships, or until the owner chooses to move to 0.9.x. A 0.8.1 → 0.8.4 bump is the owner's decision; the two logical-log fixes above are the case for it.

**Next (tomorrow).**
1. A timed TSBS-query phase in `weft-xbench` (`--tsbs-queries`?): load the file into `TsbsWeft`, time each query over generated hosts and windows, and gate each answer against `TsbsCpu`. This needs the report schema to carry a per-query result, so it is about one run. Publish timings only from a quiet host.
2. `lastpoint` on WeftDB reads each series whole. A latest-row read (one segment, the last row) is the fast path, and it is worth checking whether `SegmentStore` already has one before adding one.
3. Phase 12's **Row-TTL purge defects** parent has all three sub-items ticked and #785's daemon call site shipped (#786). It can be ticked by whoever next edits Phase 12; this run did not touch Phase 12.


## Routine 2026-11-23 — timed TSBS query phase, xbench lock still stale on main

**Stacked on #842.** `routine/weftdb-2026-11-21` (PR #842) is still open, and today's slice builds on its `TsbsCpu`/`TsbsWeft`, so this branch merges it. Merge #842 first; this PR's diff then shrinks to its own commits.

**TAG-12: `weft-xbench --tsbs FILE --tsbs-queries`.** The phase loads the whole file into a `TsbsWeft` store (one aspect per metric, one series per `hostname`). For each of the six `single-groupby-*` variants and `lastpoint`, it draws `--reps + 1` seeded instances, answers the first untimed and times the rest. Each timed answer is compared with `TsbsCpu` outside the timed span. Results go into report schema v9's top-level `tsbs_queries` and a "TSBS queries" table that compares no engines. The choices (instance draw, burn-in of one, whole file, `combine` refusing) are in `DECISIONS.md` 2026-11-23.

**Runtime check (2026-11-23, not a benchmark).** A debug build was run as `weft-xbench --scales tiny --reps 5 --load-reps 1 --tsbs /mnt/weftbench/tsbs/cpu-only.lp --tsbs-queries`, with `TMPDIR` in the run's scratch dir. It loaded the whole reference file: 10 hosts and 604,810 readings. All seven query types passed their gate on all 5 instances, with 0 mismatches. The 12-hour variants returned about 720 one-minute rows per instance, and `lastpoint` returned 10 rows per instance. The run exited 0 and wrote a v9 `xbench.json` plus `report.md`/`report.html`, and its temporary stores were removed. The evidence is in `/mnt/deepmem/Development/weftdb-routine/runs/20261123-025729/` (`xbench-tsbs.log`, `xbench-tsbs/`). The host's load average was 10–17 with about 16 GB available, and the build was unoptimised, so **no timing from this run is quoted anywhere**. The one directional observation is that `lastpoint` was by far the slowest query in that run. That is consistent with it reading every series whole, and item 2 below exists to measure it properly.

**Also found: the nightly cross-engine smoke is still red on `main`.** `gh run list --workflow xbench-smoke.yml` shows the scheduled runs failing on 2026-11-19, -20, -21 and -22. #842 adds the missing `tempfile` line and a `cargo metadata --locked` check. A second stale entry came in after #842 was opened: `weftdb` gained `sha2` in #849 (`c3379fc`), and `weft-xbench/Cargo.lock` never recorded it. This branch's lock has both. Merging #842 alone would still leave `cargo build --locked` for `weft-xbench` failing on the `sha2` line.

**Research.**
- TSBS (`master`, read 2026-11-23). [`internal/utils/time_interval.go`](https://github.com/timescale/tsbs/blob/master/internal/utils/time_interval.go): `RandWindow` draws a start uniform in `[start, end − window)` at nanosecond granularity, sets `end = start + window`, and refuses a window not shorter than the interval. [`cmd/tsbs_generate_queries/uses/devops/common.go`](https://github.com/timescale/tsbs/blob/master/cmd/tsbs_generate_queries/uses/devops/common.go): `getRandomHosts` takes a random subset of distinct hosts with `GetRandomSubsetPerm` and refuses more hosts than `--scale`. [`pkg/query/benchmarker.go`](https://github.com/timescale/tsbs/blob/master/pkg/query/benchmarker.go): `tsbs_run_queries` defaults to `--burn-in 0`, `--workers 1` and `--prewarm-queries false`, so each generated query runs once. With `--prewarm-queries` each query runs twice in a row and the second run is reported as "warm". [`cmd/tsbs_generate_queries/databases/timescaledb/devops.go`](https://github.com/timescale/tsbs/blob/master/cmd/tsbs_generate_queries/databases/timescaledb/devops.go): `LastPointPerHost` is a `LATERAL (… ORDER BY time DESC LIMIT 1)` per tag set when tags are in their own table, otherwise `SELECT DISTINCT ON (hostname) * FROM cpu ORDER BY hostname, time DESC`. That is a latest-row read, which `SegmentStore` does not have.
- Turso releases (`gh api repos/tursodatabase/turso/releases`): nothing new since the 2026-11-21 notes. The latest are still `v0.8.4` (stable, 2026-11-20) and `v0.9.0-pre.6` (2026-11-20). The 2026-11-21 conclusion stands: the #7480 fix is only in the 0.9 pre-releases.

**Next (tomorrow).**
1. Run `--tsbs-queries` in a release build over `/mnt/weftbench/tsbs/cpu-only.lp` on a quiet host (`--reps 100` or more), and publish it as a report artifact. Only then can a TSBS timing be quoted.
2. A per-series latest-row read in `SegmentStore` for `lastpoint`. First measure today's full-range `lastpoint` against a prototype that reads only the series' last segment.
3. The other engines' TSBS SQL (TimescaleDB first, since the generator SQL is already read), each checked against `TsbsCpu`.

## Routine 2026-11-25 — a per-series latest-row read for TSBS `lastpoint` (TAG-12, #341)

**The read.** `SegmentStore::read_latest_of(aspect, series)` (and `read_latest` for series 0) asks the index for the series' greatest `max_ts` (`SegmentIndexStore::series_latest_ts`, one `SELECT MAX(max_ts)`), then runs the ordinary `read_time_range_of` over `[latest, latest]`. That prunes to the segments holding that instant, decodes only its window and resolves them newer-wins, so the answer is the whole-series read's last row by construction, a newer null included. If the instant reads empty (a suspect frame skipped under `WEFT_SUSPECT_FRAME_POLICY=skip`, or a concurrent purge or merge), it reads the whole series instead. `weft-xbench`'s `TsbsWeft::lastpoint` now calls it.

**The first cut was wider.** It read `[MAX(min_ts), i64::MAX]`, the tail from the start of the latest-starting segment. That is also correct, but on a one-segment series it decodes everything, and the bench showed no gain there. The `[max_ts, max_ts]` window gains at every split.

**Tests.** `weftdb/src/types/segment_store/latest_read_tests.rs` has six cases, each checked against the whole-series read: empty and unknown series, eight sequential segments, a later seal at the latest instant, a newer null at it, an older segment reaching past a later seal, and tagged series answered independently. A mutant that decodes only the newest-sealed segment fails the older-segment case. The fallback is not exercised by a test: no case corrupts the latest frame under the skip policy.

**Bench (not a claim).** `weftdb/benches/latest_read.rs` compares the read with today's whole-series read over 200,000 rows sealed as 1, 8 and 64 segments. On this run's host (load average 12–14, other lanes building) the latest read was faster at every split. A loaded host's figures are noise, so none is published here (the routine's rule; `docs/benchmark-policy.md` governs what a published figure must carry). The logs stay in the run's scratch dir. The quiet-host run is a ROADMAP sub-item.

**Research: how two engines in the competitive set answer "latest row per key".**
- QuestDB, [`LATEST ON … PARTITION BY`](https://questdb.com/docs/query/sql/latest-on/) (read 2026-11-25): with one `SYMBOL` partition column the scan stops once every distinct symbol has its latest row. With several `SYMBOL` columns it stops only after every possible combination is found, which often means the whole table. With any non-`SYMBOL` column it scans the table, or the `WHERE` time range, and the page warns this slows at hundreds of millions of rows. WeftDB's per-series read is the single-key case: the catalog knows the series up front, and each answer costs one index query plus the segments at the series' end.
- InfluxDB 3 Core, [Last Value Cache](https://docs.influxdata.com/influxdb3/core/admin/last-value-cache/) (read 2026-11-25): an explicitly created in-memory cache of the last N values per key-column combination, filled from history when it is created and queried through the `last_cache()` SQL function (not InfluxQL). Rows are key cardinality × N, and the page warns against high-cardinality keys. It is flushed when the server stops, and the page contradicts itself on whether a restart reloads it. WeftDB needs no cache for `lastpoint`: the index already holds each segment's `max_ts`. A resident cache would be a separate decision with its own memory budget (ROB-14), and nothing here argues for one yet.

**Five more TSBS query types.** The run went on to `cpu-max-all-1`/`-8`, `high-cpu-1`/`-all` and `groupby-orderby-limit`. Each definition was read from TSBS `master`'s TimescaleDB generator ([`databases/timescaledb/devops.go`](https://github.com/timescale/tsbs/blob/master/cmd/tsbs_generate_queries/databases/timescaledb/devops.go), [`uses/devops/common.go`](https://github.com/timescale/tsbs/blob/master/cmd/tsbs_generate_queries/uses/devops/common.go), [`main.go`](https://github.com/timescale/tsbs/blob/master/cmd/tsbs_generate_queries/main.go)):
- `MaxAllCPU`: `max()` of all ten fields per `time_bucket('3600 seconds')`, `hostname IN (…)`, `time >= start AND time < end`, `ORDER BY hour`. The window is `MaxAllDuration`, 8 h, except `cpu-max-all-32-24`, which `main.go` registers with 24 h. Its label still says 8 h.
- `HighCPUForHosts`: `SELECT * … WHERE usage_user > 90.0` over `HighCPUDuration` (12 h), with no `ORDER BY` and no `LIMIT`. `high-cpu-all` omits the host filter.
- `GroupByOrderByLimit`: `max(usage_user)` per minute, `WHERE time < end` only, `ORDER BY minute DESC LIMIT 5`. The end is `MustRandWindow(time.Hour).End()`.
- `GroupByTimeAndPrimaryTag` (`double-groupby-1`/`-5`/`-all`): `avg()` per hour and host over 12 h. Its doc comment says "a day", but the code draws 12 h.

A debug `--tsbs-queries --reps 5` run over the reference file passed all twelve queries on every instance (load average 27–48, so no timing is quoted). Evidence: `/mnt/deepmem/Development/weftdb-routine/runs/20261125-025723/xbench-tsbs-4/`.

**Next (tomorrow).**
1. On a quiet host: `cargo bench -p weftdb --bench latest_read`, then the release-build `--tsbs-queries` run over `/mnt/weftbench/tsbs/cpu-only.lp` (now twelve queries). Both are ROADMAP sub-items.
2. `double-groupby-*`: decide how a mean is compared (an exact rational `sum / count` on both sides, or the store's `avg` against a stated tolerance) before adding it.
3. The other engines' TSBS SQL, TimescaleDB first, each checked against `TsbsCpu`.

## 2026-12-03 — Routine: QuestDB answers TSBS's own queries (TAG-12, #341)

**What landed.** `weft-xbench --tsbs-queries --questdb ADDR` loads the TSBS file over QWP into the table TSBS's QuestDB loader ends up with, and asks it the SQL from TSBS's QuestDB generator. That SQL was read from TSBS `master` (`c08b6b9`): [`databases/questdb/devops.go`](https://github.com/timescale/tsbs/blob/master/cmd/tsbs_generate_queries/databases/questdb/devops.go), [`databases/questdb/common.go`](https://github.com/timescale/tsbs/blob/master/cmd/tsbs_generate_queries/databases/questdb/common.go), [`internal/utils/time_interval.go`](https://github.com/timescale/tsbs/blob/master/internal/utils/time_interval.go) (`StartString` is `time.RFC3339`, so whole seconds), [`cmd/tsbs_load_questdb/creator.go`](https://github.com/timescale/tsbs/blob/master/cmd/tsbs_load_questdb/creator.go) and [`process.go`](https://github.com/timescale/tsbs/blob/master/cmd/tsbs_load_questdb/process.go) (no `CREATE TABLE`, raw ILP over TCP), and [`pkg/targets/questdb/serializer.go`](https://github.com/timescale/tsbs/blob/master/pkg/targets/questdb/serializer.go) (integer fields keep their `i` suffix, so ILP creates `LONG` columns). The choices are in `DECISIONS.md` 2026-12-03. A new `TsbsArm::reference` hook gates each arm against the question its own SQL asks. It defaults to the shared reference, so the other three arms are unchanged.

**Probed on QuestDB 10.1.0** (the digest `xbench-smoke.yml` pins), against a throwaway table:
- TSBS's `double-groupby` (`SAMPLE BY 1h GROUP BY timestamp, hostname`) is refused with "SELECT query must not contain both GROUP BY and SAMPLE BY". The same query without the `GROUP BY` returns one row per hour and host, so the arm drops that line.
- `cpu-max-all`'s `hour(timestamp) AS hour` comes back as an `INT` hour of the day, one row per bucket.
- `groupby-orderby-limit` returns the five earliest one-minute buckets, oldest first.
- `latest by hostname` (the pre-6.2 syntax) still runs.
- `SAMPLE BY 1m` buckets are calendar-aligned (a reading at 00:59:50 lands in the 00:59:00 bucket).

**Runtime check (not a benchmark).** The debug build ran as `weft-xbench --scales tiny --reps 5 --load-reps 1 --tsbs /mnt/weftbench/tsbs/cpu-only.lp --tsbs-queries --questdb 127.0.0.1:<port>`, against a throwaway `questdb/questdb` 10.1.0 container (commit mode sync, telemetry off, loopback port) and with `TMPDIR` in the run's scratch dir. It exited 0 after 15 min 50 s. `weftdb-store` and `questdb` each answered all fifteen query types on the same 5 instances each, over 10 hosts and 604,810 readings, with 0 mismatches. The row totals were 31,401 and 31,402. The one extra row is the whole-second floor, as with ClickHouse: `single-groupby-1-1-1` returned 303 rows against 302. `cpu-max-all-32-24` was skipped with TSBS's reason. The server kept no table afterwards. The evidence is in `/mnt/deepmem/Development/weftdb-routine/runs/20261203-025745/` (`xbench-tsbs-qdb.log`, `xbench-tsbs-qdb/xbench.json`, schema v9, and `xbench-tsbs-qdb-rerender/report.md`, rendered by the final build, with the † rows). The load average was 39–54 and the build was unoptimised, so **no timing is quoted** and no arm is compared with another.

**Research: two QuestDB behaviours the arm relies on** (read 2026-12-03).
- QuestDB's [`SAMPLE BY` reference](https://questdb.com/docs/query/sql/sample-by/) documents calendar alignment as the default. It also says that `cairo.sql.sampleby.default.alignment.calendar=false` in `server.conf` makes first-observation alignment the default. Under that setting the `single-groupby`, `double-groupby` and `cpu-max-all` buckets would no longer be epoch-aligned and the gate would fail them, which is the right outcome. The reference host and CI run the default.
- QuestDB's [`LATEST ON` reference](https://questdb.com/docs/query/sql/latest-on/) documents only `LATEST ON ts PARTITION BY col`, and the 6.2 [release note](https://questdb.com/blog/2022/01/27/release-sql-jit-compiler/) introduced that form without removing `LATEST BY`. Nothing read says `LATEST BY` is deprecated, and 10.1.0 runs it. If a future QuestDB drops it, TSBS's `lastpoint` for QuestDB stops running, and the live test will show it.

**Also landed.** `weft-xbench`'s `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --lib` now passes. `origin/main` had five links to private items, not the three the 2026-12-01 note counted.

**Next (tomorrow).**
1. On a quiet host: `cargo bench -p weftdb --bench latest_read`, then a release-build `--tsbs-queries --timescale --clickhouse --questdb` run over `/mnt/weftbench/tsbs/cpu-only.lp`, published as a report artifact only if the host is quiet. This is the remaining TAG-12 TSBS sub-item. Do not compare QuestDB's † rows with the other arms'.
2. "Tagged fixtures and freeze docs" (TAG-12's last sub-item) has no definition on the roadmap line. Read `DECISIONS.md` and the TAG-12 issue for its scope before starting it.

## 2026-12-01 — Routine: TimescaleDB and ClickHouse answer TSBS's own queries (TAG-12, #341)

**What landed.** `weft-xbench --tsbs-queries --timescale URL` now loads the TSBS file into TimescaleDB in TSBS's own loader layout and asks it the SQL TSBS's TimescaleDB generator writes, on the same seeded instances WeftDB answers. The results are reported as the `timescaledb` arm of `tsbs_queries`. The layout and the SQL were read from TSBS `master` (`c08b6b9`): [`databases/timescaledb/devops.go`](https://github.com/timescale/tsbs/blob/master/cmd/tsbs_generate_queries/databases/timescaledb/devops.go), [`databases/timescaledb/common.go`](https://github.com/timescale/tsbs/blob/master/cmd/tsbs_generate_queries/databases/timescaledb/common.go) (`goTimeFmt`), [`pkg/query/config/config.go`](https://github.com/timescale/tsbs/blob/master/pkg/query/config/config.go) (`--timescale-use-tags` and `--timescale-use-time-bucket` both default true), and [`pkg/targets/timescaledb/creator.go`](https://github.com/timescale/tsbs/blob/master/pkg/targets/timescaledb/creator.go) with [`implemented_target.go`](https://github.com/timescale/tsbs/blob/master/pkg/targets/timescaledb/implemented_target.go) (12-hour chunks, `create_default_indexes=>FALSE`, a `(tags_id, time DESC)` and a `(time DESC)` index, `--field-index-count 0`). The judgement calls are in `DECISIONS.md` 2026-12-01: `sum` and `count(*)` beside `double-groupby`'s `avg`, row order imposed in the client where TSBS's is collation-dependent or absent, and `ANALYZE` after the load.

**Research: why a float `avg` can be checked bit for bit here.** PostgreSQL 17's [`float.c`](https://github.com/postgres/postgres/blob/REL_17_STABLE/src/backend/utils/adt/float.c) (read 2026-12-01): `float8_accum` keeps `N`, `Sx` and `Sxx` and adds each value to `Sx` plainly (`Sx += newval`; Youngs-Cramer changes only `Sxx`), `float8_combine` adds partial `Sx` values for parallel plans, and `float8_avg` returns `Sx / N`. With TSBS's integer values and sums far below 2^53, every `Sx` is exact whatever the order, so `avg` is exactly one rounded `f64` division of the exact sum. The decoder requires that and stops the run if it is false.

**Runtime check (not a benchmark).** A throwaway `timescale/timescaledb:2.31.0-pg17` container (PostgreSQL 17.11, telemetry off, loopback port, a generated password in the run's scratch dir) served both the crate's live test and a CLI run. The debug build ran as `weft-xbench --scales tiny --reps 5 --load-reps 1 --tsbs /mnt/weftbench/tsbs/cpu-only.lp --tsbs-queries --timescale <url>`, with `TMPDIR` in the run's scratch dir, and exited 0 after 8 min 8 s. Both arms answered all fifteen query types on the same 5 instances each, over 10 hosts and 604,810 readings, with 0 mismatches. Their row counts agree on every type (for example `high-cpu-all` 19,250 rows and `double-groupby-all` 650 rows across the five instances). `cpu-max-all-32-24` was skipped with TSBS's reason, because the file holds 10 hosts. No `weft_xbench%` schema was left on the server afterwards. The evidence is in `/mnt/deepmem/Development/weftdb-routine/runs/20261201-025705/` (`xbench-tsbs-ts.log`, `xbench-tsbs-ts/xbench.json`, schema v9, and `report.md`). The load average was 8–14 and the build was unoptimised, so **no timing from this run is quoted anywhere**, and the two arms are not compared.

**Second increment: ClickHouse.** `--tsbs-queries --clickhouse URL` does the same with TSBS's ClickHouse generator ([`databases/clickhouse/devops.go`](https://github.com/timescale/tsbs/blob/master/cmd/tsbs_generate_queries/databases/clickhouse/devops.go)) and loader layout ([`pkg/targets/clickhouse/creator.go`](https://github.com/timescale/tsbs/blob/master/pkg/targets/clickhouse/creator.go), [`processor.go`](https://github.com/timescale/tsbs/blob/master/pkg/targets/clickhouse/processor.go)). The details are in `DECISIONS.md` 2026-12-01, and three of them are new:
- **TSBS writes ClickHouse instants at whole seconds** (`clickhouseTimeStringFormat = "2006-01-02 15:04:05"`), so ClickHouse is asked a window with both ends floored. The reference answers that floored window (`TsbsArm::asked`). In the run below this shows up as one extra row: ClickHouse's `single-groupby-1-1-1` returned 303 rows where the nanosecond window gives 302, and its gate passed against the floored window.
- **TSBS's `ANY INNER JOIN` no longer means what TSBS assumes.** ClickHouse's [`any_join_distinct_right_table_keys`](https://clickhouse.com/docs/reference/settings/session-settings/other#any_join_distinct_right_table_keys) entry (read 2026-12-01) documents the default `0` as returning one row per key from both tables, and the legacy `1` as keeping every left row. Under the default, `double-groupby-1` returned 9 rows (one per host) instead of every hour of every host. This is already upstream as [timescale/tsbs#278](https://github.com/timescale/tsbs/issues/278), open since 2025-05-21. The arm runs TSBS's SQL unchanged with the legacy setting, and the live test pins the default's wrong answer.
- **TSBS's engine clause `MergeTree(created_date, (tags_id, created_at), 8192)` is refused by ClickHouse 26.10.3.7** ("This syntax for *MergeTree engine is deprecated") unless `allow_deprecated_syntax_for_merge_tree = 1` is set. The arm sets it, so the layout stays TSBS's.

**Runtime check, both engines (not a benchmark).** Throwaway `clickhouse/clickhouse-server:latest` (26.10.3.7, UTC, loopback) and `timescale/timescaledb:2.31.0-pg17` containers. The debug build ran as `weft-xbench --scales tiny --reps 5 --load-reps 1 --tsbs /mnt/weftbench/tsbs/cpu-only.lp --tsbs-queries --timescale <url> --clickhouse <url>` and exited 0 after 7 min 40 s. `weftdb-store`, `timescaledb` and `clickhouse` each answered all fifteen query types on 5 instances with 0 mismatches. Their row totals were 31,401, 31,401 and 31,402 (the one extra row is the whole-second floor above). Neither server kept a `weft_xbench%` database or schema afterwards. The evidence is in `/mnt/deepmem/Development/weftdb-routine/runs/20261201-025705/` (`xbench-tsbs-3arms.log`, `xbench-tsbs-3arms/xbench.json`, `report.md`). The load average was 10–12 and the build was unoptimised, so **no timing is quoted** and no arm is compared with another.

**Research: TSBS's QuestDB generator asks two different questions** (read 2026-12-01, [`databases/questdb/devops.go`](https://github.com/timescale/tsbs/blob/master/cmd/tsbs_generate_queries/databases/questdb/devops.go)). This is why QuestDB was not started in this run:
- `cpu-max-all` selects `hour(timestamp) AS hour … SAMPLE BY 1h`. That is the hour of the day (0–23), not the bucket's start, so its rows cannot be matched with the reference's hour buckets without a mapping.
- `groupby-orderby-limit` is `WHERE timestamp < '…' SAMPLE BY 1m LIMIT 5`, with no `ORDER BY … DESC`. It returns the **first** five minutes of the data, not the five before the end as the TimescaleDB and ClickHouse versions do.
- `lastpoint` is `SELECT * FROM cpu latest by hostname`, `double-groupby` is `SAMPLE BY 1h GROUP BY timestamp, hostname`, and the hosts are a `SYMBOL` in the `cpu` table itself (ILP, no `tags` table).
- So before writing the arm, decide per query whether to gate TSBS's QuestDB SQL against the question it actually asks (and report the difference), or to record those two types as answering a different question and leave them ungated. The client is QWP via `questdb-rs`'s reader, as in `weft-xbench/src/questdb.rs`.

**Next (tomorrow).**
1. QuestDB's TSBS SQL: first the decision above (a `DECISIONS.md` entry), then the arm over QWP.
2. On a quiet host: `cargo bench -p weftdb --bench latest_read`, then a release-build `--tsbs-queries --timescale --clickhouse` run over `/mnt/weftbench/tsbs/cpu-only.lp`, published as a report artifact only if the host is quiet.
3. `weft-xbench`'s own `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --lib` fails on `origin/main` with three links to private items (`ROWS_PER_INSERT` in `iotdb`, and `DIGEST_DIGITS` from `grid_digest` and `bucket_digest`). The crate is not a workspace member, so CI's doc gate does not see it.

## 2026-11-29 — Routine: TSBS `cpu-max-all-32-24` on a 32-host file (TAG-12, #341)

**What landed.** `weft-xbench --tsbs-queries` now times `cpu-max-all-32-24`, the sixteenth TSBS query type, whenever the file can answer it. TSBS `master` (`c08b6b9`) registers it in [`cmd/tsbs_generate_queries/main.go`](https://github.com/timescale/tsbs/blob/master/cmd/tsbs_generate_queries/main.go) as `devops.NewMaxAllCPU(32, 24*time.Hour)`: the same per-hour MAX of all ten fields as `cpu-max-all-1`/`-8`, but over 32 hosts and 24 hours. `TsbsQuery::IF_ANSWERABLE` holds it, and `TsbsCpu::queries` appends it after the fifteen in `TsbsQuery::ALL` only when an instance can be drawn. Otherwise it returns the query with `TsbsCpu::instances`' refusal ("names 32 hosts and the data holds 10"), and the CLI prints that to stderr. Appending it last keeps every other query's seeded instance stream unchanged. `ALL` itself is never filtered, so a file too short for a 12-hour query still fails the run as before.

**Runtime check (not a benchmark).** A two-day, 32-host file was generated with the reference drive's pinned generator: `/mnt/weftbench/tsbs/bin/tsbs_generate_data --use-case=cpu-only --seed=123 --scale=32 --log-interval=10s --timestamp-start=2016-01-01T00:00:00Z --timestamp-end=2016-01-03T00:00:10Z --format=influx`. It holds 552,992 lines and 32 hosts, with sha256 `5343aede…3a26`. A debug build was then run as `weft-xbench --scales tiny --reps 5 --load-reps 1 --tsbs <file> --tsbs-queries`, with `TMPDIR` in the run's scratch dir. It exited 0 after 713 s. All sixteen query types passed their gate on all 5 instances with 0 mismatches, and `cpu-max-all-32-24` returned 125 rows, 25 hourly buckets per instance. The evidence is in `/mnt/deepmem/Development/weftdb-routine/runs/20261129-025740/` (`xbench-tsbs32.log`, `xbench-tsbs32/xbench.json`, schema v9). The load average was 39–42 with about 7 GB available, and the build was unoptimised, so **no timing from this run is quoted anywhere**. The 10-host skip path is covered by `tsbs::tests::cpu_max_all_32_24_runs_only_on_data_that_can_answer_it` and was not re-run against the full reference file.

**Research: the column types TSBS's loaders create** (read 2026-11-29). This settles the question the 2026-11-27 entry left open for gating other engines' `double-groupby`.
- TimescaleDB: [`pkg/targets/timescaledb/creator.go`](https://github.com/timescale/tsbs/blob/master/pkg/targets/timescaledb/creator.go) `getFieldAndIndexDefinitions` declares every field column `DOUBLE PRECISION` (only `hostname` becomes `TEXT`, and only with `--in-table-partition-tag`). The `58i` integers of the cpu-only file are therefore stored as doubles. PostgreSQL's [aggregate functions](https://www.postgresql.org/docs/current/functions-aggregate.html) give `sum(double precision) → double precision` and `avg(double precision) → double precision`.
- ClickHouse: [`pkg/targets/clickhouse/creator.go`](https://github.com/timescale/tsbs/blob/master/pkg/targets/clickhouse/creator.go) declares every metric column `Nullable(Float64)`.
- **So**: both engines' `sum` is a float, but it is still exact here. Every cpu-only value is an integer in 0–100, and an hour holds at most 360 ten-second readings per host, so a per-host, per-hour sum is at most 36,000. That is far below 2^53, so every partial sum is an exactly representable integer, whatever the summation order. Gating `sum(x)` and `count(*)` exactly therefore stays valid against these loaders. Only `avg` needs the rounded comparison. The argument holds only for TSBS's generated magnitudes, and a gate should assert them (all values integral, |sum| < 2^53) before it relies on them.

**Next (tomorrow).**
1. On a quiet host: `cargo bench -p weftdb --bench latest_read`, then the release-build `--tsbs-queries` run over `/mnt/weftbench/tsbs/cpu-only.lp` (fifteen queries) and over a 32-host file (all sixteen), published as report artifacts. The 32-host file is regenerable from the command above; it is not checked in.
2. The other engines' TSBS SQL, TimescaleDB first, gating `double-groupby` on exact `sum` and `count` with the magnitude assertion above.

## 2026-11-27 — Routine: TSBS `double-groupby-*` with an exact mean (TAG-12, #341)

**What landed.** `weft-xbench --tsbs-queries` now answers `double-groupby-1`, `-5` and `-all`, so it covers fifteen TSBS query types. The definition was re-read from TSBS `master`. In [`databases/timescaledb/devops.go`](https://github.com/timescale/tsbs/blob/master/cmd/tsbs_generate_queries/databases/timescaledb/devops.go), `GroupByTimeAndPrimaryTag` computes `avg(metric)` per `time_bucket('3600 seconds')` and `hostname`, with `time >= start AND time < end`, `ORDER BY hour, hostname`, and no host filter. The window is `DoubleGroupByDuration`, 12 h ([`uses/devops/common.go`](https://github.com/timescale/tsbs/blob/master/cmd/tsbs_generate_queries/uses/devops/common.go)). [`main.go`](https://github.com/timescale/tsbs/blob/master/cmd/tsbs_generate_queries/main.go) registers 1, 5 and all ten metrics. A mean is compared as the exact rational sum / count, and the store's own `avg` must equal that sum ÷ count as `bigdecimal` divides (`DECISIONS.md` 2026-11-27). This stacks on the open PR #898.

**Research: what other engines' `avg` returns over integer columns** (read 2026-11-27). This decides how their `double-groupby` answers can be gated later.
- PostgreSQL, and so TimescaleDB: [aggregate functions](https://www.postgresql.org/docs/current/functions-aggregate.html) list `avg(smallint|integer|bigint) → numeric` and `avg(real|double precision) → double precision`. `numeric` is exact up to 16383 fractional digits ([numeric types](https://www.postgresql.org/docs/current/datatype-numeric.html)), but a division still ends at a chosen scale, so a non-terminating mean like 7/3 comes back rounded.
- ClickHouse: [`avg`](https://clickhouse.com/docs/sql-reference/aggregate-functions/reference/avg) returns `Float64` for any numeric input.
- QuestDB: [`avg`](https://questdb.com/docs/reference/function/aggregation/) returns `double`.
- **So**: no engine returns the mean as an exact rational. Gating their `avg` against the reference would need a tolerance. Gating `sum(x)` and `count(*)`, asked beside TSBS's `avg`, needs none, and that is the recommendation for the other-engine sub-item. Not verified here: the column type TSBS's own TimescaleDB loader creates for the `usage_*` fields. If those columns are `double precision`, PostgreSQL's `sum` is a float too, and exactness has to be argued from the integer magnitudes.

**Runtime check (not a benchmark).** A debug build was run as `weft-xbench --scales tiny --reps 5 --load-reps 1 --tsbs /mnt/weftbench/tsbs/cpu-only.lp --tsbs-queries`, with `TMPDIR` in the run's scratch dir. It loaded 10 hosts and 604,810 readings, and all fifteen query types passed their gate on all 5 instances with 0 mismatches. Each `double-groupby` instance returned 130 rows: a 12-hour window that starts mid-hour touches 13 hourly buckets, times 10 hosts. The run exited 0 and wrote a v9 `xbench.json`, and its temporary stores were removed. The load average was 9–13 and the build was unoptimised, so no timing is quoted. Evidence: `/mnt/deepmem/Development/weftdb-routine/runs/20261127-025727/` (`xbench-tsbs.log`, `xbench-tsbs/`).

**Next (tomorrow).**
1. On a quiet host: `cargo bench -p weftdb --bench latest_read`, then the release-build `--tsbs-queries` run over `/mnt/weftbench/tsbs/cpu-only.lp` (now fifteen queries), published as a report artifact.
2. The other engines' TSBS SQL, TimescaleDB first. Read TSBS's TimescaleDB loader for the column types first, then gate `double-groupby` on `sum` and `count`.
3. `cpu-max-all-32-24` still needs a TSBS file with 32 hosts or more (`tsbs_generate_data --scale=32`).

## 2026-11-22 — The fan-out arm's doc comment said the arm did not exist (#860, TAG-12 residual, L127)

`weft-bench/src/fan_out.rs` opened by asserting that on `main` fan-out appears only in prose documents and
that "there is **no measurement**". PR #809 (issue #807, TAG-12 cut A) landed the arm, so the sentence
described a tree that no longer exists. The doc now states that the arm is runnable (`--fan-out`; knobs in
`FanOutParams`: `seed`, `series_steps` default 1/10/100/1000, `rows_per_series` 1000, `read_window_ns`
1000 seconds) and that **no published number exists**: `bench/claims.json` has no `fan_out` entry, and
a published number would need a figure in `docs/reference.md` backed by a `bench/claims.json` entry that
`tools/check_claims.py` checks in CI.

**L127 and L124 stay unchecked.** A doc correction is not a measurement: the ladder run still needs the T7
reference drive (L120, `*(owner)*`) and a claims entry that satisfies §3 of `docs/benchmark-policy.md`. Repaired en route: the
malformed heading at L844 of this file, a wrapped heading from the SEAL-HASH1 slice that had folded onto
one line.

## 2026-11-28 — ROB-6 decimal-domain bound is unreachable from ILP text (B-ILP-3)

`MAX_PLAIN_DIGITS = 1_024` (`weft-physical-type/src/lib.rs:327`) guards the decimal domain
on every ingest path, but an ILP float enters as an `f64`, and `1e1024` overflows to `inf`
before the domain check runs — the non-finite guard (`is_non_finite_decimal_text`,
`weft-physical-type/src/lib.rs:388`) refuses it first. The largest finite f64 expands to
≈309 plain digits, well inside the bound. **The 1024-digit bound is reachable only from the
JSON/decimal ingest path** (`weftdb/src/types/ingest.rs:179`), not from ILP text.

This is not a bug — the f64 ceiling is `DBL_MAX`, and the decimal domain was set to 1024
digits to accommodate JSON/big-decimal ingest. But the fixture `out-of-domain.ilp`
previously asserted a `DecimalOutOfRange` that cannot occur, and the suite now documents
the ceiling instead.
## 2026-11-28 — Host-install CI: the 45-minute ceiling is not what bites (CI-GATES)

A previous session carried the working assumption that the `host-install` job "keeps hitting its
45-minute ceiling", with PR #836 (squash into #836, merged 2026-11-20) having raised the test matrix
to 75 minutes (`ci.yml:265`, was 45) and left `.github/workflows/host-install.yml:52` at
`timeout-minutes: 45`. Measured against the last 12 scheduled/push runs of that workflow, the
assumption is false, and no roadmap line is written to be corrected: **no box moved here**.

**What the job actually costs on a runner.** `host-install.yml:49` is `ubuntu-latest`, one job
(`test`, named `host-install`). Job wall time, `started_at` → `completed_at`, all `success`:
`14m14s` (46172611642, 2026-11-28 17:50), `13m02s` (46167661861, on `p13/soak-growth-fixes`),
`14m03s` (46165759633), `12m51s` (46163396586), `17m33s` (46121084240), `15m51s` (46116944748),
`14m41s` (45882712239), `14m46s` (45687144765), `17m32s` (45480553997), `18m30s` (45480396708).
Worst observed 18m30s against a 45-minute ceiling: 41% of it. Across 12 runs there is no
`timed_out` conclusion and no run that executed more than a fifth of the ceiling. The ceiling is
slack, and raising it would change nothing.

**What is actually lost is the runner queue.** Two of the twelve end `cancelled` after exactly
`55m00s` of job wall time: 46165502098 (2026-11-28 16:30:25 → 17:25:25) and 46055056276
(2026-11-27 19:12:32 → 20:07:32). In 46165502098 the steps through
`Run dtolnay/rust-toolchain@…` had finished by 16:30:39, so it held a runner and did the work; it was
still marked `cancelled` at the 55-minute mark, three seconds before its successor 46165759633
(created 16:33:08) finally got a runner at 17:25:28 — a 52m20s wait. `host-install.yml:44` sets
`cancel-in-progress: ${{ github.event_name == 'pull_request' }}`, so nothing in that workflow
cancels itself on `main`; the cancellation and the queue wait arrive together from the Actions
side, not from the workflow. The cost shows up as three main pushes in 90 minutes where the
third one's `Host install` result arrives 66 minutes after it was pushed.

**Adjacent, unresolved.** The 2026-11-28 `soak nightly` run 46162634614 failed
(job `ubuntu-latest soak`, 15:58:24 → 16:52:25, 54m01s, inside the 60-minute
`soak.yml:65` ceiling). `Build the soak driver` died with
`##[error]Process completed with exit code 143` at 16:07:51, the last compiled line being
`Compiling weft-orchestration v0.4.0`; there is no rustc diagnostic in the step, so the build was
terminated from outside rather than failing. It is in the same 15:58–17:25 UTC window as the two
host-install cancellations, which is suggestive and not proof. Left open deliberately: the next
nightly decides whether this is a one-off, and the roadmap stays silent until then.

**Tick audit.** `ROADMAP.md:88` (`- [x] **CI**`) and the Phase 9 sentence at `ROADMAP.md:59`
("a systemd unit with host-install CI (**PAC-11**)") assert that the gate exists and is green on
`main`; on this evidence both hold, so both stay ticked, and the queue behaviour above is recorded
rather than ticked because no roadmap line claims anything about CI latency.

## 2026-11-28 — A dependency *removal* breaks `weft-xbench`'s lock from the other side (CI-GATES)

**Third staleness incident on the same job.** PR #908 (`b-analysis/pattern-fallback-relatives`) dropped
an unused `indexmap` dependency from `weftdb`. That changed the workspace `Cargo.lock` (four lines:
`indexmap` under `weftdb`, plus its `rayon`/`serde`/`serde_core` edges), and because `weft-xbench`
depends on `weftdb` by path (`weft-xbench/Cargo.toml:52`) and its lock is seeded from the workspace's,
the `xbench-lock` job in `ci.yml:216-226` went red on: `cargo metadata --locked --manifest-path
weft-xbench/Cargo.toml` exits 101 with `cannot update the lock file
/mnt/deepmem/wt/p893/weft-xbench/Cargo.lock because --locked was passed to prevent this`.
`scripts/xbench/check-lock.py` stayed green throughout — it only compares packages the two locks
*share*, so it cannot see an edge that one lock still records and the other has dropped. The
`--locked` step added after #842 is what catches it; the earlier two incidents (2026-11-20, #842's
`tempfile` and `sha2` lines) were the *addition* direction, which is why this job reads as flaky when
it is deterministic.

**Recipe, for any PR that adds or removes a dependency:** after editing the manifest, run
`cargo metadata --offline --format-version 1 --manifest-path weft-xbench/Cargo.toml > /dev/null`
(offline keeps the resolution from wandering to newer versions) and commit the reseeded
`weft-xbench/Cargo.lock`; then check with
`python3 scripts/xbench/check-lock.py` and
`cargo metadata --locked --manifest-path weft-xbench/Cargo.toml`. On #893 that produced a four-line
lockfile diff and nothing else moved. The fix rode along inside PR #908 as `b75889a` rather than its
own PR, because the breakage was that PR's doing.

**No roadmap box moved.** `ROADMAP.md:88` (**CI**) stays ticked: every job the change affected ran and
reported, and a red job on a PR branch is the gate working, not a broken gate.

## 2026-11-28 — #892: where the analytics pipeline runs is an owner decision, and the answer changes the roadmap line

`ROADMAP.md` recorded **B-analysis** as one box. It is now two: **B-analysis (model)** (crate-internal
correctness, schedulable) and **B-analysis (invocation)** (owner-gated, #892). The split is a wording change
only — **no box moved**, because neither half is true end-to-end today.

Evidence, all `git grep`-checked on `31ab278` (the line the old note carried, `ROADMAP.md:317`, has drifted
to `:332`; the split keeps one line where the old single line was):

- `weft-orchestration` has no `bin` target: `git ls-files 'weft-orchestration/src/bin/*'
  'weft-orchestration/src/main.rs'` is empty. So #892's third option, "a scheduler in the
  `weft-orchestration` binary", does not describe anything that exists.
- Only one manifest outside the root depends on it: `weft-bench/Cargo.toml:34-36` ("analytics-pipeline
  workload (#145) runs weft-orchestration's `Pipeline` over a legacy `Database`"). `weft-server/Cargo.toml`
  names it in a comment only (lines 22-27), and `git grep weft_orchestration -- weft-server/src
  weft-server/tests` returns nothing. There is no accidental wiring to unwind.
- The two halves of the sentence people read as "not wired" are different mismatches. Entry points exist and
  are callable — `Pipeline::prepare_data` (`weft-orchestration/src/pipeline.rs:744` →
  `build_processed_batch_queue`, `weft-orchestration/src/lib.rs:797`), `build_patterns_queue`
  (`weft-orchestration/src/lib.rs`) — but they drive `weftdb::Database`
  (`weftdb/src/types/database/mod.rs:288`), while the server's own maintenance surface drives
  `weftdb::SegmentStore` (`weft-server/src/maintain.rs:136`). Nothing in the repo bridges those two models,
  and inventing the bridge is a product feature, not an additive API change.
- The capability is therefore recorded as **present as a library, absent as a product path**, which is what
  the new invocation line says. The false-premise audit trail on this chain (four retractions: "never
  persisted", the `BatchCollection` naming, the host-install ceiling, the 1024-digit bound reachable from
  ILP) is the reason every clause here carries a file:line.

## 2026-11-28 — Pipeline state-snapshot audit trail (B-snapshot)

Audited the pipeline state persistence end-to-end in
`docs/research/pipeline-state-snapshot-audit.md`. Key findings:

- **State is written at run end and at creation.** `Pipeline::save()` (`weft-orchestration/src/pipeline.rs:652`)
  writes config, state, and one row per registered detector. It has four call sites — the create path
  reached from `load_or_create` (`:623`), `run()` (`:724`, after `state.record_run()` at `:721`),
  `run_with_compression()` (`:818`, after `record_run()` at `:817`), and the builder's initial persist
  (`:1427`) — and none of them falls between stages, so a crash mid-run still loses all stage progress.
  The extra nuance: a `pipeline_state` row can exist with `run_count = 0`, so "state was written" is not
  "a run happened".
- **No pipeline-level backup or restore.** The `Database` layer has zero `fn backup`/`fn snapshot`/
  `fn restore`/`fn vacuum` in `inputs.rs`, `outputs.rs`, or `mod.rs`. The only backup mechanism
  (`weftdb/src/types/backup.rs`'s `VACUUM INTO`, `verify_snapshot:264` / `snapshot_and_verify:317` /
  `snapshot_with_verify:334`) covers whole aspect databases — pipeline state is backed up only
  incidentally. SegmentStore's own backup methods
  (`weftdb/src/types/segment_store/maint.rs`: `backup_control_plane:601`, `..._with_verify:620`,
  `..._via:653`, `backup_store:708`, `backup_store_via:721`) cover segment data, and the orchestrator
  has no path to any of them.
- **No change-log entries for pipeline state.** The `segment_changes` table
  (`weftdb/src/types/migrations.rs:370`, written at `weftdb/src/types/index_txn.rs:668`, pruned by
  `delete_changes:678`, existence-probed at `:681`) records data changes; pipeline config/state changes
  are never logged there. The change log's only consumer is batch building —
  `build_incremental_from_change_log` at
  `weft-orchestration/src/batch_utils/load_unprocessed_batch_queue.rs:261`, dispatched at `:88` — which
  never touches pipeline state.
- **No shipped binary reaches the crate** (#892 confirmed). Only `weft-bench` depends on it
  (`weft-bench/Cargo.toml:36`); `weft-server` has no dependency at all — its `Cargo.toml:25` is prose
  inside the `fault-injection` feature comment, **not** a commented-out dependency line, so there is no
  knob to re-enable. The crate has no bin target (`git ls-files 'weft-orchestration/src/bin/*'
  'weft-orchestration/src/main.rs'` → no output). The 2026-11-28 #892 decision in `DECISIONS.md` keeps
  it that way until an owner picks a storage model.
- **Zero spans in orchestration.** The crate has no `#[instrument]`, `span!`, `info_span`, or
  `debug_span` — only `tracing::info!`/`debug!`/`warn!` events. `weftdb` does instrument, including right
  above the pipeline table wiring (`#[instrument]` at `weftdb/src/types/aspect.rs:980`), so this is a
  crate-scoped gap rather than a repo-wide one — which is why #414's per-stage spans and this box are
  different work.
- **`build_patterns_fallback` does not exist** (zero grep hits in `weft-orchestration/`).

**B-snapshot box stays open** (ROADMAP.md:333). The audit document identifies gaps; implementing a
persisted audit trail would require addressing the no-mid-stage-state, no-backup, and no-audit-log
findings above.

**Review corrections (2026-11-28).** The first draft of the audit cited four wrong paths — the backup
module is `weftdb/src/types/backup.rs`, not `weftdb/src/backup.rs`; the change-log writer is
`weftdb/src/types/index_txn.rs`, not `weftdb/src/database/index_txn.rs`; SegmentStore's backup methods
are in `weftdb/src/types/segment_store/maint.rs`, not `weftdb/src/segment/maint.rs`; and
`build_incremental_from_change_log` is in the orchestration crate, not `weftdb`. It also implied
`save()` runs only in `run()`, and treated `PipelineState`/`PipelineConfig` field types as the column
types (`last_run` is `Option<DateTime<Utc>>`, `run_count: u64`, `version: u32`; `spline_method: Spline`,
`batch_size: usize`). All corrected, with the commands recorded in the document's own appendix. Nothing
in the corrections changes the gap list — they are citation and precision fixes, and they are recorded
here rather than quietly amended because this repo's audits have needed the same fixes twice before
(`docs/research/per-point-analysis-wiring.md`).


## 2026-11-28 — B-snapshot surface decision: route A, one defaulted trait method (Phase 28)

Decision recorded in `DECISIONS.md` ("B-snapshot: how a per-stage audit record gets written without
breaking #238"). Summary for the phase lane:

- Chosen shape: a new `pipeline_stage_records` table in **both** wireframe homes
  (`weftdb/src/types/aspect.rs:981`, `:1576`) plus
  `PipelineInputs::record_pipeline_stage_entry(&self, aspect_id, entry) -> Result<()>` with a **no-op
  default**, the real write in `weftdb/src/types/database/pipeline.rs` (pattern copied from
  `save_pipeline_state` at `:46-74`), **one own transaction per stage**, called before each of the five
  stages in `run()` (`weft-orchestration/src/pipeline.rs:710-714`) and the `run_with_compression()` block.
- Why not the zero-surface alternative (orchestration writing its own table through the public
  `Database::get_pipeline_db`): `legacy_metadata_write` is `pub(crate)`
  (`weftdb/src/types/database/mod.rs:240`) and `begin_concurrent`/`commit_concurrent` are trait methods
  (`weftdb/src/types/database/traits/connection.rs:14`, `:16`) called as `Self::…` with the cache
  argument — an outside caller cannot reproduce the write discipline every pipeline write uses.
- Slices filed from the audit: #915 (stage records, route A), #916 (`pipeline.db` never reaches backup or
  restore code), #917 (pipeline state absent from the change log; `delete_pipeline` clears run history in
  one transaction at `weftdb/src/types/database/pipeline.rs:84-90`), #918 (unique constraint) →
  **wontfix pending evidence**, because the missing key is deliberate MVCC design (comment at
  `weftdb/src/types/aspect.rs:1499`).
- **No box moved:** `ROADMAP.md:329` and `ROADMAP.md:333` stay open until stage records exist end-to-end
  and a crash-mid-run test pins the trail.

## 2026-11-29 — Periodic idle handle sweep bounds the connection-cache growth after #935 (Phase 4.6 / #872)

After #935 made rows-mode Turso handles process-global and never evicted (PR #935, merged `1cff406`),
the existing on-demand `WEFT_DB_IDLE_CLOSE_SECS` auto-sweep (driven by cache pressure) still runs,
but a periodically-triggered sweep was needed to bound growth when the load stays below the cache
pressure threshold. This slice adds the periodic call from the reconcile/maintenance tick:
`WEFT_IDLE_HANDLE_SWEEP_SECS` (default 300 s, matching the existing on-demand default) with 0 =
disabled. Every tick calls `close_idle_databases(window)`, which drops process-wide Turso handles
and their ~3 MB buffer arenas for files idle past the window.

## 2026-11-28 — Pipeline.db backup coverage research (Phase 28)

Research done in `docs/research/backup-coverage-pipeline-db.md`. The backup/restore path only enumerates
the four `CONTROL_PLANE_FILES` (`segment_index.db`, `metadata.db`, `aspect_catalog.db`, `catalog.db`)
by a fixed-constant iteration — no directory walk or glob. Pipeline db files live per-aspect at
`<store>/<db>/<subject>/<aspect>/pipeline.db` and are never discovered. Verdict: **not covered**.

## 2026-11-29 — Review debt #929 followups (P1)

### 1. `conformance_single_vector_does_not_panic` message-text coupling

The conformance test `single_vector_does_not_panic`
(`weftdb/tests/relative_from_vectors_tests.rs:116`) pins the error-message wording
`"span is zero"` from `relative_from_vectors` (`weftdb/src/types/relative.rs:97`).
The test cannot use a stable error discriminator because the public `relative_from_vectors`
function returns `anyhow::Result` with a string-only error — there is no error variant or
code to assert on. Adding one would be a public API change, frozen by issue #238 ("public
surface freeze"). The coupling is therefore accepted while #238 is open. It would be
unblocked by either closing #238 (allowing a `RelativeFromVectorsError` with a named
variant for zero-span) or by replacing the conformance test with a pre-condition-length
check in the caller (a caller-side fix that bypasses the message), but both are post-1.0
work.

### 2. `end_idx > values.len()` debt item — not applicable

The earlier audit item about guarding `end_idx > values.len()` in the relative-distance
code does not apply. `relative_from_vectors` has no index parameters — its signature is
`relative_from_vectors(vectors: &[MeasurementVector]) -> Result<Vec<Relative>>`
(`weftdb/src/types/relative.rs:80`). A grep for `end_idx` across `*.rs` finds it only in prose
comments — `weftdb/tests/relative_from_vectors_tests.rs:112`, and
`weft-orchestration/tests/pattern_relative_conformance.rs:424` and `:433` — all of them a thought experiment about
how a sub-slice caller could mis-invoke the function; no parameter named `end_idx` exists
in any source file. There is no caller-side bound to check, and therefore no debt to clear.
(2026-11-29)
## 2026-11-29 — The lint gates, and why one wave rediscovered them three times (CI-GATES)

Three PRs in the same wave failed **only** on lint jobs, and all three were locally reproducible in
about a minute: PR #931 (6 errors), PR #937 for #917 (9 errors), and PR #935 (1 `msrv` error from one
unused `mut` at `weftdb/src/types/rows_mode.rs:767`). The cost was CI cycles, not code.

**What the lint jobs deny.** The clippy job is
`cargo clippy --workspace --all-targets --all-features --locked -- -D clippy::correctness -D clippy::suspicious -D clippy::perf`;
`style`/`pedantic`/`nursery` are deliberately **not** denied workspace-wide because of a large
pre-existing backlog (`.github/workflows/ci.yml:65-70` says so in a comment, and points at the
per-file opt-ins). Individual test files then carry
`#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]` — 14 files in `weftdb/tests` — so a new
test file copied from a neighbour inherits nursery, and `clippy::significant_drop_tightening` fires on
every `weftdb::Database` or `turso::Database` local that outlives its last use. That single lint caused
both #931 and #937. The fix is the pattern the production code already uses: end the handle at its
last use — `Database::delete_pipeline` does `drop(db)` as soon as it has a connection — which is safe
because a turso `Connection` holds its own reference to the database. A second nursery trap in the
same files: `unnecessary_wraps`, when a test keeps `-> Result<()>` after its last `?` disappears.

Other gates, from the same wave: `rustfmt` (`cargo +nightly fmt --all -- --check`) is enforced but
was not a *required* check, which is how #921 merged with it red; the `msrv` job runs with
`RUSTFLAGS=-D warnings`, so an unused binding is a hard error there; `check (nightly, advisory)` is
not required; and the clippy coverage job `touch`es every tracked `.rs` file (`ci.yml:102-111`) so a
warm cache cannot hide a lint — which is why a locally-clean tree can still be red.

**Why local clippy had looked impossible.** `DECISIONS.md:6128` (2026-11-09) already diagnosed it:
`~/.cargo/config.toml` sets `rustc-wrapper = /home/physics515/.cargo/rustc-nightly-threads`, a host
script that adds `-Z threads=8` for nightly compilers, and under clippy the insertion landed between
`clippy-driver` and the path of the real `rustc` it wraps, so the target-info probe died with
`error: multiple input filenames provided (first two filenames are …/rustc and -)`. The chosen
workaround was to clear the wrapper environment on every clippy call. That workaround never reached
the brief template, so workers ran clippy through the broken wrapper, got a compiler-flavoured error,
and reported lint failures as CI-only surprises. On 2026-11-29 the host script was made
argument-transparent for `clippy-driver` (the `-Z threads=8` insertion is skipped for that one tool),
which is the option `DECISIONS.md:6128` rejected at the time; see the 2026-11-29 DECISIONS entry for
the supersession and its limits. With it, the shape that reproduces CI exactly is
`cargo clippy -p <crate> --all-targets --all-features -j 2 -- -D clippy::correctness -D clippy::suspicious -D clippy::perf`,
and single-crate builds at `-j 2` are viable on this box; whole-workspace builds are not (about 4 GB
free of 124 GB, swap nearly exhausted). That is now the standing rule rather than "CI is the only gate":
`cargo test -p <crate>` / `cargo clippy -p <crate>` at `-j 2` when free RAM permits, never the workspace,
`CARGO_TARGET_DIR` per slice. The env-clearing prefix from `DECISIONS.md:6128` is no longer required on
this host but is still worth carrying, because a local clippy verdict now depends on this host's wrapper
being fixed and CI has never used the wrapper at all.

## 2026-11-29 — The connection-reuse lane after #871 (B-CONNCACHE)

The `B-conncache` box (`ROADMAP.md:211`) had attributed #871 and #872 to the owner's
`p12/fanctl-correlation-growth` lane (`docs/roadmap-notes.md:767`). That is now only partly true, and the
box's text has been annotated in place rather than ticked.

**What shipped.** #871 (rows-mode opened a fresh Turso handle per call) closed by PR #935, squash-merged as
`1cff406 perf(#871): cache read-only Turso handles for rows-mode opens (#935)`: a process-global read-only
handle cache for rows-mode opens, keyed by the lossy database path string, so a rows-mode walk reuses one
`turso::Database` handle per aspect instead of reconnecting per call. Two things from review are worth
keeping in mind while reading that code: the msrv job runs `RUSTFLAGS=-D warnings`, which is what turned a
`let mut` on a lock guard into a red CI run at `weftdb/src/types/rows_mode.rs:767`; and the cache is
**never evicted by anything today** — an earlier doc claim on `ROWS_MODE_DATABASE_CACHE`
(`weftdb/src/types/rows_mode.rs:745`) that rows-mode handles "are short-lived by nature and do not need idle
sweeping" was replaced with the truth that a `discover`/`import_into` sweep holds one open file per distinct
`measurements.db` until the process exits. Bounding that is the point of #872.

**What is left.** #872 is the server-loop half: `pub async fn close_idle_databases(after: std::time::Duration) -> usize`
already exists (`weftdb/src/types/database/mod.rs:210`, with `LAST_USED` tracking at `:28`) and only needs
calling from the `weft-server/src/reconcile_daemon.rs` tick with a `WEFT_*` idle window in
`weft-server/src/settings.rs`; it is being implemented in this loop on branch `perf/872-idle-sweep-tick`.
#873 (a per-path `Database` singleton) stays open deliberately: routing the SegmentStore's control-plane
handles through the cache needs an `Arc<Database>` facade decision, and that is public surface while the #238
freeze runs to 1.0. The box therefore stays unticked.

**Overlap the owner should rule on.** If `p12/fanctl-correlation-growth` still carries its own version of
#872, that branch and `perf/872-idle-sweep-tick` are two implementations of the same wiring. Neither is
merged and no conflict exists yet; the choice of which lands is a human call, recorded under "Needs human"
in `DECISIONS.md`.

## 2026-11-29 — What the #935/#937/#943/#947 wave closed, and the seven hours it left main red (Phase 4.6 / Phase 28 / CI-GATES)

The lane closed out. #871 (read-only cache for rows-mode opens) merged as #935 `1cff406f`; #872 (calling `close_idle_databases` from the maintenance tick) merged as #947 `17794843`; #917's H1 half — the `pipeline_delete_audit` table — merged as #937 `a0e4597d`, with the deferred H2 half filed as **#944** rather than allowed to ride the auto-close that #937's merge message triggered. CHRONO-1 Phase A merged as #943 `ae3a9d26`. #925 is closed: `Batch::diagnose_precondition` (`weftdb/src/types/batches/batch.rs:443`) is now the single decision point and `Batch::process()` routes through it at `batch.rs:474`, so the two orderings can no longer drift. #868 is closed by #941's ILP round-trip suite.

**Then main went red, and the cause was mine.** #947's final amend after the rebase onto `0bc97ef7` left a **duplicated** `if config.idle_handle_sweep_secs > Duration::ZERO {` in `weft-server/src/reconcile_daemon.rs`, which is an unclosed block: `error: mismatched closing delimiter: )` at `:512:26`. That one syntax error turned **twelve** cargo-bearing gates red at once — check, clippy, rustdoc, msrv, the three test legs, the feature matrix, host-install, the image smoke test, and rustfmt (rustfmt cannot parse it either). The PR merged anyway, so main was unbuildable for about seven hours. #943 went in the same window carrying its own never-compiled error: `error[E0599]: no method named to_rfc3339_opts found for enum std::option::Option<T>` at `weft-bench/src/manifest.rs:461:249`, i.e. `.to_rfc3339_opts(...)` called on the `Option` returned by `from_timestamp_millis`.

Two things made that possible, and they are worth writing down because they are the trap this box sets:

- **`weft-server` and `weftdb` cannot be compiled here.** Four background attempts (3000 s, 2400 s, 2400 s, plus one that never started) and two foreground ones all died — `virtual memory exhausted: Cannot allocate memory`, `process didn't run successfully: "killed (signal: 9 (SIGKILL))"`, timeouts — at 3-12 GB free RAM on a 124 GB machine already ~115 GB into swap. So an amended commit was pushed on the strength of a brace-counting script, and a merge happened with no compile proof of any kind.
- **The one crate that *is* cheap to compile was simply not compiled.** `cargo check -p weft-bench --all-targets -j 2` reproduces #943's error in under two minutes, and it was run *after* the merge, not before.

The repair is the other loop's fix-forward, #948 (`loop/fixforward-1592`), which owns `reconcile_daemon.rs`, the six `clippy::missing_panics_doc` sites and the `docs/config-schema.md` row. It is not mine to rebase, fix or merge, so the `now_utc()` helper I had written and locally verified in `weft-bench/src/lib.rs` stayed uncommitted and went to pulls/948#issuecomment-7269566634 as a note instead of a competing branch.

**The rule this leaves:** for a PR aimed at main, an amend that follows a rebase is a new change, not a cosmetic one — it gets re-verified with the cheapest compile that exists for the touched crate (`cargo check -p <crate> --lib -j 2`), and at minimum with `rustfmt --edition 2021 --config-path rustfmt.toml --check <file>`, because a parse error *is* a rustfmt failure and rustfmt is the one gate that always runs fast. If neither is possible, the branch pushes and waits: a PR you cannot compile is not a PR you should merge yourself.

## 2026-11-30 — B-snapshot lane: the ruling, and the structural fact that changed it (Phase 28)

An `oracle` consult ruled the three open B-snapshot items, and one finding corrected my own framing, so it goes first: **`pipeline.db` is per-aspect, not one file.** `get_pipeline_db_path(aspect_id)` resolves through `aspect.pipeline_path()`, so N aspects means N `pipeline.db` files, one per aspect directory. The control-plane backup is a store-root concept: `CONTROL_PLANE_FILES` (`weftdb/src/types/backup.rs`) is a fixed four-name set, the manifest validator in the same file rejects any fifth name as "not exactly the control-plane files", and `ManifestFile` carries a single `String` name. Adding `pipeline.db` to that set is therefore **structurally incoherent**, not merely blocked by #238. That re-ranked #916's options relative to the audit.

- **#916 — C now, B later, A rejected.** C is records only: a control-plane backup is not a pipeline-state backup, and the operator procedure is to copy each `{aspect_dir}/pipeline.db` with the aspect directory. B, the real fix, is a separate pipeline backup path with its own manifest carrying `(database, subject, aspect, filename)` identity — a public entry point plus a second manifest format, so `// SURFACE:` is unavoidable, and it waits on #238; filed as **#951**. A was rejected on the structure above. Note that `CONTROL_PLANE_FILES` is the write set, the walk set and the validation set at once, so relaxing the validator would accept a snapshot with one of the four silently missing; if A is ever revisited, add `CONTROL_PLANE_FILES_V1/_V2` and branch the reader on `manifest.format`, keeping `MANIFEST_FORMAT` at `weftdb-control-plane-backup/1` and only adding `/2`, so existing manifests still restore. #927's contract test (`weftdb/tests/backup_control_plane_contract.rs`) stays as the pin.
- **#915 — the schema half sits inside the freeze, the data-flow half does not, and neither is executable today.** A new internal table plus idempotent DDL inside `pipeline.db` is surface-safe by the #937 precedent, but per-stage `(status, duration, error)` reaches no public boundary: `save_pipeline_state(&PipelineState)` (`weftdb/src/types/database/pipeline.rs`) takes only `{last_run, run_count, version}` (`weftdb/src/types/pipeline/state.rs`). The only seam is a new **defaulted method on the public `PipelineInputs` trait**, which merged decision #919 (`4184bca`) already chose — and that method is itself public surface, so it is #238-gated. The roadmap's "without new public API" wording was wrong. I also overstated the #937 precedent: it wrote its audit from **inside** `delete_pipeline`, where the aggregate fields were already in scope, adding no method and no data flow; #915 cannot copy that trick. Landing the DDL alone would seed a table nothing references — a false tick — so nothing lands now. When #238 lifts, the mechanism is already fixed by #919 and the DDL copies the shape of `ensure_pipeline_delete_audit` / `wireframe_pipeline_delete_audit` (`weftdb/src/types/aspect.rs`): append-only `id INTEGER PRIMARY KEY`, DDL in its own immediate transaction before the `BEGIN CONCURRENT` write, idempotent `ensure_`.
- **#944 — the owner call is made, in favour of what the audit recorded:** *pipeline run history lives as append-only run records, not change-log events; the aggregate `pipeline_state` row is derived state, and destructive mutation is already audited by `pipeline_delete_audit`.* It stays open because its acceptance also wants a test at the layer that owns the mechanism, and that test belongs with #915's records.

B-snapshot stays unticked. Order when the freeze lifts: #919's defaulted trait method → #915's DDL, write path and test → #951's pipeline backup path.

## 2026-11-30 — B-analysis: why #905 could be closed (Phase 22)

#905 asked for something concrete rather than a fix: a test that a batch whose transforms refuse is *not* moved to the processed queue, no `let _ =` on a Result-returning transform in `weft-orchestration/src/lib.rs`, and a written record of the resulting contract. It is closed because all three are now verifiable on `main`: PR #921 replaced the discard with `build_processed_batch_queue_with_report` (`weft-orchestration/src/lib.rs`) returning `BatchProcessReport { processed, failed }`, each failure carrying a `BatchFailureReason` classified by `Batch::diagnose_precondition` (#925 later made that the single decision point so the report and the pre-check cannot disagree); PR #932 added `failing_batch_does_not_appear_in_processed_queue` (`weft-orchestration/tests/batch_outcome_report_integration.rs:193`), which asserts the downstream read the two tombstone tests did not cover and would fail if the discard came back; PR #928 wrote the contract into `CHANGELOG.md` and `DECISIONS.md`, including the tombstone keyed off the stored `batch_hash` column, the tombstone commit ordered before the unprocessed delete across two DB files, and the 48 h retention prune that makes a still-broken batch reportable once per window. Library code stays silent per #363 — the report is the observability, which is why no `tracing` call was added in the library path.

## 2026-11-30 — #893 closed on its acceptance list, and a fixture worth knowing about (B-ANALYSIS-3)

`relative_from_vectors` (`weftdb/src/types/relative.rs:80`) is now the only span-and-divide
implementation, and both routes call it: the library producer at `weftdb/src/types/batches/batch.rs:388`
and the pattern fallback at `weft-orchestration/src/lib.rs:1014`. It is re-exported at
`weftdb/src/types/mod.rs:33`. That closes the divergence #893 described, and the two routes are
pinned against each other by `library_and_fallback_agree`
(`weft-orchestration/tests/pattern_relative_conformance.rs:132`), which is the test the roadmap line
asked for. Closed with each criterion tied to main in
https://github.com/basic-automation/weftdb/issues/893#issuecomment-7273124348.

Two things recorded rather than silently accepted:

- **The helper is public, in `weftdb`, although the issue asked for a private item in
  `weft-orchestration`.** One implementation cannot be private in one of the two crates that need
  it, and a second private copy would have re-created the divergence the issue is about. It is an
  additive function, not a new endpoint, trait method or storage model, so it does not spend the
  #238 freeze; `DECISIONS.md` (2026-11-28, "The fix introduces `relative_from_vectors` as the
  single shared implementation") is the existing record.
- **A third place still builds `Relative` values by hand:** `create_test_pattern` in
  `weft-orchestration/src/pattern_fix_test.rs:7-26` (module declared at `weft-orchestration/src/lib.rs:449`)
  sets `max_x = amplitudes.len() - 1` and `max_y = 1.0` rather than deriving them from a span. It is
  a fixture for dictionary-comparison behaviour, not a production route, so it is not a #893 miss.
  P2: whoever next touches that file should build its relatives through the helper, so the fixture
  cannot drift into asserting semantics the production code no longer has.

Also verified while closing: the docs residual of #862 is done — the stale comment that referenced a
nonexistent `trend_analysis` now reads "There is no `trend_analysis` anywhere in the workspace, and
nothing produces" at `weftdb/src/types/batches/batch.rs:322`, and #862 itself is closed.

## 2026-11-30 — soak nightly: five straight runs die about ten minutes in, while compiling (CI-GATES)

Issue **#955**. The `soak nightly` workflow has failed its last five runs (`45668735239` `fc321e9` 11-25, `45868735857` `fc321e9` 11-26, `46040499544` `fc321e9` 11-27, `46162634614` `ca68063` 11-28, `46281638754` `87784c1` 11-29). In every one, the only failing job is `ubuntu-latest / soak`, the failing step is **`Build the soak driver`** (two report `UNKNOWN STEP`, which is itself a symptom: the runner died before it could label the step), and the log tail is identical — `Compiling weft-orchestration v0.4.0` then `##[error]The runner has received a shutdown signal.` and `##[error]Process completed with exit code 143.`

Wall times cluster tightly: 10 m 11 s, 9 m 30 s, 9 m 51 s. That is roughly one sixth of the job's `timeout-minutes: 60` (`.github/workflows/soak.yml:65`), and a ceiling kill looks nothing like this — it reports `A job execution is running past timeout` and exits **124**. There is no step-level `timeout-minutes` anywhere in `soak.yml`. It is also not the queue-wait cancellation documented in the 2026-11-28 note above (that ends `cancelled` at exactly `55m00s`), and it is not main's current cargo break: the 11-25/26/27 failures predate the duplicated line in `weft-server/src/reconcile_daemon.rs` that #948 repairs, and never mention a parse error.

What is not yet known is stated as hypotheses in #955 rather than conclusions: runner-side eviction of the ephemeral runner VM (exit 143 is `SIGTERM`, and the message is the runner's own — the ~10-minute clustering points at runner lifetime, not our build), or memory pressure on the runner VM (weaker: an OOM rarely presents as a graceful runner shutdown, though the kill always lands inside `weft-orchestration`, historically the heaviest unit here). Closed **#604** (crash matrix, every run SIGTERM'd ~exit 143, closed 2026-11-06 with an **empty** comment thread) is the same exit signature in a different workflow, so its closure is not evidence the mechanism is understood.

No roadmap line is unticked over this: nothing in `ROADMAP.md` claims soak evidence exists. What the outage costs is the evidence itself — **#338** SOA-17 (calibration on a pre-grown store, frozen acceptance profiles, `scripts/crash-soak.sh`) and **#351** SOA-19 (RC soak on the release artifact) both need runs that currently never start, and any `docs/limits-overload-evidence.md` memory row stays unrefreshed.

## 2026-11-30 — B-CONNCACHE: #872 is closed out, only #873 remains (B-CONNCACHE)

`origin/main` already carries the whole of #872: `pub async fn reconcile_tick_idle_sweep(after: Duration) -> usize` at `weft-server/src/reconcile_daemon.rs:491`, the config field `pub idle_handle_sweep_secs: Duration` at `:218`, the daemon-loop call at `:584`, three tests (`:1120`, `idle_sweep_spares_a_recently_used_handle` at `:1135`, `idle_sweep_is_disabled_when_zero` at `:1155`) and the CHANGELOG entry at `CHANGELOG.md:29`. A follow-on slice was briefed to add the tick and its tests and reported doing so; the tree says it never existed, and #947 had shipped both. Recorded in `DECISIONS.md` alongside the verification rule. Remaining in the lane: **#873**, blocked on whether a facade can hold an `Arc<Database>` under the #238 surface freeze — an owner question, not a slice.
## 2026-11-30 — ROADMAP:208's "no ILP writer" clause was stale; corrected, and B-resilience's annotation deliberately deferred (B-ILP, B-RESILIENCE)

`ROADMAP.md:208` asserted that B-ilp's outbound side is absent, listing "no ILP writer" among the reasons. That clause is four months out of date. At `origin/main` (`1779484`), `LineRecord::to_ilp` is at `weft-line-protocol/src/lib.rs:633` and `impl std::fmt::Display for LineRecord` is at `:638`, added by `6b92b27 [ILP-WRITE-1] Add an ILP writer so LineRecord can be produced, not only parsed (#866)`; issue #866 closed 2026-11-23T16:54:57Z. The audit itself (`docs/research/ilp-interop-audit.md` §5.2, base `527eae56`) still says "no function anywhere in the repo that produces ILP text" — true when written on 2026-11-22, false now — and follow-up issue #866 was filed from that sentence, so the stale claim had propagated into the issue tracker as well as the roadmap. The other three sub-claims in the same parenthesis held when re-tested: `Cargo.lock` has zero `influx` hits, `weft-line-protocol` and `weft-server/src` have no `udp` hits, and `git grep "trait Connector" origin/main` returns nothing. The line is annotated, not ticked: what B-ilp still lacks is the connector crate (#867, an owner decision needing an InfluxDB version and open-core call) and any vendor-side transport.

`docs/research/ilp-interop-audit.md` and `docs/research/rest-facade-audit.md` are repaired by **PR #958** (branch `docs/cite-sweep-b`, `c42012d` + `8602c27`, 2 files +109/-33), which fixes exactly the findings of the review of PR #957: the eleven ILP citations that sat ~51 lines low after the `527eae56`→`origin/main` shift (`parse` 340, `parse_points` 383, `parse_line` 421, `parse_measurement_and_tags` 440, `parse_fields` 459, `parse_field_value` 477, `FieldValue` 140, `LineRecord` 193, module doc 11-16), the `resolve_series`/`series_tags` pair now cited at `weftdb/src/types/segment_store/read.rs:722` and `:753`, and the §5.2 flip to "Present (#866)" with the round-trip tests at `weft-line-protocol/src/lib.rs:891-990`.

**Scope reconciliation between #957 and #958, recorded here because the two PRs share one brief.** The original citation sweep covered four audits. #957 now carries two of them (`per-point-analysis-wiring.md`, `cached-connection-audit.md` — its title was narrowed to say so) and #958 the other two. A reviewer briefed on the four-file scope therefore correctly reported #957 as incomplete; that finding is a scope artifact, not a worker failure, and the sweep as a whole is complete across the two PRs. Nothing was force-pushed over the other loop's or my own commits: `docs/citation-sweep` retains `50ef985`, `d7ac636` and `c69a304`.

**Why `ROADMAP.md:210` (B-resilience) is still bare.** The inventory for that lane exists as PR #956 (`docs/research/resilience-gap-inventory.md`, 389 lines, hand-corrected in `299d129` and `632e459` after a `BLOCK` verdict on its first version), but the re-review of those two corrections has not run. Annotating the roadmap line with "audited … (#956)" while the document still carries an unrebutted `BLOCK` would assert a state the review has not confirmed, so the annotation waits for a verdict. The same rule kept the line unticked: the two sub-items the lane names — a size-tiered write selector and an interpolation window extension — have no implementation, and PR #956's own finding is that the HTTP read-cap scheme in `weft-server/src/read_limits.rs` covers every other storage read route but not `GET …/interpolate`.

## 2026-11-30 — #916 option C: what a control-plane backup is (Phase 28)

Docs-only slice: documented that `pipeline.db` is per-aspect at `<store>/<db>/<subject>/<aspect>/pipeline.db`
(resolver at `weftdb/src/types/database/config.rs:18`, `:136–139`) and that a control-plane backup (the four
`CONTROL_PLANE_FILES` at `weftdb/src/types/backup.rs:383`, validated as an exact set at `:590–591`) never
covers it. The operator procedure for a complete backup (control-plane snapshot + per-aspect directory
snapshot or explicit `pipeline.db` copy) was added to `docs/operations.md`. The decision section was appended
to `docs/research/backup-coverage-pipeline-db.md` with the per-aspect citations, the structural reason option
A was rejected, and a pointer to #951 for the code half once #238 lifts.

**Code half deferred to #951** — per-aspect `ManifestFile` entries, new manifest format version, and a restore
path that recreates aspect subdirectories. Blocked on the #238 surface freeze.

## 2026-12-05 — The crash matrix's wall-clock, and the tagged cells cut to their twins' work (TAG-12, #979)

**Measured from the hosted runs, not guessed.** The 2026-11-17 TAG-12 entry left the matrix's CI
wall-clock unmeasured. Two `crash matrix` runs of 2026-12-05, read cell by cell from
`gh run view --log` (each cell line is stamped when its seed finishes; the logs are in this run's
scratch dir as `crash-matrix-<run>.log`):

| run | build | untagged cells | tagged cells | fault-injection tail | step |
| --- | --- | --- | --- | --- | --- |
| 47468471384 | 7.3 min | 20.1 min | 73.1 min (ingest 19.7, compaction 30.1, corrupt 23.3) | 7.9 min | 108.6 of 120 min |
| 47487947298 | 4.5 min | 12.5 min | 43.5 min | 4.7 min | 65.4 of 120 min |

The tagged cells are 78% of the cell time in both. Each fed every one of its three series
`--rows` (100,000), so it did three times its twin's ingest and took 3.2–3.9 times as long. #979
records five runs of 2026-12-01/02 cancelled at exactly 2 h.

**What changed.** `weft-bench --failure-tagged-rows` and `scripts/crash-matrix.sh --tagged-rows`
(default ⌈rows / 3⌉ = 33,334) give every tagged cell its twin's total work. The reasons, and the
remedies #979 lists but this does not take, are in `DECISIONS.md` (2026-12-05). If a tagged cell's
time scales with its rows, the two runs above would have taken about 60 and 36 minutes.

**Local check that the time does scale with the rows** (debug build, one rep, load 27–70, so only
the ratios mean anything): each tagged cell was timed at 30,000 rows per series and at 10,000, beside its untagged twin at
30,000. Every cell passed.

| cell | untagged | tagged, 30,000 per series | tagged, 10,000 per series | load (1 min) |
| --- | --- | --- | --- | --- |
| kill-ingest | 139 s | 362 s | 93 s | 68 / 69 / 64 |
| kill-compaction | 215 s | 653 s | 146 s | 70 / 64 / 48 |
| corrupt-segment | 123 s | 376 s | 79 s | 48 / 27 / 27 |

At full rows per series a tagged cell took 2.6–3.1 times its twin, as on CI. At a third it took
0.21–0.26 of its full time and 0.64–0.68 of its twin's. The load fell during the run, which
flatters the later pairs, and the `kill-ingest` pair ran at 64–69 throughout. Evidence:
`/mnt/deepmem/Development/weftdb-routine/runs/20261205-025747/cells/` (`timings.txt`, one log and
report per cell). Two earlier attempts are kept in that directory and quoted nowhere: the first ran a
binary left over from the mutant test (its split cell's series held 13,245 rows, over the 10,000
cap; `stale-mutant-binary/`), and both it and the second printed load averages in place of times,
because `bc` is not installed and the empty elapsed field shifted `printf`'s arguments
(`discarded-bad-timer/`).

**The script now runs on a host with its own target directory.** `scripts/crash-matrix.sh` ran
`./target/release/weft-bench`, so with `build.target-dir` set (as on DeepThought) it built the
binary and exited 127; it now asks `cargo metadata`. `--rows 3000 --reps 1 --seeds 1
--skip-fault-injection` then passed all six cells in 182 s, with every tagged cell holding
`[1000, 1000, 1000]` (`script-new.log`; `origin/main`'s script: `script-main.log`, exit 127).

**Research: the non-Linux SIGKILL exclusion still stands, for a new reason.**
[tursodatabase/turso#7480](https://github.com/tursodatabase/turso/issues/7480) closed on
2026-11-19, when [turso#9770](https://github.com/tursodatabase/turso/pull/9770) ("complete an
interrupted TRUNCATE checkpoint when the log is empty") merged as `526f501b`. The GitHub compare
API says that commit is an ancestor of `v0.9.0-pre.8` (2026-12-02) but **not** of `v0.8.4`, the
stable release cut from its own branch the next day (`diverged`: 36 ahead, 2,991 behind). The
[v0.8.4 release notes](https://github.com/tursodatabase/turso/releases/tag/v0.8.4) list five fixes
and none of them is this. The fix is therefore in the 0.9 pre-releases only. This workspace pins
`turso = "0.8"` (`Cargo.lock`: `turso_core 0.8.1`), so `crash_matrix_tests.rs` keeps excluding
the SIGKILL cells off Linux. [turso#9749](https://github.com/tursodatabase/turso/issues/9749),
the passive-checkpoint open failure behind the maintainers' interim advice, is still open (no
comments; updated 2026-12-02). Re-check when a 0.9.0 stable ships, or if #9770 is backported to
0.8.x.

**Next (tomorrow).**
1. Read the first `crash matrix` run after this lands: per-cell times from its log, the job time
   against the 120-minute cap, then close #979 or reopen the remedy question with the figures.
2. On a quiet host: `cargo bench -p weftdb --bench latest_read`, then the release-build TSBS-query
   run over the full file (TAG-12; both still waiting on a quiet host, load 48–69 all of this run).

## 2026-12-06 — the `latest_read` figures landed on a loaded host, and what a quiet-host run means (TAG-12)

`cargo bench -p weftdb --bench latest_read` finished on this machine. Medians, per segment count:

| segments | `whole_series_last` | `read_latest_of` | ratio |
| --- | --- | --- | --- |
| 1 | 13.618 ms | 3.195 ms | 4.3x |
| 8 | 20.142 ms | 694.55 µs | 29x |
| 64 | 57.267 ms | 218.00 µs | 263x |

The bench prints its own host load, and this run's lines read `load=22.46 23.86 25.95` at the start and `20.72 23.63 25.41` at the end. `ROADMAP.md` `:136` asks for the run on a quiet host, and [`docs/benchmark-policy.md`](benchmark-policy.md) requires a claim record for any figure a doc quotes, so these numbers are recorded here as a **non-claim** — no `bench/claims.json` entry, no checkbox flipped — and the load numbers travel with them so the next run has something honest to compare against. The shape (a flat per-read cost for `read_latest_of` against a cost that grows with the segment count for the whole-series read) is what `:135` predicted and what `docs/research/latest-read-path-status.md` argued.

`ROADMAP.md` `:133` — "a release-build run over the full file on a quiet host, published as a report artifact" — was read as if it wanted a CI leg. It cannot be one: the fixture is `/mnt/weftbench/tsbs/cpu-only.lp` at 207,025,857 bytes and is not in the tree, a leg would cost roughly 45 minutes per leg on a shared runner, and a runner has no way to know when the host is quiet. The debug-profile run at `e7e29c65` took 8 min 20 s, of which about 7 min was the first reference replay, so even a warm run does not fit a per-PR budget. What satisfies the box is a host run in a quiet window whose report lands under the repo's bench-reporting path, which is what the `fan-out-2026-12-02` entry in `bench/claims.json` does (host, release profile, toolchain recorded there).

`#888` [CHRONO-2] settled the same way a measurement settles: the oracle re-read the code and the answer was that B2/B3 should not land as code. `TimeDelta` in `weft-physical-type/src/time_delta.rs` refuses negative values and only interops with `std::time::Duration`, so routing the `weft-orchestration` minute offsets through it would silently break negative spans; weftdb's own chrono reads sit behind the #238 surface freeze. Phase A (the census, PR #1023) and B1 (the newtype) are done; B2/B3 fold into Phase C #890, which is where a consumer that needs the type without a chrono round-trip will exist.

## 2026-12-07 — Routine: `latest_read` and the release-build TSBS-query run at load 9–13 (TAG-12, #341)

Both quiet-host boxes under TAG-12 (`ROADMAP.md` "Run `cargo bench -p weftdb --bench latest_read` on a quiet host" and "A release-build run over the full file on a quiet host") were run this morning, in the quietest window this routine has seen since 2026-11-23. They still fall short of the boxes' single-digit-load bar, so **nothing here is a claim**: no `bench/claims.json` entry, and no figure is quoted in a consumer doc. Each run records its 1-minute load at start and end. The 1-minute load reached single digits at the start of each `latest_read` run but not at the end, and it never did during the TSBS run. CPU pressure (`/proc/pressure/cpu` `some avg10`) stayed between 0.05 % and 2.6 % throughout, while IO pressure sat near 30 %. Most of the load average was therefore tasks blocked on the spinning-disk array, not CPU contention. Both benches keep their stores off that array: `latest_read` uses tmpfs, and the TSBS run used a throwaway directory on `/mnt/weftbench`, removed afterwards. Ruled 2026-12-07 (Justin): a CPU-pressure bar counts as quiet for these two boxes — `/proc/pressure/cpu` `some avg10` < 5 % at both ends with the store off the spinning array — so today's runs satisfy them and ROADMAP L133 and L137 tick (DECISIONS.md 2026-12-07).

Host: AMD Ryzen 9 7950X3D, 124 GB. Source `4cdabfb`. Toolchain: the host default, `rustc 1.100.0-nightly (6bb1652a0 2026-09-22)`. GPU idle (0 %).

**`cargo bench -p weftdb --bench latest_read`, two runs** (criterion medians, 20 samples):

| segments | `whole_series_last` run 1 / run 2 | `read_latest_of` run 1 / run 2 | 2026-12-06 (load 20–26) |
| --- | --- | --- | --- |
| 1 | 11.345 ms / 14.950 ms | 2.6995 ms / 2.7826 ms | 13.618 ms / 3.195 ms |
| 8 | 14.138 ms / 15.738 ms | 408.27 µs / 405.19 µs | 20.142 ms / 694.55 µs |
| 64 | 41.833 ms / 40.490 ms | 209.78 µs / 201.97 µs | 57.267 ms / 218.00 µs |

Run 1's load was `9.05 14.30 19.27` at the start and `11.16 13.85 18.75` at the end. Run 2's was `8.90 11.26 15.87` at the start and `10.94 11.22 15.51` at the end. `read_latest_of` repeats within 4 % between the runs at every segment count. The whole-series read does not: at one segment it moved 32 % (11.3 to 15.0 ms), so a single run of that arm is not a number to quote. The shape matches the 2026-12-06 run. The latest read's cost falls as the segment count grows, because the segment holding the series' greatest `max_ts` gets smaller. The whole-series read's cost grows with the segment count. Evidence: `/mnt/deepmem/Development/weftdb-routine/runs/20261207-025745/latest_read-bench.log` and `latest_read-bench-2.log`.

**`weft-xbench --scales tiny --reps 100 --load-reps 1 --tsbs /mnt/weftbench/tsbs/cpu-only.lp --tsbs-queries`, release build** (the profile's fat LTO and codegen-units = 1; built in 7 min 48 s). This is the first release-profile TSBS-query run. It took 37 s end to end. Every query passed its gate on all 100 instances over 10 hosts and 604,810 readings. `cpu-max-all-32-24` was skipped with TSBS's reason (the file holds 10 hosts). The load was `12.92 14.20 15.34` at the start and `12.47 13.96 15.21` at the end. p50 [bootstrap CI] and p95, in ms, WeftDB alone, not compared with any engine:

| query | p50 [CI] | p95 |
| --- | --- | --- |
| single-groupby-1-1-1 | 0.197 [0.193, 0.201] | 0.306 |
| single-groupby-1-1-12 | 0.423 [0.421, 0.427] | 0.510 |
| single-groupby-1-8-1 | 1.367 [1.361, 1.379] | 1.549 |
| single-groupby-5-1-1 | 0.864 [0.860, 0.869] | 1.029 |
| single-groupby-5-1-12 | 1.949 [1.945, 1.954] | 2.001 |
| single-groupby-5-8-1 | 6.944 [6.835, 7.035] | 8.355 |
| cpu-max-all-1 | 1.894 [1.886, 1.901] | 2.241 |
| cpu-max-all-8 | 15.865 [15.721, 15.984] | 18.121 |
| high-cpu-1 | 1.333 [1.250, 1.368] | 1.853 |
| high-cpu-all | 10.775 [10.567, 11.157] | 14.255 |
| groupby-orderby-limit | 1.612 [1.605, 1.635] | 2.064 |
| double-groupby-1 | 2.602 [2.584, 2.626] | 3.711 |
| double-groupby-5 | 13.147 [13.058, 13.393] | 15.339 |
| double-groupby-all | 26.254 [26.060, 26.632] | 28.834 |
| lastpoint | 14.904 [14.707, 15.105] | 17.354 |

Evidence: `/mnt/deepmem/Development/weftdb-routine/runs/20261207-025745/xbench-tsbs-release.log` and `xbench-tsbs-release/` (`xbench.json` schema v9, `report.md`, `report.html`). One observation is directional only: `lastpoint` takes 14.9 ms for 100 series (10 hosts × 10 fields), about 150 µs per series. That is in line with `read_latest_of`'s ~200 µs per series above, so `lastpoint` is now bounded by one latest read per series rather than by reading every series whole.

**A bug the report exposed.** The report header said "Engines: weftdb 0.3.0", but the arms link the path weftdb at 0.4.3. The `weftdb` entry was filled from `weft-bench`'s crate version. It is fixed in this run's first commit, and the test reads `weftdb/Cargo.toml` so that reverting the fix fails it. Every `xbench.json` written before the fix names the wrong weftdb version. Their `source_commit` field still identifies the build.

**Research: how the other engines answer `lastpoint`.** I read these sources this run:

- TimescaleDB SkipScan ([docs](https://docs.timescale.com/use-timescale/latest/query-data/skipscan), [build/how-it-works post](https://www.tigerdata.com/blog/skipscan-in-timescaledb-why-distinct-was-slow-how-we-built-it-and-how-you-can-use-it), [2.20 release post](https://www.tigerdata.com/blog/speed-without-sacrifice-2500x-faster-distinct-queries-10x-faster-upserts-bloom-filters-timescaledb-2-20)). SkipScan answers `DISTINCT ON (tags_id) … ORDER BY tags_id, time DESC` by jumping between keys of a BTREE whose first column is the DISTINCT column. The docs require that index shape. The 2.20 post says SkipScan was extended to columnstore (compressed) hypertables, so on a TSBS TimescaleDB load with TSBS's `(tags_id, time DESC)` index, `lastpoint` is an index skip, not a scan. The vendor's speed-up figures are its own measurements and are not repeated here.
- QuestDB `LATEST ON` ([reference](https://questdb.com/docs/query/sql/latest-on/)). `LATEST ON ts PARTITION BY sym` stops as soon as it has found the latest row for every distinct value when the partition key is a single `SYMBOL` column. With any non-`SYMBOL` key column, it scans the whole table, or the `WHERE` time range. TSBS's QuestDB loader makes `hostname` a `SYMBOL`, so its `lastpoint` is on the fast path. This bears on the open QuestDB TSBS item (`ROADMAP.md`, held by PR #999): a QuestDB `lastpoint` timing measures this early-exit path.

Nothing from these sources adds or flips a ROADMAP item. Each engine, like `read_latest_of`, answers `lastpoint` from an index of each series' newest data rather than by scanning, so this run's TSBS figures are not a WeftDB-only advantage and none is claimed.

**Next step.** The deliverable for both boxes is a run whose end-of-run 1-minute load is single-digit. Alternatively, the owner rules that a CPU-pressure bar (for example, `some avg10` < 5 % at both ends with the store off the spinning array) counts as quiet, and then today's runs satisfy it. Either way the commands are above and take under ten minutes from a warm target. Publishing a quiet-host TSBS report should also produce a `bench/claims.json` entry only if a doc quotes it.

## 2026-12-09 — Routine: a checked-in tagged store fixture (TAG-12, #341)

**What landed.** `weftdb/tests/fixtures/tagged_v2_store/` is the first checked-in store that holds tagged series: two aspects (`cpu` with series 0 and three tagged series, `mem` with two), written by 0.4.3 at `49e8bba` through `SegmentStore::ingest`, layout 2 / `0008_upsert_keys`, 8 frames, about 100 KB. `weftdb/tests/tagged_store_fixture.rs` holds it three ways: a copy of the checked-in root, opened three times, must read exactly `expected_reads.txt` (per series: id, catalog tags, range, points, latest row, sidecar and frame downsamples, value range; plus an ambiguous and an empty selector) and rewrite no frame; a fresh store written the same way must read the same text; and series ids must be allocated in write order. Two mutants were run against it: a flipped byte in `cpu~g2~p2.weftseg` fails the checked-in test, and a per-series range read that targets the wrong series fails both read tests. Evidence: `/mnt/deepmem/Development/weftdb-routine/runs/20261209-025721/` (`fixture-gen2.log`, `test-fixture.log`, `mutant-frame.log`, `mutant-series.log`). The scope is a judgement call (`DECISIONS.md` 2026-12-09).

**Research: the turso crash-recovery fix is merged, but not in a stable release.** Read 2026-12-09 through the GitHub API: [tursodatabase/turso#7480](https://github.com/tursodatabase/turso/issues/7480) (an MVCC checkpoint truncates the logical log before the WAL) was closed on 2026-11-19 by [turso#9770](https://github.com/tursodatabase/turso/pull/9770), merged into `main` the same day as `526f501b`. Comparing that commit with the [release tags](https://github.com/tursodatabase/turso/releases): it is contained in `v0.9.0-pre.9` (2026-12-07), but `v0.8.4`, the latest stable (2026-11-20), has diverged from `main` and does not contain it. This workspace pins `turso` 0.8.1. [turso#9749](https://github.com/tursodatabase/turso/issues/9749) (a passive-mode checkpointed database fails to open without the experimental flag) is still open. So the 2026-11-17 note's condition ("re-check when #9770 merges and ships in a stable release") is half met. The crash matrix's Linux-only SIGKILL cells stay Linux-only; a new `[ ]` under ROADMAP 7.2 tracks lifting that once a stable release carries the fix. Moving to 0.9 is a dependency decision for the owner, not this routine.

**Next (tomorrow).** TAG-12's last box is "Freeze docs". It needs the owner to confirm the proposed reading (the tagged surface's frozen parts — frame series-key envelope, `series` catalog, tag caps and separators, selector semantics — stated in `docs/stability.md`) before it is written. Without that, Phase 13's remaining items are owner-gated, and the routine's next workable item is Phase 15's SOA-17, which is benchmark work and needs a quiet window.

## 2026-12-11 — Routine: the two nightly gates, unwedged (CI-GATES, #955)

**What was wrong.** Neither scheduled gate could have gone green, for three stacked reasons. (1) The soak nightly failed every scheduled night from 2026-12-03 to 2026-12-10 at "Download the baseline soak report" with "Artifact not found", although the baseline run 46794806956's `soak-report` exists, is unexpired and downloads with `gh run download`. `actions/download-artifact` reads `run-id` only when it is given a `github-token`, and neither workflow passed one. (2) Even with the download fixed, each gate's only green baseline is in an older schema: soak run schema v8 against tonight's v9, and bench report schema v23 (run 40927939428, 2026-10-29) against v31. Both compare commands refuse a cross-schema comparison with exit 1, and only a green night becomes a baseline. (3) `benchmark regression` never reaches the comparison anyway: its cold fat-LTO release build is sent SIGTERM about nine minutes in (run 48656640884, while compiling `weft-orchestration`), as the soak build was before #955.

**What landed** (branch `routine/weftdb-2026-12-11`): `github-token` on both baseline downloads; a dispatch-only `rebaseline` input on both workflows; `profile.release.lto=false` and a 20-minute step limit on the bench gate's build; `docs/soak.md` class 5; `DECISIONS.md` 2026-12-11 for why re-baselining is dispatch-only and what the bench gate's profile change costs. Both refusals were reproduced locally against the real artifacts. Evidence is in `/mnt/deepmem/Development/weftdb-routine/runs/20261211-025716/` (`soak-compare.txt`, `soak-verdict.json`, `bench-compare.txt`, `stepsim/results.txt`, `actionlint*.log`, `script-gates.txt`). The local bench run was a debug build on a loaded host, used only to get a v31 report; its timings are not a measurement.

**The owner's step after merge.** Dispatch `soak nightly` once, and `benchmark regression` once, each with `rebaseline: true`. Each run becomes its gate's new baseline, and the scheduled nights compare from there. Until then, a scheduled soak night with the token fix is expected to go red with "metric drift was not compared — the runs' soak schema versions differ" (the documented refusal, not a regression). That dispatch is also the first end-to-end proof that the bench build fits the runner without fat LTO. This run inferred it from the soak workflow, whose build of the same binary with that override finished on all eight nights from 2026-12-03 to 2026-12-10.

**Research.**
- [actions/download-artifact README at the pinned v8.0.2 SHA](https://github.com/actions/download-artifact/blob/9000827ccba6bdab643e8b6fd33ac0654aef8333/README.md#download-artifacts-from-other-workflow-runs-or-repositories) and its [action.yml](https://github.com/actions/download-artifact/blob/9000827ccba6bdab643e8b6fd33ac0654aef8333/action.yml): "By default, the permissions are scoped so they can only download Artifacts within the current workflow run". `run-id` and `repository` take effect only "if github-token is specified". v8.0.2 (2026-10-07) is still the latest release. No other workflow here downloads across runs: `release.yml`'s four downloads are within one run.
- turso, re-checked through the GitHub API ([releases](https://github.com/tursodatabase/turso/releases), [#9749](https://github.com/tursodatabase/turso/issues/9749)). There is no stable release after v0.8.4 (2026-11-20), and v0.8.4 has still diverged from #9770's merge commit `526f501b`; the newest tag is v0.9.0-pre.9 (2026-12-07). #9749 is still open. What changed is on our side: #1075 (2026-12-10) moved the workspace pin from 0.8.1 to 0.9.0-pre.9, which contains the fix. The 7.2 sub-item still asks for a stable release, so it stays open; whether the pre-release pin is enough to lift the Linux-only restriction on the SIGKILL cells is the owner's decision.

**Next (tomorrow).** Nothing in Phases 12–16 is workable by the routine. What is open there is owner-gated, deferred past 1.0 (SEAL-IDEM's lost-write half), held (SOA-17 on `phase15/soa-17a`, last commit 2026-12-05; it counts as unheld after 2026-12-12), or a 24-hour hardware run (SOA-18). TAG-12's "Freeze docs" still waits for the owner to confirm the reading proposed on 2026-12-09. If `phase15/soa-17a` is still idle tomorrow, SOA-17 is the next candidate, and it needs a quiet window.


## 2026-12-15 — Routine: concurrent ingest and catalog updates under load (Phase 22, MVCC)

**Why this item.** Nothing in Phases 12–21 is workable by the routine today. What is open there is owner- or counsel-gated (D-S21, ghcr.io, the honesty narrative, the arrow-rs reports, the legal lines, every tag), deferred past 1.0 (SEAL-IDEM's lost-write half), waiting on the owner's reading (TAG-12 "Freeze docs", proposed 2026-12-09), waiting on a stable turso release (7.2: still none after v0.8.4 on 2026-12-15), cut from the rc itself (FRE-18, #348, "Needs human" since 2026-11-20), or run on rc/1.0 artifacts (SOA-19, EVI-21, PAC-18, EVI-22). In Phase 22, B-conn (#358) and B-ilp (#867) wait on design and open-core calls, #984/#985 are parked under Needs human, #873 waits on the `Arc<Database>` facade decision, and Prometheus remote write needs new routes under the #238 freeze. That left "Lean on production MVCC concurrent writes … under load". #982 landed its property test on 2026-12-01 and listed load as out of scope, and nothing has touched `loop/mvcc-load` since 2026-12-02.

**What landed.** `weft-server/tests/concurrent_ingest_catalog.rs` now runs one body (`run(LoadShape)`, then `verify`) over three shapes. `PROPERTY` is #982's test unchanged in what it asserts: 8 writers × 25 one-point POSTs, one concurrent declaration and one sweep. It still runs in the default suite. `UNDER_LOAD` uses 128 writers × 25 POSTs (3,200 rows), four concurrent declarations, and a store-wide `POST /api/v1/storage/reconcile` repeated for as long as any writer runs. `UNDER_LOAD_ADMISSION` is the same load behind `IngestConfig::with_max_inflight_bytes(2048)`, and it must see at least one `503` refusal. Both load shapes are `#[ignore]`d for their ~32 s each. All three assert the same things: every acknowledged row reads back exactly once with its own value, nothing extra appears, and the catalog lists exactly the declared aspects. Ingest requests now carry `Content-Length`. The write gate charges the in-flight budget by that header, and a request without one is charged one byte (`weft-server/src/routes.rs:263`), so before this fix the 2 KiB budget never refused anything.

**Results** (debug build, in process through the router, load 6.9–10). These are correctness evidence, not a performance claim, so no `bench/claims.json` entry.

| run | shape | elapsed | `503` retried | sweeps (all `200`) |
|---|---|---|---|---|
| 1 | under load | 32.2 s | 0 | 598 |
| 2 | under load | 33.7 s | 0 | 601 |
| 3 | under load | 31.6 s | 0 | 591 |
| 5 | under load | 31.3 s | 0 | 594 |
| 5 | behind 2 KiB | 31.9 s | 1,261 | 607 |

At the default 256 MiB budget, 128 concurrent one-point writers are never refused. Behind 2 KiB, about two dozen bodies fit in flight at once, so 1,261 refusals were retried through `Retry-After` and none lost or doubled a row. A mutant that counts a `503` as acknowledged fails the gated shape ("read-back total rows matches exact acked count"), so the exactly-once check bites under load. Evidence: `/mnt/deepmem/Development/weftdb-routine/runs/20261215-072512/` (`test-load-{1,2,3,5}.log`, `mutant-503-as-ack.log`). Run 4 is the pre-`Content-Length` failure that exposed the one-byte charge.

**Not claimed.** These runs go through `app_with_state` in one process, not over TCP against the binary, and on one aspect's write path. The parent line stays open on the item below.

**Research.**
- [tursodatabase/turso#12714](https://github.com/tursodatabase/turso/issues/12714) (open, filed 2026-11-30): 16 `BEGIN CONCURRENT` writers move amounts between three rows. A reader's single `SELECT`, in its own `BEGIN CONCURRENT`, sometimes sees sums of 299 or 301, and its `ROLLBACK` reports no error. That happened in 62 of 142,742 reads on 0.8.4 and 9 of 209,455 on 0.9.0-pre.6. `weftdb/src` issues `BEGIN CONCURRENT` directly at 10 non-test sites: `catalog.rs` ×5, `metadata.rs` ×2, `aspect_catalog.rs`, `segment_store/open.rs`, and the `index_txn::begin_concurrent` helper. This run read the nine that are not the helper, and each one writes before it commits. There are also about 140 calls, some of them in test modules, through the legacy `Database::begin_concurrent` wrapper and `index_txn::begin_concurrent` (`weftdb/src/types/database/`, `aspect.rs`, `subject.rs`). Whether any of those reads a multi-row invariant in a transaction that commits no write, where a commit-time conflict would not catch it, has not been checked. That check is the new `[ ]` under the Phase 22 MVCC line.
- [tursodatabase/turso#13405](https://github.com/tursodatabase/turso/issues/13405) (open, 2026-12-08): under MVCC, a writer waiting on a commit dependency busy-spins at 100% CPU. `AUTOINCREMENT` makes every insert depend on `sqlite_sequence`, and one production incident pegged 14 cores for 11 minutes. `grep -rin autoincrement` over `weftdb`, `weft-server` and `weft-orchestration` finds nothing, so locked constraint 3 (plain `INTEGER PRIMARY KEY` under MVCC) already keeps this workspace off the amplifier. Any commit dependency can still spin, though.
- [tursodatabase/turso#7486](https://github.com/tursodatabase/turso/issues/7486) (open since 2026-06-12): an autocommit `SELECT` can stream a row from a `BEGIN CONCURRENT` writer that is still preparing and then aborts. It is the same class as #12714, a read seeing a version no committed snapshot holds.
- [turso releases](https://github.com/tursodatabase/turso/releases), read 2026-12-15: the newest is still v0.9.0-pre.9 (2026-12-07), and there is no stable release after v0.8.4 (2026-11-20). The 7.2 sub-item's condition is unchanged.

**A first pass at that check, by heuristic only.** A script took each `begin_concurrent(` call in `weftdb/src` and read forward to the first commit or rollback, or at most 80 lines. It then looked for a write keyword (`INSERT`, `UPDATE`, `DELETE`, `REPLACE`, `CREATE`, `DROP`, `ALTER`). Of 145 calls, 134 are outside test modules: 66 show a write and 68 show none. The 68 sit mostly in the legacy rows-mode layer (`weftdb/src/types/database/outputs.rs` ×21, `inputs.rs` ×14, `mod.rs` ×13, `pipeline.rs` ×6, `aspect.rs` ×7), plus `index_txn.rs:507` (whose writes run through `apply_ops`, so it is a false positive) and `connection.rs:75` (the wrapper itself). The list is `/mnt/deepmem/Development/weftdb-routine/runs/20261215-072512/bc-classify.txt`. It is a starting point, not a verdict. A write issued through a helper outside the window shows up as "no write", and none of the 68 has been read for whether it relies on several rows agreeing.

**Next (tomorrow).** Take the #12714 check: start from that list, mark the ones that commit no write and read more than one row, and for any that rely on those rows agreeing, either show why the invariant cannot break or pin it with a test in the shape of #12714's reproducer. TAG-12 "Freeze docs" still waits on the owner.

## 2026-12-17 — Routine: read-only `BEGIN CONCURRENT` snapshots and turso#12714 (Phase 22, MVCC)

**Why this item.** It is the named next step of the 2026-12-15 routine. Nothing in Phases 12–21 has changed since that run's reasoning (the only commit on `main` since is that run's own merge, #1080), and no branch, worktree or PR holds the #12714 check.

**What landed.** The full audit is `docs/research/mvcc-readonly-snapshot-audit.md`. All 68 sites from the 12-15 list are classified:

- 13 write after all;
- 25 read one row or an aggregate;
- 19 read self-contained lists;
- 5 read rows written at different times;
- 6 read rows that one transaction writes together.

There are two code results:

- **The dictionary read is pinned.** `concurrent_dictionary_saves_are_read_whole`, plus an `#[ignore]`d 16-writer variant, found 0 torn reads in 256,486 against 109,920 concurrent saves in a 600 s run. A mutant that splits each save into two transactions fails it, with 718 of 806 reads torn.
- **`load_dictionary_pattern` is fixed.** It committed after its first statement and stepped the rest outside any transaction. Under a concurrent save that failed with "database is locked" in 5 of 6 runs. Every statement now runs before the commit, and 5 of 5 runs pass.

The mixed legacy-row/list read that its split snapshots allowed was never observed in 5,707 reads. Evidence: `/mnt/deepmem/Development/weftdb-routine/runs/20261217-025710/`.

**Research** (read 2026-12-17 through the GitHub API).
- [turso#12714](https://github.com/tursodatabase/turso/issues/12714) is still open, with no comments; it was last updated 2026-12-08. [turso#7486](https://github.com/tursodatabase/turso/issues/7486) and [turso#13405](https://github.com/tursodatabase/turso/issues/13405) are still open.
- [turso releases](https://github.com/tursodatabase/turso/releases): the newest is still v0.9.0-pre.9 (2026-12-07), and there is no stable release after v0.8.4 (2026-11-20). The 7.2 sub-item's condition is unchanged.
- [turso#13522](https://github.com/tursodatabase/turso/issues/13522) (open, 2026-12-09): when another process holds the file, opening it fails with `turso::Error::Error(String)` rather than `Busy`. [turso#13728](https://github.com/tursodatabase/turso/pull/13728) (open PR, 2026-12-14) would return `Busy`. `weftdb`'s `is_transient_turso_error` (`weftdb/src/types/error.rs:81`) retries `Busy`/`BusySnapshot` and matches one write-write-conflict string, so today a cross-process lock is not retried. Once #13728 ships, it would be. Nothing here adds a ROADMAP item, because a second process on one store is not a supported deployment.
- [turso#12106](https://github.com/tursodatabase/turso/issues/12106) (open): in `sdk-kit`'s sync path, a COMMIT that fails with "database is locked" can still commit. `weftdb` opens local databases without the sync busy gate, so the issue does not apply to it as written.

**Not covered.** The audit covers reads inside `BEGIN CONCURRENT`. Autocommit `SELECT`s, which are #7486's class, were not inventoried.

**Third increment, same run.** The correlation/error-rate and event/manifestation pairs are pinned the same way, with 0 torn in four runs each, and a split-write mutant fails each test. Two findings outside #12714 are filed as `[ ]` items. First, `get_processed_event`/`get_processed_events` select from a `processed_events` table no schema creates, so both always fail; nothing calls them. Second, the per-correlation cache has the same plain-`store` overlap race as the per-pattern one.

**Fourth increment, same run.** The `processed_events` defect is fixed. Both processed-event reads now share `read_event` with the unprocessed read, the list is generation-guarded, and the writers invalidate it. Its test was red before the fix with "no such table: processed_events".

**Fifth increment, same run.** Clears and cleanups of either event kind now drop each deleted event's cached copy as well as the list. The two event tests were red before the fix.

**Next (tomorrow).** What is left under the #12714 item is two things:

- the retire-versus-read pin, re-estimated as hard, with the diagnosis in the audit doc;
- the per-pattern/per-correlation cache guard, which is the owner's decision.

So the routine's next candidate is outside it. Re-check the Phase 22 list: B-conn (#358) and B-ilp (#867) wait on design calls, #984/#985 are parked, #873 waits on the facade decision, and Prometheus remote write needs routes under the #238 freeze. If none of those has moved, the next routine-workable line is Phase 23's B-dedup or B-poll inventory. TAG-12 "Freeze docs" still waits on the owner. The cache-guard decision waits on the owner (`DECISIONS.md` 2026-12-17). TAG-12 "Freeze docs" still waits on the owner.

## 2026-12-19 — Routine: a layout-2 baseline written by the v1.0.0-beta.4 release (FRE-18)

**Why this item.** Phases 12–16 hold nothing the routine can work: what is open there is owner-gated, deferred past 1.0 (SEAL-IDEM's lost-write half), or waits on the owner's reading of TAG-12's "freeze docs". `DECISIONS.md` 2026-12-18 closed Phase 16 and named FRE-18 unblocked. No PR, branch or worktree held FRE-18 (the `fre18a`/`fre18c` branches are the November checker, merged), and the open PR list was empty.

**What landed.**
- `scripts/compat/make-layout2-fixtures.sh --tag <tag> --bin-dir <dir>` drives a `weft-server` built from a layout-2 release tag. It refuses a binary whose `--version` is not the tag's. It turns every background pass off, declares four aspects and ingests one grid through CSV, JSON points and line protocol (tagged too). It reconciles one aspect and squashes another, records twelve reads and the store's own stats, takes a backup and drills it, and checks the result is layout 2 with at least six segments. Last, it writes `MANIFEST.sha256`.
- `compat/fixtures/v1.0.0-beta.4/` is that script's output for `v1.0.0-beta.4` (`d5286da4`, debug build, binary sha256 `b148d0bc…`), 372 KiB. A second run into the scratch dir reproduced every read and record byte for byte. The exceptions are the two `duration_ms` timings and `store/audit.jsonl`'s wall-clock stamps.
- `weftdb/tests/compat_layout2.rs` copies the store and opens it. The open must not migrate while `SUPPORTED_LAYOUT` is 2, and must migrate from 2 once it is not. The test then replays the 11 recorded `range.csv` (tagged and untagged), `value-range.csv` and `at` reads exactly, checks the catalog's series ids and the declared schemas, reopens, and writes beside the release's rows. The `downsample.csv` sweep is kept as a record and not replayed, because its body is the HTTP layer's rendering.
- `compat/releases.toml` pins v1.0.0-beta.4 with the `upgrade` leg. `test_leg_coverage.py` names the two runners and declares `rollback` and `binary` unexecuted. CI's `pinned release archives` job now names `--version 0.1.0`, because its check is v0.1.0's archive layout.

**Evidence.** A changed recorded value (the newer-wins JSON rewrite at `1767236400` turned back into the CSV value) fails two of the three tests. Swapping the `h0`/`h1` matchers fails one. Run artifacts are in `/mnt/deepmem/Development/weftdb-routine/runs/20261219-025744/` (`mutantA.log`, `mutantB.log`, `regen-check/`).

**Research** (read 2026-12-19).
- [DuckDB storage docs](https://duckdb.org/docs/2.0/internals/storage.html): backward compatibility is promised for every release after 0.10, and forward compatibility is best effort. Each release maps to a numbered storage version (64 for v0.9–1.1, up to 69 for 2.0). An older file is converted with `EXPORT DATABASE` from the old binary and `IMPORT DATABASE` into the new one, and `ATTACH … (STORAGE_VERSION 'v1.2.0')` writes a file older releases can read.
- [duckdb/test/sql/storage_version](https://github.com/duckdb/duckdb/tree/main/test/sql/storage_version) commits database files (`storage_version.db`), generated by a plain SQL script (`generate_storage_version.sql`). Nothing read there records which release wrote them. WeftDB's `provenance.txt` + `binaries.sha256` per fixture set is the stronger form of the same practice.
- [ClickHouse update docs](https://clickhouse.com/docs/operations/update): a downgrade may work within about a year, two LTS versions, and only if no new feature was used. Beyond that window it "may be impossible". This matches WeftDB's 1.0 stance (rollback after writes unsupported); there is nothing to add to the roadmap.
- turso (GitHub API): still no stable release after v0.8.4 (newest v0.9.0-pre.9, 2026-12-07). #12714, #7486 and #13522 are open and unchanged since 12-17; PR #13728 is open. The 7.2 sub-item's condition is unchanged.

**Next (tomorrow).** FRE-18 has two open sub-items. The rc.1 cut is the owner's tag (#349); after it, the same script writes the rc.1 set. The other is fetching the beta.4 archive in CI. That one needs a CI run to see the archive's layout, so it belongs in the owner's phase run, not a `[skip ci]` routine push. The next routine candidate after FRE-18 is still Phase 22 (re-check B-conn #358, B-ilp #867 and #873), or Phase 23's B-dedup/B-poll inventory.

## 2026-12-23 — Routine: every pinned archive fetched in CI (FRE-18), and the arrow-rs panic reports re-checked on 60.2.0 (Phase 12)

**Why these items.** Phases 12–16 hold nothing the routine can work. Phase 17's open FRE-18
sub-item (fetch the beta.4 archive in CI) was unheld: no open PRs, and no branch or worktree
names it. Phase 19 does not fit the routine. SOA-19 is an 8 h soak on a downloaded release
artifact. EVI-21 needs a quiet box, and the 1-minute load here was 5.6–6.5 with lane sessions
building. PAC-18's container and systemd jobs are workflow dispatches. Phases 20–21 are the
owner's. On `main`, the 2026-12-23 `benchmark regression` nightly is red, after green nights
on 12-20, 12-21 and 12-22 (it was also red on 12-19). The push build is green, and
`fmt`/`build` pass locally, so the base is not broken.

**What landed.**
- The `pinned release archives` job now fetches the Linux x86-64 archive of v0.1.0,
  v1.0.0-beta.4 and v1.0.0-rc.1, each into its own directory. It checks each archive's
  `weft-server` and requires the two layout-2 binaries' `--version` to name their pin. The
  archive layout is read from `scripts/release/stage.sh` at each tag (`DECISIONS.md`
  2026-12-23). actionlint 1.7.12 with its bundled shellcheck 0.11.0 found nothing, using
  CI's pinned image digest. **The job has not run**: the first owner CI run proves it.
- `docs/upstream/arrow-rs-parquet-60-panics.md` gets a re-check on the pinned 60.2.0. ROB-9's
  corpus (14,156 mutants) panics 11 times inside the decoder, all caught by `read_parquet`:
  9 with Report 2's message, 2 with Report 3's, and none with Report 1's or Report 4's.
  Log: `/mnt/deepmem/Development/weftdb-routine/runs/20261223-082945/parquet-probe.log`.

**Research** (read 2026-12-23).
- arrow-rs [#12369](https://github.com/apache/arrow-rs/pull/12369) ("fix(parquet): check
  file reads and metadata length arithmetic", "Closes #6255", part of the
  [#12325](https://github.com/apache/arrow-rs/issues/12325) hardening audit) merged
  2026-12-08. It rejects negative data-page offsets, dictionary-page offsets and compressed
  sizes when the metadata is admitted. The `byte_range` assert itself is still on `main`
  (`parquet/src/file/metadata/mod.rs:1164`).
- arrow-rs [#12189](https://github.com/apache/arrow-rs/pull/12189) merged 2026-12-13 and
  closed [#12129](https://github.com/apache/arrow-rs/issues/12129). On `main`, the
  dictionary slot answers `missing dictionary page for column`
  (`parquet/src/column/reader/decoder.rs:371`). The `FIXED_LEN_BYTE_ARRAY` twin
  [#12498](https://github.com/apache/arrow-rs/issues/12498) is still open.
- [arrow-rs releases](https://github.com/apache/arrow-rs/releases): 60.2.0 (2026-11-21) is the
  newest, matching crates.io, and `main` is 240 commits past it. Its notes list many
  "error instead of panic" decoder fixes (e.g.
  [#12179](https://github.com/apache/arrow-rs/pull/12179),
  [#12215](https://github.com/apache/arrow-rs/pull/12215)). That fits Report 1 no longer
  reproducing on 60.2.0.
- [turso releases](https://github.com/tursodatabase/turso/releases): still no stable release
  after v0.8.4. The newest is v0.9.0-pre.9 (2026-12-07), so 7.2's SIGKILL sub-item is
  unchanged. [turso#13728](https://github.com/tursodatabase/turso/pull/13728), the `Busy`
  mapping for #13522, was **closed unmerged** on 2026-12-21 by the project's Autofixer bot
  (blocking review findings, no reply for 7 days), and #13522 remains open. #12714 and #7486
  are still open.

**Next (tomorrow).** Bump arrow/parquet as soon as a release after 60.2.0 ships, mirror
`weft-xbench`'s `=` pins (`DECISIONS.md` 2026-12-05 #1027 entry), and re-run the probe,
which should report zero contained panics. FRE-18's last sub-item is the owner's next CI run.
After that, the routine's next candidate is Phase 22 B-conn (#358). That one wants the owner's
word first, because it adds a public trait while the rc surface is frozen, even though
`docs/stability.md` freezes only the wire API and layout 2.

## 2026-12-25 — Routine: the pattern and correlation caches guarded against stale sets (Phase 22, MVCC)

**Why this item.** Phases 12–18 hold nothing the routine can work. What is open there is owner-gated, deferred past 1.0 (SEAL-IDEM's lost-write half), waiting on an arrow/parquet release after 60.2.0 (still none on crates.io today), or waiting on the owner's next CI run (FRE-18's archives job). Phase 19 does not fit the routine. SOA-19 is an 8 h soak, PAC-18's legs are workflow dispatches, and EVI-21 needs a quiet box, while the 1-minute load here was 16–34 on 16 cores. Phases 20–21 are the owner's. In Phase 22, B-conn wants the owner's word under the rc freeze. B-resilience's two open clauses are parked under Needs human (#984), and its line is stale: #984a, #984b and #985 have landed since the audit, so it needs a reconcile once #984 is decided. The open PR list was empty, and no branch or worktree names the cache guard.

**What landed.**
- `DatabaseCache::store_if_guard_generation(guard_key, generation, cache_key, value)` (`weftdb/src/types/cache.rs`): a store that one guard key's generation gates, so a family of ids shares one generation entry.
- `get_dictionary_pattern` takes the generation of the dictionary's list key before its transaction and caches through the guard. Every save already moves that key after its commit.
- `get_correlation`, `fetch_correlation_by_id` and `load_all_correlations` do the same on a new per-aspect `correlations_guard_{aspect}` key. The four correlation writers (`update_correlation`, `update_correlations`, `remove_correlation`, `remove_correlations`) move it after their commit.
- `remove_correlation` now drops the cached copy. Before, a by-id read after a removal returned the removed correlation (`a_removed_correlation_is_not_read_from_the_cache`, red before this change).

- Second increment: `update_correlation` and `update_correlations` take the guard's generation before their transaction and cache their copy through `DatabaseCache::replace_if_guard_generation`, which drops the key if another writer moved the guard meanwhile. That closes two writers of one correlation caching out of commit order, again with no per-id entry. `racing_updates_of_one_correlation_do_not_cache_the_older_version` races two updates per round. Against the old writer step it failed 1 of 3 runs, with 1 stale entry in about 1,280 rounds (`mutant-writer.log`). The race is real but rare, and the test is a weak detector of it.

**Evidence.** The two race tests pass with the guard. Against a plain-`store` mutant they each fail 3 of 3 runs: the pattern test with 8, 35 and 28 stale cache entries per 3 s run, and the correlation test with 1, 2 and 5. Logs: `/mnt/deepmem/Development/weftdb-routine/runs/20261225-025757/` (`mutant-pattern.log`, `mutant-correlation.log`, `t2.log`).

**Research** (read 2026-12-25).
- Nishtala et al., [Scaling Memcache at Facebook](https://www.usenix.org/system/files/conference/nsdi13/nsdi13-final170_update.pdf), NSDI 2013, §3.2.1 "Leases". A miss returns a 64-bit token bound to the key, and the set is refused if a delete has invalidated the token since. That is the "stale set" this run fixed. The same token, rate-limited to one per key every 10 s, cut a thundering-herd key set's peak database rate from 17K/s to 1.3K/s. WeftDB's guard is that token scoped to a family (a dictionary, an aspect), which trades extra misses for bounded state. Rate-limiting the guard's misses (the herd half) is not done here. Nothing measured says the dictionary read needs it.
- turso (GitHub API): still no stable release after v0.8.4. The newest is v0.9.0-pre.9 (2026-12-07). #12714 and #7486 are open, unchanged since 12-08. #13522 is open. [turso#14258](https://github.com/tursodatabase/turso/pull/14258), opened 2026-12-23 and not merged, fixes an MVCC statement compiled against the shared newest schema instead of the transaction snapshot's schema, which surfaces as `Database schema changed`. This run did not check whether any WeftDB path changes a schema while another connection's `BEGIN CONCURRENT` is open, so it adds no roadmap item. It is worth checking on the next turso bump.
- crates.io: `arrow` and `parquet` are still at 60.2.0 (2026-11-21), so the Phase 12 re-probe stays waiting.

**Next (tomorrow).** Site 4 (the retire-vs-copied-occurrence read) is still rated hard. Bump arrow/parquet when a release after 60.2.0 ships. Otherwise, the next routine candidate is reconciling B-resilience's stale line once #984's freeze question is answered.


## 2026-12-27 — Routine: the Windows-red correlation race test fixed, and arrow/parquet moved to 60.3.0 with zero decoder panics (Phase 22 MVCC, Phase 12)

**Why these items.** No PRs were open. The 2026-12-26 scheduled CI run on `main` (51957463864, at `60262df`) was red on one leg, `test (windows-latest)`. The failing test was `racing_updates_of_one_correlation_do_not_cache_the_older_version`, which this routine added on 2026-12-25. Nobody held the fix, so it was the top priority under the main-red gate. `fmt` and `build` passed locally, so the base was not broken for feature work. Then parquet/arrow 60.3.0 reached crates.io on 2026-12-26. That cleared the gate on the Phase 12 "re-run the probe" sub-item, which the 2026-12-23 run had named as the next step. The only related branch, `loop/parquet-602-1019`, last moved on 2026-12-05 and its work merged as #1027.

**What landed.**
- The race test failed on Windows with 244 rounds, 0 cached and 0 stale. Its "some round cached" check depended on how the two writers were scheduled, and on that runner they always overlapped. Two serial updates now prove that the guard caches what nobody races, and the racing rounds are staggered (`DECISIONS.md` 2026-12-27). A never-caching mutant fails the new test. An always-caching mutant passes both the new and the old race test (513/513 cached, 0 stale on this host), and the `cache.rs` unit test catches it. Linux only. **The owner's next CI run is the Windows proof.**
- arrow/parquet move to 60.3.0, with the `weft-xbench` pins and lock, the license bundle and the deny comment updated. The probe gives 11 contained panics on the 60.2.0 lock and 0 on 60.3.0. `parquet_mutation.rs` now fails on a contained decoder panic too, and it fails on the 60.2.0 lock with exactly 11. Logs: `/mnt/deepmem/Development/weftdb-routine/runs/20261227-025755/parquet-probe-60.{2,3}.0.log` and `harness-on-60.2.0.log`.
- Phase 22 B-resilience is reconciled. The 2026-12-25 handoff named it as the next docs step. Its 2026-12-02 audit text called the selector absent and the window extension partial, but #1038, PR #1057 and PR #1032 have shipped since. The line now has one sub-item per clause, and the parent stays open on the owner's call to close #984.
- `cargo deny` ran on the local 0.20.2 against a copy of `deny.toml` without the `expiry` key, which 0.20.2 cannot parse (CI's action uses 0.22.2). It passed, with the same 45 duplicate warnings as `origin/main`. The real `expiry` parse is CI's.

**Research** (read 2026-12-27).
- [arrow-rs 60.3.0 release notes](https://github.com/apache/arrow-rs/releases/tag/60.3.0) (published 2026-12-26) list [#12189](https://github.com/apache/arrow-rs/pull/12189), [#12369](https://github.com/apache/arrow-rs/pull/12369) and several other "error instead of panic" decoder fixes (#12474, #12549, #11136). They also list [#12517](https://github.com/apache/arrow-rs/pull/12517), which moves `bit_chunk_iterator` into a new `arrow-bit-utils` crate. Report 4's `BitChunks::new` assertion moved with it and is still there in 60.3.0 (`bit_chunk_iterator.rs:261-264`).
- [arrow-rs#12345](https://github.com/apache/arrow-rs/pull/12345), merged 2026-11-23 and shipped in 60.3.0, makes `chrono` a dev-only dependency of `parquet`, citing RUSTSEC-2026-0543 directly. `arrow-array` and `arrow-cast` still require `chrono ^0.4.40`. [arrow-rs#9183](https://github.com/apache/arrow-rs/issues/9183) ("Replace `chrono` w/ `jiff`") is open with 29 comments. On 2026-11-23 a maintainer welcomed a small `arrow-array` PR to start it, and on 2026-12-24 a contributor offered `jiff` support in `parquet_derive`. Nothing has merged in `arrow-array`, so RUSTSEC-2026-0543's ignore (expiry 2027-07-31) still has an arrow reason as well as the turso one. No roadmap item is added: the move is upstream's.
- [arrow-rs#12498](https://github.com/apache/arrow-rs/issues/12498), the `FIXED_LEN_BYTE_ARRAY` twin of Report 3, is still open.
- [turso releases](https://github.com/tursodatabase/turso/releases): still no stable release after v0.8.4. The newest is v0.9.0-pre.9 (2026-12-07). #12714, #7486, #13522, #9749 and [#14258](https://github.com/tursodatabase/turso/pull/14258) are all open. 7.2's SIGKILL sub-item is unchanged.

**Stop reason.** The remaining unheld items do not fit a routine run:
- #873 (B-conncache) is parked under the #238 freeze, Needs human. B-resilience is reconciled in this run: its three clauses shipped (#985 closed by #1032, the selector in #1038 and #1057), and only the owner's close-or-residue call on #984 is left.
- B-conn needs the owner's word (2026-12-23 note).
- Prometheus remote write adds a wire surface during the rc freeze.
- MVCC site 4 was re-estimated as hard on 2026-12-17.
- The TAG-12 freeze docs and Phases 19–21 are owner-gated or need a quiet box. The 1-minute load was 11–16 during this run.

**Next (tomorrow).** Check the owner's next CI run for the Windows leg of the race test. If the owner decides #873, #984 or B-conn, take that. Otherwise MVCC site 4's first slice: a fixture that seeds a legacy occurrence list and reads through `get_correlation` with the orphan cache bypassed, before any concurrency.

## 2026-12-29 — Routine: MVCC site 4 pinned, the Phase 22 MVCC line closed, per-stage spans reconciled (Phase 22, Phase 24)

**Site 4.** The copied-occurrence read is now pinned against `retire_correlation_occurrences`' one-transaction `DELETE`, as `copied_occurrence_retires_are_read_whole`. Three runs saw 0 torn lists. A mutant that deletes one row per transaction fails with 3,944 of 19,355 lists torn. The 2026-12-17 estimate of "hard" assumed the test had to go through the orphan cache. It does not: the cache stores exactly what `read_copied_occurrences` returns, so the test reads that function directly and drives the real retire through its dangling path. The details and the cache-ordering note are in `docs/research/mvcc-readonly-snapshot-audit.md`, "Site 4, pinned". That was the last open sub-item, so the Phase 22 MVCC line is ticked.

**Reconciled.** The Phase 24 line for per-pipeline-stage spans shipped on 2026-12-07 (`18875d3`, then `2a01f9b`/#1069), but it was never ticked, and #414 is still open. It is ticked now with that evidence.

**Research (turso, for the MVCC line and the Phase 16 SIGKILL gate).**
- tursodatabase/turso#12714 is still open, with no comments; it was last updated 2026-12-08. <https://github.com/tursodatabase/turso/issues/12714>
- **New: an upstream fix is in review.** tursodatabase/turso#13169, "core/vdbe: hold results that depend on an unfinished MVCC commit", opened 2026-12-04 and last updated 2026-12-24. It is open, with no review decision, and its body says `Closes #12714` and `Closes #7486`. <https://github.com/tursodatabase/turso/pull/13169>
  - Its diagnosis: a reader can read a row of a writer that is `Preparing`, which has an end timestamp but has not finished its commit. `op_result_row` hands that row to the client at once. If the writer then aborts, the reader has used rows that never committed. A transaction that ends with `ROLLBACK` never learns of the abort, which matches #12714's "ROLLBACK reports no error".
  - The fix: a statement that depends on a `Preparing` transaction yields instead of producing a row, and fails with `CommitDependencyAborted` if that transaction aborts. The PR measures +1.3% instructions per row on a 100,000-row scan (callgrind).
  - What it means here: once a release carries it, weftdb's #12714-shape tests should keep passing. A reader that hits the wait may now see `CommitDependencyAborted`, which none of weftdb's read paths retry today. Check that when the pin moves to a release containing #13169.
- **turso `0.9.0-pre.10` is on crates.io** (published 2026-12-14). It has a git tag but no GitHub release object, and the tag is 250 commits after `v0.9.0-pre.9`. The workspace pins pre.9. Moving the pin is a dependency update, so it is the owner's step. <https://crates.io/api/v1/crates/turso>, <https://github.com/tursodatabase/turso/tags>
- **The stable line is unchanged:** `0.8.4` (2026-11-20) is still "Latest" on the releases page. So the Phase 16 sub-item on lifting the Linux-only SIGKILL cells (tursodatabase/turso#7480) has the same status as on 2026-12-11. <https://github.com/tursodatabase/turso/releases>

**Not done, and why.**
- #873 is parked under the #238 freeze.
- B-conn (#358) needs the owner's word.
- Prometheus remote write adds a wire surface during the rc freeze.
- The TAG-12 freeze docs and Phases 19–21 are owner-gated or need a quiet box. The 1-minute load was 20–33 on 16 cores during this run.
- None of #873, #358 or #238 has changed since the 2026-12-27 run.

**Seen, not filed.** `cargo build` prints one manifest-level warning: `indexmap = "2"` in the root `[workspace.dependencies]` has no member that uses it, since #908 removed weftdb's use. It is a cargo warning, not a rustc one, so CI's deny-warnings does not see it. No roadmap item covers it, so this run left it alone.

**Next (tomorrow).** Nothing unheld and workable is left in Phases 19–22 without an owner decision. If #13169 merges, record which release carries it. If the owner decides #873, B-conn or the TAG-12 freeze-docs reading, take that.

## 2026-12-31 — Routine: SEAL-IDEM reconciled on #803's closure (Phase 12)

**Why this item.** Every other open item is in the state the 2026-12-29 run found: it is the owner's, frozen under #238, or gated on a stable turso release. The 2026-12-29 routine PR (#1097) is still open and unmerged, and it covers MVCC site 4. The SEAL-IDEM line in Phase 12 was still `[ ]`, and its text still said "the lost-write half is open". That text was written on 2026-11-22, but #803 has been closed as completed since 2026-12-02 (PR #971). No PR, branch or worktree touching #803 has moved in the last 7 days. The newest, `p12/legacy-caller-identity-sweep`, last moved on 2026-12-01.

**What landed.** The line is split into three sub-items (`DECISIONS.md` 2026-12-31):
- The collision half (#849) is ticked.
- "No shipped caller reuses one `DatasetId`" is ticked, on weft-tui #970/#974 and PR #971's sweep.
- The facade-level A-B-A under a reused id stays open, deferred past 1.0.

Re-run on main `779a5bb`: `legacy_caller_identity` 3 passed, `legacy_seal_tests` 21 passed, and weft-tui's two A-B-A tests passed. Logs are in `/mnt/deepmem/Development/weftdb-routine/runs/20261231-025741/`.

**Research** (read 2026-12-31).
- [crates.io `turso`](https://crates.io/api/v1/crates/turso): stable is still `0.8.4`. Three more pre-releases are out: `0.9.0-pre.11` and `pre.12` (both 2026-12-29) and `pre.13` (2026-12-30). The workspace pins `pre.9`. 7.2's SIGKILL sub-item (#7480) is unchanged, because it waits on a stable release.
- [turso v0.9.0-pre.13](https://github.com/tursodatabase/turso/releases/tag/v0.9.0-pre.13) and pre.12: the release bodies hold only installer and checksum text, with no change list. They do not say whether a given fix is in. Read the git history before moving the pin.
- [tursodatabase/turso#13169](https://github.com/tursodatabase/turso/pull/13169) ("hold results that depend on an unfinished MVCC commit", closes #12714 and #7486) is still open and unmerged. One maintainer approved it on 2026-12-14, and the last activity was a bot review on 2026-12-24. It is in none of the pre-releases. [#12714](https://github.com/tursodatabase/turso/issues/12714) is open.
- crates.io [`arrow`](https://crates.io/api/v1/crates/arrow) and [`parquet`](https://crates.io/api/v1/crates/parquet): `60.3.0` (2026-12-26) is still the newest, and it is what the workspace already uses.

No roadmap item is added. Nothing read today clears a gate.

**Next (tomorrow).** Decide where SEAL-IDEM's deferred sub-item lives. Once it moves to a post-1.0 phase, SEAL-IDEM can be ticked. That is the owner's call. If #13169 merges, record which pre-release carries it, and check the read paths for `CommitDependencyAborted` (the 2026-12-29 note). Otherwise the routine's next work waits on owner decisions: #873, B-conn, or the TAG-12 freeze-docs reading.
