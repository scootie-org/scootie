SUMMARY = "scootie-mapstore — s6 supervision for the BLE map update service"
DESCRIPTION = "Ships the s6-rc longrun that runs the scootie-mapstore service \
on the DBC. The applet and its /usr/bin/scootie-mapstore symlink come from \
scootie-applets; this package provides the supervision contract: bus and map \
view readiness, log directory, CPU/memory limits, and restart policy."
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

inherit scootie_s6_service

# The service consumes BLE map range sessions from the bus and mutates the
# active map slots under /data/maps/active; it must start after the broker is
# ready and the map view resolver has run.
RDEPENDS:${PN} += " scootie-maps s6 busybox"
