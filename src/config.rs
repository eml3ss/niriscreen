//! `~/.config/niriscreen/config.toml`: workflows ("hotkey → capture → tasks")
//! and where things are saved. Keys are not grabbed by niriscreen itself: they live in the
//! niri config, and `niriscreen binds sync` writes them there from the workflows below.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::encode::Format;
use crate::i18n::Language;
use crate::{paths, tr};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// UI language: auto | ru | en.
    pub language: Language,
    /// Theme file; default `~/.config/niriscreen/theme.json`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<PathBuf>,
    /// Append every capture to `~/.local/state/niriscreen/history.jsonl`.
    pub history: bool,
    pub capture: CaptureConfig,
    pub niri: NiriConfig,
    pub tray: TrayConfig,
    #[serde(rename = "workflow")]
    pub workflows: Vec<Workflow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CaptureConfig {
    pub save_dir: PathBuf,
    /// strftime pattern; `{workflow}` is replaced with the workflow name. The extension
    /// comes from `format` (a trailing image extension in the pattern is ignored).
    pub filename: String,
    pub format: Format,
    /// 1–100 for lossy formats; 100 means lossless where the format has it (JXL, WebP, AVIF).
    pub quality: u8,
    /// Put the pointer into captures. When selecting a region it is the starting state of
    /// the toolbar's cursor button.
    pub show_cursor: bool,
    /// Show the drawing toolbar on the region-selection screen (arrows, text, blur,
    /// pixelate…). Selecting a region captures it with whatever was drawn.
    pub editor: bool,
    /// Highlight the window under the cursor while selecting; a click captures that
    /// window. Off: no highlight, a click captures the whole monitor.
    pub window_snap: bool,
    /// Tasks for `niriscreen capture <kind>` (workflows set their own).
    pub default_tasks: Vec<Task>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TrayConfig {
    /// Start the tray icon with niri (`spawn-at-startup`, written by `binds sync`).
    pub autostart: bool,
    /// Show the icon. Without it the tray process still keeps a capture ready; starting
    /// niriscreen from the launcher brings the icon back.
    pub icon: bool,
    /// Keep a capture process ready (about 30 MB), so the overlay opens sooner and draws
    /// on the graphics card at once.
    pub standby: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NiriConfig {
    /// niri's main config; default `$NIRI_CONFIG` or `~/.config/niri/config.kdl`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<PathBuf>,
    /// File `binds sync` generates; included from the niri config.
    pub binds_file: PathBuf,
    /// Command niri spawns for a bind (use an absolute path if niriscreen is not in PATH).
    pub command: String,
    /// Bind keys niri already uses (e.g. Print in niri's stock config) anyway. Our include
    /// is read last, so our bind wins; the other bind stays untouched in its file.
    pub override_conflicts: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workflow {
    pub name: String,
    /// niri key combo, e.g. "Print", "Mod+Shift+S". No key = run only by name.
    pub key: Option<String>,
    pub capture: CaptureKind,
    #[serde(default = "default_tasks")]
    pub tasks: Vec<Task>,
    /// Title for the tray menu and niri's hotkey overlay. Default: depends on `capture`,
    /// in the UI language.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl Workflow {
    pub fn display_title(&self) -> String {
        self.title.clone().filter(|t| !t.trim().is_empty()).unwrap_or_else(|| self.capture.label().to_string())
    }
}

impl CaptureKind {
    pub const ALL: [CaptureKind; 5] =
        [CaptureKind::Region, CaptureKind::Screen, CaptureKind::All, CaptureKind::Window, CaptureKind::LastRegion];

    pub fn label(self) -> &'static str {
        match self {
            CaptureKind::Region => tr!("Скриншот области", "Region screenshot"),
            CaptureKind::Screen => tr!("Скриншот экрана", "Screen screenshot"),
            CaptureKind::All => tr!("Скриншот всех мониторов", "All monitors screenshot"),
            CaptureKind::Window => tr!("Скриншот окна", "Window screenshot"),
            CaptureKind::LastRegion => tr!("Повторить последнюю область", "Repeat last region"),
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            CaptureKind::Region => "region",
            CaptureKind::Screen => "screen",
            CaptureKind::All => "all",
            CaptureKind::Window => "window",
            CaptureKind::LastRegion => "last-region",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum CaptureKind {
    /// Interactive: drag a region, click a window, or click empty space for the screen.
    Region,
    /// The focused output.
    Screen,
    /// All outputs stitched together.
    All,
    /// The focused window (its visible part).
    Window,
    /// Repeat the last region without the overlay.
    LastRegion,
}

/// One after-capture step. Plain names in TOML (`"save"`), or a table for commands:
/// `{ command = "satty -f {path}" }`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Task {
    Builtin(BuiltinTask),
    Command { command: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BuiltinTask {
    /// Write the PNG to `capture.save_dir`.
    Save,
    /// Put the image on the clipboard.
    Clipboard,
    /// Put the saved file's path on the clipboard.
    ClipboardPath,
    /// Desktop notification with a thumbnail.
    Notify,
}

fn default_tasks() -> Vec<Task> {
    use BuiltinTask::*;
    vec![Task::Builtin(Save), Task::Builtin(Clipboard), Task::Builtin(Notify)]
}

impl Default for Config {
    fn default() -> Self {
        let wf = |name: &str, key: &str, capture| Workflow {
            name: name.into(),
            key: Some(key.into()),
            capture,
            tasks: default_tasks(),
            title: None,
        };
        Self {
            language: Language::Auto,
            theme: None,
            history: true,
            capture: CaptureConfig::default(),
            niri: NiriConfig::default(),
            tray: TrayConfig::default(),
            workflows: vec![
                wf("region", "Print", CaptureKind::Region),
                wf("screen", "Shift+Print", CaptureKind::Screen),
                wf("all", "Ctrl+Shift+Print", CaptureKind::All),
                wf("window", "Ctrl+Print", CaptureKind::Window),
                wf("last-region", "Alt+Print", CaptureKind::LastRegion),
            ],
        }
    }
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            save_dir: PathBuf::from("~/Pictures/Screenshots"),
            filename: "%Y-%m-%d_%H-%M-%S_{workflow}".into(),
            format: Format::Png,
            quality: 90,
            show_cursor: false,
            editor: true,
            window_snap: true,
            default_tasks: default_tasks(),
        }
    }
}

impl Default for TrayConfig {
    fn default() -> Self {
        Self { autostart: true, icon: true, standby: true }
    }
}

impl Default for NiriConfig {
    fn default() -> Self {
        Self {
            config: None,
            binds_file: PathBuf::from("~/.config/niri/niriscreen.kdl"),
            command: "niriscreen".into(),
            override_conflicts: false,
        }
    }
}

impl Config {
    /// Loads the default config file; a missing file means defaults.
    pub fn load() -> Result<Config> {
        Self::load_from(&paths::config_file())
    }

    pub fn load_from(path: &Path) -> Result<Config> {
        let cfg: Config = match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("config {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        let mut seen = std::collections::HashSet::new();
        for w in &self.workflows {
            if !seen.insert(&w.name) {
                bail!("workflow `{}` is defined twice", w.name);
            }
        }
        Ok(())
    }

    /// Writes the config back (used by the settings window). Comments are not preserved.
    pub fn save(&self) -> Result<()> {
        self.save_to(&paths::config_file())
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let body = toml::to_string_pretty(self)?;
        let text = format!(
            "# niriscreen config. Edited by hand or by `niriscreen settings`\n\
             # (the settings window rewrites this file without comments).\n\n{body}"
        );
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Shows or hides the tray icon in the config file, leaving the rest of the file
    /// (comments too) as it is.
    pub fn set_tray_icon(path: &Path, on: bool) -> Result<()> {
        let mut cfg = Self::load_from(path)?;
        if cfg.tray.icon == on {
            return Ok(());
        }
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let edited = with_tray_icon(&text, on);
        // Unusual spelling (an inline table, say): write it out afresh instead.
        if !toml::from_str::<Config>(&edited).is_ok_and(|c| c.tray.icon == on) {
            cfg.tray.icon = on;
            return cfg.save_to(path);
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, edited)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn theme_path(&self) -> PathBuf {
        self.theme.as_deref().map(paths::expand).unwrap_or_else(paths::default_theme_file)
    }

    pub fn niri_config_path(&self) -> PathBuf {
        self.niri.config.as_deref().map(paths::expand).unwrap_or_else(paths::niri_config_file)
    }

    pub fn workflow(&self, name: &str) -> Result<&Workflow> {
        self.workflows.iter().find(|w| w.name == name).with_context(|| {
            let names: Vec<_> = self.workflows.iter().map(|w| w.name.as_str()).collect();
            format!("no workflow `{name}` (have: {})", names.join(", "))
        })
    }
}

pub const DEFAULT_CONFIG_TOML: &str = r##"# niriscreen config. Keys are bound in niri: edit `key` here (or in `niriscreen settings`),
# then run `niriscreen binds sync`, which writes ~/.config/niri/niriscreen.kdl.

language = "auto"        # auto | ru | en
# theme = "~/.config/niriscreen/theme.json"
history = true

[capture]
save_dir = "~/Pictures/Screenshots"
filename = "%Y-%m-%d_%H-%M-%S_{workflow}"   # strftime + {workflow}; extension from `format`
format = "png"           # png | jxl | avif | webp
quality = 90             # 1-100 for jxl/avif/webp; 100 = lossless
show_cursor = false      # pointer in the capture (the selection toolbar can switch it, K)
editor = true            # drawing toolbar on the selection screen (arrows, text, blur…)
window_snap = true       # highlight the window under the cursor; a click captures it
default_tasks = ["save", "clipboard", "notify"]

[niri]
# config = "~/.config/niri/config.kdl"
binds_file = "~/.config/niri/niriscreen.kdl"
command = "niriscreen"
override_conflicts = false   # true: take over keys niri already binds (e.g. stock Print)

[tray]
autostart = true         # `binds sync` adds spawn-at-startup "niriscreen" "tray"
icon = true              # false hides it; `niriscreen launch` brings it back
standby = true           # keep a capture process ready (~30 MB) for a faster start

# capture: region | screen | all | window | last-region
# tasks:   "save" | "clipboard" | "clipboard-path" | "notify" | { command = "… {path} …" }
# title:   optional; defaults to a name for the capture kind in the UI language

[[workflow]]
name = "region"
key = "Print"
capture = "region"
tasks = ["save", "clipboard", "notify"]

[[workflow]]
name = "screen"
key = "Shift+Print"
capture = "screen"
tasks = ["save", "clipboard", "notify"]

[[workflow]]
name = "all"
key = "Ctrl+Shift+Print"
capture = "all"
tasks = ["save", "clipboard", "notify"]

[[workflow]]
name = "window"
key = "Ctrl+Print"
capture = "window"
tasks = ["save", "clipboard", "notify"]

[[workflow]]
name = "last-region"
key = "Alt+Print"
capture = "last-region"
tasks = ["save", "clipboard", "notify"]
"##;

/// `text` with `icon` set in its `[tray]` section.
fn with_tray_icon(text: &str, on: bool) -> String {
    let line = format!("icon = {on}");
    let mut lines: Vec<&str> = text.lines().collect();
    let Some(head) = lines.iter().position(|l| l.trim_start().starts_with("[tray]")) else {
        return format!("{}\n\n[tray]\n{line}\n", text.trim_end());
    };
    let end = lines[head + 1..].iter().position(|l| l.trim_start().starts_with('[')).map_or(lines.len(), |n| head + 1 + n);
    match lines[head + 1..end].iter().position(|l| l.split_once('=').is_some_and(|(k, _)| k.trim() == "icon")) {
        Some(n) => lines[head + 1 + n] = &line,
        None => lines.insert(head + 1, &line),
    }
    lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_toml_parses() {
        let cfg: Config = toml::from_str(DEFAULT_CONFIG_TOML).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.workflows.len(), 5);
        let t: Vec<Task> = toml::from_str::<toml::Table>(r#"t = ["save", { command = "echo {path}" }]"#)
            .unwrap()["t"]
            .clone()
            .try_into()
            .unwrap();
        assert_eq!(t[1], Task::Command { command: "echo {path}".into() });
    }

    #[test]
    fn hiding_the_icon_keeps_the_file() {
        let text = "# mine\nlanguage = \"ru\"\n\n[tray] # t\nautostart = true\n\n[capture]\nicon_like = 1\n";
        let off = with_tray_icon(text, false);
        assert_eq!(off, "# mine\nlanguage = \"ru\"\n\n[tray] # t\nicon = false\nautostart = true\n\n[capture]\nicon_like = 1\n");
        assert_eq!(with_tray_icon(&off, true), off.replace("icon = false", "icon = true"));
        assert_eq!(with_tray_icon("a = 1", false), "a = 1\n\n[tray]\nicon = false\n");

        let p = std::env::temp_dir().join(format!("niriscreen-icon-{}.toml", std::process::id()));
        std::fs::write(&p, "tray = { autostart = false }\n").unwrap();
        Config::set_tray_icon(&p, false).unwrap();
        let back = Config::load_from(&p).unwrap();
        assert!(!back.tray.icon && !back.tray.autostart);
        std::fs::remove_file(p).ok();
    }

    #[test]
    fn save_roundtrips() {
        let p = std::env::temp_dir().join(format!("niriscreen-cfg-{}.toml", std::process::id()));
        let mut cfg = Config::default();
        cfg.workflows[0].tasks.push(Task::Command { command: "echo {path}".into() });
        cfg.capture.format = Format::Avif;
        cfg.save_to(&p).unwrap();
        let back = Config::load_from(&p).unwrap();
        assert_eq!(back.workflows[0].tasks, cfg.workflows[0].tasks);
        assert_eq!(back.capture.format, Format::Avif);
        std::fs::remove_file(p).ok();
    }
}
