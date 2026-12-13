# Strip compromised eMudhra/emSign roots and the cross-signing Comodo AAA root
# (DSA-6572-1 / Mozilla NSS 3.131.1) before packaging and rootfs bundle generation.
do_install:append() {
    if [ -d "${D}${datadir}/ca-certificates" ]; then
        find "${D}${datadir}/ca-certificates" -type f \
            \( -iname '*emsign*' -o -iname '*emudhra*' -o -name 'Comodo_AAA_Services_root.crt' \) \
            -delete
    fi

    if [ -f "${D}${sysconfdir}/ca-certificates.conf" ]; then
        sed -i -E '/(emSign|eMudhra|Comodo_AAA_Services_root)/Id' \
            "${D}${sysconfdir}/ca-certificates.conf"
    fi

    if [ -d "${D}${sysconfdir}/ssl/certs" ]; then
        find "${D}${sysconfdir}/ssl/certs" \( -type f -o -type l \) \
            \( -iname '*emsign*' -o -iname '*emudhra*' -o -iname '*comodo_aaa_services*' \) \
            -delete
        # Clean up any hash symlinks left dangling by removed cert links.
        find "${D}${sysconfdir}/ssl/certs" -xtype l -delete

        # Target packages run update-ca-certificates in pkg_postinst at do_rootfs;
        # native/nativesdk builds pre-generate ca-certificates.crt during do_install,
        # so regenerate cleanly if a bundle is already present.
        if [ -f "${D}${sysconfdir}/ssl/certs/ca-certificates.crt" ] && [ -x "${D}${sbindir}/update-ca-certificates" ]; then
            SYSROOT="${D}" "${D}${sbindir}/update-ca-certificates" --fresh
        fi
    fi
}
