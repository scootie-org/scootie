# The build-host path guard — an image that names the build host cannot ship.
#
# The failure this prevents, twice observed on 2026-10-15, both from build-time
# steps that generate content read on the board:
#
#   * the compiled s6-rc database carrying the native s6-rc-compile's staging
#     libexec path (/work/build-dbc/.../recipe-sysroot-native/usr/libexec/
#     s6-rc-oneshot-run), so every oneshot exited 111 — scootie-early included, and
#     a failing member stops the bundle, so the board sat on the kernel logo;
#   * a RUNPATH in the UI binary baked from the build tree by
#     crates/scootie-ui/build.rs.
#
# Both were found by readers of a QEMU console or of a *shipped artefact*, which
# is a long way from the build that caused them. This guard is where the build
# itself is the reader: it runs inside do_rootfs, over the rootfs every shipped
# form is built from (the ext4 slot, the DBC's os.squashfs, the ramdisk cpio), so
# a leaked path fails the build and the artefact is never deployed. It needs no
# board and no QEMU, so it holds for every image and every build dir.
#
# Why do_rootfs (ROOTFS_POSTPROCESS_COMMAND) and not a do_image guard: the rootfs
# is the one input all the image types share, so a do_image guard would have to be
# repeated per type (ext4, squashfs-zst, cpio, sdimg) and could be forgotten on a
# new one.
#
# Ordering: required *after* scootie-s6-rc.inc by the images that carry the
# supervisor, because the compiled database is where the leak lived — the guard
# has to run after the compile that writes it. It is last on purpose; moving it
# before that `require` would check the rootfs before the database exists.
#
# Scope, stated so it is not over-read: this searches the *rootfs*. Partition
# content outside it (the boot partition's u-boot, mender's data partition) is not
# searched here — those are built by their own recipes' QA, not by this image.
#
# The check can legitimately find nothing, so it proves its own search first (see
# the script's self-test), and it is a script rather than a shell fragment here so
# the same file can be run by hand over any rootfs — including an old one, which
# is how it was positive-controlled.

SCOOTIE_BUILD_HOST_PATH_CHECK ?= "${THISDIR}/files/check-build-host-paths.sh"

ROOTFS_POSTPROCESS_COMMAND:append = " scootie_check_build_host_paths;"
scootie_check_build_host_paths() {
    # Called through `sh` so the check cannot depend on the file's mode surviving
    # whatever copies the layer around; stderr is left alone (the script reports
    # its own failures there).
    if ! sh ${SCOOTIE_BUILD_HOST_PATH_CHECK} ${IMAGE_ROOTFS} ${TMPDIR}; then
        bbfatal "the image carries a build-host path (listed above): it names a directory that exists only on the build host, so whatever reads it fails on the board — see meta-scootie/recipes-core/images/scootie-build-host-paths.inc"
    fi
}
