//! niriscreen settings window (GTK4 + libadwaita).
//!
//! A separate binary so nothing resident links GTK: the tray launches it on demand, and
//! the process exits as soon as the window closes (GApplication without a hold). Second
//! launches just raise the open window (single instance over D-Bus).
//!
//! Every change is written immediately: config.toml for settings, theme.json for looks
//! (an open overlay repaints live), and niri's include file whenever keys change.

mod appearance;
mod general;
mod hotkeys;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use niriscreen::config::Config;
use niriscreen::niri::binds::{self, IncludeState, SyncNote};
use niriscreen::theme::Theme;
use niriscreen::{i18n, tr, trf};

/// D-Bus name for single-instance and `--quit`; GTK needs a dotted name here. What docks
/// see is the window's Wayland app_id, set to plain `niriscreen` in `build_window`.
const APP_ID: &str = "niriscreen.Settings";

fn main() -> glib::ExitCode {
    let cfg = Config::load().unwrap_or_default();
    i18n::init(cfg.language);
    let app = adw::Application::builder().application_id(APP_ID).build();

    let quit = gtk::gio::ActionEntry::builder("quit").activate(|app: &adw::Application, _, _| app.quit()).build();
    app.add_action_entries([quit]);

    // `--quit`: close a running settings window (the tray's "Quit" does this). A plain
    // org.gtk.Actions call to the running instance; nothing to do if none is running.
    if std::env::args().any(|a| a == "--quit") {
        quit_running();
        return glib::ExitCode::SUCCESS;
    }

    app.connect_activate(|app| {
        if let Some(win) = app.active_window() {
            win.present();
            return;
        }
        build_window(app);
    });
    app.run_with_args::<&str>(&[])
}

fn quit_running() {
    use gtk::gio;
    use gtk::glib::Variant;
    use gtk::prelude::ToVariant;
    let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) else { return };
    let path = format!("/{}", APP_ID.replace('.', "/"));
    let args = ("quit", Vec::<Variant>::new(), std::collections::HashMap::<String, Variant>::new()).to_variant();
    let _ = bus.call_sync(
        Some(APP_ID),
        &path,
        "org.gtk.Actions",
        "Activate",
        Some(&args),
        None,
        gio::DBusCallFlags::NO_AUTO_START,
        1000,
        gio::Cancellable::NONE,
    );
}

/// Shared state of the window.
pub struct Ctx {
    pub cfg: RefCell<Config>,
    pub theme_path: PathBuf,
    pub window: adw::ApplicationWindow,
    toasts: RefCell<adw::ToastOverlay>,
}

pub type CtxRef = Rc<Ctx>;

impl Ctx {
    pub fn toast(&self, msg: &str) {
        let t = adw::Toast::new(msg);
        t.set_timeout(4);
        self.toasts.borrow().add_toast(t);
    }

    /// Mutates the config and writes it. The file is re-read first, so edits made
    /// elsewhere while the window is open (by hand, by the CLI) are kept.
    pub fn edit(&self, f: impl FnOnce(&mut Config)) {
        if let Ok(fresh) = Config::load() {
            *self.cfg.borrow_mut() = fresh;
        }
        f(&mut self.cfg.borrow_mut());
        if let Err(e) = self.cfg.borrow().save() {
            self.toast(&trf!("Не удалось сохранить: {:#}", "Could not save: {:#}", e));
        }
    }

    /// Sets (`Some`, JSON or plain string) or removes (`None`) a theme value.
    pub fn theme_set(&self, key: &str, value: Option<&str>) {
        if let Err(e) = Theme::edit_file(&self.theme_path, key, value) {
            self.toast(&trf!("Тема: {:#}", "Theme: {:#}", e));
        }
    }

    pub fn theme(&self) -> Theme {
        Theme::load(&self.theme_path).unwrap_or_default()
    }

    /// Regenerates niri's include file and reports the outcome as a toast.
    pub fn sync_binds(&self) {
        let cfg = self.cfg.borrow().clone();
        match binds::sync(&cfg, true) {
            Ok(r) => {
                let conflicts: Vec<String> = r
                    .notes
                    .iter()
                    .filter_map(|n| match n {
                        SyncNote::Conflict { key, other, .. } => Some(format!("{key} → {}", other.describe())),
                        _ => None,
                    })
                    .collect();
                let msg = if let Some(err) = r.validate_error {
                    let first = err.lines().next().unwrap_or("").to_string();
                    if r.reverted {
                        trf!(
                            "niri не принял изменения, прежние настройки восстановлены: {}",
                            "niri rejected the change; previous config restored: {}",
                            first
                        )
                    } else {
                        trf!("niri не принял настройки: {}", "niri rejected the config: {}", first)
                    }
                } else if !conflicts.is_empty() {
                    trf!("Клавиша уже занята в niri: {}", "Key already used in niri: {}", conflicts.join(", "))
                } else if r.include == IncludeState::Added {
                    tr!("Горячие клавиши подключены к niri", "Hotkeys added to niri").to_string()
                } else {
                    tr!("Горячие клавиши применены в niri", "Hotkeys applied in niri").to_string()
                };
                self.toast(&msg);
            }
            Err(e) => self.toast(&trf!("niri: {:#}", "niri: {:#}", e)),
        }
    }

    /// Rebuilds all pages (after a language switch).
    pub fn rebuild(self: &Rc<Self>) {
        let content = build_content(self);
        self.window.set_content(Some(&content));
    }
}

fn build_window(app: &adw::Application) {
    gtk::Window::set_default_icon_name("niriscreen");
    // Same typeface as the overlay, whatever the desktop's UI font is.
    let css = gtk::CssProvider::new();
    css.load_from_string("window { font-family: \"Adwaita Sans\", sans-serif; }");
    if let Some(display) = gtk::gdk::Display::default() {
        gtk::style_context_add_provider_for_display(&display, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    }
    let cfg = Config::load().unwrap_or_else(|e| {
        eprintln!("niriscreen-settings: {e:#}");
        Config::default()
    });
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .default_width(720)
        .default_height(760)
        .width_request(360)
        .height_request(300)
        .icon_name("niriscreen")
        .build();
    let ctx = Rc::new(Ctx {
        theme_path: cfg.theme_path(),
        cfg: RefCell::new(cfg),
        window: window.clone(),
        toasts: RefCell::new(adw::ToastOverlay::new()),
    });
    ctx.rebuild();
    // Wayland app_id = launcher entry name (niriscreen.desktop): docks then show this
    // window as niriscreen with its icon instead of guessing from the title.
    // GTK sets its own ID while mapping, so ours goes in right after.
    window.connect_map(|w| {
        if let Some(t) = w.surface().and_then(|s| s.downcast::<gdk_wayland::WaylandToplevel>().ok()) {
            t.set_application_id(niriscreen::desktop::APP_ID);
        }
    });
    window.present();
}

fn build_content(ctx: &CtxRef) -> gtk::Widget {
    ctx.window.set_title(Some(tr!("Настройки niriscreen", "niriscreen settings")));

    let stack = adw::ViewStack::new();
    stack.add_titled_with_icon(&general::page(ctx), Some("general"), tr!("Основное", "General"), "preferences-system-symbolic");
    stack.add_titled_with_icon(&hotkeys::page(ctx), Some("hotkeys"), tr!("Горячие клавиши", "Hotkeys"), "input-keyboard-symbolic");
    stack.add_titled_with_icon(&appearance::page(ctx), Some("appearance"), tr!("Вид", "Appearance"), "applications-graphics-symbolic");

    let switcher = adw::ViewSwitcher::builder().stack(&stack).policy(adw::ViewSwitcherPolicy::Wide).build();
    let header = adw::HeaderBar::builder().title_widget(&switcher).build();
    let bottom = adw::ViewSwitcherBar::builder().stack(&stack).build();

    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.add_bottom_bar(&bottom);
    view.set_content(Some(&stack));

    // Narrow window: tabs move to the bottom bar.
    let bp = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        520.0,
        adw::LengthUnit::Sp,
    ));
    bp.add_setter(&switcher, "visible", Some(&false.to_value()));
    bp.add_setter(&bottom, "reveal", Some(&true.to_value()));
    ctx.window.add_breakpoint(bp);

    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&view));
    *ctx.toasts.borrow_mut() = toasts.clone();
    toasts.upcast()
}
