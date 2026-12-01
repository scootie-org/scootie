SUMMARY = "scootie-drm-holder — holds the UI's DRM node open to suppress the lastclose modeset"
DESCRIPTION = "Holds the primary DRM node open for the life of the longrun. \
When the last userspace DRM client closes its fd, the kernel fb helper runs \
drm_fb_helper_lastclose(), which does a full modeset back to the \
fbdev-emulation mode. On the DBC (imx-drm, DPI-1 480x480) that manifests as \
the panel losing sync during CRTC disable -> reprogram -> enable. Holding any \
fd keeps dev->open_count above zero, so lastclose never runs; the holder does \
not need to be DRM master. It holds /dev/dri/card1, the node Slint's linuxkms \
backend opens for KMS on this board (card0 is the connector-less etnaviv \
render node)."
HOMEPAGE = ""
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

SRC_URI = " \
    file://drm-holder.c \
    file://s6-rc \
"

S = "${UNPACKDIR}"

# The longrun's interpreter is execlineb; QA resolves the shipped script's
# absolute interpreter through RDEPENDS unless it is named here.
RDEPENDS:${PN} = "execline"

do_compile() {
    ${CC} ${CFLAGS} ${LDFLAGS} -Os -o ${B}/drm-holder ${UNPACKDIR}/drm-holder.c
}

do_install() {
    install -d ${D}${bindir}
    install -m 0755 ${B}/drm-holder ${D}${bindir}/drm-holder

    # The s6 service directory: the reviewable contract, compiled into the
    # image's database at image build time (scootie-s6-rc.inc). `scootie-ui`'s
    # dependencies name this service, which is what orders it before the UI;
    # nothing depends on it.
    install -d ${D}${sysconfdir}/s6-rc/source
    cp -a ${UNPACKDIR}/s6-rc/. ${D}${sysconfdir}/s6-rc/source/

    # The unpack tree carries the build host uid/gid, and a target with no
    # matching passwd entry makes do_package's ownership walk die.
    chown -R root:root ${D}
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/scootie-drm-holder/run \
               ${D}${sysconfdir}/s6-rc/source/scootie-drm-holder/finish
}

FILES:${PN} = " \
    ${bindir}/drm-holder \
    ${sysconfdir}/s6-rc/source/scootie-drm-holder \
"
