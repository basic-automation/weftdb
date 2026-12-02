#!/usr/bin/env python3
"""
check-baseline-control.py

Compare the committed baseline SHA-256 digest against the base-ref copy
fetched via ``gh api``.  This is the non-tautological baseline control
for FRE-18c: if the baseline file changed from the base commit, the
existing digest assertion (file vs committed sha256) would still pass
(because both file and digest were updated in the same PR), so this
additional step catches silent baseline moves.

A moved baseline is not rejected outright.  It is accepted only when it
is a classifier-verified non-breaking advance (issue #978):

1. Faithful copy — the local baseline must be byte-identical to the
   committed spec ``compat/openapi/weftdb.json``.  A baseline that was
   silently edited, or copied from an older spec than the committed one,
   fails here.
2. Classifier-clean — ``check-openapi-breaking.py`` run with
   baseline=<base branch's baseline> and current=<local baseline> must
   exit 0.  A breaking move (route removed or renamed, required field
   changed, ...) fails here and still needs the version-bump path in
   ``compat/openapi/baseline/README.md``.

The base branch's baseline is fetched with the same ``gh api`` pattern
``_fetch_base_digest`` already uses (content API, base64-decode).  No
PR body is read anywhere in this gate: the old docstring's "bump with
human review documented in the PR body" was aspirational and wrong.

Usage:
    python3 scripts/ci/check-baseline-control.py \\
        --baseline compat/openapi/baseline/weftdb.json \\
        --digest-file compat/openapi/baseline/weftdb.json.sha256

In CI the script uses ``gh api`` with ``${{ github.repository }}`` and
``${{ github.base_ref }}`` to retrieve the base-branch copies.

For local probing:
    python3 scripts/ci/check-baseline-control.py \\
        --baseline PATH \\
        --digest-file PATH \\
        --base-digest \"<sha256-from-base>\" \\
        --base-baseline PATH-TO-BASE-BRANCH-BASELINE

Exit codes:
    0 — baseline matches the base commit (no change), or the baseline
        moved but the move is a classifier-verified non-breaking
        advance (faithful copy of the committed spec, classifier clean
        against the base baseline).
    1 — baseline moved and the move is not verifiable as non-breaking:
        the baseline is not a faithful copy of the committed spec
        (silent edit or stale copy), or the classifier reports breaking
        changes.
    2 — missing file, unreadable, or API failure (including a
        classifier that cannot run or cannot parse its inputs).
"""

import argparse
import base64
import hashlib
import os
import subprocess
import sys
import tempfile

_HERE = os.path.dirname(os.path.abspath(__file__))
_DEFAULT_BASELINE = os.path.join(
    _HERE, "..", "..", "compat", "openapi", "baseline", "weftdb.json",
)
_DEFAULT_DIGEST_FILE = _DEFAULT_BASELINE + ".sha256"
_DEFAULT_CURRENT = os.path.join(
    _HERE, "..", "..", "compat", "openapi", "weftdb.json",
)
_DEFAULT_CLASSIFIER = os.path.join(_HERE, "check-openapi-breaking.py")


def _sha256_of(path: str) -> str:
    """Return hex SHA-256 of *path*."""
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def _read_digest_file(path: str) -> str:
    """Read the first whitespace-separated token from a .sha256 file."""
    with open(path, encoding="utf-8") as f:
        line = f.readline().strip()
    parts = line.split()
    return parts[0] if parts else ""


def _repo_relative(path: str) -> str:
    """Strip the GITHUB_WORKSPACE prefix so a checkout path is repo-relative.

    If the path is absolute (e.g. from a default path built from
    ``__file__`` in CI), the URL must be repo-relative; a path that is
    already repo-relative is returned as-is.
    """
    workspace = os.environ.get("GITHUB_WORKSPACE", "")
    if workspace and path.startswith(workspace + "/"):
        return path[len(workspace) + 1:]
    return path


def _fetch_base_content(repo: str, ref: str, path: str) -> str:
    """Fetch a file's content from the base branch via gh api.

    Returns the response's ``content`` field base64-decoded as UTF-8.
    Exits 2 on API failure or undecodable content.
    """
    api_url = (
        f"repos/{repo}/contents/{_repo_relative(path).lstrip('/')}?ref={ref}"
    )
    result = subprocess.run(
        ["gh", "api", api_url, "--jq", ".content"],
        capture_output=True, text=True, timeout=30,
    )
    if result.returncode != 0:
        print(
            f"ERROR: gh api failed (exit {result.returncode}): "
            f"{result.stderr.strip()}",
            file=sys.stderr,
        )
        sys.exit(2)
    # GitHub's content API returns base64-encoded content
    try:
        raw = result.stdout.strip()
        decoded = base64.b64decode(raw).decode("utf-8")
    except Exception as exc:
        print(
            f"ERROR: could not decode base64 response: {exc}",
            file=sys.stderr,
        )
        sys.exit(2)
    return decoded


def _fetch_base_digest(repo: str, ref: str, path: str) -> str:
    """Fetch the digest file content from the base branch via gh api.

    Returns the sha256 hex string found in the response's ``content``
    field (base64-decoded, first whitespace token).
    """
    decoded = _fetch_base_content(repo, ref, path)
    parts = decoded.split()
    return parts[0] if parts else ""


def _run_classifier(classifier: str, base_path: str, current_path: str) -> int:
    """Run the breaking-change classifier and return its exit code.

    Returns 2 when the classifier cannot be run at all.
    """
    try:
        result = subprocess.run(
            [
                sys.executable, classifier,
                "--baseline", base_path,
                "--current", current_path,
            ],
            capture_output=True, text=True, timeout=120,
        )
    except OSError as exc:
        print(
            f"ERROR: could not run classifier {classifier}: {exc}",
            file=sys.stderr,
        )
        return 2
    if result.returncode == 1 and result.stdout.strip():
        # Relay the classifier's findings so the failure names the
        # breaking change instead of just the exit code.
        print(result.stdout, file=sys.stderr)
    return result.returncode


def main_with_args(
    baseline: str,
    digest_file: str,
    base_digest: str | None = None,
    repo: str | None = None,
    base_ref: str | None = None,
    current: str | None = None,
    classifier: str | None = None,
    base_baseline: str | None = None,
) -> int:
    """Entry point that accepts paths directly (no argparser), for tests.

    ``current`` is the committed spec the baseline must faithfully copy
    (default: compat/openapi/weftdb.json).  ``classifier`` is the
    breaking-change checker (default: scripts/ci/check-openapi-breaking.py).
    ``base_baseline`` is the base branch's baseline *content* as a string,
    injected by tests or local probing; when None it is fetched via gh api.
    """
    # Validate files exist
    if not os.path.isfile(baseline):
        print(f"ERROR: baseline not found: {baseline}", file=sys.stderr)
        return 2
    if not os.path.isfile(digest_file):
        print(f"ERROR: digest file not found: {digest_file}", file=sys.stderr)
        return 2
    if current is None:
        current = _DEFAULT_CURRENT
    if classifier is None:
        classifier = _DEFAULT_CLASSIFIER

    local_digest = _sha256_of(baseline)

    r = repo or os.environ.get("GITHUB_REPOSITORY", "")
    br = base_ref or os.environ.get("GITHUB_BASE_REF", "")
    if base_digest is not None:
        bdigest = base_digest.strip()
    else:
        if not br:
            print("no base ref: baseline control not applicable")
            return 0
        if not r:
            print(
                "ERROR: --repo and --base-ref are required when "
                "--base-digest is not provided (or set GITHUB_REPOSITORY "
                "and GITHUB_BASE_REF).",
                file=sys.stderr,
            )
            return 2
        bdigest = _fetch_base_digest(r, br, digest_file)

    if local_digest == bdigest:
        print(f"OK: baseline matches base commit ({local_digest})")
        return 0

    # The baseline moved: verify the move is a classifier-verified
    # non-breaking advance (issue #978) instead of rejecting it outright.
    print(
        f"Baseline moved from base commit (base {bdigest}, "
        f"local {local_digest}); verifying the move ...",
    )

    # Check 1 — faithful copy: the local baseline must be byte-identical
    # to the committed spec.  A silent edit, or a copy of an older spec
    # than the committed one, fails here without consulting the network.
    if not os.path.isfile(current):
        print(f"ERROR: committed spec not found: {current}", file=sys.stderr)
        return 2
    with open(baseline, "rb") as f:
        baseline_bytes = f.read()
    with open(current, "rb") as f:
        current_bytes = f.read()
    if baseline_bytes != current_bytes:
        print(
            f"FAIL: baseline is not a faithful copy of the committed spec.\n"
            f"  Baseline: {baseline}\n"
            f"  Spec:     {current}\n\n"
            f"The baseline is a copy of the spec it polices.  Copy the "
            f"regenerated spec onto the baseline and update the digest "
            f"file (see compat/openapi/baseline/README.md); a baseline "
            f"that differs from the spec is a silent edit or a stale copy.",
            file=sys.stderr,
        )
        return 1

    # Check 2 — classifier-clean: the move must introduce no breaking
    # change against the base branch's baseline.
    if base_baseline is None:
        if not r or not br:
            print(
                "ERROR: cannot fetch the base baseline: pass "
                "--base-baseline <file> (local probing) or set --repo / "
                "--base-ref (CI).",
                file=sys.stderr,
            )
            return 2
        base_baseline = _fetch_base_content(r, br, baseline)

    tmp_path = None
    try:
        with tempfile.NamedTemporaryFile(
            "w", suffix=".json", delete=False,
        ) as tf:
            tf.write(base_baseline)
            tmp_path = tf.name
        rc = _run_classifier(classifier, tmp_path, baseline)
    finally:
        if tmp_path and os.path.exists(tmp_path):
            os.unlink(tmp_path)

    if rc == 0:
        print(
            f"OK: classifier-verified non-breaking baseline advance "
            f"(base {bdigest} -> local {local_digest})"
        )
        return 0
    if rc == 1:
        print(
            f"FAIL: baseline move is breaking.\n"
            f"  Base ref digest: {bdigest}\n"
            f"  Local  baseline: {local_digest}\n\n"
            f"A breaking baseline move needs the version-bump path "
            f"(see compat/openapi/baseline/README.md): bump the version "
            f"and say which breaking changes it accepts and why.",
            file=sys.stderr,
        )
        return 1
    print(
        f"ERROR: classifier exited {rc}; the baseline move cannot be "
        f"verified.",
        file=sys.stderr,
    )
    return 2


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Non-tautological baseline control for the OpenAPI "
        "breaking-change gate.",
    )
    parser.add_argument(
        "--baseline", default=_DEFAULT_BASELINE,
        help=f"Baseline file path (default: {_DEFAULT_BASELINE})",
    )
    parser.add_argument(
        "--digest-file", default=_DEFAULT_DIGEST_FILE,
        help=f"SHA-256 digest file path (default: {_DEFAULT_DIGEST_FILE})",
    )
    parser.add_argument(
        "--base-digest", default=None,
        help="Override: provide the base-branch digest as a string "
        "(for local probing without gh api).",
    )
    parser.add_argument(
        "--repo", default=None,
        help="GitHub repository (owner/name) for gh api calls. "
        "Defaults to ${{ github.repository }}.",
    )
    parser.add_argument(
        "--base-ref", default=None,
        help="Base branch ref for gh api calls. "
        "Defaults to ${{ github.base_ref }}.",
    )
    parser.add_argument(
        "--current", default=None,
        help="Committed spec the baseline must faithfully copy "
        f"(default: {_DEFAULT_CURRENT}).",
    )
    parser.add_argument(
        "--classifier", default=None,
        help="Breaking-change checker script "
        f"(default: {_DEFAULT_CLASSIFIER}).",
    )
    parser.add_argument(
        "--base-baseline", default=None,
        help="Path to a file holding the base-branch baseline content "
        "(for local probing without gh api; pairs with --base-digest).",
    )
    args = parser.parse_args()
    base_baseline = None
    if args.base_baseline is not None:
        try:
            with open(args.base_baseline, encoding="utf-8") as f:
                base_baseline = f.read()
        except OSError as exc:
            print(
                f"ERROR: cannot read --base-baseline "
                f"{args.base_baseline}: {exc}",
                file=sys.stderr,
            )
            return 2
    return main_with_args(
        args.baseline,
        args.digest_file,
        base_digest=args.base_digest,
        repo=args.repo,
        base_ref=args.base_ref,
        current=args.current,
        classifier=args.classifier,
        base_baseline=base_baseline,
    )


if __name__ == "__main__":
    try:
        sys.exit(main())
    except SystemExit:
        raise
    except Exception as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        sys.exit(2)
