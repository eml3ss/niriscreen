//! The drawing toolbar, shown as soon as the overlay opens (ShareX-style).
//!
//! The first tool is region selection: dragging a region captures it right away, with
//! everything drawn so far. The other tools draw on the frozen screen first. All
//! coordinates are global (like the selection), so drawing and the toolbar work across
//! monitors.

use crate::annotate::{Annotation, Shape, Tool};
use crate::geometry::Rect;
use crate::theme::Color;
use crate::{tr, trf};

pub type P = (f64, f64);

/// Toolbar buttons (and the grip it is dragged by).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Hit {
    Grip,
    /// Region selection (no drawing tool).
    Select,
    Tool(Tool),
    Swatch(usize),
    Undo,
    Redo,
    Close,
}

/// Shortcut of the selection tool.
pub const SELECT_KEY: char = 's';

impl Hit {
    pub fn tooltip(self) -> String {
        match self {
            Hit::Grip => tr!("Перетащить панель", "Drag the toolbar").into(),
            Hit::Select => tr!("Выделение области  (S)", "Select a region  (S)").into(),
            Hit::Tool(t) => format!("{}  ({})", t.label(), t.key().to_ascii_uppercase()),
            Hit::Swatch(_) => tr!("Цвет", "Colour").into(),
            Hit::Undo => tr!("Отменить  (Ctrl+Z)", "Undo  (Ctrl+Z)").into(),
            Hit::Redo => tr!("Повторить  (Ctrl+Y)", "Redo  (Ctrl+Y)").into(),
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
    let sep = |cx: &mut f64, seps: &mut Vec<f64>| {
        seps.push(*cx + SEP / 2.0 - GAP / 2.0);
        *cx += SEP;
    };
    buttons.push((Hit::Grip, Rect::new(cx, top, GRIP, BTN)));
    cx += GRIP + GAP;
    buttons.push((Hit::Select, Rect::new(cx, top, BTN, BTN)));
    cx += BTN + GAP;
    sep(&mut cx, &mut seps);
    for t in Tool::ALL {
        buttons.push((Hit::Tool(t), Rect::new(cx, top, BTN, BTN)));
        cx += BTN + GAP;
    }
    sep(&mut cx, &mut seps);
    for i in 0..=PALETTE.len() {
        buttons.push((Hit::Swatch(i), Rect::new(cx, top + (BTN - SWATCH) / 2.0, SWATCH, SWATCH)));
        cx += SWATCH + GAP;
    }
    sep(&mut cx, &mut seps);
    for h in [Hit::Undo, Hit::Redo, Hit::Close] {
        buttons.push((h, Rect::new(cx, top, BTN, BTN)));
        cx += BTN + GAP;
    }
    let w = cx - GAP + PAD - x;
    Toolbar { rect: Rect::new(x, y, w, BTN + 2.0 * PAD), buttons, seps }
}

/// What a left-button drag on the toolbar or with a drawing tool is doing.
#[derive(Debug, Clone, Copy)]
pub enum Drag {
    Toolbar { grab: P },
    Draw,
}

pub struct Editor {
    /// None: region selection.
    pub tool: Option<Tool>,
    pub swatch: usize,
    sizes: [f32; Tool::ALL.len()],
    pub annotations: Vec<Annotation>,
    redo: Vec<Annotation>,
    pub drawing: Option<Annotation>,
    pub typing: Option<Annotation>,
    /// Output the toolbar starts on (top centre).
    home: Rect,
    /// Top-left after the user dragged the toolbar.
    toolbar_at: Option<P>,
    pub drag: Option<Drag>,
    pub hover: Option<Hit>,
    next_step: u32,
}

impl Editor {
    pub fn new(home: Rect) -> Editor {
        Editor {
            tool: None,
            swatch: 1, // red: stands out on most screenshots
            sizes: Tool::ALL.map(Tool::default_size),
            annotations: Vec::new(),
            redo: Vec::new(),
            drawing: None,
            typing: None,
            home,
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

    /// Picks a tool (None: selection). Picking the active tool again goes back to selection.
    pub fn pick(&mut self, tool: Option<Tool>) {
        self.commit_text();
        self.tool = if tool.is_some() && self.tool == tool { None } else { tool };
    }

    /// Top centre of the home output, or where the user dragged it.
    pub fn toolbar(&self) -> Toolbar {
        if let Some((x, y)) = self.toolbar_at {
            return layout(x, y);
        }
        let w = layout(0.0, 0.0).rect.w;
        let x = (self.home.x + (self.home.w - w) / 2.0).max(self.home.x + 8.0);
        layout(x.round(), (self.home.y + 16.0).round())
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
                // The caret sits around the click: the text box starts a bit above it.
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

    /// Everything drawn, for the capture (text being typed included).
    pub fn take_annotations(&mut self) -> Vec<Annotation> {
        self.commit_text();
        self.drawing = None;
        std::mem::take(&mut self.annotations)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toolbar_starts_top_centre_and_is_hit_testable() {
        let e = Editor::new(Rect::new(1920.0, 0.0, 1920.0, 1080.0));
        let tb = e.toolbar();
        assert!((tb.rect.x + tb.rect.w / 2.0 - 2880.0).abs() < 1.0, "centred on the home output");
        assert_eq!(tb.rect.y, 16.0);
        for (h, r) in &tb.buttons {
            assert_eq!(e.hit(&tb, (r.x + r.w / 2.0, r.y + r.h / 2.0)), Some(*h));
        }
        assert_eq!(tb.buttons[1].0, Hit::Select, "selection comes first after the grip");
    }

    #[test]
    fn tools_toggle_back_to_selection() {
        let mut e = Editor::new(Rect::new(0.0, 0.0, 1920.0, 1080.0));
        assert_eq!(e.tool, None, "opens in selection mode");
        e.pick(Some(Tool::Arrow));
        assert_eq!(e.tool, Some(Tool::Arrow));
        e.pick(Some(Tool::Arrow));
        assert_eq!(e.tool, None, "same tool again: back to selection");
    }

    #[test]
    fn undo_redo_and_steps() {
        let mut e = Editor::new(Rect::new(0.0, 0.0, 500.0, 500.0));
        e.pick(Some(Tool::Step));
        let accent = Color::rgb(1, 2, 3);
        e.begin((10.0, 10.0), accent);
        e.begin((20.0, 20.0), accent);
        assert!(matches!(e.annotations[1].shape, Shape::Step { n: 2, .. }));
        e.undo();
        e.begin((30.0, 30.0), accent);
        assert!(matches!(e.annotations[1].shape, Shape::Step { n: 2, .. }), "numbering continues after undo");
        assert!(!e.can_redo(), "a new annotation clears redo");
        e.pick(Some(Tool::Rect));
        e.begin((50.0, 50.0), accent);
        e.draw_to((51.0, 51.0));
        e.end_draw();
        assert_eq!(e.annotations.len(), 2, "a click without a drag draws nothing");
        e.pick(Some(Tool::Text));
        e.begin((100.0, 100.0), accent);
        e.type_char("hi");
        assert_eq!(e.take_annotations().len(), 3, "text being typed is kept");
    }
}
