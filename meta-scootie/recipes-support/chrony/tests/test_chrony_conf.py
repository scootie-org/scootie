#!/usr/bin/env python3
"""Contract checks for the MDB and DBC chrony configurations."""

import pathlib
import unittest

RECIPE = pathlib.Path(__file__).resolve().parent.parent
MDB_CONF = RECIPE / "files" / "chrony-mdb.conf"
DBC_CONF = RECIPE / "files" / "chrony-dbc.conf"
BBAPPEND = RECIPE / "chrony_%.bbappend"


def active_lines(path: pathlib.Path) -> list[str]:
    return [
        line.strip()
        for line in path.read_text().splitlines()
        if line.strip() and not line.strip().startswith("#")
    ]


class TestChronyConfig(unittest.TestCase):
    def test_mdb_enables_manual_gps_and_serves_dbc(self):
        lines = active_lines(MDB_CONF)
        self.assertIn("manual", lines)
        self.assertIn("makestep 1.0 -1", lines)
        self.assertIn("local stratum 10", lines)
        self.assertIn("driftfile /var/lib/chrony/drift", lines)
        for subnet in ("192.168.7.0/24", "192.168.8.0/24", "192.168.9.0/24"):
            self.assertIn(f"allow {subnet}", lines)
        self.assertTrue(any(l.startswith("pool ") for l in lines))

    def test_dbc_syncs_only_from_mdb(self):
        lines = active_lines(DBC_CONF)
        self.assertIn("makestep 1.0 -1", lines)
        self.assertIn("driftfile /var/lib/chrony/drift", lines)
        servers = [l for l in lines if l.startswith(("server ", "pool "))]
        self.assertEqual(len(servers), 1, f"expected single MDB server, got {servers}")
        self.assertTrue(servers[0].startswith("server 192.168.7.1 "), servers[0])
        self.assertFalse(any(l.startswith("allow ") for l in lines))

    def test_bbappend_is_machine_arch(self):
        text = BBAPPEND.read_text()
        self.assertIn('PACKAGE_ARCH = "${MACHINE_ARCH}"', text)
        self.assertIn("chrony-mdb.conf", text)
        self.assertIn("chrony-dbc.conf", text)


if __name__ == "__main__":
    unittest.main()
