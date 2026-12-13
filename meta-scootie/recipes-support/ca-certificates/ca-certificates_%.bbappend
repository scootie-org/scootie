# Strip compromised eMudhra/emSign roots and the cross-signing Comodo AAA root
# (DSA-6572-1 / Mozilla NSS 3.131.1) before installation and bundle generation.
do_compile:append() {
    for dir in "${S}/mozilla" "${B}/mozilla"; do
        if [ -d "${dir}" ]; then
            find "${dir}" -type f \
                \( -iname '*emsign*' -o -iname '*emudhra*' -o -name 'Comodo_AAA_Services_root.crt' \) \
                -delete
        fi
    done
}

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
}
