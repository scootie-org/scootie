"""Host tests for the scootie-onboot oneshot and helper script."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


RECIPE = Path(__file__).resolve().parents[1]
SCRIPT = RECIPE / "files/bin/scootie-onboot"
UNIT_DIR = RECIPE / "files/s6-rc/source/scootie-onboot"


class OnbootTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def run_onboot(self, hook_path):
        env = dict(os.environ, SCOOTIE_ONBOOT_SCRIPT=str(hook_path))
        return subprocess.run(
            ["sh", str(SCRIPT)], env=env, capture_output=True, text=True
        )

    def test_missing_script_is_silent_noop(self):
        res = self.run_onboot(self.root / "onboot.sh")
        self.assertEqual(res.returncode, 0)
        self.assertEqual(res.stdout, "")
        self.assertEqual(res.stderr, "")

    def test_non_executable_script_warns_and_succeeds(self):
        hook = self.root / "onboot.sh"
        hook.write_text("#!/bin/sh\necho ran\n")
        hook.chmod(0o644)
        res = self.run_onboot(hook)
        self.assertEqual(res.returncode, 0)
        self.assertEqual(res.stdout, "")
        self.assertIn("not executable", res.stderr)

    def test_executable_script_runs(self):
        marker = self.root / "ran"
        hook = self.root / "onboot.sh"
        hook.write_text(f"#!/bin/sh\necho ok > {marker}\n")
        hook.chmod(0o755)
        res = self.run_onboot(hook)
        self.assertEqual(res.returncode, 0)
        self.assertEqual(marker.read_text().strip(), "ok")

    def test_failing_script_is_non_fatal(self):
        hook = self.root / "onboot.sh"
        hook.write_text("#!/bin/sh\nexit 42\n")
        hook.chmod(0o755)
        res = self.run_onboot(hook)
        self.assertEqual(res.returncode, 0)
        self.assertIn("42", res.stderr)

    def test_s6_rc_unit_definition(self):
        self.assertEqual((UNIT_DIR / "type").read_text().strip(), "oneshot")
        deps = set((UNIT_DIR / "dependencies").read_text().split())
        self.assertEqual(deps, {"scootie-bus-ready", "scootie-udev-trigger"})
        up_lines = (UNIT_DIR / "up").read_text().splitlines()
        self.assertEqual(up_lines[0], "#!/usr/bin/execlineb -P")
        self.assertIn("/usr/bin/scootie-onboot", up_lines)


if __name__ == "__main__":
    unittest.main()
