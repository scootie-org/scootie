SUMMARY = "Board identity for SWUpdate's hardware-compatibility check"
DESCRIPTION = "SWUpdate refuses an image unless one of its sw-description \
hardware-compatibility entries equals the revision field of /etc/hwrevision. \
That file is the image's own statement of which board it belongs to, so a DBC \
artefact cannot be installed on an MDB even when swupdate is driven by hand. \
The revision field carries the MACHINE name (scootie-mdb / scootie-dbc), the \
same token the publisher writes into hardware-compatibility."
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

# The content is machine-specific by construction, so this must not be allarch:
# sstate would otherwise hand the MDB file to the DBC build.
PACKAGE_ARCH = "${MACHINE_ARCH}"

do_install() {
    install -d ${D}${sysconfdir}
    printf '%s %s\n' "${MACHINE}" "${MACHINE}" > ${D}${sysconfdir}/hwrevision
}

FILES:${PN} = "${sysconfdir}/hwrevision"
