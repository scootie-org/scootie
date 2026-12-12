SUMMARY = "scootie-alarm — vehicle alarm arm/escalate, suspend inhibitor, and horn/hazard cues"
DESCRIPTION = "Arms and escalates the vehicle alarm, drives horn and hazard \
cues through the vehicle command queues (scooter:horn/scooter:blinker), holds \
the suspend inhibitor (power:inhibits) while active, and gates suspend on \
motion's prepare-hibernation RPC."

inherit scootie_s6_service
