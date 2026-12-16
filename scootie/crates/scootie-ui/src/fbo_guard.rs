//! Regression checks ensuring the compiled Slint dashboard never allocates
//! mid-frame `GL_STENCIL_INDEX8` offscreen FBOs (`Opacity::need_layer`,
//! `Layer`, `BoxShadow`, or `Image.colorize`), which corrupt `GL_STENCIL_TEST`
//! on Vivante GC880 (etnaviv).

use std::fs;
use std::path::Path;

fn collect_slint_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_slint_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("slint")
            && path.file_name().and_then(|n| n.to_str()) != Some("simulator.slint")
        {
            out.push(path);
        }
    }
}

#[test]
fn slint_sources_have_no_colorize_or_shadow_fbo_triggers() {
    let ui_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let mut files = Vec::new();
    collect_slint_files(&ui_dir, &mut files);
    assert!(
        !files.is_empty(),
        "no .slint files found under {}",
        ui_dir.display()
    );

    let mut violations = Vec::new();
    for file in files {
        let text = fs::read_to_string(&file).unwrap();
        for (idx, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            for banned in ["colorize:", "drop-shadow", "cache-rendering-hint"] {
                if code.contains(banned) {
                    violations.push(format!("{}:{}: {}", file.display(), idx + 1, banned));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "banned offscreen FBO properties in Slint UI: {violations:#?}"
    );
}

#[derive(Default)]
struct RecordingRenderer {
    commands: std::rc::Rc<std::cell::RefCell<Vec<femtovg::renderer::Command>>>,
}

struct DummyImage {
    info: femtovg::ImageInfo,
}

impl femtovg::Renderer for RecordingRenderer {
    type Image = DummyImage;
    type NativeTexture = ();
    type ExternalTexture = ();
    type RenderOutput = ();
    type CommandBuffer = ();

    fn set_size(&mut self, _width: u32, _height: u32, _dpi: f32) {}

    fn render(
        &mut self,
        _output: impl Into<Self::RenderOutput>,
        _images: &mut femtovg::ImageStore<Self::Image>,
        _verts: &[femtovg::renderer::Vertex],
        commands: Vec<femtovg::renderer::Command>,
    ) {
        *self.commands.borrow_mut() = commands;
    }

    fn alloc_image(&mut self, info: femtovg::ImageInfo) -> Result<Self::Image, femtovg::ErrorKind> {
        Ok(DummyImage { info })
    }

    fn create_image_from_native_texture(
        &mut self,
        _native_texture: Self::NativeTexture,
        _info: femtovg::ImageInfo,
    ) -> Result<Self::Image, femtovg::ErrorKind> {
        Err(femtovg::ErrorKind::UnsupportedImageFormat)
    }

    fn create_image_from_external_texture(
        &mut self,
        _external_texture: Self::ExternalTexture,
        _info: femtovg::ImageInfo,
    ) -> Result<Self::Image, femtovg::ErrorKind> {
        Err(femtovg::ErrorKind::UnsupportedImageFormat)
    }

    fn update_image(
        &mut self,
        image: &mut Self::Image,
        data: femtovg::ImageSource,
        x: usize,
        y: usize,
    ) -> Result<(), femtovg::ErrorKind> {
        data.check_update(&image.info, x, y)
    }

    fn delete_image(&mut self, _image: Self::Image, _image_id: femtovg::ImageId) {}

    fn screenshot(
        &mut self,
    ) -> Result<femtovg::imgref::ImgVec<femtovg::rgb::RGBA8>, femtovg::ErrorKind> {
        Ok(femtovg::imgref::ImgVec::new(Vec::new(), 0, 0))
    }
}

/// Verifies that our vendored `femtovg` renderer emits zero `GL_STENCIL_TEST`
/// draw commands (`ConcaveFill` / `StencilStroke`) for the primitives used on
/// the cluster screen: rounded pills/cards, CCW convex arrow heads, stroked
/// arcs/rings, and `116.3 px` `Roboto-Bold` glyphs.
///
/// Why: Vivante GC880 (`etnaviv`) drops/corrupts `GL_STENCIL_TEST` mid-frame
/// when stencil commands run, causing stroked arcs, rounded pills, and large
/// outline-filled glyphs (`P`, speed digits) to disappear or render as hollow
/// 1 px outlines. Keeping all cluster draws on `ConvexFill`, single-pass
/// `Stroke`, and swash glyph-atlas `Triangles` avoids the stencil buffer
/// completely.
#[test]
fn femtovg_cluster_shapes_and_glyphs_emit_zero_stencil_commands() {
    use femtovg::{
        renderer::CommandType, Canvas, Color, Paint, Path as VgPath, PositionedGlyph, Solidity,
        TextContext,
    };

    let font_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/fonts/Roboto-Bold.ttf");
    let font_bytes =
        fs::read(&font_path).unwrap_or_else(|e| panic!("read {}: {e}", font_path.display()));
    let face = ttf_parser::Face::parse(&font_bytes, 0).expect("parse Roboto-Bold.ttf");
    let glyph_p = face.glyph_index('P').expect("P glyph").0;
    let glyph_9 = face.glyph_index('9').expect("9 glyph").0;

    let text_ctx = TextContext::default();
    let font_id = text_ctx
        .add_font_mem(&font_bytes)
        .expect("register Roboto-Bold.ttf");

    let renderer = RecordingRenderer::default();
    let recorded = renderer.commands.clone();
    let mut canvas = Canvas::new_with_text_context(renderer, text_ctx).unwrap();
    canvas.set_size(480, 480, 1.0);

    let fill_paint = Paint::color(Color::rgb(0x1c, 0x92, 0xeb)).with_anti_alias(true);
    let stroke_paint = Paint::color(Color::rgb(0x42, 0x42, 0x42))
        .with_line_width(19.4)
        .with_anti_alias(true);

    // Blue 0% capsule (r == h/2)
    let mut capsule = VgPath::new();
    capsule.rounded_rect(215.5, 385.3, 29.4, 19.4, 9.7);
    canvas.fill_path(&capsule, &fill_paint);

    // Street pill (r == h/2)
    let mut street_pill = VgPath::new();
    street_pill.rounded_rect(107.5, 434.0, 265.0, 21.0, 10.5);
    canvas.fill_path(&street_pill, &fill_paint);

    // Standard rounded card
    let mut card = VgPath::new();
    card.rounded_rect(40.0, 40.0, 200.0, 80.0, 12.0);
    canvas.fill_path(&card, &fill_paint);

    // Left turn arrow triangle head (CCW in screen coords -> ConvexFill)
    let mut left_head = VgPath::new();
    left_head.move_to(39.5, 91.0);
    left_head.line_to(64.0, 115.5);
    left_head.line_to(64.0, 66.5);
    left_head.line_to(39.5, 91.0);
    left_head.close();
    canvas.fill_path(&left_head, &fill_paint);

    // Right turn arrow triangle head (CCW in screen coords -> ConvexFill)
    let mut right_head = VgPath::new();
    right_head.move_to(445.5, 89.58);
    right_head.line_to(421.0, 65.08);
    right_head.line_to(421.0, 114.08);
    right_head.line_to(445.5, 89.58);
    right_head.close();
    canvas.fill_path(&right_head, &fill_paint);

    // Dial arc stroke (default Paint::stencil_strokes == false)
    let mut arc = VgPath::new();
    arc.arc(240.0, 224.0, 168.0, 1.59, 5.70, Solidity::Solid);
    canvas.stroke_path(&arc, &stroke_paint);

    // Large cluster P / speed glyphs (116.3 px) must use glyph atlas Triangles
    let glyph_paint = Paint::color(Color::white()).with_font_size(116.3);
    canvas
        .fill_glyph_run(
            font_id,
            &[],
            [
                PositionedGlyph {
                    x: 180.0,
                    y: 260.0,
                    glyph_id: glyph_p,
                },
                PositionedGlyph {
                    x: 260.0,
                    y: 260.0,
                    glyph_id: glyph_9,
                },
            ],
            &glyph_paint,
        )
        .expect("fill 116.3px cluster glyphs");

    canvas.flush_to_output(());

    let cmds = recorded.borrow();
    let convex_fills = cmds
        .iter()
        .filter(|c| matches!(c.cmd_type(), CommandType::ConvexFill { .. }))
        .count();
    let plain_strokes = cmds
        .iter()
        .filter(|c| matches!(c.cmd_type(), CommandType::Stroke { .. }))
        .count();
    let glyph_triangles = cmds
        .iter()
        .filter(|c| matches!(c.cmd_type(), CommandType::Triangles { .. }))
        .count();
    let stencil_cmds: Vec<_> = cmds
        .iter()
        .filter(|c| {
            matches!(
                c.cmd_type(),
                CommandType::ConcaveFill { .. } | CommandType::StencilStroke { .. }
            )
        })
        .collect();

    assert_eq!(
        convex_fills, 5,
        "all pills, cards, and arrow heads must use ConvexFill"
    );
    assert_eq!(plain_strokes, 1, "dial arc must use single-pass Stroke");
    assert!(
        glyph_triangles >= 1,
        "116.3px P and 9 glyphs must rasterize through the swash glyph atlas"
    );
    assert!(
        stencil_cmds.is_empty(),
        "expected zero stencil draw commands, got {}",
        stencil_cmds.len()
    );
}

fn parse_literal_xy(line: &str) -> Option<(f32, f32)> {
    let x_pos = line.find("x:")?;
    let x_rest = line[x_pos + 2..].trim_start();
    let x_end = x_rest.find(';')?;
    let x: f32 = x_rest[..x_end].trim().parse().ok()?;

    let y_pos = line.find("y:")?;
    let y_rest = line[y_pos + 2..].trim_start();
    let y_end = y_rest.find(';')?;
    let y: f32 = y_rest[..y_end].trim().parse().ok()?;
    Some((x, y))
}

fn parse_literal_polygon(body: &str) -> Option<femtovg::Path> {
    let mut path = femtovg::Path::new();
    let mut count = 0usize;
    for raw in body.lines() {
        let line = raw.split("//").next().unwrap_or("").trim();
        if line.starts_with("MoveTo") {
            let (x, y) = parse_literal_xy(line)?;
            path.move_to(x, y);
            count += 1;
        } else if line.starts_with("LineTo") {
            let (x, y) = parse_literal_xy(line)?;
            path.line_to(x, y);
            count += 1;
        } else if line.starts_with("ArcTo")
            || line.starts_with("CubicTo")
            || line.starts_with("QuadraticTo")
            || line.starts_with("commands:")
        {
            return None;
        }
    }
    if count >= 3 {
        path.close();
        Some(path)
    } else {
        None
    }
}

fn is_convex_in_femtovg(path: &femtovg::Path) -> bool {
    use femtovg::{renderer::CommandType, Canvas, Color, Paint};

    let renderer = RecordingRenderer::default();
    let recorded = renderer.commands.clone();
    let mut canvas = Canvas::new(renderer).unwrap();
    canvas.set_size(480, 480, 1.0);
    canvas.fill_path(path, &Paint::color(Color::white()).with_anti_alias(true));
    canvas.flush_to_output(());

    let cmds = recorded.borrow();
    let has_convex = cmds
        .iter()
        .any(|c| matches!(c.cmd_type(), CommandType::ConvexFill { .. }));
    let has_stencil = cmds.iter().any(|c| {
        matches!(
            c.cmd_type(),
            CommandType::ConcaveFill { .. } | CommandType::StencilStroke { .. }
        )
    });
    has_convex && !has_stencil
}

fn has_nontransparent_fill(body: &str) -> bool {
    for raw in body.lines() {
        let code = raw.split("//").next().unwrap_or("");
        let mut cursor = code;
        while let Some(pos) = cursor.find("fill:") {
            let before = cursor[..pos].chars().next_back();
            let is_ident_prefix =
                before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            let after = &cursor[pos + "fill:".len()..];
            if !is_ident_prefix {
                let val = after.split(';').next().unwrap_or("").trim();
                if val != "transparent" {
                    return true;
                }
            }
            cursor = after;
        }
    }
    false
}

/// Guards all `.slint` sources against accidentally reintroducing
/// `GL_STENCIL_TEST` triggers on Vivante GC880 (`etnaviv`):
///
/// 1. **Filled `Path` items**: In `femtovg`, any filled `Path` that is concave,
///    multi-contour, or wound clockwise (in screen coords) falls back to
///    `ConcaveFill` (`GL_STENCIL_TEST`). Every filled `Path` across `ui/` must
///    either parse as a literal polygon verified as `ConvexFill` by `femtovg`
///    itself, or be an explicitly reviewed non-cluster exception below.
///    To fix a new violation: use an SVG `Image`, split the shape into CCW
///    convex primitives, or use a stroked `Path` (`fill: transparent`).
/// 2. **Oversized text (`> 144 px`)**: `femtovg` switches glyphs above `144 px`
///    from the swash texture atlas (`Triangles`) to direct vector outlines
///    (`ConcaveFill`). Every literal `font-size` and cluster font-size token
///    must stay at or below `144 px`.
#[test]
fn slint_sources_have_no_unapproved_stencil_paths_or_oversized_fonts() {
    const ATLAS_MAX_PX: f32 = 144.0;
    // Non-driving / nav-only filled paths reviewed as acceptable exceptions.
    // Do NOT add regular parked/driving cluster paths here — make them CCW
    // convex primitives or SVG `Image` assets instead.
    const APPROVED_FILLED_PATHS: &[(&str, &str)] = &[
        ("design/cluster.slint", "visible: DesignState.charging;"),
        ("design/cluster.slint", "visible: root.navigation-mode;"),
        ("map.slint", "commands: Map.chevron-path;"),
        ("map.slint", "commands: Map.chevron-right-path;"),
        (
            "map.slint",
            "commands: \"M 12 2 L 20 20 L 12 15 L 4 20 Z\";",
        ),
    ];

    let ui_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let mut files = Vec::new();
    collect_slint_files(&ui_dir, &mut files);
    files.sort();

    let mut path_violations = Vec::new();
    let mut font_violations = Vec::new();
    let mut verified_convex_paths = 0usize;

    for file in &files {
        let rel = file
            .strip_prefix(&ui_dir)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let text = fs::read_to_string(file).unwrap();
        let lines: Vec<&str> = text.lines().collect();

        // 1. Inspect every `Path { ... }` block for non-transparent `fill:`.
        let mut i = 0usize;
        while i < lines.len() {
            let code = lines[i].split("//").next().unwrap_or("");
            let starts_path =
                code.contains("Path {") || code.contains("Path{") || code.contains("inherits Path");
            if starts_path {
                let start_line = i + 1;
                let mut depth = 0i32;
                let mut body = String::new();
                while i < lines.len() {
                    let lcode = lines[i].split("//").next().unwrap_or("");
                    for ch in lcode.chars() {
                        if ch == '{' {
                            depth += 1;
                        } else if ch == '}' {
                            depth -= 1;
                        }
                    }
                    body.push_str(lines[i]);
                    body.push('\n');
                    i += 1;
                    if depth <= 0 {
                        break;
                    }
                }
                if has_nontransparent_fill(&body) {
                    if let Some(poly) = parse_literal_polygon(&body) {
                        if is_convex_in_femtovg(&poly) {
                            verified_convex_paths += 1;
                        } else {
                            path_violations.push(format!(
                                "{rel}:{start_line}: filled Path emits ConcaveFill (stencil) in femtovg — wind CCW convex, split into convex pieces, or use an SVG Image"
                            ));
                        }
                    } else if !APPROVED_FILLED_PATHS
                        .iter()
                        .any(|(f, marker)| *f == rel && body.contains(marker))
                    {
                        path_violations.push(format!(
                            "{rel}:{start_line}: unapproved filled Path may trigger ConcaveFill (GL_STENCIL_TEST on GC880) — use an SVG Image, CCW convex polygon, or fill: transparent"
                        ));
                    }
                }
            } else {
                i += 1;
            }
        }

        // 2. Check literal `font-size: <N>px` values and font size tokens in tokens.slint.
        for (idx, raw) in lines.iter().enumerate() {
            let code = raw.split("//").next().unwrap_or("");
            let mut cursor = code;
            while let Some(pos) = cursor.find("font-size:") {
                let after = cursor[pos + "font-size:".len()..].trim_start();
                if let Some(px_pos) = after.find("px") {
                    if let Ok(val) = after[..px_pos].trim().parse::<f32>() {
                        if val > ATLAS_MAX_PX {
                            font_violations.push(format!(
                                "{rel}:{}: font-size {val}px exceeds femtovg {ATLAS_MAX_PX}px glyph-atlas ceiling (would use ConcaveFill stencil)",
                                idx + 1
                            ));
                        }
                    }
                }
                cursor = after;
            }
            if rel == "design/tokens.slint"
                && code.contains("-size:")
                && !code.contains("nav-map-size:")
            {
                if let Some(colon) = code.find("-size:") {
                    let after = code[colon + "-size:".len()..].trim_start();
                    if let Some(px_pos) = after.find("px") {
                        if let Ok(val) = after[..px_pos].trim().parse::<f32>() {
                            if val > ATLAS_MAX_PX {
                                font_violations.push(format!(
                                    "{rel}:{}: font size token {val}px exceeds femtovg {ATLAS_MAX_PX}px glyph-atlas ceiling",
                                    idx + 1
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    let _ = verified_convex_paths;
    assert!(
        path_violations.is_empty(),
        "stencil-triggering filled Paths found in Slint UI:\n{}",
        path_violations.join("\n")
    );
    assert!(
        font_violations.is_empty(),
        "oversized fonts exceeding femtovg glyph-atlas ceiling found in Slint UI:\n{}",
        font_violations.join("\n")
    );
}

/// Guards our vendored `femtovg` OpenGL backend against emitting
/// `GL_TRIANGLE_STRIP` draws.
///
/// Why: Vivante GC880 (`etnaviv`) intermittently drops `GL_TRIANGLE_STRIP`
/// `glDrawArrays` calls during animated frames (making stroked dial/battery
/// arcs, ticks, and `ConvexFill` anti-aliasing fringes disappear and flicker),
/// whereas `GL_TRIANGLES` renders reliably. All strips must be expanded into
/// explicit triangle lists before upload.
#[test]
fn vendored_femtovg_opengl_emits_no_triangle_strip_draws() {
    let opengl_rs =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor/femtovg/src/renderer/opengl.rs");
    let src = fs::read_to_string(&opengl_rs)
        .unwrap_or_else(|e| panic!("read {}: {e}", opengl_rs.display()));
    for (idx, raw) in src.lines().enumerate() {
        let code = raw.split("//").next().unwrap_or("");
        assert!(
            !code.contains("TRIANGLE_STRIP"),
            "{}:{}: forbidden GL_TRIANGLE_STRIP draw in vendored femtovg OpenGL renderer",
            opengl_rs.display(),
            idx + 1
        );
    }

    // Verify strip-to-triangles expansion preserves CCW NDC winding on both
    // even and odd triangles (horizontal stroke strip in screen coords, +Y down).
    let strip = [
        femtovg::renderer::Vertex::new(0.0, 0.0, 0.0, 1.0),
        femtovg::renderer::Vertex::new(0.0, 10.0, 1.0, 1.0),
        femtovg::renderer::Vertex::new(20.0, 0.0, 0.0, 1.0),
        femtovg::renderer::Vertex::new(20.0, 10.0, 1.0, 1.0),
    ];
    let mut out = Vec::new();
    let (start, count) =
        femtovg::renderer::expand_strip_to_triangles(&mut out, &strip, 0, strip.len())
            .expect("4-vertex strip expands to 2 triangles");
    assert_eq!((start, count), (0, 6));
    for tri in out.as_chunks::<3>().0 {
        // Screen +Y is down, so NDC y is negated; CCW in NDC has negative screen cross.
        let screen_cross = (tri[1].x - tri[0].x) * (tri[2].y - tri[0].y)
            - (tri[1].y - tri[0].y) * (tri[2].x - tri[0].x);
        assert!(
            screen_cross < 0.0,
            "triangle must be CCW in NDC (screen_cross={screen_cross}): {tri:?}"
        );
    }
}
