//! Dedicated MapLibre Native worker thread and prewarm/live camera scheduler.

use std::ffi::{c_void, CStr};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use slint::ComponentHandle;

use super::snapshot::UiSnapshot;
use super::worker::WorkerEvent;
use super::{resolve_mbtiles_path, Dashboard, Map};

const MAP_PREWARM_DELAY: Duration = Duration::from_millis(1500);
/// 15 Hz camera interpolation cadence for Vivante GC880 headroom.
const CAMERA_INTERP_INTERVAL: Duration = Duration::from_millis(66);

// GLES2 / OpenGL constants for persistent texture upload.
const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_RGBA: u32 = 0x1908;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_TEXTURE_WRAP_S: u32 = 0x2802;
const GL_TEXTURE_WRAP_T: u32 = 0x2803;
const GL_LINEAR: i32 = 0x2601;
const GL_CLAMP_TO_EDGE: i32 = 0x812F;
const GL_UNPACK_ALIGNMENT: u32 = 0x0CF5;

type GlGenTextures = unsafe extern "C" fn(n: i32, textures: *mut u32);
type GlDeleteTextures = unsafe extern "C" fn(n: i32, textures: *const u32);
type GlBindTexture = unsafe extern "C" fn(target: u32, texture: u32);
type GlTexParameteri = unsafe extern "C" fn(target: u32, pname: u32, param: i32);
type GlTexImage2D = unsafe extern "C" fn(
    target: u32,
    level: i32,
    internalformat: i32,
    width: i32,
    height: i32,
    border: i32,
    format: u32,
    ty: u32,
    pixels: *const c_void,
);
type GlTexSubImage2D = unsafe extern "C" fn(
    target: u32,
    level: i32,
    xoffset: i32,
    yoffset: i32,
    width: i32,
    height: i32,
    format: u32,
    ty: u32,
    pixels: *const c_void,
);
type GlPixelStorei = unsafe extern "C" fn(pname: u32, param: i32);

struct GlFns {
    gen_textures: GlGenTextures,
    delete_textures: GlDeleteTextures,
    bind_texture: GlBindTexture,
    tex_parameteri: GlTexParameteri,
    tex_image_2d: GlTexImage2D,
    tex_sub_image_2d: GlTexSubImage2D,
    pixel_storei: GlPixelStorei,
}

impl GlFns {
    fn load(get_proc_address: &dyn Fn(&CStr) -> *const c_void) -> Option<Self> {
        let resolve = |name: &CStr| -> Option<*const c_void> {
            let p = get_proc_address(name);
            (!p.is_null()).then_some(p)
        };
        unsafe {
            Some(Self {
                gen_textures: std::mem::transmute::<*const c_void, GlGenTextures>(resolve(
                    c"glGenTextures",
                )?),
                delete_textures: std::mem::transmute::<*const c_void, GlDeleteTextures>(resolve(
                    c"glDeleteTextures",
                )?),
                bind_texture: std::mem::transmute::<*const c_void, GlBindTexture>(resolve(
                    c"glBindTexture",
                )?),
                tex_parameteri: std::mem::transmute::<*const c_void, GlTexParameteri>(resolve(
                    c"glTexParameteri",
                )?),
                tex_image_2d: std::mem::transmute::<*const c_void, GlTexImage2D>(resolve(
                    c"glTexImage2D",
                )?),
                tex_sub_image_2d: std::mem::transmute::<*const c_void, GlTexSubImage2D>(resolve(
                    c"glTexSubImage2D",
                )?),
                pixel_storei: std::mem::transmute::<*const c_void, GlPixelStorei>(resolve(
                    c"glPixelStorei",
                )?),
            })
        }
    }
}

struct PendingGlFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

struct GlTextureState {
    tex_id: AtomicU32,
    generation: AtomicU32,
    pending: Mutex<Option<PendingGlFrame>>,
    recycle: Mutex<Option<Vec<u8>>>,
}

impl GlTextureState {
    fn new() -> Self {
        Self {
            tex_id: AtomicU32::new(0),
            generation: AtomicU32::new(0),
            pending: Mutex::new(None),
            recycle: Mutex::new(None),
        }
    }
}

enum MapFramePayload {
    GlTexture {
        tex_id: NonZeroU32,
        generation: u32,
        width: u32,
        height: u32,
    },
    Software(slint::SharedPixelBuffer<slint::Rgba8Pixel>),
}

struct ReadyMapFrame {
    camera: scootie_map::Camera,
    course: f64,
    payload: MapFramePayload,
}

struct UiMapSink {
    bound_gl: Option<(NonZeroU32, u32)>,
    prev_sw: Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>>,
    sw_recycle: Arc<Mutex<Vec<slint::SharedPixelBuffer<slint::Rgba8Pixel>>>>,
}

fn register_gl_texture_uploader(ui: &Dashboard, width: u32, height: u32) -> Arc<GlTextureState> {
    let state = Arc::new(GlTextureState::new());
    let notifier_state = Arc::clone(&state);
    let mut gl_fns: Option<GlFns> = None;
    let mut tex_id: u32 = 0;

    let _ = ui
        .window()
        .set_rendering_notifier(move |rendering_state, graphics_api| match rendering_state {
            slint::RenderingState::RenderingSetup => {
                if let slint::GraphicsAPI::NativeOpenGL { get_proc_address } = graphics_api {
                    if let Some(gl) = GlFns::load(*get_proc_address) {
                        let mut id = 0u32;
                        unsafe {
                            (gl.gen_textures)(1, &mut id);
                            if id != 0 {
                                (gl.bind_texture)(GL_TEXTURE_2D, id);
                                (gl.tex_parameteri)(
                                    GL_TEXTURE_2D,
                                    GL_TEXTURE_MIN_FILTER,
                                    GL_LINEAR,
                                );
                                (gl.tex_parameteri)(
                                    GL_TEXTURE_2D,
                                    GL_TEXTURE_MAG_FILTER,
                                    GL_LINEAR,
                                );
                                (gl.tex_parameteri)(
                                    GL_TEXTURE_2D,
                                    GL_TEXTURE_WRAP_S,
                                    GL_CLAMP_TO_EDGE,
                                );
                                (gl.tex_parameteri)(
                                    GL_TEXTURE_2D,
                                    GL_TEXTURE_WRAP_T,
                                    GL_CLAMP_TO_EDGE,
                                );
                                (gl.tex_image_2d)(
                                    GL_TEXTURE_2D,
                                    0,
                                    GL_RGBA as i32,
                                    width as i32,
                                    height as i32,
                                    0,
                                    GL_RGBA,
                                    GL_UNSIGNED_BYTE,
                                    std::ptr::null(),
                                );
                                (gl.bind_texture)(GL_TEXTURE_2D, 0);
                            }
                        }
                        if id != 0 {
                            tex_id = id;
                            gl_fns = Some(gl);
                            notifier_state.generation.fetch_add(1, Ordering::AcqRel);
                            notifier_state.tex_id.store(id, Ordering::Release);
                        }
                    }
                }
            }
            slint::RenderingState::BeforeRendering => {
                if tex_id != 0 {
                    if let Some(gl) = gl_fns.as_ref() {
                        if let Some(frame) = notifier_state.pending.lock().take() {
                            let expected = (width as usize) * (height as usize) * 4;
                            if frame.width == width
                                && frame.height == height
                                && frame.rgba.len() == expected
                            {
                                unsafe {
                                    (gl.bind_texture)(GL_TEXTURE_2D, tex_id);
                                    (gl.pixel_storei)(GL_UNPACK_ALIGNMENT, 4);
                                    (gl.tex_sub_image_2d)(
                                        GL_TEXTURE_2D,
                                        0,
                                        0,
                                        0,
                                        frame.width as i32,
                                        frame.height as i32,
                                        GL_RGBA,
                                        GL_UNSIGNED_BYTE,
                                        frame.rgba.as_ptr().cast(),
                                    );
                                    (gl.bind_texture)(GL_TEXTURE_2D, 0);
                                }
                            }
                            *notifier_state.recycle.lock() = Some(frame.rgba);
                        }
                    }
                }
            }
            slint::RenderingState::RenderingTeardown => {
                notifier_state.tex_id.store(0, Ordering::Release);
                if tex_id != 0 {
                    if let Some(gl) = gl_fns.as_ref() {
                        unsafe {
                            (gl.delete_textures)(1, &tex_id);
                        }
                    }
                    tex_id = 0;
                }
                gl_fns = None;
            }
            slint::RenderingState::AfterRendering | _ => {}
        });

    state
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct MapRequest {
    pub(super) camera: scootie_map::Camera,
    pub(super) course: f64,
    pub(super) dark: bool,
    pub(super) view2d: bool,
    pub(super) route: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct MapJob {
    pub(super) request: MapRequest,
    /// Background warm-up while the Cluster screen is shown: skip silently
    /// when `map.mbtiles` is missing and never spin in retry loops or surface
    /// load errors until the user explicitly opens the Map screen.
    pub(super) prewarm: bool,
    /// Jump straight to `request.camera` without a 200 ms interpolation sweep
    /// (used on prewarm and when re-entering the Map screen).
    pub(super) snap_camera: bool,
}

#[derive(Default)]
pub(super) struct MapScheduler {
    first_frame_at: Option<Instant>,
    last: Option<MapRequest>,
    was_shown: bool,
    prewarmed: bool,
    prewarmed_with_fix: bool,
}

impl MapScheduler {
    pub(super) fn next_job(
        &mut self,
        now: Instant,
        show_map: bool,
        gps_recent_fix: bool,
        map_ready: bool,
        req: MapRequest,
    ) -> Option<MapJob> {
        let first_frame_at = *self.first_frame_at.get_or_insert(now);
        let was_shown = std::mem::replace(&mut self.was_shown, show_map);

        if show_map {
            self.prewarmed = true;
            if gps_recent_fix {
                self.prewarmed_with_fix = true;
            }
            let force_live = !was_shown && !map_ready;
            if self.last.as_ref() != Some(&req) || force_live {
                self.last = Some(req.clone());
                return Some(MapJob {
                    request: req,
                    prewarm: false,
                    snap_camera: !was_shown,
                });
            }
            return None;
        }

        // Wait until after the Cluster boot sweep settles before warming up
        // MapLibre so boot-to-first-frame and startup animation are untouched.
        if now.saturating_duration_since(first_frame_at) < MAP_PREWARM_DELAY {
            return None;
        }

        // Warm once after startup, and at most once more when the first real
        // GPS fix arrives while still in Cluster mode (replacing fallback
        // Berlin tiles with the rider's actual neighborhood).
        let want_initial = !self.prewarmed;
        let want_fix_refresh = self.prewarmed && !self.prewarmed_with_fix && gps_recent_fix;
        if !want_initial && !want_fix_refresh {
            return None;
        }
        self.prewarmed = true;
        if gps_recent_fix {
            self.prewarmed_with_fix = true;
        }
        if self.last.as_ref() != Some(&req) {
            self.last = Some(req.clone());
            return Some(MapJob {
                request: req,
                prewarm: true,
                snap_camera: true,
            });
        }
        None
    }
}

pub(super) fn map_request(snap: &UiSnapshot) -> MapRequest {
    let c = &snap.cluster;
    let (lat, lon) = snap.map_position;
    let course = c.gps.course.unwrap_or(0.0);

    #[cfg(feature = "desktop")]
    let (route, nav_maneuver_m) = if c.nav.simulator.route.is_some() {
        (
            c.nav.simulator.route.clone(),
            Some(c.nav.simulator.maneuver_m as f64),
        )
    } else {
        (
            snap.nav.route_geojson.clone(),
            snap.nav
                .route_geojson
                .as_ref()
                .map(|_| snap.nav.maneuver_m as f64),
        )
    };
    #[cfg(not(feature = "desktop"))]
    let (route, nav_maneuver_m) = (
        snap.nav.route_geojson.clone(),
        snap.nav
            .route_geojson
            .as_ref()
            .map(|_| snap.nav.maneuver_m as f64),
    );

    let zoom = match nav_maneuver_m {
        Some(m) => crate::mapstate::nav_zoom(m),
        None => crate::mapstate::ZOOM_DEFAULT,
    };
    MapRequest {
        camera: crate::mapstate::dash_camera(lat, lon, zoom, course, snap.map_view_2d),
        course,
        dark: snap.theme_dark,
        view2d: snap.map_view_2d,
        route,
    }
}

/// One worker owns the native GL context and loaded tiles for its lifetime.
pub(super) fn start_map_worker(
    ui: &Dashboard,
    map_ready: Arc<AtomicBool>,
    worker_tx: mpsc::Sender<WorkerEvent>,
) -> MapWorker {
    let (w, h) = crate::mapstate::VIEWPORT_PX;
    let gl_state = register_gl_texture_uploader(ui, w, h);
    let ui = ui.as_weak();
    let (tx, rx) = mpsc::sync_channel::<()>(1);
    let latest = Arc::new(Mutex::new(None::<MapJob>));
    let worker_latest = latest.clone();
    thread::spawn(move || {
        if rx.recv().is_err() {
            return;
        }
        let expected_bytes = (w as usize) * (h as usize) * 4;
        let mut renderer = None;
        let mbtiles = resolve_mbtiles_path();
        let mut style_key = None;
        let mut style_file: Option<PathBuf> = None;
        let mut style_url = String::new();
        let mut generation = 0u64;
        let mut shown = None;
        let frame_slot = Arc::new(Mutex::new(None::<ReadyMapFrame>));
        let frame_pending = Arc::new(AtomicBool::new(false));
        let sw_recycle = Arc::new(Mutex::new(
            Vec::<slint::SharedPixelBuffer<slint::Rgba8Pixel>>::with_capacity(2),
        ));
        let ui_sink = Arc::new(Mutex::new(UiMapSink {
            bound_gl: None,
            prev_sw: None,
            sw_recycle: Arc::clone(&sw_recycle),
        }));
        let mut pending = true;
        let mut first_frame_at = None;
        let mut last_error = String::new();
        loop {
            if !pending && rx.recv().is_err() {
                break;
            }
            pending = false;
            while rx.try_recv().is_ok() {}
            let Some(job) = worker_latest.lock().take() else {
                continue;
            };
            let prewarm = job.prewarm;
            let snap_camera = job.snap_camera;
            let request = job.request;
            if shown.is_none() {
                let error = match std::fs::metadata(&mbtiles) {
                    Ok(file) if file.is_file() && file.len() > 0 => "",
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => "Map not installed",
                    _ => "Map file unreadable",
                };
                if prewarm {
                    if !error.is_empty() {
                        pending = worker_latest.lock().is_some();
                        continue;
                    }
                } else {
                    if !error.is_empty()
                        || matches!(
                            last_error.as_str(),
                            "Map not installed" | "Map file unreadable"
                        )
                    {
                        report_map_error(&ui, &mut last_error, error);
                    }
                    if !error.is_empty() {
                        if !retry_map_request(
                            &rx,
                            &worker_latest,
                            MapJob {
                                request,
                                prewarm,
                                snap_camera,
                            },
                        ) {
                            break;
                        }
                        pending = true;
                        continue;
                    }
                }
            }
            if renderer.is_none() {
                first_frame_at = Some(Instant::now());
                let init_started = Instant::now();
                match scootie_map::Renderer::new(w, h) {
                    Ok(value) => {
                        renderer = Some(value);
                        eprintln!(
                            "scootie-ui: map renderer initialized in {} ms{}",
                            init_started.elapsed().as_millis(),
                            if prewarm { " (prewarm)" } else { "" }
                        );
                    }
                    Err(e) => {
                        eprintln!("scootie-ui: map renderer: {e}");
                        if prewarm {
                            pending = worker_latest.lock().is_some();
                            continue;
                        }
                        report_map_error(&ui, &mut last_error, "Map could not load");
                        if !retry_map_request(
                            &rx,
                            &worker_latest,
                            MapJob {
                                request,
                                prewarm,
                                snap_camera,
                            },
                        ) {
                            break;
                        }
                        pending = true;
                        continue;
                    }
                }
            }
            let key = (request.dark, request.view2d, request.route.clone());
            let changed_style = style_key.as_ref() != Some(&key);
            if changed_style {
                generation += 1;
                let json = scootie_map::style::compose(
                    request.dark,
                    request.view2d,
                    &mbtiles,
                    request.route.as_deref(),
                );
                let tag = format!("live-{}-{generation}", std::process::id());
                match scootie_map::style::write_temp_style(&json, &tag) {
                    Ok((path, url)) => {
                        if let Some(old) = style_file.replace(path) {
                            let _ = std::fs::remove_file(old);
                        }
                        style_url = url;
                        style_key = Some(key);
                    }
                    Err(e) => {
                        eprintln!("scootie-ui: map style: {e}");
                        if prewarm {
                            pending = worker_latest.lock().is_some();
                            continue;
                        }
                        report_map_error(&ui, &mut last_error, "Map could not load");
                        if !retry_map_request(
                            &rx,
                            &worker_latest,
                            MapJob {
                                request,
                                prewarm,
                                snap_camera,
                            },
                        ) {
                            break;
                        }
                        pending = true;
                        continue;
                    }
                }
            }
            let Some(native_renderer) = renderer.as_mut() else {
                continue;
            };
            let from = if changed_style || snap_camera {
                request.camera
            } else {
                shown.unwrap_or(request.camera)
            };
            let started = Instant::now();
            loop {
                let frame_started = Instant::now();
                let fraction = (started.elapsed().as_secs_f64() / 0.2).min(1.0);
                let camera = crate::mapstate::interpolate_camera(from, request.camera, fraction);
                let final_frame = fraction >= 1.0 || from == request.camera;
                let settle_ms = u32::from(final_frame);

                let gl_gen = gl_state.generation.load(Ordering::Acquire);
                let render_res = if let Some(tex_id) =
                    NonZeroU32::new(gl_state.tex_id.load(Ordering::Acquire))
                {
                    let mut rgba = gl_state
                        .recycle
                        .lock()
                        .take()
                        .unwrap_or_else(|| vec![0u8; expected_bytes]);
                    if rgba.len() != expected_bytes {
                        rgba.resize(expected_bytes, 0);
                    }
                    match native_renderer
                        .render_into_bottom_left(&style_url, camera, settle_ms, &mut rgba)
                    {
                        Ok(()) => {
                            let displaced = gl_state.pending.lock().replace(PendingGlFrame {
                                width: w,
                                height: h,
                                rgba,
                            });
                            if let Some(old) = displaced {
                                *gl_state.recycle.lock() = Some(old.rgba);
                            }
                            Ok(MapFramePayload::GlTexture {
                                tex_id,
                                generation: gl_gen,
                                width: w,
                                height: h,
                            })
                        }
                        Err(e) => {
                            *gl_state.recycle.lock() = Some(rgba);
                            Err(e)
                        }
                    }
                } else {
                    let mut buffer = sw_recycle.lock().pop().unwrap_or_else(|| {
                        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h)
                    });
                    match native_renderer.render_into(
                        &style_url,
                        camera,
                        settle_ms,
                        buffer.make_mut_bytes(),
                    ) {
                        Ok(()) => Ok(MapFramePayload::Software(buffer)),
                        Err(e) => {
                            let mut pool = sw_recycle.lock();
                            if pool.len() < 2 {
                                pool.push(buffer);
                            }
                            Err(e)
                        }
                    }
                };

                match render_res {
                    Ok(payload) => {
                        if let Some(started) = first_frame_at.take() {
                            eprintln!(
                                "scootie-ui: first map frame in {} ms{}",
                                started.elapsed().as_millis(),
                                if prewarm { " (prewarm)" } else { "" }
                            );
                        }
                        report_map_error(&ui, &mut last_error, "");
                        shown = Some(camera);
                        if !map_ready.swap(true, Ordering::AcqRel) {
                            let _ = worker_tx.send(WorkerEvent::MapReady);
                        }
                        let displaced = frame_slot.lock().replace(ReadyMapFrame {
                            camera,
                            course: request.course,
                            payload,
                        });
                        if let Some(ReadyMapFrame {
                            payload: MapFramePayload::Software(old_buf),
                            ..
                        }) = displaced
                        {
                            let mut pool = sw_recycle.lock();
                            if pool.len() < 2 {
                                pool.push(old_buf);
                            }
                        }
                        if !frame_pending.swap(true, Ordering::AcqRel) {
                            let slot = frame_slot.clone();
                            let flag = frame_pending.clone();
                            let sink = Arc::clone(&ui_sink);
                            let gl_ref = Arc::clone(&gl_state);
                            if ui
                                .upgrade_in_event_loop(move |ui| {
                                    flag.store(false, Ordering::Release);
                                    if let Some(frame) = slot.lock().take() {
                                        apply_map_frame(&ui, frame, &gl_ref, &mut sink.lock());
                                    }
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("scootie-ui: map render: {e}");
                        if prewarm {
                            pending = worker_latest.lock().is_some();
                            break;
                        }
                        if !matches!(e, scootie_map::MapError::StyleTimeout) {
                            report_map_error(&ui, &mut last_error, "Map could not load");
                        }
                        if !retry_map_request(
                            &rx,
                            &worker_latest,
                            MapJob {
                                request: request.clone(),
                                prewarm,
                                snap_camera,
                            },
                        ) {
                            return;
                        }
                        pending = true;
                        break;
                    }
                }
                if final_frame {
                    break;
                }
                let wait = CAMERA_INTERP_INTERVAL.saturating_sub(frame_started.elapsed());
                match rx.recv_timeout(wait) {
                    Ok(()) => {
                        pending = true;
                        break;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        }
        if let Some(path) = style_file {
            let _ = std::fs::remove_file(path);
        }
    });
    MapWorker { wake: tx, latest }
}

fn report_map_error(ui: &slint::Weak<Dashboard>, last: &mut String, message: &str) {
    if last == message {
        return;
    }
    *last = message.to_owned();
    let message = message.to_owned();
    let _ = ui.upgrade_in_event_loop(move |ui| {
        ui.global::<Map>().set_load_error(message.into());
    });
}

fn retry_map_request(
    wake: &mpsc::Receiver<()>,
    latest: &Mutex<Option<MapJob>>,
    job: MapJob,
) -> bool {
    latest.lock().get_or_insert(job);
    !matches!(
        wake.recv_timeout(Duration::from_secs(1)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    )
}

pub(super) struct MapWorker {
    wake: mpsc::SyncSender<()>,
    latest: Arc<Mutex<Option<MapJob>>>,
}

impl MapWorker {
    pub(super) fn submit(&self, job: MapJob) {
        *self.latest.lock() = Some(job);
        let _ = self.wake.try_send(());
    }
}

fn apply_map_frame(
    ui: &Dashboard,
    frame: ReadyMapFrame,
    gl_state: &GlTextureState,
    sink: &mut UiMapSink,
) {
    let map = ui.global::<Map>();
    match frame.payload {
        MapFramePayload::GlTexture {
            tex_id,
            generation,
            width,
            height,
        } => {
            if gl_state.tex_id.load(Ordering::Acquire) == tex_id.get()
                && gl_state.generation.load(Ordering::Acquire) == generation
            {
                if sink.bound_gl != Some((tex_id, generation)) {
                    let image = unsafe {
                        slint::BorrowedOpenGLTextureBuilder::new_gl_2d_rgba_texture(
                            tex_id,
                            [width, height].into(),
                        )
                        .origin(slint::BorrowedOpenGLTextureOrigin::BottomLeft)
                        .build()
                    };
                    map.set_map_image(image);
                    sink.bound_gl = Some((tex_id, generation));
                    sink.prev_sw = None;
                }
                ui.window().request_redraw();
            }
        }
        MapFramePayload::Software(buffer) => {
            sink.bound_gl = None;
            map.set_map_image(slint::Image::from_rgba8_premultiplied(buffer.clone()));
            if let Some(old) = sink.prev_sw.replace(buffer) {
                let mut pool = sink.sw_recycle.lock();
                if pool.len() < 2 {
                    pool.push(old);
                }
            }
        }
    }
    map.set_map_ready(true);
    map.set_view_2d(frame.camera.pitch == 0.0);
    map.set_vehicle_offset_y(frame.camera.offset_y as f32);
    map.set_vehicle_pitch(frame.camera.pitch as f32);
    map.set_chevron_path(
        crate::mapstate::chevron_path((frame.course - frame.camera.bearing) as f32).into(),
    );
}

#[cfg(test)]
mod map_scheduler_tests {
    use super::*;

    fn req(lat: f64, lon: f64) -> MapRequest {
        MapRequest {
            camera: crate::mapstate::dash_camera(
                lat,
                lon,
                crate::mapstate::ZOOM_DEFAULT,
                0.0,
                false,
            ),
            course: 0.0,
            dark: true,
            view2d: false,
            route: None,
        }
    }

    #[test]
    fn prewarms_once_after_cluster_settle_and_refreshes_once_on_first_gps_fix() {
        let mut sched = MapScheduler::default();
        let t0 = Instant::now();
        let berlin = req(52.52, 13.405);
        let munich = req(48.137, 11.576);
        let munich2 = req(48.138, 11.577);

        // Too early after boot: stay silent so boot sweep is untouched.
        assert_eq!(
            sched.next_job(t0, false, false, false, berlin.clone()),
            None
        );
        assert_eq!(
            sched.next_job(
                t0 + Duration::from_millis(1000),
                false,
                false,
                false,
                berlin.clone()
            ),
            None
        );

        // After MAP_PREWARM_DELAY: submit one background prewarm.
        let job = sched
            .next_job(t0 + MAP_PREWARM_DELAY, false, false, false, berlin.clone())
            .expect("initial prewarm");
        assert!(job.prewarm);
        assert!(job.snap_camera);
        assert_eq!(job.request, berlin);

        // Subsequent cluster frames without GPS fix do not re-render.
        assert_eq!(
            sched.next_job(
                t0 + Duration::from_secs(5),
                false,
                false,
                true,
                berlin.clone()
            ),
            None
        );

        // First real GPS fix triggers one warm refresh in Cluster mode.
        let fix_job = sched
            .next_job(
                t0 + Duration::from_secs(6),
                false,
                true,
                true,
                munich.clone(),
            )
            .expect("first GPS fix prewarm refresh");
        assert!(fix_job.prewarm);
        assert!(fix_job.snap_camera);
        assert_eq!(fix_job.request, munich);

        // Ongoing GPS movement while still in Cluster mode does zero background rendering.
        assert_eq!(
            sched.next_job(
                t0 + Duration::from_secs(7),
                false,
                true,
                true,
                munich2.clone()
            ),
            None
        );

        // Switching to Map view snaps directly to the latest position.
        let live = sched
            .next_job(
                t0 + Duration::from_secs(8),
                true,
                true,
                true,
                munich2.clone(),
            )
            .expect("live map switch");
        assert!(!live.prewarm);
        assert!(live.snap_camera);
        assert_eq!(live.request, munich2);

        // Subsequent updates while staying on Map view interpolate smoothly.
        let munich3 = req(48.139, 11.578);
        let pan = sched
            .next_job(
                t0 + Duration::from_secs(9),
                true,
                true,
                true,
                munich3.clone(),
            )
            .expect("smooth pan on map");
        assert!(!pan.prewarm);
        assert!(!pan.snap_camera);
    }

    #[test]
    fn switching_to_map_forces_live_job_when_prewarm_did_not_produce_a_frame() {
        let mut sched = MapScheduler::default();
        let t0 = Instant::now();
        let berlin = req(52.52, 13.405);

        assert_eq!(
            sched.next_job(t0, false, false, false, berlin.clone()),
            None
        );
        let pre = sched
            .next_job(t0 + MAP_PREWARM_DELAY, false, false, false, berlin.clone())
            .expect("prewarm");
        assert!(pre.prewarm);

        // Prewarm skipped (e.g. map.mbtiles absent -> map_ready is still false).
        // Opening Map with the exact same request must submit a live job so errors/retries run.
        let live = sched
            .next_job(
                t0 + Duration::from_secs(3),
                true,
                false,
                false,
                berlin.clone(),
            )
            .expect("live job must run when map is not ready");
        assert!(!live.prewarm);
        assert!(live.snap_camera);
    }
}
