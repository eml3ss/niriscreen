use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use niriscreen::capture::Screenshot;
use niriscreen::config::{self, CaptureKind, Config, Task};
use niriscreen::geometry::Rect;
use niriscreen::niri::binds::{self, IncludeState, NiriConfig, SyncNote};
use niriscreen::overlay::{self, Selection};
use niriscreen::theme::{self, Theme};
use niriscreen::{desktop, i18n, icon, niri, paths, pipeline, standby, tr, tray, trf};

/// Screenshot tool for niri.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Config file (default: ~/.config/niriscreen/config.toml).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run a workflow from config.toml (this is what niri binds call).
    Run {
        workflow: String,
        /// Wait this many seconds before capturing.
        #[arg(short, long, default_value_t = 0.0)]
        delay: f64,
    },
    /// Capture directly, with `capture.default_tasks`.
    Capture {
        kind: CaptureKind,
        #[arg(short, long, default_value_t = 0.0)]
        delay: f64,
    },
    /// Tray icon (the resident process; started by niri when tray.autostart is on).
    Tray,
    /// What the launcher shortcut runs: start the tray, or open the settings if it runs;
    /// brings a hidden tray icon back.
    Launch,
    /// Open the settings window (a separate process that exits when closed).
    Settings,
    /// Theme file: show it or change values (open overlays repaint immediately).
    Theme {
        #[command(subcommand)]
        cmd: Option<ThemeCmd>,
    },
    /// niri key bindings: list them, or generate niri's include file from the workflows.
    Binds {
        #[command(subcommand)]
        cmd: Option<BindsCmd>,
    },
    /// Recent captures.
    History {
        #[arg(short, default_value_t = 10)]
        n: usize,
    },
    /// Waits, ready, to do one capture for a `run` or `capture` (internal: the tray keeps
    /// one running when tray.standby is on).
    #[command(hide = true)]
    Standby,
    /// Notification for a saved capture with its buttons (internal:
    /// stays until the notification is closed, to act on the click).
    #[command(hide = true)]
    Notify {
        #[arg(long)]
        icon: PathBuf,
        #[arg(long)]
        file: PathBuf,
        title: String,
        body: String,
    },
    /// Write default config.toml and theme.json, install the icon and launcher entry.
    Init {
        /// Overwrite existing files.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum ThemeCmd {
    /// Print the effective theme (defaults filled in).
    Show,
    /// Print the theme file path.
    Path,
    /// Set the accent colour, e.g. `theme accent '#f5c2e7'`.
    Accent { color: String },
    /// Set any value by dotted key: `theme set magnifier.zoom 10`.
    Set { key: String, value: String },
    /// Remove a value from theme.json, so it comes from the base theme (`extends`) again.
    Unset { key: String },
}

#[derive(Subcommand)]
enum BindsCmd {
    /// Show what niri binds to niriscreen and how that matches the workflows.
    List,
    /// Write the niri include file from the workflows' keys.
    Sync {
        /// Print the file instead of writing it.
        #[arg(long)]
        dry_run: bool,
        /// Also add the `include` line to niri's config.kdl if it is missing.
        #[arg(long)]
        add_include: bool,
    },
}

fn main() {
    let cli = Cli::parse();
    // Launched from a niri bind there is no terminal: failures surface as notifications.
    let notify_errors = matches!(cli.cmd, Cmd::Run { .. } | Cmd::Capture { .. });
    if let Err(e) = real_main(cli) {
        eprintln!("niriscreen: {e:#}");
        if notify_errors {
            let _ = Command::new("notify-send")
                .args(["-a", "niriscreen", "-u", "critical", tr!("Скриншот не удался", "Screenshot failed"), &format!("{e:#}")])
                .status();
        }
        std::process::exit(1);
    }
}

fn real_main(cli: Cli) -> Result<()> {
    let cfg = match &cli.config {
        Some(p) => Config::load_from(p)?,
        None => Config::load()?,
    };
    i18n::init(cfg.language);
    match cli.cmd {
        Cmd::Run { workflow, delay } => {
            let kind = cfg.workflow(&workflow)?.capture;
            capture(&cfg, &Cmd::Run { workflow, delay }, kind, cli.config.as_deref())
        }
        Cmd::Capture { kind, delay } => capture(&cfg, &Cmd::Capture { kind, delay }, kind, cli.config.as_deref()),
        Cmd::Standby => standby_main(),
        Cmd::Tray => tray::run(),
        Cmd::Launch => tray::launch(&cfg),
        Cmd::Notify { icon, file, title, body } => pipeline::notify_saved(&icon, &file, &title, &body),
        Cmd::Settings => {
            let exe = tray::settings_exe();
            let status = Command::new(&exe).status().with_context(|| format!("{}", exe.display()))?;
            std::process::exit(status.code().unwrap_or(1));
        }
        Cmd::Theme { cmd } => theme_cmd(&cfg, cmd.unwrap_or(ThemeCmd::Show)),
        Cmd::Binds { cmd } => binds_cmd(&cfg, cmd.unwrap_or(BindsCmd::List)),
        Cmd::History { n } => {
            for e in pipeline::read_history(n)? {
                let path = e.path.map(|p| p.display().to_string()).unwrap_or_else(|| tr!("(не сохранён)", "(not saved)").into());
                println!("{}  {:<12} {:>5}×{:<5} {}", e.time, e.workflow, e.width, e.height, path);
            }
            Ok(())
        }
        Cmd::Init { force } => init(force),
    }
}

/// Runs a capture command, in the process the tray keeps ready if there is one. Only
/// region captures gain from it: the others show no overlay.
fn capture(cfg: &Config, cmd: &Cmd, kind: CaptureKind, config: Option<&std::path::Path>) -> Result<()> {
    // The other process has its own working directory.
    let portable = config.is_none_or(|p| p.is_absolute());
    let delegated = if kind == CaptureKind::Region && portable { standby::delegate() } else { None };
    let out = match delegated {
        Some(result) => result?,
        None => run_capture(cfg, cmd, None)?,
    };
    if let Some(out) = out {
        println!("{out}");
    }
    Ok(())
}

/// `Run` or `Capture`; returns what to print.
fn run_capture(cfg: &Config, cmd: &Cmd, warm: Option<overlay::Warm>) -> Result<Option<String>> {
    match cmd {
        Cmd::Run { workflow, delay } => {
            let wf = cfg.workflow(workflow)?;
            capture_and_process(cfg, &wf.name, wf.capture, &wf.tasks, *delay, warm)
        }
        Cmd::Capture { kind, delay } => capture_and_process(cfg, kind.id(), *kind, &cfg.capture.default_tasks, *delay, warm),
        _ => anyhow::bail!("not a capture command"),
    }
}

fn standby_main() -> Result<()> {
    standby::check_caller()?;
    let Some((request, warm)) = standby::wait()? else { return Ok(()) };
    let run = || {
        let cli = Cli::try_parse_from(&request.args)?;
        // Read now, not when the waiting began: it may have been edited since.
        let cfg = match &cli.config {
            Some(p) => Config::load_from(p)?,
            None => Config::load()?,
        };
        i18n::init(cfg.language);
        run_capture(&cfg, &cli.cmd, Some(warm))
    };
    let result = run();
    request.reply(result);
    Ok(())
}

fn capture_and_process(cfg: &Config, workflow: &str, kind: CaptureKind, tasks: &[Task], delay: f64, mut warm: Option<overlay::Warm>) -> Result<Option<String>> {
    if delay > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(delay));
    }
    let show_cursor = cfg.capture.show_cursor;

    let image = match kind {
        CaptureKind::Region => {
            let theme_path = cfg.theme_path();
            let preloaded = overlay::preload(&theme_path, warm.as_mut().and_then(|w| w.take_text()));
            // Window list first: hovering a window in the overlay snaps to it.
            let windows = if cfg.capture.window_snap {
                niri::ipc::visible_windows().unwrap_or_else(|e| {
                    eprintln!("niriscreen: no window snapping: {e:#}");
                    Vec::new()
                })
            } else {
                Vec::new() // no highlight; a click then takes the whole monitor
            };
            // With the toolbar the cursor can be switched on and off in the overlay, so the
            // screen is grabbed both ways at once; without it, the way the config says.
            let (plain, with_cursor) = if cfg.capture.editor {
                let (plain, with) = Screenshot::capture_both()?;
                (Arc::new(plain), Some(Arc::new(with)))
            } else {
                (Arc::new(Screenshot::capture(show_cursor)?), None)
            };
            // The drawing toolbar starts on the focused output.
            let toolbar_on = cfg.capture.editor.then(|| niri::ipc::focused_output().ok());
            match overlay::select(plain.clone(), with_cursor.clone(), show_cursor, windows, &theme_path, preloaded, toolbar_on, warm)? {
                Selection::Area { rect, annotations, cursor } => {
                    let shot = match with_cursor {
                        Some(with) if cursor => with,
                        _ => plain,
                    };
                    let img = if annotations.is_empty() {
                        shot.crop_global(rect)?
                    } else {
                        let theme = Theme::load(&cfg.theme_path()).unwrap_or_default();
                        let text = niriscreen::text::Text::load(&theme.font.family)?;
                        // Blur reads a little around its rectangle (as on the overlay), so
                        // annotate a slightly larger capture and cut the selection out of it.
                        let pad = niriscreen::annotate::context_margin(&annotations);
                        let outer = Rect::new(rect.x - pad, rect.y - pad, rect.w + 2.0 * pad, rect.h + 2.0 * pad);
                        let outer = shot.bounds().and_then(|b| outer.intersect(&b)).unwrap_or(rect);
                        let mut big = shot.crop_global(outer)?;
                        niriscreen::annotate::apply(&mut big, &annotations, outer, &text);
                        let s = big.width as f64 / outer.w;
                        big.crop(Rect::new((rect.x - outer.x) * s, (rect.y - outer.y) * s, rect.w * s, rect.h * s))?
                    };
                    pipeline::save_last_region(&pipeline::LastRegion { output: None, rect })?;
                    img
                }
                Selection::Color(hex) => {
                    pipeline::wl_copy("text/plain;charset=utf-8", hex.as_bytes())?;
                    let _ = Command::new("notify-send")
                        .args(["-a", "niriscreen", tr!("Цвет скопирован", "Colour copied"), &hex])
                        .status();
                    return Ok(Some(hex));
                }
                Selection::Cancelled => return Ok(None),
            }
        }
        CaptureKind::Screen => {
            let name = niri::ipc::focused_output().ok();
            let shot = Screenshot::capture(show_cursor)?;
            let out = match name {
                Some(n) => shot.output(&n)?,
                None => shot.outputs.first().context("no outputs")?,
            };
            out.image.clone()
        }
        CaptureKind::All => Screenshot::capture(show_cursor)?.stitched()?,
        CaptureKind::Window => {
            let win = niri::ipc::visible_windows()?
                .into_iter()
                .find(|w| w.is_focused)
                .context(tr!("нет окна в фокусе на экране", "no focused window on screen"))?;
            Screenshot::capture(show_cursor)?.output(&win.output)?.crop_logical(win.rect)?
        }
        CaptureKind::LastRegion => {
            let last = pipeline::load_last_region()?;
            let shot = Screenshot::capture(show_cursor)?;
            match &last.output {
                Some(o) => shot.output(o)?.crop_logical(last.rect)?,
                None => shot.crop_global(last.rect)?,
            }
        }
    };

    let outcome = pipeline::run(cfg, workflow, &image, tasks)?;
    Ok(outcome.path.map(|p| p.display().to_string()))
}

fn theme_cmd(cfg: &Config, cmd: ThemeCmd) -> Result<()> {
    let path = cfg.theme_path();
    match cmd {
        ThemeCmd::Path => println!("{}", path.display()),
        ThemeCmd::Show => {
            let t = Theme::load(&path)?;
            for (i, f) in Theme::files(&path).iter().enumerate() {
                let note = if f.exists() { "" } else { tr!("  (нет файла)", "  (no file)") };
                println!("// {}{}{note}", if i == 0 { "" } else { "extends → " }, f.display());
            }
            println!("{}", serde_json::to_string_pretty(&t)?);
            println!("// window_highlight = {}, crosshair = {}", t.window_highlight(), t.crosshair());
        }
        ThemeCmd::Accent { color } => {
            let c: theme::Color = color.parse().map_err(anyhow::Error::msg)?;
            Theme::edit_file(&path, "accent", Some(&c.hex()))?;
            println!("accent = {c}  ({})", path.display());
        }
        ThemeCmd::Set { key, value } => {
            Theme::edit_file(&path, &key, Some(&value))?;
            println!("{key} = {value}  ({})", path.display());
        }
        ThemeCmd::Unset { key } => {
            Theme::edit_file(&path, &key, None)?;
            println!("{}", trf!("{}: убрано из {}", "{}: removed from {}", key, path.display()));
        }
    }
    Ok(())
}

fn binds_cmd(cfg: &Config, cmd: BindsCmd) -> Result<()> {
    let main = cfg.niri_config_path();
    match cmd {
        BindsCmd::List => {
            let niri = NiriConfig::load(&main)?;
            for w in &niri.warnings {
                eprintln!("warning: {w}");
            }
            let binds_file = paths::expand(&cfg.niri.binds_file);
            println!(
                "{}",
                trf!(
                    "niri: {} ({} файлов, {} привязок клавиш)",
                    "niri: {} ({} files, {} binds)",
                    main.display(),
                    niri.files.len(),
                    niri.binds.len()
                )
            );
            let ours: Vec<_> = niri
                .binds
                .iter()
                .filter_map(|b| b.niriscreen_workflow(&cfg.niri.command).map(|w| (b, w)))
                .collect();
            println!("\n{}", tr!("Сценарии:", "Workflows:"));
            for wf in &cfg.workflows {
                // The workflow may have extra keys of the user's own: show the configured one.
                let mine: Vec<_> = ours.iter().filter(|(_, w)| w == &wf.name).map(|(b, _)| *b).collect();
                let wanted = wf.key.as_deref().map(binds::Combo::parse);
                let main = mine.iter().find(|b| Some(&b.combo) == wanted.as_ref()).or(mine.first());
                let status = if let Some(b) = main {
                    let also: String = mine
                        .iter()
                        .filter(|o| o.combo != b.combo)
                        .map(|o| format!("\n  {:<14}   {} {:<11} {}", "", tr!("и", "and"), o.key, short(&o.file)))
                        .collect();
                    let drift = match &wf.key {
                        Some(k) if binds::Combo::parse(k) != b.combo => {
                            trf!("  (в config.toml указано {}, запусти `niriscreen binds sync`)", "  (config.toml says {}, run `binds sync`)", k)
                        }
                        _ => String::new(),
                    };
                    format!("✓ {:<16} {}{drift}{also}", b.key, short(&b.file))
                } else if let Some(k) = &wf.key {
                    let combo = binds::Combo::parse(k);
                    match niri.binds.iter().find(|b| b.combo == combo) {
                        Some(o) => format!("⚠ {k:<16} {}: {} ({})", tr!("занято", "taken"), o.describe(), short(&o.file)),
                        None => format!("✗ {k:<16} {}", tr!("не привязано в niri: запусти `niriscreen binds sync`", "not in niri: `niriscreen binds sync`")),
                    }
                } else {
                    tr!("— без сочетания", "— no key").to_string()
                };
                println!("  {:<14} {status}", wf.name);
            }
            let orphans: Vec<_> = ours.iter().filter(|(_, w)| cfg.workflow(w).is_err()).collect();
            if !orphans.is_empty() {
                println!("\n{}", tr!("Привязки niri к несуществующим сценариям:", "niri binds to unknown workflows:"));
                for (b, w) in orphans {
                    println!("  {:<16} run {w}  ({})", b.key, short(&b.file));
                }
            }
            if !niri.includes(&binds_file) && binds_file.exists() {
                println!(
                    "\n{}",
                    trf!("{} существует, но niri его не подключает.", "{} exists but niri does not include it.", binds_file.display())
                );
            }
        }
        BindsCmd::Sync { dry_run: true, .. } => {
            let niri = NiriConfig::load(&main)?;
            let file = paths::expand(&cfg.niri.binds_file);
            let (text, notes) = binds::generate(cfg, &niri, &file);
            print_notes(&notes);
            println!("\n// {}\n{text}", file.display());
        }
        BindsCmd::Sync { add_include, .. } => {
            let r = binds::sync(cfg, add_include)?;
            for w in &r.warnings {
                eprintln!("warning: {w}");
            }
            print_notes(&r.notes);
            if r.changed {
                println!("{} {}", tr!("записано:", "written:"), r.file.display());
            } else if !r.reverted {
                println!("{} {}", tr!("без изменений:", "unchanged:"), r.file.display());
            }
            match r.include {
                IncludeState::Present => {}
                IncludeState::Added => println!("{} {}", tr!("добавлен include в", "added include to"), main.display()),
                IncludeState::Missing => {
                    let rel = r.file.strip_prefix(main.parent().unwrap_or(Path::new("/"))).unwrap_or(&r.file);
                    println!(
                        "\n{}",
                        trf!(
                            "niri пока не подключает этот файл. Добавь в {}:\n  include \"{}\"\nили запусти `niriscreen binds sync --add-include`.",
                            "niri does not include this file yet. Add to {}:\n  include \"{}\"\nor run `niriscreen binds sync --add-include`.",
                            main.display(),
                            rel.display()
                        )
                    );
                    return Ok(());
                }
            }
            if r.reverted {
                eprintln!(
                    "{}",
                    tr!(
                        "niri не принял изменения, прежние файлы восстановлены.",
                        "niri rejected the change; the previous files were restored."
                    )
                );
            }
            match r.validate_error {
                None => println!("{}", tr!("niri validate: ок, niri подхватит привязки сам", "niri validate: ok, niri picks the binds up by itself")),
                Some(err) => eprintln!("niri validate: {}\n{err}", tr!("ОШИБКА", "FAILED")),
            }
        }
    }
    Ok(())
}

fn print_notes(notes: &[SyncNote]) {
    for n in notes {
        match n {
            SyncNote::Bound { workflow, key } => println!("✓ {key:<16} → {workflow}"),
            SyncNote::NoKey { workflow } => println!("— {workflow}: {}", tr!("без сочетания", "no key")),
            SyncNote::Conflict { workflow, key, other } => println!(
                "⚠ {key:<16} → {workflow}: {} {} ({}){}",
                tr!("пропущено, уже занято:", "skipped, already taken:"),
                other.describe(),
                short(&other.file),
                tr!(
                    "\n  перехватить: override_conflicts = true в [niri] или переключатель в настройках",
                    "\n  to take it over: override_conflicts = true under [niri], or the switch in settings"
                )
            ),
            SyncNote::Overrides { workflow, key, other } => println!(
                "✓ {key:<16} → {workflow}  ({} {})",
                tr!("перехвачено у", "taken over from"),
                other.describe()
            ),
        }
    }
}

fn short(p: &Path) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    match p.strip_prefix(&home) {
        Ok(rest) if !home.is_empty() => format!("~/{}", rest.display()),
        _ => p.display().to_string(),
    }
}

fn init(force: bool) -> Result<()> {
    let cfg_path = paths::config_file();
    let theme_path = paths::default_theme_file();
    std::fs::create_dir_all(paths::config_dir())?;
    let written = tr!("записано:", "written:");
    if force || !cfg_path.exists() {
        std::fs::write(&cfg_path, config::DEFAULT_CONFIG_TOML)?;
        println!("{written} {}", cfg_path.display());
    }
    if force || !theme_path.exists() {
        std::fs::write(&theme_path, serde_json::to_string_pretty(&Theme::default())? + "\n")?;
        println!("{written} {}", theme_path.display());
    }
    println!("{written} {}", icon::install_user_icon()?.display());
    println!("{written} {}", desktop::install()?.display());
    Ok(())
}
