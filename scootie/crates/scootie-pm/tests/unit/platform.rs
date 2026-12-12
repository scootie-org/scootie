use super::*;
use crate::bus::{SCHEDULED_MARKER, WAKEUP_SOURCES};
use std::fs;

fn fake_root() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

fn platform(root: &Path) -> Platform {
    Platform::new(root.to_path_buf())
}

fn fake_power_state(root: &Path) {
    let dir = under(root, "/sys/power");
    fs::create_dir_all(&dir).expect("sys/power");
    fs::write(under(root, SYS_POWER_STATE), "").expect("state file");
}

#[test]
fn governor_wakeup_and_marker_use_the_sysroot() {
    let root = fake_root();
    let mut plat = platform(root.path());

    plat.set_governor("powersave").expect("governor");
    assert_eq!(
        fs::read_to_string(under(root.path(), SYS_CPU_GOVERNOR)).expect("governor file"),
        "powersave"
    );

    for tty in WAKEUP_SOURCES {
        plat.enable_wakeup(tty).expect("wakeup");
        assert_eq!(
            fs::read_to_string(under(
                root.path(),
                &format!("/sys/class/tty/{tty}/power/wakeup")
            ))
            .expect("wakeup file"),
            "enabled"
        );
    }

    plat.write_marker(SCHEDULED_MARKER).expect("marker write");
    assert_eq!(
        fs::read_to_string(under(root.path(), SCHEDULED_MARKER)).expect("marker file"),
        "1\n"
    );

    assert!(plat.take_marker(SCHEDULED_MARKER).expect("take 1"));
    assert!(!under(root.path(), SCHEDULED_MARKER).exists());
    assert!(!plat.take_marker(SCHEDULED_MARKER).expect("take 2"));
}

#[test]
fn missing_wake_irq_file_yields_unknown() {
    let root = fake_root();
    assert_eq!(read_wakeup_irq(root.path()), "unknown");

    fs::create_dir_all(under(root.path(), "/sys/power")).expect("sys dir");
    fs::write(under(root.path(), SYS_PM_WAKEUP_IRQ), "63\n").expect("irq file");
    assert_eq!(read_wakeup_irq(root.path()), "63");
}

#[test]
fn suspend_writes_mem_and_returns_the_wake_irq() {
    let root = fake_root();
    fake_power_state(root.path());
    fs::write(under(root.path(), SYS_PM_WAKEUP_IRQ), "45\n").expect("irq");
    let mut plat = platform(root.path());
    assert_eq!(plat.power(PowerCmd::Suspend), Ok(Some("45".to_string())));
    assert_eq!(
        fs::read_to_string(under(root.path(), SYS_POWER_STATE)).expect("state"),
        SYS_POWER_MEM
    );
}

#[test]
fn missing_suspend_state_is_reported_not_swallowed() {
    let root = fake_root();
    let mut plat = platform(root.path());
    assert!(matches!(
        plat.power(PowerCmd::Suspend),
        Err(PlatformError::Io(_))
    ));
}

#[test]
fn poweroff_and_reboot_run_the_s6_command_under_the_sysroot() {
    let _guard = crate::TEST_SCRIPT_EXEC_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let root = fake_root();
    let sbin = under(root.path(), "/sbin");
    fs::create_dir_all(&sbin).expect("sbin");
    for (name, cmd) in [
        ("poweroff", PowerCmd::PowerOff),
        ("reboot", PowerCmd::Reboot),
    ] {
        let script = sbin.join(name);
        let marker = root.path().join(format!("{name}.ran"));
        fs::write(&script, format!("#!/bin/sh\ntouch {}\n", marker.display())).expect("script");
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
        let mut plat = platform(root.path());
        assert_eq!(plat.power(cmd), Ok(None), "{name}");
        for _ in 0..100 {
            if marker.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(marker.exists(), "{name} did not run");
    }
}

fn power_script(root: &Path, name: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let path = under(root, &format!("/sbin/{name}"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn nonzero_power_request_status_is_an_error_for_both_commands() {
    let _guard = crate::TEST_SCRIPT_EXEC_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for (name, cmd) in [
        ("poweroff", PowerCmd::PowerOff),
        ("reboot", PowerCmd::Reboot),
    ] {
        let root = fake_root();
        power_script(root.path(), name, "exit 27");
        let error = platform(root.path()).power(cmd).unwrap_err();
        assert!(matches!(error, PlatformError::Command(_)));
        assert!(error.to_string().contains("27"), "{error}");
    }
}

#[test]
fn hung_power_request_times_out_and_reaps_its_child() {
    let _guard = crate::TEST_SCRIPT_EXEC_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let root = fake_root();
    let pidfile = root.path().join("request.pid");
    // `exec` replaces the script; the timeout must kill/reap the actual
    // child and must never leave a delayed fake power request running.
    power_script(
        root.path(),
        "poweroff",
        &format!("echo $$ > '{}'\nexec sleep 30", pidfile.display()),
    );
    let start = std::time::Instant::now();
    let error = platform(root.path()).power(PowerCmd::PowerOff).unwrap_err();
    assert!(matches!(error, PlatformError::Command(_)));
    assert!(error.to_string().contains("timed out"));
    assert!(start.elapsed() >= std::time::Duration::from_secs(2));
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
    let pid: libc::pid_t = fs::read_to_string(pidfile).unwrap().trim().parse().unwrap();
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        -1,
        "timed-out child still exists"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

#[test]
fn a_missing_power_command_is_an_error() {
    let root = fake_root();
    let mut plat = platform(root.path());
    assert!(matches!(
        plat.power(PowerCmd::PowerOff),
        Err(PlatformError::Io(_))
    ));
}

#[test]
fn under_keeps_a_relative_operand_relative() {
    assert_eq!(
        under(Path::new("/fake"), "sys/power/x"),
        PathBuf::from("/fake/sys/power/x")
    );
}

#[test]
fn io_failures_are_reported_not_swallowed() {
    let root = fake_root();
    // `sys` is a file, so creating the governor's parent directory fails.
    fs::write(root.path().join("sys"), "not a directory").expect("blocker");
    let mut plat = platform(root.path());
    assert!(matches!(
        plat.set_governor("powersave"),
        Err(PlatformError::Io(_))
    ));
    assert!(matches!(
        plat.enable_wakeup("ttymxc1"),
        Err(PlatformError::Io(_))
    ));

    // A marker path that is a directory cannot be removed.
    fs::create_dir_all(under(root.path(), "/data/pm-scheduled-hibernate")).expect("marker dir");
    assert!(matches!(
        plat.take_marker(SCHEDULED_MARKER),
        Err(PlatformError::Io(_))
    ));
}

#[test]
fn errors_display_with_their_cause() {
    assert!(format!("{}", PlatformError::Command("poweroff".into())).contains("poweroff"));
    assert!(format!("{}", PlatformError::Io("write failed".into())).contains("write failed"));
}

#[test]
fn rtc_wakealarm_clears_then_writes_epoch_and_reports_missing_file() {
    let root = fake_root();
    let mut plat = platform(root.path());
    // Missing /sys/class/rtc/rtc0/wakealarm reports an I/O error rather than
    // creating bogus sysfs directories.
    assert!(matches!(
        plat.set_rtc_wakealarm(Some(1_767_225_600)),
        Err(PlatformError::Io(_))
    ));

    let rtc_dir = under(root.path(), "/sys/class/rtc/rtc0");
    fs::create_dir_all(&rtc_dir).expect("rtc dir");
    fs::write(under(root.path(), SYS_RTC_WAKEALARM), "999\n").expect("wakealarm");

    plat.set_rtc_wakealarm(Some(1_767_225_600)).expect("arm");
    assert_eq!(
        fs::read_to_string(under(root.path(), SYS_RTC_WAKEALARM)).expect("read"),
        "1767225600\n"
    );

    plat.set_rtc_wakealarm(None).expect("clear");
    assert_eq!(
        fs::read_to_string(under(root.path(), SYS_RTC_WAKEALARM)).expect("read"),
        "0\n"
    );
}

#[test]
fn lookup_rtc_wakeup_irq_parses_snvs_rtc_lp_from_proc_interrupts() {
    let root = fake_root();
    assert_eq!(lookup_rtc_wakeup_irq(root.path()), None);

    let proc_dir = under(root.path(), "/proc");
    fs::create_dir_all(&proc_dir).expect("proc dir");
    fs::write(
        under(root.path(), PROC_INTERRUPTS),
        "           CPU0\n\
         16:      12345       GPC  55 Level     i.MX Timer Tick\n\
         52:          3     GIC-0  51 Level     20cc000.snvs:snvs-rtc-lp\n",
    )
    .expect("interrupts");

    let plat = platform(root.path());
    assert_eq!(plat.rtc_wakeup_irq().as_deref(), Some("52"));
}
