# The s6-rc service database, compiled at image build time.
#
# Every service recipe ships its own fragment into
# ${sysconfdir}/s6-rc/source/<service>/, so the set the compiled
# database must cover only exists once the rootfs holds every installed
# package. That makes the rootfs the only place the compile can run: a
# build-time compile in any single recipe sees that recipe's fragments alone
# and fails the moment the shared `default` bundle names a service from another
# recipe ("undefined service name"). /etc/s6-rc/compiled is therefore an
# image-generated file (no package owns it), like the /var/log symlink in
# scootie-volatile-paths.inc.
#
# The `default` bundle contents are generated here from the fragments the
# rootfs actually holds, so a bundle entry can never name an uninstalled
# service: a service is in the bundle exactly when its fragment is installed.
#
# Consequences that are the point of running it here:
#   * a bundle entry with no installed fragment is now impossible to author —
#     the generation and the compile read the same directory;
#   * every installed fragment is compiled and supervised. The only automatic
#     boot exception is scootie-ppp, controlled by scootie-link according to board
#     role and dashboard power;
#   * the database always matches exactly the services the board installed.

# s6-rc-compile is a host tool. Declared the way image_types declares its
# mkfs helpers: a native recipe staged by do_populate_sysroot for do_rootfs,
# then called from PATH.
do_rootfs[depends] += "s6-rc-native:do_populate_sysroot"

# The applet gate: one multicall binary, so every `/usr/bin/scootie-<applet>` a
# shipped file execs must be a symlink the applet package installed. A board
# preset that drops an applet while a fragment/udev rule/ppp hook/bench script
# still names it would otherwise build cleanly and fail at runtime — the exact
# class the split into `scootie-applets` made possible.
#
# One list, not two: a token only counts when its name is a manifest applet
# (`applets.toml`), which is also what exempts the real helper binaries —
# scootie-run-limits, scootie-bus-ready, scootie-early, scootie-hwclock,
# scootie-grow-data, scootie-restart-delay, scootie-gpsd-device,
# scootie-ui-fbcon-unbind, scootie-ui-prefetch*, scootie-dbus-system,
# scootie-installer, scootie-firstboot — without an allowlist to keep true.
#
# Order: this runs *before* scootie_s6_rc_compile (below), so a dropped applet
# fails here naming the file and applet, not later as an s6-rc compile error
# about an executable no package ships. The compile itself is unchanged.
SCOOTIE_APPLET_MANIFEST ?= "${THISDIR}/../../../scootie/applets.toml"

ROOTFS_POSTPROCESS_COMMAND:append = " scootie_applet_links;"
scootie_applet_links() {
    # Guard: only an image that ships the supervisor database and the multicall
    # binary can have applet references to check. The ramdisk carries neither;
    # an image without the applets (the bootstrap split noted in the bootstrap
    # recipes) has no symlinks to compare against.
    [ -d ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source ] || return 0
    [ -f ${IMAGE_ROOTFS}${bindir}/scootie ] || return 0

    # Manifest applet names, textually: the build host's python may be 3.10, so
    # no tomllib. The headings are the only place names are declared.
    applets=$(sed -n 's/^\[applets\.\([a-z][a-z-]*\)\]$/\1/p' \
        ${SCOOTIE_APPLET_MANIFEST} | tr '\n' ' ')
    [ -n "$applets" ] || bbfatal "scootie applet gate: no applet names parsed from ${SCOOTIE_APPLET_MANIFEST} — the manifest moved or changed shape"

    # The installed files that can exec an applet. Fragments are the required
    # half; the udev/ppp/bench-script half exists because scootie-link runs from
    # ppp/ip-{up,down}.d and udev/9x-scootie-usb0*.rules, and scootie-broker
    # from dbc-standalone.sh — an override that dropped `link` would otherwise
    # pass the image and fail on the board.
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
        # `expr`, not `$((...))`: bitbake's shell parser (not /bin/sh) reads
        # this function and rejects arithmetic expansion with
        # NotImplementedError: $(( . Command substitution is supported.
        scanned=$(expr ${scanned} + 1)
        # The path without the rootfs prefix, for messages. `sed`, not a
        # nested parameter expansion: bitbake's parser reads this function.
        rel=$(echo "$f" | sed "s|^${IMAGE_ROOTFS}||")
        for tok in $(grep -o '/usr/bin/scootie-[a-z-]*' "$f" 2>/dev/null | sort -u); do
            name=${tok#/usr/bin/scootie-}
            case " $applets " in
                *" $name "*) ;;
                *) continue ;;   # a helper binary, not a manifest applet
            esac
            case " $seen " in
                *" $name "*) ;;
                *) seen="$seen $name" ;;
            esac
            # `-L`, not `-f`: a regular per-applet file means something still
            # builds the old one-binary-per-applet layout, and a missing path
            # means the applet was not selected. The target matters too: the
            # contract is that every applet symlink resolves to the one
            # multicall binary, so a link to anything else (a leftover
            # standalone binary, a stale name) must fail as loudly as a
            # missing one. `readlink` rather than `-e`: the last component is
            # deliberately not followed, so a link to a missing file fails
            # here too instead of passing as "exists".
            link=${IMAGE_ROOTFS}${bindir}/scootie-$name
            if [ ! -L "$link" ]; then
                bbfatal "scootie applet gate: ${rel} execs ${tok}, but ${bindir}/scootie-$name is not a symlink — applet '$name' is in scootie/applets.toml but not selected by SCOOTIE_APPLETS for ${MACHINE} (or nothing installed it), so that file would fail at runtime"
            fi
            target=$(readlink "$link")
            # Relative `scootie`, or the absolute ${bindir}/scootie; both end in
            # the multicall binary's basename, and nothing else may.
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
    # Only an image that ships the supervisor has anything to compile; the
    # ramdisk initramfs does not (it carries busybox, /init and /ramdisk.conf).
    [ -d ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source ] || return 0

    # Generate the `default` bundle from the installed service fragments (PPP
    # is explicitly power-controlled below), so per-board services such as
    # `scootie-ui` or MDB-only daemons appear only in images that install them.
    # directory under source/ that is not itself a bundle is a service; its
    # longrun/oneshot type is whatever its own `type` file ships (untouched
    # here). The bundle's own directory is excluded. Regenerated from scratch,
    # so a re-run over a reused rootfs cannot inherit or double entries.
    contents=${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source/default/contents
    if [ -d ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source/default ]; then
        : > "$contents"
        for frag in ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source/*; do
            [ -d "$frag" ] || continue
            name=${frag##*/}
            [ "$name" = default ] && continue
            # PPP is supervised from boot but started by scootie-link: immediately
            # on DBC, only with dashboard power on MDB. Starting it here would
            # open the MDB UART against an unpowered DBC.
            [ "$name" = scootie-ppp ] && continue
            [ "$(cat "$frag/type" 2>/dev/null)" = bundle ] && continue
            printf '%s\n' "$name" >> "$contents"
        done
    fi

    # Every fragment's executable scripts, chmod'd over the *union*. A recipe
    # only ever sees its own fragment, and its `chmod` names `run`/`up`; the
    # `finish` scripts added for restart pacing (P0-7) are installed by a dozen
    # packages and would otherwise arrive 0644 from `cp -a`, which is a finish
    # s6-supervise cannot exec and therefore no pacing at all. The compiled
    # database carries the mode bit, so this is the last point it can be set.
    # `-type f` deliberately skips a symlinked finish (a symlink's mode is not
    # used; its target must already be executable).
    find ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source -mindepth 2 -maxdepth 2 \
        -type f \( -name run -o -name up -o -name finish \) \
        -exec chmod 0755 {} +

    # s6-rc-compile refuses an existing destination directory, and a re-run of
    # do_rootfs over a reused rootfs must not inherit a stale database.
    rm -rf ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/compiled
    # Same gate the build used to run, now over the complete set: a malformed
    # fragment or an unresolvable bundle fails the image build here. Stated as
    # an explicit failure: an image-time gate that does not stop the build
    # would be the very defect class this replaced.
    s6-rc-compile -v 2 ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/compiled \
        ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source \
    || bbfatal "s6-rc database did not compile over ${IMAGE_ROOTFS}${sysconfdir}/s6-rc/source: a bundle entry names a service no installed package ships"
}
