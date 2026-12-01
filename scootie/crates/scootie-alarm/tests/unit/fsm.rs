use super::*;

fn flags_enabled_standby() -> Flags {
    Flags {
        alarm_enabled: true,
        vehicle_standby: true,
        ..Flags::default()
    }
}

#[test]
fn init_without_alarm_waits_enabled() {
    let mut f = Flags::default();
    assert_eq!(
        transition(State::Init, &Event::InitComplete, &mut f),
        State::WaitingEnabled
    );
}

#[test]
fn init_enabled_not_standby_is_disarmed() {
    let mut f = Flags {
        alarm_enabled: true,
        ..Flags::default()
    };
    assert_eq!(
        transition(State::Init, &Event::InitComplete, &mut f),
        State::Disarmed
    );
}

#[test]
fn init_enabled_standby_arms_without_delay() {
    let mut f = flags_enabled_standby();
    assert_eq!(
        transition(State::Init, &Event::InitComplete, &mut f),
        State::Armed
    );
}

#[test]
fn init_wake_from_hibernation_enters_l1_wait() {
    let mut f = flags_enabled_standby();
    transition(
        State::Init,
        &Event::MotionInterrupt {
            kind: "wake-hibernation".into(),
        },
        &mut f,
    );
    assert!(f.wake_from_hibernation);
    assert_eq!(
        transition(State::Init, &Event::InitComplete, &mut f),
        State::TriggerLevel1Wait
    );
}

#[test]
fn armed_motion_escalates_to_l1_wait() {
    let mut f = flags_enabled_standby();
    assert_eq!(
        transition(
            State::Armed,
            &Event::MotionInterrupt {
                kind: "edge".into()
            },
            &mut f
        ),
        State::TriggerLevel1Wait
    );
}

#[test]
fn l1_wait_to_l1_on_cooldown_then_l2_on_motion() {
    let mut f = flags_enabled_standby();
    assert_eq!(
        transition(State::TriggerLevel1Wait, &Event::Level1Cooldown, &mut f),
        State::TriggerLevel1
    );
    assert_eq!(
        transition(
            State::TriggerLevel1,
            &Event::MotionInterrupt {
                kind: "edge".into()
            },
            &mut f
        ),
        State::TriggerLevel2
    );
}

#[test]
fn l2_cycles_are_bounded() {
    let mut f = flags_enabled_standby();
    f.level2_cycles = MAX_LEVEL2_CYCLES - 1;
    assert_eq!(
        transition(
            State::WaitingMovement,
            &Event::MotionInterrupt {
                kind: "edge".into()
            },
            &mut f
        ),
        State::Disarmed
    );
}

#[test]
fn disarmed_arms_on_standby() {
    let mut f = flags_enabled_standby();
    f.vehicle_standby = false;
    assert_eq!(
        transition(
            State::Disarmed,
            &Event::VehicleStateChanged {
                state: VehicleState::Standby
            },
            &mut f
        ),
        State::DelayArmed
    );
}

#[test]
fn armed_disarms_when_the_vehicle_leaves_standby() {
    let mut f = flags_enabled_standby();
    assert_eq!(
        transition(
            State::Armed,
            &Event::VehicleStateChanged {
                state: VehicleState::ReadyToDrive
            },
            &mut f
        ),
        State::Disarmed
    );
    assert!(!f.vehicle_standby);
}

#[test]
fn status_mapping_matches_expected_strings() {
    assert_eq!(State::WaitingEnabled.status(), "disabled");
    assert_eq!(State::Disarmed.status(), "disarmed");
    assert_eq!(State::DelayArmed.status(), "delay-armed");
    assert_eq!(State::Armed.status(), "armed");
    assert_eq!(State::TriggerLevel1Wait.status(), "level-1-triggered");
    assert_eq!(State::TriggerLevel1.status(), "level-1-triggered");
    assert_eq!(State::TriggerLevel2.status(), "level-2-triggered");
    assert_eq!(State::WaitingMovement.status(), "level-2-triggered");
    assert_eq!(State::SeatboxAccess.status(), "seatbox-access");
    assert_eq!(State::Init.status(), "unknown");
}

#[test]
fn inhibitor_is_held_for_active_and_delay_states() {
    for s in [
        State::DelayArmed,
        State::TriggerLevel1Wait,
        State::TriggerLevel1,
        State::TriggerLevel2,
        State::WaitingMovement,
        State::SeatboxAccess,
    ] {
        assert!(
            s.holds_inhibitor(),
            "{} must hold the inhibitor",
            s.as_str()
        );
    }
    for s in [
        State::Init,
        State::WaitingEnabled,
        State::Disarmed,
        State::Armed,
    ] {
        assert!(
            !s.holds_inhibitor(),
            "{} must not hold the inhibitor",
            s.as_str()
        );
    }
}

#[test]
fn trigger_sources_map_to_expected_strings() {
    assert_eq!(
        trigger_source(&Event::InputTrigger {
            source: TriggerSource::HandlebarPosition
        }),
        Some("handlebar_position")
    );
    assert_eq!(
        trigger_source(&Event::MotionInterrupt {
            kind: "edge".into()
        }),
        Some("motion")
    );
    assert_eq!(trigger_source(&Event::UnauthorizedSeatbox), Some("seatbox"));
    assert_eq!(trigger_source(&Event::SeatboxOpened), None);
}

#[test]
fn motion_envelope_parses() {
    assert_eq!(
        parse_motion_interrupt(r#"{"type":"edge","engine":"any-motion","timestamp":1}"#),
        Some("edge".to_string())
    );
    assert_eq!(parse_motion_interrupt("not json"), None);
}

#[test]
fn motion_envelope_requires_a_top_level_string_in_valid_json() {
    for payload in [
        r#"{"nested":{"type":"edge"}}"#,
        r#"{"type":42,"engine":"edge"}"#,
        r#"{"type":"edge""#,
        r#"[{"type":"edge"}]"#,
        r#"{"type":"edge"} trailing"#,
    ] {
        assert_eq!(parse_motion_interrupt(payload), None, "{payload}");
    }
    assert_eq!(
        parse_motion_interrupt(r#"{"type":"\u0065dge"}"#),
        Some("edge".to_string())
    );
}

#[test]
fn event_queue_is_bounded() {
    let mut q = EventQueue::new(EventQueue::DEFAULT_CAP);
    for _ in 0..150 {
        q.push(Event::InitComplete);
    }
    assert_eq!(q.len(), EventQueue::DEFAULT_CAP);
}

#[test]
fn timers_fire_in_deadline_order() {
    let mut t = Timers::default();
    t.start(Timer::Level1Check, 500);
    t.start(Timer::HandlebarSettle, 100);
    assert_eq!(t.next_deadline(), Some(100));
    assert_eq!(
        t.due(600),
        vec![(100, Timer::HandlebarSettle), (500, Timer::Level1Check)]
    );
}
