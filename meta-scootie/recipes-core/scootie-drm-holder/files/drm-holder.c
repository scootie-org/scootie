/*
 * drm-holder — keep /dev/dri/cardN open to suppress lastclose modeset.
 *
 * When the last userspace DRM client closes its fd, the kernel's fb helper
 * runs drm_fb_helper_lastclose(), which does a full modeset back to the
 * fbdev-emulation mode. On the DBC (imx-drm, DPI-1 480x480) that modeset
 * manifests as a visible "no-signal" flash — the panel loses sync during
 * CRTC disable → reprogram → enable.
 *
 * Holding any fd on the primary DRM node keeps dev->open_count above zero,
 * so lastclose never runs. We don't need to be master; a plain open is
 * enough.
 *
 * NOTE: the comment above says we don't need master, but the
 * open() itself makes the FIRST client master. Because this service runs
 * before the UI, it explicitly drops master via DRM_IOCTL_DROP_MASTER so the
 * UI's libseat/backend would be locked out of every privileged ioctl (EPERM:
 * set_crtc, page flip, present). The holder therefore drops master right
 * after the open — the fd stays open and dev->open_count stays above zero,
 * which is the whole point — so the UI can take master. EINVAL means we were
 * not master (the UI opened first): that is the desired state too.
 *
 * Invariant: a helper that holds the node must not hold master.
 *
 * Usage: drm-holder [/dev/dri/cardN]   (default: /dev/dri/card1)
 */

#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <sys/ioctl.h>
#include <unistd.h>

/* <drm/drm.h>: #define DRM_IOCTL_DROP_MASTER DRM_IO(0x1f), DRM_IO(nr) =
 * _IO('d', nr). Defined locally so this helper does not link libdrm. */
#define DRM_IOCTL_DROP_MASTER _IO('d', 0x1f)

int main(int argc, char **argv) {
    const char *path = (argc > 1) ? argv[1] : "/dev/dri/card1";
    int fd = open(path, O_RDWR | O_CLOEXEC);
    if (fd < 0) return 1;

    /* Relinquish DRM master; the open fd is what suppresses lastclose.
     * EINVAL = we were not master: fine. Any other error is left to the
     * caller's log; never close the fd over it. */
    if (ioctl(fd, DRM_IOCTL_DROP_MASTER) < 0 && errno != EINVAL)
        perror("drm-holder: DRM_IOCTL_DROP_MASTER");

    sigset_t mask;
    sigfillset(&mask);
    sigdelset(&mask, SIGTERM);
    sigdelset(&mask, SIGINT);
    sigprocmask(SIG_SETMASK, &mask, NULL);

    for (;;) pause();
    return 0;
}
