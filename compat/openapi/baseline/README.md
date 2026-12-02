# OpenAPI wire-compatibility baseline

This directory holds the **rc.1 wire-compatibility baseline**
(`weftdb.json`, a byte-identical copy of `../weftdb.json`). The baseline
advances with the spec on classifier-verified non-breaking moves, and
only moves with a version bump on breaking ones (see below).

`scripts/ci/check-openapi-breaking.py` compares the live committed spec
(`compat/openapi/weftdb.json`) against this baseline and classifies every
difference against the six compatibility rule families documented in
`docs/stability.md:27-40`.

## Baseline integrity

The baseline is a copy of the spec it polices; a PR must not move it
silently.  A committed SHA-256 digest (`weftdb.json.sha256`) is asserted
in CI (`claims` job) — every PR that changes the baseline must also update
the digest.

## Moving the baseline

There are two kinds of baseline move. Both start with steps 1–4 of the
procedure below (edit, regenerate, copy, update the digest).

### Non-breaking advance (no version bump)

When the classifier (`scripts/ci/check-openapi-breaking.py`) reports no
breaking changes between the base branch's baseline and the new spec —
the usual case for adding a route or an optional field — the move is
accepted by `scripts/ci/check-baseline-control.py` with no version bump.
The control verifies two things: (1) the baseline is a byte-identical
copy of the committed spec, and (2) the classifier is clean against the
base branch's baseline (issue #978). A PR that only adds routes follows
steps 1–4 and 6.

### Breaking move (version bump required)

When the classifier reports breaking changes (a route removed or renamed,
a required field changed, a type constraint tightened or loosened), the
move needs the version-bump path: the PR must also bump the version in
accordance with `docs/stability.md` (a breaking change requires a minor
version bump pre-1.0) and say which breaking changes it accepts and why.
The control exits 1 on such a move until the bump lands with it.

### Procedure

1. Edit the route definitions in `weft-server/src/openapi.rs`.
2. Regenerate the committed spec:
   ```
   WEFT_UPDATE_GOLDENS=1 cargo test -p weft-server --lib openapi
   ```
3. Copy the new spec onto the baseline:
   ```
   cp compat/openapi/weftdb.json compat/openapi/baseline/weftdb.json
   ```
4. Update the digest:
   ```
   sha256sum compat/openapi/baseline/weftdb.json > compat/openapi/baseline/weftdb.json.sha256
   ```
5. Breaking moves only: bump the version in accordance with
   `docs/stability.md` (a breaking change requires a minor version bump
   pre-1.0).
6. Commit all touched files in the same PR, and update this directory's
   entry in `docs/stability.md` if the freeze-cut date has moved.