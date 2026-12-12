# NXP u-boot-imx 2017.03 bootloader for scootie DBC and MDB boards.

DESCRIPTION = "i.MX U-Boot support for the UNU boards."
require recipes-bsp/u-boot/u-boot.inc
# Required directly because meta-mender's u-boot_%.bbappend does not match PN=u-boot-imx.
require recipes-bsp/u-boot/u-boot-mender.inc

PROVIDES += "u-boot"
DEPENDS:append = " dtc-native"

LICENSE = "GPL-2.0-or-later"
LIC_FILES_CHKSUM = "file://Licenses/gpl-2.0.txt;md5=b234ee4d69f5fce4486a80fdaf4a4263"

SRCBRANCH = "imx_v2017.03_4.9.88_2.0.0_ga"
SRC_URI = "git://github.com/nxp-imx/uboot-imx.git;protocol=https;branch=${SRCBRANCH}"

# Replace meta-mender's current-U-Boot patches 0002/0003 with 2017.03-compatible ports.
SRC_URI:remove:mender-uboot = " file://0002-Integration-of-Mender-boot-code-into-U-Boot.patch"
SRC_URI:remove:mender-uboot = " file://0003-Disable-CONFIG_BOOTCOMMAND-and-enable-CONFIG_MENDER_.patch"

SRC_URI:append:mender-uboot = " file://common/0002-Custom-Integration-of-Mender-boot-code-into-U-Boot.patch"
SRC_URI:append:mender-uboot = " file://common/0003-Custom-Disable-CONFIG_BOOTCOMMAND-and-enable-CONFIG_MENDER_.patch"
SRC_URI:append:mender-uboot = " file://common/0004-mender-malloc.patch"
SRC_URI:append:mender-uboot = " file://common/0005-add-ramdisk-load-to-mender-bootcmd.patch"

SRC_URI:append = " file://common/0001-helloworld.patch"
SRC_URI:append = " file://common/0006-fastboot-support-raw-mmc-and-non-fsl-build.patch"
SRC_URI:append = " file://common/0007-usb-gadget-add-ms-os-1.0-winusb-descriptors-for-fastboot.patch"

SRC_URI:append:scootie-mdb = " file://mdb/0004-enable-usb-mass-storage.patch"
SRC_URI:append:scootie-mdb = " file://mdb/0006-spi-remove.patch"
SRC_URI:append:scootie-mdb = " file://mdb/0007-mass-storage.patch"
SRC_URI:append:scootie-mdb = " file://mdb/0008-mmc-and-usb.patch"
SRC_URI:append:scootie-mdb = " file://mdb/0009-add-kernel_addr_r-var.patch"
SRC_URI:append:scootie-mdb = " file://mdb/0010-remove-autoboot-delay.patch"
SRC_URI:append:scootie-mdb = " file://mdb/0011-enable-fastboot.patch"

SRC_URI:append:scootie-dbc = " file://dbc/0001-add-DBC-memory-configuration.patch"
SRC_URI:append:scootie-dbc = " file://dbc/0001-add-kernel_addr_r.patch"
SRC_URI:append:scootie-dbc = " file://dbc/0002-remove-LVDS-EPDC-and-ethernet.-add-SPI-LCD-init-and-.patch"
SRC_URI:append:scootie-dbc = " file://dbc/0003-add-SPI-and-FIT-compat-to-configs.patch"
SRC_URI:append:scootie-dbc = " file://dbc/0004-add-console-and-boot-animation-args.patch"
# U-Boot's display bring-up is compiled out (0007); the kernel draws the splash.
SRC_URI:append:scootie-dbc = " file://dbc/0007-disable-uboot-display-init.patch"
SRC_URI:append:scootie-dbc = " file://dbc/0008-enable-fastboot.patch"

PR = "r1"
SRCREV = "b76bb1bf9fd21e21006d79552e28855ac43ad43c"
# Out-of-tree build directory so u-boot.inc's O=${B} does not equal ${S} and trip U-Boot 2017.03's prepare3 check.
B = "${WORKDIR}/build"

# Meta-mender owns uboot.env; do not emit a competing UBOOT_INITIAL_ENV.
UBOOT_INITIAL_ENV = ""

UBOOT_BINARY:scootie-dbc = "u-boot-dtb.imx"
UBOOT_BINARY:scootie-mdb = "u-boot-dtb.imx"

inherit fsl-u-boot-localversion dtc-145

LOCALVERSION ?= "-${SRCBRANCH}"

# Never bake SCOOTIE_VERSION here: u-boot-dtb.imx must stay byte-identical across
# OS releases unless U-Boot itself changes, avoiding unnecessary bootloader rewrites on OTA.
LOCALVERSION:append = "-scootie-${MACHINE}"

PACKAGE_ARCH = "${MACHINE_ARCH}"
COMPATIBLE_MACHINE = "(mx6|mx7)"

FILES:${PN} += "/uboot/*"

do_compile:prepend() {
    cp ${S}/include/fdt.h ${S}/lib/libfdt/
    cp ${S}/include/libfdt.h ${S}/lib/libfdt/
    cp ${S}/include/libfdt_env.h ${S}/lib/libfdt/
}

# Clean leftover in-tree config before out-of-tree configure.
do_configure:prepend() {
    if [ -f ${S}/.config ] || [ -d ${S}/include/config ]; then
        oe_runmake -C ${S} mrproper
    fi
}

# Whitelist header-defined Mender/env CONFIGs required by U-Boot's check-config.sh.
do_configure:append() {
    for c in CONFIG_BOOTCOUNT_ALTBOOTCMD CONFIG_ENV_MMC_DEVICE_INDEX \
             CONFIG_ENV_MMC_EMMC_HW_PARTITION CONFIG_ENV_REDUNDANT; do
        grep -qx "$c" ${S}/scripts/config_whitelist.txt || echo "$c" >> ${S}/scripts/config_whitelist.txt
    done
    LC_ALL=C sort -u -o ${S}/scripts/config_whitelist.txt ${S}/scripts/config_whitelist.txt
}

# DBC stores U-Boot env on eMMC device 2 (mx6sabresd.h defaults to 1).
do_configure:prepend:scootie-dbc() {
    sed -i 's/\(CONFIG_SYS_MMC_ENV_DEV[[:space:]]\+\)1/\12/' ${S}/include/configs/mx6sabresd.h
}

# Relax GCC 15 permerrors on the 2017.03 C codebase.
export KCFLAGS = "-Wno-error -fpermissive"
