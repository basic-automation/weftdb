# `compat/fixtures/v1.0.0-rc.1` — a layout-2 store the v1.0.0-rc.1 release wrote (FRE-18)

Every byte under `store/` and `backup/` was written by a `weft-server` built from the
`v1.0.0-rc.1` tag (`provenance.txt` gives the commit, the binary's own `--version` line and
`binaries.sha256` its digest), and is committed unchanged except that the process's
`LOCK`/`LOCK.holder` files are left out. `weftdb/tests/compat_layout2.rs` opens a copy
with the build under test. Regenerate with:

```bash
scripts/compat/make-layout2-fixtures.sh --tag v1.0.0-rc.1 --bin-dir <dir holding weft-server built from v1.0.0-rc.1>
```

## The store

Layout 2, with every background pass off while it was written. Four aspects off one grid
(`rows.csv`):

- `price` — `scaled_i64` scale 4, seconds: 240 rows by CSV (7 null), its second half
  rewritten one tick up by JSON points (newer wins), its first 60 non-null rows again by
  line protocol: three overlapping batches.
- `temp` — `f64`: a sorted batch, then its last twelve rows in reverse order, reconciled
  (`reconcile-temp.json` is the server's report).
- `flow` — `f64`: two bursts an hour apart, squashed (`squash-flow.json`).
- `cpu` — `scaled_i64` scale 2, upsert keys `timestamp`+`host`: three tagged series
  `{host=h0}`, `{host=h1}`, `{host=h2}` by line protocol, and no untagged series.

## The records

- `expected_reads.txt` — one `# kind aspect query` header above each body the server
  answered: `range.csv` windows (per tag set too), a `value-range.csv`, two `at`
  reads and a `downsample.csv` sweep.
- `aspect_stats.txt` — each aspect's `/stats` body and the series id each `cpu` tag set resolves to; `catalog.json`,
  `aspects.json`, `stats.json` — the store's own account of itself.
- `backup/`, `backup.json`, `restore_drill.json` — the backup that server took and its
  drill. The work directory and the backup label are redacted to `<work>` and `<label>`
  in the two JSON records; the directory under `backup/` keeps its real label.
  The `duration_ms` fields are that run's own timings and `store/audit.jsonl` carries wall-clock
  stamps, so neither reproduces byte for byte on a regeneration; the reads do.
- `MANIFEST.sha256` — one digest per file; `python3 scripts/compat/releases.py verify`
  re-hashes them, so a fixture that drifts fails CI.

Keep these files as they are: the point of the set is that a later build must still read
what this release wrote.
