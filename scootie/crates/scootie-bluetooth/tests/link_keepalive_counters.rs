//! The 1 Mbaud keepalive must measure framing garbage from the decoder
//! counters as they stood when the fast link came up, not from zero. The
//! counters are cumulative and survive the reopen, so prior garbage otherwise
//! reads as a fresh storm and downshifts the link.

use scootie_bluetooth::cbor::{self, Value};
use scootie_bluetooth::consts::*;
use scootie_bluetooth::link::{LinkError, LinkManager, NrfLink};
use scootie_bluetooth::usock::{Decoder, Stats};

struct RecordingLink {
    written: Vec<(u16, u16, Value)>,
    reopens: Vec<u32>,
}

impl RecordingLink {
    fn new() -> RecordingLink {
        RecordingLink {
            written: Vec::new(),
            reopens: Vec::new(),
        }
    }

    fn last_type(&self, msg_type: u16, subtype_abs: u16) -> Vec<(u16, u16, Value)> {
        self.written
            .iter()
            .filter(|(ty, sub, _)| *ty == msg_type && *sub == subtype_abs)
            .cloned()
            .collect()
    }
}

fn decode_one(bytes: &[u8]) -> (u16, u16, Value) {
    let mut decoder = Decoder::new();
    let mut frames = Vec::new();
    decoder.push(bytes, &mut frames);
    let frame = frames.first().expect("a complete frame");
    let entries = cbor::decode(&frame.payload).expect("CBOR payload");
    let e = entries.first().expect("one entry");
    (e.msg_type, e.subtype, e.value.clone())
}

impl NrfLink for RecordingLink {
    fn open(&mut self) -> Result<(), LinkError> {
        Ok(())
    }
    fn close(&mut self) {}
    fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        let (ty, sub, value) = decode_one(bytes);
        self.written.push((ty, sub, value));
        Ok(())
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        Ok(None)
    }
    fn reopen_at_baud(&mut self, baud: u32) -> Result<(), LinkError> {
        self.reopens.push(baud);
        Ok(())
    }
    fn pace(&mut self, _ms: u64) {}
}

/// Drive CAPS → BAUD_SET → reopen → PING to the verified 1 Mbaud keepalive.
fn negotiate(link: &mut RecordingLink, lm: &mut LinkManager, now: u64) {
    let caps_abs = T_LINK + S_LINK_CAPS;
    lm.start_negotiation(now, link);
    assert_eq!(link.last_type(T_LINK, caps_abs).len(), 1, "CAPS probe");
    lm.on_link_message(
        now + 10,
        caps_abs,
        &Value::U64(LINK_CAP_BAUD_1M as u64),
        link,
    );
    lm.on_link_message(
        now + 20,
        T_LINK + S_LINK_BAUD_SET,
        &Value::U64(LINK_BAUD_FAST as u64),
        link,
    );
    assert_eq!(link.reopens.last(), Some(&LINK_BAUD_FAST));
    let nonce = link
        .last_type(T_LINK, T_LINK + S_LINK_PING)
        .pop()
        .expect("PING verify")
        .2
        .as_u64()
        .unwrap() as u32;
    lm.on_link_message(
        now + 30,
        T_LINK + S_LINK_PING,
        &Value::U64(nonce as u64),
        link,
    );
}

#[test]
fn post_upshift_keepalive_ignores_prior_decoder_garbage() {
    let mut link = RecordingLink::new();
    let mut lm = LinkManager::new();
    let cumulative = Stats {
        sync_discards: GARBAGE_DISCARD_LIMIT,
        ..Default::default()
    };

    // The counters already carry the boot-rate garbage when the link comes up.
    lm.tick(0, &mut link, cumulative);
    negotiate(&mut link, &mut lm, 10);
    assert_eq!(lm.current_baud(), LINK_BAUD_FAST);

    lm.tick(100, &mut link, cumulative);
    assert_eq!(
        lm.current_baud(),
        LINK_BAUD_FAST,
        "pre-upshift discards must not downshift the fresh fast link"
    );
    assert!(!lm.take_needs_reinit());
}

#[test]
fn post_upshift_keepalive_ignores_prior_header_crc_failures() {
    let mut link = RecordingLink::new();
    let mut lm = LinkManager::new();
    let cumulative = Stats {
        header_crc_fails: GARBAGE_CRC_LIMIT,
        ..Default::default()
    };

    lm.tick(0, &mut link, cumulative);
    negotiate(&mut link, &mut lm, 10);
    assert_eq!(lm.current_baud(), LINK_BAUD_FAST);

    lm.tick(100, &mut link, cumulative);
    assert_eq!(
        lm.current_baud(),
        LINK_BAUD_FAST,
        "pre-upshift header-CRC failures must not downshift the fast link"
    );
    assert!(!lm.take_needs_reinit());
}

#[test]
fn post_upshift_garbage_alone_keeps_the_fast_link() {
    let mut link = RecordingLink::new();
    let mut lm = LinkManager::new();
    let prior = Stats {
        sync_discards: GARBAGE_DISCARD_LIMIT,
        ..Default::default()
    };

    lm.tick(0, &mut link, prior);
    negotiate(&mut link, &mut lm, 10);

    // The pre-upshift counters are the baseline, not a reason to fall back.
    lm.tick(100, &mut link, prior);
    assert_eq!(lm.current_baud(), LINK_BAUD_FAST);
    assert!(!lm.take_needs_reinit());

    // A storm that grows after the baseline still only closes the window: the
    // PING is healthy, so the link stays fast.
    let storm = Stats {
        sync_discards: prior.sync_discards + GARBAGE_DISCARD_LIMIT,
        ..Default::default()
    };
    lm.tick(200, &mut link, storm);
    assert_eq!(lm.current_baud(), LINK_BAUD_FAST);
    assert!(!lm.take_needs_reinit());
}

#[test]
fn post_upshift_garbage_with_a_missed_ping_falls_back() {
    let mut link = RecordingLink::new();
    let mut lm = LinkManager::new();
    let prior = Stats {
        sync_discards: GARBAGE_DISCARD_LIMIT,
        ..Default::default()
    };

    lm.tick(0, &mut link, prior);
    negotiate(&mut link, &mut lm, 10);
    lm.tick(100, &mut link, prior);

    // The keepalive PING goes out on a tick that also sees a fresh storm.
    let t = 40 + KEEPALIVE_PERIOD_MS;
    let storm = Stats {
        sync_discards: prior.sync_discards + GARBAGE_DISCARD_LIMIT,
        ..Default::default()
    };
    lm.tick(t, &mut link, storm);
    assert_eq!(lm.current_baud(), LINK_BAUD_FAST);
    assert!(!lm.take_needs_reinit());

    // The echo is overdue with another storm in the same tick: one miss falls
    // back, exactly like two clean misses.
    let storm = Stats {
        sync_discards: storm.sync_discards + GARBAGE_DISCARD_LIMIT,
        ..Default::default()
    };
    lm.tick(t + KEEPALIVE_TIMEOUT_MS, &mut link, storm);
    assert_eq!(lm.current_baud(), LINK_BAUD_DEFAULT);
    assert!(lm.take_needs_reinit());
}
