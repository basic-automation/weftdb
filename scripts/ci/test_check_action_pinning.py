"""Tests for check-action-pinning.py (archived-repo guard, #995)."""

import importlib.util
import io
import json
import os
import tempfile
import unittest
import urllib.error
from pathlib import Path
from unittest.mock import MagicMock, patch

_MODULE_PATH = Path(__file__).with_name("check-action-pinning.py")
spec = importlib.util.spec_from_file_location(
    "check_action_pinning", str(_MODULE_PATH),
)
assert spec is not None and spec.loader is not None
cap = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cap)


class CheckArchivedReposTest(unittest.TestCase):

    """_check_archived_repos unit tests (no network)."""

    def _make_workflow(self, tmp: str, refs: list[str]) -> str:
        """Write a minimal workflow YAML with the given uses: refs."""
        path = os.path.join(tmp, "test.yml")
        with open(path, "w") as f:
            f.write("jobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n")
            for ref in refs:
                f.write(f"      - uses: {ref}\n")
        return path

    def test_ok_no_archived(self) -> None:
        """No archived repos -> empty list."""
        refs = [
            ("workflows/test.yml", 5, "actions/checkout@v4"),
            ("workflows/test.yml", 6, "actions/setup-python@v4"),
        ]

        def mock_urlopen(req, **kw):
            repo = req.full_url.split("/repos/", 1)[1]
            data = {
                "actions/checkout": {"archived": False, "disabled": False},
                "actions/setup-python": {"archived": False, "disabled": False},
            }
            return io.BytesIO(json.dumps(data[repo]).encode("utf-8"))

        with patch("urllib.request.urlopen", mock_urlopen):
            findings = cap._check_archived_repos(refs, "fake-token")
        self.assertEqual(len(findings), 0)

    def test_archived_reported(self) -> None:
        """Archived repo is reported."""
        refs = [
            ("workflows/test.yml", 5, "contributor-assistant/github-action@v2.6.1"),
        ]

        def mock_urlopen(req, **kw):
            return io.BytesIO(json.dumps({
                "archived": True,
                "disabled": False,
            }).encode("utf-8"))

        with patch("urllib.request.urlopen", mock_urlopen):
            findings = cap._check_archived_repos(refs, "fake-token")
        self.assertEqual(len(findings), 1)
        _, _, ref, msg = findings[0]
        self.assertIn("archived", msg)
        self.assertIn("contributor-assistant/github-action", msg)

    def test_disabled_reported(self) -> None:
        """Disabled repo is reported."""
        refs = [
            ("workflows/test.yml", 5, "owner/disabled-action@v1"),
        ]

        def mock_urlopen(req, **kw):
            return io.BytesIO(json.dumps({
                "archived": False,
                "disabled": True,
            }).encode("utf-8"))

        with patch("urllib.request.urlopen", mock_urlopen):
            findings = cap._check_archived_repos(refs, "fake-token")
        self.assertEqual(len(findings), 1)
        _, _, ref, msg = findings[0]
        self.assertIn("disabled", msg)

    def test_404_reported(self) -> None:
        """Missing repo (404) is reported."""
        refs = [
            ("workflows/test.yml", 5, "nonexistent-org/missing-action@v1"),
        ]

        class Mock404:
            code = 404
            reason = "Not Found"

        def mock_urlopen(req, **kw):
            raise urllib.error.HTTPError(
                req.full_url, 404, "Not Found",
                MagicMock(), io.BytesIO(b""),
            )

        with patch("urllib.request.urlopen", mock_urlopen):
            findings = cap._check_archived_repos(refs, "fake-token")
        self.assertEqual(len(findings), 1)
        _, _, ref, msg = findings[0]
        self.assertIn("404", msg)
        self.assertIn("nonexistent-org/missing-action", msg)

    def test_auth_error_skipped_with_warning(self) -> None:
        """401/403 produce a warning but not a hard error."""
        refs = [
            ("workflows/test.yml", 5, "some/action@v1"),
        ]

        def mock_urlopen(req, **kw):
            raise urllib.error.HTTPError(
                req.full_url, 401, "Unauthorized",
                MagicMock(), io.BytesIO(b""),
            )

        with patch("urllib.request.urlopen", mock_urlopen), \
                patch("sys.stderr", new_callable=io.StringIO) as mock_stderr:
            findings = cap._check_archived_repos(refs, "fake-token")
        self.assertEqual(len(findings), 0)
        self.assertIn("WARNING", mock_stderr.getvalue())
        self.assertIn("401", mock_stderr.getvalue())

    def test_duplicate_repos_only_checked_once(self) -> None:
        """Same owner/repo is only checked once."""
        refs = [
            ("workflows/a.yml", 3, "actions/checkout@v4"),
            ("workflows/b.yml", 5, "actions/checkout@v3"),
        ]
        call_count = 0

        def mock_urlopen(req, **kw):
            nonlocal call_count
            call_count += 1
            return io.BytesIO(json.dumps({
                "archived": False, "disabled": False,
            }).encode("utf-8"))

        with patch("urllib.request.urlopen", mock_urlopen):
            cap._check_archived_repos(refs, "fake-token")
        self.assertEqual(call_count, 1)


class MainWithCheckArchivedTest(unittest.TestCase):
    """Integration-style tests for main() with --check-archived."""

    def _write_workflow(self, tmp: str, name: str, content: str):
        path = os.path.join(tmp, name)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write(content)

    def test_requires_gh_token(self) -> None:
        """--check-archived without GH_TOKEN exits 1."""
        with tempfile.TemporaryDirectory() as tmp:
            workflow_dir = os.path.join(tmp, ".github", "workflows")
            os.makedirs(workflow_dir)
            self._write_workflow(workflow_dir, "test.yml", """\
jobs:
  t:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v4
""")

            with patch.dict(os.environ, {}, clear=True):
                rc = cap.main_with_args(workflow_dir, check_archived=True)
            self.assertEqual(rc, 1)

    def test_check_archived_pass(self) -> None:
        """All pinned and all repos active -> exit 0."""
        with tempfile.TemporaryDirectory() as tmp:
            workflow_dir = os.path.join(tmp, ".github", "workflows")
            os.makedirs(workflow_dir)
            self._write_workflow(workflow_dir, "test.yml", """\
jobs:
  t:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v4
      - uses: actions/setup-python@423705289e4adefb84072a65a6cbcd200a5b3e85 # v5
""")

            with patch.dict(os.environ, {"GH_TOKEN": "ghp_fake"}, clear=False), \
                    patch("urllib.request.urlopen") as mock_get:
                mock_get.side_effect = [
                    io.BytesIO(json.dumps({
                        "archived": False, "disabled": False,
                    }).encode("utf-8")),
                    io.BytesIO(json.dumps({
                        "archived": False, "disabled": False,
                    }).encode("utf-8")),
                ]
                rc = cap.main_with_args(workflow_dir, check_archived=True)
            self.assertEqual(rc, 0)

    def test_check_archived_finds_archived(self) -> None:
        """Archived repo causes exit 1.

        The ref must be a full commit SHA: an unpinned `@v1` ref is rejected by the
        pinning gate before the archived check runs, so the exit 1 would come from
        the wrong finding and the mocked API call would never happen.
        """
        with tempfile.TemporaryDirectory() as tmp:
            workflow_dir = os.path.join(tmp, ".github", "workflows")
            os.makedirs(workflow_dir)
            self._write_workflow(workflow_dir, "ci.yml", """\
jobs:
  t:
    runs-on: ubuntu-latest
    steps:
      - uses: archived-org/old-action@3d3c42e5aac5ba805825da76410c181273ba90b1
""")

            with patch.dict(os.environ, {"GH_TOKEN": "ghp_fake"}, clear=False), \
                    patch("urllib.request.urlopen") as mock_get:
                mock_get.side_effect = [
                    io.BytesIO(json.dumps({
                        "archived": True, "disabled": False,
                    }).encode("utf-8")),
                ]
                rc = cap.main_with_args(workflow_dir, check_archived=True)
            self.assertEqual(rc, 1)


if __name__ == "__main__":
    unittest.main()
