SUMMARY = "scootie ramdisk /init — boots the OS squashfs out of the A/B slot"
DESCRIPTION = "Initramfs /init for both boards: mounts the selected A/B rootfs \
slot read-only (named by U-Boot in the `root=` boot argument), loop-mounts the \
os.squashfs it carries as the real root, sets up the volatile tmpfs dirs, \
mounts the early persistence store, moves the pseudo-filesystems into the new \
root so the hand-over cannot orphan them, and switch_roots into the supervisor."
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

SRC_URI = "file://init"

S = "${UNPACKDIR}"

RDEPENDS:${PN} = "busybox"

do_install() {
    install -d ${D}
    install -m 0755 ${S}/init ${D}/init
}

FILES:${PN} = "/init"
