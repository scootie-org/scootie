//! Regression check on the generated Slint dashboard code: it must never
//! allocate mid-frame `GL_STENCIL_INDEX8` offscreen FBOs (`Opacity::need_layer`,
//! `Layer`, or `BoxShadow`), which corrupt `GL_STENCIL_TEST` on Vivante GC880
//! (etnaviv).

use std::collections::HashMap;
use std::fs;
use std::path::Path;

fn extract_ident_after<'a>(s: &'a str, prefix: &str) -> Option<(&'a str, &'a str)> {
    let idx = s.find(prefix)?;
    let rest = &s[idx + prefix.len()..];
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    Some((&rest[..end], &rest[end..]))
}

fn parse_u32_field(body: &str, name: &str) -> Option<usize> {
    let idx = body.find(name)?;
    let rest = body[idx + name.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

fn parse_struct_item_types(src: &str) -> HashMap<(&str, &str), &str> {
    let mut types = HashMap::new();
    let mut cursor = src;
    while let Some(pos) = cursor.find("struct Inner") {
        let after_struct = &cursor[pos + "struct ".len()..];
        let Some(name_end) = after_struct.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        else {
            break;
        };
        let sname = &after_struct[..name_end];
        let rest = &after_struct[name_end..];
        let Some(brace_open) = rest.find('{') else {
            cursor = rest;
            continue;
        };
        let body_start = &rest[brace_open + 1..];
        let Some(brace_close) = body_start.find('}') else {
            break;
        };
        let body = &body_start[..brace_close];
        let mut fcur = body;
        while let Some((fname, after_f)) = extract_ident_after(fcur, "r#") {
            let trimmed = after_f.trim_start();
            if let Some(after_colon) = trimmed.strip_prefix(':') {
                let after_colon = after_colon.trim_start();
                if let Some((ty, after_ty)) = extract_ident_after(after_colon, "sp :: r#") {
                    types.insert((sname, fname), ty);
                    fcur = after_ty;
                    continue;
                }
            }
            fcur = after_f;
        }
        cursor = &body_start[brace_close + 1..];
    }
    types
}

#[derive(Debug)]
struct TreeNode {
    is_item: bool,
    children_count: usize,
    children_index: usize,
    item_array_index: Option<usize>,
}

fn parse_item_tree_nodes(tree_slice: &str) -> Vec<TreeNode> {
    let mut nodes = Vec::new();
    let mut cur = tree_slice;
    while let Some(pos) = cur.find("ItemTreeNode :: ") {
        let after = &cur[pos + "ItemTreeNode :: ".len()..];
        let Some(kind_end) = after.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) else {
            break;
        };
        let kind = &after[..kind_end];
        let Some(open) = after[kind_end..].find('{') else {
            break;
        };
        let body_start = &after[kind_end + open + 1..];
        let Some(close) = body_start.find('}') else {
            break;
        };
        let body = &body_start[..close];
        nodes.push(TreeNode {
            is_item: kind == "Item",
            children_count: parse_u32_field(body, "children_count").unwrap_or(0),
            children_index: parse_u32_field(body, "children_index").unwrap_or(0),
            item_array_index: parse_u32_field(body, "item_array_index"),
        });
        cur = &body_start[close + 1..];
    }
    nodes
}

fn parse_item_array_fields(arr_slice: &str) -> Vec<(&str, &str)> {
    let mut fields = Vec::new();
    for entry in arr_slice.split("sp :: VOffset :: new").skip(1) {
        let mut last = ("?", "?");
        let mut cur = entry;
        while let Some(pos) = cur.find("Inner") {
            let after_inner = &cur[pos..];
            let end = after_inner
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after_inner.len());
            let st = &after_inner[..end];
            let rest = &after_inner[end..];
            if let Some(fo_pos) = rest.find(":: FIELD_OFFSETS . r#") {
                // Only match when `:: FIELD_OFFSETS` immediately follows `st` (whitespace allowed).
                if rest[..fo_pos].trim().is_empty() {
                    let fname_start = &rest[fo_pos + ":: FIELD_OFFSETS . r#".len()..];
                    let fend = fname_start
                        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                        .unwrap_or(fname_start.len());
                    last = (st, &fname_start[..fend]);
                    cur = &fname_start[fend..];
                    continue;
                }
            }
            cur = rest;
        }
        fields.push(last);
    }
    fields
}

#[test]
fn compiled_slint_has_no_offscreen_fbo_layers() {
    let main_rs = Path::new(env!("OUT_DIR")).join("main.rs");
    let src =
        fs::read_to_string(&main_rs).unwrap_or_else(|e| panic!("read {}: {e}", main_rs.display()));

    let field_types = parse_struct_item_types(&src);
    assert!(
        !field_types.is_empty(),
        "failed to parse generated Slint structs from {}",
        main_rs.display()
    );

    let forbidden: Vec<_> = field_types
        .iter()
        .filter(|(_, ty)| matches!(**ty, "Layer" | "BoxShadow"))
        .map(|((st, fn_), ty)| format!("{st}.{fn_}: {ty}"))
        .collect();
    assert!(
        forbidden.is_empty(),
        "forbidden offscreen FBO items found in compiled Slint UI: {forbidden:?}"
    );

    let mut trees_checked = 0usize;
    let mut direct_opacities_seen = 0usize;
    let mut layered_opacities = Vec::new();

    let mut cur = src.as_str();
    while let Some(ti) = cur.find("const ITEM_TREE : [sp :: ItemTreeNode") {
        let after_ti = &cur[ti..];
        let te = after_ti
            .find("] ;")
            .expect("unterminated ITEM_TREE in generated main.rs");
        let after_te = &after_ti[te + 3..];
        let ai = after_te
            .find("const ITEM_ARRAY")
            .expect("missing ITEM_ARRAY after ITEM_TREE");
        let after_ai = &after_te[ai..];
        let ae = after_ai
            .find("] ;")
            .expect("unterminated ITEM_ARRAY in generated main.rs");

        let nodes = parse_item_tree_nodes(&after_ti[..te]);
        let arr_fields = parse_item_array_fields(&after_ai[..ae]);
        trees_checked += 1;

        for node in &nodes {
            if !node.is_item {
                continue;
            }
            let Some(ia) = node.item_array_index else {
                continue;
            };
            let Some(&(st, fn_)) = arr_fields.get(ia) else {
                continue;
            };
            if field_types.get(&(st, fn_)) != Some(&"Opacity") {
                continue;
            }
            if node.children_count > 1 {
                layered_opacities.push(format!("{st}.{fn_} ({} children)", node.children_count));
            } else if node.children_count == 1 {
                let child = &nodes[node.children_index];
                if !child.is_item || child.children_count > 0 {
                    let child_desc = child
                        .item_array_index
                        .and_then(|cia| arr_fields.get(cia))
                        .map(|&(cst, cfn)| {
                            let cty = field_types.get(&(cst, cfn)).copied().unwrap_or("?");
                            format!("{cfn}({cty}, children={})", child.children_count)
                        })
                        .unwrap_or_else(|| "dynamic".to_string());
                    layered_opacities.push(format!("{st}.{fn_} -> {child_desc}"));
                } else {
                    direct_opacities_seen += 1;
                }
            }
        }

        cur = &after_ai[ae + 3..];
    }

    assert!(
        trees_checked > 0 && direct_opacities_seen > 0,
        "sanity check failed: trees_checked={trees_checked}, direct_opacities_seen={direct_opacities_seen}"
    );
    assert!(
        layered_opacities.is_empty(),
        "Opacity::need_layer() would allocate offscreen FBOs for: {layered_opacities:#?}"
    );
}
