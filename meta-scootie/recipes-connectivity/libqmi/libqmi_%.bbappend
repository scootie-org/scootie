# QMI over USB only. The proxy remains installed: ModemManager starts it.
# libqmi's udev option is only for its firmware updater; MM has its own udev.
PACKAGECONFIG = ""
EXTRA_OEMESON:append = " -Dfirmware_update=false -Dbash_completion=false -Dintrospection=false"

# Upstream builds qmicli unconditionally. Keep it out of the runtime package;
# mmcli is the single supported diagnostic interface on the device.
PACKAGES =+ "${PN}-cli"
FILES:${PN}-cli = "${bindir}/qmicli ${bindir}/qmi-network"
