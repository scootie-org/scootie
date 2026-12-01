SUMMARY = "Fade and cue data for the PWM-LED driver"
DESCRIPTION = "Curve data loaded into the imx-pwm-led driver so PLAY_FADE and \
PLAY_CUE work. The Rust pwm backend and the DBC blinker mirror both read these \
files from /usr/share/led-curves."
LICENSE = "CLOSED"
LIC_FILES_CHKSUM = ""

CURVE_DIR = "/usr/share/led-curves"

SRC_URI = " \
    file://cues \
    file://fades \
"

do_install() {
    install -d ${D}${CURVE_DIR}/cues
    install -d ${D}${CURVE_DIR}/fades
    install -m 0644 ${UNPACKDIR}/cues/* ${D}${CURVE_DIR}/cues/
    install -m 0644 ${UNPACKDIR}/fades/* ${D}${CURVE_DIR}/fades/
}

FILES:${PN} = " \
    ${CURVE_DIR}/cues \
    ${CURVE_DIR}/fades \
"
