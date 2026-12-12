SUMMARY = "scootie-pm — suspend/hibernate guards and the power:inhibits set protocol"
DESCRIPTION = "Scootie power-management service: power-management FSM \
(suspend/hibernate/reboot with priority rules), the power:inhibits \
suspend-inhibitor set, the wake-timer arm-and-ACK handshake, the idle \
hibernation timer, and cron-scheduled hibernation with time-sync gating and \
clock-jump resilience."

inherit scootie-s6-service
