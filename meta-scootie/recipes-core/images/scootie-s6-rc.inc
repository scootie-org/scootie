# Compile the s6-rc database during do_rootfs once all service fragments are installed.
do_rootfs[depends] += "s6-rc-native:do_populate_sysroot"

# Verify every /usr/bin/scootie-<applet> referenced in shipped scripts/rules has
# a matching symlink to the multicall binary before compiling the s6-rc database.
SCOOTIE_APPLET_MANIFEST ?= "${THISDIR}/../../../scootie/applets.toml"

ROOTFS_POSTPROCESS_COMMAND:append = " scootie_applet_links;"
scootie_applet_links() {
    [ -d ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source ] || return 0
    [ -f ${IMAGE_ROOTFS}${bindir}/scootie ] || return 0

    applets=$(sed -n 's/^\[applets\.\([a-z][a-z-]*\)\]$/\1/p' \
        ${SCOOTIE_APPLET_MANIFEST} | tr '\n' ' ')
    [ -n "$applets" ] || bbfatal "scootie applet gate: no applet names parsed from ${SCOOTIE_APPLET_MANIFEST} — the manifest moved or changed shape"

    scanned=0
    seen=
    for f in \
        ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source/*/run \
        ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source/*/up \
        ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source/*/down \
        ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source/*/finish \
        ${IMAGE_ROOTFS}${sysconfdir}/udev/rules.d/*.rules \
        ${IMAGE_ROOTFS}${sysconfdir}/ppp/ip-up.d/* \
        ${IMAGE_ROOTFS}${sysconfdir}/ppp/ip-down.d/* \
        ${IMAGE_ROOTFS}${bindir}/dbc-standalone.sh; do
        [ -f "$f" ] || continue
        # BitBake's shell parser rejects $((...)) arithmetic expansion; use expr.
        scanned=$(expr ${scanned} + 1)
        rel=$(echo "$f" | sed "s|^${IMAGE_ROOTFS}||")
        for tok in $(grep -o '/usr/bin/scootie-[a-z-]*' "$f" 2>/dev/null | sort -u); do
            name=${tok#/usr/bin/scootie-}
            case " $applets " in
                *" $name "*) ;;
                *) continue ;;
            esac
            case " $seen " in
                *" $name "*) ;;
                *) seen="$seen $name" ;;
            esac
            link=${IMAGE_ROOTFS}${bindir}/scootie-$name
            if [ ! -L "$link" ]; then
                bbfatal "scootie applet gate: ${rel} execs ${tok}, but ${bindir}/scootie-$name is not a symlink — applet '$name' is in scootie/applets.toml but not selected by SCOOTIE_APPLETS for ${MACHINE} (or nothing installed it), so that file would fail at runtime"
            fi
            target=$(readlink "$link")
            case ${target##*/} in
                scootie) ;;
                *) bbfatal "scootie applet gate: ${rel} execs ${tok}, but ${bindir}/scootie-$name points at ${target}, not scootie — the applet symlinks must resolve to the ${bindir}/scootie multicall binary, or that file would run something else at runtime" ;;
            esac
        done
    done
    bbnote "scootie applet gate: $(echo ${seen} | wc -w) referenced applets across ${scanned} scanned files all have ${bindir}/scootie-<applet> symlinks"
}

ROOTFS_POSTPROCESS_COMMAND:append = " scootie_s6_rc_compile;"
scootie_s6_rc_compile() {
    [ -d ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source ] || return 0

    # Populate the `default` bundle from installed non-bundle fragments (excluding
    # scootie-ppp, which scootie-link starts on demand based on board role/power).
    contents=${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source/default/contents
    if [ -d ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source/default ]; then
        : > "$contents"
        for frag in ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source/*; do
            [ -d "$frag" ] || continue
            name=${frag##*/}
            [ "$name" = default ] && continue
            [ "$name" = scootie-ppp ] && continue
            [ "$(cat "$frag/type" 2>/dev/null)" = bundle ] && continue
            printf '%s\n' "$name" >> "$contents"
        done
    fi

    # Synthesize the default restart-delay finish for longruns without a custom one.
    for frag in ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source/*; do
        [ -d "$frag" ] || continue
        if [ "$(cat "$frag/type" 2>/dev/null)" = "longrun" ] && [ ! -e "$frag/finish" ]; then
            printf '#!/bin/sh\nexec /usr/bin/scootie-restart-delay "$@"\n' > "$frag/finish"
        fi
    done
    find ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source -mindepth 2 -maxdepth 2 \
        -type f \( -name run -o -name up -o -name finish \) \
        -exec chmod 0755 {} +

    rm -rf ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/compiled
    s6-rc-compile -v 2 ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/compiled \
        ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source \
    || bbfatal "s6-rc database did not compile over ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source: a bundle entry names a service no installed package ships"
}
