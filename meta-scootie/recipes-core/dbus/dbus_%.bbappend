# Only a supervised system bus is needed; no session bus or auto-activation.
PACKAGECONFIG:class-target = "message-bus"
RDEPENDS:${PN}:remove:class-target = "${PN}-tools"

# sysvinit is still an OE backfilled feature; never ship a second startup path
# or session/cleanup commands with the system daemon managed by s6.
INHIBIT_UPDATERCD_BBCLASS:class-target = "1"
do_install:append:class-target() {
    rm -f ${D}${sysconfdir}/init.d/dbus-1 \
          ${D}${sysconfdir}/default/volatiles/99_dbus \
          ${D}${bindir}/dbus-launch \
          ${D}${bindir}/dbus-run-session \
          ${D}${bindir}/dbus-cleanup-sockets
}
