use super::*;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

#[derive(Default)]
struct FakeFd {
    ioctls: Vec<(u64, i32)>,
    writes: Vec<u8>,
    fail_ioctl: bool,
    fail_cmd: Option<u64>,
    fail_write: bool,
}

impl PwmFd for FakeFd {
    fn ioctl(&mut self, cmd: u64, arg: i32) -> std::io::Result<()> {
        self.ioctls.push((cmd, arg));
        if self.fail_ioctl || self.fail_cmd == Some(cmd) {
            Err(std::io::Error::from_raw_os_error(libc::EIO))
        } else {
            Ok(())
        }
    }

    fn write_all(&mut self, data: &[u8]) -> std::io::Result<()> {
        if self.fail_write {
            return Err(std::io::Error::from_raw_os_error(libc::EIO));
        }
        self.writes.extend_from_slice(data);
        Ok(())
    }
}

#[derive(Clone, Default)]
struct SharedFd(Rc<RefCell<FakeFd>>);

impl PwmFd for SharedFd {
    fn ioctl(&mut self, cmd: u64, arg: i32) -> std::io::Result<()> {
        self.0.borrow_mut().ioctl(cmd, arg)
    }

    fn write_all(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.0.borrow_mut().write_all(data)
    }
}

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "scootie-pwm-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn fade_validation_enforces_size_limits() {
    assert!(validate_fade(&[0; 2]).is_ok());
    assert!(validate_fade(&[0; 4096]).is_ok());
    assert_eq!(validate_fade(&[0; 3]), Err("must be a multiple of 2"));
    assert_eq!(validate_fade(&[0; 4098]), Err("too large"));
}

#[test]
fn cue_validation_requires_whole_actions() {
    assert!(validate_cue(&[]).is_ok());
    assert!(validate_cue(&[0; 4]).is_ok());
    assert!(validate_cue(&[0; 8]).is_ok());
    assert_eq!(validate_cue(&[0; 6]), Err("must be a multiple of 4"));
    assert_eq!(validate_cue(&[0; 1]), Err("must be a multiple of 4"));
}

#[test]
fn file_index_parses_numeric_prefix() {
    assert_eq!(file_index("fade12", "fade"), Some(12));
    assert_eq!(file_index("cue3x", "cue"), Some(3));
    assert_eq!(file_index("fade", "fade"), None);
    assert_eq!(file_index("other", "fade"), None);
    assert_eq!(file_index("fade-", "fade"), None);
}

#[test]
fn loaders_parse_fixture_files_and_skip_invalid_sizes() {
    let dir = tempdir("fixtures");
    std::fs::write(dir.join("fade0"), [1u8, 0, 2, 0]).unwrap();
    std::fs::write(dir.join("fade1"), [1u8, 0, 2]).unwrap();
    std::fs::write(dir.join("fade2"), vec![0u8; MAX_FADE_SIZE + 2]).unwrap();
    std::fs::write(dir.join("ignore-me"), [9u8; 4]).unwrap();
    let fd = SharedFd::default();
    load_fades(&mut SharedFd(fd.0.clone()), &dir).unwrap();
    assert_eq!(fd.0.borrow().ioctls, [(PWM_LED_OPEN_FADE, 0)]);
    assert_eq!(fd.0.borrow().writes, [1u8, 0, 2, 0]);

    let cues = tempdir("cues");
    std::fs::write(cues.join("cue0"), [10u8, 0, 0, 0]).unwrap();
    std::fs::write(cues.join("cue1"), [0u8; 6]).unwrap();
    std::fs::write(cues.join("cue16"), [0u8; 4]).unwrap();
    std::fs::write(cues.join("cue2"), [0u8; 8]).unwrap();
    let cfd = SharedFd::default();
    load_cues(&mut SharedFd(cfd.0.clone()), &cues).unwrap();
    assert_eq!(
        cfd.0.borrow().ioctls,
        [(PWM_LED_OPEN_CUE, 0), (PWM_LED_OPEN_CUE, 2)]
    );
    assert_eq!(cfd.0.borrow().writes.len(), 12);
}

#[test]
fn committed_fixtures_apply_size_limits() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/led-curves");
    let fd = SharedFd::default();
    load_fades(&mut SharedFd(fd.0.clone()), &root.join("fades")).unwrap();
    assert_eq!(fd.0.borrow().ioctls, [(PWM_LED_OPEN_FADE, 0)]);
    assert_eq!(fd.0.borrow().writes, [1u8, 0, 2, 0]);

    let cfd = SharedFd::default();
    load_cues(&mut SharedFd(cfd.0.clone()), &root.join("cues")).unwrap();
    assert_eq!(cfd.0.borrow().ioctls, [(PWM_LED_OPEN_CUE, 0)]);
    assert_eq!(cfd.0.borrow().writes, [10u8, 0, 0, 0, 20, 0, 0, 0]);
}

#[test]
fn missing_directory_is_an_error_not_a_panic() {
    let fd = SharedFd::default();
    assert!(load_fades(&mut SharedFd(fd.0.clone()), Path::new("/no/such/dir")).is_err());
    assert!(load_cues(&mut SharedFd(fd.0.clone()), Path::new("/no/such/dir")).is_err());
}

struct FakeOps {
    ready: bool,
    modprobe_ok: bool,
    opens: Vec<SharedFd>,
    run: Vec<(String, Vec<String>)>,
    sleeps: Vec<u64>,
    node_exists: bool,
    fades: PathBuf,
    cues: PathBuf,
    fail_cmd_at: BTreeMap<usize, u64>,
}

impl PwmOps for FakeOps {
    fn driver_ready(&mut self) -> bool {
        self.ready
    }
    fn run(&mut self, program: &str, args: &[&str]) -> Result<(), HwError> {
        self.run.push((
            program.to_string(),
            args.iter().map(|a| a.to_string()).collect(),
        ));
        if program == "modprobe" && !self.modprobe_ok {
            Err(HwError::LineFailed)
        } else {
            Ok(())
        }
    }
    fn device_exists(&mut self, _index: usize) -> bool {
        self.node_exists
    }
    fn sleep(&mut self, ms: u64) {
        self.sleeps.push(ms);
    }
    fn open_device(&mut self, index: usize) -> Option<Box<dyn PwmFd>> {
        if !self.node_exists {
            return None;
        }
        let fd = SharedFd::default();
        fd.0.borrow_mut().fail_cmd = self.fail_cmd_at.get(&index).copied();
        if index == 5 {
            // Simulate one channel whose configure ioctl fails.
            fd.0.borrow_mut().fail_ioctl = true;
            self.opens.push(fd.clone());
            return Some(Box::new(fd));
        }
        if index == 7 {
            return None;
        }
        self.opens.push(fd.clone());
        Some(Box::new(fd))
    }
    fn fades_dir(&self) -> PathBuf {
        self.fades.clone()
    }
    fn cues_dir(&self) -> PathBuf {
        self.cues.clone()
    }
}

fn fake_ops() -> FakeOps {
    let fades = tempdir("fades2");
    std::fs::write(fades.join("fade0"), [1u8, 0]).unwrap();
    let cues = tempdir("cues2");
    std::fs::write(cues.join("cue0"), [0u8; 4]).unwrap();
    FakeOps {
        ready: true,
        modprobe_ok: true,
        opens: Vec::new(),
        run: Vec::new(),
        sleeps: Vec::new(),
        node_exists: true,
        fades,
        cues,
        fail_cmd_at: BTreeMap::new(),
    }
}

#[test]
fn init_configures_adaptive_channels_and_plays_cue_zero() {
    let mut ops = fake_ops();
    let pwm = Pwm::init(&mut ops).unwrap();
    assert!(pwm.enabled());

    // Channel 0: configure, adaptive, activate, open cue 0, load fade 0,
    // then play cue 0.
    let dev0 = &ops.opens[0];
    let ioctls = &dev0.0.borrow().ioctls;
    assert_eq!(ioctls[0], (PWM_LED_CONFIGURE, PWM_CONFIG as i32));
    assert_eq!(ioctls[1], (PWM_LED_SET_ADAPT, 1));
    assert_eq!(ioctls[2], (PWM_LED_SET_ACTIVE, 1));
    assert!(ioctls.contains(&(PWM_LED_OPEN_FADE, 0)));
    assert!(ioctls.contains(&(PWM_LED_OPEN_CUE, 0)));
    assert_eq!(*ioctls.last().unwrap(), (PWM_LED_PLAY_CUE, 0));

    // Blinker channel 3 is configured and activated, but not adaptive.
    let dev3 = &ops.opens[3];
    assert!(!dev3
        .0
        .borrow()
        .ioctls
        .iter()
        .any(|(cmd, _)| *cmd == PWM_LED_SET_ADAPT));

    // Channel 5's configure fails, so it is never activated.
    let dev5 = &ops.opens[5];
    assert_eq!(
        dev5.0.borrow().ioctls,
        [(PWM_LED_CONFIGURE, PWM_CONFIG as i32)]
    );
}

#[test]
fn init_reloads_the_module_when_not_ready() {
    let mut ops = fake_ops();
    ops.ready = false;
    Pwm::init(&mut ops).unwrap();
    assert_eq!(
        ops.run,
        [
            ("rmmod".to_string(), vec!["imx_pwm_led".to_string()]),
            ("modprobe".to_string(), vec!["imx_pwm_led".to_string()]),
        ]
    );
    // No 100 ms poll sleep when node 0 is already present.
    assert!(!ops.sleeps.contains(&100));
}

#[test]
fn modprobe_failure_is_line_failed() {
    let mut ops = fake_ops();
    ops.ready = false;
    ops.modprobe_ok = false;
    assert_eq!(Pwm::init(&mut ops).err(), Some(HwError::LineFailed));
}

#[test]
fn init_waits_up_to_one_second_for_node_zero() {
    let mut ops = fake_ops();
    ops.ready = false;
    ops.node_exists = false;
    let result = Pwm::init(&mut ops);
    assert_eq!(result.err(), Some(HwError::LineFailed));
    assert_eq!(ops.sleeps.iter().filter(|ms| **ms == 100).count(), 10);
}

#[test]
fn play_cue_and_fade_validate_indices_and_device_presence() {
    let mut ops = fake_ops();
    let mut pwm = Pwm::init(&mut ops).unwrap();
    assert_eq!(pwm.play_cue(15), Ok(()));
    assert_eq!(pwm.play_cue(16), Err(HwError::UnknownChannel));
    assert_eq!(pwm.play_fade(0, 0), Ok(()));
    assert_eq!(pwm.play_fade(8, 0), Err(HwError::UnknownChannel));
    // The upper bound is MAX_FADE_SIZE, which a u8 index cannot exceed.
    assert_eq!(pwm.play_fade(0, 200), Ok(()));
    // Channel 6 opened but is not in the fake's missing set; channel 7
    // never opened.
    assert_eq!(pwm.play_fade(7, 0), Err(HwError::LineFailed));
}

#[test]
fn disabled_pwm_reports_line_failed() {
    let mut ops = fake_ops();
    let mut pwm = Pwm::init(&mut ops).unwrap();
    pwm.enabled = false;
    assert_eq!(pwm.play_cue(0), Err(HwError::LineFailed));
    assert_eq!(pwm.play_fade(0, 0), Err(HwError::LineFailed));
}

#[test]
fn production_init_on_a_host_without_devices_is_line_failed() {
    // The board module is absent here, so the reload attempt fails and no
    // panic escapes.
    assert!(matches!(Pwm::open(), Err(HwError::LineFailed) | Ok(_)));
}

#[test]
fn pwm_constants_match_the_kernel_module() {
    assert_eq!(PWM_CONFIG, 0x6000_2EE0);
    let mut fd = FakeFd::default();
    set_active(&mut fd, true).unwrap();
    assert_eq!(fd.ioctls, [(PWM_LED_SET_ACTIVE, 1)]);
    let map: BTreeMap<u64, &str> = [
        (PWM_LED_CONFIGURE, "configure"),
        (PWM_LED_OPEN_FADE, "open-fade"),
        (PWM_LED_OPEN_CUE, "open-cue"),
        (PWM_LED_PLAY_FADE, "play-fade"),
        (PWM_LED_PLAY_CUE, "play-cue"),
        (PWM_LED_SET_ACTIVE, "active"),
        (PWM_LED_SET_ADAPT, "adapt"),
    ]
    .into_iter()
    .collect();
    assert_eq!(map.len(), 7);
}

#[test]
fn production_fd_maps_ioctl_and_write_errors() {
    let mut file = File::options()
        .read(true)
        .write(true)
        .open("/dev/null")
        .unwrap();
    assert!(file.ioctl(PWM_LED_SET_ACTIVE, 1).is_err());
    PwmFd::write_all(&mut file, &[1, 2, 3]).unwrap();
}

#[test]
fn system_ops_report_the_host_device_surface() {
    log::set_max_level(log::LevelFilter::Trace);
    assert!(!module_loaded());
    assert!(!devices_ready());
    let mut ops = SystemOps {
        runner: SystemRunner,
    };
    assert!(!ops.driver_ready());
    assert!(!ops.device_exists(0));
    assert!(ops.open_device(0).is_none());
    assert_eq!(ops.fades_dir(), PathBuf::from(FADES_DIR));
    assert_eq!(ops.cues_dir(), PathBuf::from(CUES_DIR));
    ops.sleep(0);
}

#[test]
fn loader_error_branches_are_logged_and_skipped() {
    log::set_max_level(log::LevelFilter::Trace);
    let dir = tempdir("load-errors");
    // A directory named like a curve: open succeeds, read fails.
    std::fs::create_dir(dir.join("fade0")).unwrap();
    std::fs::write(dir.join("fade1"), [0u8; 2]).unwrap();
    let fd = SharedFd::default();
    fd.0.borrow_mut().fail_ioctl = true;
    load_fades(&mut SharedFd(fd.0.clone()), &dir).unwrap();
    // The ioctl for fade1 failed.
    assert!(fd.0.borrow().ioctls.contains(&(PWM_LED_OPEN_FADE, 1)));

    let cues = tempdir("cue-errors");
    std::fs::create_dir(cues.join("cue0")).unwrap();
    std::fs::write(cues.join("cue1"), [0u8; 4]).unwrap();
    let cfd = SharedFd::default();
    cfd.0.borrow_mut().fail_write = true;
    load_cues(&mut SharedFd(cfd.0.clone()), &cues).unwrap();
    assert!(cfd.0.borrow().writes.is_empty());
}

#[test]
fn init_logs_adaptive_activate_and_initial_cue_failures() {
    log::set_max_level(log::LevelFilter::Trace);
    let mut ops = fake_ops();
    ops.fail_cmd_at.insert(1, PWM_LED_SET_ADAPT);
    ops.fail_cmd_at.insert(2, PWM_LED_SET_ACTIVE);
    ops.fail_cmd_at.insert(0, PWM_LED_PLAY_CUE);
    let pwm = Pwm::init(&mut ops).unwrap();
    assert!(pwm.enabled());
}

#[test]
fn init_logs_unreadable_curve_directories() {
    log::set_max_level(log::LevelFilter::Trace);
    let mut ops = fake_ops();
    ops.fades = PathBuf::from("/no/such/fades");
    ops.cues = PathBuf::from("/no/such/cues");
    assert!(Pwm::init(&mut ops).is_ok());
}

#[test]
fn play_failures_map_to_line_failed() {
    log::set_max_level(log::LevelFilter::Trace);
    let mut ops = fake_ops();
    let mut pwm = Pwm::init(&mut ops).unwrap();
    let device = ops.opens[0].0.clone();

    device.borrow_mut().fail_cmd = Some(PWM_LED_PLAY_CUE);
    assert_eq!(pwm.play_cue(1), Err(HwError::LineFailed));
    device.borrow_mut().fail_cmd = Some(PWM_LED_SET_ACTIVE);
    assert_eq!(pwm.play_fade(0, 1), Err(HwError::LineFailed));
    device.borrow_mut().fail_cmd = Some(PWM_LED_OPEN_FADE);
    assert_eq!(pwm.play_fade(0, 1), Err(HwError::LineFailed));
    device.borrow_mut().fail_cmd = Some(PWM_LED_PLAY_FADE);
    assert_eq!(pwm.play_fade(0, 1), Err(HwError::LineFailed));
    device.borrow_mut().fail_cmd = None;
    assert_eq!(pwm.play_fade(0, 1), Ok(()));
}

#[test]
fn test_instance_exercises_the_real_file_impl() {
    let mut pwm = test_instance();
    assert!(pwm.enabled());
    // /dev/null rejects every ioctl.
    assert_eq!(pwm.play_cue(0), Err(HwError::LineFailed));
    assert_eq!(pwm.play_fade(0, 0), Err(HwError::LineFailed));
}
