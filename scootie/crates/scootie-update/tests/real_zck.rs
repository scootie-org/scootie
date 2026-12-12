//! The `.zck` plan against a **real** zchunk file.
//!
//! The hand-rolled fixtures in `zckplan.rs` and `local_zck.rs` encode the header
//! framing themselves, so they cannot catch a framing mistake shared with the
//! parser. This file closes that hole with the tools that produce and read real
//! files:
//!
//! * `zck -u --chunk-hash-type sha256` writes the artifact exactly as
//!   `tools/release-publish.py` publishes it;
//! * `zck_read_header` reports the authoritative "Header size" / "Data size";
//! * `tools/release-publish.py`'s `parse_zck_header` is the reference parser the
//!   publisher already uses.
//!
//! If a tool is missing the test fails with a `SKIP-REASON` and the exact path
//! it looked for — never a silent pass.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use scootie_update::config::Component;
use scootie_update::range::cache::RangeCache;
use scootie_update::zckplan;

fn scratch() -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "real-zck-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// `$ZCK`, the zchunk build under `/tmp`, or `zck` on `PATH`.
fn zck_binary() -> PathBuf {
    if let Ok(path) = std::env::var("ZCK") {
        return PathBuf::from(path);
    }
    let candidate = PathBuf::from("/tmp/zchunk-build/prefix/bin/zck");
    if candidate.is_file() {
        return candidate;
    }
    if Command::new("zck").arg("--version").output().is_ok() {
        return PathBuf::from("zck");
    }
    panic!(
        "SKIP-REASON: no zchunk `zck` binary (checked $ZCK, \
         /tmp/zchunk-build/prefix/bin/zck and PATH): the real-format test cannot run"
    )
}

/// `zck_read_header`, beside `zck` when it was found by path.
fn header_reader(zck: &Path) -> PathBuf {
    if let Some(dir) = zck.parent() {
        let candidate = dir.join("zck_read_header");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("zck_read_header")
}

fn reference_parser() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../tools/release-publish.py")
        .canonicalize()
        .unwrap_or_else(|e| panic!("SKIP-REASON: tools/release-publish.py not found: {e}"))
}

/// A deterministic ~300 KiB image; the content is irrelevant to the framing.
fn image(len: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(len);
    out
}

struct Fixture {
    dir: PathBuf,
    zck: PathBuf,
    len: u64,
}

fn build() -> Fixture {
    let dir = scratch();
    let source = dir.join("slot.img");
    std::fs::write(&source, image(300_000)).expect("write image");
    let zck = dir.join("scootie-mdb-v6.img.zck");
    let bin = zck_binary();
    let mut cmd = Command::new(&bin);
    if let Some(lib) = bin.parent().and_then(|p| p.parent()).map(|p| p.join("lib")) {
        if lib.is_dir() {
            let existing = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
            let val = if existing.is_empty() {
                lib.display().to_string()
            } else {
                format!("{}:{existing}", lib.display())
            };
            cmd.env("LD_LIBRARY_PATH", val);
        }
    }
    let output = cmd
        .args(["-u", "--chunk-hash-type", "sha256", "-o"])
        .arg(&zck)
        .arg(&source)
        .output()
        .expect("run zck");
    assert!(
        output.status.success(),
        "zck failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let len = std::fs::metadata(&zck).expect("zck metadata").len();
    Fixture { dir, zck, len }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// One line of `zck_read_header` output's `label: value` shape.
fn field(stdout: &str, label: &str) -> u64 {
    stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix(&format!("{label}: ")))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or_else(|| panic!("{label}: not in\n{stdout}"))
}

/// The header extent, the chunk starts and the plan total agree with `zck`'s
/// own reader and with the publisher's reference parser.
#[test]
fn real_zck_plan_agrees_with_the_tools_that_write_and_read_it() {
    let fixture = build();
    let plan = zckplan::Plan::open(&fixture.zck).expect("parse a real .zck");

    // 1. The header extent: `zck_read_header` is the authority.
    let bin = zck_binary();
    let mut hdr_cmd = Command::new(header_reader(&bin));
    if let Some(lib) = bin.parent().and_then(|p| p.parent()).map(|p| p.join("lib")) {
        if lib.is_dir() {
            let existing = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
            let val = if existing.is_empty() {
                lib.display().to_string()
            } else {
                format!("{}:{existing}", lib.display())
            };
            hdr_cmd.env("LD_LIBRARY_PATH", val);
        }
    }
    let header = hdr_cmd
        .arg(&fixture.zck)
        .output()
        .expect("run zck_read_header");
    assert!(
        header.status.success(),
        "zck_read_header failed: {}",
        String::from_utf8_lossy(&header.stderr)
    );
    let stdout = String::from_utf8_lossy(&header.stdout).into_owned();
    let header_size = field(&stdout, "Header size");
    let data_size = field(&stdout, "Data size");
    assert_eq!(plan.header_len, header_size, "header extent");
    assert_eq!(plan.total, data_size, "plan total is the data size");
    assert_eq!(
        plan.header_len + plan.total,
        fixture.len,
        "the plan covers the file exactly: header + chunk bodies"
    );

    // 2. The same numbers from the publisher's parser, chunk starts included.
    let script = "import importlib.util, json, sys\n\
         spec = importlib.util.spec_from_file_location('rp', sys.argv[1])\n\
         rp = importlib.util.module_from_spec(spec); spec.loader.exec_module(rp)\n\
         h = rp.parse_zck_header(open(sys.argv[2], 'rb').read())\n\
         print(json.dumps({'header_length': h['header_length'], 'body_size': h['body_size'],\n\
         'starts': [c['start'] for c in h['chunks']],\n\
         'comps': [c['comp_size'] for c in h['chunks']],\n\
         'flags': h['flags'], 'chunk_hash_type': h['chunk_hash_type']}))\n";
    let reference = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(reference_parser())
        .arg(&fixture.zck)
        .output()
        .expect("run python3");
    assert!(
        reference.status.success(),
        "reference parser failed: {}",
        String::from_utf8_lossy(&reference.stderr)
    );
    let reference: serde_json::Value =
        serde_json::from_slice(&reference.stdout).expect("reference parser JSON");
    assert_eq!(
        reference["header_length"].as_u64(),
        Some(plan.header_len),
        "reference header_length"
    );
    assert_eq!(
        reference["body_size"].as_u64(),
        Some(plan.total),
        "reference body_size"
    );
    let starts: Vec<u64> = reference["starts"]
        .as_array()
        .expect("starts")
        .iter()
        .map(|v| v.as_u64().expect("start"))
        .collect();
    let comps: Vec<u64> = reference["comps"]
        .as_array()
        .expect("comps")
        .iter()
        .map(|v| v.as_u64().expect("comp"))
        .collect();
    assert_eq!(
        plan.chunks.iter().map(|c| c.start).collect::<Vec<_>>(),
        starts,
        "chunk starts"
    );
    assert_eq!(
        plan.chunks.iter().map(|c| c.len).collect::<Vec<_>>(),
        comps,
        "chunk lengths"
    );
    // This is the delta shape the device can serve (flag 4 + sha256 + zstd).
    assert_eq!(reference["flags"].as_u64(), Some(4));
    assert_eq!(reference["chunk_hash_type"].as_u64(), Some(1));
}

/// Every offset the plan hands to the range server is a real byte range in the
/// file, and the estimate accounts for exactly the plan's body.
#[test]
fn real_zck_plan_body_reads_the_whole_body_and_the_estimate_matches_it() {
    use std::os::unix::fs::FileExt;

    let fixture = build();
    let plan = zckplan::Plan::open(&fixture.zck).expect("parse a real .zck");
    let file = std::fs::File::open(&fixture.zck).expect("open .zck");

    // The bodies are contiguous from the header to the end of the file.
    let mut expected = plan.header_len;
    for chunk in &plan.chunks {
        assert_eq!(chunk.start, expected, "chunk bodies are contiguous");
        assert!(
            chunk.start + chunk.len <= fixture.len,
            "chunk inside the file"
        );
        expected += chunk.len;
    }
    assert_eq!(
        expected, fixture.len,
        "the bodies reach the end of the file"
    );

    // Read the plan's body ranges straight from the file.
    let mut read = 0u64;
    for range in plan.body().ranges() {
        let mut buf = vec![0u8; range.len() as usize];
        file.read_exact_at(&mut buf, range.start)
            .expect("read body");
        assert_eq!(buf.len() as u64, range.len());
        read += buf.len() as u64;
    }
    assert_eq!(read, plan.total, "the body ranges cover the plan total");
    assert_eq!(
        read,
        fixture.len - plan.header_len,
        "and nothing of the header"
    );

    // The estimate measures the real offsets through the range cache.
    let cache_root = fixture.dir.join("cache");
    let body = plan.body();
    let mut cache = RangeCache::open(&cache_root, Component::Mdb, body.clone()).expect("cache");
    let fresh = plan.estimate(&cache);
    assert_eq!(
        fresh,
        zckplan::Estimate {
            total: plan.total,
            reused: 0,
            fetch: plan.total
        }
    );
    // Prime one full chunk, exactly as a previous attempt would have.
    let chunk = *plan
        .chunks
        .iter()
        .find(|chunk| chunk.len > 0)
        .expect("a data chunk");
    let mut buf = vec![0u8; chunk.len as usize];
    file.read_exact_at(&mut buf, chunk.start)
        .expect("read chunk");
    assert!(cache.record(chunk.start, &buf).expect("record"));
    let after = plan.estimate(&cache);
    assert_eq!(after.reused, chunk.len);
    assert_eq!(after.fetch, plan.total - chunk.len);
    assert_eq!(after.reused + after.fetch, plan.total);
    let _ = body;
}
