# Volatile paths, shared by every image.
#
# /run must exist as a directory in the rootfs, because the supervisor mounts
# its tmpfs there before anything else runs; and /var/log is a symlink onto the
# volatile side so that no writer ever touches the image, which is what makes
# the same file work on a read-only squashfs root. Required by all four images,
# so it lives here once.
#
# chronyd's driftfile. The stock /etc/chrony.conf names
# `driftfile /var/lib/chrony/drift`, but the image's /var/lib is on the
# read-only squashfs and the directory is not even shipped — chrony relies on
# the sysvinit `volatiles` mechanism
# (`/etc/default/volatiles/00_runtime_chrony_dirs`, `d root root 0755
# /var/lib/chrony none`), which this image's s6 init does not run. So chronyd
# could never write the drift file.
#
# Redirect `/var/lib/chrony` onto the volatile side (`/var/volatile/chrony`)
# via a symlink so chronyd can write its drift file on a read-only rootfs
# without modifying `/etc/chrony.conf` (`driftfile /var/lib/chrony/drift`).
# Nothing is installed under the target here because `/var/volatile` is a tmpfs
# mounted by `/init` before `switch_root`; `scootie-early` creates the
# directory at boot.
# directory placed here would be hidden at boot. `scootie-early` creates
# /var/volatile/chrony at run time instead (its volatile-dirs mkdir), and
# `scootie-chrony/dependencies` is `scootie-early`, a oneshot — so it exists before
# chronyd starts, on both rootfs forms.

ROOTFS_POSTPROCESS_COMMAND:append = " scootie_volatile_paths;"
scootie_volatile_paths() {
    install -d ${IMAGE_ROOTFS}/run
    install -d ${IMAGE_ROOTFS}/var/volatile/log
    install -d ${IMAGE_ROOTFS}/var/volatile/tmp
    rm -rf ${IMAGE_ROOTFS}/var/log
    ln -s /var/volatile/log ${IMAGE_ROOTFS}/var/log

    # chronyd's driftfile directory, resolving onto the volatile side.
    # The directory itself is created at run time by scootie-early because a
    # tmpfs is mounted over /var/volatile at boot.
    rm -rf ${IMAGE_ROOTFS}/var/lib/chrony
    ln -s /var/volatile/chrony ${IMAGE_ROOTFS}/var/lib/chrony

    # Volatile /etc/shadow so the MDB root password persisted under
    # /data/scootie/root-password.hash can be applied into tmpfs (/run/shadow)
    # on boot and updated at runtime without ever touching the read-only
    # squashfs rootfs.
    if [ -f ${IMAGE_ROOTFS}/etc/shadow ] && [ ! -L ${IMAGE_ROOTFS}/etc/shadow ]; then
        mv ${IMAGE_ROOTFS}/etc/shadow ${IMAGE_ROOTFS}/etc/shadow.default
    elif [ ! -f ${IMAGE_ROOTFS}/etc/shadow.default ]; then
        awk -F: '{ if ($1 == "root") print "root::0:0:99999:7:::"; else print $1 ":!:0:0:99999:7:::"; }' \
            ${IMAGE_ROOTFS}/etc/passwd > ${IMAGE_ROOTFS}/etc/shadow.default
    fi
    chmod 0600 ${IMAGE_ROOTFS}/etc/shadow.default
    # Ensure glibc / Dropbear / login consult /etc/shadow for root (pw_passwd="x").
    sed -i 's/^root:[^:]*:/root:x:/' ${IMAGE_ROOTFS}/etc/passwd
    rm -f ${IMAGE_ROOTFS}/etc/shadow
    ln -s /run/shadow ${IMAGE_ROOTFS}/etc/shadow
}
