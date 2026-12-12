# Fail do_rootfs if any regular file in the rootfs contains build-host paths
# (e.g. s6-rc compiled database libexec paths or ELF DT_RUNPATH).
# Require this *after* scootie-s6-rc.inc so the compiled s6-rc DB is checked.

SCOOTIE_BUILD_HOST_PATH_CHECK ?= "${THISDIR}/files/check-build-host-paths.sh"

ROOTFS_POSTPROCESS_COMMAND:append = " scootie_check_build_host_paths;"
scootie_check_build_host_paths() {
    if ! sh ${SCOOTIE_BUILD_HOST_PATH_CHECK} ${IMAGE_ROOTFS} ${TMPDIR}; then
        bbfatal "the image carries a build-host path (listed above): it names a directory that exists only on the build host, so whatever reads it fails on the board — see meta-scootie/recipes-core/images/scootie-build-host-paths.inc"
    fi
}
