//! Pure hierarchical state machine definition: states, events, transition
//! table, timeouts, and seatbox latch helper.

use super::VehicleState;
use crate::consts::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum St {
    Init,
    NfcReaderOff,
    NfcReaderOn,
    DiscoverTag,
    WaitArrival,
    TagAbsent,
    TagPresent,
    CondCheckPresence,
    CheckPresence,
    WaitLastCmd,
    CondSeatboxLock,
    Heartbeat,
    HeartbeatActions,
    SendClosed,
    SendOnOff,
    CondStateOk,
    WaitUpdate,
    SendInsertedClosed,
    CondJustInserted,
    CondOff,
    SendOff,
    ReadOffStatus,
    SendOpened,
    SendInsertedOpen,
}

pub(super) fn parent(s: St) -> Option<St> {
    use St::*;
    Some(match s {
        DiscoverTag | TagPresent => NfcReaderOn,
        WaitArrival | TagAbsent => DiscoverTag,
        CondCheckPresence | CheckPresence | WaitLastCmd | CondSeatboxLock | Heartbeat | SendOff
        | ReadOffStatus | SendOpened | SendInsertedOpen | CondJustInserted | CondOff => TagPresent,
        HeartbeatActions | SendClosed | SendOnOff | CondStateOk | WaitUpdate
        | SendInsertedClosed => match s {
            HeartbeatActions => Heartbeat,
            _ => HeartbeatActions,
        },
        Init | NfcReaderOff | NfcReaderOn => return None,
    })
}

pub(super) fn default_child(s: St) -> Option<St> {
    use St::*;
    match s {
        NfcReaderOn => Some(DiscoverTag),
        DiscoverTag => Some(WaitArrival),
        TagPresent => Some(CondCheckPresence),
        Heartbeat => Some(HeartbeatActions),
        HeartbeatActions => Some(SendClosed),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ev {
    InitComplete,
    Reinit,
    TagArrived,
    TagDeparted,
    Restart,
    HeartbeatTimeout,
    SeatboxOpened,
    SeatboxClosed,
    DepartureTimeout,
    CheckPresenceTimeout,
    CheckPresenceReady,
    LastCmdTimeout,
    ClosedTimeout,
    OnOffTimeout,
    InsertedClosedTimeout,
    OffTimeout,
    OffConfirmedInactive,
    OffRetry,
    OpenedTimeout,
    InsertedOpenTimeout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TrAct {
    None,
    JustInserted,
    JustInsertedClear,
    JustOpenedSet,
    JustOpenedClear,
    CheckCorrectOrDepart,
    RestartDiscovery,
}

pub(super) fn table(from: St, ev: Ev) -> Option<(St, TrAct)> {
    use Ev::*;
    use St::*;
    Some(match (from, ev) {
        (Init, InitComplete) => (NfcReaderOn, TrAct::None),
        (NfcReaderOff, Reinit) => (NfcReaderOn, TrAct::None),
        (NfcReaderOn, Reinit) => (NfcReaderOff, TrAct::None),
        (NfcReaderOn, TagArrived) => (DiscoverTag, TrAct::None),
        (DiscoverTag, Reinit) => (NfcReaderOff, TrAct::None),
        (DiscoverTag, TagArrived) => (TagPresent, TrAct::JustInserted),
        (DiscoverTag, TagDeparted) => (TagAbsent, TrAct::None),
        (WaitArrival, Reinit) => (NfcReaderOff, TrAct::None),
        (WaitArrival, TagArrived) => (TagPresent, TrAct::JustInserted),
        (WaitArrival, DepartureTimeout) => (TagAbsent, TrAct::None),
        (TagAbsent, Reinit) => (NfcReaderOff, TrAct::None),
        (TagAbsent, TagArrived) => (TagPresent, TrAct::JustInserted),
        (TagAbsent, Restart) => (TagAbsent, TrAct::RestartDiscovery),
        (TagPresent, TagDeparted) => (DiscoverTag, TrAct::None),
        (TagPresent, Reinit) => (NfcReaderOff, TrAct::None),
        (TagPresent, Restart) => (TagPresent, TrAct::None),
        (TagPresent, SeatboxClosed) => (WaitLastCmd, TrAct::None),
        (CheckPresence, Restart) => (CheckPresence, TrAct::None),
        (CheckPresence, CheckPresenceTimeout) => (CondCheckPresence, TrAct::None),
        (CheckPresence, CheckPresenceReady) => (CondCheckPresence, TrAct::None),
        (WaitLastCmd, LastCmdTimeout) => (CondSeatboxLock, TrAct::None),
        (Heartbeat, SeatboxOpened) => (CondJustInserted, TrAct::None),
        (HeartbeatActions, HeartbeatTimeout) => (Heartbeat, TrAct::None),
        (SendClosed, ClosedTimeout) => (SendOnOff, TrAct::None),
        (SendOnOff, OnOffTimeout) => (CondStateOk, TrAct::None),
        (WaitUpdate, HeartbeatTimeout) => (Heartbeat, TrAct::CheckCorrectOrDepart),
        (SendInsertedClosed, InsertedClosedTimeout) => (SendClosed, TrAct::None),
        (SendOff, OffTimeout) => (ReadOffStatus, TrAct::None),
        (ReadOffStatus, OffConfirmedInactive) => (SendOpened, TrAct::JustOpenedSet),
        (ReadOffStatus, OffRetry) => (SendOff, TrAct::None),
        (SendOpened, OpenedTimeout) => (SendInsertedOpen, TrAct::JustOpenedClear),
        (SendInsertedOpen, InsertedOpenTimeout) => (Heartbeat, TrAct::JustInsertedClear),
        _ => return None,
    })
}

pub(super) fn state_timeout(s: St) -> Option<(u64, Ev)> {
    use St::*;
    Some(match s {
        NfcReaderOff => (T_REINIT, Ev::Reinit),
        WaitArrival => (T_DEPARTURE, Ev::DepartureTimeout),
        CheckPresence => (T_CHECK_PRESENCE, Ev::CheckPresenceTimeout),
        SendClosed => (T_CMD, Ev::ClosedTimeout),
        SendInsertedClosed => (T_CMD, Ev::InsertedClosedTimeout),
        ReadOffStatus => (T_OFF_CONFIRM, Ev::OffRetry),
        _ => return None,
    })
}

/// `nextLatchedSeatboxClosed` — while ready-to-drive an *opening* report is
/// ignored so a latch bounce can't cut 48 V mid-ride.
pub fn next_latched_seatbox_closed(vehicle: VehicleState, latch: bool, raw_closed: bool) -> bool {
    if vehicle != VehicleState::ReadyToDrive || (raw_closed && !latch) {
        raw_closed
    } else {
        latch
    }
}
