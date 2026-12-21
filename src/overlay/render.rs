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

use super::editor::{BTN, Hit, Mode, Toolbar};
use crate::annotate::{self, Annotation, FxCache, Tool};
use crate::capture::OutputShot;
use crate::text::Text;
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
    pub fn around(r: Rect, pad: f64) -> Self {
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

    fn intersection(&self, o: &IRect) -> Option<IRect> {
        let x0 = self.x.max(o.x);
        let y0 = self.y.max(o.y);
        let x1 = (self.x + self.w).min(o.x + o.w);
        let y1 = (self.y + self.h).min(o.y + o.h);
        (x1 > x0 && y1 > y0).then(|| IRect::new(x0, y0, x1 - x0, y1 - y0))
    }

    /// The parts of `self` outside `o` (up to four strips).
    fn minus(&self, o: &IRect) -> Vec<IRect> {
        let Some(i) = self.intersection(o) else { return vec![*self] };
        let (x1, y1) = (self.x + self.w, self.y + self.h);
        let (ix1, iy1) = (i.x + i.w, i.y + i.h);
        [
            IRect::new(self.x, self.y, self.w, i.y - self.y),
            IRect::new(self.x, iy1, self.w, y1 - iy1),
            IRect::new(self.x, i.y, i.x - self.x, i.h),
            IRect::new(ix1, i.y, x1 - ix1, i.h),
        ]
        .into_iter()
        .filter(|r| !r.is_empty())
        .collect()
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

/// Static per-output layers: the picture as the view shows it, plain and dimmed.
pub struct Backdrop {
    /// The unzoomed picture at the surface's size. Never changes, so blur and pixelate
    /// patches computed from it stay cached while the view zooms and pans.
    pub content: Pixmap,
    pub bright: Pixmap,
    pub dim: Pixmap,
    view: View,
    dim_lut: [[u8; 256]; 4],
}

/// Zoom of one output's picture: a content point `p` (output-local logical
/// coordinates) shows at `p × z + (tx, ty)` on the surface. UI (toolbar, pills,
/// crosshair, magnifier) is not zoomed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct View {
    pub z: f64,
    pub tx: f64,
    pub ty: f64,
}

impl View {
    pub const IDENTITY: View = View { z: 1.0, tx: 0.0, ty: 0.0 };

    pub fn is_identity(&self) -> bool {
        *self == View::IDENTITY
    }

    pub fn point(&self, p: (f64, f64)) -> (f64, f64) {
        (p.0 * self.z + self.tx, p.1 * self.z + self.ty)
    }

    /// Screen point → content point.
    pub fn inv(&self, p: (f64, f64)) -> (f64, f64) {
        ((p.0 - self.tx) / self.z, (p.1 - self.ty) / self.z)
    }

    pub fn rect(&self, r: Rect) -> Rect {
        let (x, y) = self.point((r.x, r.y));
        Rect::new(x, y, r.w * self.z, r.h * self.z)
    }

    /// Zoomed by `factor` around screen point `at` (which keeps showing the same content),
    /// kept so the picture still fills a `w`×`h` surface. Zoom stays within 1..=`MAX_ZOOM`.
    pub fn zoomed_at(&self, at: (f64, f64), factor: f64, w: f64, h: f64) -> View {
        let z = (self.z * factor).clamp(1.0, MAX_ZOOM);
        let c = self.inv(at);
        let tx = (at.0 - c.0 * z).clamp(w - w * z, 0.0);
        let ty = (at.1 - c.1 * z).clamp(h - h * z, 0.0);
        if z == 1.0 { View::IDENTITY } else { View { z, tx, ty } }
    }
}

/// Largest overlay zoom.
pub const MAX_ZOOM: f64 = 32.0;

impl Backdrop {
    pub fn new(shot: &OutputShot, w: u32, h: u32, theme: &Theme, view: View) -> Backdrop {
        let img = &shot.image;
        let content = if (img.width, img.height) == (w, h) {
            Pixmap::from_vec(img.data.clone(), IntSize::from_wh(w, h).unwrap()).unwrap()
        } else {
            // Output scale ≠ 1: the overlay is drawn at logical size.
            let src = Pixmap::from_vec(img.data.clone(), IntSize::from_wh(img.width, img.height).unwrap()).unwrap();
            let mut pm = Pixmap::new(w, h).unwrap();
            let t = Transform::from_scale(w as f32 / img.width as f32, h as f32 / img.height as f32);
            pm.draw_pixmap(0, 0, src.as_ref(), &PixmapPaint { quality: FilterQuality::Bicubic, ..Default::default() }, t, None);
            pm
        };
        let mut b = Backdrop {
            bright: content.clone(),
            dim: content.clone(),
            content,
            // Not a real view: the first set_view below always fills the layers.
            view: View { z: 0.0, tx: 0.0, ty: 0.0 },
            dim_lut: dim_lut(theme.dim),
        };
        b.set_view(shot, view);
        b
    }

    /// Redraws the layers for another view, in place (every Ctrl+drag pan step and every
    /// zoom step lands here, so it reuses the buffers and runs on all cores).
    /// False if the view is the same (nothing redrawn).
    pub fn set_view(&mut self, shot: &OutputShot, view: View) -> bool {
        if view == self.view {
            return false;
        }
        self.view = view;
        let (w, h) = (self.bright.width(), self.bright.height());
        let lut = &self.dim_lut;
        let stride = w as usize * 4;
        if view.is_identity() {
            let src = self.content.data();
            par_rows2(self.bright.data_mut(), self.dim.data_mut(), stride, h as usize, |y0, bright, dim| {
                let n = bright.len();
                bright.copy_from_slice(&src[y0 * stride..][..n]);
                for (d, s) in dim.chunks_exact_mut(4).zip(bright.chunks_exact(4)) {
                    d.copy_from_slice(&[lut[0][s[0] as usize], lut[1][s[1] as usize], lut[2][s[2] as usize], lut[3][s[3] as usize]]);
                }
            });
            return true;
        }
        // Zoomed: physical pixels → content → surface. From 2× up every pixel is a crisp
        // square (for looking closely), below that a smooth (bilinear) resample.
        let img = &shot.image;
        let (sw, sh) = (img.width as usize, img.height as usize);
        let k = view.z * w as f64 / sw as f64;
        let nearest = view.z >= 2.0;
        // Per column / row: the two source pixels and the weight (0..=256) of the second.
        let axis = |n: u32, t: f64, len: usize| -> Vec<(usize, usize, u32)> {
            (0..n)
                .map(|i| {
                    let p = (i as f64 + 0.5 - t) / k;
                    if nearest {
                        let a = (p.floor().max(0.0) as usize).min(len - 1);
                        (a, a, 0)
                    } else {
                        let p = (p - 0.5).max(0.0);
                        let a = (p.floor() as usize).min(len - 1);
                        (a, (a + 1).min(len - 1), ((p - a as f64) * 256.0).round().min(256.0) as u32)
                    }
                })
                .collect()
        };
        let (cols, rows) = (axis(w, view.tx, sw), axis(h, view.ty, sh));
        let src = &img.data;
        par_rows2(self.bright.data_mut(), self.dim.data_mut(), stride, h as usize, |y0, bright, dim| {
            let px4 = |row: usize, c: usize| u32::from_le_bytes(src[(row * sw + c) * 4..][..4].try_into().unwrap());
            // Source rows resampled across the surface's columns, kept while the next
            // surface rows still read them (two at a time for bilinear).
            let hrow = |r: usize, out: &mut Vec<u32>| {
                out.clear();
                out.extend(cols.iter().map(|&(c0, c1, fx)| if nearest { px4(r, c0) } else { lerp4(px4(r, c0), px4(r, c1), fx) }));
            };
            let (mut top, mut bottom) = ((usize::MAX, Vec::with_capacity(w as usize)), (usize::MAX, Vec::with_capacity(w as usize)));
            let lines = bright.chunks_exact_mut(stride).zip(dim.chunks_exact_mut(stride));
            for (dy, (out, out_dim)) in lines.enumerate() {
                let (r0, r1, fy) = rows[y0 + dy];
                if top.0 != r0 {
                    if bottom.0 == r0 {
                        std::mem::swap(&mut top, &mut bottom);
                    } else {
                        hrow(r0, &mut top.1);
                        top.0 = r0;
                    }
                }
                if !nearest && bottom.0 != r1 {
                    hrow(r1, &mut bottom.1);
                    bottom.0 = r1;
                }
                for (i, (px, pd)) in out.chunks_exact_mut(4).zip(out_dim.chunks_exact_mut(4)).enumerate() {
                    let v = if nearest || fy == 0 { top.1[i] } else { lerp4(top.1[i], bottom.1[i], fy) }.to_le_bytes();
                    px.copy_from_slice(&v);
                    pd.copy_from_slice(&[lut[0][v[0] as usize], lut[1][v[1] as usize], lut[2][v[2] as usize], lut[3][v[3] as usize]]);
                }
            }
        });
        true
    }
}

/// `p + (q - p) × w / 256` on all four 8-bit channels of a pixel (w in 0..=256).
#[inline]
fn lerp4(p: u32, q: u32, w: u32) -> u32 {
    const M: u32 = 0x00ff_00ff;
    let lane = |p: u32, q: u32| ((p * (256 - w) + q * w + 0x0080_0080) >> 8) & M;
    lane(p & M, q & M) | (lane((p >> 8) & M, (q >> 8) & M) << 8)
}

/// Per channel (BGRA, premultiplied): a pixel value under a layer of colour `c`.
fn dim_lut(c: Color) -> [[u8; 256]; 4] {
    let a = c.a as u32;
    // Premultiplied colour; its alpha stays `a` (the result is opaque over an opaque shot).
    let over = [(c.b as u32 * a + 127) / 255, (c.g as u32 * a + 127) / 255, (c.r as u32 * a + 127) / 255, a];
    std::array::from_fn(|ch| std::array::from_fn(|v| (over[ch] + (v as u32 * (255 - a) + 127) / 255) as u8))
}

/// Runs `f(first_row, a_rows, b_rows)` over matching bands of two same-sized images on
/// all cores.
fn par_rows2(a: &mut [u8], b: &mut [u8], stride: usize, rows: usize, f: impl Fn(usize, &mut [u8], &mut [u8]) + Sync) {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(16);
    let per = rows.div_ceil(threads).max(1);
    std::thread::scope(|s| {
        for (i, (ba, bb)) in a[..rows * stride].chunks_mut(per * stride).zip(b[..rows * stride].chunks_mut(per * stride)).enumerate() {
            let f = &f;
            s.spawn(move || f(i * per, ba, bb));
        }
    });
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
    /// Picture pixels across the magnifier; None hides it.
    pub magnifier: Option<u32>,
    /// Edit mode (toolbar and annotations), in this surface's coordinates.
    pub edit: Option<EditView>,
    pub fx: &'a FxCache,
    /// Zoom of this output's picture. `selection`, `hover`, the edit view's annotations
    /// and outline are content coordinates; `cursor`, `label_area` and the toolbar are
    /// on the surface.
    pub view: View,
    /// Paint only what lies above the picture, on a transparent target: the graphics
    /// card draws the picture, its dimming and the undimmed area ([`super::gpu`]).
    pub layer_only: bool,
}

/// What edit mode shows on one surface.
pub struct EditView {
    pub annotations: Vec<Annotation>,
    /// The text annotation being typed, for the caret.
    pub typing: Option<Annotation>,
    pub toolbar: ToolbarView,
    /// Hint line for drawing tools; None keeps the selection hints.
    pub hint: Option<String>,
    /// Dashed frame around the shape that Move would grab.
    pub outline: Option<Rect>,
}

/// Everything the toolbar's pixels depend on.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolbarView {
    pub tb: Toolbar,
    pub hover: Option<Hit>,
    pub mode: Mode,
    pub swatch: usize,
    pub swatches: Vec<Color>,
    pub can_undo: bool,
    pub can_redo: bool,
    /// Cursor toggle: Some(on) when the pointer can be put into the capture.
    pub cursor: Option<bool>,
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
    /// Undimmed area under a selection or hovered window (below the drawings).
    Reveal(Rect),
    /// Selection border and handles (above the drawings).
    Selection(Rect),
    /// Tint and border of the window under the cursor (above the drawings).
    Hover(Rect),
    /// Text pill at a fixed spot.
    Label { text: String, x: f32, y: f32, bg: Color, fg: Color, border: Option<Color>, size: f32 },
    HLine(f32),
    VLine(f32),
    /// Drawn next to the pointer (`cx`, `cy`), showing the picture around (`sx`, `sy`)
    /// (the same point unless zoomed).
    Magnifier { cx: f64, cy: f64, sx: f64, sy: f64, pixels: u32 },
    Annot(Annotation),
    Caret { x: f32, y: f32, h: f32, color: Color },
    /// Dashed frame around a shape; `handles` adds corner squares (resize mode).
    Outline { r: Rect, handles: bool },
    Toolbar(ToolbarView),
}

/// The frame as items.
pub fn items(s: &Scene) -> Vec<Item> {
    let mut out = Vec::new();
    let t = s.theme;
    let scale = s.shot.scale();
    let (w, h) = s.size();

    // Layers: undimmed area, drawings, then the frame and its size pill on top, so
    // drawings never cover the selection's border.
    // Content geometry goes through the zoom; sizes in labels stay the picture's own.
    let v = s.view;
    let sel = s.selection.filter(|r| r.w >= 1.0 && r.h >= 1.0);
    let hover = if sel.is_none() { s.hover } else { None };
    if let Some(r) = sel.or(hover.map(|w| w.rect)) {
        out.push(Item::Reveal(v.rect(r)));
    }

    if let Some(edit) = &s.edit {
        let zoom = |a: &Annotation| if v.is_identity() { a.clone() } else { a.zoomed(v.z, v.tx, v.ty) };
        for a in &edit.annotations {
            out.push(Item::Annot(zoom(a)));
        }
        if let Some(typing) = &edit.typing {
            if let a @ Annotation { shape: annotate::Shape::Text { at, text }, .. } = &zoom(typing) {
                let (w, asc, desc) = s.text.bold().measure(text, a.size);
                out.push(Item::Caret { x: (at.0 as f32 + w + 1.0).round(), y: at.1 as f32, h: asc + desc, color: a.color });
            }
        }
        if let Some(r) = edit.outline {
            out.push(Item::Outline { r: v.rect(r), handles: edit.toolbar.mode == Mode::Resize });
        }
    }

    if let Some(sel) = sel {
        out.push(Item::Selection(v.rect(sel)));
        let label = format!("{} × {}", (sel.w * scale).round(), (sel.h * scale).round());
        out.push(tag(s, label, v.rect(sel), s.label_area));
    } else if let Some(win) = hover {
        out.push(Item::Hover(v.rect(win.rect)));
        let name = if win.title.is_empty() { win.app_id.as_str() } else { win.title.as_str() };
        let label = format!("{}  ·  {} × {}", ellipsize(name, 48), (win.rect.w * scale).round(), (win.rect.h * scale).round());
        out.push(tag(s, label, v.rect(win.rect), Rect::new(0.0, 0.0, w as f64, h as f64)));
    }

    if let Some((cx, cy)) = s.cursor {
        if s.selection.is_none() && t.crosshair_lines {
            out.push(Item::HLine(cy.floor() as f32));
            out.push(Item::VLine(cx.floor() as f32));
        }
        if let (Some(pixels), true) = (s.magnifier, t.magnifier.enabled) {
            // Shown at the pointer, reading the picture under it.
            let (sx, sy) = v.inv((cx, cy));
            out.push(Item::Magnifier { cx, cy, sx, sy, pixels });
        }
    }

    if let Some(edit) = &s.edit {
        out.push(Item::Toolbar(edit.toolbar.clone()));
        if let Some(hit) = edit.toolbar.hover {
            if let Some((_, r)) = edit.toolbar.tb.buttons.iter().find(|(h, _)| *h == hit) {
                let text = hit.tooltip();
                let size = t.font.size + 4.0;
                let (pw, ph) = pill_size_at(s, &text, size);
                let tb = edit.toolbar.tb.rect;
                // Centred under the button (the toolbar starts at the top), above if no room.
                let mut y = (tb.y + tb.h) as f32 + 8.0;
                if y + ph > h as f32 {
                    y = tb.y as f32 - ph - 8.0;
                }
                // Kept within the toolbar's width, not this surface's: on a monitor without
                // the toolbar the tip then stays off-screen instead of being pulled onto it.
                let (tx0, tx1) = (tb.x as f32, (tb.x + tb.w) as f32);
                let x = ((r.x + r.w / 2.0) as f32 - pw / 2.0).round().clamp(tx0, (tx1 - pw).max(tx0));
                out.push(Item::Label {
                    text,
                    x,
                    y: y.round(),
                    bg: panel_bg(t).with_alpha(0.96),
                    fg: t.on_surface,
                    border: Some(t.on_surface.with_alpha(0.16)),
                    size,
                });
            }
        }
    }

    if t.hints {
        let owned;
        let text = match s.edit.as_ref().and_then(|e| e.hint.clone()) {
            Some(h) => {
                owned = h;
                owned.as_str()
            }
            None => hints(),
        };
        let (pw, ph) = pill_size(s, text);
        let x = (w as f32 - pw) / 2.0;
        let y = h as f32 - ph - 24.0;
        // Fade out when the cursor comes near, so it never hides what you are selecting.
        let near = s.cursor.is_some_and(|(_, cy)| cy as f32 > y - 60.0);
        let a = if near { 0.25 } else { 1.0 };
        out.push(Item::Label {
            text: text.into(),
            x,
            y,
            bg: t.surface.with_alpha(a),
            fg: t.on_surface.with_alpha(a),
            border: None,
            size: t.font.size,
        });
    }
    out
}

/// Pixels an item can touch (anti-aliasing included).
pub fn bounds(s: &Scene, item: &Item) -> IRect {
    let t = s.theme;
    let (w, h) = s.size();
    match item {
        Item::Reveal(r) => IRect::around(r.rounded(), 0.0),
        Item::Selection(r) => IRect::around(*r, (t.border_width.max(0.0) as f64).max(t.handle_size as f64 / 2.0 + 1.0) + 2.0),
        Item::Hover(r) => IRect::around(*r, t.border_width.max(0.0) as f64 + 2.0),
        Item::Label { text, x, y, size, .. } => {
            let (pw, ph) = pill_size_at(s, text, *size);
            IRect::around(Rect::new(*x as f64, *y as f64, pw as f64, ph as f64), 2.0)
        }
        Item::HLine(y) => IRect::new(0, *y as i32, w as i32, 1),
        Item::VLine(x) => IRect::new(*x as i32, 0, 1, h as i32),
        Item::Magnifier { cx, cy, sx, sy, pixels } => {
            let m = magnifier_layout(s, *cx, *cy, *sx, *sy, *pixels);
            IRect::around(m.bounds, t.border_width.max(1.0) as f64 + 2.0)
        }
        // Zoomed blur / pixelate snap to whole content pixels: up to one zoomed pixel more.
        Item::Annot(a) if matches!(a.shape, annotate::Shape::Blur { .. } | annotate::Shape::Pixelate { .. } | annotate::Shape::Cut { .. }) => IRect::around(a.bounds(s.text), 1.0 + s.view.z.ceil()),
        Item::Annot(a) => IRect::around(a.bounds(s.text), 1.0),
        Item::Caret { x, y, h, .. } => IRect::around(Rect::new(*x as f64, *y as f64, 2.0, *h as f64), 1.0),
        Item::Outline { r, .. } => IRect::around(*r, 6.0),
        Item::Toolbar(v) => IRect::around(v.tb.rect, 3.0),
    }
}

/// Areas to repaint between two frames: every item that appeared, vanished or changed.
/// `prev_bounds` are the bounds `prev` had when it was painted.
///
/// The selection's bright area and frame are big but change only near their edges while
/// the selection is dragged: for those, only what differs is repainted (a big selection
/// would otherwise repaint, and send to the compositor, its whole area every frame).
pub fn damage(s: &Scene, prev: &[Item], prev_bounds: &[IRect], cur: &[Item]) -> Vec<IRect> {
    let mut out = Vec::new();
    let reveal = |items: &[Item]| items.iter().find_map(|i| if let Item::Reveal(r) = i { Some(*r) } else { None });
    let frame = |items: &[Item]| items.iter().find_map(|i| if let Item::Selection(r) = i { Some(*r) } else { None });
    let changed = |a: Option<Rect>, b: Option<Rect>| match (a, b) {
        (Some(a), Some(b)) if a != b => Some((a, b)),
        _ => None,
    };
    let reveal_pair = changed(reveal(prev), reveal(cur));
    let frame_pair = changed(frame(prev), frame(cur));
    let edge_only = |it: &Item| match it {
        Item::Reveal(_) => reveal_pair.is_some(),
        Item::Selection(_) => frame_pair.is_some(),
        _ => false,
    };
    for (it, b) in prev.iter().zip(prev_bounds) {
        if !cur.contains(it) && !edge_only(it) {
            out.push(*b);
        }
    }
    for it in cur {
        if !prev.contains(it) && !edge_only(it) {
            out.push(bounds(s, it));
        }
    }
    if let Some((a, b)) = reveal_pair {
        let (a, b) = (IRect::around(a.rounded(), 0.0), IRect::around(b.rounded(), 0.0));
        out.extend(a.minus(&b));
        out.extend(b.minus(&a));
    }
    if let Some((a, b)) = frame_pair {
        for r in [a, b] {
            let outer = bounds(s, &Item::Selection(r));
            // Inside the frame by as much as it reaches outside: untouched by it.
            let pad = (r.x - outer.x as f64).max(0.0);
            let inner = IRect::new(
                (r.x + pad).ceil() as i32,
                (r.y + pad).ceil() as i32,
                ((r.x + r.w - pad).floor() - (r.x + pad).ceil()) as i32,
                ((r.y + r.h - pad).floor() - (r.y + pad).ceil()) as i32,
            );
            if inner.is_empty() { out.push(outer) } else { out.extend(outer.minus(&inner)) }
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
        if let Some(f) = p.and_then(|p| annotate::stroke_at(p, stroke, self.ox, self.oy)) {
            self.pm.fill_path(&f, paint, FillRule::Winding, Transform::identity(), None);
        }
    }
}

/// Paints the target's area of the frame: backdrop first, then every item touching it.
/// Nothing outside the target is drawn.
pub fn paint_region(s: &Scene, items: &[Item], tg: &mut Target) {
    let region = IRect::new(tg.ox, tg.oy, tg.pm.width() as i32, tg.pm.height() as i32);
    if !s.layer_only {
        copy_rect(&s.backdrop.dim, tg, region);
    }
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
    if tr.w as usize == tw && tw == sw && tr.h > 256 {
        // Whole rows (a full repaint): one block, copied on all cores.
        let (d0, s0) = (tr.y as usize * tw * 4, sy * sw * 4);
        let len = tr.h as usize * tw * 4;
        let stride = tw * 4;
        annotate::par_rows(&mut dst[d0..d0 + len], stride, tr.h as usize, |y, band| {
            band.copy_from_slice(&src[s0 + y * stride..][..band.len()]);
        });
        return;
    }
    for row in 0..tr.h as usize {
        let s0 = ((sy + row) * sw + sx) * 4;
        let d0 = ((tr.y as usize + row) * tw + tr.x as usize) * 4;
        dst[d0..d0 + n].copy_from_slice(&src[s0..s0 + n]);
    }
}

/// Extra pixels painted around each damaged rect and then discarded: tiny-skia
/// anti-aliases shapes cut by the pixmap edge slightly differently right at that edge.
const MARGIN: i32 = 8;

/// Repaints `r` of a `w`×`h` surface into `dst` (a surface-sized BGRA buffer).
pub fn repaint(s: &Scene, items: &[Item], r: IRect, dst: &mut [u8], w: u32, h: u32) {
    let big = IRect::new(r.x - MARGIN, r.y - MARGIN, r.w + 2 * MARGIN, r.h + 2 * MARGIN).clip(w, h);
    let Some(mut part) = Pixmap::new(big.w as u32, big.h as u32) else { return };
    paint_region(s, items, &mut Target { pm: part.as_mut(), ox: big.x, oy: big.y });
    let n = r.w as usize * 4;
    for row in 0..r.h as usize {
        let sy = (r.y - big.y) as usize + row;
        let s0 = (sy * big.w as usize + (r.x - big.x) as usize) * 4;
        let d0 = ((r.y as usize + row) * w as usize + r.x as usize) * 4;
        dst[d0..d0 + n].copy_from_slice(&part.data()[s0..s0 + n]);
    }
}

fn paint_item(s: &Scene, item: &Item, tg: &mut Target, region: IRect) {
    let t = s.theme;
    match item {
        Item::Reveal(_) if s.layer_only => {}
        Item::Reveal(r) => reveal(s, tg, *r, region),
        Item::Selection(r) => {
            outline(tg, *r, t);
            handles(tg, *r, t);
        }
        Item::Hover(r) => {
            fill(tg, *r, t.window_highlight());
            outline(tg, *r, t);
        }
        Item::Label { text, x, y, bg, fg, border, size } => pill_styled(s, tg, text, *x, *y, *bg, *fg, *border, *size),
        Item::HLine(y) => {
            let w = s.size().0 as f32;
            tg.fill_rect(tg.rect(0.0, *y, w, 1.0), &paint(t.crosshair()));
        }
        Item::VLine(x) => {
            let h = s.size().1 as f32;
            tg.fill_rect(tg.rect(*x, 0.0, 1.0, h), &paint(t.crosshair()));
        }
        Item::Magnifier { cx, cy, sx, sy, pixels } => magnifier(s, tg, *cx, *cy, *sx, *sy, *pixels),
        Item::Annot(a) => {
            let (ox, oy) = (tg.ox, tg.oy);
            let v = s.view;
            let origin = (s.shot.logical.x.round() as i32, s.shot.logical.y.round() as i32);
            if !v.is_identity() {
                // Blur / pixelate come from the unzoomed picture, cached while panning.
                let a = a.zoomed(1.0 / v.z, -v.tx / v.z, -v.ty / v.z);
                if annotate::paint_fx_zoomed(&a, &mut tg.pm, ox, oy, &s.backdrop.content, s.fx, origin, v.z, (v.tx, v.ty)) {
                    return;
                }
            }
            let mut cv = annotate::Canvas { pm: &mut tg.pm, scale: 1.0, ox, oy, origin };
            annotate::paint(a, &mut cv, s.text, &s.backdrop.content, s.fx);
        }
        Item::Caret { x, y, h, color } => tg.fill_rect(tg.rect(*x, *y, 1.5, *h), &paint(*color)),
        Item::Outline { r, handles } => {
            let dash = tiny_skia::StrokeDash::new(vec![5.0, 4.0], 0.0);
            let stroke = Stroke { width: 1.5, dash, ..Default::default() };
            let path = rounded(r.x as f32, r.y as f32, r.w as f32, r.h as f32, 4.0);
            tg.stroke_path(path, &paint(s.theme.accent), &stroke);
            if *handles {
                for (x, y) in [(r.x, r.y), (r.x + r.w, r.y), (r.x, r.y + r.h), (r.x + r.w, r.y + r.h)] {
                    let sq = rounded(x as f32 - 4.0, y as f32 - 4.0, 8.0, 8.0, 2.0);
                    tg.fill_path(sq.clone(), &paint(s.theme.accent));
                    tg.stroke_path(sq, &paint(s.theme.on_accent), &Stroke { width: 1.0, ..Default::default() });
                }
            }
        }
        Item::Toolbar(v) => toolbar(s, tg, v),
    }
}

/// The editing toolbar: translucent, accent-tinted panel with icon buttons.
fn toolbar(s: &Scene, tg: &mut Target, v: &ToolbarView) {
    let t = s.theme;
    let r = v.tb.rect;
    let (x, y, w, h) = (r.x as f32, r.y as f32, r.w as f32, r.h as f32);
    let panel = rounded(x, y, w, h, 12.0);
    tg.fill_path(panel.clone(), &paint(panel_bg(t).with_alpha(0.88)));
    tg.fill_path(panel, &paint(t.accent.with_alpha(0.05)));
    let edge = rounded(x + 0.75, y + 0.75, w - 1.5, h - 1.5, 11.25);
    tg.stroke_path(edge, &paint(t.accent.with_alpha(0.55)), &Stroke { width: 1.5, ..Default::default() });

    for sx in &v.tb.seps {
        tg.fill_rect(tg.rect(*sx as f32, y + 12.0, 1.0, h - 24.0), &paint(t.on_surface.with_alpha(0.18)));
    }
    let ink = t.on_surface;
    for (hit, b) in &v.tb.buttons {
        let (bx, by, bw, bh) = (b.x as f32, b.y as f32, b.w as f32, b.h as f32);
        let hovered = v.hover == Some(*hit);
        match hit {
            Hit::Grip => {
                let dot = paint(ink.with_alpha(if hovered { 0.85 } else { 0.5 }));
                for (dx, dy) in [(5.0, 9.0), (11.0, 9.0), (5.0, 16.0), (11.0, 16.0), (5.0, 23.0), (11.0, 23.0)] {
                    let mut pb = PathBuilder::new();
                    pb.push_circle(bx + dx, by + dy, 1.6);
                    tg.fill_path(pb.finish(), &dot);
                }
            }
            Hit::Swatch(i) => {
                let c = v.swatches[*i];
                let (cx, cy) = (bx + bw / 2.0, by + bh / 2.0);
                if v.swatch == *i {
                    let mut ring = PathBuilder::new();
                    ring.push_circle(cx, cy, 11.0);
                    tg.stroke_path(ring.finish(), &paint(t.accent), &Stroke { width: 2.0, ..Default::default() });
                }
                let mut pb = PathBuilder::new();
                pb.push_circle(cx, cy, if hovered { 8.5 } else { 7.5 });
                let dot = pb.finish();
                tg.fill_path(dot.clone(), &paint(c));
                tg.stroke_path(dot, &paint(ink.with_alpha(0.45)), &Stroke { width: 1.0, ..Default::default() });
            }
            _ => {
                let active = match hit {
                    Hit::Tool(tool) => v.mode == Mode::Draw(*tool),
                    Hit::Select => v.mode == Mode::Select,
                    Hit::Move => v.mode == Mode::Move,
                    Hit::Resize => v.mode == Mode::Resize,
                    Hit::Cursor => v.cursor == Some(true),
                    _ => false,
                };
                let disabled = (*hit == Hit::Undo && !v.can_undo)
                    || (*hit == Hit::Redo && !v.can_redo)
                    || (*hit == Hit::Cursor && v.cursor.is_none());
                let bg = rounded(bx, by, bw, bh, 8.0);
                if active {
                    tg.fill_path(bg, &paint(t.accent));
                } else if hovered && !disabled {
                    tg.fill_path(bg, &paint(t.accent.with_alpha(0.28)));
                }
                let color = if active {
                    t.on_accent
                } else if disabled {
                    ink.with_alpha(0.3)
                } else {
                    ink
                };
                icon(tg, *hit, bx + BTN as f32 / 2.0, by + BTN as f32 / 2.0, color);
            }
        }
    }
}

/// Toolbar icon centred at (cx, cy), drawn with simple vector strokes.
fn icon(tg: &mut Target, hit: Hit, cx: f32, cy: f32, c: Color) {
    let line = Stroke { width: 1.8, line_cap: tiny_skia::LineCap::Round, line_join: tiny_skia::LineJoin::Round, ..Default::default() };
    let p = paint(c);
    let seg = |pts: &[(f32, f32)]| {
        let mut pb = PathBuilder::new();
        pb.move_to(cx + pts[0].0, cy + pts[0].1);
        for q in &pts[1..] {
            pb.line_to(cx + q.0, cy + q.1);
        }
        pb.finish()
    };
    match hit {
        Hit::Tool(Tool::Rect) => tg.stroke_path(rounded(cx - 8.0, cy - 6.0, 16.0, 12.0, 2.0), &p, &line),
        Hit::Tool(Tool::Ellipse) => tg.stroke_path(SkRect::from_xywh(cx - 8.0, cy - 6.0, 16.0, 12.0).and_then(PathBuilder::from_oval), &p, &line),
        Hit::Tool(Tool::Arrow) => {
            tg.stroke_path(seg(&[(-7.0, 7.0), (5.0, -5.0)]), &p, &line);
            let mut head = PathBuilder::new();
            head.move_to(cx + 8.0, cy - 8.0);
            head.line_to(cx + 6.5, cy + 0.5);
            head.line_to(cx - 0.5, cy - 6.5);
            head.close();
            tg.fill_path(head.finish(), &p);
        }
        Hit::Tool(Tool::Line) => tg.stroke_path(seg(&[(-7.0, 7.0), (7.0, -7.0)]), &p, &line),
        Hit::Tool(Tool::Cut) => {
            // A dashed hole and the piece moved out of it.
            let dash = Stroke { width: 1.5, dash: tiny_skia::StrokeDash::new(vec![2.5, 2.0], 0.0), ..Default::default() };
            tg.stroke_path(rounded(cx - 8.5, cy - 8.5, 10.0, 10.0, 1.0), &p, &dash);
            tg.fill_path(rounded(cx - 2.0, cy - 2.0, 10.5, 10.5, 1.5), &p);
        }
        Hit::Tool(Tool::Ruler) => {
            // A ruler with marks along its top edge.
            tg.stroke_path(rounded(cx - 9.0, cy - 4.5, 18.0, 9.0, 1.5), &p, &line);
            let thin = Stroke { width: 1.5, ..Default::default() };
            for (x, len) in [(-5.0, 3.5), (-1.5, 2.0), (2.0, 3.5), (5.5, 2.0)] {
                tg.stroke_path(seg(&[(x, -4.5), (x, -4.5 + len)]), &p, &thin);
            }
        }
        Hit::Tool(Tool::Pen) => {
            let mut pb = PathBuilder::new();
            pb.move_to(cx - 8.0, cy + 4.0);
            pb.cubic_to(cx - 4.0, cy - 8.0, cx + 1.0, cy + 9.0, cx + 8.0, cy - 5.0);
            tg.stroke_path(pb.finish(), &p, &line);
        }
        Hit::Tool(Tool::Marker) => {
            let thick = Stroke { width: 6.0, line_cap: tiny_skia::LineCap::Square, ..Default::default() };
            tg.stroke_path(seg(&[(-6.0, 3.0), (6.0, 3.0)]), &paint(c.with_alpha(0.45)), &thick);
            tg.stroke_path(seg(&[(-2.0, 0.0), (4.0, -7.0), (7.0, -4.0), (1.0, 3.0)]), &p, &line);
        }
        Hit::Tool(Tool::Text) => {
            tg.stroke_path(seg(&[(-6.0, -7.0), (6.0, -7.0)]), &p, &line);
            tg.stroke_path(seg(&[(0.0, -7.0), (0.0, 7.0)]), &p, &line);
        }
        Hit::Tool(Tool::Step) => {
            let mut pb = PathBuilder::new();
            pb.push_circle(cx, cy, 7.5);
            tg.stroke_path(pb.finish(), &p, &line);
            tg.stroke_path(seg(&[(-2.0, -2.5), (0.5, -4.5), (0.5, 4.5)]), &p, &line);
        }
        Hit::Tool(Tool::Blur) => {
            for (r, a) in [(7.5, 0.22), (5.0, 0.45), (2.5, 1.0)] {
                let mut pb = PathBuilder::new();
                pb.push_circle(cx, cy, r);
                tg.fill_path(pb.finish(), &paint(c.with_alpha(a)));
            }
        }
        Hit::Tool(Tool::Pixelate) => {
            for j in 0..3 {
                for i in 0..3 {
                    let a = if (i + j) % 2 == 0 { 1.0 } else { 0.35 };
                    tg.fill_rect(tg.rect(cx - 7.5 + i as f32 * 5.0, cy - 7.5 + j as f32 * 5.0, 5.0, 5.0), &paint(c.with_alpha(a)));
                }
            }
        }
        Hit::Tool(Tool::Eraser) => {
            // An eraser block, tilted, with its sleeve filled; kept within the other
            // icons' height (y -8..7).
            let q = |x: f32, y: f32| (x * 0.9, y * 0.9 - 1.0);
            let body = [(-8.0, 3.0), (-1.0, -4.0), (5.0, 2.0), (-2.0, 9.0), (-5.0, 9.0), (-8.0, 6.0), (-8.0, 3.0)];
            tg.stroke_path(seg(&body.map(|(x, y)| q(x, y))), &p, &line);
            let mut tip = PathBuilder::new();
            for (i, (x, y)) in [(-1.0, -4.0), (3.0, -8.0), (9.0, -2.0), (5.0, 2.0)].into_iter().enumerate() {
                let (x, y) = q(x, y);
                if i == 0 { tip.move_to(cx + x, cy + y) } else { tip.line_to(cx + x, cy + y) }
            }
            tip.close();
            tg.fill_path(tip.finish(), &p);
            tg.stroke_path(seg(&[q(2.0, 9.0), q(8.0, 9.0)]), &p, &line);
        }
        Hit::Resize => {
            // Diagonal double arrow.
            tg.stroke_path(seg(&[(-6.5, 6.5), (6.5, -6.5)]), &p, &line);
            tg.stroke_path(seg(&[(0.5, -6.5), (6.5, -6.5), (6.5, -0.5)]), &p, &line);
            tg.stroke_path(seg(&[(-6.5, 0.5), (-6.5, 6.5), (-0.5, 6.5)]), &p, &line);
        }
        Hit::Cursor => {
            // A mouse pointer.
            let arrow = [(-5.0, -8.5), (-5.0, 5.5), (-1.6, 2.4), (1.0, 8.0), (3.6, 6.8), (1.0, 1.4), (5.6, 1.4), (-5.0, -8.5)];
            tg.stroke_path(seg(&arrow), &p, &line);
        }
        Hit::Undo | Hit::Redo => {
            let m = if hit == Hit::Undo { 1.0 } else { -1.0 };
            let mut pb = PathBuilder::new();
            pb.move_to(cx + 6.0 * m, cy + 6.0);
            pb.quad_to(cx + 7.0 * m, cy - 4.0, cx - 1.0 * m, cy - 4.0);
            pb.line_to(cx - 6.0 * m, cy - 4.0);
            tg.stroke_path(pb.finish(), &p, &line);
            tg.stroke_path(seg(&[(-2.5 * m, -8.0), (-6.5 * m, -4.0), (-2.5 * m, 0.0)]), &p, &line);
        }
        Hit::Move => {
            // Four-way arrow.
            tg.stroke_path(seg(&[(0.0, -8.0), (0.0, 8.0)]), &p, &line);
            tg.stroke_path(seg(&[(-8.0, 0.0), (8.0, 0.0)]), &p, &line);
            for (dx, dy) in [(0.0f32, -1.0f32), (0.0, 1.0), (-1.0, 0.0), (1.0, 0.0)] {
                let (tx, ty) = (8.0 * dx, 8.0 * dy);
                let (px, py) = (-dy * 3.0, dx * 3.0);
                tg.stroke_path(seg(&[(tx - dx * 3.0 + px, ty - dy * 3.0 + py), (tx, ty), (tx - dx * 3.0 - px, ty - dy * 3.0 - py)]), &p, &line);
            }
        }
        Hit::Select => {
            // Selection-corner brackets, like the frame and the app icon.
            for (sx, sy) in [(-1.0f32, -1.0f32), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
                tg.stroke_path(seg(&[(8.0 * sx, 3.0 * sy), (8.0 * sx, 8.0 * sy), (3.0 * sx, 8.0 * sy)]), &p, &line);
            }
            let mut dot = PathBuilder::new();
            dot.push_circle(cx, cy, 1.6);
            tg.fill_path(dot.finish(), &p);
        }
        Hit::Close => {
            tg.stroke_path(seg(&[(-6.0, -6.0), (6.0, 6.0)]), &p, &line);
            tg.stroke_path(seg(&[(6.0, -6.0), (-6.0, 6.0)]), &p, &line);
        }
        Hit::Grip | Hit::Panel | Hit::Swatch(_) => {}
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
    if !t.handles || s <= 0.0 {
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
    annotate::rounded(x, y, w, h, r)
}

/// Dark panel colour for the toolbar, tooltips and the size pill.
fn panel_bg(t: &Theme) -> Color {
    t.surface.opaque().darken(0.45)
}

/// Draws a text pill with its top-left at (x, y), in the theme's font size.
fn pill(s: &Scene, tg: &mut Target, text: &str, x: f32, y: f32, bg: Color, fg: Color) {
    pill_styled(s, tg, text, x, y, bg, fg, None, s.theme.font.size);
}

#[allow(clippy::too_many_arguments)]
fn pill_styled(s: &Scene, tg: &mut Target, text: &str, x: f32, y: f32, bg: Color, fg: Color, border: Option<Color>, size: f32) {
    let (tw, asc, desc) = s.text.measure(text, size);
    let (pw, ph) = pill_size_at(s, text, size);
    tg.fill_path(rounded(x, y, pw, ph, s.theme.corner_radius), &paint(bg));
    if let Some(b) = border {
        // Inset by half the line so the border stays inside the pill's bounds.
        let inner = rounded(x + 0.5, y + 0.5, pw - 1.0, ph - 1.0, s.theme.corner_radius);
        tg.stroke_path(inner, &paint(b), &Stroke { width: 1.0, ..Default::default() });
    }
    let pad_y = (ph - asc - desc) / 2.0;
    let (ox, oy) = (tg.ox, tg.oy);
    s.text.draw(&mut tg.pm, text, x + (pw - tw) / 2.0, y + pad_y + asc, size, fg, ox, oy);
}

fn pill_size(s: &Scene, text: &str) -> (f32, f32) {
    pill_size_at(s, text, s.theme.font.size)
}

fn pill_size_at(s: &Scene, text: &str, size: f32) -> (f32, f32) {
    let (tw, asc, desc) = s.text.measure(text, size);
    ((tw + size * 1.4).round(), (asc + desc + size * 0.8).round())
}

/// Size label for `r`: above it, else below, else to its left or right, all within
/// `area`; inside `r` only when the monitor has no room around it at all.
fn tag(s: &Scene, text: String, r: Rect, area: Rect) -> Item {
    let t = s.theme;
    let size = t.font.size + 3.0;
    let (pw, ph) = pill_size_at(s, &text, size);
    let (x, y) = place_pill(r, t.border_width.max(0.0) as f64, area, pw as f64, ph as f64, 6.0);
    Item::Label {
        text,
        x: x.round() as f32,
        y: y.round() as f32,
        bg: panel_bg(t).with_alpha(0.94),
        fg: t.accent.lighten(0.45),
        border: Some(t.accent.with_alpha(0.9)),
        size,
    }
}

/// Top-left for a `pw`×`ph` pill next to selection `r`, whose frame is drawn `border`
/// pixels outside it; kept inside `area`.
///
/// Outside the selection the pill lines up with the frame's outer edge: its left edge
/// (or its right edge, when there is no room to the right) above or below, its top (or
/// bottom) edge at the sides. Inside, it sits `gap` from the frame's inner edge on both
/// axes.
fn place_pill(r: Rect, border: f64, area: Rect, pw: f64, ph: f64, gap: f64) -> (f64, f64) {
    let (ax0, ay0, ax1, ay1) = (area.x, area.y, area.x + area.w, area.y + area.h);
    let fits_x = |x: f64| x >= ax0 && x + pw <= ax1;
    let fits_y = |y: f64| y >= ay0 && y + ph <= ay1;
    let clamp_x = |x: f64| x.clamp(ax0, (ax1 - pw).max(ax0));
    let clamp_y = |y: f64| y.clamp(ay0, (ay1 - ph).max(ay0));
    // Frame's outer edges.
    let (fx0, fy0, fx1, fy1) = (r.x - border, r.y - border, r.x + r.w + border, r.y + r.h + border);
    let along_x = || {
        if fits_x(fx0) {
            fx0
        } else if fits_x(fx1 - pw) {
            fx1 - pw
        } else {
            clamp_x(fx0)
        }
    };
    let along_y = || {
        if fits_y(fy0) {
            fy0
        } else if fits_y(fy1 - ph) {
            fy1 - ph
        } else {
            clamp_y(fy0)
        }
    };

    let above = fy0 - gap - ph;
    if above >= ay0 {
        return (along_x(), above);
    }
    let below = fy1 + gap;
    if below + ph <= ay1 {
        return (along_x(), below);
    }
    let left = fx0 - gap - pw;
    if left >= ax0 {
        return (left, along_y());
    }
    let right = fx1 + gap;
    if right + pw <= ax1 {
        return (right, along_y());
    }
    // Inside: the same gap from the frame's inner edge horizontally and vertically.
    let x = if fits_x(r.x + gap) { r.x + gap } else { r.x + r.w - gap - pw };
    let y = if fits_y(r.y + gap) { r.y + gap } else { r.y + r.h - gap - ph };
    (clamp_x(x), clamp_y(y))
}

struct MagnifierLayout {
    /// The circle's box: whole pixels, `side` across.
    x: i64,
    y: i64,
    side: i64,
    zoom: i64,
    /// Offset of the centre cell (the pixel under the cursor) in the box.
    mid: i64,
    /// Physical pixel under the cursor.
    px: i64,
    py: i64,
    label: String,
    label_x: f32,
    bounds: Rect,
}

/// Fewest picture pixels across the magnifier; less turns it off.
const MAGNIFIER_MIN: u32 = 5;
/// The wheel does not grow the magnifier beyond this many screen pixels.
const MAGNIFIER_MAX_SIDE: u32 = 400;

/// The magnifier's size (picture pixels across, odd) after one notch up or down from
/// `size` (None: off). `last` is the size it comes back with, `zoom` the theme's.
pub fn magnifier_step(size: Option<u32>, last: u32, zoom: u32, up: bool) -> Option<u32> {
    match (size, up) {
        (None, true) => Some(last),
        (None, false) => None,
        (Some(n), true) if (n + 2) * zoom.clamp(2, 32) > MAGNIFIER_MAX_SIDE => Some(n),
        (Some(n), true) => Some(n + 2),
        (Some(n), false) => (n >= MAGNIFIER_MIN + 2).then(|| n - 2),
    }
}

fn magnifier_layout(s: &Scene, cx: f64, cy: f64, sx: f64, sy: f64, pixels: u32) -> MagnifierLayout {
    let t = s.theme;
    let zoom = t.magnifier.zoom.clamp(2, 32) as i64;
    // An odd number of pixels, so there is a centre one.
    let side = (pixels.clamp(3, 201) | 1) as i64 * zoom;
    let (w, h) = s.size();
    let (w, h) = (w as f32, h as f32);

    let scale = s.shot.scale();
    let (px, py) = ((sx * scale).floor() as i64, (sy * scale).floor() as i64);
    let bgra = s.shot.image.pixel(px, py).unwrap_or([0, 0, 0, 255]);
    let label = format!("{px}, {py}   {}", Color::rgb(bgra[2], bgra[1], bgra[0]).hex());
    let (lw, lh) = pill_size(s, &label);
    // The readout (text and swatch) is centred under the circle, often wider than it.
    let size = side as f32;
    let readout = lw + 6.0 + lh;
    let over = ((readout - size) / 2.0).max(0.0);
    let mut x = (cx as f32 + 24.0).floor();
    let mut y = (cy as f32 + 24.0).floor();
    if x + size + over > w {
        x = (cx as f32 - 24.0 - size).floor();
    }
    if y + size + 6.0 + lh > h {
        y = (cy as f32 - 24.0 - size - 6.0 - lh).floor();
    }
    let label_x = (x + (size - readout) / 2.0).floor().max(0.0);
    let bounds = Rect::new(x.min(label_x) as f64, y as f64, ((x + size).max(label_x + readout) - x.min(label_x)) as f64 + 1.0, (size + 6.0 + lh) as f64);
    MagnifierLayout { x: x as i64, y: y as i64, side, zoom, mid: (side - zoom) / 2, px, py, label, label_x, bounds }
}

fn magnifier(s: &Scene, tg: &mut Target, cx: f64, cy: f64, sx: f64, sy: f64, pixels: u32) {
    let t = s.theme;
    let MagnifierLayout { x, y, side, zoom: z, mid, px, py, label, label_x, .. } = magnifier_layout(s, cx, cy, sx, sy, pixels);

    // Physical pixels around the cursor, written straight into the target: at a low zoom
    // there are thousands of cells. The grid would hide small ones.
    let grid = if z >= 6 { t.on_surface.with_alpha(0.12) } else { Color::rgba(0, 0, 0, 0) };
    let ga = grid.a as u32;
    let lined = |v: u8, g: u8| ((v as u32 * (255 - ga) + g as u32 * ga + 127) / 255) as u8;
    let (tw, th) = (tg.pm.width() as i64, tg.pm.height() as i64);
    let (left, top) = (x - tg.ox as i64, y - tg.oy as i64);
    let radius = side as f32 / 2.0;
    // The frame is drawn along, from the distance to the centre: as a path it came out
    // slightly different in partial repaints.
    let ring = t.border_width.max(1.0) / 2.0;
    let out_by = ring.ceil() as i64 + 1;
    let data = tg.pm.data_mut();
    for ty in (top - out_by).max(0)..(top + side + out_by).min(th) {
        let dy = (ty - top) as f32 + 0.5 - radius;
        let (row, line) = ((ty - top - mid).div_euclid(z), (ty - top - mid).rem_euclid(z) == 0);
        // Fully covered columns: `inner` on each side of the middle.
        let inner = ((radius - ring - 1.0).max(0.0).powi(2) - dy * dy).max(0.0).sqrt().floor();
        let (in0, in1) = (left + (radius - inner).ceil() as i64, left + (radius + inner).floor() as i64);
        let end = (left + side + out_by).min(tw);
        let mut tx = (left - out_by).max(0);
        while tx < end {
            let at = tx - left - mid;
            let (col, on_line) = (at.div_euclid(z), line || at.rem_euclid(z) == 0);
            // To the end of a cell, or of its grid line, all pixels are alike.
            let next = if at.rem_euclid(z) == 0 { tx + 1 } else { left + mid + (col + 1) * z };
            let next = next.min(end);
            let [mut b, mut g, mut r, _] = s.shot.image.pixel(px + col, py + row).unwrap_or([0, 0, 0, 255]);
            if on_line {
                (b, g, r) = (lined(b, grid.b), lined(g, grid.g), lined(r, grid.r));
            }
            let new = [b, g, r, 255];
            let out = &mut data[((ty * tw + tx) * 4) as usize..((ty * tw + next) * 4) as usize];
            if tx >= in0 && next <= in1 {
                out.chunks_exact_mut(4).for_each(|p| p.copy_from_slice(&new));
            } else {
                for (i, p) in out.chunks_exact_mut(4).enumerate() {
                    // How much of the pixel the circle covers.
                    let dx = (tx - left) as f32 + i as f32 + 0.5 - radius;
                    let off = (dx * dx + dy * dy).sqrt() - radius;
                    let p: &mut [u8; 4] = p.try_into().unwrap();
                    let mut blend = |c: [u8; 4], cover: f32| {
                        if cover > 0.0 {
                            *p = std::array::from_fn(|i| (c[i] as f32 * cover + p[i] as f32 * (1.0 - cover) + 0.5) as u8);
                        }
                    };
                    blend(new, (0.5 - off).clamp(0.0, 1.0));
                    let a = t.accent;
                    blend([a.b, a.g, a.r, 255], (ring + 0.5 - off.abs()).clamp(0.0, 1.0) * a.a as f32 / 255.0);
                }
            }
            tx = next;
        }
    }
    // Centre pixel.
    let (fx, fy, size, cell) = (x as f32, y as f32, side as f32, z as f32);
    let thin = Stroke { width: 1.5, ..Default::default() };
    let c = SkRect::from_xywh(fx + mid as f32, fy + mid as f32, cell, cell).map(PathBuilder::from_rect);
    tg.stroke_path(c, &paint(t.accent), &thin);

    let bgra = s.shot.image.pixel(px, py).unwrap_or([0, 0, 0, 255]);
    pill(s, tg, &label, label_x, fy + size + 6.0, t.surface, t.on_surface);
    // Swatch of the colour itself, right of the text.
    let (lw, lh) = pill_size(s, &label);
    let swatch = rounded(label_x + lw + 6.0, fy + size + 6.0, lh, lh, t.corner_radius);
    let mut p = Paint::default();
    p.set_color_rgba8(bgra[0], bgra[1], bgra[2], 255);
    p.anti_alias = true;
    tg.fill_path(swatch.clone(), &p);
    tg.stroke_path(swatch, &paint(t.on_surface.with_alpha(0.6)), &Stroke::default());
}

pub fn hints() -> &'static str {
    crate::tr!(
        "Тяни — область   ·   Клик — окно / экран   ·   Enter — весь экран   ·   C — цвет   ·   Колесо / M — лупа   ·   Ctrl+колесо — масштаб, Ctrl+перетаскивание — сдвиг   ·   Esc — отмена",
        "Drag: region   ·   Click: window / screen   ·   Enter: full screen   ·   C: colour   ·   Wheel / M: magnifier   ·   Ctrl+wheel: zoom, Ctrl+drag: pan   ·   Esc: cancel"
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
        let backdrop = Backdrop::new(&shot, 1920, 1080, &theme, View::IDENTITY);
        let fx = FxCache::default();
        let scene = |c: (f64, f64), sel: Option<Rect>| Scene {
            theme: &theme,
            text: &text,
            backdrop: &backdrop,
            shot: &shot,
            cursor: Some(c),
            selection: sel,
            hover: None,
            label_area: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            magnifier: Some(15),
            edit: None,
            fx: &fx,
            view: View::IDENTITY,
            layer_only: false,
        };
        let frames = [
            scene((400.0, 300.0), None),
            scene((420.5, 310.2), None),
            scene((900.0, 1050.0), None), // near the hint bar: it fades
            scene((950.0, 700.0), Some(Rect::from_points((300.0, 200.0), (950.0, 700.0)))),
            scene((600.0, 400.0), Some(Rect::from_points((300.0, 200.0), (600.0, 400.0)))),
            // Moved and resized on every side, fractional edges, then somewhere else entirely.
            scene((640.75, 433.5), Some(Rect::from_points((310.5, 205.25), (640.75, 433.5)))),
            scene((1500.0, 900.0), Some(Rect::from_points((1200.0, 700.0), (1500.0, 900.0)))),
            scene((1300.0, 750.0), Some(Rect::from_points((1290.0, 745.0), (1300.0, 750.0)))),
            scene((1900.0, 20.0), None), // magnifier flips sides
            // The wheel under a still pointer: smaller, off, on, big.
            Scene { magnifier: Some(13), ..scene((1900.0, 20.0), None) },
            Scene { magnifier: Some(5), ..scene((1900.0, 20.0), None) },
            Scene { magnifier: None, ..scene((1900.0, 20.0), None) },
            Scene { magnifier: Some(5), ..scene((3.0, 1070.0), None) },
            Scene { magnifier: Some(49), ..scene((3.0, 1070.0), None) },
            Scene { magnifier: Some(49), ..scene((90.0, 990.0), None) },
            Scene { magnifier: Some(5), ..scene((2.0, 500.0), None) }, // readout held on screen
            Scene { magnifier: Some(27), ..scene((701.0, 403.0), None) },
            Scene { magnifier: Some(29), ..scene((712.0, 398.0), None) },
            Scene { magnifier: Some(9), ..scene((713.0, 399.0), None) },
        ];
        let first = items(&frames[0]);
        let mut pm = full(&frames[0], &first);
        let mut prev = first;
        for s in &frames[1..] {
            let cur = items(s);
            let prev_b: Vec<IRect> = prev.iter().map(|i| bounds(s, i)).collect();
            for r in normalize(&damage(s, &prev, &prev_b, &cur), 1920, 1080) {
                repaint(s, &cur, r, pm.data_mut(), 1920, 1080);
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
        let backdrop = Backdrop::new(&shot, 1920, 1080, &theme, View::IDENTITY);
        let fx = FxCache::default();
        let s = Scene {
            theme: &theme,
            text: &text,
            backdrop: &backdrop,
            shot: &shot,
            cursor: Some((180.0, 150.0)),
            selection: Some(Rect::new(-120.0, 100.0, 300.0, 50.0)), // starts 120 px into the left output
            hover: None,
            label_area: Rect::new(-1920.0, 0.0, 1920.0, 1080.0),
            magnifier: None,
            edit: None,
            fx: &fx,
            view: View::IDENTITY,
            layer_only: false,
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

    /// Toolbar session: hover, shapes being drawn, blur growing, text being typed, then
    /// back to selection (crosshair and magnifier over the drawings) and dragging a region.
    /// Every partial repaint must equal a full one.
    #[test]
    fn toolbar_partial_repaint_matches_full() {
        use crate::overlay::editor::{Editor, Hit, PALETTE};
        let shot = shot();
        let theme = Theme::default();
        let text = Text::load("sans-serif").unwrap();
        let backdrop = Backdrop::new(&shot, 1920, 1080, &theme, View::IDENTITY);
        let fx = FxCache::default();
        struct St {
            ed: Editor,
            cursor: Option<(f64, f64)>,
            sel: Option<Rect>,
        }
        let mut st = St { ed: Editor::new(Rect::new(0.0, 0.0, 1920.0, 1080.0)), cursor: Some((900.0, 500.0)), sel: None };
        let scene = |st: &St| {
            let ed = &st.ed;
            let mut annotations = ed.annotations.clone();
            annotations.extend(ed.drawing.clone());
            annotations.extend(ed.typing.clone());
            let tool_mode = ed.mode != Mode::Select || ed.hover.is_some();
            Scene {
                theme: &theme,
                text: &text,
                backdrop: &backdrop,
                shot: &shot,
                cursor: if tool_mode { None } else { st.cursor },
                selection: st.sel,
                hover: None,
                label_area: Rect::new(0.0, 0.0, 1920.0, 1080.0),
                magnifier: Some(15),
                edit: Some(EditView {
                    annotations,
                    typing: ed.typing.clone(),
                    toolbar: ToolbarView {
                        tb: ed.toolbar(),
                        hover: ed.hover,
                        mode: ed.mode,
                        swatch: ed.swatch,
                        swatches: std::iter::once(theme.accent).chain(PALETTE).collect(),
                        can_undo: ed.can_undo(),
                        can_redo: ed.can_redo(),
                        cursor: Some(false),
                    },
                    hint: ed.size_label(),
                    outline: match (ed.mode, ed.drag) {
                        (_, Some(crate::overlay::editor::Drag::Shape { idx, .. })) => Some(idx),
                        (_, Some(crate::overlay::editor::Drag::Resize { idx, .. })) => Some(idx),
                        (Mode::Move | Mode::Resize, _) => ed.hover_shape,
                        _ => None,
                    }
                    .and_then(|i| ed.annotations.get(i))
                    .map(|a| {
                        let b = a.bounds(&text);
                        Rect::new(b.x - 3.0, b.y - 3.0, b.w + 6.0, b.h + 6.0)
                    }),
                }),
                fx: &fx,
                view: View::IDENTITY,
                layer_only: false,
            }
        };
        let accent = theme.accent;
        let steps: Vec<Box<dyn Fn(&mut St) + '_>> = vec![
            Box::new(|s| s.cursor = Some((910.5, 507.25))),
            Box::new(|s| s.ed.hover = Some(Hit::Tool(Tool::Arrow))),
            Box::new(|s| s.ed.hover = Some(Hit::Select)),
            Box::new(|s| {
                s.ed.hover = None;
                s.ed.pick(Mode::Draw(Tool::Arrow));
            }),
            Box::new(move |s| s.ed.begin((400.0, 300.0), accent)),
            Box::new(|s| s.ed.draw_to((520.5, 377.25), false, false)),
            Box::new(|s| s.ed.draw_to((610.0, 420.0), false, false)),
            Box::new(|s| s.ed.end_draw()),
            Box::new(|s| s.ed.pick(Mode::Draw(Tool::Blur))),
            Box::new(move |s| s.ed.begin((700.0, 250.0), accent)),
            Box::new(|s| s.ed.draw_to((820.0, 330.0), false, false)),
            Box::new(|s| s.ed.draw_to((760.0, 300.0), false, false)),
            Box::new(|s| s.ed.end_draw()),
            Box::new(|s| s.ed.pick(Mode::Draw(Tool::Text))),
            Box::new(move |s| s.ed.begin((450.0, 500.0), accent)),
            Box::new(|s| s.ed.type_char("Привет")),
            Box::new(|s| s.ed.type_char(", мир")),
            Box::new(|s| s.ed.backspace()),
            Box::new(|s| s.ed.pick(Mode::Draw(Tool::Step))),
            Box::new(move |s| s.ed.begin((1000.0, 600.0), accent)),
            Box::new(|s| s.ed.undo()),
            Box::new(|s| s.ed.pick(Mode::Move)),
            Box::new(|s| s.ed.hover_shape = Some(0)), // the arrow: dashed outline
            Box::new(|s| s.ed.begin_move(0, (500.0, 360.0))),
            Box::new(|s| s.ed.move_to((540.5, 401.25))),
            Box::new(|s| s.ed.move_to((620.0, 460.0))),
            Box::new(|s| s.ed.end_move()),
            Box::new(|s| s.ed.undo()),
            // Smart eraser (colour set by the overlay from the screenshot), then resizing.
            Box::new(|s| s.ed.pick(Mode::Draw(Tool::Eraser))),
            Box::new(move |s| s.ed.begin((1100.0, 200.0), accent)),
            Box::new(|s| s.ed.draw_to((1180.5, 260.25), false, false)),
            Box::new(|s| s.ed.end_draw()),
            // A ruler: its label grows and moves with the drag, then snaps (Alt).
            Box::new(|s| s.ed.pick(Mode::Draw(Tool::Ruler))),
            Box::new(move |s| s.ed.begin((300.0, 700.0), accent)),
            Box::new(|s| s.ed.draw_to((420.3, 741.7), false, false)),
            Box::new(|s| s.ed.draw_to((900.6, 820.2), false, false)),
            Box::new(|s| s.ed.draw_to((900.6, 820.2), false, true)),
            Box::new(|s| s.ed.end_draw()),
            // Cut and move: dragged out (outline only), then its piece dragged away.
            Box::new(|s| s.ed.pick(Mode::Draw(Tool::Cut))),
            Box::new(move |s| s.ed.begin((1200.0, 500.0), accent)),
            Box::new(|s| s.ed.draw_to((1300.5, 560.25), false, false)),
            Box::new(|s| s.ed.end_draw()),
            Box::new(|s| s.ed.hover_shape = s.ed.cut_at((1250.0, 530.0))),
            Box::new(|s| s.ed.begin_move(s.ed.annotations.len() - 1, (1250.0, 530.0))),
            Box::new(|s| s.ed.move_to((1290.5, 580.25))),
            Box::new(|s| s.ed.move_to((1500.0, 700.0))),
            Box::new(|s| s.ed.end_move()),
            Box::new(|s| s.ed.pick(Mode::Resize)),
            Box::new(|s| s.ed.hover_shape = Some(0)), // dashed outline with corner handles
            Box::new(|s| s.ed.begin_resize(0, (600.0, 410.0), &text)),
            Box::new(|s| s.ed.resize_to((680.5, 470.25), false)),
            Box::new(|s| s.ed.resize_to((650.0, 520.0), true)),
            Box::new(|s| s.ed.end_move()),
            Box::new(|s| s.ed.pick(Mode::Select)), // back to selection: crosshair + magnifier
            Box::new(|s| s.cursor = Some((705.0, 280.0))), // magnifier over the blur
            Box::new(|s| s.sel = Some(Rect::from_points((350.0, 250.0), (705.0, 280.0)))),
            Box::new(|s| {
                s.cursor = Some((900.0, 650.0));
                s.sel = Some(Rect::from_points((350.0, 250.0), (900.0, 650.0)));
            }),
        ];
        let first = items(&scene(&st));
        let mut pm = full(&scene(&st), &first);
        let mut prev = first;
        for (i, step) in steps.iter().enumerate() {
            step(&mut st);
            let s = scene(&st);
            let cur = items(&s);
            let prev_b: Vec<IRect> = prev.iter().map(|it| bounds(&s, it)).collect();
            for r in normalize(&damage(&s, &prev, &prev_b, &cur), 1920, 1080) {
                repaint(&s, &cur, r, pm.data_mut(), 1920, 1080);
            }
            let reference = full(&s, &cur);
            let diffs: Vec<String> = pm
                .data()
                .chunks(4)
                .zip(reference.data().chunks(4))
                .enumerate()
                .filter(|(_, (a, b))| a != b)
                .map(|(k, (a, b))| format!("({},{}) got {a:?} want {b:?}", k % 1920, k / 1920))
                .collect();
            assert!(
                diffs.is_empty(),
                "step {i}: {} pixels differ: {:?}\ndamage {:?}",
                diffs.len(),
                &diffs[..diffs.len().min(4)],
                normalize(&damage(&s, &prev, &prev_b, &cur), 1920, 1080)
            );
            prev = cur;
        }
    }

    /// Renders an overlay frame over a real capture of the first output, for eyeballing:
    /// `NIRISCREEN_PREVIEW=/tmp/p.png cargo test preview_frame -- --ignored`
    #[test]
    #[ignore]
    fn preview_frame() {
        use crate::overlay::editor::{Editor, Hit, PALETTE};
        let out = std::env::var("NIRISCREEN_PREVIEW").expect("NIRISCREEN_PREVIEW=<png path>");
        let shot = crate::capture::Screenshot::capture(false).unwrap();
        let o = &shot.outputs[0];
        let (w, h) = (o.logical.w as u32, o.logical.h as u32);
        let theme = Theme::load(&crate::paths::default_theme_file()).unwrap_or_default();
        let text = Text::load(&theme.font.family).unwrap();
        let backdrop = Backdrop::new(o, w, h, &theme, View::IDENTITY);
        let fx = FxCache::default();
        let mut ed = Editor::new(Rect::new(0.0, 0.0, w as f64, h as f64));
        ed.pick(Mode::Draw(Tool::Arrow));
        ed.begin((300.0, 420.0), theme.accent);
        ed.draw_to((520.0, 300.0), false, false);
        ed.end_draw();
        ed.pick(Mode::Draw(Tool::Ruler));
        ed.begin((660.0, 640.0), theme.accent);
        ed.draw_to((1100.0, 640.0), false, false);
        ed.end_draw();
        ed.begin((300.0, 500.0), PALETTE[1]);
        ed.draw_to((560.0, 640.0), false, false);
        ed.end_draw();
        ed.pick(Mode::Draw(Tool::Cut));
        ed.begin((700.0, 300.0), Color::rgb(30, 30, 46));
        ed.draw_to((900.0, 380.0), false, false);
        ed.end_draw();
        let cut = ed.annotations.len() - 1;
        ed.annotations[cut].color = Color::rgb(24, 24, 24); // the overlay samples it under the click
        ed.begin_move(cut, (800.0, 340.0));
        ed.move_to((900.0, 440.0));
        ed.end_move();
        ed.hover_shape = Some(cut);
        ed.pick(Mode::Resize);
        ed.hover = Some(Hit::Tool(Tool::Eraser));
        let outline = ed.annotations.first().map(|a| {
            let b = a.bounds(&text);
            Rect::new(b.x - 3.0, b.y - 3.0, b.w + 6.0, b.h + 6.0)
        });
        let scene = Scene {
            theme: &theme,
            text: &text,
            backdrop: &backdrop,
            shot: o,
            cursor: None,
            selection: Some(Rect::new(640.0, 260.0, 520.0, 330.0)),
            hover: None,
            label_area: Rect::new(0.0, 0.0, w as f64, h as f64),
            magnifier: None,
            edit: Some(EditView {
                annotations: ed.annotations.clone(),
                typing: None,
                toolbar: ToolbarView {
                    tb: ed.toolbar(),
                    hover: ed.hover,
                    mode: ed.mode,
                    swatch: ed.swatch,
                    swatches: std::iter::once(theme.accent).chain(PALETTE).collect(),
                    can_undo: ed.can_undo(),
                    can_redo: ed.can_redo(),
                    cursor: Some(true),
                },
                hint: None,
                outline,
            }),
            fx: &fx,
            view: View::IDENTITY,
            layer_only: false,
        };
        let its = items(&scene);
        let mut pm = Pixmap::new(w, h).unwrap();
        paint_region(&scene, &its, &mut Target { pm: pm.as_mut(), ox: 0, oy: 0 });
        let img = crate::capture::Image { width: w, height: h, data: pm.take() };
        std::fs::write(out, img.encode_png().unwrap()).unwrap();
    }

    /// A drawing under the selection's edge must not cover the border.
    #[test]
    fn selection_border_is_above_drawings() {
        use crate::overlay::editor::{Editor, PALETTE};
        let shot = shot();
        let theme = Theme::default();
        let text = Text::load("sans-serif").unwrap();
        let backdrop = Backdrop::new(&shot, 1920, 1080, &theme, View::IDENTITY);
        let fx = FxCache::default();
        let mut ed = Editor::new(Rect::new(0.0, 0.0, 1920.0, 1080.0));
        ed.pick(Mode::Draw(Tool::Pixelate));
        ed.begin((100.0, 100.0), theme.accent);
        ed.draw_to((600.0, 600.0), false, false);
        ed.end_draw();
        ed.pick(Mode::Select);
        let sel = Rect::new(300.0, 300.0, 600.0, 400.0); // its top-left edge crosses the patch
        let scene = Scene {
            theme: &theme,
            text: &text,
            backdrop: &backdrop,
            shot: &shot,
            cursor: None,
            selection: Some(sel),
            hover: None,
            label_area: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            magnifier: None,
            edit: Some(EditView {
                annotations: ed.annotations.clone(),
                typing: None,
                toolbar: ToolbarView {
                    tb: ed.toolbar(),
                    hover: None,
                    mode: ed.mode,
                    swatch: ed.swatch,
                    swatches: std::iter::once(theme.accent).chain(PALETTE).collect(),
                    can_undo: ed.can_undo(),
                    can_redo: ed.can_redo(),
                    cursor: Some(false),
                },
                hint: None,
                outline: None,
            }),
            fx: &fx,
            view: View::IDENTITY,
            layer_only: false,
        };
        let its = items(&scene);
        let pos = |f: &dyn Fn(&Item) -> bool| its.iter().position(|i| f(i)).unwrap();
        let annot = pos(&|i| matches!(i, Item::Annot(_)));
        assert!(pos(&|i| matches!(i, Item::Reveal(_))) < annot);
        assert!(pos(&|i| matches!(i, Item::Selection(_))) > annot);
        assert!(pos(&|i| matches!(i, Item::Label { text, .. } if text.contains('×'))) > annot);
        // The border pixel on the left edge, inside the pixelated area, is the accent.
        let pm = full(&scene, &its);
        let i = (450 * 1920 + 299) * 4;
        let px = &pm.data()[i..i + 4];
        let a = theme.accent;
        assert_eq!((px[0], px[1], px[2]), (a.b, a.g, a.r), "accent border over the pixelated patch");
    }

    /// Two monitors side by side, toolbar on the left one: the right monitor shows no
    /// tooltip (it used to be clamped onto that screen's edge).
    #[test]
    fn tooltip_only_on_the_toolbars_monitor() {
        use crate::overlay::editor::{Editor, Hit, PALETTE};
        let shot = shot();
        let theme = Theme::default();
        let text = Text::load("sans-serif").unwrap();
        let backdrop = Backdrop::new(&shot, 1920, 1080, &theme, View::IDENTITY);
        let fx = FxCache::default();
        let mut ed = Editor::new(Rect::new(0.0, 0.0, 1920.0, 1080.0));
        ed.hover = Some(Hit::Tool(Tool::Pixelate));
        let scene_at = |dx: f64| Scene {
            theme: &theme,
            text: &text,
            backdrop: &backdrop,
            shot: &shot,
            cursor: None,
            selection: None,
            hover: None,
            label_area: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            magnifier: None,
            edit: Some(EditView {
                annotations: Vec::new(),
                typing: None,
                toolbar: ToolbarView {
                    tb: ed.toolbar().translated(dx, 0.0),
                    hover: ed.hover,
                    mode: ed.mode,
                    swatch: ed.swatch,
                    swatches: std::iter::once(theme.accent).chain(PALETTE).collect(),
                    can_undo: false,
                    can_redo: false,
                    cursor: Some(false),
                },
                hint: None,
                outline: None,
            }),
            fx: &fx,
            view: View::IDENTITY,
            layer_only: false,
        };
        let tip = |s: &Scene| {
            items(s)
                .into_iter()
                .find(|i| matches!(i, Item::Label { text, .. } if text.contains("(X)")))
                .map(|i| bounds(s, &i).clip(1920, 1080))
        };
        let left = scene_at(0.0);
        assert!(!tip(&left).unwrap().is_empty(), "visible next to the button");
        let right = scene_at(-1920.0); // the right monitor sees the toolbar 1920 px to its left
        assert!(tip(&right).unwrap().is_empty(), "not on the other monitor");
    }

    #[test]
    fn size_pill_jumps_around_the_selection() {
        let area = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        let (bw, pw, ph, gap) = (2.0, 90.0, 28.0, 6.0);
        let at = |r| place_pill(r, bw, area, pw, ph, gap);
        // Above, left edge on the frame's outer left edge.
        assert_eq!(at(Rect::new(300.0, 200.0, 400.0, 300.0)), (298.0, 198.0 - gap - ph));
        // Near the right edge: the pill's right edge on the frame's outer right edge.
        let (x, _) = at(Rect::new(1860.0, 400.0, 40.0, 30.0));
        assert_eq!(x + pw, 1902.0);
        // No room above: below.
        assert_eq!(at(Rect::new(300.0, 10.0, 400.0, 300.0)), (298.0, 312.0 + gap));
        // Full height: left, top edge on the frame (clamped to the monitor).
        assert_eq!(at(Rect::new(300.0, 0.0, 400.0, 1080.0)), (298.0 - gap - pw, 0.0));
        // No room left either: right.
        assert_eq!(at(Rect::new(40.0, 0.0, 400.0, 1080.0)), (442.0 + gap, 0.0));
        // Whole monitor: inside, equal gaps from the frame on both axes.
        let r = Rect::new(15.0, 17.0, 1890.0, 1045.0);
        let (x, y) = at(r);
        assert_eq!((x - r.x, y - r.y), (gap, gap));
    }

    /// `cargo test --release overlay_frame_time -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn overlay_frame_time() {
        let shot = shot();
        let theme = Theme::default();
        let text = Text::load("sans-serif").unwrap();
        let backdrop = Backdrop::new(&shot, 1920, 1080, &theme, View::IDENTITY);
        let fx = FxCache::default();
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
                    magnifier: Some(15),
                    edit: None,
                    fx: &fx,
                    view: View::IDENTITY,
                    layer_only: false,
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
                        repaint(&s, &cur, r, &mut canvas, 1920, 1080);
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

    #[test]
    fn magnifier_shows_the_pixels_around_the_pointer() {
        let shot = shot();
        let theme = Theme::default();
        let text = Text::load("sans-serif").unwrap();
        let backdrop = Backdrop::new(&shot, 1920, 1080, &theme, View::IDENTITY);
        let fx = FxCache::default();
        for n in [5, 7, 15, 25, 49] {
            let s = Scene {
                theme: &theme,
                text: &text,
                backdrop: &backdrop,
                shot: &shot,
                cursor: Some((700.0, 400.0)),
                selection: None,
                hover: None,
                label_area: Rect::new(0.0, 0.0, 1920.0, 1080.0),
                magnifier: Some(n),
                edit: None,
                fx: &fx,
                view: View::IDENTITY,
                layer_only: false,
            };
            let cur = items(&s);
            let pm = full(&s, &cur);
            let m = magnifier_layout(&s, 700.0, 400.0, 700.0, 400.0, n);
            assert_eq!(m.side, n as i64 * 8, "grows with the pixels it shows");
            let at = |x: i64, y: i64| &pm.data()[(((m.y + y) * 1920 + m.x + x) * 4) as usize..][..3];
            // Cells left and right of the centre one, off the grid lines.
            for col in [-(n as i64 / 2 - 1), n as i64 / 2 - 1] {
                let x = m.mid + col * m.zoom + m.zoom / 2;
                assert_eq!(at(x, m.mid + m.zoom / 2), &shot.image.pixel(700 + col, 400).unwrap()[..3], "{n} pixels, cell {col}");
            }
            // A circle: the box's corners show what is behind it.
            let behind = &backdrop.dim.data()[(((m.y + 2) * 1920 + m.x + 2) * 4) as usize..][..3];
            assert_eq!(at(2, 2), behind, "{n} pixels: corner");
            let mut buf = pm.clone();
            let t0 = Instant::now();
            for _ in 0..50 {
                repaint(&s, &cur, bounds(&s, cur.iter().find(|i| matches!(i, Item::Magnifier { .. })).unwrap()), buf.data_mut(), 1920, 1080);
            }
            println!("magnifier {n}: repaint {:.3} ms", t0.elapsed().as_secs_f64() * 20.0);
            if let Ok(dir) = std::env::var("LOOK") {
                std::fs::write(format!("{dir}/m{n}.raw"), pm.data()).unwrap();
            }
        }
    }

    #[test]
    fn wheel_steps_the_magnifier_and_turns_it_off() {
        let (mut size, mut seen) = (Some(15), vec![]);
        while let Some(n) = size {
            seen.push(n);
            size = magnifier_step(size, n, 8, false);
        }
        assert_eq!(seen, [15, 13, 11, 9, 7, 5], "then off");
        assert_eq!(magnifier_step(None, 5, 8, false), None);
        assert_eq!(magnifier_step(None, 5, 8, true), Some(5), "back where it went off");
        assert_eq!(magnifier_step(Some(49), 49, 8, true), Some(49), "big enough");
        assert_eq!(magnifier_step(Some(61), 61, 8, true), Some(61), "a bigger one of the theme stays");
    }

    #[test]
    fn zoom_keeps_the_point_under_the_pointer() {
        let v = View::IDENTITY.zoomed_at((400.0, 300.0), 2.0, 1920.0, 1080.0);
        assert_eq!(v.point((400.0, 300.0)), (400.0, 300.0), "the point under the pointer stays");
        assert_eq!(v.z, 2.0);
        let v2 = v.zoomed_at((1000.0, 500.0), 1.5, 1920.0, 1080.0);
        let before = v.inv((1000.0, 500.0));
        let after = v2.inv((1000.0, 500.0));
        assert!((before.0 - after.0).abs() < 1e-9 && (before.1 - after.1).abs() < 1e-9);
        // Whatever the steps, the picture fills the surface: no empty margin at any edge.
        let mut z = View::IDENTITY;
        for (at, f) in [((5.0, 5.0), 4.0), ((1900.0, 1070.0), 0.6), ((960.0, 2.0), 3.0), ((0.0, 1079.0), 0.7)] {
            z = z.zoomed_at(at, f, 1920.0, 1080.0);
            let (tl, br) = (z.inv((0.0, 0.0)), z.inv((1920.0, 1080.0)));
            assert!(tl.0 >= -1e-9 && tl.1 >= -1e-9 && br.0 <= 1920.0 + 1e-9 && br.1 <= 1080.0 + 1e-9, "{z:?}");
        }
        // Zooming back out to 1 is the identity again.
        assert!(v.zoomed_at((10.0, 10.0), 0.5, 1920.0, 1080.0).is_identity());
        assert_eq!(v.zoomed_at((10.0, 10.0), 1000.0, 1920.0, 1080.0).z, MAX_ZOOM);
    }

    /// Damage tracking stays pixel-exact on a zoomed output (selection drawn through the
    /// zoom, crosshair and magnifier at the pointer).
    /// The graphics card's frames are the CPU's, give or take rounding.
    #[test]
    fn gpu_frames_match_the_cpus() {
        use crate::annotate::Shape;
        use crate::overlay::{editor::{Editor, PALETTE}, gpu::{Background, Gpu}};
        let Some(gpu) = Gpu::headless() else {
            eprintln!("skipped: no usable EGL driver");
            return;
        };
        assert!(gpu.works());
        let shot = shot();
        let theme = Theme::default();
        let text = Text::load("sans-serif").unwrap();
        let fx = FxCache::default();
        let ed = Editor::new(Rect::new(0.0, 0.0, 1920.0, 1080.0));
        let red = Color::rgb(255, 0, 0);
        for z in [1.0, 1.5, 2.5, 7.3] {
            let view = View::IDENTITY.zoomed_at((700.0, 400.0), z, 1920.0, 1080.0);
            let backdrop = Backdrop::new(&shot, 1920, 1080, &theme, view);
            let mut scene = Scene {
                theme: &theme,
                text: &text,
                backdrop: &backdrop,
                shot: &shot,
                cursor: Some((900.0, 500.0)),
                selection: Some(Rect::new(610.0, 340.0, 200.5, 120.25)),
                hover: None,
                label_area: Rect::new(0.0, 0.0, 1920.0, 1080.0),
                magnifier: Some(15),
                edit: Some(EditView {
                    annotations: vec![
                        Annotation { shape: Shape::Marker { pts: vec![(640.0, 350.0), (700.0, 420.0)] }, color: red, size: 12.0 },
                        Annotation { shape: Shape::Blur { a: (660.0, 380.0), b: (720.0, 430.0) }, color: red, size: 8.0 },
                        Annotation { shape: Shape::Arrow { a: (650.0, 440.0), b: (790.0, 360.0) }, color: red, size: 3.0 },
                    ],
                    typing: None,
                    toolbar: ToolbarView {
                        tb: ed.toolbar(),
                        hover: None,
                        mode: ed.mode,
                        swatch: ed.swatch,
                        swatches: std::iter::once(theme.accent).chain(PALETTE).collect(),
                        can_undo: false,
                        can_redo: false,
                        cursor: None,
                    },
                    hint: None,
                    outline: None,
                }),
                fx: &fx,
                view,
                layer_only: false,
            };
            let its = items(&scene);
            let cpu = full(&scene, &its);
            scene.layer_only = true;
            let layer = full(&scene, &its);
            let reveal = its.iter().find_map(|i| if let Item::Reveal(r) = i { Some(IRect::around(r.rounded(), 0.0)) } else { None });
            let shown = gpu.picture(layer, &shot.image, &Background { view, reveal, dim: theme.dim }).unwrap();
            // Translucent shapes over each other round once more on the CPU path. A zoomed
            // pixel's edge may fall on the other side of a surface pixel's centre.
            let off = cpu.data().chunks_exact(4).zip(shown.chunks_exact(4)).filter(|(a, b)| a.iter().zip(*b).any(|(a, b)| a.abs_diff(*b) > 3)).count();
            assert!(off < 1920 * 1080 / 5000, "zoom {z}: {off} pixels differ");
        }
    }

    #[test]
    fn zoomed_backdrop_is_opaque() {
        // The overlay must hide the desktop: no see-through pixels, dimmed or not.
        let theme = Theme::default();
        for z in [1.0, 1.5, 2.5] {
            let view = View::IDENTITY.zoomed_at((700.0, 400.0), z, 1920.0, 1080.0);
            let b = Backdrop::new(&shot(), 1920, 1080, &theme, view);
            for pm in [&b.bright, &b.dim] {
                assert!(pm.data().chunks_exact(4).all(|px| px[3] == 255), "zoom {z}");
            }
        }
    }

    #[test]
    fn zoomed_partial_repaint_matches_full() {
        let shot = shot();
        let theme = Theme::default();
        let text = Text::load("sans-serif").unwrap();
        let view = View::IDENTITY.zoomed_at((700.0, 400.0), 2.5, 1920.0, 1080.0);
        let backdrop = Backdrop::new(&shot, 1920, 1080, &theme, view);
        let fx = FxCache::default();
        let scene = |c: (f64, f64), sel: Option<Rect>| Scene {
            theme: &theme,
            text: &text,
            backdrop: &backdrop,
            shot: &shot,
            cursor: Some(c),
            selection: sel,
            hover: None,
            label_area: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            magnifier: Some(15),
            edit: None,
            fx: &fx,
            view,
            layer_only: false,
        };
        let frames = [
            scene((700.0, 400.0), None),
            scene((710.5, 405.25), None),
            scene((900.0, 600.0), Some(Rect::from_points((600.0, 350.0), (680.3, 420.7)))),
            scene((950.0, 640.0), Some(Rect::from_points((600.0, 350.0), (700.1, 436.9)))),
            scene((300.0, 200.0), None),
        ];
        let first = items(&frames[0]);
        let mut pm = full(&frames[0], &first);
        let mut prev = first;
        for s in &frames[1..] {
            let cur = items(s);
            let prev_b: Vec<IRect> = prev.iter().map(|i| bounds(s, i)).collect();
            for r in normalize(&damage(s, &prev, &prev_b, &cur), 1920, 1080) {
                repaint(s, &cur, r, pm.data_mut(), 1920, 1080);
            }
            assert!(pm.data() == full(s, &cur).data(), "frame {:?} differs from a full repaint", s.cursor);
            prev = cur;
        }
        // The selection shows 2.5× larger on screen; its size label is the picture's.
        let its = items(&frames[2]);
        let sel = its.iter().find_map(|i| if let Item::Selection(r) = i { Some(*r) } else { None }).unwrap();
        assert!((sel.w - 80.3 * 2.5).abs() < 1e-6);
        assert!(its.iter().any(|i| matches!(i, Item::Label { text, .. } if text == "80 × 71")));
    }

    #[test]
    fn zoomed_effects_repaint_and_match_one_to_one() {
        use crate::annotate::Shape;
        use crate::overlay::editor::{Editor, PALETTE};
        let shot = shot();
        let theme = Theme::default();
        let text = Text::load("sans-serif").unwrap();
        let fx = FxCache::default();
        let ed = Editor::new(Rect::new(0.0, 0.0, 1920.0, 1080.0));
        let red = Color::rgb(255, 0, 0);
        let fxs = |grow: f64| {
            vec![
                Annotation { shape: Shape::Blur { a: (600.0, 300.0), b: (700.4 + grow, 380.6 + grow) }, color: red, size: 8.0 },
                Annotation { shape: Shape::Pixelate { a: (720.2, 330.0), b: (790.0 + grow, 420.0) }, color: red, size: 10.0 },
                Annotation { shape: Shape::Cut { a: (640.0, 385.0), b: (690.0, 398.0), d: (60.0 + grow, 12.0) }, color: red, size: 0.0 },
            ]
        };
        for z in [1.5, 2.5, 7.0] {
            let view = View::IDENTITY.zoomed_at((700.0, 400.0), z, 1920.0, 1080.0);
            let flat = Backdrop::new(&shot, 1920, 1080, &theme, View::IDENTITY);
            // Built 1:1, then redrawn in place for the zoom (as when zooming in).
            let mut backdrop = Backdrop::new(&shot, 1920, 1080, &theme, View::IDENTITY);
            backdrop.set_view(&shot, view);
            macro_rules! scene { ($b:expr, $view:expr, $grow:expr) => { Scene {
                theme: &theme,
                text: &text,
                backdrop: $b,
                shot: &shot,
                cursor: None,
                selection: None,
                hover: None,
                label_area: Rect::new(0.0, 0.0, 1920.0, 1080.0),
                magnifier: None,
                edit: Some(EditView {
                    annotations: fxs($grow),
                    typing: None,
                    toolbar: ToolbarView {
                        tb: ed.toolbar(),
                        hover: None,
                        mode: ed.mode,
                        swatch: ed.swatch,
                        swatches: std::iter::once(theme.accent).chain(PALETTE).collect(),
                        can_undo: false,
                        can_redo: false,
                        cursor: None,
                    },
                    hint: None,
                    outline: None,
                }),
                fx: &fx,
                view: $view,
                layer_only: false,
            } } }
            let one = scene!(&flat, View::IDENTITY, 0.0);
            let one_px = full(&one, &items(&one));
            let frames: Vec<Scene> = [0.0, 3.7, 9.2, 4.1].iter().map(|&g| scene!(&backdrop, view, g)).collect();
            let first = items(&frames[0]);
            let mut pm = full(&frames[0], &first);
            // Every screen pixel inside an effect shows the 1:1 pixel it covers.
            for (sx, sy) in [view.point((690.0, 375.0)), view.point((725.0, 405.0)), view.point((699.6, 379.7)), view.point((650.5, 386.5)), view.point((710.5, 399.5))] {
                let c = view.inv((sx.floor() + 0.5, sy.floor() + 0.5));
                let (cx, cy) = (c.0.floor() as usize, c.1.floor() as usize);
                let (x, y) = (sx.floor() as usize, sy.floor() as usize);
                assert_eq!(&pm.data()[(y * 1920 + x) * 4..][..4], &one_px.data()[(cy * 1920 + cx) * 4..][..4], "zoom {z} at {cx},{cy}");
            }
            let mut prev = first;
            for s in &frames[1..] {
                let cur = items(s);
                let prev_b: Vec<IRect> = prev.iter().map(|i| bounds(s, i)).collect();
                for r in normalize(&damage(s, &prev, &prev_b, &cur), 1920, 1080) {
                    repaint(s, &cur, r, pm.data_mut(), 1920, 1080);
                }
                assert!(pm.data() == full(s, &cur).data(), "zoom {z}: partial repaint differs");
                prev = cur;
            }
        }
    }
}
