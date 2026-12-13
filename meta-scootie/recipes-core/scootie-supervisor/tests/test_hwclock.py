"""Run on the build host: python3 -m unittest discover -s <this directory>.

Exercise the shipped script under BusyBox, replacing only absolute paths and
date so tests never set the host clock or write its /etc and /data.
"""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


RECIPE = Path(__file__).resolve().parents[1]


class ClockTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.stamp = self.root / "data/scootie/hwclock"
        self.seed = self.root / "etc/build-timestamp"
        self.seed.parent.mkdir()
        self.calls = self.root / "date-calls"
        script = (RECIPE / "files/bin/scootie-hwclock").read_text()
        for path in ("/etc/default/scootie-hwclock", "/etc/build-timestamp",
                     "/data/scootie/hwclock"):
            script = script.replace(path, str(self.root / path.lstrip("/")))
        self.script = self.root / "scootie-hwclock"
        # BusyBox may prefer its built-in date applet over PATH. A shell
        # function intercepts both forms, including on those builds.
        self.script.write_text('date() { "$TEST_DATE" "$@"; }\n' + script)
        date = self.root / "date"
        date.write_text('''#!/bin/sh
case "$*" in
    "-u +%s") echo "$TEST_NOW" ;;
    "-u -s @"*)
        echo "$3" >> "$TEST_CALLS"
        exit "${TEST_DATE_FAIL:-0}"
        ;;
    *) exit 99 ;;
esac
''')
        date.chmod(0o755)
        self.env = dict(os.environ, TEST_DATE=str(date),
                        TEST_NOW="100", TEST_CALLS=str(self.calls))

    def saved(self, text):
        self.stamp.parent.mkdir(parents=True, exist_ok=True)
        self.stamp.write_text(text)

    def run_clock(self, action="load", success=True):
        result = subprocess.run(["busybox", "sh", str(self.script), action],
                                env=self.env, capture_output=True, text=True)
        if success:
            self.assertEqual(result.returncode, 0, result.stderr)
        else:
            self.assertNotEqual(result.returncode, 0)
        return self.calls.read_text() if self.calls.exists() else ""

    def test_fresh_device_uses_build_seed(self):
        self.seed.write_text("1790000000\n")
        self.assertEqual(self.run_clock(), "@1790000000\n")
        self.assertFalse(self.stamp.exists())

    def test_saved_time_newer_than_build(self):
        self.seed.write_text("200\n")
        self.saved("300\n")
        self.assertEqual(self.run_clock(), "@300\n")

    def test_update_build_newer_than_saved_time(self):
        self.seed.write_text("300\n")
        self.saved("200\n")
        self.assertEqual(self.run_clock(), "@300\n")

    def test_never_moves_current_clock_backward(self):
        self.env["TEST_NOW"] = "400"
        self.seed.write_text("200\n")
        self.saved("300\n")
        self.assertEqual(self.run_clock(), "")

    def test_missing_seeds_leave_clock_alone(self):
        self.assertEqual(self.run_clock(), "")

    def test_invalid_saved_values_do_not_hide_build_seed(self):
        self.seed.write_text("200\n")
        for invalid in ("", "garbage", "-1", "10\n20", "9" * 40):
            with self.subTest(invalid=invalid):
                self.saved(invalid)
                self.calls.unlink(missing_ok=True)
                self.assertEqual(self.run_clock(), "@200\n")

    def test_setting_clock_failure_is_reported(self):
        self.seed.write_text("200\n")
        self.env["TEST_DATE_FAIL"] = "1"
        self.run_clock(success=False)

    def test_save_uses_persistent_partition_and_keeps_floor(self):
        self.seed.write_text("300\n")
        self.saved("200\n")
        self.assertEqual(self.run_clock("save"), "")
        self.assertEqual(self.stamp.read_text(), "300\n")
        self.env["TEST_NOW"] = "400"
        self.run_clock("save")
        self.assertEqual(self.stamp.read_text(), "400\n")
        self.env["TEST_NOW"] = "100"
        self.run_clock("save")
        self.assertEqual(self.stamp.read_text(), "400\n")
        self.assertEqual(list(self.stamp.parent.iterdir()), [self.stamp])
        self.assertEqual(self.seed.read_text(), "300\n")

    def test_save_creates_persistent_directory(self):
        self.run_clock("save")
        self.assertEqual(self.stamp.read_text(), "100\n")


class ImageSeedTests(unittest.TestCase):
    def test_all_os_images_bake_epoch_at_rootfs_assembly(self):
        images = RECIPE.parent / "images"
        for board in ("mdb", "dbc"):
            for variant in ("", "-bootstrap"):
                recipe = images / f"scootie-{board}{variant}-image.bb"
                self.assertIn("require scootie-hwclock-seed.inc", recipe.read_text())
        include = (images / "scootie-hwclock-seed.inc").read_text()
        function = include[include.index("scootie_seed_hwclock() {"):]
        # The seed must be the declared build epoch: `date` here made every
        # rebuild of a tag a different slot, so the wall clock is banned.
        self.assertNotIn("date ", function)
        with tempfile.TemporaryDirectory() as directory:
            # Execute the actual postprocess function with BitBake paths
            # expanded. ${SCOOTIE_CLOCK_FLOOR} is what the version parser
            # yields for nightly-20261213T203332.
            function = function.replace("${IMAGE_ROOTFS}", directory)
            function = function.replace("${sysconfdir}", "/etc")
            function = function.replace("${SCOOTIE_CLOCK_FLOOR}", "1797194012")
            runs = []
            for _ in range(2):
                subprocess.run(["busybox", "sh", "-ec",
                                function + "\nscootie_seed_hwclock"], check=True)
                runs.append((Path(directory) / "etc/build-timestamp").read_text())
            self.assertEqual(runs[0], "1797194012\n")
            self.assertEqual(runs[1], runs[0], "the seed must not depend on the clock")
            self.assertGreaterEqual(int(runs[0]), 1_000_000_000,
                                    "a missing timestamp would write an empty floor")


class ClockFloorTests(unittest.TestCase):
    """The floor comes from the version stamp, never oe-core's 2018 default."""

    def setUp(self):
        include = (RECIPE.parent / "images/scootie-hwclock-seed.inc").read_text()
        start = include.index("def scootie_clock_floor_from_version(")
        end = include.index("def scootie_clock_floor(d):")
        scope = {}
        exec(include[start:end], scope)
        self.parse = scope["scootie_clock_floor_from_version"]
        self.include = include

    def test_nightly_and_testing_versions_carry_their_build_time(self):
        self.assertEqual(self.parse("nightly-20261213T203332"), 1797194012)
        self.assertEqual(self.parse("testing-20261213T203332"), 1797194012)
        self.assertEqual(self.parse("custom-nightly-20261213T203332-feat-x"),
                         1797194012)

    def test_versions_without_a_stamp_fall_back(self):
        for version in ("v1.2.3", "", None, "nightly-20261399T999999",
                        "nightly-120261213T203332"):
            self.assertIsNone(self.parse(version), version)

    def test_floor_is_not_the_oe_core_default(self):
        self.assertIn('SCOOTIE_CLOCK_FLOOR ??= "${@scootie_clock_floor(d)}"',
                      self.include)
        self.assertIn("${SCOOTIE_CLOCK_FLOOR}", self.include)
        self.assertNotIn('"${REPRODUCIBLE_TIMESTAMP_ROOTFS}" >', self.include)


if __name__ == "__main__":
    unittest.main()
