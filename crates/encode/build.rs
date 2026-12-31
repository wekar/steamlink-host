//! Compiles the in-process encoder shim (`native/lavenc.c`) against the FFmpeg
//! headers in `$FFMPEG_DIR/include` (default: `third_party/ffmpeg-windows` or
//! `third_party/ffmpeg-linux` in the workspace, see `tools/fetch-ffmpeg`). Without the headers the crate builds with the ffmpeg CLI only.

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=native/lavenc.c");
    println!("cargo:rerun-if-env-changed=FFMPEG_DIR");
    println!("cargo::rustc-check-cfg=cfg(lavc)");
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let dir = std::env::var_os("FFMPEG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let os = if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") { "windows" } else { "linux" };
            manifest.join("../../third_party").join(format!("ffmpeg-{os}"))
        });
    let include = dir.join("include");
    if !include.join("libavcodec/avcodec.h").exists() {
        println!(
            "cargo:warning=FFmpeg headers not found in {}; building with the ffmpeg CLI encoder only",
            include.display()
        );
        return;
    }
    cc::Build::new()
        .file("native/lavenc.c")
        .include(&include)
        .flag_if_supported("-std=c11")
        .warnings(false)
        .compile("lavenc");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-lib=dl");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        for lib in ["user32", "gdi32", "dwmapi"] {
            println!("cargo:rustc-link-lib={lib}");
        }
    }
    println!("cargo:rustc-cfg=lavc");
}
