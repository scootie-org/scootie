SUMMARY = "g_ether gadget — stable MACs and boot-time load"
DESCRIPTION = "Configuration for the MDB's CDC-ECM USB Ethernet gadget (`g_ether`): \
a udev rule that loads it when the UDC appears, and a modprobe install rule \
that assigns stable, locally administered device/host MACs."
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

SRC_URI = " \
    file://g_ether.conf \
    file://90-scootie-gadget.rules \
"

S = "${UNPACKDIR}"

# /sbin/modprobe is kmod's; the install rule is a /bin/sh one-liner over
# busybox tools (tr, sed, cut, md5sum) and the image's bash.
RDEPENDS:${PN} = "kmod busybox"

do_install() {
    install -d ${D}${sysconfdir}/modprobe.d
    install -m 0644 ${UNPACKDIR}/g_ether.conf ${D}${sysconfdir}/modprobe.d/

    # The UDC device (ci_hdrc.0) is built in, so it is present at the coldplug
    # `udevadm trigger` that scootie-udev-trigger runs before scootie-netcfg. eudev's
    # own 80-drivers.rules loads by MODALIAS; g_ether has no modalias of its own,
    # hence this explicit rule. RUN{builtin} keeps it inside udevd.
    install -d ${D}${sysconfdir}/udev/rules.d
    install -m 0644 ${UNPACKDIR}/90-scootie-gadget.rules \
                    ${D}${sysconfdir}/udev/rules.d/90-scootie-gadget.rules
}

FILES:${PN} = " \
    ${sysconfdir}/modprobe.d/g_ether.conf \
    ${sysconfdir}/udev/rules.d/90-scootie-gadget.rules \
"
