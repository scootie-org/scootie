//! Set the process `comm`, the name `ps`, `pidof` and `/proc/<pid>/comm` see.

/// Publish the applet name as the process `comm`.
///
/// The kernel field is `TASK_COMM_LEN` = 16 bytes *including* the NUL, so at
/// most 15 bytes survive; the copy is cut back to a UTF-8 boundary first. All
/// applet names are ASCII today, and the short ones are deliberately unchanged:
/// `scootie-ui` stays byte-identical to what `pidof scootie-ui` and the
/// `scootie-ui-prefetch` `/proc/*/comm` scan matched under the per-service
/// binaries. Longer names truncate exactly as the kernel truncated their old
/// `comm` (`scootie-bluetooth` -> `scootie-bluetoo`), so nothing that compared
/// the old binaries' `comm` starts matching differently.
pub fn set_process_name(name: &str) {
    const COMM_LEN: usize = 16;
    let mut buffer = [0u8; COMM_LEN];
    let mut end = name.len().min(COMM_LEN - 1);
    while end > 0 && !name.is_char_boundary(end) {
        end -= 1;
    }
    buffer[..end].copy_from_slice(&name.as_bytes()[..end]);
    // SAFETY: `buffer` is a live, NUL-terminated C string for the duration of
    // the call; PR_SET_NAME only reads it. Naming is cosmetic, so a refused
    // rename (e.g. a seccomp filter) is not fatal.
    unsafe {
        libc::prctl(
            libc::PR_SET_NAME,
            buffer.as_ptr() as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        );
    }
}
