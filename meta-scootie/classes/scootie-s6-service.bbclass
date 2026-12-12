# Shared packaging for s6-rc service recipes.
# Copies s6-rc fragments, synthesizes the default restart-delay `finish` script
# for longruns without a custom one, fixes root ownership, and sets exec bits.

LICENSE ?= "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM ?= "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

SRC_URI += "file://s6-rc"
S = "${UNPACKDIR}"

SCOOTIE_S6_BASE_RDEPENDS ?= "scootie-bus scootie-supervisor execline scootie-applets"
RDEPENDS:${PN} += "${SCOOTIE_S6_BASE_RDEPENDS}"

SCOOTIE_S6_FRAGMENTS ?= "${PN}"

do_configure[noexec] = "1"
do_compile[noexec] = "1"

scootie_s6_service_do_install() {
    install -d ${D}${sysconfdir}/s6-rc/source
    cp -a ${UNPACKDIR}/s6-rc/. ${D}${sysconfdir}/s6-rc/source/
    for frag in ${D}${sysconfdir}/s6-rc/source/*; do
        [ -d "$frag" ] || continue
        if [ "$(cat "$frag/type" 2>/dev/null)" = "longrun" ] && [ ! -e "$frag/finish" ]; then
            printf '#!/bin/sh\nexec /usr/bin/scootie-restart-delay "$@"\n' > "$frag/finish"
        fi
    done
    chown -R root:root ${D}
    chmod 0755 \
        ${D}${sysconfdir}/s6-rc/source/*/run \
        ${D}${sysconfdir}/s6-rc/source/*/up \
        ${D}${sysconfdir}/s6-rc/source/*/finish 2>/dev/null || true
}

EXPORT_FUNCTIONS do_install

FILES:${PN} = "${@' '.join('${sysconfdir}/s6-rc/source/' + f for f in (d.getVar('SCOOTIE_S6_FRAGMENTS') or '').split())}"
