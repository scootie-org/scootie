SUMMARY = "scootie supervisor — s6-linux-init run-image + the compiled s6-rc service set"
DESCRIPTION = "s6-linux-init as PID 1, the s6-rc service database compiled at \
image build time from every installed service fragment (scootie-s6-rc.inc), \
and the shared early-boot helpers including hostname setup and automatic \
data-partition expansion (scootie-grow-data)."
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

inherit update-alternatives

# BusyBox ships a `reboot` applet that signals PID 1; s6-linux-init's PID 1
# listens on the shutdown fifo instead, so the applet does nothing. Point the
# standard commands at the generated s6-linux-init wrappers. Priority 100 beats
# BusyBox's 50.
ALTERNATIVE:${PN} += "reboot poweroff halt shutdown telinit"
ALTERNATIVE_LINK_NAME[reboot] = "${base_sbindir}/reboot"
ALTERNATIVE_TARGET[reboot] = "${sysconfdir}/s6-linux-init/current/bin/reboot"
ALTERNATIVE_PRIORITY[reboot] = "100"
ALTERNATIVE_LINK_NAME[poweroff] = "${base_sbindir}/poweroff"
ALTERNATIVE_TARGET[poweroff] = "${sysconfdir}/s6-linux-init/current/bin/poweroff"
ALTERNATIVE_PRIORITY[poweroff] = "100"
ALTERNATIVE_LINK_NAME[halt] = "${base_sbindir}/halt"
ALTERNATIVE_TARGET[halt] = "${sysconfdir}/s6-linux-init/current/bin/halt"
ALTERNATIVE_PRIORITY[halt] = "100"
ALTERNATIVE_LINK_NAME[shutdown] = "${base_sbindir}/shutdown"
ALTERNATIVE_TARGET[shutdown] = "${sysconfdir}/s6-linux-init/current/bin/shutdown"
ALTERNATIVE_PRIORITY[shutdown] = "100"
ALTERNATIVE_LINK_NAME[telinit] = "${base_sbindir}/telinit"
ALTERNATIVE_TARGET[telinit] = "${sysconfdir}/s6-linux-init/current/bin/telinit"
ALTERNATIVE_PRIORITY[telinit] = "100"

SRC_URI = " \
    file://s6-rc \
    file://s6-linux-init \
    file://bin \
    file://scootie-hwclock.default \
    file://udhcpd-usb0.conf \
"

S = "${UNPACKDIR}"

# No host tool and no compile step: the database this package's fragments feed
# is compiled at image build time, where all fragments exist (see
# recipes-core/images/scootie-s6-rc.inc). A compile here saw only this recipe's
# seven fragments and died as soon as the shared `default` bundle named a
# service from another recipe ("undefined service name scootie-netcfg"); and this
# recipe's own fragments are not self-contained either (they depend on
# scootie-netcfg from scootie-link), so there is no per-recipe subset to gate on.
do_compile[noexec] = "1"

# The s6-linux-init basedir is generated here by the real maker (below), so the
# basedir can never drift from the binary version that will read it. The native
# build is the same 1.2.0.2 pinned by the recipe and configured with the
# target's absolute paths (see s6-linux-init_1.2.0.2.bb), so the scripts it
# writes name /usr/bin, exactly as the target build's maker would.
DEPENDS += "s6-linux-init-native"

RDEPENDS:${PN} = "s6 s6-rc s6-linux-init execline skalibs busybox iproute2 util-linux-taskset \
    util-linux-sfdisk util-linux-resizepart e2fsprogs-resize2fs"

# Not allarch: the network role file is baked per board.

do_install() {
    # The source database: the reviewable contract, and the input the
    # image-time compile reads. This recipe ships the shared `default` bundle
    # (whose contents the image generates) and the supervisor's own
    # services; every other service recipe ships its own fragment into the same
    # directory.
    install -d ${D}${sysconfdir}/s6-rc/source
    cp -a ${S}/s6-rc/source/. ${D}${sysconfdir}/s6-rc/source/
    # The s6-linux-init basedir: the run-image, the stage-1 script, the scripts
    # and the initial environment, written by s6-linux-init-maker itself — the
    # same 1.2.0.2 the image's binary is. Hand-writing it is what broke the boot:
    # the basedir this recipe used to install had **no run-image at all**, and its
    # bin/init was a bare symlink to the binary instead of the maker's stage-1
    # script, so PID 1 died inside s6-linux-init before rc.init — before anything
    # could report it — and the kernel panicked, on both rootfs forms.
    #
    # Generating it here from the version the binary is built from is what keeps
    # the two coupled: a version bump moves the maker, the binary and the basedir
    # together. The maker only writes scripts and directories, so the output is
    # reproducible.
    #
    # `-f ${WORKDIR}/skel` is this tree's own rc.init/runlevel/rc.shutdown: the
    # maker copies the skeleton verbatim into <basedir>/scripts, it does not
    # generate those four. `-e PATH=...` is the initial environment — the same
    # value the hand-written env/PATH carried, byte for byte, now written by the
    # maker (`-e`, not `-p`: the documented way to put a variable in the *global*
    # environment, which is what the envdir is). The hand-written env/S6_LOGDIR is
    # gone with it: nothing reads it, and a variable naming a directory no logger
    # uses is worse than no variable.
    #
    # `-1` also copies the catch-all logger's lines to /dev/console. The ring is
    # retrieved over ssh, but a boot that fails before the ssh service starts
    # would otherwise be silent exactly where the failure that replaced today's
    # panic is read.
    #
    # NOT passed: `-d /dev`. Both rootfs forms already have a devtmpfs on /dev
    # before stage 1 — the ramdisk /init mounts it and moves it into the real
    # root, and the eMMC kernel mounts it itself (CONFIG_DEVTMPFS_MOUNT=y is acted
    # on in prepare_namespace(), which an initramfs boot never reaches, and this
    # boot has no initramfs) — and the kernel refuses a second devtmpfs mount with
    # EBUSY. s6-linux-init treats that as fatal ("mount a devtmpfs on /dev", exit
    # 111), so `-d /dev` would kill PID 1 on both boards. Measured, not assumed:
    # the `new-ddev` case in the harness.
    rm -rf ${WORKDIR}/skel ${D}${sysconfdir}/s6-linux-init/current
    install -d ${WORKDIR}/skel ${D}${sysconfdir}/s6-linux-init
    install -m 0755 ${S}/s6-linux-init/skel/rc.init \
                    ${S}/s6-linux-init/skel/runlevel \
                    ${S}/s6-linux-init/skel/rc.shutdown \
                    ${S}/s6-linux-init/skel/rc.shutdown.final ${WORKDIR}/skel/
    s6-linux-init-maker \
        -c ${sysconfdir}/s6-linux-init/current \
        -e PATH=/usr/bin:/usr/sbin:/bin:/sbin \
        -m 0022 \
        -1 \
        -f ${WORKDIR}/skel \
        ${D}${sysconfdir}/s6-linux-init/current

    # The catch-all logger's ring (§7.3). The maker writes
    # `s6-log -bpd3 -- 1 t /run/uncaught-logs`; a logdir with no expiry does not
    # grow forever (s6-log rotates on size and deletes the oldest by default), but
    # the defaults are implicit and tiny, so the ring is sized here explicitly:
    # rotate at 1 MiB, keep 3 archives, so it cannot exceed ~4 MiB. It lives on
    # the /run tmpfs, so it is also reclaimed at reboot.
    #
    # Why /run and not a store-backed path: the catch-all logger is in the
    # run-image, so s6-svscan starts it *before* rc.init — before scootie-early
    # mounts the persistence store on the eMMC form. s6-log creates the last
    # path component of its logdir, so a store-backed catch-all would create
    # that directory on the eMMC rootfs and then keep writing into it, hidden,
    # once the store is mounted over it. The per-service rings are on the /run
    # tmpfs too; the catch-all has to be up immediately because stage 1 points
    # the whole supervision tree at the logger's fifo.
    logrun=${D}${sysconfdir}/s6-linux-init/current/run-image/service/s6-svscan-log/run
    sed -i -E '/^s6-log / s#( +[^ ]+)$# s1048576 n3\1#' "${logrun}"
    grep -qE '^s6-log .* s1048576 n3 /run/uncaught-logs$' "${logrun}" \
        || bbfatal "the maker's catch-all logger script did not carry the expected logdir: ${logrun}"

    # The basedir carries fifos and directories with specific modes, so the maker
    # wrote it into ${D} and nothing re-creates it by hand. Its files are owned by
    # the build user, like the `cp -a` of the source database above — the target
    # password database has no entry for that uid, and do_package's ownership walk
    # dies with `getpwuid(): uid not found`. Everything installed here belongs to
    # root.
    chown -R root:root ${D}

    # The cross-board bus bridge: the board that owns the state
    # listens, the other dials in over the usb0 link. Baked per board here, like
    # the netcfg role below — the board is the one fact that differs. Port 7379 is
    # chosen for Scootie (only the transport link is fixed, not the
    # port). On DBC, dbc-standalone.sh run-broker passes --bridge-connect
    # 192.168.7.1:7379 by default (or runs standalone bench mode when armed).
    case "${MACHINE}" in
        *-dbc*)
            install -d ${D}${bindir}
            install -m 0755 ${S}/bin/dbc-standalone.sh ${D}${bindir}/
            sed -i 's#/usr/bin/scootie-broker .*#/usr/bin/dbc-standalone.sh run-broker#' \
                ${D}${sysconfdir}/s6-rc/source/scootie-bus/run
            ;;
        *)
            sed -i 's#--settings-file /data/settings.toml#--settings-file /data/settings.toml --bridge-listen 192.168.7.1:7379#' \
                ${D}${sysconfdir}/s6-rc/source/scootie-bus/run
            # On the MDB, `scootie-early` assigns 192.168.7.1/32 to `lo` and
            # preloads `imx_pwm_led`/`g_ether`, so the broker and core
            # vehicle/keycard/BLE services can start immediately in parallel
            # with `scootie-udev-trigger` and `scootie-netcfg` (~3 s faster
            # cold boot). Network-bound services (`scootie-ecu`, `scootie-link`,
            # `scootie-modem`, `scootie-uplink`, `scootie-ssh`) declare
            # `scootie-netcfg` directly. DBC keeps `scootie-netcfg` on
            # `scootie-bus` for LNK-04 (usb0 up before bridge-connect + UI).
            sed -i '/^scootie-netcfg$/d' \
                ${D}${sysconfdir}/s6-rc/source/scootie-bus/dependencies
            ;;
    esac
    # The run/up/finish scripts must be executable: the database carries that
    # bit and s6-supervise will not run a non-executable script. Set it
    # explicitly rather than trusting the fetcher to have preserved it. (The
    # image-time compile repeats this over the *union* of fragments, because a
    # recipe only ever sees its own.)
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/*/run \
               ${D}${sysconfdir}/s6-rc/source/*/up \
               ${D}${sysconfdir}/s6-rc/source/*/finish 2>/dev/null || true

    # The kernel's default init path. usrmerge rewrites /sbin at rootfs time.
    install -d ${D}${base_sbindir}
    ln -s ${sysconfdir}/s6-linux-init/current/bin/init ${D}${base_sbindir}/init

    # Shared run helpers: limits wrapper, early mount, network step, clock
    # stamp, data-partition growth (`scootie-grow-data`, called by
    # `scootie-early`), and the shared s6
    # `finish` every bare longrun execs so its restart is paced (P0-7), and the
    # bus readiness probe. The probe is a shell script *installed here* because
    # an s6-rc `up` fragment is compiled as execline; the fragment is a
    # two-line wrapper around this file.
    install -d ${D}${bindir}
    install -m 0755 ${S}/bin/scootie-run-limits \
                    ${S}/bin/scootie-early \
                    ${S}/bin/scootie-hwclock \
                    ${S}/bin/scootie-grow-data \
                    ${S}/bin/scootie-restart-delay \
                    ${S}/bin/scootie-bus-ready \
        ${D}${bindir}/

    # /run is the initial tmpfs the init mounts; the images create the empty
    # mountpoint directory (scootie-volatile-paths.inc), not this package.

    # Per-board role for the network step. The board is the one fact that
    # differs, so it is baked here rather than configured at runtime.
    install -d ${D}${sysconfdir}/scootie
    case "${MACHINE}" in
        *-dbc*) role=dbc ;;
        *)      role=mdb ;;
    esac
    echo "SCOOTIE_ROLE=${role}" > ${D}${sysconfdir}/scootie/netcfg

    install -d ${D}${sysconfdir}/default
    install -m 0644 ${S}/scootie-hwclock.default ${D}${sysconfdir}/default/scootie-hwclock

    # The data partition device, baked per board exactly as the ramdisk build
    # bakes it into /ramdisk.conf: it is the one fact scootie-grow-data cannot
    # discover for itself before the store is mounted.
    echo "SCOOTIE_DATA_PART=\"${MENDER_DATA_PART}\"" > ${D}${sysconfdir}/default/scootie-grow-data

    install -m 0644 ${S}/udhcpd-usb0.conf ${D}${sysconfdir}/udhcpd-usb0.conf
}

FILES:${PN} = " \
    ${base_sbindir}/init \
    ${sysconfdir}/s6-rc \
    ${sysconfdir}/s6-linux-init \
    ${sysconfdir}/scootie \
    ${sysconfdir}/default/scootie-hwclock \
    ${sysconfdir}/default/scootie-grow-data \
    ${sysconfdir}/udhcpd-usb0.conf \
    ${bindir}/scootie-run-limits \
    ${bindir}/scootie-early \
    ${bindir}/scootie-hwclock \
    ${bindir}/scootie-grow-data \
    ${bindir}/scootie-restart-delay \
    ${bindir}/scootie-bus-ready \
    ${bindir}/dbc-standalone.sh \
"
