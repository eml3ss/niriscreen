//! Annotations (ShareX-style editing): shapes, text, step numbers, blur and pixelate.
//!
//! Annotations are vector data in the overlay's coordinates. The same painter draws them
//! live on the overlay (logical pixels, damage-tracked regions) and into the final capture
//! (physical pixels, `scale` > 1 on HiDPI), so what you see is what gets saved.
//!
//! Blur and pixelate sample the original screenshot, not what was drawn before them, so a
//! patch looks the same however the screen is repainted.

use std::cell::RefCell;
use std::rc::Rc;

use tiny_skia::{FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, PixmapMut, Rect as SkRect, Stroke, Transform};

use crate::capture::Image;
use crate::geometry::Rect;
use crate::text::Text;
use crate::theme::Color;
use crate::tr;

pub type P = (f64, f64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tool {
    Rect,
    Ellipse,
    Arrow,
    Line,
    Pen,
    Marker,
    Text,
    Step,
    Blur,
    Pixelate,
}

impl Tool {
    pub const ALL: [Tool; 10] = [
        Tool::Rect,
        Tool::Ellipse,
        Tool::Arrow,
        Tool::Line,
        Tool::Pen,
        Tool::Marker,
        Tool::Text,
        Tool::Step,
        Tool::Blur,
        Tool::Pixelate,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Tool::Rect => tr!("Прямоугольник", "Rectangle"),
            Tool::Ellipse => tr!("Эллипс", "Ellipse"),
            Tool::Arrow => tr!("Стрелка", "Arrow"),
            Tool::Line => tr!("Линия", "Line"),
            Tool::Pen => tr!("Карандаш", "Pen"),
            Tool::Marker => tr!("Маркер", "Highlighter"),
            Tool::Text => tr!("Текст", "Text"),
            Tool::Step => tr!("Нумерация", "Step number"),
            Tool::Blur => tr!("Размытие", "Blur"),
            Tool::Pixelate => tr!("Пикселизация", "Pixelate"),
        }
    }

    /// Shortcut letter (matched by physical key, so it works in any layout).
    pub fn key(self) -> char {
        match self {
            Tool::Rect => 'r',
            Tool::Ellipse => 'e',
            Tool::Arrow => 'a',
            Tool::Line => 'l',
            Tool::Pen => 'p',
            Tool::Marker => 'h',
            Tool::Text => 't',
            Tool::Step => 'n',
            Tool::Blur => 'b',
            Tool::Pixelate => 'x',
        }
    }

    /// Default size: stroke width, font size, step radius, blur radius or block size.
    pub fn default_size(self) -> f32 {
        match self {
            Tool::Marker => 16.0,
            Tool::Text => 22.0,
            Tool::Step => 14.0,
            Tool::Blur => 10.0,
            Tool::Pixelate => 12.0,
            _ => 3.0,
        }
    }

    pub fn uses_color(self) -> bool {
        !matches!(self, Tool::Blur | Tool::Pixelate)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Shape {
    Rect { a: P, b: P },
    Ellipse { a: P, b: P },
    Arrow { a: P, b: P },
    Line { a: P, b: P },
    Pen { pts: Vec<P> },
    Marker { pts: Vec<P> },
    /// `at` is the top-left of the text box.
    Text { at: P, text: String },
    Step { at: P, n: u32 },
    Blur { a: P, b: P },
    Pixelate { a: P, b: P },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Annotation {
    pub shape: Shape,
    pub color: Color,
    /// See [`Tool::default_size`].
    pub size: f32,
}

impl Annotation {
    /// A new annotation of `tool` started at `p`.
    pub fn start(tool: Tool, p: P, color: Color, size: f32) -> Annotation {
        let shape = match tool {
            Tool::Rect => Shape::Rect { a: p, b: p },
            Tool::Ellipse => Shape::Ellipse { a: p, b: p },
            Tool::Arrow => Shape::Arrow { a: p, b: p },
            Tool::Line => Shape::Line { a: p, b: p },
            Tool::Pen => Shape::Pen { pts: vec![p] },
            Tool::Marker => Shape::Marker { pts: vec![p] },
            Tool::Text => Shape::Text { at: p, text: String::new() },
            Tool::Step => Shape::Step { at: p, n: 1 },
            Tool::Blur => Shape::Blur { a: p, b: p },
            Tool::Pixelate => Shape::Pixelate { a: p, b: p },
        };
        Annotation { shape, color, size }
    }

    /// Continues a drag to `p`.
    pub fn drag_to(&mut self, p: P) {
        match &mut self.shape {
            Shape::Rect { b, .. }
            | Shape::Ellipse { b, .. }
            | Shape::Arrow { b, .. }
            | Shape::Line { b, .. }
            | Shape::Blur { b, .. }
            | Shape::Pixelate { b, .. } => *b = p,
            Shape::Pen { pts } | Shape::Marker { pts } => {
                if pts.last().is_none_or(|l| (l.0 - p.0).hypot(l.1 - p.1) >= 1.5) {
                    pts.push(p);
                }
            }
            Shape::Text { .. } | Shape::Step { .. } => {}
        }
    }

    /// Worth keeping after the drag ended (a stray click makes no shape).
    pub fn is_meaningful(&self) -> bool {
        let span = |a: &P, b: &P| (a.0 - b.0).abs().max((a.1 - b.1).abs());
        match &self.shape {
            Shape::Rect { a, b } | Shape::Ellipse { a, b } | Shape::Blur { a, b } | Shape::Pixelate { a, b } => {
                (a.0 - b.0).abs() >= 3.0 && (a.1 - b.1).abs() >= 3.0
            }
            Shape::Arrow { a, b } | Shape::Line { a, b } => span(a, b) >= 3.0,
            Shape::Pen { .. } | Shape::Marker { .. } | Shape::Step { .. } => true,
            Shape::Text { text, .. } => !text.trim().is_empty(),
        }
    }

    pub fn translated(&self, dx: f64, dy: f64) -> Annotation {
        let m = |p: &P| (p.0 + dx, p.1 + dy);
        let shape = match &self.shape {
            Shape::Rect { a, b } => Shape::Rect { a: m(a), b: m(b) },
            Shape::Ellipse { a, b } => Shape::Ellipse { a: m(a), b: m(b) },
            Shape::Arrow { a, b } => Shape::Arrow { a: m(a), b: m(b) },
            Shape::Line { a, b } => Shape::Line { a: m(a), b: m(b) },
            Shape::Pen { pts } => Shape::Pen { pts: pts.iter().map(m).collect() },
            Shape::Marker { pts } => Shape::Marker { pts: pts.iter().map(m).collect() },
            Shape::Text { at, text } => Shape::Text { at: m(at), text: text.clone() },
            Shape::Step { at, n } => Shape::Step { at: m(at), n: *n },
            Shape::Blur { a, b } => Shape::Blur { a: m(a), b: m(b) },
            Shape::Pixelate { a, b } => Shape::Pixelate { a: m(a), b: m(b) },
        };
        Annotation { shape, ..self.clone() }
    }

    /// Area the annotation can touch, anti-aliasing and arrowheads included.
    pub fn bounds(&self, text: &Text) -> Rect {
        let s = self.size as f64;
        let around = |pts: &[P], pad: f64| {
            let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
            for p in pts {
                x0 = x0.min(p.0);
                y0 = y0.min(p.1);
                x1 = x1.max(p.0);
                y1 = y1.max(p.1);
            }
            Rect::new(x0 - pad, y0 - pad, x1 - x0 + 2.0 * pad, y1 - y0 + 2.0 * pad)
        };
        match &self.shape {
            Shape::Rect { a, b } | Shape::Ellipse { a, b } | Shape::Line { a, b } => around(&[*a, *b], s / 2.0 + 2.0),
            Shape::Arrow { a, b } => around(&[*a, *b], arrow_head(s as f32) as f64 + s / 2.0 + 2.0),
            Shape::Pen { pts } | Shape::Marker { pts } => around(pts, s / 2.0 + 2.0),
            Shape::Text { at, text: t } => {
                let (w, asc, desc) = text.measure(if t.is_empty() { " " } else { t }, self.size);
                Rect::new(at.0 - 2.0, at.1 - 2.0, w as f64 + 6.0, (asc + desc) as f64 + 4.0)
            }
            Shape::Step { at, .. } => around(&[*at], s + 2.0),
            Shape::Blur { a, b } | Shape::Pixelate { a, b } => around(&[*a, *b], 1.0),
        }
    }
}

fn arrow_head(width: f32) -> f32 {
    (width * 4.0).max(12.0)
}

/// Turns a stroke into a fill path in target coordinates (`path` is in full-picture
/// pixels, `ox`/`oy` the target's offset).
///
/// The stroker's floating-point output depends on how far from the origin a curve lies,
/// so a circle stroked at x = 900 and at x = 12 differs in its last bits, and partial
/// repaints would not match full ones. Stroking around a whole-pixel anchor of the shape
/// itself, then shifting by exact integers, makes the result independent of the target.
pub fn stroke_at(path: Path, stroke: &Stroke, ox: i32, oy: i32) -> Option<Path> {
    let b = path.bounds();
    let (ax, ay) = (b.left().floor(), b.top().floor());
    let mut local = path.transform(Transform::from_translate(-ax, -ay))?;
    // Path::stroke ignores dashing (only the pixmap's stroke_path applies it).
    if let Some(dash) = &stroke.dash {
        local = local.dash(dash, 1.0)?;
    }
    let filled = local.stroke(stroke, 1.0)?;
    filled.transform(Transform::from_translate(ax - ox as f32, ay - oy as f32))
}

/// BGRA pixmaps take colours with red and blue swapped.
pub fn bgra(c: Color) -> tiny_skia::Color {
    tiny_skia::Color::from_rgba8(c.b, c.g, c.r, c.a)
}

fn paint_of(c: Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(bgra(c));
    p.anti_alias = true;
    p
}

/// Where annotations land: a BGRA pixmap whose pixel (0, 0) is pixel (`ox`, `oy`) of the
/// full picture, with `scale` pixels per annotation unit.
pub struct Canvas<'a, 'b> {
    pub pm: &'b mut PixmapMut<'a>,
    pub scale: f32,
    pub ox: i32,
    pub oy: i32,
}

impl Canvas<'_, '_> {
    /// Annotation units → canvas pixels. Shapes are built in annotation units and mapped
    /// as a whole, then drawn untransformed (see render.rs on why).
    fn map(&self) -> Transform {
        Transform::from_row(self.scale, 0.0, 0.0, self.scale, -self.ox as f32, -self.oy as f32)
    }

    fn fill(&mut self, p: Option<Path>, paint: &Paint) {
        if let Some(p) = p.and_then(|p| p.transform(self.map())) {
            self.pm.fill_path(&p, paint, FillRule::Winding, Transform::identity(), None);
        }
    }

    fn stroke(&mut self, p: Option<Path>, paint: &Paint, width: f32) {
        let stroke = Stroke { width: width * self.scale, line_cap: LineCap::Round, line_join: LineJoin::Round, ..Default::default() };
        self.stroke_with(p, paint, &stroke);
    }

    fn stroke_with(&mut self, p: Option<Path>, paint: &Paint, stroke: &Stroke) {
        let scaled = p.and_then(|p| p.transform(Transform::from_scale(self.scale, self.scale)));
        if let Some(f) = scaled.and_then(|p| stroke_at(p, stroke, self.ox, self.oy)) {
            self.pm.fill_path(&f, paint, FillRule::Winding, Transform::identity(), None);
        }
    }
}

/// Blurred / pixelated patches, keyed by what they were computed from.
#[derive(Default)]
pub struct FxCache {
    entries: RefCell<Vec<(FxKey, Rc<Patch>)>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FxKey {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    strength: i32,
    pixelate: bool,
}

/// BGRA pixels of a patch at (`key.x`, `key.y`) of the source.
struct Patch {
    data: Vec<u8>,
}

impl FxCache {
    fn get(&self, key: FxKey, make: impl FnOnce() -> Patch) -> Rc<Patch> {
        if let Some((_, p)) = self.entries.borrow().iter().find(|(k, _)| *k == key) {
            return p.clone();
        }
        let p = Rc::new(make());
        let mut e = self.entries.borrow_mut();
        if e.len() >= 24 {
            e.remove(0);
        }
        e.push((key, p.clone()));
        p
    }
}

/// Draws one annotation. `source` is the untouched picture (same pixel grid as the
/// canvas's full picture) that blur and pixelate read from.
pub fn paint(a: &Annotation, cv: &mut Canvas, text: &Text, source: &Pixmap, fx: &FxCache) {
    let c = paint_of(a.color);
    let s = a.size;
    match &a.shape {
        Shape::Rect { a: p, b } => {
            let r = SkRect::from_ltrb(p.0.min(b.0) as f32, p.1.min(b.1) as f32, p.0.max(b.0) as f32, p.1.max(b.1) as f32);
            cv.stroke(r.map(PathBuilder::from_rect), &c, s);
        }
        Shape::Ellipse { a: p, b } => {
            let r = SkRect::from_ltrb(p.0.min(b.0) as f32, p.1.min(b.1) as f32, p.0.max(b.0) as f32, p.1.max(b.1) as f32);
            cv.stroke(r.and_then(PathBuilder::from_oval), &c, s);
        }
        Shape::Line { a: p, b } => cv.stroke(line(*p, *b), &c, s),
        Shape::Arrow { a: p, b } => {
            let (dx, dy) = ((b.0 - p.0) as f32, (b.1 - p.1) as f32);
            let len = dx.hypot(dy).max(0.001);
            let (ux, uy) = (dx / len, dy / len);
            let head = arrow_head(s).min(len);
            // Shaft stops inside the head so its round cap never pokes out of the tip.
            let shaft_end = (b.0 as f32 - ux * head * 0.7, b.1 as f32 - uy * head * 0.7);
            cv.stroke(line(*p, (shaft_end.0 as f64, shaft_end.1 as f64)), &c, s);
            let base = (b.0 as f32 - ux * head, b.1 as f32 - uy * head);
            let half = head * 0.55;
            let mut pb = PathBuilder::new();
            pb.move_to(b.0 as f32, b.1 as f32);
            pb.line_to(base.0 - uy * half, base.1 + ux * half);
            pb.line_to(base.0 + uy * half, base.1 - ux * half);
            pb.close();
            cv.fill(pb.finish(), &c);
        }
        Shape::Pen { pts } => cv.stroke(polyline(pts), &c, s),
        Shape::Marker { pts } => {
            let mut m = paint_of(Color { a: (a.color.a as f32 * 0.4) as u8, ..a.color });
            m.anti_alias = true;
            let stroke = Stroke { width: s * cv.scale, line_cap: LineCap::Square, line_join: LineJoin::Round, ..Default::default() };
            cv.stroke_with(polyline(pts), &m, &stroke);
        }
        Shape::Text { at, text: t } => {
            let (_, asc, _) = text.measure("Ag", s);
            let x = at.0 as f32 * cv.scale;
            let y = (at.1 as f32 + asc) * cv.scale;
            text.draw(cv.pm, t, x, y, s * cv.scale, a.color, cv.ox, cv.oy);
        }
        Shape::Step { at, n } => {
            let mut pb = PathBuilder::new();
            pb.push_circle(at.0 as f32, at.1 as f32, s);
            cv.fill(pb.finish(), &c);
            let label = n.to_string();
            let size = s * 1.15;
            let (w, asc, desc) = text.measure(&label, size);
            let ink = if luminance(a.color) > 0.6 { Color::rgb(0, 0, 0) } else { Color::rgb(255, 255, 255) };
            let x = (at.0 as f32 - w / 2.0) * cv.scale;
            let y = (at.1 as f32 + (asc - desc) / 2.0) * cv.scale;
            text.draw(cv.pm, &label, x, y, size * cv.scale, ink, cv.ox, cv.oy);
        }
        Shape::Blur { a: p, b } | Shape::Pixelate { a: p, b } => {
            let pixelate = matches!(a.shape, Shape::Pixelate { .. });
            let sc = cv.scale as f64;
            let x0 = (p.0.min(b.0) * sc).round() as i32;
            let y0 = (p.1.min(b.1) * sc).round() as i32;
            let x1 = (p.0.max(b.0) * sc).round() as i32;
            let y1 = (p.1.max(b.1) * sc).round() as i32;
            let (x0, y0) = (x0.clamp(0, source.width() as i32), y0.clamp(0, source.height() as i32));
            let (x1, y1) = (x1.clamp(0, source.width() as i32), y1.clamp(0, source.height() as i32));
            if x1 <= x0 || y1 <= y0 {
                return;
            }
            let strength = ((s * cv.scale).round() as i32).max(2);
            let key = FxKey { x: x0, y: y0, w: x1 - x0, h: y1 - y0, strength, pixelate };
            let patch = fx.get(key, || effect(source, key));
            blit_patch(cv.pm, &patch, key, cv.ox, cv.oy);
        }
    }
}

fn line(a: P, b: P) -> Option<Path> {
    let mut pb = PathBuilder::new();
    pb.move_to(a.0 as f32, a.1 as f32);
    pb.line_to(b.0 as f32, b.1 as f32);
    pb.finish()
}

/// Smooth polyline through the points (quadratic curves via midpoints).
fn polyline(pts: &[P]) -> Option<Path> {
    let f = |p: &P| (p.0 as f32, p.1 as f32);
    let mut pb = PathBuilder::new();
    match pts {
        [] => return None,
        [p] => {
            // A single click: a dot.
            let (x, y) = f(p);
            pb.move_to(x, y);
            pb.line_to(x + 0.01, y);
        }
        _ => {
            let (x, y) = f(&pts[0]);
            pb.move_to(x, y);
            for w in pts.windows(2).skip(1) {
                let (cx, cy) = f(&w[0]);
                let (nx, ny) = f(&w[1]);
                pb.quad_to(cx, cy, (cx + nx) / 2.0, (cy + ny) / 2.0);
            }
            let (x, y) = f(pts.last().unwrap());
            pb.line_to(x, y);
        }
    }
    pb.finish()
}

fn luminance(c: Color) -> f32 {
    (0.2126 * c.r as f32 + 0.7152 * c.g as f32 + 0.0722 * c.b as f32) / 255.0
}

/// Blur (three box passes ≈ Gaussian) or pixelate a source rectangle. Only pixels inside
/// the rectangle are read, so the result does not depend on its surroundings.
fn effect(src: &Pixmap, k: FxKey) -> Patch {
    let (w, h) = (k.w as usize, k.h as usize);
    let sw = src.width() as usize;
    let mut data = vec![0u8; w * h * 4];
    for row in 0..h {
        let s0 = ((k.y as usize + row) * sw + k.x as usize) * 4;
        data[row * w * 4..(row + 1) * w * 4].copy_from_slice(&src.data()[s0..s0 + w * 4]);
    }
    if k.pixelate {
        let b = k.strength as usize;
        for by in (0..h).step_by(b) {
            for bx in (0..w).step_by(b) {
                let (bw, bh) = (b.min(w - bx), b.min(h - by));
                let mut sum = [0u32; 4];
                for y in by..by + bh {
                    for x in bx..bx + bw {
                        let i = (y * w + x) * 4;
                        for c in 0..4 {
                            sum[c] += data[i + c] as u32;
                        }
                    }
                }
                let n = (bw * bh) as u32;
                let avg = sum.map(|v| (v / n) as u8);
                for y in by..by + bh {
                    for x in bx..bx + bw {
                        let i = (y * w + x) * 4;
                        data[i..i + 4].copy_from_slice(&avg);
                    }
                }
            }
        }
    } else {
        let r = (k.strength as usize / 2).max(1);
        let mut tmp = vec![0u8; data.len()];
        for _ in 0..3 {
            box_pass(&data, &mut tmp, w, h, r, true);
            box_pass(&tmp, &mut data, w, h, r, false);
        }
    }
    Patch { data }
}

/// One box-blur pass along rows (`horizontal`) or columns, edges clamped.
fn box_pass(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: usize, horizontal: bool) {
    let (len, lines) = if horizontal { (w, h) } else { (h, w) };
    let idx = |line: usize, i: usize| if horizontal { (line * w + i) * 4 } else { (i * w + line) * 4 };
    let span = (2 * r + 1) as u32;
    for line in 0..lines {
        let mut sum = [0u32; 4];
        for j in 0..=2 * r {
            let i = idx(line, j.saturating_sub(r).min(len - 1));
            for c in 0..4 {
                sum[c] += src[i + c] as u32;
            }
        }
        for i in 0..len {
            let o = idx(line, i);
            for c in 0..4 {
                dst[o + c] = (sum[c] / span) as u8;
            }
            let out = idx(line, i.saturating_sub(r));
            let inn = idx(line, (i + r + 1).min(len - 1));
            for c in 0..4 {
                sum[c] = sum[c] + src[inn + c] as u32 - src[out + c] as u32;
            }
        }
    }
}

fn blit_patch(pm: &mut PixmapMut, p: &Patch, k: FxKey, ox: i32, oy: i32) {
    let (tw, th) = (pm.width() as i32, pm.height() as i32);
    let x0 = (k.x - ox).max(0);
    let y0 = (k.y - oy).max(0);
    let x1 = (k.x + k.w - ox).min(tw);
    let y1 = (k.y + k.h - oy).min(th);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let n = (x1 - x0) as usize * 4;
    let data = pm.data_mut();
    for y in y0..y1 {
        let s = (((y + oy - k.y) * k.w + (x0 + ox - k.x)) * 4) as usize;
        let d = ((y * tw + x0) * 4) as usize;
        data[d..d + n].copy_from_slice(&p.data[s..s + n]);
    }
}

/// Burns annotations (in overlay coordinates) into the capture of `area`.
pub fn apply(img: &mut Image, annotations: &[Annotation], area: Rect, text: &Text) {
    if annotations.is_empty() || img.width == 0 {
        return;
    }
    let scale = img.width as f32 / area.w.max(1.0) as f32;
    let Some(source) = tiny_skia::IntSize::from_wh(img.width, img.height).and_then(|s| Pixmap::from_vec(img.data.clone(), s))
    else {
        return;
    };
    let fx = FxCache::default();
    let Some(mut pm) = PixmapMut::from_bytes(&mut img.data, img.width, img.height) else { return };
    let mut cv = Canvas { pm: &mut pm, scale, ox: 0, oy: 0 };
    for a in annotations {
        paint(&a.translated(-area.x, -area.y), &mut cv, text, &source, &fx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(w: u32, h: u32) -> Image {
        let mut img = Image::new(w, h);
        for (i, px) in img.data.chunks_exact_mut(4).enumerate() {
            let v = if (i % w as usize / 4 + i / w as usize / 4) % 2 == 0 { 0 } else { 255 };
            px.copy_from_slice(&[v, v, v, 255]);
        }
        img
    }

    #[test]
    fn blur_and_pixelate_change_only_their_area() {
        let text = Text::load("sans-serif").unwrap();
        let orig = image(100, 60);
        for tool in [Tool::Blur, Tool::Pixelate] {
            let mut img = orig.clone();
            let mut a = Annotation::start(tool, (20.0, 10.0), Color::rgb(0, 0, 0), tool.default_size());
            a.drag_to((60.0, 40.0));
            apply(&mut img, &[a], Rect::new(0.0, 0.0, 100.0, 60.0), &text);
            assert_eq!(img.pixel(5, 5), orig.pixel(5, 5), "{tool:?}: outside untouched");
            let inside = img.pixel(40, 25).unwrap();
            assert!(inside[0] > 30 && inside[0] < 225, "{tool:?}: checkerboard averaged, got {inside:?}");
        }
    }

    #[test]
    fn shapes_draw_in_capture_coordinates_at_scale() {
        let text = Text::load("sans-serif").unwrap();
        // Capture of area (100,100)-(150,130) at scale 2.
        let mut img = Image::new(100, 60);
        let mut a = Annotation::start(Tool::Rect, (110.0, 110.0), Color::rgb(255, 0, 0), 2.0);
        a.drag_to((140.0, 120.0));
        apply(&mut img, &[a], Rect::new(100.0, 100.0, 50.0, 30.0), &text);
        let edge = img.pixel(20, 30).unwrap(); // x = (110-100)*2, on the left edge
        assert!(edge[2] > 200 && edge[0] < 60, "red stroke at the left edge, got {edge:?}");
        assert_eq!(img.pixel(50, 30).unwrap()[3], 0, "inside stays empty");
    }
}
