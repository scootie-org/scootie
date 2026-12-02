#!/usr/bin/env python3
"""Update the static OTA release index (`latest.json` + `<channel>.json`).

Generates the channel-keyed JSON index consumed directly by `scootie-update`
(`scootie/crates/scootie-update/src/http.rs`):

    <index-dir>/latest.json        {"nightly": Release, "testing": Release, "stable": Release}
    <index-dir>/<channel>.json     [Release, ...]  (newest first, capped at --max-per-channel)

Each `Release` carries `tag_name`, `name`, `published_at`, `prerelease`, and
`assets[] {name, size, url, sha256}` pointing directly at the GitHub Release
download URLs (`https://github.com/<repo>/releases/download/<tag>/<name>`).

Stdlib only — runs anywhere Python 3 is installed.
"""
import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import sys

CHANNELS = ("stable", "testing", "nightly")
INDEXED_SUFFIXES = (".swu", ".img.zck", ".sdimg.sparse")


def die(msg: str) -> None:
    print(f"update-release-index: error: {msg}", file=sys.stderr)
    sys.exit(1)


def read_sha256sums(path: Path) -> dict[str, str]:
    sums: dict[str, str] = {}
    for raw in path.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line:
            continue
        parts = line.split()
        if len(parts) < 2:
            die(f"malformed SHA256SUMS line: {raw!r}")
        digest, name = parts[0].lower(), parts[1].lstrip("*")
        if len(digest) != 64 or any(c not in "0123456789abcdef" for c in digest):
            die(f"invalid sha256 digest for {name}: {digest!r}")
        sums[name] = digest
    return sums


def build_release_entry(
    repo: str,
    channel: str,
    tag: str,
    assets_dir: Path,
    prerelease: bool,
    published_at: str,
) -> dict:
    sums_path = assets_dir / "SHA256SUMS"
    if not sums_path.is_file():
        die(f"missing {sums_path}")
    sums = read_sha256sums(sums_path)

    assets = []
    for name in sorted(sums):
        if not name.endswith(INDEXED_SUFFIXES):
            continue
        file_path = assets_dir / name
        if not file_path.is_file():
            die(f"asset listed in SHA256SUMS not found: {file_path}")
        assets.append({
            "name": name,
            "size": file_path.stat().st_size,
            "url": f"https://github.com/{repo}/releases/download/{tag}/{name}",
            "sha256": sums[name],
        })

    if not any(a["name"].endswith(".swu") for a in assets):
        die(f"no .swu assets found in {assets_dir} / SHA256SUMS")

    return {
        "tag_name": tag,
        "name": f"Scootie {tag} ({channel})",
        "published_at": published_at,
        "prerelease": prerelease,
        "assets": assets,
    }


def write_json_atomic(path: Path, data) -> None:
    tmp = path.parent / f".{path.name}.tmp"
    tmp.write_text(json.dumps(data, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    os.replace(tmp, path)


def update_index(
    index_dir: Path,
    repo: str,
    channel: str,
    tag: str,
    assets_dir: Path,
    prerelease: bool,
    published_at: str,
    max_per_channel: int,
) -> dict:
    if channel not in CHANNELS:
        die(f"--channel must be one of {', '.join(CHANNELS)} (got: {channel!r})")
    if max_per_channel < 1:
        die("--max-per-channel must be >= 1")

    index_dir.mkdir(parents=True, exist_ok=True)
    entry = build_release_entry(repo, channel, tag, assets_dir, prerelease, published_at)

    channel_path = index_dir / f"{channel}.json"
    existing: list[dict] = []
    if channel_path.is_file():
        loaded = json.loads(channel_path.read_text(encoding="utf-8"))
        if not isinstance(loaded, list):
            die(f"{channel_path}: expected a JSON array")
        existing = [r for r in loaded if isinstance(r, dict) and r.get("tag_name") != tag]

    updated = [entry, *existing][:max_per_channel]
    write_json_atomic(channel_path, updated)

    latest: dict[str, dict] = {}
    for ch in CHANNELS:
        p = index_dir / f"{ch}.json"
        if not p.is_file():
            continue
        items = json.loads(p.read_text(encoding="utf-8"))
        if isinstance(items, list) and items:
            latest[ch] = items[0]

    write_json_atomic(index_dir / "latest.json", latest)
    return latest


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--index-dir", required=True, help="Directory holding latest.json and <channel>.json")
    parser.add_argument("--repo", required=True, help="GitHub owner/repo (e.g. scootie-org/scootie)")
    parser.add_argument("--channel", required=True, choices=CHANNELS)
    parser.add_argument("--tag", required=True, help="Release tag (e.g. nightly-..., testing-..., v1.2.3)")
    parser.add_argument("--assets-dir", required=True, help="Directory with .swu/.img.zck and SHA256SUMS")
    parser.add_argument("--prerelease", choices=("true", "false"), required=True)
    parser.add_argument(
        "--published-at",
        default=datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
    )
    parser.add_argument("--max-per-channel", type=int, default=20)
    args = parser.parse_args()

    latest = update_index(
        index_dir=Path(args.index_dir),
        repo=args.repo,
        channel=args.channel,
        tag=args.tag,
        assets_dir=Path(args.assets_dir),
        prerelease=(args.prerelease == "true"),
        published_at=args.published_at,
        max_per_channel=args.max_per_channel,
    )
    print(f"updated {args.index_dir}: channels={sorted(latest.keys())} latest[{args.channel}]={args.tag}")


if __name__ == "__main__":
    main()
