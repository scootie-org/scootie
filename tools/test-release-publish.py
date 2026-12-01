#!/usr/bin/env python3
"""Publisher contract: run on a host with zck and unzck.

Builds a 256 MiB slot ext4, publishes it, then checks the emitted zchunk
assets and the sw-description/cpio packaging against the pinned SWUpdate
semantics (see meta-scootie/recipes-support/swupdate/README.md).

    python3 tools/test-release-publish.py
"""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

TOOLS = Path(__file__).resolve().parent
SLOT_BYTES = 256 * 1024 * 1024
BOARD, TAG = "mdb", "v1.2.3"

need = {name: shutil.which(name) for name in ("zck", "unzck", "mkfs.ext4", "debugfs")}
missing = [name for name, path in need.items() if not path]


def load_publisher():
    spec = importlib.util.spec_from_file_location("release_publish", TOOLS / "release-publish.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def run(*args, **kwargs):
    return subprocess.run(args, check=True, capture_output=True, text=True, **kwargs)


def make_slot(path):
    """A deterministic 256 MiB ext4 with the four slot files (mkfs -d)."""
    with tempfile.TemporaryDirectory() as staging:
        root = Path(staging)
        (root / "boot").mkdir()
        # Representative sizes, not the real payload: enough changed content
        # for several chunks, and a zero tail like a partitioned slot.
        (root / "os.squashfs").write_bytes(
            bytes(range(256)) * 4096 * 8 + b"\0" * (4096 * 512))
        (root / "boot" / "zImage").write_bytes(b"K" * (4096 * 100))
        (root / "boot" / "ramdisk.cpio").write_bytes(b"R" * (4096 * 50))
        run(need["mkfs.ext4"], "-F", "-q", "-t", "ext4", "-b", "4096",
            "-L", "slot", "-U", "5c0071e0-0000-4000-8000-000000000001",
            "-E", "hash_seed=5c0071e0-0000-4000-8000-000000000002,"
                  "lazy_itable_init=0,lazy_journal_init=0,root_owner=0:0",
            "-d", str(root), str(path), str(SLOT_BYTES // 4096),
            env=os.environ | {"SOURCE_DATE_EPOCH": "1735689600"})
    assert path.stat().st_size == SLOT_BYTES


def read_cpio(data):
    """Return [(name, payload)] for a newc cpio archive."""
    entries, pos = [], 0
    while True:
        assert data[pos:pos + 6] == b"070701", f"bad cpio magic at {pos}"
        fields = [int(data[pos + 6 + 8 * i:pos + 14 + 8 * i], 16) for i in range(13)]
        mode, size, namesize = fields[1], fields[6], fields[11]
        pos += 110
        name = data[pos:pos + namesize - 1].decode()
        pos += namesize
        pos = (pos + 3) & ~3
        payload = data[pos:pos + size]
        pos += size
        pos = (pos + 3) & ~3
        if name == "TRAILER!!!":
            return entries
        entries.append((name, payload))


class PublisherTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if missing:
            raise unittest.SkipTest(
                "missing host tools: " + ", ".join(missing) +
                " (build zchunk from source and put zck/unzck on PATH)")
        cls.tmp = tempfile.TemporaryDirectory()
        cls.root = Path(cls.tmp.name)
        cls.slot = cls.root / "slot.ext4"
        make_slot(cls.slot)
        cls.out = cls.root / "artifacts"
        cls.out.mkdir()
        cls.module = load_publisher()
        env = os.environ.copy()
        # The /tmp zchunk build needs its private libdir; PATH-only installs
        # work unchanged.
        cls.result = run("python3", str(TOOLS / "release-publish.py"),
                         "--board", BOARD, "--tag", TAG, "--slot", str(cls.slot),
                         "--out", str(cls.out), "--channel", "nightly",
                         "--base-url", "https://ota.example/nightly", env=env)

    @classmethod
    def tearDownClass(cls):
        if hasattr(cls, "tmp"):
            cls.tmp.cleanup()

    def path(self, suffix):
        return self.out / f"scootie-{BOARD}-{TAG}{suffix}"

    def test_emits_the_two_published_assets(self):
        for suffix in (".img.zck", ".swu"):
            with self.subTest(suffix=suffix):
                self.assertTrue(self.path(suffix).is_file(), suffix)
                self.assertGreater(self.path(suffix).stat().st_size, 0)
        self.assertEqual(self.result.returncode, 0, self.result.stderr)

    def test_zck_header_has_uncompressed_digests(self):
        zck = self.path(".img.zck").read_bytes()
        hdr = self.module.parse_zck_header(zck)
        self.assertEqual(hdr["magic"], b"\0ZCK1")
        self.assertTrue(hdr["flags"] & 4, "flag 2 (uncompressed source) must be set")
        self.assertEqual(hdr["chunk_hash_type"], 1)  # sha256
        data = [c for c in hdr["chunks"] if c["index"] > 0]
        self.assertTrue(data, "no data chunks")
        for chunk in data:
            self.assertEqual(len(chunk["uncompressed_digest"]), 32)
            self.assertNotEqual(chunk["uncompressed_digest"], b"\0" * 32)
        # The digests must be SHA-256 over the chunk's own slot bytes: that is
        # exactly what zck -u promises the delta handler.
        offset = 0
        for chunk in data:
            with open(self.slot, "rb") as slot:
                slot.seek(offset)
                body = slot.read(chunk["uncompressed_length"])
            self.assertEqual(chunk["uncompressed_length"], len(body))
            self.assertEqual(hashlib.sha256(body).digest(),
                             chunk["uncompressed_digest"], f"chunk {chunk['index']}")
            offset += len(body)
        self.assertEqual(offset, SLOT_BYTES)

    def test_zhr_is_the_zck_header(self):
        zck = self.path(".img.zck").read_bytes()
        hdr = self.module.parse_zck_header(zck)
        zhr = self.path(".img.zhr").read_bytes()
        self.assertEqual(zhr[:5], b"\0ZHR1")
        self.assertEqual(len(zhr), hdr["header_length"])
        # unzck rewrites only the 5-byte lead ID (detached vs full); the
        # remaining bytes are the same header, byte for byte.
        self.assertEqual(zhr[5:], zck[5:hdr["header_length"]])
        self.assertEqual(zck[:5], b"\0ZCK1")

    def test_delta_swu_carries_the_header_and_nested_properties(self):
        entries = read_cpio(self.path(".swu").read_bytes())
        self.assertEqual([name for name, _ in entries], ["sw-description", "slot.ext4"])
        description = entries[0][1].decode()
        self.assertEqual(entries[1][1], self.path(".img.zhr").read_bytes())

        self.assertIn(f'version = "{TAG}"', description)
        self.assertIn(f'hardware-compatibility = [ "scootie-{BOARD}" ]', description)
        for copy, device, source in (("copy1", "/dev/slot_a", "/dev/slot_b"),
                                     ("copy2", "/dev/slot_b", "/dev/slot_a")):
            block = self.copy_block(description, copy)
            self.assertIn('type = "delta"', block)
            self.assertIn('filename = "slot.ext4"', block)
            self.assertIn(f'device = "{device}"', block)
            props = self.properties_block(block)
            for line in ('chain = "raw"',
                         f'source = "{source}"',
                         'source-size = "268435456"',
                         'url = "http://127.0.0.1:9180/current.zck"',
                         'max-ranges = "8"',
                         'zckloglevel = "warn"'):
                self.assertIn(line, props)
            self.assertNotIn("sha256", block)
            self.assertNotIn("compressed", block)
            # Nothing but `properties` may carry the delta attributes: the
            # pinned parser reads them from img->properties only.
            image_level = block.replace(props, "")
            for key in ("chain", "source", "source-size", "url", "max-ranges",
                        "zckloglevel"):
                self.assertNotRegex(image_level, rf"(?m)^\s*{key}\s*=")
        # `-e` selects <software set>,<running mode>: the A/B copies must be
        # nested under a named set or SWUpdate rejects the selector.
        self.assertIn("    stable: {", description)
        self.assertIn("        copy1: {", description)
        self.assertIn("        copy2: {", description)

    def test_sha256sums_and_index_cover_the_assets(self):
        sums = {}
        for line in (self.out / "SHA256SUMS").read_text().splitlines():
            digest, name = line.split()
            sums[name] = digest
        assets = {"swu": f"scootie-{BOARD}-{TAG}.swu",
                  "zck": f"scootie-{BOARD}-{TAG}.img.zck"}
        self.assertEqual(set(sums), set(assets.values()))
        for key, name in assets.items():
            self.assertEqual(sums[name], hashlib.sha256((self.out / name).read_bytes()).hexdigest())
        for index in ("latest.json", "nightly.json"):
            data = json.loads((self.out / index).read_text())
            self.assertEqual(data["version"], TAG)
            self.assertEqual(data["board"], BOARD)
            self.assertEqual(set(data["assets"]), set(assets))
            for key, name in assets.items():
                entry = data["assets"][key]
                self.assertEqual(entry["size"], (self.out / name).stat().st_size)
                self.assertEqual(entry["sha256"], sums[name])
                self.assertEqual(entry["url"], f"https://ota.example/nightly/{name}")

    def test_publishes_smaller_stepped_slot_within_partition_limit(self):
        stepped_bytes = 64 * 1024 * 1024
        stepped = self.root / "slot-64m.ext4"
        with tempfile.TemporaryDirectory() as staging:
            root = Path(staging)
            (root / "boot").mkdir()
            (root / "os.squashfs").write_bytes(bytes(range(256)) * 4096 * 4)
            run(need["mkfs.ext4"], "-F", "-q", "-t", "ext4", "-b", "4096",
                "-U", "5c0071e0-0000-4000-8000-000000000001",
                "-d", str(root), str(stepped), str(stepped_bytes // 4096),
                env=os.environ | {"SOURCE_DATE_EPOCH": "1735689600"})
        out = self.root / "stepped-out"
        out.mkdir()
        result = run("python3", str(TOOLS / "release-publish.py"),
                     "--board", BOARD, "--tag", "v2.0.0", "--slot", str(stepped),
                     "--out", str(out), "--channel", "nightly")
        self.assertEqual(result.returncode, 0, result.stderr)
        zck = (out / f"scootie-{BOARD}-v2.0.0.img.zck").read_bytes()
        hdr = self.module.parse_zck_header(zck)
        data = [c for c in hdr["chunks"] if c["index"] > 0]
        self.assertEqual(sum(c["uncompressed_length"] for c in data), stepped_bytes)

    def test_rejects_bad_inputs(self):
        bad = [
            ("--board", "nope", "--tag", TAG, "--slot", str(self.slot)),
            ("--board", BOARD, "--tag", "v1; rm -rf /", "--slot", str(self.slot)),
            ("--board", BOARD, "--tag", "../escape", "--slot", str(self.slot)),
        ]
        short = self.root / "short.ext4"
        short.write_bytes(b"\0" * 4096)
        bad.append(("--board", BOARD, "--tag", TAG, "--slot", str(short)))
        for args in bad:
            with self.subTest(args=args):
                result = subprocess.run(
                    ["python3", str(TOOLS / "release-publish.py"), *args,
                     "--out", str(self.root / "bad")],
                    capture_output=True, text=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("error", (result.stdout + result.stderr).lower())

    # -- sw-description slicing -------------------------------------------
    @staticmethod
    def copy_block(description, name):
        start = description.index(f"{name} = {{") if f"{name} = {{" in description \
            else description.index(f"{name}: {{")
        depth, i = 0, description.index("{", start)
        for j in range(i, len(description)):
            depth += {"{": 1, "}": -1}.get(description[j], 0)
            if depth == 0:
                return description[start:j + 1]
        raise AssertionError(f"unbalanced {name} block")

    @staticmethod
    def properties_block(block):
        match = re.search(r"properties\s*=\s*\{", block) or re.search(r"properties\s*:\s*\{", block)
        assert match, "no properties group"
        depth, out = 0, []
        for ch in block[match.end() - 1:]:
            depth += {"{": 1, "}": -1}.get(ch, 0)
            out.append(ch)
            if depth == 0:
                break
        return "".join(out)


if __name__ == "__main__":
    unittest.main(verbosity=2)
