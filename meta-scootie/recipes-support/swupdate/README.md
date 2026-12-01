# SWUpdate on scootie — pin, configuration, and the evidence

This directory is the whole image-side SWUpdate integration. It replaces the
Mender update *runtime*; the Mender image/bootloader integration stays.
Host test: `python3 meta-scootie/recipes-support/swupdate/test-swupdate-config.py`
(14 tests, no bitbake needed).

## Pin

| what | value | evidence |
|---|---|---|
| layer | `meta-swupdate` wrynose @ `21b7ae9235412bb234b1fef493d5a3eec72a13e2` | `kas/scootie.yml` (commit, no branch) |
| recipe | `swupdate_2026.05.2.bb` from that layer | `PREFERRED_VERSION_swupdate = "2026.05.2"` |
| source | `sbabic/swupdate` branch `2026.05-y`, tag `2026.05.2`, commit `6afadb8c03c983d4faa5b14dc259caaceea7db1b` | `SRCBRANCH` + `SRCREV` in `swupdate_%.bbappend`; tag dereference `2026.05.2^{}` from `git ls-remote --tags` |

2026.05.2 is the newest 2026.05.x tag and the release commit is `6afadb8`;
that is the exact SRCREV, not a branch head. `SRCBRANCH` must be `2026.05-y`:
the upstream recipe defaults to `master`, and a build with that default fails
at `do_fetch` with "Unable to find revision 6afadb8c… in branch master" — the
release commit is not on `master` (observed on the build host, 2026-11-25).

## Configuration (`files/scootie-swupdate.cfg`)

`CONFIG_DELTA=y`, `CONFIG_ZSTD=y`, `CONFIG_DISKFORMAT=y`, plus
`CONFIG_DISKFORMAT_HANDLER=y` because upstream's `Makefile.flags` adds
`-lblkid` for the user-facing selectors only, while `CONFIG_DISKFORMAT` alone
compiles `fs/diskformat.o`; the handler selects DISKFORMAT and supplies the
link. Both stay configured, though inert: the generated `sw-description` never
names the diskformat handler and uses the literal `source-size = "268435456"`
(never `"detect"`, which fails on the RO-mounted active slot when `delta_handler.c`
tries to mount it for `statvfs`).

`CONFIG_SSL_IMPL_OPENSSL=y` and `CONFIG_HASH_VERIFY=y` are **mandatory for
delta**, not for signing. The handler copies every chunk that already exists in
the source slot through `copyfile()` with that chunk's digest; `copyfile()`
begins with `swupdate_HASH_init()` (`core/cpio_utils.c:684`), which returns NULL
when no provider is compiled in, so the copy returns `-EFAULT` **without
logging**, and `install_delta` aborts with a bare `Delta Update fails :
aborting` right after printing the correct `Total bytes to be reused`. The
provider is compiled under `CONFIG_HASH_VERIFY` (and the
`SWUPDATE_CRYPTO`/`ssl`/`crypto` links), *not* under `SSL_IMPL_*` alone.
Reproduced and fixed on a native host build of 2026.05.2 (two image files +
`python3 -m`-style range server, no device): without the two symbols the run
fails at 267 MB reused / 294 KB to fetch; with them the same run installs the
target slot byte-identically (sha256 equal) after 297,215 fetched bytes.

`CONFIG_SIGNED_IMAGES` and `CONFIG_ENCRYPTED_IMAGES` are unset (2026.05.2's
defconfig already has them off; the fragment states it). No keyring package is
added, no `sw-description.sig` is produced or installed, and the bbappend
assertion carries none.

**Open item 1 — the fixed non-dynamic URL and local `-i`.** For `type =
"delta"`, 2026.05.2 reads `url`, `source`, `chain`, `max-ranges`,
`zckloglevel` and `source-size` from `img->properties`
(`handlers/delta_handler.c:delta_retrieve_attributes`,
`parser/parser.c:add_properties`). They must therefore live inside the
`properties: { … }` block of the image entry; the flat form in the published-asset contract
would leave `properties` empty and fail with "Wrong Attributes". `device` stays
an image attribute. A literal `url = "http://127.0.0.1:9180/current.zck"` needs
no `-d`/`-u` argument and no "dynamic" indirection: `swupdate -i <staged.swu>`
reads the URL from the embedded sw-description and the internal chunk
downloader requests only the missing ranges (`handlers/delta_downloader.c`).

**Open item 1 — `installed-directly` for the full entry: supported and used only
by an operator-supplied full `.swu`.** (Releases are delta-only, so no published
asset carries this entry.)
`parser/parser.c` parses `installed-directly`; `core/installer.c`
(`check_if_required`) turns it into `INSTALL_FROM_STREAM`, and the raw handler
(`handlers/raw_handler.c:copyimage`) decompresses `compressed="zstd"` straight
to the device, so the 256 MiB slot is never written to a temporary file. The
delta entry must NOT set it: `handlers/delta_handler.c:900` rejects it
("the header cannot be streamed"). A full SWU is authenticated by its file
SHA-256 *before* the invocation, which is what makes the no-pre-write
copy acceptable.

## The source index (why the 2-minute scan is gone)

`delta_handler.c` indexes the *source* slot before it can copy anything: 256 MiB
read and hashed, which measured **130 s** on the MDB (`13:38:24` → `13:40:34`
between "install_delta" and the abort) while the same work takes ~1 s on an
x86 host. That index is nothing other than the detached zchunk header of the
image in that slot — which the device already has, because it is the header of
the release it installed there.

`0002-delta-handler-reuse-precomputed-source-index.patch` adds a
`source-index` image property: when the file is a detached header whose total
uncompressed length matches `source-size`, it replaces the scan. The published
sw-description always names `/data/ota/<component>/source.zhr`. `scootie-update`
clears `source.zhr` on install completion or failure, publishes it **only** at
`commit_verified` (once the new slot is proven running), and computes it lazily
at idle on boot from `/dev/slot_a|slot_b` if absent (yielding to active installs).
Our own install writes the whole 256 MiB partition, so the file it stores is
exact. A *flash* is different: the slot image is ~81 % zero blocks, and
`bmaptool` writes only the mapped (non-zero) ones, leaving whatever the device
held there before. Measured on the shipped sdimg: 52,928 of p2's 65,536 bmap
blocks unmapped, and the device's `/dev/slot_a` hashed to `5cb15399…` where the
published `.ext4` is `8f11bf55…` — same release, different bytes. So do not
pre-seed `source.zhr` from a sparsely written flash: the chunks will mismatch
and the install fails (safely) at the first copied chunk. Either flash the
slots with a full write (`dd` of the slot image, not a bmap copy) and then the
published `.zhr` describes them exactly, or expect the first delta after a
reflash to index the source once (no file → the old path).

A missing file means SWUpdate indexes the source as before (or uses the idle
precomputed index once built). A *stale* one is caught, not trusted: every
copied chunk is verified against the target header's digest, so a stale index
fails the install instead of writing wrong bytes (delta-only, so there is no
full-image fallback to paper over it).

Two details the patch has to get right, both verified on the native host build
(two image files + a Range server):

1. A detached header's chunk offsets point into the *compressed* `.zck` body
   while a chunk is copied from its *uncompressed* offset in the slot, so the
   patch tabulates cumulative uncompressed lengths.
2. `zchunk_%.bbappend` carries three patches:
   - `0001-find-matching-chunks-prefer-uncompressed-digests.patch`: for a
     `zck -u` source the compressed-data digests do not describe the slot's
     bytes (measured on a directory-identical 256 MiB pair: matching on
     compressed digests found **26.7 MB** of **267.1 MB** reuse and failed a
     chunk hash; matching on uncompressed digests finds all of it). zchunk
     prefers uncompressed digests only when compression IDs differ, so this
     patch reorders the test to prefer uncompressed digests whenever both sides
     have them.
   - `0002-do-not-hash-an-uncompressed-chunk-twice.patch`: avoids hashing each
     uncompressed chunk twice during indexing.
   - `0003-add-header-only-mode.patch`: adds header-only indexing mode for lazy
     on-device `source.zhr` generation.

Verified end to end with the cached index: `Using precomputed source index …
(2829 chunks)`, 267,140,101 B reused, 294,503 B fetched, installed image
byte-identical (`61ebd1f3…`) — the same numbers as the scanning path, without
the scan.

## TMPDIR and RAM

`$TMPDIR` is how SWUpdate names its cpio extraction directory
(`core/util.c:get_tmpdir`, `/tmp/` fallback). The s6 service sets
`export TMPDIR /data/ota/tmp` and creates that directory in its `run` script
(`recipes-core/scootie-update/files/s6-rc/scootie-update/run`); there is no
systemd unit. The daemon and the `swupdate -i` child inherit it, so any
non-streamed extraction stays on the `/data` partition — never on the tmpfs.
With `installed-directly` on the full entry only the small `sw-description`
(and, for delta, the few-KB `.zhr`) is ever extracted; the delta path
reconstructs through a memfd header + source-device reads
(`delta_handler.c`), not a 256 MiB temp file.

## Range coalescing / connection reuse (patch finding)

The pin **lacks** upstream `34ffdd6a07c4` "zchunk_range: coalesce adjacent
chunks up to max-ranges" (2026-10-30), so it is backported as
`files/0001-zchunk_range-coalesce-adjacent-chunks-up-to-max-ranges.patch`
(`git apply --check` against a 2026.05.2 clone: clean). Without it, `max-ranges`
counts chunks instead of ranges, cutting the last merged range short, and
`max-ranges=1` (single-range CDN) can never merge at all.

No upstream *connection-reuse* patch exists to apply: as of 2026-11-25
`corelib/downloader.c` still creates a channel (`channel_new`/`open`/`close`)
per range request, and `corelib/channel_curl.c` has no reuse option. Nothing is
added for it; the loopback server (L6A) is on the same host, so per-request
connection setup is a localhost cost only.

## Publication hook

The publisher is host-side (`tools/release-publish.py`), so the image
recipe does not call it and no task is registered. `tools/build-board.sh`
already invokes it after each board build:

```sh
python3 sources/tools/release-publish.py \
    --board "${b}" --tag "${SCOOTIE_VERSION}" \
    --slot  "${DEPLOY_DIR_IMAGE}/scootie-${b}-image-${MACHINE}.ext4" \
    --out   "artifacts/ota/${b}" --channel "${CHANNEL}"
# emits scootie-<board>-<tag>.swu, .img.zck + latest.json/<channel>.json (delta-only)
```

The slot the publisher consumes is the deployed `slot.ext4` the image recipe
already builds (`scootie-slot-payload.inc`, 256 MiB, `--source rawcopy`). The
old seed include (`.mender` staged into dataimg) and its host test are deleted.

## Deletions

Removed: the seed include and its callers/test, the unused xdelta3/gzip/tar
delta-apply toolchain from the base packagegroup, the update-install
feature from both machine confs, `PREFERRED_VERSION_mender`. Kept:
meta-mender-core, `MENDER_*` layout/boot vars, `mender-uboot`/`mender-image`/
`mender-image-sd`, `MENDER_ARTIFACT_NAME` (the dataimg/bootstrap-artifact chain
requires it), the U-Boot recipe/patches and `mender_boot_part`.

## Remaining checks

Yocto builds already run on `yocto-build` via `tools/build-board.sh` (emitting
the two delta-only assets `.swu` + `.img.zck`, with `swupdate` in the manifest
and no `mender-client`/`mender-update`). Still unrecorded:

- Footprint comparison: `du -sb` rootfs manifests before/after (≤ 2 MiB growth).
