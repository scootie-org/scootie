SUMMARY = "Boot assets packaged into the rootfs for OTA boot updates"
DESCRIPTION = "The one boot component outside the A/B rootfs, packaged into the \
rootfs so an update can verify and refresh U-Boot."
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

COMPATIBLE_MACHINE = "(scootie-dbc|scootie-mdb)"

DEPENDS = "u-boot-imx"

do_install[depends] += "u-boot-imx:do_deploy"

do_install() {
    install -d ${D}${datadir}/boot-assets

    # U-Boot only. This is the one boot component outside the A/B rootfs, so it
    # is the only thing an update carries for the bootloader. The kernel, DTB
    # and ramdisk ship inside the slot's /boot (staged there by
    # scootie-slot-payload.inc from the deployed artefacts), and U-Boot loads
    # all three from the slot it selected; the boot partition is empty.
    ASSETS="u-boot-dtb.imx"

    for asset in ${ASSETS}; do
        install -m 0644 ${DEPLOY_DIR_IMAGE}/${asset} ${D}${datadir}/boot-assets/${asset}
    done

    cd ${D}${datadir}/boot-assets
    sha256sum ${ASSETS} > manifest.sha256
    sha256sum manifest.sha256 | awk '{print $1}' > version
}

FILES:${PN} = "${datadir}/boot-assets"
ALLOW_EMPTY:${PN}-dev = "0"
PACKAGES = "${PN}"
PACKAGE_ARCH = "${MACHINE_ARCH}"
INSANE_SKIP:${PN} += "already-stripped"
