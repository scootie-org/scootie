# tools — host verification vs board builds

Two different questions, two different mechanisms. Do not mix them.

## `verify.sh` — the host gate (run this after every change)

```sh
tools/verify.sh
```

It is offline (`--offline`), dependency-free (bash + coreutils, no `jq`) and
exits non-zero if anything is red. In order it:

1. checks `cargo`/`rustc` are on `PATH`;
2. `cargo build --workspace`;
3. `cargo test --workspace --no-fail-fast -- --skip corpus_scenarios_all_pass`,
   summing the `test result:` lines of every test binary (lib, bins, integration
   tests, doctests) — no-fail-fast so one red target cannot hide the rest, while
   avoiding running the harness corpus twice;
4. `cargo build -p scootie-harness`;
5. runs the integration scenarios:
   `scootie/target/debug/scootie-harness --record target/verify/corpus.jsonl`.

The summary looks like:

```
SUMMARY
  tests:    NNNN passed, 0 failed, 0 ignored
  corpus:   N/N passed, 0 failed, 0 blocked
  logs:     .../target/verify
```

`N` is however many scenarios are registered at that moment (`scootie-harness
--list`), so the number grows as scenarios are added; the gate is "all pass".

Failing scenario ids are listed. Logs and the JSONL scenario record are kept
under `target/verify/` (`build-workspace.log`, `test-workspace.log`,
`build-harness.log`, `corpus.log`, `corpus.jsonl`).

What it proves: the workspace compiles, every host unit/integration test
passes, and every integration scenario passes against the real `scootie-broker`.
What it does **not** prove: Yocto/image builds, on-hardware behaviour, or
bench-only hardware tests. Those are covered by board/build-host scripts below.

Requires `PATH=$HOME/.cargo/bin:$PATH` if cargo lives in the user toolchain.
PPP lifecycle tests also require native `s6-supervise`, `s6-svc` and
`s6-svstat` on `PATH`; the PPP image-packaging check uses `s6-rc-compile` and
`s6-rc-db`.

Unit test bodies live under each crate's `tests/unit/`, mirroring its `src/`
paths. Production modules declare them using `#[cfg(test)]` and `#[path]`, so
private-code access and test names are preserved. Ordinary integration tests
remain directly under `tests/`. The `test-support` feature exposes observation
histories to the harness; firmware recipes select their package explicitly and
must not enable that feature.

## Board and image builds — `build-board.sh`, not `verify.sh`

Yocto image builds run on a dedicated build host via `tools/build-board.sh`
(`dbc|mdb|both`). Set `REMOTE=user@build-host` (and optionally
`SCOOTIE_BUILD_ROOT`, default `/srv/scootie`). The script syncs `scootie/`,
`meta-scootie/` and `tools/` to `$REMOTE:$SCOOTIE_BUILD_ROOT/sources/`, writes
a sha256 manifest, and runs the vendored `kas-container` build; use `--dry-run`
to inspect and `--no-sync` to rebuild without copying. Share `downloads/` and
`sstate-cache/` between targets.

`verify.sh` is the merge gate. `build-board.sh` + a board boot is the release
gate.

## `build-board.sh` — images, remote only

```sh
REMOTE=user@build-host tools/build-board.sh both        # syncs scootie/ + meta-scootie/ + tools/, builds DBC then MDB
REMOTE=user@build-host tools/build-board.sh --channel testing both
REMOTE=user@build-host tools/build-board.sh --version v1.2.3 both
```

The wrapper generates UTC version strings: `nightly-YYYYMMDDTHHMMSS`,
`testing-YYYYMMDDTHHMMSS`, or `custom-nightly-YYYYMMDDTHHMMSS-branch-slug`
for a non-default source branch. One version is generated before either board
starts, so a `both` build shares an identity even across midnight.
`--branch NAME` overrides branch detection for exported source trees.

`--version` / `SCOOTIE_VERSION` overrides generation; a GitHub `refs/tags/v*`
build uses that tag automatically. The wrapper explicitly carries the version
through SSH and Docker into kas. Direct kas callers must supply it too:

```sh
# On the build host, with sources and kas-container already prepared:
export SCOOTIE_VERSION=testing-20261022T123456
KAS_BUILD_DIR=build-mdb ./kas-src/kas-container --runtime-args '-e SCOOTIE_VERSION' \
    build sources/meta-scootie/kas/mdb.yml
```

No version means a build error, never a silent `0.0.0-dev` image. The image's
`VERSION` retains the CI tag; `VERSION_ID` uses Yocto's lowercase/sanitized
form. OTA comparisons use that normalized identity too.

`build-board.sh` refuses to copy artifacts unless the build log reports
`Tasks Summary: ... all succeeded` (a failed bitbake can leave older artifacts
in deploy/). Before building it checks that `zck`, `unzck` and `zstd` exist on
the host.

Every successful build exports its `.sdimg`, `.sdimg.bmap` and slot `.ext4`
into `$SCOOTIE_BUILD_ROOT/artifacts/`, then publishes the two OTA assets into
`artifacts/ota/<board>/` (per board, so a `both` build cannot overwrite the
other board's index):

| asset | contents |
|---|---|
| `scootie-<board>-<tag>.img.zck` | `zck -u --chunk-hash-type sha256` over the 256 MiB slot: SHA-256 per chunk of the **uncompressed** bytes |
| `scootie-<board>-<tag>.img.zhr` | `unzck --header`, the detached header the `.swu` carries |
| `scootie-<board>-<tag>.swu` | `sw-description` + that `.zhr` |

plus `SHA256SUMS` and `latest.json` / `<channel>.json`
(`{version, board, assets:{swu,zck}}` with `sha256`, `size`, `url`). Releases
are delta-only: those **two** assets are published, with no `.full.swu` and no
`full_swu` index key. The `.zhr` is the detached header: only the 5-byte lead id differs
(`\0ZCK1` -> `\0ZHR1`); every other byte is identical to the `.zck` head.

There is no per-release predecessor: the device compares
the new header against its **active slot** and fetches only missing chunks, so
skipping N releases costs the same as skipping one.

### sw-description shape

The pinned SWUpdate 2026.05.2 delta handler reads `chain`, `source`,
`source-size`, `source-index`, `url`, `max-ranges` and `zckloglevel` from
`img->properties` (`delta_handler.c:delta_retrieve_attributes`). They MUST be
nested; the flat form fails with "Wrong Attributes". `tools/release-publish.py`
emits:

```
software = {
    version = "<tag>";
    hardware-compatibility = [ "scootie-<board>" ];
    stable: {
        copy1: { images: ( {
            filename = "slot.ext4";        /* the cpio member (the .zhr) */
            type = "delta";
            device = "/dev/slot_a";
            properties = {
                chain = "raw"; source = "/dev/slot_b";
                source-size = "268435456";
                source-index = "/data/ota/<board>/source.zhr";
                url = "http://127.0.0.1:9180/current.zck";
                max-ranges = "8"; zckloglevel = "warn";
            };
        } ); };
        copy2: { ... device "/dev/slot_b", source "/dev/slot_a" ... };
    };
}
```

`stable,copy1`/`stable,copy2` are software sets selected with
`swupdate -e stable,copy1|stable,copy2`; `device` is the target (inactive) slot
and `source` the running one (`/dev/slot_a` and `/dev/slot_b` symlinks are
created by `scootie-early`). `source-size` is the literal 256 MiB slot size
(never `"detect"`, which fails on the RO-mounted active slot). Setting
`SCOOTIE_DEBUG_CHUNKS=1` raises `zckloglevel` to `"debug"`. No `compressed` and
no per-image `sha256`. A full `.swu` (only ever an operator-supplied local file
— no release publishes one) uses `type = "raw"`, `compressed = "zstd"`,
`installed-directly = true` (supported for the full entry only; the delta
handler rejects it) and the same two copy sets, with `filename = "slot.ext4.zst"`.

### `release-publish.py`

```sh
# On the build host, after the image build (also called by build-board.sh):
python3 sources/tools/release-publish.py --board mdb --tag v1.2.3 \
    --slot <deploy>/scootie-mdb-image-scootie-mdb-<stamp>.ext4 \
    --out artifacts/ota/mdb --channel nightly --base-url https://ota.example/nightly
```

It refuses a slot that is not exactly 256 MiB. Host tools: `zck` and `unzck`
(zchunk >= 1.5; `build-board.sh` also checks `zstd`). It parses the produced
header and asserts flag 2 (uncompressed source), SHA-256 chunk hashes, no
dictionary, one uncompressed digest per chunk, and `.zhr[5:] == .zck[5:header]`. `--inspect-zck FILE` prints
the parsed header as JSON (the harness uses it).

## `ota-any-to-any.sh` — host delta measurement

```sh
tools/ota-any-to-any.sh                      # synthetic v1..v6 256 MiB slots
tools/ota-any-to-any.sh --real-dir DIR       # DIR/v1.ext4 .. DIR/v6.ext4
tools/ota-any-to-any.sh --keep
```

Builds six deterministic slot ext4s (fixed UUID/hash seed/clock, `/boot` +
an `/os.squashfs`-like payload; v6 carries the same 2 MiB payload change as
v2), publishes a `-u` header per version and measures the missing-chunk bytes
per hop and for v1->v6. It asserts that the sum of missing chunk comp sizes is
the reported transfer, that v1->v6 opens only v1 and v6 (kernel inotify
`IN_OPEN` evidence; a deliberate v3 read is run first as a negative control
and must trip the same rule), and that a 1-release and a 5-release jump of the
same change cost the same. If the kernel observer cannot be set up the harness
exits non-zero instead of skipping. `zck_cmp_uncomp` (SWUpdate's source index +
matcher; not installed by zchunk) is used when present via `ZCK_CMP_UNCOMP` or
the zchunk source-build path; otherwise a zck-CLI source index is used and the
numbers can differ by a boundary-aligned chunk. Work goes under
`${OTA_WORK_DIR:-$HOME/.cache}` (the six images need ~4 GiB, so not a tmpfs).

## `ota-online.sh` — local CDN stand-in

```sh
tools/ota-online.sh                      # probe + exit, Range honoured (206)
tools/ota-online.sh --no-range           # Range answered with 200 (delta must refuse)
tools/ota-online.sh --root artifacts/ota/mdb --serve --port 9180
```

Serves the published tree with single and multipart byte ranges. The
delta decision is derived from the observed response (206 -> delta; 200 -> the
delta cannot run, so the device must refuse with `download-failed` — releases are
delta-only, there is no full image to select) and asserted against the requested
mode — status, payload, `Accept-Ranges` and the chosen asset name — so a
mode/decision mismatch exits non-zero. `--serve` keeps it running for the
range-backend tests. Without `--root` it uses `artifacts/ota` when present, else
a synthetic 256 KiB fixture.

## Installing on the device — `scootie-cli ota install`

```sh
# a hand-carried delta body (read in place, never staged); needs the delta .swu
scootie-cli ota install /data/media/scootie-mdb-v1.2.3.img.zck \
    --component mdb --swu /data/media/scootie-mdb-v1.2.3.swu
# a published .swu (installed where it lies; a sibling .img.zck of the same
# stem is used as the delta source when present)
scootie-cli ota install file:///data/media/scootie-mdb-v1.2.3.swu --component mdb
# the online path (a remote source must be a .swu)
scootie-cli ota install https://downloads.scootie.dev/releases/scootie-mdb-v1.2.3.swu
# an expected digest rides on the source
scootie-cli ota install /data/media/scootie-mdb-v1.2.3.img.zck#sha256=<64 hex> \
    --swu /data/media/scootie-mdb-v1.2.3.swu
```

`--component` defaults to `mdb`. A local path or `file://` may name a `.zck`
(delta body served in place through the loopback range server by the
`local-file` source; its delta `.swu` must be beside it with the same stem or
named with `--swu`) or a `.swu` (installed in place). Source is reported as
`local-file` or `cdn`. A rejection prints a reason on stderr, exits 1 and
queues nothing: missing/unreadable file, unsupported type (including a remote
`.zck`), a malformed `#sha256=`/`:sha256:` value, `--component` other than
`mdb`/`dbc`, a `.zck` with no paired `.swu`, and a board/tag mismatch. A
well-formed but wrong digest is caught by the service, not the CLI — check
`ota:error:<component>` for `checksum-mismatch`. On acceptance the CLI prints
the `ota install accepted` block (`component`, `source` rows) and exits 0;
the install is asynchronous, so watch `ota:status:<component>`. For a local
`.zck` the service logs `OTA <c> transfer estimate total=... reused=... fetch=...
source=local-file method=delta` before the first fetch and `OTA <c> transfer
actual fetched=... reused=... total=... source=... method=...` after a served
delta.

## `image-audit.sh` — static release gate (no board)

```sh
tools/image-audit.sh --board mdb --artifacts <dir>   # or run on the build host
tools/image-audit.sh --board mdb --ext4 <slot.ext4> [--sdimg <img.sdimg> | --no-sdimg] [--keep]
tools/image-audit.sh --self-test
```

Flags: `--ext4` and `--sdimg` override artifact discovery; `--no-sdimg` skips
the sdimg partition checks; `--keep` preserves the unpacked scratch directory.
Also runs the OTA audit check (SWUpdate present, no Mender update runtime).
Read-only checks over the built slot/sdimg: compiled s6-rc DB equals installed
fragments, no build-host path leaks, the per-board helper binaries and the
absent-by-design set, the multicall binary and its applet links, resolv.conf
symlink, execline barrier + helper, `/boot/ramdisk.cpio`, os-release, fw_env,
the nRF DFU python stack on MDB only, sdimg partitions + squashfs size.

The applet check verifies that `/usr/bin/scootie` is the only regular file in
the manifest's applet namespace (`scootie` plus `scootie-<applet>` names);
every manifest applet link is a symlink to `scootie`; the link set equals the
board preset parsed from `scootie/applets.toml`; MDB has no `ui` link and no
Slint/MapLibre in `readelf -d`/`strings`; DBC has none of the MDB-only links;
every applet a udev rule or ppp hook execs has its link; and the dispatch table
embeds each selected applet's literal `scootie-<applet>` string. `--self-test`
runs the same checks over synthetic fixtures.

## `qemu-gate.sh` — userspace boot gate (no board)

```sh
ssh user@build-host 'bash -s -- --mdb'  < tools/qemu-gate.sh
ssh user@build-host 'bash -s -- --dbc'  < tools/qemu-gate.sh
ssh user@build-host 'bash -s -- --mdb --data' < tools/qemu-gate.sh
```

Flags: `--ext4`, `--initrd`, `--kernel` override artifact paths; `--timeout`
sets boot timeout; `--max-starts` caps allowed starts per service; `--replay`
re-evaluates a saved console log without booting QEMU.

Boots the real image under QEMU's mcimx6ul-evk and requires the initramfs path,
the readiness barrier, `scootie-bus` and every service in the curated per-board
`REQUIRED_SERVICES` list to start exactly once (fails on `s6-rc exited 1`,
restart churn, panics, host-path leaks). `--data` attaches the image's dataimg
as a second SD (QEMU-only `SCOOTIE_DATA_PART` rewrite in a /tmp initrd) and
then inspects the guest-modified store with debugfs. `--probe` asks the guest
console for the DFU imports/scootie-cli (non-fatal).

## `bench-check.sh` — the hardware bench gate

```sh
tools/bench-check.sh --board mdb --ip 192.168.7.1 [--user root] [--timeout 5]   # 17 checklist rows
tools/bench-check.sh --self-test
```

Read-only probes; exits 2 with every row NOT-RUN when the board is unreachable.
A pass here plus a board boot is the release gate. See `BENCH.md` for the order.

## Helper and test scripts

| script | role |
|---|---|
| `tools/build-version.sh` | Generates/validates UTC `SCOOTIE_VERSION` strings (`nightly-*`, `testing-*`, `custom-nightly-*`, `v*`). |
| `tools/check-s6-fragments.sh` | Static check of all s6-rc service fragments and `scootie-bus-ready` ordering. |
| `tools/test-build-version.py` | Unit tests for `build-version.sh`. |
| `tools/test-mkfs-slot.py` | Unit tests for deterministic 256 MiB ext4 slot creation (`mkfs-slot.sh`). |
| `tools/test-release-publish.py` | Unit tests for `release-publish.py` (delta-only `.swu`/`.img.zck`, headers, index). |

## Verification ladder

`verify.sh` -> `build-board.sh` -> `image-audit.sh` -> `qemu-gate.sh` ->
`bench-check.sh`. Each is necessary; only the last one runs on hardware.
