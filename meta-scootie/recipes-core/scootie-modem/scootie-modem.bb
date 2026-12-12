SUMMARY = "scootie-modem — modem policy, uplink and GPS for the MDB"
DESCRIPTION = "ModemManager owns the SIM7100E QMI/AT protocol and bearer lifecycle. \
The Rust service owns power, SIM/APN policy, SMS, IP addressing, routes, DNS, \
reconnect, usage accounting and GPS. NetworkManager is not installed."

inherit scootie_s6_service

RDEPENDS:${PN} += "scootie-gpsd scootie-modemmanager mobile-broadband-provider-info"
