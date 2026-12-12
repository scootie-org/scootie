SUMMARY = "scootie-motion — BMX055 accelerometer/gyroscope and motion-detect service"
DESCRIPTION = "Monitors the BMX055 IMU over /dev/i2c-1, publishes motion \
state and alarm triggers on the bus, and serves the motion.prepare-hibernation \
RPC to arm hardware wake interrupts before suspend."

inherit scootie_s6_service
