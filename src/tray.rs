//! Tray icon (StatusNotifierItem over D-Bus, no GTK).
//!
//! The resident part of niriscreen, kept deliberately small (besides the capture process
//! it keeps ready, see [`crate::standby`]): it draws the icon,
//! builds the menu, and launches everything else as child processes — captures
//! (`niriscreen run …`) and the settings window (`niriscreen-settings`, a separate
//! binary that exits when its window closes). It watches config.toml, so menu labels and
//! language follow edits live. The icon is a fixed white glyph.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use ksni::blocking::TrayMethods;
use ksni::menu::{MenuItem, StandardItem, SubMenu};

use crate::config::{CaptureKind, Config};
use crate::theme::watch;
use crate::{i18n, icon, paths, pipeline, standby, tr};

/// Captures from the menu wait this long, so the closing menu is not in the frozen frame.
const MENU_DELAY: &str = "0.35";
const ICON_SIZES: [u32; 6] = [16, 22, 24, 32, 48, 64];

struct NiriTray {
    cfg: Config,
    icons: Vec<ksni::Icon>,
    recent: Vec<PathBuf>,
}

pub fn run() -> Result<()> {
    let _lock = single_instance()?;
    let cfg = Config::load()?;
    let standby = standby::Keeper::start(self_exe, cfg.tray.standby);
    // Hidden, the icon is gone altogether (trays differ in what they do with a passive
    // one); this process stays for the standby.
    let icons = icons();
    let show = |cfg: Config| {
        let tray = NiriTray { icons: icons.clone(), cfg, recent: Vec::new() };
        tray.spawn().map_err(|e| anyhow!("{}: {e}", tr!("трей недоступен", "tray unavailable")))
    };
    let mut shown = if cfg.tray.icon { Some(show(cfg)?) } else { None };

    // Reload on config edits. The watcher thread only signals; work happens here.
    let (tx, rx) = mpsc::channel::<()>();
    let _watcher = watch::watch_files(&[paths::config_file()], move || {
        let _ = tx.send(());
    })
    .map_err(|e| eprintln!("niriscreen tray: no live reload: {e:#}"))
    .ok();
    loop {
        if rx.recv().is_err() {
            // No watcher: nothing to reload, just keep serving the icon.
            loop {
                std::thread::park();
            }
        }
        // Editors write in bursts; coalesce them.
        std::thread::sleep(Duration::from_millis(150));
        while rx.try_recv().is_ok() {}

        let Ok(cfg) = Config::load() else { continue };
        i18n::init(cfg.language);
        standby.set_wanted(cfg.tray.standby);
        match &shown {
            Some(handle) if !cfg.tray.icon => {
                handle.shutdown().wait();
                shown = None;
            }
            Some(handle) => {
                if handle.update(|t| t.cfg = cfg).is_none() {
                    return Ok(()); // service gone
                }
            }
            None if cfg.tray.icon => shown = show(cfg).map_err(|e| eprintln!("niriscreen tray: {e:#}")).ok(),
            None => {}
        }
    }
}

fn lock_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    dir.join("niriscreen-tray.lock")
}

/// Whether a tray process currently holds the lock.
pub fn is_running() -> bool {
    std::fs::File::create(lock_path()).is_ok_and(|f| f.try_lock().is_err())
}

/// Holds an exclusive lock for the process lifetime; a second tray exits at once.
fn single_instance() -> Result<std::fs::File> {
    let f = std::fs::File::create(lock_path())?;
    if f.try_lock().is_err() {
        bail!("{}", tr!("трей уже запущен", "the tray is already running"));
    }
    Ok(f)
}

fn icons() -> Vec<ksni::Icon> {
    ICON_SIZES
        .iter()
        .filter_map(|&s| {
            icon::render_argb(icon::TRAY_SVG, s).ok().map(|data| ksni::Icon { width: s as i32, height: s as i32, data })
        })
        .collect()
}

/// Runs a child without leaving a zombie behind.
fn spawn(cmd: &mut Command) {
    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => eprintln!("niriscreen tray: {e}"),
    }
}

/// The main `niriscreen` binary, also when called from `niriscreen-settings`.
fn self_exe() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("niriscreen"));
    if exe.file_name().is_some_and(|n| n == "niriscreen") {
        return exe;
    }
    let sibling = exe.with_file_name("niriscreen");
    if sibling.exists() { sibling } else { PathBuf::from("niriscreen") }
}

/// Main binary path (for launchers and desktop entries).
pub fn main_exe() -> PathBuf {
    self_exe()
}

pub fn settings_exe() -> PathBuf {
    let sibling = self_exe().with_file_name("niriscreen-settings");
    if sibling.exists() { sibling } else { PathBuf::from("niriscreen-settings") }
}

fn open(path: &Path) {
    spawn(Command::new("xdg-open").arg(path));
}

impl ksni::Tray for NiriTray {
    fn id(&self) -> String {
        "niriscreen".into()
    }

    fn title(&self) -> String {
        "niriscreen".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icons.clone()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "niriscreen".into(),
            description: tr!("ЛКМ — скриншот области", "Left click: region screenshot").into(),
            icon_name: String::new(),
            icon_pixmap: Vec::new(),
        }
    }

    /// Left click: the first region workflow, or a plain region capture.
    fn activate(&mut self, _x: i32, _y: i32) {
        let mut cmd = Command::new(self_exe());
        match self.cfg.workflows.iter().find(|w| w.capture == CaptureKind::Region) {
            Some(w) => cmd.args(["run", &w.name]),
            None => cmd.args(["capture", "region"]),
        };
        spawn(&mut cmd);
    }

    fn menu_about_to_show(&mut self) {
        self.recent = pipeline::read_history(6)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|e| e.path)
            .filter(|p| p.exists())
            .take(5)
            .collect();
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items: Vec<MenuItem<Self>> = Vec::new();
        for wf in &self.cfg.workflows {
            let name = wf.name.clone();
            let label = wf.display_title();
            items.push(
                StandardItem {
                    label,
                    icon_name: "camera-photo-symbolic".into(),
                    activate: Box::new(move |_| spawn(Command::new(self_exe()).args(["run", &name, "--delay", MENU_DELAY]))),
                    ..Default::default()
                }
                .into(),
            );
        }
        items.push(MenuItem::Separator);

        let dir = paths::expand(&self.cfg.capture.save_dir);
        items.push(
            StandardItem {
                label: tr!("Открыть папку со скриншотами", "Open screenshots folder").into(),
                icon_name: "folder-pictures-symbolic".into(),
                activate: Box::new(move |_| {
                    let _ = std::fs::create_dir_all(&dir);
                    open(&dir);
                }),
                ..Default::default()
            }
            .into(),
        );
        let recent: Vec<MenuItem<Self>> = self
            .recent
            .iter()
            .map(|p| {
                let p = p.clone();
                StandardItem {
                    label: p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                    activate: Box::new(move |_| open(&p)),
                    ..Default::default()
                }
                .into()
            })
            .collect();
        items.push(
            SubMenu {
                label: tr!("Последние", "Recent").into(),
                icon_name: "document-open-recent-symbolic".into(),
                enabled: !recent.is_empty(),
                submenu: recent,
                ..Default::default()
            }
            .into(),
        );
        items.push(MenuItem::Separator);
        items.push(
            StandardItem {
                label: tr!("Настройки…", "Settings…").into(),
                icon_name: "preferences-system-symbolic".into(),
                activate: Box::new(|_| spawn(&mut Command::new(settings_exe()))),
                ..Default::default()
            }
            .into(),
        );
        items.push(
            StandardItem {
                label: tr!("Скрыть иконку из трея", "Hide tray icon").into(),
                icon_name: "view-conceal-symbolic".into(),
                activate: Box::new(|_| hide_icon()),
                ..Default::default()
            }
            .into(),
        );
        items.push(
            StandardItem {
                label: tr!("Выход", "Quit").into(),
                icon_name: "application-exit-symbolic".into(),
                activate: Box::new(|_| quit_all()),
                ..Default::default()
            }
            .into(),
        );
        items
    }
}

/// Hides the icon (the config watcher takes it down) and says how to get it back.
fn hide_icon() {
    if let Err(e) = Config::set_tray_icon(&paths::config_file(), false) {
        eprintln!("niriscreen tray: {e:#}");
        return;
    }
    spawn(Command::new("notify-send").args(["-a", "niriscreen", "-i", "niriscreen"]).args([
        tr!("Иконка в трее скрыта", "Tray icon hidden"),
        tr!(
            "niriscreen работает в фоне. Чтобы вернуть иконку, запусти его ещё раз из меню приложений.",
            "niriscreen keeps running in the background. Start it from the app launcher again to bring the icon back."
        ),
    ]));
}

/// What the launcher shortcut does: brings a hidden icon back, else starts the tray, or
/// opens the settings when it already runs.
pub fn launch(cfg: &Config) -> Result<()> {
    let hidden = !cfg.tray.icon;
    if hidden {
        Config::set_tray_icon(&paths::config_file(), true)?;
    }
    match is_running() {
        true if hidden => Ok(()), // it watches the config
        true => open_settings(),
        false => start_detached(),
    }
}

/// "Quit" means the whole app: close an open settings window too, then exit.
fn quit_all() -> ! {
    let _ = Command::new(settings_exe())
        .arg("--quit")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    std::process::exit(0)
}

/// Opens the settings window without waiting for it.
pub fn open_settings() -> Result<()> {
    Command::new(settings_exe())
        .stdin(std::process::Stdio::null())
        .spawn()
        .context("starting niriscreen-settings")?;
    Ok(())
}

/// Starts the tray detached from the caller (used after `binds sync` enables autostart,
/// since niri's spawn-at-startup only runs at login).
pub fn start_detached() -> Result<()> {
    Command::new(self_exe())
        .arg("tray")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("starting the tray")?;
    Ok(())
}
