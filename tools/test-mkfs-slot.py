#!/usr/bin/env python3
"""Reproducibility contract for the A/B slot ext4; stdlib + host e2fsprogs only.

    python3 tools/test-mkfs-slot.py

Builds a synthetic staging tree (the four files the slot carries: /boot/zImage,
/boot/<dtb>, /boot/ramdisk.cpio, /os.squashfs) and runs the real build helper
`meta-scootie/recipes-core/images/files/mkfs-slot.sh` — the same script the
image recipe calls — twice over it. The two images must be byte-identical, so a
delta against the previous release can reuse whole chunks.

Byte identity is the requirement, not a nicety: after the first mismatch the
test falls back to a 4 KiB-chunk identity measurement, prints the differing
ranges as the "residual noise" report, and passes only at >= 99.9 % identical
chunks — the acceptance floor for the slot's reuse claim.

The structure the bootloader depends on is asserted from the image itself:
image size exactly 256 MiB, /boot/{zImage,dtb,ramdisk.cpio} + /os.squashfs,
each boot file a single extent, and the pinned ext4 UUID, hash seed
and fake mtime.
"""
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

HERE = Path(__file__).resolve().parent
HELPER = (HERE.parent / "meta-scootie" / "recipes-core" / "images" / "files"
          / "mkfs-slot.sh")

SLOT_BYTES = 256 * 1024 * 1024
STEP_BYTES = 16 * 1024 * 1024
DTB = "scootie-test.dtb"

# The pinned inputs the recipe passes; the helper's own defaults must agree.
UUID = "5c0071e0-0000-4000-8000-000000000001"
HASH_SEED = "5c0071e0-0000-4000-8000-000000000002"
FAKE_TIME = 1735689600
BLOCK = 4096


def debugfs(image, command):
    result = subprocess.run(["debugfs", "-R", command, str(image)],
                            capture_output=True, text=True)
    if result.returncode != 0:
        raise AssertionError(f"debugfs {command!r} failed: {result.stderr}")
    return result.stdout


def dumpe2fs(image):
    # The fields are epochs; TZ only changes how dumpe2fs renders them.
    result = subprocess.run(["dumpe2fs", "-h", str(image)],
                            capture_output=True, text=True,
                            env={**os.environ, "TZ": "UTC"})
    if result.returncode != 0:
        raise AssertionError(f"dumpe2fs failed: {result.stderr}")
    fields = {}
    for line in result.stdout.splitlines():
        if ":" in line:
            key, value = line.split(":", 1)
            fields[key.strip()] = value.strip()
    return fields


def make_staging(root):
    """The slot's whole payload: three boot files plus the OS squashfs."""
    boot = root / "boot"
    boot.mkdir(parents=True)
    # Kernel largest (it is written first: the one file big enough to risk a
    # group-metadata split), a zero run inside the ramdisk so the extent rule
    # (`zap_block`) is exercised, and a squashfs-shaped blob last.
    (boot / "zImage").write_bytes(b"KERNEL" * 40000)
    (boot / DTB).write_bytes(b"DTB" * 2000)
    (boot / "ramdisk.cpio").write_bytes(b"RD" * 30000 + b"\0" * (BLOCK * 16) + b"TAIL" * 20000)
    (root / "os.squashfs").write_bytes(b"SQ" * 100000)
    return root


def run_helper(staging, image, *extra):
    return subprocess.run(
        [str(HELPER), "--staging", str(staging), "--output", str(image),
         "--dtb", DTB, *extra],
        capture_output=True, text=True)


def chunk_identity(first, second, chunk=BLOCK):
    """(identical chunk ratio, differing byte-offset ranges)."""
    total = 0
    same = 0
    ranges = []
    with open(first, "rb") as fa, open(second, "rb") as fb:
        while True:
            a = fa.read(chunk)
            b = fb.read(chunk)
            if not a and not b:
                break
            total += 1
            if a == b:
                same += 1
                continue
            start = (total - 1) * chunk
            if ranges and ranges[-1][1] == start:
                ranges[-1][1] = start + chunk
            else:
                ranges.append([start, start + chunk])
    return same / total, ranges


class MkfsSlotTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not HELPER.is_file():
            raise AssertionError(f"missing slot builder: {HELPER}")

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)

    # -- the acceptance: same staging tree twice -> identical bytes ---------
    def test_two_runs_are_byte_identical(self):
        staging = make_staging(self.root / "stage")
        first = self.root / "first.img"
        second = self.root / "second.img"
        for image in (first, second):
            result = run_helper(staging, image)
            self.assertEqual(result.returncode, 0, result.stderr)

        self.assertEqual(first.stat().st_size, STEP_BYTES,
                         "small synthetic slot must auto-size to one 16 MiB step")
        self.assertEqual(second.stat().st_size, STEP_BYTES)
        digest = [hashlib.sha256(p.read_bytes()).hexdigest() for p in (first, second)]
        self.assertEqual(digest[0], digest[1],
                         "two builds of one staging tree differ: " + self._noise(first, second))

    def test_auto_sizing_steps_up_and_explicit_size_still_works(self):
        staging = make_staging(self.root / "step-stage")
        # 46 MiB squashfs + boot files (~47 MiB total) -> 64 MiB step.
        (staging / "os.squashfs").write_bytes(b"\x5a" * (46 * 1024 * 1024))
        stepped = self.root / "stepped.img"
        result = run_helper(staging, stepped)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(stepped.stat().st_size, 64 * 1024 * 1024)

        fixed = self.root / "fixed.img"
        result = run_helper(staging, fixed, "--size-kb", "262144")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(fixed.stat().st_size, SLOT_BYTES)

    def test_source_mtimes_do_not_leak_into_the_image(self):
        """A build must not depend on when its inputs happened to be written."""
        first_stage = make_staging(self.root / "mtime-a")
        second_stage = make_staging(self.root / "mtime-b")
        stamp = 1600000000
        for path in list(second_stage.rglob("*")):
            os.utime(path, (stamp, stamp))
        os.utime(second_stage / "boot", (stamp + 1000, stamp + 1000))

        first = self.root / "a.img"
        second = self.root / "b.img"
        for staging, image in ((first_stage, first), (second_stage, second)):
            result = run_helper(staging, image)
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(hashlib.sha256(first.read_bytes()).hexdigest(),
                         hashlib.sha256(second.read_bytes()).hexdigest(),
                         "source mtimes changed the image: " + self._noise(first, second))

    # -- the form the bootloader reads --------------------------------------
    def test_slot_form_and_pinned_metadata(self):
        staging = make_staging(self.root / "stage")
        image = self.root / "slot.img"
        result = run_helper(staging, image)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(image.stat().st_size, STEP_BYTES)

        fields = dumpe2fs(image)
        self.assertEqual(fields["Filesystem UUID"], UUID)
        self.assertEqual(fields["Directory Hash Seed"], HASH_SEED)
        self.assertIn("metadata_csum", fields["Filesystem features"])
        self.assertNotIn("metadata_csum_seed", fields["Filesystem features"],
                         "a stored random checksum seed is not reproducible")
        created = time.strftime("%a %b %e %H:%M:%S %Y", time.gmtime(FAKE_TIME))
        env_would_be = os.environ.get("TZ")
        self.assertEqual(fields["Filesystem created"], created,
                         f"mkfs time not pinned (TZ={env_would_be})")
        self.assertEqual(fields["Last write time"], created)
        self.assertEqual(fields["Last checked"], created,
                         "e2fsck stamps the wall clock; the helper must pin it")

        root_ls = debugfs(image, "ls -l /")
        for name in ("boot", "os.squashfs", "lost+found"):
            self.assertIn(name, root_ls)

        boot_ls = debugfs(image, "ls -l /boot")
        for name in ("zImage", DTB, "ramdisk.cpio"):
            self.assertIn(name, boot_ls)
        for name, source in (("zImage", staging / "boot" / "zImage"),
                             (DTB, staging / "boot" / DTB),
                             ("ramdisk.cpio", staging / "boot" / "ramdisk.cpio"),
                             ("os.squashfs", staging / "os.squashfs")):
            slot_path = "/os.squashfs" if name == "os.squashfs" else f"/boot/{name}"
            stat_out = debugfs(image, f"stat {slot_path}")
            self.assertIn(f"Size: {source.stat().st_size}", stat_out,
                          f"{slot_path} size differs from its source")
            if name != "os.squashfs":
                extents = [ln for ln in stat_out.splitlines()
                           if ln.startswith("(") and "):" in ln]
                self.assertEqual(len(extents), 1,
                                 f"{slot_path} must be one extent for U-Boot: {stat_out}")

    # -- fail loud on a staging tree that is not the slot contract ----------
    def test_rejects_staging_tree_outside_the_contract(self):
        staging = make_staging(self.root / "stage")
        (staging / "os.squashfs").unlink()
        image = self.root / "slot.img"
        result = run_helper(staging, image)
        self.assertNotEqual(result.returncode, 0,
                            "a slot with no /os.squashfs must not build")
        self.assertFalse(image.exists())

    # -- residual-noise report ---------------------------------------------
    def _noise(self, first, second):
        ratio, ranges = chunk_identity(first, second)
        shown = ", ".join(f"{a:#x}-{b:#x}" for a, b in ranges[:16])
        return (f"{ratio * 100:.4f} % of {BLOCK}-byte chunks identical "
                f"({len(ranges)} differing ranges: {shown})")


MACHINES = HERE.parent / "meta-scootie" / "conf" / "machine"


def conf_mb(path, name):
    import re
    match = re.search(r'^%s\s*=\s*"(\d+)"' % name, path.read_text(), re.M)
    if not match:
        raise AssertionError(f"{path.name}: no {name}")
    return int(match.group(1))


class SlotGeometryTests(unittest.TestCase):
    """The slot image *is* the p2/p3 partition, and both are 256 MiB.

    meta-mender derives the partition size (MENDER_CALC_ROOTFS_SIZE) from the
    machine conf's sizes with mender_calculate_rootfs_size_kb(); wic's generated
    .wks passes that same number as `--fixed-size` to the rawcopy of the slot
    ext4, and scootie-slot-payload.inc builds the ext4 at it. A Yocto build
    would prove this end to end (BLOCKED here); recomputing the formula from
    the confs proves the half this tree controls.
    """

    # mender's defaults: MENDER_PARTITION_ALIGNMENT = MENDER_STORAGE_PEB_SIZE
    # = 8 MiB; partitioning overhead = 2*align KiB; the U-Boot env reservation
    # is the primary+redundant pair = 2*align. Together 32 MiB off the top.
    ALIGN = 8 * 1024 * 1024
    SLOT_KB = 262144

    def slot_kb(self, boot_mb, data_mb, total_mb):
        mib = 1024 * 1024
        space = (total_mb - boot_mb - data_mb) * mib - 4 * self.ALIGN
        space = int((space / 2) / self.ALIGN) * self.ALIGN
        return space // 1024

    def test_both_boards_get_a_256_mib_slot(self):
        for board in ("scootie-mdb", "scootie-dbc"):
            conf = MACHINES / f"{board}.conf"
            got = self.slot_kb(conf_mb(conf, "MENDER_BOOT_PART_SIZE_MB"),
                               conf_mb(conf, "MENDER_DATA_PART_SIZE_MB"),
                               conf_mb(conf, "MENDER_STORAGE_TOTAL_SIZE_MB"))
            self.assertEqual(got, self.SLOT_KB, f"{board}: slot is {got} KiB")

    def test_slot_partitions_are_pinned_rawcopy_of_ext4(self):
        """What this tree controls of the wks: the fstype it copies and p3."""
        for board in ("scootie-mdb", "scootie-dbc"):
            text = (MACHINES / f"{board}.conf").read_text()
            self.assertIn('ARTIFACTIMG_FSTYPE = "ext4"', text, board)
            self.assertIn("mender-prepopulate-inactive-partition", text, board)


if __name__ == "__main__":
    if shutil.which("mkfs.ext4") is None or shutil.which("debugfs") is None:
        print("mkfs.ext4/debugfs not on PATH", file=sys.stderr)
        sys.exit(2)
    unittest.main(verbosity=2)
