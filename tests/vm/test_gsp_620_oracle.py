"""Check C-header evidence handling with local synthetic trees."""

import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

ORACLE = Path(__file__).resolve().parents[2] / "tools/oracle_gsp_620.py"
SPEC = importlib.util.spec_from_file_location("oracle_gsp_620", ORACLE)
oracle = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(oracle)


class GspOracleTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name) / "header tree"
        self.report = Path(scratch.name) / "gsp-620-release-conformance.json"
        self.headers = [
            "src/nvidia/arch/nvalloc/common/inc/mctp_format.h",
            "src/nvidia/arch/nvalloc/common/inc/nvdm_format.h",
            "src/nvidia/inc/kernel/gsp/gsp_fw_wpr_meta.h",
            "src/nvidia/interface/vgpu/rpc_global_enums.h",
            "src/nvidia/interface/gmcapi/gmcapi_base.h",
            "src/nvidia/interface/gmcapi/gmcapi_system_info.h",
            "src/nvidia/interface/gmcapi/gmcapi_gsp_config.h",
        ]

    def write_tree(self):
        for name in self.headers:
            header = self.root / name
            header.parent.mkdir(parents=True, exist_ok=True)
            header.write_text(f"/* fixture: {name} */\n", encoding="utf-8")
        (self.root / "version.mk").write_text(
            "NVIDIA_NVID_VERSION = 620.73.04\nNVIDIA_VERSION = 620.70.06\n",
            encoding="utf-8",
        )

    def run_oracle(self, c_values=None, report=None):
        output = io.StringIO()
        with (
            patch.object(oracle, "OPEN_GPU_ROOT", str(self.root)),
            patch.object(oracle.subprocess, "run", return_value=subprocess.CompletedProcess([], 0)),
            patch.object(oracle.subprocess, "check_output", return_value=json.dumps(c_values)),
            contextlib.redirect_stdout(output),
        ):
            # Never let a synthetic run touch the repository's conformance record.
            rc = oracle.main(report_path=self.report if report is None else report)
        return rc, json.loads(output.getvalue())

    def test_missing_headers_are_reported_as_unavailable(self):
        self.assertEqual(self.run_oracle()[0], 2)
        self.write_tree()
        (self.root / self.headers[0]).unlink()
        rc, result = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 2)
        self.assertEqual(result["status"], "skipped")
        self.assertEqual(result["source_tree"], str(self.root.resolve()))

    def test_success_and_mismatch_identify_the_actual_header_tree(self):
        self.write_tree()
        rc, result = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 0)
        self.assertEqual(result["status"], "passed")
        self.assertEqual(result["source_tree"], str(self.root.resolve()))
        self.assertEqual(result["source_version"], "620.70.06")
        expected = {name: hashlib.sha256((self.root / name).read_bytes()).hexdigest()
                    for name in self.headers}
        self.assertEqual(result["header_sha256"], expected)

        different = dict(oracle.EXPECTED_RUST, sizeof_gmcapi_header=0)
        rc, result = self.run_oracle(different)
        self.assertEqual(rc, 1)
        self.assertEqual(result["status"], "failed")
        self.assertEqual(result["header_sha256"], expected)
        self.assertEqual(result["diffs"][0]["field"], "sizeof_gmcapi_header")

    def test_all_620_patch_releases_pass_the_gate(self):
        # Spelled out rather than derived from EXPECTED_SOURCE_VERSIONS: shrinking that
        # tuple must not silently drop a supported release from the gate this test asserts.
        self.assertEqual(
            set(oracle.EXPECTED_SOURCE_VERSIONS),
            {"620.70.06", "620.73.04", "620.85.02"},
        )
        self.write_tree()
        for version in ("620.70.06", "620.73.04", "620.85.02"):
            (self.root / "version.mk").write_text(
                f"NVIDIA_VERSION = {version}\n", encoding="utf-8"
            )
            rc, result = self.run_oracle(oracle.EXPECTED_RUST)
            self.assertEqual(rc, 0, result)
            self.assertEqual(result["status"], "passed")
            self.assertEqual(result["source_version"], version)

    def test_passing_run_records_the_verified_release(self):
        self.write_tree()
        rc, result = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 0, result)
        self.assertEqual(
            json.loads(self.report.read_text(encoding="utf-8")),
            {
                "verified_against": result["source_version"],
                "source_tree": result["source_tree"],
                "checked_fields": result["checked_fields"],
                "status": "passed",
            },
        )

    def test_failing_run_leaves_the_conformance_record_untouched(self):
        self.write_tree()
        rc, _ = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 0)
        before = self.report.read_text(encoding="utf-8")

        different = dict(oracle.EXPECTED_RUST, sizeof_gmcapi_header=0)
        rc, result = self.run_oracle(different)
        self.assertEqual(rc, 1)
        self.assertEqual(result["status"], "failed")
        self.assertEqual(self.report.read_text(encoding="utf-8"), before)

    def test_unwritable_report_destination_fails_the_run(self):
        self.write_tree()
        # A directory as the destination makes the publish fail regardless of privileges.
        rc, result = self.run_oracle(oracle.EXPECTED_RUST, report=self.root)
        self.assertEqual(rc, 1)
        self.assertEqual(result["status"], "failed")
        self.assertIn("cannot record conformance result", result["error"])
        self.assertFalse(result["passed"])

    def test_failed_publish_preserves_the_previous_record(self):
        self.write_tree()
        rc, _ = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 0)
        before = self.report.read_text(encoding="utf-8")

        # A rename that fails mid-publish must leave the old record intact and take the
        # temporary file with it, so no reader sees an empty or partial record.
        with patch.object(oracle.os, "replace", side_effect=OSError("cross-device link")):
            rc, result = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 1)
        self.assertEqual(result["status"], "failed")
        self.assertIn("cannot record conformance result", result["error"])
        self.assertEqual(self.report.read_text(encoding="utf-8"), before)
        self.assertEqual(list(self.report.parent.glob(".gsp-620-release-conformance.json*")), [])

    def test_publish_preserves_the_records_permissions(self):
        self.write_tree()
        # An existing record keeps its mode, so publishing it does not take read access
        # away from other accounts on a shared checkout (mkstemp creates 0600).
        self.report.write_text("{}\n", encoding="utf-8")
        os.chmod(self.report, 0o640)
        rc, _ = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 0)
        self.assertEqual(self.report.stat().st_mode & 0o777, 0o640)

        # A deliberately locked record stays locked rather than being republished
        # world-readable, which would expose it to accounts that could not read it.
        os.chmod(self.report, 0o000)
        rc, _ = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 0)
        self.assertEqual(self.report.stat().st_mode & 0o777, 0o000)

        # A record published for the first time is not left owner-only either.
        self.report.unlink()
        rc, _ = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 0)
        self.assertTrue(self.report.stat().st_mode & 0o044)

    def test_default_report_destination_is_the_repository_record(self):
        # Real runs (and no report_path) must still target the repository-level file.
        self.assertEqual(
            oracle.CONFORMANCE_REPORT,
            ORACLE.resolve().parent.parent / "reports" / "gsp-620-release-conformance.json",
        )

    def test_unsupported_release_is_skipped(self):
        self.write_tree()
        (self.root / "version.mk").write_text(
            "NVIDIA_VERSION = 619.99.99\n", encoding="utf-8"
        )
        rc, result = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 2)
        self.assertEqual(result["status"], "skipped")
        self.assertEqual(result["source_version"], "619.99.99")
        self.assertIn(
            f"expected NVIDIA_VERSION {' or '.join(oracle.EXPECTED_SOURCE_VERSIONS)}",
            result["error"],
        )


if __name__ == "__main__":
    unittest.main()
