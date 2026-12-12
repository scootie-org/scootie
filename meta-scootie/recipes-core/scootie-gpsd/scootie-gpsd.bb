SUMMARY = "scootie-gpsd — s6 supervision and device wiring for gpsd on the MDB"
DESCRIPTION = "s6-rc longrun and udev device symlink (/dev/simtech_gps) for \
upstream gpsd on the SIM7100E NMEA interface."

SCOOTIE_S6_BASE_RDEPENDS = "execline scootie-supervisor"
SCOOTIE_S6_FRAGMENTS = "gpsd"

inherit scootie_s6_service

FILESEXTRAPATHS:prepend := "${THISDIR}/files:"
SRC_URI += " \
    file://99-scootie-gps.rules \
    file://scootie-gpsd-device \
"

RDEPENDS:${PN} += "gpsd"

do_install:append() {
    install -d ${D}${bindir}
    install -m 0755 ${UNPACKDIR}/scootie-gpsd-device ${D}${bindir}/scootie-gpsd-device

    install -d ${D}${sysconfdir}/udev/rules.d
    install -m 0644 ${UNPACKDIR}/99-scootie-gps.rules \
                    ${D}${sysconfdir}/udev/rules.d/99-scootie-gps.rules
}

FILES:${PN} += " \
    ${bindir}/scootie-gpsd-device \
    ${sysconfdir}/udev/rules.d/99-scootie-gps.rules \
"
