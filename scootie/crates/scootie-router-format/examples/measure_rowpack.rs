use scootie_router_format::patch::{diff_patch, encode_patch, encode_patch_with_context};
use scootie_router_format::read_base_pack_files;
use scootie_router_format::row::*;
use std::path::Path;
use std::time::Instant;

fn report(label: &str, records: &[scootie_router_format::RawRecord]) -> Vec<u8> {
    let t = Instant::now();
    let pack = encode_row_pack(records).unwrap();
    let header = parse_row_pack_header(&pack).unwrap();
    let (dec, summary) = decode_row_pack(&pack).unwrap();
    assert_eq!(dec.len(), records.len());
    println!(
        "{}: records={} pack_bytes={} ({:.2} MB) header={} index={} ({:.2} MB) rows={} ({:.2} MB) root={} secs={:.2}",
        label,
        records.len(),
        pack.len(),
        pack.len() as f64 / 1e6,
        ROW_PACK_HEADER_LEN,
        header.index_len,
        header.index_len as f64 / 1e6,
        header.rows_len,
        header.rows_len as f64 / 1e6,
        summary.root_hash.iter().take(4).map(|b| format!("{b:02x}")).collect::<String>(),
        t.elapsed().as_secs_f64()
    );
    // per-kind row bytes and index bytes estimated from entries
    let entries = row_pack_index(&pack).unwrap();
    for kind in scootie_router_format::RecordKind::ALL {
        let mut count = 0u64;
        let mut row_bytes = 0u64;
        for e in &entries {
            if e.kind == kind {
                count += 1;
                row_bytes += e.len as u64;
            }
        }
        println!(
            "  kind {}: count={} rows={} ({:.2} MB)",
            kind as u8,
            count,
            row_bytes,
            row_bytes as f64 / 1e6
        );
    }
    pack
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (old_path, new_path) = (&args[1], &args[2]);
    let region = args.get(3).cloned().unwrap_or_else(|| "bb".to_string());
    let old_ver = args.get(4).cloned().unwrap_or_else(|| "march".to_string());
    let new_ver = args.get(5).cloned().unwrap_or_else(|| "latest".to_string());
    let t = Instant::now();
    let (old, _) = read_base_pack_files(Path::new(old_path)).unwrap();
    let (new, _) = read_base_pack_files(Path::new(new_path)).unwrap();
    println!(
        "loaded old={} new={} secs={:.2}",
        old.len(),
        new.len(),
        t.elapsed().as_secs_f64()
    );
    let old_pack = report("old", &old);
    let new_pack = report("new", &new);

    let t = Instant::now();
    let patch = diff_patch(&old, &new, &region, &new_ver).unwrap();
    let full_patch_bytes = encode_patch(&patch).unwrap();
    let ctx = RowRefContext::from_records(&new);
    let patch_bytes = encode_patch_with_context(&patch, &ctx).unwrap();
    println!(
        "full_ref_patch_bytes={} ({:.2} MB)",
        full_patch_bytes.len(),
        full_patch_bytes.len() as f64 / 1e6
    );
    let mut put_row_bytes = 0usize;
    for r in &patch.puts {
        put_row_bytes += encode_row_with_context(r, &ctx).unwrap().len();
    }
    // Encode a patch with only deletions to measure deletion metadata bytes.
    let mut del_only = patch.clone();
    del_only.puts.clear();
    del_only.target_root = del_only.router_root; // bypass? encode validates metadata root; instead measure via full minus puts manually below
    let _ = del_only;
    // Exact wire size contribution of router puts + deletion section:
    let base_patch_no_rows = {
        let mut p = patch.clone();
        p.puts.clear();
        p.deletes.clear();
        encode_patch_with_context(&p, &ctx).unwrap()
    };
    let mut p_del = patch.clone();
    p_del.puts.clear();
    let del_only_bytes = encode_patch_with_context(&p_del, &ctx).unwrap();
    let header_overhead = base_patch_no_rows.len();
    let deletion_section_bytes = del_only_bytes.len().saturating_sub(header_overhead);
    let put_wire_bytes = patch_bytes
        .len()
        .saturating_sub(header_overhead + deletion_section_bytes);
    println!(
        "router patch: puts={} deletes={} put_row_bytes={} ({:.2} MB) put_wire_bytes={} ({:.2} MB) deletion_wire_bytes={} ({:.2} MB) total_patch_bytes={} ({:.2} MB) header_overhead={} secs={:.2}",
        patch.puts.len(),
        patch.deletes.len(),
        put_row_bytes,
        put_row_bytes as f64 / 1e6,
        put_wire_bytes,
        put_wire_bytes as f64 / 1e6,
        deletion_section_bytes,
        deletion_section_bytes as f64 / 1e6,
        patch_bytes.len(),
        patch_bytes.len() as f64 / 1e6,
        header_overhead,
        t.elapsed().as_secs_f64()
    );
    let mut comp = zstd::bulk::Compressor::new(12).unwrap();
    let z_patch = comp.compress(&patch_bytes).unwrap();
    println!(
        "zstd12 patch total={} ({:.2} MB)",
        z_patch.len(),
        z_patch.len() as f64 / 1e6
    );
    let _ = (old_pack, new_pack);
    println!("done old_ver={} new_ver={}", old_ver, new_ver);
}
