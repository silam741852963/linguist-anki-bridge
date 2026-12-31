"""Unit tests for scripts/release-check.py: MSRV toolchain check and archived logs.

Run: python3 -m unittest discover -s scripts/tests
"""
import hashlib
import importlib.util
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "release-check.py"
spec = importlib.util.spec_from_file_location("release_check", SCRIPT)
rc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rc)


class MsrvToolchain(unittest.TestCase):
    def test_a_missing_toolchain_is_refused_not_replaced_by_another_cargo(self):
        saved = rc.MSRV_BIN
        try:
            rc.MSRV_BIN = Path(tempfile.mkdtemp()) / "bin"
            self.assertTrue(rc.msrv_problem().startswith("MSRV_TOOLCHAIN_MISSING"))
        finally:
            rc.MSRV_BIN = saved

    def test_a_toolchain_reporting_another_version_is_refused(self):
        saved = rc.MSRV_BIN
        try:
            bin_dir = Path(tempfile.mkdtemp())
            for tool in ("cargo", "rustc"):
                path = bin_dir / tool
                path.write_text(f"#!/bin/sh\necho '{tool} 1.0.0 (old)'\n")
                path.chmod(0o755)
            rc.MSRV_BIN = bin_dir
            self.assertTrue(rc.msrv_problem().startswith("MSRV_TOOLCHAIN_MISMATCH"))
        finally:
            rc.MSRV_BIN = saved


class ArchivedLogs(unittest.TestCase):
    def test_the_whole_redacted_output_is_archived_with_its_digest(self):
        out = Path(tempfile.mkdtemp())
        saved = rc.DEV
        try:
            rc.DEV = out
            runner = rc.Runner(out)
            result = runner.run("long", ["python3", "-c", "print('x' * 100000 + 'END')"])
        finally:
            rc.DEV = saved
        archived = (out / "logs" / "long.txt").read_bytes()
        self.assertIn(b"x" * 100000 + b"END", archived)
        self.assertEqual(result["log_digest"], hashlib.sha256(archived).hexdigest())


if __name__ == "__main__":
    unittest.main()
