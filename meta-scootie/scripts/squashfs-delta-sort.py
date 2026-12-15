#!/usr/bin/env python3
"""Write a deterministic mksquashfs -sort file for delta-friendly rootfs images.

Stable rootfs paths get priority 0 and are written first. Known-changeable
inputs get lower priorities so they land at the end of the data/fragment region:
the map library, the nRF52 firmware images, the scootie multicall binary, and
finally the per-build version/stamp files. A size change in an earlier tail item
then cannot move the stable files/inodes that precede it, and zchunk only
fetches the tail region. Lower priorities are placed later by mksquashfs; the
path order in the generated file is bytewise sorted so it is reproducible on
every host.
"""
import argparse
import os
import pathlib
import sys

# mksquashfs -sort: higher priorities are written first, -32768 is the last
# priority. Put the multicall binary and nRF firmware after the map library so
# ordinary applet commits do not shift them. The per-build stamp files stay
# *after* the binaries: their compressed fragment block changes by a byte
# between builds, which would otherwise shift every following binary block.
VERSION_STAMP_PRIORITY = -32768
SCOOTIE_BINARY_PRIORITY = -32767
NRF_FIRMWARE_PRIORITY = -32766
MAP_LIB_PRIORITY = -32765

VERSION_STAMP_PATHS = frozenset((
    "etc/build-timestamp",
    "etc/issue",
    "etc/issue.net",
    "usr/lib/os-release",
))
TAIL_TREES = (
    ("usr/share/nrf-fw", NRF_FIRMWARE_PRIORITY),
)
TAIL_FILES = {
    "usr/lib/libscootie_map.so.1": MAP_LIB_PRIORITY,
    "usr/bin/scootie": SCOOTIE_BINARY_PRIORITY,
}


def path_priority(rel):
    if rel in VERSION_STAMP_PATHS:
        return VERSION_STAMP_PRIORITY
    if rel in TAIL_FILES:
        return TAIL_FILES[rel]
    for prefix, priority in TAIL_TREES:
        if rel == prefix or rel.startswith(prefix + "/"):
            return priority
    return 0


def render_sort(root):
    root = pathlib.Path(root)
    if not root.is_dir():
        raise ValueError(f"rootfs is not a directory: {root}")
    paths = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames.sort()
        filenames.sort()
        for name in dirnames + filenames:
            path = pathlib.Path(dirpath) / name
            rel = path.relative_to(root).as_posix()
            if not rel or "\n" in rel or "\r" in rel:
                raise ValueError(f"unsupported rootfs path: {rel!r}")
            paths.append(rel)
    paths.sort(key=os.fsencode)
    lines = []
    for path in paths:
        if " " in path or "\t" in path:
            raise ValueError(f"rootfs path contains whitespace: {path!r}")
        lines.append(f"{path} {path_priority(path)}\n")
    return "".join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rootfs", type=pathlib.Path)
    parser.add_argument("out", type=pathlib.Path)
    args = parser.parse_args(argv)
    try:
        rendered = render_sort(args.rootfs)
    except (OSError, ValueError) as exc:
        parser.exit(1, f"{parser.prog}: {exc}\n")
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(rendered, encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
