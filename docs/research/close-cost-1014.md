# CHRONO-1014: what `Database::close_idle_databases` actually costs, and why SIGKILL is not about it

Issue: <https://github.com/basic-automation/weftdb/issues/1014>

## Question

`omarchy-fancontrol` reports that stopping its weftd-backed service takes long enough that
systemd escalates SIGTERM to SIGKILL after its `TimeoutStopSec`. The naive hypothesis was that
the ~2 100 segment files each cost a store-level close, and that a handle-close phase in the
shutdown path — or a chunked `close_idle_databases` — would fix it. This note measures the
close cost directly.

## Method

`weftdb/benches/close_cost.rs` (`harness = false`) opens N ∈ {50, 250, 1 000, 2 000} separate
Turso databases through the process-wide handle cache (`Database::get_turso_database`), touches
each with a prepared `SELECT 1`, then closes them with `close_idle_databases`, timing three arms:

- **(a)** sweep only — `close_idle_databases(Duration::ZERO)`;
- **(b)** `checkpoint_wal_passive` per handle, then the same sweep;
- **(c)** identical to (a) — it exists to time the one `Vec<String>` allocation the sweep makes,
  which is unbounded.

The bench opens **empty** databases, so no handle has pending WAL pages. `ulimit -n 8192`, one
measurement per process, fresh `TempDir` per arm (so page-cache state is not carried between
arms), and the three arms run interleaved inside one process so that allocator and reclamation
noise hits every arm alike. Run it with:

```sh
CARGO_TARGET_DIR=/mnt/deepmem/cargo-target nice -n 19 \
  cargo +1.99.0 bench -p weftdb --bench close_cost --no-run -j 2
/mnt/deepmem/cargo-target/release/deps/close_cost-<hash>
```

## Results (three runs, worst per-handle figure per arm)

Host the figures came from: Omarchy (Arch), kernel `7.2.15-4-omarchy`, AMD Ryzen 9
7950X3D (16 logical CPUs), 124 GiB RAM, database on a spinning Seagate ST8000VN004.
They were measured by a worker run with `nice -n 19 -j 2` and have not been
reproduced since; the CI gate on this bench is compile-only, so treat the numbers as
an order-of-magnitude budget, not a reproducible benchmark result.

| N | (a) sweep only | (b) checkpoint + sweep |
|---:|---:|---:|
| 50 | 4.3 – 13.3 ms | 3.6 – 18.3 ms |
| 250 | 28.0 – 82.2 ms | 29.9 – 61.6 ms |
| 1 000 | 288 – 443 ms | 118 – 272 ms |
| 2 000 | 219 – 333 ms | 250 – 876 ms |

Worst case at 2 000 handles: **333 ms** for the sweep alone and **876 ms** for
checkpoint-plus-sweep — the upper bound of each arm's measured range. Run-to-run
variance is large (malloc_trim and page reclamation dominate the tail); the N=1 000 →
N=2 000 non-monotonicity is that variance, not a size effect. Against a 10 s
`TimeoutStopSec` that is **~30× of headroom** for the sweep and **~11×** for the
checkpoint-plus-sweep arm. Closing handles is therefore not the
shutdown bottleneck, and chunking `close_idle_databases` buys nothing measurable.

One hazard the bench deliberately did not exercise: if `Database::close()` were ever wired into
the shutdown path it would pay `checkpoint_wal_passive` **plus** `wait_for_database_release`,
which polls for file-lock availability for up to 5 s per handle. At 2 000 handles that would
dominate everything else. This is the concrete reason not to add a handle-close phase to
shutdown.

## What production shutdown actually does

The graceful-drain path is `serve_drain` (5 s) → task-tracker stop → `SegmentStore::shutdown()`
(reap retired swap frames, `mark_clean_shutdown` writing `clean_shutdown = 1` into the segment
index) → runtime `shutdown_timeout(5 s)`. **The Turso handle table is never closed**: when the
runtime dies, the `Arc`s of `CONNECTION_DATABASES` are simply dropped. `close_idle_databases`
runs only from the idle timer (`reconcile_daemon.rs:491-495`) while the process is alive.

So the multi-second part of a stop is upstream of handle closing — most likely the reaper pass
across ~2 100 aspects and the drain window squeezing it.

## Recommendation

Fix the problem in **packaging**, not in `weftdb`:

1. Raise `TimeoutStopSec` (30 s is the working default) or use `Type=notify` with `sd_notify`
   readiness, so systemd does not escalate to SIGKILL at 10 s.
2. Keep `close_idle_databases` out of the shutdown path (see `wait_for_database_release` above).
3. The operator's own cache-size question is answered by `WEFT_CONN_CACHE_KIB` (2 048 KiB per
   connection by default, applied as a Turso `PRAGMA cache_size`) and
   `WEFT_METADATA_CACHE_KIB` (8 MiB for `metadata.db`). Their profile is a cache that is too
   *small*, so raising `WEFT_CONN_CACHE_KIB` is the lever for the `pread64` share of their
   profile — not shrinking it.

The `clean_shutdown = 1` marker plus the WAL replay/reap pass on the next open is what makes
after-the-fact recovery work, which is also why a `RuntimeMaxSec` restart workaround re-pays a
multi-minute open instead of merely restarting cheaply.

## Scope note

`#1014` was written as "close cost at scale". Measured, the close cost is noise. The slice that
follows from this note is a packaging/observability change (stop-deadline documentation,
optionally `Type=notify`), and #791's remaining phases are untouched by it.
