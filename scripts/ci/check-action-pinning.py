#!/usr/bin/env python3
"""
check-action-pinning.py

Scan every .yml / .yaml workflow in .github/workflows/ and verify that
every ``uses:`` reference is pinned to a 40-character commit SHA.

Optional ``--check-archived`` flag: also checks each referenced GitHub Action
repository via the GitHub API and reports repos that are archived, disabled,
or missing (404).  Requires the ``GH_TOKEN`` environment variable when
``--check-archived`` is passed.

Exits non-zero when an unpinned reference is found, printing the file,
line number and offending value.  With ``--check-archived``,
also exits non-zero when an archived/disabled/missing repo is found.

Usage:
    python3 scripts/ci/check-action-pinning.py
    python3 scripts/ci/check-action-pinning.py --check-archived
    python3 scripts/ci/check-action-pinning.py --help
"""

import argparse
import glob
import json
import os
import re
import sys
import urllib.error
import urllib.request

_USES_RE = re.compile(r'^\s*(?:-\s+)?uses\s*:\s*(\S+)')
_GITHUB_API = "https://api.github.com"


def _check_lines(fh, label: str, errors: list) -> None:
    """Scan an open file handle for unpinned uses: references."""
    for lineno, line in enumerate(fh, 1):
        m = _USES_RE.search(line)
        if not m:
            continue
        ref = m.group(1)

        # Skip local action paths
        if ref.startswith("./"):
            continue

        # Skip docker:// references
        if ref.startswith("docker://"):
            continue

        # Must match owner/repo@40hex
        at_idx = ref.find("@")
        if at_idx == -1:
            errors.append((label, lineno, ref))
            continue

        sha_part = ref[at_idx + 1:]

        if re.fullmatch(r'[0-9a-f]{40}', sha_part):
            continue

        errors.append((label, lineno, ref))


def check_file(path: str) -> list[tuple[str, int, str]]:
    """Check one workflow file. Returns list of (file, line_num, ref) violations."""
    errors: list[tuple[str, int, str]] = []
    label = path

    try:
        with open(path, encoding="utf-8") as fh:
            _check_lines(fh, label, errors)
    except OSError as exc:
        print(f"{label}: {exc}", file=sys.stderr)

    return errors


def _check_archived_repos(
    refs: list[tuple[str, int, str]],
    token: str,
) -> list[tuple[str, int, str, str]]:
    """Check each unique ``owner/repo`` against the GitHub API.

    Returns a list of ``(file, line, ref, message)`` for repos that are
    archived, disabled, or missing (404).  Only the first occurrence
    of each ``owner/repo`` is reported to avoid hammering the API for
    repeated references to the same action across a workflow file.
    """
    findings: list[tuple[str, int, str, str]] = []
    seen_repos: set[str] = set()

    for fname, lineno, ref in refs:
        # Extract owner/repo from the uses: value (strip @sha).
        at_idx = ref.find("@")
        owner_repo = ref[:at_idx] if at_idx != -1 else ref

        if owner_repo in seen_repos:
            continue
        seen_repos.add(owner_repo)

        url = f"{_GITHUB_API}/repos/{owner_repo}"

        # Only allow https:// URLs to the GitHub API.
        if not url.startswith("https://api.github.com/"):
            print(
                f"WARNING: refusing to open non-API URL for {owner_repo}: {url}",
                file=sys.stderr,
            )
            continue

        req = urllib.request.Request(url)  # nosec - safe: url guarded above
        req.add_header("Authorization", f"Bearer {token}")
        req.add_header("Accept", "application/vnd.github.v3+json")
        req.add_header("User-Agent", "check-action-pinning.py")

        try:
            with urllib.request.urlopen(req, timeout=15) as resp:  # nosec - safe: url guarded above
                data = json.loads(resp.read().decode("utf-8"))
                archived = data.get("archived", False)
                disabled = data.get("disabled", False)
                if archived:
                    findings.append((fname, lineno, ref,
                                    f"{owner_repo} is archived"))
                if disabled:
                    findings.append((fname, lineno, ref,
                                    f"{owner_repo} is disabled"))
        except urllib.error.HTTPError as exc:
            if exc.code == 404:
                findings.append((fname, lineno, ref,
                                f"{owner_repo} returned 404 —"
                                " repo not found or renamed"))
            elif exc.code == 403 or exc.code == 401:
                print(
                    f"WARNING: GitHub API auth error ({exc.code}) for"
                    f" {owner_repo} — pass GH_TOKEN in the environment",
                    file=sys.stderr,
                )
            else:
                print(
                    f"WARNING: GitHub API error ({exc.code}) for"
                    f" {owner_repo}: {exc.reason}",
                    file=sys.stderr,
                )
        except urllib.error.URLError as exc:
            print(
                f"WARNING: network error for {owner_repo}: {exc.reason}",
                file=sys.stderr,
            )

    return findings


def main_with_args(
    workflow_dir: str,
    check_archived: bool = False,
) -> int:
    """Entry point that accepts a workflow directory directly (no argparse), for tests."""
    if not os.path.isdir(workflow_dir):
        print(f"error: {workflow_dir}: no such directory", file=sys.stderr)
        return 1

    files = sorted(glob.glob(os.path.join(workflow_dir, "*.yml")) +
                   glob.glob(os.path.join(workflow_dir, "*.yaml")))

    if not files:
        print(f"error: no workflow files found in {workflow_dir}", file=sys.stderr)
        return 1

    all_errors: list[tuple[str, int, str]] = []
    all_refs: list[tuple[str, int, str]] = []
    count = 0

    for fpath in files:
        errs = check_file(fpath)
        all_errors.extend(errs)
        with open(fpath, encoding="utf-8") as fh:
            for lineno, line in enumerate(fh, 1):
                m = _USES_RE.search(line)
                if not m:
                    continue
                count += 1
                ref = m.group(1)
                if ref.startswith(("./", "docker://")):
                    continue
                all_refs.append((fpath, lineno, ref))

    if all_errors:
        for fname, lineno, ref in all_errors:
            print(f"{fname}:{lineno}: unpinned ref: {ref}")
        print(f"\n{len(all_errors)} unpinned reference(s) found in {count} total uses: line(s)")
        return 1

    if check_archived:
        token = os.environ.get("GH_TOKEN")
        if not token:
            print(
                "ERROR: --check-archived requires GH_TOKEN environment variable",
                file=sys.stderr,
            )
            return 1
        archived_findings = _check_archived_repos(all_refs, token)
        if archived_findings:
            for fname, lineno, ref, msg in archived_findings:
                print(f"{fname}:{lineno}: {msg}: {ref}")
            print(f"\n{len(archived_findings)} archived/disabled/missing"
                  f" reference(s) found")
            return 1

    print(f"OK: {count} uses: reference(s) checked \u2014 all pinned to a commit SHA")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Check that every GitHub Action uses: is pinned to a commit SHA."
    )
    parser.add_argument(
        "--check-archived",
        action="store_true",
        help="Check each referenced action's repo for archived/disabled/missing"
        " status via the GitHub API.  Requires GH_TOKEN env var.",
    )
    args = parser.parse_args()

    workflow_dir = os.path.join(
        os.path.dirname(__file__) or os.getcwd(),
        "..", "..", ".github", "workflows",
    )
    workflow_dir = os.path.abspath(workflow_dir)

    return main_with_args(workflow_dir, args.check_archived)


if __name__ == "__main__":
    sys.exit(main())
