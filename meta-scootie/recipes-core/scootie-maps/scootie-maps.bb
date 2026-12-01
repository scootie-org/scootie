SUMMARY = "scootie-maps — single-artifact .scootiemap SquashFS mount and installer"
DESCRIPTION = "Mounts /data/maps/region.scootiemap read-only at /run/maps at boot \
(before scootie-ui and scootie-valhalla start) and provides scootie-map-install \
to validate and atomically activate a single .scootiemap region bundle."
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

SRC_URI = " \
    file://bin/scootie-maps-mount \
    file://bin/scootie-map-install \
    file://s6-rc \
"

S = "${UNPACKDIR}"

RDEPENDS:${PN} = " \
    scootie-supervisor \
    execline \
    busybox \
"

do_install() {
    install -d ${D}${bindir}
    install -m 0755 ${UNPACKDIR}/bin/scootie-maps-mount ${D}${bindir}/scootie-maps-mount
    install -m 0755 ${UNPACKDIR}/bin/scootie-map-install ${D}${bindir}/scootie-map-install

    install -d ${D}${sysconfdir}/s6-rc/source
    cp -a ${UNPACKDIR}/s6-rc/. ${D}${sysconfdir}/s6-rc/source/
    chown -R root:root ${D}
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/scootie-maps/up
}

FILES:${PN} = " \
    ${bindir}/scootie-maps-mount \
    ${bindir}/scootie-map-install \
    ${sysconfdir}/s6-rc/source/scootie-maps \
"
