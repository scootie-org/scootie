SUMMARY = "scootie-ecu — Bosch/Votol motor controller service on the Scootie bus"
DESCRIPTION = "Reads the motor controller off can0 (125 kbit/s) and publishes \
decoded fields as the engine-ecu hash — voltage, current, rpm, speed, odometer, \
KERS/regen policy, fault set (engine-ecu:fault), and fault events (events:faults)."

inherit scootie-s6-service
