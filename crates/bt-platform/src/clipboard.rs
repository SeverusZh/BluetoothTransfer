//! 剪贴板：文本、图片与文件列表；Linux 上对象需要常驻以维持选区所有权。

use std::path::{Path, PathBuf};
#[cfg(not(target_os = "linux"))]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bt_core::BtError;

/// 写入取消检查：返回 true 表示已撤权或停机，提交阶段不得继续夺权或发布。
pub type WriteCancelCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// 剪贴板单份载荷的共享上限（64 MiB）：写入准备与读取端共用。
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) const CLIPBOARD_MAX_BYTES: usize = 64 * 1024 * 1024;

/// 序号只在同一观察线程内比较。平台没有变更通知时使用内容比较。
#[cfg(windows)]
pub fn revision() -> Option<u64> {
    // 安全性：此系统调用只查询当前窗口站的剪贴板序号，不接收指针。
    let n = unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() };
    (n != 0).then_some(u64::from(n))
}

#[cfg(target_os = "linux")]
mod x11;

#[cfg(target_os = "linux")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LinuxDisplayAddress {
    pub(crate) host: String,
    pub(crate) protocol: Option<String>,
    pub(crate) display: u16,
    pub(crate) screen: u16,
}

/// 纯语法解析 X11 DISPLAY，不访问文件系统也不建立连接。
#[cfg(target_os = "linux")]
pub(crate) fn parse_linux_display(display: &str) -> Option<LinuxDisplayAddress> {
    if display.is_empty() || display.contains('\0') || display.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    if display.starts_with('/') {
        return parse_linux_display_path(display);
    }
    if let Some(rest) = display.strip_prefix("unix:") {
        if rest.starts_with('/') {
            return parse_linux_display_path(rest);
        }
        let (number, screen) = parse_linux_display_number(rest)?;
        return Some(LinuxDisplayAddress {
            host: String::new(),
            protocol: Some("unix".to_string()),
            display: number,
            screen,
        });
    }
    let (protocol, remaining) = match display.rfind('/') {
        Some(pos) => (&display[..pos], &display[pos + 1..]),
        None => ("", display),
    };
    let pos = remaining.rfind(':')?;
    let (host, rest) = (&remaining[..pos], &remaining[pos + 1..]);
    let (number, screen) = parse_linux_display_number(rest)?;
    Some(LinuxDisplayAddress {
        host: host.to_string(),
        protocol: (!protocol.is_empty()).then(|| protocol.to_string()),
        display: number,
        screen,
    })
}

#[cfg(target_os = "linux")]
fn parse_linux_display_number(rest: &str) -> Option<(u16, u16)> {
    let (display_part, screen_part) = match rest.find('.') {
        Some(pos) => (&rest[..pos], &rest[pos + 1..]),
        None => (rest, "0"),
    };
    if display_part.is_empty()
        || screen_part.is_empty()
        || !display_part.bytes().all(|byte| byte.is_ascii_digit())
        || !screen_part.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some((display_part.parse::<u16>().ok()?, screen_part.parse::<u16>().ok()?))
}

#[cfg(target_os = "linux")]
fn parse_linux_display_path(path: &str) -> Option<LinuxDisplayAddress> {
    if path.is_empty() || !path.starts_with('/') || path.ends_with('/') {
        return None;
    }
    let (host, screen) = match path.rsplit_once('.') {
        Some((prefix, suffix)) if !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()) => {
            if prefix.is_empty() || !prefix.starts_with('/') || prefix.ends_with('/') {
                return None;
            }
            (prefix, suffix.parse::<u16>().ok()?)
        }
        _ => (path, 0),
    };
    Some(LinuxDisplayAddress {
        host: host.to_string(),
        protocol: Some("unix".to_string()),
        display: 0,
        screen,
    })
}

#[cfg(target_os = "linux")]
fn linux_display_syntax_valid(display: &str) -> bool {
    parse_linux_display(display).is_some()
}

#[cfg(any(target_os = "linux", test))]
fn linux_display_supports_x11(display: Option<&std::ffi::OsStr>) -> bool {
    let Some(display) = display else {
        return false;
    };
    if display.is_empty() {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let Some(text) = display.to_str() else {
            return false;
        };
        linux_display_syntax_valid(text)
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

#[cfg(any(target_os = "linux", test))]
fn linux_clipboard_supported(
    display: Option<&std::ffi::OsStr>,
    _wayland: Option<&std::ffi::OsStr>,
) -> Result<(), BtError> {
    if linux_display_supports_x11(display) {
        Ok(())
    } else {
        let reason = if display.is_some_and(|value| !value.is_empty()) {
            "DISPLAY 非法"
        } else {
            "未检测到 DISPLAY"
        };
        Err(BtError::new(
            bt_core::BtErrorKind::Unsupported,
            format!("Linux 剪贴板当前需要 X11/XWayland（{reason}）"),
        ))
    }
}

#[cfg(target_os = "linux")]
fn ensure_linux_clipboard_supported() -> Result<(), BtError> {
    linux_clipboard_supported(
        std::env::var_os("DISPLAY").as_deref(),
        std::env::var_os("WAYLAND_DISPLAY").as_deref(),
    )
}

#[cfg(any(target_os = "linux", test))]
fn revision_for_display(
    display: Option<&std::ffi::OsStr>,
    _wayland: Option<&std::ffi::OsStr>,
    x11_revision: impl FnOnce() -> Option<u64>,
) -> Option<u64> {
    if linux_display_supports_x11(display) {
        x11_revision()
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
pub fn revision() -> Option<u64> {
    revision_for_display(
        std::env::var_os("DISPLAY").as_deref(),
        std::env::var_os("WAYLAND_DISPLAY").as_deref(),
        x11::revision,
    )
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn revision() -> Option<u64> {
    None
}

/// 图片剪贴板内容，RGBA8 逐行自上而下。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardImage {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// 剪贴板内容：文件列表、纯文本或图片。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardContent {
    Paths(Vec<PathBuf>),
    Text(String),
    Image(ClipboardImage),
}

/// 严格剪贴板快照；`Other` 表示存在其他格式或读取失败，不确定即拒写。
#[derive(Clone, Debug)]
pub enum ClipboardSnapshot {
    Empty,
    Text(String),
    Paths(Vec<PathBuf>),
    Other,
}

impl PartialEq for ClipboardSnapshot {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Empty, Self::Empty) => true,
            (Self::Text(left), Self::Text(right)) => left == right,
            (Self::Paths(left), Self::Paths(right)) => left == right,
            (Self::Other, _) | (_, Self::Other) => false,
            _ => false,
        }
    }
}

/// 剪贴板读写。
pub trait Clipboard: Send + Sync {
    fn set(&self, content: ClipboardContent) -> Result<(), BtError>;

    fn get_text(&self) -> Result<Option<String>, BtError>;

    fn get_image(&self) -> Result<Option<ClipboardImage>, BtError> {
        Err(crate::unsupported("读取剪贴板图片"))
    }

    /// 读取剪贴板中的文件列表；不支持时返回空。
    fn get_paths(&self) -> Result<Vec<PathBuf>, BtError> {
        Ok(Vec::new())
    }
}

/// 系统剪贴板。非 Linux 平台使用常驻 arboard Clipboard；Linux 使用 x11rb 选区所有者线程。
#[derive(Debug, Default)]
pub struct SystemClipboard;

#[cfg(not(target_os = "linux"))]
struct SharedClipboard {
    clipboard: Mutex<arboard::Clipboard>,
}

#[cfg(not(target_os = "linux"))]
fn shared() -> Result<&'static SharedClipboard, BtError> {
    static CLIPBOARD: OnceLock<Result<SharedClipboard, String>> = OnceLock::new();
    let entry = CLIPBOARD.get_or_init(|| {
        let clipboard = arboard::Clipboard::new().map_err(|error| format!("无法访问系统剪贴板：{error}"))?;
        Ok(SharedClipboard {
            clipboard: Mutex::new(clipboard),
        })
    });
    match entry {
        Ok(clipboard) => Ok(clipboard),
        Err(error) => Err(BtError::new(bt_core::BtErrorKind::Unsupported, error.clone())),
    }
}

#[cfg(not(target_os = "linux"))]
fn shared_clipboard() -> Result<&'static Mutex<arboard::Clipboard>, BtError> {
    Ok(&shared()?.clipboard)
}

#[cfg(target_os = "linux")]
fn linux_clipboard_lock() -> Result<std::sync::MutexGuard<'static, ()>, BtError> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().map_err(|_| BtError::internal("剪贴板锁被投毒"))
}

const OCCUPIED_RETRIES: u32 = 3;
const OCCUPIED_RETRY_DELAY: Duration = Duration::from_millis(20);

impl SystemClipboard {
    /// 写前检查在持有系统剪贴板锁后执行，写入重试只覆盖占用失败，复核在写入成功后单独执行。
    pub fn set_checked(
        &self,
        content: ClipboardContent,
        check: &dyn Fn() -> Result<(), BtError>,
    ) -> Result<(), BtError> {
        let mut prepared = self.prepare_write(content)?;
        prepared.commit(false, &|_| check())
    }

    /// 在写锁外完成慢准备，返回可在平台锁内提交的写入对象。
    pub fn prepare_write(&self, content: ClipboardContent) -> Result<PreparedClipboardWrite, BtError> {
        #[cfg(target_os = "linux")]
        ensure_linux_clipboard_supported()?;
        let content = normalize_content(content)?;
        #[cfg(windows)]
        let windows = if !matches!(content, ClipboardContent::Image(_)) {
            let payload = WindowsPayload::new(&content).map_err(|error| clipboard_error("写入", error))?;
            let owner = ClipboardOwnerWindow::create().map_err(|error| clipboard_error("写入", error))?;
            Some(WindowsPrepared { payload, owner })
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        let linux = Some(prepare_linux_selection(&content)?);
        #[cfg(windows)]
        let prepared = PreparedClipboardWrite {
            content,
            #[cfg(target_os = "linux")]
            linux,
            windows,
        };
        #[cfg(not(any(windows, target_os = "linux")))]
        let prepared = PreparedClipboardWrite { content };
        #[cfg(all(not(windows), target_os = "linux"))]
        let prepared = PreparedClipboardWrite { content, linux };
        Ok(prepared)
    }

    /// 读取严格快照；仅确认真实无任何格式时返回 `Empty`，读取失败返回 `Err`，其他格式返回 `Other`。
    pub fn snapshot(&self) -> Result<ClipboardSnapshot, BtError> {
        #[cfg(windows)]
        {
            let owner = ClipboardOwnerWindow::create().map_err(|_| clipboard_read_error("剪贴板读取失败"))?;
            let lock = open_clipboard_locked(&owner).map_err(|_| clipboard_read_error("剪贴板读取失败"))?;
            let snapshot = read_windows_snapshot()?;
            drop(lock);
            Ok(snapshot)
        }
        #[cfg(target_os = "linux")]
        {
            let _guard = linux_clipboard_lock()?;
            read_linux_snapshot_x11()
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let clipboard = shared_clipboard()?;
            let mut clipboard = clipboard.lock().map_err(|_| BtError::internal("剪贴板锁被投毒"))?;
            read_locked_snapshot(&mut clipboard)
        }
    }

    /// 与 set_checked 相同，并在写入锁内提供当前剪贴板快照供无序号基线复核。
    pub fn set_checked_with_snapshot(
        &self,
        content: ClipboardContent,
        snapshot_needed: bool,
        check: &dyn Fn(Option<&ClipboardSnapshot>) -> Result<(), BtError>,
    ) -> Result<(), BtError> {
        let mut prepared = self.prepare_write(content)?;
        prepared.commit(snapshot_needed, check)
    }

    /// 轻量能力检查：不建立连接、不读取剪贴板内容。
    pub fn capability(&self) -> Result<(), BtError> {
        clipboard_capability()
    }

    /// 单次持锁、单次连接、单次 TARGETS 查询后读取共享内容（文件优先，其次纯文本）。
    pub fn read_share_content(&self) -> Result<Option<ClipboardContent>, BtError> {
        #[cfg(target_os = "linux")]
        {
            ensure_linux_clipboard_supported()?;
            let _guard = linux_clipboard_lock()?;
            let clipboard = x11::X11Clipboard::open()?;
            let targets = clipboard.targets()?;
            let mut reader = X11SnapshotReader { clipboard: &clipboard };
            read_linux_share_content(Ok(targets), &mut reader)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let clipboard = shared_clipboard()?;
            let mut clipboard = clipboard.lock().map_err(|_| BtError::internal("剪贴板锁被投毒"))?;
            match clipboard.get().file_list() {
                Ok(paths) if !paths.is_empty() => return Ok(Some(ClipboardContent::Paths(paths))),
                Ok(_) => {}
                Err(arboard::Error::ContentNotAvailable) => {}
                Err(error) => return Err(clipboard_error("读取文件列表", error)),
            }
            match clipboard.get().text() {
                Ok(text) => Ok(Some(ClipboardContent::Text(text))),
                Err(arboard::Error::ContentNotAvailable) => Ok(None),
                Err(error) => Err(clipboard_error("读取文本", error)),
            }
        }
    }
}

pub struct PreparedClipboardWrite {
    content: ClipboardContent,
    #[cfg(target_os = "linux")]
    linux: Option<x11::PreparedSelection>,
    #[cfg(windows)]
    windows: Option<WindowsPrepared>,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LinuxFilePayload {
    pub(crate) uri_list: Vec<u8>,
    pub(crate) gnome: Vec<u8>,
}

impl PreparedClipboardWrite {
    pub fn content(&self) -> &ClipboardContent {
        &self.content
    }

    pub fn commit(
        &mut self,
        snapshot_needed: bool,
        check: &dyn Fn(Option<&ClipboardSnapshot>) -> Result<(), BtError>,
    ) -> Result<(), BtError> {
        self.commit_cancellable(snapshot_needed, check, None)
    }

    pub fn commit_cancellable(
        &mut self,
        snapshot_needed: bool,
        check: &dyn Fn(Option<&ClipboardSnapshot>) -> Result<(), BtError>,
        cancel: Option<&WriteCancelCheck>,
    ) -> Result<(), BtError> {
        let mut attempts = 0u32;
        loop {
            match self.commit_once(snapshot_needed, check, cancel) {
                Ok(()) => return Ok(()),
                Err(error)
                    if error.kind() == bt_core::BtErrorKind::Busy
                        && error.message() == "剪贴板被占用"
                        && attempts < OCCUPIED_RETRIES =>
                {
                    attempts += 1;
                    std::thread::sleep(OCCUPIED_RETRY_DELAY);
                }
                Err(error) => return Err(error),
            }
        }
    }

    #[cfg(windows)]
    fn commit_once(
        &mut self,
        snapshot_needed: bool,
        check: &dyn Fn(Option<&ClipboardSnapshot>) -> Result<(), BtError>,
        cancel: Option<&WriteCancelCheck>,
    ) -> Result<(), BtError> {
        if self.windows.is_some() {
            let content = &self.content;
            let windows = self.windows.as_mut().expect("windows prepared payload");
            let clipboard = shared_clipboard()?;
            let mut clipboard = clipboard.lock().map_err(|_| BtError::internal("剪贴板锁被投毒"))?;
            let lock = open_clipboard_locked(&windows.owner).map_err(|error| clipboard_error("写入", error))?;
            let snapshot = if snapshot_needed {
                Some(read_windows_snapshot()?)
            } else {
                None
            };
            check(snapshot.as_ref())?;
            if write_cancelled(cancel) {
                return Err(BtError::canceled("剪贴板写入已取消"));
            }
            // 安全性：持有系统剪贴板锁且所有者窗口有效。
            let emptied = unsafe { windows_sys::Win32::System::DataExchange::EmptyClipboard() };
            if emptied == 0 {
                return Err(clipboard_error("写入", windows_write_error("EmptyClipboard failed")));
            }
            // 安全性：SetClipboardData 成功时内存所有权转交系统，失败时由 WindowsPayload 释放。
            let result = unsafe {
                windows_sys::Win32::System::DataExchange::SetClipboardData(
                    windows.payload.format,
                    windows.payload.raw(),
                )
            };
            if result.is_null() {
                return Err(clipboard_error("写入", windows_write_error("SetClipboardData failed")));
            }
            windows.payload.disarm();
            drop(lock);
            return verify_platform(&mut clipboard, content).map_err(clipboard_verify_error);
        }
        self.commit_arboard(snapshot_needed, check, cancel)
    }

    #[cfg(target_os = "linux")]
    fn commit_once(
        &mut self,
        snapshot_needed: bool,
        check: &dyn Fn(Option<&ClipboardSnapshot>) -> Result<(), BtError>,
        cancel: Option<&WriteCancelCheck>,
    ) -> Result<(), BtError> {
        commit_linux_selection(&mut self.linux, snapshot_needed, check, cancel)
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    fn commit_once(
        &mut self,
        snapshot_needed: bool,
        check: &dyn Fn(Option<&ClipboardSnapshot>) -> Result<(), BtError>,
        cancel: Option<&WriteCancelCheck>,
    ) -> Result<(), BtError> {
        self.commit_arboard(snapshot_needed, check, cancel)
    }

    #[cfg(not(target_os = "linux"))]
    fn commit_arboard(
        &mut self,
        snapshot_needed: bool,
        check: &dyn Fn(Option<&ClipboardSnapshot>) -> Result<(), BtError>,
        cancel: Option<&WriteCancelCheck>,
    ) -> Result<(), BtError> {
        let clipboard = shared_clipboard()?;
        let mut clipboard = clipboard.lock().map_err(|_| BtError::internal("剪贴板锁被投毒"))?;
        let snapshot = if snapshot_needed {
            Some(read_locked_snapshot(&mut clipboard)?)
        } else {
            None
        };
        check(snapshot.as_ref())?;
        if write_cancelled(cancel) {
            return Err(BtError::canceled("剪贴板写入已取消"));
        }
        set_platform(&mut clipboard, &self.content).map_err(|error| clipboard_error("写入", error))?;
        verify_platform(&mut clipboard, &self.content).map_err(clipboard_verify_error)
    }
}

fn write_cancelled(cancel: Option<&WriteCancelCheck>) -> bool {
    cancel.is_some_and(|check| check())
}

#[cfg(not(target_os = "linux"))]
fn read_locked_snapshot(clipboard: &mut arboard::Clipboard) -> Result<ClipboardSnapshot, BtError> {
    use arboard::Error::ContentNotAvailable;
    match clipboard.get().file_list() {
        Ok(paths) if !paths.is_empty() => return Ok(ClipboardSnapshot::Paths(paths)),
        Ok(_) => return Ok(ClipboardSnapshot::Other),
        Err(ContentNotAvailable) => {}
        Err(error) => return Err(clipboard_error("读取", error)),
    }
    match clipboard.get().text() {
        Ok(text) => return Ok(ClipboardSnapshot::Text(text)),
        Err(ContentNotAvailable) => {}
        Err(error) => return Err(clipboard_error("读取", error)),
    }
    match clipboard.get().image() {
        Ok(_) => return Ok(ClipboardSnapshot::Other),
        Err(ContentNotAvailable) => {}
        Err(error) => return Err(clipboard_error("读取", error)),
    }
    match clipboard.get().html() {
        Ok(_) => return Ok(ClipboardSnapshot::Other),
        Err(ContentNotAvailable) => {}
        Err(error) => return Err(clipboard_error("读取", error)),
    }
    Ok(ClipboardSnapshot::Empty)
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinuxTargetPlan {
    Files,
    PlainText,
    Other,
    Empty,
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn classify_clipboard_targets(targets: &[String]) -> LinuxTargetPlan {
    let mut has_files = false;
    let mut has_text = false;
    let mut has_other = false;
    for target in targets {
        if is_x11_meta_target(target) {
            continue;
        }
        if is_file_target(target) {
            has_files = true;
        } else if is_plain_text_target(target) {
            has_text = true;
        } else {
            has_other = true;
        }
    }
    if has_files {
        LinuxTargetPlan::Files
    } else if has_text {
        LinuxTargetPlan::PlainText
    } else if has_other {
        LinuxTargetPlan::Other
    } else {
        LinuxTargetPlan::Empty
    }
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn is_x11_meta_target(target: &str) -> bool {
    matches!(
        target,
        "TARGETS"
            | "TIMESTAMP"
            | "MULTIPLE"
            | "DELETE"
            | "INSERT_PROPERTY"
            | "INSERT_SELECTION"
            | "SAVE_TARGETS"
            | "ATOM_PAIR"
            | "x-kde-passwordManagerHint"
    )
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn is_file_target(target: &str) -> bool {
    matches!(target, "text/uri-list" | "x-special/gnome-copied-files")
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn is_plain_text_target(target: &str) -> bool {
    matches!(
        target,
        "UTF8_STRING"
            | "STRING"
            | "TEXT"
            | "COMPOUND_TEXT"
            | "text/plain"
            | "text/plain;charset=utf-8"
            | "text/plain;charset=UTF-8"
    )
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
trait SnapshotReader {
    fn read_files(&mut self, targets: &[String]) -> Result<Vec<PathBuf>, BtError>;
    fn read_text(&mut self, targets: &[String]) -> Result<String, BtError>;
}

#[cfg(target_os = "linux")]
struct X11SnapshotReader<'a> {
    clipboard: &'a x11::X11Clipboard,
}

#[cfg(target_os = "linux")]
impl SnapshotReader for X11SnapshotReader<'_> {
    fn read_files(&mut self, targets: &[String]) -> Result<Vec<PathBuf>, BtError> {
        self.clipboard.read_files(targets)
    }

    fn read_text(&mut self, targets: &[String]) -> Result<String, BtError> {
        self.clipboard.read_text(targets)
    }
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn read_linux_snapshot<R: SnapshotReader>(
    targets: Result<Vec<String>, BtError>,
    reader: &mut R,
) -> Result<ClipboardSnapshot, BtError> {
    let targets = targets?;
    match classify_clipboard_targets(&targets) {
        LinuxTargetPlan::Files => {
            let paths = reader.read_files(&targets)?;
            if paths.is_empty() {
                Err(clipboard_read_error("剪贴板文件列表为空"))
            } else {
                Ok(ClipboardSnapshot::Paths(paths))
            }
        }
        LinuxTargetPlan::PlainText => Ok(ClipboardSnapshot::Text(reader.read_text(&targets)?)),
        LinuxTargetPlan::Other => Ok(ClipboardSnapshot::Other),
        LinuxTargetPlan::Empty => Ok(ClipboardSnapshot::Empty),
    }
}

#[cfg(any(target_os = "linux", test))]
fn read_linux_share_content<R: SnapshotReader>(
    targets: Result<Vec<String>, BtError>,
    reader: &mut R,
) -> Result<Option<ClipboardContent>, BtError> {
    let targets = targets?;
    match classify_clipboard_targets(&targets) {
        LinuxTargetPlan::Files => {
            let paths = reader.read_files(&targets)?;
            if paths.is_empty() {
                Err(clipboard_read_error("剪贴板文件列表为空"))
            } else {
                Ok(Some(ClipboardContent::Paths(paths)))
            }
        }
        LinuxTargetPlan::PlainText => Ok(Some(ClipboardContent::Text(reader.read_text(&targets)?))),
        LinuxTargetPlan::Other | LinuxTargetPlan::Empty => Ok(None),
    }
}

#[cfg(target_os = "linux")]
fn read_linux_snapshot_x11() -> Result<ClipboardSnapshot, BtError> {
    ensure_linux_clipboard_supported()?;
    let clipboard = x11::X11Clipboard::open()?;
    let targets = clipboard.targets()?;
    let mut reader = X11SnapshotReader { clipboard: &clipboard };
    read_linux_snapshot(Ok(targets), &mut reader)
}

#[cfg(any(target_os = "linux", test))]
fn validate_linux_payload_len(len: usize) -> Result<(), BtError> {
    if len > CLIPBOARD_MAX_BYTES {
        Err(BtError::invalid("剪贴板内容超过 64MB 上限"))
    } else {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn prepare_linux_selection(content: &ClipboardContent) -> Result<x11::PreparedSelection, BtError> {
    let mut targets: Vec<(String, Arc<[u8]>)> = Vec::new();
    match content {
        ClipboardContent::Text(text) => {
            validate_linux_payload_len(text.len())?;
            let bytes: Arc<[u8]> = Arc::from(text.as_bytes());
            targets.push(("UTF8_STRING".to_string(), bytes.clone()));
            targets.push(("text/plain;charset=utf-8".to_string(), bytes.clone()));
            targets.push(("text/plain".to_string(), bytes.clone()));
            targets.push(("TEXT".to_string(), bytes.clone()));
            if text.is_ascii() {
                targets.push(("STRING".to_string(), bytes));
            }
        }
        ClipboardContent::Paths(paths) => {
            let payload = encode_linux_file_payload(paths)?;
            validate_linux_payload_len(payload.uri_list.len())?;
            validate_linux_payload_len(payload.gnome.len())?;
            targets.push(("text/uri-list".to_string(), Arc::from(payload.uri_list)));
            targets.push(("x-special/gnome-copied-files".to_string(), Arc::from(payload.gnome)));
        }
        ClipboardContent::Image(image) => {
            let png = encode_png_image(image)?;
            validate_linux_payload_len(png.len())?;
            targets.push(("image/png".to_string(), Arc::from(png)));
        }
    }
    x11::PreparedSelection::prepare(targets)
}

#[cfg(target_os = "linux")]
fn commit_linux_selection(
    prepared: &mut Option<x11::PreparedSelection>,
    snapshot_needed: bool,
    check: &dyn Fn(Option<&ClipboardSnapshot>) -> Result<(), BtError>,
    cancel: Option<&WriteCancelCheck>,
) -> Result<(), BtError> {
    let _guard = linux_clipboard_lock()?;
    let snapshot = if snapshot_needed {
        match read_linux_snapshot_x11() {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                if let Some(prepared) = prepared.take() {
                    prepared.discard();
                }
                return Err(error);
            }
        }
    } else {
        None
    };
    if write_cancelled(cancel) {
        if let Some(prepared) = prepared.take() {
            prepared.discard();
        }
        return Err(BtError::canceled("剪贴板写入已取消"));
    }
    if let Err(error) = check(snapshot.as_ref()) {
        if let Some(prepared) = prepared.take() {
            prepared.discard();
        }
        return Err(error);
    }
    if write_cancelled(cancel) {
        if let Some(prepared) = prepared.take() {
            prepared.discard();
        }
        return Err(BtError::canceled("剪贴板写入已取消"));
    }
    let Some(session) = prepared.take() else {
        return Err(BtError::internal("剪贴板写入准备状态无效"));
    };
    let token = cancel.map(x11::CancelToken::from_check).unwrap_or_default();
    session.commit(&token, x11::X11_COMMIT_TIMEOUT)
}

#[cfg(any(target_os = "linux", test))]
fn encode_png_image(image: &ClipboardImage) -> Result<Vec<u8>, BtError> {
    if image.width == 0 || image.height == 0 || image.rgba.len() != image.width * image.height * 4 {
        return Err(BtError::invalid("图片尺寸与像素数据不一致"));
    }
    use image::ImageEncoder;
    let width = u32::try_from(image.width).map_err(|_| BtError::invalid("图片尺寸超出支持范围"))?;
    let height = u32::try_from(image.height).map_err(|_| BtError::invalid("图片尺寸超出支持范围"))?;
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(&image.rgba, width, height, image::ExtendedColorType::Rgba8)
        .map_err(|error| BtError::new(bt_core::BtErrorKind::Io, format!("图片编码失败：{error}")))?;
    Ok(bytes)
}

#[cfg(any(target_os = "linux", test))]
fn decode_png_image(bytes: &[u8]) -> Result<ClipboardImage, BtError> {
    let image = image::load_from_memory(bytes)
        .map_err(|error| BtError::new(bt_core::BtErrorKind::Io, format!("剪贴板图片解码失败：{error}")))?;
    let rgba = image.to_rgba8();
    let width = rgba.width() as usize;
    let height = rgba.height() as usize;
    if width == 0 || height == 0 || rgba.len() != width * height * 4 {
        return Err(BtError::new(bt_core::BtErrorKind::Io, "剪贴板图片尺寸非法"));
    }
    Ok(ClipboardImage {
        width,
        height,
        rgba: rgba.into_raw(),
    })
}

#[allow(dead_code)]
fn check_before_publish<T>(
    snapshot: Option<&ClipboardSnapshot>,
    check: &dyn Fn(Option<&ClipboardSnapshot>) -> Result<(), BtError>,
    prepared: &mut T,
    discard: impl FnOnce(&mut T),
    publish: impl FnOnce(&mut T) -> Result<(), BtError>,
) -> Result<(), BtError> {
    if let Err(error) = check(snapshot) {
        discard(prepared);
        return Err(error);
    }
    publish(prepared)
}

#[cfg(any(target_os = "linux", test))]
fn encode_linux_file_payload(paths: &[PathBuf]) -> Result<LinuxFilePayload, BtError> {
    let mut uris = Vec::with_capacity(paths.len());
    for path in paths {
        uris.push(file_uri(path)?);
    }
    let mut uri_list = uris.join("\r\n").into_bytes();
    if !uris.is_empty() {
        uri_list.extend_from_slice(b"\r\n");
    }
    let mut gnome = String::from("copy\n");
    for uri in &uris {
        gnome.push_str(uri);
        gnome.push('\n');
    }
    Ok(LinuxFilePayload {
        uri_list,
        gnome: gnome.into_bytes(),
    })
}

#[cfg(any(target_os = "linux", test))]
fn file_uri(path: &Path) -> Result<String, BtError> {
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        if !bytes.starts_with(b"/") {
            return Err(BtError::invalid("待复制文件路径不是绝对路径"));
        }
        bytes.to_vec()
    };
    #[cfg(not(unix))]
    let bytes = path.to_string_lossy().as_bytes().to_vec();
    let mut encoded = String::from("file://");
    for byte in bytes {
        let unsafe_byte = byte <= 0x1f
            || byte >= 0x80
            || byte == 0x7f
            || matches!(
                byte,
                b'#' | b';'
                    | b'?'
                    | b'['
                    | b']'
                    | b' '
                    | b'"'
                    | b'%'
                    | b'<'
                    | b'>'
                    | b'\\'
                    | b'^'
                    | b'`'
                    | b'{'
                    | b'|'
                    | b'}'
            );
        if unsafe_byte {
            encoded.push_str(&format!("%{byte:02X}"));
        } else {
            encoded.push(char::from(byte));
        }
    }
    Ok(encoded)
}

fn clipboard_read_error(message: &'static str) -> BtError {
    BtError::new(bt_core::BtErrorKind::Io, message)
}

fn validate_content(content: &ClipboardContent) -> Result<(), BtError> {
    match content {
        ClipboardContent::Text(text) if text.contains('\0') => Err(BtError::invalid("文本包含 NUL 字符")),
        ClipboardContent::Paths(paths) if paths.is_empty() => Err(BtError::invalid("待复制文件列表为空")),
        ClipboardContent::Paths(paths) if paths.iter().any(|path| path_contains_nul(path)) => {
            Err(BtError::invalid("文件路径包含 NUL 字符"))
        }
        ClipboardContent::Image(image)
            if image.width == 0 || image.height == 0 || image.rgba.len() != image.width * image.height * 4 =>
        {
            Err(BtError::invalid("图片尺寸与像素数据不一致"))
        }
        _ => Ok(()),
    }
}

fn path_contains_nul(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().contains(&0)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str().encode_wide().any(|unit| unit == 0)
    }
    #[cfg(not(any(unix, windows)))]
    {
        path.to_string_lossy().contains('\0')
    }
}

fn normalize_content(content: ClipboardContent) -> Result<ClipboardContent, BtError> {
    validate_content(&content)?;
    match content {
        ClipboardContent::Paths(paths) => {
            let mut normalized = Vec::with_capacity(paths.len());
            for path in paths {
                let canonical =
                    std::fs::canonicalize(&path).map_err(|_| BtError::invalid("待复制文件不存在或不可访问"))?;
                #[cfg(windows)]
                let canonical = strip_windows_verbatim_prefix(canonical);
                normalized.push(canonical);
            }
            Ok(ClipboardContent::Paths(normalized))
        }
        other => Ok(other),
    }
}

#[cfg(windows)]
fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[1] == b':' {
            return PathBuf::from(rest);
        }
    }
    path
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn is_clipboard_occupied(error: &arboard::Error) -> bool {
    match error {
        arboard::Error::ClipboardOccupied => true,
        arboard::Error::Unknown { description } => {
            let lower = description.to_ascii_lowercase();
            lower.contains("access is denied")
                || lower.contains("access denied")
                || lower.contains("os error 5")
                || description.contains("拒绝访问")
                || description.contains("错误 5")
        }
        _ => false,
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn clipboard_error(action: &str, error: arboard::Error) -> BtError {
    if is_clipboard_occupied(&error) {
        BtError::busy("剪贴板被占用")
    } else {
        BtError::new(bt_core::BtErrorKind::Io, format!("剪贴板{action}失败：{error}"))
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn clipboard_verify_error(error: arboard::Error) -> BtError {
    if is_clipboard_occupied(&error) {
        BtError::busy("剪贴板占用复核失败")
    } else {
        BtError::new(bt_core::BtErrorKind::Io, format!("剪贴板复核失败：{error}"))
    }
    .with_maybe_applied()
}

#[cfg(not(target_os = "linux"))]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn write_with_retry<W, V>(
    content: &ClipboardContent,
    check: &dyn Fn() -> Result<(), BtError>,
    mut write: W,
    mut verify: V,
) -> Result<(), BtError>
where
    W: FnMut(&ClipboardContent) -> Result<(), arboard::Error>,
    V: FnMut(&ClipboardContent) -> Result<(), arboard::Error>,
{
    let mut attempts = 0u32;
    loop {
        check()?;
        match write(content) {
            Ok(()) => break,
            Err(error) if is_clipboard_occupied(&error) && attempts < OCCUPIED_RETRIES => {
                attempts += 1;
                std::thread::sleep(OCCUPIED_RETRY_DELAY);
            }
            Err(error) => return Err(clipboard_error("写入", error)),
        }
    }
    verify(content).map_err(clipboard_verify_error)
}

#[cfg(not(target_os = "linux"))]
fn set_platform(clipboard: &mut arboard::Clipboard, content: &ClipboardContent) -> Result<(), arboard::Error> {
    match content {
        ClipboardContent::Text(text) => clipboard.set().text(text.clone()),
        ClipboardContent::Paths(_) => {
            // 文件列表在准备阶段已规范化并预编码，提交阶段由平台专用写入路径处理，禁止 arboard 二次 canonicalize。
            Err(arboard::Error::Unknown {
                description: "文件列表需通过预编码载荷写入".to_string(),
            })
        }
        ClipboardContent::Image(image) => {
            if image.width == 0 || image.height == 0 || image.rgba.len() != image.width * image.height * 4 {
                return Err(arboard::Error::Unknown {
                    description: "图片尺寸与像素数据不一致".to_string(),
                });
            }
            let data = arboard::ImageData {
                width: image.width,
                height: image.height,
                bytes: std::borrow::Cow::Owned(image.rgba.clone()),
            };
            clipboard.set().image(data)
        }
    }
}

#[cfg(windows)]
fn verify_platform(clipboard: &mut arboard::Clipboard, content: &ClipboardContent) -> Result<(), arboard::Error> {
    match content {
        ClipboardContent::Text(text) => {
            let current = clipboard.get().text()?;
            if current != *text {
                return Err(arboard::Error::Unknown {
                    description: "写入后复核文本不一致".to_string(),
                });
            }
            Ok(())
        }
        ClipboardContent::Paths(paths) => {
            let current = clipboard.get().file_list()?;
            if current != *paths {
                return Err(arboard::Error::Unknown {
                    description: "写入后复核文件列表不一致".to_string(),
                });
            }
            Ok(())
        }
        ClipboardContent::Image(_) => Ok(()),
    }
}

#[cfg(any(windows, test))]
fn windows_text_payload(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(|unit| unit.to_le_bytes())
        .collect()
}

#[cfg(any(windows, test))]
fn windows_paths_payload(paths: &[PathBuf]) -> Vec<u8> {
    let mut list: Vec<u16> = Vec::new();
    for path in paths {
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            list.extend(path.as_os_str().encode_wide());
        }
        #[cfg(not(windows))]
        {
            list.extend(path.to_string_lossy().encode_utf16());
        }
        list.push(0);
    }
    list.push(0);
    const DROPFILES_SIZE: usize = 20;
    let mut bytes = vec![0u8; DROPFILES_SIZE + list.len() * 2];
    bytes[0..4].copy_from_slice(&(DROPFILES_SIZE as u32).to_le_bytes());
    bytes[12..16].copy_from_slice(&0i32.to_le_bytes());
    bytes[16..20].copy_from_slice(&1i32.to_le_bytes());
    for (index, unit) in list.iter().enumerate() {
        let start = DROPFILES_SIZE + index * 2;
        bytes[start..start + 2].copy_from_slice(&unit.to_le_bytes());
    }
    bytes
}

#[cfg(windows)]
struct ClipboardLock;

#[cfg(windows)]
impl Drop for ClipboardLock {
    fn drop(&mut self) {
        // 安全性：锁句柄由本结构体持有期间唯一，Drop 负责配对释放。
        unsafe {
            windows_sys::Win32::System::DataExchange::CloseClipboard();
        }
    }
}

#[cfg(windows)]
struct ClipboardOwnerWindow {
    hwnd: windows_sys::Win32::Foundation::HWND,
}

#[cfg(windows)]
impl ClipboardOwnerWindow {
    fn create() -> Result<Self, arboard::Error> {
        use windows_sys::Win32::Foundation::GetLastError;
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, RegisterClassExW, HWND_MESSAGE, WNDCLASSEXW,
        };
        const CLASS_NAME: &str = "BtClipboardOwner";
        static REGISTERED: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
        let registered = REGISTERED.get_or_init(|| {
            let class_name: Vec<u16> = CLASS_NAME.encode_utf16().chain(std::iter::once(0)).collect();
            // 安全性：hInstance 只在注册窗口类时传入且不借出进程外指针。
            let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
            let class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(DefWindowProcW),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: std::ptr::null_mut(),
            };
            // 安全性：class 与其类名字符串在调用期间有效，系统复制窗口类信息。
            let atom = unsafe { RegisterClassExW(&class) };
            if atom == 0 {
                // 安全性：紧邻失败的 RegisterClassExW 查询线程最后错误。
                let code = unsafe { GetLastError() };
                if code != windows_sys::Win32::Foundation::ERROR_CLASS_ALREADY_EXISTS {
                    return Err(format!(
                        "RegisterClassExW failed: {}",
                        std::io::Error::from_raw_os_error(code as i32)
                    ));
                }
            }
            Ok(())
        });
        if let Err(description) = registered {
            return Err(arboard::Error::Unknown {
                description: description.clone(),
            });
        }
        let class_name: Vec<u16> = CLASS_NAME.encode_utf16().chain(std::iter::once(0)).collect();
        // 安全性：类名与模块句柄有效，HWND_MESSAGE 创建消息专用隐藏窗口，无借出指针。
        let hwnd = unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                class_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err(windows_write_error("CreateWindowExW failed"));
        }
        Ok(Self { hwnd })
    }
}

#[cfg(windows)]
impl Drop for ClipboardOwnerWindow {
    fn drop(&mut self) {
        // 安全性：窗口句柄由本结构体唯一持有，销毁后不再使用。
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(self.hwnd);
        }
    }
}

#[cfg(windows)]
fn open_clipboard_locked(owner: &ClipboardOwnerWindow) -> Result<ClipboardLock, arboard::Error> {
    // 安全性：owner 提供有效剪贴板所有者窗口句柄，不借出指针。
    let opened = unsafe { windows_sys::Win32::System::DataExchange::OpenClipboard(owner.hwnd) };
    if opened == 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(5) || error.raw_os_error() == Some(0) {
            return Err(arboard::Error::ClipboardOccupied);
        }
        return Err(windows_write_error("OpenClipboard failed"));
    }
    Ok(ClipboardLock)
}

#[cfg(windows)]
fn windows_write_error(context: &str) -> arboard::Error {
    arboard::Error::Unknown {
        description: format!("{context}: {}", std::io::Error::last_os_error()),
    }
}

#[cfg(windows)]
fn global_from_bytes(bytes: &[u8]) -> Result<windows_sys::Win32::Foundation::HGLOBAL, arboard::Error> {
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GHND};
    if bytes.is_empty() {
        return Err(arboard::Error::Unknown {
            description: "待写入剪贴板数据为空".to_string(),
        });
    }
    // 安全性：GlobalAlloc 返回新内存块，GlobalLock 在释放前取得可写指针。
    unsafe {
        let handle = GlobalAlloc(GHND, bytes.len());
        if handle.is_null() {
            return Err(windows_write_error("GlobalAlloc failed"));
        }
        let target = GlobalLock(handle) as *mut u8;
        if target.is_null() {
            windows_sys::Win32::Foundation::GlobalFree(handle);
            return Err(windows_write_error("GlobalLock failed"));
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), target, bytes.len());
        let _ = GlobalUnlock(handle);
        Ok(handle)
    }
}

#[cfg(windows)]
struct WindowsPrepared {
    payload: WindowsPayload,
    owner: ClipboardOwnerWindow,
}

#[cfg(windows)]
struct WindowsPayload {
    format: u32,
    handle: Option<windows_sys::Win32::Foundation::HGLOBAL>,
}

#[cfg(windows)]
impl WindowsPayload {
    fn new(content: &ClipboardContent) -> Result<Self, arboard::Error> {
        use windows_sys::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT};
        let (format, bytes) = match content {
            ClipboardContent::Text(text) => (u32::from(CF_UNICODETEXT), windows_text_payload(text)),
            ClipboardContent::Paths(paths) => (u32::from(CF_HDROP), windows_paths_payload(paths)),
            ClipboardContent::Image(_) => {
                return Err(arboard::Error::Unknown {
                    description: "图片写入走 arboard 路径".to_string(),
                });
            }
        };
        let handle = global_from_bytes(&bytes)?;
        Ok(Self {
            format,
            handle: Some(handle),
        })
    }

    fn raw(&self) -> windows_sys::Win32::Foundation::HGLOBAL {
        self.handle.unwrap_or(std::ptr::null_mut())
    }

    fn disarm(&mut self) {
        self.handle = None;
    }
}

#[cfg(windows)]
impl Drop for WindowsPayload {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            // 安全性：仅释放尚未移交系统所有权的独立 HGLOBAL。
            unsafe {
                windows_sys::Win32::Foundation::GlobalFree(handle);
            }
        }
    }
}

#[cfg(windows)]
fn read_windows_snapshot() -> Result<ClipboardSnapshot, BtError> {
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError};
    use windows_sys::Win32::System::DataExchange::{
        CountClipboardFormats, GetClipboardData, IsClipboardFormatAvailable,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows_sys::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT};
    // 安全性：SetLastError 仅设置当前线程错误码；CountClipboardFormats 不接收指针。
    unsafe {
        SetLastError(0);
    }
    let format_count = unsafe { CountClipboardFormats() };
    let last_error = unsafe { GetLastError() };
    let has_formats =
        classify_windows_format_count(format_count, last_error).map_err(|_| clipboard_read_error("剪贴板读取失败"))?;
    if !has_formats {
        return Ok(ClipboardSnapshot::Empty);
    }
    if unsafe { IsClipboardFormatAvailable(u32::from(CF_HDROP)) } != 0 {
        let handle = unsafe { GetClipboardData(u32::from(CF_HDROP)) };
        if handle.is_null() {
            return Err(clipboard_read_error("剪贴板读取失败"));
        }
        let pointer = unsafe { GlobalLock(handle) } as *const u8;
        if pointer.is_null() {
            return Err(clipboard_read_error("剪贴板读取失败"));
        }
        let size = unsafe { GlobalSize(handle) };
        // 安全性：GlobalLock 保证指针在 GlobalUnlock 前指向 size 字节的只读剪贴板数据。
        let bytes = if size == 0 {
            &[][..]
        } else {
            unsafe { std::slice::from_raw_parts(pointer, size) }
        };
        let parsed = parse_windows_dropfiles_result(bytes);
        // 安全性：与 GlobalLock 配对解锁；系统保留句柄所有权，不调用 GlobalFree。
        unsafe {
            GlobalUnlock(handle);
        }
        return Ok(windows_snapshot_from_parts(format_count, Some(parsed), None));
    }
    if unsafe { IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT)) } != 0 {
        let handle = unsafe { GetClipboardData(u32::from(CF_UNICODETEXT)) };
        if handle.is_null() {
            return Err(clipboard_read_error("剪贴板读取失败"));
        }
        let pointer = unsafe { GlobalLock(handle) } as *const u8;
        if pointer.is_null() {
            return Err(clipboard_read_error("剪贴板读取失败"));
        }
        let size = unsafe { GlobalSize(handle) } as usize;
        // 安全性：GlobalLock 保证 size 字节可读缓冲；读取后立即解锁。
        let bytes = if size == 0 {
            &[][..]
        } else {
            unsafe { std::slice::from_raw_parts(pointer, size) }
        };
        let parsed = parse_windows_text_bytes(bytes);
        // 安全性：与 GlobalLock 配对解锁；系统保留句柄所有权。
        unsafe {
            GlobalUnlock(handle);
        }
        return Ok(windows_snapshot_from_parts(format_count, None, Some(parsed)));
    }
    Ok(windows_snapshot_from_parts(format_count, None, None))
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn classify_windows_format_count(format_count: i32, last_error: u32) -> Result<bool, ()> {
    if format_count == 0 {
        if last_error == 0 {
            Ok(false)
        } else {
            Err(())
        }
    } else if format_count > 0 {
        Ok(true)
    } else {
        Err(())
    }
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn windows_snapshot_from_parts(
    format_count: i32,
    dropfiles: Option<Result<Vec<PathBuf>, ()>>,
    text: Option<Result<String, ()>>,
) -> ClipboardSnapshot {
    if format_count == 0 {
        return ClipboardSnapshot::Empty;
    }
    if let Some(result) = dropfiles {
        return match result {
            Ok(paths) => ClipboardSnapshot::Paths(paths),
            Err(()) => ClipboardSnapshot::Other,
        };
    }
    if let Some(result) = text {
        return match result {
            Ok(text) => ClipboardSnapshot::Text(text),
            Err(()) => ClipboardSnapshot::Other,
        };
    }
    ClipboardSnapshot::Other
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn parse_windows_dropfiles_result(bytes: &[u8]) -> Result<Vec<PathBuf>, ()> {
    if bytes.len() < 20 {
        return Err(());
    }
    let offset = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let wide = i32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    if wide == 0 || offset < 20 || offset > bytes.len() {
        return Err(());
    }
    let data = &bytes[offset..];
    if !data.len().is_multiple_of(2) {
        return Err(());
    }
    let units: Vec<u16> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| u16::from_le_bytes(*chunk))
        .collect();
    let mut paths = Vec::new();
    let mut current = Vec::new();
    let mut terminated = false;
    let mut index = 0usize;
    while index < units.len() {
        let unit = units[index];
        if unit == 0 {
            if current.is_empty() {
                if paths.is_empty() || units[index..].iter().any(|unit| *unit != 0) {
                    return Err(());
                }
                terminated = true;
                break;
            }
            paths.push(wide_units_to_path(&current)?);
            current.clear();
        } else {
            current.push(unit);
        }
        index += 1;
    }
    if !terminated || !current.is_empty() {
        return Err(());
    }
    Ok(paths)
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn wide_units_to_path(units: &[u16]) -> Result<PathBuf, ()> {
    if units.is_empty() {
        return Err(());
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        Ok(PathBuf::from(std::ffi::OsString::from_wide(units)))
    }
    #[cfg(not(windows))]
    {
        String::from_utf16(units).map(PathBuf::from).map_err(|_| ())
    }
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn parse_windows_text_bytes(bytes: &[u8]) -> Result<String, ()> {
    if bytes.len() < 2 || !bytes.len().is_multiple_of(2) {
        return Err(());
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| u16::from_le_bytes(*chunk))
        .collect();
    let length = units.iter().position(|unit| *unit == 0).ok_or(())?;
    String::from_utf16(&units[..length]).map_err(|_| ())
}

#[cfg(not(any(windows, target_os = "linux")))]
fn verify_platform(_clipboard: &mut arboard::Clipboard, _content: &ClipboardContent) -> Result<(), arboard::Error> {
    Ok(())
}

impl Clipboard for SystemClipboard {
    fn set(&self, content: ClipboardContent) -> Result<(), BtError> {
        self.set_checked(content, &|| Ok(()))
    }

    #[cfg(target_os = "linux")]
    fn get_text(&self) -> Result<Option<String>, BtError> {
        ensure_linux_clipboard_supported()?;
        let _guard = linux_clipboard_lock()?;
        let clipboard = x11::X11Clipboard::open()?;
        let targets = clipboard.targets()?;
        match classify_clipboard_targets(&targets) {
            LinuxTargetPlan::PlainText => {
                let mut reader = X11SnapshotReader { clipboard: &clipboard };
                Ok(Some(reader.read_text(&targets)?))
            }
            _ => Ok(None),
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn get_text(&self) -> Result<Option<String>, BtError> {
        let clipboard = shared_clipboard()?;
        let mut clipboard = clipboard.lock().map_err(|_| BtError::internal("剪贴板锁被投毒"))?;
        match clipboard.get_text() {
            Ok(text) => Ok(Some(text)),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(error) => Err(clipboard_error("读取文本", error)),
        }
    }

    #[cfg(target_os = "linux")]
    fn get_image(&self) -> Result<Option<ClipboardImage>, BtError> {
        ensure_linux_clipboard_supported()?;
        let _guard = linux_clipboard_lock()?;
        let clipboard = x11::X11Clipboard::open()?;
        let targets = clipboard.targets()?;
        clipboard
            .read_image(&targets)?
            .map(|bytes| decode_png_image(&bytes))
            .transpose()
    }

    #[cfg(not(target_os = "linux"))]
    fn get_image(&self) -> Result<Option<ClipboardImage>, BtError> {
        let clipboard = shared_clipboard()?;
        let mut clipboard = clipboard.lock().map_err(|_| BtError::internal("剪贴板锁被投毒"))?;
        match clipboard.get_image() {
            Ok(image) => Ok(Some(ClipboardImage {
                width: image.width,
                height: image.height,
                rgba: image.bytes.into_owned(),
            })),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(error) => Err(clipboard_error("读取图片", error)),
        }
    }

    #[cfg(target_os = "linux")]
    fn get_paths(&self) -> Result<Vec<PathBuf>, BtError> {
        ensure_linux_clipboard_supported()?;
        let _guard = linux_clipboard_lock()?;
        let clipboard = x11::X11Clipboard::open()?;
        let targets = clipboard.targets()?;
        if !matches!(classify_clipboard_targets(&targets), LinuxTargetPlan::Files) {
            return Ok(Vec::new());
        }
        let mut reader = X11SnapshotReader { clipboard: &clipboard };
        let paths = reader.read_files(&targets)?;
        if paths.is_empty() {
            Err(clipboard_read_error("剪贴板文件列表为空"))
        } else {
            Ok(paths)
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn get_paths(&self) -> Result<Vec<PathBuf>, BtError> {
        let clipboard = shared_clipboard()?;
        let mut clipboard = clipboard.lock().map_err(|_| BtError::internal("剪贴板锁被投毒"))?;
        match clipboard.get().file_list() {
            Ok(paths) => Ok(paths),
            Err(arboard::Error::ContentNotAvailable) => Ok(Vec::new()),
            Err(error) => Err(clipboard_error("读取文件列表", error)),
        }
    }
}

/// 按当前平台返回剪贴板实现。
pub fn platform_clipboard() -> Box<dyn Clipboard> {
    Box::new(SystemClipboard)
}

/// 轻量剪贴板能力检查：Linux 只校验 DISPLAY 语法，非 Linux 只初始化共享实例，不读取内容。
pub fn clipboard_capability() -> Result<(), BtError> {
    #[cfg(target_os = "linux")]
    {
        ensure_linux_clipboard_supported()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = shared()?;
        Ok(())
    }
}

/// 预热剪贴板能力检查；实际连接与选区由各次操作按需建立。
pub fn warmup() -> Result<(), BtError> {
    clipboard_capability()
}

/// 把 PNG/JPEG 等常见图片读成 RGBA；超过 64MB 不解码，避免占用大量内存。
pub fn read_image_file(path: &Path) -> Result<ClipboardImage, BtError> {
    const MAX_IMAGE_BYTES: u64 = 64 * 1024 * 1024;
    let metadata = std::fs::metadata(path)?;
    if metadata.len() > MAX_IMAGE_BYTES {
        return Err(BtError::invalid(format!(
            "图片文件 {} 为 {} 字节，超过 64MB 解码上限",
            path.display(),
            metadata.len()
        )));
    }
    let image = image::open(path).map_err(|error| BtError::invalid(format!("图片解码失败：{error}")))?;
    let rgba = image.to_rgba8();
    Ok(ClipboardImage {
        width: rgba.width() as usize,
        height: rgba.height() as usize,
        rgba: rgba.into_raw(),
    })
}

/// 把 RGBA 图片写成 PNG；用于把剪贴板图片转成可发送的临时文件。
pub fn save_png(path: &Path, image: &ClipboardImage) -> Result<(), BtError> {
    if image.width == 0 || image.height == 0 || image.rgba.len() != image.width * image.height * 4 {
        return Err(BtError::invalid("图片尺寸与像素数据不一致"));
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    use image::ImageEncoder;
    let width = u32::try_from(image.width).map_err(|_| BtError::invalid("图片尺寸超出支持范围"))?;
    let height = u32::try_from(image.height).map_err(|_| BtError::invalid("图片尺寸超出支持范围"))?;
    let file = std::fs::File::create(path)?;
    image::codecs::png::PngEncoder::new(std::io::BufWriter::new(file))
        .write_image(&image.rgba, width, height, image::ExtendedColorType::Rgba8)
        .map_err(|error| BtError::new(bt_core::BtErrorKind::Io, format!("写入图片失败：{error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_round_trip_preserves_pixels() {
        let dir = std::env::temp_dir().join(format!("bt-platform-clipboard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clip.png");
        let image = ClipboardImage {
            width: 2,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 255, 0, 255],
        };
        save_png(&path, &image).unwrap();
        assert_eq!(read_image_file(&path).unwrap(), image);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_clipboard_payload_layout_is_prepared_off_lock() {
        let text = windows_text_payload("共享");
        assert_eq!(text.len(), 6);
        assert_eq!(&text[..2], &('共' as u16).to_le_bytes());
        assert_eq!(&text[4..6], &0u16.to_le_bytes());
        let paths = windows_paths_payload(&[PathBuf::from("C:\\a.txt"), PathBuf::from("C:\\b.txt")]);
        assert!(paths.len() > 20);
        assert_eq!(u32::from_le_bytes(paths[0..4].try_into().unwrap()), 20);
        assert_eq!(i32::from_le_bytes(paths[16..20].try_into().unwrap()), 1);
        let wide: Vec<u16> = paths[20..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        assert!(wide.windows(2).any(|pair| pair == [0, 0]));
        #[cfg(windows)]
        assert!(WindowsPayload::new(&ClipboardContent::Text("x".to_string())).is_ok());
    }

    #[test]
    fn windows_format_count_distinguishes_empty_and_api_failure() {
        assert_eq!(classify_windows_format_count(0, 0), Ok(false));
        assert_eq!(
            classify_windows_format_count(0, 5),
            Err(()),
            "CountClipboardFormats 返回 0 且 GetLastError 非 0 必须判读取失败"
        );
        assert_eq!(classify_windows_format_count(3, 0), Ok(true));
        assert_eq!(classify_windows_format_count(3, 5), Ok(true));
        assert_eq!(classify_windows_format_count(-1, 0), Err(()));
    }

    #[derive(Clone)]
    struct FakeSnapshotReader {
        files: Result<Vec<PathBuf>, BtError>,
        text: Result<String, BtError>,
        file_reads: std::cell::Cell<usize>,
        text_reads: std::cell::Cell<usize>,
    }

    impl FakeSnapshotReader {
        fn new(files: Result<Vec<PathBuf>, BtError>, text: Result<String, BtError>) -> Self {
            Self {
                files,
                text,
                file_reads: std::cell::Cell::new(0),
                text_reads: std::cell::Cell::new(0),
            }
        }
    }

    impl SnapshotReader for FakeSnapshotReader {
        fn read_files(&mut self, _targets: &[String]) -> Result<Vec<PathBuf>, BtError> {
            self.file_reads.set(self.file_reads.get() + 1);
            self.files.clone()
        }

        fn read_text(&mut self, _targets: &[String]) -> Result<String, BtError> {
            self.text_reads.set(self.text_reads.get() + 1);
            self.text.clone()
        }
    }

    #[test]
    fn clipboard_targets_classify_empty_other_and_read_plans() {
        assert_eq!(classify_clipboard_targets(&[]), LinuxTargetPlan::Empty);
        assert_eq!(
            classify_clipboard_targets(&["TARGETS".into(), "TIMESTAMP".into()]),
            LinuxTargetPlan::Empty
        );
        assert_eq!(
            classify_clipboard_targets(&["x-kde-passwordManagerHint".into()]),
            LinuxTargetPlan::Empty
        );
        assert_eq!(
            classify_clipboard_targets(&["text/html".into()]),
            LinuxTargetPlan::Other
        );
        assert_eq!(
            classify_clipboard_targets(&["image/png".into(), "TARGETS".into()]),
            LinuxTargetPlan::Other
        );
        assert_eq!(
            classify_clipboard_targets(&["application/x-custom".into()]),
            LinuxTargetPlan::Other
        );
        assert_eq!(
            classify_clipboard_targets(&["UTF8_STRING".into(), "text/html".into()]),
            LinuxTargetPlan::PlainText
        );
        assert_eq!(
            classify_clipboard_targets(&["text/plain;charset=utf-8".into(), "text/html".into()]),
            LinuxTargetPlan::PlainText
        );
        assert_eq!(
            classify_clipboard_targets(&["text/uri-list".into(), "UTF8_STRING".into(), "text/html".into()]),
            LinuxTargetPlan::Files,
            "文件 target 优先于文本与富文本"
        );
    }

    #[test]
    fn linux_snapshot_mixed_formats_never_downgrade_or_treat_html_as_text() {
        let targets = Ok(vec![
            "TARGETS".into(),
            "text/uri-list".into(),
            "text/plain;charset=utf-8".into(),
            "text/html".into(),
        ]);
        let mut reader = FakeSnapshotReader::new(Err(clipboard_read_error("文件列表读取超时")), Ok("旧文本".into()));
        assert!(read_linux_snapshot(targets, &mut reader).is_err());
        assert_eq!(reader.file_reads.get(), 1);
        assert_eq!(reader.text_reads.get(), 0, "文件 target 读取失败不得降级读纯文本");

        let targets = Ok(vec!["text/plain;charset=utf-8".into(), "text/html".into()]);
        let mut reader = FakeSnapshotReader::new(
            Ok(vec![PathBuf::from("/tmp/a")]),
            Err(clipboard_read_error("文本读取超时")),
        );
        assert!(read_linux_snapshot(targets, &mut reader).is_err());
        assert_eq!(reader.text_reads.get(), 1);

        let targets = Ok(vec!["text/html".into()]);
        let mut reader = FakeSnapshotReader::new(Ok(vec![]), Err(clipboard_read_error("不应读取")));
        assert!(matches!(
            read_linux_snapshot(targets, &mut reader).unwrap(),
            ClipboardSnapshot::Other
        ));
        assert_eq!(reader.file_reads.get(), 0);
        assert_eq!(reader.text_reads.get(), 0, "仅 HTML 不得当作纯文本外发");

        let targets = Ok(vec!["image/png".into(), "application/x-custom".into()]);
        let mut reader = FakeSnapshotReader::new(Ok(vec![]), Ok("不应读取".into()));
        assert!(matches!(
            read_linux_snapshot(targets, &mut reader).unwrap(),
            ClipboardSnapshot::Other
        ));

        let mut reader = FakeSnapshotReader::new(Ok(vec![]), Ok("不应读取".into()));
        assert!(matches!(
            read_linux_snapshot(Ok(vec!["TARGETS".into()]), &mut reader).unwrap(),
            ClipboardSnapshot::Empty
        ));
        assert_eq!(reader.file_reads.get(), 0);
        assert_eq!(reader.text_reads.get(), 0);

        let mut reader = FakeSnapshotReader::new(Ok(vec![]), Ok("不应读取".into()));
        assert!(read_linux_snapshot(Err(clipboard_read_error("查询失败")), &mut reader).is_err());
        assert_eq!(reader.file_reads.get(), 0);
        assert_eq!(reader.text_reads.get(), 0);
    }

    #[test]
    fn linux_snapshot_reads_files_and_plain_text_when_targets_exist() {
        let targets = Ok(vec!["text/uri-list".into(), "text/plain".into()]);
        let mut reader = FakeSnapshotReader::new(
            Ok(vec![PathBuf::from("/tmp/a"), PathBuf::from("/tmp/b")]),
            Ok("不应读取文本".into()),
        );
        assert_eq!(
            read_linux_snapshot(targets, &mut reader).unwrap(),
            ClipboardSnapshot::Paths(vec![PathBuf::from("/tmp/a"), PathBuf::from("/tmp/b")])
        );
        assert_eq!(reader.file_reads.get(), 1);
        assert_eq!(reader.text_reads.get(), 0);

        let targets = Ok(vec!["text/plain;charset=utf-8".into(), "text/html".into()]);
        let mut reader = FakeSnapshotReader::new(Ok(vec![]), Ok("纯文本".into()));
        assert_eq!(
            read_linux_snapshot(targets, &mut reader).unwrap(),
            ClipboardSnapshot::Text("纯文本".into())
        );
        assert_eq!(reader.file_reads.get(), 0);
        assert_eq!(reader.text_reads.get(), 1);
    }

    #[test]
    fn linux_clipboard_requires_x11_display_and_uses_x11_even_with_wayland_display() {
        use std::ffi::OsStr;
        assert!(linux_clipboard_supported(Some(OsStr::new(":0")), Some(OsStr::new("wayland-0"))).is_ok());
        assert!(linux_clipboard_supported(Some(OsStr::new(":0")), None).is_ok());
        let unsupported = linux_clipboard_supported(None, Some(OsStr::new("wayland-0"))).unwrap_err();
        assert_eq!(unsupported.kind(), bt_core::BtErrorKind::Unsupported);
        assert!(unsupported.message().contains("X11/XWayland"));
        let empty = linux_clipboard_supported(Some(OsStr::new("")), Some(OsStr::new("wayland-0"))).unwrap_err();
        assert_eq!(empty.kind(), bt_core::BtErrorKind::Unsupported);
        #[cfg(target_os = "linux")]
        {
            let malformed = linux_clipboard_supported(Some(OsStr::new("bad-display")), None).unwrap_err();
            assert_eq!(malformed.kind(), bt_core::BtErrorKind::Unsupported);
            assert!(malformed.message().contains("X11/XWayland"));
            assert_eq!(
                revision_for_display(Some(OsStr::new("bad-display")), None, || panic!(
                    "非法 DISPLAY 不得访问 X11"
                )),
                None
            );
        }
        assert_eq!(
            revision_for_display(Some(OsStr::new(":0")), Some(OsStr::new("wayland-0")), || Some(42)),
            Some(42),
            "双显示环境仍以 X11 为唯一剪贴板后端并返回 X11 序号"
        );
        assert_eq!(
            revision_for_display(None, Some(OsStr::new("wayland-0")), || panic!(
                "无 DISPLAY 不得访问 X11"
            )),
            None,
            "纯 Wayland 无 X11 DISPLAY 时 revision 必须返回 None"
        );
        assert_eq!(
            revision_for_display(Some(OsStr::new("")), Some(OsStr::new("wayland-0")), || panic!(
                "空 DISPLAY 不得访问 X11"
            )),
            None
        );
    }

    #[test]
    fn linux_image_png_round_trip_and_strict_target_plan() {
        let image = ClipboardImage {
            width: 2,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 255, 0, 255],
        };
        let bytes = encode_png_image(&image).unwrap();
        assert_eq!(decode_png_image(&bytes).unwrap(), image);
        assert!(decode_png_image(b"not-png").is_err());
        assert_eq!(
            classify_clipboard_targets(&["image/png".to_string(), "TARGETS".to_string()]),
            LinuxTargetPlan::Other
        );
    }

    #[test]
    fn linux_file_list_payload_encodes_all_files_and_rejects_missing_paths() {
        let payload =
            encode_linux_file_payload(&[PathBuf::from("/tmp/空 格/a.txt"), PathBuf::from("/tmp/b#c.txt")]).unwrap();
        assert_eq!(
            String::from_utf8(payload.uri_list.clone()).unwrap(),
            "file:///tmp/%E7%A9%BA%20%E6%A0%BC/a.txt\r\nfile:///tmp/b%23c.txt\r\n"
        );
        assert_eq!(
            String::from_utf8(payload.gnome.clone()).unwrap(),
            "copy\nfile:///tmp/%E7%A9%BA%20%E6%A0%BC/a.txt\nfile:///tmp/b%23c.txt\n"
        );

        let root = std::env::temp_dir().join(format!("bt-platform-linux-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let first = root.join("第一 个.txt");
        let second = root.join("second.txt");
        std::fs::write(&first, b"one").unwrap();
        std::fs::write(&second, b"two").unwrap();
        let normalized = normalize_content(ClipboardContent::Paths(vec![first.clone(), second.clone()])).unwrap();
        let ClipboardContent::Paths(paths) = normalized else {
            panic!("应保留文件列表");
        };
        let encoded = encode_linux_file_payload(&paths).unwrap();
        let uri_text = String::from_utf8(encoded.uri_list.clone()).unwrap();
        assert_eq!(uri_text.lines().count(), 2, "所有文件必须全部编码，不得静默跳过");
        assert!(uri_text.contains("%E7%AC%AC%E4%B8%80%20%E4%B8%AA.txt"));
        assert!(uri_text.contains("second.txt"));
        assert_eq!(encoded.gnome.iter().filter(|byte| **byte == b'\n').count(), 3);
        let before = encoded.clone();
        std::fs::remove_file(&first).unwrap();
        std::fs::remove_file(&second).unwrap();
        assert_eq!(encoded, before, "预编码载荷不依赖提交时源文件仍存在");
        std::fs::write(&first, b"one").unwrap();
        let error =
            normalize_content(ClipboardContent::Paths(vec![first.clone(), root.join("缺失 文件.txt")])).unwrap_err();
        assert_eq!(error.kind(), bt_core::BtErrorKind::InvalidArgument);
        assert!(!error.maybe_applied(), "准备阶段缺失路径失败不得标记可能已提交");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_file_commit_checks_before_publishing_preencoded_bytes_only() {
        let mut payload =
            encode_linux_file_payload(&[PathBuf::from("/tmp/a b.txt"), PathBuf::from("/tmp/文件.txt")]).unwrap();
        let order = std::cell::RefCell::new(Vec::new());
        check_before_publish(
            Some(&ClipboardSnapshot::Empty),
            &|snapshot| {
                assert!(snapshot.is_some());
                order.borrow_mut().push("check");
                Ok(())
            },
            &mut payload,
            |_| order.borrow_mut().push("discard"),
            |payload| {
                order.borrow_mut().push("publish");
                assert_eq!(String::from_utf8(payload.uri_list.clone()).unwrap().lines().count(), 2);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(*order.borrow(), vec!["check", "publish"]);

        let discarded = std::cell::Cell::new(false);
        let blocked = std::cell::Cell::new(false);
        let error = check_before_publish(
            Some(&ClipboardSnapshot::Other),
            &|_| Err(BtError::busy("剪贴板更新冲突")),
            &mut payload,
            |_| discarded.set(true),
            |_| {
                blocked.set(true);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), bt_core::BtErrorKind::Busy);
        assert!(!error.maybe_applied());
        assert!(discarded.get(), "最终核对失败必须清理预建 X11 资源");
        assert!(!blocked.get(), "最终核对失败后不得夺权或发布载荷");
    }

    #[cfg(unix)]
    #[test]
    fn linux_file_uri_rejects_relative_path_and_encodes_non_utf8() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let error = file_uri(Path::new("relative/path.txt")).unwrap_err();
        assert_eq!(error.kind(), bt_core::BtErrorKind::InvalidArgument);
        let path = PathBuf::from(OsString::from_vec(b"/tmp/\xFF".to_vec()));
        assert_eq!(file_uri(&path).unwrap(), "file:///tmp/%FF");
    }

    #[test]
    fn linux_share_content_reads_files_first_and_never_double_reads() {
        let mut reader = FakeSnapshotReader::new(
            Ok(vec![PathBuf::from("/tmp/a")]),
            Err(clipboard_read_error("不应读取纯文本")),
        );
        let content =
            read_linux_share_content(Ok(vec!["text/uri-list".into(), "UTF8_STRING".into()]), &mut reader).unwrap();
        assert_eq!(content, Some(ClipboardContent::Paths(vec![PathBuf::from("/tmp/a")])));
        assert_eq!(reader.file_reads.get(), 1);
        assert_eq!(reader.text_reads.get(), 0);

        let mut reader = FakeSnapshotReader::new(Ok(vec![]), Ok("共享文本".into()));
        let content = read_linux_share_content(Ok(vec!["UTF8_STRING".into()]), &mut reader).unwrap();
        assert_eq!(content, Some(ClipboardContent::Text("共享文本".into())));
        assert_eq!(reader.file_reads.get(), 0);
        assert_eq!(reader.text_reads.get(), 1);

        let mut reader = FakeSnapshotReader::new(Ok(vec![PathBuf::from("/tmp/不应读取")]), Ok("不应读取".into()));
        assert_eq!(
            read_linux_share_content(Ok(vec!["text/html".into()]), &mut reader).unwrap(),
            None
        );
        assert_eq!(reader.file_reads.get(), 0);
        assert_eq!(reader.text_reads.get(), 0);
        assert_eq!(read_linux_share_content(Ok(vec![]), &mut reader).unwrap(), None);
        assert_eq!(reader.text_reads.get(), 0);

        let mut reader = FakeSnapshotReader::new(Ok(vec![]), Ok("不应读取".into()));
        assert_eq!(
            read_linux_share_content(Ok(vec!["text/uri-list".into()]), &mut reader)
                .unwrap_err()
                .kind(),
            bt_core::BtErrorKind::Io,
            "文件 target 返回空列表必须报错而非降级"
        );
        assert_eq!(reader.text_reads.get(), 0);
    }

    #[test]
    fn linux_payload_size_limit_is_shared_64mb_constant() {
        assert_eq!(CLIPBOARD_MAX_BYTES, 64 * 1024 * 1024);
        validate_linux_payload_len(CLIPBOARD_MAX_BYTES).unwrap();
        let error = validate_linux_payload_len(CLIPBOARD_MAX_BYTES + 1).unwrap_err();
        assert_eq!(error.kind(), bt_core::BtErrorKind::InvalidArgument);
        assert!(!error.maybe_applied());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_display_syntax_validation_is_pure_and_bounded() {
        use std::ffi::OsStr;
        for valid in [
            ":0",
            ":0.0",
            ":99",
            ":599.1",
            "localhost:10.0",
            "unix/localhost:0",
            "unix:0",
            "unix:0.0",
            "unix:599.1",
            "[::1]:0",
            "/nonexistent/x11-display-check-0",
            "unix:/nonexistent/x11-display-check-0",
            "/tmp/.X11-unix/X0.2",
            "/tmp/launch-xyz/org.x:0",
        ] {
            assert!(
                linux_display_supports_x11(Some(OsStr::new(valid))),
                "纯语法合法的 DISPLAY 必须接受且不依赖路径存在：{valid}"
            );
        }
        for invalid in [
            "",
            ":",
            "bad-display",
            ":65536",
            ":-1",
            ":0.65536",
            "host:",
            "host:0.",
            "host:0.1.2",
            "loc alhost:0",
            "unix:",
            "unix:/",
            "unix:65536",
            "unix:-1",
            "unix:0.",
            "unix:0.65536",
            "unix:0.1.2",
            "unix:bad",
            "   :0",
            "/",
            "/nonexistent/x11-display-check-0.99999",
        ] {
            assert!(
                !linux_display_supports_x11(Some(OsStr::new(invalid))),
                "非法或越界 DISPLAY 必须拒绝：{invalid}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_capability_checks_display_without_connecting_or_reading_content() {
        let previous = std::env::var_os("DISPLAY");
        std::env::set_var("DISPLAY", ":599");
        let valid = clipboard_capability();
        assert!(
            valid.is_ok(),
            "语法合法的 DISPLAY 即使没有 X 服务器也必须通过轻量能力检查，证明零 socket I/O"
        );
        std::env::set_var("DISPLAY", "/nonexistent/x11-display-check-0");
        assert!(
            clipboard_capability().is_ok(),
            "绝对路径 DISPLAY 仅做纯语法校验，不得因路径不存在触发 stat 而失败"
        );
        std::env::set_var("DISPLAY", "unix:/nonexistent/x11-display-check-0");
        assert!(clipboard_capability().is_ok());
        for unix_display in ["unix:0", "unix:0.0", "unix:599.1"] {
            std::env::set_var("DISPLAY", unix_display);
            assert!(
                clipboard_capability().is_ok(),
                "标准 unix: 本地显示格式仅做纯语法校验且不得 stat/连接：{unix_display}"
            );
        }
        let clipboard = SystemClipboard;
        assert!(clipboard.capability().is_ok());
        assert!(warmup().is_ok());
        for invalid in ["bad-display", ":65536", "", "unix:65536", "unix:", "/"] {
            std::env::set_var("DISPLAY", invalid);
            let error = clipboard_capability().unwrap_err();
            assert_eq!(error.kind(), bt_core::BtErrorKind::Unsupported);
            assert!(error.message().contains("X11/XWayland"));
        }
        match previous {
            Some(value) => std::env::set_var("DISPLAY", value),
            None => std::env::remove_var("DISPLAY"),
        }
    }

    #[test]
    fn windows_dropfiles_parser_rejects_malformed_and_ansi_payloads() {
        let valid = windows_paths_payload(&[PathBuf::from("C:\\a.txt"), PathBuf::from("C:\\b.txt")]);
        let parsed = parse_windows_dropfiles_result(&valid).unwrap();
        assert_eq!(parsed, vec![PathBuf::from("C:\\a.txt"), PathBuf::from("C:\\b.txt")]);

        let with_offset = |offset: u32| {
            let mut bytes = valid.clone();
            bytes[0..4].copy_from_slice(&offset.to_le_bytes());
            bytes
        };
        assert!(
            parse_windows_dropfiles_result(&with_offset(12)).is_err(),
            "pFiles 小于头部必须拒绝"
        );
        assert!(
            parse_windows_dropfiles_result(&with_offset(valid.len() as u32 + 4)).is_err(),
            "pFiles 越过数据长度必须拒绝"
        );

        let mut ansi = valid.clone();
        ansi[16..20].copy_from_slice(&0i32.to_le_bytes());
        assert!(
            parse_windows_dropfiles_result(&ansi).is_err(),
            "ANSI DROPFILES 必须返回不确定"
        );

        let mut odd = valid.clone();
        odd.push(0);
        assert!(parse_windows_dropfiles_result(&odd).is_err(), "奇数长度必须拒绝");

        let mut missing_double_nul = valid.clone();
        missing_double_nul.truncate(missing_double_nul.len() - 2);
        assert!(
            parse_windows_dropfiles_result(&missing_double_nul).is_err(),
            "缺少双 NUL 结尾必须拒绝"
        );

        let mut trailing = valid.clone();
        trailing.extend_from_slice(&('X' as u16).to_le_bytes());
        trailing.extend_from_slice(&0u16.to_le_bytes());
        assert!(
            parse_windows_dropfiles_result(&trailing).is_err(),
            "终止符后存在非零数据必须拒绝"
        );

        assert!(parse_windows_dropfiles_result(&valid[..19]).is_err());
        let empty_list = {
            let mut bytes = vec![0u8; 20 + 2];
            bytes[0..4].copy_from_slice(&20u32.to_le_bytes());
            bytes[16..20].copy_from_slice(&1i32.to_le_bytes());
            bytes
        };
        assert!(
            parse_windows_dropfiles_result(&empty_list).is_err(),
            "空文件列表不得当作有效空快照"
        );
    }

    #[test]
    fn windows_snapshot_parts_distinguish_empty_other_and_formats() {
        assert_eq!(windows_snapshot_from_parts(0, None, None), ClipboardSnapshot::Empty);
        assert!(
            matches!(windows_snapshot_from_parts(1, None, None), ClipboardSnapshot::Other),
            "存在非文本非文件格式必须返回 Other"
        );
        assert!(
            matches!(
                windows_snapshot_from_parts(1, Some(Err(())), Some(Ok("fallback".into()))),
                ClipboardSnapshot::Other
            ),
            "HDROP 读取失败不得降级读取文本"
        );
        assert!(matches!(
            windows_snapshot_from_parts(1, None, Some(Err(()))),
            ClipboardSnapshot::Other
        ));
        let paths = vec![PathBuf::from("C:\\a.txt")];
        assert_eq!(
            windows_snapshot_from_parts(1, Some(Ok(paths.clone())), None),
            ClipboardSnapshot::Paths(paths)
        );
        assert_eq!(
            windows_snapshot_from_parts(1, None, Some(Ok("文本".into()))),
            ClipboardSnapshot::Text("文本".into())
        );
        assert_ne!(ClipboardSnapshot::Other, ClipboardSnapshot::Other);
        assert_ne!(ClipboardSnapshot::Other, ClipboardSnapshot::Empty);
    }

    #[test]
    fn windows_unicode_text_parser_requires_terminator_and_valid_utf16() {
        let mut bytes: Vec<u8> = "共享"
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(parse_windows_text_bytes(&bytes).unwrap(), "共享");
        bytes.pop();
        bytes.pop();
        assert!(parse_windows_text_bytes(&bytes).is_err(), "缺少 NUL 结尾必须拒绝");
        let mut odd = Vec::new();
        odd.extend_from_slice(&('a' as u16).to_le_bytes());
        odd.push(0);
        assert!(parse_windows_text_bytes(&odd).is_err());
        assert!(parse_windows_text_bytes(&0xD800u16.to_le_bytes()).is_err());
    }

    #[test]
    fn embedded_nul_rejected_and_relative_paths_normalized_before_commit() {
        for content in [
            ClipboardContent::Text("bad\0text".to_string()),
            ClipboardContent::Paths(vec![PathBuf::from("bad\0path")]),
        ] {
            let error = validate_content(&content).unwrap_err();
            assert_eq!(error.kind(), bt_core::BtErrorKind::InvalidArgument);
            assert!(!error.maybe_applied(), "写前 NUL 拒绝不得标记可能已提交");
            let error = normalize_content(content).unwrap_err();
            assert_eq!(error.kind(), bt_core::BtErrorKind::InvalidArgument);
            assert!(!error.maybe_applied());
        }
        let normalized = normalize_content(ClipboardContent::Paths(vec![PathBuf::from("Cargo.toml")])).unwrap();
        let ClipboardContent::Paths(paths) = normalized else {
            panic!("应保留文件列表");
        };
        assert!(paths[0].is_absolute(), "相对输入必须解析为绝对路径：{paths:?}");
        assert!(paths[0].ends_with("Cargo.toml"));
        assert!(paths[0].exists());
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn occupied_failures_retry_but_other_errors_and_verify_mismatch_do_not() {
        let content = ClipboardContent::Text("共享".to_string());
        let writes = std::cell::Cell::new(0);
        let verifies = std::cell::Cell::new(0);
        write_with_retry(
            &content,
            &|| Ok(()),
            |_| {
                writes.set(writes.get() + 1);
                if writes.get() < 3 {
                    Err(arboard::Error::ClipboardOccupied)
                } else {
                    Ok(())
                }
            },
            |_| {
                verifies.set(verifies.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(writes.get(), 3);
        assert_eq!(verifies.get(), 1);

        let writes = std::cell::Cell::new(0);
        let error = write_with_retry(
            &content,
            &|| Ok(()),
            |_| {
                writes.set(writes.get() + 1);
                Err(arboard::Error::ConversionFailure)
            },
            |_| Ok(()),
        )
        .unwrap_err();
        assert_eq!(writes.get(), 1, "非占用错误不得重试");
        assert_eq!(error.kind(), bt_core::BtErrorKind::Io);

        let writes = std::cell::Cell::new(0);
        let verifies = std::cell::Cell::new(0);
        let error = write_with_retry(
            &content,
            &|| Ok(()),
            |_| {
                writes.set(writes.get() + 1);
                Ok(())
            },
            |_| {
                verifies.set(verifies.get() + 1);
                Err(arboard::Error::Unknown {
                    description: "不一致".into(),
                })
            },
        )
        .unwrap_err();
        assert_eq!(writes.get(), 1, "复核不一致不得重试写入");
        assert_eq!(verifies.get(), 1);
        assert_eq!(error.kind(), bt_core::BtErrorKind::Io);
        assert!(error.maybe_applied(), "写入后复核失败属于可能已提交");

        let writes = std::cell::Cell::new(0);
        let verifies = std::cell::Cell::new(0);
        let error = write_with_retry(
            &content,
            &|| Ok(()),
            |_| {
                writes.set(writes.get() + 1);
                Ok(())
            },
            |_| {
                verifies.set(verifies.get() + 1);
                Err(arboard::Error::ClipboardOccupied)
            },
        )
        .unwrap_err();
        assert_eq!(writes.get(), 1, "写后复核占用不得重走写入");
        assert_eq!(verifies.get(), 1);
        assert_eq!(error.kind(), bt_core::BtErrorKind::Busy);
        assert_eq!(error.message(), "剪贴板占用复核失败");
        assert!(error.maybe_applied(), "写后复核占用属于可能已提交");

        let writes = std::cell::Cell::new(0);
        let error = write_with_retry(
            &content,
            &|| Err(BtError::busy("本机有更新的复制")),
            |_| {
                writes.set(writes.get() + 1);
                Ok(())
            },
            |_| Ok(()),
        )
        .unwrap_err();
        assert_eq!(writes.get(), 0, "检查失败不得重试写回");
        assert_eq!(error.kind(), bt_core::BtErrorKind::Busy);
        assert_eq!(error.message(), "本机有更新的复制");
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn occupied_error_maps_to_busy_marker_only_for_occupied_classes() {
        let occupied = clipboard_error("写入", arboard::Error::ClipboardOccupied);
        assert_eq!(occupied.kind(), bt_core::BtErrorKind::Busy);
        assert_eq!(occupied.message(), "剪贴板被占用");
        assert!(!occupied.maybe_applied(), "写入前占用失败确定未提交");
        assert!(is_clipboard_occupied(&arboard::Error::Unknown {
            description: "SetClipboardData failed with error: Access is denied. (os error 5)".into()
        }));
        assert!(!is_clipboard_occupied(&arboard::Error::ConversionFailure));
        assert!(!is_clipboard_occupied(&arboard::Error::Unknown {
            description: "verify mismatch".into()
        }));
        let other = clipboard_error("写入", arboard::Error::ConversionFailure);
        assert_eq!(other.kind(), bt_core::BtErrorKind::Io);
    }

    #[test]
    fn rejects_inconsistent_image_buffers() {
        let dir = std::env::temp_dir().join(format!("bt-platform-clipboard-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let image = ClipboardImage {
            width: 3,
            height: 3,
            rgba: vec![0; 4],
        };
        assert!(save_png(&dir.join("bad.png"), &image).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
