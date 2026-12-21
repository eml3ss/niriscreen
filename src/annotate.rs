//! Annotations: shapes, text, step numbers, blur and pixelate.
//!
//! Annotations are vector data in the overlay's coordinates. The same painter draws them
//! live on the overlay (logical pixels, damage-tracked regions) and into the final capture
//! (physical pixels, `scale` > 1 on HiDPI), so what you see is what gets saved.
//!
//! Blur and pixelate sample the original screenshot, not what was drawn before them, so a
//! patch looks the same however the screen is repainted. Both read a little around their
//! rectangle ([`context_margin`]), like an effect on the whole picture shown through it.
//!
//! They hide what is under them for good: a plain blur or mosaic of text can be undone by
//! blurring every guess the same way and comparing, so the picture is scrambled with
//! secret randomness first ([`scrambled`]).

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
    /// A measured line: end ticks and its length in pixels.
    Ruler,
    Pen,
    Marker,
    Text,
    Step,
    Blur,
    Pixelate,
    /// Smart eraser: a rectangle filled with the colour under the first click.
    Eraser,
    /// Cuts out a rectangle of the picture and moves it.
    Cut,
}

impl Tool {
    pub const ALL: [Tool; 13] = [
        Tool::Rect,
        Tool::Ellipse,
        Tool::Arrow,
        Tool::Line,
        Tool::Ruler,
        Tool::Pen,
        Tool::Marker,
        Tool::Text,
        Tool::Step,
        Tool::Blur,
        Tool::Pixelate,
        Tool::Eraser,
        Tool::Cut,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Tool::Rect => tr!("Прямоугольник", "Rectangle"),
            Tool::Ellipse => tr!("Эллипс", "Ellipse"),
            Tool::Arrow => tr!("Стрелка", "Arrow"),
            Tool::Line => tr!("Линия", "Line"),
            Tool::Ruler => tr!("Линейка", "Ruler"),
            Tool::Pen => tr!("Карандаш", "Pen"),
            Tool::Marker => tr!("Маркер", "Highlighter"),
            Tool::Text => tr!("Текст", "Text"),
            Tool::Step => tr!("Нумерация", "Step number"),
            Tool::Blur => tr!("Размытие", "Blur"),
            Tool::Pixelate => tr!("Пикселизация", "Pixelate"),
            Tool::Eraser => tr!("Умный ластик", "Smart eraser"),
            Tool::Cut => tr!("Вырезать и сдвинуть", "Cut and move"),
        }
    }

    /// Shortcut letter (matched by physical key, so it works in any layout).
    pub fn key(self) -> char {
        match self {
            Tool::Rect => 'r',
            Tool::Ellipse => 'e',
            Tool::Arrow => 'a',
            Tool::Line => 'l',
            Tool::Ruler => 'u',
            Tool::Pen => 'p',
            Tool::Marker => 'h',
            Tool::Text => 't',
            Tool::Step => 'n',
            Tool::Blur => 'b',
            Tool::Pixelate => 'x',
            Tool::Eraser => 'i',
            Tool::Cut => 'g',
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
        !matches!(self, Tool::Blur | Tool::Pixelate | Tool::Eraser | Tool::Cut)
    }

    /// Whether the wheel changes anything (the smart eraser has no size).
    pub fn sized(self) -> bool {
        !matches!(self, Tool::Eraser | Tool::Cut)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Shape {
    Rect { a: P, b: P },
    Ellipse { a: P, b: P },
    Arrow { a: P, b: P },
    Line { a: P, b: P },
    /// `unit`: picture pixels per drawn unit (1, or 1/z as shown zoomed), so the
    /// label always gives the length in the picture's pixels.
    Ruler { a: P, b: P, unit: f64 },
    Pen { pts: Vec<P> },
    Marker { pts: Vec<P> },
    /// `at` is the top-left of the text box.
    Text { at: P, text: String },
    Step { at: P, n: u32 },
    Blur { a: P, b: P },
    Pixelate { a: P, b: P },
    /// Solid rectangle (smart eraser); the annotation's colour is the sampled one.
    Fill { a: P, b: P },
    /// The picture's rectangle `a`–`b` moved by `d`; the hole left behind is filled
    /// with the annotation's colour (sampled under the first click).
    Cut { a: P, b: P, d: P },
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
            Tool::Ruler => Shape::Ruler { a: p, b: p, unit: 1.0 },
            Tool::Pen => Shape::Pen { pts: vec![p] },
            Tool::Marker => Shape::Marker { pts: vec![p] },
            Tool::Text => Shape::Text { at: p, text: String::new() },
            Tool::Step => Shape::Step { at: p, n: 1 },
            Tool::Blur => Shape::Blur { a: p, b: p },
            Tool::Pixelate => Shape::Pixelate { a: p, b: p },
            Tool::Eraser => Shape::Fill { a: p, b: p },
            Tool::Cut => Shape::Cut { a: p, b: p, d: (0.0, 0.0) },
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
            | Shape::Ruler { b, .. }
            | Shape::Blur { b, .. }
            | Shape::Pixelate { b, .. }
            | Shape::Fill { b, .. }
            | Shape::Cut { b, .. } => *b = p,
            Shape::Pen { pts } | Shape::Marker { pts } => {
                if pts.last().is_none_or(|l| (l.0 - p.0).hypot(l.1 - p.1) >= 1.5) {
                    pts.push(p);
                }
            }
            Shape::Text { .. } | Shape::Step { .. } => {}
        }
    }

    /// For freehand strokes: replaces everything after point `anchor` with a straight
    /// segment to `p` (Shift held). Other shapes just follow the drag.
    pub fn straight_to(&mut self, anchor: usize, p: P) {
        match &mut self.shape {
            Shape::Pen { pts } | Shape::Marker { pts } => {
                pts.truncate(anchor + 1);
                pts.push(p);
            }
            _ => self.drag_to(p),
        }
    }

    /// Index of the last point of a freehand stroke.
    pub fn last_point(&self) -> Option<usize> {
        match &self.shape {
            Shape::Pen { pts } | Shape::Marker { pts } => pts.len().checked_sub(1),
            _ => None,
        }
    }

    /// Worth keeping after the drag ended (a stray click makes no shape).
    pub fn is_meaningful(&self) -> bool {
        let span = |a: &P, b: &P| (a.0 - b.0).abs().max((a.1 - b.1).abs());
        match &self.shape {
            Shape::Rect { a, b }
            | Shape::Ellipse { a, b }
            | Shape::Blur { a, b }
            | Shape::Pixelate { a, b }
            | Shape::Fill { a, b }
            | Shape::Cut { a, b, .. } => (a.0 - b.0).abs() >= 3.0 && (a.1 - b.1).abs() >= 3.0,
            Shape::Arrow { a, b } | Shape::Line { a, b } | Shape::Ruler { a, b, .. } => span(a, b) >= 3.0,
            Shape::Pen { .. } | Shape::Marker { .. } | Shape::Step { .. } => true,
            Shape::Text { text, .. } => !text.trim().is_empty(),
        }
    }

    pub fn translated(&self, dx: f64, dy: f64) -> Annotation {
        self.mapped(|p| (p.0 + dx, p.1 + dy))
    }

    /// Scaled by (`sx`, `sy`) around `anchor` (a corner that stays put). Text and step
    /// numbers scale uniformly by `sx` (their size with them); stroke widths stay.
    pub fn scaled(&self, anchor: P, sx: f64, sy: f64) -> Annotation {
        let (sx, sy) = match self.shape {
            Shape::Text { .. } | Shape::Step { .. } => (sx.abs(), sx.abs()),
            _ => (sx, sy),
        };
        let mut out = self.mapped(|p| (anchor.0 + (p.0 - anchor.0) * sx, anchor.1 + (p.1 - anchor.1) * sy));
        if matches!(self.shape, Shape::Text { .. } | Shape::Step { .. }) {
            out.size = (self.size * sx as f32).clamp(4.0, 400.0);
        }
        out
    }

    /// The shape's own box (its points, or the text / circle), without stroke widths:
    /// what resizing stretches.
    pub fn frame(&self, text: &Text) -> Rect {
        let s = self.size as f64;
        match &self.shape {
            Shape::Pen { pts } | Shape::Marker { pts } => {
                let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
                for p in pts {
                    (x0, y0, x1, y1) = (x0.min(p.0), y0.min(p.1), x1.max(p.0), y1.max(p.1));
                }
                Rect::new(x0, y0, x1 - x0, y1 - y0)
            }
            Shape::Text { at, text: t } => {
                let (w, asc, desc) = text.bold().measure(if t.is_empty() { " " } else { t }, self.size);
                Rect::new(at.0, at.1, w as f64, (asc + desc) as f64)
            }
            Shape::Step { at, .. } => Rect::new(at.0 - s, at.1 - s, 2.0 * s, 2.0 * s),
            // The moved piece (what Move grabs and Resize would stretch).
            Shape::Cut { a, b, d } => Rect::from_points((a.0 + d.0, a.1 + d.1), (b.0 + d.0, b.1 + d.1)),
            Shape::Rect { a, b }
            | Shape::Ellipse { a, b }
            | Shape::Arrow { a, b }
            | Shape::Line { a, b }
            | Shape::Ruler { a, b, .. }
            | Shape::Blur { a, b }
            | Shape::Pixelate { a, b }
            | Shape::Fill { a, b } => Rect::from_points(*a, *b),
        }
    }

    /// As shown at zoom `z` with offset (`dx`, `dy`): points and sizes (stroke widths,
    /// text, blur strength) all scale.
    pub fn zoomed(&self, z: f64, dx: f64, dy: f64) -> Annotation {
        let mut out = self.mapped(|p| (p.0 * z + dx, p.1 * z + dy));
        out.size = self.size * z as f32;
        if let Shape::Ruler { unit, .. } = &mut out.shape {
            *unit /= z;
        }
        out
    }

    /// The same annotation with every point passed through `m`.
    fn mapped(&self, m: impl Fn(&P) -> P) -> Annotation {
        let shape = match &self.shape {
            Shape::Rect { a, b } => Shape::Rect { a: m(a), b: m(b) },
            Shape::Ellipse { a, b } => Shape::Ellipse { a: m(a), b: m(b) },
            Shape::Arrow { a, b } => Shape::Arrow { a: m(a), b: m(b) },
            Shape::Line { a, b } => Shape::Line { a: m(a), b: m(b) },
            Shape::Ruler { a, b, unit } => Shape::Ruler { a: m(a), b: m(b), unit: *unit },
            Shape::Pen { pts } => Shape::Pen { pts: pts.iter().map(m).collect() },
            Shape::Marker { pts } => Shape::Marker { pts: pts.iter().map(m).collect() },
            Shape::Text { at, text } => Shape::Text { at: m(at), text: text.clone() },
            Shape::Step { at, n } => Shape::Step { at: m(at), n: *n },
            Shape::Blur { a, b } => Shape::Blur { a: m(a), b: m(b) },
            Shape::Pixelate { a, b } => Shape::Pixelate { a: m(a), b: m(b) },
            Shape::Fill { a, b } => Shape::Fill { a: m(a), b: m(b) },
            Shape::Cut { a, b, d } => {
                // `d` is a displacement: mapped as the step from `a` to `a + d`.
                let (ma, mad) = (m(a), m(&(a.0 + d.0, a.1 + d.1)));
                Shape::Cut { a: ma, b: m(b), d: (mad.0 - ma.0, mad.1 - ma.1) }
            }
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
            Shape::Ruler { a, b, unit } => {
                let ends = around(&[*a, *b], ruler_tick(s as f32) as f64 / 2.0 + s / 2.0 + 2.0);
                let l = ruler_label(*a, *b, *unit, self.size, text);
                let pill = Rect::new(l.x as f64 - 2.0, l.y as f64 - 2.0, l.w as f64 + 4.0, l.h as f64 + 4.0);
                let (x0, y0) = (ends.x.min(pill.x), ends.y.min(pill.y));
                let (x1, y1) = ((ends.x + ends.w).max(pill.x + pill.w), (ends.y + ends.h).max(pill.y + pill.h));
                Rect::new(x0, y0, x1 - x0, y1 - y0)
            }
            Shape::Pen { pts } | Shape::Marker { pts } => around(pts, s / 2.0 + 2.0),
            Shape::Text { at, text: t } => {
                let (w, asc, desc) = text.bold().measure(if t.is_empty() { " " } else { t }, self.size);
                Rect::new(at.0 - 2.0, at.1 - 2.0, w as f64 + 6.0, (asc + desc) as f64 + 4.0)
            }
            Shape::Step { at, .. } => around(&[*at], s + 2.0),
            Shape::Blur { a, b } | Shape::Pixelate { a, b } | Shape::Fill { a, b } => around(&[*a, *b], 1.0),
            Shape::Cut { a, b, d } => around(&[*a, *b, (a.0 + d.0, a.1 + d.1), (b.0 + d.0, b.1 + d.1)], 1.0),
        }
    }

    /// Where a click grabs the shape: its painted area, or for a cut only the moved
    /// piece (clicking the hole starts a new cut).
    pub fn grab_rect(&self, text: &Text) -> Rect {
        match self.shape {
            Shape::Cut { .. } => self.frame(text),
            _ => self.bounds(text),
        }
    }
}

fn arrow_head(width: f32) -> f32 {
    (width * 4.0).max(12.0)
}

/// Length of the ticks across a ruler's ends.
fn ruler_tick(width: f32) -> f32 {
    width * 3.0 + 10.0
}

/// A ruler's length label and its pill (annotation units), centred on the middle.
struct RulerLabel {
    text: String,
    font: f32,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    asc: f32,
}

fn ruler_label(a: P, b: P, unit: f64, width: f32, text: &Text) -> RulerLabel {
    let (dx, dy) = ((b.0 - a.0) * unit, (b.1 - a.1) * unit);
    let len = dx.hypot(dy).round();
    let (ax, ay) = (dx.abs().round(), dy.abs().round());
    // A slanted ruler also gives its horizontal and vertical spans.
    let text_s = if ax >= 1.0 && ay >= 1.0 { format!("{len} px  ({ax} × {ay})") } else { format!("{len} px") };
    // Sizes are drawn units: they follow the stroke width (and the zoom with it).
    let font = width * 1.5 + 10.0;
    let (tw, asc, desc) = text.bold().measure(&text_s, font);
    let (pad_x, pad_y) = (font * 0.45, font * 0.2);
    let (w, h) = (tw + 2.0 * pad_x, asc + desc + 2.0 * pad_y);
    let (cx, cy) = (((a.0 + b.0) / 2.0) as f32, ((a.1 + b.1) / 2.0) as f32);
    RulerLabel { text: text_s, font, x: cx - w / 2.0, y: cy - h / 2.0, w, h, asc: asc + pad_y }
}

/// Rounded rectangle path.
pub fn rounded(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    pb.finish()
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
    /// Where the full picture lies in the whole layout, in its pixels: keeps the
    /// scrambling under blur and pixelate the same on the overlay and in the capture.
    pub origin: (i32, i32),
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
///
/// Blur is computed for the whole source once per strength, so drawing, resizing and
/// moving a blur rectangle only crops from it and softens its edges ([`feathered`]). Pixelate depends on where the rectangle
/// starts (its block grid) and is cheap, so it is computed per rectangle.
#[derive(Default)]
pub struct FxCache {
    entries: RefCell<Vec<(FxKey, Rc<Patch>)>>,
    /// The last dropped patch's memory, for the next: a rectangle being drawn needs a new
    /// patch every frame, and fresh memory costs more than filling it.
    spare: RefCell<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FxKey {
    /// Which source (its pixel buffer's address and size): one cache serves all outputs.
    src: (usize, u32, u32),
    /// Area the patch covers, in source pixels.
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    strength: i32,
    pixelate: bool,
    /// See [`Canvas::origin`].
    origin: (i32, i32),
}

impl FxKey {
    fn new(src: &Pixmap, area: [i32; 4], strength: i32, pixelate: bool, origin: (i32, i32)) -> Self {
        let [x, y, w, h] = area;
        Self { src: (src.data().as_ptr() as usize, src.width(), src.height()), x, y, w, h, strength, pixelate, origin }
    }
}

/// BGRA pixels of the patch's area (`key.x`, `key.y`, `key.w`, `key.h`) of the source,
/// or with `block` > 1 one value per `block`×`block` square of it.
struct Patch {
    data: Vec<u8>,
    block: i32,
    /// The middle of a softened blur is not copied: `data` holds rubbish there.
    middle: Option<Middle>,
}

/// Part `[x0, y0, x1, y1]` (source pixels) of a patch that is the whole source's blur.
struct Middle {
    all: Rc<Patch>,
    width: usize,
    area: [i32; 4],
}

impl FxCache {
    fn get(&self, key: FxKey, make: impl FnOnce() -> Patch) -> Rc<Patch> {
        {
            // Last used last: the whole-source blur outlives the rectangles cut from it.
            let mut e = self.entries.borrow_mut();
            if let Some(i) = e.iter().position(|(k, _)| *k == key) {
                let hit = e.remove(i);
                let p = hit.1.clone();
                e.push(hit);
                return p;
            }
        }
        let p = Rc::new(make());
        let mut e = self.entries.borrow_mut();
        // Whole-source blurs are big: keep a few (outputs × recent strengths).
        if e.len() >= 8 {
            if let Ok(old) = Rc::try_unwrap(e.remove(0).1) {
                self.spare.replace(old.data);
            }
        }
        e.push((key, p.clone()));
        p
    }

    /// The blurred or pixelated `area` (x, y, w, h) of the source.
    fn effect(&self, src: &Pixmap, area: [i32; 4], strength: i32, pixelate: bool, origin: (i32, i32)) -> (FxKey, Rc<Patch>) {
        let key = FxKey::new(src, area, strength, pixelate, origin);
        let patch = self.get(key, || {
            if pixelate {
                return pixelated(src, key);
            }
            let all = FxKey::new(src, [0, 0, src.width() as i32, src.height() as i32], strength, false, origin);
            let all = self.get(all, || blurred(src, all));
            feathered(src, all, key, self.spare.take())
        });
        (key, patch)
    }
}

/// Blur radius in pixels for a blur `strength` (the tool size in pixels). A weaker blur
/// would show the single pieces of the scrambled picture.
fn blur_radius(strength: i32) -> usize {
    strength.max(8) as usize
}

/// Side of the scrambled picture's pieces, for an effect of `strength`.
fn grain(strength: i32) -> i32 {
    (strength / 2).max(4)
}

/// How far, at most, a piece's colour comes from. Far more than a letter is wide, so that
/// only the rough share of each colour around a place is left of what was there.
fn scatter(strength: i32) -> i32 {
    (strength * 3 + 16).max(40)
}

/// How far (in annotation units) blur reads around its rectangle. Burning annotations
/// into a capture needs this much of the picture around it to look like the overlay.
pub fn context_margin(annotations: &[Annotation]) -> f64 {
    annotations
        .iter()
        .filter_map(|a| match a.shape {
            // Three box passes of radius r reach 3 × r; the scrambled picture under them
            // reads `scatter` further. A little extra for rounding.
            Shape::Blur { .. } => {
                let s = a.size.ceil() as i32;
                Some((3 * blur_radius(s) as i32 + scatter(s) + grain(s)) as f64 + 4.0)
            }
            // Its blocks start at its corner: the whole rectangle has to be there.
            Shape::Pixelate { a: p, b } => {
                let s = a.size.ceil() as i32;
                Some((p.0 - b.0).abs().max((p.1 - b.1).abs()).ceil() + (scatter(s) + grain(s)) as f64 + 4.0)
            }
            // A moved piece comes from up to its displacement away.
            Shape::Cut { d, .. } => Some(d.0.abs().max(d.1.abs()).ceil() + 2.0),
            _ => None,
        })
        .fold(0.0, f64::max)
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
        Shape::Ruler { a: p, b, unit } => {
            cv.stroke(line(*p, *b), &c, s);
            // Ticks across both ends.
            let (dx, dy) = ((b.0 - p.0) as f32, (b.1 - p.1) as f32);
            let len = dx.hypot(dy).max(0.001);
            let half = ruler_tick(s) / 2.0;
            let (nx, ny) = ((-dy / len * half) as f64, (dx / len * half) as f64);
            for e in [p, b] {
                cv.stroke(line((e.0 - nx, e.1 - ny), (e.0 + nx, e.1 + ny)), &c, s);
            }
            let l = ruler_label(*p, *b, *unit, s, text);
            cv.fill(rounded(l.x, l.y, l.w, l.h, l.h / 2.0), &c);
            let ink = if luminance(a.color) > 0.6 { Color::rgb(0, 0, 0) } else { Color::rgb(255, 255, 255) };
            let x = (l.x + l.font * 0.45) * cv.scale;
            let y = (l.y + l.asc) * cv.scale;
            text.bold().draw(cv.pm, &l.text, x, y, l.font * cv.scale, ink, cv.ox, cv.oy);
        }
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
            let text = text.bold();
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
            let size = s * STEP_TEXT;
            let text = text.bold();
            let (w, asc, desc) = text.measure(&label, size);
            let ink = if luminance(a.color) > 0.6 { Color::rgb(0, 0, 0) } else { Color::rgb(255, 255, 255) };
            let x = (at.0 as f32 - w / 2.0) * cv.scale;
            let y = (at.1 as f32 + (asc - desc) / 2.0) * cv.scale;
            text.draw(cv.pm, &label, x, y, size * cv.scale, ink, cv.ox, cv.oy);
        }
        Shape::Cut { a: p, b, d } => {
            // Whole canvas pixels: the piece is the picture's own pixels, moved.
            let sc = cv.scale as f64;
            let r = |v: f64| (v * sc).round() as i32;
            let (sw, sh) = (source.width() as i32, source.height() as i32);
            let (x0, y0) = (r(p.0.min(b.0)).clamp(0, sw), r(p.1.min(b.1)).clamp(0, sh));
            let (x1, y1) = (r(p.0.max(b.0)).clamp(0, sw), r(p.1.max(b.1)).clamp(0, sh));
            let (dx, dy) = (r(d.0), r(d.1));
            cut_pixels(cv.pm, cv.ox, cv.oy, source, [x0, y0, x1, y1], [dx, dy], premul(a.color));
        }
        Shape::Fill { a: p, b } => {
            let r = SkRect::from_ltrb(p.0.min(b.0) as f32, p.1.min(b.1) as f32, p.0.max(b.0) as f32, p.1.max(b.1) as f32);
            let mut solid = paint_of(a.color);
            solid.anti_alias = false; // hard edges: it should look like part of the picture
            cv.fill(r.map(PathBuilder::from_rect), &solid);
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
            let (key, patch) = fx.effect(source, [x0, y0, x1 - x0, y1 - y0], strength, pixelate, cv.origin);
            blit_patch(cv.pm, &patch, key, [x0, y0, x1, y1], cv.ox, cv.oy);
        }
    }
}

/// A colour as a premultiplied BGRA pixel.
fn premul(c: Color) -> [u8; 4] {
    let k = |v: u8| ((v as u32 * c.a as u32 + 127) / 255) as u8;
    [k(c.b), k(c.g), k(c.r), c.a]
}

/// Paints a cut at 1:1 (canvas pixels in full-picture coordinates, `ox`/`oy` the
/// target's offset): the hole `r` filled with `hole`, then the picture's pixels of `r`
/// copied row by row to `r` moved by `d`.
fn cut_pixels(pm: &mut PixmapMut, ox: i32, oy: i32, source: &Pixmap, r: [i32; 4], d: [i32; 2], hole: [u8; 4]) {
    let (tw, th) = (pm.width() as i32, pm.height() as i32);
    let sw = source.width() as i32;
    let src = source.data();
    let data = pm.data_mut();
    let [x0, y0, x1, y1] = r;
    let (hx0, hx1) = ((x0 - ox).max(0), (x1 - ox).min(tw));
    if hx0 < hx1 {
        for ty in (y0 - oy).max(0)..(y1 - oy).min(th) {
            for px in data[((ty * tw + hx0) * 4) as usize..((ty * tw + hx1) * 4) as usize].chunks_exact_mut(4) {
                px.copy_from_slice(&hole);
            }
        }
    }
    let (px0, px1) = ((x0 + d[0] - ox).max(0), (x1 + d[0] - ox).min(tw));
    if px0 < px1 {
        let n = ((px1 - px0) * 4) as usize;
        for ty in (y0 + d[1] - oy).max(0)..(y1 + d[1] - oy).min(th) {
            let (sx, sy) = (px0 + ox - d[0], ty + oy - d[1]);
            let s0 = ((sy * sw + sx) * 4) as usize;
            let d0 = ((ty * tw + px0) * 4) as usize;
            data[d0..d0 + n].copy_from_slice(&src[s0..s0 + n]);
        }
    }
}

/// Blur or pixelate of `a` (content coordinates) on a canvas that shows the content
/// zoomed (screen = content × `z` + `t`). The effect comes from the unzoomed `source`,
/// exactly as at 1:1, and every screen pixel takes the patch pixel it covers: the
/// patch stays cached while the view zooms and pans. False for other shapes.
#[allow(clippy::too_many_arguments)]
pub fn paint_fx_zoomed(a: &Annotation, pm: &mut PixmapMut, ox: i32, oy: i32, source: &Pixmap, fx: &FxCache, origin: (i32, i32), z: f64, t: (f64, f64)) -> bool {
    if let Shape::Cut { a: p, b, d } = &a.shape {
        // Content pixels as at 1:1, each screen pixel showing the one it covers.
        let (sw, sh) = (source.width() as i32, source.height() as i32);
        let (x0, y0) = ((p.0.min(b.0).round() as i32).clamp(0, sw), (p.1.min(b.1).round() as i32).clamp(0, sh));
        let (x1, y1) = ((p.0.max(b.0).round() as i32).clamp(0, sw), (p.1.max(b.1).round() as i32).clamp(0, sh));
        let (dx, dy) = (d.0.round() as i32, d.1.round() as i32);
        let hole = premul(a.color);
        let (sw, src) = (source.width() as usize, source.data());
        let (tw, th) = (pm.width() as i32, pm.height() as i32);
        // Content column / row under each target column / row (pixel centres).
        let at = |s: i32, o: i32, t: f64| ((s + o) as f64 + 0.5 - t) / z;
        let cols: Vec<i32> = (0..tw).map(|x| at(x, ox, t.0).floor() as i32).collect();
        // Target columns whose content column lies in [lo, hi): one run, cols ascend.
        let run = |lo: i32, hi: i32| (cols.partition_point(|&c| c < lo), cols.partition_point(|&c| c < hi));
        let (hx0, hx1) = run(x0, x1);
        let (px0, px1) = run(x0 + dx, x1 + dx);
        // Zoomed in, a piece can cover the whole screen: rows go to all cores.
        let stride = tw as usize * 4;
        par_rows(pm.data_mut(), stride, th as usize, |first, band| {
            for (i, line) in band.chunks_exact_mut(stride).enumerate() {
                let cy = at((first + i) as i32, oy, t.1).floor() as i32;
                if (y0..y1).contains(&cy) {
                    for px in line[hx0 * 4..hx1 * 4].chunks_exact_mut(4) {
                        px.copy_from_slice(&hole);
                    }
                }
                let sy = cy - dy;
                if (y0..y1).contains(&sy) {
                    let row = &src[sy as usize * sw * 4..][..sw * 4];
                    for (px, &cx) in line[px0 * 4..px1 * 4].chunks_exact_mut(4).zip(&cols[px0..px1]) {
                        px.copy_from_slice(&row[(cx - dx) as usize * 4..][..4]);
                    }
                }
            }
        });
        return true;
    }
    let (Shape::Blur { a: p, b } | Shape::Pixelate { a: p, b }) = &a.shape else { return false };
    let pixelate = matches!(a.shape, Shape::Pixelate { .. });
    let (sw, sh) = (source.width() as i32, source.height() as i32);
    let x0 = (p.0.min(b.0).round() as i32).clamp(0, sw);
    let y0 = (p.1.min(b.1).round() as i32).clamp(0, sh);
    let x1 = (p.0.max(b.0).round() as i32).clamp(0, sw);
    let y1 = (p.1.max(b.1).round() as i32).clamp(0, sh);
    if x1 <= x0 || y1 <= y0 {
        return true;
    }
    let strength = (a.size.round() as i32).max(2);
    let (k, patch) = fx.effect(source, [x0, y0, x1 - x0, y1 - y0], strength, pixelate, origin);
    // Patch pixel offset (in bytes) of the content pixel at column x / row y.
    let (bl, cols) = (patch.block.max(1), (k.w + patch.block.max(1) - 1) / patch.block.max(1));
    let col = |x: i32| if bl > 1 { (x - k.x) / bl } else { x - k.x };
    let row = |y: i32| if bl > 1 { (y - k.y) / bl * cols } else { (y - k.y) * k.w };
    // Screen pixels whose centre falls in the content rect.
    let content = |s: i32, o: i32, t: f64| ((s + o) as f64 + 0.5 - t) / z;
    let (tw, th) = (pm.width() as i32, pm.height() as i32);
    let xs: Vec<(i32, usize)> = ((x0 as f64 * z + t.0).floor() as i32 - ox..(x1 as f64 * z + t.0).ceil() as i32 - ox)
        .filter(|&x| (0..tw).contains(&x))
        .filter_map(|x| {
            let c = content(x, ox, t.0).floor() as i32;
            (x0..x1).contains(&c).then_some((x, col(c) as usize))
        })
        .collect();
    let data = pm.data_mut();
    for y in ((y0 as f64 * z + t.1).floor() as i32 - oy..(y1 as f64 * z + t.1).ceil() as i32 - oy).filter(|&y| (0..th).contains(&y)) {
        let c = content(y, oy, t.1).floor() as i32;
        if !(y0..y1).contains(&c) {
            continue;
        }
        let r = row(c) as usize;
        let line = (y * tw) as usize * 4;
        let middle = patch.middle.as_ref().filter(|m| (m.area[1]..m.area[3]).contains(&c));
        for &(x, cx) in &xs {
            let at = cx as i32 + k.x;
            let (from, s) = match middle {
                Some(m) if (m.area[0]..m.area[2]).contains(&at) => (&m.all.data, c as usize * m.width + at as usize),
                _ => (&patch.data, r + cx),
            };
            data[line + x as usize * 4..][..4].copy_from_slice(&from[s * 4..s * 4 + 4]);
        }
    }
    true
}

/// Step number size relative to the circle's radius.
const STEP_TEXT: f32 = 1.3;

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

/// Splits `rows` rows of `stride` bytes into bands and runs `f(first_row, band)` on each
/// band in parallel.
pub(crate) fn par_rows(dst: &mut [u8], stride: usize, rows: usize, f: impl Fn(usize, &mut [u8]) + Sync) {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(16);
    // Small jobs are not worth a thread.
    let per = rows.div_ceil(threads).max((1 << 16) / stride.max(1) + 1);
    if per >= rows {
        return f(0, &mut dst[..rows * stride]);
    }
    std::thread::scope(|s| {
        for (i, band) in dst[..rows * stride].chunks_mut(per * stride).enumerate() {
            let f = &f;
            s.spawn(move || f(i * per, band));
        }
    });
}

/// The key's area of the source, irreversibly scrambled, as tightly packed BGRA rows: every
/// piece of `grain` pixels takes the colour of a random pixel up to `scatter` away. Flat
/// areas stay flat and the colours stay roughly where they were; what was written or drawn
/// is gone. The choice hangs on a secret of this process, so nobody can repeat it with
/// guesses, and on the place in the layout, so it does not flicker while drawing.
fn scrambled(src: &Pixmap, k: FxKey) -> Vec<u8> {
    use std::hash::BuildHasher;
    static SECRET: std::sync::OnceLock<std::hash::RandomState> = std::sync::OnceLock::new();
    let secret = SECRET.get_or_init(Default::default);

    let (g, reach) = (grain(k.strength), scatter(k.strength));
    let (sw, sh) = (src.width() as i32, src.height() as i32);
    let data = src.data();
    let stride = k.w as usize * 4;
    let mut out = vec![0u8; stride * k.h as usize];
    // The layout's pieces: the first one of the area may be cut.
    let (left, top) = (k.x + k.origin.0, k.y + k.origin.1);
    par_rows(&mut out, stride, k.h as usize, |first, band| {
        let mut last = None;
        for i in 0..band.len() / stride {
            let gy = (top + (first + i) as i32).div_euclid(g);
            if last == Some(gy) {
                band.copy_within((i - 1) * stride..i * stride, i * stride);
                continue;
            }
            last = Some(gy);
            let row = &mut band[i * stride..(i + 1) * stride];
            let mut x = 0;
            while x < k.w {
                let gx = (left + x).div_euclid(g);
                let end = ((gx + 1) * g - left).min(k.w);
                let h = secret.hash_one((gx, gy));
                let span = (2 * reach + 1) as u64;
                let (dx, dy) = ((((h >> 32) * span) >> 32) as i32 - reach, (((h & 0xffff_ffff) * span) >> 32) as i32 - reach);
                let sx = (gx * g + g / 2 - k.origin.0 + dx).clamp(0, sw - 1);
                let sy = (gy * g + g / 2 - k.origin.1 + dy).clamp(0, sh - 1);
                let s = ((sy * sw + sx) * 4) as usize;
                for px in row[x as usize * 4..end as usize * 4].chunks_exact_mut(4) {
                    px.copy_from_slice(&data[s..s + 4]);
                }
                x = end;
            }
        }
    });
    out
}

/// Gaussian-like blur (three box passes) of the key's area of the scrambled source, edges
/// clamped.
fn blurred(src: &Pixmap, k: FxKey) -> Patch {
    let (w, h) = (k.w as usize, k.h as usize);
    let mut a = scrambled(src, k);
    let mut b = vec![0u8; a.len()];
    let r = blur_radius(k.strength);
    // Average = sum × 1/span in 16-bit fixed point, rounded to nearest. Truncating here
    // made every pass a little darker and less opaque (white came out as 249 after six
    // passes), so a blurred patch showed as a darker, see-through rectangle.
    let span = 2 * r as u32 + 1;
    let inv = ((1u32 << 16) + span / 2) / span;
    for _ in 0..3 {
        par_rows(&mut b, w * 4, h, |y0, band| box_rows(&a, band, y0, w, r, inv));
        par_rows(&mut a, w * 4, h, |y0, band| box_cols(&b, band, y0, w, h, r, inv));
    }
    Patch { data: a, block: 1, middle: None }
}

/// The colours just outside of an effect's rectangle, which the effect turns into towards
/// its edges: scrambling carries colours far, and they would end in a visible line there.
/// Only pixels outside are used, which everybody sees anyway.
struct Sides {
    left: Option<Vec<[f32; 4]>>,
    right: Option<Vec<[f32; 4]>>,
    top: Option<Vec<[f32; 4]>>,
    bottom: Option<Vec<[f32; 4]>>,
    /// How much of the effect shows so many pixels from the left or right (top or bottom)
    /// side: none at it, all from the end of the list on.
    across: Vec<f32>,
    down: Vec<f32>,
    w: usize,
    h: usize,
}

impl Sides {
    /// `band`: over how many pixels the effect fades in.
    fn new(src: &Pixmap, k: FxKey, band: f32) -> Sides {
        let (sw, sh) = (src.width() as i32, src.height() as i32);
        let r = blur_radius(k.strength) as i32;
        // The colours along one side, smoothed. None at the edge of the picture.
        let side = |x: i32, y: i32, dx: i32, dy: i32, n: i32| -> Option<Vec<[f32; 4]>> {
            if x < 0 || y < 0 || x >= sw || y >= sh {
                return None;
            }
            // Brightness first, so that ordering the pixels orders them by it.
            let pixels: Vec<(u32, [u8; 4])> = (0..n)
                .map(|i| {
                    let s = (((y + dy * i) * sw + x + dx * i) * 4) as usize;
                    let p: [u8; 4] = src.data()[s..s + 4].try_into().unwrap();
                    (p[0] as u32 + 5 * p[1] as u32 + 2 * p[2] as u32, p)
                })
                .collect();
            // The median around: the background, also where the side cuts through a text.
            // Taken every few pixels (counted in the layout, as in `scrambled`): smoothed anyway.
            let every = (r / 3).max(1);
            let start = if dx == 1 { x + k.origin.0 } else { y + k.origin.1 }.rem_euclid(every);
            let mut near = Vec::new();
            let mut line: Vec<[f32; 4]> = Vec::with_capacity(n as usize);
            let mut i = -start;
            while i < n {
                near.clear();
                near.extend((-6..=6).map(|j| i + j * every).filter(|j| (0..n).contains(j)).map(|j| pixels[j as usize]));
                if near.is_empty() {
                    near.push(pixels[0]);
                }
                let mid = near.len() / 2;
                let colour = near.select_nth_unstable(mid).1.1.map(f32::from);
                line.resize((i + every).min(n) as usize, colour);
                i += every;
            }
            for _ in 0..2 {
                let mut sums = vec![[0f64; 4]];
                for p in &line {
                    let last = *sums.last().unwrap();
                    sums.push(std::array::from_fn(|c| last[c] + p[c] as f64));
                }
                line = (0..n)
                    .map(|i| {
                        let (a, b) = ((i - r).max(0) as usize, (i + r + 1).min(n) as usize);
                        std::array::from_fn(|c| ((sums[b][c] - sums[a][c]) / (b - a) as f64) as f32)
                    })
                    .collect();
            }
            Some(line)
        };
        let ramp = |len: i32| -> Vec<f32> {
            let band = band.min(len as f32 / 2.0).max(1.0);
            (0..band.ceil() as usize)
                .map(|d| {
                    let t = ((d as f32 + 0.5) / band).min(1.0);
                    t * t * (3.0 - 2.0 * t)
                })
                .collect()
        };
        Sides {
            left: side(k.x - 1, k.y, 0, 1, k.h),
            right: side(k.x + k.w, k.y, 0, 1, k.h),
            top: side(k.x, k.y - 1, 1, 0, k.w),
            bottom: side(k.x, k.y + k.h, 1, 0, k.w),
            across: ramp(k.w),
            down: ramp(k.h),
            w: k.w as usize,
            h: k.h as usize,
        }
    }

    /// Fades the effect's pixel `px` at (x, y) of the rectangle.
    #[inline]
    fn fade(&self, px: &mut [u8; 4], x: usize, y: usize) {
        let shown = |line: &Option<Vec<[f32; 4]>>, ramp: &[f32], d: usize| if line.is_some() { ramp.get(d).copied().unwrap_or(1.0) } else { 1.0 };
        let (t, b) = (shown(&self.top, &self.down, y), shown(&self.bottom, &self.down, self.h - 1 - y));
        let (l, r) = (shown(&self.left, &self.across, x), shown(&self.right, &self.across, self.w - 1 - x));
        let show = t * b * l * r;
        if show >= 1.0 {
            return;
        }
        // Mostly one side is near.
        if l * r >= 1.0 && (t >= 1.0 || b >= 1.0) {
            if let Some(line) = if t < 1.0 { &self.top } else { &self.bottom } {
                *px = std::array::from_fn(|c| (px[c] as f32 * show + line[x][c] * (1.0 - show) + 0.5) as u8);
            }
            return;
        }
        // The nearer a side, the more its colour counts.
        let mut sum = [0f32; 4];
        let mut total = 0.0;
        for (line, at, v) in [(&self.top, x, t), (&self.bottom, x, b), (&self.left, y, l), (&self.right, y, r)] {
            if let (Some(line), true) = (line, v < 1.0) {
                let weight = (1.0 - v) / (v + 1e-4);
                total += weight;
                for c in 0..4 {
                    sum[c] += line[at][c] * weight;
                }
            }
        }
        *px = std::array::from_fn(|c| (px[c] as f32 * show + sum[c] / total * (1.0 - show) + 0.5) as u8);
    }
}

/// The key's rectangle of `all`, the blur of the whole source, with soft edges ([`Sides`]).
fn feathered(src: &Pixmap, all: Rc<Patch>, k: FxKey, mut data: Vec<u8>) -> Patch {
    let sw = src.width() as i32;
    let (w, h) = (k.w as usize, k.h as usize);
    let sides = Sides::new(src, k, (blur_radius(k.strength) as f32 * 2.5).min(48.0));

    let stride = w * 4;
    data.resize(stride * h, 0);
    // Beyond these many columns and rows from the sides the blur is as it was.
    let (nx, ny) = (sides.across.len(), sides.down.len());
    let whole = nx * 2 >= w || ny * 2 >= h;
    let blur = &all.data;
    // Only the band around the middle is work: cores are not worth waking for less.
    let work = if whole { w * h } else { 2 * (w * ny + (h - 2 * ny) * nx) };
    let fill = |first: usize, band: &mut [u8]| {
        for (i, row) in band.chunks_exact_mut(stride).enumerate() {
            let y = first + i;
            let s = ((k.y as usize + y) * sw as usize + k.x as usize) * 4;
            let from = &blur[s..s + stride];
            let middle = !whole && (ny..h - ny).contains(&y);
            if middle {
                row[..nx * 4].copy_from_slice(&from[..nx * 4]);
                row[(w - nx) * 4..].copy_from_slice(&from[(w - nx) * 4..]);
            } else {
                row.copy_from_slice(from);
            }
            let mut mix = |x: usize| sides.fade((&mut row[x * 4..x * 4 + 4]).try_into().unwrap(), x, y);
            if middle {
                (0..nx).for_each(&mut mix);
                (w - nx..w).for_each(&mut mix);
            } else {
                (0..w).for_each(&mut mix);
            }
        }
    };
    if work > 400_000 {
        par_rows(&mut data, stride, h, fill);
    } else {
        fill(0, &mut data);
    }
    let area = [k.x + nx as i32, k.y + ny as i32, k.x + k.w - nx as i32, k.y + k.h - ny as i32];
    let middle = (!whole).then(|| Middle { all, width: sw as usize, area });
    Patch { data, block: 1, middle }
}

/// `sum / span` rounded, with `inv` the rounded 16-bit reciprocal of `span`. Exact enough
/// that a flat colour stays the same through any number of passes.
#[inline]
fn average(sum: u32, inv: u32) -> u8 {
    ((sum * inv + (1 << 15)) >> 16).min(255) as u8
}

/// Horizontal box pass over the rows of `band` (starting at row `y0`), edges clamped.
fn box_rows(src: &[u8], band: &mut [u8], y0: usize, w: usize, r: usize, inv: u32) {
    let get = |row: &[u8], x: usize| -> [u32; 4] {
        let p: [u8; 4] = row[x * 4..x * 4 + 4].try_into().unwrap();
        p.map(u32::from)
    };
    let put = |out: &mut [u8], x: usize, sum: &[u32; 4]| {
        let p: &mut [u8; 4] = (&mut out[x * 4..x * 4 + 4]).try_into().unwrap();
        *p = sum.map(|v| average(v, inv));
    };
    let step = |sum: &mut [u32; 4], inn: [u32; 4], gone: [u32; 4]| {
        for c in 0..4 {
            sum[c] = sum[c] + inn[c] - gone[c];
        }
    };
    for (n, out) in band.chunks_exact_mut(w * 4).enumerate() {
        let row = &src[(y0 + n) * w * 4..(y0 + n + 1) * w * 4];
        let (first, last) = (get(row, 0), get(row, w - 1));
        let mut sum = [0u32; 4];
        for j in 0..=2 * r {
            step(&mut sum, get(row, j.saturating_sub(r).min(w - 1)), [0; 4]);
        }
        // Pixels whose window is clamped on either side, then the unclamped middle.
        let lo = (r + 1).min(w);
        let hi = w.saturating_sub(r + 1).max(lo);
        for x in 0..lo {
            put(out, x, &sum);
            let inn = if x + r + 1 < w { get(row, x + r + 1) } else { last };
            step(&mut sum, inn, if x >= r { get(row, x - r) } else { first });
        }
        for x in lo..hi {
            put(out, x, &sum);
            step(&mut sum, get(row, x + r + 1), get(row, x - r));
        }
        for x in hi..w {
            put(out, x, &sum);
            step(&mut sum, last, get(row, x.saturating_sub(r)));
        }
    }
}

/// Vertical box pass for the rows of `band` (starting at row `y0`): running sums of whole
/// rows, so the inner loops run over contiguous memory.
fn box_cols(src: &[u8], band: &mut [u8], y0: usize, w: usize, h: usize, r: usize, inv: u32) {
    let stride = w * 4;
    let row = |y: usize| &src[y.min(h - 1) * stride..(y.min(h - 1) + 1) * stride];
    let mut sum = vec![0u32; stride];
    for j in 0..=2 * r {
        for (s, &v) in sum.iter_mut().zip(row((y0 + j).saturating_sub(r))) {
            *s += v as u32;
        }
    }
    for (n, out) in band.chunks_exact_mut(stride).enumerate() {
        let y = y0 + n;
        for (o, &s) in out.iter_mut().zip(&sum) {
            *o = average(s, inv);
        }
        let (inn, gone) = (row(y + r + 1), row(y.saturating_sub(r)));
        for ((s, &i), &g) in sum.iter_mut().zip(inn).zip(gone) {
            *s = *s + i as u32 - g as u32;
        }
    }
}

/// Pixelates the key's area: blocks of `strength` pixels from its top-left corner, each the
/// average of the scrambled source's pixels there, with soft edges in steps of a block
/// ([`Sides`]). The patch holds one BGRA value per block; [`blit_patch`] spreads them out.
fn pixelated(src: &Pixmap, k: FxKey) -> Patch {
    let (w, h, b) = (k.w as usize, k.h as usize, k.strength as usize);
    let (cols, rows) = (w.div_ceil(b), h.div_ceil(b));
    let sides = Sides::new(src, k, b as f32 * 2.5);
    let src = scrambled(src, k);
    let mut data = vec![0u8; cols * rows * 4];
    par_rows(&mut data, cols * 4, rows, |r0, band| {
        let mut sums = vec![[0u32; 4]; cols];
        for (n, out) in band.chunks_exact_mut(cols * 4).enumerate() {
            let (y0, y1) = ((r0 + n) * b, ((r0 + n + 1) * b).min(h));
            sums.fill([0; 4]);
            for y in y0..y1 {
                let s0 = y * w * 4;
                for (s, seg) in sums.iter_mut().zip(src[s0..s0 + w * 4].chunks(b * 4)) {
                    for p in seg.chunks_exact(4) {
                        for c in 0..4 {
                            s[c] += p[c] as u32;
                        }
                    }
                }
            }
            for (i, (s, o)) in sums.iter().zip(out.chunks_exact_mut(4)).enumerate() {
                let n = (b.min(w - i * b) * (y1 - y0)) as u32;
                let o: &mut [u8; 4] = o.try_into().unwrap();
                *o = s.map(|v| (v / n) as u8);
                // By the block's centre.
                sides.fade(o, (i * b + (i * b + b).min(w)) / 2, (y0 + y1) / 2);
            }
        }
    });
    Patch { data, block: b as i32, middle: None }
}

/// Copies the `clip` part (`[x0, y0, x1, y1]` in source pixels) of a patch onto the canvas.
fn blit_patch(pm: &mut PixmapMut, p: &Patch, k: FxKey, clip: [i32; 4], ox: i32, oy: i32) {
    let (tw, th) = (pm.width() as i32, pm.height() as i32);
    let x0 = (clip[0].max(k.x) - ox).max(0);
    let y0 = (clip[1].max(k.y) - oy).max(0);
    let x1 = (clip[2].min(k.x + k.w) - ox).min(tw);
    let y1 = (clip[3].min(k.y + k.h) - oy).min(th);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let data = pm.data_mut();
    if p.block > 1 {
        let (b, cols) = (p.block, (k.w + p.block - 1) / p.block);
        for y in y0..y1 {
            let brow = ((y + oy - k.y) / b * cols) as usize;
            let mut x = x0;
            while x < x1 {
                // One run of pixels inside the same block.
                let bx = (x + ox - k.x) / b;
                let end = (k.x + (bx + 1) * b - ox).min(x1);
                let s = (brow + bx as usize) * 4;
                let v: [u8; 4] = p.data[s..s + 4].try_into().unwrap();
                let d = ((y * tw + x) * 4) as usize;
                for px in data[d..d + (end - x) as usize * 4].chunks_exact_mut(4) {
                    px.copy_from_slice(&v);
                }
                x = end;
            }
        }
        return;
    }
    let n = (x1 - x0) as usize * 4;
    for y in y0..y1 {
        let s = (((y + oy - k.y) * k.w + (x0 + ox - k.x)) * 4) as usize;
        let d = ((y * tw + x0) * 4) as usize;
        let out = &mut data[d..d + n];
        let own = &p.data[s..s + n];
        match &p.middle {
            Some(m) if (m.area[1]..m.area[3]).contains(&(y + oy)) => {
                // This row's columns of the middle, counted from `x0`.
                let a = (m.area[0] - ox).clamp(x0, x1);
                let b = (m.area[2] - ox).clamp(a, x1);
                let (i, j) = ((a - x0) as usize * 4, (b - x0) as usize * 4);
                let from = ((y + oy) as usize * m.width + (a + ox) as usize) * 4;
                out[..i].copy_from_slice(&own[..i]);
                out[i..j].copy_from_slice(&m.all.data[from..from + j - i]);
                out[j..].copy_from_slice(&own[j..]);
            }
            _ => out.copy_from_slice(own),
        }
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
    let origin = ((area.x * scale as f64).round() as i32, (area.y * scale as f64).round() as i32);
    let fx = FxCache::default();
    let Some(mut pm) = PixmapMut::from_bytes(&mut img.data, img.width, img.height) else { return };
    let mut cv = Canvas { pm: &mut pm, scale, ox: 0, oy: 0, origin };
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
            // Single pixels are up to chance; the whole keeps its brightness.
            let inside: Vec<u32> = (20..60).flat_map(|x| (10..40).map(move |y| (x, y))).map(|(x, y)| img.pixel(x, y).unwrap()[0] as u32).collect();
            let mean = inside.iter().sum::<u32>() / inside.len() as u32;
            assert!((40..215).contains(&mean), "{tool:?}: checkerboard averaged, got {mean}");
        }
    }

    #[test]
    fn cut_moves_the_pictures_pixels_and_leaves_a_filled_hole() {
        let text = Text::load("sans-serif").unwrap();
        for scale in [1u32, 2] {
            // Every pixel tells where it came from.
            let mut orig = Image::new(100 * scale, 60 * scale);
            for (i, px) in orig.data.chunks_exact_mut(4).enumerate() {
                let (x, y) = (i % (100 * scale) as usize, i / (100 * scale) as usize);
                px.copy_from_slice(&[x as u8, y as u8, 7, 255]);
            }
            let mut img = orig.clone();
            let mut a = Annotation::start(Tool::Cut, (10.0, 10.0), Color::rgb(0, 0, 255), 0.0);
            a.drag_to((30.0, 25.0));
            if let Shape::Cut { d, .. } = &mut a.shape {
                *d = (50.0, 20.0);
            }
            apply(&mut img, &[a.clone()], Rect::new(0.0, 0.0, 100.0, 60.0), &text);
            let s = scale as i64;
            // The piece shows what was at its source; the hole is the sampled colour.
            assert_eq!(img.pixel(65 * s, 38 * s), orig.pixel(15 * s, 18 * s), "scale {s}: moved piece");
            assert_eq!(img.pixel(12 * s, 12 * s).unwrap(), [255, 0, 0, 255], "scale {s}: hole (BGRA)");
            assert_eq!(img.pixel(5 * s, 5 * s), orig.pixel(5 * s, 5 * s), "scale {s}: elsewhere untouched");
            // A capture of only the destination still gets the piece: its margin reaches the source.
            assert!(context_margin(&[a]) >= 50.0);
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

    #[test]
    fn blur_in_a_capture_matches_the_overlay() {
        for (tool, size) in [(Tool::Blur, 12.0), (Tool::Blur, 2.0), (Tool::Pixelate, 12.0)] {
            capture_matches_the_overlay(tool, size);
        }
    }

    fn capture_matches_the_overlay(tool: Tool, size: f32) {
        // The overlay blurs with the whole screen around; a capture of a selection gets
        // the context margin around it and must come out the same.
        let text = Text::load("sans-serif").unwrap();
        let screen = image(700, 500);
        let mut a = Annotation::start(tool, (250.0, 230.0), Color::rgb(0, 0, 0), size);
        a.drag_to((320.0, 290.0));
        let full = Rect::new(0.0, 0.0, 700.0, 500.0);
        let mut overlay = screen.clone();
        apply(&mut overlay, std::slice::from_ref(&a), full, &text);

        let sel = Rect::new(263.0, 241.0, 100.0, 60.0); // cuts through the blur
        let pad = context_margin(std::slice::from_ref(&a));
        let outer = Rect::new(sel.x - pad, sel.y - pad, sel.w + 2.0 * pad, sel.h + 2.0 * pad).intersect(&full).unwrap();
        let mut big = screen.crop(outer).unwrap();
        apply(&mut big, std::slice::from_ref(&a), outer, &text);
        let got = big.crop(Rect::new(sel.x - outer.x, sel.y - outer.y, sel.w, sel.h)).unwrap();
        assert!(got.data == overlay.crop(sel).unwrap().data, "{tool:?} {size}: capture differs from the overlay");
    }

    #[test]
    fn ruler_measures_picture_pixels_at_any_zoom() {
        let text = Text::load("sans-serif").unwrap();
        let mut r = Annotation::start(Tool::Ruler, (10.0, 20.0), Color::rgb(255, 0, 0), 3.0);
        r.drag_to((310.0, 420.0));
        let label = |a: &Annotation| match a.shape {
            Shape::Ruler { a: p, b, unit } => ruler_label(p, b, unit, a.size, &text).text,
            _ => unreachable!(),
        };
        assert_eq!(label(&r), "500 px  (300 × 400)");
        // Zoomed 4×, it is drawn four times longer but still measures the picture.
        assert_eq!(label(&r.zoomed(4.0, -100.0, 50.0)), "500 px  (300 × 400)");
        let mut flat = Annotation::start(Tool::Ruler, (0.0, 0.0), Color::rgb(255, 0, 0), 3.0);
        flat.drag_to((120.4, 0.0));
        assert_eq!(label(&flat), "120 px");
        // The label lies inside the bounds (damage tracking repaints it).
        let (b, l) = (r.bounds(&text), match r.shape { Shape::Ruler { a, b, unit } => ruler_label(a, b, unit, 3.0, &text), _ => unreachable!() });
        assert!(b.x <= l.x as f64 && b.y <= l.y as f64 && b.x + b.w >= (l.x + l.w) as f64 && b.y + b.h >= (l.y + l.h) as f64);
    }

    #[test]
    fn smart_eraser_fills_with_its_colour() {
        let text = Text::load("sans-serif").unwrap();
        let mut img = image(100, 60);
        let c = Color::rgb(10, 200, 30);
        let mut a = Annotation::start(Tool::Eraser, (20.0, 10.0), c, Tool::Eraser.default_size());
        a.drag_to((60.0, 40.0));
        assert!(a.is_meaningful());
        apply(&mut img, &[a], Rect::new(0.0, 0.0, 100.0, 60.0), &text);
        for (x, y) in [(20, 10), (40, 25), (59, 39)] {
            assert_eq!(img.pixel(x, y).unwrap(), [30, 200, 10, 255], "solid inside at ({x}, {y})");
        }
        assert_ne!(img.pixel(60, 40).unwrap(), [30, 200, 10, 255], "hard edge");
    }

    #[test]
    fn effects_do_not_keep_what_was_under_them() {
        // A plain blur or mosaic turns the same letters into the same picture, which is
        // what makes guessing work. Here two places get two draws of the randomness.
        let mut src = Pixmap::new(900, 300).unwrap();
        src.data_mut().fill(255);
        let mut dash = |x0: usize, y0: usize, w: usize, h: usize| {
            for y in y0..y0 + h {
                src.data_mut()[(y * 900 + x0) * 4..(y * 900 + x0 + w) * 4].chunks_exact_mut(4).for_each(|p| p.copy_from_slice(&[0, 0, 0, 255]));
            }
        };
        for x in [150, 450] {
            for i in 0..5 {
                // "E"-like strokes, 8 × 15.
                let x = x - 30 + i * 12;
                for y in [80, 100, 120, 140, 160, 180, 200] {
                    dash(x, y, 2, 15);
                    [0, 7, 13].iter().for_each(|&d| dash(x, y + d, 8, 2));
                }
            }
        }
        for pixelate in [false, true] {
            let part = |x: i32| {
                let k = FxKey::new(&src, [x - 48, 128, 96, 36], 12, pixelate, (0, 0));
                if pixelate { pixelated(&src, k).data } else { blurred(&src, k).data }
            };
            let unlike = |a: &[u8], b: &[u8]| a.iter().zip(b).map(|(a, b)| (*a as f64 - *b as f64).powi(2)).sum::<f64>() / a.len() as f64;
            let (a, b) = (part(150), part(450));
            assert!(unlike(&a, &b) > 0.5, "the same text comes out differently each time");
        }
    }

    #[test]
    fn blur_has_no_visible_edge() {
        // Light text on black, cut by the rectangle's upper side.
        let mut src = Pixmap::new(600, 300).unwrap();
        for (i, px) in src.data_mut().chunks_exact_mut(4).enumerate() {
            let (x, y) = (i % 600, i / 600);
            let ink = (150..450).contains(&x) && (100..170).contains(&y) && x / 3 % 3 == 0;
            px.copy_from_slice(&if ink { [240, 240, 240, 255] } else { [24, 24, 24, 255] });
        }
        let (w, h) = (324usize, 64usize);
        let (_, p) = FxCache::default().effect(&src, [138, 118, w as i32, h as i32], 10, false, (0, 0));
        let at = |x: usize, y: usize| p.data[(y * w + x) * 4] as i32;
        for x in 0..w {
            assert!((at(x, 0) - 24).abs() <= 2 && (at(x, h - 1) - 24).abs() <= 2, "column {x}: {} {}", at(x, 0), at(x, h - 1));
        }
        for y in 0..h {
            assert!((at(0, y) - 24).abs() <= 2 && (at(w - 1, y) - 24).abs() <= 2, "row {y}: {} {}", at(0, y), at(w - 1, y));
        }
        assert!((0..w).any(|x| at(x, h / 2) > 32), "still blurred text inside");
    }

    #[test]
    fn pixelate_fades_out_towards_its_edges() {
        // Stripes in the middle of a flat picture: far more light inside than at the edge.
        let mut src = Pixmap::new(600, 300).unwrap();
        for (i, px) in src.data_mut().chunks_exact_mut(4).enumerate() {
            let ink = (100..500).contains(&(i % 600)) && (100..200).contains(&(i / 600)) && i % 2 == 0;
            px.copy_from_slice(&if ink { [240, 240, 240, 255] } else { [24, 24, 24, 255] });
        }
        let (_, p) = FxCache::default().effect(&src, [90, 90, 420, 120], 12, true, (0, 0));
        let (cols, rows) = (35, 10);
        let mean = |inside: &dyn Fn(usize, usize) -> bool| {
            let v: Vec<u32> = (0..rows * cols).filter(|i| inside(i % cols, i / cols)).map(|i| p.data[i * 4] as u32).collect();
            v.iter().sum::<u32>() / v.len() as u32
        };
        let ring = mean(&|x, y| x == 0 || y == 0 || x == cols - 1 || y == rows - 1);
        let middle = mean(&|x, y| (3..cols - 3).contains(&x) && (3..rows - 3).contains(&y));
        assert!(ring < 45 && middle > 70, "ring {ring}, middle {middle}");
    }

    #[test]
    fn blur_shows_the_same_in_parts_and_zoomed() {
        let text = Text::load("sans-serif").unwrap();
        let mut src = Pixmap::new(400, 300).unwrap();
        for (i, px) in src.data_mut().chunks_exact_mut(4).enumerate() {
            px.copy_from_slice(&[(i % 251) as u8, (i / 400) as u8, (i * 7 % 256) as u8, 255]);
        }
        let mut a = Annotation::start(Tool::Blur, (30.0, 20.0), Color::rgb(0, 0, 0), 10.0);
        a.drag_to((350.0, 260.0));
        let fx = FxCache::default();
        let show = |pm: &mut Pixmap, ox: i32, oy: i32| {
            let mut pm = pm.as_mut();
            paint(&a, &mut Canvas { pm: &mut pm, scale: 1.0, ox, oy, origin: (0, 0) }, &text, &src, &fx);
        };
        let mut full = src.clone();
        show(&mut full, 0, 0);
        // The middle is the blur of the whole source.
        let all = FxKey::new(&src, [0, 0, 400, 300], 10, false, (0, 0));
        let i = (140 * 400 + 190) * 4;
        assert_eq!(full.data()[i..i + 4], blurred(&src, all).data[i..i + 4]);
        // Pieces, as damage repaints them, across the band and the middle.
        for (x, y, w, h) in [(0, 0, 400, 300), (40, 30, 100, 90), (100, 100, 50, 50), (300, 200, 90, 90), (54, 44, 3, 3)] {
            let mut part = Pixmap::new(w, h).unwrap();
            for row in 0..h as usize {
                let s = ((y as usize + row) * 400 + x as usize) * 4;
                part.data_mut()[row * w as usize * 4..][..w as usize * 4].copy_from_slice(&src.data()[s..s + w as usize * 4]);
            }
            show(&mut part, x, y);
            for row in 0..h as usize {
                let s = ((y as usize + row) * 400 + x as usize) * 4;
                assert!(part.data()[row * w as usize * 4..][..w as usize * 4] == full.data()[s..s + w as usize * 4], "{x},{y} row {row}");
            }
        }
        let mut zoomed = src.clone();
        assert!(paint_fx_zoomed(&a, &mut zoomed.as_mut(), 0, 0, &src, &fx, (0, 0), 1.0, (0.0, 0.0)));
        assert!(zoomed.data() == full.data(), "zoomed 1× differs");
    }

    #[test]
    fn blur_keeps_flat_colours() {
        // A flat area must come out of the blur unchanged (no darkening, still opaque),
        // or the blurred rectangle stands out from its surroundings.
        for v in [0u8, 25, 128, 200, 255] {
            for size in [2.0f32, 10.0, 37.0, 96.0] {
                let mut src = Pixmap::new(300, 200).unwrap();
                for px in src.data_mut().chunks_exact_mut(4) {
                    px.copy_from_slice(&[v, v / 2, 255 - v, 255]);
                }
                let k = FxKey::new(&src, [0, 0, 300, 200], size as i32, false, (0, 0));
                let out = blurred(&src, k);
                assert!(out.data.chunks_exact(4).all(|p| p == [v, v / 2, 255 - v, 255]), "value {v}, size {size}");
            }
        }
    }
}
