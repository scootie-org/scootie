# meta-scootie kernel configuration.
#
# linux-fslc is the provider for both boards (IMX_DEFAULT_BSP = "mainline"), and
# the boot form needs squashfs support the meta-freescale config does not ship.
# The fragment is merged by kernel-yocto.bbclass: its `find_sccs()` returns
# every SRC_URI element ending in `.scc` or `.cfg`, so a plain `.cfg` here is
# enough — no `.scc` wrapper and no `KERNEL_FEATURES` entry.
#
# `_%` matches meta-freescale's linux-fslc_6.12.bb (the wildcard form bitbake
# accepts for a recipe-part match; a bare `linux-fslc` would require an exact
# match).
FILESEXTRAPATHS:prepend := "${THISDIR}/files:"

SRC_URI += "file://squashfs.cfg"
SRC_URI += "file://config-cgroups.cfg"

# LZ4 kernel decompression. Shared by both boards: same kernel, same compression
# choice, and no bootcmd/U-Boot/ramdisk/layout change (U-Boot loads the zImage
# and jumps; the decompressor is inside it). `lz4-native` supplies the host
# `lz4` the kernel's scripts/Makefile.lib invokes.
SRC_URI += "file://config-compression.cfg"
DEPENDS += "lz4-native"

# --- board device trees ---
#
# Each board's DTB is a self-contained tree (no `/include/`), so it does not
# depend on the kernel's own dtsi files.
#
# kbuild has no rule for a dts that lives outside its tree, so do_compile:prepend
# below copies it into arch/arm/boot/dts/nxp/imx/ first, and the generic DTB
# rule then builds it from there. The dtb path in KERNEL_DEVICETREE (machine
# conf) selects the file.
SRC_URI:append:scootie-dbc = " file://scootie-dbc.dts"
SRC_URI:append:scootie-mdb = " file://scootie-mdb.dts"

# --- DBC display, console, and peripheral stack ---
#
# All items below are DBC-only: the MDB has no display, and the rpi4 proxy uses
# a different kernel recipe.
#
# Patches:
#   0001  fbcon: draws the boot logo even at quiet/low loglevel, so the splash
#         is not suppressed by `loglevel=0 quiet` (which U-Boot passes).
#   0002  drm/panel: the AUO A045FTN01 driver. Not upstream; the DBC DTS binds
#         `auo,a045ftn01` to a node on its SPI controller — without it no driver
#         claims that compatible, the panel never probes and there is no display.
#         (The parallel-display bridge `fsl,imx-parallel-display` is upstream
#         and already `=y` in imx_v6_v7_defconfig, as are DRM_PANEL, SPI and
#         BACKLIGHT_CLASS_DEVICE.)
#   0003  logo: compiles alternative logos in and selects one with
#         `logo.name=<slot>` on the kernel command line; the slot names come
#         from Kconfig. Without it config-logos.cfg's CONFIG_LOGO_ALT<N>_CLUT224
#         symbols do not exist.
#
# Fragments (merged by kernel-yocto via `find_sccs()`):
#   config-video       DRM (imx/ipuv3/etnaviv) + fbdev console: the panel's path.
#   config-panel-a045  CONFIG_DRM_PANEL_AUO_A045FTN01=y — the driver itself.
#   config-logo        the base CLUT224 logo; config-logos the three alt slots
#                      and their logo.name= names (each slot needs its PPM).
#   config-opt3001     ambient light sensor; config-tas5720 speaker amp;
#                      config-cmdline/iotop/ppp/sdma/panic/namespaces console,
#                      monitoring, link, DMA and resilience settings.
SRC_URI:append:scootie-dbc = " \
    file://0001-fbcon-show-boot-logo-regardless-of-loglevel.patch \
    file://0002-drm-panel-add-AUO-A045FTN01-SPI-RGB-panel-driver.patch \
    file://0003-logo-select-alternative-bootup-logo-from-cmdline.patch \
    file://config-video.cfg \
    file://config-panel-a045.cfg \
    file://config-logo.cfg \
    file://config-logos.cfg \
    file://config-opt3001.cfg \
    file://config-tas5720.cfg \
    file://config-cmdline.cfg \
    file://config-iotop.cfg \
    file://config-ppp.cfg \
    file://config-sdma.cfg \
    file://config-panic.cfg \
    file://config-namespaces.cfg \
    file://logo/logo_linux_clut224.ppm \
    file://logo/logo_alt1_clut224.ppm \
    file://logo/logo_alt2_clut224.ppm \
    file://logo/logo_alt3_clut224.ppm \
"

# --- MDB kernel patches and config fragments ---
#
# Patches:
#   0001  arm: imx — the EPIT1/EPIT2 platform driver (`fsl,imx6ul-epit`) plus the
#         SDMA channel-programming/direct-memory/custom-callback exports. The
#         out-of-tree `imx_pwm_led` module binds the two EPIT nodes and drives
#         the eight `unu,imx-pwm-led` channels from that timer.
#   0004  nfc: the NXP pn5xx I2C driver (pn544/pn547/pn548 — the MDB has three
#         `nxp,pn547` nodes). `scootie-keycard` opens /dev/pn5xx_i2c2 and
#         `scootie-battery` opens /dev/pn5xx_i2c{0,1}. Non-error diagnostics use
#         `pr_debug` so boards booted without attached readers do not spam the
#         console; `pr_err` paths remain active.
#   0005  nfc: makes pn5xx's regulator enable/disable idempotent. The MDB
#         devicetree defines no pn54x supplies (all four are dummies), so every
#         open of /dev/pn544* would otherwise emit unbalanced disable warnings.
#
# Fragments:
#   config-epit      CONFIG_MXC_EPIT_API=y — the symbol 0001 adds.
#   config-sdma      CONFIG_IMX_SDMA=y — built in for the 0xc00 script slot and
#                    because `scootie-mdb.conf` autoloads imx_pwm_led (the engine
#                    must exist before the module probes).
#   config-nfc       CONFIG_NFC_NXP_PN5XX=y — the driver itself.
#   config-modem     the SIM7100E's QMI/CDC-WDM and vendor-serial stack
#                    (`scootie-modem`).
#   config-netfilter the NAT/xtables stack `scootie-link`'s router step needs.
#   config-can       `scootie-ecu`'s can0 (+ `scootie-link`'s `ip link set can0`).
#   config-bmx055    keeps the kernel BMX055 drivers OFF: `scootie-motion` drives
#                    the chip over i2c itself and their probe soft-reset clears
#                    the accelerometer wake latch.
#   config-wireguard WireGuard support for `/data/wireguard/*.conf` via wg-quick.
#   config-ppp       PPP support for `/etc/ppp/peers/uart-link` (2.5 Mbaud UART
#                    link to the DBC).
#   config-no-usb-eth-hid  drops unused built-in USB Ethernet host drivers
#                    (`r8152`, `lan78xx`, `asix`, `cdc_ether`, `smsc95xx`, ...)
#                    and `usbhid` on the MDB to shorten kernel boot before
#                    `mmc1` probes. Keeps `CONFIG_USB_USBNET` for `qmi_wwan`
#                    and leaves DBC untouched (DBC needs `cdc_ether`).
#
# config-modem, config-netfilter and config-wireguard use `=m`: the images ship
# those module families' closure, loaded on demand by udev (USB MODALIAS) or by
# the kernel/iptables/wg-quick request path.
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

# Deliberately omitted from the MDB kernel config:
# - LP5562 kernel driver (`scootie-keycard` drives the chip over raw /dev/i2c-*).
# - NET_SCHED / traffic-control qdiscs (unused; iproute2 is installed for `ip`).
# - TI_ADC128S052 IIO driver (no userspace consumer).
# - PSTORE/ramoops (no userspace consumer).
# - Built-in CONFIG_CMDLINE (MDB bootargs come from U-Boot).
# - Wi-Fi / host Bluetooth stacks (distro opts them out; BLE runs on the nRF52
#   over UART via `scootie-bluetooth`).
#
# Only the explicit module packages in `packagegroup-scootie-kmods` and the
# machine configs (plus their `modules.dep` closure) are installed — not the
# full `kernel-modules` meta package.

do_configure:prepend:scootie-dbc() {
    # config-logos.cfg enables the CONFIG_LOGO_ALT<N>_CLUT224 slots, and kbuild
    # builds each of those into logo_alt<N>_clut224.o from a PPM in this
    # directory (`$(obj)/%_clut224.o: $(src)/%.ppm`). Copy the PPMs from
    # SRC_URI so kbuild finds them.
    install -d ${S}/drivers/video/logo
    for ppm in ${UNPACKDIR}/logo/*.ppm; do
        [ -e "$ppm" ] || continue
        install -m 0644 "$ppm" ${S}/drivers/video/logo/
    done
}

do_compile:prepend() {
    # Kernel 6.5+ keeps ARM dts under arch/arm/boot/dts/<vendor>/ (the flat dir
    # is no longer a build target). Honour the subdir in KERNEL_DEVICETREE.
    DTS=`basename ${KERNEL_DEVICETREE} .dtb`
    DTSDIR=`dirname ${KERNEL_DEVICETREE}`
    install -d ${S}/arch/arm/boot/dts/${DTSDIR}
    cp ${UNPACKDIR}/${DTS}.dts ${S}/arch/arm/boot/dts/${DTSDIR}/
}
