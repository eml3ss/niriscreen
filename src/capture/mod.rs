//! Frozen screen contents.
//!
//! All outputs are grabbed up front (wlr-screencopy), before any overlay is shown, so the
//! overlay draws on a still image and never captures itself.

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

    /// Bicubic resample (for joining outputs with different scales).
    pub fn resized(&self, w: u32, h: u32) -> Image {
        use tiny_skia::{FilterQuality, IntSize, Pixmap, PixmapPaint, Transform};
        let (Some(src), Some(mut dst)) = (
            IntSize::from_wh(self.width, self.height).and_then(|sz| Pixmap::from_vec(self.data.clone(), sz)),
            Pixmap::new(w.max(1), h.max(1)),
        ) else {
            return self.clone();
        };
        let t = Transform::from_scale(w as f32 / self.width as f32, h as f32 / self.height as f32);
        dst.draw_pixmap(0, 0, src.as_ref(), &PixmapPaint { quality: FilterQuality::Bicubic, ..Default::default() }, t, None);
        Image { width: dst.width(), height: dst.height(), data: dst.take() }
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
    pub fn capture_both() -> Result<(Screenshot, Screenshot)> {
        let mut v = screencopy::capture_variants(&[false, true])?;
        let with = v.pop().context("no capture")?;
        Ok((v.pop().context("no capture")?, with))
    }

    pub fn capture(show_cursor: bool) -> Result<Screenshot> {
        screencopy::capture_all(show_cursor)
    }

    pub fn output(&self, name: &str) -> Result<&OutputShot> {
        self.outputs.iter().find(|o| o.name == name).with_context(|| format!("output {name} was not captured"))
    }

    /// Bounding box of all outputs in the global logical layout.
    pub fn bounds(&self) -> Option<Rect> {
        self.outputs.iter().map(|o| o.logical).reduce(|a, b| {
            let x = a.x.min(b.x);
            let y = a.y.min(b.y);
            Rect::new(x, y, (a.x + a.w).max(b.x + b.w) - x, (a.y + a.h).max(b.y + b.h) - y)
        })
    }

    /// All outputs on one canvas, laid out by logical position at the largest scale.
    pub fn stitched(&self) -> Result<Image> {
        self.crop_global(self.bounds().context("no outputs")?)
    }

    /// A rectangle of the global logical layout, which may span several outputs.
    ///
    /// Inside one output this is a plain crop at that output's resolution. Across outputs
    /// the pieces go onto one canvas at the largest scale involved (pieces from lower-scale
    /// outputs are resampled); areas no output covers stay transparent.
    pub fn crop_global(&self, r: Rect) -> Result<Image> {
        let parts: Vec<(&OutputShot, Rect)> =
            self.outputs.iter().filter_map(|o| o.logical.intersect(&r).map(|i| (o, i))).collect();
        let local = |o: &OutputShot, i: Rect| Rect::new(i.x - o.logical.x, i.y - o.logical.y, i.w, i.h);
        match parts.as_slice() {
            [] => anyhow::bail!("the selection is outside every output"),
            [(o, i)] => o.crop_logical(local(o, *i)),
            _ => {
                let scale = parts.iter().map(|(o, _)| o.scale()).fold(1.0, f64::max);
                let mut canvas = Image::new((r.w * scale).round().max(1.0) as u32, (r.h * scale).round().max(1.0) as u32);
                for (o, i) in &parts {
                    let mut piece = o.crop_logical(local(o, *i))?;
                    let (w, h) = ((i.w * scale).round() as u32, (i.h * scale).round() as u32);
                    if (piece.width, piece.height) != (w, h) {
                        piece = piece.resized(w, h);
                    }
                    canvas.blit(&piece, ((i.x - r.x) * scale).round() as i64, ((i.y - r.y) * scale).round() as i64);
                }
                Ok(canvas)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(name: &str, x: f64, w: u32, h: u32, scale: f64, fill: u8) -> OutputShot {
        let mut image = Image::new(w, h);
        for px in image.data.chunks_exact_mut(4) {
            px.copy_from_slice(&[fill, fill, fill, 255]);
        }
        OutputShot { name: name.into(), logical: Rect::new(x, 0.0, w as f64 / scale, h as f64 / scale), image }
    }

    #[test]
    fn crop_spanning_two_outputs() {
        // Side by side like DP-1 | HDMI-A-1, 1920x1080 each.
        let shot = Screenshot { outputs: vec![output("L", 0.0, 1920, 1080, 1.0, 10), output("R", 1920.0, 1920, 1080, 1.0, 200)] };
        let img = shot.crop_global(Rect::new(1800.0, 100.0, 300.0, 50.0)).unwrap();
        assert_eq!((img.width, img.height), (300, 50));
        assert_eq!(img.pixel(119, 10).unwrap()[0], 10, "left part from L");
        assert_eq!(img.pixel(120, 10).unwrap()[0], 200, "right part from R");
        // Inside one output: a plain crop.
        let one = shot.crop_global(Rect::new(2000.0, 0.0, 10.0, 10.0)).unwrap();
        assert_eq!(one.pixel(0, 0).unwrap()[0], 200);
        assert!(shot.crop_global(Rect::new(5000.0, 0.0, 10.0, 10.0)).is_err());
    }

    #[test]
    fn mixed_scales_and_gaps() {
        // Left 192x108 @1, right 256x144 @2 (logical 128x72): a 36 px gap under the right one.
        let shot = Screenshot { outputs: vec![output("L", 0.0, 192, 108, 1.0, 10), output("R", 192.0, 256, 144, 2.0, 200)] };
        let img = shot.crop_global(Rect::new(182.0, 62.0, 20.0, 20.0)).unwrap();
        assert_eq!((img.width, img.height), (40, 40), "largest scale wins");
        assert_eq!(img.pixel(5, 5).unwrap()[0], 10);
        assert_eq!(img.pixel(30, 5).unwrap()[0], 200);
        assert_eq!(img.pixel(30, 35).unwrap()[3], 0, "no output there: transparent");
        let all = shot.stitched().unwrap();
        assert_eq!((all.width, all.height), (2 * 320, 2 * 108));
    }
}
