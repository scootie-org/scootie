SUMMARY = "imx_pwm_led — the MDB's PWM-LED kernel module"
DESCRIPTION = "Out-of-tree imx-pwm-led driver for the MDB's eight \
`unu,imx-pwm-led` channels: fades and cues played over /dev/pwm_led{0..7}, \
driven by EPIT1 and the SDMA engine."
HOMEPAGE = "https://github.com/scootie-org/kernel-module-imx-pwm-led"
LICENSE = "GPL-2.0-only"
LIC_FILES_CHKSUM = "file://LICENSE;md5=b234ee4d69f5fce4486a80fdaf4a4263"

inherit module

# The `kernel-6.12` branch matches linux-fslc 6.12 and the EPIT/SDMA API added
# by `0001-arm-imx-add-EPIT-timer-API-and-SDMA-engine-extension.patch`.
# Pinned by SRCREV for reproducible builds (includes keeping PWM LEDs inactive
# at boot and avoiding LED-lock/object-lock deadlock in release).
SRC_URI = "git://github.com/scootie-org/kernel-module-imx-pwm-led.git;protocol=https;branch=kernel-6.12 \
           file://imx_pwm_led.conf \
"
SRCREV = "950bde001fa7453306e9d3ef1b0dc5af18143c59"

# module.bbclass handles KERNEL_SRC and virtual/kernel:do_shared_workdir.

do_install:append() {
    # pwm_led.h is the module's userspace ABI (ioctl numbers and cue action
    # layout), exported into the sysroot for consumers of /dev/pwm_led*.
    install -d ${D}${includedir}/imx/linux
    install -m 0644 ${S}/pwm_led.h ${D}${includedir}/imx/linux/

    # Module timing parameters calibrated for this board's IPG clock.
    install -d ${D}${sysconfdir}/modprobe.d
    install -m 0644 ${UNPACKDIR}/imx_pwm_led.conf ${D}${sysconfdir}/modprobe.d/
}

# module.bbclass splits `imx_pwm_led.ko` into
# `kernel-module-imx-pwm-led-${KERNEL_VERSION}` and makes ${PN} RDEPEND on it.
FILES:${PN} += "${sysconfdir}/modprobe.d/imx_pwm_led.conf"
