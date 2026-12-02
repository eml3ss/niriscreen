//! Output formats: PNG (pure Rust), JPEG XL (libjxl), AVIF (libavif), WebP (libwebp).
//!
//! Quality is one 1–100 knob for every lossy format; 100 asks for true lossless where the
//! format has it, which suits screenshots (text stays crisp).

use std::ffi::{CStr, c_int, c_void};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::capture::Image;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    #[default]
    Png,
    Jxl,
    Avif,
    Webp,
}

impl Format {
    pub const ALL: [Format; 4] = [Format::Png, Format::Jxl, Format::Avif, Format::Webp];

    pub fn ext(self) -> &'static str {
        match self {
            Format::Png => "png",
            Format::Jxl => "jxl",
            Format::Avif => "avif",
            Format::Webp => "webp",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Format::Png => "PNG",
            Format::Jxl => "JPEG XL",
            Format::Avif => "AVIF",
            Format::Webp => "WebP",
        }
    }

    /// Whether `quality` means anything for this format.
    pub fn has_quality(self) -> bool {
        self != Format::Png
    }
}

/// File extensions a filename pattern may already end with (stripped before adding ours).
pub const KNOWN_EXTS: &[&str] = &["png", "jxl", "avif", "webp", "jpg", "jpeg"];

pub fn encode(img: &Image, format: Format, quality: u8) -> Result<Vec<u8>> {
    let q = quality.clamp(1, 100);
    match format {
        Format::Png => img.encode_png(),
        Format::Jxl => jxl(img, q),
        Format::Avif => avif(img, q),
        Format::Webp => webp(img, q),
    }
}

fn rgb(img: &Image) -> Vec<u8> {
    let mut out = Vec::with_capacity((img.width * img.height * 3) as usize);
    for px in img.data.chunks_exact(4) {
        out.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    out
}

fn jxl(img: &Image, q: u8) -> Result<Vec<u8>> {
    use jpegxl_rs::encode::EncoderSpeed;
    use jpegxl_rs::{ThreadsRunner, encoder_builder};

    let runner = ThreadsRunner::default();
    // Screenshots are opaque: 3 channels, no alpha plane to store.
    let data = rgb(img);
    let mut enc = if q >= 100 {
        encoder_builder().parallel_runner(&runner).speed(EncoderSpeed::Wombat).lossless(true).build()?
    } else {
        encoder_builder().parallel_runner(&runner).speed(EncoderSpeed::Squirrel).jpeg_quality(q as f32).build()?
    };
    Ok(enc.encode::<u8>(&data, img.width, img.height).context("JPEG XL encoding")?)
}

unsafe extern "C" {
    fn WebPEncodeBGRA(bgra: *const u8, w: c_int, h: c_int, stride: c_int, q: f32, out: *mut *mut u8) -> usize;
    fn WebPEncodeLosslessBGRA(bgra: *const u8, w: c_int, h: c_int, stride: c_int, out: *mut *mut u8) -> usize;
    fn WebPFree(ptr: *mut c_void);
}

fn webp(img: &Image, q: u8) -> Result<Vec<u8>> {
    const MAX: u32 = 16383;
    if img.width > MAX || img.height > MAX {
        bail!("WebP is limited to {MAX}×{MAX} px");
    }
    let mut out: *mut u8 = std::ptr::null_mut();
    let (w, h, stride) = (img.width as c_int, img.height as c_int, (img.width * 4) as c_int);
    // SAFETY: `data` holds w*h BGRA pixels with the given stride; libwebp allocates `out`.
    let len = unsafe {
        if q >= 100 {
            WebPEncodeLosslessBGRA(img.data.as_ptr(), w, h, stride, &mut out)
        } else {
            WebPEncodeBGRA(img.data.as_ptr(), w, h, stride, q as f32, &mut out)
        }
    };
    if len == 0 || out.is_null() {
        bail!("WebP encoding failed");
    }
    // SAFETY: libwebp returned `len` valid bytes at `out`, freed with WebPFree.
    let bytes = unsafe { std::slice::from_raw_parts(out, len).to_vec() };
    unsafe { WebPFree(out.cast()) };
    Ok(bytes)
}

#[allow(non_upper_case_globals, non_camel_case_types, non_snake_case, dead_code, unsafe_op_in_unsafe_fn, clippy::all)]
mod avif_sys {
    include!(concat!(env!("OUT_DIR"), "/avif.rs"));
}

fn avif(img: &Image, q: u8) -> Result<Vec<u8>> {
    use avif_sys::*;

    fn check(r: avifResult, what: &str) -> Result<()> {
        if r == AVIF_RESULT_OK {
            return Ok(());
        }
        // SAFETY: avifResultToString returns a static NUL-terminated string.
        let msg = unsafe { CStr::from_ptr(avifResultToString(r)) }.to_string_lossy();
        bail!("AVIF {what}: {msg}")
    }

    let lossless = q >= 100;
    // SAFETY: plain libavif C API use; every object created here is destroyed below,
    // and `rgb.pixels` borrows `img.data`, which outlives the conversion call.
    unsafe {
        let image = avifImageCreate(img.width, img.height, 8, AVIF_PIXEL_FORMAT_YUV444 as _);
        if image.is_null() {
            bail!("AVIF: out of memory");
        }
        (*image).yuvRange = AVIF_RANGE_FULL as _;
        if lossless {
            // Lossless needs RGB stored as-is (identity matrix) at full chroma.
            (*image).matrixCoefficients = AVIF_MATRIX_COEFFICIENTS_IDENTITY as _;
        }
        let mut rgb: avifRGBImage = std::mem::zeroed();
        avifRGBImageSetDefaults(&mut rgb, image);
        rgb.format = AVIF_RGB_FORMAT_BGRA as _;
        rgb.depth = 8;
        rgb.pixels = img.data.as_ptr() as *mut u8;
        rgb.rowBytes = img.width * 4;
        let res = avifImageRGBToYUV(image, &rgb);
        if let Err(e) = check(res, "RGB→YUV") {
            avifImageDestroy(image);
            return Err(e);
        }

        let enc = avifEncoderCreate();
        if enc.is_null() {
            avifImageDestroy(image);
            bail!("AVIF: no encoder (libavif built without an AV1 encoder?)");
        }
        (*enc).quality = q as c_int;
        (*enc).qualityAlpha = 100;
        (*enc).speed = 8;
        (*enc).maxThreads = std::thread::available_parallelism().map(|n| n.get() as c_int).unwrap_or(4);

        let mut out: avifRWData = std::mem::zeroed();
        let res = avifEncoderWrite(enc, image, &mut out);
        let result = check(res, "encoding").map(|_| std::slice::from_raw_parts(out.data, out.size).to_vec());
        avifRWDataFree(&mut out);
        avifEncoderDestroy(enc);
        avifImageDestroy(image);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Image {
        let mut img = Image::new(64, 48);
        for (i, px) in img.data.chunks_exact_mut(4).enumerate() {
            let (x, y) = (i % 64, i / 64);
            px.copy_from_slice(&[(x * 4) as u8, (y * 5) as u8, ((x + y) * 2) as u8, 255]);
        }
        img
    }

    #[test]
    fn all_formats_encode() {
        let img = sample();
        let magic: [(Format, &[u8], usize); 4] = [
            (Format::Png, b"\x89PNG", 0),
            (Format::Jxl, b"\xff\x0a", 0),
            (Format::Avif, b"ftypavif", 4),
            (Format::Webp, b"WEBP", 8),
        ];
        for (f, m, off) in magic {
            for q in [80, 100] {
                let bytes = encode(&img, f, q).unwrap_or_else(|e| panic!("{f:?} q{q}: {e:#}"));
                assert_eq!(&bytes[off..off + m.len()], m, "{f:?} q{q} magic");
            }
        }
    }
}
