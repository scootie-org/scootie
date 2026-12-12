# Kernel configuration for mainline linux-fslc on scootie-dbc and scootie-mdb.
FILESEXTRAPATHS:prepend := "${THISDIR}/files:"

SRC_URI += "file://squashfs.cfg"
SRC_URI += "file://config-cgroups.cfg"

# LZ4 kernel decompression (lz4-native supplies host lz4 for kbuild).
SRC_URI += "file://config-compression.cfg"
DEPENDS += "lz4-native"

# Self-contained board DTS files (copied into arch/arm/boot/dts/ before compile).
SRC_URI:append:scootie-dbc = " file://scootie-dbc.dts"
SRC_URI:append:scootie-mdb = " file://scootie-mdb.dts"

# DBC display (AUO A045FTN01 panel + fbcon quiet logo), audio, ALS, and console configs.
SRC_URI:append:scootie-dbc = " \
    file://0001-fbcon-show-boot-logo-regardless-of-loglevel.patch \
    file://0002-drm-panel-add-AUO-A045FTN01-SPI-RGB-panel-driver.patch \
    file://config-video.cfg \
    file://config-panel-a045.cfg \
    file://config-logo.cfg \
    file://config-opt3001.cfg \
    file://config-tas5720.cfg \
    file://config-cmdline.cfg \
    file://config-iotop.cfg \
    file://config-ppp.cfg \
    file://config-sdma.cfg \
    file://config-panic.cfg \
    file://logo/logo_linux_clut224.ppm \
"

# MDB patches/configs: EPIT+SDMA (for imx_pwm_led), pn5xx NFC, modem/CAN/netfilter/wireguard/ppp.
# config-bmx055 disables kernel BMX055 drivers so probe soft-reset cannot clear wake latches
# (scootie-motion drives BMX055 over i2c directly); LP5562 is also driven over /dev/i2c-*.
SRC_URI:append:scootie-mdb = " \
    file://0001-arm-imx-add-EPIT-timer-API-and-SDMA-engine-extension.patch \
    file://0004-nfc-add-pn5xx-NFC-driver-for-PN544-PN547-PN548.patch \
    file://0005-nfc-pn5xx-track-supply-state-to-balance-regulator-e.patch \
    file://config-epit.cfg \
    file://config-sdma.cfg \
    file://config-nfc.cfg \
    file://config-modem.cfg \
    file://config-netfilter.cfg \
    file://config-can.cfg \
    file://config-bmx055.cfg \
    file://config-wireguard.cfg \
    file://config-ppp.cfg \
    file://config-no-usb-eth-hid.cfg \
"

do_configure:prepend:scootie-dbc() {
    install -d ${S}/drivers/video/logo
    install -m 0644 ${UNPACKDIR}/logo/logo_linux_clut224.ppm ${S}/drivers/video/logo/logo_linux_clut224.ppm
}

do_compile:prepend() {
    # Kernel 6.5+ places ARM dts under arch/arm/boot/dts/<vendor>/.
    DTS=`basename ${KERNEL_DEVICETREE} .dtb`
    DTSDIR=`dirname ${KERNEL_DEVICETREE}`
    install -d ${S}/arch/arm/boot/dts/${DTSDIR}
    cp ${UNPACKDIR}/${DTS}.dts ${S}/arch/arm/boot/dts/${DTSDIR}/
}
