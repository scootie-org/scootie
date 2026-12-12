SUMMARY = "scootie-uplink — cloud WebSocket bridge"
DESCRIPTION = "Scooter-side WebSocket client to uplink-server. Authenticates \
with the vehicle identifier and token, collects vehicle/modem/settings state \
off the typed bus (settings filtered through an allowlist so credentials and \
locations never leave the scooter), and publishes a full state snapshot, \
debounced telemetry deltas, a periodic resync, buffered telemetry drained on \
reconnect, and events. Reflects the session in remote-access.uplink-service \
and internet.unu-cloud, accepts cloud commands and fans them into the \
scooter:* queues. Does not own the cellular data connection (that is \
scootie-modem)."

inherit scootie_s6_service
