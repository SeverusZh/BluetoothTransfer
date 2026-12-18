use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use bt_api::clipboard::Content;
use bt_core::BtError;

const RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

/// 由固定剪贴板观察线程读取到的当前剪贴板状态。
pub(super) enum CurrentClipboard {
    Files(Vec<PathBuf>),
    NoFiles,
    Unavailable,
}

impl CurrentClipboard {
    pub(super) fn from_read(result: Result<Option<Content>, BtError>) -> Self {
        match result {
            Ok(Some(Content::Files(paths))) => Self::Files(paths),
            Ok(_) => Self::NoFiles,
            Err(_) => Self::Unavailable,
        }
    }
}

pub(super) fn prune_paths(cache: &Path, current: &CurrentClipboard) {
    prune_paths_at(cache, current, SystemTime::now());
}

pub(super) fn prune_paths_at(cache: &Path, current: &CurrentClipboard, now: SystemTime) {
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
        let is_link = meta.file_type().is_symlink();
        if !meta.is_dir() && !is_link {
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
    let current: Vec<PathBuf> = match current {
        CurrentClipboard::Unavailable => return,
        CurrentClipboard::Files(files) => files.iter().map(|file| normalized_path(file)).collect(),
        CurrentClipboard::NoFiles => Vec::new(),
    };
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
