SUMMARY = "scootie-keycard — NFC card authentication and role management service"
DESCRIPTION = "Reads PN7150 tags on /dev/pn5xx_i2c2, resolves card roles from \
the credential settings held by the broker (keycard.masters, keycard.authorized, \
keycard.phone-keys), publishes the transient authentication hash, and drives \
ring/learn LED feedback over the bus."

inherit scootie_s6_service
