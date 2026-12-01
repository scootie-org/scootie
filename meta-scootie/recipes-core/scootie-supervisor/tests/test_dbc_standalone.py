"""Run on the build host. Exercise mode switches with an isolated supervisor."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


RECIPE = Path(__file__).resolve().parents[1]


class StandaloneTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.run = self.root / "run/scootie"
        self.run.mkdir(parents=True)
        self.role = self.root / "netcfg"
        self.role.write_text("SCOOTIE_ROLE=dbc\n")
        self.calls = self.root / "calls"
        self.marker = self.run / "dbc-standalone"
        script = (RECIPE / "files/bin/dbc-standalone.sh").read_text()
        script = script.replace("/etc/scootie/netcfg", str(self.role))
        script = script.replace("/run/scootie", str(self.run))
        script = script.replace("/run/service/scootie-bus", str(self.root / "service"))
        script = script.replace("/usr/bin/scootie-broker", str(self.root / "scootie-broker"))
        self.script = self.root / "script"
        self.script.write_text(script)
        for command in ("s6-svc", "s6-svwait", "scootie-cli", "scootie-broker", "id"):
            stub = self.root / command
            stub.write_text('''#!/bin/sh
name=${0##*/}
echo "$name $*" >> "$TEST_CALLS"
case "$name" in
    id) echo 0 ;;
    s6-svwait) exit "${TEST_STOP_FAIL:-0}" ;;
    scootie-cli)
        if [ "$1" = broker ]; then
            test -f "$TEST_MARKER" || exit 99
        fi ;;
esac
''')
            stub.chmod(0o755)
        # Override built-in id selection on BusyBox as well.
        self.script.write_text('id() { "' + str(self.root / "id") + '" "$@"; }\n' + script)
        self.env = dict(os.environ, PATH=f"{self.root}:{os.environ['PATH']}",
                        TEST_CALLS=str(self.calls), TEST_MARKER=str(self.marker))

    def invoke(self, action, success=True):
        result = subprocess.run(["busybox", "sh", str(self.script), action],
                                capture_output=True, text=True, env=self.env)
        self.assertEqual(result.returncode == 0, success, result.stderr)
        return result

    def test_start_then_stop(self):
        self.invoke("start")
        self.assertTrue(self.marker.exists())
        calls = self.calls.read_text().splitlines()
        self.assertTrue(calls[1].startswith("s6-svc -d "))
        self.assertTrue(calls[2].startswith("s6-svwait -d -t 5000 "))
        self.assertTrue(calls[3].startswith("s6-svc -u "))
        self.assertIn("scootie-cli push vehicle state=parked brake:left=off brake:right=off", calls)
        self.assertFalse((self.run / "dbc-standalone-switch").exists())
        self.invoke("stop")
        self.assertFalse(self.marker.exists())

    def test_failed_stop_keeps_mode_and_restarts(self):
        self.marker.touch()
        self.env["TEST_STOP_FAIL"] = "1"
        self.invoke("stop", success=False)
        self.assertTrue(self.marker.exists())
        self.assertIn("s6-svc -u", self.calls.read_text())
        self.assertNotIn("scootie-cli", self.calls.read_text())

    def test_non_dbc_rejected(self):
        self.role.write_text("SCOOTIE_ROLE=mdb\n")
        self.invoke("start", success=False)
        self.assertFalse(self.marker.exists())
        self.assertFalse(self.calls.exists())

    def test_supervised_launch_selects_role(self):
        self.invoke("run-broker")
        self.assertIn("--bridge-connect 192.168.7.1:7379", self.calls.read_text())
        self.calls.unlink()
        self.marker.touch()
        self.invoke("run-broker")
        calls = self.calls.read_text()
        self.assertNotIn("--bridge-connect", calls)
        self.assertNotIn("/data", calls)
        self.assertIn("dbc-bench-settings.toml", calls)

    def test_concurrent_switch_rejected(self):
        (self.run / "dbc-standalone-switch").mkdir()
        self.invoke("start", success=False)
        self.assertNotIn("s6-svc", self.calls.read_text())


if __name__ == "__main__":
    unittest.main()
