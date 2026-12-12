// Persistent C ABI adapter for the existing MapLibre Native Slint backend.
// A renderer and its GL/run-loop state live on one worker thread. Camera-only
// updates keep the style, tile cache and GL context; captures use the same API.
#include <algorithm>
#include <chrono>
#include <cstdint>
#include <cstring>
#include <memory>
#include <string>
#include <thread>

#include "slint_maplibre_headless.hpp"
#include <mbgl/map/camera.hpp>
#include <mbgl/style/style.hpp>
#include <mbgl/util/geo.hpp>

namespace {
// Loading a style does not mean its pixels reached the headless framebuffer.
// Wait for a full render which started after that style finished loading.
struct DashboardMap : SlintMapLibre {
    bool style_loaded = false;
    bool frame_started_with_style = false;
    bool style_rendered = false;
    bool load_failed = false;
    bool render_hint = false;

    void beginStyle(const char* url) {
        style_loaded = frame_started_with_style = style_rendered = load_failed = false;
        render_hint = false;
        setStyleUrl(url);
    }
    void onDidFinishLoadingStyle() override {
        SlintMapLibre::onDidFinishLoadingStyle();
        // The dashboard animates its own view/camera. Native paint transitions
        // otherwise spend hundreds of milliseconds blending the previous theme
        // into the only frame the idle dashboard will receive.
        get_map()->getStyle().setTransitionOptions(
            {std::chrono::milliseconds(0), std::chrono::milliseconds(0), false});
        // setTransitionOptions does not publish fresh renderer parameters.
        get_map()->triggerRepaint();
        style_loaded = true;
        render_hint = true;
    }
    void onSourceChanged(mbgl::style::Source& source) override {
        SlintMapLibre::onSourceChanged(source);
        render_hint = true;
    }
    void onDidBecomeIdle() override {
        SlintMapLibre::onDidBecomeIdle();
        render_hint = true;
    }
    void onWillStartRenderingFrame() override {
        frame_started_with_style = style_loaded;
    }
    void onDidFinishRenderingFrame(RenderFrameStatus status) override {
        SlintMapLibre::onDidFinishRenderingFrame(status);
        if (frame_started_with_style && status.mode == RenderMode::Full) style_rendered = true;
    }
    void onDidFailLoadingMap(mbgl::MapLoadError error, const std::string& what) override {
        SlintMapLibre::onDidFailLoadingMap(error, what);
        load_failed = true;
    }
};

struct Renderer {
    DashboardMap map;
    int width;
    int height;
    std::string style;

    Renderer(int w, int h) : width(w), height(h) { map.initialize(w, h); }
};
}

extern "C" {
void* scootie_map_create(int width, int height) {
    if (width <= 0 || height <= 0 || int64_t(width) * height * 4 > INT32_MAX) return nullptr;
    try { return new Renderer(width, height); }
    catch (...) { return nullptr; }
}

void scootie_map_destroy(void* renderer) { delete static_cast<Renderer*>(renderer); }

// Returns RGBA byte count, or -1 bad arguments, -2 load timeout, -3 bad frame.
int scootie_map_render_frame(void* renderer, const char* style_url,
                           double lat, double lon, double zoom, double pitch,
                           double bearing, double offset_y, int settle_ms,
                           unsigned char* out, int out_cap) {
    auto* r = static_cast<Renderer*>(renderer);
    if (!r || !style_url || !out || out_cap < int64_t(r->width) * r->height * 4) return -1;
    try {
        auto* map = r->map.get_map();
        const bool new_style = r->style != style_url || map->getStyle().getURL() != style_url;
        // Native MapLibre uses 512px zoom, while dashboard zoom is 256px.
        // Padding anchors the coordinate exactly, including in perspective.
        // Re-centering the point above screen centre is not symmetric when
        // pitched: at 60 degrees it placed the rider 51px below its marker.
        const auto padding = mbgl::EdgeInsets{
            std::max(2.0 * offset_y, 0.0), 0.0, std::max(-2.0 * offset_y, 0.0), 0.0};
        auto camera = mbgl::CameraOptions().withZoom(zoom - 1.0).withPitch(pitch)
            .withBearing(bearing).withPadding(padding).withCenter(mbgl::LatLng{lat, lon});
        map->jumpTo(camera);
        if (new_style) r->map.beginStyle(style_url);

        const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(20);
        const auto settle_end = std::chrono::steady_clock::now()
            + std::chrono::milliseconds(std::max(settle_ms, 0));
        // `render_map()` runs `renderOnce()` + synchronous `glReadPixels()` +
        // CPU unpremultiply. Calling it every 5 ms while tiles are still being
        // read from MBTiles and decoded starves the worker threads and stalls
        // the Vivante GC880. Keep pumping the run loop every 5 ms, but coalesce
        // probe renders until tiles arrive or a 50 ms fallback elapses.
        bool rendered_once = false;
        auto last_render = std::chrono::steady_clock::now();
        slint::Image image;
        do {
            r->map.run_map_loop();
            if (r->map.load_failed) return -3;
            if (r->map.style_loaded) {
                const auto now = std::chrono::steady_clock::now();
                const bool due = !rendered_once
                    || (r->map.render_hint && (now - last_render) >= std::chrono::milliseconds(25))
                    || (now - last_render) >= std::chrono::milliseconds(50);
                if (due) {
                    r->map.render_hint = false;
                    image = r->map.render_map();
                    rendered_once = true;
                    last_render = std::chrono::steady_clock::now();
                }
            }
            if (r->map.load_failed) return -3;
            const bool ready = rendered_once && image.size().width > 0 && r->map.style_rendered
                && map->getStyle().getURL() == style_url;
            if (ready && ((!new_style && settle_ms == 0) || map->isFullyLoaded()) &&
                std::chrono::steady_clock::now() >= settle_end) break;
            if (std::chrono::steady_clock::now() >= deadline) return -2;
            std::this_thread::sleep_for(std::chrono::milliseconds(5));
        } while (true);
        auto pixels = image.to_rgba8();
        if (!pixels || pixels->width() != uint32_t(r->width) || pixels->height() != uint32_t(r->height)) return -3;
        const int bytes = r->width * r->height * 4;
        std::memcpy(out, pixels->begin(), bytes);
        r->style = style_url;
        return bytes;
    } catch (...) { return -3; }
}
}
