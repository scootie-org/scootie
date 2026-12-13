# Wire writable runtime paths onto tmpfs mounts so the OS runs on a read-only
# squashfs rootfs (/var/log -> /var/volatile/log, /var/lib/chrony -> /var/volatile/chrony,
# /etc/shadow -> /run/shadow). Target dirs under /var/volatile are created by scootie-early.

ROOTFS_POSTPROCESS_COMMAND:append = " scootie_volatile_paths;"
scootie_volatile_paths() {
    # Ensure every mountpoint ramdisk /init mounts onto the read-only squashfs exists.
    install -d \
        ${IMAGE_ROOTFS}/proc \
        ${IMAGE_ROOTFS}/sys \
        ${IMAGE_ROOTFS}/dev \
        ${IMAGE_ROOTFS}/data \
        ${IMAGE_ROOTFS}/run \
        ${IMAGE_ROOTFS}/var/volatile/log \
        ${IMAGE_ROOTFS}/var/volatile/tmp
    install -d -m 1777 ${IMAGE_ROOTFS}/tmp
    rm -rf ${IMAGE_ROOTFS}/var/log
    ln -s /var/volatile/log ${IMAGE_ROOTFS}/var/log

    rm -rf ${IMAGE_ROOTFS}/var/lib/chrony
    ln -s /var/volatile/chrony ${IMAGE_ROOTFS}/var/lib/chrony

    # Volatile /etc/shadow so MDB root password updates apply to /run/shadow without touching squashfs.
    if [ -f ${IMAGE_ROOTFS}/etc/shadow ] && [ ! -L ${IMAGE_ROOTFS}/etc/shadow ]; then
        mv ${IMAGE_ROOTFS}/etc/shadow ${IMAGE_ROOTFS}/etc/shadow.default
    elif [ ! -f ${IMAGE_ROOTFS}/etc/shadow.default ]; then
        awk -F: '{ if ($1 == "root") print "root::0:0:99999:7:::"; else print $1 ":!:0:0:99999:7:::"; }' \
            ${IMAGE_ROOTFS}/etc/passwd > ${IMAGE_ROOTFS}/etc/shadow.default
    fi
    chmod 0600 ${IMAGE_ROOTFS}/etc/shadow.default
    sed -i 's/^root:[^:]*:/root:x:/' ${IMAGE_ROOTFS}/etc/passwd
    rm -f ${IMAGE_ROOTFS}/etc/shadow
    ln -s /run/shadow ${IMAGE_ROOTFS}/etc/shadow
}
