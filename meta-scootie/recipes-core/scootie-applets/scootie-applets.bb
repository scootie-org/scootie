SUMMARY = "scootie-applets — the multicall binary and its /usr/bin/scootie-<applet> links"
DESCRIPTION = "The recipe that compiles the Rust workspace for a normal image. A \
single `scootie` binary carries every applet named in SCOOTIE_APPLETS, selected \
from scootie/applets.toml as Cargo `applet-*` features, and each selected applet \
gets a relative `scootie-<applet>` symlink beside it. The per-service recipes \
ship only their supervision contract, tooling and runtime dependencies. The \
build body is shared with scootie-applets-bootstrap through \
scootie-applets.inc; this recipe owns the board preset and that one owns the \
installer's fixed four."
HOMEPAGE = ""
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

# The applet set per board preset — the *selection*, not the meanings: which
# crate, feature and s6 service each name means is `applets.toml`'s job, and the
# parse fails when a selected name is absent from the manifest or when a
# manifest feature is not `applet-<name>`.
#
# The override is the board-role alias `mdb`/`dbc`, which each machine conf puts
# in MACHINEOVERRIDES (`scootie-dbc-rpi4` is a DBC board). A build that matches
# neither leaves SCOOTIE_APPLETS empty, which the parse turns into a fatal
# error instead of an empty binary.
SCOOTIE_APPLETS:mdb ?= "broker cli link update alarm battery bluetooth ecu keycard modem motion pm uplink vehicle"
SCOOTIE_APPLETS:dbc ?= "broker cli link update ui"
SCOOTIE_APPLETS ?= ""

require ./scootie-applets.inc

# One multicall package per image. A bootstrap image installs
# scootie-applets-bootstrap — the four base applets, whose binary needs none of
# this package's board-preset libraries — and both own /usr/bin/scootie, so they
# must never share a rootfs.
RCONFLICTS:${PN} = "scootie-applets-bootstrap"
