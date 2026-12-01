#!/usr/bin/env python3
"""Build identity contract; run on the build host with Python's stdlib only."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

TOOLS = Path(__file__).resolve().parent


class BuildVersionTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = Path(self.tmp.name)
        self.calls = root / "dates"
        date = root / "date"
        date.write_text('''#!/bin/sh
if [ "$2" = '+%Y%m%dT%H%M%S' ]; then
    echo called >> "$DATE_CALLS"
    echo 20261022T123456
else
    echo 20261022123456
fi
''')
        date.chmod(0o755)
        # Dry-run must never connect to the host, even when checking build logs.
        ssh = root / "ssh"
        ssh.write_text('#!/bin/sh\necho "unexpected SSH" >&2\nexit 99\n')
        ssh.chmod(0o755)
        self.env = {k: v for k, v in os.environ.items()
                    if not k.startswith("SCOOTIE_") and k not in ("GITHUB_REF", "REMOTE")}
        self.env.update(PATH=f"{root}:{self.env['PATH']}", DATE_CALLS=str(self.calls),
                        REMOTE="user@build-host")

    def run_tool(self, tool, *args, **env):
        return subprocess.run([str(TOOLS / tool), *args], env=self.env | env,
                              capture_output=True, text=True)

    def test_version_formats(self):
        for channel, branch, expected in [
            ("nightly", "dev", "nightly-20261022T123456"),
            ("nightly", "master", "nightly-20261022T123456"),
            ("testing", "main", "testing-20261022T123456"),
            ("testing", "master", "testing-20261022T123456"),
            ("testing", "feature/usb", "testing-20261022T123456"),
            ("nightly", "feature/USB fix", "custom-nightly-20261022T123456-feature-USBfix"),
        ]:
            with self.subTest(channel=channel, branch=branch):
                result = self.run_tool("build-version.sh", channel, branch)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.strip(), expected)

    def test_tag_and_explicit_override(self):
        for env, expected in [
            ({"GITHUB_REF": "refs/tags/v1.2.3"}, "v1.2.3"),
            ({"GITHUB_REF": "refs/tags/v1.2.3", "SCOOTIE_VERSION": "v2.0.0-rc1"}, "v2.0.0-rc1"),
        ]:
            result = self.run_tool("build-version.sh", **env)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.strip(), expected)
        self.assertFalse(self.calls.exists(), "release builds must not mint dated versions")

    def test_invalid_inputs(self):
        cases = [(("stable",), {}), (("nightly", "$$"), {}),
                 ((), {"SCOOTIE_VERSION": "v1;touch /tmp/wrong"}),
                 ((), {"SCOOTIE_VERSION": "v1\nnext"})]
        for args, env in cases:
            with self.subTest(args=args, env=env):
                self.assertNotEqual(self.run_tool("build-version.sh", *args, **env).returncode, 0)

    def test_both_boards_share_one_version_through_ssh_and_container(self):
        result = self.run_tool("build-board.sh", "--dry-run", "--no-sync",
                               "--branch", "master", "both")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.count("SCOOTIE_VERSION='nightly-20261022T123456'"), 2)
        self.assertEqual(result.stdout.count("--runtime-args '-e SCOOTIE_VERSION'"), 2)
        self.assertEqual(self.calls.read_text().splitlines(), ["called"])

    def test_explicit_build_version_reaches_container(self):
        result = self.run_tool("build-board.sh", "--dry-run", "--no-sync",
                               "--version", "v1.2.3", "mdb")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("SCOOTIE_VERSION='v1.2.3'", result.stdout)
        self.assertFalse(self.calls.exists())

    def test_delta_from_is_rejected_loudly(self):
        # Deltas are computed on the device against the active slot by zchunk;
        # there is no per-release predecessor and no xdelta3.
        for base in ("v1.2.3", "v1.2.4", "v1; touch /tmp/wrong", "v1\nnext"):
            result = self.run_tool("build-board.sh", "--dry-run", "--no-sync",
                                   "--version", "v1.2.4", "--delta-from", base, "both")
            self.assertNotEqual(result.returncode, 0)
            output = result.stdout + result.stderr
            self.assertIn("--delta-from", output)
            self.assertIn("zchunk", output)
            self.assertNotIn(".mender", output)

    def test_publishes_zchunk_assets_not_mender_or_xdelta(self):
        result = self.run_tool("build-board.sh", "--dry-run", "--no-sync",
                               "--version", "v1.2.4", "mdb")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("release-publish.py", result.stdout)
        self.assertNotIn(".mender", result.stdout)
        self.assertNotIn(".delta", result.stdout)
        script = (TOOLS / "build-board.sh").read_text()
        for gone in ("mender-delta-create.py", "command -v xdelta3"):
            self.assertNotIn(gone, script)


if __name__ == "__main__":
    unittest.main()
