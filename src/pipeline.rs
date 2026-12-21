//! After-capture tasks, run in order.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::capture::Image;
use crate::config::{BuiltinTask, Config, Task};
use crate::encode::{self, Format};
use crate::geometry::Rect;
use crate::{paths, tr, trf};

pub struct Outcome {
    pub path: Option<PathBuf>,
}

pub fn run(cfg: &Config, workflow: &str, image: &Image, tasks: &[Task]) -> Result<Outcome> {
    let fmt = cfg.capture.format;
    let has = |t: BuiltinTask| tasks.contains(&Task::Builtin(t));
    let saves = has(BuiltinTask::Save);
    let notifies = has(BuiltinTask::Notify);
    let needs_file =
        saves || has(BuiltinTask::ClipboardPath) || tasks.iter().any(|t| matches!(t, Task::Command { .. }));

    // The clipboard always gets PNG: paste targets rarely accept JXL/AVIF. Notifications
    // need a thumbnail the notification daemon can certainly decode, so PNG as well.
    let needs_png = has(BuiltinTask::Clipboard) || (notifies && !(saves && fmt == Format::Png)) || fmt == Format::Png;
    let png = if needs_png { Some(image.encode_png()?) } else { None };

    // Tasks that need a path get one even without "save": a file in the cache dir.
    let path = if needs_file {
        let bytes = match (&png, fmt) {
            (Some(p), Format::Png) => p.clone(),
            _ => encode::encode(image, fmt, cfg.capture.quality)?,
        };
        Some(if saves { save(cfg, workflow, &bytes)? } else { cache_file(&format!("last.{}", fmt.ext()), &bytes)? })
    } else {
        None
    };
    let thumb = if !notifies {
        None
    } else if saves && fmt == Format::Png {
        path.clone()
    } else {
        Some(cache_file("thumbnail.png", png.as_deref().unwrap_or_default())?)
    };

    let mut errors = Vec::new();
    for task in tasks {
        let res = match task {
            Task::Builtin(BuiltinTask::Save) => Ok(()),
            Task::Builtin(BuiltinTask::Clipboard) => wl_copy("image/png", png.as_deref().unwrap_or_default()),
            Task::Builtin(BuiltinTask::ClipboardPath) => {
                wl_copy("text/plain;charset=utf-8", path.as_ref().unwrap().to_string_lossy().as_bytes())
            }
            Task::Builtin(BuiltinTask::Notify) => {
                notify(thumb.as_deref().unwrap(), path.as_deref().filter(|_| saves), image)
            }
            Task::Command { command } => run_command(command, path.as_deref().unwrap()),
        };
        if let Err(e) = res {
            errors.push(format!("{task:?}: {e:#}"));
        }
    }

    if cfg.history {
        if let Err(e) = append_history(workflow, path.as_deref().filter(|_| saves), image) {
            errors.push(format!("history: {e:#}"));
        }
    }
    if !errors.is_empty() {
        bail!("{}\n  {}", tr!("часть задач не выполнилась:", "some tasks failed:"), errors.join("\n  "));
    }
    Ok(Outcome { path: path.filter(|_| saves) })
}

fn cache_file(name: &str, bytes: &[u8]) -> Result<PathBuf> {
    let dir = paths::cache_dir();
    std::fs::create_dir_all(&dir)?;
    let p = dir.join(name);
    std::fs::write(&p, bytes)?;
    Ok(p)
}

/// File name for a capture: the strftime pattern, minus any image extension it carries,
/// plus the extension of the configured format.
pub fn file_name(cfg: &Config, workflow: &str) -> String {
    let rendered = chrono::Local::now().format(&cfg.capture.filename.replace("{workflow}", workflow)).to_string();
    let stem = match rendered.rsplit_once('.') {
        Some((stem, ext)) if encode::KNOWN_EXTS.contains(&ext.to_ascii_lowercase().as_str()) => stem.to_string(),
        _ => rendered,
    };
    format!("{stem}.{}", cfg.capture.format.ext())
}

fn save(cfg: &Config, workflow: &str, bytes: &[u8]) -> Result<PathBuf> {
    let dir = paths::expand(&cfg.capture.save_dir);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let name = file_name(cfg, workflow);
    let mut path = dir.join(&name);
    // Two captures in the same second must not overwrite each other.
    let mut n = 1;
    while path.exists() {
        let p = Path::new(&name);
        let stem = p.file_stem().unwrap_or_default().to_string_lossy();
        path = dir.join(format!("{stem}-{n}.{}", cfg.capture.format.ext()));
        n += 1;
    }
    std::fs::write(&path, bytes).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

pub fn wl_copy(mime: &str, data: &[u8]) -> Result<()> {
    // wl-copy forks and keeps serving the selection after we exit.
    let mut child = Command::new("wl-copy")
        .args(["--type", mime])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .context(tr!("не запускается wl-copy (нужен wl-clipboard)", "running wl-copy (install wl-clipboard)"))?;
    child.stdin.take().unwrap().write_all(data)?;
    let status = child.wait()?;
    if !status.success() {
        bail!("wl-copy exited with {status}");
    }
    Ok(())
}

fn notify(thumb: &Path, saved: Option<&Path>, image: &Image) -> Result<()> {
    let (title, body) = match saved {
        Some(p) => (tr!("Скриншот сохранён", "Screenshot saved"), format!("{}×{} · {}", image.width, image.height, p.file_name().unwrap_or(p.as_os_str()).to_string_lossy())),
        None => (
            tr!("Скриншот скопирован", "Screenshot copied"),
            trf!("{}×{} · в буфере обмена", "{}×{} · in the clipboard", image.width, image.height),
        ),
    };
    // A saved file gets buttons (open, folder, edit, delete). Answering them needs a process
    // that waits for the click, so a detached `niriscreen notify` sends that one.
    if let Some(file) = saved {
        let waiter = Command::new(crate::tray::main_exe())
            .arg("notify")
            .arg("--icon")
            .arg(thumb)
            .arg("--file")
            .arg(file)
            .args(["--", title, &body])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if waiter.is_ok() {
            return Ok(());
        }
    }
    Command::new("notify-send")
        .args(["-a", "niriscreen", "-i"])
        .arg(thumb)
        .args([title, &body])
        .spawn()
        .context("running notify-send")?;
    Ok(())
}

/// Shows a notification for a saved `file` with Open / Show in folder / Edit / Delete
/// buttons and does what the click asks (waits until the notification is closed).
/// A click on the notification itself opens the file.
pub fn notify_saved(icon: &Path, file: &Path, title: &str, body: &str) -> Result<()> {
    let noctalia = server_is_noctalia();
    // A server may keep the notification in its history and never report it closed: without
    // a limit every screenshot would leave a process waiting for good.
    let out = Command::new("timeout")
        .args([BUTTONS_WORK_FOR, "notify-send", "-a", "niriscreen", "-i"])
        .arg(icon)
        .args(saved_actions(noctalia, noctalia && has_icon_font()).map(|(key, label)| format!("--action={key}={label}")))
        .args([title, body])
        .stdin(Stdio::null())
        .output()
        .context("running notify-send")?;
    match String::from_utf8_lossy(&out.stdout).trim() {
        "default" | "open" => {
            Command::new("xdg-open").arg(file).spawn().context("running xdg-open")?;
        }
        "folder" => show_in_folder(file)?,
        // Noctalia's annotator; it saves the result as a new file.
        "edit" => {
            Command::new("noctalia").args(["msg", "annotate"]).arg(file).spawn().context("running noctalia")?;
        }
        "delete" => {
            // For good, not to the trash.
            if let Err(e) = std::fs::remove_file(file) {
                Command::new("notify-send")
                    .args(["-a", "niriscreen", "-u", "critical"])
                    .arg(tr!("Не удалось удалить снимок", "Could not delete the screenshot"))
                    .arg(format!("{}: {e}", file.display()))
                    .spawn()
                    .context("running notify-send")?;
            }
        }
        _ => {} // closed or expired
    }
    Ok(())
}

/// How long the buttons of a saved capture's notification are answered, in seconds.
const BUTTONS_WORK_FOR: &str = "600";

/// Buttons of the saved-capture notification: (key, label). `icons` labels them with
/// icon font glyphs; editing needs Noctalia's annotator.
fn saved_actions(noctalia: bool, icons: bool) -> impl Iterator<Item = (&'static str, &'static str)> {
    let pick = move |icon: &'static str, text: &'static str| if icons { icon } else { text };
    [
        ("default", tr!("Открыть", "Open")), // the click on the notification, not a button
        ("open", pick("\u{f03e}", tr!("Открыть", "Open"))),
        ("folder", pick("\u{f115}", tr!("Показать в папке", "Show in folder"))),
        ("edit", pick("\u{f040}", tr!("Изменить", "Edit"))),
        ("delete", pick("\u{f014}", tr!("Удалить", "Delete"))),
    ]
    .into_iter()
    .filter(move |(key, _)| noctalia || *key != "edit")
}

fn server_is_noctalia() -> bool {
    Command::new("gdbus")
        .args(["call", "--session", "--dest", "org.freedesktop.Notifications"])
        .args(["--object-path", "/org/freedesktop/Notifications"])
        .args(["--method", "org.freedesktop.Notifications.GetServerInformation"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("('noctalia'"))
}

/// Whether an installed font (any Nerd Font) has the button glyphs. Noctalia keeps its
/// own icon buttons for itself, but draws labels as text, so glyphs give the same look.
fn has_icon_font() -> bool {
    Command::new("fc-list").args([":charset=f014 f03e f040 f115", "family"]).output().is_ok_and(|o| !o.stdout.is_empty())
}

/// Opens the file manager at `file` with it selected (FileManager1 over D-Bus), or just
/// its folder when no file manager offers that.
fn show_in_folder(file: &Path) -> Result<()> {
    let selected = Command::new("gdbus")
        .args(["call", "--session", "--dest", "org.freedesktop.FileManager1"])
        .args(["--object-path", "/org/freedesktop/FileManager1"])
        .args(["--method", "org.freedesktop.FileManager1.ShowItems"])
        .arg(format!("['{}']", file_uri(file)))
        .arg("")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !selected {
        let dir = file.parent().unwrap_or(Path::new("/"));
        Command::new("xdg-open").arg(dir).spawn().context("running xdg-open")?;
    }
    Ok(())
}

/// `file://` URI of an absolute path, percent-encoded (safe inside a GVariant string).
fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut uri = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            uri.push(b as char);
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_notification_buttons() {
        let keys = |n, i| saved_actions(n, i).map(|(k, _)| k).collect::<Vec<_>>();
        assert_eq!(keys(true, true), ["default", "open", "folder", "edit", "delete"]);
        assert_eq!(keys(false, false), ["default", "open", "folder", "delete"]);
        // Glyph labels are single characters; without the font they are words.
        assert!(saved_actions(true, true).skip(1).all(|(_, l)| l.chars().count() == 1));
        assert!(saved_actions(true, false).all(|(_, l)| l.chars().count() > 1));
    }

    #[test]
    fn file_uris_are_escaped() {
        assert_eq!(file_uri(Path::new("/home/u/Pictures/a b'c.png")), "file:///home/u/Pictures/a%20b%27c.png");
        assert_eq!(file_uri(Path::new("/tmp/Снимок.png")), "file:///tmp/%D0%A1%D0%BD%D0%B8%D0%BC%D0%BE%D0%BA.png");
    }
}

fn run_command(command: &str, path: &Path) -> Result<()> {
    let quoted = format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"));
    Command::new("sh").arg("-c").arg(command.replace("{path}", &quoted)).spawn().context("spawning command")?;
    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub time: String,
    pub workflow: String,
    pub path: Option<PathBuf>,
    pub width: u32,
    pub height: u32,
}

fn history_file() -> PathBuf {
    paths::state_dir().join("history.jsonl")
}

fn append_history(workflow: &str, path: Option<&Path>, image: &Image) -> Result<()> {
    let entry = HistoryEntry {
        time: chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
        workflow: workflow.into(),
        path: path.map(Path::to_path_buf),
        width: image.width,
        height: image.height,
    };
    std::fs::create_dir_all(paths::state_dir())?;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(history_file())?;
    writeln!(f, "{}", serde_json::to_string(&entry)?)?;
    Ok(())
}

pub fn read_history(limit: usize) -> Result<Vec<HistoryEntry>> {
    let text = match std::fs::read_to_string(history_file()) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let all: Vec<HistoryEntry> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    Ok(all.into_iter().rev().take(limit).collect())
}

/// The region `last-region` repeats.
#[derive(Debug, Serialize, Deserialize)]
pub struct LastRegion {
    /// Old format: `rect` is local to this output. New captures leave it out and store
    /// `rect` in global layout coordinates (it may span outputs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    pub rect: Rect,
}

pub fn save_last_region(r: &LastRegion) -> Result<()> {
    std::fs::create_dir_all(paths::state_dir())?;
    std::fs::write(paths::state_dir().join("last-region.json"), serde_json::to_string(r)?)?;
    Ok(())
}

pub fn load_last_region() -> Result<LastRegion> {
    let p = paths::state_dir().join("last-region.json");
    let t = std::fs::read_to_string(&p)
        .context(tr!("последней области ещё нет: сначала сними область", "no previous region yet: capture a region first"))?;
    Ok(serde_json::from_str(&t)?)
}
