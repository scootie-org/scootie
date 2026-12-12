SUMMARY = "scootie DBC image — the dashboard computer"
LICENSE = "CC-BY-NC-SA-4.0"

inherit core-image

IMAGE_FEATURES = " \
    allow-empty-password \
    allow-root-login \
    empty-root-password \
    post-install-logging \
    ssh-server-dropbear \
"

IMAGE_INSTALL = "packagegroup-scootie-base"
IMAGE_INSTALL:append = " libubootenv-bin"
IMAGE_INSTALL:append = " boot-assets"
IMAGE_INSTALL:append = " scootie-ui scootie-drm-holder"
IMAGE_INSTALL:append = " scootie-maps valhalla prime-server scootie-valhalla"

require scootie-slot-payload.inc

# Required by mender-dataimg -> mender-bootstrap-artifact.bbclass.
MENDER_ARTIFACT_NAME = "scootie-${MACHINE}-${SCOOTIE_VERSION}"

require scootie-volatile-paths.inc
require scootie-hwclock-seed.inc
require scootie-s6-rc.inc
# Last: checks the compiled s6-rc database generated above.
require scootie-build-host-paths.inc
