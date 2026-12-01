SUMMARY = "scootie-valhalla — s6 supervision for the Valhalla routing daemon"
DESCRIPTION = "Ships the s6-rc longrun that runs the Valhalla routing server \
(valhalla_service) on the DBC. The daemon and its config come from \
recipes-navigation/valhalla; this package provides the supervision contract: \
tile-presence gate, working directory, concurrency argument, CPU pinning, \
and restart policy."
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

SRC_URI = "file://s6-rc"

S = "${UNPACKDIR}"

# The daemon itself (binary + /etc/valhalla/valhalla_config.json), the shared
# limits wrapper (scootie-run-limits) and the supervisor stack the run script
# speaks: execlineb/pipeline/fdmove and s6-log come from execline and s6,
# mkdir/test/echo/touch/sleep from busybox.
# zstd installs compressed routing archives on the DBC before activation;
# Valhalla itself reads the uncompressed, seekable tar.
RDEPENDS:${PN} = " \
    valhalla \
    zstd \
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
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/scootie-valhalla/run
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/scootie-valhalla/finish
}

FILES:${PN} = "${sysconfdir}/s6-rc/source/scootie-valhalla"
