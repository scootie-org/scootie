# Image identity: the board is the variant.
#
# VERSION_ID comes from DISTRO_VERSION, which is SCOOTIE_VERSION (see
# conf/distro/scootie.conf); oe-core lowercases it (os-release.bb:46-53).
# VARIANT_ID is the full MACHINE (e.g. scootie-mdb, scootie-dbc), so
# scootie-link can publish it to `version:<board>` and the updater can select the
# matching release asset.
VARIANT_ID = "${MACHINE}"
VARIANT = "${@d.getVar('MACHINE').upper()}"

# Add both fields to /etc/os-release. Without this append the recipe emits the
# standard field set only, and no variant reaches the rootfs.
OS_RELEASE_FIELDS:append = " VARIANT VARIANT_ID"
