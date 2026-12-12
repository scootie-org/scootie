/*
 * drm-holder — hold /dev/dri/cardN open to suppress drm_fb_helper_lastclose().
 *
 * When the last userspace DRM client closes its fd, imx-drm runs a full modeset
 * back to fbdev emulation, causing a visible panel resync flash on the DBC.
 * Holding any open fd keeps dev->open_count > 0 so lastclose never runs.
 *
 * Because the first opener automatically becomes DRM master, we immediately
 * call DRM_IOCTL_DROP_MASTER so scootie-ui can acquire master (EINVAL means
 * another client opened first, which is equally fine). If `-n <fd>` is given,
 * we write a newline to `<fd>` and close it for s6 readiness notification once
 * the node is held and master is dropped.
 *
 * Usage: drm-holder [-n <fd>] [/dev/dri/cardN]   (default: /dev/dri/card1)
 */

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

/* <drm/drm.h>: DRM_IOCTL_DROP_MASTER = _IO('d', 0x1f), defined locally to avoid libdrm. */
#define DRM_IOCTL_DROP_MASTER _IO('d', 0x1f)

static int parse_fd(const char *arg) {
    char *end = NULL;
    errno = 0;
    long val = strtol(arg, &end, 10);
    if (errno != 0 || end == arg || *end != '\0' || val < 0 || val > INT_MAX)
        return -1;
    return (int)val;
}

int main(int argc, char **argv) {
    int notify_fd = -1;
    const char *path = "/dev/dri/card1";
    int i = 1;

    if (i < argc && strcmp(argv[i], "-n") == 0) {
        if (i + 1 >= argc) return 2;
        notify_fd = parse_fd(argv[i + 1]);
        if (notify_fd < 0) return 2;
        i += 2;
    }
    if (i < argc) {
        path = argv[i++];
    }
    if (i < argc) return 2;

    int fd = open(path, O_RDWR | O_CLOEXEC);
    if (fd < 0) return 1;

    if (ioctl(fd, DRM_IOCTL_DROP_MASTER) < 0 && errno != EINVAL)
        perror("drm-holder: DRM_IOCTL_DROP_MASTER");

    if (notify_fd >= 0) {
        const char nl = '\n';
        ssize_t n;
        do {
            n = write(notify_fd, &nl, 1);
        } while (n < 0 && errno == EINTR);
        if (n != 1)
            perror("drm-holder: notify write");
        close(notify_fd);
    }

    sigset_t mask;
    sigfillset(&mask);
    sigdelset(&mask, SIGTERM);
    sigdelset(&mask, SIGINT);
    sigprocmask(SIG_SETMASK, &mask, NULL);

    for (;;) pause();
    return 0;
}
