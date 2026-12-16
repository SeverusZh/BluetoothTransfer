#!/usr/bin/env python3
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.dont_write_bytecode = True

ROOT = Path(__file__).resolve().parents[1]
PACKAGING = ROOT / "packaging"
CI = ROOT / ".github" / "workflows" / "ci.yml"
TMP_ROOT = ROOT / ".toolchain" / "tmp"
sys.path.insert(0, str(PACKAGING))

from release_version import (
    is_prerelease_version,
    is_valid_version,
    read_workspace_version,
    should_publish,
    tag_matches_version,
)


def _run(cmd: list[str], cwd: Path = ROOT) -> subprocess.CompletedProcess[str]:
    env = os.environ.copy()
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    return subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True)


class VersionTests(unittest.TestCase):
    def test_valid_and_invalid_versions(self) -> None:
        for version in ("2.2.1", "2.2.1-alpha.1", "2.2.1-alpha.10", "2.2.1-beta.2", "2.2.1-rc.1"):
            self.assertTrue(is_valid_version(version))
        for version in (
            "",
            "2.2",
            "v2.2.1",
            "02.2.1",
            "2.2.1-alpha",
            "2.2.1-alpha.0",
            "2.2.1-alpha.01",
            "2.2.1-alpha.1;id",
            "2.2.1\n",
            "2.2.1-alpha.1+build",
        ):
            self.assertFalse(is_valid_version(version))

    def test_prerelease_flag(self) -> None:
        for version in ("2.2.1-alpha.1", "2.2.1-beta.2", "2.2.1-rc.1"):
            self.assertTrue(is_prerelease_version(version))
        self.assertFalse(is_prerelease_version("2.2.1"))

    def test_publish_conditions(self) -> None:
        cases = [
            ("push", "refs/heads/main", "2.2.1", True),
            ("workflow_dispatch", "refs/heads/main", "2.2.1", True),
            ("push", "refs/tags/v2.2.1-alpha.1", "2.2.1-alpha.1", True),
            ("push", "refs/tags/v2.2.1-beta.2", "2.2.1-beta.2", True),
            ("push", "refs/heads/main", "2.2.1-alpha.1", False),
            ("workflow_dispatch", "refs/heads/main", "2.2.1-alpha.1", False),
            ("pull_request", "refs/heads/main", "2.2.1", False),
            ("push", "refs/tags/v2.2.1", "2.2.1-alpha.1", False),
        ]
        for event, ref, version, expected in cases:
            self.assertIs(should_publish(event, ref, version), expected)

    def test_tag_matches_full_version(self) -> None:
        self.assertTrue(tag_matches_version("v2.2.1-alpha.1", "2.2.1-alpha.1"))
        self.assertFalse(tag_matches_version("v2.2.1", "2.2.1-alpha.1"))
        self.assertFalse(tag_matches_version("v2.2.1-alpha.1", "2.2.1"))


class WorkspaceVersionTests(unittest.TestCase):
    def setUp(self) -> None:
        TMP_ROOT.mkdir(parents=True, exist_ok=True)
        self._tmp = tempfile.TemporaryDirectory(dir=TMP_ROOT)
        self.dir = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_reads_workspace_version_with_suffix(self) -> None:
        cargo = self.dir / "Cargo.toml"
        cargo.write_text("[package]\nversion = \"9.9.9\"\n\n[workspace.package]\nversion = \"2.2.1-alpha.1\"\n", encoding="utf-8")
        self.assertEqual(read_workspace_version(cargo), "2.2.1-alpha.1")

    def test_rejects_invalid_or_missing_version(self) -> None:
        cargo = self.dir / "Cargo.toml"
        cargo.write_text("[workspace.package]\nversion = \"2.2.1-alpha.0\"\n", encoding="utf-8")
        with self.assertRaises(ValueError):
            read_workspace_version(cargo)
        cargo.write_text("[package]\nversion = \"2.2.1\"\n", encoding="utf-8")
        with self.assertRaises(ValueError):
            read_workspace_version(cargo)


class WorkflowTests(unittest.TestCase):
    def test_gates_tags_and_release_flags(self) -> None:
        text = CI.read_text(encoding="utf-8")
        self.assertIn("read_workspace_version(Path(\"Cargo.toml\"))", text)
        self.assertIn("tag_matches_version(ref_name, version)", text)
        self.assertIn("needs.version.outputs.publish == 'true'", text)
        self.assertIn("args+=(--prerelease --latest=false --verify-tag)", text)


class ReleaseNotesTests(unittest.TestCase):
    CHANGELOG = (
        "# 变更\n\n## 2.2.1-alpha.10\n\nalpha ten\n\n## 2.2.1\n\nstable\n\n"
        "## 2.2.1-alpha.1 2026-12-16\n\nalpha one\n\n## 2.2.1-beta.2\n\nbeta two\n\n"
        "## 2.2.1-rc.1\n\nrc one\n"
    )

    def setUp(self) -> None:
        TMP_ROOT.mkdir(parents=True, exist_ok=True)
        self._tmp = tempfile.TemporaryDirectory(dir=TMP_ROOT)
        self.dir = Path(self._tmp.name)
        self.changelog = self.dir / "CHANGELOG.md"
        self.changelog.write_text(self.CHANGELOG, encoding="utf-8")

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _notes(self, version: str) -> tuple[subprocess.CompletedProcess[str], str | None]:
        output = self.dir / "notes.md"
        output.unlink(missing_ok=True)
        proc = _run([sys.executable, "-B", str(PACKAGING / "release-notes.py"), "--version", version, "--changelog", str(self.changelog), "--output", str(output)])
        return proc, output.read_text(encoding="utf-8") if output.exists() else None

    def test_versions_match_exactly(self) -> None:
        expected = {"2.2.1": "stable\n", "2.2.1-alpha.1": "alpha one\n", "2.2.1-alpha.10": "alpha ten\n", "2.2.1-beta.2": "beta two\n", "2.2.1-rc.1": "rc one\n"}
        for version, body in expected.items():
            proc, notes = self._notes(version)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(notes, body)

    def test_missing_section_returns_3(self) -> None:
        proc, notes = self._notes("2.2.1-alpha.2")
        self.assertEqual(proc.returncode, 3)
        self.assertIsNone(notes)

    def test_invalid_version_returns_2(self) -> None:
        proc, notes = self._notes("2.2.1-alpha.0")
        self.assertEqual(proc.returncode, 2)
        self.assertIsNone(notes)


if __name__ == "__main__":
    unittest.main()
