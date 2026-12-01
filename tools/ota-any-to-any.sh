#!/usr/bin/env bash
# Any-to-any delta measurement over the real 256 MiB A/B slot format.
#
# Builds v1..v6 slot ext4s (the Yocto slot if a build tree is given, otherwise
# deterministic synthetic ext4s with /boot and an /os.squashfs-like payload),
# publishes a zchunk header per version exactly as tools/release-publish.py
# does, and measures what the device would fetch with the pinned zchunk delta
# algorithm: chunks of the target header whose *uncompressed* digest is not
# present in the active slot's chunk set.
#
#   tools/ota-any-to-any.sh [--real-dir DIR] [--keep]
#
# --real-dir DIR  use DIR/v1.ext4 .. DIR/v6.ext4 (real Yocto slots, same board)
# --keep          leave the work directory in place and print its path
#
# Host tools: zck, unzck (zchunk >= 1.5) and zstd. The zchunk test binary
# zck_cmp_uncomp, when available (ZCK_CMP_UNCOMP or the source-build default),
# is the authoritative matcher: it is SWUpdate's create_zckindex (16 KiB writes)
# + zck_find_matching_chunks. Without it the harness re-chunks the source with
# the zck CLI (32 KiB writes), which can differ by boundary alignment.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
REAL_DIR=
KEEP=0
while (($#)); do
	case $1 in
	--real-dir)
		(($# >= 2)) || { echo "--real-dir needs a directory" >&2; exit 2; }
		REAL_DIR=$2
		shift
		;;
	--keep) KEEP=1 ;;
	-h | --help) sed -n '2,18p' "$0"; exit 0 ;;
	*) echo "unknown argument: $1" >&2; exit 2 ;;
	esac
	shift
done

need() {
	command -v "$1" >/dev/null || {
		echo "ota-any-to-any: $1 not found in PATH (zchunk >= 1.5 builds zck/unzck)" >&2
		exit 1
	}
}
need zck
need unzck
need zstd
need mkfs.ext4

# Six 256 MiB images plus zchunk indexes need several GiB; /tmp is often a
# tmpfs, so the default work root is the disk-backed user cache.
BASE=${OTA_WORK_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}}
mkdir -p "$BASE" || exit 1
WORK=$(mktemp -d "$BASE/ota-any-to-any.XXXXXX") || exit 1
cleanup() { ((KEEP)) || rm -rf "$WORK"; }
trap cleanup EXIT
free=$(df -B1 --output=avail "$WORK" | tail -1 | tr -d ' ')
if ((free < 4000000000)); then
	echo "ota-any-to-any: $WORK has $((free / 1048576)) MiB free, need ~4 GiB" >&2
	echo "ota-any-to-any: set OTA_WORK_DIR to a larger filesystem" >&2
	rm -rf "$WORK"
	exit 1
fi
mkdir -p "$WORK/images" "$WORK/zck" "$WORK/tmp"
# zchunk spools the input through a TMPDIR temp file while it chunks; keep that
# on the same disk-backed filesystem (a tmpfs /tmp would hold ~256 MiB each).
export TMPDIR="$WORK/tmp"
echo "ota-any-to-any: work $WORK"

if [[ -n $REAL_DIR ]]; then
	for v in 1 2 3 4 5 6; do
		[[ -f $REAL_DIR/v$v.ext4 ]] || {
			echo "ota-any-to-any: $REAL_DIR/v$v.ext4 missing (need v1..v6.ext4)" >&2
			exit 1
		}
		cp "$REAL_DIR/v$v.ext4" "$WORK/images/v$v.ext4"
	done
	echo "ota-any-to-any: images from $REAL_DIR"
else
	echo "ota-any-to-any: no --real-dir; generating deterministic synthetic ext4s"
	python3 - "$WORK/images" <<'PY'
import hashlib
import os
from pathlib import Path
import random
import subprocess
import sys

out = Path(sys.argv[1])
SLOT = 256 * 1024 * 1024
EPOCH = 1735689600
UUID = "5c0071e0-0000-4000-8000-000000000001"
SEED = "5c0071e0-0000-4000-8000-000000000002"
REGION = 2 * 1024 * 1024          # the release-sized payload change
REGION_OFFSET = 8 * 1024 * 1024   # inside os.squashfs


def rand(seed, size):
    return random.Random(seed).randbytes(size)


base_squash = bytearray(rand(1, 48 * 1024 * 1024))
boot = {
    "zImage": rand(2, 8 * 1024 * 1024),
    "ramdisk.cpio": rand(3, 1 * 1024 * 1024),
    "scootie-mdb.dtb": rand(4, 64 * 1024),
}


def staging(directory, version):
    directory.mkdir(parents=True)
    (directory / "boot").mkdir()
    for name, data in boot.items():
        (directory / "boot" / name).write_bytes(data)
    # v6 carries the same payload change as v2, so the 1-version and the
    # 5-version case differ only by the release window, not the change size.
    squash = bytearray(base_squash)
    squash[REGION_OFFSET:REGION_OFFSET + REGION] = rand(
        1000 + (2 if version == 6 else version), REGION)
    (directory / "os.squashfs").write_bytes(squash)
    (directory / "etc").mkdir()
    (directory / "etc" / "os-release").write_text(
        'ID=scootie\nVERSION_ID="v%d"\n' % version)
    for path in [directory, directory / "boot", directory / "etc",
                 *directory.joinpath("boot").iterdir(), *directory.iterdir()]:
        os.utime(path, (EPOCH, EPOCH))


env = os.environ | {"SOURCE_DATE_EPOCH": str(EPOCH)}
for version in range(1, 7):
    root = out / f"staging{version}"
    staging(root, version)
    image = out / f"v{version}.ext4"
    subprocess.run([
        "mkfs.ext4", "-F", "-q", "-t", "ext4", "-b", "4096", "-L", "slot",
        "-U", UUID,
        "-E", f"hash_seed={SEED},lazy_itable_init=0,lazy_journal_init=0,root_owner=0:0",
        "-d", str(root), str(image), str(SLOT // 4096),
    ], check=True, env=env)
    assert image.stat().st_size == SLOT, (image, image.stat().st_size)
    print(f"  v{version}: {hashlib.sha256(image.read_bytes()).hexdigest()[:16]} "
          f"{image.stat().st_size} bytes")
PY
fi

echo "ota-any-to-any: publishing per-version zchunk headers (zck -u, sha256)"
for v in 1 2 3 4 5 6; do
	zck -u --chunk-hash-type sha256 -o "$WORK/zck/v$v.img.zck" "$WORK/images/v$v.ext4"
done

python3 - "$HERE" "$WORK" <<'PY'
import ctypes
import hashlib
import importlib.util
import os
from pathlib import Path
import select
import struct
import threading
import re
import shutil
import subprocess
import sys
import time

here, work = Path(sys.argv[1]), Path(sys.argv[2])
zck_dir = work / "zck"
image_dir = work / "images"
SLOT = 256 * 1024 * 1024
failures = []


def check(condition, message):
    print(("  ok   " if condition else "  FAIL ") + message)
    if not condition:
        failures.append(message)


spec = importlib.util.spec_from_file_location(
    "release_publish", here / "tools" / "release-publish.py")
rp = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rp)

ZCKBIN = shutil.which("zck")
# Upstream's test binary is SWUpdate's create_zckindex (16 KiB zck_write calls,
# explicit zck_end_chunk) plus zck_find_matching_chunks. It is not installed by
# zchunk, so it is optional.
ORACLE = os.environ.get("ZCK_CMP_UNCOMP",
                        "/tmp/zchunk-build/build/test/zck_cmp_uncomp")
Oracle = ORACLE if os.access(ORACLE, os.X_OK) else None


def parse_header(path):
    return rp.parse_zck_header(Path(path).read_bytes())


def src_index_digests(image):
    index = work / f"{image.stem}.src.zck"
    subprocess.run([ZCKBIN, "--compression-format=none", "-u",
                    "--chunk-hash-type", "sha256", "-o", str(index), str(image)],
                   check=True)
    header = parse_header(index)
    index.unlink()
    return {c["uncompressed_digest"] for c in header["chunks"] if c["index"]}


IN_OPEN = 0x20
IN_ISDIR = 0x40000000
IN_CLOEXEC = 0o2000000
IN_NONBLOCK = 0o4000


def intermediate_hits(names):
    return sorted(n for n in names
                  if re.fullmatch(r"v[2-5]\.(ext4|img\.zck)", n))


class OpenWatcher:
    """Kernel-observed file opens (inotify IN_OPEN) in the given directories.

    The evidence is the kernel event stream, not the arguments we passed:
    every open by any process in zck/ and images/ is recorded. strace is not
    available on this host, so inotify is the observer; if it cannot be
    initialised the harness fails loudly instead of skipping the check.
    """

    def __init__(self, *directories):
        self.libc = ctypes.CDLL("libc.so.6", use_errno=True)
        self.fd = self.libc.inotify_init1(IN_CLOEXEC | IN_NONBLOCK)
        if self.fd < 0:
            sys.exit("ota-any-to-any: inotify_init1 failed (%s); cannot observe "
                     "file opens" % os.strerror(ctypes.get_errno()))
        self.watches = {}
        for directory in directories:
            watch = self.libc.inotify_add_watch(self.fd, str(directory).encode(), IN_OPEN)
            if watch < 0:
                sys.exit("ota-any-to-any: inotify_add_watch(%s) failed: %s"
                         % (directory, os.strerror(ctypes.get_errno())))
            self.watches[watch] = Path(directory)
        self.seen = []
        self.stop = False
        self.thread = None

    def __enter__(self):
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()
        time.sleep(0.05)  # watches are installed synchronously already
        return self

    def _run(self):
        while not self.stop:
            ready, _, _ = select.select([self.fd], [], [], 0.02)
            if not ready:
                continue
            data = os.read(self.fd, 65536)
            offset = 0
            while offset < len(data):
                watch, mask, _, length = struct.unpack_from("iIII", data, offset)
                raw = data[offset + 16:offset + 16 + length].rstrip(b"\0")
                offset += 16 + length
                directory = self.watches.get(watch)
                if directory is None or not raw or mask & IN_ISDIR:
                    continue
                self.seen.append(Path(directory) / raw.decode())

    def settle(self):
        time.sleep(0.15)
        return sorted({p.name for p in self.seen})

    def __exit__(self, *exc):
        self.settle()
        self.stop = True
        if self.thread:
            self.thread.join(timeout=1)
        os.close(self.fd)
        return False


def fetch(source_image, target_zck):
    """Downloaded bytes for one update, with the opens observed by the kernel.
    The header already travels inside the .swu, so only missing target chunks
    are transferred."""
    with OpenWatcher(zck_dir, image_dir) as watcher:
        target = parse_header(target_zck)
        if Oracle:
            result = subprocess.run([Oracle, str(source_image), str(target_zck)],
                                    capture_output=True, text=True, check=True)
            missing_idx = [int(m.group(1)) for m in
                           re.finditer(r"(?m)^(\d+) DST ", result.stdout)]
            reported = int(re.search(r"Total to be downloaded : (\d+)",
                                     result.stdout).group(1))
            missing = [target["chunks"][i] for i in missing_idx]
            fetched = sum(c["comp_size"] for c in missing if c["index"])
        else:
            reported = None
            have = src_index_digests(source_image)
            missing = [c for c in target["chunks"]
                       if c["index"] and c["uncompressed_digest"] not in have]
            fetched = sum(c["comp_size"] for c in missing)
        opened = watcher.settle()
    return {
        "fetched": fetched,
        "header": target["header_length"],
        "missing_chunks": len([c for c in missing if c["index"]]),
        "total_chunks": len(target["chunks"]) - 1,
        "opened": opened,
        "reported": reported,
        "target_size": target["header_length"] + target["body_size"],
    }


# The observer must be able to see the violation it is meant to catch: open a
# deliberately intermediate release and require the rule to go red. This runs
# every time, so a broken watcher cannot pass silently.
v3 = zck_dir / "v3.img.zck"
with OpenWatcher(zck_dir, image_dir) as control:
    subprocess.run([sys.executable, "-c",
                    f"open({str(v3)!r}, 'rb').read(1)"], check=True)
    control_seen = control.settle()
control_hits = intermediate_hits(control_seen)
check(bool(control_hits),
      f"observer negative control: a deliberate v3 open is detected and trips "
      f"the v2..v5 rule (hits: {control_hits})")

print(f"ota-any-to-any: slot {SLOT} bytes; sha256 chunk hashes over "
      f"uncompressed bytes; matcher={Oracle or 'zck CLI fallback'}")
print(f"{'hop':10s} {'fetched':>12s} {'header':>9s} {'chunks':>12s} "
      f"{'of slot':>9s} {'of zck':>9s}")
hops = {}
for a, b in ((1, 2), (2, 3), (3, 4), (4, 5), (5, 6), (1, 6)):
    source = image_dir / f"v{a}.ext4"
    target = zck_dir / f"v{b}.img.zck"
    result = fetch(source, target)
    hops[(a, b)] = result
    print(f"v{a}->v{b:<6d} {result['fetched']:12d} {result['header']:9d} "
          f"{result['missing_chunks']:5d}/{result['total_chunks']:<6d} "
          f"{100 * result['fetched'] / SLOT:8.2f}% "
          f"{100 * result['fetched'] / result['target_size']:8.2f}%")
    if result["reported"] is not None:
        check(result["fetched"] == result["reported"],
              f"v{a}->v{b} missing chunk sum {result['fetched']} == "
              f"zck_cmp_uncomp total {result['reported']}")
    check(result["opened"] == sorted({source.name, target.name}),
          f"v{a}->v{b} observed opens are exactly the base and target "
          f"(kernel log: {result['opened']})")

# 1. The header the .swu carries is the published header.
check(hops[(1, 6)]["header"] ==
      parse_header(zck_dir / "v6.img.zck")["header_length"],
      "v1->v6 header size is the published v6 header")

# 2. Gap independence: the 5-release jump consults only the base and target,
#    as the kernel-observed open log proves, and costs the same as one hop.
check(hops[(1, 6)]["opened"] == ["v1.ext4", "v6.img.zck"],
      f"v1->v6 observed opens == [v1.ext4, v6.img.zck] "
      f"(kernel log: {hops[(1, 6)]['opened']})")
one, five = hops[(1, 2)]["fetched"], hops[(1, 6)]["fetched"]
check(abs(five - one) <= 131072,
      f"gap independence: 1-version {one} vs 5-version {five} bytes "
      f"(spread {abs(five - one)}, allowed 128 KiB)")
check(five < 3 * one, "5-version fetch is not a chain sum (5x a hop)")

# 3. Missing-byte ratio and the per-update source indexing cost.
ratio = hops[(1, 6)]["fetched"] / SLOT
print(f"  missing-byte ratio (synthetic 2 MiB change): {100 * ratio:.2f}% of the slot")
start = time.perf_counter()
with open(image_dir / "v1.ext4", "rb") as handle:
    for block in iter(lambda: handle.read(65536), b""):
        hashlib.sha256(block).digest()
elapsed = time.perf_counter() - start
check(elapsed < 30, f"source-index hashing 256 MiB: {elapsed:.2f}s")
print(f"  source-index hashing: {elapsed:.2f}s "
      f"({SLOT / 1048576 / elapsed:.0f} MiB/s, 64 KiB SHA-256 chunks)")

if failures:
    print(f"RESULT: FAIL ({len(failures)} checks)")
    sys.exit(1)
print("RESULT: PASS")
PY
