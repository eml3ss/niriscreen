//! Frozen screen contents.
//!
//! All outputs are grabbed up front (wlr-screencopy), before any overlay is shown, so the
//! overlay draws on a still image like ShareX does and never captures itself.

pub mod screencopy;

use anyhow::{Context, Result};

use crate::geometry::Rect;

/// 8-bit image in **BGRA** byte order (what Wayland's ARGB8888 is in memory), opaque.
/// The overlay blits it straight into shm buffers; PNG encoding swaps to RGBA.
#[derive(Clone)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl Image {
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height, data: vec![0; (width * height * 4) as usize] }
    }

    /// BGRA of one pixel, or None outside the image.
    pub fn pixel(&self, x: i64, y: i64) -> Option<[u8; 4]> {
        if x < 0 || y < 0 || x >= self.width as i64 || y >= self.height as i64 {
            return None;
        }
        let i = ((y as u32 * self.width + x as u32) * 4) as usize;
        Some([self.data[i], self.data[i + 1], self.data[i + 2], self.data[i + 3]])
    }

    /// Copy of a pixel-space rectangle (clamped to the image).
    pub fn crop(&self, r: Rect) -> Result<Image> {
        let r = r.rounded().intersect(&Rect::new(0.0, 0.0, self.width as f64, self.height as f64)).context("empty selection")?;
        let (x, y, w, h) = (r.x as u32, r.y as u32, r.w as u32, r.h as u32);
        let mut out = Image::new(w, h);
        for row in 0..h {
            let src = (((y + row) * self.width + x) * 4) as usize;
            let dst = (row * w * 4) as usize;
            out.data[dst..dst + (w * 4) as usize].copy_from_slice(&self.data[src..src + (w * 4) as usize]);
        }
        Ok(out)
    }

    /// Pastes `src` at (x, y), clipping to bounds.
    pub fn blit(&mut self, src: &Image, x: i64, y: i64) {
        for row in 0..src.height as i64 {
            let ty = y + row;
            if ty < 0 || ty >= self.height as i64 {
                continue;
            }
            let x0 = x.max(0);
            let x1 = (x + src.width as i64).min(self.width as i64);
            if x1 <= x0 {
                continue;
            }
            let n = ((x1 - x0) * 4) as usize;
            let s = ((row * src.width as i64 + (x0 - x)) * 4) as usize;
            let d = ((ty * self.width as i64 + x0) * 4) as usize;
            self.data[d..d + n].copy_from_slice(&src.data[s..s + n]);
        }
    }

    pub fn encode_png(&self) -> Result<Vec<u8>> {
        let mut rgba = self.data.clone();
        for px in rgba.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        let mut out = Vec::new();
        let mut enc = png::Encoder::new(&mut out, self.width, self.height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        enc.write_header()?.write_image_data(&rgba)?;
        Ok(out)
    }
}

/// One captured output.
pub struct OutputShot {
    pub name: String,
    /// Logical geometry in the global layout (from the compositor).
    pub logical: Rect,
    /// Physical pixels. `image.width / logical.w` is the effective scale.
    pub image: Image,
}

impl OutputShot {
    pub fn scale(&self) -> f64 {
        self.image.width as f64 / self.logical.w.max(1.0)
    }

    /// Crops an output-local logical rectangle at full physical resolution.
    pub fn crop_logical(&self, r: Rect) -> Result<Image> {
        self.image.crop(r.scaled(self.scale()))
    }
}

pub struct Screenshot {
    pub outputs: Vec<OutputShot>,
}

impl Screenshot {
    pub fn capture(show_cursor: bool) -> Result<Screenshot> {
        screencopy::capture_all(show_cursor)
    }

    pub fn output(&self, name: &str) -> Result<&OutputShot> {
        self.outputs.iter().find(|o| o.name == name).with_context(|| format!("output {name} was not captured"))
    }

    /// All outputs on one canvas, laid out by logical position at the largest scale.
    pub fn stitched(&self) -> Result<Image> {
        let scale = self.outputs.iter().map(OutputShot::scale).fold(1.0, f64::max);
        let bounds = self
            .outputs
            .iter()
            .map(|o| o.logical)
            .reduce(|a, b| {
                let x = a.x.min(b.x);
                let y = a.y.min(b.y);
                Rect::new(x, y, (a.x + a.w).max(b.x + b.w) - x, (a.y + a.h).max(b.y + b.h) - y)
            })
            .context("no outputs")?;
        let mut canvas = Image::new((bounds.w * scale).ceil() as u32, (bounds.h * scale).ceil() as u32);
        for o in &self.outputs {
            canvas.blit(&o.image, ((o.logical.x - bounds.x) * scale) as i64, ((o.logical.y - bounds.y) * scale) as i64);
        }
        Ok(canvas)
    }
}
