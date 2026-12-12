SUMMARY = "scootie-vehicle — vehicle state machine, GPIO/LED, and usb0 gate service"
DESCRIPTION = "Hub state machine (stand-by / parked / hop-on / ready-to-drive / \
waiting-seatbox / shutting-down), GPIO and LED actions, DBC power rail, and \
usb0 boot failsafe gate. Publishes vehicle.* and system.dashboard-power (which \
gates the ppp link), and consumes the scooter:* command queues."

inherit scootie-s6-service

SCOOTIE_S6_FRAGMENTS = "scootie-vehicle scootie-usb0-failsafe"

RDEPENDS:${PN} += "led-curves iproute2"
