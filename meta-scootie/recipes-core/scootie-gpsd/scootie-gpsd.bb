SUMMARY = "scootie-gpsd — s6 supervision and device wiring for gpsd on the MDB"
DESCRIPTION = "The MDB's GPS daemon is upstream gpsd (meta-oe); this recipe adds \
the two things the image needs and the distro layer owns: the s6-rc longrun that \
starts it in the foreground with the socket and device the modem service expects, \
and the udev rule that names the SIM7100E's NMEA port /dev/simtech_gps. \
The symlink is pinned by USB interface and coexists with ModemManager port tags."
HOMEPAGE = ""
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

FILESEXTRAPATHS:prepend := "${THISDIR}/files:"
SRC_URI = " \
    file://s6-rc \
    file://99-scootie-gps.rules \
    file://scootie-gpsd-device \
"

# `execline` for the run script; `gpsd` for the daemon itself; `scootie-supervisor`
# for the shared `scootie-restart-delay` the fragment's finish execs. The fragment
# is installed with the daemon so s6-rc's image-time compile can always resolve
# the `gpsd` dependency named by scootie-modem.
RDEPENDS:${PN} = "gpsd execline scootie-supervisor"

do_install() {
    install -d ${D}${sysconfdir}/s6-rc/source
    cp -a ${UNPACKDIR}/s6-rc/. ${D}${sysconfdir}/s6-rc/source/
    # The unpack tree carries the build host uid/gid; do_package's ownership walk
    # dies on it (`getpwuid(): uid not found`). Everything here is root's.
    chown -R root:root ${D}
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/gpsd/run

    install -d ${D}${bindir}
    install -m 0755 ${UNPACKDIR}/scootie-gpsd-device ${D}${bindir}/scootie-gpsd-device

    install -d ${D}${sysconfdir}/udev/rules.d
    install -m 0644 ${UNPACKDIR}/99-scootie-gps.rules \
                    ${D}${sysconfdir}/udev/rules.d/99-scootie-gps.rules
}

FILES:${PN} = " \
    ${sysconfdir}/s6-rc/source/gpsd \
    ${bindir}/scootie-gpsd-device \
    ${sysconfdir}/udev/rules.d/99-scootie-gps.rules \
"
