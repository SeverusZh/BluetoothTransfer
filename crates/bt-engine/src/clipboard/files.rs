//! 共享剪贴板文件批次：清单、名称校验与缓存落盘。

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use bt_api::clipboard::{Content, Kind};
use bt_core::{BtError, ClipboardSettings};

use super::wire::{le_u64, MAX_PAYLOAD};

pub(crate) const MAX_FILES: usize = 256;
pub(crate) const MAX_NAME_BYTES: usize = 255;

static BATCH_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub(crate) size: u64,
    pub(crate) modified: Option<SystemTime>,
}

impl FileStamp {
    pub(crate) fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self {
            size: metadata.len(),
            modified: metadata.modified().ok(),
        }
    }

    pub(crate) fn matches(&self, metadata: &fs::Metadata) -> bool {
        self.matches_values(metadata.len(), metadata.modified().ok())
    }

    pub(crate) fn matches_values(&self, size: u64, modified: Option<SystemTime>) -> bool {
        if size != self.size {
            return false;
        }
        match (self.modified, modified) {
            (Some(initial), Some(current)) => initial == current,
            _ => true,
        }
    }
}

pub(crate) struct SourceFile {
    pub(crate) path: PathBuf,
    pub(crate) name: String,
    pub(crate) stamp: FileStamp,
}

pub(crate) enum PreparedSource<'b> {
    Text { bytes: &'b [u8] },
    Files { files: Vec<SourceFile>, manifest: Vec<u8> },
}

pub(crate) struct SendPlan<'b> {
    pub(crate) kind: Kind,
    pub(crate) total: u64,
    pub(crate) count: u32,
    pub(crate) source: PreparedSource<'b>,
}

pub(crate) enum LocalIssue {
    TooManyFiles { count: usize, limit: usize },
    TooLarge { kind: Kind, size: u64, limit: u64 },
    Invalid(&'static str),
}

pub(crate) struct ManifestEntry {
    pub(crate) name: String,
    pub(crate) size: u64,
}

pub(crate) enum ManifestIssue {
    Malformed(&'static str),
    Rejected(&'static str),
}

pub(crate) struct TempBatch {
    path: PathBuf,
    keep: bool,
}

impl TempBatch {
    pub(crate) fn create(cache: &Path) -> Result<Self, BtError> {
        ensure_cache_dir(cache)?;
        for _ in 0..64 {
            let millis = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis())
                .unwrap_or(0);
            let sequence = BATCH_SEQUENCE.fetch_add(1, Ordering::Relaxed) + 1;
            let path = cache.join(format!("clip-{millis}-{}-{sequence}", std::process::id()));
            match create_private_dir(&path) {
                Ok(()) => return Ok(Self { path, keep: false }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err(BtError::storage("缓存目录不可用")),
            }
        }
        Err(BtError::storage("缓存目录不可用"))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn keep(mut self) {
        self.keep = true;
    }
}

impl Drop for TempBatch {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

pub(crate) fn plan_source<'b>(item: &'b Content, settings: &ClipboardSettings) -> Result<SendPlan<'b>, LocalIssue> {
    match item {
        Content::Text(text) => {
            let bytes = text.as_bytes();
            let size = bytes.len() as u64;
            let limit = settings.limit(false);
            if size > limit {
                return Err(LocalIssue::TooLarge {
                    kind: Kind::Text,
                    size,
                    limit,
                });
            }
            Ok(SendPlan {
                kind: Kind::Text,
                total: size,
                count: 0,
                source: PreparedSource::Text { bytes },
            })
        }
        Content::Files(paths) => {
            if paths.is_empty() {
                return Err(LocalIssue::Invalid("文件列表为空"));
            }
            if paths.len() > MAX_FILES {
                return Err(LocalIssue::TooManyFiles {
                    count: paths.len(),
                    limit: MAX_FILES,
                });
            }
            let limit = settings.limit(true);
            let mut total = 0u64;
            let mut used = HashSet::new();
            let mut files = Vec::with_capacity(paths.len());
            for path in paths {
                let Some(original) = path.file_name().and_then(|value| value.to_str()) else {
                    return Err(LocalIssue::Invalid("文件名无效"));
                };
                if let Err(message) = validate_file_name(original) {
                    return Err(LocalIssue::Invalid(message));
                }
                let Ok(metadata) = fs::symlink_metadata(path) else {
                    return Err(LocalIssue::Invalid("源文件不可用"));
                };
                let file_type = metadata.file_type();
                if file_type.is_symlink() {
                    return Err(LocalIssue::Invalid("不支持符号链接"));
                }
                if !file_type.is_file() {
                    return Err(LocalIssue::Invalid("仅支持普通文件"));
                }
                let stamp = FileStamp::from_metadata(&metadata);
                let Some(sum) = total.checked_add(stamp.size) else {
                    return Err(LocalIssue::Invalid("总大小溢出"));
                };
                total = sum;
                let Some(name) = unique_file_name(original, &mut used) else {
                    return Err(LocalIssue::Invalid("文件名重复"));
                };
                files.push(SourceFile {
                    path: path.clone(),
                    name,
                    stamp,
                });
            }
            if total > limit {
                return Err(LocalIssue::TooLarge {
                    kind: Kind::Files,
                    size: total,
                    limit,
                });
            }
            let Some(manifest) = encode_manifest(&files) else {
                return Err(LocalIssue::Invalid("文件名过长"));
            };
            Ok(SendPlan {
                kind: Kind::Files,
                total,
                count: files.len() as u32,
                source: PreparedSource::Files { files, manifest },
            })
        }
    }
}

pub(crate) fn encode_manifest(files: &[SourceFile]) -> Option<Vec<u8>> {
    if files.len() > MAX_FILES {
        return None;
    }
    let mut payload = Vec::new();
    payload.extend_from_slice(&(files.len() as u32).to_le_bytes());
    for file in files {
        let bytes = file.name.as_bytes();
        let name_len = u16::try_from(bytes.len()).ok()?;
        if bytes.is_empty() || bytes.len() > MAX_NAME_BYTES {
            return None;
        }
        payload.extend_from_slice(&name_len.to_le_bytes());
        payload.extend_from_slice(bytes);
        payload.extend_from_slice(&file.stamp.size.to_le_bytes());
    }
    if payload.len() > MAX_PAYLOAD {
        return None;
    }
    Some(payload)
}

pub(crate) fn source_stamp_matches(path: &Path, stamp: &FileStamp) -> bool {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            !metadata.file_type().is_symlink() && metadata.file_type().is_file() && stamp.matches(&metadata)
        }
        Err(_) => false,
    }
}

pub(crate) fn parse_manifest(
    payload: &[u8],
    expected_count: u32,
    expected_total: u64,
) -> Result<Vec<ManifestEntry>, ManifestIssue> {
    if payload.len() < 4 {
        return Err(ManifestIssue::Malformed("文件清单截断"));
    }
    let count = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
    if count != expected_count {
        return Err(ManifestIssue::Rejected("文件清单数量不符"));
    }
    let mut entries = Vec::with_capacity(expected_count as usize);
    let mut pos = 4usize;
    for _ in 0..count {
        if payload.len().saturating_sub(pos) < 2 {
            return Err(ManifestIssue::Malformed("文件清单截断"));
        }
        let name_len = u16::from_le_bytes([payload[pos], payload[pos + 1]]) as usize;
        pos += 2;
        if name_len == 0 {
            return Err(ManifestIssue::Rejected("文件名无效"));
        }
        if name_len > MAX_NAME_BYTES {
            return Err(ManifestIssue::Rejected("文件名过长"));
        }
        if payload.len().saturating_sub(pos) < name_len {
            return Err(ManifestIssue::Malformed("文件清单截断"));
        }
        let Ok(name) = std::str::from_utf8(&payload[pos..pos + name_len]) else {
            return Err(ManifestIssue::Malformed("文件名编码非法"));
        };
        pos += name_len;
        if let Err(message) = validate_file_name(name) {
            return Err(ManifestIssue::Rejected(message));
        }
        if payload.len().saturating_sub(pos) < 8 {
            return Err(ManifestIssue::Malformed("文件清单截断"));
        }
        let size = le_u64(&payload[pos..pos + 8]);
        pos += 8;
        entries.push(ManifestEntry {
            name: name.to_string(),
            size,
        });
    }
    if pos != payload.len() {
        return Err(ManifestIssue::Malformed("文件清单存在多余字节"));
    }
    let mut seen = HashSet::new();
    let mut sum = 0u64;
    for entry in &entries {
        if !seen.insert(entry.name.to_lowercase()) {
            return Err(ManifestIssue::Rejected("文件名重复"));
        }
        let Some(next) = sum.checked_add(entry.size) else {
            return Err(ManifestIssue::Rejected("文件总大小不符"));
        };
        sum = next;
    }
    if sum != expected_total {
        return Err(ManifestIssue::Rejected("文件总大小不符"));
    }
    Ok(entries)
}

pub(crate) fn create_batch_files(batch: &TempBatch, entries: &[ManifestEntry]) -> Result<Vec<File>, BtError> {
    let mut files = Vec::with_capacity(entries.len());
    for entry in entries {
        let path = batch.path().join(&entry.name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&path).map_err(|_| BtError::storage("缓存写入失败"))?;
        files.push(file);
    }
    Ok(files)
}

pub(crate) fn advance_finished(entries: &[ManifestEntry], file_index: &mut usize, file_written: &mut u64) {
    while *file_index < entries.len() && *file_written >= entries[*file_index].size {
        *file_index += 1;
        *file_written = 0;
    }
}

pub(crate) fn write_file_chunks(
    files: &mut [File],
    entries: &[ManifestEntry],
    file_index: &mut usize,
    file_written: &mut u64,
    mut data: &[u8],
) -> Result<(), ()> {
    while !data.is_empty() {
        advance_finished(entries, file_index, file_written);
        if *file_index >= entries.len() {
            return Err(());
        }
        let size = entries[*file_index].size;
        let remaining = size - *file_written;
        let room = remaining.min(data.len() as u64) as usize;
        let file = files.get_mut(*file_index).ok_or(())?;
        file.write_all(&data[..room]).map_err(|_| ())?;
        *file_written += room as u64;
        data = &data[room..];
        advance_finished(entries, file_index, file_written);
    }
    Ok(())
}

pub(crate) fn validate_file_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("文件名无效");
    }
    if name.len() > MAX_NAME_BYTES {
        return Err("文件名过长");
    }
    if name == "." || name == ".." {
        return Err("文件名无效");
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("文件名无效");
    }
    for character in name.chars() {
        if character.is_control() {
            return Err("文件名包含非法字符");
        }
        if matches!(character, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            return Err("文件名包含非法字符");
        }
    }
    let stem = name.split('.').next().unwrap_or("");
    let upper = stem.to_ascii_uppercase();
    if is_reserved_device_name(&upper) {
        return Err("文件名为系统保留设备名");
    }
    Ok(())
}

fn is_reserved_device_name(upper: &str) -> bool {
    if matches!(upper, "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$" | "CONIN$" | "CONOUT$") {
        return true;
    }
    let bytes = upper.as_bytes();
    bytes.len() == 4 && (upper.starts_with("COM") || upper.starts_with("LPT")) && matches!(bytes[3], b'1'..=b'9')
}

fn unique_file_name(original: &str, used: &mut HashSet<String>) -> Option<String> {
    let key = original.to_lowercase();
    if !used.contains(&key) {
        used.insert(key);
        return Some(original.to_string());
    }
    let (stem, extension) = split_extension(original);
    for index in 2..=10_000u32 {
        let suffix = format!(" ({index})");
        if let Some(available) = MAX_NAME_BYTES.checked_sub(extension.len() + suffix.len()) {
            let candidate = format!("{}{suffix}{extension}", truncate_chars(stem, available));
            let candidate_key = candidate.to_lowercase();
            if !used.contains(&candidate_key) && validate_file_name(&candidate).is_ok() {
                used.insert(candidate_key);
                return Some(candidate);
            }
        }
        if let Some(available) = MAX_NAME_BYTES.checked_sub(suffix.len()) {
            let candidate = format!("{}{suffix}", truncate_chars(original, available));
            let candidate_key = candidate.to_lowercase();
            if !used.contains(&candidate_key) && validate_file_name(&candidate).is_ok() {
                used.insert(candidate_key);
                return Some(candidate);
            }
        }
    }
    None
}

fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(index) if index > 0 => (&name[..index], &name[index..]),
        _ => (name, ""),
    }
}

fn truncate_chars(value: &str, max_bytes: usize) -> String {
    let mut end = 0usize;
    for (index, character) in value.char_indices() {
        let next = index + character.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    value[..end].to_string()
}

#[cfg(unix)]
fn ensure_cache_dir(cache: &Path) -> Result<(), BtError> {
    use std::os::unix::fs::DirBuilderExt;
    match fs::symlink_metadata(cache) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                return Err(BtError::storage("缓存目录不可用"));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(cache).map_err(|_| BtError::storage("缓存目录不可用"))
        }
        Err(_) => Err(BtError::storage("缓存目录不可用")),
    }
}

#[cfg(not(unix))]
fn ensure_cache_dir(cache: &Path) -> Result<(), BtError> {
    match fs::symlink_metadata(cache) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                return Err(BtError::storage("缓存目录不可用"));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(cache).map_err(|_| BtError::storage("缓存目录不可用"))
        }
        Err(_) => Err(BtError::storage("缓存目录不可用")),
    }
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(path)
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir(path)
}

#[cfg(target_os = "linux")]
pub(crate) fn open_source(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path)
}

#[cfg(target_os = "windows")]
pub(crate) fn open_source(path: &Path) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub(crate) fn open_source(path: &Path) -> std::io::Result<File> {
    File::open(path)
}
