use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use bt_api::clipboard::{Clipboard, Content};

const RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

pub(super) fn prune(cache: &Path, clipboard: &dyn Clipboard) {
    prune_at(cache, clipboard, SystemTime::now());
}

pub(super) fn prune_at(cache: &Path, clipboard: &dyn Clipboard, now: SystemTime) {
    if !cache.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        return;
    }
    let Ok(cache_root) = fs::canonicalize(cache) else {
        return;
    };
    let Ok(entries) = fs::read_dir(&cache_root) else {
        return;
    };
    let mut expired = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !batch_name(&name) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        if meta
            .modified()
            .is_ok_and(|mtime| now.duration_since(mtime).is_ok_and(|age| age > RETENTION))
        {
            expired.push(path);
        }
    }
    if expired.is_empty() {
        return;
    }
    let Ok(Some(Content::Files(current))) = clipboard.read() else {
        return;
    };
    let current: Vec<PathBuf> = current.iter().map(|file| normalized_path(file)).collect();
    for entry in expired {
        delete_expired_entry(&cache_root, &entry, &current);
    }
}

pub(super) fn delete_expired_entry(cache_root: &Path, entry: &Path, current: &[PathBuf]) {
    if entry.parent() != Some(cache_root) {
        return;
    }
    let Ok(meta) = fs::symlink_metadata(entry) else {
        return;
    };
    if meta.file_type().is_symlink() {
        let _ = fs::remove_file(entry);
        return;
    }
    if !meta.is_dir() {
        return;
    }
    let Ok(canonical) = fs::canonicalize(entry) else {
        return;
    };
    if canonical == cache_root || !canonical.starts_with(cache_root) {
        return;
    }
    let in_use = current
        .iter()
        .any(|file| file.starts_with(&canonical) || file.starts_with(entry));
    if !in_use {
        let _ = fs::remove_dir_all(entry);
    }
}

fn normalized_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()))
}

fn batch_name(name: &str) -> bool {
    let mut parts = name.split('-');
    parts.next() == Some("clip")
        && parts.next().is_some_and(|p| p.len() == 13 && p.parse::<u64>().is_ok())
        && parts.next().is_some_and(|p| p.parse::<u32>().is_ok())
        && parts.next().is_some_and(|p| p.parse::<u64>().is_ok())
        && parts.next().is_none()
}
