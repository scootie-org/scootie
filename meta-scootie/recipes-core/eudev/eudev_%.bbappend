# Install explicit /etc/udev/udev.conf (udev_log="info") since scootie-udev/run omits --debug.
FILESEXTRAPATHS:prepend := "${THISDIR}/files:"
SRC_URI += "file://scootie-udev.conf"

do_install:append() {
    install -d ${D}${sysconfdir}/udev
    install -m 0644 ${UNPACKDIR}/scootie-udev.conf ${D}${sysconfdir}/udev/udev.conf
}
