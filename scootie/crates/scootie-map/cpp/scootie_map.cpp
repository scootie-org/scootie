// Persistent C ABI adapter talking directly to MapLibre Native (`mbgl-core`).
// A renderer and its GL/run-loop state live on one worker thread. Camera-only
// updates keep the style, tile cache and GL context; captures use the same API.
#include <algorithm>
#include <chrono>
#include <climits>
#include <cstdint>
#include <cstring>
#include <memory>
#include <string>
#include <thread>

#include <mbgl/actor/scheduler.hpp>
#include <mbgl/gfx/backend_scope.hpp>
#include <mbgl/gfx/headless_backend.hpp>
#include <mbgl/gfx/headless_frontend.hpp>
#include <mbgl/map/bound_options.hpp>
#include <mbgl/map/camera.hpp>
#include <mbgl/map/map.hpp>
#include <mbgl/map/map_observer.hpp>
#include <mbgl/map/map_options.hpp>
#include <mbgl/storage/resource_options.hpp>
#include <mbgl/style/style.hpp>
#include <mbgl/style/transition_options.hpp>
#include <mbgl/util/geo.hpp>
#include <mbgl/util/image.hpp>
#include <mbgl/util/run_loop.hpp>
#include <mbgl/util/size.hpp>

#if defined(MBGL_USE_GLES2)
#include <GLES2/gl2.h>
#else
#include <GL/gl.h>
#endif

namespace {

// Share one mbgl RunLoop per thread so multiple Renderers on the same thread
// (e.g. unit tests) do not tear down each other's scheduler.
std::shared_ptr<mbgl::util::RunLoop> acquire_thread_run_loop() {
    static thread_local std::weak_ptr<mbgl::util::RunLoop> weak_run_loop;
    if (auto existing = weak_run_loop.lock()) {
        return existing;
    }
    if (mbgl::Scheduler::GetCurrent()) {
        return nullptr;
    }
    auto loop = std::make_shared<mbgl::util::RunLoop>();
    weak_run_loop = loop;
    return loop;
}

void pump_run_loop() {
    if (mbgl::Scheduler::GetCurrent()) {
        mbgl::util::RunLoop::Get()->runOnce();
    }
}

// Loading a style does not mean its pixels reached the headless framebuffer.
// Wait for a full render which started after that style finished loading.
struct Renderer : mbgl::MapObserver {
    // Member order enforces teardown order (bottom-up): map -> frontend -> run_loop.
    std::shared_ptr<mbgl::util::RunLoop> run_loop;
    std::unique_ptr<mbgl::HeadlessFrontend> frontend;
    std::unique_ptr<mbgl::Map> map;

    int width = 0;
    int height = 0;
    std::string style;
    bool style_loaded = false;
    bool frame_started_with_style = false;
    bool style_rendered = false;
    bool load_failed = false;
    bool render_hint = false;

    Renderer(int w, int h) : width(w), height(h) {
        run_loop = acquire_thread_run_loop();
        frontend = std::make_unique<mbgl::HeadlessFrontend>(
            mbgl::Size{static_cast<uint32_t>(w), static_cast<uint32_t>(h)},
            1.0f,
            mbgl::gfx::HeadlessBackend::SwapBehaviour::NoFlush);

        mbgl::ResourceOptions resource_options;
        resource_options.withCachePath(":memory:").withAssetPath(".");

        map = std::make_unique<mbgl::Map>(
            *frontend,
            *this,
            mbgl::MapOptions()
                .withMapMode(mbgl::MapMode::Continuous)
                .withSize(frontend->getSize())
                .withPixelRatio(1.0f),
            resource_options);
        map->setBounds(mbgl::BoundOptions().withMinZoom(0.0).withMaxZoom(22.0));
    }

    ~Renderer() override {
        map.reset();
        frontend.reset();
        run_loop.reset();
    }

    void begin_style(const char* url) {
        style_loaded = false;
        frame_started_with_style = false;
        style_rendered = false;
        load_failed = false;
        render_hint = false;
        map->getStyle().loadURL(url);
    }

    void onDidFinishLoadingStyle() override {
        // The dashboard animates its own view/camera. Native paint transitions
        // otherwise spend hundreds of milliseconds blending the previous theme
        // into the only frame the idle dashboard will receive.
        map->getStyle().setTransitionOptions(
            {std::chrono::milliseconds(0), std::chrono::milliseconds(0), false});
        // setTransitionOptions does not publish fresh renderer parameters.
        map->triggerRepaint();
        style_loaded = true;
        render_hint = true;
    }

    void onSourceChanged(mbgl::style::Source&) override { render_hint = true; }

    void onDidBecomeIdle() override { render_hint = true; }

    void onWillStartRenderingFrame() override { frame_started_with_style = style_loaded; }

    void onDidFinishRenderingFrame(RenderFrameStatus status) override {
        if (frame_started_with_style && status.mode == RenderMode::Full) {
            style_rendered = true;
        }
    }

    void onDidFailLoadingMap(mbgl::MapLoadError, const std::string&) override {
        load_failed = true;
    }
};

// Renders premultiplied RGBA8 directly into `out`.
// When `flip_y` is true, reads via `readStillImage()` (top-left origin for software/PPM).
// When `flip_y` is false, reads directly via `glReadPixels()` (bottom-left origin,
// zero intermediate allocation, zero CPU row-flip, zero extra memcpy).
// Returns RGBA byte count, or -1 bad arguments, -2 load timeout, -3 bad frame.
int render_frame_impl(void* renderer, const char* style_url,
                      double lat, double lon, double zoom, double pitch,
                      double bearing, double offset_y, int settle_ms,
                      unsigned char* out, int out_cap, bool flip_y) {
    auto* r = static_cast<Renderer*>(renderer);
    if (!r || !style_url || !out || out_cap < int64_t(r->width) * r->height * 4) {
        return -1;
    }
    try {
        const bool new_style =
            r->style != style_url || r->map->getStyle().getURL() != style_url;
        // Native MapLibre uses 512px zoom, while dashboard zoom is 256px.
        // Padding anchors the coordinate exactly, including in perspective.
        const auto padding = mbgl::EdgeInsets{
            std::max(2.0 * offset_y, 0.0), 0.0, std::max(-2.0 * offset_y, 0.0), 0.0};
        auto camera = mbgl::CameraOptions()
                          .withZoom(zoom - 1.0)
                          .withPitch(pitch)
                          .withBearing(bearing)
                          .withPadding(padding)
                          .withCenter(mbgl::LatLng{lat, lon});
        r->map->jumpTo(camera);
        if (new_style) {
            r->begin_style(style_url);
        }

        const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(20);
        const auto settle_end = std::chrono::steady_clock::now() +
                                std::chrono::milliseconds(std::max(settle_ms, 0));
        // Pump the run loop every 5 ms while tiles decode, coalescing GPU render
        // passes and avoiding any glReadPixels() until the frame is ready.
        bool rendered_once = false;
        bool rendered_since_pump = false;
        auto last_render = std::chrono::steady_clock::now();
        do {
            rendered_since_pump = false;
            pump_run_loop();
            if (r->load_failed) return -3;
            if (r->style_loaded) {
                const auto now = std::chrono::steady_clock::now();
                const bool due = !rendered_once ||
                                 (r->render_hint &&
                                  (now - last_render) >= std::chrono::milliseconds(25)) ||
                                 (now - last_render) >= std::chrono::milliseconds(50);
                if (due) {
                    r->render_hint = false;
                    if (auto* backend = r->frontend->getBackend()) {
                        mbgl::gfx::BackendScope scope{*backend};
                        r->frontend->renderOnce(*r->map);
                    }
                    rendered_once = true;
                    rendered_since_pump = true;
                    last_render = std::chrono::steady_clock::now();
                }
            }
            if (r->load_failed) return -3;
            const bool ready = rendered_once && r->style_rendered &&
                               r->map->getStyle().getURL() == style_url;
            if (ready && ((!new_style && settle_ms == 0) || r->map->isFullyLoaded()) &&
                std::chrono::steady_clock::now() >= settle_end) {
                break;
            }
            if (std::chrono::steady_clock::now() >= deadline) return -2;
            std::this_thread::sleep_for(std::chrono::milliseconds(5));
        } while (true);

        // Flush any final pending tile update (only when not already rendered after the
        // last run-loop pump) and read back premultiplied RGBA8 once.
        auto* backend = r->frontend->getBackend();
        if (!backend) return -3;
        const int bytes = r->width * r->height * 4;
        if (flip_y) {
            mbgl::PremultipliedImage rendered;
            {
                mbgl::gfx::BackendScope scope{*backend};
                if (!rendered_since_pump || r->render_hint) {
                    r->render_hint = false;
                    r->frontend->renderOnce(*r->map);
                }
                rendered = r->frontend->readStillImage();
            }
            if (!rendered.valid() || rendered.size.width != uint32_t(r->width) ||
                rendered.size.height != uint32_t(r->height)) {
                return -3;
            }
            if (rendered.bytes() != static_cast<size_t>(bytes)) return -3;
            std::memcpy(out, rendered.data.get(), static_cast<size_t>(bytes));
        } else {
            mbgl::gfx::BackendScope scope{*backend};
            if (!rendered_since_pump || r->render_hint) {
                r->render_hint = false;
                r->frontend->renderOnce(*r->map);
            }
            glReadPixels(0, 0, r->width, r->height, GL_RGBA, GL_UNSIGNED_BYTE, out);
        }
        r->style = style_url;
        return bytes;
    } catch (...) {
        return -3;
    }
}

} // namespace

#if defined(__GNUC__) || defined(__clang__)
#define SCOOTIE_MAP_EXPORT __attribute__((visibility("default")))
#else
#define SCOOTIE_MAP_EXPORT
#endif

extern "C" {

SCOOTIE_MAP_EXPORT void* scootie_map_create(int width, int height) {
    if (width <= 0 || height <= 0 || int64_t(width) * height * 4 > INT32_MAX) {
        return nullptr;
    }
    try {
        return new Renderer(width, height);
    } catch (...) {
        return nullptr;
    }
}

SCOOTIE_MAP_EXPORT void scootie_map_destroy(void* renderer) {
    delete static_cast<Renderer*>(renderer);
}

// Renders premultiplied RGBA8 (top-left origin) directly into `out`.
// Returns RGBA byte count, or -1 bad arguments, -2 load timeout, -3 bad frame.
SCOOTIE_MAP_EXPORT int scootie_map_render_frame(void* renderer, const char* style_url,
                                                double lat, double lon, double zoom, double pitch,
                                                double bearing, double offset_y, int settle_ms,
                                                unsigned char* out, int out_cap) {
    return render_frame_impl(renderer, style_url, lat, lon, zoom, pitch, bearing, offset_y,
                             settle_ms, out, out_cap, /*flip_y=*/true);
}

// Renders premultiplied RGBA8 (bottom-left OpenGL origin) directly into `out` via glReadPixels.
// Returns RGBA byte count, or -1 bad arguments, -2 load timeout, -3 bad frame.
SCOOTIE_MAP_EXPORT int scootie_map_render_frame_bottom_left(void* renderer, const char* style_url,
                                                            double lat, double lon, double zoom,
                                                            double pitch, double bearing,
                                                            double offset_y, int settle_ms,
                                                            unsigned char* out, int out_cap) {
    return render_frame_impl(renderer, style_url, lat, lon, zoom, pitch, bearing, offset_y,
                             settle_ms, out, out_cap, /*flip_y=*/false);
}

} // extern "C"
