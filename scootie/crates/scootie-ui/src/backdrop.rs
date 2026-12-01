//! Blurred snapshot behind the shortcut panel (frosted-glass effect).
//!
//! Slint has no backdrop blur primitive, so the shortcut captures the current
//! window once when opening and filters that image with three box passes.
//! Sliding-window sums keep each pass linear in the number of pixels. The
//! panel supplies its own tint; the graphical main menu uses a live fade and
//! does not use this snapshot.
//!
//! The software renderer does not honor rounded clipping, so its shortcut
//! backdrop is clipped square at the panel's corners.

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// `ShortcutMenuOverlay.qml`: `FrostedGlass { blurAmount: 0.5 }`.
/// Sigma 2.75 was fitted against the reference panel's clean interior strip.
pub const SHORTCUT_SIGMA: f32 = 2.75;

/// Snapshot the window and return it blurred: the port's `FrostedGlass`.
///
/// Call this *before* raising the overlay, while the item tree still shows the
/// scene behind it — `take_snapshot` re-renders the current scene, so what it
/// returns is exactly what the overlay would have covered. `None` when the
/// platform cannot snapshot; the overlay then keeps its tint over the live
/// scene (a graceful degradation, not a substitute).
pub fn capture(window: &slint::Window, sigma: f32) -> Option<Image> {
    let snapshot = window.take_snapshot().ok()?;
    let blurred = blur(&snapshot, sigma);
    dump(&snapshot, &blurred);
    Some(Image::from_rgba8(blurred))
}

/// Diagnostic dump of one backdrop pair, for localising an artifact seen over a
/// frosted overlay — checking whether an artifact is already in the sampled
/// frame or is introduced by the blur.
///
/// With `SCOOTIE_DUMP_BACKDROP=<dir>` set, every capture writes
/// `backdrop-<n>.raw.pam` (the window as snapshotted) and `backdrop-<n>.pam`
/// (the blur's output) as RGBA PAM; ImageMagick reads both, like the parity
/// capture's PPMs. Unset on the device, where the whole cost is one `var_os`
/// per overlay open.
fn dump(snapshot: &SharedPixelBuffer<Rgba8Pixel>, blurred: &SharedPixelBuffer<Rgba8Pixel>) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let Some(dir) = std::env::var_os("SCOOTIE_DUMP_BACKDROP") else {
        return;
    };
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::path::Path::new(&dir);
    for (suffix, px) in [("raw.pam", snapshot), ("pam", blurred)] {
        let mut out = format!(
            "P7\nWIDTH {}\nHEIGHT {}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n",
            px.width(),
            px.height()
        )
        .into_bytes();
        for p in px.as_slice() {
            out.extend_from_slice(&[p.r, p.g, p.b, p.a]);
        }
        let _ = std::fs::write(dir.join(format!("backdrop-{n:03}.{suffix}")), out);
    }
}

/// Gaussian-equivalent blur of straight RGBA8 pixels, as three box passes.
///
/// A three-box cascade is the standard O(1)-per-pixel Gaussian approximation:
/// a box pass of width `W` contributes `(W²-1)/12` to the variance, so the
/// widths are chosen (Ivan Kutskir's derivation) to make the cascade's sigma
/// the one asked for. Edge pixels are extended, as `ShaderEffectSource` does at
/// its bounds. A flat field comes back byte-identical; the rounding is
/// round-half-up so it does not drift the level.
pub fn blur(src: &SharedPixelBuffer<Rgba8Pixel>, sigma: f32) -> SharedPixelBuffer<Rgba8Pixel> {
    let (w, h) = (src.width() as usize, src.height() as usize);
    let mut out = SharedPixelBuffer::<Rgba8Pixel>::new(src.width(), src.height());
    if w == 0 || h == 0 {
        return out;
    }
    let mut a: Vec<u8> = src
        .as_slice()
        .iter()
        .flat_map(|p| [p.r, p.g, p.b, p.a])
        .collect();
    let mut b = vec![0u8; a.len()];
    for width in box_widths(sigma) {
        box_pass(&a, &mut b, w, h, width, true);
        box_pass(&b, &mut a, w, h, width, false);
    }
    for (px, rgba) in out.make_mut_slice().iter_mut().zip(a.as_chunks::<4>().0) {
        *px = Rgba8Pixel {
            r: rgba[0],
            g: rgba[1],
            b: rgba[2],
            a: rgba[3],
        };
    }
    out
}

/// The three box widths whose cascade has variance `sigma²`.
fn box_widths(sigma: f32) -> [usize; 3] {
    const N: f32 = 3.0;
    let ideal = (12.0 * sigma * sigma / N + 1.0).sqrt();
    // Odd widths keep the box centred on the pixel.
    let mut wl = ideal.floor() as i64;
    if wl % 2 == 0 {
        wl -= 1;
    }
    wl = wl.max(1);
    let wu = wl + 2;
    // How many of the three passes take the smaller box; the rest take `wu`.
    let m = ((12.0 * sigma * sigma - N * (wl * wl) as f32 - 4.0 * N * wl as f32 - 3.0 * N)
        / (-4.0 * wl as f32 - 4.0))
        .round()
        .clamp(0.0, N) as usize;
    let mut widths = [wl as usize; 3];
    for w in widths.iter_mut().skip(m) {
        *w = wu as usize;
    }
    widths
}

/// One box pass of width `width` (odd), horizontally when `horizontal`.
fn box_pass(src: &[u8], dst: &mut [u8], w: usize, h: usize, width: usize, horizontal: bool) {
    let r = (width / 2) as isize;
    let n = if horizontal { w } else { h };
    let stride = (if horizontal { 4 } else { w * 4 }) as isize;
    let line = (if horizontal { w } else { h }) as isize;
    for outer in 0..(if horizontal { h } else { w }) {
        let base = (if horizontal { outer * w * 4 } else { outer * 4 }) as isize;
        // Clamp a sample index to the line and return its byte offset.
        let at = |i: isize| -> isize {
            base + stride * i.clamp(0, line - 1)
        };
        for c in 0..4isize {
            let mut sum: u32 = (0..width as isize)
                .map(|i| src[(at(i - r) + c) as usize] as u32)
                .sum();
            for x in 0..n as isize {
                dst[(base + stride * x + c) as usize] = ((sum + width as u32 / 2) / width as u32) as u8;
                sum = sum + src[(at(x + 1 + r) + c) as usize] as u32
                    - src[(at(x - r) + c) as usize] as u32;
            }
        }
    }
}
