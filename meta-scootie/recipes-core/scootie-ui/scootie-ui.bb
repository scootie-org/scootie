SUMMARY = "scootie-ui — Rust/Slint dashboard UI service"
DESCRIPTION = "Rust/Slint dashboard UI running directly on DRM/KMS as DRM \
master: publishes dashboard.ready, renders the instrument cluster on the first \
frame, blacks out the display on shutdown, and communicates over the Scootie \
bus."

HOMEPAGE = ""
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

require ./scootie-ui-runtime.inc

# Read-only reference into the monorepo to install Roboto-Regular.ttf for fontconfig.
SCOOTIE_WS = "${@os.path.normpath(d.getVar('THISDIR') + '/../../../scootie')}"

SRC_URI += " \
    file://s6-rc \
    file://scootie-ui-fbcon-unbind \
    file://scootie-ui-prefetch \
    file://scootie-ui-prefetch-start \
"

RDEPENDS:${PN} = " \
    busybox \
    scootie-bus \
    scootie-supervisor \
    execline \
    scootie-applets \
    ${SCOOTIE_UI_RUNTIME_RDEPS} \
"

do_install:append() {
    install -d ${D}${sysconfdir}/s6-rc/source
    cp -a ${UNPACKDIR}/s6-rc/. ${D}${sysconfdir}/s6-rc/source/

    install -d ${D}${bindir}
    install -m 0755 ${UNPACKDIR}/scootie-ui-fbcon-unbind ${D}${bindir}/scootie-ui-fbcon-unbind
    install -m 0755 ${UNPACKDIR}/scootie-ui-prefetch ${D}${bindir}/scootie-ui-prefetch
    install -m 0755 ${UNPACKDIR}/scootie-ui-prefetch-start ${D}${bindir}/scootie-ui-prefetch-start

    # Fontique enumerates system fonts via fontconfig at startup and aborts if
    # /usr/share/fonts is empty; ship one upright face so generic families resolve.
    install -d ${D}${datadir}/fonts/ttf
    install -m 0644 ${SCOOTIE_WS}/crates/scootie-ui/assets/fonts/Roboto-Regular.ttf \
        ${D}${datadir}/fonts/ttf/Roboto-Regular.ttf

    chown -R root:root ${D}
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/scootie-ui/run 2>/dev/null || true
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/scootie-ui/finish 2>/dev/null || true
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/scootie-ui-prefetch/up 2>/dev/null || true
}

FILES:${PN} = " \
    ${bindir}/scootie-ui-fbcon-unbind \
    ${bindir}/scootie-ui-prefetch \
    ${bindir}/scootie-ui-prefetch-start \
    ${sysconfdir}/s6-rc/source/scootie-ui \
    ${sysconfdir}/s6-rc/source/scootie-ui-prefetch \
    ${datadir}/fonts/ttf/Roboto-Regular.ttf \
"
