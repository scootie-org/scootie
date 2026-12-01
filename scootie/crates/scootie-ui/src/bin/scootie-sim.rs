//! Desktop simulator: an isolated embedded broker, the real dashboard, and a
//! Slint control panel. `--cli`, `-c`, and `--script` also work without a display.
//! `--socket PATH` attaches controls to an existing bus instead of owning one.

use scootie_bus::state_keys_capnp::StateKey;
use std::cell::RefCell;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use scootie_bus::broker::{self, Broker};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;
use scootie_ui::sim::{AutoDrive, Sim, SimRoute};
use scootie_ui::sim_bus::{
    apply, key_by_name, parse, print_controls, spawn_drive, Command, DriveCommand, DriveWorker,
};
use scootie_ui::viewmodel::{field_bool, field_int, field_text};

use slint::ComponentHandle;

include!(concat!(env!("OUT_DIR"), "/simulator.rs"));

static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

/// All owned state is private to this launch; never unlink a developer's socket.
struct Session {
    directory: PathBuf,
    dashboard: Option<Child>,
    blinker_stop: Arc<AtomicBool>,
    blinker_worker: Option<std::thread::JoinHandle<()>>,
}

impl Session {
    fn start() -> Result<(Self, PathBuf), String> {
        use std::os::unix::fs::DirBuilderExt;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos();
        let directory =
            std::env::temp_dir().join(format!("scootie-sim-{}-{nonce}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .map_err(|e| e.to_string())?;
        let mut session = Self {
            directory,
            dashboard: None,
            blinker_stop: Arc::new(AtomicBool::new(false)),
            blinker_worker: None,
        };
        let socket = session.directory.join("bus.sock");
        let bus = Arc::new(Broker::new(
            Schema::load(),
            session.directory.join("settings.toml"),
        ));
        bus.seed_settings()?;
        let listener = broker::bind(&socket).map_err(|e| e.to_string())?;
        std::thread::spawn(move || {
            if let Err(e) = broker::serve(bus, listener) {
                eprintln!("scootie-sim: broker: {e}");
            }
        });
        // Only the private simulator replaces this part of scootie-vehicle.
        // Attached controls must leave command queues for the real vehicle.
        let mut commands = Client::connect(&socket).map_err(|e| e.to_string())?;
        commands.set_io_timeout(Duration::from_millis(250));
        let stop = session.blinker_stop.clone();
        session.blinker_worker = Some(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match commands.queue_receive("scooter:blinker", 200) {
                    Ok(Some(payload)) => {
                        let state = match payload.as_slice() {
                            b"off" => "off",
                            b"left" => "left",
                            b"right" => "right",
                            b"both" => "both",
                            _ => continue,
                        };
                        if let Err(e) = apply(&mut commands, Sim::new().blinker(state).ops()) {
                            eprintln!("scootie-sim: blinker state: {e}");
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        eprintln!("scootie-sim: blinker queue: {e}");
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
            }
        }));
        Ok((session, socket))
    }

    fn show_dashboard(&mut self, socket: &Path) -> Result<(), String> {
        let exe = std::env::current_exe()
            .map_err(|e| e.to_string())?
            .with_file_name("scootie-ui");
        let mut command = Process::new(&exe);
        command.arg("--socket").arg(socket);
        // Native map styles belong to this session too, including forced closes.
        command.env("TMPDIR", &self.directory);
        #[cfg(not(feature = "map"))]
        command.arg("--navigation-preview");
        self.dashboard = Some(
            command.spawn()
                .map_err(|e| {
                    format!(
                        "launch {}: {e}; use scripts/run-sim.sh to build both binaries",
                        exe.display()
                    )
                })?,
        );
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.blinker_stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.blinker_worker.take() {
            let _ = worker.join();
        }
        if let Some(child) = self.dashboard.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

struct Controls {
    bus: Client,
    socket: PathBuf,
    drive: Option<DriveWorker>,
    route: bool,
    target: f64,
}

impl Controls {
    fn stop_drive(&mut self) {
        if let Some(worker) = self.drive.take() {
            let _ = worker.tx.send(DriveCommand::Stop);
            let _ = worker.handle.join();
        }
    }

    fn drive(&mut self, target: f64) -> Result<(), String> {
        if !target.is_finite() || !(0.0..=100.0).contains(&target) {
            return Err("auto-drive speed must be between 0 and 100 km/h".into());
        }
        self.target = target;
        if self
            .drive
            .as_ref()
            .is_some_and(|worker| worker.handle.is_finished())
        {
            self.stop_drive();
        }
        if let Some(worker) = &self.drive {
            worker
                .tx
                .send(DriveCommand::Target(target))
                .map_err(|e| e.to_string())?;
            worker
                .tx
                .send(DriveCommand::Resume)
                .map_err(|e| e.to_string())?;
        } else {
            apply(
                &mut self.bus,
                Sim::new()
                    .vehicle_state("ready-to-drive")
                    .kickstand("up")
                    .ops(),
            )?;
            self.drive = Some(spawn_drive(self.socket.clone(), target, self.route)?);
        }
        Ok(())
    }

    fn drive_command(&self, command: DriveCommand) -> Result<(), String> {
        if let Some(worker) = &self.drive {
            worker.tx.send(command).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn reset_route(&mut self) -> Result<(), String> {
        if self.drive.is_some() {
            return self.drive_command(DriveCommand::Reset);
        }
        let mut drive = AutoDrive::start(self.target, 0, [80.0, 80.0]);
        let ops = drive.set_route(self.route.then(SimRoute::berlin));
        apply(&mut self.bus, &ops)?;
        apply(&mut self.bus, &drive.pause())?;
        Ok(())
    }

    /// Return false only for quit. Errors reach both terminal and panel status.
    fn run(&mut self, line: &str) -> Result<bool, String> {
        match parse(line)? {
            Command::Quit => return Ok(false),
            Command::Help => print_controls(),
            Command::Message(message) => println!("{message}"),
            Command::Dump(name) => {
                let key = key_by_name(&name).ok_or_else(|| format!("unknown key {name}"))?;
                println!("{name}: {:#?}", self.bus.state_get(key)?);
            }
            Command::Ops(sim) => {
                // Stop and join before reset/manual speed writes: an old tick
                // must never overwrite the new preset after it was applied.
                let command = line.split_whitespace().next().unwrap_or_default();
                if matches!(command, "preset" | "speed" | "power" | "battery" | "state") {
                    self.stop_drive();
                }
                apply(&mut self.bus, sim.ops())?;
                if let Some(target) = sim.autodrive_target() {
                    self.drive(target)?;
                }
            }
            Command::Autodrive(Some(target)) => self.drive(target)?,
            Command::Autodrive(None) => self.stop_drive(),
            Command::Route(route) => {
                self.stop_drive();
                self.route = route;
                self.reset_route()?;
                if route {
                    apply(
                        &mut self.bus,
                        Sim::new().topic("simulator:view", b"map".to_vec()).ops(),
                    )?;
                }
            }
            Command::Pause => self.drive_command(DriveCommand::Pause)?,
            Command::Resume => self.drive(self.target)?,
            Command::Reset => self.reset_route()?,
        }
        Ok(true)
    }
}

impl Drop for Controls {
    fn drop(&mut self) {
        self.stop_drive();
    }
}

fn gui(controls: Controls, session: &mut Option<Session>) -> Result<(), String> {
    let panel = Simulator::new().map_err(|e| e.to_string())?;
    panel.set_connection(format!("Bus: {}", controls.socket.display()).into());
    panel.set_static_map_preview(!cfg!(feature = "map"));
    let controls = Rc::new(RefCell::new(controls));
    let weak = panel.as_weak();
    let c = controls.clone();
    panel.on_command(move |line| {
        let Some(panel) = weak.upgrade() else { return };
        match c.borrow_mut().run(&line) {
            Ok(true) => panel.set_status(format!("Applied: {line}").into()),
            Ok(false) => {
                let _ = slint::quit_event_loop();
            }
            Err(e) => panel.set_status(e.into()),
        }
    });
    let c = controls.clone();
    let weak = panel.as_weak();
    panel.on_input(move |input, pressed| {
        if let Err(e) = apply(
            &mut c.borrow_mut().bus,
            Sim::new().button(&input, pressed).ops(),
        ) {
            if let Some(panel) = weak.upgrade() {
                panel.set_status(e.into());
            }
        }
    });
    // Moving the child into this guard ensures closing either window shuts the
    // whole simulator down. Session still owns the private directory.
    let child = Rc::new(RefCell::new(
        session.as_mut().and_then(|s| s.dashboard.take()),
    ));
    let timer = slint::Timer::default();
    let weak = panel.as_weak();
    let child_tick = child.clone();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(250),
        move || {
            if STOP.load(Ordering::Relaxed) {
                let _ = slint::quit_event_loop();
                return;
            }
            if let Some(child) = child_tick.borrow_mut().as_mut() {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => {
                        let _ = slint::quit_event_loop();
                        return;
                    }
                    Ok(None) => {}
                }
            }
            let Some(panel) = weak.upgrade() else { return };
            let mut c = controls.borrow_mut();
            panel.set_driving(c.drive.as_ref().is_some_and(|worker| worker.running.load(Ordering::Relaxed)));
            panel.set_drive_started(c.drive.is_some());
            panel.set_route_index(if c.route { 1 } else { 0 });
            let update = (|| -> Result<(), String> {
                panel.set_arrived(
                    c.route
                        && field_bool(&c.bus.state_get(StateKey::Navigation)?, "route-arrived") == Some(true),
                );
                let engine = c.bus.state_get(StateKey::EngineEcu)?;
                let a = c.bus.state_get(StateKey::Battery0)?;
                let b = c.bus.state_get(StateKey::Battery1)?;
                let vehicle = c.bus.state_get(StateKey::Vehicle)?;
                let settings = c.bus.state_get(StateKey::Settings)?;
                let state = field_text(&vehicle, "state").unwrap_or_default();
                panel.set_vehicle_index(
                    ["parked", "ready-to-drive", "stand-by", "off"]
                        .iter()
                        .position(|v| *v == state)
                        .unwrap_or(0) as i32,
                );
                let road = field_text(&settings, "dashboard.road-display").unwrap_or_default();
                panel.set_road_index(
                    ["street", "limit", "overspeed", "none"]
                        .iter()
                        .position(|v| *v == road)
                        .unwrap_or(0) as i32,
                );
                // Sliders keep a continuous thumb position while their bus
                // command is rounded. Do not feed that rounded echo back into
                // the thumb on every poll and make it jump during a drag.
                let speed = field_int(&engine, "speed").unwrap_or(0) as f32;
                if panel.get_speed().round() != speed {
                    panel.set_speed(speed);
                }
                let power = field_int(&engine, "power").unwrap_or(0) as f32 / 1000.0;
                if panel.get_power().round() != power.round() {
                    panel.set_power(power);
                }
                let battery0 = field_int(&a, "charge").unwrap_or(0) as f32;
                if panel.get_battery0().round() != battery0 {
                    panel.set_battery0(battery0);
                }
                let battery1 = field_int(&b, "charge").unwrap_or(0) as f32;
                if panel.get_battery1().round() != battery1 {
                    panel.set_battery1(battery1);
                }
                panel.set_present0(field_text(&a, "present").as_deref() == Some("true"));
                panel.set_present1(field_text(&b, "present").as_deref() == Some("true"));
                Ok(())
            })();
            if let Err(e) = update {
                panel.set_status(format!("Bus error: {e}").into());
            }
        },
    );
    let result = panel.run().map_err(|e| e.to_string());
    timer.stop();
    if let Some(session) = session.as_mut() {
        session.dashboard = child.borrow_mut().take();
    }
    result
}

fn run() -> Result<(), String> {
    let mut socket = None;
    let mut scripted = Vec::new();
    let mut cli = false;
    let mut navigation_preview = false;
    let mut batch = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => socket = Some(PathBuf::from(args.next().ok_or("--socket needs a path")?)),
            "--cli" => cli = true,
            "--navigation-preview" => navigation_preview = true,
            "-c" => {
                cli = true;
                batch = true;
                scripted.push(args.next().ok_or("-c needs a command")?);
            }
            "--script" => {
                cli = true;
                batch = true;
                let path = args.next().ok_or("--script needs a path")?;
                scripted.extend(
                    std::fs::read_to_string(path)
                        .map_err(|e| e.to_string())?
                        .lines()
                        .map(str::to_string),
                );
            }
            "--help" | "-h" => {
                println!(
                    "usage: scootie-sim [--socket PATH] [--cli | -c COMMAND ... | --script FILE]\n\
                    Default: launch dashboard and controls with a private embedded broker.\n\
                    --navigation-preview: open the navigation example.\n\
                    --socket: attach to an existing bus; --cli: terminal controls without windows."
                );
                return Ok(());
            }
            _ => return Err(format!("unknown argument {arg}")),
        }
    }
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
    }
    let (mut session, socket) = match socket {
        Some(socket) => (None, socket),
        None => {
            let (session, socket) = Session::start()?;
            (Some(session), socket)
        }
    };
    let mut controls = Controls {
        bus: Client::connect(&socket).map_err(|e| e.to_string())?,
        socket,
        drive: None,
        route: false,
        target: 25.0,
    };
    if session.is_some() {
        apply(&mut controls.bus, Sim::new().preset("parked").ops())?;
    }
    if navigation_preview {
        controls.run("preset navigation")?;
    }
    if !cli {
        if let Some(session) = session.as_mut() {
            session.show_dashboard(&controls.socket)?;
        }
        return gui(controls, &mut session);
    }
    if batch {
        for line in scripted {
            if line.trim().is_empty() || line.trim_start().starts_with('#') {
                continue;
            }
            if !controls.run(&line)? {
                return Ok(());
            }
        }
        while controls
            .drive
            .as_ref()
            .is_some_and(|worker| worker.running.load(Ordering::Relaxed))
            && !STOP.load(Ordering::Relaxed)
        {
            std::thread::sleep(Duration::from_millis(100));
        }
    } else {
        println!(
            "scootie-sim → {} (help for controls, quit to leave)",
            controls.socket.display()
        );
        // Read off-thread so SIGINT/SIGTERM also clean up while stdin is idle.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        print!("> ");
        let _ = std::io::stdout().flush();
        while !STOP.load(Ordering::Relaxed) {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Ok(line)) => {
                    match controls.run(&line) {
                        Ok(false) => break,
                        Err(e) => eprintln!("scootie-sim: {e}"),
                        Ok(true) => {}
                    }
                    print!("> ");
                    let _ = std::io::stdout().flush();
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                _ => break,
            }
        }
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("scootie-sim: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
#[path = "../../tests/unit/bin/scootie-sim.rs"]
mod tests;
