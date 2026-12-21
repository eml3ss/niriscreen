//! Region selection overlay: one layer-shell surface per output, drawn over the frozen
//! screenshot. The theme file is watched while it is open and repaints live.

pub(crate) mod editor;
mod bench;
mod gpu;
mod handlers;
mod render;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use smithay_client_toolkit::{
    compositor::{CompositorState, Region},
    output::OutputState,
    reexports::{
        calloop::{self, EventLoop},
        calloop_wayland_source::WaylandSource,
    },
    registry::RegistryState,
    seat::{
        SeatState,
        keyboard::Modifiers,
        pointer::{CursorIcon, PointerData, ThemedPointer},
    },
    shell::{
        WaylandSurface,
        wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerSurface},
    },
    shm::{
        Shm,
        slot::{Buffer, SlotPool},
    },
};
use std::collections::VecDeque;
use tiny_skia::PixmapMut;
use wayland_client::{
    Connection, QueueHandle,
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_shm, wl_surface},
};

use crate::capture::Screenshot;
use crate::geometry::Rect;
use crate::niri::ipc::Window;
use crate::theme::{Theme, watch};
use crate::annotate::{Annotation, FxCache};
use crate::tr;
use editor::{Drag, Editor, Mode, PALETTE};
use render::{Backdrop, EditView, IRect, Item, Scene, Target, ToolbarView, View};
use crate::text::Text;

#[derive(Debug)]
pub enum Selection {
    /// Rectangle in the global logical layout (may span several outputs), with whatever
    /// was drawn with the toolbar (same coordinates).
    /// `cursor`: whether the capture should be the one with the pointer in it.
    Area { rect: Rect, annotations: Vec<Annotation>, cursor: bool },
    /// Colour picked with `C`, as #rrggbb.
    Color(String),
    Cancelled,
}

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
/// Movement (logical px) below which a press-release is a click, not a drag.
const CLICK_SLOP: f64 = 4.0;

/// A reusable shm buffer and the frame number its contents show.
struct SurfBuf {
    buf: Buffer,
    /// None: contents unknown (new, or invalidated by a theme change).
    drawn: Option<u64>,
}

struct Surf {
    output: String,
    shot: usize,
    layer: LayerSurface,
    width: u32,
    height: u32,
    configured: bool,
    dirty: bool,
    frame_pending: bool,
    backdrop: Option<Backdrop>,
    /// 2–3 buffers in rotation. Reusing them lets the compositor keep its textures and
    /// upload only damaged areas, instead of a fresh 8 MB buffer every frame.
    bufs: Vec<SurfBuf>,
    frame_no: u64,
    /// Damage of the last few committed frames, to bring an older buffer up to date.
    history: VecDeque<(u64, Vec<IRect>)>,
    /// Items (and their bounds) of the last committed frame; None repaints everything.
    painted: Option<(Vec<Item>, Vec<IRect>)>,
    /// The surface draws on the graphics card; it never goes back to the shm buffers
    /// (drivers with explicit sync do not allow mixing).
    canvas: Option<gpu::Canvas>,
    /// Background (and the screenshot's address) of the last frame shown that way.
    shown: Option<(gpu::Background, usize)>,
}

impl Surf {
    /// Forgets what is on screen: the next frame is painted in full.
    fn invalidate(&mut self) {
        self.painted = None;
        for b in &mut self.bufs {
            b.drawn = None;
        }
    }
}

struct Stats {
    since: std::time::Instant,
    frames: u32,
    damaged_px: i64,
    surface_px: i64,
    paint_time: std::time::Duration,
}

impl Stats {
    fn frame(&mut self, damaged: i64, surface: i64, took: std::time::Duration) {
        self.frames += 1;
        self.damaged_px += damaged;
        self.surface_px += surface;
        self.paint_time += took;
        let el = self.since.elapsed();
        if el.as_secs_f64() >= 1.0 {
            eprintln!(
                "niriscreen: {:.0} frames/s, {:.1}% of the surface per frame, {:.3} ms paint per frame",
                self.frames as f64 / el.as_secs_f64(),
                self.damaged_px as f64 * 100.0 / self.surface_px.max(1) as f64,
                self.paint_time.as_secs_f64() * 1000.0 / self.frames.max(1) as f64
            );
            *self = Stats { since: std::time::Instant::now(), frames: 0, damaged_px: 0, surface_px: 0, paint_time: Default::default() };
        }
    }
}

/// A zoom on its way to `target`, moving a bit every frame.
struct ZoomAnim {
    idx: usize,
    /// Screen point (surface-local) that keeps its content.
    at: (f64, f64),
    target: f64,
    last: std::time::Instant,
}

/// Time constant of the zoom animation, in seconds: most of the way in two of these.
const ZOOM_EASE: f64 = 0.04;

struct App {
    registry: RegistryState,
    seat: SeatState,
    outputs: OutputState,
    shm: Shm,
    compositor: CompositorState,
    pool: SlotPool,
    surfaces: Vec<Surf>,
    pointer: Option<ThemedPointer<PointerData>>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    qh: QueueHandle<App>,

    /// The screenshot shown (and blurred, sampled…): `plain` or `with_cursor`.
    shot: Arc<Screenshot>,
    plain: Arc<Screenshot>,
    /// The same moment with the pointer drawn in, when the toolbar can switch to it.
    with_cursor: Option<Arc<Screenshot>>,
    show_cursor: bool,
    windows: Vec<Window>,
    theme: Theme,
    theme_path: PathBuf,
    /// Files of the theme's `extends` chain currently watched, and the watcher itself.
    watched: Vec<PathBuf>,
    watcher: Option<notify::RecommendedWatcher>,
    reload_tx: Option<calloop::channel::Sender<()>>,
    text: Text,
    /// Picture pixels across the magnifier, None while it is off, and the number it comes
    /// back with.
    magnifier: Option<u32>,
    magnifier_last: u32,
    /// Touchpad scrolling not yet worth a notch.
    scrolled: f64,

    /// `NIRISCREEN_DEBUG=1`: committed frames and damaged area, printed once a second.
    stats: Option<Stats>,

    /// Pointer and drag start in global layout coordinates, so a selection can cross
    /// from one output to the next.
    /// Where the pointer is in the picture (content coordinates; differs from the
    /// screen position while zoomed). Selection, drawing and window highlight use it.
    cursor: Option<(f64, f64)>,
    /// The pointer on screen (global layout coordinates): toolbar, crosshair, zoom focus.
    screen_cursor: Option<(f64, f64)>,
    /// Ctrl + button drag moving the zoomed picture: the last pointer position (global).
    panning: Option<(f64, f64)>,
    /// The zoomed output (surface index) and its view; the others show the picture 1:1.
    zoom: Option<(usize, View)>,
    zoom_anim: Option<ZoomAnim>,
    drag: Option<(f64, f64)>,
    result: Option<Selection>,

    /// The drawing toolbar (None when turned off in the config).
    editor: Option<Editor>,
    mods: Modifiers,
    fx: FxCache,
    cursor_icon: Option<CursorIcon>,
    bench: Option<bench::Bench>,

    conn: Connection,
    gpu: Option<gpu::Gpu>,
    /// Where the thread starting the graphics card reports; taken once it is started.
    gpu_tx: Option<calloop::channel::Sender<gpu::Gpu>>,
}

/// What takes time to start, ready before it is needed (see [`crate::standby`]).
pub struct Warm {
    pub(crate) conn: Connection,
    gpu: Option<gpu::Gpu>,
    text: Option<Text>,
}

impl Warm {
    pub fn new() -> Result<Warm> {
        let conn = Connection::connect_to_env().context("connecting to Wayland")?;
        let gpu = gpu::Gpu::new(&conn).map_err(|e| eprintln!("niriscreen: drawing on the CPU: {e:#}")).ok();
        let theme = crate::config::Config::load().map(|c| c.theme_path()).and_then(|p| Theme::load(&p)).unwrap_or_default();
        let text = Text::load(&theme.font.family)?;
        text.bold();
        Ok(Warm { conn, gpu, text: Some(text) })
    }

    pub fn take_text(&mut self) -> Option<Text> {
        self.text.take()
    }
}

/// Loads the theme and its font (unless it is `loaded` already) on a thread: started
/// before the capture, they are ready by the time the overlay needs them.
pub fn preload(theme_path: &Path, loaded: Option<Text>) -> std::thread::JoinHandle<Result<(Theme, Text)>> {
    let path = theme_path.to_path_buf();
    std::thread::spawn(move || {
        let theme = Theme::load(&path).unwrap_or_else(|e| {
            eprintln!("niriscreen: {e:#}; using the default theme");
            Theme::default()
        });
        if let Some(text) = loaded.filter(|t| t.family() == theme.font.family) {
            return Ok((theme, text));
        }
        let text = Text::load(&theme.font.family)?;
        text.bold(); // the toolbar's Text and Step tools; another font lookup
        Ok((theme, text))
    })
}

/// Shows the overlay, with the theme and font from [`preload`]. `toolbar_on`: the output (by name) whose top the drawing toolbar
/// starts on; None hides the toolbar.
///
/// `with_cursor` is the same capture with the pointer in it; `show_cursor` says which one
/// the overlay starts with (the toolbar switches between them).
pub fn select(
    shot: Arc<Screenshot>,
    with_cursor: Option<Arc<Screenshot>>,
    show_cursor: bool,
    windows: Vec<Window>,
    theme_path: &Path,
    preloaded: std::thread::JoinHandle<Result<(Theme, Text)>>,
    toolbar_on: Option<Option<String>>,
    warm: Option<Warm>,
) -> Result<Selection> {
    let show_cursor = show_cursor && with_cursor.is_some();
    let (theme, text) = preloaded.join().map_err(|_| anyhow!("loading the theme failed"))??;
    let magnifier_file = crate::paths::state_dir().join("magnifier.json");
    let magnifier = LastMagnifier::load(&magnifier_file, &theme);

    let (conn, gpu) = match warm {
        // The card may have lost its memory while waiting (a suspend): look before using it.
        Some(w) => (w.conn, w.gpu.filter(|g| g.works())),
        None => (Connection::connect_to_env().context("connecting to Wayland")?, None),
    };
    let (globals, mut queue) = registry_queue_init::<App>(&conn)?;
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh).context("no wl_compositor")?;
    let layer_shell = LayerShell::bind(&globals, &qh).context("compositor has no wlr-layer-shell")?;
    let shm = Shm::bind(&globals, &qh).context("no wl_shm")?;
    let pool = SlotPool::new(1920 * 1080 * 4, &shm)?;

    let mut app = App {
        registry: RegistryState::new(&globals),
        seat: SeatState::new(&globals, &qh),
        outputs: OutputState::new(&globals, &qh),
        shm,
        compositor,
        pool,
        surfaces: Vec::new(),
        pointer: None,
        keyboard: None,
        qh: qh.clone(),
        shot: if show_cursor { with_cursor.clone().unwrap_or_else(|| shot.clone()) } else { shot.clone() },
        plain: shot,
        with_cursor,
        show_cursor,
        windows,
        theme,
        theme_path: theme_path.to_path_buf(),
        watched: Vec::new(),
        watcher: None,
        reload_tx: None,
        text,
        magnifier: magnifier.on.then_some(magnifier.size),
        magnifier_last: magnifier.size,
        scrolled: 0.0,
        stats: std::env::var_os("NIRISCREEN_DEBUG").map(|_| Stats {
            since: std::time::Instant::now(),
            frames: 0,
            damaged_px: 0,
            surface_px: 0,
            paint_time: Default::default(),
        }),
        cursor: None,
        screen_cursor: None,
        panning: None,
        zoom: None,
        zoom_anim: None,
        drag: None,
        result: None,
        editor: None,
        mods: Modifiers::default(),
        fx: FxCache::default(),
        cursor_icon: None,
        bench: bench::Bench::from_env(),
        conn: conn.clone(),
        gpu,
        gpu_tx: None,
    };
    queue.roundtrip(&mut app)?;
    queue.roundtrip(&mut app)?;

    for output in app.outputs.outputs().collect::<Vec<_>>() {
        let Some(name) = app.outputs.info(&output).and_then(|i| i.name) else { continue };
        let Some(shot) = app.shot.outputs.iter().position(|o| o.name == name) else { continue };
        let surface = app.compositor.create_surface(&qh);
        let layer = layer_shell.create_layer_surface(&qh, surface, Layer::Overlay, Some("niriscreen"), Some(&output));
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_exclusive_zone(-1);
        if app.bench.is_some() {
            // Only something to look at: the keyboard and the mouse stay with the desktop.
            layer.set_input_region(Some(Region::new(&app.compositor)?.wl_region()));
        } else {
            layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        }
        layer.set_size(0, 0);
        layer.commit();
        app.surfaces.push(Surf {
            output: name,
            shot,
            layer,
            width: 0,
            height: 0,
            configured: false,
            dirty: true,
            frame_pending: false,
            backdrop: None,
            bufs: Vec::new(),
            frame_no: 0,
            history: VecDeque::new(),
            painted: None,
            canvas: None,
            shown: None,
        });
    }
    if app.surfaces.is_empty() {
        return Err(anyhow!("no outputs to show the overlay on"));
    }
    if let Some(focused) = toolbar_on {
        let home = focused
            .and_then(|name| app.surfaces.iter().position(|s| s.output == name))
            .unwrap_or(0);
        app.editor = Some(Editor::new(app.output_rect(home)));
    }

    let mut event_loop: EventLoop<App> = EventLoop::try_new()?;
    WaylandSource::new(conn.clone(), queue).insert(event_loop.handle()).map_err(|e| anyhow!("{e}"))?;

    // Live theme: watcher thread → channel → reload on the event loop.
    let (tx, rx) = calloop::channel::channel::<()>();
    event_loop
        .handle()
        .insert_source(rx, |ev, _, app: &mut App| {
            if let calloop::channel::Event::Msg(()) = ev {
                app.reload_theme();
            }
        })
        .map_err(|e| anyhow!("{e}"))?;
    app.reload_tx = Some(tx);
    app.rewatch();

    let (tx, rx) = calloop::channel::channel();
    event_loop
        .handle()
        .insert_source(rx, |ev, _, app: &mut App| {
            if let calloop::channel::Event::Msg(gpu) = ev {
                app.gpu = Some(gpu);
                // Take over the output about to be zoomed now, not on its first step.
                if let Some(idx) = app.screen_cursor.and_then(|g| app.surface_at(g)) {
                    app.draw(idx);
                }
            }
        })
        .map_err(|e| anyhow!("{e}"))?;
    // `NIRISCREEN_GPU=0` keeps everything on the CPU, to compare or to rule out a driver.
    if app.gpu.is_none() && std::env::var("NIRISCREEN_GPU").as_deref() != Ok("0") {
        app.gpu_tx = Some(tx);
    }

    if app.bench.is_some() {
        app.start_gpu();
        bench::start(&event_loop.handle())?;
    }

    while app.result.is_none() {
        event_loop.dispatch(None, &mut app)?;
    }
    let result = app.result.take().unwrap();
    // Unmap right away so the overlay is gone before encoding/clipboard work starts.
    for s in &app.surfaces {
        s.layer.wl_surface().attach(None, 0, 0);
        s.layer.commit();
    }
    conn.flush()?;
    if let Some(gpu) = app.gpu.take() {
        for c in app.surfaces.iter_mut().filter_map(|s| s.canvas.take()) {
            gpu.release(c);
        }
    }
    let left = LastMagnifier { on: app.magnifier.is_some(), size: app.magnifier_last, ..LastMagnifier::of(&app.theme) };
    if left != magnifier
        && let Err(e) = left.save(&magnifier_file)
    {
        eprintln!("niriscreen: magnifier size not kept: {e:#}");
    }
    Ok(result)
}

/// The magnifier as the wheel (or M) left it, for the next capture.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
struct LastMagnifier {
    on: bool,
    /// Picture pixels across.
    size: u32,
    /// The theme's size and zoom then: once they are changed, the theme counts again.
    theme: (u32, u32),
}

impl LastMagnifier {
    fn of(theme: &Theme) -> Self {
        let m = &theme.magnifier;
        Self { on: true, size: m.pixels.clamp(3, 61) | 1, theme: (m.pixels, m.zoom) }
    }

    /// The theme's when nothing (usable) is kept.
    fn load(file: &Path, theme: &Theme) -> Self {
        let fresh = Self::of(theme);
        std::fs::read_to_string(file)
            .ok()
            .and_then(|t| serde_json::from_str::<Self>(&t).ok())
            .filter(|m| m.theme == fresh.theme && (3..=201).contains(&m.size))
            .unwrap_or(fresh)
    }

    fn save(&self, file: &Path) -> Result<()> {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        Ok(std::fs::write(file, serde_json::to_string(self)?)?)
    }
}

impl App {
    /// (Re)starts watching every file of the theme chain; `extends` may have changed.
    fn rewatch(&mut self) {
        let files = Theme::files(&self.theme_path);
        if files == self.watched && self.watcher.is_some() {
            return;
        }
        let Some(tx) = self.reload_tx.clone() else { return };
        self.watcher = watch::watch_files(&files, move || {
            let _ = tx.send(());
        })
        .map_err(|e| eprintln!("niriscreen: theme will not live-reload: {e:#}"))
        .ok();
        self.watched = files;
    }

    fn reload_theme(&mut self) {
        self.rewatch();
        match Theme::load(&self.theme_path) {
            Ok(theme) => {
                if theme.font.family != self.text.family() {
                    match Text::load(&theme.font.family) {
                        Ok(t) => self.text = t,
                        Err(e) => eprintln!("niriscreen: {e:#}"),
                    }
                }
                if theme.magnifier.pixels != self.theme.magnifier.pixels {
                    self.magnifier_last = theme.magnifier.pixels.clamp(3, 61) | 1;
                    self.magnifier = self.magnifier.map(|_| self.magnifier_last);
                }
                self.theme = theme;
                for s in &mut self.surfaces {
                    s.backdrop = None; // dim layer depends on the theme
                }
                self.redraw_all();
            }
            // Mid-edit files are often briefly invalid: keep the current theme.
            Err(e) => eprintln!("niriscreen: theme not applied: {e:#}"),
        }
    }

    fn surface_index(&self, surface: &wl_surface::WlSurface) -> Option<usize> {
        self.surfaces.iter().position(|s| s.layer.wl_surface() == surface)
    }

    fn redraw_all(&mut self) {
        for i in 0..self.surfaces.len() {
            self.surfaces[i].dirty = true;
            self.draw(i);
        }
    }

    /// The output's rectangle in the global layout.
    fn output_rect(&self, idx: usize) -> Rect {
        // The captured logical geometry: known before the surface is configured (the
        // toolbar is placed then), and what the surface gets configured to anyway.
        self.shot.outputs[self.surfaces[idx].shot].logical
    }

    fn to_global(&self, idx: usize, x: f64, y: f64) -> (f64, f64) {
        let o = self.output_rect(idx);
        (o.x + x, o.y + y)
    }

    fn surface_at(&self, p: (f64, f64)) -> Option<usize> {
        (0..self.surfaces.len()).find(|&i| self.output_rect(i).contains(p))
    }

    /// The cursor in this output's coordinates, if it is on this output.
    /// Zoom of output `idx`.
    fn view(&self, idx: usize) -> View {
        match self.zoom {
            Some((i, v)) if i == idx => v,
            _ => View::IDENTITY,
        }
    }

    /// Screen point (global) → point in the picture (global).
    pub(crate) fn to_content(&self, g: (f64, f64)) -> (f64, f64) {
        let Some((idx, v)) = self.zoom else { return g };
        let o = self.output_rect(idx);
        if !o.contains(g) {
            return g;
        }
        let c = v.inv((g.0 - o.x, g.1 - o.y));
        (c.0 + o.x, c.1 + o.y)
    }

    /// Zooms by `factor` around screen point `at` (global), on the output under it;
    /// `None` resets the zoom.
    pub(crate) fn zoom_at(&mut self, at: (f64, f64), factor: Option<f64>) {
        let under = self.surface_at(at);
        let idx = match factor {
            None => self.zoom.map(|(idx, _)| idx),
            Some(_) => under,
        };
        let Some(idx) = idx else { return };
        let o = self.output_rect(idx);
        let local = if under == Some(idx) { (at.0 - o.x, at.1 - o.y) } else { (o.w / 2.0, o.h / 2.0) };
        // Notches add up while an earlier one is still moving.
        let from = self.zoom_anim.as_ref().filter(|a| a.idx == idx).map_or(self.view(idx).z, |a| a.target);
        let target = factor.map_or(1.0, |f| (from * f).clamp(1.0, render::MAX_ZOOM));
        let last = std::time::Instant::now() - std::time::Duration::from_millis(4);
        self.zoom_anim = Some(ZoomAnim { idx, at: local, target, last });
        self.step_zoom();
    }

    /// Moves the zoom towards its target by the time since the last step.
    fn step_zoom(&mut self) {
        let Some(a) = &mut self.zoom_anim else { return };
        let now = std::time::Instant::now();
        let dt = (now - a.last).as_secs_f64().min(0.05);
        a.last = now;
        let (idx, at, target) = (a.idx, a.at, a.target);
        let o = self.output_rect(idx);
        let v = self.view(idx);
        let left = target / v.z;
        let done = left.ln().abs() < 0.004;
        let v = v.zoomed_at(at, if done { left } else { left.powf(1.0 - (-dt / ZOOM_EASE).exp()) }, o.w, o.h);
        if done {
            self.zoom_anim = None;
        }
        self.set_zoom((!v.is_identity() && !(done && target == 1.0)).then_some((idx, v)));
    }

    /// Starts the graphics card up on a thread (once), for zooming and drawing.
    pub(crate) fn start_gpu(&mut self) {
        let Some(tx) = self.gpu_tx.take() else { return };
        let conn = self.conn.clone();
        let debug = self.stats.is_some();
        std::thread::spawn(move || {
            let t = std::time::Instant::now();
            match gpu::Gpu::new(&conn) {
                Ok(gpu) => {
                    if debug {
                        eprintln!("niriscreen: graphics card ready in {:.0} ms", t.elapsed().as_secs_f64() * 1000.0);
                    }
                    let _ = tx.send(gpu);
                }
                Err(e) => eprintln!("niriscreen: drawing on the CPU: {e:#}"),
            }
        });
    }

    /// Ctrl + drag: the zoomed picture follows the pointer moving from `from` to `to`
    /// (global, on screen), as if grabbed, up to its edges.
    pub(crate) fn pan(&mut self, from: (f64, f64), to: (f64, f64)) {
        let Some((idx, v)) = self.zoom else { return };
        let o = self.output_rect(idx);
        let tx = (v.tx + to.0 - from.0).clamp(o.w - o.w * v.z, 0.0);
        let ty = (v.ty + to.1 - from.1).clamp(o.h - o.h * v.z, 0.0);
        self.set_zoom(Some((idx, View { tx, ty, ..v })));
    }

    fn set_zoom(&mut self, new: Option<(usize, View)>) {
        if new == self.zoom {
            return;
        }
        // draw() brings each backdrop to its output's new view.
        self.zoom = new;
        // The pointer now points at another part of the picture.
        self.cursor = self.screen_cursor.map(|g| self.to_content(g)).or(self.cursor);
        if let Some(e) = &mut self.editor {
            let c = self.cursor;
            if let (Some(c), Some(editor::Drag::Draw)) = (c, e.drag) {
                e.draw_to(c, self.mods.shift, self.mods.alt);
            }
        }
        self.redraw_all();
    }

    /// The pointer on output `idx`'s surface, if it is there.
    fn screen_local(&self, idx: usize) -> Option<(f64, f64)> {
        let c = self.screen_cursor?;
        (self.surface_at(c) == Some(idx)).then(|| {
            let o = self.output_rect(idx);
            (c.0 - o.x, c.1 - o.y)
        })
    }

    fn local_cursor(&self, idx: usize) -> Option<(f64, f64)> {
        let c = self.cursor?;
        (self.surface_at(c) == Some(idx)).then(|| {
            let o = self.output_rect(idx);
            (c.0 - o.x, c.1 - o.y)
        })
    }

    /// A drawing tool is active, or the pointer is on the toolbar: no selection
    /// crosshair, magnifier or window highlight then.
    fn tool_mode(&self) -> bool {
        self.editor.as_ref().is_some_and(|e| e.mode != Mode::Select || e.hover.is_some() || e.drag.is_some())
    }

    fn hover(&self, idx: usize) -> Option<&Window> {
        if self.drag.is_some() || self.tool_mode() {
            return None;
        }
        let p = self.local_cursor(idx)?;
        let out = &self.surfaces[idx].output;
        self.windows.iter().find(|w| &w.output == out && w.rect.contains(p))
    }

    /// The drag selection in global coordinates, kept inside the captured outputs.
    fn selection_global(&self) -> Option<Rect> {
        let r = Rect::from_points(self.drag?, self.cursor?);
        match self.shot.bounds() {
            Some(b) => r.intersect(&b),
            None => Some(r),
        }
    }

    /// The selection in this output's coordinates. Not clipped: the parts beyond the
    /// output fall outside the surface, so the border shows only on the real edges.
    fn selection(&self, idx: usize) -> Option<Rect> {
        let r = self.selection_global()?;
        let o = self.output_rect(idx);
        Some(Rect::new(r.x - o.x, r.y - o.y, r.w, r.h))
    }

    /// Where this output may place the selection's size label (its own coordinates): the
    /// output holding the selection's top-left corner. Elsewhere it lands off-surface, so
    /// the label appears once.
    fn label_area(&self, idx: usize) -> Rect {
        let o = self.output_rect(idx);
        let home = self
            .selection_global()
            .and_then(|r| self.surface_at((r.x, r.y)).or_else(|| (0..self.surfaces.len()).find(|&i| self.output_rect(i).intersect(&r).is_some())))
            .map(|i| self.output_rect(i))
            .unwrap_or(o);
        Rect::new(home.x - o.x, home.y - o.y, home.w, home.h)
    }

    /// Paints and commits one output if anything on it changed since the last frame.
    fn draw(&mut self, idx: usize) {
        let s = &self.surfaces[idx];
        if !s.configured || s.width == 0 || s.height == 0 {
            return;
        }
        if s.frame_pending {
            self.surfaces[idx].dirty = true;
            return;
        }
        let (w, h) = (s.width, s.height);
        let full = IRect::new(0, 0, w as i32, h as i32);
        let on_gpu = self.use_gpu(idx);

        // Taken out for the duration of the frame, so the scene can borrow it while the
        // surface state is updated.
        let backdrop = match self.surfaces[idx].backdrop.take() {
            Some(mut b) => {
                // Zoomed or panned since the last frame: redraw it in place, repaint all.
                if !on_gpu && b.set_view(&self.shot.outputs[self.surfaces[idx].shot], self.view(idx)) {
                    self.surfaces[idx].invalidate();
                }
                b
            }
            None => {
                self.surfaces[idx].invalidate();
                Backdrop::new(&self.shot.outputs[self.surfaces[idx].shot], w, h, &self.theme, self.view(idx))
            }
        };
        // Drawing tools and the toolbar hide the selection crosshair and magnifier.
        let cursor = if self.tool_mode() { None } else { self.screen_local(idx) };
        let selection = self.selection(idx);
        let label_area = self.label_area(idx);
        let edit = self.edit_view(idx);
        let hover = self.hover(idx).cloned();
        let shot = self.shot.clone();
        let scene = Scene {
            theme: &self.theme,
            text: &self.text,
            backdrop: &backdrop,
            shot: &shot.outputs[self.surfaces[idx].shot],
            cursor,
            selection,
            hover: hover.as_ref(),
            label_area,
            magnifier: self.magnifier,
            edit,
            fx: &self.fx,
            view: self.view(idx),
            layer_only: on_gpu,
        };
        let t0 = std::time::Instant::now();
        let mut items = render::items(&scene);
        let reveal = items.iter().find_map(|i| if let Item::Reveal(r) = i { Some(IRect::around(r.rounded(), 0.0)) } else { None });
        if on_gpu {
            items.retain(|i| !matches!(i, Item::Reveal(_)));
        }

        let surf = &mut self.surfaces[idx];
        let damage = match &surf.painted {
            None => vec![full],
            Some((prev, prev_bounds)) => render::normalize(&render::damage(&scene, prev, prev_bounds, &items), w, h),
        };
        if let (true, Some(gpu), Some(canvas)) = (on_gpu, &self.gpu, &mut surf.canvas) {
            let image = &scene.shot.image;
            let bg = gpu::Background { view: scene.view, reveal, dim: self.theme.dim };
            let shown = Some((bg, image.data.as_ptr() as usize));
            surf.dirty = false;
            if !damage.is_empty() || surf.shown != shown {
                for r in &damage {
                    render::repaint(&scene, &items, *r, canvas.layer.data_mut(), w, h);
                }
                let surface = surf.layer.wl_surface();
                surface.frame(&self.qh, surface.clone());
                surf.frame_pending = true;
                if let Err(e) = gpu.show(canvas, image, &bg, &damage) {
                    eprintln!("niriscreen: drawing on the graphics card: {e:#}");
                    self.result = Some(Selection::Cancelled);
                }
                surf.shown = shown;
                let bounds = items.iter().map(|i| render::bounds(&scene, i)).collect();
                surf.painted = Some((items, bounds));
                if let Some(st) = &mut self.stats {
                    st.frame(damage.iter().map(IRect::area).sum(), w as i64 * h as i64, t0.elapsed());
                }
            }
            surf.backdrop = Some(backdrop);
            return;
        }
        if damage.is_empty() {
            // Nothing moved on this output: no repaint, no commit, no upload.
            surf.dirty = false;
            surf.backdrop = Some(backdrop);
            return;
        }
        surf.frame_no += 1;
        let frame_no = surf.frame_no;
        surf.history.push_back((frame_no, damage.clone()));
        while surf.history.len() > 8 {
            surf.history.pop_front();
        }

        // A buffer the compositor is not reading from, or a new one.
        let pool = &mut self.pool;
        let free = surf.bufs.iter().position(|b| b.buf.canvas(pool).is_some());
        let bi = match free {
            Some(i) => i,
            None => match pool.create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888) {
                Ok((buf, _)) => {
                    surf.bufs.push(SurfBuf { buf, drawn: None });
                    surf.bufs.len() - 1
                }
                Err(e) => {
                    eprintln!("niriscreen: buffer: {e}");
                    surf.backdrop = Some(backdrop);
                    return;
                }
            },
        };

        // Bring that buffer from the frame it shows up to this one.
        let region = match surf.bufs[bi].drawn {
            Some(f) if surf.history.front().is_some_and(|(first, _)| *first <= f + 1) => {
                let since: Vec<IRect> =
                    surf.history.iter().filter(|(n, _)| *n > f).flat_map(|(_, r)| r.iter().copied()).collect();
                render::normalize(&since, w, h)
            }
            _ => vec![full],
        };
        let canvas = surf.bufs[bi].buf.canvas(pool).expect("buffer checked free above");
        if region == [full] {
            let pm = PixmapMut::from_bytes(canvas, w, h).expect("buffer size");
            render::paint_region(&scene, &items, &mut Target { pm, ox: 0, oy: 0 });
        } else {
            for r in &region {
                render::repaint(&scene, &items, *r, canvas, w, h);
            }
        }

        let surface = surf.layer.wl_surface();
        for r in &damage {
            surface.damage_buffer(r.x, r.y, r.w, r.h);
        }
        surface.frame(&self.qh, surface.clone());
        surf.bufs[bi].buf.attach_to(surface).ok();
        surf.layer.commit();
        surf.bufs[bi].drawn = Some(frame_no);
        let bounds = items.iter().map(|i| render::bounds(&scene, i)).collect();
        surf.painted = Some((items, bounds));
        surf.frame_pending = true;
        surf.dirty = false;
        surf.backdrop = Some(backdrop);
        if let Some(st) = &mut self.stats {
            st.frame(damage.iter().map(IRect::area).sum(), w as i64 * h as i64, t0.elapsed());
        }
    }

    /// Whether output `idx` draws on the graphics card: from its first zoom (or a held
    /// Ctrl) or drawing tool on, once the card is ready. Hands the surface over if need be.
    /// Merely selecting a region repaints little and keeps up on the CPU.
    fn use_gpu(&mut self, idx: usize) -> bool {
        let editing = self.editor.as_ref().is_some_and(|e| e.mode != Mode::Select);
        if editing {
            self.start_gpu();
        }
        let Some(gpu) = &self.gpu else { return false };
        if self.surfaces[idx].canvas.is_some() {
            return true;
        }
        let under_pointer = self.screen_cursor.and_then(|g| self.surface_at(g)) == Some(idx);
        if self.view(idx).is_identity() && !((self.mods.ctrl || editing) && under_pointer) {
            return false;
        }
        let s = &mut self.surfaces[idx];
        match gpu.canvas(s.layer.wl_surface(), s.width, s.height) {
            Ok(c) => {
                s.canvas = Some(c);
                s.painted = None;
                s.history.clear();
                true
            }
            Err(e) => {
                eprintln!("niriscreen: drawing on the CPU: {e:#}");
                self.gpu = None;
                false
            }
        }
    }

    /// Shows (and will capture) the screenshot with or without the pointer.
    fn set_show_cursor(&mut self, on: bool) {
        let Some(with) = &self.with_cursor else { return };
        self.show_cursor = on;
        self.shot = if on { with.clone() } else { self.plain.clone() };
        for s in &mut self.surfaces {
            s.backdrop = None; // rebuilt from the other screenshot, fully repainted
        }
        self.fx = FxCache::default(); // blur and pixelate read the screenshot
        self.redraw_all();
    }

    pub(crate) fn toggle_cursor(&mut self) {
        self.set_show_cursor(!self.show_cursor);
    }

    /// Edit mode as seen by output `idx` (its coordinates).
    fn edit_view(&self, idx: usize) -> Option<EditView> {
        let e = self.editor.as_ref()?;
        let o = self.output_rect(idx);
        let (dx, dy) = (-o.x, -o.y);
        let tb = e.toolbar().translated(dx, dy);
        let mut swatches = vec![self.theme.accent];
        swatches.extend(PALETTE);
        let mut annotations: Vec<Annotation> = e.annotations.iter().map(|a| a.translated(dx, dy)).collect();
        annotations.extend(e.drawing.iter().map(|a| a.translated(dx, dy)));
        let typing = e.typing.as_ref().map(|a| a.translated(dx, dy));
        annotations.extend(typing.clone());
        // With a drawing tool: its size and keys. In selection mode the usual hints.
        let hint = e.size_label().map(|size| {
            format!(
                "{size}   ·   {}",
                tr!(
                    "Колесо — размер   ·   S — выделить и снять   ·   Ctrl+Z — отменить   ·   ПКМ — отменить фигуру   ·   Esc — выход",
                    "Wheel: size   ·   S: select and capture   ·   Ctrl+Z: undo   ·   Right click: drop shape   ·   Esc: quit"
                )
            )
        });
        Some(EditView {
            annotations,
            typing,
            toolbar: ToolbarView {
                tb,
                hover: e.hover,
                mode: e.mode,
                swatch: e.swatch,
                swatches,
                can_undo: e.can_undo(),
                can_redo: e.can_redo(),
                cursor: self.with_cursor.is_some().then_some(self.show_cursor),
            },
            hint,
            outline: match (e.mode, e.drag) {
                (_, Some(Drag::Shape { idx, .. })) => e.annotations.get(idx),
                (_, Some(Drag::Resize { idx, .. })) => e.annotations.get(idx),
                // A cut being dragged out shows its outline (the piece hasn't moved yet).
                (Mode::Draw(crate::annotate::Tool::Cut), Some(Drag::Draw)) => e.drawing.as_ref(),
                (Mode::Move | Mode::Resize | Mode::Draw(crate::annotate::Tool::Cut), _) => e.hover_shape.and_then(|i| e.annotations.get(i)),
                _ => None,
            }
            .map(|a| {
                let b = a.grab_rect(&self.text);
                Rect::new(b.x + dx - 3.0, b.y + dy - 3.0, b.w + 6.0, b.h + 6.0)
            }),
        })
    }

    /// A region was chosen: capture it, with everything drawn on it.
    fn choose(&mut self, rect: Rect) {
        let annotations = self.editor.as_mut().map(Editor::take_annotations).unwrap_or_default();
        self.result = Some(Selection::Area { rect, annotations, cursor: self.show_cursor });
    }

    /// A click without dragging: the window under it, or the whole output.
    fn finish_click(&mut self, p: (f64, f64)) {
        let Some(idx) = self.surface_at(p) else { return };
        let o = self.output_rect(idx);
        let out = &self.surfaces[idx].output;
        let rect = match self.windows.iter().find(|w| &w.output == out && w.rect.contains((p.0 - o.x, p.1 - o.y))) {
            Some(w) => Rect::new(w.rect.x + o.x, w.rect.y + o.y, w.rect.w, w.rect.h),
            None => o,
        };
        self.choose(rect);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magnifier_is_kept_until_the_theme_changes_it() {
        let file = std::env::temp_dir().join(format!("niriscreen-magnifier-{}.json", std::process::id()));
        let mut theme = Theme::default();
        let fresh = LastMagnifier::of(&theme);
        assert_eq!(LastMagnifier::load(&file, &theme), fresh, "nothing kept yet");
        let left = LastMagnifier { on: false, size: 31, ..fresh };
        left.save(&file).unwrap();
        assert_eq!(LastMagnifier::load(&file, &theme), left);
        theme.magnifier.pixels = 21;
        assert_eq!(LastMagnifier::load(&file, &theme).size, 21, "changed in the settings since");
        std::fs::write(&file, "{oops").unwrap();
        assert_eq!(LastMagnifier::load(&file, &theme), LastMagnifier::of(&theme));
        std::fs::remove_file(file).ok();
    }
}
