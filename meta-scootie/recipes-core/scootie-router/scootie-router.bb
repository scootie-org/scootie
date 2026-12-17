SUMMARY = "scootie-router — s6 supervision for the offline routing daemon"
DESCRIPTION = "Ships the s6-rc longrun that runs the scootie-router applet on \
the DBC. The applet and its /usr/bin/scootie-router symlink come from \
scootie-applets; this package provides the supervision contract: pack-presence \
gate, log directory, CPU pinning, and restart policy."
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

SRC_URI = "file://s6-rc"

S = "${UNPACKDIR}"

# The applet symlink, the shared limits wrapper (scootie-run-limits), and the
# supervisor stack the run script speaks: execlineb/pipeline/fdmove and s6-log
# come from execline and s6, mkdir/test/echo/touch/sleep from busybox.
RDEPENDS:${PN} = " \
    scootie-applets \
    scootie-maps \
    scootie-supervisor \
    execline \
    s6 \
    busybox \
"

do_install() {
    install -d ${D}${sysconfdir}/s6-rc/source
    cp -a ${UNPACKDIR}/s6-rc/. ${D}${sysconfdir}/s6-rc/source/
    # The unpack tree carries the build host's uid/gid; do_package's ownership
    # walk dies on a uid with no target passwd entry.
    chown -R root:root ${D}
    # s6-supervise execs these directly, so the executable bit is load-bearing
    # (the REPO copy is 0644 until do_install; `cp -a` preserves that).
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/scootie-router/run
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/scootie-router/finish
}

FILES:${PN} = "${sysconfdir}/s6-rc/source/scootie-router"
