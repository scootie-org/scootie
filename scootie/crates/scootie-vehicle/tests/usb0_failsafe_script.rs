//! Host-runnable check of the s6 usb0 failsafe oneshot. The script is a real
//! execline script, so it is executed with the real `execlineb`; `sleep`,
//! `ip` and the CLI are stubbed through PATH. The stub sleep takes two seconds,
//! so the <1 s return can only come from the execline `background` block.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static SEQ: AtomicUsize = AtomicUsize::new(0);

struct Stubs {
    root: PathBuf,
    cli: PathBuf,
    ip_log: PathBuf,
    cli_marker: PathBuf,
}

fn write_exec(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

/// Stub `scootie-cli` (prints `stdout`), `sleep` (takes two real seconds) and
/// `ip` (records its argv).
fn stubs(stdout: &str) -> Stubs {
    let root = std::env::temp_dir().join(format!(
        "scootie-usb0-failsafe-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();

    let cli = bin.join("scootie-cli");
    write_exec(
        &cli,
        &format!("#!/bin/sh\necho cli > \"$USB0_CLI_MARKER\"\nprintf '%s' \"{stdout}\"\n"),
    );
    write_exec(&bin.join("sleep"), "#!/bin/sh\nexec /bin/sleep 2\n");
    write_exec(
        &bin.join("ip"),
        "#!/bin/sh\necho \"$*\" >> \"$USB0_IP_LOG\"\n",
    );

    Stubs {
        ip_log: root.join("ip.log"),
        cli_marker: root.join("cli.marker"),
        root,
        cli,
    }
}

fn script_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../meta-scootie/recipes-core/scootie-vehicle/files/s6-rc/scootie-usb0-failsafe/up")
        .canonicalize()
        .expect("failsafe up script exists")
}

/// The interpreter the script names on its shebang line.
fn execlineb() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("SCOOTIE_EXECLINEB") {
        return Some(PathBuf::from(p));
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join("execlineb");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let pinned = PathBuf::from("/tmp/s6verify/prefix/bin/execlineb");
    pinned.is_file().then_some(pinned)
}

/// The tests execute the real execline script, so a missing interpreter is a
/// missing host prerequisite, not a product failure: skip loudly (same policy
/// as the Go e2e test in `scootie-bus`) instead of panicking. Nothing is stubbed.
fn require_execlineb(test: &str) -> Option<PathBuf> {
    match execlineb() {
        Some(p) => Some(p),
        None => {
            eprintln!(
                "SKIP {test}: execlineb not found: set SCOOTIE_EXECLINEB or install execline \
                 (checked PATH and /tmp/s6verify/prefix/bin)"
            );
            None
        }
    }
}

fn run(stubs: &Stubs, execlineb: &Path) -> Duration {
    let mut path = format!("{}/bin:", stubs.root.display());
    path.push_str(&format!(
        "{}:/usr/bin:/bin",
        execlineb.parent().unwrap().display()
    ));
    let start = Instant::now();
    let status = Command::new(execlineb)
        .arg(script_path())
        .env("PATH", path)
        .env("SCOOTIE_CLI", &stubs.cli)
        .env("USB0_IP_LOG", &stubs.ip_log)
        .env("USB0_CLI_MARKER", &stubs.cli_marker)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run failsafe script");
    assert!(status.success(), "oneshot must exit 0");
    start.elapsed()
}

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for {path:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn ip_commands(stubs: &Stubs) -> Vec<String> {
    fs::read_to_string(&stubs.ip_log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn absent_gate_raises_usb0_once_and_the_oneshot_returns_immediately() {
    let Some(execlineb) =
        require_execlineb("absent_gate_raises_usb0_once_and_the_oneshot_returns_immediately")
    else {
        return;
    };
    let stubs = stubs("dashboard-power=on\n");
    let elapsed = run(&stubs, &execlineb);
    // The stub sleep is two seconds: only a backgrounded block can return here
    // this fast.
    assert!(
        elapsed < Duration::from_secs(1),
        "the oneshot must not block on the 120 s delay: {elapsed:?}"
    );
    wait_for(&stubs.ip_log);
    assert_eq!(ip_commands(&stubs), ["link set usb0 up"]);
}

#[test]
fn recorded_gate_leaves_usb0_alone() {
    let Some(execlineb) = require_execlineb("recorded_gate_leaves_usb0_alone") else {
        return;
    };
    let stubs = stubs("usb0-gate=closed\n");
    let elapsed = run(&stubs, &execlineb);
    assert!(
        elapsed < Duration::from_secs(1),
        "the oneshot must not block on the 120 s delay: {elapsed:?}"
    );
    wait_for(&stubs.cli_marker);
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        ip_commands(&stubs).is_empty(),
        "a recorded gate must not touch the link: {:?}",
        ip_commands(&stubs)
    );
}
