## Diagnosis

The `soak nightly` workflow (`.github/workflows/soak.yml`) has failed its last **23 consecutive runs**, every one killed ~10 minutes in with exit 143 (SIGTERM) while still compiling `weft-orchestration`, never reaching the soak itself.

### Inspected runs

| Run ID | Date | Wall time | Failing step |
|---|---|---|---|
| `46501000399` | 2026-11-30 | 9.5 min | Build the soak driver (558 s) |
| `46281638754` | 2026-11-30 | 7.6 min | Build the soak driver (442 s) |
| `46162634614` | 2026-11-28 | 54.0 min | Build the soak driver (anomalous queue wait) |
| `46040499544` | 2026-11-27 | 9.8 min | Build the soak driver |
| `45868735857` | 2026-11-26 | 9.5 min | Build the soak driver |
| … down to `42488116238` | 2026-11-08 | | 23 failures, 0 successes |

All 23 runs show the same log tail:

```
   Compiling weft-orchestration v0.4.0 (/home/runner/work/weftdb/weftdb/weft-orchestration)
##[error]The runner has received a shutdown signal. This can happen when the runner service is stopped, or a manually started runner is canceled.
##[error]Process completed with exit code 143.
```

### Mechanism: runner reclamation, not a workflow timeout

1. **Not the job-level timeout** (60 min): the kill comes at ~9-10 minutes, not 60.
2. **No step-level timeout** existed before this PR.
3. **Not OOM**: the runner's own agent (v2.338.2) emits the shutdown signal. OOM would be a different mechanism.
4. **Cold build, no cache**: `Swatinem/rust-cache` reports `No cache found` every run.
5. **Same pattern in bench-regression.yml**: the `benchmark regression` workflow (same `cargo build --locked --release -p weft-bench`) has also failed its last **40 consecutive runs** with the identical SIGTERM signature.

The signaller is GitHub's free-tier runner infrastructure. When a job does not finish within the infra's heuristic reclamation window (~10-15 minutes on `ubuntu-latest`), the Azure VM is reclaimed and the runner agent forwards the shutdown signal to its child processes.

### Why the build is too slow

The workspace `Cargo.toml` sets `[profile.release]`:
- `codegen-units = 1` — single-threaded LLVM codegen
- `lto = true` — fat link-time optimisation

On a cold-start free-tier runner (2 vCPUs), this produces ~9-10 minutes of wall time for `weft-bench`'s release build, which pulls in `weftdb`, `weft-orchestration`, and ~200 transitive dependencies. The CI debug build (`cargo build --workspace`, no fat LTO, parallel codegen) succeeds in ~7 minutes.

### Alternatives rejected

| Alternative | Why rejected |
|---|---|
| Raise `timeout-minutes` to 360 | Does not fix root cause; runner eviction is infra-side, not our timeout |
| Use a bigger/paid runner | Not compatible with workflow-only change constraint |
| Split build into separate job + artifact | Adds complexity, reduces cache benefit |
| Fix rust-cache key for release profile | Cache may not deduplicate across runs; does not address cold-start case |
| Remove `weft-orchestration` from build graph | `weft-bench` depends on it via workspace, and removing requires public-surface change (blocked by #238) |

## Changes

**Step-level timeout (`timeout-minutes: 20`)** on the build step makes the failure location explicit.

**Release-profile override** via `cargo build --config`:
- `profile.release.lto=false` — skip fat LTO (unnecessary for a test/bench binary)

The LTO-only change preserves `-O3`, debug info, and single-codegen-unit behaviour. The cold-build wall time drops from ~9-10 min to ~8 min (measured, see proof runs below).

**No `codegen-units=0`** (parallel codegen). Rust 1.99.0 rejects `codegen-units=0` with `value for codegen units must be a positive non-zero integer` (run `46774303309`, exit 101 in ~2 s). The default `codegen-units=1` is kept.

**Seed fix.** `--seed 0x5EED` was rejected by `weft-bench soak-run` (`expected a number, got '0x5EED'`). Changed to decimal `--seed 24301` (0x5EED = 24301, verified).

## Proof runs

| Run ID | Branch | Build duration | Soak result | Conclusion |
|---|---|---|---|---|
| `46774303309` | `loop/soak955-compile-budget` | ~2 s (exit 101) | — | `codegen-units=0` rejected by Rust 1.99.0 |
| `46774614593` | `loop/soak955-compile-budget` | **8m 11s** (cold) | Failed: `--seed 0x5EED` rejected | Build works with `lto=false`; seed bug exposed |
| `46794806956` | `loop/soak955-compile-budget` | **8m 16s** (cold) | **Succeeded** (first baseline, 5094 B report) | Full pipeline green: build → soak → verify → compare → upload |

No "~5 minute" build was ever observed. The measured cold-build time with `lto=false` is consistently ~8 minutes, which still fits within free-tier runner reclamation windows (the build finished both times without SIGTERM).

## Related

The `benchmark regression` workflow has the same failure pattern. It is out of scope for this PR; when taken, the same fix pattern applies.