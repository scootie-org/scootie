SUMMARY = "scootie-battery — dual battery slot NFC monitoring service"
DESCRIPTION = "Monitors battery:0 and battery:1 through their PN7150 NFC readers \
and publishes present/state/voltage/charge/temperature/faults as bus state, \
along with fault sets (battery:N:fault) and fault events (events:faults)."

inherit scootie-s6-service
