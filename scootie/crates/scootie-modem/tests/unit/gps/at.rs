use super::*;
use std::collections::VecDeque;

struct FakeAt {
    calls: Vec<String>,
    waited: Duration,
    replies: VecDeque<Result<String, GpsError>>,
}

impl FakeAt {
    fn scripted(replies: &[&str]) -> FakeAt {
        FakeAt {
            calls: Vec::new(),
            waited: Duration::ZERO,
            replies: replies.iter().map(|r| Ok(r.to_string())).collect(),
        }
    }

    fn with(replies: Vec<Result<String, GpsError>>) -> FakeAt {
        FakeAt {
            calls: Vec::new(),
            waited: Duration::ZERO,
            replies: replies.into_iter().collect(),
        }
    }

    fn remaining(&self) -> usize {
        self.replies.len()
    }
}

impl AtChannel for FakeAt {
    fn wait(&mut self, duration: Duration) {
        self.waited += duration;
    }
    fn command(&mut self, command: &str) -> Result<String, GpsError> {
        self.calls.push(command.to_string());
        self.replies.pop_front().unwrap_or(Ok(String::new()))
    }
}

impl ModemCommands for FakeAt {
    fn command(&mut self, command: &str, timeout: Duration) -> Result<String, ModemError> {
        assert_eq!(timeout, Duration::from_secs(10));
        AtChannel::command(self, command).map_err(|e| ModemError::Io(e.to_string()))
    }
}

const CLOCK_MS: i64 = 1_800_000_000_000; // 2027-01-15T08:00:00Z

fn cfg() -> AtConfig {
    AtConfig {
        accuracy_m: 50,
        antenna_mv: 3050,
        now_ms: 1_000,
        clock_ms: CLOCK_MS,
    }
}

/// Replies for a complete successful stop+configure.
fn configure_replies() -> Vec<Result<String, GpsError>> {
    vec![
        Ok(String::new()),          // AT+CGPS=0
        Ok("+CGPS: 1,1".into()),    // running
        Ok("+CGPS: 1,1".into()),    // still running
        Ok("+CGPS: 0".into()),      // stopped
        Ok(String::new()),          // CGPSPMD=7
        Ok("+CGPSPMD: 7".into()),   // confirm
        Ok(String::new()),          // CGPSAUTO=0
        Ok(String::new()),          // CGPSHOR
        Ok(String::new()),          // CGDRT
        Ok(String::new()),          // CGSETV
        Ok(String::new()),          // CCLK
        Ok(String::new()),          // CGPSNMEA
        Ok("+CVAUXV: 3050".into()), // CVAUXV?
        Ok(String::new()),          // CVAUXV=3050
        Ok(String::new()),          // CVAUXS=1
        Ok(String::new()),          // CCLK
    ]
}

#[test]
fn shared_modemmanager_channel_runs_the_receiver_sequence() {
    let mut replies = configure_replies();
    // Skip the two running reports so this transport test does not sleep.
    replies.drain(1..3);
    replies.extend([
        Ok(String::new()),
        Ok("+CGPS: 1,1".into()),
        Ok(String::new()),
    ]);
    let control = Rc::new(RefCell::new(FakeAt::with(replies)));
    let mut at = MmAtChannel::new(control.clone());
    stop_and_configure(&mut at, &cfg()).unwrap();
    start_standalone(&mut at).unwrap();
    let shared = control.borrow();
    assert_eq!(shared.remaining(), 0);
    assert!(shared.calls.iter().any(|cmd| cmd == "AT+CVAUXV=3050"));
    assert!(shared.calls.iter().any(|cmd| cmd == "AT+CVAUXS=1"));
    assert_eq!(
        shared.calls.last().map(String::as_str),
        Some("AT+CGPSNOTIFY=0")
    );
}

#[test]
fn modemmanager_failure_does_not_cache_a_dead_transport_or_hide_antenna_error() {
    let mut replies = configure_replies();
    replies[13] = Err(GpsError::At("modem object vanished".into()));
    replies.drain(1..3);
    let control = Rc::new(RefCell::new(FakeAt::with(replies)));
    let mut at = MmAtChannel::new(control.clone());
    let error = stop_and_configure(&mut at, &cfg()).unwrap_err().to_string();
    assert!(error.contains("failed to set antenna voltage"), "{error}");
    assert!(error.contains("ModemManager GPS command"), "{error}");
    assert!(!control
        .borrow()
        .calls
        .iter()
        .any(|cmd| cmd == "AT+CGPS=1,1"));

    // The same shared MM owner can rediscover/reconnect without replacing
    // the GPS channel. Its next response is used, not the previous error.
    let mut replies = configure_replies();
    replies.drain(1..3);
    control.borrow_mut().replies = replies.into();
    assert!(stop_and_configure(&mut at, &cfg()).is_ok());
    assert_eq!(control.borrow().remaining(), 0);
}

#[test]
fn configuration_order_includes_the_stop_confirmation_poll() {
    let mut at = FakeAt::with(configure_replies());
    let restart_at = stop_and_configure(&mut at, &cfg()).unwrap();
    assert_eq!(
        at.calls,
        vec![
            "AT+CGPS=0",
            "AT+CGPS?",
            "AT+CGPS?",
            "AT+CGPS?",
            "AT+CGPSPMD=7",
            "AT+CGPSPMD?",
            "AT+CGPSAUTO=0",
            "AT+CGPSHOR=50",
            "AT+CGDRT=41,1",
            "AT+CGSETV=41,1",
            r#"AT+CCLK="27/01/15,08:00:00+00""#,
            "AT+CGPSNMEA=511",
            "AT+CVAUXV?",
            "AT+CVAUXV=3050",
            "AT+CVAUXS=1",
            r#"AT+CCLK="27/01/15,08:00:00+00""#,
        ]
    );
    assert_eq!(restart_at, 1_000 + RESTART_MIN_INTERVAL_MS);
    assert_eq!(at.remaining(), 0, "the script was consumed exactly");
    assert_eq!(at.waited, Duration::from_millis(200));
}

#[test]
fn stop_command_error_is_tolerated_when_the_query_confirms_stopped() {
    let mut replies = configure_replies();
    replies[0] = Err(GpsError::At("CMS ERROR 500".into()));
    let mut at = FakeAt::with(replies);
    assert!(stop_and_configure(&mut at, &cfg()).is_ok());
}

#[test]
fn malformed_stop_confirmation_aborts() {
    let mut replies = configure_replies();
    replies[1] = Ok("+CGPS: bogus".into());
    let mut at = FakeAt::with(replies);
    let err = stop_and_configure(&mut at, &cfg()).unwrap_err().to_string();
    assert!(err.contains("malformed CGPS?"), "{err}");
}

#[test]
fn receiver_that_never_stops_aborts_after_the_deadline() {
    let mut replies = vec![Ok(String::new())];
    replies.extend((0..MAX_STOP_POLLS).map(|_| Ok("+CGPS: 1,1".into())));
    let mut at = FakeAt::with(replies);
    let err = stop_and_configure(&mut at, &cfg()).unwrap_err().to_string();
    assert!(err.contains("did not stop"), "{err}");
    let polls = at.calls.iter().filter(|c| c.as_str() == "AT+CGPS?").count();
    assert_eq!(polls, MAX_STOP_POLLS);
    assert_eq!(MAX_STOP_POLLS, 100, "10 s at 100 ms");
    assert_eq!(at.waited, Duration::from_millis(STOP_TIMEOUT_MS));
}

#[test]
fn stop_query_transport_error_aborts() {
    let mut replies = configure_replies();
    replies[1] = Err(GpsError::At("tty gone".into()));
    let mut at = FakeAt::with(replies);
    let err = stop_and_configure(&mut at, &cfg()).unwrap_err().to_string();
    assert!(err.contains("verify stopped receiver: tty gone"), "{err}");
}

#[test]
fn power_mode_is_not_trusted_until_the_query_confirms_it() {
    let mut replies = configure_replies();
    replies[5] = Ok("+CGPSPMD: 1".into());
    let mut at = FakeAt::with(replies);
    let err = stop_and_configure(&mut at, &cfg()).unwrap_err().to_string();
    assert!(err.contains("verify CGPSPMD=7"), "{err}");
    // Nothing after the failed confirmation ran.
    assert!(!at.calls.iter().any(|c| c == "AT+CGPSAUTO=0"));
}

#[test]
fn power_mode_query_without_a_value_is_rejected() {
    let mut replies = configure_replies();
    replies[5] = Ok("+CGPSPMD:".into());
    let mut at = FakeAt::with(replies);
    assert!(stop_and_configure(&mut at, &cfg()).is_err());
}

#[test]
fn antenna_voltage_query_is_best_effort() {
    let mut replies = configure_replies();
    replies[12] = Ok("OK".into());
    let mut at = FakeAt::with(replies);
    assert!(stop_and_configure(&mut at, &cfg()).is_ok());

    let mut replies = configure_replies();
    replies[12] = Err(GpsError::Timeout("timeout".into()));
    let mut at = FakeAt::with(replies);
    assert!(stop_and_configure(&mut at, &cfg()).is_ok());
}

#[test]
fn gpio_setup_errors_do_not_prevent_antenna_power_or_receiver_start() {
    let mut replies = configure_replies();
    replies[8] = Err(GpsError::At("ERROR".into())); // GPIO41 may have another function.
    replies[9] = Err(GpsError::At("ERROR".into()));
    replies.extend([
        Ok(String::new()),
        Ok("+CGPS: 1,1".into()),
        Ok(String::new()),
    ]);
    let mut at = FakeAt::with(replies);
    assert!(stop_and_configure(&mut at, &cfg()).is_ok());
    assert!(at.calls.iter().any(|c| c == "AT+CVAUXV=3050"));
    assert!(at.calls.iter().any(|c| c == "AT+CVAUXS=1"));
    assert!(!at.calls.iter().any(|c| c.starts_with("AT+CGFUNC=")));
    start_standalone(&mut at).unwrap();
    assert_eq!(at.remaining(), 0);
}

#[test]
fn ignored_gpio_error_does_not_hide_antenna_power_failure() {
    let mut replies = configure_replies();
    replies[8] = Err(GpsError::At("ERROR".into()));
    replies[14] = Err(GpsError::At("rail unavailable".into()));
    let mut at = FakeAt::with(replies);
    let err = stop_and_configure(&mut at, &cfg()).unwrap_err().to_string();
    assert!(err.contains("failed to enable antenna power"), "{err}");
    assert!(!at.calls.iter().any(|c| c == "AT+CGPS=1,1"));
}

#[test]
fn default_config_uses_expected_accuracy_and_rail() {
    let d = AtConfig::default();
    assert_eq!(d.accuracy_m, 50);
    assert_eq!(d.antenna_mv, 3050);
    assert_eq!(d.now_ms, 0);
    assert_eq!(d.clock_ms, 0);
}

#[test]
fn antenna_set_failure_aborts() {
    let mut replies = configure_replies();
    replies[13] = Err(GpsError::At("no aux rail".into()));
    let mut at = FakeAt::with(replies);
    let err = stop_and_configure(&mut at, &cfg()).unwrap_err().to_string();
    assert!(err.contains("antenna voltage"), "{err}");
}

#[test]
fn standalone_start_is_confirmed_by_the_query() {
    let mut at = FakeAt::scripted(&["", "+CGPS: 1,1", ""]);
    start_standalone(&mut at).unwrap();
    assert_eq!(at.calls, vec!["AT+CGPS=1,1", "AT+CGPS?", "AT+CGPSNOTIFY=0"]);
}

#[test]
fn start_command_error_is_tolerated_when_the_query_confirms_running() {
    let mut at = FakeAt::with(vec![
        Err(GpsError::Timeout("timeout".into())),
        Ok("+CGPS: 1,1".into()),
        Ok(String::new()),
    ]);
    assert!(start_standalone(&mut at).is_ok());
}

#[test]
fn ue_based_or_stopped_after_start_is_a_failure() {
    let mut at = FakeAt::scripted(&["", "+CGPS: 1,2", ""]);
    let err = start_standalone(&mut at).unwrap_err().to_string();
    assert!(err.contains("start standalone receiver failed"), "{err}");

    let mut at = FakeAt::scripted(&["", "+CGPS: 0", ""]);
    assert!(start_standalone(&mut at).is_err());
}

#[test]
fn start_query_error_reports_both_causes() {
    let mut at = FakeAt::with(vec![
        Err(GpsError::Timeout("timeout".into())),
        Err(GpsError::At("tty gone".into())),
        Ok(String::new()),
    ]);
    let err = start_standalone(&mut at).unwrap_err().to_string();
    assert!(err.contains("timeout") && err.contains("tty gone"), "{err}");

    let mut at = FakeAt::with(vec![
        Ok(String::new()),
        Err(GpsError::At("tty gone".into())),
        Ok(String::new()),
    ]);
    let err = start_standalone(&mut at).unwrap_err().to_string();
    assert!(
        err.contains("verify standalone receiver: tty gone"),
        "{err}"
    );
}

#[test]
fn notify_error_is_only_a_warning() {
    let mut at = FakeAt::with(vec![
        Ok(String::new()),
        Ok("+CGPS: 1,1".into()),
        Err(GpsError::At("unsupported".into())),
    ]);
    assert!(start_standalone(&mut at).is_ok());
}

#[test]
fn cgps_replies_are_parsed_including_malformed() {
    assert_eq!(parse_cgps("+CGPS: 0"), Some((false, 1)));
    assert_eq!(parse_cgps("+CGPS: 1,1"), Some((true, 1)));
    assert_eq!(parse_cgps("+CGPS: 1,2"), Some((true, 2)));
    assert_eq!(parse_cgps("\r\n+CGPS: 1,1\r\nOK\r\n"), Some((true, 1)));
    assert_eq!(parse_cgps("+CGPS: 1"), None);
    assert_eq!(parse_cgps("+CGPS: 1,3"), None);
    assert_eq!(parse_cgps("+CGPS: x"), None);
    assert_eq!(parse_cgps("+CGPS:"), None);
    assert_eq!(parse_cgps("OK"), None);
    assert_eq!(parse_cgps(""), None);
}

#[test]
fn single_values_are_parsed_after_the_prefix() {
    assert_eq!(parse_single("+CGPSPMD: 7", "+CGPSPMD:"), Some(7));
    assert_eq!(parse_single("+CGPSPMD:7,1", "+CGPSPMD:"), Some(7));
    assert_eq!(parse_single("+CGPSPMD:", "+CGPSPMD:"), None);
    assert_eq!(parse_single("garbage", "+CGPSPMD:"), None);
}

#[test]
fn modem_clock_uses_the_simcom_format() {
    assert_eq!(cclk_time(0), "70/01/01,00:00:00+00");
    assert_eq!(cclk_time(CLOCK_MS), "27/01/15,08:00:00+00");
}
