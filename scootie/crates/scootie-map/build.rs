//! Build the `scootie-map` C ABI shim and link the maplibre-native-slint backend.
//!
//! The shim (`cpp/scootie_map.cpp`) is compiled and merged into a single static
//! archive (`libscootie_map.a`) together with the **already-built**
//! `maplibre-native-slint` archives (`mbgl-slint`/`mbgl-core` and vendored
//! static deps), linking Slint's C++ shared library (`libslint_cpp.so`).
//!
//! ## Where the backend comes from — two contracts, one per target
//!
//! **Native (host desktop).** Built by `scripts/build-map-backend.sh` into
//! `${SCOOTIE_MAP_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/scootie-map}`:
//!
//! * `SCOOTIE_MAP_MLN_ROOT` — the `maplibre-native-slint` checkout.
//!   Default: `<cache>/mln-slint`.
//! * `SCOOTIE_MAP_MLN_BUILD` — the CMake build dir (holds `cpp/libmbgl-slint.a`,
//!   `vendor/maplibre-native/libmbgl-core.a`, `_deps/slint-build/libslint_cpp.so`).
//!   Default: `$SCOOTIE_MAP_MLN_ROOT/build` when `SCOOTIE_MAP_MLN_ROOT` is set,
//!   otherwise `<cache>/build`.
//! * `SCOOTIE_MAP_SLINT_SRC` — the Slint C++ headers.
//!   Default: `<cache>/slint-src`.
//!
//! Building that tree is a separate, heavy, host-side step
//! (`scripts/build-map-backend.sh`); it is *not* done here — this script only
//! consumes it. On a machine without it the native build **degrades**: it sets
//! `scootie_map_unavailable` without linking the FFI shim, so
//! `cargo test --workspace` still builds.
//!
//! **Cross (device).** A cross build never has that host tree, so it uses the
//! recipe's **sysroot-shaped** interface instead: `SCOOTIE_MAP_MLN_SYSROOT` — one
//! root with `lib/` (the archives the cross CMake build produces, plus
//! `libslint_cpp.so`) and `include/` (the headers the backend's own translation
//! units compile against). See [`link_device_backend`]. An incomplete sysroot
//! there is a **hard error**: the degraded build is native-only, so a device
//! `scootie-ui` can never ship map-less without the image build failing.
//!
//! ## Device/cross note
//!
//! The device build uses `MLN_WITH_X11=OFF`, GLES2 (`MBGL_USE_GLES2`), and the
//! armhf sysroot dependencies.
//!
//! **GLES2 pin**: `maplibre-native-slint` has no tags and never recorded a
//! pre-ES3 gitlink, so `vendor/maplibre-native` must be pinned to an ES3-free
//! revision. `MLN_ES3_FREE_PIN` below is that revision, and [`check_mln_pin`]
//! warns whenever the checkout in use disagrees with it — the failure it
//! prevents is invisible on the host (ES3 shaders render fine under desktop GL)
//! and only shows up as a black map on the GLES2 board.

use std::path::{Path, PathBuf};
use std::process::Command;

fn default_map_cache() -> PathBuf {
    if let Ok(cache) = std::env::var("SCOOTIE_MAP_CACHE") {
        if !cache.is_empty() {
            return PathBuf::from(cache);
        }
    }
    let base = std::env::var("XDG_CACHE_HOME")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".cache"))
        })
        .unwrap_or_else(|| PathBuf::from(".cache"));
    base.join("scootie-map")
}

/// The vendored `maplibre-native` revision the map must be built against: head
/// of upstream's `opengl-2` branch (GLSL ES 1.00). If that line will not
/// compile against the slint backend's C++ API, the fallback is
/// `20a30e41b71321b7bb9201c68e866059848fbcf7`, the parent of the commit that
/// introduced ES3 (`57c165e`, 2023-08-31) and the last ES3-free mainline
/// revision.
const MLN_ES3_FREE_PIN: &str = "b50faeb9a24e65ed93699a610fbf6f3e45f69512";

/// Warn (never fail) when the vendored submodule is not [`MLN_ES3_FREE_PIN`]: a
/// host without `git`, or a deliberately different tree passed through
/// `SCOOTIE_MAP_MLN_ROOT`, must still build. See the module note for why this is
/// worth a check at all.
fn check_mln_pin(root: &Path) {
    let vendored = root.join("vendor/maplibre-native");
    let output = Command::new("git")
        .args(["-C", &vendored.to_string_lossy(), "rev-parse", "HEAD"])
        .output();
    let Ok(output) = output else { return };
    let head = String::from_utf8_lossy(&output.stdout);
    let head = head.trim();
    if head.is_empty() || head == MLN_ES3_FREE_PIN {
        return;
    }
    println!(
        "cargo:warning=scootie-map: vendor/maplibre-native is at {head}, not the ES3-free pin {MLN_ES3_FREE_PIN}; this tree needs OpenGL ES 3 and the map will not render on the DBC's GLES2 stack"
    );
}

/// The system libraries the shim links, for the GL stack the **target** has.
///
/// Both targets use EGL + GLES2. The desktop backend also links the host's
/// font libraries; the device's pinned backend supplies its own font stack.
fn system_libs(cross: bool) -> &'static [&'static str] {
    if cross {
        // The device: EGL + GLESv2 only (pre-ES3, GLSL ES 1.00). `ssl`/`crypto`
        // are not part of the GL stack: the cross build of `cpr` is a *static*
        // `libcpr.a` merged into the shim, and its OpenSSL translation unit
        // resolves against the sysroot's libssl/libcrypto (the host's cpr is a
        // shared lib that carries those as NEEDED, so they were never named
        // here).
        &[
            "EGL", "GLESv2", "jpeg", "png", "z", "curl", "dl", "pthread", "uv", "webp", "icuuc",
            "icui18n", "ssl", "crypto",
        ]
    } else {
        // The desktop headless backend uses the same EGL/GLES2 path as device.
        &[
            "EGL", "GLESv2", "jpeg", "png", "z", "curl", "dl", "pthread", "uv", "webp", "icuuc",
            "icui18n", "ssl", "crypto", "freetype", "harfbuzz",
        ]
    }
}

fn main() {
    println!("cargo:rustc-check-cfg=cfg(scootie_map_unavailable)");
    println!("cargo:rerun-if-changed=cpp/scootie_map.cpp");
    println!("cargo:rerun-if-env-changed=SCOOTIE_MAP_CACHE");
    println!("cargo:rerun-if-env-changed=XDG_CACHE_HOME");
    println!("cargo:rerun-if-env-changed=SCOOTIE_MAP_MLN_ROOT");
    println!("cargo:rerun-if-env-changed=SCOOTIE_MAP_MLN_BUILD");
    println!("cargo:rerun-if-env-changed=SCOOTIE_MAP_SLINT_SRC");
    println!("cargo:rerun-if-env-changed=SCOOTIE_MAP_MLN_SYSROOT");

    // Cross-compiling for a device, or building for this host's desktop GL?
    // The two have *different contracts*, not two flavours of one:
    //
    // * native — the host desktop, where the parity capture renders the real
    //   map from the CMake checkout+build tree (`SCOOTIE_MAP_MLN_{ROOT,BUILD}`).
    //   Missing tree degrades via `scootie_map_unavailable`, so
    //   `cargo test --workspace` still builds on a machine that never built
    //   maplibre.
    // * cross — a device, where the recipe installs a **sysroot-shaped**
    //   interface (`SCOOTIE_MAP_MLN_SYSROOT`, one `lib/` + one `include/`). A
    //   cross build never has the host tree, so this is the only path, and an
    //   incomplete one is a **hard error** (see [`link_device_backend`]).
    let cross =
        std::env::var("TARGET").unwrap_or_default() != std::env::var("HOST").unwrap_or_default();
    if cross {
        link_device_backend();
    } else {
        link_host_backend();
    }
}

/// The **host desktop** path: the CMake checkout + build tree produced by
/// `scripts/build-map-backend.sh`, driven from
/// `SCOOTIE_MAP_MLN_{ROOT,BUILD,SLINT_SRC}` (defaults under
/// `${SCOOTIE_MAP_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/scootie-map}`).
/// Degrades via `scootie_map_unavailable` when the tree is absent.
fn link_host_backend() {
    let cache = default_map_cache();
    let root = std::env::var("SCOOTIE_MAP_MLN_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| cache.join("mln-slint"));
    let build = std::env::var("SCOOTIE_MAP_MLN_BUILD")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            std::env::var("SCOOTIE_MAP_MLN_ROOT")
                .map(|r| PathBuf::from(r).join("build"))
                .unwrap_or_else(|_| cache.join("build"))
        });
    let slint_src = std::env::var("SCOOTIE_MAP_SLINT_SRC")
        .map(PathBuf::from)
        .unwrap_or_else(|_| cache.join("slint-src"));

    // Ensure the map is built against an ES3-free maplibre-native revision.
    check_mln_pin(&root);

    let mbt = build.join("vendor/maplibre-native");
    let cpr = build.join("vendor/cpr");

    // The static/shared libs the shim links, in the order `headless-dump` links
    // them (a link that the map-spike proved works on this host).
    let libs: Vec<PathBuf> = vec![
        build.join("cpp/libmbgl-slint.a"),
        mbt.join("libmbgl-core.a"),
        mbt.join("libmbgl-vendor-parsedate.a"),
        mbt.join("libmbgl-vendor-csscolorparser.a"),
        mbt.join("libmbgl-vendor-nunicode.a"),
        mbt.join("libmbgl-vendor-sqlite.a"),
    ];
    let system_libs = system_libs(false);
    let cpr_so = cpr.join("cpr/libcpr.so");

    let known = libs.iter().all(|p| p.exists())
        && cpr_so.exists()
        && build.join("_deps/slint-build/libslint_cpp.so").exists();
    if !known {
        if std::env::var_os("SCOOTIE_MAP_MLN_ROOT").is_some()
            || std::env::var_os("SCOOTIE_MAP_MLN_BUILD").is_some()
        {
            panic!("scootie-map: requested native backend is incomplete at {}; run scripts/build-map-backend.sh first", build.display());
        }
        // Degrade: no map in this build. The Rust side sees `scootie_map_unavailable`
        // and compiles out all extern FFI calls, so no native archive is needed.
        println!("cargo:warning=scootie-map: maplibre-native-slint build not found under {} (set SCOOTIE_MAP_MLN_BUILD); shipping without the FFI shim", build.display());
        println!("cargo:rustc-cfg=scootie_map_unavailable");
        return;
    }

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());

    let includes_public: Vec<PathBuf> = vec![
        root.join("cpp/src"),
        root.join("vendor/maplibre-native/include"),
        build.join("vendor/maplibre-native/include"),
        build.join("_deps/slint-build/generated_include"),
        slint_src.join("api/cpp/include"),
        root.join("vendor/maplibre-native/platform/default/include"),
        root.join("vendor/cpr/include"),
        build.join("vendor/cpr/cpr_generated_includes"),
    ];
    // The transitive headers `mbgl-slint`'s public includes pull in
    // (freetype, harfbuzz and the maplibre-native-base deps) — the same set the
    // backend's own `headless_dump` target compiles with.
    let base = root.join("vendor/maplibre-native/vendor/mapbox-base");
    let includes_system: Vec<PathBuf> = vec![
        base.join("include"),
        base.join("deps/cheap-ruler-cpp/include"),
        base.join("deps/geojson-vt-cpp/include"),
        base.join("deps/geojson.hpp/include"),
        base.join("deps/geometry.hpp/include"),
        base.join("deps/jni.hpp/include"),
        base.join("deps/pixelmatch-cpp/include"),
        base.join("deps/shelf-pack-cpp/include"),
        base.join("deps/variant/include"),
        base.join("extras/expected-lite/include"),
        base.join("extras/rapidjson/include"),
        base.join("deps/optional"),
        base.join("deps/supercluster.hpp/include"),
    ];

    compile_shim(
        &out_dir,
        &includes_public,
        &includes_system,
        &[
            "MBGL_RENDER_BACKEND_OPENGL=1",
            "MBGL_USE_GLES2=1",
            "RAPIDJSON_HAS_STDSTRING=1",
            "WITH_GZFILEOP",
        ],
    );
    merge_archives(&out_dir, &libs);

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!(
        "cargo:rustc-link-search=native={}",
        cpr.join("cpr").display()
    );
    println!(
        "cargo:rustc-link-search=native={}",
        build.join("_deps/slint-build").display()
    );
    println!("cargo:rustc-link-lib=static=scootie_map");
    println!("cargo:rustc-link-lib=dylib=slint_cpp");
    println!("cargo:rustc-link-lib=dylib=cpr");
    for l in system_libs {
        println!("cargo:rustc-link-lib=dylib={l}");
    }
    println!("cargo:rustc-link-lib=dylib=stdc++");
    println!("cargo:rustc-link-lib=dylib=m");
}

/// The **device** path: the `maplibre-native-slint` recipe installs a
/// sysroot-shaped interface — `lib/` holds the static archives (and the merged
/// Slint C++ shared library), `include/` holds the headers the backend's own
/// CMake compile used. It is exported as `SCOOTIE_MAP_MLN_SYSROOT`.
///
/// This is a **hard error** when the interface is incomplete. A cross build can
/// never fall back to the host's checkout+build tree, and the stub it used to
/// fall back to makes `scootie-ui` ship map-less — the one outcome the design forbids —
/// while still packaging cleanly. Failing here means the image build fails
/// loudly instead, and the map cannot silently disappear again.
fn link_device_backend() {
    let sysroot = std::env::var("SCOOTIE_MAP_MLN_SYSROOT").unwrap_or_else(|_| {
        panic!(
            "scootie-map: cross build without SCOOTIE_MAP_MLN_SYSROOT. The maplibre-native-slint \
             recipe must export the sysroot it installs; refusing to link a device binary \
             without the map."
        )
    });
    let sr = PathBuf::from(sysroot);
    let lib = sr.join("lib");
    let inc = sr.join("include/mln");
    let inc_build = sr.join("include/mln-build");

    // The archives the cross CMake build actually produces, in the link order
    // the host spike proved. `libmlt-cpp.a`/`libmbgl-{harfbuzz,freetype}.a` are
    // not here on purpose: this pin vendors neither (freetype/harfbuzz are the
    // sysroot's own libraries) and maplibre-tile-spec is not a submodule of it.
    let archives: Vec<PathBuf> = vec![
        lib.join("libmbgl-slint.a"),
        lib.join("libmbgl-core.a"),
        lib.join("libmbgl-vendor-parsedate.a"),
        lib.join("libmbgl-vendor-csscolorparser.a"),
        lib.join("libmbgl-vendor-nunicode.a"),
        lib.join("libmbgl-vendor-sqlite.a"),
        lib.join("libcpr.a"),
    ];
    let slint_cpp = lib.join("libslint_cpp.so");

    let includes: Vec<PathBuf> = vec![
        inc.join("cpp/src"),
        inc.join("vendor/maplibre-native/include"),
        sr.join("include/slint"),
        inc.join("vendor/maplibre-native/platform/default/include"),
        inc.join("vendor/cpr/include"),
        inc_build.join("vendor/cpr/cpr_generated_includes"),
    ];
    // Header-only vendored deps (mapbox-base and its extras), the set the
    // backend's own translation units compile with (`compile_commands.json`).
    let base = inc.join("vendor/maplibre-native/vendor/mapbox-base");
    let system_includes: Vec<PathBuf> = vec![
        base.join("include"),
        base.join("extras/expected-lite/include"),
        base.join("extras/rapidjson/include"),
        base.join("deps/cheap-ruler-cpp/include"),
        base.join("deps/geojson-vt-cpp/include"),
        base.join("deps/geojson.hpp/include"),
        base.join("deps/geometry.hpp/include"),
        base.join("deps/jni.hpp/include"),
        base.join("deps/optional"),
        base.join("deps/pixelmatch-cpp/include"),
        base.join("deps/shelf-pack-cpp/include"),
        base.join("deps/supercluster.hpp/include"),
        base.join("deps/variant/include"),
    ];

    let mut missing: Vec<String> = archives
        .iter()
        .chain(std::iter::once(&slint_cpp))
        .filter(|p| !p.exists())
        .map(|p| p.display().to_string())
        .collect();
    missing.extend(
        includes
            .iter()
            .chain(system_includes.iter())
            .filter(|p| !p.is_dir())
            .map(|p| p.display().to_string()),
    );
    if !missing.is_empty() {
        panic!(
            "scootie-map: device build: the SCOOTIE_MAP_MLN_SYSROOT at {} is incomplete. \
             Missing:\n  {}\nThe maplibre-native-slint recipe must install these there.",
            sr.display(),
            missing.join("\n  ")
        );
    }

    // The device's GL is GLES2 (`MBGL_USE_GLES2`): the recipe patches
    // `platform/linux/linux.cmake` to define it for the backend, and this shim
    // — compiled outside that CMake — must match, or `gl_functions.cpp`'s GL
    // wrapper and the core GL state code disagree across the link.
    let defines = [
        "MBGL_RENDER_BACKEND_OPENGL=1",
        "MBGL_USE_GLES2=1",
        "RAPIDJSON_HAS_STDSTRING=1",
    ];

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    compile_shim(&out_dir, &includes, &system_includes, &defines);
    // cpr is a static archive on the device, so it merges like the rest and is
    // linked as part of the one `-l static=scootie_map` (no `-lcpr` at runtime).
    merge_archives(&out_dir, &archives);

    // `libscootie_map.a` lives in OUT_DIR; `libslint_cpp.so` in the sysroot's lib.
    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-search=native={}", lib.display());
    println!("cargo:rustc-link-lib=static=scootie_map");
    println!("cargo:rustc-link-lib=dylib=slint_cpp");
    for l in system_libs(true) {
        println!("cargo:rustc-link-lib=dylib={l}");
    }
    println!("cargo:rustc-link-lib=dylib=stdc++");
    println!("cargo:rustc-link-lib=dylib=m");
}

/// Compile `cpp/scootie_map.cpp` into `$OUT_DIR/scootie_map.o` with the given header
/// search paths and `-D` defines.
fn compile_shim(
    out_dir: &Path,
    includes: &[PathBuf],
    system_includes: &[PathBuf],
    defines: &[&str],
) {
    let obj = out_dir.join("scootie_map.o");
    let source =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("cpp/scootie_map.cpp");
    let cxx = std::env::var("CXX").unwrap_or_else(|_| "c++".into());
    let mut cmd = Command::new(&cxx);
    cmd.arg("-std=gnu++20")
        .arg("-O2")
        .arg("-DNDEBUG")
        .arg("-fPIC")
        .arg("-c")
        .arg("-o")
        .arg(&obj)
        .arg(&source);
    for d in defines {
        cmd.arg(format!("-D{d}"));
    }
    for i in includes {
        cmd.arg(format!("-I{}", i.display()));
    }
    for i in system_includes {
        cmd.arg(format!("-isystem{}", i.display()));
    }
    let status = cmd
        .status()
        .unwrap_or_else(|e| panic!("scootie-map: cannot run the C++ compiler: {e}"));
    assert!(
        status.success(),
        "scootie-map: compiling cpp/scootie_map.cpp failed"
    );
}

/// Merge the shim object and every backend archive into ONE `libscootie_map.a`.
///
/// `cargo:rustc-link-arg` does NOT propagate from a dependency to its
/// dependents (only `rustc-link-lib`/`rustc-link-search` do), so the whole
/// backend is merged into one archive and linked as a single
/// `-l static=scootie_map`. That also sidesteps archive ordering entirely.
fn merge_archives(out_dir: &Path, archives: &[PathBuf]) {
    let obj = out_dir.join("scootie_map.o");
    let archive = out_dir.join("libscootie_map.a");
    let ar = std::env::var("AR").unwrap_or_else(|_| "ar".into());
    let mut mri = String::from("create ");
    mri.push_str(&archive.to_string_lossy());
    mri.push('\n');
    mri.push_str(&format!("addmod {}\n", obj.display()));
    for l in archives {
        // Native setup runs outside Cargo; a rebuilt backend must be merged again.
        println!("cargo:rerun-if-changed={}", l.display());
        mri.push_str(&format!("addlib {}\n", l.display()));
    }
    mri.push_str("save\nend\n");
    let mri_path = out_dir.join("merge.mri");
    std::fs::write(&mri_path, mri).expect("write ar script");
    let status = Command::new(&ar)
        .arg("-M")
        .stdin(std::fs::File::open(&mri_path).expect("open ar script"))
        .status()
        .expect("scootie-map: cannot run ar");
    assert!(
        status.success(),
        "scootie-map: merging the backend archives failed"
    );
}
