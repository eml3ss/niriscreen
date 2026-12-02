//! Edit mode: after a region is selected, a draggable toolbar offers ShareX-style tools.
//!
//! Everything here is in global layout coordinates (like the selection), so annotations
//! and the toolbar work across monitors. Rendering reads this state through
//! [`Editor::toolbar`] and [`Editor::visible`]; input goes through the methods below.

use crate::annotate::{Annotation, Shape, Tool};
use crate::geometry::Rect;
use crate::theme::Color;
use crate::{tr, trf};

pub type P = (f64, f64);

/// Toolbar buttons (and the grip it is dragged by).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Hit {
    Grip,
    Tool(Tool),
    Swatch(usize),
    Undo,
    Redo,
    Copy,
    Done,
    Close,
}

impl Hit {
    pub fn tooltip(self) -> String {
        match self {
            Hit::Grip => tr!("Перетащить панель", "Drag the toolbar").into(),
            Hit::Tool(t) => format!("{}  ({})", t.label(), t.key().to_ascii_uppercase()),
            Hit::Swatch(_) => tr!("Цвет", "Colour").into(),
            Hit::Undo => tr!("Отменить  (Ctrl+Z)", "Undo  (Ctrl+Z)").into(),
            Hit::Redo => tr!("Повторить  (Ctrl+Y)", "Redo  (Ctrl+Y)").into(),
            Hit::Copy => tr!("Копировать в буфер  (Ctrl+C)", "Copy to clipboard  (Ctrl+C)").into(),
            Hit::Done => tr!("Готово  (Enter)", "Done  (Enter)").into(),
            Hit::Close => tr!("Закрыть  (Esc)", "Close  (Esc)").into(),
        }
    }
}

/// Swatch colours after the theme accent (swatch 0).
pub const PALETTE: [Color; 6] = [
    Color::rgb(0xff, 0x4d, 0x4f),
    Color::rgb(0xff, 0xc5, 0x3d),
    Color::rgb(0x52, 0xc4, 0x1a),
    Color::rgb(0x40, 0x96, 0xff),
    Color::rgb(0xff, 0xff, 0xff),
    Color::rgb(0x14, 0x14, 0x14),
];

pub const BTN: f64 = 32.0;
const GAP: f64 = 3.0;
const PAD: f64 = 7.0;
const GRIP: f64 = 16.0;
const SEP: f64 = 13.0;
const SWATCH: f64 = 24.0;

/// Toolbar geometry (global coordinates).
#[derive(Debug, Clone, PartialEq)]
pub struct Toolbar {
    pub rect: Rect,
    pub buttons: Vec<(Hit, Rect)>,
    /// x of separator lines.
    pub seps: Vec<f64>,
}

impl Toolbar {
    /// The same toolbar in another coordinate space (an output's).
    pub fn translated(&self, dx: f64, dy: f64) -> Toolbar {
        let m = |r: &Rect| Rect::new(r.x + dx, r.y + dy, r.w, r.h);
        Toolbar {
            rect: m(&self.rect),
            buttons: self.buttons.iter().map(|(h, r)| (*h, m(r))).collect(),
            seps: self.seps.iter().map(|x| x + dx).collect(),
        }
    }
}

fn layout(x: f64, y: f64) -> Toolbar {
    let mut buttons = Vec::new();
    let mut seps = Vec::new();
    let top = y + PAD;
    let mut cx = x + PAD;
    buttons.push((Hit::Grip, Rect::new(cx, top, GRIP, BTN)));
    cx += GRIP + GAP;
    for t in Tool::ALL {
        buttons.push((Hit::Tool(t), Rect::new(cx, top, BTN, BTN)));
        cx += BTN + GAP;
    }
    seps.push(cx + SEP / 2.0 - GAP / 2.0);
    cx += SEP;
    for i in 0..=PALETTE.len() {
        buttons.push((Hit::Swatch(i), Rect::new(cx, top + (BTN - SWATCH) / 2.0, SWATCH, SWATCH)));
        cx += SWATCH + GAP;
    }
    seps.push(cx + SEP / 2.0 - GAP / 2.0);
    cx += SEP;
    for h in [Hit::Undo, Hit::Redo] {
        buttons.push((h, Rect::new(cx, top, BTN, BTN)));
        cx += BTN + GAP;
    }
    seps.push(cx + SEP / 2.0 - GAP / 2.0);
    cx += SEP;
    for h in [Hit::Copy, Hit::Done, Hit::Close] {
        buttons.push((h, Rect::new(cx, top, BTN, BTN)));
        cx += BTN + GAP;
    }
    let w = cx - GAP + PAD - x;
    Toolbar { rect: Rect::new(x, y, w, BTN + 2.0 * PAD), buttons, seps }
}

/// What a left-button drag is doing.
#[derive(Debug, Clone, Copy)]
pub enum Drag {
    Toolbar { grab: P },
    Resize { handle: usize, orig: Rect },
    Move { grab: P, orig: Rect },
    Draw,
}

pub struct Editor {
    pub sel: Rect,
    /// None: move/resize mode.
    pub tool: Option<Tool>,
    pub swatch: usize,
    sizes: [f32; Tool::ALL.len()],
    pub annotations: Vec<Annotation>,
    redo: Vec<Annotation>,
    pub drawing: Option<Annotation>,
    pub typing: Option<Annotation>,
    /// Top-left after the user dragged the toolbar; otherwise it follows the selection.
    toolbar_at: Option<P>,
    pub drag: Option<Drag>,
    pub hover: Option<Hit>,
    next_step: u32,
}

impl Editor {
    pub fn new(sel: Rect) -> Editor {
        Editor {
            sel,
            tool: Some(Tool::Rect),
            swatch: 1, // red: stands out on most screenshots
            sizes: Tool::ALL.map(Tool::default_size),
            annotations: Vec::new(),
            redo: Vec::new(),
            drawing: None,
            typing: None,
            toolbar_at: None,
            drag: None,
            hover: None,
            next_step: 1,
        }
    }

    pub fn color(&self, accent: Color) -> Color {
        if self.swatch == 0 { accent } else { PALETTE[self.swatch - 1] }
    }

    pub fn size(&self, tool: Tool) -> f32 {
        self.sizes[Tool::ALL.iter().position(|t| *t == tool).unwrap()]
    }

    /// Mouse wheel: thicker / thinner, stronger / weaker, bigger / smaller.
    pub fn adjust_size(&mut self, steps: f64) {
        let Some(tool) = self.tool else { return };
        let i = Tool::ALL.iter().position(|t| *t == tool).unwrap();
        let step = if self.sizes[i] >= 10.0 { 2.0 } else { 1.0 };
        self.sizes[i] = (self.sizes[i] + steps as f32 * step).clamp(1.0, 96.0);
        if let Some(t) = &mut self.typing {
            t.size = self.sizes[i];
        }
    }

    pub fn size_label(&self) -> Option<String> {
        let tool = self.tool?;
        Some(trf!("{}: {}", "{}: {}", tool.label(), self.size(tool)))
    }

    /// The toolbar under the selection (above it, or inside, when there is no room),
    /// kept on the output that holds the selection's bottom edge.
    pub fn toolbar(&self, outputs: &[Rect]) -> Toolbar {
        let probe = layout(0.0, 0.0);
        let (w, h) = (probe.rect.w, probe.rect.h);
        if let Some((x, y)) = self.toolbar_at {
            return layout(x, y);
        }
        let s = self.sel;
        let anchor = (s.x + s.w / 2.0, s.y + s.h);
        let out = outputs
            .iter()
            .copied()
            .find(|o| o.contains(anchor) || o.contains((anchor.0, anchor.1 - 1.0)))
            .or_else(|| outputs.first().copied())
            .unwrap_or(Rect::new(0.0, 0.0, 1920.0, 1080.0));
        let mut y = s.y + s.h + 12.0;
        if y + h > out.y + out.h - 8.0 {
            y = s.y - h - 12.0;
            if y < out.y + 8.0 {
                y = s.y + s.h - h - 12.0;
            }
        }
        let x = (anchor.0 - w / 2.0).clamp(out.x + 8.0, (out.x + out.w - w - 8.0).max(out.x + 8.0));
        layout(x.round(), y.round())
    }

    pub fn hit(&self, tb: &Toolbar, p: P) -> Option<Hit> {
        if !tb.rect.contains(p) {
            return None;
        }
        tb.buttons.iter().find(|(_, r)| r.contains(p)).map(|(h, _)| *h).or(Some(Hit::Grip))
    }

    pub fn start_toolbar_drag(&mut self, tb: &Toolbar, p: P) {
        self.drag = Some(Drag::Toolbar { grab: (p.0 - tb.rect.x, p.1 - tb.rect.y) });
    }

    pub fn move_toolbar(&mut self, grab: P, p: P) {
        self.toolbar_at = Some(((p.0 - grab.0).round(), (p.1 - grab.1).round()));
    }

    /// Selection handle under `p`: 0 top-left, then clockwise; 8 positions.
    pub fn handle_at(&self, p: P, radius: f64) -> Option<usize> {
        let s = self.sel;
        let (x0, y0, x1, y1) = (s.x, s.y, s.x + s.w, s.y + s.h);
        let (mx, my) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
        let corners = [(x0, y0), (mx, y0), (x1, y0), (x1, my), (x1, y1), (mx, y1), (x0, y1), (x0, my)];
        if let Some(i) = corners.iter().position(|c| (c.0 - p.0).abs() <= radius && (c.1 - p.1).abs() <= radius) {
            return Some(i);
        }
        // Anywhere along an edge resizes too, so it works without the visible squares.
        let near = |a: f64, b: f64| (a - b).abs() <= radius / 2.0;
        let inside_x = p.0 > x0 && p.0 < x1;
        let inside_y = p.1 > y0 && p.1 < y1;
        if near(p.1, y0) && inside_x {
            Some(1)
        } else if near(p.0, x1) && inside_y {
            Some(3)
        } else if near(p.1, y1) && inside_x {
            Some(5)
        } else if near(p.0, x0) && inside_y {
            Some(7)
        } else {
            None
        }
    }

    pub fn resize(&mut self, handle: usize, orig: Rect, p: P) {
        let (mut x0, mut y0, mut x1, mut y1) = (orig.x, orig.y, orig.x + orig.w, orig.y + orig.h);
        if matches!(handle, 0 | 6 | 7) {
            x0 = p.0;
        }
        if matches!(handle, 2..=4) {
            x1 = p.0;
        }
        if matches!(handle, 0..=2) {
            y0 = p.1;
        }
        if matches!(handle, 4..=6) {
            y1 = p.1;
        }
        let r = Rect::from_points((x0, y0), (x1, y1));
        if r.w >= 2.0 && r.h >= 2.0 {
            self.sel = r;
        }
    }

    pub fn move_sel(&mut self, grab: P, orig: Rect, p: P) {
        self.sel = Rect::new(orig.x + p.0 - grab.0, orig.y + p.1 - grab.1, orig.w, orig.h);
    }

    /// Starts an annotation with the current tool at `p` (steps and text are placed at once).
    pub fn begin(&mut self, p: P, accent: Color) {
        let Some(tool) = self.tool else { return };
        self.commit_text();
        let mut a = Annotation::start(tool, p, self.color(accent), self.size(tool));
        match tool {
            Tool::Step => {
                if let Shape::Step { n, .. } = &mut a.shape {
                    *n = self.next_step;
                }
                self.next_step += 1;
                self.push(a);
            }
            Tool::Text => {
                // Click puts the caret there; the text box's top-left is at the click,
                // shifted up so the caret sits around the cursor.
                let up = a.size as f64 * 0.6;
                a.shape = Shape::Text { at: (p.0, p.1 - up), text: String::new() };
                self.typing = Some(a);
            }
            _ => {
                self.drawing = Some(a);
                self.drag = Some(Drag::Draw);
            }
        }
    }

    pub fn draw_to(&mut self, p: P) {
        if let Some(a) = &mut self.drawing {
            a.drag_to(p);
        }
    }

    pub fn end_draw(&mut self) {
        if let Some(a) = self.drawing.take() {
            if a.is_meaningful() {
                self.push(a);
            }
        }
    }

    fn push(&mut self, a: Annotation) {
        self.annotations.push(a);
        self.redo.clear();
    }

    pub fn type_char(&mut self, s: &str) {
        if let Some(Annotation { shape: Shape::Text { text, .. }, .. }) = &mut self.typing {
            text.push_str(s);
        }
    }

    pub fn backspace(&mut self) {
        if let Some(Annotation { shape: Shape::Text { text, .. }, .. }) = &mut self.typing {
            text.pop();
        }
    }

    pub fn commit_text(&mut self) {
        if let Some(a) = self.typing.take() {
            if a.is_meaningful() {
                self.push(a);
            }
        }
    }

    pub fn can_undo(&self) -> bool {
        !self.annotations.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo(&mut self) {
        self.typing = None;
        if let Some(a) = self.annotations.pop() {
            if matches!(a.shape, Shape::Step { .. }) {
                self.next_step = self.next_step.saturating_sub(1).max(1);
            }
            self.redo.push(a);
        }
    }

    pub fn redo(&mut self) {
        if let Some(a) = self.redo.pop() {
            if matches!(a.shape, Shape::Step { .. }) {
                self.next_step += 1;
            }
            self.annotations.push(a);
        }
    }

    /// Final annotations (text being typed included).
    pub fn finish(mut self) -> (Rect, Vec<Annotation>) {
        self.commit_text();
        (self.sel, self.annotations)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toolbar_follows_selection_and_stays_on_screen() {
        let outputs = [Rect::new(0.0, 0.0, 1920.0, 1080.0), Rect::new(1920.0, 0.0, 1920.0, 1080.0)];
        let e = Editor::new(Rect::new(100.0, 100.0, 400.0, 300.0));
        let tb = e.toolbar(&outputs);
        assert!(tb.rect.y >= 400.0, "below the selection");
        assert!(tb.rect.x >= 8.0);
        // Selection at the bottom edge: toolbar goes above it.
        let e = Editor::new(Rect::new(800.0, 900.0, 300.0, 170.0));
        let tb = e.toolbar(&outputs);
        assert!(tb.rect.y + tb.rect.h <= 900.0);
        // Every button is inside the panel and hit-testable.
        for (h, r) in &tb.buttons {
            assert_eq!(e.hit(&tb, (r.x + r.w / 2.0, r.y + r.h / 2.0)), Some(*h));
        }
    }

    #[test]
    fn undo_redo_and_steps() {
        let mut e = Editor::new(Rect::new(0.0, 0.0, 500.0, 500.0));
        e.tool = Some(Tool::Step);
        let accent = Color::rgb(1, 2, 3);
        e.begin((10.0, 10.0), accent);
        e.begin((20.0, 20.0), accent);
        assert!(matches!(e.annotations[1].shape, Shape::Step { n: 2, .. }));
        e.undo();
        e.begin((30.0, 30.0), accent);
        assert!(matches!(e.annotations[1].shape, Shape::Step { n: 2, .. }), "numbering continues after undo");
        assert!(!e.can_redo(), "a new annotation clears redo");
        e.tool = Some(Tool::Rect);
        e.begin((50.0, 50.0), accent);
        e.draw_to((51.0, 51.0));
        e.end_draw();
        assert_eq!(e.annotations.len(), 2, "a click without a drag draws nothing");
    }

    #[test]
    fn resize_by_handles_and_edges() {
        let mut e = Editor::new(Rect::new(100.0, 100.0, 200.0, 100.0));
        assert_eq!(e.handle_at((100.0, 100.0), 8.0), Some(0));
        assert_eq!(e.handle_at((300.0, 150.0), 8.0), Some(3));
        assert_eq!(e.handle_at((200.0, 102.0), 8.0), Some(1), "edge, between handles");
        assert_eq!(e.handle_at((200.0, 150.0), 8.0), None);
        let orig = e.sel;
        e.resize(4, orig, (400.0, 260.0));
        assert_eq!(e.sel, Rect::new(100.0, 100.0, 300.0, 160.0));
        e.resize(0, e.sel, (450.0, 300.0)); // dragged past the opposite corner: flips
        assert!(e.sel.w > 0.0 && e.sel.h > 0.0);
    }
}
