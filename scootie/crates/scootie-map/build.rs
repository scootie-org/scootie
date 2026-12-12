//! Build the `scootie-map` C ABI shim and link MapLibre Native (`mbgl-core`).
//!
//! The shim (`cpp/scootie_map.cpp`) talks directly to `mbgl::Map` and
//! `mbgl::HeadlessFrontend` and is merged into a single static archive
//! (`libscootie_map.a`) together with the already-built `mbgl-core` and its
//! four vendored static archives.
//!
//! ## Two contracts, one per target
//!
//! **Native (host desktop).** Built by `scripts/build-map-backend.sh` into
//! `${SCOOTIE_MAP_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/scootie-map}`:
//!
//! * `SCOOTIE_MAP_MLN_ROOT` — the `maplibre-native` checkout (`b50faeb9`).
//!   Default: `<cache>/maplibre-native`.
//! * `SCOOTIE_MAP_MLN_BUILD` — the CMake build dir holding `libmbgl-core.a`
//!   and the four `libmbgl-vendor-*.a` archives.
//!   Default: `$SCOOTIE_MAP_MLN_ROOT/build` when `SCOOTIE_MAP_MLN_ROOT` is set,
//!   otherwise `<cache>/build`.
//!
//! On a host without that tree the build degrades via `scootie_map_unavailable`
//! so `cargo test --workspace` still compiles.
//!
//! **Cross (device).** Consumes `SCOOTIE_MAP_MLN_SYSROOT`, installed by the
//! Yocto map backend recipe:
//!
//! * `lib/` — `libmbgl-core.a` and the four `libmbgl-vendor-*.a` archives.
//! * `include/mln/` — `include/`, `platform/default/include/`, and
//!   `vendor/mapbox-base/...` from `maplibre-native`.
//!
//! An incomplete sysroot on a cross build is a hard error so a device
//! `scootie-ui` can never ship without the map.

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

/// Pinned `maplibre-native` revision (head of upstream `opengl-2`, GLSL ES 1.00).
const MLN_ES3_FREE_PIN: &str = "b50faeb9a24e65ed93699a610fbf6f3e45f69512";

/// Static archives produced by the `mbgl-core` CMake build.
const MBGL_ARCHIVES: &[&str] = &[
    "libmbgl-core.a",
    "libmbgl-vendor-parsedate.a",
    "libmbgl-vendor-csscolorparser.a",
    "libmbgl-vendor-nunicode.a",
    "libmbgl-vendor-sqlite.a",
];

/// System shared libraries required by `mbgl-core` on Linux EGL/GLES2.
const SYSTEM_LIBS: &[&str] = &[
    "EGL", "GLESv2", "jpeg", "png", "z", "curl", "dl", "pthread", "uv", "webp", "icuuc", "icui18n",
];

/// Warn (never fail) when the checkout is not at [`MLN_ES3_FREE_PIN`].
fn check_mln_pin(root: &Path) {
    let output = Command::new("git")
        .args(["-C", &root.to_string_lossy(), "rev-parse", "HEAD"])
        .output();
    let Ok(output) = output else { return };
    let head = String::from_utf8_lossy(&output.stdout);
    let head = head.trim();
    if head.is_empty() || head == MLN_ES3_FREE_PIN {
        return;
    }
    println!(
        "cargo:warning=scootie-map: maplibre-native is at {head}, not the ES3-free pin {MLN_ES3_FREE_PIN}; GLES3 shaders will not render on the DBC's GLES2 stack"
    );
}

fn mapbox_base_includes(mln_root: &Path) -> Vec<PathBuf> {
    let base = mln_root.join("vendor/mapbox-base");
    vec![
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
    ]
}

fn main() {
    println!("cargo:rustc-check-cfg=cfg(scootie_map_unavailable)");
    println!("cargo:rerun-if-changed=cpp/scootie_map.cpp");
    println!("cargo:rerun-if-env-changed=SCOOTIE_MAP_CACHE");
    println!("cargo:rerun-if-env-changed=XDG_CACHE_HOME");
    println!("cargo:rerun-if-env-changed=SCOOTIE_MAP_MLN_ROOT");
    println!("cargo:rerun-if-env-changed=SCOOTIE_MAP_MLN_BUILD");
    println!("cargo:rerun-if-env-changed=SCOOTIE_MAP_MLN_SYSROOT");

    let cross =
        std::env::var("TARGET").unwrap_or_default() != std::env::var("HOST").unwrap_or_default();
    if cross {
        link_device_backend();
    } else {
        link_host_backend();
    }
}

fn link_host_backend() {
    let cache = default_map_cache();
    let root = std::env::var("SCOOTIE_MAP_MLN_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| cache.join("maplibre-native"));
    let build = std::env::var("SCOOTIE_MAP_MLN_BUILD")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            std::env::var("SCOOTIE_MAP_MLN_ROOT")
                .map(|r| PathBuf::from(r).join("build"))
                .unwrap_or_else(|_| cache.join("build"))
        });

    check_mln_pin(&root);

    let libs: Vec<PathBuf> = MBGL_ARCHIVES.iter().map(|name| build.join(name)).collect();
    let includes_public = vec![root.join("include"), root.join("platform/default/include")];
    let includes_system = mapbox_base_includes(&root);

    let ready = libs.iter().all(|p| p.exists())
        && includes_public.iter().all(|p| p.is_dir())
        && includes_system.iter().all(|p| p.is_dir());
    if !ready {
        if std::env::var_os("SCOOTIE_MAP_MLN_ROOT").is_some()
            || std::env::var_os("SCOOTIE_MAP_MLN_BUILD").is_some()
        {
            panic!(
                "scootie-map: requested native backend is incomplete at {}; run scripts/build-map-backend.sh first",
                build.display()
            );
        }
        println!(
            "cargo:warning=scootie-map: maplibre-native build not found under {} (set SCOOTIE_MAP_MLN_BUILD); shipping without the FFI shim",
            build.display()
        );
        println!("cargo:rustc-cfg=scootie_map_unavailable");
        return;
    }

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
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
    println!("cargo:rustc-link-lib=static=scootie_map");
    for l in SYSTEM_LIBS {
        println!("cargo:rustc-link-lib=dylib={l}");
    }
    println!("cargo:rustc-link-lib=dylib=stdc++");
    println!("cargo:rustc-link-lib=dylib=m");
}

fn link_device_backend() {
    let sysroot = std::env::var("SCOOTIE_MAP_MLN_SYSROOT").unwrap_or_else(|_| {
        panic!(
            "scootie-map: cross build without SCOOTIE_MAP_MLN_SYSROOT. The map backend recipe \
             must export the sysroot it installs; refusing to link a device binary without the map."
        )
    });
    let sr = PathBuf::from(sysroot);
    let lib = sr.join("lib");
    let inc = if sr.join("include/mln/include").is_dir() {
        sr.join("include/mln")
    } else if sr
        .join("include/mln/vendor/maplibre-native/include")
        .is_dir()
    {
        sr.join("include/mln/vendor/maplibre-native")
    } else {
        sr.join("include/mln")
    };

    let archives: Vec<PathBuf> = MBGL_ARCHIVES.iter().map(|name| lib.join(name)).collect();
    let includes = vec![inc.join("include"), inc.join("platform/default/include")];
    let system_includes = mapbox_base_includes(&inc);

    let mut missing: Vec<String> = archives
        .iter()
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
             Missing:\n  {}\nThe map backend recipe must install these there.",
            sr.display(),
            missing.join("\n  ")
        );
    }

    let defines = [
        "MBGL_RENDER_BACKEND_OPENGL=1",
        "MBGL_USE_GLES2=1",
        "RAPIDJSON_HAS_STDSTRING=1",
    ];

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    compile_shim(&out_dir, &includes, &system_includes, &defines);
    merge_archives(&out_dir, &archives);

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=scootie_map");
    for l in SYSTEM_LIBS {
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
fn merge_archives(out_dir: &Path, archives: &[PathBuf]) {
    let obj = out_dir.join("scootie_map.o");
    let archive = out_dir.join("libscootie_map.a");
    let ar = std::env::var("AR").unwrap_or_else(|_| "ar".into());
    let mut mri = String::from("create ");
    mri.push_str(&archive.to_string_lossy());
    mri.push('\n');
    mri.push_str(&format!("addmod {}\n", obj.display()));
    for l in archives {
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
