SUMMARY = "scootie supervisor — s6-linux-init run-image + the compiled s6-rc service set"
DESCRIPTION = "s6-linux-init as PID 1, the s6-rc service database compiled at \
image build time from every installed service fragment (scootie-s6-rc.inc), \
and the shared early-boot helpers including hostname setup and automatic \
data-partition expansion (scootie-grow-data)."
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

inherit update-alternatives

# Point standard shutdown commands at s6-linux-init wrappers (priority 100 > BusyBox 50).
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

# s6-rc database is compiled at image do_rootfs once all service fragments exist.
do_compile[noexec] = "1"

DEPENDS += "s6-linux-init-native"

RDEPENDS:${PN} = "s6 s6-rc s6-linux-init execline skalibs busybox iproute2 util-linux-taskset \
    util-linux-sfdisk util-linux-resizepart e2fsprogs-resize2fs"

do_install() {
    install -d ${D}${sysconfdir}/s6-rc/source
    cp -a ${S}/s6-rc/source/. ${D}${sysconfdir}/s6-rc/source/
    for frag in ${D}${sysconfdir}/s6-rc/source/*; do
        [ -d "$frag" ] || continue
        if [ "$(cat "$frag/type" 2>/dev/null)" = "longrun" ] && [ ! -e "$frag/finish" ]; then
            printf '#!/bin/sh\nexec /usr/bin/scootie-restart-delay "$@"\n' > "$frag/finish"
        fi
    done

    # Generate s6-linux-init basedir (-1 mirrors catch-all logs to /dev/console;
    # omit -d /dev because devtmpfs is already mounted before stage 1 and remounting EBUSYs).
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

    # Cap catch-all log ring on /run tmpfs at 3 x 1 MiB archives.
    logrun=${D}${sysconfdir}/s6-linux-init/current/run-image/service/s6-svscan-log/run
    sed -i -E '/^s6-log / s#( +[^ ]+)$# s1048576 n3\1#' "${logrun}"
    grep -qE '^s6-log .* s1048576 n3 /run/uncaught-logs$' "${logrun}" \
        || bbfatal "the maker's catch-all logger script did not carry the expected logdir: ${logrun}"

    chown -R root:root ${D}

    # Configure cross-board bus bridge per board (MDB listens on 192.168.7.1:7379; DBC connects via dbc-standalone.sh).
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
            # On MDB, scootie-early assigns 192.168.7.1/32 to lo, so scootie-bus can start in parallel with udev/netcfg.
            sed -i '/^scootie-netcfg$/d' \
                ${D}${sysconfdir}/s6-rc/source/scootie-bus/dependencies
            # The MDB's clock stamp is advanced by scootie-bluetooth on trusted time.
            rm -rf ${D}${sysconfdir}/s6-rc/source/scootie-clock-stamp
            ;;
    esac
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/*/run \
               ${D}${sysconfdir}/s6-rc/source/*/up \
               ${D}${sysconfdir}/s6-rc/source/*/finish 2>/dev/null || true

    install -d ${D}${base_sbindir}
    ln -s ${sysconfdir}/s6-linux-init/current/bin/init ${D}${base_sbindir}/init

    install -d ${D}${bindir}
    install -m 0755 ${S}/bin/scootie-run-limits \
                    ${S}/bin/scootie-early \
                    ${S}/bin/scootie-hwclock \
                    ${S}/bin/scootie-grow-data \
                    ${S}/bin/scootie-restart-delay \
                    ${S}/bin/scootie-bus-ready \
                    ${S}/bin/scootie-onboot \
        ${D}${bindir}/

    install -d ${D}${sysconfdir}/scootie
    case "${MACHINE}" in
        *-dbc*) role=dbc ;;
        *)      role=mdb ;;
    esac
    echo "SCOOTIE_ROLE=${role}" > ${D}${sysconfdir}/scootie/netcfg

    install -d ${D}${sysconfdir}/default
    install -m 0644 ${S}/scootie-hwclock.default ${D}${sysconfdir}/default/scootie-hwclock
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
    ${bindir}/scootie-onboot \
    ${bindir}/dbc-standalone.sh \
"
