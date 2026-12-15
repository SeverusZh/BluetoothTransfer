use std::fs;
use std::path::Path;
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
    let Ok(entries) = fs::read_dir(cache) else { return };
    let expired = entries.flatten().filter(|entry| {
        entry.file_type().is_ok_and(|t| t.is_dir())
            && entry.file_name().to_str().is_some_and(batch_name)
            && entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|mtime| now.duration_since(mtime).is_ok_and(|age| age > RETENTION))
    });
    let mut expired = expired.peekable();
    if expired.peek().is_none() {
        return;
    }
    let Ok(Some(Content::Files(current))) = clipboard.read() else {
        return;
    };
    for entry in expired {
        let path = entry.path();
        if !current.iter().any(|file| file.starts_with(&path)) {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn batch_name(name: &str) -> bool {
    let mut parts = name.split('-');
    parts.next() == Some("clip")
        && parts.next().is_some_and(|p| p.len() == 13 && p.parse::<u64>().is_ok())
        && parts.next().is_some_and(|p| p.parse::<u32>().is_ok())
        && parts.next().is_some_and(|p| p.parse::<u64>().is_ok())
        && parts.next().is_none()
}
