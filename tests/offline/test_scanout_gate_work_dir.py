# SPDX-License-Identifier: MIT
"""Offline tests for the scanout gate work-directory hardening."""
from __future__ import annotations

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
SCRIPT = REPO / "scanout-retest.sh"


class TestWorkDir(unittest.TestCase):
    def run_gate(self, *args: str) -> subprocess.CompletedProcess[str]:
        command = ["bash", str(SCRIPT), "--card", "/nonexistent/drm", "--probe-only", *args]
        return subprocess.run(command, capture_output=True, text=True, timeout=20,
                              check=False)

    def test_rejects_symlinked_work_dir(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            real = root / "real"
            real.mkdir(mode=0o700)
            link = root / "link"
            link.symlink_to(real)
            proc = self.run_gate("--work", str(link))
            self.assertEqual(proc.returncode, 2, proc.stderr)
            self.assertIn("contains a symlink", proc.stderr)
            self.assertFalse((real / "verdict.txt").exists())

    def test_rejects_non_empty_work_dir(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td) / "work"
            work.mkdir(mode=0o700)
            (work / "leftover").write_text("x")
            proc = self.run_gate("--work", str(work))
            self.assertEqual(proc.returncode, 2, proc.stderr)
            self.assertIn("must be empty", proc.stderr)

    @unittest.skipIf(os.geteuid() == 0, "root can list any directory")
    def test_rejects_unlistable_work_dir_and_leaves_it_alone(self):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td) / "work"
            work.mkdir()
            (work / "verdict.txt").write_text("x")
            work.chmod(0o300)
            proc = self.run_gate("--work", str(work))
            mode = work.stat().st_mode & 0o777
            work.chmod(0o700)
            self.assertEqual(proc.returncode, 2, proc.stderr)
            self.assertIn("cannot list", proc.stderr)
            self.assertEqual(mode, 0o300)
            self.assertEqual((work / "verdict.txt").read_text(), "x")

    def test_rejects_relative_work_dir(self):
        proc = self.run_gate("--work", "relative-work")
        self.assertEqual(proc.returncode, 2, proc.stderr)
        self.assertIn("must be an absolute path", proc.stderr)

    def test_trailing_dot_component_terminates(self):
        # --work /tmp/gate/. used to loop forever because "." was skipped
        # without consuming the final component.
        with tempfile.TemporaryDirectory() as td:
            work = Path(td) / "work"
            work.mkdir(mode=0o700)
            proc = self.run_gate("--work", f"{work}/.")
            # Reaching the card check (3) is the happy path; a blown-up
            # noexec /tmp stops at the exec probe (2) instead. Both prove the
            # existing directory's final "." was consumed and the loop ended.
            self.assertIn(proc.returncode, (2, 3), proc.stderr)
            self.assertTrue(work.is_dir())

    def test_modeset_must_be_requested(self):
        for args in ((), ("--modeset", "--probe-only")):
            proc = subprocess.run(["bash", str(SCRIPT), *args], capture_output=True,
                                  text=True, timeout=20, check=False)
            self.assertEqual(proc.returncode, 2, proc.stderr)
            self.assertIn("--modeset to take over the display", proc.stderr)

    def test_rejects_zero_frames(self):
        proc = self.run_gate("--frames", "0")
        self.assertEqual(proc.returncode, 2, proc.stderr)
        self.assertIn("greater than zero", proc.stderr)

    def test_rejects_missing_intermediate_parent(self):
        # Only the final component may be created. Accepting a deeper missing
        # path used to truncate it and write verdict.txt into the parent.
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            proc = self.run_gate("--work", str(root / "missing" / "child"))
            self.assertEqual(proc.returncode, 2, proc.stderr)
            self.assertIn("parent does not exist", proc.stderr)
            self.assertFalse((root / "missing").exists())

    def test_rejects_group_writable_ancestor(self):
        with tempfile.TemporaryDirectory() as td:
            parent = Path(td) / "open"
            parent.mkdir()
            parent.chmod(0o777)
            proc = self.run_gate("--work", str(parent / "work"))
            self.assertEqual(proc.returncode, 2, proc.stderr)
            self.assertIn("writable by group or others", proc.stderr)

    def test_rejects_sticky_writable_work_leaf(self):
        # Sticky stops other users from removing entries, not from creating new
        # fixed-name entries in the window before chmod 700. The leaf itself must
        # already be private, even when it is owned by the caller.
        with tempfile.TemporaryDirectory() as td:
            work = Path(td) / "work"
            work.mkdir()
            work.chmod(0o1777)
            proc = self.run_gate("--work", str(work))
            self.assertEqual(proc.returncode, 2, proc.stderr)
            self.assertIn("writable by group or others", proc.stderr)

    def test_rejects_sticky_writable_leaf_with_trailing_dot_or_slashes(self):
        # A trailing "/." or "//" must not make the writable leaf look like an
        # ancestor whose sticky bit is allowed.
        for suffix in ("/.", "//"):
            with self.subTest(suffix=suffix), tempfile.TemporaryDirectory() as td:
                work = Path(td) / "work"
                work.mkdir()
                work.chmod(0o1777)
                proc = self.run_gate("--work", f"{work}{suffix}")
                self.assertEqual(proc.returncode, 2, proc.stderr)
                self.assertIn("writable by group or others", proc.stderr)

    def test_rejects_group_writable_default_cache_base(self):
        # The default cache base is not passed through --work, so it has to go
        # through the same ancestor validation instead of a bare mkdir -p.
        with tempfile.TemporaryDirectory() as td:
            parent = Path(td) / "cache"
            parent.mkdir()
            parent.chmod(0o777)
            env = dict(os.environ, XDG_CACHE_HOME=str(parent))
            command = ["bash", str(SCRIPT), "--card", "/nonexistent/drm", "--probe-only"]
            proc = subprocess.run(command, capture_output=True, text=True,
                                  timeout=20, check=False, env=env)
            self.assertEqual(proc.returncode, 2, proc.stderr)
            self.assertIn("writable by group or others", proc.stderr)


if __name__ == "__main__":
    unittest.main()
