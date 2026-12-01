#!/usr/bin/env bash
# Serve the published tree to the device (local CDN stand-in).
#
#   tools/ota-online.sh [--root DIR] [--port N] [--no-range] [--serve]
#
# Default: Range requests are honoured (206 + Accept-Ranges), like the real
# CDN; the device path selects the .img.zck delta. --no-range answers 200 with
# the whole file to any Range request: the upstream ignored ranges, so the
# delta is refused (a `download-failed` plan stage; the installer is never
# invoked). No `.full.swu` fallback is published, so the only correct outcome
# is that refusal — a stray `.full.swu` in the tree fails this probe. The
# script starts the server, probes a .swu with a byte range, prints the
# expected outcome, and exits; --serve keeps it running afterwards for the
# range-backend tests.
#
# --root defaults to artifacts/ota when present, else a synthetic 256 KiB
# fixture so the mode can be exercised without a build.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
command -v python3 >/dev/null || { echo "ota-online: python3 required" >&2; exit 1; }

exec python3 - "$HERE" "$@" <<'PY'
import argparse
from email.utils import formatdate
import http.client
import http.server
import os
from pathlib import Path
import shutil
import signal
import socketserver
import sys
import tempfile
import threading

here = Path(sys.argv[1])
del sys.argv[1]

parser = argparse.ArgumentParser(description="local published-tree HTTP server")
parser.add_argument("--root", help="published tree (default artifacts/ota)")
parser.add_argument("--port", type=int, default=0)
parser.add_argument("--no-range", action="store_true",
                    help="answer 200 to any Range request (CDN without ranges)")
parser.add_argument("--serve", action="store_true",
                    help="keep serving after the probe")
args = parser.parse_args()

CHUNK = 64 * 1024
BOUNDARY = "ota-online-boundary"


def synthetic_fixture(directory):
    """Deterministic tree with the two published names (no build needed)."""
    tag, board = "v1.2.3", "mdb"
    blobs = {
        f"scootie-{board}-{tag}.swu": bytes(range(256)) * 1024,
        f"scootie-{board}-{tag}.img.zck": bytes(range(256)) * 2048,
    }
    for name, data in blobs.items():
        (directory / name).write_bytes(data)
    return f"scootie-{board}-{tag}"


def published_root():
    if args.root:
        root = Path(args.root)
        if not root.is_dir():
            sys.exit(f"ota-online: --root {root} is not a directory")
        return root, None
    default = here / "artifacts" / "ota"
    if default.is_dir():
        return default, None
    temporary = Path(tempfile.mkdtemp(prefix="ota-online-fixture."))
    synthetic_fixture(temporary)
    return temporary, temporary


root, temporary = published_root()
root = root.resolve()

files = sorted(p for p in root.iterdir() if p.is_file())
swu = next((p for p in files
            if p.name.endswith(".swu") and not p.name.endswith(".full.swu")), None)
if swu is None:
    swu = next((p for p in files if p.name.endswith(".swu")), None)
if swu is None:
    sys.exit(f"ota-online: no .swu in {root}")


def parse_ranges(header, size):
    """Return [(start, end_inclusive)] or None when unsatisfiable."""
    if not header.lower().startswith("bytes="):
        return None
    ranges = []
    for spec in header[6:].split(","):
        spec = spec.strip()
        if not spec:
            continue
        start_s, _, end_s = spec.partition("-")
        try:
            if start_s == "":
                length = int(end_s)
                if length <= 0:
                    return None
                ranges.append((max(0, size - length), size - 1))
            else:
                start = int(start_s)
                end = size - 1 if end_s == "" else int(end_s)
                if start >= size or end < start:
                    return None
                ranges.append((start, min(end, size - 1)))
        except ValueError:
            return None
    return ranges or None


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *values):
        print("ota-online: " + fmt % values, file=sys.stderr, flush=True)

    def log_request(self, code="-", size="-"):
        pass  # respond() logs the range and status itself

    def lookup(self):
        path = Path(self.path.split("?", 1)[0].lstrip("/"))
        target = (root / path).resolve()
        if not str(target).startswith(str(root) + os.sep) or not target.is_file():
            return None
        return target

    def do_HEAD(self):
        self.respond(body=False)

    def do_GET(self):
        self.respond(body=True)

    def respond(self, body):
        target = self.lookup()
        if target is None:
            self.send_error(404)
            return
        size = target.stat().st_size
        header = self.headers.get("Range")
        ranges = None if args.no_range or not header else parse_ranges(header, size)

        if header and not args.no_range and ranges is None:
            self.send_response(416)
            self.send_header("Content-Range", f"bytes */{size}")
            self.send_header("Content-Length", "0")
            self.end_headers()
            self.log_message("%s %s range=%s -> 416", self.command, self.path, header)
            return

        if ranges and len(ranges) == 1:
            start, end = ranges[0]
            self.send_response(206)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Accept-Ranges", "bytes")
            self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
            self.send_header("Content-Length", str(end - start + 1))
            self.end_headers()
            if body:
                self.stream(target, start, end)
            self.log_message("%s %s range=%s -> 206", self.command, self.path, header)
            return

        if ranges:
            parts = []
            length = 0
            for start, end in ranges:
                head = (f"--{BOUNDARY}\r\nContent-Type: application/octet-stream\r\n"
                        f"Content-Range: bytes {start}-{end}/{size}\r\n\r\n").encode()
                parts.append((start, end, head))
                length += len(head) + (end - start + 1) + 2
            tail = f"--{BOUNDARY}--\r\n".encode()
            length += len(tail)
            self.send_response(206)
            self.send_header("Content-Type", f"multipart/byteranges; boundary={BOUNDARY}")
            self.send_header("Accept-Ranges", "bytes")
            self.send_header("Content-Length", str(length))
            self.end_headers()
            if body:
                for start, end, head in parts:
                    self.wfile.write(head)
                    self.stream(target, start, end)
                    self.wfile.write(b"\r\n")
                self.wfile.write(tail)
            self.log_message("%s %s range=%s -> 206 multipart", self.command, self.path, header)
            return

        self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream")
        if not args.no_range:
            self.send_header("Accept-Ranges", "bytes")
        self.send_header("Content-Length", str(size))
        self.send_header("Last-Modified", formatdate(target.stat().st_mtime, usegmt=True))
        self.end_headers()
        if body:
            self.stream(target, 0, size - 1)
        self.log_message("%s %s range=%s -> 200", self.command, self.path, header)

    def stream(self, target, start, end):
        with open(target, "rb") as handle:
            handle.seek(start)
            remaining = end - start + 1
            while remaining > 0:
                block = handle.read(min(CHUNK, remaining))
                if not block:
                    break
                self.wfile.write(block)
                remaining -= len(block)


class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


server = Server(("127.0.0.1", args.port), Handler)
port = server.server_address[1]
mode = "no-range" if args.no_range else "range"
print(f"ota-online: root {root}{' (synthetic fixture)' if temporary else ''}")
print(f"ota-online: serving http://127.0.0.1:{port}/ ({mode})")

thread = threading.Thread(target=server.serve_forever, daemon=True)
thread.start()

# Probe exactly as the device backend does: ask for a byte range.
connection = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
connection.request("GET", "/" + swu.name, headers={"Range": "bytes=0-15"})
response = connection.getresponse()
payload = response.read()
status = response.status
accept_ranges = response.getheader("Accept-Ranges")
connection.close()

full = next((p for p in files if p.name.endswith(".full.swu")), None)
delta = next((p for p in files if p.name.endswith(".img.zck")), None)
requested = "/" + swu.name
expected = "no-range" if args.no_range else "delta"
# The outcome is derived from the observed response, never from the mode:
# a 200 to a Range request means the upstream ignored ranges, so the delta is
# refused; a 206 means ranges are honoured (delta). Anything else selects
# nothing. Publication is delta-only, so the no-range outcome is a refusal and
# never a full-.swu install.
observed = {200: "no-range", 206: "delta"}.get(status)
chosen = delta if observed == "delta" else None
print(f"ota-online: probe {requested} Range bytes=0-15 -> HTTP {status} "
      f"({len(payload)} bytes, Accept-Ranges={accept_ranges})")
if observed == "delta":
    print(f"ota-online: selection: delta asset {chosen.name if chosen else '<missing>'} "
          f"(observed HTTP {status})")
elif observed == "no-range":
    print("ota-online: selection: delta refused (upstream ignored Range, "
          "no full-.swu fallback is published)")
else:
    print(f"ota-online: selection: none (observed HTTP {status})")

checks = [
    (observed == expected,
     f"observed outcome {observed!r} matches the mode ({expected!r})"),
]
if expected == "no-range":
    checks += [
        (status == 200, "the no-range mode answered 200 to a Range request"),
        (payload == swu.read_bytes(), f"the full body of {swu.name} came back"),
        (accept_ranges is None, "no Accept-Ranges header was advertised"),
        (full is None,
         "no .full.swu fallback is published, so the delta refusal is final"),
        (delta is not None, "the published tree is delta-only (.img.zck present)"),
    ]
else:
    checks += [
        (status == 206, "the range mode answered 206 to a Range request"),
        (payload == swu.read_bytes()[:16], "the 16 requested bytes came back"),
        (accept_ranges == "bytes", "Accept-Ranges: bytes was advertised"),
        (chosen is not None and chosen.name.endswith(".img.zck"),
         "the selected asset is the .img.zck delta"),
    ]

ok = True
for condition, message in checks:
    print(f"ota-online: {'ok  ' if condition else 'FAIL'} {message}")
    ok = ok and condition

print(f"ota-online: RESULT {'PASS' if ok else 'FAIL'}")

if not ok:
    server.shutdown()
    sys.exit(1)

if args.serve:
    try:
        threading.Event().wait()
    except KeyboardInterrupt:
        pass
    finally:
        server.shutdown()
        if temporary:
            shutil.rmtree(temporary, ignore_errors=True)
    sys.exit(0)

server.shutdown()
if temporary:
    shutil.rmtree(temporary, ignore_errors=True)
PY
