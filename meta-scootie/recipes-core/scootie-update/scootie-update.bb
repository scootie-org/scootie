SUMMARY = "scootie-update — OTA update service on the Scootie bus"
DESCRIPTION = "Orchestrates A/B slot updates per board: stages the release \
.swu, verifies its SHA-256, selects the inactive slot, runs SWUpdate against \
the loopback range server, then flips mender_boot_part and reboots into the \
commit gate. Uses zchunk + SWUpdate's delta handler against the active slot."

inherit scootie-s6-service

RDEPENDS:${PN} += "swupdate zchunk dropbear"
