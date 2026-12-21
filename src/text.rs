//! Single-line text rendering with ab_glyph, font picked through fontconfig.
//!
//! Glyphs are rasterised once per (glyph, size, quarter-pixel offset) and cached, so labels
//! that change every frame (selection size, magnifier readout) cost a few blits.
//! Positions are laid out from the start of the string and split into a whole-pixel part
//! and a quantised fraction, which makes the output independent of which part of the
//! surface is being repainted (damage tracking needs pixel-identical results).

use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::process::Command;
use std::sync::Arc;

use ab_glyph::{Font, FontVec, GlyphId, PxScale, ScaleFont, VariableFont, point};
use anyhow::{Context, Result};
use tiny_skia::PixmapMut;

use crate::theme::Color;

/// Sub-pixel positions per pixel.
const SUBPIXEL: f32 = 4.0;

struct Raster {
    left: i32,
    top: i32,
    w: usize,
    h: usize,
    coverage: Vec<u8>,
}

type Key = (GlyphId, u32, u8, u8);

pub struct Text {
    font: FontVec,
    family: String,
    cache: RefCell<HashMap<Key, Option<Arc<Raster>>>>,
    /// Text widths are asked for several times per frame (layout, bounds, painting);
    /// kerning lookups make that the slow part for the long hint line.
    widths: RefCell<HashMap<(String, u32), (f32, f32, f32)>>,
    /// Bold face of the same family, loaded on first use (`None`: there is none).
    bold: OnceCell<Option<Box<Text>>>,
}

/// Fallbacks for when `fc-match` is unavailable.
const FALLBACK_FONTS: &[&str] = &[
    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
];

/// Font file fontconfig picks for a pattern.
fn fc_match(pattern: &str) -> Option<String> {
    Command::new("fc-match")
        .args(["-f", "%{file}", pattern])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .filter(|p| !p.is_empty())
}

/// Whether a (static) font file is a bold face.
fn fc_style_is_bold(path: &str) -> bool {
    Command::new("fc-query")
        .args(["-f", "%{weight}\\n", path])
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).lines().next()?.trim().parse::<f32>().ok())
        // fontconfig weights: 80 regular, 200 bold.
        .is_some_and(|w| w >= 180.0)
}

/// Whole pixel and quantised fraction (0..SUBPIXEL) of a coordinate.
fn split(v: f32) -> (i32, u8) {
    let base = v.floor();
    let q = ((v - base) * SUBPIXEL).round();
    if q >= SUBPIXEL { (base as i32 + 1, 0) } else { (base as i32, q as u8) }
}

impl Text {
    pub fn load(family: &str) -> Result<Text> {
        let candidates = fc_match(family).into_iter().chain(FALLBACK_FONTS.iter().map(|s| s.to_string()));
        for path in candidates {
            if let Some(t) = Text::open(&path, family, None) {
                return Ok(t);
            }
        }
        None.context(format!("no usable font for `{family}`"))
    }

    fn open(path: &str, family: &str, weight: Option<f32>) -> Option<Text> {
        let mut font = FontVec::try_from_vec(std::fs::read(path).ok()?).ok()?;
        if let Some(w) = weight {
            // A variable font (one file for all weights): set its weight axis.
            if !font.variations().iter().any(|a| &a.tag == b"wght") || !font.set_variation(b"wght", w) {
                return None;
            }
        }
        Some(Text {
            font,
            family: family.into(),
            cache: RefCell::default(),
            widths: RefCell::default(),
            bold: OnceCell::new(),
        })
    }

    /// The bold face of this family, or this one if the family has no bold.
    pub fn bold(&self) -> &Text {
        let bold = self.bold.get_or_init(|| {
            let path = fc_match(&format!("{}:weight=bold", self.family))?;
            // A separate bold file, or the variable font at weight 700.
            Text::open(&path, &self.family, None)
                .filter(|t| t.font.variations().is_empty() && fc_style_is_bold(&path))
                .or_else(|| Text::open(&path, &self.family, Some(700.0)))
                .map(Box::new)
        });
        bold.as_deref().unwrap_or(self)
    }

    pub fn family(&self) -> &str {
        &self.family
    }

    /// (width, ascent, descent) of `text` at `size` px.
    pub fn measure(&self, text: &str, size: f32) -> (f32, f32, f32) {
        let key = (text.to_string(), size.to_bits());
        if let Some(m) = self.widths.borrow().get(&key) {
            return *m;
        }
        let m = self.measure_uncached(text, size);
        let mut widths = self.widths.borrow_mut();
        if widths.len() > 4096 {
            widths.clear(); // magnifier readouts are endless; keep it bounded
        }
        widths.insert(key, m);
        m
    }

    fn measure_uncached(&self, text: &str, size: f32) -> (f32, f32, f32) {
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

    fn raster(&self, id: GlyphId, size: f32, qx: u8, qy: u8) -> Option<Arc<Raster>> {
        let key = (id, size.to_bits(), qx, qy);
        if let Some(r) = self.cache.borrow().get(&key) {
            return r.clone();
        }
        let glyph = id.with_scale_and_position(PxScale::from(size), point(qx as f32 / SUBPIXEL, qy as f32 / SUBPIXEL));
        let raster = self.font.outline_glyph(glyph).map(|outline| {
            let b = outline.px_bounds();
            let (w, h) = (b.width() as usize, b.height() as usize);
            let mut coverage = vec![0u8; w * h];
            outline.draw(|x, y, c| {
                let i = y as usize * w + x as usize;
                if i < coverage.len() {
                    coverage[i] = (c.clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            });
            Arc::new(Raster { left: b.min.x as i32, top: b.min.y as i32, w, h, coverage })
        });
        self.cache.borrow_mut().insert(key, raster.clone());
        raster
    }

    /// Draws with the baseline at (`x`, `y`) in surface coordinates, into a pixmap whose
    /// top-left is at (`ox`, `oy`) of the surface. The pixmap is BGRA-premultiplied.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(&self, pm: &mut PixmapMut, text: &str, x: f32, y: f32, size: f32, color: Color, ox: i32, oy: i32) {
        let sf = self.font.as_scaled(PxScale::from(size));
        let (w, h) = (pm.width() as i32, pm.height() as i32);
        let data = pm.data_mut();
        let (iy, qy) = split(y);
        let alpha = color.a as f32 / 255.0;
        let mut pen = 0.0f32; // relative to `x`, so rounding never depends on the offset
        let mut prev = None;
        for c in text.chars() {
            let id = sf.glyph_id(c);
            if let Some(p) = prev {
                pen += sf.kern(p, id);
            }
            let (ix, qx) = split(x + pen);
            pen += sf.h_advance(id);
            prev = Some(id);
            let Some(g) = self.raster(id, size, qx, qy) else { continue };
            let (gx0, gy0) = (ix + g.left - ox, iy + g.top - oy);
            for row in 0..g.h as i32 {
                let py = gy0 + row;
                if py < 0 || py >= h {
                    continue;
                }
                for col in 0..g.w as i32 {
                    let px = gx0 + col;
                    if px < 0 || px >= w {
                        continue;
                    }
                    let cov = g.coverage[row as usize * g.w + col as usize];
                    if cov == 0 {
                        continue;
                    }
                    let a = cov as f32 / 255.0 * alpha;
                    let i = ((py * w + px) * 4) as usize;
                    // src-over, premultiplied, BGRA order.
                    for (k, ch) in [color.b, color.g, color.r].into_iter().enumerate() {
                        data[i + k] = (ch as f32 * a + data[i + k] as f32 * (1.0 - a)).round() as u8;
                    }
                    data[i + 3] = (255.0 * a + data[i + 3] as f32 * (1.0 - a)).round() as u8;
                }
            }
        }
    }
}
