#!/usr/bin/env python3
"""Publish one scootie release: the zchunk delta assets.

Contract (meta-scootie/recipes-support/swupdate/README.md):

    scootie-<board>-<tag>.img.zck    zck -u --chunk-hash-type sha256 (no dict,
                                     no --split): chunk digests over the
                                     *uncompressed* slot bytes, so the device
                                     indexes its active slot and fetches only
                                     the chunks it lacks.
    scootie-<board>-<tag>.img.zhr    unzck --header: the detached header the
                                     .swu carries (same bytes as the .zck head
                                     apart from the 5-byte lead IDs).
    scootie-<board>-<tag>.swu        sw-description (type=delta) + that header.

A delta whose source shares no chunks with the target fetches every chunk, so
there is no separate full-image artifact: `.zck` + `.swu` are the whole
publication, plus SHA256SUMS and latest.json/<channel>.json. The slot ext4 may
be dynamically stepped up to the 256 MiB A/B partition size.

Host tools: zck, unzck (zchunk >= 1.5). Run on the build host.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

SLOT_BYTES = 256 * 1024 * 1024
DELTA_URL = "http://127.0.0.1:9180/current.zck"
MAX_RANGES = "8"
# The slot's zchunk index, maintained by scootie-update: the header of the
# release installed into the running slot. With it the installer skips reading
# and hashing the whole 256 MiB slot (minutes on the scooter) and goes straight
# to the chunk match; the file is written after a successful install and dropped
# when the commit gate rolls back. A missing or stale file just means SWUpdate
# indexes the source as before, so this is safe to publish unconditionally.
SOURCE_INDEX = "/data/ota/{component}/source.zhr"
SOFTWARE_SET = "stable"
# `--debug-chunks` traces every chunk the delta handler copies; it is a field
# diagnostic, not a shipped default (2800 TRACE lines per install).
ZCK_LOGLEVEL = "debug" if os.environ.get("SCOOTIE_DEBUG_CHUNKS") else "warn"
DEBUG_CHUNKS = '                    debug-chunks = "1";\n' if os.environ.get("SCOOTIE_DEBUG_CHUNKS") else ""
NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._+-]*$")
BOARDS = ("mdb", "dbc")
# The slot nodes are aliases the image creates at boot from the live root
# device (see scootie-early): the eMMC enumerates as mmcblk0 or mmcblk1
# depending on the SoC's controller order, so a hardcoded node is wrong on one
# of the boards or on a different unit.
P2, P3 = "/dev/slot_a", "/dev/slot_b"

# zchunk lead: '\0ZCK1', checksum type (ci), header size (ci), header checksum.
# The header size field excludes the lead. Checksum lengths by type.
_OVERALL_LEN = {0: 20, 1: 32}
_CHUNK_LEN = {0: 20, 1: 32, 2: 64, 3: 16}


def die(message):
    print(f"release-publish: error: {message}", file=sys.stderr)
    sys.exit(1)


def _ci(data, pos):
    """zchunk compressed integer: 7 bits per byte, top bit marks the last."""
    value = shift = 0
    while True:
        byte = data[pos]
        pos += 1
        value |= (byte & 0x7F) << shift
        if byte & 0x80:
            return value, pos
        shift += 7


def parse_zck_header(data):
    """Parse a full or detached zchunk header. Raises ValueError."""
    if data[:5] not in (b"\0ZCK1", b"\0ZHR1"):
        raise ValueError("not a zchunk/zhr file")
    pos = 5
    overall_type, pos = _ci(data, pos)
    header_field, pos = _ci(data, pos)
    if overall_type not in _OVERALL_LEN:
        raise ValueError(f"unknown overall checksum type {overall_type}")
    pos += _OVERALL_LEN[overall_type]           # header checksum
    header_length = pos + header_field
    if header_length > len(data):
        raise ValueError("header longer than file")
    pos += _OVERALL_LEN[overall_type]           # data checksum
    flags, pos = _ci(data, pos)
    compression, pos = _ci(data, pos)
    if flags & 2:                                # optional elements
        count, pos = _ci(data, pos)
        for _ in range(count):
            _, pos = _ci(data, pos)
            size, pos = _ci(data, pos)
            pos += size
    index_size, pos = _ci(data, pos)
    index_data_start = pos                  # index_size covers these fields
    chunk_hash_type, pos = _ci(data, pos)
    chunk_count, pos = _ci(data, pos)
    if chunk_hash_type not in _CHUNK_LEN:
        raise ValueError(f"unknown chunk hash type {chunk_hash_type}")
    digest_len = _CHUNK_LEN[chunk_hash_type]
    chunks = []
    body_offset = header_length
    if flags & 1:
        raise ValueError("data streams are not supported")
    for index in range(chunk_count):
        chunk_digest = data[pos:pos + digest_len]
        pos += digest_len
        uncompressed = None
        if flags & 4:
            uncompressed = data[pos:pos + digest_len]
            pos += digest_len
        comp_length, pos = _ci(data, pos)
        raw_length, pos = _ci(data, pos)
        chunks.append({
            "index": index,
            "chunk_digest": chunk_digest,
            "uncompressed_digest": uncompressed,
            "comp_size": comp_length,
            "uncompressed_length": raw_length,
            "start": body_offset,
        })
        body_offset += comp_length
    expected_end = index_data_start + index_size
    if pos != expected_end:
        raise ValueError(f"index ends at {pos}, declared {expected_end}")
    if body_offset != header_length + sum(c["comp_size"] for c in chunks):
        raise ValueError("chunk bodies are inconsistent")
    return {
        "magic": data[:5],
        "flags": flags,
        "compression": compression,
        "chunk_hash_type": chunk_hash_type,
        "chunk_count": chunk_count,
        "header_length": header_length,
        "chunks": chunks,
        "body_size": sum(c["comp_size"] for c in chunks),
    }


def check_zck(path, expected_bytes):
    """Assert the header promises what the delta handler needs."""
    data = path.read_bytes()
    header = parse_zck_header(data)
    if not header["flags"] & 4:
        die(f"{path.name}: flag 2 (uncompressed source) missing; use zck -u")
    if header["chunk_hash_type"] != 1:
        die(f"{path.name}: chunk hashes are not SHA-256")
    if header["compression"] != 2:
        die(f"{path.name}: chunks are not zstd-compressed")
    if header["chunks"][0]["comp_size"] != 0:
        die(f"{path.name}: a dictionary is present; publish without -D")
    data_chunks = [c for c in header["chunks"] if c["index"] > 0]
    if not data_chunks:
        die(f"{path.name}: no data chunks")
    for chunk in data_chunks:
        digest = chunk["uncompressed_digest"]
        if digest is None or len(digest) != 32 or digest == b"\0" * 32:
            die(f"{path.name}: chunk {chunk['index']} has no uncompressed digest")
    if sum(c["uncompressed_length"] for c in data_chunks) != expected_bytes:
        die(f"{path.name}: chunks do not cover the {expected_bytes}-byte slot")
    return data, header


def write_cpio(path, entries):
    """newc cpio; SWUpdate requires sw-description as the first member."""
    out = bytearray()
    inode = 1
    for name, payload in entries:
        name_bytes = name.encode() + b"\0"
        header = (b"070701" + b"".join(
            f"{value:08x}".encode() for value in (
                inode, 0o100644, 0, 0, 1, 0, len(payload),
                0, 0, 0, 0, len(name_bytes), 0)))
        out += header + name_bytes
        out += b"\0" * (-len(out) % 4)
        out += payload
        out += b"\0" * (-len(out) % 4)
        inode += 1
    trailer = b"TRAILER!!!\0"
    out += b"070701" + b"".join(f"{value:08x}".encode() for value in (0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, len(trailer), 0))
    out += trailer
    out += b"\0" * (-len(out) % 512)
    path.write_bytes(out)


def delta_description(board, tag):
    # The pinned 2026.05.2 delta handler reads chain/source/source-size/url/
    # max-ranges/zckloglevel from img->properties (delta_retrieve_attributes),
    # never from the image node: flat attributes fail with "Wrong Attributes".
    #
    # source-size is the slot size, never "detect": detection mounts the source
    # partition to statvfs it (delta_handler.c, CONFIG_DISKFORMAT), and the
    # active slot is already mounted read-only, so the kernel refuses with
    # "Can't mount, would change RO state" and the handler gets size 0. The slot
    # is the fixed-size partition, so its size is known at publish time.
    index = SOURCE_INDEX.format(component=board)

    def entry(name, device, source):
        return f"""        {name}: {{
            images: (
            {{
                filename = "slot.ext4";
                type = "delta";
                device = "{device}";
                properties = {{
                    chain = "raw";
                    source = "{source}";
                    source-size = "{SLOT_BYTES}";
                    url = "{DELTA_URL}";
                    max-ranges = "{MAX_RANGES}";
                    source-index = "{index}";
                    zckloglevel = "{ZCK_LOGLEVEL}";
{DEBUG_CHUNKS}                }};
            }}
            );
        }};"""

    # `-e` takes a two-level selector: <software set>,<running mode>. The set
    # is the release channel name the installer is invoked with; the modes are
    # the A/B collections, so `-e stable,copy2` installs into p3.
    return f"""/* generated by tools/release-publish.py — delta, chain=raw */
software =
{{
    version = "{tag}";
    hardware-compatibility = [ "scootie-{board}" ];

    {SOFTWARE_SET}: {{
{entry("copy1", P2, P3)}

{entry("copy2", P3, P2)}
    }};
}}
"""


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for block in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def publish(args):
    if args.board not in BOARDS:
        die(f"--board must be one of {', '.join(BOARDS)}")
    for flag, value in (("--tag", args.tag), ("--channel", args.channel)):
        if not NAME_RE.match(value or ""):
            die(f"{flag} must match {NAME_RE.pattern}")
    if args.base_url and not re.match(r"^https?://", args.base_url):
        die("--base-url must be an http(s) URL")
    slot = Path(args.slot)
    if not slot.is_file():
        die(f"slot image not found: {slot}")
    slot_bytes = slot.stat().st_size
    if slot_bytes == 0 or slot_bytes > SLOT_BYTES or slot_bytes % 4096 != 0:
        die(f"slot image is {slot_bytes} bytes, expected 4 KiB-aligned size in "
            f"(0, {SLOT_BYTES}] (the A/B partition limit)")
    with open(slot, "rb") as handle:
        handle.seek(1024 + 0x38)
        magic = handle.read(2)
    if magic != b"\x53\xef":
        die(f"slot image {slot} has no ext4 superblock magic (got {magic.hex()})")
    tools = {name: shutil.which(name) for name in ("zck", "unzck")}
    for name, found in tools.items():
        if not found:
            die(f"{name} not found in PATH (zchunk >= 1.5 provides zck/unzck)")

    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    stem = f"scootie-{args.board}-{args.tag}"
    zck_path = out / f"{stem}.img.zck"
    zhr_path = out / f"{stem}.img.zhr"
    swu_path = out / f"{stem}.swu"

    # Delta header: whole-slot chunks with hashes over uncompressed bytes.
    # No -D (a dictionary is useless for a raw partition) and no --split.
    # zchunk spools the input through a TMPDIR temp file while chunking; keep
    # that beside the output rather than on a possibly-small /tmp.
    with tempfile.TemporaryDirectory(dir=out, prefix=".zck-tmp.") as scratch:
        subprocess.run([tools["zck"], "-u", "--chunk-hash-type", "sha256",
                        "-o", str(zck_path), str(slot)], check=True,
                       env=os.environ | {"TMPDIR": scratch})
    zck_data, header = check_zck(zck_path, expected_bytes=slot_bytes)

    # unzck names its output from the input's basename and prints that name;
    # run in a scratch dir so the published name stays ours.
    with tempfile.TemporaryDirectory() as scratch:
        subprocess.run([tools["unzck"], "--header", str(zck_path.resolve())],
                       cwd=scratch, check=True, capture_output=True, text=True)
        produced = Path(scratch) / f"{stem}.img.zhr"
        if not produced.is_file():
            die("unzck --header produced no .zhr")
        zhr = produced.read_bytes()
        shutil.copyfile(produced, zhr_path)

    # The detached header must be the published zchunk's header. unzck rewrites
    # only the 5-byte lead id ('\0ZCK1' -> '\0ZHR1'); everything after it is
    # the same bytes (the header checksum is computed over the ZCK1 form).
    if zhr[:5] != b"\0ZHR1":
        die(".zhr has no detached-header magic")
    if len(zhr) != header["header_length"]:
        die(f".zhr is {len(zhr)} bytes, header is {header['header_length']}")
    if zhr[5:] != zck_data[5:header["header_length"]]:
        die(".zhr body differs from the .zck header")

    write_cpio(swu_path, [("sw-description", delta_description(args.board, args.tag).encode()),
                          ("slot.ext4", zhr)])

    assets = {"swu": swu_path, "zck": zck_path}
    sums = {path.name: sha256(path) for path in assets.values()}
    (out / "SHA256SUMS").write_text(
        "".join(f"{digest}  {name}\n" for name, digest in sorted(sums.items())))

    base = args.base_url.rstrip("/")
    index = {
        "version": args.tag,
        "board": args.board,
        "assets": {
            key: {
                "sha256": sums[path.name],
                "size": path.stat().st_size,
                "url": f"{base}/{path.name}" if base else path.name,
            }
            for key, path in assets.items()
        },
    }
    payload = json.dumps(index, indent=2, sort_keys=True) + "\n"
    for name in ("latest.json", f"{args.channel}.json"):
        target = out / name
        tmp = out / f".{name}.tmp"
        tmp.write_text(payload)
        os.replace(tmp, target)

    for key, path in assets.items():
        print(f"{key:9s} {path.stat().st_size:12d}  {sums[path.name]}  {path.name}")
    print(f"header    {header['header_length']:12d}  chunks={header['chunk_count'] - 1} "
          f"zhr={zhr_path.name}")
    print(f"index     {out / 'latest.json'} channel={args.channel}")


def inspect(path):
    """--inspect-zck: the harness measures fetches from this JSON."""
    data = Path(path).read_bytes()
    header = parse_zck_header(data)
    header["magic"] = header["magic"].decode("latin-1")
    for chunk in header["chunks"]:
        for key in ("chunk_digest", "uncompressed_digest"):
            if chunk[key] is not None:
                chunk[key] = chunk[key].hex()
    print(json.dumps(header, sort_keys=True))


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--board")
    parser.add_argument("--tag")
    parser.add_argument("--slot", help="the 256 MiB deployed slot ext4")
    parser.add_argument("--out", help="publish directory")
    parser.add_argument("--channel", default=os.environ.get("SCOOTIE_CHANNEL", "nightly"))
    parser.add_argument("--base-url", default="",
                        help="URL prefix for index asset urls (default: bare names)")
    parser.add_argument("--inspect-zck", metavar="FILE",
                        help="print the parsed zchunk header as JSON and exit")
    args = parser.parse_args()
    if args.inspect_zck:
        try:
            inspect(args.inspect_zck)
        except (OSError, ValueError) as error:
            die(str(error))
        return
    if not (args.board and args.tag and args.slot and args.out):
        parser.error("--board, --tag, --slot and --out are required")
    try:
        publish(args)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        die(str(error))


if __name__ == "__main__":
    main()
