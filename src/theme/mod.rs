//! Theme: a small JSON file that controls every colour and size the overlay draws.
//!
//! Every field is optional; missing ones fall back to defaults, so the minimal theme is
//! `{ "accent": "#ff79c6" }`. Colours derived from the accent (window highlight, crosshair)
//! follow it automatically unless set explicitly.
//!
//! `"extends": "other.json"` layers a theme over another one (deep merge, this file wins).
//! This lets an external tool (any palette generator) own a colours-only base file and
//! rewrite it freely, while `theme.json` extends it and keeps your sizes and overrides.
//!
//! Every file in the chain is watched while the overlay is open (see [`watch`]), so editing
//! any of them — by hand, with `niriscreen theme …`, or by the generator — repaints at once.

pub mod color;
pub mod watch;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::Value;
use serde::{Deserialize, Serialize};

pub use color::Color;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Theme {
    /// Base theme this one is layered over, relative to this file's directory.
    /// A missing base counts as empty, so the theme works before a generator first runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extends: Option<String>,
    /// Main accent: selection border, handles, size label, magnifier frame.
    pub accent: Color,
    /// Text drawn on top of the accent.
    pub on_accent: Color,
    /// Shade laid over everything outside the selection.
    pub dim: Color,
    /// Background of info panels (hint bar, colour readout).
    pub surface: Color,
    /// Text on `surface`.
    pub on_surface: Color,
    /// Fill of the window under the cursor. Default: accent at 18% opacity.
    pub window_highlight: Option<Color>,
    /// Full-screen crosshair lines. Default: accent at 45% opacity.
    pub crosshair: Option<Color>,

    pub border_width: f32,
    pub handle_size: f32,
    pub corner_radius: f32,
    pub font: FontSpec,
    pub magnifier: Magnifier,
    /// Show the key hint bar at the bottom of the screen.
    pub hints: bool,
    /// Small squares on the selection's corners and sides.
    pub handles: bool,
    /// Full-screen crosshair lines through the cursor while selecting.
    pub crosshair_lines: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FontSpec {
    /// Any fontconfig pattern: "sans-serif", "JetBrains Mono", "Inter:bold"…
    pub family: String,
    pub size: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Magnifier {
    pub enabled: bool,
    /// Side of the sampled square, in screen pixels (odd numbers keep a centre pixel).
    pub pixels: u32,
    /// How many on-screen pixels each sampled pixel becomes.
    pub zoom: u32,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            extends: None,
            accent: Color::rgb(0x89, 0xb4, 0xfa),
            on_accent: Color::rgb(0x11, 0x11, 0x1b),
            dim: Color::rgba(0, 0, 0, 0x8c),
            surface: Color::rgba(0x1e, 0x1e, 0x2e, 0xeb),
            on_surface: Color::rgb(0xcd, 0xd6, 0xf4),
            window_highlight: None,
            crosshair: None,
            border_width: 2.0,
            handle_size: 7.0,
            corner_radius: 6.0,
            font: FontSpec::default(),
            magnifier: Magnifier::default(),
            hints: true,
            handles: true,
            crosshair_lines: true,
        }
    }
}

impl Default for FontSpec {
    fn default() -> Self {
        // fontconfig falls back to the system sans-serif where it is not installed.
        Self { family: "Adwaita Sans".into(), size: 13.0 }
    }
}

impl Default for Magnifier {
    fn default() -> Self {
        Self { enabled: true, pixels: 15, zoom: 8 }
    }
}

impl Theme {
    pub fn window_highlight(&self) -> Color {
        self.window_highlight.unwrap_or(self.accent.with_alpha(0.18))
    }

    pub fn crosshair(&self) -> Color {
        self.crosshair.unwrap_or(self.accent.with_alpha(0.45))
    }

    /// Loads the theme with its `extends` chain; a missing file means the default theme.
    pub fn load(path: &Path) -> Result<Theme> {
        let v = resolve(path, &mut Vec::new())?;
        serde_json::from_value(v).with_context(|| format!("theme {}", path.display()))
    }

    /// Every file the theme at `path` is built from (itself first), for watching.
    pub fn files(path: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let _ = resolve(path, &mut files);
        files
    }

    /// Sets (`Some`) or removes (`None`) one value by dotted path (`accent`, `magnifier.zoom`…)
    /// in the file itself, not in its base. A raw value is taken as JSON when it parses
    /// (numbers, booleans), otherwise as a string. The merged result is validated first.
    pub fn edit_file(path: &Path, key: &str, raw: Option<&str>) -> Result<()> {
        let mut doc = read_json(path)?.unwrap_or_else(|| serde_json::json!({}));
        let value = raw.map(|r| serde_json::from_str(r).unwrap_or_else(|_| Value::String(r.into())));

        let mut node = &mut doc;
        let mut parts = key.split('.').peekable();
        while let Some(part) = parts.next() {
            let obj = node.as_object_mut().with_context(|| format!("`{part}`: parent is not an object"))?;
            if parts.peek().is_none() {
                match value {
                    Some(v) => {
                        obj.insert(part.to_string(), v);
                    }
                    None => {
                        obj.remove(part);
                    }
                }
                break;
            }
            node = match value {
                Some(_) => obj.entry(part).or_insert_with(|| serde_json::json!({})),
                None => match obj.get_mut(part) {
                    Some(n) => n,
                    None => return Ok(()), // nothing to remove
                },
            };
        }

        let dir = path.parent().unwrap_or(Path::new("."));
        let merged = resolve_doc(doc.clone(), dir, &mut Vec::new())?;
        serde_json::from_value::<Theme>(merged).context("the new value makes the theme invalid")?;

        std::fs::create_dir_all(dir)?;
        // Write-then-rename so a watcher never sees a half-written file.
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(&doc)? + "\n")?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

fn read_json(path: &Path) -> Result<Option<Value>> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(Some(serde_json::from_str(&t).with_context(|| format!("{}", path.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Reads `path` and everything it extends into one merged JSON object.
fn resolve(path: &Path, files: &mut Vec<PathBuf>) -> Result<Value> {
    if files.iter().any(|f| f == path) {
        bail!("theme `extends` loop at {}", path.display());
    }
    files.push(path.to_path_buf());
    let doc = read_json(path)?.unwrap_or_else(|| serde_json::json!({}));
    resolve_doc(doc, path.parent().unwrap_or(Path::new(".")), files)
}

fn resolve_doc(doc: Value, dir: &Path, files: &mut Vec<PathBuf>) -> Result<Value> {
    let Some(base) = doc.get("extends").and_then(Value::as_str) else { return Ok(doc) };
    let mut merged = resolve(&dir.join(crate::paths::expand(Path::new(base))), files)?;
    if let Some(o) = merged.as_object_mut() {
        o.remove("extends");
    }
    merge(&mut merged, doc);
    Ok(merged)
}

/// Deep merge: objects merge key by key, anything else in `top` replaces `base`.
fn merge(base: &mut Value, top: Value) {
    match (base, top) {
        (Value::Object(b), Value::Object(t)) => {
            for (k, v) in t {
                match b.get_mut(&k) {
                    Some(slot) => merge(slot, v),
                    None => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (slot, top) => *slot = top,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extends_merges_and_overrides() {
        let dir = std::env::temp_dir().join(format!("niriscreen-theme-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("base.json"), r##"{"accent":"#ff0000","on_accent":"#000000","magnifier":{"zoom":4}}"##).unwrap();
        std::fs::write(dir.join("theme.json"), r##"{"extends":"base.json","on_accent":"#ffffff","magnifier":{"pixels":9}}"##).unwrap();
        let t = Theme::load(&dir.join("theme.json")).unwrap();
        assert_eq!(t.accent, Color::rgb(255, 0, 0));
        assert_eq!(t.on_accent, Color::rgb(255, 255, 255));
        assert_eq!((t.magnifier.zoom, t.magnifier.pixels), (4, 9));
        assert_eq!(Theme::files(&dir.join("theme.json")).len(), 2);

        // Overriding then unsetting falls back to the base again.
        Theme::edit_file(&dir.join("theme.json"), "accent", Some("#00ff00")).unwrap();
        assert_eq!(Theme::load(&dir.join("theme.json")).unwrap().accent, Color::rgb(0, 255, 0));
        Theme::edit_file(&dir.join("theme.json"), "accent", None).unwrap();
        assert_eq!(Theme::load(&dir.join("theme.json")).unwrap().accent, Color::rgb(255, 0, 0));

        // A missing base is fine.
        std::fs::remove_file(dir.join("base.json")).unwrap();
        assert_eq!(Theme::load(&dir.join("theme.json")).unwrap().on_accent, Color::rgb(255, 255, 255));
        std::fs::remove_dir_all(dir).ok();
    }
}
