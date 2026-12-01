SUMMARY = "scootie-bus — the typed Cap'n Proto state/RPC broker (one process per board)"
DESCRIPTION = "The broker that replaces the datastore and owns the global \
settings capability. The `broker` applet is compiled into the multicall \
binary by scootie-applets; this recipe ships the settings schema and the bus's \
runtime dependencies."
HOMEPAGE = ""
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

# The `broker` and `cli` applets are both in the multicall binary now (scootie
# dispatches on argv[0], so the s6 fragment's `/usr/bin/scootie-broker` resolves
# through the symlink). The old two `--bin` flags therefore have no counterpart:
# there is no compile in this recipe at all.
#
# The settings schema is still a monorepo file installed read-only: it is the
# contract the broker publishes and validates against, not a build input. There
# is no `S` here (no compilation, no unpack of the workspace), so the path is
# resolved explicitly. Read-only, one file, never a build-time dependency.
SCOOTIE_WS = "${@os.path.normpath(d.getVar('THISDIR') + '/../../../scootie')}"

# The multicall binary and this recipe's /usr/bin/scootie-broker and
# /usr/bin/scootie-cli symlinks.
RDEPENDS:${PN}:append = " scootie-applets"

do_install:append() {
    # The settings schema the broker publishes and validates against. It is a
    # contract file, installed read-only.
    install -d ${D}${datadir}/scootie
    install -m 0644 ${SCOOTIE_WS}/schema/settings.capnp ${D}${datadir}/scootie/settings.capnp
}

FILES:${PN} = "${datadir}/scootie"
