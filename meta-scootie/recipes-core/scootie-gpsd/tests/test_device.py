#!/usr/bin/env python3
"""Exercise the shipped helper with isolated paths and stubbed daemon/control.

The udev check uses the actual USB hierarchy: vendor/product on the USB device,
interface number on its child. It catches combining those ATTRS in one rule.
Run on the remote build host: python3 -m unittest discover -s tests -v
"""
import os
from pathlib import Path
import subprocess
import tempfile
import time
import unittest

FILES = Path(__file__).resolve().parents[1] / "files"


class DeviceTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.device = self.root / "simtech_gps"
        self.service = self.root / "service"
        self.record = self.root / "calls"
        self.gpsd = self.root / "gpsd"
        self.control = self.root / "s6-svc"
        for executable, result in [(self.gpsd, 23), (self.control, 0)]:
            executable.write_text(f'#!/bin/sh\nprintf "%s\\n" "$*" >> "{self.record}"\nexit {result}\n')
            executable.chmod(0o755)
        source = (FILES / "scootie-gpsd-device").read_text()
        for before, after in [("/dev/simtech_gps", self.device), ("/run/service/gpsd", self.service),
                              ("/usr/sbin/gpsd", self.gpsd), ("/usr/bin/s6-svc", self.control)]:
            source = source.replace(before, str(after))
        self.helper = self.root / "helper"
        self.helper.write_text(source)

    def tearDown(self):
        self.temp.cleanup()

    def run_helper(self, *args):
        return subprocess.run(["/bin/sh", str(self.helper), *args], capture_output=True, text=True, timeout=3)

    def test_existing_device_execs_exact_foreground_command_and_preserves_exit(self):
        self.device.symlink_to("/dev/null")
        result = self.run_helper()
        self.assertEqual(result.returncode, 23)
        self.assertEqual(self.record.read_text().strip(), f"-N -n -F /run/gpsd.sock {self.device}")

    def test_missing_device_waits_quietly_then_opens_on_arrival(self):
        child = subprocess.Popen(["/bin/sh", str(self.helper)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        try:
            time.sleep(0.15)
            self.assertIsNone(child.poll())
            self.assertFalse(self.record.exists())
            self.device.symlink_to("/dev/null")
            _, error = child.communicate(timeout=3)
            self.assertEqual(child.returncode, 23)
            self.assertEqual(error.count("waiting"), 1)
            self.assertEqual(error.count("starting"), 1)
        finally:
            if child.poll() is None:
                child.kill()
                child.communicate()

    def test_coldplug_before_supervision_is_harmless(self):
        self.assertEqual(self.run_helper("changed").returncode, 0)
        self.assertFalse(self.record.exists())

    def test_hotplug_only_terminates_existing_supervised_process(self):
        (self.service / "supervise").mkdir(parents=True)
        os.mkfifo(self.service / "supervise/control")
        for _ in range(2):  # remove and re-add both force an old fd to close
            self.assertEqual(self.run_helper("changed").returncode, 0)
        self.assertEqual(self.record.read_text().splitlines(), [f"-t {self.service}"] * 2)

    def test_rules_separate_usb_device_and_interface_ancestors(self):
        rules = [line for line in (FILES / "99-scootie-gps.rules").read_text().splitlines()
                 if line and not line.startswith("#")]
        device = next(line for line in rules if 'ATTRS{idVendor}' in line)
        interface = next(line for line in rules if 'ATTRS{bInterfaceNumber}' in line)
        self.assertNotEqual(device, interface, "udev requires all ATTRS in one rule to match one parent")
        self.assertIn('ATTRS{idProduct}=="9001"', device)
        self.assertIn('ENV{.SCOOTIE_SIM7100}="1"', device)
        self.assertIn('ENV{.SCOOTIE_SIM7100}=="1"', interface)
        self.assertIn('ATTRS{bInterfaceNumber}=="01"', interface)
        self.assertIn('SYMLINK+="simtech_gps"', interface)
        self.assertIn('ENV{SCOOTIE_GPS_PORT}="1"', interface)
        removal = next(line for line in rules if 'remove' in line)
        self.assertNotIn('ATTRS{', removal, "removed USB parents cannot be inspected")
        self.assertIn('ENV{SCOOTIE_GPS_PORT}=="1"', removal)


if __name__ == "__main__":
    unittest.main()
