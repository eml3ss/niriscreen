//! Painting one output's overlay frame.
//!
//! Pixmaps here hold **BGRA** bytes rather than tiny-skia's nominal RGBA, so a finished
//! frame can be memcpy'd into a Wayland ARGB8888 buffer as is. The only thing this
//! changes is colour input: theme colours go through [`sk`], which swaps red and blue.

use tiny_skia::{FillRule, FilterQuality, IntSize, Paint, PathBuilder, Pixmap, PixmapPaint, Rect as SkRect, Stroke, Transform};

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
    pub magnifier: bool,
}

pub fn draw(s: &Scene, out: &mut Pixmap) {
    out.data_mut().copy_from_slice(s.backdrop.dim.data());
    let (w, h) = (out.width() as f32, out.height() as f32);
    let t = s.theme;
    let scale = s.shot.scale();

    if let Some(sel) = s.selection.filter(|r| r.w >= 1.0 && r.h >= 1.0) {
        reveal(out, &s.backdrop.bright, sel);
        outline(out, sel, t);
        handles(out, sel, t);
        let label = format!("{} × {}", (sel.w * scale).round(), (sel.h * scale).round());
        tag(s, out, &label, sel);
    } else if let Some(win) = s.hover {
        reveal(out, &s.backdrop.bright, win.rect);
        fill(out, win.rect, t.window_highlight());
        outline(out, win.rect, t);
        let name = if win.title.is_empty() { win.app_id.as_str() } else { win.title.as_str() };
        let label = format!("{}  ·  {} × {}", ellipsize(name, 48), (win.rect.w * scale).round(), (win.rect.h * scale).round());
        tag(s, out, &label, win.rect);
    }

    if let Some((cx, cy)) = s.cursor {
        if s.selection.is_none() {
            let line = paint(t.crosshair());
            let (x, y) = (cx.floor() as f32, cy.floor() as f32);
            out.fill_rect(SkRect::from_xywh(0.0, y, w, 1.0).unwrap(), &line, Transform::identity(), None);
            out.fill_rect(SkRect::from_xywh(x, 0.0, 1.0, h).unwrap(), &line, Transform::identity(), None);
        }
        if s.magnifier && t.magnifier.enabled {
            magnifier(s, out, cx, cy);
        }
    }

    if t.hints {
        hint_bar(s, out);
    }
}

/// Copies the undimmed screenshot back in over `r`.
fn reveal(out: &mut Pixmap, bright: &Pixmap, r: Rect) {
    let wpx = out.width() as i64;
    let hpx = out.height() as i64;
    let r = r.rounded();
    let (x0, y0) = ((r.x as i64).clamp(0, wpx), (r.y as i64).clamp(0, hpx));
    let (x1, y1) = (((r.x + r.w) as i64).clamp(0, wpx), ((r.y + r.h) as i64).clamp(0, hpx));
    if x1 <= x0 {
        return;
    }
    let src = bright.data();
    let dst = out.data_mut();
    for y in y0..y1 {
        let a = ((y * wpx + x0) * 4) as usize;
        let b = ((y * wpx + x1) * 4) as usize;
        dst[a..b].copy_from_slice(&src[a..b]);
    }
}

fn fill(out: &mut Pixmap, r: Rect, c: Color) {
    if let Some(rect) = SkRect::from_xywh(r.x as f32, r.y as f32, r.w as f32, r.h as f32) {
        out.fill_rect(rect, &paint(c), Transform::identity(), None);
    }
}

fn outline(out: &mut Pixmap, r: Rect, t: &Theme) {
    let bw = t.border_width.max(0.0);
    if bw == 0.0 {
        return;
    }
    // Stroke centred half a border outside the rect, so the selected pixels stay visible.
    let o = bw as f64 / 2.0;
    let Some(rect) = SkRect::from_xywh((r.x - o) as f32, (r.y - o) as f32, (r.w + 2.0 * o) as f32, (r.h + 2.0 * o) as f32) else {
        return;
    };
    let path = PathBuilder::from_rect(rect);
    let stroke = Stroke { width: bw, ..Default::default() };
    out.stroke_path(&path, &paint(t.accent), &stroke, Transform::identity(), None);
}

fn handles(out: &mut Pixmap, r: Rect, t: &Theme) {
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
            fill(out, hr, t.accent);
            if let Some(rect) = SkRect::from_xywh(hr.x as f32, hr.y as f32, hr.w as f32, hr.h as f32) {
                let stroke = Stroke { width: 1.0, ..Default::default() };
                out.stroke_path(&PathBuilder::from_rect(rect), &paint(t.on_accent), &stroke, Transform::identity(), None);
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
fn pill(s: &Scene, out: &mut Pixmap, text: &str, x: f32, y: f32, bg: Color, fg: Color) {
    let size = s.theme.font.size;
    let (_, asc, desc) = s.text.measure(text, size);
    let (pw, ph) = pill_size(s, text);
    if let Some(path) = rounded(x, y, pw, ph, s.theme.corner_radius) {
        out.fill_path(&path, &paint(bg), FillRule::Winding, Transform::identity(), None);
    }
    let pad_y = (ph - asc - desc) / 2.0;
    s.text.draw(out, text, x + size * 0.6, y + pad_y + asc, size, fg);
}

fn pill_size(s: &Scene, text: &str) -> (f32, f32) {
    let size = s.theme.font.size;
    let (tw, asc, desc) = s.text.measure(text, size);
    (tw + size * 1.2, asc + desc + size * 0.6)
}

/// Label just above `r` (or inside its top edge when there is no room above).
fn tag(s: &Scene, out: &mut Pixmap, text: &str, r: Rect) {
    let (pw, ph) = pill_size(s, text);
    let gap = s.theme.border_width + 4.0;
    let mut y = r.y as f32 - ph - gap;
    if y < 0.0 {
        y = r.y as f32 + gap;
    }
    let x = (r.x as f32).clamp(0.0, (out.width() as f32 - pw).max(0.0));
    pill(s, out, text, x, y, s.theme.accent, s.theme.on_accent);
}

fn magnifier(s: &Scene, out: &mut Pixmap, cx: f64, cy: f64) {
    let t = s.theme;
    let n = t.magnifier.pixels.clamp(3, 61) as i64 | 1; // odd, so there is a centre pixel
    let z = t.magnifier.zoom.clamp(2, 32) as f32;
    let side = n as f32 * z;
    let (w, h) = (out.width() as f32, out.height() as f32);

    let readout_h = pill_size(s, "0").1 + 6.0;
    let mut x = cx as f32 + 24.0;
    let mut y = cy as f32 + 24.0;
    if x + side > w {
        x = cx as f32 - 24.0 - side;
    }
    if y + side + readout_h > h {
        y = cy as f32 - 24.0 - side - readout_h;
    }

    // Sample physical pixels around the cursor.
    let scale = s.shot.scale();
    let (px, py) = ((cx * scale).floor() as i64, (cy * scale).floor() as i64);
    let half = n / 2;
    let mut cell = Paint::default();
    for j in 0..n {
        for i in 0..n {
            let bgra = s.shot.image.pixel(px - half + i, py - half + j).unwrap_or([0, 0, 0, 255]);
            cell.set_color_rgba8(bgra[0], bgra[1], bgra[2], 255);
            let r = SkRect::from_xywh(x + i as f32 * z, y + j as f32 * z, z, z).unwrap();
            out.fill_rect(r, &cell, Transform::identity(), None);
        }
    }
    // Grid, centre pixel, frame.
    let grid = paint(t.on_surface.with_alpha(0.12));
    for k in 1..n {
        let o = k as f32 * z;
        out.fill_rect(SkRect::from_xywh(x + o, y, 1.0, side).unwrap(), &grid, Transform::identity(), None);
        out.fill_rect(SkRect::from_xywh(x, y + o, side, 1.0).unwrap(), &grid, Transform::identity(), None);
    }
    let thin = Stroke { width: 1.5, ..Default::default() };
    let c = SkRect::from_xywh(x + half as f32 * z, y + half as f32 * z, z, z).unwrap();
    out.stroke_path(&PathBuilder::from_rect(c), &paint(t.accent), &thin, Transform::identity(), None);
    let frame = Stroke { width: t.border_width.max(1.0), ..Default::default() };
    out.stroke_path(&PathBuilder::from_rect(SkRect::from_xywh(x, y, side, side).unwrap()), &paint(t.accent), &frame, Transform::identity(), None);

    let bgra = s.shot.image.pixel(px, py).unwrap_or([0, 0, 0, 255]);
    let hex = Color::rgb(bgra[2], bgra[1], bgra[0]).hex();
    let label = format!("{px}, {py}   {hex}");
    pill(s, out, &label, x, y + side + 6.0, t.surface, t.on_surface);
    // Swatch of the colour itself, right of the text.
    let (lw, lh) = pill_size(s, &label);
    if let Some(path) = rounded(x + lw + 6.0, y + side + 6.0, lh, lh, t.corner_radius) {
        let mut p = Paint::default();
        p.set_color_rgba8(bgra[0], bgra[1], bgra[2], 255);
        p.anti_alias = true;
        out.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
        out.stroke_path(&path, &paint(t.on_surface.with_alpha(0.6)), &Stroke::default(), Transform::identity(), None);
    }
}

pub fn hints() -> &'static str {
    crate::tr!(
        "Тяни — область   ·   Клик — окно / экран   ·   Enter — весь экран   ·   C — цвет   ·   M — лупа   ·   Esc — отмена",
        "Drag: region   ·   Click: window / screen   ·   Enter: full screen   ·   C: colour   ·   M: magnifier   ·   Esc: cancel"
    )
}

fn hint_bar(s: &Scene, out: &mut Pixmap) {
    let text = hints();
    let (pw, ph) = pill_size(s, text);
    let x = (out.width() as f32 - pw) / 2.0;
    let y = out.height() as f32 - ph - 24.0;
    // Fade out when the cursor comes near, so it never hides what you are selecting.
    let near = s.cursor.is_some_and(|(_, cy)| cy as f32 > y - 60.0);
    let a = if near { 0.25 } else { 1.0 };
    pill(s, out, text, x, y, s.theme.surface.with_alpha(a), s.theme.on_surface.with_alpha(a));
}

fn ellipsize(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max - 1).collect::<String>() + "…"
    }
}
