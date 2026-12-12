# scootie — NXP u-boot-imx 2017.03 bootloader for the UNU DBC and MDB boards.
#
# Uses NXP's u-boot-imx for board hardware bring-up (DBC DDR calibration, SPI
# panel, boot logo, and MDB USB mass-storage) and single-file raw deployment
# (`u-boot-dtb.imx`). The kernel stays mainline (`linux-fslc`).
#
# Build-time compatibility for the 2017.03 tree on modern toolchains:
#   * `dtc`: requires dtc 1.4.5 (`inherit dtc-145`);
#   * `gcc`: relaxes stricter GCC defaults via `KCFLAGS` below.

DESCRIPTION = "i.MX U-Boot support for the UNU boards."
require recipes-bsp/u-boot/u-boot.inc

# mender's U-Boot integration, required directly rather than inherited through
# meta-mender's `u-boot_%.bbappend`: that bbappend's recipe part is `u-boot_%`,
# which bitbake matches against the exact PN, so it never reaches `u-boot-imx`.
# This file is the integration — the Mender patches, the `do_provide_mender_defines`
# task that generates `config_mender_defines.h`/`env_mender.h`, and the
# `uboot.env`/`fw_env.config.default` deploy that mender's do_image_sdimg needs.
require recipes-bsp/u-boot/u-boot-mender.inc

PROVIDES += "u-boot"
DEPENDS:append = " dtc-native"

LICENSE = "GPL-2.0-or-later"
LIC_FILES_CHKSUM = "file://Licenses/gpl-2.0.txt;md5=b234ee4d69f5fce4486a80fdaf4a4263"

SRCBRANCH = "imx_v2017.03_4.9.88_2.0.0_ga"
SRC_URI = "git://github.com/nxp-imx/uboot-imx.git;protocol=https;branch=${SRCBRANCH}"

# meta-mender's own boot-code patches are written for current U-Boot; three
# Mender patches in this tree are the 2017.03-compatible equivalents (they are
# the same integration, ported to this tree's `env_default.h`/`Makefile.autoconf`
# shape). Take mender's out, put ours in — the generic boot code (0001) is
# mender's and stays.
SRC_URI:remove:mender-uboot = " file://0002-Integration-of-Mender-boot-code-into-U-Boot.patch"
SRC_URI:remove:mender-uboot = " file://0003-Disable-CONFIG_BOOTCOMMAND-and-enable-CONFIG_MENDER_.patch"

SRC_URI:append:mender-uboot = " file://common/0002-Custom-Integration-of-Mender-boot-code-into-U-Boot.patch"
SRC_URI:append:mender-uboot = " file://common/0003-Custom-Disable-CONFIG_BOOTCOMMAND-and-enable-CONFIG_MENDER_.patch"
SRC_URI:append:mender-uboot = " file://common/0004-mender-malloc.patch"

# Extend mender's bootcmd to load the slot's initramfs (`mender_ramdisk_name`)
# and abort loudly if any /boot load fails. Applied after mender's patches.
SRC_URI:append:mender-uboot = " file://common/0005-add-ramdisk-load-to-mender-bootcmd.patch"

SRC_URI:append = " file://common/0001-helloworld.patch"
SRC_URI:append = " file://common/0006-fastboot-support-raw-mmc-and-non-fsl-build.patch"
SRC_URI:append = " file://common/0007-usb-gadget-add-ms-os-1.0-winusb-descriptors-for-fastboot.patch"

SRC_URI:append:scootie-dbc = " file://dbc/uboot-logo.bmp"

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
# U-Boot does not light the panel: the backlight stays off until the Linux
# kernel's display driver probes and draws the CLUT224 boot logo.
# The full-screen logo at splashpos 0,0 sits where cfb_console expects the
# console text; this hides the version line it would paint over the wordmark.
SRC_URI:append:scootie-dbc = " file://dbc/0006-hide-version-string-over-full-screen-splash.patch"
# U-Boot's display bring-up is compiled out entirely (0007); the kernel draws
# the boot splash.
SRC_URI:append:scootie-dbc = " file://dbc/0007-disable-uboot-display-init.patch"
SRC_URI:append:scootie-dbc = " file://dbc/0008-enable-fastboot.patch"

PR = "r1"
SRCREV = "b76bb1bf9fd21e21006d79552e28855ac43ad43c"

# No u-boot-owned initial environment: mender owns the environment (its
# `uboot.env` is the aligned blob mender's sdimg installs, and U-Boot writes the
# real thing there on first boot — see mender's `mender_check_saveenv_canary`).
# An initial env from this recipe would be a second, competing source.
UBOOT_INITIAL_ENV = ""

UBOOT_BINARY:scootie-dbc = "u-boot-dtb.imx"
UBOOT_BINARY:scootie-mdb = "u-boot-dtb.imx"

inherit fsl-u-boot-localversion dtc-145

LOCALVERSION ?= "-${SRCBRANCH}"

# What identifies a build: U-Boot's own version names the source branch and
# revision, which are the same for every scootie image built from this tree, and
# its banner date is pinned to the source revision by SOURCE_DATE_EPOCH. Append
# the board only.
#
# The *release* tag must never be baked in here. scootie-update compares the
# boot region against the `u-boot-dtb.imx` this image carries and writes it when
# they differ; a tag that changes per release made every release ship a
# different U-Boot, so every OTA rewrote 470 KiB of the boot region and needed a
# second reboot to activate it (observed on the MDB: install, commit, idle, then
# one more reboot into the same release). The bootloader identifies itself by
# its source revision, which is what a serial capture needs; the release tag
# belongs to the rootfs, where `os-release` carries it and `version` can change
# without touching the bootloader.
LOCALVERSION:append = "-scootie-${MACHINE}"

PACKAGE_ARCH = "${MACHINE_ARCH}"
COMPATIBLE_MACHINE = "(mx6|mx7)"

FILES:${PN} += "/uboot/*"

do_compile:prepend() {
    if [ -f ${UNPACKDIR}/dbc/uboot-logo.bmp ]; then
        cp ${UNPACKDIR}/dbc/uboot-logo.bmp ${S}/tools/logos/freescale.bmp
    fi
    cp ${S}/include/fdt.h ${S}/lib/libfdt/
    cp ${S}/include/libfdt.h ${S}/lib/libfdt/
    cp ${S}/include/libfdt_env.h ${S}/lib/libfdt/
}

# Ensure the source tree is clean before out-of-tree configuration (rebuilds
# with a leftover .config or include/config otherwise fail U-Boot's prepare3
# sanity check).
do_configure:prepend() {
    if [ -f ${S}/.config ] || [ -d ${S}/include/config ]; then
        oe_runmake -C ${S} mrproper
    fi
}

# u-boot's check-config.sh rejects these header-defined CONFIGs as "ad-hoc".
# Whitelist them via config_whitelist.txt.
do_configure:append() {
    for c in CONFIG_BOOTCOUNT_ALTBOOTCMD CONFIG_ENV_MMC_DEVICE_INDEX \
             CONFIG_ENV_MMC_EMMC_HW_PARTITION CONFIG_ENV_REDUNDANT; do
        grep -qx "$c" ${S}/scripts/config_whitelist.txt || echo "$c" >> ${S}/scripts/config_whitelist.txt
    done
    # check-config.sh runs under LC_ALL=C and feeds the whitelist to comm, which
    # requires it sorted in that same collation. Re-sort after appending.
    LC_ALL=C sort -u -o ${S}/scripts/config_whitelist.txt ${S}/scripts/config_whitelist.txt
}

# The DBC stores the U-Boot environment on eMMC device 2
# (MENDER_UBOOT_STORAGE_DEVICE in scootie-dbc.conf). The stock mx6sabresd header
# defaults to device 1 (the NXP dev-board SD slot), which trips meta-mender's
# "CONFIG_SYS_MMC_ENV_DEV must equal MENDER_UBOOT_STORAGE_DEVICE" check.
do_configure:prepend:scootie-dbc() {
    sed -i 's/\(CONFIG_SYS_MMC_ENV_DEV[[:space:]]\+\)1/\12/' ${S}/include/configs/mx6sabresd.h
}

# u-boot 2017.03 is 8 years old; gcc 15 promotes incompatible-pointer-types,
# int-conversion, implicit-function-declaration, etc. to hard DEFAULT errors
# (permerrors that -Wno-error alone can't downgrade); -fpermissive relaxes them.
export KCFLAGS = "-Wno-error -fpermissive"
