use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use flate2::write::DeflateEncoder;
use flate2::Compression;

use bt_core::{paths, BtError};

pub const PACKAGE_EXTENSION: &str = "zip";
pub const PENDING_PREFIX: &str = "bt_asst_pending_";

/// 打包计划：文件夹整体压缩成一个 zip 再走任一条通道。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackagePlan {
    pub sources: Vec<PathBuf>,
    pub archive_name: String,
    pub estimated_bytes: u64,
}

/// 已经生成并可直接入队的载荷。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedSource {
    pub path: PathBuf,
    pub display_name: String,
    pub owned: bool,
}

/// zip 条目：源文件与包内相对名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipEntry {
    pub source: PathBuf,
    pub name: String,
}

/// 生成打包计划，不触碰文件内容。
pub fn plan_folder_package(folder: &Path) -> Result<PackagePlan, BtError> {
    if !folder.is_dir() {
        return Err(BtError::not_found(format!("目录不存在 {}", folder.display())));
    }
    let raw_name = folder
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "archive".to_string());
    let archive_name = format!("{}.{PACKAGE_EXTENSION}", paths::sanitize_file_name(&raw_name));
    Ok(PackagePlan {
        sources: vec![folder.to_path_buf()],
        archive_name,
        estimated_bytes: 0,
    })
}

/// 把文件夹压缩为 zip 写入目标路径。
pub fn package_folder(folder: &Path, target: &Path) -> Result<PathBuf, BtError> {
    let plan = plan_folder_package(folder)?;
    write_zip(target, &plan.sources, ZipMode::Folder)?;
    Ok(target.to_path_buf())
}

/// 把单个文件压缩为单条目 zip。
pub fn package_file(source: &Path, target: &Path) -> Result<PathBuf, BtError> {
    if !source.is_file() {
        return Err(BtError::not_found(format!("文件不存在 {}", source.display())));
    }
    write_zip(target, &[source.to_path_buf()], ZipMode::File)?;
    Ok(target.to_path_buf())
}

/// 按显式条目名打包 zip；条目名允许 `/` 目录层级，拒绝绝对路径、反斜杠与 `..` 穿越，并做全局去重。
pub fn package_entries(entries: &[ZipEntry], target: &Path) -> Result<(), BtError> {
    let items = collect_entry_items(entries)?;
    write_zip_items_checked(target, &items)
}

/// 递归收集文件夹内文件；跳过符号链接，条目名逐段清洗并按大小写不敏感去重。
pub fn collect_folder_entries(folder: &Path, prefix: &str) -> Result<Vec<ZipEntry>, BtError> {
    if !folder.is_dir() {
        return Err(BtError::not_found(format!("目录不存在 {}", folder.display())));
    }
    let prefix = normalize_entry_prefix(prefix)?;
    let mut files = Vec::new();
    collect_files(folder, folder, &mut files)?;
    files.sort_by(|left, right| left.1.cmp(&right.1));
    let mut entries = Vec::with_capacity(files.len());
    for (source, relative) in files {
        let Some(relative) = folder_entry_name(&relative) else {
            continue;
        };
        let name = if prefix.is_empty() {
            relative
        } else {
            format!("{prefix}/{relative}")
        };
        entries.push(ZipEntry { source, name });
    }
    let names = dedupe_entry_names(entries.iter().map(|entry| entry.name.clone()))?;
    for (entry, name) in entries.iter_mut().zip(names) {
        entry.name = name;
    }
    Ok(entries)
}

/// 待续传打包产物目录管理：zip 与文本临时文件在传输完成前保留，保证 SHA-256 可复现。
#[derive(Debug, Clone)]
pub struct PendingPackageStore {
    directory: PathBuf,
}

impl PendingPackageStore {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn ensure(&self) -> Result<(), BtError> {
        std::fs::create_dir_all(&self.directory)?;
        Ok(())
    }

    fn new_path(&self, extension: &str) -> Result<PathBuf, BtError> {
        self.ensure()?;
        Ok(self.directory.join(format!(
            "{PENDING_PREFIX}{}.{extension}",
            bt_core::hex_lower(&random_bytes())
        )))
    }

    pub fn create_zip_from_file(&self, source: &Path) -> Result<PackedSource, BtError> {
        let path = self.new_path(PACKAGE_EXTENSION)?;
        package_file(source, &path)?;
        let display_name = format!(
            "{}.zip",
            source
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "file".to_string())
        );
        Ok(PackedSource {
            path,
            display_name,
            owned: true,
        })
    }

    pub fn create_zip_from_folder(&self, folder: &Path) -> Result<PackedSource, BtError> {
        let plan = plan_folder_package(folder)?;
        let path = self.new_path(PACKAGE_EXTENSION)?;
        package_folder(folder, &path)?;
        Ok(PackedSource {
            path,
            display_name: plan.archive_name,
            owned: true,
        })
    }

    /// 把显式条目合并为 pending 内的 zip 产物。
    pub fn create_zip_from_entries(&self, entries: &[ZipEntry], archive_name: &str) -> Result<PackedSource, BtError> {
        let path = self.new_path(PACKAGE_EXTENSION)?;
        package_entries(entries, &path)?;
        Ok(PackedSource {
            path,
            display_name: archive_file_name(archive_name),
            owned: true,
        })
    }

    pub fn create_text_file(&self, text: &str, file_name: &str) -> Result<PackedSource, BtError> {
        let cleaned = paths::sanitize_file_name(file_name);
        let extension = Path::new(&cleaned)
            .extension()
            .map(|value| value.to_string_lossy().into_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "txt".to_string());
        let path = self.new_path(&extension)?;
        if let Err(error) = std::fs::write(&path, text.as_bytes()) {
            let _ = std::fs::remove_file(&path);
            return Err(error.into());
        }
        Ok(PackedSource {
            path,
            display_name: cleaned,
            owned: true,
        })
    }

    /// 严格判定：路径必须是 pending 内的真实普通文件，解析后仍在目录内。
    /// 拒绝 symlink 与 `..` 逃逸；删除只允许命中本应用生成的产物。
    pub fn is_owned(&self, path: &Path) -> bool {
        let Ok(root) = self.directory.canonicalize() else {
            return false;
        };
        let Ok(metadata) = std::fs::symlink_metadata(path) else {
            return false;
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return false;
        }
        let Ok(real) = path.canonicalize() else {
            return false;
        };
        real.starts_with(&root) && real != root
    }

    /// 词法判定路径是否落在 pending 内，不要求文件存在；用于拒绝 pending 内的源文件。
    pub fn contains(&self, path: &Path) -> bool {
        let Ok(root) = absolute_lexical(&self.directory) else {
            return false;
        };
        let Ok(candidate) = absolute_lexical(path) else {
            return false;
        };
        candidate.starts_with(&root) && candidate != root
    }

    pub fn delete(&self, path: &Path) -> bool {
        if !self.is_owned(path) {
            return false;
        }
        match std::fs::remove_file(path) {
            Ok(()) => true,
            Err(_) => false,
        }
    }

    /// 清理未被引用且超过保留期的孤儿产物。
    pub fn clean_orphans(&self, referenced: &[PathBuf], older_than: Duration) -> usize {
        let Ok(entries) = std::fs::read_dir(&self.directory) else {
            return 0;
        };
        let cutoff = SystemTime::now()
            .checked_sub(older_than)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let mut removed = 0usize;
        for entry in entries.flatten() {
            let path = entry.path();
            if referenced.iter().any(|item| item == &path) {
                continue;
            }
            let stale = entry
                .metadata()
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .is_some_and(|modified| modified < cutoff);
            if stale && std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        removed
    }
}

fn absolute_lexical(path: &Path) -> Result<PathBuf, std::io::Error> {
    if path.is_absolute() {
        Ok(paths::normalize_lexically(path))
    } else {
        Ok(paths::normalize_lexically(&std::env::current_dir()?.join(path)))
    }
}

fn random_bytes() -> [u8; 16] {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    let mut seed = Vec::with_capacity(32);
    seed.extend_from_slice(&now.to_le_bytes());
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    seed.extend_from_slice(&counter.to_le_bytes());
    let digest = bt_core::sha256(&seed);
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

const MAX_PACKAGE_NAME_BYTES: usize = 110;

fn collect_entry_items(entries: &[ZipEntry]) -> Result<Vec<ZipItem>, BtError> {
    if entries.is_empty() {
        return Err(BtError::invalid("没有可打包的条目"));
    }
    let names = unique_entry_names(entries)?;
    Ok(entries
        .iter()
        .zip(names)
        .map(|(entry, name)| ZipItem {
            source: entry.source.clone(),
            name,
        })
        .collect())
}

fn unique_entry_names(entries: &[ZipEntry]) -> Result<Vec<String>, BtError> {
    for entry in entries {
        validate_entry_name(&entry.name)?;
    }
    dedupe_entry_names(entries.iter().map(|entry| entry.name.clone()))
}

/// 同一目录内按大小写不敏感去重，重名追加 ` (n)` 后缀。
fn dedupe_entry_names(names: impl IntoIterator<Item = String>) -> Result<Vec<String>, BtError> {
    let names: Vec<String> = names.into_iter().collect();
    let mut used = std::collections::HashSet::with_capacity(names.len());
    let mut unique = Vec::with_capacity(names.len());
    for name in names {
        if used.insert(name.to_lowercase()) {
            unique.push(name);
            continue;
        }
        let (stem, extension) = split_entry_name(&name);
        let mut index = 1u32;
        loop {
            let candidate = format!("{stem} ({index}){extension}");
            validate_entry_name(&candidate)?;
            if used.insert(candidate.to_lowercase()) {
                unique.push(candidate);
                break;
            }
            index = index
                .checked_add(1)
                .ok_or_else(|| BtError::invalid("zip 条目重名后缀溢出"))?;
        }
    }
    Ok(unique)
}

fn split_entry_name(name: &str) -> (&str, &str) {
    let (directory_len, file_name) = match name.rfind('/') {
        Some(index) => (index + 1, &name[index + 1..]),
        None => (0, name),
    };
    match file_name.rfind('.') {
        Some(index) if index > 0 => name.split_at(directory_len + index),
        _ => (name, ""),
    }
}

fn validate_entry_name(name: &str) -> Result<(), BtError> {
    if name.is_empty() {
        return Err(BtError::invalid("zip 条目名为空"));
    }
    if name.len() > u16::MAX as usize {
        return Err(BtError::invalid("zip 条目名过长"));
    }
    if name.contains('\\') || name.starts_with('/') || has_drive_prefix(name) {
        return Err(BtError::invalid(format!("zip 条目名不是安全的相对路径：{name}")));
    }
    for component in name.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(BtError::invalid(format!("zip 条目名包含路径穿越：{name}")));
        }
    }
    Ok(())
}

fn has_drive_prefix(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn normalize_entry_prefix(prefix: &str) -> Result<&str, BtError> {
    let trimmed = prefix.trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok("");
    }
    validate_entry_name(trimmed)?;
    Ok(trimmed)
}

/// 把文件夹内的相对路径逐段清洗成 zip 条目名；任一段不安全则跳过该条目。
fn folder_entry_name(relative: &Path) -> Option<String> {
    let mut segments = Vec::new();
    for component in relative.components() {
        let std::path::Component::Normal(segment) = component else {
            return None;
        };
        segments.push(sanitize_entry_segment(&segment.to_string_lossy())?);
    }
    if segments.is_empty() {
        return None;
    }
    Some(segments.join("/"))
}

/// Windows 文件名禁用字符与控制字符替换为 `_`，段尾的点与空格替换为 `_`；
/// 保留设备名追加 `_` 后缀。空段和 `.`/`..` 视为不安全。
fn sanitize_entry_segment(segment: &str) -> Option<String> {
    let mut cleaned = String::with_capacity(segment.len());
    for ch in segment.chars() {
        match ch {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => cleaned.push('_'),
            _ if ch.is_control() => cleaned.push('_'),
            _ => cleaned.push(ch),
        }
    }
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return None;
    }
    replace_trailing_dots_and_spaces(&mut cleaned);
    neutralize_reserved_device_name(&mut cleaned);
    Some(cleaned)
}

/// Windows 会静默去掉段尾的点与空格，替换为等长的 `_` 以保持区分度。
fn replace_trailing_dots_and_spaces(name: &mut String) {
    let keep = name.trim_end_matches([' ', '.']).len();
    if keep < name.len() {
        let trailing = name.len() - keep;
        name.truncate(keep);
        name.push_str(&"_".repeat(trailing));
    }
}

/// 在保留设备名后插入 `_`；`CON.txt` 这类带扩展名形式同样要让设备名失效。
fn neutralize_reserved_device_name(name: &mut String) {
    let stem = name.split('.').next().unwrap_or_default().trim_end_matches(' ');
    // bt-core 的单文件名清洗对命中项追加 `_`，据此复用其名单而不重复维护。
    if paths::sanitize_file_name(stem) == format!("{stem}_") {
        let at = name.find('.').unwrap_or(name.len());
        name.insert(at, '_');
    }
}

fn archive_file_name(raw: &str) -> String {
    let suffix = format!(".{PACKAGE_EXTENSION}");
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
    let stem = if base.to_ascii_lowercase().ends_with(&suffix) {
        &base[..base.len() - suffix.len()]
    } else {
        base
    };
    let stem = stem.trim().trim_end_matches([' ', '.']);
    let mut cleaned = sanitize_entry_segment(stem).unwrap_or_else(|| "archive".to_string());
    let mut name = format!("{cleaned}{suffix}");
    if name.len() > MAX_PACKAGE_NAME_BYTES {
        let mut keep = MAX_PACKAGE_NAME_BYTES - suffix.len();
        while keep > 0 && !name.is_char_boundary(keep) {
            keep -= 1;
        }
        cleaned.truncate(keep);
        name = format!("{cleaned}{suffix}");
    }
    name
}

enum ZipMode {
    File,
    Folder,
}

const ZIP32_MAX: u64 = u32::MAX as u64;

struct ZipItem {
    source: PathBuf,
    name: String,
}

fn collect_zip_items(sources: &[PathBuf], mode: &ZipMode) -> Result<Vec<ZipItem>, BtError> {
    let mut items = Vec::new();
    match mode {
        ZipMode::File => {
            for source in sources {
                let name = source
                    .file_name()
                    .map(|value| value.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "file".to_string());
                items.push(ZipItem {
                    source: source.clone(),
                    name: paths::sanitize_file_name(&name),
                });
            }
        }
        ZipMode::Folder => {
            let mut collected = Vec::new();
            for source in sources {
                let mut files = Vec::new();
                collect_files(source, source, &mut files)?;
                files.sort();
                for (path, relative) in files {
                    let Some(name) = folder_entry_name(&relative) else {
                        continue;
                    };
                    collected.push((path, name));
                }
            }
            let names = dedupe_entry_names(collected.iter().map(|(_, name)| name.clone()))?;
            for ((source, _), name) in collected.into_iter().zip(names) {
                items.push(ZipItem { source, name });
            }
        }
    }
    Ok(items)
}

/// ZIP32 字段上限检查：单文件与累计未压缩大小必须小于 4 GiB。
fn check_zip32_limits(items: &[ZipItem]) -> Result<(), BtError> {
    if items.len() > u16::MAX as usize {
        return Err(BtError::unsupported(format!(
            "zip 条目数 {} 超过 ZIP32 上限；请拆分文件夹",
            items.len()
        )));
    }
    let mut total = 0u64;
    for item in items {
        if item.name.len() > u16::MAX as usize {
            return Err(BtError::invalid("zip 条目名过长"));
        }
        let metadata = std::fs::metadata(&item.source).map_err(|error| {
            let message = format!("文件不可读：{}（{error}）", item.source.display());
            match error.kind() {
                std::io::ErrorKind::PermissionDenied => BtError::permission(message),
                _ => BtError::not_found(message),
            }
        })?;
        let size = metadata.len();
        if size > ZIP32_MAX {
            return Err(BtError::unsupported(format!(
                "{} 大小 {size} 字节，超过单文件 zip 的 4 GiB 上限；请直接发送或先拆分文件",
                item.source.display()
            )));
        }
        total = total.saturating_add(size);
        if total > ZIP32_MAX {
            return Err(BtError::unsupported(format!(
                "待打包内容累计 {total} 字节，超过 ZIP32 的 4 GiB 上限；请拆分文件夹或改用不打包发送"
            )));
        }
    }
    Ok(())
}

/// 校验文件夹打包是否满足 ZIP32 上限，不写产物；供上层在入队前给出命令级错误。
pub fn check_folder_zip32(folder: &Path) -> Result<(), BtError> {
    let plan = plan_folder_package(folder)?;
    let items = collect_zip_items(&plan.sources, &ZipMode::Folder)?;
    check_zip32_limits(&items)
}

fn write_zip(target: &Path, sources: &[PathBuf], mode: ZipMode) -> Result<(), BtError> {
    let items = collect_zip_items(sources, &mode)?;
    write_zip_items_checked(target, &items)
}

fn write_zip_items_checked(target: &Path, items: &[ZipItem]) -> Result<(), BtError> {
    check_zip32_limits(items)?;
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let result = write_zip_items(target, items);
    if result.is_err() {
        let _ = std::fs::remove_file(target);
    }
    result
}

fn write_zip_items(target: &Path, items: &[ZipItem]) -> Result<(), BtError> {
    let mut writer = ZipWriter {
        file: File::create(target)?,
        entries: Vec::new(),
    };
    for item in items {
        writer.add_file(&item.source, &item.name)?;
    }
    writer.finish()
}

struct EntryRecord {
    name: Vec<u8>,
    crc: u32,
    compressed: u32,
    uncompressed: u32,
    offset: u32,
}

struct ZipWriter {
    file: File,
    entries: Vec<EntryRecord>,
}

impl ZipWriter {
    fn add_file(&mut self, source: &Path, name: &str) -> Result<(), BtError> {
        let header_offset = self.file.stream_position()?;
        if header_offset > ZIP32_MAX {
            return Err(BtError::unsupported("zip 数据偏移超出 ZIP32 上限，已停止打包"));
        }
        let mut input = File::open(source)?;
        let size = input.metadata()?.len();
        if size > ZIP32_MAX {
            return Err(BtError::unsupported(format!(
                "{} 大小 {size} 字节，超过单文件 zip 的 4 GiB 上限；请直接发送或先拆分文件",
                source.display()
            )));
        }
        let crc = streaming_crc32(&mut input)?;
        input.seek(SeekFrom::Start(0))?;
        let uncompressed = size as u32;
        let name_bytes = name.as_bytes().to_vec();
        if name_bytes.len() > u16::MAX as usize {
            return Err(BtError::invalid("zip 条目名过长"));
        }
        self.file.write_all(&0x0403_4b50u32.to_le_bytes())?;
        self.file.write_all(&20u16.to_le_bytes())?;
        self.file.write_all(&0x0800u16.to_le_bytes())?;
        self.file.write_all(&8u16.to_le_bytes())?;
        self.file.write_all(&0x0021u16.to_le_bytes())?;
        self.file.write_all(&0x0000u16.to_le_bytes())?;
        self.file.write_all(&0u32.to_le_bytes())?;
        self.file.write_all(&0u32.to_le_bytes())?;
        self.file.write_all(&0u32.to_le_bytes())?;
        self.file.write_all(&(name_bytes.len() as u16).to_le_bytes())?;
        self.file.write_all(&0u16.to_le_bytes())?;
        self.file.write_all(&name_bytes)?;

        let mut encoder = DeflateEncoder::new(&mut self.file, Compression::default());
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = input.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            encoder.write_all(&buffer[..read])?;
        }
        encoder.finish()?;
        let data_end = self.file.stream_position()?;
        if data_end > ZIP32_MAX {
            return Err(BtError::unsupported("zip 数据总量超出 ZIP32 上限，已停止打包"));
        }
        let compressed_size = data_end - header_offset - 30 - name_bytes.len() as u64;
        if compressed_size > ZIP32_MAX {
            return Err(BtError::unsupported("压缩后条目大小超出 ZIP32 上限，已停止打包"));
        }
        let compressed = compressed_size as u32;
        self.file.seek(SeekFrom::Start(header_offset + 14))?;
        self.file.write_all(&crc.to_le_bytes())?;
        self.file.write_all(&compressed.to_le_bytes())?;
        self.file.write_all(&uncompressed.to_le_bytes())?;
        self.file.seek(SeekFrom::Start(data_end))?;
        self.entries.push(EntryRecord {
            name: name_bytes,
            crc,
            compressed,
            uncompressed,
            offset: header_offset as u32,
        });
        Ok(())
    }

    fn finish(mut self) -> Result<(), BtError> {
        let start = self.file.stream_position()?;
        if start > ZIP32_MAX {
            return Err(BtError::unsupported("zip 中央目录偏移超出 ZIP32 上限，已停止打包"));
        }
        if self.entries.len() > u16::MAX as usize {
            return Err(BtError::unsupported("zip 条目数超出 ZIP32 上限，已停止打包"));
        }
        for entry in &self.entries {
            self.file.write_all(&0x0201_4b50u32.to_le_bytes())?;
            self.file.write_all(&20u16.to_le_bytes())?;
            self.file.write_all(&20u16.to_le_bytes())?;
            self.file.write_all(&0x0800u16.to_le_bytes())?;
            self.file.write_all(&8u16.to_le_bytes())?;
            self.file.write_all(&0x0021u16.to_le_bytes())?;
            self.file.write_all(&0x0000u16.to_le_bytes())?;
            self.file.write_all(&entry.crc.to_le_bytes())?;
            self.file.write_all(&entry.compressed.to_le_bytes())?;
            self.file.write_all(&entry.uncompressed.to_le_bytes())?;
            self.file.write_all(&(entry.name.len() as u16).to_le_bytes())?;
            self.file.write_all(&0u16.to_le_bytes())?;
            self.file.write_all(&0u16.to_le_bytes())?;
            self.file.write_all(&0u16.to_le_bytes())?;
            self.file.write_all(&0u16.to_le_bytes())?;
            self.file.write_all(&0u32.to_le_bytes())?;
            self.file.write_all(&entry.offset.to_le_bytes())?;
            self.file.write_all(&entry.name)?;
        }
        let end = self.file.stream_position()?;
        if end > ZIP32_MAX {
            return Err(BtError::unsupported("zip 总大小超出 ZIP32 上限，已停止打包"));
        }
        let count = self.entries.len() as u16;
        self.file.write_all(&0x0605_4b50u32.to_le_bytes())?;
        self.file.write_all(&0u16.to_le_bytes())?;
        self.file.write_all(&0u16.to_le_bytes())?;
        self.file.write_all(&count.to_le_bytes())?;
        self.file.write_all(&count.to_le_bytes())?;
        self.file.write_all(&((end - start) as u32).to_le_bytes())?;
        self.file.write_all(&(start as u32).to_le_bytes())?;
        self.file.write_all(&0u16.to_le_bytes())?;
        self.file.sync_all()?;
        Ok(())
    }
}

fn collect_files(root: &Path, current: &Path, out: &mut Vec<(PathBuf, PathBuf)>) -> Result<(), BtError> {
    for entry in std::fs::read_dir(current)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            collect_files(root, &path, out)?;
        } else if file_type.is_file() {
            let relative = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            out.push((path, relative));
        }
    }
    Ok(())
}

fn streaming_crc32(reader: &mut File) -> Result<u32, BtError> {
    let mut crc = 0xffff_ffffu32;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        crc = crc32_update(crc, &buffer[..read]);
    }
    Ok(!crc)
}

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    crc
}

pub fn crc32(data: &[u8]) -> u32 {
    !crc32_update(0xffff_ffff, data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let mut path = std::env::temp_dir();
            let now = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or(0);
            path.push(format!(
                "bt-package-{tag}-{}-{now}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn crc32_matches_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn folder_zip_contains_relative_entries_and_round_trips() {
        let dir = TempDir::new("zip");
        let folder = dir.0.join("my_folder");
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        std::fs::write(folder.join("a.txt"), b"hello").unwrap();
        std::fs::write(folder.join("sub/b.txt"), b"world").unwrap();
        let target = dir.0.join("out.zip");
        package_folder(&folder, &target).unwrap();
        let bytes = std::fs::read(&target).unwrap();
        assert_eq!(&bytes[..4], &0x0403_4b50u32.to_le_bytes());
        assert!(bytes.windows(5).any(|window| window == b"a.txt"));
        assert!(bytes.windows(9).any(|window| window == b"sub/b.txt"));
        assert_eq!(
            &bytes[bytes.len() - 22..bytes.len() - 18],
            &0x0605_4b50u32.to_le_bytes()
        );
        let entries = read_zip_entries(&bytes);
        assert_eq!(entries.len(), 2);
        for (name, content) in entries {
            let expected = match name.as_str() {
                "a.txt" => b"hello".to_vec(),
                "sub/b.txt" => b"world".to_vec(),
                other => panic!("unexpected entry {other}"),
            };
            assert_eq!(content, expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn whole_folder_zip_sanitizes_and_dedupes_entry_names() {
        let dir = TempDir::new("zip-sanitize");
        let folder = dir.0.join("my_folder");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Photo.jpg"), b"upper").unwrap();
        std::fs::write(folder.join("a:b.txt"), b"colon").unwrap();
        std::fs::write(folder.join("photo.jpg"), b"lower").unwrap();
        let target = dir.0.join("out.zip");
        package_folder(&folder, &target).unwrap();
        let names: Vec<String> = read_zip_entries(&std::fs::read(&target).unwrap())
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, vec!["Photo.jpg", "a_b.txt", "photo (1).jpg"]);
    }

    #[test]
    fn single_file_zip_uses_basename() {
        let dir = TempDir::new("filezip");
        let source = dir.0.join("photo.jpg");
        std::fs::write(&source, b"jpeg").unwrap();
        let target = dir.0.join("out.zip");
        package_file(&source, &target).unwrap();
        let entries = read_zip_entries(&std::fs::read(&target).unwrap());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "photo.jpg");
        assert_eq!(entries[0].1, b"jpeg");
    }

    #[test]
    fn pending_store_creates_owned_text_and_zip() {
        let dir = TempDir::new("pending");
        let store = PendingPackageStore::new(dir.0.join("pending"));
        let text = store.create_text_file("你好", "note.txt").unwrap();
        assert!(text.owned);
        assert_eq!(text.display_name, "note.txt");
        assert_eq!(std::fs::read(&text.path).unwrap(), "你好".as_bytes());
        assert!(store.is_owned(&text.path));
        assert!(store.delete(&text.path));
        assert!(!text.path.exists());
        assert!(!store.delete(Path::new("/etc/passwd")));

        let source = dir.0.join("a.bin");
        std::fs::write(&source, b"data").unwrap();
        let zipped = store.create_zip_from_file(&source).unwrap();
        assert!(zipped.display_name.ends_with("a.bin.zip"));
        assert!(zipped.path.exists());
    }

    #[test]
    fn ownership_rejects_parent_and_symlink_escapes() {
        let dir = TempDir::new("pending-escape");
        let pending = dir.0.join("pending");
        std::fs::create_dir_all(&pending).unwrap();
        let store = PendingPackageStore::new(&pending);
        let inside = pending.join("payload.bin");
        std::fs::write(&inside, b"payload").unwrap();
        assert!(store.is_owned(&inside));
        assert!(store.contains(&inside));

        let missing = pending.join("missing.bin");
        assert!(!store.is_owned(&missing), "不存在的路径不允许删除");
        assert!(store.contains(&missing), "源文件守卫不要求文件存在");

        let outside = dir.0.join("victim.txt");
        std::fs::write(&outside, b"victim").unwrap();
        assert!(!store.contains(&outside));
        let escape = pending.join("..").join("victim.txt");
        assert!(!store.is_owned(&escape), "pending/../ 必须拒绝");
        assert!(!store.delete(&escape));
        assert!(outside.is_file(), "pending 外文件不得被删除");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = pending.join("outside-link");
            symlink(&outside, &link).unwrap();
            assert!(!store.is_owned(&link), "symlink 不得视为自产载荷");
            assert!(!store.delete(&link));
            assert!(link.symlink_metadata().is_ok(), "不得删除 symlink 本身");

            let dangling = dir.0.join("dangling-target");
            let dangling_link = pending.join("dangling-link");
            symlink(&dangling, &dangling_link).unwrap();
            assert!(!store.is_owned(&dangling_link), "悬挂 symlink 不得删除");
            assert!(!store.delete(&dangling_link));
            assert!(dangling_link.symlink_metadata().is_ok());
        }
    }

    #[test]
    fn missing_folder_is_reported() {
        let error = plan_folder_package(Path::new("/nonexistent/bt-pack-folder")).unwrap_err();
        assert_eq!(error.kind(), bt_core::BtErrorKind::NotFound);
    }

    fn sparse_file(path: &Path, size: u64) {
        let file = File::create(path).unwrap();
        file.set_len(size).unwrap();
    }

    #[test]
    fn zip32_size_boundaries_accept_below_and_reject_at_limit() {
        const FOUR_GIB: u64 = 4 * 1024 * 1024 * 1024;
        let dir = TempDir::new("zip32-limits");
        let below = dir.0.join("below.bin");
        let at = dir.0.join("at.bin");
        sparse_file(&below, FOUR_GIB - 1);
        sparse_file(&at, FOUR_GIB);

        let items = collect_zip_items(std::slice::from_ref(&below), &ZipMode::File).unwrap();
        assert!(check_zip32_limits(&items).is_ok(), "4 GiB 减 1 字节应允许打包");

        let items = collect_zip_items(std::slice::from_ref(&at), &ZipMode::File).unwrap();
        let error = check_zip32_limits(&items).unwrap_err();
        assert_eq!(error.kind(), bt_core::BtErrorKind::Unsupported);
        assert!(error.message().contains("4 GiB"));
    }

    #[test]
    fn file_at_4gib_is_rejected_without_artifact() {
        const FOUR_GIB: u64 = 4 * 1024 * 1024 * 1024;
        let dir = TempDir::new("zip32-file");
        let source = dir.0.join("huge.bin");
        sparse_file(&source, FOUR_GIB);
        let target = dir.0.join("out.zip");
        let error = package_file(&source, &target).unwrap_err();
        assert_eq!(error.kind(), bt_core::BtErrorKind::Unsupported);
        assert!(!target.exists(), "超限不得产出 zip 产物");
    }

    #[test]
    fn folder_cumulative_size_at_4gib_is_rejected_without_artifact() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let dir = TempDir::new("zip32-folder");
        let folder = dir.0.join("big_folder");
        std::fs::create_dir_all(&folder).unwrap();
        sparse_file(&folder.join("a.bin"), 3 * GIB);
        sparse_file(&folder.join("b.bin"), GIB);
        let target = dir.0.join("folder.zip");
        let error = package_folder(&folder, &target).unwrap_err();
        assert_eq!(error.kind(), bt_core::BtErrorKind::Unsupported);
        assert!(
            error.message().contains("累计"),
            "错误需说明累计大小：{}",
            error.message()
        );
        assert!(!target.exists(), "超限不得产出 zip 产物");
    }

    #[test]
    fn folder_precheck_reports_limit_without_artifact() {
        const FOUR_GIB: u64 = 4 * 1024 * 1024 * 1024;
        let dir = TempDir::new("zip32-precheck");
        let folder = dir.0.join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("small.txt"), b"ok").unwrap();
        assert!(check_folder_zip32(&folder).is_ok());

        sparse_file(&folder.join("big.bin"), FOUR_GIB);
        let error = check_folder_zip32(&folder).unwrap_err();
        assert_eq!(error.kind(), bt_core::BtErrorKind::Unsupported);
        assert!(error.message().contains("4 GiB"));
        assert!(!dir.0.join("folder.zip").exists(), "预检不得写产物");
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_zip_source_maps_to_permission() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("zip-permission");
        let source = dir.0.join("secret.bin");
        std::fs::write(&source, b"secret").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&source).is_ok() {
            std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o644)).unwrap();
            return;
        }
        let target = dir.0.join("out.zip");
        let error = package_file(&source, &target).unwrap_err();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(error.kind(), bt_core::BtErrorKind::Permission);
        assert!(!target.exists());
    }

    #[test]
    fn failed_zip_removes_partial_target() {
        let dir = TempDir::new("zip-cleanup");
        let source = dir.0.join("not-a-file");
        std::fs::create_dir_all(&source).unwrap();
        let target = dir.0.join("out.zip");
        assert!(write_zip(&target, std::slice::from_ref(&source), ZipMode::File).is_err());
        assert!(!target.exists(), "打包失败后不得残留半成品");
    }

    #[test]
    fn package_entries_merges_files_and_preserves_requested_names() {
        let dir = TempDir::new("entries-merge");
        let first = dir.0.join("first.bin");
        let second = dir.0.join("second.bin");
        std::fs::write(&first, b"one").unwrap();
        std::fs::write(&second, b"two").unwrap();
        let target = dir.0.join("bundle.zip");
        package_entries(
            &[
                ZipEntry {
                    source: first,
                    name: "docs/one.txt".to_string(),
                },
                ZipEntry {
                    source: second,
                    name: "two.txt".to_string(),
                },
            ],
            &target,
        )
        .unwrap();
        let bytes = std::fs::read(&target).unwrap();
        assert_eq!(&bytes[..4], &0x0403_4b50u32.to_le_bytes());
        let entries = read_zip_entries(&bytes);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, "docs/one.txt");
        assert_eq!(entries[0].1, b"one".to_vec());
        assert_eq!(entries[1].0, "two.txt");
        assert_eq!(entries[1].1, b"two".to_vec());
    }

    #[test]
    fn duplicate_entry_names_get_incrementing_suffixes() {
        let dir = TempDir::new("entries-dedup");
        let source = dir.0.join("source.bin");
        std::fs::write(&source, b"x").unwrap();
        let requested = ["a.txt", "a.txt", "a.txt", "a (1).txt", "notes", "notes", ".env", ".env"];
        let entries: Vec<ZipEntry> = requested
            .iter()
            .map(|name| ZipEntry {
                source: source.clone(),
                name: (*name).to_string(),
            })
            .collect();
        let target = dir.0.join("dedup.zip");
        package_entries(&entries, &target).unwrap();
        let names: Vec<String> = read_zip_entries(&std::fs::read(&target).unwrap())
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(
            names,
            vec![
                "a.txt",
                "a (1).txt",
                "a (2).txt",
                "a (1) (1).txt",
                "notes",
                "notes (1)",
                ".env",
                ".env (1)",
            ]
        );
    }

    #[test]
    fn duplicate_entry_names_are_case_insensitive_within_a_directory() {
        let dir = TempDir::new("entries-case-dedup");
        let first = dir.0.join("first.bin");
        let second = dir.0.join("second.bin");
        std::fs::write(&first, b"one").unwrap();
        std::fs::write(&second, b"two").unwrap();
        let target = dir.0.join("case.zip");
        package_entries(
            &[
                ZipEntry {
                    source: first.clone(),
                    name: "Photo.jpg".to_string(),
                },
                ZipEntry {
                    source: second.clone(),
                    name: "photo.jpg".to_string(),
                },
                ZipEntry {
                    source: first,
                    name: "other/photo.jpg".to_string(),
                },
                ZipEntry {
                    source: second,
                    name: "other/PHOTO.jpg".to_string(),
                },
            ],
            &target,
        )
        .unwrap();
        let names: Vec<String> = read_zip_entries(&std::fs::read(&target).unwrap())
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(
            names,
            vec!["Photo.jpg", "photo (1).jpg", "other/photo.jpg", "other/PHOTO (1).jpg"]
        );
    }

    #[test]
    fn folder_entries_use_prefix_and_relative_paths() {
        let dir = TempDir::new("entries-folder");
        let folder = dir.0.join("素材");
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        std::fs::write(folder.join("a.txt"), b"a").unwrap();
        std::fs::write(folder.join("sub/b.txt"), b"b").unwrap();
        let names = |entries: Vec<ZipEntry>| entries.into_iter().map(|entry| entry.name).collect::<Vec<String>>();
        assert_eq!(
            names(collect_folder_entries(&folder, "文档").unwrap()),
            vec!["文档/a.txt", "文档/sub/b.txt"]
        );
        assert_eq!(
            names(collect_folder_entries(&folder, "").unwrap()),
            vec!["a.txt", "sub/b.txt"]
        );
        assert_eq!(
            names(collect_folder_entries(&folder, "文档/").unwrap()),
            vec!["文档/a.txt", "文档/sub/b.txt"]
        );
        let empty = dir.0.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(collect_folder_entries(&empty, "empty").unwrap().is_empty());
    }

    #[test]
    fn entry_segments_sanitize_windows_illegal_and_control_characters() {
        assert_eq!(sanitize_entry_segment("a:b?.txt").as_deref(), Some("a_b_.txt"));
        assert_eq!(sanitize_entry_segment("a<b>c|d*e\"f").as_deref(), Some("a_b_c_d_e_f"));
        assert_eq!(
            sanitize_entry_segment("ctrl\u{7}\u{1f}name").as_deref(),
            Some("ctrl__name")
        );
        assert_eq!(sanitize_entry_segment(r"a\b").as_deref(), Some("a_b"));
        assert_eq!(sanitize_entry_segment("正常名称.txt").as_deref(), Some("正常名称.txt"));
    }

    #[test]
    fn entry_segments_neutralize_windows_reserved_names_and_trailing_separators() {
        assert_eq!(sanitize_entry_segment("CON").as_deref(), Some("CON_"));
        assert_eq!(sanitize_entry_segment("con.txt").as_deref(), Some("con_.txt"));
        assert_eq!(sanitize_entry_segment("COM1").as_deref(), Some("COM1_"));
        assert_eq!(sanitize_entry_segment("LPT9.log").as_deref(), Some("LPT9_.log"));
        assert_eq!(sanitize_entry_segment("trail.").as_deref(), Some("trail_"));
        assert_eq!(sanitize_entry_segment("trail ").as_deref(), Some("trail_"));
        assert_eq!(sanitize_entry_segment("a:b").as_deref(), Some("a_b"));
        assert_eq!(sanitize_entry_segment("CON_").as_deref(), Some("CON_"));
    }

    #[test]
    fn folder_entry_names_reject_empty_and_dot_segments() {
        assert_eq!(sanitize_entry_segment(""), None);
        assert_eq!(sanitize_entry_segment("."), None);
        assert_eq!(sanitize_entry_segment(".."), None);
        assert_eq!(folder_entry_name(Path::new("")), None);
        assert_eq!(folder_entry_name(Path::new(".")), None);
        assert_eq!(folder_entry_name(Path::new("./escape.txt")), None);
        assert_eq!(folder_entry_name(Path::new("../escape.txt")), None);
        assert_eq!(folder_entry_name(Path::new("a/b.txt")).as_deref(), Some("a/b.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn folder_zip_sanitizes_windows_illegal_and_control_characters() {
        let dir = TempDir::new("entries-sanitize");
        let folder = dir.0.join("folder");
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        std::fs::write(folder.join("a:b.txt"), b"colon").unwrap();
        std::fs::write(folder.join("a?b.txt"), b"question").unwrap();
        std::fs::write(folder.join("ctrl\u{7}name.txt"), b"control").unwrap();
        std::fs::write(folder.join("sub/x*y.txt"), b"star").unwrap();

        let entries = collect_folder_entries(&folder, "素材").unwrap();
        let names: Vec<String> = entries.iter().map(|entry| entry.name.clone()).collect();
        assert_eq!(
            names,
            vec![
                "素材/a_b.txt",
                "素材/a_b (1).txt",
                "素材/ctrl_name.txt",
                "素材/sub/x_y.txt"
            ]
        );
        let target = dir.0.join("sanitized.zip");
        package_entries(&entries, &target).unwrap();
        let written: Vec<String> = read_zip_entries(&std::fs::read(&target).unwrap())
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(written, names);
    }

    #[cfg(unix)]
    #[test]
    fn folder_entries_suffix_case_insensitive_collisions() {
        let dir = TempDir::new("entries-case");
        let folder = dir.0.join("folder");
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        std::fs::write(folder.join("Photo.jpg"), b"upper").unwrap();
        std::fs::write(folder.join("photo.jpg"), b"lower").unwrap();
        std::fs::write(folder.join("sub/Photo.jpg"), b"sub-upper").unwrap();
        std::fs::write(folder.join("sub/photo.jpg"), b"sub-lower").unwrap();
        let names: Vec<String> = collect_folder_entries(&folder, "")
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(
            names,
            vec!["Photo.jpg", "photo (1).jpg", "sub/Photo.jpg", "sub/photo (1).jpg"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn folder_entries_dedupe_after_reserved_and_trailing_cleanup() {
        let dir = TempDir::new("entries-reserved");
        let folder = dir.0.join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        for (name, content) in [
            ("COM1", "com1"),
            ("CON", "con"),
            ("CON_", "con-underscore"),
            ("a:b", "colon"),
            ("con.txt", "con-text"),
            ("trail ", "trail-space"),
            ("trail.", "trail-dot"),
        ] {
            std::fs::write(folder.join(name), content.as_bytes()).unwrap();
        }

        let names: Vec<String> = collect_folder_entries(&folder, "素材")
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(
            names,
            vec![
                "素材/COM1_",
                "素材/CON_",
                "素材/CON_ (1)",
                "素材/a_b",
                "素材/con_.txt",
                "素材/trail_",
                "素材/trail_ (1)",
            ]
        );

        let target = dir.0.join("reserved.zip");
        package_folder(&folder, &target).unwrap();
        let written: Vec<String> = read_zip_entries(&std::fs::read(&target).unwrap())
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(
            written,
            vec!["COM1_", "CON_", "CON_ (1)", "a_b", "con_.txt", "trail_", "trail_ (1)",]
        );
    }

    #[cfg(unix)]
    #[test]
    fn folder_entries_skip_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new("entries-symlink");
        let folder = dir.0.join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("real.txt"), b"real").unwrap();
        let outside = dir.0.join("outside.txt");
        std::fs::write(&outside, b"outside").unwrap();
        symlink(&outside, folder.join("outside-link")).unwrap();
        symlink(folder.join("real.txt"), folder.join("alias.txt")).unwrap();
        let entries = collect_folder_entries(&folder, "root").unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "root/real.txt");
    }

    #[test]
    fn package_entries_combines_loose_files_and_folder_entries() {
        let dir = TempDir::new("entries-mixed");
        let loose = dir.0.join("loose.txt");
        std::fs::write(&loose, b"loose").unwrap();
        let folder = dir.0.join("assets");
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        std::fs::write(folder.join("a.txt"), b"a").unwrap();
        std::fs::write(folder.join("sub/b.txt"), b"b").unwrap();
        let mut entries = vec![ZipEntry {
            source: loose,
            name: "root.txt".to_string(),
        }];
        entries.extend(collect_folder_entries(&folder, "assets").unwrap());
        let target = dir.0.join("mixed.zip");
        package_entries(&entries, &target).unwrap();
        let entries = read_zip_entries(&std::fs::read(&target).unwrap());
        let names: Vec<&str> = entries.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, vec!["root.txt", "assets/a.txt", "assets/sub/b.txt"]);
    }

    #[test]
    fn package_entries_rejects_cumulative_zip32_overflow_without_artifact() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let dir = TempDir::new("entries-zip32");
        let first = dir.0.join("first.bin");
        let second = dir.0.join("second.bin");
        sparse_file(&first, 3 * GIB);
        sparse_file(&second, GIB);
        let target = dir.0.join("overflow.zip");
        let error = package_entries(
            &[
                ZipEntry {
                    source: first,
                    name: "first.bin".to_string(),
                },
                ZipEntry {
                    source: second,
                    name: "second.bin".to_string(),
                },
            ],
            &target,
        )
        .unwrap_err();
        assert_eq!(error.kind(), bt_core::BtErrorKind::Unsupported);
        assert!(error.message().contains("累计"));
        assert!(!target.exists(), "超限不得产出 zip 产物");
    }

    #[test]
    fn package_entries_removes_partial_target_when_an_entry_cannot_be_read() {
        let dir = TempDir::new("entries-cleanup");
        let source = dir.0.join("not-a-file");
        std::fs::create_dir_all(&source).unwrap();
        let target = dir.0.join("out.zip");
        let error = package_entries(
            &[ZipEntry {
                source,
                name: "not-a-file".to_string(),
            }],
            &target,
        )
        .unwrap_err();
        assert!(
            matches!(
                error.kind(),
                bt_core::BtErrorKind::Io | bt_core::BtErrorKind::Permission
            ),
            "目录作为条目应在写入阶段失败：{error}"
        );
        assert!(!target.exists(), "打包失败后不得残留半成品");
    }

    #[test]
    fn package_entries_rejects_empty_entry_list() {
        let dir = TempDir::new("entries-empty");
        let target = dir.0.join("empty.zip");
        let error = package_entries(&[], &target).unwrap_err();
        assert_eq!(error.kind(), bt_core::BtErrorKind::InvalidArgument);
        assert!(!target.exists());
    }

    #[test]
    fn package_entries_rejects_unsafe_entry_names() {
        let dir = TempDir::new("entries-traversal");
        let source = dir.0.join("source.bin");
        std::fs::write(&source, b"x").unwrap();
        let invalid = [
            "",
            "../evil.txt",
            "/absolute.txt",
            "a/../b.txt",
            "a/./b.txt",
            "a//b.txt",
            r"a\b.txt",
            "C:/evil.txt",
            ".",
            "..",
        ];
        for (index, name) in invalid.iter().enumerate() {
            let target = dir.0.join(format!("bad-{index}.zip"));
            let error = package_entries(
                &[ZipEntry {
                    source: source.clone(),
                    name: (*name).to_string(),
                }],
                &target,
            )
            .unwrap_err();
            assert_eq!(
                error.kind(),
                bt_core::BtErrorKind::InvalidArgument,
                "应拒绝条目名 {name:?}"
            );
            assert!(!target.exists());
        }
    }

    #[test]
    fn entry_name_length_follows_u16_limit() {
        let dir = TempDir::new("entries-name-length");
        let source = dir.0.join("source.bin");
        std::fs::write(&source, b"x").unwrap();
        let max_name = "n".repeat(u16::MAX as usize);
        let target = dir.0.join("max.zip");
        package_entries(
            &[ZipEntry {
                source: source.clone(),
                name: max_name,
            }],
            &target,
        )
        .unwrap();
        let entries = read_zip_entries(&std::fs::read(&target).unwrap());
        assert_eq!(entries[0].0.len(), u16::MAX as usize);

        let too_long = "n".repeat(u16::MAX as usize + 1);
        let target = dir.0.join("too-long.zip");
        let error = package_entries(&[ZipEntry { source, name: too_long }], &target).unwrap_err();
        assert_eq!(error.kind(), bt_core::BtErrorKind::InvalidArgument);
        assert!(!target.exists());
    }

    #[test]
    fn pending_store_creates_zip_from_entries_with_bounded_archive_name() {
        let dir = TempDir::new("entries-store");
        let source = dir.0.join("source.bin");
        std::fs::write(&source, b"payload").unwrap();
        let store = PendingPackageStore::new(dir.0.join("pending"));
        let entries = [
            ZipEntry {
                source: source.clone(),
                name: "a.txt".to_string(),
            },
            ZipEntry {
                source,
                name: "a.txt".to_string(),
            },
        ];
        let packed = store.create_zip_from_entries(&entries, "../批量 结果").unwrap();
        assert_eq!(packed.display_name, "批量 结果.zip");
        assert!(packed.owned);
        assert!(packed.path.starts_with(store.directory()));
        assert!(store.is_owned(&packed.path));
        let names: Vec<String> = read_zip_entries(&std::fs::read(&packed.path).unwrap())
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, vec!["a.txt", "a (1).txt"]);

        let long = "报告".repeat(60);
        let packed = store.create_zip_from_entries(&entries, &long).unwrap();
        assert!(packed.display_name.len() <= 110, "journal 名称上限 110 字节");
        assert!(packed.display_name.ends_with(".zip"));
        assert!(store.is_owned(&packed.path));
    }

    #[test]
    fn archive_file_name_neutralizes_reserved_and_illegal_names_idempotently() {
        for (raw, expected) in [
            ("CON", "CON_.zip"),
            ("CON.zip", "CON_.zip"),
            ("con.ZIP", "con_.zip"),
            ("COM1.report", "COM1_.report.zip"),
            ("NUL.txt", "NUL_.txt.zip"),
            ("LPT1.交付", "LPT1_.交付.zip"),
            ("FOO.ZIP", "FOO.zip"),
            ("a<b>:c?.zip", "a_b__c_.zip"),
            ("../批量 结果", "批量 结果.zip"),
            ("foo.zip.zip", "foo.zip.zip"),
            ("a/b", "b.zip"),
            ("", "archive.zip"),
            (".zip", "archive.zip"),
        ] {
            let actual = archive_file_name(raw);
            assert_eq!(actual, expected, "raw={raw}");
            assert_eq!(
                paths::sanitize_file_name(&actual),
                actual,
                "raw={raw} 经真实后端二次清洗后应保持不变"
            );
            assert!(actual.to_ascii_lowercase().ends_with(".zip"), "raw={raw} -> {actual}");
        }
    }

    #[test]
    fn archive_file_name_bounds_bytes_and_keeps_zip_suffix() {
        let long = "报告".repeat(80);
        let name = archive_file_name(&long);
        assert!(name.len() <= MAX_PACKAGE_NAME_BYTES, "{}", name.len());
        assert!(name.ends_with(".zip"), "{name}");
        assert_eq!(paths::sanitize_file_name(&name), name);
        assert_ne!(name, ".zip");
    }

    #[test]
    fn collect_folder_entries_reports_missing_folder() {
        let error = collect_folder_entries(Path::new("/nonexistent/bt-entries-folder"), "").unwrap_err();
        assert_eq!(error.kind(), bt_core::BtErrorKind::NotFound);
    }

    fn read_zip_entries(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos + 30 <= bytes.len() {
            let signature = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap());
            if signature != 0x0403_4b50 {
                break;
            }
            let method = u16::from_le_bytes(bytes[pos + 8..pos + 10].try_into().unwrap());
            let compressed = u32::from_le_bytes(bytes[pos + 18..pos + 22].try_into().unwrap()) as usize;
            let name_len = u16::from_le_bytes(bytes[pos + 26..pos + 28].try_into().unwrap()) as usize;
            let extra_len = u16::from_le_bytes(bytes[pos + 28..pos + 30].try_into().unwrap()) as usize;
            let name_start = pos + 30;
            let data_start = name_start + name_len + extra_len;
            let name = String::from_utf8(bytes[name_start..name_start + name_len].to_vec()).unwrap();
            let compressed_data = &bytes[data_start..data_start + compressed];
            let content = if method == 8 {
                let mut decoder = flate2::read::DeflateDecoder::new(compressed_data);
                let mut buffer = Vec::new();
                decoder.read_to_end(&mut buffer).unwrap();
                buffer
            } else {
                compressed_data.to_vec()
            };
            out.push((name, content));
            pos = data_start + compressed;
        }
        out
    }
}
