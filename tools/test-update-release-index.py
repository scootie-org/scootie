#!/usr/bin/env python3
"""Unit tests for tools/update-release-index.py."""
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

TOOLS = Path(__file__).resolve().parent
SCRIPT = TOOLS / "update-release-index.py"


def make_assets(directory: Path, tag: str) -> dict[str, str]:
    directory.mkdir(parents=True, exist_ok=True)
    sums = {}
    files = {
        f"scootie-dbc-{tag}.swu": b"dbc-swu-" + tag.encode(),
        f"scootie-dbc-{tag}.img.zck": b"dbc-zck-" + tag.encode(),
        f"scootie-dbc-{tag}.sdimg.sparse": b"dbc-sparse-" + tag.encode(),
        f"scootie-mdb-{tag}.swu": b"mdb-swu-" + tag.encode(),
        f"scootie-mdb-{tag}.img.zck": b"mdb-zck-" + tag.encode(),
        f"scootie-mdb-{tag}.sdimg.sparse": b"mdb-sparse-" + tag.encode(),
        f"scootie-mdb-{tag}.sdimg.zst": b"mdb-sdimg-" + tag.encode(),
    }
    for name, body in files.items():
        (directory / name).write_bytes(body)
        sums[name] = hashlib.sha256(body).hexdigest()
    (directory / "SHA256SUMS").write_text(
        "".join(f"{digest}  {name}\n" for name, digest in sorted(sums.items())),
        encoding="utf-8",
    )
    return sums


class UpdateReleaseIndexTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.index_dir = self.root / "releases"

    def run_script(self, channel: str, tag: str, assets_dir: Path, prerelease: str,
                   max_per_channel: int = 20):
        return subprocess.run(
            [
                "python3", str(SCRIPT),
                "--index-dir", str(self.index_dir),
                "--repo", "scootie-org/scootie",
                "--channel", channel,
                "--tag", tag,
                "--assets-dir", str(assets_dir),
                "--prerelease", prerelease,
                "--published-at", "2026-12-01T10:00:00Z",
                "--max-per-channel", str(max_per_channel),
            ],
            capture_output=True,
            text=True,
        )

    def test_multi_channel_index_and_dedup_and_cap(self):
        a1 = self.root / "a1"
        sums1 = make_assets(a1, "nightly-20261201T080000")
        r = self.run_script("nightly", "nightly-20261201T080000", a1, "true", max_per_channel=2)
        self.assertEqual(r.returncode, 0, r.stderr)

        a2 = self.root / "a2"
        sums2 = make_assets(a2, "nightly-20261201T090000")
        r = self.run_script("nightly", "nightly-20261201T090000", a2, "true", max_per_channel=2)
        self.assertEqual(r.returncode, 0, r.stderr)

        a3 = self.root / "a3"
        make_assets(a3, "nightly-20261201T100000")
        r = self.run_script("nightly", "nightly-20261201T100000", a3, "true", max_per_channel=2)
        self.assertEqual(r.returncode, 0, r.stderr)

        # Re-publishing an existing tag replaces rather than duplicates it.
        r = self.run_script("nightly", "nightly-20261201T100000", a3, "true", max_per_channel=2)
        self.assertEqual(r.returncode, 0, r.stderr)

        nightly = json.loads((self.index_dir / "nightly.json").read_text())
        self.assertEqual(
            [x["tag_name"] for x in nightly],
            ["nightly-20261201T100000", "nightly-20261201T090000"],
        )

        # Adding a testing release preserves nightly and populates both in latest.json.
        t1 = self.root / "t1"
        tsums = make_assets(t1, "testing-20261201T110000")
        r = self.run_script("testing", "testing-20261201T110000", t1, "true")
        self.assertEqual(r.returncode, 0, r.stderr)

        latest = json.loads((self.index_dir / "latest.json").read_text())
        self.assertEqual(set(latest.keys()), {"nightly", "testing"})
        self.assertEqual(latest["nightly"]["tag_name"], "nightly-20261201T100000")
        self.assertEqual(latest["testing"]["tag_name"], "testing-20261201T110000")
        self.assertTrue(latest["testing"]["prerelease"])

        assets_by_name = {a["name"]: a for a in latest["testing"]["assets"]}
        swu_name = "scootie-mdb-testing-20261201T110000.swu"
        sparse_name = "scootie-mdb-testing-20261201T110000.sdimg.sparse"
        self.assertIn(swu_name, assets_by_name)
        self.assertIn(sparse_name, assets_by_name)
        self.assertEqual(assets_by_name[sparse_name]["sha256"], tsums[sparse_name])
        self.assertNotIn("scootie-mdb-testing-20261201T110000.sdimg.zst", assets_by_name)
        self.assertEqual(
            assets_by_name[swu_name]["url"],
            f"https://github.com/scootie-org/scootie/releases/download/testing-20261201T110000/{swu_name}",
        )
        self.assertEqual(assets_by_name[swu_name]["sha256"], tsums[swu_name])
        self.assertEqual(sums1["scootie-mdb-nightly-20261201T080000.swu"] != "", True)
        self.assertEqual(sums2["scootie-mdb-nightly-20261201T090000.swu"] != "", True)

    def test_stable_release_sets_prerelease_false(self):
        s1 = self.root / "s1"
        make_assets(s1, "v1.0.0")
        r = self.run_script("stable", "v1.0.0", s1, "false")
        self.assertEqual(r.returncode, 0, r.stderr)
        latest = json.loads((self.index_dir / "latest.json").read_text())
        self.assertFalse(latest["stable"]["prerelease"])
        self.assertEqual(latest["stable"]["tag_name"], "v1.0.0")


if __name__ == "__main__":
    unittest.main()
