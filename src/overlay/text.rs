//! Single-line text rendering with ab_glyph, font picked through fontconfig.

use std::process::Command;

use ab_glyph::{Font, FontVec, PxScale, ScaleFont, point};
use anyhow::{Context, Result};
use tiny_skia::Pixmap;

use crate::theme::Color;

pub struct Text {
    font: FontVec,
    family: String,
}

/// Fallbacks for when `fc-match` is unavailable.
const FALLBACK_FONTS: &[&str] = &[
    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
];

impl Text {
    pub fn load(family: &str) -> Result<Text> {
        let from_fc = Command::new("fc-match")
            .args(["-f", "%{file}", family])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .filter(|p| !p.is_empty());
        let candidates = from_fc.into_iter().chain(FALLBACK_FONTS.iter().map(|s| s.to_string()));
        for path in candidates {
            let Ok(bytes) = std::fs::read(&path) else { continue };
            if let Ok(font) = FontVec::try_from_vec(bytes) {
                return Ok(Text { font, family: family.into() });
            }
        }
        None.context(format!("no usable font for `{family}`"))
    }

    pub fn family(&self) -> &str {
        &self.family
    }

    /// (width, ascent, descent) of `text` at `size` px.
    pub fn measure(&self, text: &str, size: f32) -> (f32, f32, f32) {
        let sf = self.font.as_scaled(PxScale::from(size));
        let mut w = 0.0;
        let mut prev = None;
        for c in text.chars() {
            let id = sf.glyph_id(c);
            if let Some(p) = prev {
                w += sf.kern(p, id);
            }
            w += sf.h_advance(id);
            prev = Some(id);
        }
        (w, sf.ascent(), -sf.descent())
    }

    /// Draws with the baseline at `y`. `pixmap` is BGRA-premultiplied (see render.rs).
    pub fn draw(&self, pm: &mut Pixmap, text: &str, x: f32, y: f32, size: f32, color: Color) {
        let sf = self.font.as_scaled(PxScale::from(size));
        let (w, h) = (pm.width() as i32, pm.height() as i32);
        let data = pm.data_mut();
        let mut pen = x;
        let mut prev = None;
        for c in text.chars() {
            let id = sf.glyph_id(c);
            if let Some(p) = prev {
                pen += sf.kern(p, id);
            }
            let glyph = id.with_scale_and_position(sf.scale(), point(pen, y));
            pen += sf.h_advance(id);
            prev = Some(id);
            let Some(outline) = self.font.outline_glyph(glyph) else { continue };
            let b = outline.px_bounds();
            outline.draw(|gx, gy, cov| {
                let px = b.min.x as i32 + gx as i32;
                let py = b.min.y as i32 + gy as i32;
                if px < 0 || py < 0 || px >= w || py >= h {
                    return;
                }
                let a = cov.clamp(0.0, 1.0) * color.a as f32 / 255.0;
                let i = ((py * w + px) * 4) as usize;
                // src-over, premultiplied, BGRA order.
                for (k, ch) in [color.b, color.g, color.r].into_iter().enumerate() {
                    data[i + k] = (ch as f32 * a + data[i + k] as f32 * (1.0 - a)).round() as u8;
                }
                data[i + 3] = (255.0 * a + data[i + 3] as f32 * (1.0 - a)).round() as u8;
            });
        }
    }
}
