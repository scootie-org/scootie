//! Native s6 supervision with the shipped service scripts and a stub UART peer.
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use scootie_bus::broker::{self, Broker, Val};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_link::link::PppService;
use scootie_link::tools::Paths;

const PPP_RUN: &str =
    include_str!("../../../../meta-scootie/recipes-core/scootie-link/files/s6-rc/scootie-ppp/run");
const PPP_FINISH: &str = include_str!(
    "../../../../meta-scootie/recipes-core/scootie-link/files/s6-rc/scootie-ppp/finish"
);
const LINK_FINISH: &str = include_str!(
    "../../../../meta-scootie/recipes-core/scootie-link/files/s6-rc/scootie-link/finish"
);

fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}
fn until(mut predicate: impl FnMut() -> bool, seconds: u64) {
    let end = Instant::now() + Duration::from_secs(seconds);
    while !predicate() {
        assert!(Instant::now() < end, "condition timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
}
struct Supervised {
    child: Child,
    path: PathBuf,
}
impl Supervised {
    fn start(path: PathBuf, tools: &Path) -> Self {
        let child = Command::new("s6-supervise")
            .arg(&path)
            .env(
                "PATH",
                format!("{}:{}", tools.display(), std::env::var("PATH").unwrap()),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("s6-supervise must be on the build host PATH");
        until(|| path.join("supervise/control").exists(), 3);
        Self { child, path }
    }
    fn control(&self, flags: &str) {
        assert!(Command::new("s6-svc")
            .arg(flags)
            .arg(&self.path)
            .status()
            .unwrap()
            .success());
    }
}
impl Drop for Supervised {
    fn drop(&mut self) {
        let _ = Command::new("s6-svc").arg("-dx").arg(&self.path).status();
        let _ = self.child.wait();
    }
}
struct Rig {
    root: PathBuf,
    ppp: PppService,
    supervisor: Supervised,
}
impl Rig {
    fn new(tag: &str, pppd: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("scootie-s6-ppp-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let tools = root.join("tools");
        let service = root.join("run/service/scootie-ppp");
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::create_dir_all(&service).unwrap();
        script(&tools.join("pppd"), pppd);
        for name in ["s6-svc", "s6-svstat"] {
            let binary = std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .map(|dir| dir.join(name))
                .find(|p| p.is_file())
                .expect("s6 tools on PATH");
            std::os::unix::fs::symlink(binary, tools.join(name)).unwrap();
        }
        script(&service.join("run"), PPP_RUN);
        script(&service.join("finish"), PPP_FINISH);
        for (name, value) in [
            ("down", ""),
            ("timeout-kill", "5000"),
            ("timeout-finish", "6000"),
        ] {
            std::fs::write(service.join(name), value).unwrap();
        }
        let supervisor = Supervised::start(service, &tools);
        let ppp = PppService::new(&Paths::new(Some(tools), root.clone()));
        Self {
            root,
            ppp,
            supervisor,
        }
    }
    fn manager(&self, socket: &Path, mode: &str) -> Supervised {
        let service = self.root.join("run/service/scootie-link");
        std::fs::create_dir_all(&service).unwrap();
        script(&service.join("run"), &format!(
            "#!/bin/sh\nexec '{}' manage --role mdb --pppd {mode} --socket '{}' --sysroot '{}' --tools '{}' --interval-ms 100\n",
            env!("CARGO_BIN_EXE_scootie-link"), socket.display(), self.root.display(), self.root.join("tools").display()));
        script(
            &service.join("finish"),
            &LINK_FINISH
                .replace(
                    "/run/service/scootie-ppp",
                    self.root.join("run/service/scootie-ppp").to_str().unwrap(),
                )
                .replace("exec /usr/bin/scootie-restart-delay \"$@\"", "exit 0"),
        );
        std::fs::write(service.join("timeout-finish"), "12000").unwrap();
        Supervised::start(service, &self.root.join("tools"))
    }
}
const LIVE_PPP: &str = "#!/bin/sh\ntrap 'exit 0' TERM\nwhile :; do sleep 0.05; done\n";

#[test]
fn native_supervisor_keeps_five_second_holdoff_and_respects_power_off() {
    let log =
        std::env::temp_dir().join(format!("scootie-s6-ppp-{}-respawn.log", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let rig = Rig::new(
        "respawn",
        &format!("#!/bin/sh\necho x >> '{}'\nexit 5\n", log.display()),
    );
    let launches = || {
        std::fs::read_to_string(&log)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };
    assert_eq!(rig.ppp.observed(), "stopped");
    assert!(rig.ppp.set_desired(true));
    // Wait for the first invocation to run and exit so the 5 s finish holdoff starts.
    until(|| launches() >= 1, 3);
    let since = Instant::now();
    until(|| launches() >= 2, 8);
    assert!(
        since.elapsed() >= Duration::from_millis(4800),
        "pppd restarted without holdoff ({:?})",
        since.elapsed()
    );
    assert!(rig.ppp.set_desired(false));
    until(|| rig.ppp.observed() == "stopped", 3);
    let after_stop = launches();
    std::thread::sleep(Duration::from_secs(6));
    assert_eq!(rig.ppp.observed(), "stopped");
    assert_eq!(launches(), after_stop, "pppd restarted after power-off");
    let _ = std::fs::remove_file(&log);
}

#[test]
fn failed_exec_is_observed_stopped() {
    let rig = Rig::new("failed", LIVE_PPP);
    std::fs::remove_file(rig.root.join("tools/pppd")).unwrap();
    // Ensure the fixture never falls through to a host pppd executable.
    script(
        &rig.supervisor.path.join("run"),
        "#!/bin/sh\nexec /nonexistent/scootie-test-pppd\n",
    );
    assert!(rig.ppp.set_desired(true));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(rig.ppp.observed(), "stopped");
}

#[test]
fn dbc_starts_without_bus_and_manager_death_stops_ppp() {
    let rig = Rig::new("bus-outage", LIVE_PPP);
    let manager = rig.manager(&rig.root.join("missing-bus.sock"), "always");
    until(|| rig.ppp.observed() == "started", 3);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(rig.ppp.observed(), "started", "bus outage stopped PPP");
    // SIGKILL cannot run a Rust destructor; the shipped s6 finish must clean up.
    manager.control("-Ok");
    until(|| rig.ppp.observed() == "stopped", 8);
}

#[test]
fn mdb_power_gates_ppp_and_bus_status_reports_actual_state() {
    let rig = Rig::new("power", LIVE_PPP);
    let socket = rig.root.join("bus.sock");
    let broker = Arc::new(Broker::new(Schema::load(), rig.root.join("settings.toml")));
    broker.seed_settings().unwrap();
    let listener = broker::bind(&socket).unwrap();
    std::thread::spawn(move || {
        let _ = broker::serve(broker, listener);
    });
    let mut bus = Client::connect(&socket).unwrap();
    let _manager = rig.manager(&socket, "gated");
    let status = |bus: &mut Client| {
        bus.state_get(StateKey::System)
            .ok()
            .and_then(|h| h.get("ppp-link").cloned())
    };
    until(|| status(&mut bus) == Some(Val::Text("stopped".into())), 3);
    assert_eq!(rig.ppp.observed(), "stopped");
    bus.state_push(
        StateKey::System,
        &[("dashboard-power".into(), Val::Text("on".into()))],
    )
    .unwrap();
    until(|| status(&mut bus) == Some(Val::Text("started".into())), 4);
    bus.state_push(
        StateKey::System,
        &[("dashboard-power".into(), Val::Text("off".into()))],
    )
    .unwrap();
    until(|| status(&mut bus) == Some(Val::Text("stopped".into())), 4);
    assert_eq!(rig.ppp.observed(), "stopped");
}
