//! File watching for live theme reload.
//!
//! Parent directories are watched rather than the files themselves: editors, palette
//! generators and `theme set` replace files by renaming, which would orphan a watch on
//! the old inode.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::Result;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};

/// Calls `on_change` (from the watcher thread) whenever one of `files` is created, written
/// or replaced. Keep the returned watcher alive for as long as reloads are wanted.
pub fn watch_files(files: &[PathBuf], on_change: impl Fn() + Send + 'static) -> Result<RecommendedWatcher> {
    let mut targets: HashSet<(PathBuf, OsString)> = HashSet::new();
    for f in files {
        let dir = f.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
        std::fs::create_dir_all(&dir)?;
        let Some(name) = f.file_name() else { continue };
        targets.insert((dir.canonicalize()?, name.to_os_string()));
    }

    let matcher = targets.clone();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(ev) = res else { return };
        if ev.kind.is_access() || ev.kind.is_remove() {
            return;
        }
        let hit = ev.paths.iter().any(|p| {
            let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else { return false };
            let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
            matcher.contains(&(dir, name.to_os_string()))
        });
        if hit {
            on_change();
        }
    })?;
    let dirs: HashSet<&PathBuf> = targets.iter().map(|(d, _)| d).collect();
    for dir in dirs {
        watcher.watch(dir, RecursiveMode::NonRecursive)?;
    }
    Ok(watcher)
}
