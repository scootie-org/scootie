//! `scootie-map` — the Rust face of the MapLibre Native (`mbgl-core`) C++ backend.
//!
//! A thin FFI boundary to MapLibre Native's headless OpenGL ES 2 renderer.
//! Live views keep a [`Renderer`] on one worker thread, retaining its GL
//! context, run loop, loaded style and tile cache across camera updates.
//! [`render`] uses the same implementation for one-shot captures.
//!
//! Rendering writes premultiplied RGBA8 pixels directly into the caller's
//! buffer (or an owned [`MapFrame`]). Initial/style loads and explicitly
//! settled frames wait for native tile readiness off the UI thread; warm
//! camera frames render immediately without rebuilding the map.
//!
//! When the backend has not been built (see `build.rs`), the crate compiles to
//! the `MapError::Unavailable` variant and never touches the FFI. That variant
//! — and its text — **exist only in that build**: a binary with the real
//! backend linked cannot report "backend not built", and carries no string
//! saying so.

#[cfg(not(scootie_map_unavailable))]
use std::ffi::CString;

pub mod style;

/// The camera for one frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    pub lat: f64,
    pub lon: f64,
    pub zoom: f64,
    /// Degrees; 55–60 for the 3-D dashboard view, 0 for route overview / 2-D.
    pub pitch: f64,
    pub bearing: f64,
    /// Screen px the vehicle coordinate sits **below** the viewport centre
    /// (60 in the circular 3-D dashboard, 0 in 2-D/overview).
    pub offset_y: f64,
}

impl Default for Camera {
    fn default() -> Self {
        // Berlin Alexanderplatz — default fallback location when no GPS fix is available.
        Camera {
            lat: 52.520008,
            lon: 13.404954,
            zoom: 17.0,
            pitch: tilt_for_zoom(17.0),
            bearing: 0.0,
            offset_y: 60.0,
        }
    }
}

/// The dashboard's dynamic zoom range and corresponding perspective tilt.
pub const ZOOM_MAX: f64 = 17.5;
pub const ZOOM_DEFAULT: f64 = 17.0;

/// A stronger perspective at normal/far zoom, flattening slightly near a turn.
/// The native engine supports 80°; the dashboard uses 60°, easing to 55° near turns.
pub fn tilt_for_zoom(zoom: f64) -> f64 {
    let p = ((zoom - ZOOM_DEFAULT) / (ZOOM_MAX - ZOOM_DEFAULT)).clamp(0.0, 1.0);
    60.0 - 5.0 * p
}

/// One rendered map frame: premultiplied RGBA8, row-major.
#[derive(Clone, Debug)]
pub struct MapFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug)]
pub enum MapError {
    /// The C++ shim was not built into this binary (`build.rs` degraded). Only
    /// compiled in that build, so a real-backend binary carries neither the
    /// variant nor its message.
    #[cfg(scootie_map_unavailable)]
    Unavailable,
    /// The style never loaded within the wait window.
    StyleTimeout,
    /// The frame came back the wrong size / without an RGBA8 buffer.
    BadFrame,
    /// The shim received bad arguments / a too-small buffer.
    BadArgs(i32),
}

impl std::fmt::Display for MapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(scootie_map_unavailable)]
            MapError::Unavailable => write!(
                f,
                "scootie-map: maplibre-native backend not built (see crates/scootie-map/build.rs)"
            ),
            MapError::StyleTimeout => write!(f, "scootie-map: style did not load"),
            MapError::BadFrame => write!(f, "scootie-map: no RGBA8 frame"),
            MapError::BadArgs(c) => write!(f, "scootie-map: shim rejected the call ({c})"),
        }
    }
}

impl std::error::Error for MapError {}

#[cfg(not(scootie_map_unavailable))]
extern "C" {
    fn scootie_map_create(width: i32, height: i32) -> *mut std::ffi::c_void;
    fn scootie_map_destroy(renderer: *mut std::ffi::c_void);
    fn scootie_map_render_frame(
        renderer: *mut std::ffi::c_void,
        style_url: *const std::os::raw::c_char,
        lat: f64,
        lon: f64,
        zoom: f64,
        pitch: f64,
        bearing: f64,
        offset_y: f64,
        settle_ms: i32,
        out: *mut u8,
        out_cap: i32,
    ) -> i32;
    fn scootie_map_render_frame_bottom_left(
        renderer: *mut std::ffi::c_void,
        style_url: *const std::os::raw::c_char,
        lat: f64,
        lon: f64,
        zoom: f64,
        pitch: f64,
        bearing: f64,
        offset_y: f64,
        settle_ms: i32,
        out: *mut u8,
        out_cap: i32,
    ) -> i32;
}

/// True when the real backend is linked (not the degrade stub).
pub const fn available() -> bool {
    !cfg!(scootie_map_unavailable)
}

/// A persistent renderer. Create, render and drop it on the same worker thread;
/// MapLibre's GL context and run loop are thread-bound. Reuse avoids reloading
/// the style and cached tiles on every GPS update.
pub struct Renderer {
    #[cfg(not(scootie_map_unavailable))]
    native: std::ptr::NonNull<std::ffi::c_void>,
    #[cfg(not(scootie_map_unavailable))]
    width: u32,
    #[cfg(not(scootie_map_unavailable))]
    height: u32,
    _thread_bound: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl Renderer {
    pub fn new(width: u32, height: u32) -> Result<Self, MapError> {
        let bytes = width.checked_mul(height).and_then(|n| n.checked_mul(4));
        if width == 0 || height == 0 || bytes.is_none_or(|n| n > i32::MAX as u32) {
            return Err(MapError::BadArgs(-1));
        }
        #[cfg(scootie_map_unavailable)]
        {
            Err(MapError::Unavailable)
        }
        #[cfg(not(scootie_map_unavailable))]
        {
            let native =
                std::ptr::NonNull::new(unsafe { scootie_map_create(width as i32, height as i32) })
                    .ok_or(MapError::BadFrame)?;
            Ok(Self {
                native,
                width,
                height,
                _thread_bound: std::marker::PhantomData,
            })
        }
    }

    /// Render premultiplied RGBA8 pixels (top-left origin) directly into `out`.
    ///
    /// `out` must be exactly `width * height * 4` bytes (for example a Slint
    /// `SharedPixelBuffer`'s byte slice). Camera updates reuse the existing
    /// context; a changed style URL loads its tiles before returning.
    pub fn render_into(
        &mut self,
        style_url: &str,
        camera: Camera,
        settle_ms: u32,
        out: &mut [u8],
    ) -> Result<(), MapError> {
        self.render_into_with_origin(style_url, camera, settle_ms, out, false)
    }

    /// Render premultiplied RGBA8 pixels (bottom-left OpenGL origin) directly
    /// into `out` via `glReadPixels`, avoiding intermediate allocation and CPU
    /// row-flipping when uploading to an OpenGL texture.
    pub fn render_into_bottom_left(
        &mut self,
        style_url: &str,
        camera: Camera,
        settle_ms: u32,
        out: &mut [u8],
    ) -> Result<(), MapError> {
        self.render_into_with_origin(style_url, camera, settle_ms, out, true)
    }

    fn render_into_with_origin(
        &mut self,
        style_url: &str,
        camera: Camera,
        settle_ms: u32,
        out: &mut [u8],
        bottom_left: bool,
    ) -> Result<(), MapError> {
        #[cfg(scootie_map_unavailable)]
        {
            let _ = (style_url, camera, settle_ms, out, bottom_left);
            Err(MapError::Unavailable)
        }
        #[cfg(not(scootie_map_unavailable))]
        {
            let expected = self.width as usize * self.height as usize * 4;
            if out.len() != expected {
                return Err(MapError::BadArgs(-1));
            }
            let c_url = CString::new(style_url).map_err(|_| MapError::BadArgs(-1))?;
            let render_fn = if bottom_left {
                scootie_map_render_frame_bottom_left
            } else {
                scootie_map_render_frame
            };
            let n = unsafe {
                render_fn(
                    self.native.as_ptr(),
                    c_url.as_ptr(),
                    camera.lat,
                    camera.lon,
                    camera.zoom,
                    camera.pitch,
                    camera.bearing,
                    camera.offset_y,
                    settle_ms.min(i32::MAX as u32) as i32,
                    out.as_mut_ptr(),
                    out.len() as i32,
                )
            };
            match n {
                n if n == expected as i32 => Ok(()),
                -2 => Err(MapError::StyleTimeout),
                -3 => Err(MapError::BadFrame),
                other => Err(MapError::BadArgs(other)),
            }
        }
    }

    /// Camera updates reuse the existing context. A changed style URL loads
    /// its tiles before returning; warm updates normally use `settle_ms = 0`.
    /// A nonzero settle value also waits for all tiles, useful on the final
    /// camera frame before the worker goes idle.
    pub fn render(
        &mut self,
        style_url: &str,
        camera: Camera,
        settle_ms: u32,
    ) -> Result<MapFrame, MapError> {
        #[cfg(scootie_map_unavailable)]
        {
            let _ = (style_url, camera, settle_ms);
            Err(MapError::Unavailable)
        }
        #[cfg(not(scootie_map_unavailable))]
        {
            let mut rgba = vec![0; self.width as usize * self.height as usize * 4];
            self.render_into(style_url, camera, settle_ms, &mut rgba)?;
            Ok(MapFrame {
                width: self.width,
                height: self.height,
                rgba,
            })
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        #[cfg(not(scootie_map_unavailable))]
        unsafe {
            scootie_map_destroy(self.native.as_ptr())
        };
    }
}

/// Render one settled premultiplied RGBA8 frame for a capture. Live views retain a [`Renderer`].
pub fn render(
    style_url: &str,
    camera: Camera,
    width: u32,
    height: u32,
    settle_ms: u32,
) -> Result<MapFrame, MapError> {
    Renderer::new(width, height)?.render(style_url, camera, settle_ms)
}

#[cfg(test)]
#[path = "../tests/unit/lib_renderer_tests.rs"]
mod renderer_tests;
