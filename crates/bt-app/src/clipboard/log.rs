//! 共享剪贴板独立诊断日志：固定字段、大小上限与轮转，不记录原始文本。

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use bt_core::{now_rfc3339, BtError, BtErrorKind};

pub(super) const LOG_FILE_NAME: &str = "clipboard.log";
pub(super) const MAX_LOG_BYTES: u64 = 1024 * 1024;
pub(super) const LOG_GENERATIONS: usize = 3;
pub(super) const MAX_DIAGNOSTIC_READ_BYTES: u64 = MAX_LOG_BYTES * LOG_GENERATIONS as u64;

struct Writer {
    dir: PathBuf,
    file: Option<File>,
    size: u64,
    max_bytes: u64,
}

pub(crate) struct ClipboardLog {
    writer: Mutex<Writer>,
}

impl ClipboardLog {
    pub(crate) fn open(dir: &Path) -> Self {
        Self::open_with_limit(dir, MAX_LOG_BYTES)
    }

    fn open_with_limit(dir: &Path, max_bytes: u64) -> Self {
        let mut writer = Writer {
            dir: dir.to_path_buf(),
            file: None,
            size: 0,
            max_bytes: max_bytes.max(1),
        };
        writer.reopen();
        Self {
            writer: Mutex::new(writer),
        }
    }

    pub(crate) fn record(
        &self,
        role: &'static str,
        stage: &'static str,
        reason: &'static str,
        code: i64,
        duration_ms: u64,
    ) {
        let line = format!(
            "{} role={role} stage={stage} reason={reason} code={code} duration_ms={duration_ms}\n",
            now_rfc3339()
        );
        let Ok(mut writer) = self.writer.lock() else {
            return;
        };
        writer.append(&line);
    }
}

impl Writer {
    fn reopen(&mut self) {
        let path = self.dir.join(LOG_FILE_NAME);
        let existing = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(file) => {
                self.file = Some(file);
                self.size = existing;
            }
            Err(_) => {
                self.file = None;
                self.size = 0;
            }
        }
    }

    fn reopen_append(&mut self) {
        let path = self.dir.join(LOG_FILE_NAME);
        let existing = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(file) => {
                self.file = Some(file);
                self.size = existing;
            }
            Err(_) => {
                self.file = None;
            }
        }
    }

    fn append(&mut self, line: &str) {
        if self.file.is_none() {
            if fs::create_dir_all(&self.dir).is_err() {
                return;
            }
            self.reopen();
        }
        if self.file.is_none() {
            return;
        }
        if self.size > 0 && self.size + line.len() as u64 > self.max_bytes && !self.rotate() {
            self.reopen_append();
            return;
        }
        let Some(file) = self.file.as_mut() else {
            return;
        };
        if file.write_all(line.as_bytes()).is_err() {
            self.file = None;
            return;
        }
        let _ = file.flush();
        self.size += line.len() as u64;
    }

    fn rotate(&mut self) -> bool {
        if let Some(file) = self.file.as_mut() {
            let _ = file.flush();
        }
        self.file = None;
        let current = self.dir.join(LOG_FILE_NAME);
        if !current.exists() {
            return self.create_new_current();
        }
        let oldest = self.dir.join(format!("{LOG_FILE_NAME}.{}", LOG_GENERATIONS - 1));
        if oldest.exists() && fs::remove_file(&oldest).is_err() {
            return false;
        }
        for generation in (1..LOG_GENERATIONS - 1).rev() {
            let from = self.dir.join(format!("{LOG_FILE_NAME}.{generation}"));
            let to = self.dir.join(format!("{LOG_FILE_NAME}.{}", generation + 1));
            if from.exists() && fs::rename(&from, &to).is_err() {
                return false;
            }
        }
        if LOG_GENERATIONS > 1 {
            let first = self.dir.join(format!("{LOG_FILE_NAME}.1"));
            if current.exists() && fs::rename(&current, &first).is_err() {
                return false;
            }
        } else if fs::remove_file(&current).is_err() {
            return false;
        }
        self.create_new_current()
    }

    fn create_new_current(&mut self) -> bool {
        let current = self.dir.join(LOG_FILE_NAME);
        match OpenOptions::new().create_new(true).write(true).open(&current) {
            Ok(file) => {
                self.file = Some(file);
                self.size = 0;
                true
            }
            Err(_) => {
                self.file = None;
                false
            }
        }
    }
}

fn log_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for generation in (1..LOG_GENERATIONS).rev() {
        files.push(dir.join(format!("{LOG_FILE_NAME}.{generation}")));
    }
    files.push(dir.join(LOG_FILE_NAME));
    files
}

fn trim_complete_lines(mut bytes: Vec<u8>) -> String {
    let valid = match std::str::from_utf8(&bytes) {
        Ok(_) => bytes.len(),
        Err(error) => error.valid_up_to(),
    };
    bytes.truncate(valid);
    if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        if let Some(position) = bytes.iter().rposition(|byte| *byte == b'\n') {
            bytes.truncate(position + 1);
        } else {
            bytes.clear();
        }
    }
    String::from_utf8(bytes).unwrap_or_default()
}

pub(crate) fn read_text(dir: &Path) -> Result<String, BtError> {
    read_text_with_limit(dir, MAX_DIAGNOSTIC_READ_BYTES)
}

fn read_text_with_limit(dir: &Path, limit: u64) -> Result<String, BtError> {
    let mut raw = Vec::new();
    let mut remaining = limit;
    let mut truncated = false;
    for path in log_files(dir) {
        if path.is_dir() {
            continue;
        }
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let length = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        if length == 0 {
            continue;
        }
        if !raw.is_empty() && !raw.ends_with(b"\n") {
            if remaining == 0 {
                truncated = true;
                break;
            }
            raw.push(b'\n');
            remaining -= 1;
        }
        if remaining == 0 {
            truncated = true;
            break;
        }
        let mut bytes = Vec::new();
        file.take(remaining + 1)
            .read_to_end(&mut bytes)
            .map_err(BtError::from)?;
        if bytes.len() as u64 > remaining {
            truncated = true;
            bytes.truncate(remaining as usize);
        }
        remaining -= bytes.len() as u64;
        raw.extend_from_slice(&bytes);
        if truncated {
            break;
        }
    }
    if truncated {
        return Ok(trim_complete_lines(raw));
    }
    match String::from_utf8(raw) {
        Ok(text) => Ok(text),
        Err(error) => Ok(trim_complete_lines(error.into_bytes())),
    }
}

pub(crate) fn export(dir: &Path, destination: &Path) -> Result<u64, BtError> {
    let text = read_text(dir)?;
    if let Some(parent) = destination.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut file = match OpenOptions::new().create_new(true).write(true).open(destination) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(BtError::storage("导出目标已存在，拒绝覆盖"));
        }
        Err(error) => return Err(error.into()),
    };
    if let Err(error) = file.write_all(text.as_bytes()).and_then(|()| file.flush()) {
        drop(file);
        let _ = fs::remove_file(destination);
        return Err(error.into());
    }
    Ok(text.len() as u64)
}

fn code_after(message: &str, marker: &str) -> Option<i64> {
    let (_, tail) = message.split_once(marker)?;
    let digits: String = tail.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<i64>().ok()
}

pub(crate) fn error_reason(error: &BtError) -> &'static str {
    let message = error.message();
    if message.contains("复核") {
        return "verify_failed";
    }
    if message.contains("profile 拒绝") {
        if let Some(code) = code_after(message, "原因码=") {
            return match code {
                1 => "profile_path",
                2 => "profile_address",
                3 => "auth_encryption",
                4 => "profile_blocking",
                5 => "profile_handler",
                6 => "unpaired",
                7 => "pairing_query",
                _ => "profile_reject",
            };
        }
        return "profile_reject";
    }
    if message.contains("取消配对") {
        "revoked"
    } else if message.contains("认证加密") {
        "auth_encryption"
    } else if message.contains("配对") {
        "pairing"
    } else {
        match error.kind() {
            BtErrorKind::Timeout => "timeout",
            BtErrorKind::Canceled => "canceled",
            BtErrorKind::Protocol => "protocol",
            BtErrorKind::Permission => "permission",
            BtErrorKind::Busy => "busy",
            BtErrorKind::Locked => "locked",
            BtErrorKind::Storage => "storage",
            BtErrorKind::NotFound => "not_found",
            BtErrorKind::Unsupported | BtErrorKind::NotImplemented => "unsupported",
            BtErrorKind::InvalidArgument => "invalid",
            BtErrorKind::Io => "io",
            BtErrorKind::Internal => "internal",
        }
    }
}

pub(crate) fn numeric_code(error: &BtError) -> i64 {
    let message = error.message();
    for (marker, radix) in [
        ("HRESULT 0x", 16),
        ("原因码=", 10),
        ("原因码 ", 10),
        ("数值码=", 10),
        ("数值码 ", 10),
        ("OS 错误码 ", 10),
        ("错误码=", 10),
        ("错误码 ", 10),
    ] {
        if let Some((_, tail)) = message.split_once(marker) {
            let digits: String = tail
                .chars()
                .take_while(|ch| {
                    if radix == 16 {
                        ch.is_ascii_hexdigit()
                    } else {
                        ch.is_ascii_digit()
                    }
                })
                .collect();
            if !digits.is_empty() {
                if let Ok(value) = i64::from_str_radix(&digits, radix) {
                    return value;
                }
            }
        }
    }
    match error.kind() {
        BtErrorKind::Timeout => 10,
        BtErrorKind::Canceled => 11,
        BtErrorKind::Protocol => 12,
        BtErrorKind::Permission => 13,
        BtErrorKind::Busy => 14,
        BtErrorKind::Locked => 15,
        BtErrorKind::Storage => 16,
        BtErrorKind::NotFound => 17,
        BtErrorKind::Unsupported | BtErrorKind::NotImplemented => 18,
        BtErrorKind::InvalidArgument => 19,
        BtErrorKind::Io => 20,
        BtErrorKind::Internal => 21,
    }
}

pub(crate) fn duration_ms(started: std::time::Instant) -> u64 {
    started.elapsed().as_millis().min(u64::MAX as u128) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "bt-clip-log-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn rotates_bounded_generations_and_keeps_latest() {
        let dir = scratch("rotate");
        let log = ClipboardLog::open_with_limit(&dir, 256);
        for index in 0..80 {
            log.record("listener", "transfer", "ok", index, 1);
        }
        let files: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        assert!(files.len() <= LOG_GENERATIONS, "{files:?}");
        for path in &files {
            let size = fs::metadata(path).unwrap().len();
            assert!(size <= 256, "{path:?} 大小 {size}");
        }
        let text = read_text(&dir).unwrap();
        assert!(text.contains("code=79"), "应保留最新记录");
        assert!(!text.contains("code=0 "), "最旧代应被轮转淘汰：{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn records_only_fixed_fields_and_extracts_numeric_codes() {
        let dir = scratch("redact");
        let log = ClipboardLog::open(&dir);
        let error = BtError::new(
            BtErrorKind::Permission,
            "WinRT 连接失败：认证加密（HRESULT 0x80070005 AA:BB:CC:DD:EE:FF /secret/clip.txt password=secret）",
        );
        assert_eq!(error_reason(&error), "auth_encryption");
        let code = numeric_code(&error);
        assert_eq!(code, 0x8007_0005);
        log.record("initiator", "writeback", error_reason(&error), code, 42);
        let text = read_text(&dir).unwrap();
        assert!(text.contains("role=initiator"));
        assert!(text.contains("stage=writeback"));
        assert!(text.contains("reason=auth_encryption"));
        assert!(text.contains("code=2147942405"));
        for secret in ["AA:BB", "secret", "/secret", "WinRT", "password", "clip.txt"] {
            assert!(!text.contains(secret), "日志不得包含 {secret}：{text}");
        }
        let profile = BtError::permission("监听：profile 拒绝（阶段=profile_security，原因码=3，数值码=1）");
        assert_eq!(error_reason(&profile), "auth_encryption");
        assert_eq!(numeric_code(&profile), 3);
        let exported = dir.join("exported.log");
        let bytes = export(&dir, &exported).unwrap();
        assert_eq!(bytes as usize, text.len());
        assert_eq!(fs::read_to_string(&exported).unwrap(), text);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_log_read_and_export_are_bounded_and_keep_complete_utf8_lines() {
        let dir = scratch("bounded-read");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(LOG_FILE_NAME);
        let first = "2026-01-01T00:00:00Z role=listener stage=transfer reason=ok code=0 duration_ms=1 中文😀\n";
        let second = "第二行仍然完整⏳\n";
        let content = format!("{first}{second}{}", "尾部很长的一行".repeat(200_000));
        fs::write(&path, content.as_bytes()).unwrap();
        let text = read_text(&dir).unwrap();
        assert!(text.len() as u64 <= MAX_DIAGNOSTIC_READ_BYTES);
        assert!(text.ends_with('\n'), "有界截断必须保留完整行边界");
        assert!(text.is_char_boundary(text.len()));
        assert!(text.contains(first));
        assert!(!text.contains('\u{FFFD}'), "不得产生残缺 UTF-8 替换字符");
        assert!(text.lines().all(|line| !line.is_empty()));
        let destination = dir.join("bounded-export.log");
        let written = export(&dir, &destination).unwrap();
        assert!(written <= MAX_DIAGNOSTIC_READ_BYTES);
        assert_eq!(fs::metadata(&destination).unwrap().len(), written);
        let _ = fs::remove_dir_all(&dir);

        let small = scratch("bounded-utf8");
        fs::create_dir_all(&small).unwrap();
        let small_path = small.join(LOG_FILE_NAME);
        let line = "第一行-中文-😀\n";
        let cut_inside_char = line.len() + 1;
        fs::write(&small_path, format!("{line}第二行-中文-😀\n").as_bytes()).unwrap();
        let text = read_text_with_limit(&small, cut_inside_char as u64).unwrap();
        assert_eq!(text, line, "多字节字符中间截断必须回退到上一完整行");
        assert!(text.len() <= cut_inside_char);
        let inside_char_limit = line.len() - 1;
        let text = read_text_with_limit(&small, inside_char_limit as u64).unwrap();
        assert!(text.is_empty() || text.ends_with('\n'));
        assert!(std::str::from_utf8(text.as_bytes()).is_ok());
        let partial_first = read_text_with_limit(&small, 2).unwrap();
        assert!(partial_first.is_empty(), "首行多字节字符残缺时不得输出半行");
        let _ = fs::remove_dir_all(&small);
    }

    #[test]
    fn rotated_file_without_trailing_newline_never_glues_to_next_file() {
        let dir = scratch("cross-file-newline");
        fs::create_dir_all(&dir).unwrap();
        let previous = dir.join(format!("{LOG_FILE_NAME}.1"));
        let current = dir.join(LOG_FILE_NAME);
        fs::write(&previous, b"older line without newline").unwrap();
        fs::write(&current, "newer line\n").unwrap();
        let text = read_text(&dir).unwrap();
        assert_eq!(text, "older line without newline\nnewer line\n");
        assert_eq!(text.lines().count(), 2, "文件边界必须补换行，禁止末行与首行粘连");

        let previous_len = b"older line without newline".len() as u64;
        let no_room = read_text_with_limit(&dir, previous_len).unwrap();
        assert!(no_room.len() as u64 <= previous_len);
        assert!(no_room.is_empty(), "无余量补换行时不得把跨文件内容粘连或输出半行");
        let one_separator = read_text_with_limit(&dir, previous_len + 1).unwrap();
        assert_eq!(one_separator, "older line without newline\n");
        assert!(one_separator.len() as u64 <= previous_len + 1);

        let multibyte = scratch("cross-file-multibyte");
        fs::create_dir_all(&multibyte).unwrap();
        fs::write(
            multibyte.join(format!("{LOG_FILE_NAME}.1")),
            "上一文件中文😀".as_bytes(),
        )
        .unwrap();
        fs::write(multibyte.join(LOG_FILE_NAME), "下一文件⏳\n".as_bytes()).unwrap();
        let cut = "上一文件中文😀".len() as u64 + 2;
        let text = read_text_with_limit(&multibyte, cut).unwrap();
        assert_eq!(text, "上一文件中文😀\n");
        assert!(std::str::from_utf8(text.as_bytes()).is_ok());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&multibyte);
    }

    #[test]
    fn rotation_failure_preserves_existing_log_and_export_refuses_overwrite() {
        let dir = scratch("rotate-fail");
        let log = ClipboardLog::open_with_limit(&dir, 180);
        log.record("listener", "transfer", "ok", 1, 1);
        let before = fs::read_to_string(dir.join(LOG_FILE_NAME)).unwrap();
        fs::create_dir_all(
            dir.join(format!("{LOG_FILE_NAME}.{}", LOG_GENERATIONS - 1))
                .join("child"),
        )
        .unwrap();
        for index in 0..10 {
            log.record("listener", "transfer", "ok", index, 1);
        }
        let after = fs::read_to_string(dir.join(LOG_FILE_NAME)).unwrap();
        assert!(!after.is_empty(), "轮转失败不得截断现有日志");
        assert!(
            after.contains("code=1") || before.contains("code=1"),
            "既有日志内容必须保留：before={before:?} after={after:?}"
        );
        assert!(
            fs::metadata(dir.join(LOG_FILE_NAME)).unwrap().len() >= before.len() as u64,
            "轮转失败不得缩短当前日志"
        );

        let destination = dir.join("exported.log");
        fs::write(&destination, b"keep-me").unwrap();
        let error = export(&dir, &destination).unwrap_err();
        assert!(error.message().contains("拒绝覆盖"), "{}", error.message());
        assert_eq!(fs::read(&destination).unwrap(), b"keep-me");

        let target = dir.join("new-export.log");
        let written = export(&dir, &target).unwrap();
        assert_eq!(written as usize, read_text(&dir).unwrap().len());
        let second = export(&dir, &target).unwrap_err();
        assert!(second.message().contains("拒绝覆盖"), "{}", second.message());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_directory_is_separate_from_regular_logs() {
        let root = scratch("isolation");
        let paths = crate::AppPaths::under(&root);
        let log = ClipboardLog::open(&paths.clipboard_log_dir);
        log.record("service", "lifecycle", "start", 0, 0);
        assert!(paths.clipboard_log_dir.join(LOG_FILE_NAME).is_file());
        assert!(!paths.log_dir.join(LOG_FILE_NAME).exists());
        assert_ne!(paths.clipboard_log_dir, paths.log_dir);
        let _ = fs::remove_dir_all(&root);
    }
}
