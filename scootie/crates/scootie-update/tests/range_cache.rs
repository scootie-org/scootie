//! Append-only range cache: format, bounds, deletion, retry budget.
//!
//! The cache is what makes "retry after a kill fetches strictly fewer bytes"
//! true: every block the server pulled from its source is appended under
//! `/data/ota/<component>/ranges/`, so the next attempt serves it locally.
//! These tests cover the record framing, the retry budget, and the `/data`
//! ceiling.

use std::fs;
use std::path::Path;

use scootie_update::config::Component;
use scootie_update::range::cache::{
    CacheError, RangeCache, ATTEMPTS_NAME, LOG_NAME, MAX_CACHE_BYTES, MAX_FETCH_ATTEMPTS,
};
use scootie_update::range::{Range, RangeSet};

/// Record framing: magic `RG01` (4) + offset (8) + len (4) + payload.
const FRAME: u64 = 16;

fn missing() -> RangeSet {
    RangeSet::full(4096)
}

#[test]
fn log_grows_append_only_and_reloads() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cache = RangeCache::open(dir.path(), Component::Mdb, missing()).expect("open");
    let log = cache.dir().join(LOG_NAME);
    assert_eq!(cache.bytes(), 0);
    assert!(!log.exists());

    assert!(cache.record(0, &[7u8; 32]).expect("record"));
    assert!(cache.record(100, &[9u8; 16]).expect("record"));
    assert_eq!(
        fs::metadata(&log).expect("log exists").len(),
        2 * FRAME + 32 + 16,
        "one frame per record, payload length included"
    );
    let before = fs::metadata(&log).expect("log").len();
    assert!(cache.record(200, &[1u8; 8]).expect("record"));
    assert!(
        fs::metadata(&log).expect("log").len() > before,
        "a later record only appends"
    );
    assert_eq!(
        cache.bytes(),
        3 * FRAME + 32 + 16 + 8,
        "bytes() is on-disk frame bytes, not payload"
    );

    let reopened = RangeCache::open(dir.path(), Component::Mdb, missing()).expect("reopen");
    assert_eq!(
        reopened.bytes(),
        3 * FRAME + 56,
        "the log is the cache's only state"
    );
    assert_eq!(
        reopened.bytes(),
        fs::metadata(&log).expect("log").len(),
        "the accounting is the file's real size"
    );
    assert_eq!(reopened.get(0, 32).as_deref(), Some(&[7u8; 32][..]));
    assert_eq!(reopened.get(100, 16).as_deref(), Some(&[9u8; 16][..]));
    assert_eq!(reopened.get(200, 8).as_deref(), Some(&[1u8; 8][..]));
    assert!(reopened.get(0, 33).is_none(), "no record spans the gap");
}

#[test]
fn records_are_bounded_by_the_missing_set() {
    let dir = tempfile::tempdir().expect("tempdir");
    let need = RangeSet::new(vec![Range {
        start: 100,
        end: 199,
    }]);
    let mut cache = RangeCache::open(dir.path(), Component::Mdb, need).expect("open");
    let log = cache.dir().join(LOG_NAME);

    assert!(
        !cache.record(0, &[1u8; 10]).expect("record outside"),
        "a span fully outside the missing set is refused"
    );
    assert_eq!(cache.bytes(), 0);
    assert!(!log.exists(), "nothing is written for a refused span");

    assert!(
        !cache.record(190, &[2u8; 20]).expect("record spanning"),
        "a span that only partly overlaps the missing set is refused"
    );
    assert_eq!(cache.bytes(), 0);

    assert!(cache.record(150, &[3u8; 50]).expect("record inside"));
    assert_eq!(cache.bytes(), FRAME + 50);
    assert_eq!(cache.get(150, 50).as_deref(), Some(&[3u8; 50][..]));
    assert!(
        cache.get(150, 51).is_none(),
        "a lookup past the missing set is never answered from the cache"
    );
}

#[test]
fn clear_deletes_the_cache_on_success() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cache = RangeCache::open(dir.path(), Component::Mdb, missing()).expect("open");
    cache.record(0, &[5u8; 64]).expect("record");
    let cache_dir = cache.dir().to_path_buf();
    assert!(cache_dir.exists());

    cache.clear().expect("clear");
    assert!(!cache_dir.exists(), "the ranges dir is removed on success");
    assert_eq!(cache.bytes(), 0);

    let reopened = RangeCache::open(dir.path(), Component::Mdb, missing()).expect("reopen");
    assert_eq!(reopened.bytes(), 0);
    assert!(reopened.get(0, 64).is_none());
}

#[test]
fn retry_budget_is_exhausted_and_persists() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cache = RangeCache::open(dir.path(), Component::Mdb, missing()).expect("open");
    for n in 1..=MAX_FETCH_ATTEMPTS {
        assert_eq!(cache.begin_attempt().expect("attempt"), n);
    }
    match cache.begin_attempt() {
        Err(CacheError::BudgetExhausted { attempts }) => {
            assert_eq!(attempts, MAX_FETCH_ATTEMPTS + 1)
        }
        other => panic!("expected BudgetExhausted, got {other:?}"),
    }
    assert_eq!(cache.attempts(), MAX_FETCH_ATTEMPTS + 1);

    let mut reopened = RangeCache::open(dir.path(), Component::Mdb, missing()).expect("reopen");
    assert_eq!(
        reopened.attempts(),
        MAX_FETCH_ATTEMPTS + 1,
        "budget survives a restart"
    );
    assert!(matches!(
        reopened.begin_attempt(),
        Err(CacheError::BudgetExhausted { .. })
    ));
}

#[test]
fn truncated_tail_is_discarded_and_repaired() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cache = RangeCache::open(dir.path(), Component::Mdb, missing()).expect("open");
    cache.record(0, &[4u8; 16]).expect("record");
    let log = cache.dir().join(LOG_NAME);
    let good = fs::metadata(&log).expect("log").len();
    drop(cache);

    let mut bytes = fs::read(&log).expect("read log");
    bytes.extend_from_slice(b"RG01\x01\x02"); // a crash mid-append
    fs::write(&log, &bytes).expect("write torn log");
    assert_eq!(fs::metadata(&log).expect("log").len(), good + 6);

    let cache = RangeCache::open(dir.path(), Component::Mdb, missing()).expect("reopen");
    assert_eq!(cache.bytes(), FRAME + 16, "only complete records count");
    assert_eq!(cache.get(0, 16).as_deref(), Some(&[4u8; 16][..]));
    assert_eq!(
        fs::metadata(&log).expect("log").len(),
        good,
        "the torn tail is truncated so later appends stay parseable"
    );
}

#[test]
fn data_ceiling_counts_frames_so_the_disk_size_is_bounded() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cache =
        RangeCache::open_with_limit(dir.path(), Component::Mdb, missing(), 60).expect("open");
    let log = cache.dir().join(LOG_NAME);
    assert!(cache.record(0, &[1u8; 32]).expect("record")); // 48 bytes on disk
    assert!(
        !cache
            .record(64, &[2u8; 32])
            .expect("record past the ceiling"),
        "the /data ceiling counts the whole frame, so 96 > 60 is refused"
    );
    assert_eq!(cache.bytes(), FRAME + 32);
    assert_eq!(fs::metadata(&log).expect("log").len(), FRAME + 32);
    const { assert!(MAX_CACHE_BYTES >= 60, "the default ceiling is a real bound") };
}

#[test]
fn adversarial_tiny_ranges_cannot_exceed_the_ceiling() {
    let dir = tempfile::tempdir().expect("tempdir");
    let limit = 1024;
    let mut cache =
        RangeCache::open_with_limit(dir.path(), Component::Mdb, missing(), limit).expect("open");
    let log = cache.dir().join(LOG_NAME);
    let mut accepted = 0u64;
    for offset in 0..400u64 {
        if cache.record(offset, &[0xAB]).expect("record") {
            accepted += 1;
        }
    }
    let on_disk = fs::metadata(&log).expect("log").len();
    eprintln!(
        "measured cache ceiling: limit={limit} records={accepted} on-disk={on_disk} (slack={})",
        limit - on_disk
    );
    assert!(
        on_disk <= limit,
        "on-disk {on_disk} exceeds the {limit}-byte ceiling"
    );
    assert_eq!(cache.bytes(), on_disk, "accounting is the file's real size");
    assert_eq!(
        accepted * (FRAME + 1),
        on_disk,
        "one frame per accepted 1-byte span: frame overhead is charged"
    );
    assert!(accepted < 400, "the ceiling must stop the appends");
    assert!(
        on_disk + FRAME + 1 > limit,
        "the next frame would not have fitted"
    );
    drop(cache);
    let reopened =
        RangeCache::open_with_limit(dir.path(), Component::Mdb, missing(), limit).expect("reopen");
    assert_eq!(reopened.bytes(), on_disk);
}

#[test]
fn missing_attempts_file_starts_a_fresh_budget() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cache = RangeCache::open(dir.path(), Component::Mdb, missing()).expect("open");
    assert_eq!(cache.attempts(), 0);
    assert_eq!(cache.begin_attempt().expect("first attempt"), 1);
}

#[test]
fn torn_attempts_file_is_never_a_fresh_budget() {
    let dir = tempfile::tempdir().expect("tempdir");
    drop(RangeCache::open(dir.path(), Component::Mdb, missing()).expect("open"));
    fs::write(
        dir.path().join("mdb").join("ranges").join(ATTEMPTS_NAME),
        b"ga",
    )
    .expect("tear the counter");

    let mut cache = RangeCache::open(dir.path(), Component::Mdb, missing()).expect("reopen");
    assert!(
        cache.attempts() >= MAX_FETCH_ATTEMPTS,
        "a torn counter is treated as the exhausted safe value, not zero"
    );
    assert!(matches!(
        cache.begin_attempt(),
        Err(CacheError::BudgetExhausted { .. })
    ));
}

#[test]
fn symlinked_component_dir_cannot_redirect_writes() {
    let root = tempfile::tempdir().expect("root tempdir");
    let outside = tempfile::tempdir().expect("outside tempdir");
    fs::create_dir_all(root.path().join("mdb")).expect("component dir");
    std::os::unix::fs::symlink(outside.path(), root.path().join("mdb").join("ranges"))
        .expect("plant the symlink");

    let err = RangeCache::open(root.path(), Component::Mdb, missing());
    assert!(err.is_err(), "a symlinked ranges dir must be refused");
    assert_eq!(
        fs::read_dir(outside.path()).expect("outside").count(),
        0,
        "nothing was written outside the root"
    );
}

#[test]
fn stale_log_is_compacted_so_the_ceiling_is_not_doubled() {
    for limit in [1024u64, 1024 * 1024] {
        let dir = tempfile::tempdir().expect("tempdir");
        let frames = limit / (FRAME + 1);
        let log = dir.path().join("mdb").join("ranges").join(LOG_NAME);

        // Generation 1 fills the cache to its ceiling.
        let mut first =
            RangeCache::open_with_limit(dir.path(), Component::Mdb, RangeSet::full(1 << 20), limit)
                .expect("open");
        for offset in 0..frames {
            assert!(first.record(offset, &[1u8]).expect("record"));
        }
        let filled = fs::metadata(&log).expect("log").len();
        assert!(filled <= limit);
        drop(first);

        // A new delta plan (the same component, a new `.zck`) has another
        // missing set. The stale frames cannot be used and must not leave their
        // bytes under the new plan's ceiling.
        let need = RangeSet::new(vec![Range {
            start: 1 << 19,
            end: (1 << 20) - 1,
        }]);
        let mut second =
            RangeCache::open_with_limit(dir.path(), Component::Mdb, need.clone(), limit)
                .expect("reopen");
        assert_eq!(second.bytes(), 0);
        assert_eq!(
            fs::metadata(&log).expect("log").len(),
            0,
            "stale frames are compacted away at open"
        );
        for offset in (1 << 19)..(1 << 19) + frames {
            assert!(second.record(offset, &[2u8]).expect("record"));
        }
        let on_disk = fs::metadata(&log).expect("log").len();
        assert!(on_disk <= limit, "on-disk {on_disk} > limit {limit}");
        assert_eq!(second.bytes(), on_disk, "bytes() is the real file size");
        assert!(
            on_disk + FRAME + 1 > limit,
            "the ceiling stopped the appends"
        );
        eprintln!(
            "measured stale-log ceiling: limit={limit} gen1_on_disk={filled} gen2_on_disk={on_disk} (uncompacted would be {})",
            filled + on_disk
        );
        drop(second);

        let reopened =
            RangeCache::open_with_limit(dir.path(), Component::Mdb, need, limit).expect("reload");
        assert_eq!(reopened.bytes(), on_disk);
        assert_eq!(fs::metadata(&log).expect("log").len(), on_disk);
    }
}

#[test]
fn partial_stale_log_keeps_only_frames_the_plan_can_use() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cache =
        RangeCache::open_with_limit(dir.path(), Component::Mdb, missing(), 4096).expect("open");
    cache.record(0, &[7u8; 32]).expect("record");
    cache.record(100, &[9u8; 32]).expect("record");
    drop(cache);

    let need = RangeSet::new(vec![Range {
        start: 100,
        end: 199,
    }]);
    let cache =
        RangeCache::open_with_limit(dir.path(), Component::Mdb, need, 4096).expect("reopen");
    let log = cache.dir().join(LOG_NAME);
    assert_eq!(cache.bytes(), FRAME + 32);
    assert_eq!(fs::metadata(&log).expect("log").len(), FRAME + 32);
    assert!(cache.get(0, 32).is_none(), "the stale frame is gone");
    assert_eq!(cache.get(100, 32).as_deref(), Some(&[9u8; 32][..]));
}

#[test]
fn full_success_resets_the_delta_retry_budget() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cache = RangeCache::open(dir.path(), Component::Mdb, missing()).expect("open");
    for _ in 0..MAX_FETCH_ATTEMPTS {
        cache.begin_attempt().expect("attempt");
    }
    assert!(matches!(
        cache.begin_attempt(),
        Err(CacheError::BudgetExhausted { .. })
    ));
    // A local full SWU installed successfully instead of the abandoned delta:
    // the device no longer needs that delta, so the next delta may be tried.
    cache.install_succeeded().expect("full install success");
    assert_eq!(cache.attempts(), 0);
    assert_eq!(cache.begin_attempt().expect("delta allowed again"), 1);
    drop(cache);
    let reopened = RangeCache::open(dir.path(), Component::Mdb, missing()).expect("reopen");
    assert_eq!(reopened.attempts(), 1, "the reset is persisted");
}

#[test]
fn every_path_stays_inside_the_component_dir() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut mdb = RangeCache::open(dir.path(), Component::Mdb, missing()).expect("open mdb");
    mdb.record(0, &[1u8; 8]).expect("record");
    mdb.begin_attempt().expect("attempt");
    let mdb_dir = mdb.dir().to_path_buf();
    assert_eq!(mdb_dir, dir.path().join("mdb").join("ranges"));
    assert!(mdb_dir.starts_with(dir.path()), "contained under the root");

    let mut dbc = RangeCache::open(dir.path(), Component::Dbc, missing()).expect("open dbc");
    dbc.record(0, &[2u8; 8]).expect("record");
    assert_eq!(dbc.dir(), dir.path().join("dbc").join("ranges"));
    assert_ne!(dbc.dir(), mdb_dir.as_path());

    let mut files = Vec::new();
    walk(dir.path(), &mut files);
    assert!(!files.is_empty());
    for f in &files {
        assert!(
            f.starts_with(&mdb_dir) || f.starts_with(dbc.dir()),
            "{} escaped the component dir",
            f.display()
        );
    }
    assert!(
        !dir.path()
            .join("mdb")
            .join("ranges")
            .join("..")
            .join("..")
            .exists()
            || mdb_dir.exists(),
        "no traversal above the root"
    );
}

fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in fs::read_dir(dir).expect("read_dir") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        if entry.file_type().expect("file type").is_dir() {
            walk(&path, out);
        } else {
            out.push(path);
        }
    }
}

#[test]
fn disk_backed_cache_serves_multi_megabyte_data_and_compacts_streaming() {
    let dir = tempfile::tempdir().expect("tempdir");
    let block_size = 64 * 1024usize;
    let blocks = 64u64; // 4 MiB total payload
    let total = blocks * block_size as u64;
    let mut cache =
        RangeCache::open(dir.path(), Component::Mdb, RangeSet::full(total)).expect("open");

    for i in 0..blocks {
        let mut payload = vec![(i as u8).wrapping_mul(37).wrapping_add(11); block_size];
        payload[0] = i as u8;
        payload[block_size - 1] = !i as u8;
        assert!(cache
            .record(i * block_size as u64, &payload)
            .expect("record"));
    }
    assert_eq!(cache.entry_count(), blocks as usize);
    assert_eq!(cache.bytes(), blocks * (FRAME + block_size as u64));

    // Spot-check reads directly from disk (including sub-slices).
    let mid = cache.get(31 * block_size as u64, 16).expect("hit");
    assert_eq!(mid[0], 31);
    assert_eq!(mid[1], 31u8.wrapping_mul(37).wrapping_add(11));
    let tail = cache
        .get(63 * block_size as u64 + (block_size as u64 - 4), 4)
        .expect("tail hit");
    assert_eq!(tail[3], !63u8);
    assert!(cache.contains(0, block_size as u64));
    drop(cache);

    // Reopen with only the upper half in the missing set -> streaming compact
    // keeps exact 32 blocks and updates disk offsets cleanly.
    let half = RangeSet::new([Range {
        start: 32 * block_size as u64,
        end: total - 1,
    }]);
    let compacted = RangeCache::open(dir.path(), Component::Mdb, half).expect("compact");
    assert_eq!(compacted.entry_count(), 32);
    assert_eq!(compacted.bytes(), 32 * (FRAME + block_size as u64));
    assert!(compacted.get(0, 16).is_none());
    let kept = compacted.get(32 * block_size as u64, 8).expect("kept");
    assert_eq!(kept[0], 32);
}
