//! Reading and writing niri key bindings.
//!
//! niri is the only thing that grabs keys. We read its config (following `include`s) to
//! see which keys already run niriscreen and which collide, and generate a separate
//! include file from the workflows in our config. niri reloads it on save.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use kdl::{KdlDocument, KdlNode};

use crate::config::Config;
use crate::{paths, tr};

#[derive(Debug, Clone)]
pub struct Bind {
    /// As written in the config, e.g. `Mod+Shift+S`.
    pub key: String,
    pub combo: Combo,
    /// Action node name: `spawn`, `screenshot-screen`, …
    pub action: String,
    pub args: Vec<String>,
    pub file: PathBuf,
    /// Position in niri's reading order (includes expanded in place). When two binds share
    /// a key, niri keeps the later one.
    pub seq: usize,
}

/// Normalised key combo for comparisons: sorted canonical modifiers + lowercased key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Combo {
    pub mods: Vec<&'static str>,
    pub key: String,
}

impl Combo {
    pub fn parse(s: &str) -> Combo {
        let mut parts: Vec<&str> = s.split('+').map(str::trim).filter(|p| !p.is_empty()).collect();
        let key = parts.pop().unwrap_or("").to_ascii_lowercase();
        let mut mods: Vec<&'static str> = parts
            .iter()
            .map(|m| match m.to_ascii_lowercase().as_str() {
                // `Mod` is Super when niri runs on a TTY, which is the case that matters.
                "mod" | "super" | "win" | "mod4" => "Super",
                "ctrl" | "control" => "Ctrl",
                "alt" | "mod1" => "Alt",
                "shift" => "Shift",
                "iso_level3_shift" | "mod5" => "ISO_Level3_Shift",
                "iso_level5_shift" => "ISO_Level5_Shift",
                _ => "?",
            })
            .collect();
        mods.sort_unstable();
        mods.dedup();
        Combo { mods, key }
    }
}

impl Bind {
    /// Workflow name if this bind runs `<command> run <workflow>`.
    pub fn niriscreen_workflow(&self, command: &str) -> Option<String> {
        let words: Vec<String> = match self.action.as_str() {
            "spawn" => self.args.clone(),
            "spawn-sh" => self.args.first()?.split_whitespace().map(str::to_string).collect(),
            _ => return None,
        };
        let base = |s: &str| Path::new(s).file_name().map(|n| n.to_string_lossy().into_owned());
        if base(words.first()?) != base(command) || words.get(1).map(String::as_str) != Some("run") {
            return None;
        }
        words.get(2).cloned()
    }

    pub fn describe(&self) -> String {
        let args: Vec<String> = self.args.iter().map(|a| format!("{a:?}")).collect();
        format!("{} {}", self.action, args.join(" ")).trim().to_string()
    }
}

#[derive(Debug, Default)]
pub struct NiriConfig {
    pub binds: Vec<Bind>,
    /// Every config file read, main config first.
    pub files: Vec<PathBuf>,
    /// Where each included file starts in reading order (see [`Bind::seq`]).
    pub include_seq: Vec<(PathBuf, usize)>,
    pub warnings: Vec<String>,
    seq: usize,
}

impl NiriConfig {
    pub fn load(main: &Path) -> Result<NiriConfig> {
        let mut cfg = NiriConfig::default();
        let mut seen = HashSet::new();
        cfg.read_file(main, &mut seen, true)?;
        Ok(cfg)
    }

    fn read_file(&mut self, path: &Path, seen: &mut HashSet<PathBuf>, required: bool) -> Result<()> {
        let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if !seen.insert(canon.clone()) {
            return Ok(());
        }
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if !required => {
                self.warnings.push(format!("{}: {e}", path.display()));
                return Ok(());
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        self.files.push(canon.clone());
        let doc = match KdlDocument::parse(&text) {
            Ok(d) => d,
            Err(e) => {
                self.warnings.push(format!("{}: KDL parse error: {e}", path.display()));
                return Ok(());
            }
        };
        let dir = path.parent().unwrap_or(Path::new("/"));
        for node in doc.nodes() {
            match node.name().value() {
                "include" => {
                    let Some(rel) = node.entries().iter().find(|e| e.name().is_none()).and_then(|e| e.value().as_string())
                    else {
                        continue;
                    };
                    let target = dir.join(paths::expand(Path::new(rel)));
                    let optional = node.get("optional").and_then(|v| v.as_bool()).unwrap_or(false);
                    self.seq += 1;
                    let canon_t = target.canonicalize().unwrap_or_else(|_| target.clone());
                    self.include_seq.push((canon_t, self.seq));
                    self.read_file(&target, seen, !optional)?;
                }
                "binds" => {
                    for b in node.children().map(KdlDocument::nodes).unwrap_or_default() {
                        self.seq += 1;
                        if let Some(mut bind) = parse_bind(b, &canon) {
                            bind.seq = self.seq;
                            self.binds.push(bind);
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn includes(&self, file: &Path) -> bool {
        let canon = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
        self.files.contains(&canon)
    }
}

fn parse_bind(node: &KdlNode, file: &Path) -> Option<Bind> {
    let key = node.name().value().to_string();
    let action = node.children()?.nodes().first()?;
    let args = action
        .entries()
        .iter()
        .filter(|e| e.name().is_none())
        .map(|e| e.value().as_string().map(str::to_string).unwrap_or_else(|| e.value().to_string()))
        .collect();
    Some(Bind {
        combo: Combo::parse(&key),
        key,
        action: action.name().value().to_string(),
        args,
        file: file.to_path_buf(),
        seq: 0,
    })
}

/// What `binds sync` decided for one workflow.
#[derive(Debug)]
pub enum SyncNote {
    Bound { workflow: String, key: String },
    NoKey { workflow: String },
    Conflict { workflow: String, key: String, other: Bind },
    /// Bound anyway, taking the key over from `other` (`niri.override_conflicts`).
    Overrides { workflow: String, key: String, other: Bind },
}

fn kdl_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Builds the include file from the workflows, skipping keys that niri already binds
/// elsewhere (anything outside our own generated file counts as "elsewhere").
pub fn generate(cfg: &Config, niri: &NiriConfig, binds_file: &Path) -> (String, Vec<SyncNote>) {
    let own = binds_file.canonicalize().unwrap_or_else(|_| binds_file.to_path_buf());
    let mut notes = Vec::new();
    let mut text = String::from(
        "// Generated by `niriscreen binds sync` from ~/.config/niriscreen/config.toml.\n\
         // Edit the workflows there and re-run; manual edits here are overwritten.\n\
         binds {\n",
    );
    let mut taken: HashSet<Combo> = HashSet::new();
    for wf in &cfg.workflows {
        let Some(key) = wf.key.as_deref().filter(|k| !k.trim().is_empty()) else {
            notes.push(SyncNote::NoKey { workflow: wf.name.clone() });
            continue;
        };
        let combo = Combo::parse(key);
        if !taken.insert(combo.clone()) {
            continue; // two workflows on one key: first wins
        }
        if let Some(other) = niri.binds.iter().find(|b| b.combo == combo && b.file != own) {
            // Our include goes last (or already sits somewhere): a later bind wins in niri.
            let ours_at = niri.include_seq.iter().find(|(f, _)| *f == own).map(|(_, s)| *s).unwrap_or(usize::MAX);
            let can_override = cfg.niri.override_conflicts && other.seq < ours_at;
            if !can_override {
                notes.push(SyncNote::Conflict { workflow: wf.name.clone(), key: key.into(), other: other.clone() });
                continue;
            }
            notes.push(SyncNote::Overrides { workflow: wf.name.clone(), key: key.into(), other: other.clone() });
        } else {
            notes.push(SyncNote::Bound { workflow: wf.name.clone(), key: key.into() });
        }
        let title = wf.display_title();
        let _ = writeln!(
            text,
            "    {key} repeat=false hotkey-overlay-title={} {{ spawn {} \"run\" {}; }}",
            kdl_str(&title),
            kdl_str(&cfg.niri.command),
            kdl_str(&wf.name),
        );
    }
    text.push_str("}\n");
    if cfg.tray.autostart {
        let _ = writeln!(text, "\nspawn-at-startup {} \"tray\"", kdl_str(&cfg.niri.command));
    }
    (text, notes)
}

#[derive(Debug, PartialEq)]
pub enum IncludeState {
    Present,
    Added,
    Missing,
}

/// Result of [`sync`].
#[derive(Debug)]
pub struct SyncReport {
    pub notes: Vec<SyncNote>,
    pub file: PathBuf,
    pub changed: bool,
    pub include: IncludeState,
    /// `niri validate` output on failure; None when it passed or niri is not installed.
    pub validate_error: Option<String>,
    /// niri rejected the result and the previous files were restored.
    pub reverted: bool,
    pub warnings: Vec<String>,
}

/// Regenerates the include file from `cfg` and, if asked, adds the `include` line.
/// niri reloads its config on save by itself.
///
/// Works the same for a config split over many files and for a single `config.kdl`:
/// existing binds are read through every `include`, and ours always live in their own
/// file. The change is transactional: if `niri validate` rejects the result (for example
/// a niri too old to know `include`), the previous files are put back.
pub fn sync(cfg: &Config, add_include_line: bool) -> Result<SyncReport> {
    let main = cfg.niri_config_path();
    // An already broken config: touch nothing, or a failure would be blamed on us.
    if let Some(err) = validate(&main) {
        bail!(
            "{}\n{}",
            tr!(
                "конфиг niri уже содержит ошибки, ничего не меняю. Сначала исправь их:",
                "the niri config already has errors; changing nothing. Fix them first:"
            ),
            err.trim()
        );
    }
    let niri = NiriConfig::load(&main)?;
    let file = paths::expand(&cfg.niri.binds_file);
    let (text, notes) = generate(cfg, &niri, &file);

    let old_binds = std::fs::read_to_string(&file).ok();
    let old_main = std::fs::read_to_string(&main)?;
    let changed = old_binds.as_deref() != Some(&text);
    if changed {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&file, &text)?;
    }
    let include = if niri.includes(&file) {
        IncludeState::Present
    } else if add_include_line {
        add_include(&main, &file)?;
        IncludeState::Added
    } else {
        IncludeState::Missing
    };

    let validate_error = if include == IncludeState::Missing { None } else { validate(&main) };
    let mut reverted = false;
    if validate_error.is_some() && (changed || include == IncludeState::Added) {
        if include == IncludeState::Added {
            std::fs::write(&main, &old_main)?;
        }
        match &old_binds {
            Some(old) => std::fs::write(&file, old)?,
            None => {
                let _ = std::fs::remove_file(&file);
            }
        }
        reverted = true;
    }
    Ok(SyncReport { notes, file, changed: changed && !reverted, include, validate_error, reverted, warnings: niri.warnings })
}

/// Runs `niri validate`; Some(stderr) when niri rejects the config.
pub fn validate(main: &Path) -> Option<String> {
    let out = std::process::Command::new("niri").args(["validate", "-c"]).arg(main).output().ok()?;
    (!out.status.success()).then(|| String::from_utf8_lossy(&out.stderr).into_owned())
}

/// Appends `include "<file>"` to the main niri config.
pub fn add_include(main: &Path, file: &Path) -> Result<()> {
    let dir = main.parent().unwrap_or(Path::new("/"));
    let shown = file.strip_prefix(dir).map(|p| p.to_path_buf()).unwrap_or_else(|_| file.to_path_buf());
    let mut text = std::fs::read_to_string(main)?;
    if !text.ends_with('\n') {
        text.push('\n');
    }
    let _ = writeln!(text, "\n// niriscreen hotkeys (niriscreen binds sync)\ninclude {}", kdl_str(&shown.to_string_lossy()));
    std::fs::write(main, text)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combos_normalise() {
        assert_eq!(Combo::parse("Mod+Shift+S"), Combo::parse("shift+super+s"));
        assert_eq!(Combo::parse("CTRL+Print"), Combo::parse("Ctrl+print"));
        assert_ne!(Combo::parse("Print"), Combo::parse("Shift+Print"));
    }

    #[test]
    fn single_file_config() {
        let dir = std::env::temp_dir().join(format!("niriscreen-single-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.kdl"),
            "input { keyboard { xkb { layout \"us,ru\"; } } }\nbinds {\n    Mod+T { spawn \"alacritty\"; }\n    Print { screenshot; }\n}\n",
        )
        .unwrap();
        let n = NiriConfig::load(&dir.join("config.kdl")).unwrap();
        assert_eq!((n.files.len(), n.binds.len()), (1, 2), "{:?}", n.warnings);
        // Print is taken by niri's own screenshot bind in the same file: skipped, not doubled.
        let (text, notes) = generate(&Config::default(), &n, &dir.join("niriscreen.kdl"));
        assert!(matches!(&notes[0], SyncNote::Conflict { key, .. } if key == "Print"));
        assert!(!text.contains("    Print "));
        // With override on, Print is taken over (our include will come last).
        let mut cfg = Config::default();
        cfg.niri.override_conflicts = true;
        let (over, notes) = generate(&cfg, &n, &dir.join("niriscreen.kdl"));
        assert!(matches!(&notes[0], SyncNote::Overrides { key, .. } if key == "Print"));
        assert!(over.contains("    Print "));
        add_include(&dir.join("config.kdl"), &dir.join("niriscreen.kdl")).unwrap();
        std::fs::write(dir.join("niriscreen.kdl"), &text).unwrap();
        let n = NiriConfig::load(&dir.join("config.kdl")).unwrap();
        assert!(n.includes(&dir.join("niriscreen.kdl")));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn reads_binds_and_workflows() {
        let dir = std::env::temp_dir().join(format!("niriscreen-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("cfg")).unwrap();
        std::fs::write(dir.join("config.kdl"), "include \"./cfg/keys.kdl\"\nbinds { Mod+T { toggle-window-floating; } }\n").unwrap();
        std::fs::write(
            dir.join("cfg/keys.kdl"),
            "binds {\n F8 repeat=false { spawn \"noctalia\" \"msg\" \"x\"; }\n Print { spawn \"/usr/bin/niriscreen\" \"run\" \"region\"; }\n}\n",
        )
        .unwrap();
        let n = NiriConfig::load(&dir.join("config.kdl")).unwrap();
        assert_eq!(n.files.len(), 2, "{:?}", n.warnings);
        assert_eq!(n.binds.len(), 3);
        let print = n.binds.iter().find(|b| b.key == "Print").unwrap();
        assert_eq!(print.niriscreen_workflow("niriscreen").as_deref(), Some("region"));

        let mut cfg = Config::default();
        cfg.workflows[0].key = Some("F8".into());
        let (text, notes) = generate(&cfg, &n, &dir.join("niriscreen.kdl"));
        assert!(matches!(notes[0], SyncNote::Conflict { .. }));
        assert!(text.contains("Shift+Print repeat=false"));
        KdlDocument::parse(&text).expect("generated file must be valid KDL");
        std::fs::remove_dir_all(dir).ok();
    }
}
