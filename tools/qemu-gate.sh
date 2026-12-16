#!/usr/bin/env bash
# qemu-gate.sh — boot a scootie slot through its initramfs under QEMU and report
# how far userspace gets: a fast pre-flash gate for the A/B slot boot chain.
#
# WHAT THIS COVERS: the userspace half of the boot the board performs — the
# initramfs /init mounts the A/B slot read-only, loop-mounts /os.squashfs,
# mounts the volatile directories, optionally the /data store, moves /proc,/sys,
# /dev and switch_roots; then s6-linux-init starts the supervision tree and the
# default bundle's oneshots (scootie-udev-trigger, scootie-early) and longruns
# (scootie-bus) run. It is the only userspace acceptance test reachable while the
# bench is away.
#
# WHAT IT DOES NOT COVER, and must never be quoted as covering:
#   * hardware, the panel, or peripherals QEMU does not model (modem, NFC, LEDs);
#   * u-boot/mender — kernel+initramfs are loaded directly, so bootcmd, A/B
#     selection and the U-Boot environment are skipped;
#   * the DBC's real SoC: QEMU has no i.MX6DL model. `--dbc` boots the DBC
#     kernel on the closest machine (mcimx6ul-evk); a pass there is evidence
#     about the *shared initramfs/s6 path only*, not about the DBC board.
# The MDB (i.MX6UL) is what mcimx6ul-evk actually models.
#
# READ THE CONSOLE WITH THIS IN MIND: the emulated machine's own device tree is
# used (imx6ul-14x14-evk), because our board DTB cannot find the emulated SD and
# dies at "Waiting for root device". EVK peripherals (panel-simple/mxsfb) in the
# log say nothing about either board. Only the userspace markers are signal.
#
# Runs on the build host, where the images and qemu live:
#   ssh user@build-host 'bash -s -- --mdb' < tools/qemu-gate.sh
#   ssh user@build-host 'bash -s -- --dbc' < tools/qemu-gate.sh
#   bash tools/qemu-gate.sh --data [--probe]                 # real /data path
#   bash tools/qemu-gate.sh --replay <saved console log>     # verdict only
#
# `--data` boots a QEMU-only initrd (a /tmp copy of the board ramdisk with
# SCOOTIE_DATA_PART rewritten to /dev/mmcblk1) and attaches the image's dataimg
# as a second SD drive, so the real persistence path runs. After QEMU exits the
# data image is inspected read-only with debugfs. The shipped ramdisk and every
# product file stay untouched; the rewritten cpio and the image copy are /tmp
# artifacts labelled in the output.
# `--probe` additionally feeds the console at ~300 s (login) / ~330 s (command)
# to ask the guest for the nRF DFU Python imports, scootie-cli and the settings
# file. It is NON-FATAL: its result is reported separately from the boot verdict.
set -uo pipefail

ROOT=${SCOOTIE_ROOT:-$HOME/scootie}
MODE=mdb
TIMEOUT=420
# Maximum allowed "service <name> successfully started" lines for one service.
# s6-rc prints that once per up transition, so >1 is restart churn worth failing.
MAX_STARTS=1
REQUIRED_SERVICES=""
DATA=0          # --data: boot with the image's dataimg as a second SD (/data)
PROBE=0         # --probe: timed in-guest console probe inside the --data run
DATAIMG=""
STORE_OK=1
STORE_TEXT=""
EXT4=""
INITRD=""
ZIMAGE=""
REPLAY=""

while [ $# -gt 0 ]; do
    case "$1" in
    --dbc) MODE=dbc; shift ;;
    --mdb) MODE=mdb; shift ;;
    --ext4) EXT4=$2; shift 2 ;;
    --initrd) INITRD=$2; shift 2 ;;
    --kernel) ZIMAGE=$2; shift 2 ;;
    --timeout) TIMEOUT=$2; shift 2 ;;
    --max-starts) MAX_STARTS=$2; shift 2 ;;
    --data) DATA=1; shift ;;
    --probe) PROBE=1; shift ;;
    --replay) REPLAY=$2; shift 2 ;;
    -h | --help) sed -n '2,36p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *)
        echo "unknown arg: $1" >&2
        exit 2
        ;;
    esac
done
# The console probe needs a longer horizon: login at ~300 s, the command is
# retried from ~320 s, and QEMU's timeout must allow the reply.
if [ "$PROBE" -eq 1 ] && [ "$TIMEOUT" -eq 420 ]; then
    TIMEOUT=480
fi

# The client set. MDB runs the full board service set; a bundle whose oneshot
# barrier fails starts none of them (the defect this clause exists for). DBC
# does not install the MDB-only services, so only the services the DBC image
# actually carries are required there — `scootie-link` is the board-crossing
# client that must come up on both. (QEMU cannot run the DBC's DRM/UI path, so
# scootie-ui is deliberately not required here.)
if [ "$MODE" = dbc ]; then
    # DBC services that must come up from this image; scootie-bus-ready is the
    # readiness barrier itself. The MDB-only clients are not installed here.
    REQUIRED_SERVICES="scootie-bus-ready scootie-netcfg scootie-update scootie-link"
else
    REQUIRED_SERVICES="scootie-bus-ready scootie-battery scootie-vehicle scootie-ecu scootie-motion
        scootie-keycard scootie-modem scootie-telemetry scootie-alarm scootie-pm
        scootie-bluetooth scootie-update scootie-link"
fi

# ---------------------------------------------------------------- verdict ----
# Every clause is a here-string, not `printf | grep`: with `set -o pipefail`,
# `grep -q` exits at the first match, the writer takes SIGPIPE on the unread
# tail, and the pipeline status becomes 141 even though the pattern matched — a
# gate bug that only appears once the console is longer than the pipe buffer.
#
# PASS requires all of the following, in order of the defect each excludes:
#   * the initramfs markers (/init entered, slot mounted, switch_root hand-over);
#   * s6-rc's own "successfully started" for the two hardware-independent
#     oneshots (scootie-udev-trigger, scootie-early). Their *starting* line is not
#     evidence: a broken oneshot runner prints it too;
#   * the broker longrun started (scootie-bus), which is also what proves the
#     broker came up with defaults when /data is absent;
#   * every client service in $REQUIRED_SERVICES started — the class of defect
#     where a failed oneshot barrier leaves the bundle "up" but no client runs;
#   * no service started more than $MAX_STARTS times (restart churn);
#   * the run-image panic, a kernel panic, `s6-rc exited 1`, the default
#     runlevel failing, `s6-rc-oneshot-run: fatal`, the build-host-path oneshot
#     leak and a failed mandatory oneshot are *absent*.
# /data is optional in QEMU: there is no separate data partition, so /init's
# bounded wait ends with "booting without the persistence store". That is
# SKIP, not FAIL — but the broker must still start.
verdict() {
    local data_note=""
    if [ "$DATA" -eq 1 ]; then
        if grep -q 'the persistence store is up' <<<"$OUT" \
            && ! grep -q 'never became mountable' <<<"$OUT"; then
            data_note="PASS /data: persistence store mounted from the dataimg (QEMU-only /dev/mmcblk1). $STORE_TEXT"
        else
            data_note="FAIL /data: the persistence store did not mount (see the console)."
        fi
    elif grep -q 'booting without the persistence store' <<<"$OUT" \
        || ! grep -q 'the persistence store is up' <<<"$OUT"; then
        data_note="SKIP /data: no separate data partition in QEMU — expected; broker must use defaults."
    else
        data_note="PASS /data: persistence store mounted."
    fi

    local missing="" churn="" svc n
    for svc in $REQUIRED_SERVICES; do
        grep -q "s6-rc: info: service $svc successfully started" <<<"$OUT" \
            || missing="$missing $svc"
    done
    for svc in $(grep -o 'service [A-Za-z0-9_-]* successfully started' <<<"$OUT" \
        | awk '{print $2}' | sort -u); do
        n=$(grep -c "s6-rc: info: service $svc successfully started" <<<"$OUT")
        [ "$n" -gt "$MAX_STARTS" ] && churn="$churn $svc($n)"
    done

    if grep -q 'unable to copy .*run-image' <<<"$OUT"; then
        echo "VERDICT: FAIL — PID 1 reached, but s6-linux-init has no run-image."
    elif grep -qi 'kernel panic' <<<"$OUT"; then
        echo "VERDICT: FAIL — kernel panic (see the log)."
    elif grep -q 's6-rc exited 1' <<<"$OUT"; then
        echo "VERDICT: FAIL — s6-rc exited 1 (the runlevel/bundle failed)."
    elif grep -q "the 'default' runlevel did not come up" <<<"$OUT"; then
        echo "VERDICT: FAIL — the 'default' runlevel did not come up."
    elif grep -q 's6-rc-oneshot-run: fatal' <<<"$OUT"; then
        echo "VERDICT: FAIL — s6-rc-oneshot-run: fatal (the oneshot runner failed)."
    elif [ "$DATA" -eq 1 ] && grep -q 'data-store-unwritable' <<<"$OUT"; then
        echo "VERDICT: FAIL — the persistence store mounted but the broker still reports"
        echo "         system/data-store-unwritable."
    elif [ "$DATA" -eq 1 ] && ! grep -q 'the persistence store is up' <<<"$OUT"; then
        echo "VERDICT: FAIL — --data: /init never brought the persistence store up."
    elif [ "$DATA" -eq 1 ] && [ "$STORE_OK" -ne 1 ]; then
        echo "VERDICT: FAIL — --data: the guest did not write the data image (store check failed)."
    elif grep -q 'unable to spawn .*s6-rc-oneshot-run' <<<"$OUT" \
        || grep -q 's6-rc-native' <<<"$OUT" \
        || grep -q '/work/build-' <<<"$OUT"; then
        echo "VERDICT: FAIL — the compiled s6-rc database leaks a build-host path"
        echo "         (the oneshot runner cannot be spawned on the board)."
    elif grep -qE 'unable to start service (scootie-udev-trigger|scootie-early)\b' <<<"$OUT"; then
        echo "VERDICT: FAIL — a mandatory oneshot of the default bundle did not start."
    elif grep -q 'Waiting for root device' <<<"$OUT"; then
        echo "VERDICT: INCONCLUSIVE — the emulated machine never found the root device."
        echo "         (QEMU wiring/DTB issue, not an image verdict.)"
    elif ! grep -q 'scootie: /init entered' <<<"$OUT"; then
        echo "VERDICT: FAIL — the initramfs /init never started (no '/init entered' marker)."
        echo "         Check -initrd and the ramdisk image for this board."
    elif ! grep -q 'the OS slot is mounted' <<<"$OUT"; then
        echo "VERDICT: FAIL — /init started but could not mount the OS slot."
    elif ! grep -q 'handing over to switch_root' <<<"$OUT"; then
        echo "VERDICT: FAIL — /init never reached switch_root."
    elif ! grep -q 's6-rc: info: service scootie-udev-trigger successfully started' <<<"$OUT" \
        || ! grep -q 's6-rc: info: service scootie-early successfully started' <<<"$OUT"; then
        echo "VERDICT: FAIL — the default bundle's oneshots did not both complete."
    elif ! grep -q 's6-rc: info: service scootie-bus successfully started' <<<"$OUT"; then
        echo "VERDICT: FAIL — the broker longrun (scootie-bus) did not start."
        echo "         $data_note"
    elif [ -n "$missing" ]; then
        echo "VERDICT: FAIL — the bundle is up but these client services did not start:"
        echo "        $missing"
        echo "         $data_note"
    elif [ -n "$churn" ]; then
        echo "VERDICT: FAIL — restart churn (>${MAX_STARTS} successful starts):$churn"
    else
        echo "VERDICT: PASS (userspace) — initramfs mounted the slot and switch_roots;"
        echo "         s6-linux-init started the bundle, the mandatory oneshots completed,"
        echo "         scootie-bus and all clients started ($(printf '%s\n' $REQUIRED_SERVICES | paste -sd, -)). $data_note"
        echo "         Still nothing about hardware, the panel, u-boot or Mender."
    fi
}

# --replay: verdict over a saved console; no image/kernel/QEMU needed.
if [ -n "$REPLAY" ]; then
    OUT=$(cat "$REPLAY") || exit 1
    echo "replaying console: $REPLAY"
    V=$(verdict)
    printf '%s\n' "$V"
    case "$V" in "VERDICT: FAIL"*) exit 1 ;; *) exit 0 ;; esac
fi

# ------------------------------------------------------------- artifacts -----
cd "$ROOT" || {
    echo "FAIL: build root $ROOT does not exist" >&2
    exit 1
}

abspath() { case "$1" in /*) printf '%s' "$1" ;; *) printf '%s/%s' "$ROOT" "$1" ;; esac; }

newest() { # glob -> newest stamped match (prefer the -YYYYmmddHHMMSS form)
    local stamped
    stamped=$(ls -1t $1 2>/dev/null | grep -E -- '-[0-9]{14}\.[a-z0-9]+$' | head -1)
    [ -n "$stamped" ] || stamped=$(ls -1t $1 2>/dev/null | head -1)
    printf '%s' "$stamped"
}

if [ "$MODE" = dbc ]; then
    DDIR=build-dbc/tmp/deploy/images/scootie-dbc
    KSRC=$(ls -d build-dbc/tmp/work-shared/*/kernel-source 2>/dev/null | head -1)
else
    DDIR=build-mdb/tmp/deploy/images/scootie-mdb
    KSRC=$(ls -d build-mdb/tmp/work-shared/*/kernel-source 2>/dev/null | head -1)
fi

[ -n "$EXT4" ] || EXT4=$(newest "$DDIR/scootie-$MODE-image-scootie-$MODE-*.ext4")
[ -n "$ZIMAGE" ] || ZIMAGE=$(newest "$DDIR/zImage--*")
[ -n "$INITRD" ] || INITRD=$(newest "$DDIR/scootie-ramdisk-image-scootie-$MODE-*.cpio")
[ -n "$EXT4" ] && [ -n "$ZIMAGE" ] && [ -n "$INITRD" ] || {
    echo "FAIL: missing artifact for --$MODE (ext4='$EXT4' kernel='$ZIMAGE' ramdisk='$INITRD')" >&2
    exit 1
}
if [ "$DATA" -eq 1 ]; then
    [ -n "$DATAIMG" ] || DATAIMG=$(newest "$DDIR/scootie-$MODE-image-scootie-$MODE-*.dataimg")
    [ -n "$DATAIMG" ] || { echo "FAIL: --data needs a dataimg artifact in $DDIR" >&2; exit 1; }
fi

# The emulated machine needs its *own* device tree; a board DTB describes
# regulators/SD wiring the machine lacks and stalls at "Waiting for root device".
# dtc alone fails on the .dts (it includes .dtsi), so preprocess first.
DTB=/tmp/evk-mcimx6ul.dtb
if [ ! -f "$DTB" ]; then
    D=$KSRC/arch/arm/boot/dts/nxp/imx
    cpp -nostdinc -undef -D__DTS__ -x assembler-with-cpp \
        -I "$D" -I "$KSRC/include" "$D/imx6ul-14x14-evk.dts" -o /tmp/evk.dts.pre || exit 1
    dtc -I dts -O dtb /tmp/evk.dts.pre -o "$DTB" || exit 1
fi

# QEMU wants an SD image whose size is a power of two; copy the slot aside and
# pad it (never resize the deploy-tree artifact).
IMG=/tmp/qemu-gate-$MODE-$(basename "$EXT4" .ext4).img
[ -f "$IMG" ] || { cp --sparse=always "$EXT4" "$IMG" && truncate -s 1G "$IMG"; }

# --data: QEMU-only initrd. Copy the board ramdisk, extract, rewrite the one
# per-board fact (SCOOTIE_DATA_PART) to the whole second SD, repack as newc.
# The shipped ramdisk is never modified.
DATA_RAMDISK=""
DATA_IMG=""
if [ "$DATA" -eq 1 ]; then
    DATA_RAMDISK=/tmp/qemu-gate-$MODE-data-$(basename "$INITRD")
    RDIR=/tmp/qemu-gate-ramdisk-$MODE
    rm -rf "$RDIR"
    mkdir -p "$RDIR"
    (cd "$RDIR" && cpio -idm --quiet <"$(abspath "$INITRD")") || { echo "FAIL: extract $INITRD" >&2; exit 1; }
    [ -f "$RDIR/ramdisk.conf" ] || { echo "FAIL: $INITRD has no ramdisk.conf" >&2; exit 1; }
    sed -i 's|^SCOOTIE_DATA_PART=.*|SCOOTIE_DATA_PART="/dev/mmcblk1"|' "$RDIR/ramdisk.conf"
    (cd "$RDIR" && find . -print | cpio -o -H newc --quiet) >"$DATA_RAMDISK" || {
        echo "FAIL: repack $DATA_RAMDISK" >&2; exit 1;
    }
    DATA_IMG=/tmp/qemu-gate-$MODE-data-$(basename "$DATAIMG")
    # QEMU requires an SD image size that is a power of two; the 768 MiB
    # dataimg is grown in the /tmp copy only (ext4 keeps its own size in the
    # superblock, so the tail is simply unused).
    [ -f "$DATA_IMG" ] || cp --sparse=always "$DATAIMG" "$DATA_IMG"
    truncate -s 1G "$DATA_IMG"
    INITRD=$DATA_RAMDISK
fi

LOG=/tmp/qemu-gate-$MODE-$(date +%Y%m%d-%H%M%S).log
echo "mode:    $MODE$([ "$DATA" -eq 1 ] && echo ' (with real /data)')"
echo "ext4:    $EXT4"
echo "kernel:  $ZIMAGE"
echo "initrd:  $INITRD$([ "$DATA" -eq 1 ] && echo " (QEMU-ONLY rewrite: SCOOTIE_DATA_PART=/dev/mmcblk1)")"
[ "$DATA" -eq 1 ] && echo "dataimg: $DATAIMG (copied read/write to $DATA_IMG)"
echo "machine: mcimx6ul-evk (QEMU$( [ "$MODE" = dbc ] && echo '; DBC SoC is not modelled, shared-path evidence only' ))"
echo "log:     $LOG"

PROBE_CMD='echo PROBE-BEGIN; python3 -c "import nordicsemi, google.protobuf; print('"'"'DFU-IMPORT-OK'"'"')" 2>&1; echo DFU-IMPORT-RC=$?; scootie-cli get vehicle 2>&1 | head -3; echo VEHICLE-RC=$?; scootie-cli settings set scooter.auto-standby-seconds 450 2>&1; echo SETTINGS-RC=$?; ls -l /data/settings.toml 2>&1; echo PROBE-END'
probe_feed() {
    # Login at ~300 s; retry the command as the shell settles. Repeating it is
    # harmless: the markers are idempotent and the first accepted line answers.
    sleep 300
    printf 'root\n'
    sleep 20
    for _attempt in 1 2 3 4; do
        printf '%s\n' "$PROBE_CMD"
        sleep 20
    done
}
run_boot() {
    # stdin is explicit: with --probe it is the timed login/command feed; without
    # it /dev/null. (`bash -s` reads the script from stdin when run over ssh, and
    # qemu -nographic reads the serial console from stdin — losing the script.)
    local drives=(-drive "file=$IMG,format=raw,if=sd")
    [ "$DATA" -eq 1 ] && drives+=(-drive "file=$DATA_IMG,format=raw,if=sd")
    if [ "$PROBE" -eq 1 ]; then
        probe_feed | timeout "$TIMEOUT" qemu-system-arm -M mcimx6ul-evk -m 512 \
            -kernel "$ZIMAGE" -dtb "$DTB" -initrd "$INITRD" "${drives[@]}" \
            -append "console=ttymxc0,115200 root=$1 rw rootwait loglevel=7" \
            -nographic -no-reboot 2>&1
    else
        timeout "$TIMEOUT" qemu-system-arm -M mcimx6ul-evk -m 512 \
            -kernel "$ZIMAGE" -dtb "$DTB" -initrd "$INITRD" "${drives[@]}" \
            -append "console=ttymxc0,115200 root=$1 rw rootwait loglevel=7" \
            -nographic -no-reboot </dev/null 2>&1
    fi
}

OUT=$(run_boot /dev/mmcblk0)
rc=$?
case "$OUT" in
*"Waiting for root device"*)
    OUT="$OUT
--- retry: /dev/mmcblk1 ---
$(run_boot /dev/mmcblk1)"
    ;;
esac
printf '%s\n' "$OUT" | tee "$LOG" >/dev/null

# --data: inspect the guest-modified image read-only with debugfs.
if [ "$DATA" -eq 1 ]; then
    echo
    echo "--- /data store after the boot (debugfs, read-only) ---"
    STORE_LIST=$(debugfs -R "ls -l /" "$DATA_IMG" 2>&1)
    printf '%s\n' "$STORE_LIST" | head -25
    store_ok=0
    if printf '%s\n' "$STORE_LIST" | grep -q 'settings.toml'; then
        store_ok=1
        STORE_TEXT="settings.toml present on the store."
    elif printf '%s\n' "$STORE_LIST" | grep -qE '(^| )scootie( |$)'; then
        store_ok=1
        STORE_TEXT="/scootie present on the store (written by scootie-early on the mounted /data)."
    fi
    if [ "$store_ok" -eq 1 ]; then
        [ -n "$(printf '%s\n' "$STORE_LIST" | grep 'settings.toml')" ] && {
            echo "--- /settings.toml ---"
            debugfs -R "cat /settings.toml" "$DATA_IMG" 2>/dev/null | head -25
        }
        STORE_OK=1
        echo "STORE-CHECK: PASS — $STORE_TEXT"
    else
        STORE_OK=0
        STORE_TEXT="store check failed: no settings.toml and no guest-created /scootie."
        echo "STORE-CHECK: FAIL — $STORE_TEXT"
    fi
fi

# --probe: report the in-guest markers separately; never fatal.
if [ "$PROBE" -eq 1 ]; then
    echo
    echo "--- console probe (non-fatal) ---"
    if grep -q 'PROBE-END' <<<"$OUT"; then
        grep -E 'PROBE-BEGIN|DFU-IMPORT-OK|DFU-IMPORT-RC=|VEHICLE-RC=|SETTINGS-RC=|settings.toml|PROBE-END' <<<"$OUT" | tail -16
        echo "PROBE-STATUS: OBSERVED"
    else
        echo "PROBE-STATUS: NOT-OBSERVED (console login/command timing was missed; boot verdict is unaffected)"
    fi
fi

echo
V=$(verdict)
printf '%s\n' "$V"
echo
echo "--- markers ---"
printf '%s\n' "$OUT" | grep -E "scootie: /init entered|the OS slot is mounted|handing over to switch_root|booting without the persistence store|the persistence store is up|s6-rc: info: service (scootie-udev-trigger|scootie-early|scootie-bus) successfully started|unable to copy .*run-image|kernel panic" | head -20
echo
echo "--- required services (starts) ---"
for svc in $REQUIRED_SERVICES; do
    n=$(grep -c "s6-rc: info: service $svc successfully started" <<<"$OUT")
    printf '  %-16s %s\n' "$svc" "$n"
done
echo
echo "--- last 20 lines ---"
printf '%s\n' "$OUT" | tail -20
[ "$rc" -eq 124 ] && echo "(qemu timed out after ${TIMEOUT}s; verdict is over the truncated console)"
case "$V" in "VERDICT: FAIL"*) exit 1 ;; *) exit 0 ;; esac
