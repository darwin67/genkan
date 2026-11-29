#[cfg(feature = "gui")]
fn main() {
    // codecparsers has no Rust binding. Keep its native HEVC structures behind
    // a small opaque C interface instead of duplicating their ABI or parser.
    let library = pkg_config::Config::new()
        .atleast_version("1.26")
        .probe("gstreamer-codecparsers-1.0")
        .expect("GStreamer HEVC parser development files are required");
    cc::Build::new()
        .file("src/wallpaper/temporal.c")
        .includes(library.include_paths)
        .opt_level(2)
        .warnings(true)
        .compile("wallpaper_temporal");
    println!("cargo:rerun-if-changed=src/wallpaper/temporal.c");
    #[cfg(feature = "amd-native")]
    {
        let mut native = cc::Build::new();
        for name in ["gstreamer-va-1.0", "libva", "vulkan", "libdrm"] {
            native.includes(pkg_config::probe_library(name).unwrap().include_paths);
        }
        native
            .file("src/wallpaper/native_import.c")
            .define("GST_USE_UNSTABLE_API", None)
            .opt_level(2)
            .warnings(true)
            .compile("wallpaper_native_import");
        println!("cargo:rerun-if-changed=src/wallpaper/native_import.c");
    }
}

#[cfg(not(feature = "gui"))]
fn main() {}
