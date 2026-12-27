# WeftDB Roadmap

One checklist, in phases. Each phase starts only when the phase before it is done, and nothing in a phase depends on an item in a later one. Item IDs (`7.2`, `6.1`, `S17`, `FRE-9b`, …) are stable and match DECISIONS.md, issues and PRs. Prose, measurements, audit notes and research notes are in [docs/roadmap-notes.md](docs/roadmap-notes.md).

Phases 1–11 are complete and are summarized in prose; the item IDs they name still match DECISIONS.md, issues and PRs. In the open phases, sub-items run top to bottom under their parent.

Phases 1–11 record shipped work. Phases 12–21 lead to 1.0.0. Phases 22–30 follow 1.0.

## Phase 1 — Benchmark thesis and foundations

**Complete.** Phase 1 set out the benchmark thesis and built the foundations everything else stands on. The design-partner stand-in datasets, willingness-to-pay hypotheses and a methodology document were published before any performance claim. The first `axum` server shipped `POST /api/v1/interpolate` over `splimes` 1.0, ILP and batch ingest, downsample and aggregation, point, stored-range and single-instant reads, maintenance and an HTTP catalog. It took Parquet and CSV in, put Arrow and Parquet out, paged stored-range reads by cursor, and exported Prometheus histograms, OpenTelemetry traces and `/metrics`.

The control plane settled on Turso (0.4 → 0.6 → 0.8.1, with plain `INTEGER PRIMARY KEY` for MVCC). It gained online `VACUUM INTO` backups with a concurrent-write-safe verifier and a background daemon, restore and a drill exposed at the API, and exact `n_change()` row accounting. The storage groundwork landed as well: the UTC time policy (**4.1**), preserved legacy MVCC logs (**S1**), a durable I/O layer with fault points and a power-cut simulator (**S2**), and store-wide sweep isolation (**S4**). On the read and reduction side it delivered the integer-native downsample path, streaming and batch point lookups, windowed range reads, `weft-reduce` (mergeable DDSketch, cross-segment downsample, size-targeted compaction), per-segment partials at seal time, and the first Compression v2 codecs realised on disk (Gorilla+RLE, bit-packing, scaled-integer, FOR, an f64 best-of selector, cascades, FastLanes layout). Test infrastructure was made reliable: GPU flakes, a rustc ICE and link OOMs were root-caused, and `cargo test --workspace` completes. The one unfinished line, Months 3–4 hot-path optimization, moved to Phase 25.

## Phase 2 — Lock the store shapes (was W0)

**Complete.** Phase 2 (W0) locked the store shapes later work depends on. The splimes-1, legal and durability branches landed on main (**INT-0**), and storage v2 gained hardened open (**S3**), atomic backup publish with a manifest, retention and drill hygiene plus the backup-label grammar (**S5**, **SEC-1**), schema v2 with `IndexTxn`, write poison and root-relative frame paths (**S6**), a persistent per-aspect id allocator with commit and maintenance locks (**S7**), and legacy rows-mode hygiene (**S18**). Decision 1 recorded the shapes S6 and S7 rely on.

The phase also stood up the release pipeline (**PAC-1a**), the canonical tag types (`TagSet`, `SeriesKey`, `SeriesSelector`) with frozen caps (**TAG-1**), and the security process, including private vulnerability reporting, which is now on.

## Phase 3 — Baseline release, server split, goldens (was W1)

**Complete.** Phase 3 (W1) cut the v0.1.0 baseline (**PAC-4**, a GitHub release) and froze what it wrote: golden frames, sidecars and persisted encodings (**FRE-3**) and a fixture set written by the v0.1.0 binary (**X-FX**). Crates got per-crate versions, a single edition, a publish split and package hygiene (**FRE-1**); `ValueKind` became open with a provenance scope (**TAG-3**); and the server was split into `manage.rs` and `main.rs` (**X-SPLIT-SRV**) with a configuration-registry skeleton (**PAC-5a**).

Write-once maintenance landed in two parts (**S8**, **S9**). On the evidence side, README commands and links were checked (**EVI-1**), bench runs got a manifest (**EVI-3**) and `--sparse`/`--scale` workloads (**EVI-9**), and the soak harness got its skeleton (**SOA-1**).

## Phase 4 — Error contract, frame format, portable builds (was W2)

**Complete.** Phase 4 (W2) fixed the external contracts. Every error goes through one envelope and code table (**X-ERR**); aspect names are encoded and validated at declare (**X-NAME**); a storage-engine panic fails stop (**ROB-2**); and frames have a registry with the v7 envelope (**X-FRAME**). The durable write-once seal assigns segment ids at commit (**S10**). Builds became portable: a stripped dist profile with a third-party licence bundle (**PAC-1b**), library crates that impose no global allocator or wgpu features (**PAC-3**), the crate publishing split, Linux binaries on a glibc 2.28 baseline (**PAC-2**), and `weft-server import-rows-mode` for 0.1.x data (**FRE-14c**).

Benchmark evidence became automated: a nightly regression workflow with `weft-bench compare` (**EVI-5**), `bench/claims.json` checked in CI (**EVI-2**), the artifact pipeline (**EVI-4**), an ingest workload over `SegmentStore` with the UCI loader (**EVI-6**) and benchmark adapter v2 part I (**EVI-8A**). The soak harness gained preflight, device resolution, run metadata and secret redaction (**SOA-2**), an open-loop scheduler with HDR interval logs (**SOA-3**), and a deterministic workload model (**SOA-4**).

## Phase 5 — Gate, serve path, input domain (was W3)

**Complete.** Phase 5 (W3) put the gate and the serve path in place. Routes live in a sealed registry with a frozen scope table and a fail-closed gate (**SEC-3**), and every request goes through one HTTP/1.1 serve path with pre-auth listener limits (**SEC-4**, absorbing ROB-23's caps). Rollups moved into `segment_index.db`, folded into the seal and swap transactions (**S11**); decimals are bounded (**ROB-6**); and the library gained stored-range interpolation with input caps (**EVI-10A**).

Benchmark adapter v2 was finished (**EVI-8B**), and the soak harness gained its ingest client (**SOA-5**) and Linux system samplers with contamination flags and a strict-mode flush check (**SOA-12**).

## Phase 6 — Auth, config, ILP fix (was W4)

**Complete.** Phase 6 (W4) added auth, strict configuration and recovery. The server gained a rustls/ring TLS listener (**SEC-5**) and API keys with Bearer auth, a keys file and `keygen` (**SEC-6**); configuration became strict with a store filesystem check (**PAC-5b**). Startup recovery, quarantine with a TTL, the fsck endpoint and the `/ready` report shipped (**S12**), along with an idempotent atomic ingest entry point in the library (**S13**).

Robustness work contained panics, supervised daemons through a `Daemons` registry and added `weftdb::exec` (**ROB-3**), and hardened frame decoding (**ROB-8**). ILP series merging was fixed (**TAG-0**), the stored WeftDB benchmark adapter landed (**EVI-11**), and the soak oracle core was built (**SOA-6**).

## Phase 7 — Ingest wiring, whole-store backup, legacy seal (was W5)

**Complete.** Phase 7 (W5) wired HTTP ingest into the segment store (**S14**) and made backups whole-store: hard-linked frames (**S16**) with a manifest covering items 7.3/7.4 and the Turso backup residue. Partial sidecars moved to v4 (**S15**), and legacy aspects became seal-backed (**S19**). Ingest gained admission control (**ROB-10**), a no-panic lint with a `Result` API in `weft-arrow` (**ROB-4**), an exact-case compute vocabulary with no silent narrowing (**FRE-5**), and immutable declarations with scale rules and schema read-back (**FRE-7b**).

On security, startup ordering, the exposure matrix, the auth-off guard and metrics auth landed (**SEC-8**), along with exposure and secrets hygiene (**SEC-10**). Evidence work added DuckDB adapter part I (**EVI-13**), a report renderer with generated honesty sections (**EVI-15R**) and honesty pages part I (**EVI-16**). The soak harness gained window digests with an oracle self-test (**SOA-7**) and a failure deck with recovery windows, a SIGTERM verdict and a maintenance driver (**SOA-8**).

## Phase 8 — Durability CI, store split, scheduler (was W6)

**Complete.** Phase 8 (W6) made durability testable and split the store. A change log replaced the per-timestamp unbatched queue for seal-backed aspects (**S20**). Crash-matrix CI, a subprocess SIGKILL soak (**SOA-9**, `crash_kill9`), a durability benchmark and a re-baseline landed together (**S21**). `segment_store.rs` was split into `open`/`read`/`seal`/`maint`/`stats` (**X-SPLIT-STORE**), after which weftdb's read sites moved to the frame-reader API with typed errors (**TAG-4**). The maintenance scheduler shipped with compaction on by default and a per-aspect circuit breaker (**ROB-19**), followed by admission part II (**ROB-11**). Point reads and downsample skip all-null segments and pages (**4.3** quality pruning).

The server gained strict request parsing (**FRE-6b**), key reload (**SEC-7**), an audit log (**SEC-9**), aspect-name traversal regression tests (**SEC-11**), and an operator CLI with an exit-code contract and store identity at startup (**PAC-7**). The soak harness added derived-read checks (**SOA-10**) and server hooks (**SOA-14**). Evidence work added DuckDB adapter part II (**EVI-14**), backup health metrics with catch-up-free ticking (**EVI-18**), and measured backup, restore and recovery costs (**EVI-25**).

## Phase 9 — Security and packaging close; Weft-Bench, SDKs and GPU flagship land (was W7)

**Complete.** Phase 9 (W7) closed security and packaging and landed the benchmark suite, the SDKs and the GPU flagship. On security and limits: the scope pin and `GET /api/v1/version` (**FRE-12b**); bounded stored downsample and point lookups (**ROB-13**); ingest decode bounds with `400 not_finite` (**ROB-7**); GPU configuration, compute limits, interpolation provenance and metrics (**ROB-16**); a probe-only admin listener (**ROB-23r**); the legacy queue-consumer panic fix (**ROB-5**); and security acceptance (**SEC-13**), covering TLS, API keys with basic RBAC, and the audit log. Packaging shipped the offline `weft-server restore` CLI (**PAC-13**), a Docker image with a container smoke test (**PAC-9**), and a systemd unit with host-install CI (**PAC-11**). RPO/RTO is documented against the measured snapshot cadence (**EVI-19**), and the soak harness gained a backup lane with final restore verification (**SOA-11**).

Weft-Bench shipped as `weft-bench` and `weft-xbench`, with a fair protocol and adapter-fairness rules (#393), reports, a Grafana dashboard and a pooled cross-engine run against DuckDB, ClickHouse, InfluxDB 3, QuestDB and TimescaleDB (#140–#150, #505–#508). The first cross-engine report and its approved narrative followed (**EVI-15**). Tracing gained stored-read `.serialize` spans and a seal-path index span with `rows_changed`, and the server gained `/bench/runs`. The Python and Rust SDKs, Arrow Flight, Grafana integration and R/Arrow workflows shipped between 2026-11-03 and 11-04. The GPU flagship delivered streamed stored interpolation (#572, #585), interpolate-on-read with single-instant lookup and extrapolation (**B-interp**), startup hardware calibration for `Backend::Auto`, shortest round-trip float widening (#553, #575), the GPU economics, conformance and end-to-end benches (#569, #573, #586), opt-in multi-GPU (#584), mmap segment reads (#587) and a device-memory soak (#583). Command batching (5.1) and async handles (5.2) were measured and dropped. With this phase, the Month 1, Month 2 and Months 4–5 milestones closed.

## Phase 10 — Tags core (was W8)

**Complete.** Phase 10 (W8) built the tags core. The library gained store options, a generated configuration reference and a registry scan (**PAC-6**). Recovery learned the frame error classes (**TAG-9**). The series table, catalog and layout marker landed (**TAG-5**), followed by the tagged seal (**TAG-7**), series-partitioned maintenance with multi-plan swaps (**TAG-6**) and library series reads (**TAG-8**). Single-series reads prune in SQL (**4.3** tag pruning, #158), reconciliation skips identical rows, and upserts key on `timestamp + K` (**4.6**). A disk guard with a headroom API and space gauges shipped (**ROB-17**): it logs the `507 insufficient_storage` refusal once per transition, reports on `/ready`, and admits ingest bodies against their reserved size (ROB-18 phase 1, #681).

Stored-value text and one float-input rule now cover every ingest format (**FRE-8b**). OpenAPI is generated from the route table, committed and drift-checked in CI (**FRE-9a**). A mutation harness covers frames, sidecars and Parquet (**ROB-9**). Security documentation, the config schema and upgrade notes were written (**SEC-14**), and the multi-arch image was published after API auth (**PAC-10**). The phase also added honesty pages part II (**EVI-17**), the layout-1 to layout-2 upgrade test (**FRE-13**), the SoakReport with the R1–R8 SLO evaluator, coverage floors and an honesty section (**SOA-13**), and the nightly soak workflow with nightly-to-nightly comparison (**SOA-15** parts 1 and 3, #616).

## Phase 11 — Tag read surface, tag gate flip, compaction closes (was W9 shipped lanes and W10)

**Complete.** Phase 11 (W9 and W10) put tags on the HTTP surface and closed compaction. The HTTP read surface for tags shipped (**TAG-10**), followed by tagged HTTP ingest and the tagged-write gate flip (**TAG-11**), which completed **B-tags** (TAG-5 through TAG-11). Upgrades got UPGRADING.md and compat legs A (upgrade) and C (rollback after writes) (**PAC-14a**, absorbing FRE-19), plus a soak upgrade lane (**SOA-16**). Maintenance gained cancellation, RAII cleanup guards and minimal metrics (**ROB-21**). The pagination contract was frozen (**ROB-15**), STABILITY.md set the semver policy and release-criteria wording (**FRE-15**), and operator documentation was written (**PAC-15**).

The phase also cleared the remaining loose ends. The stale README status was fixed (#682). Two bit-exactness test failures were fixed with serde_json `float_roundtrip`, its parse cost was measured, and `weft-server` and `weftdb` now run standalone in CI. The seven slow `weft-orchestration` tests were bounded and #402 closed. `weft-orchestration` gained per-pipeline signal state (#673) and bounded-window threshold detectors (#692), and was published (2026-11-10). `weftdb` gained a lossless `OccurrenceLog` for dictionaries (#612, #699), and idle close with heap trim for memory per database file (#699).

## Phase 12 — Close the pre-beta lanes (was W6, W8 and W9 open items)

- [x] Run D-S21's privileged power-loss validation (sudo: dm-log-writes or a QEMU hard reset) *(owner)* (2026-12-17: ticked — tart power-loss validation PASS 3/3 on the Mac, 0 acknowledged rows lost, quarantine empty, fsck clean, `previous_clean_shutdown=false`; artifact `power-loss-tart-acceptance.tar.gz` on the v1.0.0-beta.1 release, sha256 `291ab0ce…`, verified against the three verdict.json files. Tart ruled equivalent by Justin 2026-12-17, DECISIONS.md 2026-12-17. Caveat: artifact embeds no commit hash; server version 1.0.0-beta.4 matches acceptance commit `f3b4bd34`.)
- [x] read lane: **X-READ** Read-time newer-wins merge across overlapping segments, per series
- [x] maint lane: **ROB-20** Maintenance resource limits, k-way merge, re-split of oversized frames (byte budget #765 + disk-guard reserve #761 + per-op time budget #781; `merge_k_way` #772; output re-split #773. The time budget is honoured between swaps only, and one already-oversized segment is not auto re-split)
- [x] open lane: **ROB-22** Suspect-frame policy and background-decode crash-loop breaker
- [x] L-INGEST: **ROB-18** Two-phase ingest admission, total body deadline, panic mapping by phase
- [x] **FRE-10a** Contract tests: probes, compute endpoints, metrics and roles
- [x] **ROB-14** Cgroup-aware memory budget with per-request reservations *(ROB-14 cut 4 (#827): every manual maintenance entry point (`reconcile_aspect`, `reconcile_store`, `squash_aspect`, `compact_aspect`) and the purge path (`reconcile_tick_purge_expired`) consult the memory budget. `fsck_store` is excluded by judgement (repair is exactly when a budget refusal is worst); quarantine purge endpoints are excluded as lightweight metadata operations that do not allocate memory proportionally. The daemon tick budget check was already present in cut 3 — cut 4 threads it through the manual operator-triggered endpoints and the purge path. Ingest-path HTTP budget test added (#796 acceptance).)*
- [x] Restoring *into a chosen new root* over HTTP (7.3) (#213, 2026-11-14: `POST /api/v1/storage/restore/into?label=...&name=...` into `WEFT_RESTORE_BASE_DIR`; the offline drill at `weft-server/src/restore.rs` is unchanged)
- [x] Store-side row-level TTL/expiry (prerequisite for the SOA-15 TTL lane) *(cut 1 shipped 2026-11-15 in #752: the policy, the read-path filter and a report-only sweep; cut 2 shipped 2026-11-16 in #775: `purge_expired` drops whole segments whose every row is expired, and the reaper unlinks them; cut 3, the environment switch, landed in #784 for issue #783: the `WEFT_ROW_TTL` env var, the settings entry and the config-schema docs; cut 4, the daemon call site, shipped 2026-11-17 in #786 for issue #785: `reconcile_tick_purge_expired` in `weft-server/src/reconcile_daemon.rs` calls `SegmentStore::purge_expired` on the daemon's own tick and records the sweep, so expiry no longer waits for an operator call; with `NoExpiry` the tick is a recorded no-op)*
- [x] Real-filesystem ENOSPC test for #656 on the injectable space source (#694 merged)
- [x] **Measurement bulk ingest routed through the `.weftseg` seal** *(part 1 shipped 2026-11-16: the two legacy bulk writers that do not read the stored range first were routed through the seal store, and the aspect's own latest-timestamp read was fixed to consult it. #768 then made new legacy aspects seal-backed by default, with `WEFT_LEGACY_DEFAULT_STORAGE=rows` as the opt-out, so a fresh deployment writes sealed frames through every ingest entry point)*
- [x] **CI**
- [x] Packaging (1.0 minimum)
- [x] **Row-TTL purge defects** *(found 2026-11-17 by a read-only audit of #776; the three defects landed 2026-11-19/20 — #797 and #798 through PR #810, #799 through PR #822 — and the daemon call site they gated landed in PR #786 (issue #785): `reconcile_tick_purge_expired` runs the expired-row sweep from the reconcile daemon loop)*
  - [x] **TTL-PURGE** Dropping an expired segment must not bring back the values it superseded in a surviving overlapping segment (#797, 2026-11-19: `purge_aspect_held` keeps a wholly-expired segment on disk when its `[min_ts, max_ts]` extent overlaps a surviving segment of the same series, so a plain read cannot revert to superseded values)
  - [x] **TTL-PURGE** An aspect with more than 32 series with expired segments can be purged, and partial drops are counted (#798, 2026-11-19: the swap plans are applied in chunks that stay inside the store's per-transaction plan ceiling, and the sweep report counts the aspects and segments it actually dropped)
  - [x] **TTL-UNIT** The row TTL carries a unit instead of being a bare number read in each aspect's own time unit (#799, 2026-11-19: `RowExpiryPolicy::Ttl` carries a `TimeUnit`, `WEFT_ROW_TTL` takes an `ns`/`us`/`ms`/`s` suffix with bare = seconds, and the read filter and the purge sweep share one cutoff rule)
- [x] **Legacy seal routing defects** *(found 2026-11-17 by a read-only audit of #769, #770 and #780; these gated the seal-backed default in #768, which landed as PR #777 on 2026-11-17 — the sub-item below is what is left)*
  - [x] **SEAL-COUNT** The count of a seal-backed aspect agrees with what a range read returns after a batch rewrites a timestamp (#800, 2026-11-19: `ingest_batch_with_gate` now folds overlapping clusters with `SegmentStore::reconcile_overlaps` after every ingest, so the segment index stays overlap-free and the rollup count equals the read)
  - [x] **SEAL-REPLACE** `replace_measurements_in_range` and `compress()` never write to the unread rows file of a seal-backed aspect (#801, 2026-11-19: the rows-mode-only entry points refuse up front with `Error::SealBackedRejected` when the aspect is seal-backed; `set_compression_config` and `capture_new_measurement_chunk` are covered by the same guard)
  - [x] **SEAL-DUP** The replace-not-append rule for duplicate timestamps is documented and pinned by a test (#802)
  - [ ] **SEAL-IDEM** A reused `DatasetId` cannot lose a write or fail on a CRC-32 collision (#803; 2026-11-22: **split — the collision half is closed, the lost-write half is open** — the collision half landed as #849 (PR #850, squash `c3379fc`): the key is now `legacy:{dataset_id}:{payload_digest}:{count}` with a 128-bit SHA-256 prefix (`weftdb/src/types/legacy_seal.rs:178`), so a distinct batch is no longer dropped behind a 32-bit checksum; the caller-identity half is deferred past 1.0. The payload-derived key `legacy:{dataset_id}:{payload_crc}:{count}` (`weftdb/src/types/legacy_seal.rs:178`) is inherited state stored on disk (`ingest_ledger.key`, `weftdb/src/types/segment_index.rs:1102`) and pinned by its landed tests; `ingest_batch_with_gate` (`:315`) already carries a required token for identity-aware callers, but the legacy facades that still derive the key take no token, so making a repeat of byte-identical content seal twice would break the deduplication those tests exist to protect)
- [ ] Make the ghcr.io weftdb package public after PAC-10's first push *(owner)*
- [ ] Write or approve the honesty-page narrative *(owner)*
- [ ] Report the three `parquet` 60.0.0 decoder panics and the `arrow-buffer` 60.0.0 panic upstream to apache/arrow-rs *(owner: outward-facing)*
  - [x] Re-checked on the pinned 60.2.0 (2026-12-23, `routine/weftdb-2026-12-23`: of ROB-9's 14,156 mutants, 9 still panic with Report 2's message and 2 with Report 3's, and Reports 1 and 4 are not reached. Upstream closed #6255 by #12369 and #12129 by #12189, both merged to arrow-rs main and not yet released, and both filed by third parties. Only Report 4, library hardening, is left to file. `docs/upstream/arrow-rs-parquet-60-panics.md`)
  - [x] Re-run the probe on the first arrow/parquet release after 60.2.0, which should carry #12189 and #12369, and expect zero contained panics (2026-12-27, `routine/weftdb-2026-12-27`: the workspace moves to arrow/parquet 60.3.0, whose release notes list both fixes. The same 14,156 mutants give 11 contained panics on the 60.2.0 lock and 0 on 60.3.0, and none escaped containment. Report 4's `BitChunks::new` assertion moved to `arrow-bit-utils` and is still there. `docs/upstream/arrow-rs-parquet-60-panics.md`)
- [x] What `float_roundtrip` costs a whole JSON compute or ingest request *(measured 2026-11-16: below what CI can resolve at whole-request granularity — the parse figure predicts 0.34 ms on a 20,000-value request against arm-to-arm swings of 0.58 ms and 6.07 ms, both in the wrong direction; the parse-only +17 ns/value (≈ 1.42×) stays the cost statement, and `docs/roadmap-notes.md` records both dispatches. A resolvable answer needs a self-hosted runner with a warm target directory.)*
- [x] Flaky under GPU contention: `gpu_memory::tests::the_pool_stays_bounded_and_stable_on_a_real_gpu`
- [x] Guard the `#[serial]`-above-`#[test]` ordering (#726, 2026-11-13: the guard reads the keyed `#[serial(key)]` form too and requires a test attribute in the same attribute block; either position in that block serialises, so the "above" ordering is no longer enforced)

## Phase 13 — Contract candidate (was W9 gates and W11)

- [x] **7.3 Corruption detection** (D-S12 + ROB-8/9/22 + HTTP restore) (2026-11-20 audit: every named component is closed. D-S12 landed 2026-10-29 (`DECISIONS.md:3570`) — startup recovery, quarantine with TTL (`weftdb/src/types/quarantine.rs`) and the fsck endpoint (`weft-server/src/routes.rs:967` `POST /api/v1/storage/fsck`, scope `maintain`); ROB-8 frame decode hardening (#265), ROB-9 mutation harness for frames, sidecars and Parquet (#315) and ROB-22 frame-fault policy verification (#446) plus the suspect-frame policy and background-decode crash-loop breaker (#720) are closed; restoring into a chosen new root over HTTP landed 2026-11-14 (#213, `POST /api/v1/storage/restore/into?label=…&name=…` → `WEFT_RESTORE_BASE_DIR/<name>`)
  - [x] D-S12 startup recovery, quarantine with TTL, the fsck endpoint and the `/ready` report (Phase 6; `POST /api/v1/storage/fsck` in `weft-server/src/routes.rs`; `startup_recovery_quarantines_a_corrupt_frame`, `fsck_rebuilds_a_row_whose_length_is_stale`)
  - [x] ROB-8 hardened frame decoding (Phase 6; `weft-server/tests/frame_fault.rs`)
  - [x] ROB-9 mutation harness over frames, sidecars and Parquet (Phase 10; `weft-arrow-store/tests/parquet_mutation.rs`, `weft-physical-type/tests/mutation.rs`)
  - [x] ROB-22 suspect-frame policy and decode crash-loop breaker (Phase 12, #740; `suspect_frame_policy_tests`, `types::quarantine::tests`)
  - [x] Restore into a chosen new root over HTTP (Phase 12, #739; `weft-server/tests/restore_into.rs`)
- [x] **7.5 Compaction** with query consistency, cancellation, and resource limits (ROB-19/20/21) *(reconciled 2026-11-17 by the routine from its parts, all shipped; the evidence tests below were re-run on `435553e` and pass. The limits ROB-20's line states carry over: the time budget is honoured between swaps only, and one already-oversized segment is not auto re-split.)*
  - [x] Query consistency: readers never error or see a merged member beside its output (`swap_tests::a_reader_looping_during_merges_never_errors_or_sees_a_member_beside_its_output`), with read-time newer-wins across overlapping segments (X-READ, Phase 12)
  - [x] Cancellation: ROB-21 (`MaintenanceCancel` on the store-wide sweeps, RAII guards, maintenance metrics; `segment_store::cancel_tests`, `weft-server/tests/maintenance_busy.rs`)
  - [x] Resource limits: ROB-19 scheduler with per-aspect breaker, and ROB-20 byte, disk-reserve and time budgets with `merge_k_way` and output re-split (#765, #761, #781, #772, #773)
- [x] **Compatibility tests** (FRE-13 + PAC-14a) (2026-11-16, #240: legs A and C are on main and green — run 43759178987 at `8b00486` succeeded, and all ten `weftdb/tests/compat_v010.rs` tests report `ok` in `test (ubuntu|windows|macos)`, including `v010_compat_fre13_upgrade_contract` (leg A: a store the real v0.1.0 binary wrote, read by this build) and `v010_compat_fre13_rollback_after_writes_loses_nothing` (leg C); `UPGRADING.md` and `compat/releases.toml` pin v0.1.0. The third leg those files name, `binary` — a released binary reading a store this build wrote — still has **no** runner: that gap is #762, and it is not claimed by this line.)
- [ ] Ship honesty pages *(2026-11-22: EVI-16 (#277) and EVI-17 (#319) are closed and `HONESTY.md` is on main, so the pages themselves are shipped; what is left is the owner narrative, which is the project owner's to approve, so this box stays unchecked)*
- [x] Move the T7 reference drive (`/mnt/weftbench`) to a 10 Gbps port before calibration *(owner)* (#334)
- [x] **FRE-9b** OpenAPI: storage and operator endpoints — the last change before the beta tag
  - [x] Extend the release tag grammar to `vX.Y.Z-beta.N` (`TAG_RE` in `scripts/release/verify.sh`)
- [x] **FRE-10b** Contract tests: storage and operator endpoints, plus coverage
- [ ] **TAG-12** Multi-series crash matrix, fan-out and TSBS benchmarks, fixtures, freeze docs
  - [x] Multi-series ingest crash cell: `kill-ingest-tagged` in `Failure::ALL` (2026-11-17, `routine/weftdb-2026-11-17`: three tagged series of one aspect, per-series acknowledged-rows and exactness gate, resume to whole; `crash_matrix_tests` passes it at seeds 5 and 6, and a wrong-series read mutant fails it. Linux only, like the other SIGKILL cells, until tursodatabase/turso#7480 is fixed)
  - [x] Tagged `kill-compaction` and `corrupt-segment` cells (2026-11-17, `routine/weftdb-2026-11-17`: `kill-compaction-tagged` (every series exact after a SIGKILLed compaction, `fsck` clean, rerun exact) and `corrupt-segment-tagged` (served rows are their own series' values, losses are quarantined, at most one series loses rows); each fails a wrong-series mutant through the CLI. The matrix is six cells, and its CI runtime with the three tagged cells is not yet measured)
  - [x] The matrix's CI wall-clock, measured, and each tagged cell sized to its untagged twin's work (2026-12-05, `routine/weftdb-2026-12-05`, #979: two hosted runs spent 93 and 56 min in cells, 78% of it in the three tagged cells, and the job took 109 and 65 of its 120 minutes; `weft-bench --failure-tagged-rows` and `scripts/crash-matrix.sh --tagged-rows`, default a third of `--rows`, now feed each of the three series 33,334 rows; a test pins that a tagged cell given `tagged_rows: Some(150)` runs exactly as one given `rows: 150`, and a mutant that ignores the field fails it; `scripts/crash-matrix.sh` also runs from a configured Cargo target directory now, and a local `--rows 3000` run passed all six cells)
  - [x] Confirm on the first `crash matrix` run after that lands that the job finishes well inside its 120-minute cap, then close #979 (2026-12-08: confirmed — crash-matrix run 47926901803 on the #1025 branch head 52173adf, whose tree e65a80a1 is identical to what landed on main as 0c99a18e, finished success in 48 min, down from 109 and 65 min before the fix; #979 already closed 2026-12-05.)
  - [x] Fan-out benchmark (one tagged write or read across many series) *(2026-12-02: ladder run published as bench/claims.json entry fan-out-2026-12-02, PR #981; the --fan-out bugfix in the same PR. The arm landed 2026-11-22 in `weft-bench/src/fan_out.rs` behind `--fan-out`)*
  - [x] TSBS tag-grouped query suite in `weft-xbench` (`--tsbs` reads only `host_0` today; `single-groupby-*`, `double-groupby-*`, `lastpoint`, `high-cpu-*` group by `hostname`) (2026-12-07: ticked — every child done: load, answer, timed phase, per-series read, other engines, and the four gated query groups.)
    - [x] Every host's ten `cpu` fields loaded, and the six `single-groupby-*` variants and `lastpoint` answered in process as the reference (2026-11-21, `routine/weftdb-2026-11-21`: `weft-xbench/src/tsbs.rs` `load_cpu`, `TsbsCpu`, `TsbsQuery`; one-minute buckets as TSBS's generated SQL has them, not the README's "every 5 mins")
    - [x] WeftDB answers the same seven queries from a store tagged by `hostname`, equal to the reference (2026-11-21, `routine/weftdb-2026-11-21`: `weft-xbench/src/weft.rs` `TsbsWeft`; a test over 10 hosts × 720 readings, and an inclusive-end mutant fails it. Not timed; `lastpoint` reads each series whole)
    - [x] A timed `weft-xbench` TSBS-query phase with the reference gate in the report, over the full TSBS file on a quiet host *(2026-12-06: the phase and its gate are in, what is left is the quiet-host release run. The fixture is `/mnt/weftbench/tsbs/cpu-only.lp`, 207,025,857 bytes and untracked, and the debug-profile run at `e7e29c65` cost 8 min 20 s with about 7 min of that in the first reference replay, so the run is a host job scheduled into a quiet window, not a CI leg.)* (2026-12-07: ticked — both children done; the quiet-host release run ticked under Justin's CPU-pressure ruling, DECISIONS.md 2026-12-07.)
      - [x] The phase and its gate: `--tsbs-queries` times `--reps` seeded instances of each of the seven queries over the whole file, gates every answer against the reference, and reports them as schema v9's `tsbs_queries` (2026-11-23, `routine/weftdb-2026-11-23`: `weft_xbench::run_tsbs_queries`, `TsbsCpu::instances`; a mutated-reference test fails the gate on every instance; a debug run over `/mnt/weftbench/tsbs/cpu-only.lp` passes all seven on a busy host, timings unpublished)
      - [x] A release-build run over the full file on a quiet host, published as a report artifact *(2026-12-06: CI cannot be that place — a per-PR leg would take roughly 45 minutes per leg on a shared runner that cannot tell when it is quiet, and the fixture is not in the tree. The quiet-host run and its published report are the deliverable; `docs/roadmap-notes.md` 2026-12-06 records the shape and the earlier loaded-host figures.)* (2026-12-07: ticked under Justin's CPU-pressure ruling — DECISIONS.md 2026-12-07; release-profile run 37 s, all fifteen queries PASS over 100 instances, CPU pressure 0.05–2.6 %, load 12.92 → 12.47.)
        - [x] A release-build run over the whole file, every query gated on 100 instances, recorded as a non-claim (2026-12-07, `routine/weftdb-2026-12-07`: all fifteen answerable queries PASS over 10 hosts and 604,810 readings in 37 s; load 12.5–12.9, CPU pressure ≤ 2.6 %, ticked 2026-12-07 under the CPU-pressure ruling (DECISIONS.md); figures and the evidence path in `docs/roadmap-notes.md` 2026-12-07. The run also exposed and fixed a wrong weftdb version in the report's `engines` list)
    - [x] A per-series latest-row read in `SegmentStore`, so `lastpoint` stops reading every series whole (TSBS's TimescaleDB `lastpoint` is a `LATERAL … ORDER BY time DESC LIMIT 1` per host); benchmark it against today's full-range read first (2026-12-07: ticked — both children done: the read + bench, and the quiet-host latest_read run under Justin's CPU-pressure ruling.)
      - [x] The read, its bench, and `lastpoint` on it (2026-11-25, `routine/weftdb-2026-11-25`: `SegmentStore::read_latest_of` reads only the instant the index gives as the series' greatest `max_ts`, newer-wins, and falls back to the whole series if that instant reads empty; six tests pin it equal to the whole-series read's last row, and a "newest segment only" mutant fails one; `weftdb/benches/latest_read.rs` compares it with the whole-series read at 1, 8 and 64 segments; `TsbsWeft::lastpoint` uses it. Measured on a loaded host only, so no figure is published)
      - [x] Run `cargo bench -p weftdb --bench latest_read` on a quiet host and record the figures (with a `bench/claims.json` entry if a doc quotes one) *(2026-12-06: the run completed on this host and its own load lines read `load=22.46 23.86 25.95` at the start and `20.72 23.63 25.41` at the end, so it is not the quiet-host measurement this box asks for. The figures went to `docs/roadmap-notes.md` as a non-claim, with no `bench/claims.json` entry. Box stays for a single-digit-load run.)* (2026-12-07: ticked under Justin's CPU-pressure ruling — DECISIONS.md 2026-12-07; two runs, load 9.05 → 11.16 and 8.90 → 10.94, CPU pressure 0.05–2.6 %.)
        - [x] Two runs at a 1-minute load of 8.9–11.2, CPU pressure ≤ 2 %, recorded as a non-claim (2026-12-07, `routine/weftdb-2026-12-07`: `read_latest_of` repeats within 4 % between runs, at 2.70/2.78 ms, 408/405 µs and 210/202 µs for 1, 8 and 64 segments; `whole_series_last` moved 32 % at one segment. `docs/roadmap-notes.md` 2026-12-07; the end-of-run load was not single-digit, box ticked 2026-12-07 under the CPU-pressure ruling (DECISIONS.md))
    - [x] The other engines' TSBS SQL (TSBS's own per-engine generators), each checked against the reference (2026-12-07: ticked — all four children done: TimescaleDB, ClickHouse, QuestDB via #999, and the QuestDB report marks.)
      - [x] TimescaleDB: `--tsbs-queries --timescale URL` loads the file in TSBS's loader layout (`tags` table, `cpu` hypertable of `double precision` fields, 12-hour chunks, TSBS's default indexes) and answers all fifteen query types with the SQL TSBS's TimescaleDB generator writes, gated against the reference on the same seeded instances as WeftDB (2026-12-01, `routine/weftdb-2026-12-01`: `weft_xbench::tsbs_timescale`, `run_tsbs_queries_timescale`; `double-groupby` asks `sum` and `count(*)` beside TSBS's `avg` and gates on them, and refuses an `avg` that is not `sum / count`; a live test against TimescaleDB 2.31.0 / PostgreSQL 17.11 passes every instance and fails every instance of mutated data, and a `lastpoint` `ASC` mutant fails it. Timings unpublished)
      - [x] ClickHouse: `--tsbs-queries --clickhouse URL` loads the file in TSBS's ClickHouse loader layout (its old `MergeTree(created_date, (tags_id, created_at), 8192)` clause kept) and answers all fifteen query types with TSBS's ClickHouse SQL, on the same seeded instances with each window floored to the second as TSBS writes it, gated on that window (2026-12-01, `routine/weftdb-2026-12-01`: `weft_xbench::tsbs_clickhouse`, `run_tsbs_queries_clickhouse`, `TsbsArm::asked`; TSBS's `ANY INNER JOIN` runs with `any_join_distinct_right_table_keys = 1`, since the default collapses `double-groupby` to one row per host, timescale/tsbs#278; a live test against ClickHouse 26.10.3.7 pins both, and an unfloored-window mutant fails it. Timings unpublished)
      - [x] QuestDB: `--tsbs-queries --questdb ADDR` loads the file over QWP into the table TSBS's QuestDB loader ends up with (`SYMBOL` `hostname`, `LONG` fields, day partitions) and answers all fifteen query types with TSBS's QuestDB SQL on whole-second windows, each gated against the question that SQL asks (2026-12-03, `routine/weftdb-2026-12-03`: `weft_xbench::tsbs_questdb`, `run_tsbs_queries_questdb`, `TsbsArm::reference`; `cpu-max-all` is gated by hour of the day and `groupby-orderby-limit` on its earliest five minutes (`TsbsCpu::groupby_orderby_limit_earliest`), and `double-groupby` drops the `GROUP BY` QuestDB 10.1.0 refuses beside `SAMPLE BY` (`DECISIONS.md` 2026-12-03); a live test against QuestDB 10.1.0 passes every instance and fails every instance of mutated data, and a latest-five `groupby-orderby-limit` mutant fails it. Timings unpublished)
        - [x] Mark QuestDB's `cpu-max-all-*` and `groupby-orderby-limit` rows in the `tsbs_queries` report as answering a different question, before any QuestDB timing is published (2026-12-03, `routine/weftdb-2026-12-03`: the rendered report marks those `questdb` rows † and says why, from `tsbs_questdb::asks_another_question`; the JSON rows carry no flag, schema v9 unchanged)
    - [x] `double-groupby-*`, `high-cpu-*`, `cpu-max-all-*` and `groupby-orderby-limit` (2026-12-01 reconcile: every TSBS devops variant named here is gated in the timed phase by the three sub-items below)
      - [x] `cpu-max-all-1`, `cpu-max-all-8`, `high-cpu-1`, `high-cpu-all` and `groupby-orderby-limit`, gated against the reference in the timed phase (2026-11-25, `routine/weftdb-2026-11-25`: `TsbsCpu::{cpu_max_all, high_cpu, groupby_orderby_limit}` and `TsbsWeft`'s answers, defined from TSBS's TimescaleDB generator; a mutant per query fails its tests; a debug run over `/mnt/weftbench/tsbs/cpu-only.lp` passes all twelve queries on a busy host, timings unpublished)
      - [x] `double-groupby-1`, `-5` and `-all`, gated against the reference in the timed phase (2026-11-27, `routine/weftdb-2026-11-27`: `TsbsCpu::double_groupby` and `TsbsWeft::double_groupby`; the mean is compared as the exact rational sum / count, and the store's own `avg` must equal that sum ÷ count as `bigdecimal` divides (`DECISIONS.md` 2026-11-27); an inclusive-end mutant and an `avg` mutant each fail the store test)
      - [x] `cpu-max-all-32-24`, gated against the reference in the timed phase when the file holds at least 32 hosts (2026-11-29, `routine/weftdb-2026-11-29`: `TsbsQuery::IF_ANSWERABLE` and `TsbsCpu::queries`, which add it after the other fifteen and leave it out with TSBS's reason on the 10-host reference file; a debug run over a `tsbs_generate_data --scale=32` file of two days (552,992 readings) passes all sixteen query types on 5 instances each, on a busy host, timings unpublished)
  - [ ] Tagged fixtures and freeze docs
    - [x] A checked-in tagged store that later builds must keep reading (2026-12-09, `routine/weftdb-2026-12-09`: `weftdb/tests/fixtures/tagged_v2_store/`, written through `SegmentStore::ingest` at layout 2 / `0008_upsert_keys` — two aspects, six tagged series beside series 0, a paged, a nullable and an overlapping tagged frame; `weftdb/tests/tagged_store_fixture.rs` opens a copy three times and requires the reads the writing build recorded, with no frame rewritten, and a fresh store written the same way must read the same; a flipped frame byte and a wrong-series read mutant each fail it. Scope chosen by the routine, `DECISIONS.md` 2026-12-09)
    - [ ] Freeze docs: what the tagged surface freezes (frame series-key envelope, `series` catalog, tag caps and separators, selector semantics), in `docs/stability.md` — needs the owner to confirm this reading of "freeze docs" first
- [x] **ROB-24** Limits and overload evidence; frozen configuration documentation
- [x] **SOA-15** part 2: TTL lane

## Phase 14 — Beta tag (was W11)

The changes up to this point ship first as **v0.4.0** (breaking weftdb API change in #897); the beta tag comes after it.

- [x] Approve and push the **v1.0.0-beta.1** tag on FRE-9b's merge *(owner)* (2026-12-01: tag pushed on `210e9869`, release published)
- [x] **FRE-16** CI compatibility gates: OpenAPI breaking-change check, fixture guard, golden coverage
- [x] **7.6 Quotas/limits** (ROB-14 + ROB-24 evidence; ROB-14 closed in cut 4 (#827), evidence doc updated in #930)
- [x] **Panic audit on server paths** (ROB-2/3/4 + ROB-24)

## Phase 15 — Calibration (was W11)

- [x] **SOA-17** Calibration on a pre-grown store, frozen acceptance profiles, `scripts/crash-soak.sh` — on the beta tag (2026-12-11: ticked — paced Mac calibration run from `d5286da4` PASS, publishable, no overrides, soak elapsed 36000.46 s; artifact `soa-17-calibration.tar.gz` on the v1.0.0-beta.1 release, verified against EVI-4; Darwin evidence ruled in by Justin 2026-12-11, DECISIONS.md 2026-12-04 entry. This run is the drift baseline.)

## Phase 16 — Durability acceptance and legal review (was W12; W13 counsel)

- [x] **Phase 7 acceptance run** (24 h, published as a benchmark artifact) (2026-12-17: both children done — SOA-18 2026-12-13, power-loss 2026-12-17)
  - [x] **SOA-18** 24 h acceptance run on the reference SSD, published as an artifact (2026-12-13: ticked — Mac run from `f3b4bd34` PASS, soak elapsed 86400.44 s, drift within frozen tolerances vs the SOA-17 baseline, quiesce passed; only overrides duration/ticks 36000→86400, ruled the run's definition not a disqualifier, DECISIONS.md 2026-12-13. Artifact `soa-18-acceptance.tar.gz` on the v1.0.0-beta.1 release.)
  - [x] Run the privileged power-loss validation on the acceptance commit *(owner)* (2026-12-17: ticked — tart power-loss validation PASS 3/3 on the Mac, 0 acknowledged rows lost, quarantine empty, fsck clean, `previous_clean_shutdown=false`; artifact `power-loss-tart-acceptance.tar.gz` on the v1.0.0-beta.1 release, sha256 `291ab0ce…`, verified against the three verdict.json files. Tart ruled equivalent by Justin 2026-12-17, DECISIONS.md 2026-12-17. Caveat: artifact embeds no commit hash; server version 1.0.0-beta.4 matches acceptance commit `f3b4bd34`.)
- [x] Legal review of competitor benchmark-publication terms + codec licenses (2026-12-18: ticked — Justin directed "Mark legal review complete and move forward"; DECISIONS.md 2026-12-18.)
  - [x] Review each competitor's benchmark-publication terms (kdb+ especially)
  - [x] **Open with counsel:** Amazon FOR (US 11,308,093), Tiger Data, SAP (before 6.2), **WEFTDB** trademark clearance, the benchmark policy (2026-12-18: ticked — Justin directed "Mark legal review complete and move forward"; DECISIONS.md 2026-12-18.)
  - [x] **Codec patent/licence gate (owner decisions 2026-10-08).** (2026-12-18: ticked — Justin directed "Mark legal review complete and move forward"; DECISIONS.md 2026-12-18.)
    - [x] **Default FOR codec and the Tiger Data family: with counsel.** (2026-12-18: ticked — Justin directed "Mark legal review complete and move forward"; DECISIONS.md 2026-12-18.)
    - [x] **The 2026-10-08 routine's advisory codecs: not yet reviewed, and ungated.** (2026-12-18: ticked — Justin directed "Mark legal review complete and move forward"; DECISIONS.md 2026-12-18.)
    - [x] **SAP family: review before the 6.2 design.** (2026-12-18: ticked — Justin directed "Mark legal review complete and move forward"; DECISIONS.md 2026-12-18.)
    - [x] **Package licence metadata: mitigated by the relicense; the expression is with counsel.** (2026-12-18: ticked — Justin directed "Mark legal review complete and move forward"; DECISIONS.md 2026-12-18.)
  - [x] **With counsel** (Licensing/legal): Amazon US 11,308,093 against the default FOR codec, the Tiger Data family, the SAP family, **WEFTDB** trademark clearance, the benchmark policy (2026-12-18: ticked — Justin directed "Mark legal review complete and move forward"; DECISIONS.md 2026-12-18.)
  - [x] Settle the counsel items (codec patents, **WEFTDB** trademark, benchmark policy) before rc.1 *(owner)* (2026-12-18: ticked — Justin directed "Mark legal review complete and move forward"; DECISIONS.md 2026-12-18.)

## Phase 17 — Freeze (was W13)

- [x] **7.2 WAL & crash consistency** (crash matrix, kill test and power-loss run green) (2026-12-17: ticked — tart power-loss validation PASS 3/3 on the Mac, 0 acknowledged rows lost, quarantine empty, fsck clean, `previous_clean_shutdown=false`; artifact `power-loss-tart-acceptance.tar.gz` on the v1.0.0-beta.1 release, sha256 `291ab0ce…`, verified against the three verdict.json files. Tart ruled equivalent by Justin 2026-12-17, DECISIONS.md 2026-12-17. Caveat: artifact embeds no commit hash; server version 1.0.0-beta.4 matches acceptance commit `f3b4bd34`.) The SIGKILL-restriction child below stays open on its own terms.
  - [ ] Lift the Linux-only restriction on the SIGKILL crash cells once a **stable** `turso` release carries the fix for tursodatabase/turso#7480 (PR #9770, merged 2026-11-19; on 2026-12-09 it is in v0.9.0-pre.9 but not in stable v0.8.4 — `docs/roadmap-notes.md` 2026-12-09. 2026-12-11: still no stable release after v0.8.4, but #1075 moved the workspace pin from 0.8.1 to 0.9.0-pre.9, which contains #9770; whether a pre-release pin is enough to lift the restriction is the owner's call — `docs/roadmap-notes.md` 2026-12-11)
- [x] **FRE-18** rc.1 freeze cut and layout-2 baseline fixtures; the OpenAPI breaking-change check blocks *(2026-11-22: the checker and its rc.1 baseline shipped — PR #839 merged 2026-11-20 as `ecb0744`, with hardening follow-ups #843/#845 — so what is left of this line is the freeze cut itself and the layout-2 baseline fixtures)* (2026-12-23: closed — freeze cut #1087/#1088 and rc.1 fixture set #1089 landed, and CI #2079's `pinned release archives` job passed on main `ea8d40e5`, checking the v0.1.0, v1.0.0-beta.4 and v1.0.0-rc.1 archives against their pins; every child below is ticked)
  - [x] A layout-2 baseline fixture set written by a released layout-2 server, pinned, and the gate that reads it (2026-12-19, `routine/weftdb-2026-12-19`: `compat/fixtures/v1.0.0-beta.4/`, written by a `weft-server` built from the `v1.0.0-beta.4` tag through `scripts/compat/make-layout2-fixtures.sh` — four aspects, overlapping CSV/JSON/ILP batches, a reconciled and a squashed aspect, nulls in a scaled column, three tagged series, the backup and its drill, and every read that server answered; `weftdb/tests/compat_layout2.rs` opens it with no migration and replays 11 recorded reads exactly, before and after a write by this build; a record mutant and a tag-swap mutant each fail it; pinned in `compat/releases.toml` with the `upgrade` leg, `rollback`/`binary` declared unexecuted — `DECISIONS.md` 2026-12-19)
  - [x] The rc.1 freeze cut, and the same set written by the rc.1 release (`scripts/compat/make-layout2-fixtures.sh --tag v1.0.0-rc.1`) once the owner pushes that tag (#349) (2026-12-22: freeze cut #1087 + version-sync #1088, main `2b6e1180`; v1.0.0-rc.1 published 2026-12-22; `compat/fixtures/v1.0.0-rc.1/` written by the published release archive's own `weft-server`, pinned in `compat/releases.toml` with the `upgrade` leg; `compat_layout2.rs` now replays both the beta.4 and rc.1 sets — `DECISIONS.md` 2026-12-22)
  - [x] Fetch the v1.0.0-beta.4 archive in CI's `pinned release archives` job as well (it names `--version 0.1.0` today), so the beta.4 pin's digests — taken from GitHub's asset metadata — are checked against the bytes on every PR (2026-12-23: #1091 extended the job to every pin, and CI #2079 ran it green — see the confirmation child below)
    - [x] The job fetches every pin's Linux archive (v0.1.0, v1.0.0-beta.4, v1.0.0-rc.1), checks each `weft-server`, and asks the two layout-2 binaries for `--version` (2026-12-23, `routine/weftdb-2026-12-23`: `.github/workflows/ci.yml` `archives`; the layout is read from `scripts/release/stage.sh` at each tag; actionlint 1.7.12 with shellcheck clean, `test_leg_coverage.py` reasons and `UPGRADING.md` updated; `DECISIONS.md` 2026-12-23)
    - [x] Confirm on the owner's next CI run that `pinned release archives` passes: the routine downloads no archives, so the job has not run yet (2026-12-23: confirmed — CI #2079 on main `ea8d40e5`, dispatched after #1091 merged `[skip ci]`; the job fetched and verified all three pinned archives in 15 s. The run's only failure was `test (macos-latest)` never acquiring a hosted runner in five attempts; no code or test failure)

## Phase 18 — Release candidate (was W13)

- [x] Approve and push the **v1.0.0-rc.1** tag on FRE-18's merge *(owner)* (2026-12-22: owner directed rc.1 and approved publishing the prerelease to create the tag; tag at `2b6e1180`, release published with binaries and SHA256SUMS)
- [x] **Public surface declared and frozen** (2026-12-22: wire API + storage layout 2 frozen at v1.0.0-rc.1, OpenAPI breaking-change checker blocking against the rc.1 baseline; CLI/config/clients/Flight/Grafana experimental into 1.0 — `docs/stability.md`)

## Phase 19 — RC verification on release artifacts (was W14)

- [ ] **SOA-19** RC soak on the rc release artifact in the shipped default config (8 h, or 24 h)
- [ ] **EVI-21** 1.0 evidence run at the rc: strict claims, cross-engine matrix re-run
- [ ] **PAC-18** Dress rehearsal: compatibility matrix with the N-1 leg, container and systemd jobs on the rc

## Phase 20 — 1.0 claims and release notes (was W14 and W15)

- [x] Every performance claim in the README links to a benchmark artifact
- [x] Upgrade procedure exercised against the pinned previous release (v0.1.0, layout 1 → 2); rollback-after-writes is a documented non-goal for 1.0 (FRE-16)
- [ ] Write or approve the 1.0 release notes and upgrade notes before the cut *(owner)*
- [x] **EVI-22** README 1.0 project status, badge and versions *(2026-12-22: badge, version strings and Status section moved to rc.1; Phase 21 table/badge flip to 1.0 remains at the cut)*

## Phase 21 — 1.0.0 (was W15)

- [ ] README *Project status* table updated to reflect 1.0 and the status badge changed from `pre-beta`
- [ ] **PAC-18** Cut 1.0.0: binaries, image, release notes
  - [ ] Approve and push the **v1.0.0** tag *(owner)*
- [x] **Semver policy + `CHANGELOG.md`**, starting from the first tagged pre-release

## Phase 22 — Connectors and ingest interop

- [ ] **B-conn** Vendor-neutral connector trait + registry
- [ ] **B-ilp** ILP/Influx interop connector crate — audited 2026-11-22 (#359, `docs/research/ilp-interop-audit.md`): inbound interop is real (own parser crate, four HTTP ILP endpoints, `write_ilp` in both SDKs, precision mapping), outbound *to a vendor* is absent (no InfluxDB client in `Cargo.lock`, no connector trait, no UDP), while outbound ILP **serialization** now exists — `LineRecord::to_ilp` at `weft-line-protocol/src/lib.rs:633` and `impl std::fmt::Display for LineRecord` at `:638`, added by `6b92b27` for #866, which closed 2026-11-23; the audit's 2026-11-22 sentence that no function in the repo produces ILP text was true when written and is now superseded, and the line stays unticked because the connector crate (#867) and the vendor-side transport are still absent. Prerequisite #358 (B-conn trait) is filed and unassigned, follow-ups #866 writer / #867 connector crate / #868 round-trip suite / #869 docs + examples.
- [x] **B-rest** REST facade remainder — audited 2026-11-22 (#360, `docs/research/rest-facade-audit.md`): the facade covers 79 routes across 10 scopes; the library work it did not expose is now all shipped (#878 row-TTL expire, #879 manual segment split, #880 metadata repair + rollup backfill, #881 series resolution + tag lookup), and the `interpolate_range_f64` optimization is deliberately library-only.
  - [x] #878 row-TTL expire (`POST /api/v1/storage/{aspect}/expire`, scope `maintain`; `weft-server/src/routes.rs:969`)
  - [x] #879 manual segment split (`POST /api/v1/storage/{aspect}/split`, scope `maintain`; `weft-server/src/routes.rs:970`)
  - [x] #880 metadata repair + rollup backfill (`POST /api/v1/storage/metadata/rebuild`, `POST /api/v1/storage/{aspect}/metadata/rebuild`, `POST /api/v1/storage/rollups/backfill`, scope `maintain`)
  - [x] #881 series resolution + tag lookup (`GET /api/v1/storage/{aspect}/series`, scope `read`; `weft-server/src/routes.rs:937`)
- [ ] **B-resilience** Write retry, size-tiered write selector, interpolation window extension — audited 2026-12-02 (`docs/research/write-retry-audit.md`): write retry is **implemented** at the pager-transaction, queue-write and index-transaction layers inside `weftdb` (six retry sites with exponential backoff, jitter, and bounded budgets), but the client SDK does not retry writes; size-tiered write selector is **absent** — every write path uses the same frame target and concurrency regardless of batch size, segment size, or cardinality; interpolation window extension is **partially bounded** (output-grid cap `WEFT_MAX_INTERPOLATE_POINTS` checked before any read, plus knot cap `MAX_KNOTS` checked during the read) but no adaptive, density-based extension mechanism exists. Box stays unticked because two of the three clauses are absent or partial.
- [ ] **B-conncache** Complete the cached-connection migration — audited 2026-11-22 (PR #870, `docs/research/cached-connection-audit.md`): the process-wide `CONNECTION_DATABASES` cache and its idle sweep exist and already cover the sub-aspect databases; since shipped: a read-only cache for rows-mode opens (#871, PR #935) and calling `close_idle_databases` from the server loop (#872, PR #947); what is left is a per-path `Database` singleton (#873). (#871 done: a separate `ROWS_MODE_DATABASE_CACHE` in `rows_mode.rs` caches read-only handles, MVCC-isolated from `CONNECTION_DATABASES`. Write legs and #872's closer still miss this cache, so the roadmap line stays unchecked.) Left unchecked on purpose — #873 changes public surface while the #238 freeze is open; **2026-11-29**: #871 shipped here as PR #935 (`1cff406`), closing that issue, so the lane is no longer wholly the owner's; #872 shipped here as PR #947 (`17794843`), closing that issue — `reconcile_tick_idle_sweep()` runs from the maintenance daemon (`weft-server/src/reconcile_daemon.rs`) under `WEFT_IDLE_HANDLE_SWEEP_SECS` (default 300 s, `0` disables; `DEFAULT_IDLE_HANDLE_SWEEP_SECS` in `weft-server/src/startup/daemons.rs`), so a maintenance pass closes stale handles without needing a cache lookup; #873 is still blocked on the `Arc<Database>` facade decision while the #238 freeze holds. Box stays unticked — the migration is not complete end-to-end (`docs/roadmap-notes.md`, 2026-11-29 entry "The connection-reuse lane after #871")
- [ ] Grafana → Prometheus remote write/read (if monitoring) → R/Arrow workflows
  - [ ] **Prometheus remote write/read**: a remote-write series is a metric plus a label set
- [ ] Lean on production MVCC concurrent writes for concurrent ingest + catalog updates under load
  - [x] Property test: 8 concurrent writers, a concurrent declaration and a store-wide sweep, every acknowledged row read back exactly once (2026-12-01, PR #982: `weft-server/tests/concurrent_ingest_catalog.rs`)
  - [x] The same assertions under load (2026-12-15, `routine/weftdb-2026-12-15`: two `#[ignore]`d shapes in `weft-server/tests/concurrent_ingest_catalog.rs`, 128 writers × 25 one-point POSTs with four concurrent declarations and back-to-back sweeps, once at the default write budget and once behind a 2 KiB one; three local runs of the first and one of the second pass, the second with 1,261 `503` refusals retried, and a mutant that counts a `503` as acknowledged fails it; in process through the router, not the binary — `docs/roadmap-notes.md` 2026-12-15)
  - [x] Check whether any control-plane transaction relies on a read-only `BEGIN CONCURRENT` snapshot holding a multi-row invariant, which tursodatabase/turso#12714 (open) shows can break under concurrent writers (`docs/roadmap-notes.md` 2026-12-15) *(2026-12-17, `routine/weftdb-2026-12-17`: all 68 production sites the 12-15 heuristic marked "no write" classified in `docs/research/mvcc-readonly-snapshot-audit.md`. 13 turn out to write, 49 have no invariant across rows, and 6 read rows that one transaction writes together. The dictionary read is pinned by `concurrent_dictionary_saves_are_read_whole`, which saw 0 torn in 256,486 reads against 109,920 concurrent saves; a split-save mutant fails it. The single-pattern read did not hold one snapshot and failed with "database is locked" under a concurrent save; it is fixed (`a_pattern_read_by_id_sees_one_stored_form`))*
    - [x] Pin the two other insert-together pairs in the same shape: a correlation and its `correlation_error_rates`, and an event and its `event_manifestations`, each read back by id while other inserts commit (`docs/research/mvcc-readonly-snapshot-audit.md`, site 3) *(2026-12-17, `routine/weftdb-2026-12-17`: `concurrent_correlation_updates_are_read_whole` and `concurrent_event_writes_are_read_whole`, 0 torn in four runs each; a split-write mutant fails each)*
    - [ ] Pin a correlation's copied-occurrence read against `retire_correlation_occurrences`' one-transaction `DELETE`, which could leave a partial legacy list in the orphan cache (site 4) *(re-estimated 2026-12-17 as hard: retire runs once per process, and the process-wide orphan cache answers all but about one read per retire cycle, so a useful test needs the orchestration fixture, re-seeding and a way past that cache; `docs/research/mvcc-readonly-snapshot-audit.md`)*
    - [x] Decide whether `get_dictionary_pattern`'s per-pattern cache (and `get_correlation`'s, which has the same shape) gets a generation guard: today a read that overlaps a save can re-cache the pre-save copy until its TTL; the guard costs a never-pruned generation entry per id (`DECISIONS.md` 2026-12-17) *(2026-12-25, `routine/weftdb-2026-12-25`: guarded, without the per-id cost. A read takes the generation of a family guard (the dictionary's list key for a pattern, a per-aspect key for a correlation) and caches through `DatabaseCache::store_if_guard_generation`; every save moves the guard after its commit. `a_pattern_read_overlapping_a_save_does_not_cache_the_older_form` and `a_read_overlapping_an_update_does_not_cache_the_older_version` pass, and fail 3 of 3 runs against a plain-`store` mutant (8–35 and 1–5 stale cache entries per 3 s run). The same run found that `remove_correlation` never dropped the cached copy (`a_removed_correlation_is_not_read_from_the_cache`) — `DECISIONS.md` 2026-12-25)*
    - [x] Two concurrent `update_correlation`s of the **same** correlation can still cache in the reverse of their commit order: each writer stores its own copy after its commit, unguarded against the other writer *(found and closed 2026-12-25, `routine/weftdb-2026-12-25`: each writer takes the aspect guard's generation before its transaction and caches through `DatabaseCache::replace_if_guard_generation`, which drops the key instead if another writer moved the guard meanwhile, so there is no per-id entry. `racing_updates_of_one_correlation_do_not_cache_the_older_version` passes. Against the old writer step it failed only 1 of 3 runs (1 stale entry in about 1,280 raced rounds), so it is a weak detector of a rare race — `DECISIONS.md` 2026-12-25)*
    - [x] Fix `get_processed_event`/`get_processed_events`: they select `FROM processed_events`, a table no schema creates (the processed-events database holds `events`), so both fail on every store; found by the #12714 audit, and nothing in the workspace calls them (`docs/research/mvcc-readonly-snapshot-audit.md`) *(2026-12-17, `routine/weftdb-2026-12-17`: both read `events`/`event_manifestations` through the shared `read_event`; the list is generation-guarded and the writers invalidate it; `processed_events_read_back_what_was_written`, red before with "no such table")*
    - [x] A clear or cleanup of unprocessed or processed events drops the cached list but not the per-event entries, so a by-id read after a clear can return a cached event; needs the ids collected in the clearing transaction or a prefix invalidation in `DatabaseCache` *(2026-12-17, `routine/weftdb-2026-12-17`: the four clears/cleanups read the ids they delete in their own transaction and drop each entry after the commit; both event tests were red before with "the cached event survived the clear")*
- [ ] **S17** Relaxed durability mode with synced_epoch watermark *(optional for 1.0)*

## Phase 23 — Online ingest

- [ ] **7.1 Online ingest**
  - [ ] **B-poll / B-retry / B-register** Scheduled polling daemon, at-least-once retry buffer, runtime source registration
  - [ ] **B-dedup** Event-UUID idempotency ledger + delete-after-success queue

## Phase 24 — Commercial hardening and paid beta

- [ ] Security
- [ ] Compliance readiness
- [ ] Packaging
- [ ] Observability
  - [ ] Add end-to-end timing spans (per-pipeline-stage spans)
- [ ] SDKs — Rust → Python → TypeScript → R/Arrow
- [ ] Licensing/legal
  - [x] **Contribution terms: DCO or CLA, the contributor's choice.**
    - [ ] **Enforce it (owner, once on main):** `cla-signatures` branch, `cla-v1` tag and its ruleset
  - [ ] Still open: open-core vs commercial split; customer-data handling
- [ ] Buyer calls that test the willingness-to-pay hypotheses
- [ ] Encryption at rest (AEAD pager) for catalog/metadata/pipeline-state DBs
- [ ] **Backup 7.4 residue (b) — incremental / WAL-streaming backup** beyond the full `VACUUM INTO`
- [ ] **Backup 7.4 residue (b) is UPSTREAM-GATED, not an open design question (research 2026-09-23)**
- [ ] **Backup cost residue (a) — the root cause is documented upstream, and it is per-call fsync + TRUNCATE checkpoint (research 2026-09-23).**
- [ ] **Backup cost residue (b) — (i) MEASURED 2026-10-08: `synchronous=OFF` is NOT a material win.**
- [x] **Backup cost residue (c) — DO NOT reach for Turso's experimental passive checkpoint.** (#377)
- [ ] **Backup cost residue (d) — evaluate an `sqlite3_rsync`-style page-delta replica.**
- [ ] Triggers (`BEFORE/AFTER/INSTEAD OF` + `WHEN`)
- [ ] Dynamic auth tokens as closures
- [ ] `UPDATE … FROM`, aggregate `FILTER`, `INDEXED BY`, `NULLS FIRST/LAST`
- [ ] Month 6 — Commercial beta

## Phase 25 — Reduction, sketch, codec and benchmark research

- [ ] Months 3–4 — Hot-path optimization: batch-ingest rewrite, minimized `BigDecimal` hot-loop use, typed-array interpolation streaming; establish whether storage or conversion is the dominant bottleneck (moved from Phase 1, 2026-11-13)
- [ ] **ALP now has a FROZEN wire layout to mirror — do not invent a container (research 2026-09-23).**
- [ ] **Set the ALP acceptance bar from upstream's own ablation, and be willing to DECLINE.**
- [ ] **GPU-decode ALP — retarget to G-ALP (DaMoN'25), and decide the exception layout BEFORE the CPU ALP block is frozen on disk.**
- [ ] **NEXT — UDDSketch (uniform guarantee under collapse):**
  - [x] The sketch itself, as a library type (2026-11-11)
  - [x] A bench for the cost against `DdSketch` (2026-11-11)
  - [x] The accuracy each collapse costs on real data (2026-11-11)
  - [ ] Repeat the timing figures on a quiet host with pinned cores before citing any of them
  - [x] **Research (2026-11-11) — TimescaleDB's default percentile aggregate is a UDDSketch, so it is the like-for-like comparison.**
  - [ ] Decide whether the `sketch_p*` reductions take it (owner-gated; needs a sidecar version step)
- [ ] **Research (2026-10-11) — the exact TWA is now a measurable differentiator.**
- [ ] **POSITIONING ALERT — WeftDB's precision wedge now has a direct competitor (research 2026-09-23).**
  - [ ] **NEXT — the remaining 6.3×:**
    - [x] **DONE (2026-10-09) — the `avg` division was the biggest piece of `reduce_scaled`**
  - [ ] **NEXT — the sidecar build.**
  - [ ] *(original item)* **a `ScaledI64`-native reduction fast path in `weft-reduce`**
- [ ] **BENCHMARK HYGIENE — the synthetic ingest corpus flatters WeftDB, by a lot (measured 2026-07-23).**
  - [x] Audit the other `weft-bench` workloads' generators for the same class of flattery *(audited 2026-11-20, #396 → `docs/research/bench-generator-audit.md`)*
    - [ ] **NEXT — a representative storage generator, or real-corpus defaults.**
    - [ ] **FOUND (2026-10-09) — `sketch_p99`'s published ~2.6× speed-up over exact `p99` was the generator's.**
      - [ ] **Research (2026-10-09) — a cheaper sketch index, if the sketch format is ever revised.**
      - [ ] **Positioning (2026-10-09) — exact percentiles are a differentiator against QuestDB.**
      - [ ] **NEXT — select on the mantissas when a partial is not merged.** (#401)
- [x] **Adopt the TSM-Bench QUERY SPEC (not the repo) as Weft-Bench's external comparison workload.**
- [ ] **Research (2026-10-09) — DuckDB has a native linear-interpolation arm**
- [ ] **NEXT — (3c) materialized tiers, remaining**
- [ ] **Positioning — WeftDB's `.weftpart` sidecar IS the "incremental materialized view", and mergeable DDSketch is its edge (this run's research)**
- [ ] **NEXT — materialize the sidecar at a coarser DEFAULT + adopt sketches**
- [ ] **NEXT — default target for the compaction daemon**

## Phase 26 — Compression v2: lossless typed codecs

- [ ] **6.1 Lossless typed codecs**
  - [ ] **Possible future: a patent-clear codec in a new crate.**
  - [ ] **Evaluate Pcodec as an integer/f64 codec + bench baseline — now with the upstream numbers (research 2026-07-23)**
    - [ ] **SCOPE CORRECTION (research 2026-09-23): evaluate pco for the COLD TIER and as a bytes/point ceiling — not as the hot-path value codec.**
    - [ ] **The real prize in pco may be its MODE DETECTION, not its format.**
    - [x] **DONE (2026-10-08, advisory) — factor a timestamp column's common multiple (pco's `IntMult`) before DoD packing.**
      - [ ] **NEXT — realize the common-multiple factor as a timestamp codec flag (owner sign-off: headline bytes/point change).**
  - [ ] **f64-codec adopt: target ALP, not Chimp128/Elf — the state of the art.**
  - [x] **DONE (2026-10-08) — Use the `alp` crate to get the ALP adopt benchmarked, rather than hand-rolling it first.**
    - [ ] **ALP adopt as `VAL_CODEC_ALP` — owner sign-off (headline change).**
    - [ ] **NEXT — realize the decimal-exponent FOR as `VAL_CODEC_DFOR` (owner sign-off: headline bytes/point change).**
    - [ ] **Re-decide the transposed layout now that the linear baseline is honest — RECOMMEND RETIRING `VAL_CODEC_TRANSPOSED` to read-only (owner decision).**
    - [ ] **Next read-path floor: every point read still CRCs the whole frame**
  - [ ] **Evaluate Vortex as a columnar interchange + benchmark reference** (also filed as "Next slice — evaluate Vortex as interchange + bench baseline")
    - [ ] **GO on both counts, and the governance question is settled (research 2026-09-23)**
    - [ ] **Do NOT take a build dependency on `vortex-gpu`.**
- [ ] **NEXT — upstream FastLanes does NOT make the transposed layout its default either, and exposes the permutation instead (research 2026-09-23).**
- [x] **DONE (2026-10-08) — Cross-check WeftDB's hand-rolled bit-plane decoder against the `fastlanes` crate (0.7.2, 2026-09-02, Apache-2.0).**
  - [ ] **Residue — still 2.4–7× behind `fastlanes` (0.33 ms flat across widths).**
- [ ] **Track the FastLanes SPEC, not the CWI reference implementation.**
- [ ] **Evaluate the FastLanes *File Format* (not just the layout) as a bench baseline + a random-access reference**
  - [ ] **It publishes a random-access target WeftDB can mirror exactly (research 2026-09-23)**
  - [ ] **Two honesty corrections from the same paper.**
- [ ] **Point-lookup positioning — WeftDB's block-random-access read is a genuine columnar mitigation**
- [ ] **Cascade adopt-or-drop into the DEFAULT selector — owner-gated (headline change, as FOR/ALP)**
- [ ] **NEXT — checkpoint index adopt-or-drop into the DEFAULT policy — owner-gated (bytes/point change, as FOR/cascade/ALP)**
- [ ] **NEXT — a random-access-capable Gorilla/RLE would widen the checkpoint index's reach**
- [ ] **Correlation-aware column compression as a post-B-tags codec direction**
- [ ] **B-precision** `BigDecimal` math audit; improved `simplify`
- [ ] **B-msgpack** MessagePack for queued artifacts
- [ ] Month 5 — Compression v2 prototype

## Phase 27 — Compression v2: model-based and compressed-domain execution

- [ ] **6.2 Model-based compression** (leverages WeftDB's spline DNA, NeaTS-like)
- [ ] **6.3 Late/compressed-domain execution**
- [ ] **6.4 Quality benchmarks**
- [ ] **Fuse decompression INTO the GPU interpolation kernel — with a number behind the wedge.**
- [ ] **GPU-decode the `.weftseg` transposed layout rather than adopting a new format**

## Phase 28 — Analytics premium

- [ ] Sliding windows → overlapping windows → event-centered windows
- [ ] Resample-before-compare
- [ ] Pattern dedup → occurrence-distance constraints
- [ ] Correlation / signal benchmarking
- [ ] Per-stage audit trail
- [ ] **B-windows** Sliding/overlapping + event-centered windows, horizon fan-out, min-density validation
- [ ] **B-sim** Full variability-metric matrix, fixed-point dedup, occurrence-distance constraint
- [ ] **B-analysis (model)** Verify the per-point analysis model is correct inside the crates — audited 2026-11-22 and corrected the same day: `analysis` itself **is** persisted and read back (the first audit's "never persisted" was false, #862); **that in-crate pair has since landed**: `relative_from_vectors` (`weftdb/src/types/relative.rs:80`) is the single span-and-divide implementation used by both routes, and the two-route agreement test `library_and_fallback_agree` is at `weft-orchestration/tests/pattern_relative_conformance.rs:132`, so **#893 closed 2026-11-30** on its acceptance list; the in-crate work left there was a per-batch outcome report out of `build_processed_batch_queue` (#905 landed 2026-11-28 as #921 — `build_processed_batch_queue_with_report` plus `BatchProcessReport`/`BatchFailure` in `weft-orchestration/src/lib.rs`, and `remove_failed_unprocessed_batches` in `weftdb/src/types/database/inputs.rs`; the compatibility wrapper still warns and returns `Ok(())`, #363 "return outcomes, not log lines" — **#905 closed 2026-11-30**: its criterion (b) is met (no `let _ =` on a Result transform in `weft-orchestration/src/lib.rs`; the only remaining `let _ =` are `tracing_subscriber … .try_init()` in test modules) while criterion (c) is met by PR #928 — a `CHANGELOG.md` entry and the DECISIONS entry "What #905's shipped contract actually promises" state the contract (tombstone keyed off the stored `batch_hash` column, tombstone-committed before the unprocessed delete across two DB files so a crash leaves the batch tombstoned-but-unprocessed, the 48 h `WEFT_EXTRACTED_BATCH_RETENTION_SECS` prune that makes a still-broken batch reportable again once per window), superseding the foretelling at `DECISIONS.md:9732` — and criterion (a) is met by PR #932: `failing_batch_does_not_appear_in_processed_queue` (`weft-orchestration/tests/batch_outcome_report_integration.rs:193`) drives the queue builder and asserts a failing batch never reaches the processed queue — the downstream read the two tombstone tests did not cover. If the discard came back, that assertion fails. Audit comment: https://github.com/basic-automation/weftdb/issues/905#issuecomment-7252083317 ; follow-up #925 (`Batch::diagnose_precondition()` copies rather than shares `process()`'s precondition checks); residue brief `.briefs/905-residue.md`); the `trend` half has no producer at all (#863, owner-gated under #238). Findings and correction in `docs/research/per-point-analysis-wiring.md`
- [ ] **B-analysis (invocation)** Name the analytics pipeline's product invocation path — **owner-gated** (#892: an architecture call, not a slice). `weft-orchestration` has no `bin` target and is written against `weftdb::Database` while shipped `weft-server` handlers take `weftdb::SegmentStore`, so wiring it in is a storage-model bridge, not a dependency edge, and the bridge is a product feature the #238 freeze blocks us from inventing. Until the owner picks a maintenance tick / client `run_all_pipelines` / scheduler, the honest record is that the server does **not** run per-point analysis (decision 2026-11-28, DECISIONS.md)
- [ ] **B-snapshot** Pipeline state-snapshot audit trail — audited 2026-11-28 (`docs/research/pipeline-state-snapshot-audit.md`, PR #914). **H1 shipped 2026-11-29 as PR #937 (`a0e4597`)**: a `pipeline_delete_audit` table records the four-table cascade in the same transaction as the delete (`weftdb/src/types/database/pipeline.rs`, tests `weftdb/tests/pipeline_delete_audit_tests.rs`). **H2 — change-log participation for state transitions — was filed as #944 instead of shipped**, because `segment_changes` is pruned and assumes segment epochs, which is an owner call, not a mechanical one. Held open on #238 as ruled 2026-11-30: **#916** — a control-plane backup is not a pipeline-state backup, and `pipeline.db` is **per-aspect** (`get_pipeline_db_path` resolves through `aspect.pipeline_path()`), so no store-root manifest can name it: the operator procedure is documented and the per-aspect design is filed as #951; **#915** — per-stage run records are blocked on the defaulted trait-method addition that #919 (`4184bca`) already chose, because `(status, duration, error)` exists at no public boundary (`save_pipeline_state` carries only `{last_run, run_count, version}`); **#944** — the owner call is made: run history lives as append-only run records, not change-log events; the aggregate `pipeline_state` row is derived state and destructive mutation is already audited by `pipeline_delete_audit`; **#918** — plain schema fix, shipped as PR #949 (merged 2026-11-30; issue closed). Box stays unticked: the audit trail is partial by design until #915's records land, and the reasoning is in `docs/roadmap-notes.md`.
- [ ] **B-object** Schemaless object/annotation store beside numeric aspects (audit 2026-11-22: docs/research/object-store-audit.md — **does not exist**; freeze blocks it; defer to post-1.0; box stays open by design)

## Phase 29 — SQL surface

- [ ] SQL surface (DataFusion)

## Phase 30 — Flight SQL, ML/AI and evaluations

- [ ] Python SDK → Rust SDK → Arrow Flight / Flight SQL → SQL surface / DataFusion
  - [ ] **Flight SQL**
- [ ] *(Future)* ML/AI
- [ ] Evaluate (don't rush): vector search over pattern/shape summaries; CDC/sync engine; custom I/O
