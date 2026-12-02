//! Painting the overlay, with damage tracking.
//!
//! A frame is a list of [`Item`]s (selection, crosshair lines, magnifier, labels, hint
//! bar) over a static backdrop. Between frames only items that changed are repainted, and
//! only their areas are reported to the compositor, so at high refresh rates niri uploads
//! a few kilobytes per frame instead of the whole 8 MB surface.
//!
//! Pixmaps here hold **BGRA** bytes rather than tiny-skia's nominal RGBA, so a finished
//! frame can be copied into a Wayland ARGB8888 buffer as is. The only thing this changes
//! is colour input: theme colours go through [`sk`], which swaps red and blue.

use tiny_skia::{
    FillRule, FilterQuality, IntSize, Paint, PathBuilder, Pixmap, PixmapMut, PixmapPaint, Rect as SkRect, Stroke, Transform,
};

use super::text::Text;
use crate::capture::OutputShot;
use crate::geometry::Rect;
use crate::niri::ipc::Window;
use crate::theme::{Color, Theme};

fn sk(c: Color) -> tiny_skia::Color {
    tiny_skia::Color::from_rgba8(c.b, c.g, c.r, c.a)
}

fn paint(c: Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(sk(c));
    p.anti_alias = true;
    p
}

/// Integer pixel rectangle in surface coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl IRect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    /// Smallest pixel rect covering `r` grown by `pad` on every side.
    fn around(r: Rect, pad: f64) -> Self {
        let x0 = (r.x - pad).floor() as i32;
        let y0 = (r.y - pad).floor() as i32;
        let x1 = (r.x + r.w + pad).ceil() as i32;
        let y1 = (r.y + r.h + pad).ceil() as i32;
        Self::new(x0, y0, x1 - x0, y1 - y0)
    }

    pub fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    pub fn area(&self) -> i64 {
        if self.is_empty() { 0 } else { self.w as i64 * self.h as i64 }
    }

    pub fn clip(&self, w: u32, h: u32) -> IRect {
        let x0 = self.x.clamp(0, w as i32);
        let y0 = self.y.clamp(0, h as i32);
        let x1 = (self.x + self.w).clamp(0, w as i32);
        let y1 = (self.y + self.h).clamp(0, h as i32);
        IRect::new(x0, y0, x1 - x0, y1 - y0)
    }

    fn intersects(&self, o: &IRect) -> bool {
        self.x < o.x + o.w && o.x < self.x + self.w && self.y < o.y + o.h && o.y < self.y + self.h
    }

    fn union(&self, o: &IRect) -> IRect {
        let x0 = self.x.min(o.x);
        let y0 = self.y.min(o.y);
        let x1 = (self.x + self.w).max(o.x + o.w);
        let y1 = (self.y + self.h).max(o.y + o.h);
        IRect::new(x0, y0, x1 - x0, y1 - y0)
    }
}

/// Clips to the surface and merges overlapping (or nearly touching) rects, so a region
/// is painted once. Returns the whole surface when that is cheaper anyway.
pub fn normalize(rects: &[IRect], w: u32, h: u32) -> Vec<IRect> {
    let mut out: Vec<IRect> = rects.iter().map(|r| r.clip(w, h)).filter(|r| !r.is_empty()).collect();
    // Merge only when the union costs little more than the parts: a full-width and a
    // full-height crosshair line must stay two thin strips, not one screen-sized box.
    let near = |a: &IRect, b: &IRect| {
        IRect::new(a.x - 8, a.y - 8, a.w + 16, a.h + 16).intersects(b) && {
            let u = a.union(b).area();
            u <= (a.area() + b.area()) * 3 / 2 + 64 * 64
        }
    };
    let mut merged = true;
    while merged {
        merged = false;
        'outer: for i in 0..out.len() {
            for j in i + 1..out.len() {
                if near(&out[i], &out[j]) {
                    let u = out[i].union(&out[j]);
                    out[j] = u;
                    out.swap_remove(i);
                    merged = true;
                    break 'outer;
                }
            }
        }
    }
    let total: i64 = out.iter().map(IRect::area).sum();
    if total * 10 > (w as i64 * h as i64) * 6 {
        return vec![IRect::new(0, 0, w as i32, h as i32)];
    }
    out
}

/// Static per-output layers, rebuilt only when the theme changes.
pub struct Backdrop {
    pub bright: Pixmap,
    pub dim: Pixmap,
}

impl Backdrop {
    pub fn new(shot: &OutputShot, w: u32, h: u32, theme: &Theme) -> Backdrop {
        let img = &shot.image;
        let src = Pixmap::from_vec(img.data.clone(), IntSize::from_wh(img.width, img.height).unwrap()).unwrap();
        let bright = if (img.width, img.height) == (w, h) {
            src
        } else {
            // Output scale ≠ 1: the overlay is drawn at logical size.
            let mut pm = Pixmap::new(w, h).unwrap();
            let t = Transform::from_scale(w as f32 / img.width as f32, h as f32 / img.height as f32);
            pm.draw_pixmap(0, 0, src.as_ref(), &PixmapPaint { quality: FilterQuality::Bicubic, ..Default::default() }, t, None);
            pm
        };
        let mut dim = bright.clone();
        dim.fill_rect(SkRect::from_xywh(0.0, 0.0, w as f32, h as f32).unwrap(), &paint(theme.dim), Transform::identity(), None);
        Backdrop { bright, dim }
    }
}

/// Everything that varies per frame.
pub struct Scene<'a> {
    pub theme: &'a Theme,
    pub text: &'a Text,
    pub backdrop: &'a Backdrop,
    pub shot: &'a OutputShot,
    pub cursor: Option<(f64, f64)>,
    pub selection: Option<Rect>,
    pub hover: Option<&'a Window>,
    /// Where the selection's size label may go (this surface's coordinates; may be off
    /// this surface when the selection starts on another output).
    pub label_area: Rect,
    pub magnifier: bool,
}

impl Scene<'_> {
    fn size(&self) -> (u32, u32) {
        (self.backdrop.dim.width(), self.backdrop.dim.height())
    }
}

/// One independently repainted piece of a frame, in paint order. Equal items paint
/// identical pixels, which is what damage tracking relies on.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    /// Undimmed area with border and handles (drag selection).
    Selection(Rect),
    /// Undimmed, tinted window under the cursor, with border.
    Hover(Rect),
    /// Text pill at a fixed spot.
    Label { text: String, x: f32, y: f32, bg: Color, fg: Color },
    HLine(f32),
    VLine(f32),
    Magnifier { cx: f64, cy: f64 },
}

/// The frame as items.
pub fn items(s: &Scene) -> Vec<Item> {
    let mut out = Vec::new();
    let t = s.theme;
    let scale = s.shot.scale();
    let (w, h) = s.size();

    if let Some(sel) = s.selection.filter(|r| r.w >= 1.0 && r.h >= 1.0) {
        out.push(Item::Selection(sel));
        let label = format!("{} × {}", (sel.w * scale).round(), (sel.h * scale).round());
        out.push(tag(s, label, sel, s.label_area));
    } else if let Some(win) = s.hover {
        out.push(Item::Hover(win.rect));
        let name = if win.title.is_empty() { win.app_id.as_str() } else { win.title.as_str() };
        let label = format!("{}  ·  {} × {}", ellipsize(name, 48), (win.rect.w * scale).round(), (win.rect.h * scale).round());
        out.push(tag(s, label, win.rect, Rect::new(0.0, 0.0, w as f64, h as f64)));
    }

    if let Some((cx, cy)) = s.cursor {
        if s.selection.is_none() {
            out.push(Item::HLine(cy.floor() as f32));
            out.push(Item::VLine(cx.floor() as f32));
        }
        if s.magnifier && t.magnifier.enabled {
            out.push(Item::Magnifier { cx, cy });
        }
    }

    if t.hints {
        let text = hints();
        let (pw, ph) = pill_size(s, text);
        let x = (w as f32 - pw) / 2.0;
        let y = h as f32 - ph - 24.0;
        // Fade out when the cursor comes near, so it never hides what you are selecting.
        let near = s.cursor.is_some_and(|(_, cy)| cy as f32 > y - 60.0);
        let a = if near { 0.25 } else { 1.0 };
        out.push(Item::Label { text: text.into(), x, y, bg: t.surface.with_alpha(a), fg: t.on_surface.with_alpha(a) });
    }
    out
}

/// Pixels an item can touch (anti-aliasing included).
pub fn bounds(s: &Scene, item: &Item) -> IRect {
    let t = s.theme;
    let (w, h) = s.size();
    match item {
        Item::Selection(r) => IRect::around(*r, (t.border_width.max(0.0) as f64).max(t.handle_size as f64 / 2.0 + 1.0) + 2.0),
        Item::Hover(r) => IRect::around(*r, t.border_width.max(0.0) as f64 + 2.0),
        Item::Label { text, x, y, .. } => {
            let (pw, ph) = pill_size(s, text);
            IRect::around(Rect::new(*x as f64, *y as f64, pw as f64, ph as f64), 2.0)
        }
        Item::HLine(y) => IRect::new(0, *y as i32, w as i32, 1),
        Item::VLine(x) => IRect::new(*x as i32, 0, 1, h as i32),
        Item::Magnifier { cx, cy } => {
            let m = magnifier_layout(s, *cx, *cy);
            IRect::around(m.bounds, t.border_width.max(1.0) as f64 + 2.0)
        }
    }
}

/// Areas to repaint between two frames: every item that appeared, vanished or changed.
/// `prev_bounds` are the bounds `prev` had when it was painted.
pub fn damage(s: &Scene, prev: &[Item], prev_bounds: &[IRect], cur: &[Item]) -> Vec<IRect> {
    let mut out = Vec::new();
    for (it, b) in prev.iter().zip(prev_bounds) {
        if !cur.contains(it) {
            out.push(*b);
        }
    }
    for it in cur {
        if !prev.contains(it) {
            out.push(bounds(s, it));
        }
    }
    out
}

/// A pixmap covering part of the surface, with its top-left at (`ox`, `oy`).
pub struct Target<'a> {
    pub pm: PixmapMut<'a>,
    pub ox: i32,
    pub oy: i32,
}

// Geometry is built in surface coordinates and then shifted by the target's whole-pixel
// offset (exact in f32), and everything is drawn with the identity transform. tiny-skia
// takes a different, not pixel-identical rasterisation path for transformed rects, so
// passing the offset as a transform would make partial repaints differ from full ones.
impl Target<'_> {
    fn rect(&self, x: f32, y: f32, w: f32, h: f32) -> Option<SkRect> {
        let r = SkRect::from_xywh(x, y, w, h)?;
        let (ox, oy) = (self.ox as f32, self.oy as f32);
        SkRect::from_ltrb(r.left() - ox, r.top() - oy, r.right() - ox, r.bottom() - oy)
    }

    fn path(&self, p: tiny_skia::Path) -> Option<tiny_skia::Path> {
        if self.ox == 0 && self.oy == 0 {
            return Some(p);
        }
        p.transform(Transform::from_translate(-self.ox as f32, -self.oy as f32))
    }

    fn fill_rect(&mut self, r: Option<SkRect>, paint: &Paint) {
        if let Some(r) = r {
            self.pm.fill_rect(r, paint, Transform::identity(), None);
        }
    }

    fn fill_path(&mut self, p: Option<tiny_skia::Path>, paint: &Paint) {
        if let Some(p) = p.and_then(|p| self.path(p)) {
            self.pm.fill_path(&p, paint, FillRule::Winding, Transform::identity(), None);
        }
    }

    fn stroke_path(&mut self, p: Option<tiny_skia::Path>, paint: &Paint, stroke: &Stroke) {
        if let Some(p) = p.and_then(|p| self.path(p)) {
            self.pm.stroke_path(&p, paint, stroke, Transform::identity(), None);
        }
    }
}

/// Paints the target's area of the frame: backdrop first, then every item touching it.
/// Nothing outside the target is drawn.
pub fn paint_region(s: &Scene, items: &[Item], tg: &mut Target) {
    let region = IRect::new(tg.ox, tg.oy, tg.pm.width() as i32, tg.pm.height() as i32);
    copy_rect(&s.backdrop.dim, tg, region);
    for it in items {
        if bounds(s, it).intersects(&region) {
            paint_item(s, it, tg, region);
        }
    }
}

/// Copies `area` (surface coordinates) from a surface-sized `src` into the target.
fn copy_rect(src: &Pixmap, tg: &mut Target, area: IRect) {
    let r = area.clip(src.width(), src.height());
    let tr = IRect::new(r.x - tg.ox, r.y - tg.oy, r.w, r.h).clip(tg.pm.width(), tg.pm.height());
    if tr.is_empty() {
        return;
    }
    let (sw, tw) = (src.width() as usize, tg.pm.width() as usize);
    let (sx, sy) = ((tr.x + tg.ox) as usize, (tr.y + tg.oy) as usize);
    let n = tr.w as usize * 4;
    let src = src.data();
    let dst = tg.pm.data_mut();
    for row in 0..tr.h as usize {
        let s0 = ((sy + row) * sw + sx) * 4;
        let d0 = ((tr.y as usize + row) * tw + tr.x as usize) * 4;
        dst[d0..d0 + n].copy_from_slice(&src[s0..s0 + n]);
    }
}

/// Copies a region-sized pixmap into a surface-sized BGRA buffer at `r`.
pub fn blit(part: &Pixmap, dst: &mut [u8], dst_width: u32, r: IRect) {
    let n = r.w as usize * 4;
    for row in 0..r.h as usize {
        let d0 = ((r.y as usize + row) * dst_width as usize + r.x as usize) * 4;
        dst[d0..d0 + n].copy_from_slice(&part.data()[row * n..row * n + n]);
    }
}

fn paint_item(s: &Scene, item: &Item, tg: &mut Target, region: IRect) {
    let t = s.theme;
    match item {
        Item::Selection(r) => {
            reveal(s, tg, *r, region);
            outline(tg, *r, t);
            handles(tg, *r, t);
        }
        Item::Hover(r) => {
            reveal(s, tg, *r, region);
            fill(tg, *r, t.window_highlight());
            outline(tg, *r, t);
        }
        Item::Label { text, x, y, bg, fg } => pill(s, tg, text, *x, *y, *bg, *fg),
        Item::HLine(y) => {
            let w = s.size().0 as f32;
            tg.fill_rect(tg.rect(0.0, *y, w, 1.0), &paint(t.crosshair()));
        }
        Item::VLine(x) => {
            let h = s.size().1 as f32;
            tg.fill_rect(tg.rect(*x, 0.0, 1.0, h), &paint(t.crosshair()));
        }
        Item::Magnifier { cx, cy } => magnifier(s, tg, *cx, *cy),
    }
}

/// Copies the undimmed screenshot back in over `r` (within the region).
fn reveal(s: &Scene, tg: &mut Target, r: Rect, region: IRect) {
    let r = r.rounded();
    let area = IRect::new(r.x as i32, r.y as i32, r.w as i32, r.h as i32);
    let x0 = area.x.max(region.x);
    let y0 = area.y.max(region.y);
    let x1 = (area.x + area.w).min(region.x + region.w);
    let y1 = (area.y + area.h).min(region.y + region.h);
    if x1 > x0 && y1 > y0 {
        copy_rect(&s.backdrop.bright, tg, IRect::new(x0, y0, x1 - x0, y1 - y0));
    }
}

fn fill(tg: &mut Target, r: Rect, c: Color) {
    tg.fill_rect(tg.rect(r.x as f32, r.y as f32, r.w as f32, r.h as f32), &paint(c));
}

fn outline(tg: &mut Target, r: Rect, t: &Theme) {
    let bw = t.border_width.max(0.0);
    if bw == 0.0 {
        return;
    }
    // Stroke centred half a border outside the rect, so the selected pixels stay visible.
    let o = bw as f64 / 2.0;
    let Some(rect) = SkRect::from_xywh((r.x - o) as f32, (r.y - o) as f32, (r.w + 2.0 * o) as f32, (r.h + 2.0 * o) as f32) else {
        return;
    };
    let stroke = Stroke { width: bw, ..Default::default() };
    tg.stroke_path(Some(PathBuilder::from_rect(rect)), &paint(t.accent), &stroke);
}

fn handles(tg: &mut Target, r: Rect, t: &Theme) {
    let s = t.handle_size as f64;
    if s <= 0.0 {
        return;
    }
    let xs = [r.x, r.x + r.w / 2.0, r.x + r.w];
    let ys = [r.y, r.y + r.h / 2.0, r.y + r.h];
    for (i, &x) in xs.iter().enumerate() {
        for (j, &y) in ys.iter().enumerate() {
            if i == 1 && j == 1 {
                continue;
            }
            let hr = Rect::new(x - s / 2.0, y - s / 2.0, s, s);
            fill(tg, hr, t.accent);
            if let Some(rect) = SkRect::from_xywh(hr.x as f32, hr.y as f32, hr.w as f32, hr.h as f32) {
                let stroke = Stroke { width: 1.0, ..Default::default() };
                tg.stroke_path(Some(PathBuilder::from_rect(rect)), &paint(t.on_accent), &stroke);
            }
        }
    }
}

fn rounded(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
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

/// Draws a text pill with its top-left at (x, y).
fn pill(s: &Scene, tg: &mut Target, text: &str, x: f32, y: f32, bg: Color, fg: Color) {
    let size = s.theme.font.size;
    let (_, asc, desc) = s.text.measure(text, size);
    let (pw, ph) = pill_size(s, text);
    tg.fill_path(rounded(x, y, pw, ph, s.theme.corner_radius), &paint(bg));
    let pad_y = (ph - asc - desc) / 2.0;
    let (ox, oy) = (tg.ox, tg.oy);
    s.text.draw(&mut tg.pm, text, x + size * 0.6, y + pad_y + asc, size, fg, ox, oy);
}

fn pill_size(s: &Scene, text: &str) -> (f32, f32) {
    let size = s.theme.font.size;
    let (tw, asc, desc) = s.text.measure(text, size);
    (tw + size * 1.2, asc + desc + size * 0.6)
}

/// Label item just above `r` (or inside its top edge when there is no room above), kept
/// within `area`.
fn tag(s: &Scene, text: String, r: Rect, area: Rect) -> Item {
    let (pw, ph) = pill_size(s, &text);
    let gap = s.theme.border_width + 4.0;
    let top = r.y.max(area.y) as f32;
    let mut y = top - ph - gap;
    if y < area.y as f32 {
        y = top + gap;
    }
    let (ax, aw) = (area.x as f32, area.w as f32);
    let x = (r.x as f32).clamp(ax, (ax + aw - pw).max(ax));
    Item::Label { text, x, y, bg: s.theme.accent, fg: s.theme.on_accent }
}

struct MagnifierLayout {
    x: f32,
    y: f32,
    side: f32,
    n: i64,
    zoom: f32,
    /// Physical pixel under the cursor.
    px: i64,
    py: i64,
    label: String,
    bounds: Rect,
}

fn magnifier_layout(s: &Scene, cx: f64, cy: f64) -> MagnifierLayout {
    let t = s.theme;
    let n = t.magnifier.pixels.clamp(3, 61) as i64 | 1; // odd, so there is a centre pixel
    let zoom = t.magnifier.zoom.clamp(2, 32) as f32;
    let side = n as f32 * zoom;
    let (w, h) = s.size();
    let (w, h) = (w as f32, h as f32);

    let readout_h = pill_size(s, "0").1 + 6.0;
    // Whole-pixel position: magnified pixels get crisp edges and need no anti-aliasing.
    let mut x = (cx as f32 + 24.0).floor();
    let mut y = (cy as f32 + 24.0).floor();
    if x + side > w {
        x = (cx as f32 - 24.0 - side).floor();
    }
    if y + side + readout_h > h {
        y = (cy as f32 - 24.0 - side - readout_h).floor();
    }
    let scale = s.shot.scale();
    let (px, py) = ((cx * scale).floor() as i64, (cy * scale).floor() as i64);
    let bgra = s.shot.image.pixel(px, py).unwrap_or([0, 0, 0, 255]);
    let label = format!("{px}, {py}   {}", Color::rgb(bgra[2], bgra[1], bgra[0]).hex());
    let (lw, lh) = pill_size(s, &label);
    let bw = (lw + 6.0 + lh).max(side);
    let bounds = Rect::new(x as f64, y as f64, bw as f64, (side + 6.0 + lh) as f64);
    MagnifierLayout { x, y, side, n, zoom, px, py, label, bounds }
}

fn magnifier(s: &Scene, tg: &mut Target, cx: f64, cy: f64) {
    let t = s.theme;
    let MagnifierLayout { x, y, side, n, zoom: z, px, py, label, .. } = magnifier_layout(s, cx, cy);

    // Sample physical pixels around the cursor (cells are pixel-aligned: no AA needed).
    let half = n / 2;
    let mut cell = Paint::default();
    cell.anti_alias = false;
    for j in 0..n {
        for i in 0..n {
            let bgra = s.shot.image.pixel(px - half + i, py - half + j).unwrap_or([0, 0, 0, 255]);
            cell.set_color_rgba8(bgra[0], bgra[1], bgra[2], 255);
            tg.fill_rect(tg.rect(x + i as f32 * z, y + j as f32 * z, z, z), &cell);
        }
    }
    // Grid, centre pixel, frame.
    let grid = paint(t.on_surface.with_alpha(0.12));
    for k in 1..n {
        let o = k as f32 * z;
        tg.fill_rect(tg.rect(x + o, y, 1.0, side), &grid);
        tg.fill_rect(tg.rect(x, y + o, side, 1.0), &grid);
    }
    let thin = Stroke { width: 1.5, ..Default::default() };
    let c = SkRect::from_xywh(x + half as f32 * z, y + half as f32 * z, z, z).map(PathBuilder::from_rect);
    tg.stroke_path(c, &paint(t.accent), &thin);
    let frame = Stroke { width: t.border_width.max(1.0), ..Default::default() };
    tg.stroke_path(SkRect::from_xywh(x, y, side, side).map(PathBuilder::from_rect), &paint(t.accent), &frame);

    let bgra = s.shot.image.pixel(px, py).unwrap_or([0, 0, 0, 255]);
    pill(s, tg, &label, x, y + side + 6.0, t.surface, t.on_surface);
    // Swatch of the colour itself, right of the text.
    let (lw, lh) = pill_size(s, &label);
    let swatch = rounded(x + lw + 6.0, y + side + 6.0, lh, lh, t.corner_radius);
    let mut p = Paint::default();
    p.set_color_rgba8(bgra[0], bgra[1], bgra[2], 255);
    p.anti_alias = true;
    tg.fill_path(swatch.clone(), &p);
    tg.stroke_path(swatch, &paint(t.on_surface.with_alpha(0.6)), &Stroke::default());
}

pub fn hints() -> &'static str {
    crate::tr!(
        "Тяни — область   ·   Клик — окно / экран   ·   Enter — весь экран   ·   C — цвет   ·   M — лупа   ·   Esc — отмена",
        "Drag: region   ·   Click: window / screen   ·   Enter: full screen   ·   C: colour   ·   M: magnifier   ·   Esc: cancel"
    )
}

fn ellipsize(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max - 1).collect::<String>() + "…"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{Image, OutputShot};
    use std::time::Instant;

    fn shot() -> OutputShot {
        let mut img = Image::new(1920, 1080);
        for (i, px) in img.data.chunks_exact_mut(4).enumerate() {
            let (x, y) = (i % 1920, i / 1920);
            px.copy_from_slice(&[(x ^ y) as u8, (x * 3) as u8, (y * 7) as u8, 255]);
        }
        OutputShot { name: "test".into(), logical: Rect::new(0.0, 0.0, 1920.0, 1080.0), image: img }
    }

    fn full(s: &Scene, items: &[Item]) -> Pixmap {
        let mut pm = Pixmap::new(1920, 1080).unwrap();
        paint_region(s, items, &mut Target { pm: pm.as_mut(), ox: 0, oy: 0 });
        pm
    }

    /// Repainting only the damaged areas must give exactly the full repaint.
    #[test]
    fn partial_repaint_matches_full() {
        let shot = shot();
        let theme = Theme::default();
        let text = Text::load("sans-serif").unwrap();
        let backdrop = Backdrop::new(&shot, 1920, 1080, &theme);
        let scene = |c: (f64, f64), sel: Option<Rect>| Scene {
            theme: &theme,
            text: &text,
            backdrop: &backdrop,
            shot: &shot,
            cursor: Some(c),
            selection: sel,
            hover: None,
            label_area: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            magnifier: true,
        };
        let frames = [
            scene((400.0, 300.0), None),
            scene((420.5, 310.2), None),
            scene((900.0, 1050.0), None), // near the hint bar: it fades
            scene((950.0, 700.0), Some(Rect::from_points((300.0, 200.0), (950.0, 700.0)))),
            scene((600.0, 400.0), Some(Rect::from_points((300.0, 200.0), (600.0, 400.0)))),
            scene((1900.0, 20.0), None), // magnifier flips sides
        ];
        let first = items(&frames[0]);
        let mut pm = full(&frames[0], &first);
        let mut prev = first;
        for s in &frames[1..] {
            let cur = items(s);
            let prev_b: Vec<IRect> = prev.iter().map(|i| bounds(s, i)).collect();
            for r in normalize(&damage(s, &prev, &prev_b, &cur), 1920, 1080) {
                let mut part = Pixmap::new(r.w as u32, r.h as u32).unwrap();
                paint_region(s, &cur, &mut Target { pm: part.as_mut(), ox: r.x, oy: r.y });
                blit(&part, pm.data_mut(), 1920, r);
            }
            let reference = full(s, &cur);
            if pm.data() != reference.data() {
                let diffs: Vec<(usize, usize)> = pm
                    .data()
                    .chunks(4)
                    .zip(reference.data().chunks(4))
                    .enumerate()
                    .filter(|(_, (a, b))| a != b)
                    .map(|(i, _)| (i % 1920, i / 1920))
                    .collect();
                let (x0, y0) = diffs.iter().fold((usize::MAX, usize::MAX), |a, d| (a.0.min(d.0), a.1.min(d.1)));
                let (x1, y1) = diffs.iter().fold((0, 0), |a, d| (a.0.max(d.0), a.1.max(d.1)));
                let sample: Vec<String> = diffs
                    .iter()
                    .take(6)
                    .map(|&(x, y)| {
                        let i = (y * 1920 + x) * 4;
                        format!("({x},{y}) got {:?} want {:?}", &pm.data()[i..i + 4], &reference.data()[i..i + 4])
                    })
                    .collect();
                panic!("frame {:?}: {} px differ in x {x0}..{x1}, y {y0}..{y1}\n{}", s.cursor, diffs.len(), sample.join("\n"));
            }
            prev = cur;
        }
    }

    /// Right output of two side by side, selection dragged from the left one: the part on
    /// this output is undimmed, the size label stays on the left output, and no border is
    /// drawn along the seam.
    #[test]
    fn selection_across_outputs() {
        let shot = shot();
        let theme = Theme::default();
        let text = Text::load("sans-serif").unwrap();
        let backdrop = Backdrop::new(&shot, 1920, 1080, &theme);
        let s = Scene {
            theme: &theme,
            text: &text,
            backdrop: &backdrop,
            shot: &shot,
            cursor: Some((180.0, 150.0)),
            selection: Some(Rect::new(-120.0, 100.0, 300.0, 50.0)), // starts 120 px into the left output
            hover: None,
            label_area: Rect::new(-1920.0, 0.0, 1920.0, 1080.0),
            magnifier: false,
        };
        let its = items(&s);
        let label = its.iter().find(|i| matches!(i, Item::Label { text, .. } if text.contains('×'))).unwrap();
        assert!(bounds(&s, label).clip(1920, 1080).is_empty(), "label belongs to the other output");
        let pm = full(&s, &its);
        let px = |x: usize, y: usize| pm.data()[(y * 1920 + x) * 4..][..4].to_vec();
        let bright = |x: usize, y: usize| shot.image.pixel(x as i64, y as i64).unwrap().to_vec();
        assert_eq!(px(0, 125), bright(0, 125), "selected pixels at the seam are not covered by a border");
        assert_eq!(px(100, 125), bright(100, 125));
        assert_ne!(px(100, 300), bright(100, 300), "outside the selection stays dimmed");
    }

    /// `cargo test --release overlay_frame_time -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn overlay_frame_time() {
        let shot = shot();
        let theme = Theme::default();
        let text = Text::load("sans-serif").unwrap();
        let backdrop = Backdrop::new(&shot, 1920, 1080, &theme);
        let mut canvas = vec![0u8; 1920 * 1080 * 4];
        for (name, dragging) in [("crosshair+magnifier", false), ("dragging", true)] {
            let n = 300;
            let (mut full_t, mut part_t, mut px) = (0.0, 0.0, 0i64);
            let mut prev: Option<Vec<Item>> = None;
            for i in 0..n {
                let c = (400.0 + i as f64 * 2.0, 300.0 + i as f64);
                let s = Scene {
                    theme: &theme,
                    text: &text,
                    backdrop: &backdrop,
                    shot: &shot,
                    cursor: Some(c),
                    selection: dragging.then(|| Rect::from_points((300.0, 200.0), c)),
                    hover: None,
                    label_area: Rect::new(0.0, 0.0, 1920.0, 1080.0),
                    magnifier: true,
                };
                let cur = items(&s);
                let t0 = Instant::now();
                let pm = PixmapMut::from_bytes(&mut canvas, 1920, 1080).unwrap();
                paint_region(&s, &cur, &mut Target { pm, ox: 0, oy: 0 });
                full_t += t0.elapsed().as_secs_f64();
                if let Some(p) = &prev {
                    let t1 = Instant::now();
                    let pb: Vec<IRect> = p.iter().map(|i| bounds(&s, i)).collect();
                    for r in normalize(&damage(&s, p, &pb, &cur), 1920, 1080) {
                        let mut part = Pixmap::new(r.w as u32, r.h as u32).unwrap();
                        paint_region(&s, &cur, &mut Target { pm: part.as_mut(), ox: r.x, oy: r.y });
                        blit(&part, &mut canvas, 1920, r);
                        px += r.area();
                    }
                    part_t += t1.elapsed().as_secs_f64();
                }
                prev = Some(cur);
            }
            println!(
                "{name}: full {:.2} ms/frame, damaged-only {:.3} ms/frame, {:.1}% of the surface per frame",
                full_t * 1000.0 / n as f64,
                part_t * 1000.0 / (n - 1) as f64,
                px as f64 * 100.0 / ((n - 1) as f64 * 1920.0 * 1080.0)
            );
        }
    }
}
