//! Links the system libavif and libwebp (JPEG XL goes through jpegxl-rs, which links
//! libjxl itself) and generates libavif bindings, so struct layouts always match the
//! installed header instead of a hand-copied one.

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let avif = pkg_config::probe_library("libavif").expect("libavif not found (install libavif)");
    pkg_config::probe_library("libwebp").expect("libwebp not found (install libwebp)");

    let mut builder = bindgen::Builder::default()
        .header_contents("avif_wrapper.h", "#include <avif/avif.h>\n")
        .allowlist_function(
            "avif(ImageCreate|ImageDestroy|RGBImageSetDefaults|ImageRGBToYUV|EncoderCreate|EncoderDestroy|EncoderWrite|RWDataFree|ResultToString)",
        )
        .allowlist_type("avif.*")
        .allowlist_var("AVIF_.*")
        .prepend_enum_name(false)
        .layout_tests(false)
        .derive_default(true);
    for p in &avif.include_paths {
        builder = builder.clang_arg(format!("-I{}", p.display()));
    }
    for (k, v) in &avif.defines {
        builder = builder.clang_arg(match v {
            Some(v) => format!("-D{k}={v}"),
            None => format!("-D{k}"),
        });
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    builder
        .generate()
        .expect("generating libavif bindings")
        .write_to_file(out.join("avif.rs"))
        .expect("writing libavif bindings");
}
