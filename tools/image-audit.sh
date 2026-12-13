#!/bin/sh
# image-audit — the static release gate over built artifacts.
#
# It reads a board's slot artifact (the `.ext4` the sdimg is built from), the
# `os.squashfs` inside it, and optionally the `.sdimg` itself, and asserts the
# properties a release must keep. Read-only: only debugfs/unsquashfs/sfdisk/
# readelf/strings are used — nothing is mounted, no sudo, no board.
#
#   1. s6-rc: the compiled DB under /etc/s6-rc/compiled exists and describes the
#      same service set as the fragments installed under /etc/s6-rc/source; the
#      default bundle does not reference itself; no build-host path leaks into
#      the compiled DB or the shipped scripts.
#   2. The multicall binary and its applet links. `/usr/bin/scootie` is the only
#      regular `scootie*` file; every `/usr/bin/scootie-<applet>` is a symlink
#      to it; the link set equals the board preset parsed from
#      `scootie/applets.toml`; MDB has no `ui` link and its ELF needs neither
#      Slint nor a GL/maplibre library; DBC has none of the MDB-only links;
#      every applet a udev rule or ppp hook execs has its link; and the
#      dispatch table embeds the literal `scootie-<applet>` name. The helper
#      binaries (bus-ready, run-limits, ...) are still checked per board, and the
#      absent-by-design set (systemd, NetworkManager, unused
#      services) is really absent.
#   3. The boot contract files: resolv.conf symlink, the execline `up` + its
#      helper, the slot ramdisk, os-release VERSION_ID, fw_env
#      config, and the nRF DFU python stack on MDB only.
#   4. The sdimg partition layout (p1 FAT 32 MiB, p2/p3 ext4 slots, p4 data) and
#      the slot's /os.squashfs, whose size is reported.
#   5. With --artifacts, the published OTA set: the delta-only .swu/.img.zck
#      magic, absence of a .full.swu, SHA256SUMS, and latest.json agreeing with
#      it (zchunk internals are the publisher test's job).
#
# usage:
#   tools/image-audit.sh --board mdb|dbc --artifacts DIR [--no-sdimg]
#   tools/image-audit.sh --board mdb|dbc --ext4 FILE [--sdimg FILE]
#   tools/image-audit.sh --self-test
#
# --artifacts DIR takes the newest *-<board>-*.ext4 and the matching .sdimg
# from DIR (the build host's ~/scootie/artifacts).
set -u

prog=image-audit
root=$(cd "$(dirname "$0")/.." && pwd)
manifest=${SCOOTIE_APPLET_MANIFEST:-$root/scootie/applets.toml}
work=
keep=0
board=
artifacts=
ext4=
sdimg=
self_test=0
no_sdimg=0

say()  { printf '%s\n' "$*"; }
pass() { passed=$((passed + 1)); say "PASS $*"; }
fail() { failed=$((failed + 1)); say "FAIL $*"; }
skip() { skipped=$((skipped + 1)); say "SKIP $*"; }
die()  { say "$prog: $*" >&2; exit 2; }

usage() {
    sed -n '/^# usage:/,/^set -u$/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//' >&2
    exit 2
}

cleanup() {
    [ "$keep" -eq 1 ] || [ -z "$work" ] || rm -rf "$work"
}
trap cleanup EXIT INT TERM

passed=0
failed=0
skipped=0

while [ $# -gt 0 ]; do
    case "$1" in
        --board)     [ $# -ge 2 ] || die "--board needs a value"; board=$2; shift 2 ;;
        --artifacts) [ $# -ge 2 ] || die "--artifacts needs a directory"; artifacts=$2; shift 2 ;;
        --ext4)      [ $# -ge 2 ] || die "--ext4 needs a file"; ext4=$2; shift 2 ;;
        --sdimg)     [ $# -ge 2 ] || die "--sdimg needs a file"; sdimg=$2; shift 2 ;;
        --no-sdimg)  no_sdimg=1; shift ;;
        --keep)      keep=1; shift ;;
        --self-test) self_test=1; shift ;;
        -h|--help)   usage ;;
        *) die "unknown argument: $1 (try --help)" ;;
    esac
done

# --------------------------------------------------------------------------
# Facts. The checks never touch an artifact; they read a facts dir. `collect`
# fills it from the artifacts, `fixture` synthetically, so --self-test runs the
# same check code the release gate runs.
# --------------------------------------------------------------------------
facts=

sq_cat() {
    if [ "${FACTS_SYNTHETIC:-0}" -eq 1 ]; then
        cat "$facts/tree/$1" 2>/dev/null
    else
        unsquashfs -cat "$facts/os.squashfs" "$1" 2>/dev/null
    fi
}

sq_line() {
    awk -v p="squashfs-root$1" '$0 ~ (" " p "( -> .*)?$")' "$facts/sq.ll"
}
sq_has()       { [ -n "$(sq_line "$1")" ]; }
sq_dir()       { sq_line "$1" | grep -q '^d'; }
sq_exec()      { sq_line "$1" | grep -q '^-rwx'; }
sq_symlink_to(){ sq_line "$1" | grep -q -- "-> $2\$"; }

# Every /usr/bin/scootie* entry as "<type-char> <basename> <symlink-target>".
sq_bins() {
    awk '$1 ~ /^[-l]/ {
        for (i = 1; i <= NF; i++) {
            if ($i ~ /^squashfs-root\/usr\/bin\/scootie/) {
                p = $i; sub(".*/", "", p)
                t = ""
                if ($(i + 1) == "->") t = $(i + 2)
                print substr($1, 1, 1), p, t
                break
            }
        }
    }' "$facts/sq.ll"
}

# sq_dump <path-in-squashfs> <outfile>: the one way a check reads a file's
# bytes, synthetic or real.
sq_dump() {
    if [ "${FACTS_SYNTHETIC:-0}" -eq 1 ]; then
        cp "$facts/tree/$1" "$2" 2>/dev/null
    else
        unsquashfs -cat "$facts/os.squashfs" "$1" > "$2" 2>/dev/null
    fi
}

source_names() {
    awk '{ for (i = 1; i <= NF; i++)
             if ($i ~ /^squashfs-root\/etc\/s6-rc\/source\//) {
                 sub("^squashfs-root/etc/s6-rc/source/", "", $i)
                 sub("/.*$", "", $i); print $i; break
             } }' "$facts/sq.ll" | sort -u
}
source_type() {
    sq_cat "etc/s6-rc/source/$1/type" | tr -d ' \n'
}
compiled_names() {
    sq_cat etc/s6-rc/compiled/db | tr '\000' '\n' |
        sed '1s/^s6rc-db: start$//' |
        grep -E '^[A-Za-z0-9][A-Za-z0-9_.-]*$' | sort -u
}
servicedir_names() {
    awk '{ for (i = 1; i <= NF; i++)
             if ($i ~ /^squashfs-root\/etc\/s6-rc\/compiled\/servicedirs\//) {
                 sub("^squashfs-root/etc/s6-rc/compiled/servicedirs/", "", $i)
                 sub("/.*$", "", $i); print $i; break
             } }' "$facts/sq.ll" | sort -u
}

collect() {
    slot=$1
    [ -f "$slot" ] || die "ext4 artifact not found: $slot"
    case "$work" in ''|/|/tmp) die "refusing work dir '$work'" ;; esac
    # The slot holds /boot and /os.squashfs; the rootfs is the squashfs.
    debugfs -R "dump /os.squashfs $facts/os.squashfs" "$slot" 2>/dev/null
    [ -s "$facts/os.squashfs" ] || die "cannot extract /os.squashfs from $slot"
    unsquashfs -ll "$facts/os.squashfs" 2>/dev/null > "$facts/sq.ll"
    [ -s "$facts/sq.ll" ] || die "cannot list the squashfs in $slot"
    debugfs -R "ls -l /boot" "$slot" 2>/dev/null > "$facts/boot.ls"
    debugfs -R "stat /os.squashfs" "$slot" 2>/dev/null > "$facts/os.stat"
    if [ -n "$sdimg" ] && [ -f "$sdimg" ]; then
        sfdisk -d "$sdimg" > "$facts/sfdisk.txt" 2>/dev/null
    fi
    FACTS_SYNTHETIC=0
}

# --------------------------------------------------------------------------
# 1. The compiled s6-rc DB.
# --------------------------------------------------------------------------
check_s6_rc() {
    if ! sq_has /etc/s6-rc/compiled/db; then
        fail "s6-rc: /etc/s6-rc/compiled/db is missing"
        return
    fi
    pass "s6-rc: /etc/s6-rc/compiled/db exists"
    for f in /etc/s6-rc/compiled/resolve.cdb /etc/s6-rc/compiled/n; do
        sq_has "$f" && pass "s6-rc: $f exists" || fail "s6-rc: $f is missing"
    done

    source_names > "$facts/src.txt"
    [ -s "$facts/src.txt" ] || { fail "s6-rc: no fragments under /etc/s6-rc/source"; return; }
    : > "$facts/src-services.txt"
    while IFS= read -r n; do
        case "$(source_type "$n")" in
            longrun|oneshot) printf '%s\n' "$n" >> "$facts/src-services.txt" ;;
            bundle) : ;;
            *) fail "s6-rc: fragment $n has no valid type ($(source_type "$n"))" ;;
        esac
    done < "$facts/src.txt"
    sort -u -o "$facts/src-services.txt" "$facts/src-services.txt"
    compiled_names > "$facts/db.txt" 2>/dev/null
    [ -s "$facts/db.txt" ] || fail "s6-rc: the compiled DB lists no services"

    # Bundles are not in `db` (they live in resolve.cdb), so the set equality
    # for services uses the service fragments only.
    comm -23 "$facts/src-services.txt" "$facts/db.txt" > "$facts/missing.txt"
    if [ -s "$facts/missing.txt" ]; then
        fail "s6-rc: fragments missing from the compiled DB: $(tr '\n' ' ' < "$facts/missing.txt")"
    else
        pass "s6-rc: all $(wc -l < "$facts/src.txt" | tr -d ' ') source fragments are in the compiled DB"
    fi

    # Extra = a service-shaped DB name with no fragment and no compile-time
    # internal (s6-rc-compile adds the oneshot runner and s6rc-fdholder).
    { cat "$facts/src-services.txt"; printf '%s\n' s6rc-oneshot-runner s6rc-fdholder; } |
        sort -u > "$facts/allowed.txt"
    awk '/^(scootie-|s6rc-|gpsd$|default$)/' "$facts/db.txt" |
        comm -23 - "$facts/allowed.txt" > "$facts/extra.txt" 2>/dev/null || true
    if [ -s "$facts/extra.txt" ]; then
        fail "s6-rc: compiled DB has service-shaped names with no fragment: $(tr '\n' ' ' < "$facts/extra.txt")"
    else
        pass "s6-rc: the compiled DB has no service without a fragment"
    fi

    # Longrun servicedirs must be exactly the longrun fragments (+ fdholder).
    : > "$facts/src-longruns.txt"
    while IFS= read -r n; do
        [ "$(source_type "$n")" = longrun ] && printf '%s\n' "$n" >> "$facts/src-longruns.txt"
    done < "$facts/src.txt"
    printf '%s\n' s6rc-fdholder s6rc-oneshot-runner >> "$facts/src-longruns.txt"
    sort -u -o "$facts/src-longruns.txt" "$facts/src-longruns.txt"
    servicedir_names > "$facts/servicedirs.txt"
    if cmp -s "$facts/src-longruns.txt" "$facts/servicedirs.txt"; then
        pass "s6-rc: compiled servicedirs match the longrun fragments ($(wc -l < "$facts/servicedirs.txt" | tr -d ' '))"
    else
        fail "s6-rc: compiled servicedirs differ from the longrun fragments: $(comm -3 "$facts/src-longruns.txt" "$facts/servicedirs.txt" | tr '\n' ' ')"
    fi

    # The default bundle exists and never lists itself. Bundles are stored in
    # resolve.cdb, not in `db`.
    if sq_cat etc/s6-rc/compiled/resolve.cdb | strings | grep -qx default; then
        pass "s6-rc: the default bundle is registered in the compiled DB"
    else
        fail "s6-rc: the default bundle is missing from the compiled DB"
    fi
    if sq_has /etc/s6-rc/source/default/contents; then
        if sq_cat etc/s6-rc/source/default/contents | grep -qx default; then
            fail "s6-rc: the default bundle references itself"
        else
            pass "s6-rc: the default bundle does not reference itself"
        fi
    else
        fail "s6-rc: /etc/s6-rc/source/default/contents is missing"
    fi

    # No build-host path in the compiled DB or the shipped scripts.
    {
        sq_cat etc/s6-rc/compiled/db
        sq_cat etc/s6-rc/compiled/resolve.cdb
        awk '{ for (i = 1; i <= NF; i++)
                 if ($i ~ /^squashfs-root\/etc\/s6-rc\/(source|compiled\/servicedirs)\//) {
                     p = $i; sub("^squashfs-root", "", p); print p; break
                 } }' "$facts/sq.ll" | sort -u |
            while IFS= read -r p; do sq_cat "${p#/}"; done
    } > "$facts/dbtext.bin" 2>/dev/null
    leaks=$(grep -aEo '(/work/|recipe-sysroot-native|/home/[a-z]+/|/tmp/s6-rc-oneshot-run)' \
                "$facts/dbtext.bin" | sort -u | tr '\n' ' ')
    if [ -n "$leaks" ]; then
        fail "s6-rc: build-host path leak in the compiled DB/scripts: $leaks"
    else
        pass "s6-rc: no build-host path in the compiled DB or fragment scripts"
    fi
}

# --------------------------------------------------------------------------
# 2. Binaries: expected present, absent-by-design absent.
# --------------------------------------------------------------------------
# The applets the board preset selects, parsed from the one manifest. The
# preset values are quoted, comma-separated names; this is the same list the
# recipe's SCOOTIE_APPLETS:mdb/:dbc carries and the image gate validates.
expected_applets() {
    _board=${1:-$board}
    [ -f "$manifest" ] || { say "$prog: applet manifest not found: $manifest" >&2; return 1; }
    awk -v b="$_board" '
        /^\[presets\]/ { presets = 1; next }
        /^\[/ { presets = 0 }
        presets && $1 == b && $2 == "=" {
            line = $0; sub(/^[^=]*=[ \t]*/, "", line)
            gsub(/[][",]/, " ", line)
            n = split(line, names, /[ \t]+/)
            for (i = 1; i <= n; i++) if (names[i] != "") print names[i]
            exit
        }' "$manifest"
}

# The per-board native helpers. They share the `/usr/bin/scootie` prefix but
# are real scripts/binaries, not applet links (the recipe's FILES is exact for
# this reason). The applets themselves are checked by check_applets.
expected_helpers() {
    case "$board" in
        mdb) say "scootie-bus-ready scootie-early scootie-grow-data scootie-hwclock
                  scootie-run-limits scootie-restart-delay" ;;
        dbc) say "scootie-bus-ready" ;;
    esac
}

absent_bins() {
    say "NetworkManager scootie-trip scootie-backlight scootie-boottrace"
}

check_binaries() {
    miss=
    for b in $(expected_helpers); do
        sq_has "/usr/bin/$b" || miss="$miss $b"
    done
    if [ -n "$miss" ]; then
        fail "binaries: missing expected ($board):$miss"
    else
        pass "binaries: every expected $board helper binary is present"
    fi
    if [ "$board" = dbc ]; then
        sq_exec /usr/bin/drm-holder &&
            pass "binaries: DBC /usr/bin/drm-holder is installed and executable" ||
            fail "binaries: DBC /usr/bin/drm-holder is missing or not executable"
        sq_has /etc/s6-rc/source/scootie-drm-holder/run &&
            pass "binaries: DBC scootie-drm-holder fragment is installed" ||
            fail "binaries: DBC scootie-drm-holder fragment is missing"
    else
        sq_has /usr/sbin/udhcpd &&
            pass "binaries: MDB /usr/sbin/udhcpd is installed" ||
            fail "binaries: MDB /usr/sbin/udhcpd is missing"
        sq_has /etc/s6-rc/source/scootie-udhcpd/run &&
            pass "binaries: MDB scootie-udhcpd fragment is installed" ||
            fail "binaries: MDB scootie-udhcpd fragment is missing"
    fi

    # The absent set is checked by path so a package's data dir (e.g.
    # /usr/lib/systemd) is caught as well as a binary. MDB legitimately ships
    # ModemManager for cellular control; DBC must never ship it.
    hits=
    for b in $(absent_bins); do
        sq_has "/usr/bin/$b" && hits="$hits /usr/bin/$b"
    done
    for d in /usr/lib/systemd /lib/systemd /etc/systemd \
             /usr/lib/NetworkManager /etc/NetworkManager; do
        sq_has "$d" && hits="$hits $d"
    done
    if [ "$board" = dbc ]; then
        for d in /usr/bin/ModemManager /usr/sbin/ModemManager \
                 /usr/lib/ModemManager /usr/libexec/ModemManager; do
            sq_has "$d" && hits="$hits $d"
        done
    fi
    if [ -n "$hits" ]; then
        fail "binaries: absent-by-design paths are present:$hits"
    else
        pass "binaries: the absent-by-design set is absent"
    fi
}

# --------------------------------------------------------------------------
# 2b. The multicall binary and its applet links.
# --------------------------------------------------------------------------
check_applets() {
    expected_applets | sort -u > "$facts/applets.want"
    if [ ! -s "$facts/applets.want" ]; then
        fail "applets: no [presets] $board list in $manifest"
        return
    fi
    sq_bins > "$facts/scootie.bins"
    sed -n 's/^\[applets\.\([a-z][a-z-]*\)\]$/\1/p' "$manifest" | sort -u > "$facts/applets.all"

    have_bin=0
    if sq_exec /usr/bin/scootie; then
        pass "applets: /usr/bin/scootie exists and is executable"
        have_bin=1
    else
        fail "applets: /usr/bin/scootie is missing or not executable"
    fi

    # The bindir also holds real helper scripts (scootie-bus-ready,
    # scootie-run-limits, scootie-ui-prefetch, …) that share the prefix, so
    # "the scootie* namespace" here is the manifest applet names plus the
    # binary itself. Helpers are covered by expected_helpers above.
    regs=$(awk 'NR == FNR { m[$0] = 1; next }
                $1 != "l" {
                    n = $2
                    if (n == "scootie") print n
                    else if (n ~ /^scootie-/) {
                        a = n; sub(/^scootie-/, "", a)
                        if (a in m) print n
                    }
                }' "$facts/applets.all" "$facts/scootie.bins" | sort)
    if [ "$regs" = scootie ]; then
        pass "applets: /usr/bin/scootie is the only regular scootie* file"
    else
        fail "applets: regular files under /usr/bin/scootie*: $(printf '%s\n' "$regs" | tr '\n' ' ')"
    fi

    badlinks=$(awk 'NR == FNR { m[$0] = 1; next }
                    {
                        n = $2
                        if (n ~ /^scootie-/) {
                            a = n; sub(/^scootie-/, "", a)
                            if ((a in m) && !($1 == "l" && $3 == "scootie"))
                                print n " -> " ($3 == "" ? "(not a symlink)" : $3)
                        }
                    }' "$facts/applets.all" "$facts/scootie.bins")
    if [ -z "$badlinks" ]; then
        pass "applets: every /usr/bin/scootie-* is a symlink to scootie"
    else
        fail "applets: /usr/bin/scootie-* entries that are not symlinks to scootie: $(printf '%s\n' "$badlinks" | tr '\n' ' ')"
    fi

    awk '$1 == "l" && $3 == "scootie" { n = $2; sub(/^scootie-/, "", n); print n }' \
        "$facts/scootie.bins" | sort -u > "$facts/applets.have"
    if cmp -s "$facts/applets.want" "$facts/applets.have"; then
        pass "applets: the symlink set equals the $board preset ($(wc -l < "$facts/applets.have" | tr -d ' '))"
    else
        fail "applets: the symlink set differs from the $board preset: $(comm -3 "$facts/applets.want" "$facts/applets.have" | tr '\n' ' ')"
    fi

    # The two boards are disjoint by design: MDB has no UI; DBC ships none of
    # the MDB-only applets. Both failure modes would otherwise only show up as
    # a missing library or a runtime dispatch error on the board.
    if [ "$board" = mdb ]; then
        if grep -qx ui "$facts/applets.have"; then
            fail "applets: mdb carries a scootie-ui symlink"
        else
            pass "applets: mdb has no scootie-ui symlink"
        fi
    else
        expected_applets mdb | sort -u > "$facts/applets.mdb"
        comm -12 "$facts/applets.mdb" "$facts/applets.have" | comm -23 - "$facts/applets.want" \
            > "$facts/applets.mdb-only"
        if [ -s "$facts/applets.mdb-only" ]; then
            fail "applets: dbc carries MDB-only applet symlinks: $(tr '\n' ' ' < "$facts/applets.mdb-only")"
        else
            pass "applets: dbc carries no MDB-only applet symlink"
        fi
    fi

    # The same token rule as the image gate (scootie_applet_links): a
    # `/usr/bin/scootie-<x>` token only counts when <x> is a manifest applet,
    # which is also what exempts the real helper binaries.
    awk '{ for (i = 1; i <= NF; i++)
             if ($i ~ /^squashfs-root\/etc\/(udev\/rules\.d\/[^\/]+\.rules|ppp\/ip-(up|down)\.d\/[^\/]+)$/) {
                 print $i; break
             } }' "$facts/sq.ll" | sort -u > "$facts/ref.files"
    : > "$facts/ref.names"
    while IFS= read -r p; do
        sq_cat "${p#squashfs-root/}" 2>/dev/null |
            grep -o '/usr/bin/scootie-[a-z-]*' | sed 's#^/usr/bin/scootie-##' >> "$facts/ref.names"
    done < "$facts/ref.files"
    sort -u -o "$facts/ref.names" "$facts/ref.names"
    awk 'NR == FNR { m[$0] = 1; next } m[$0]' "$facts/applets.all" "$facts/ref.names" |
        sort -u > "$facts/ref.applets"
    comm -23 "$facts/ref.applets" "$facts/applets.have" > "$facts/ref.missing"
    if [ -s "$facts/ref.missing" ]; then
        fail "applets: referenced applets without a symlink: $(tr '\n' ' ' < "$facts/ref.missing")"
    else
        pass "applets: every applet referenced from udev/ppp has its symlink ($(wc -l < "$facts/ref.files" | tr -d ' ') files)"
    fi

    if [ "$have_bin" -eq 0 ]; then
        skip "applets: binary absent, so the dispatch-table and ELF checks are skipped"
        return
    fi
    mkdir -p "$facts/bin"
    if ! sq_dump usr/bin/scootie "$facts/bin/scootie" || [ ! -s "$facts/bin/scootie" ]; then
        skip "applets: cannot dump /usr/bin/scootie, so the dispatch-table and ELF checks are skipped"
        return
    fi

    # The dispatch table embeds the literal `scootie-<applet>` (the smoke name
    # too); bare names like `ui` would match unrelated data, so they are never
    # searched.
    if command -v strings >/dev/null 2>&1; then
        strings "$facts/bin/scootie" > "$facts/bin/scootie.strings" 2>/dev/null
        miss=
        while IFS= read -r a; do
            grep -qF "scootie-$a" "$facts/bin/scootie.strings" || miss="$miss $a"
        done < "$facts/applets.want"
        if [ -n "$miss" ]; then
            fail "applets: the dispatch table lacks literal scootie-<name> for:$miss"
        else
            pass "applets: the dispatch table embeds every selected applet name"
        fi
    else
        skip "applets: no strings(1), cannot check the dispatch table"
    fi

    if [ "$board" != mdb ]; then
        return
    fi
    # MDB must not link or name the UI stack. Read the ELF's dynamic section;
    # the synthetic fixture is not an ELF, so that half is skipped there.
    is_elf=0
    if [ "$(od -An -tx1 -N4 "$facts/bin/scootie" 2>/dev/null | tr -d ' \n')" = 7f454c46 ]; then
        is_elf=1
    fi
    if [ "$is_elf" -eq 1 ] && command -v readelf >/dev/null 2>&1; then
        needed=$(readelf -d "$facts/bin/scootie" 2>/dev/null |
                 sed -n 's/.*Shared library: \[\([^]]*\)\].*/\1/p')
        hits=
        for lib in libEGL libGLESv2 libdrm libfontconfig libuv libwebp libscootie_map; do
            printf '%s\n' "$needed" | grep -qi "^$lib" && hits="$hits $lib"
        done
        if [ -n "$hits" ]; then
            fail "applets: mdb binary has a UI NEEDED entry:$hits"
        else
            pass "applets: mdb binary has no UI NEEDED entry"
        fi
    else
        skip "applets: dumped binary is not an ELF or readelf is absent; NEEDED not checked"
    fi
    if [ -s "$facts/bin/scootie.strings" ]; then
        if grep -qE 'Slint|maplibre' "$facts/bin/scootie.strings"; then
            fail "applets: mdb binary carries UI strings (Slint/maplibre)"
        else
            pass "applets: mdb binary carries no Slint/maplibre string"
        fi
    else
        skip "applets: strings unavailable; UI strings not checked"
    fi
}

# --------------------------------------------------------------------------
# 3. Boot-contract files.
# --------------------------------------------------------------------------
check_boot_contract() {
    # Mountpoints required by ramdisk /init on the read-only squashfs root.
    missing_mp=
    for mp in /proc /sys /dev /tmp /run /data /var/volatile; do
        sq_dir "$mp" || missing_mp="$missing_mp $mp"
    done
    if [ -n "$missing_mp" ]; then
        fail "boot: required read-only rootfs mountpoints missing:$missing_mp"
    else
        pass "boot: all ramdisk mountpoint directories exist in /os.squashfs"
    fi

    if sq_symlink_to /etc/resolv.conf /run/resolv.conf; then
        pass "boot: /etc/resolv.conf -> /run/resolv.conf"
    else
        fail "boot: /etc/resolv.conf is not a symlink to /run/resolv.conf"
    fi

    # s6-rc compiles `up` as execline; the shell logic is an installed helper.
    if sq_has /etc/s6-rc/source/scootie-bus-ready/up; then
        first=$(sq_cat etc/s6-rc/source/scootie-bus-ready/up | head -n 1)
        case "$first" in
            '#!/usr/bin/execlineb'*) pass "boot: scootie-bus-ready/up is an execline program" ;;
            *) fail "boot: scootie-bus-ready/up is not execline (first line: $first)" ;;
        esac
        sq_exec /etc/s6-rc/source/scootie-bus-ready/up ||
            fail "boot: scootie-bus-ready/up is not executable"
    else
        fail "boot: /etc/s6-rc/source/scootie-bus-ready/up is missing"
    fi
    if sq_exec /usr/bin/scootie-bus-ready; then
        pass "boot: /usr/bin/scootie-bus-ready is executable"
    else
        fail "boot: /usr/bin/scootie-bus-ready is missing or not executable"
    fi

    # The boot payload the slot serves lives inside the slot.
    if grep -q ' ramdisk\.cpio$' "$facts/boot.ls"; then
        size=$(awk '$NF == "ramdisk.cpio" { print $6 }' "$facts/boot.ls")
        if [ "${size:-0}" -gt 0 ] 2>/dev/null; then
            pass "boot: /boot/ramdisk.cpio is in the slot ($size bytes)"
        else
            fail "boot: /boot/ramdisk.cpio is empty"
        fi
    else
        fail "boot: /boot/ramdisk.cpio is missing from the slot"
    fi

    if sq_symlink_to /etc/os-release ../usr/lib/os-release; then
        pass "boot: /etc/os-release -> ../usr/lib/os-release"
    else
        fail "boot: /etc/os-release is not the expected symlink"
    fi
    if sq_cat usr/lib/os-release | grep -q '^VERSION_ID='; then
        pass "boot: /usr/lib/os-release carries VERSION_ID"
    else
        fail "boot: /usr/lib/os-release has no VERSION_ID"
    fi

    sq_has /etc/fw_env.config &&
        pass "boot: /etc/fw_env.config is installed" ||
        fail "boot: /etc/fw_env.config is missing"

    # The nRF DFU stack (`python3 -m nordicsemi` imports protobuf/intelhex/
    # ecdsa/serial); the MDB is the board with the nRF.
    present=
    for d in nordicsemi google/protobuf intelhex ecdsa serial; do
        awk -v d="$d" '$0 ~ (" squashfs-root/usr/lib/python3\\.[0-9]+/site-packages/" d "/__init__\\.py( -> .*)?$") { f=1; exit } END { exit !f }' "$facts/sq.ll" &&
            present="$present $d"
    done
    if [ "$board" = mdb ]; then
        if [ "$(printf '%s\n' $present | grep -c .)" -eq 5 ]; then
            pass "boot: the nRF DFU python stack is installed on mdb"
        else
            fail "boot: nRF DFU python stack incomplete on mdb (have:$present)"
        fi
        sq_has /usr/share/nrf-fw/nrfupdate.py &&
            pass "boot: /usr/share/nrf-fw/nrfupdate.py is installed on mdb" ||
            fail "boot: /usr/share/nrf-fw/nrfupdate.py is missing on mdb"
    else
        if [ -z "${present# }" ]; then
            pass "boot: the nRF DFU python stack is absent on dbc"
        else
            fail "boot: nRF DFU python stack present on dbc:$present"
        fi
    fi
}

# --------------------------------------------------------------------------
# 3b. CA trust store: compromised roots must be absent.
# --------------------------------------------------------------------------
check_ca_certs() {
    ca_paths=$(awk '{ for (i = 1; i <= NF; i++)
                        if ($i ~ /^squashfs-root\/(usr\/share\/ca-certificates|etc\/ssl\/certs)\//) {
                            p = $i; sub("^squashfs-root", "", p)
                            if (tolower(p) ~ /(emsign|emudhra|comodo_aaa_services|aaa_certificate_services)/)
                                print p
                            break
                        } }' "$facts/sq.ll" | sort -u | tr '\n' ' ')
    if [ -n "$ca_paths" ]; then
        fail "ca-certs: compromised CA files/links present: $ca_paths"
    else
        pass "ca-certs: /usr/share/ca-certificates and /etc/ssl/certs have no emSign/eMudhra/Comodo AAA entries"
    fi

    if sq_has /etc/ca-certificates.conf; then
        conf_hits=$(sq_cat etc/ca-certificates.conf |
                    grep -iE '(emSign|eMudhra|Comodo_AAA_Services|AAA_Certificate_Services)' |
                    tr '\n' ' ')
        if [ -n "$conf_hits" ]; then
            fail "ca-certs: /etc/ca-certificates.conf lists compromised roots: $conf_hits"
        else
            pass "ca-certs: /etc/ca-certificates.conf lists no compromised roots"
        fi
    fi

    if ! sq_has /etc/ssl/certs/ca-certificates.crt; then
        fail "ca-certs: /etc/ssl/certs/ca-certificates.crt is missing"
        return
    fi
    if ! sq_dump etc/ssl/certs/ca-certificates.crt "$facts/ca-certificates.crt" ||
       [ ! -s "$facts/ca-certificates.crt" ]; then
        fail "ca-certs: /etc/ssl/certs/ca-certificates.crt is empty or unreadable"
        return
    fi

    ca_bundle_hits=
    if grep -q -- '-----BEGIN CERTIFICATE-----' "$facts/ca-certificates.crt"; then
        if command -v openssl >/dev/null 2>&1; then
            openssl crl2pkcs7 -nocrl -certfile "$facts/ca-certificates.crt" 2>/dev/null |
                openssl pkcs7 -print_certs -noout 2>/dev/null > "$facts/ca-subjects.txt"
            if [ -s "$facts/ca-subjects.txt" ]; then
                ca_bundle_hits=$(grep -iE '(emSign|eMudhra|AAA Certificate Services)' "$facts/ca-subjects.txt" |
                                 sort -u | awk '{ printf "%s%s", (NR > 1 ? "; " : ""), $0 }')
            else
                fail "ca-certs: failed to parse PEM certificates in /etc/ssl/certs/ca-certificates.crt"
                return
            fi
        else
            skip "ca-certs: openssl absent; cannot inspect PEM subjects in /etc/ssl/certs/ca-certificates.crt"
            return
        fi
    else
        ca_bundle_hits=$(grep -iE '(emSign|eMudhra|AAA Certificate Services)' "$facts/ca-certificates.crt" |
                         sort -u | awk '{ printf "%s%s", (NR > 1 ? "; " : ""), $0 }')
    fi

    if [ -n "$ca_bundle_hits" ]; then
        fail "ca-certs: /etc/ssl/certs/ca-certificates.crt contains compromised root(s): $ca_bundle_hits"
    else
        pass "ca-certs: /etc/ssl/certs/ca-certificates.crt contains no emSign/eMudhra/AAA Certificate Services roots"
    fi
}

# --------------------------------------------------------------------------
# 4. The sdimg layout and the slot's squashfs.
# --------------------------------------------------------------------------
check_sdimg() {
    parts=
    if [ -n "$sdimg" ] && [ -f "$sdimg" ] && [ -f "$facts/sfdisk.txt" ]; then
        awk '/: *start=/' "$facts/sfdisk.txt" > "$facts/parts.txt"
        [ -s "$facts/parts.txt" ] && parts=1
    fi
    if [ -z "$parts" ]; then
        skip "sdimg: no sdimg given (--no-sdimg or no artifact)"
    else
        p1=$(awk 'NR==1' "$facts/parts.txt")
        case "$p1" in
            *"size=       65536, type=c"*) pass "sdimg: p1 is the 32 MiB FAT partition" ;;
            *) fail "sdimg: p1 is not the 32 MiB FAT partition ($p1)" ;;
        esac
        p2=$(awk 'NR==2' "$facts/parts.txt")
        p3=$(awk 'NR==3' "$facts/parts.txt")
        p4=$(awk 'NR==4' "$facts/parts.txt")
        for x in "$p2" "$p3"; do
            case "$x" in *"type=83"*) : ;; *) fail "sdimg: p2/p3 is not ext4 (type 83): $x" ;; esac
        done
        s2=$(printf '%s\n' "$p2" | sed -n 's/.*size= *\([0-9]*\).*/\1/p')
        s3=$(printf '%s\n' "$p3" | sed -n 's/.*size= *\([0-9]*\).*/\1/p')
        if [ -n "$s2" ] && [ "$s2" = "$s3" ]; then
            pass "sdimg: p2 and p3 are equal-sized ext4 slots ($s2 sectors each)"
        else
            fail "sdimg: p2/p3 slot sizes differ ($s2 vs $s3)"
        fi
        case "$p4" in
            *"type=83"*) pass "sdimg: p4 is the ext4 data partition" ;;
            *) fail "sdimg: p4 is not the ext4 data partition ($p4)" ;;
        esac
    fi

    if [ -s "$facts/os.stat" ]; then
        bytes=$(sed -n 's/.*Size: *\([0-9]*\).*/\1/p' "$facts/os.stat" | head -n 1)
        [ -n "$bytes" ] && [ "$bytes" -gt 0 ] 2>/dev/null &&
            pass "sdimg: the slot carries /os.squashfs ($((bytes / 1048576)) MiB, $bytes bytes)" ||
            fail "sdimg: the slot's /os.squashfs is empty"
    else
        fail "sdimg: the slot has no /os.squashfs"
    fi
}

# --------------------------------------------------------------------------
# 5. The published OTA assets, when an artifacts dir has them. The publisher's
#    own test asserts the zchunk internals; these are the release-gate rows.
# --------------------------------------------------------------------------
check_ota() {
    if [ -z "$artifacts" ]; then
        skip "ota: no --artifacts dir (published assets not checked)"
        return
    fi
    # build-board publishes per board under artifacts/ota/<board>/, so prefer
    # that tree and fall back to a flat --artifacts dir.
    ota_dir=$artifacts/ota/$board
    [ -d "$ota_dir" ] || ota_dir=$artifacts
    swu=
    for f in "$ota_dir"/scootie-"$board"-*.swu; do
        [ -f "$f" ] || continue
        case $f in *.full.swu) continue ;; esac
        swu=$f
        break
    done
    if [ -z "$swu" ]; then
        skip "ota: no published scootie-$board-*.swu in $ota_dir"
        return
    fi
    stem=${swu%.swu}
    zck=$stem.img.zck
    full=$stem.full.swu
    if [ -s "$zck" ]; then
        pass "ota: published .swu and .img.zck are present"
    else
        fail "ota: incomplete asset set ($(basename "$stem").{swu,img.zck})"
        return
    fi
    if [ ! -e "$full" ]; then
        pass "ota: no .full.swu is published (delta-only)"
    else
        fail "ota: a stale $(basename "$full") is published"
    fi
    if [ "$(head -c 5 "$zck" | od -An -tx1 | tr -d ' \n')" = "005a434b31" ]; then
        pass "ota: the zchunk asset starts with the ZCK1 magic"
    else
        fail "ota: $(basename "$zck") is not a zchunk file"
    fi
    if [ "$(head -c 6 "$swu")" = "070701" ]; then
        pass "ota: the .swu is a newc cpio archive"
    else
        fail "ota: the .swu is not a newc cpio archive"
    fi
    if [ -f "$ota_dir/SHA256SUMS" ] &&
        (cd "$ota_dir" && sha256sum -c --quiet SHA256SUMS >/dev/null 2>&1); then
        pass "ota: SHA256SUMS verifies every published asset"
    else
        fail "ota: SHA256SUMS is missing or does not verify"
        return
    fi
    index=$ota_dir/latest.json
    index_ok=1
    if [ -f "$index" ]; then
        while read -r digest name; do
            grep -q "$digest" "$index" || index_ok=0
            grep -q "$name" "$index" || index_ok=0
        done < "$ota_dir/SHA256SUMS"
    else
        index_ok=0
    fi
    if [ "$index_ok" -eq 1 ]; then
        pass "ota: latest.json carries each asset's sha256 and url"
    else
        fail "ota: latest.json is missing or disagrees with SHA256SUMS"
    fi
}

run_checks() {
    check_s6_rc
    check_binaries
    check_applets
    check_boot_contract
    check_ca_certs
    check_sdimg
    check_ota
}

# --------------------------------------------------------------------------
# Self-test: synthetic facts consumed by the real checks.
# --------------------------------------------------------------------------
fixture_good() {
    FACTS_SYNTHETIC=1
    names="default scootie-bus scootie-bus-ready scootie-version"
    [ "$board" = mdb ] && names="default gpsd scootie-bus scootie-bus-ready scootie-udhcpd scootie-version"
    [ "$board" = dbc ] && names="default scootie-bus scootie-bus-ready scootie-version scootie-drm-holder"
    mkdir -p "$facts/tree/etc/s6-rc/compiled" "$facts/tree/usr/lib" \
             "$facts/tree/usr/share/nrf-fw" "$facts/tree/etc/ssl/certs"
    for n in $names; do mkdir -p "$facts/tree/etc/s6-rc/source/$n"; done
    : > "$facts/sq.ll"
    for n in $names; do
        type=longrun
        [ "$n" = default ] && type=bundle
        [ "$n" = scootie-bus-ready ] && type=oneshot
        [ "$n" = scootie-version ] && type=oneshot
        printf '%s\n' "$type" > "$facts/tree/etc/s6-rc/source/$n/type"
        printf '#!/usr/bin/execlineb -P\n/bin/true\n' > "$facts/tree/etc/s6-rc/source/$n/run"
        {
            echo "-rw-r--r-- root/root 1 2020-01-01 00:00 squashfs-root/etc/s6-rc/source/$n/type"
            echo "-rwxr-xr-x root/root 1 2020-01-01 00:00 squashfs-root/etc/s6-rc/source/$n/run"
        } >> "$facts/sq.ll"
    done
    printf '#!/usr/bin/execlineb -P\n/usr/bin/scootie-bus-ready\n' \
        > "$facts/tree/etc/s6-rc/source/scootie-bus-ready/up"
    echo "-rwxr-xr-x root/root 1 2020-01-01 00:00 squashfs-root/etc/s6-rc/source/scootie-bus-ready/up" >> "$facts/sq.ll"
    printf 'scootie-bus\nscootie-bus-ready\nscootie-version\n' \
        > "$facts/tree/etc/s6-rc/source/default/contents"
    echo "-rw-r--r-- root/root 1 2020-01-01 00:00 squashfs-root/etc/s6-rc/source/default/contents" >> "$facts/sq.ll"

    { printf 's6rc-db: start\n'
      for n in $names; do
          case "$n" in default) continue ;; esac
          printf '%s\000' "$n"
      done
      printf 's6rc-oneshot-runner\000s6rc-fdholder\000\000s6rc-db: end\n'; } \
        > "$facts/tree/etc/s6-rc/compiled/db"
    printf 's6rc-db: start\n' > "$facts/tree/etc/s6-rc/compiled/db.tmp"
    printf 'default\nscootie-bus\nscootie-bus-ready\n' > "$facts/tree/etc/s6-rc/compiled/resolve.cdb"
    printf 'n' > "$facts/tree/etc/s6-rc/compiled/n"
    {
        echo "-rw-r--r-- root/root 1 2020-01-01 00:00 squashfs-root/etc/s6-rc/compiled/db"
        echo "-rw-r--r-- root/root 1 2020-01-01 00:00 squashfs-root/etc/s6-rc/compiled/resolve.cdb"
        echo "-rw-r--r-- root/root 1 2020-01-01 00:00 squashfs-root/etc/s6-rc/compiled/n"
    } >> "$facts/sq.ll"
    rm -f "$facts/tree/etc/s6-rc/compiled/db.tmp"

    for n in $names; do
        case "$n" in default|scootie-bus-ready|scootie-version) continue ;; esac
        echo "-rwxr-xr-x root/root 1 2020-01-01 00:00 squashfs-root/etc/s6-rc/compiled/servicedirs/$n/run" >> "$facts/sq.ll"
    done
    for i in s6rc-fdholder s6rc-oneshot-runner; do
        echo "-rwxr-xr-x root/root 1 2020-01-01 00:00 squashfs-root/etc/s6-rc/compiled/servicedirs/$i/run" >> "$facts/sq.ll"
    done

    for mp in proc sys dev tmp run data var/volatile; do
        echo "drwxr-xr-x root/root 0 2020-01-01 00:00 squashfs-root/$mp" >> "$facts/sq.ll"
    done
    echo "lrwxrwxrwx root/root 16 2020-01-01 00:00 squashfs-root/etc/resolv.conf -> /run/resolv.conf" >> "$facts/sq.ll"
    echo "lrwxrwxrwx root/root 21 2020-01-01 00:00 squashfs-root/etc/os-release -> ../usr/lib/os-release" >> "$facts/sq.ll"
    echo "lrwxrwxrwx root/root 26 2020-01-01 00:00 squashfs-root/etc/fw_env.config -> /data/u-boot/fw_env.config" >> "$facts/sq.ll"
    printf 'VERSION_ID=0.0.0-test\n' > "$facts/tree/usr/lib/os-release"
    mkdir -p "$facts/tree/usr/bin"
    : > "$facts/tree/usr/bin/scootie"
    echo "-rwxr-xr-x root/root 1 2020-01-01 00:00 squashfs-root/usr/bin/scootie" >> "$facts/sq.ll"
    for a in $(expected_applets); do
        echo "lrwxrwxrwx root/root 7 2020-01-01 00:00 squashfs-root/usr/bin/scootie-$a -> scootie" >> "$facts/sq.ll"
        printf 'scootie-%s\n' "$a" >> "$facts/tree/usr/bin/scootie"
    done
    for b in $(expected_helpers); do
        echo "-rwxr-xr-x root/root 1 2020-01-01 00:00 squashfs-root/usr/bin/$b" >> "$facts/sq.ll"
    done
    # A udev rule and a ppp hook that exec an applet both boards ship, so the
    # referenced-applet check runs on real input.
    mkdir -p "$facts/tree/etc/udev/rules.d" "$facts/tree/etc/ppp/ip-up.d" "$facts/tree/etc/ppp/ip-down.d"
    printf 'SUBSYSTEM=="usb", RUN+="/usr/bin/scootie-link --usb0"\n' \
        > "$facts/tree/etc/udev/rules.d/90-scootie-usb0.rules"
    echo "-rw-r--r-- root/root 1 2020-01-01 00:00 squashfs-root/etc/udev/rules.d/90-scootie-usb0.rules" >> "$facts/sq.ll"
    printf '#!/bin/sh\n/usr/bin/scootie-link up\n' > "$facts/tree/etc/ppp/ip-up.d/50-scootie"
    echo "-rwxr-xr-x root/root 1 2020-01-01 00:00 squashfs-root/etc/ppp/ip-up.d/50-scootie" >> "$facts/sq.ll"
    printf '#!/bin/sh\n/usr/bin/scootie-link down\n' > "$facts/tree/etc/ppp/ip-down.d/50-scootie"
    echo "-rwxr-xr-x root/root 1 2020-01-01 00:00 squashfs-root/etc/ppp/ip-down.d/50-scootie" >> "$facts/sq.ll"
    if [ "$board" = mdb ]; then
        echo "lrwxrwxrwx root/root 23 2020-01-01 00:00 squashfs-root/usr/sbin/udhcpd -> /usr/bin/busybox.nosuid" >> "$facts/sq.ll"
        echo "-rwxr-xr-x root/root 1 2020-01-01 00:00 squashfs-root/usr/sbin/ModemManager" >> "$facts/sq.ll"
        echo "drwxr-xr-x root/root 1 2020-01-01 00:00 squashfs-root/usr/lib/ModemManager" >> "$facts/sq.ll"
        for d in nordicsemi google/protobuf intelhex ecdsa serial; do
            echo "-rw-r--r-- root/root 1 2020-01-01 00:00 squashfs-root/usr/lib/python3.14/site-packages/$d/__init__.py" >> "$facts/sq.ll"
        done
        echo "-rw-r--r-- root/root 1 2020-01-01 00:00 squashfs-root/usr/share/nrf-fw/nrfupdate.py" >> "$facts/sq.ll"
    else
        echo "-rwxr-xr-x root/root 1 2020-01-01 00:00 squashfs-root/usr/bin/drm-holder" >> "$facts/sq.ll"
    fi
    echo "-rw-r--r-- root/root 1 2020-01-01 00:00 squashfs-root/usr/share/ca-certificates/mozilla/ISRG_Root_X1.crt" >> "$facts/sq.ll"
    printf 'mozilla/ISRG_Root_X1.crt\n' > "$facts/tree/etc/ca-certificates.conf"
    echo "-rw-r--r-- root/root 1 2020-01-01 00:00 squashfs-root/etc/ca-certificates.conf" >> "$facts/sq.ll"
    if command -v openssl >/dev/null 2>&1; then
        openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
            -keyout /dev/null -subj "/CN=Test Root CA" -days 1 \
            > "$facts/tree/etc/ssl/certs/ca-certificates.crt" 2>/dev/null
    else
        printf 'CN=Test Root CA\n' > "$facts/tree/etc/ssl/certs/ca-certificates.crt"
    fi
    echo "-rw-r--r-- root/root 1 2020-01-01 00:00 squashfs-root/etc/ssl/certs/ca-certificates.crt" >> "$facts/sq.ll"
    printf '     16  100644 (1)      0      0   2867200 2020-01-01 00:00 ramdisk.cpio\n' > "$facts/boot.ls"
    printf 'Inode: 17   Type: regular    Mode:  0644\nSize: 30068736\n' > "$facts/os.stat"
    printf '/dev/x1 : start=       49152, size=       65536, type=c, bootable\n/dev/x2 : start=      114688, size=      524288, type=83\n/dev/x3 : start=      638976, size=      524288, type=83\n/dev/x4 : start=     1163264, size=     1572864, type=83\n' > "$facts/sfdisk.txt"
    echo "-rw-r--r-- root/root 1 2020-01-01 00:00 squashfs-root/os.squashfs" >> "$facts/sq.ll"
}

fixture_bad() {
    # One deliberate violation per check class. The DB is NUL-separated, so the
    # edits go through a newline text form (sed cannot express a NUL).
    db=$facts/tree/etc/s6-rc/compiled/db
    tr '\000' '\n' < "$db" > "$db.t"
    sed -i '/^scootie-bus-ready$/d' "$db.t"                                        # missing
    sed -i '0,/^s6rc-oneshot-runner$/s//scootie-ghost\ns6rc-oneshot-runner/' "$db.t"  # extra
    sed -i '0,/^s6rc-db: start$/s//s6rc-db: start\n\/work\/build\/tmp/' "$db.t"      # leak
    tr '\n' '\000' < "$db.t" > "$db"
    printf 'oneshot\n' > "$facts/tree/etc/s6-rc/source/scootie-bus/type"           # servicedir mismatch
    echo "-rwxr-xr-x root/root 1 2020-01-01 00:00 squashfs-root/usr/bin/NetworkManager" >> "$facts/sq.ll"
    [ "$board" = mdb ] && sed -i '/squashfs-root\/usr\/bin\/scootie-run-limits$/d' "$facts/sq.ll"   # helper missing
    [ "$board" = mdb ] && sed -i '/squashfs-root\/usr\/sbin\/udhcpd/d' "$facts/sq.ll"               # udhcpd missing
    sed -i '/squashfs-root\/usr\/bin\/scootie-broker -> scootie$/d' "$facts/sq.ll"   # missing symlink
    # A regular file where the link belongs, and a link no preset selects.
    sed -i 's|^lrwxrwxrwx\(.*\)squashfs-root/usr/bin/scootie-ecu -> scootie$|-rwxr-xr-x\1squashfs-root/usr/bin/scootie-ecu|' "$facts/sq.ll"
    echo "lrwxrwxrwx root/root 7 2020-01-01 00:00 squashfs-root/usr/bin/scootie-ghost -> scootie" >> "$facts/sq.ll"
    echo "lrwxrwxrwx root/root 7 2020-01-01 00:00 squashfs-root/usr/bin/scootie-ui -> scootie" >> "$facts/sq.ll"   # mdb must not ship ui
    # The dispatch table loses one selected applet's literal name.
    sed -i '/^scootie-alarm$/d' "$facts/tree/usr/bin/scootie"
    # A udev rule execs an applet whose symlink was removed above.
    printf 'SUBSYSTEM=="usb", RUN+="/usr/bin/scootie-broker --usb0"\n' \
        > "$facts/tree/etc/udev/rules.d/99-broken.rules"
    echo "-rw-r--r-- root/root 1 2020-01-01 00:00 squashfs-root/etc/udev/rules.d/99-broken.rules" >> "$facts/sq.ll"
    sed -i '/squashfs-root\/tmp$/d' "$facts/sq.ll"
    sed -i 's|^lrwxrwxrwx\(.*\)squashfs-root/etc/resolv.conf -> /run/resolv.conf$|-rw-r--r--\1squashfs-root/etc/resolv.conf|' "$facts/sq.ll"
    printf '#!/bin/sh\n' > "$facts/tree/etc/s6-rc/source/scootie-bus-ready/up"     # not execline
    sed -i '/ramdisk.cpio/d' "$facts/boot.ls"
    sed -i 's/^VERSION_ID=.*//' "$facts/tree/usr/lib/os-release"
    sed -i '/etc\/fw_env.config/d' "$facts/sq.ll"
    sed -i '/nordicsemi\/__init__.py/d' "$facts/sq.ll"
    : > "$facts/os.stat"
    printf 'default\n' >> "$facts/tree/etc/s6-rc/source/default/contents"
    echo "-rw-r--r-- root/root 1 2020-01-01 00:00 squashfs-root/usr/share/ca-certificates/mozilla/emSign_Root_CA_-_C1.crt" >> "$facts/sq.ll"
    printf 'mozilla/emSign_Root_CA_-_C1.crt\n' >> "$facts/tree/etc/ca-certificates.conf"
    if command -v openssl >/dev/null 2>&1; then
        openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
            -keyout /dev/null -subj "/O=eMudhra Inc/CN=emSign Root CA - C1" -days 1 \
            >> "$facts/tree/etc/ssl/certs/ca-certificates.crt" 2>/dev/null
    else
        printf 'O=eMudhra Inc, CN=emSign Root CA - C1\n' >> "$facts/tree/etc/ssl/certs/ca-certificates.crt"
    fi
    sed -i 's/size=       65536/size=       32768/' "$facts/sfdisk.txt"
}

self_test() {
    work=$(mktemp -d) || die "mktemp failed"
    bad=0

    board=mdb; facts="$work/good"; mkdir -p "$facts"
    fixture_good
    sdimg="$work/good.sdimg"; : > "$sdimg"
    run_checks > "$work/good.out" 2>&1
    if [ "$failed" -ne 0 ]; then
        say "FAIL self-test: the good fixture reported $failed failure(s)"
        grep '^FAIL' "$work/good.out" || true
        bad=1
    else
        say "PASS self-test: the good fixture passes every check ($passed checks)"
    fi

    passed=0; failed=0; skipped=0
    facts="$work/bad"; mkdir -p "$facts"
    fixture_good; fixture_bad
    run_checks > "$work/bad.out" 2>&1
    bad_failed=$failed
    if [ "$bad_failed" -eq 0 ]; then
        say "FAIL self-test: the broken fixture reported no failures"
        bad=1
    fi
    say "   broken fixture: $bad_failed failures (expected >= 25)"

    cat > "$work/want.txt" <<'WANT'
FAIL s6-rc: fragments missing from the compiled DB
FAIL s6-rc: compiled DB has service-shaped names with no fragment
FAIL s6-rc: build-host path leak
FAIL s6-rc: compiled servicedirs differ from the longrun fragments
FAIL s6-rc: the default bundle references itself
FAIL binaries: missing expected
FAIL binaries: MDB /usr/sbin/udhcpd is missing
FAIL binaries: absent-by-design paths are present
FAIL applets: regular files under /usr/bin/scootie*
FAIL applets: /usr/bin/scootie-* entries that are not symlinks to scootie
FAIL applets: the symlink set differs from the mdb preset
FAIL applets: mdb carries a scootie-ui symlink
FAIL applets: referenced applets without a symlink
FAIL applets: the dispatch table lacks literal scootie-<name>
FAIL boot: required read-only rootfs mountpoints missing
FAIL boot: /etc/resolv.conf is not a symlink
FAIL boot: scootie-bus-ready/up is not execline
FAIL boot: /boot/ramdisk.cpio is missing
FAIL boot: /usr/lib/os-release has no VERSION_ID
FAIL boot: /etc/fw_env.config is missing
FAIL boot: nRF DFU python stack incomplete
FAIL ca-certs: compromised CA files/links present
FAIL ca-certs: /etc/ca-certificates.conf lists compromised roots
FAIL ca-certs: /etc/ssl/certs/ca-certificates.crt contains compromised root(s)
FAIL sdimg: p1 is not the 32 MiB FAT partition
FAIL sdimg: the slot has no /os.squashfs
WANT
    while IFS= read -r w; do
        if ! grep -qF "$w" "$work/bad.out"; then
            say "FAIL self-test: the broken fixture did not trip: $w"
            bad=1
        fi
    done < "$work/want.txt"

    # DBC: the good fixture passes; adding a modem link (an MDB-only applet)
    # must fail. This is the negative half of the board split the MDB scenario
    # proves from the other side.
    passed=0; failed=0; skipped=0
    board=dbc; facts="$work/dbc-good"; mkdir -p "$facts"
    fixture_good
    sdimg="$work/dbc-good.sdimg"; : > "$sdimg"
    run_checks > "$work/dbc-good.out" 2>&1
    if [ "$failed" -ne 0 ]; then
        say "FAIL self-test: the dbc good fixture reported $failed failure(s)"
        grep '^FAIL' "$work/dbc-good.out" || true
        bad=1
    else
        say "PASS self-test: the dbc good fixture passes every check ($passed checks)"
    fi

    passed=0; failed=0; skipped=0
    facts="$work/dbc-bad"; mkdir -p "$facts"
    fixture_good
    echo "lrwxrwxrwx root/root 7 2020-01-01 00:00 squashfs-root/usr/bin/scootie-modem -> scootie" >> "$facts/sq.ll"
    echo "-rwxr-xr-x root/root 1 2020-01-01 00:00 squashfs-root/usr/sbin/ModemManager" >> "$facts/sq.ll"
    sed -i '/squashfs-root\/usr\/bin\/drm-holder$/d' "$facts/sq.ll"
    run_checks > "$work/dbc-bad.out" 2>&1
    if grep -qF "dbc carries MDB-only applet symlinks" "$work/dbc-bad.out"; then
        say "PASS self-test: a dbc image with a modem symlink fails the board split"
    else
        say "FAIL self-test: a dbc image with a modem symlink was not rejected"
        bad=1
    fi
    if grep -qF "FAIL binaries: absent-by-design paths are present: /usr/sbin/ModemManager" "$work/dbc-bad.out"; then
        say "PASS self-test: a dbc image with ModemManager fails the absent-by-design check"
    else
        say "FAIL self-test: a dbc image with ModemManager was not rejected"
        bad=1
    fi
    if grep -qF "FAIL binaries: DBC /usr/bin/drm-holder is missing or not executable" "$work/dbc-bad.out"; then
        say "PASS self-test: a dbc image missing /usr/bin/drm-holder is rejected"
    else
        say "FAIL self-test: a dbc image missing /usr/bin/drm-holder was not rejected"
        bad=1
    fi

    [ "$bad" -eq 0 ] || return 1
    say "ok: self-test passed (every check class can both pass and fail)"
}

main() {
    if [ "$self_test" -eq 1 ]; then
        self_test || exit 1
        say "image-audit: self-test passed"
        exit 0
    fi

    [ -n "$board" ] || die "--board mdb|dbc is required (or --self-test)"
    case "$board" in mdb|dbc) ;; *) die "--board must be mdb or dbc" ;; esac

    if [ -n "$artifacts" ]; then
        [ -d "$artifacts" ] || die "artifacts dir not found: $artifacts"
        ext4=$(ls -t "$artifacts"/scootie-"$board"-image-*-"$board"-*.ext4 2>/dev/null | head -n 1)
        [ -n "$ext4" ] || die "no *-$board-*.ext4 in $artifacts"
        if [ "$no_sdimg" -eq 0 ] && [ -z "$sdimg" ]; then
            sdimg=$(ls -t "$artifacts"/scootie-"$board"-image-*-"$board"-*.sdimg 2>/dev/null | head -n 1)
        fi
    fi
    [ -n "$ext4" ] || die "--ext4 FILE or --artifacts DIR is required"
    [ -f "$ext4" ] || die "ext4 artifact not found: $ext4"

    work=$(mktemp -d) || die "mktemp failed"
    facts="$work"
    collect "$ext4"
    say "image-audit: board=$board ext4=$ext4"
    [ -n "$sdimg" ] && say "image-audit: sdimg=$sdimg"
    run_checks
    say "image-audit: $passed passed, $failed failed, $skipped skipped"
    [ "$failed" -eq 0 ] || exit 1
    exit 0
}

main "$@"
