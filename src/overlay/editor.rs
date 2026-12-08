//! The drawing toolbar, shown as soon as the overlay opens.
//!
//! The first tool is region selection: dragging a region captures it right away, with
//! everything drawn so far. Move drags shapes already drawn and Resize stretches them;
//! the other tools draw on the frozen screen. All coordinates are global (like the selection), so drawing and the
//! toolbar work across monitors.

use crate::annotate::{Annotation, Shape, Tool};
use crate::geometry::Rect;
use crate::text::Text;
use crate::theme::Color;
use crate::{tr, trf};

pub type P = (f64, f64);

/// Toolbar buttons (and the grip it is dragged by).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Hit {
    /// The six dots: the only place the toolbar is dragged by.
    Grip,
    /// Empty space on the panel: swallows clicks, does nothing.
    Panel,
    /// Region selection (no drawing tool).
    Select,
    /// Drag shapes already drawn.
    Move,
    /// Stretch shapes already drawn.
    Resize,
    Tool(Tool),
    Swatch(usize),
    /// Put the pointer into the capture (or not).
    Cursor,
    Undo,
    Redo,
    Close,
}

/// Shortcut of the selection tool.
pub const SELECT_KEY: char = 's';
/// Shortcut of the move tool.
pub const MOVE_KEY: char = 'v';
/// Shortcut of the resize tool (Ctrl+Z stays undo).
pub const RESIZE_KEY: char = 'z';
/// Shortcut of the cursor toggle.
pub const CURSOR_KEY: char = 'k';

/// What the left button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Select,
    Move,
    Resize,
    Draw(Tool),
}

impl Hit {
    pub fn tooltip(self) -> String {
        match self {
            Hit::Grip => tr!("Перетащить панель", "Drag the toolbar").into(),
            Hit::Panel => String::new(),
            Hit::Select => tr!("Выделение области (S)", "Select a region (S)").into(),
            Hit::Move => tr!("Перемещение фигур (V)", "Move shapes (V)").into(),
            Hit::Resize => tr!("Размер фигур (Z)", "Resize shapes (Z)").into(),
            Hit::Tool(t) => format!("{} ({})", t.label(), t.key().to_ascii_uppercase()),
            Hit::Swatch(_) => tr!("Цвет", "Colour").into(),
            Hit::Cursor => tr!("Курсор на снимке (K)", "Cursor in the screenshot (K)").into(),
            Hit::Undo => tr!("Отменить (Ctrl+Z)", "Undo (Ctrl+Z)").into(),
            Hit::Redo => tr!("Повторить (Ctrl+Y)", "Redo (Ctrl+Y)").into(),
            Hit::Close => tr!("Закрыть (Esc)", "Close (Esc)").into(),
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

/// `p` moved onto the nearest 45° direction from `from` (its projection on it).
pub fn snap_angle(from: P, p: P) -> P {
    let (dx, dy) = (p.0 - from.0, p.1 - from.1);
    let k = (dy.atan2(dx) / std::f64::consts::FRAC_PI_4).round() as i32;
    // Exact directions: axis steps keep one coordinate, diagonals share |dx| = |dy|.
    let (ux, uy) = [(1.0, 0.0), (1.0, 1.0), (0.0, 1.0), (-1.0, 1.0), (-1.0, 0.0), (-1.0, -1.0), (0.0, -1.0), (1.0, -1.0)]
        [k.rem_euclid(8) as usize];
    let t = (dx * ux + dy * uy) / (ux * ux + uy * uy);
    (from.0 + t * ux, from.1 + t * uy)
}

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
    for h in [Hit::Select, Hit::Move, Hit::Resize] {
        buttons.push((h, Rect::new(cx, top, BTN, BTN)));
        cx += BTN + GAP;
    }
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
    for h in [Hit::Cursor, Hit::Undo, Hit::Redo, Hit::Close] {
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
    /// Moving annotation `idx`; `last` is the previous pointer position.
    Shape { idx: usize, last: P, moved: bool },
    /// Resizing annotation `idx` (its state at the start is `Editor::resizing`):
    /// `anchor` is the corner that stays, `corner` the grabbed one, `press` where the
    /// pointer went down.
    Resize { idx: usize, anchor: P, corner: P, press: P, moved: bool },
}

pub struct Editor {
    pub mode: Mode,
    pub swatch: usize,
    sizes: [f32; Tool::ALL.len()],
    pub annotations: Vec<Annotation>,
    /// States before each change (undo) and after undone ones (redo).
    history: Vec<Vec<Annotation>>,
    future: Vec<Vec<Annotation>>,
    pub drawing: Option<Annotation>,
    /// Where the straight (Shift) part of a freehand stroke starts.
    straight_from: Option<usize>,
    pub typing: Option<Annotation>,
    /// Output the toolbar starts on (top centre).
    home: Rect,
    /// Top-left after the user dragged the toolbar.
    toolbar_at: Option<P>,
    pub drag: Option<Drag>,
    pub hover: Option<Hit>,
    /// Shape under the pointer in move and resize mode.
    pub hover_shape: Option<usize>,
    /// The shape being resized, as it was when the drag started.
    resizing: Option<Annotation>,
}

impl Editor {
    pub fn new(home: Rect) -> Editor {
        Editor {
            mode: Mode::Select,
            swatch: 1, // red: stands out on most screenshots
            sizes: Tool::ALL.map(Tool::default_size),
            annotations: Vec::new(),
            history: Vec::new(),
            future: Vec::new(),
            drawing: None,
            straight_from: None,
            typing: None,
            home,
            toolbar_at: None,
            drag: None,
            hover: None,
            hover_shape: None,
            resizing: None,
        }
    }

    /// The drawing tool, if one is active.
    pub fn tool(&self) -> Option<Tool> {
        match self.mode {
            Mode::Draw(t) => Some(t),
            _ => None,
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
        let Some(tool) = self.tool().filter(|t| t.sized()) else { return };
        let i = Tool::ALL.iter().position(|t| *t == tool).unwrap();
        let step = if self.sizes[i] >= 10.0 { 2.0 } else { 1.0 };
        self.sizes[i] = (self.sizes[i] + steps as f32 * step).clamp(1.0, 96.0);
        if let Some(t) = &mut self.typing {
            t.size = self.sizes[i];
        }
    }

    pub fn size_label(&self) -> Option<String> {
        let tool = self.tool().filter(|t| t.sized())?;
        Some(trf!("{}: {}", "{}: {}", tool.label(), self.size(tool)))
    }

    /// Picks a mode. Picking the active tool (or Move) again goes back to selection.
    pub fn pick(&mut self, mode: Mode) {
        self.commit_text();
        self.hover_shape = None;
        self.mode = if mode != Mode::Select && self.mode == mode { Mode::Select } else { mode };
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
        tb.buttons.iter().find(|(_, r)| r.contains(p)).map(|(h, _)| *h).or(Some(Hit::Panel))
    }

    pub fn start_toolbar_drag(&mut self, tb: &Toolbar, p: P) {
        self.drag = Some(Drag::Toolbar { grab: (p.0 - tb.rect.x, p.1 - tb.rect.y) });
    }

    /// Follows the pointer, kept whole on the monitor under the pointer.
    pub fn move_toolbar(&mut self, grab: P, p: P, outputs: &[Rect]) {
        let size = layout(0.0, 0.0).rect;
        let out = outputs.iter().find(|o| o.contains(p)).or(outputs.first()).copied().unwrap_or(self.home);
        let x = (p.0 - grab.0).clamp(out.x, (out.x + out.w - size.w).max(out.x));
        let y = (p.1 - grab.1).clamp(out.y, (out.y + out.h - size.h).max(out.y));
        self.toolbar_at = Some((x.round(), y.round()));
    }

    /// Starts an annotation with the current tool at `p` (steps and text are placed at once).
    pub fn begin(&mut self, p: P, accent: Color) {
        let Some(tool) = self.tool() else { return };
        self.commit_text();
        let mut a = Annotation::start(tool, p, self.color(accent), self.size(tool));
        match tool {
            Tool::Step => {
                if let Shape::Step { n, .. } = &mut a.shape {
                    *n = self.next_step();
                }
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

    /// Continues the drawing to `p`.
    ///
    /// With `straight` (Shift) a pen or highlighter stroke runs as a straight line from
    /// where it was when Shift went down; letting go goes on freehand from the line's end.
    /// With `snap` (Alt) arrows, lines and that straight part keep to 45° steps.
    pub fn draw_to(&mut self, p: P, straight: bool, snap: bool) {
        let Some(a) = &mut self.drawing else { return };
        match &a.shape {
            Shape::Arrow { a: from, .. } | Shape::Line { a: from, .. } | Shape::Ruler { a: from, .. } => {
                let to = if snap { snap_angle(*from, p) } else { p };
                a.drag_to(to);
            }
            Shape::Pen { pts } | Shape::Marker { pts } if straight || snap => {
                let anchor = *self.straight_from.get_or_insert(pts.len().saturating_sub(1));
                let from = pts.get(anchor).copied().unwrap_or(p);
                a.straight_to(anchor, if snap { snap_angle(from, p) } else { p });
            }
            _ => {
                self.straight_from = None;
                a.drag_to(p);
            }
        }
    }

    pub fn end_draw(&mut self) {
        self.straight_from = None;
        if let Some(a) = self.drawing.take() {
            if a.is_meaningful() {
                self.push(a);
            }
        }
    }

    /// The number the next step annotation gets.
    fn next_step(&self) -> u32 {
        self.annotations
            .iter()
            .filter_map(|a| match a.shape {
                Shape::Step { n, .. } => Some(n),
                _ => None,
            })
            .max()
            .unwrap_or(0)
            + 1
    }

    /// Remembers the current state for undo, before a change.
    fn snapshot(&mut self) {
        self.history.push(self.annotations.clone());
        if self.history.len() > 200 {
            self.history.remove(0);
        }
        self.future.clear();
    }

    fn push(&mut self, a: Annotation) {
        self.snapshot();
        self.annotations.push(a);
    }

    /// Topmost shape under `p` (its painted area, a few pixels of slack).
    pub fn shape_at(&self, p: P, text: &Text) -> Option<usize> {
        self.annotations.iter().rposition(|a| {
            let b = a.grab_rect(text);
            Rect::new(b.x - 3.0, b.y - 3.0, b.w + 6.0, b.h + 6.0).contains(p)
        })
    }

    /// Topmost cut whose moved piece is under `p`.
    pub fn cut_at(&self, p: P) -> Option<usize> {
        self.annotations.iter().rposition(|a| match a.shape {
            Shape::Cut { a: s, b, d } => Rect::from_points((s.0 + d.0, s.1 + d.1), (b.0 + d.0, b.1 + d.1)).contains(p),
            _ => false,
        })
    }

    pub fn begin_move(&mut self, idx: usize, p: P) {
        self.commit_text();
        self.snapshot();
        self.drag = Some(Drag::Shape { idx, last: p, moved: false });
    }

    pub fn move_to(&mut self, p: P) {
        if let Some(Drag::Shape { idx, last, .. }) = self.drag {
            if let Some(a) = self.annotations.get_mut(idx) {
                match &mut a.shape {
                    // Moving a cut moves the piece; the hole stays where it was cut.
                    Shape::Cut { d, .. } => *d = (d.0 + p.0 - last.0, d.1 + p.1 - last.1),
                    _ => *a = a.translated(p.0 - last.0, p.1 - last.1),
                }
            }
            self.drag = Some(Drag::Shape { idx, last: p, moved: true });
        }
    }

    pub fn end_move(&mut self) {
        if let Some(Drag::Shape { moved: false, .. } | Drag::Resize { moved: false, .. }) = self.drag {
            self.history.pop(); // a click without moving changes nothing
        }
        self.drag = None;
        self.resizing = None;
    }

    /// Grabs shape `idx` for resizing at `p`: the corner of its frame nearest to `p`
    /// follows the pointer, the opposite one stays.
    pub fn begin_resize(&mut self, idx: usize, p: P, text: &Text) {
        self.commit_text();
        let Some(a) = self.annotations.get(idx) else { return };
        if matches!(a.shape, Shape::Cut { .. }) {
            return; // a cut piece keeps the picture's pixels 1:1
        }
        let f = a.frame(text);
        let (left, top) = (p.0 < f.x + f.w / 2.0, p.1 < f.y + f.h / 2.0);
        let corner = (if left { f.x } else { f.x + f.w }, if top { f.y } else { f.y + f.h });
        let anchor = (if left { f.x + f.w } else { f.x }, if top { f.y + f.h } else { f.y });
        self.resizing = Some(a.clone());
        self.snapshot();
        self.drag = Some(Drag::Resize { idx, anchor, corner, press: p, moved: false });
    }

    /// Follows the pointer; `keep_ratio` (Shift) scales both ways alike.
    pub fn resize_to(&mut self, p: P, keep_ratio: bool) {
        let (Some(Drag::Resize { idx, anchor, corner, press, .. }), Some(orig)) = (self.drag, &self.resizing) else { return };
        let to = (corner.0 + p.0 - press.0, corner.1 + p.1 - press.1);
        // A side with no extent (a horizontal line's height) cannot be stretched.
        let factor = |to: f64, from: f64, anchor: f64| if (from - anchor).abs() < 1.0 { None } else { Some((to - anchor) / (from - anchor)) };
        let (fx, fy) = (factor(to.0, corner.0, anchor.0), factor(to.1, corner.1, anchor.1));
        let uniform = keep_ratio || matches!(orig.shape, Shape::Text { .. } | Shape::Step { .. });
        let (sx, sy) = match (fx, fy) {
            (Some(x), Some(y)) if uniform => {
                // The direction stretched more wins, sign kept per axis.
                let k = x.abs().max(y.abs());
                (k * x.signum(), k * y.signum())
            }
            (x, y) => (x.or(y.filter(|_| uniform)).unwrap_or(1.0), y.or(x.filter(|_| uniform)).unwrap_or(1.0)),
        };
        let scaled = orig.scaled(anchor, sx, sy);
        if let Some(a) = self.annotations.get_mut(idx) {
            *a = scaled;
        }
        if let Some(Drag::Resize { moved, .. }) = &mut self.drag {
            *moved = true;
        }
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
        !self.history.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.future.is_empty()
    }

    pub fn undo(&mut self) {
        self.typing = None;
        if let Some(prev) = self.history.pop() {
            self.future.push(std::mem::replace(&mut self.annotations, prev));
        }
    }

    pub fn redo(&mut self) {
        if let Some(next) = self.future.pop() {
            self.history.push(std::mem::replace(&mut self.annotations, next));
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
        // Gaps between buttons are panel, not grip: only the dots drag it.
        let (_, sel) = tb.buttons[1];
        assert_eq!(e.hit(&tb, (sel.x - 1.5, sel.y + 4.0)), Some(Hit::Panel));
        assert_eq!(e.hit(&tb, (tb.rect.x + 2.0, tb.rect.y + 2.0)), Some(Hit::Panel));
        assert_eq!(tb.buttons[1].0, Hit::Select, "selection comes first after the grip");
        assert_eq!(tb.buttons[2].0, Hit::Move);
    }

    #[test]
    fn toolbar_stays_on_the_monitor() {
        let outputs = [Rect::new(0.0, 0.0, 1920.0, 1080.0), Rect::new(1920.0, 0.0, 1920.0, 1080.0)];
        let mut e = Editor::new(outputs[0]);
        let size = e.toolbar().rect;
        e.move_toolbar((10.0, 10.0), (-300.0, -200.0), &outputs);
        assert_eq!((e.toolbar().rect.x, e.toolbar().rect.y), (0.0, 0.0), "pulled back from beyond the top-left");
        e.move_toolbar((10.0, 10.0), (1915.0, 1075.0), &outputs);
        let r = e.toolbar().rect;
        assert_eq!((r.x + r.w, r.y + r.h), (1920.0, 1080.0), "kept on the left monitor while the pointer is there");
        e.move_toolbar((10.0, 10.0), (1930.0, 500.0), &outputs);
        assert_eq!(e.toolbar().rect.x, 1920.0, "moves to the monitor under the pointer");
        assert_eq!(e.toolbar().rect.w, size.w);
    }

    #[test]
    fn tools_toggle_back_to_selection() {
        let mut e = Editor::new(Rect::new(0.0, 0.0, 1920.0, 1080.0));
        assert_eq!(e.mode, Mode::Select, "opens in selection mode");
        e.pick(Mode::Draw(Tool::Arrow));
        assert_eq!(e.tool(), Some(Tool::Arrow));
        e.pick(Mode::Draw(Tool::Arrow));
        assert_eq!(e.mode, Mode::Select, "same tool again: back to selection");
        e.pick(Mode::Move);
        e.pick(Mode::Move);
        assert_eq!(e.mode, Mode::Select);
    }

    #[test]
    fn move_shapes_with_undo() {
        let text = Text::load("sans-serif").unwrap();
        let mut e = Editor::new(Rect::new(0.0, 0.0, 1920.0, 1080.0));
        let accent = Color::rgb(1, 2, 3);
        e.pick(Mode::Draw(Tool::Rect));
        e.begin((100.0, 100.0), accent);
        e.draw_to((200.0, 150.0), false, false);
        e.end_draw();
        e.pick(Mode::Move);
        let idx = e.shape_at((150.0, 125.0), &text).expect("rect under the pointer");
        assert_eq!(e.shape_at((500.0, 500.0), &text), None);
        e.begin_move(idx, (150.0, 125.0));
        e.move_to((180.0, 165.0));
        e.end_move();
        assert!(matches!(e.annotations[0].shape, Shape::Rect { a: (130.0, 140.0), b: (230.0, 190.0) }));
        e.undo();
        assert!(matches!(e.annotations[0].shape, Shape::Rect { a: (100.0, 100.0), .. }), "undo puts it back");
        e.redo();
        assert!(matches!(e.annotations[0].shape, Shape::Rect { a: (130.0, 140.0), .. }));
        // A click without moving adds no undo step.
        e.begin_move(0, (150.0, 150.0));
        e.end_move();
        e.undo();
        assert!(matches!(e.annotations[0].shape, Shape::Rect { a: (100.0, 100.0), .. }));
    }

    #[test]
    fn undo_redo_and_steps() {
        let mut e = Editor::new(Rect::new(0.0, 0.0, 500.0, 500.0));
        e.pick(Mode::Draw(Tool::Step));
        let accent = Color::rgb(1, 2, 3);
        e.begin((10.0, 10.0), accent);
        e.begin((20.0, 20.0), accent);
        assert!(matches!(e.annotations[1].shape, Shape::Step { n: 2, .. }));
        e.undo();
        e.begin((30.0, 30.0), accent);
        assert!(matches!(e.annotations[1].shape, Shape::Step { n: 2, .. }), "numbering continues after undo");
        assert!(!e.can_redo(), "a new annotation clears redo");
        e.pick(Mode::Draw(Tool::Rect));
        e.begin((50.0, 50.0), accent);
        e.draw_to((51.0, 51.0), false, false);
        e.end_draw();
        assert_eq!(e.annotations.len(), 2, "a click without a drag draws nothing");
        e.pick(Mode::Draw(Tool::Text));
        e.begin((100.0, 100.0), accent);
        e.type_char("hi");
        assert_eq!(e.take_annotations().len(), 3, "text being typed is kept");
    }

    #[test]
    fn shift_makes_freehand_strokes_straight() {
        let mut e = Editor::new(Rect::new(0.0, 0.0, 500.0, 500.0));
        let accent = Color::rgb(1, 2, 3);
        for tool in [Tool::Pen, Tool::Marker] {
            e.pick(Mode::Draw(tool));
            e.begin((10.0, 10.0), accent);
            e.draw_to((20.0, 30.0), false, false);
            // Shift: a straight segment from (20, 30) that follows the pointer.
            e.draw_to((40.0, 35.0), true, false);
            e.draw_to((60.0, 90.0), true, false);
            e.draw_to((80.0, 40.0), true, false);
            let pts = |e: &Editor| match &e.drawing.as_ref().unwrap().shape {
                Shape::Pen { pts } | Shape::Marker { pts } => pts.clone(),
                _ => unreachable!(),
            };
            assert_eq!(pts(&e), vec![(10.0, 10.0), (20.0, 30.0), (80.0, 40.0)]);
            // Shift released: freehand again from the line's end.
            e.draw_to((90.0, 50.0), false, false);
            assert_eq!(pts(&e).len(), 4);
            e.end_draw();
        }
        assert_eq!(e.annotations.len(), 2);
    }

    #[test]
    fn resize_from_the_grabbed_corner() {
        let text = Text::load("sans-serif").unwrap();
        let mut e = Editor::new(Rect::new(0.0, 0.0, 1000.0, 1000.0));
        let accent = Color::rgb(1, 2, 3);
        e.pick(Mode::Draw(Tool::Rect));
        e.begin((100.0, 100.0), accent);
        e.draw_to((200.0, 150.0), false, false);
        e.end_draw();
        e.pick(Mode::Resize);
        // Grab near the bottom-right corner: the top-left stays.
        e.begin_resize(0, (195.0, 145.0), &text);
        e.resize_to((295.0, 245.0), false);
        assert!(matches!(e.annotations[0].shape, Shape::Rect { a: (100.0, 100.0), b: (300.0, 250.0) }));
        // Shift: proportional, the axis stretched more wins (x: 1x → 3x).
        e.resize_to((395.0, 165.0), true);
        assert!(matches!(e.annotations[0].shape, Shape::Rect { a: (100.0, 100.0), b: (400.0, 250.0) }));
        e.end_move();
        e.undo();
        assert!(matches!(e.annotations[0].shape, Shape::Rect { b: (200.0, 150.0), .. }), "one undo step");

        // Step numbers grow with their circle, from the grabbed corner.
        e.pick(Mode::Draw(Tool::Step));
        e.begin((500.0, 500.0), accent);
        e.pick(Mode::Resize);
        let r = e.annotations[1].size as f64;
        e.begin_resize(1, (500.0 + r - 1.0, 500.0 + r - 1.0), &text);
        e.resize_to((500.0 + 3.0 * r - 1.0, 500.0 + r - 1.0), false);
        let a = &e.annotations[1];
        assert_eq!(a.size as f64, 2.0 * r, "twice the width: twice the radius");
        assert!(matches!(a.shape, Shape::Step { at, .. } if at == (500.0 + r, 500.0 + r)), "top-left corner kept");
    }

    #[test]
    fn smart_eraser_has_no_size() {
        let mut e = Editor::new(Rect::new(0.0, 0.0, 500.0, 500.0));
        e.pick(Mode::Draw(Tool::Eraser));
        assert_eq!(e.size_label(), None);
        e.adjust_size(3.0);
        assert_eq!(e.size(Tool::Eraser), Tool::Eraser.default_size());
    }

    #[test]
    fn a_cut_piece_moves_while_its_hole_stays() {
        let text = Text::load("sans-serif").unwrap();
        let mut e = Editor::new(Rect::new(0.0, 0.0, 1920.0, 1080.0));
        e.pick(Mode::Draw(Tool::Cut));
        e.begin((100.0, 100.0), Color::rgb(0, 0, 0));
        e.draw_to((200.0, 150.0), false, false);
        e.end_draw();
        assert_eq!(e.cut_at((150.0, 120.0)), Some(0));
        e.begin_move(0, (150.0, 120.0));
        e.move_to((450.0, 420.0));
        e.end_move();
        assert_eq!(e.annotations[0].shape, Shape::Cut { a: (100.0, 100.0), b: (200.0, 150.0), d: (300.0, 300.0) });
        // Grabbed by the piece, not by the hole; resizing leaves it alone.
        assert_eq!(e.cut_at((150.0, 120.0)), None);
        assert_eq!(e.shape_at((450.0, 420.0), &text), Some(0));
        e.begin_resize(0, (500.0, 450.0), &text);
        assert!(e.drag.is_none());
        e.undo();
        assert_eq!(e.annotations[0].shape, Shape::Cut { a: (100.0, 100.0), b: (200.0, 150.0), d: (0.0, 0.0) });
    }

    #[test]
    fn alt_snaps_to_45_degrees() {
        assert_eq!(snap_angle((0.0, 0.0), (100.0, 7.0)), (100.0, 0.0));
        assert_eq!(snap_angle((10.0, 10.0), (13.0, -90.0)), (10.0, -90.0));
        assert_eq!(snap_angle((0.0, 0.0), (-52.0, 48.0)), (-50.0, 50.0));
        let mut e = Editor::new(Rect::new(0.0, 0.0, 500.0, 500.0));
        let accent = Color::rgb(1, 2, 3);
        e.pick(Mode::Draw(Tool::Arrow));
        e.begin((100.0, 100.0), accent);
        e.draw_to((200.0, 108.0), false, true);
        assert!(matches!(e.drawing.as_ref().unwrap().shape, Shape::Arrow { b: (200.0, 100.0), .. }));
        e.end_draw();
        e.pick(Mode::Draw(Tool::Pen));
        e.begin((10.0, 10.0), accent);
        e.draw_to((20.0, 30.0), false, false);
        e.draw_to((61.0, 69.0), false, true); // Alt: straight and diagonal from (20, 30)
        match &e.drawing.as_ref().unwrap().shape {
            Shape::Pen { pts } => assert_eq!(pts.last(), Some(&(60.0, 70.0))),
            _ => unreachable!(),
        }
    }
}
