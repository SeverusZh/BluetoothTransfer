//! 剪贴板：文本、图片与文件列表；Linux 上对象需要常驻以维持选区所有权。

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use bt_core::BtError;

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
pub use x11::revision;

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

/// 系统剪贴板。arboard 的 Clipboard 必须常驻，否则 Linux 上的选区会立即失效。
#[derive(Debug, Default)]
pub struct SystemClipboard;

fn shared() -> Result<&'static Mutex<arboard::Clipboard>, BtError> {
    static CLIPBOARD: OnceLock<Result<Mutex<arboard::Clipboard>, String>> = OnceLock::new();
    let entry = CLIPBOARD.get_or_init(|| {
        arboard::Clipboard::new()
            .map(Mutex::new)
            .map_err(|error| format!("无法访问系统剪贴板：{error}"))
    });
    match entry {
        Ok(clipboard) => Ok(clipboard),
        Err(error) => Err(BtError::new(bt_core::BtErrorKind::Unsupported, error.clone())),
    }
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
        self.set_checked_with_snapshot(content, false, &|_| check())
    }

    /// 与 set_checked 相同，并在写入锁内提供当前剪贴板快照供无序号基线复核。
    pub fn set_checked_with_snapshot(
        &self,
        content: ClipboardContent,
        snapshot_needed: bool,
        check: &dyn Fn(Option<&ClipboardContent>) -> Result<(), BtError>,
    ) -> Result<(), BtError> {
        validate_content(&content)?;
        let clipboard = shared()?;
        let clipboard = clipboard.lock().map_err(|_| BtError::internal("剪贴板锁被投毒"))?;
        #[cfg(windows)]
        let mut clipboard = clipboard;
        #[cfg(windows)]
        if !matches!(content, ClipboardContent::Image(_)) {
            write_windows_checked(&content, snapshot_needed, check)?;
            return verify_platform(&mut clipboard, &content).map_err(clipboard_verify_error);
        }
        let clipboard = std::cell::RefCell::new(clipboard);
        let mut attempts = 0u32;
        loop {
            let snapshot = if snapshot_needed {
                read_locked_content(&mut clipboard.borrow_mut()).map_err(|error| clipboard_error("读取", error))?
            } else {
                None
            };
            check(snapshot.as_ref())?;
            match set_platform(&mut clipboard.borrow_mut(), &content) {
                Ok(()) => break,
                Err(error) if is_clipboard_occupied(&error) && attempts < OCCUPIED_RETRIES => {
                    attempts += 1;
                    std::thread::sleep(OCCUPIED_RETRY_DELAY);
                }
                Err(error) => return Err(clipboard_error("写入", error)),
            }
        }
        let verified = verify_platform(&mut clipboard.borrow_mut(), &content).map_err(clipboard_verify_error);
        verified
    }
}

fn read_locked_content(clipboard: &mut arboard::Clipboard) -> Result<Option<ClipboardContent>, arboard::Error> {
    match clipboard.get().file_list() {
        Ok(paths) if !paths.is_empty() => return Ok(Some(ClipboardContent::Paths(paths))),
        Ok(_) | Err(arboard::Error::ContentNotAvailable) => {}
        Err(error) => return Err(error),
    }
    match clipboard.get().text() {
        Ok(text) => Ok(Some(ClipboardContent::Text(text))),
        Err(arboard::Error::ContentNotAvailable) => Ok(None),
        Err(error) => Err(error),
    }
}

fn validate_content(content: &ClipboardContent) -> Result<(), BtError> {
    match content {
        ClipboardContent::Paths(paths) if paths.is_empty() => Err(BtError::invalid("待复制文件列表为空")),
        ClipboardContent::Image(image)
            if image.width == 0 || image.height == 0 || image.rgba.len() != image.width * image.height * 4 =>
        {
            Err(BtError::invalid("图片尺寸与像素数据不一致"))
        }
        _ => Ok(()),
    }
}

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

pub(crate) fn clipboard_error(action: &str, error: arboard::Error) -> BtError {
    if is_clipboard_occupied(&error) {
        BtError::busy("剪贴板被占用")
    } else {
        BtError::new(bt_core::BtErrorKind::Io, format!("剪贴板{action}失败：{error}"))
    }
}

pub(crate) fn clipboard_verify_error(error: arboard::Error) -> BtError {
    if is_clipboard_occupied(&error) {
        BtError::busy("剪贴板占用复核失败")
    } else {
        BtError::new(bt_core::BtErrorKind::Io, format!("剪贴板复核失败：{error}"))
    }
    .with_maybe_applied()
}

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

fn set_platform(clipboard: &mut arboard::Clipboard, content: &ClipboardContent) -> Result<(), arboard::Error> {
    match content {
        ClipboardContent::Text(text) => clipboard.set().text(text.clone()),
        ClipboardContent::Paths(paths) => {
            if paths.is_empty() {
                return Err(arboard::Error::Unknown {
                    description: "待复制文件列表为空".to_string(),
                });
            }
            clipboard.set().file_list(paths)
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
struct PreparedClipboard {
    format: u32,
    handle: Option<windows_sys::Win32::Foundation::HGLOBAL>,
}

#[cfg(windows)]
impl PreparedClipboard {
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
impl Drop for PreparedClipboard {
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
fn read_windows_snapshot() -> Result<Option<ClipboardContent>, arboard::Error> {
    use windows_sys::Win32::System::DataExchange::GetClipboardData;
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows_sys::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT};
    let drop_handle = unsafe { GetClipboardData(u32::from(CF_HDROP)) };
    if !drop_handle.is_null() {
        let pointer = unsafe { GlobalLock(drop_handle) } as *const u8;
        if !pointer.is_null() {
            let size = unsafe { GlobalSize(drop_handle) };
            // 安全性：GlobalLock 保证指针在 GlobalUnlock 前指向 size 字节的只读剪贴板数据。
            let bytes = unsafe { std::slice::from_raw_parts(pointer, size) };
            let paths = parse_windows_dropfiles(bytes);
            // 安全性：与 GlobalLock 配对解锁；系统保留句柄所有权，不调用 GlobalFree。
            unsafe {
                GlobalUnlock(drop_handle);
            }
            if !paths.is_empty() {
                return Ok(Some(ClipboardContent::Paths(paths)));
            }
        }
    }
    let text_handle = unsafe { GetClipboardData(u32::from(CF_UNICODETEXT)) };
    if !text_handle.is_null() {
        let pointer = unsafe { GlobalLock(text_handle) } as *const u16;
        if pointer.is_null() {
            return Ok(None);
        }
        let units = unsafe { GlobalSize(text_handle) } / 2;
        // 安全性：GlobalLock 返回 size 字节可读缓冲区，按 u16 数量读取直到 NUL。
        let slice = unsafe { std::slice::from_raw_parts(pointer, units) };
        let length = slice.iter().position(|unit| *unit == 0).unwrap_or(slice.len());
        let text = String::from_utf16_lossy(&slice[..length]);
        // 安全性：与 GlobalLock 配对解锁；系统保留句柄所有权。
        unsafe {
            GlobalUnlock(text_handle);
        }
        return Ok(Some(ClipboardContent::Text(text)));
    }
    Ok(None)
}

#[cfg(windows)]
fn parse_windows_dropfiles(bytes: &[u8]) -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    if bytes.len() < 20 {
        return Vec::new();
    }
    let offset = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let wide = i32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) != 0;
    if !wide || offset >= bytes.len() {
        return Vec::new();
    }
    let mut paths = Vec::new();
    let mut units: Vec<u16> = Vec::new();
    for chunk in bytes[offset..].chunks_exact(2) {
        let unit = u16::from_le_bytes([chunk[0], chunk[1]]);
        if unit == 0 {
            if units.is_empty() {
                break;
            }
            paths.push(PathBuf::from(std::ffi::OsString::from_wide(&units)));
            units.clear();
        } else {
            units.push(unit);
        }
    }
    paths
}

#[cfg(windows)]
fn write_windows_once(
    content: &ClipboardContent,
    snapshot_needed: bool,
    check: &dyn Fn(Option<&ClipboardContent>) -> Result<(), BtError>,
) -> Result<(), BtError> {
    use windows_sys::Win32::System::DataExchange::{EmptyClipboard, SetClipboardData};
    // 所有内存分配与窗口创建都在拿到系统剪贴板锁之前完成。
    let mut prepared = PreparedClipboard::new(content).map_err(|error| clipboard_error("写入", error))?;
    let owner = ClipboardOwnerWindow::create().map_err(|error| clipboard_error("写入", error))?;
    let _lock = open_clipboard_locked(&owner).map_err(|error| clipboard_error("写入", error))?;
    let snapshot = if snapshot_needed {
        read_windows_snapshot().map_err(|error| clipboard_error("读取", error))?
    } else {
        None
    };
    check(snapshot.as_ref())?;
    // 安全性：持有系统剪贴板锁且所有者窗口有效。
    let emptied = unsafe { EmptyClipboard() };
    if emptied == 0 {
        return Err(clipboard_error("写入", windows_write_error("EmptyClipboard failed")));
    }
    // 安全性：SetClipboardData 成功时内存所有权转交系统，失败时由 PreparedClipboard 释放。
    let result = unsafe { SetClipboardData(prepared.format, prepared.raw()) };
    if result.is_null() {
        return Err(clipboard_error("写入", windows_write_error("SetClipboardData failed")));
    }
    prepared.disarm();
    Ok(())
}

#[cfg(windows)]
fn write_windows_checked(
    content: &ClipboardContent,
    snapshot_needed: bool,
    check: &dyn Fn(Option<&ClipboardContent>) -> Result<(), BtError>,
) -> Result<(), BtError> {
    let mut attempts = 0u32;
    loop {
        match write_windows_once(content, snapshot_needed, check) {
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

#[cfg(not(windows))]
fn verify_platform(_clipboard: &mut arboard::Clipboard, _content: &ClipboardContent) -> Result<(), arboard::Error> {
    Ok(())
}

impl Clipboard for SystemClipboard {
    fn set(&self, content: ClipboardContent) -> Result<(), BtError> {
        self.set_checked(content, &|| Ok(()))
    }

    fn get_text(&self) -> Result<Option<String>, BtError> {
        let clipboard = shared()?;
        let mut clipboard = clipboard.lock().map_err(|_| BtError::internal("剪贴板锁被投毒"))?;
        match clipboard.get_text() {
            Ok(text) => Ok(Some(text)),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(error) => Err(clipboard_error("读取文本", error)),
        }
    }

    fn get_image(&self) -> Result<Option<ClipboardImage>, BtError> {
        let clipboard = shared()?;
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

    fn get_paths(&self) -> Result<Vec<PathBuf>, BtError> {
        let clipboard = shared()?;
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

/// 在界面线程预热剪贴板，避免首次操作发生在后台线程导致 Linux 选区归属异常。
pub fn warmup() -> Result<(), BtError> {
    let clipboard = shared()?;
    let _guard = clipboard.lock().map_err(|_| BtError::internal("剪贴板锁被投毒"))?;
    Ok(())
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
    let buffer = image::RgbaImage::from_raw(image.width as u32, image.height as u32, image.rgba.clone())
        .ok_or_else(|| BtError::invalid("图片尺寸与像素数据不一致"))?;
    buffer
        .save_with_format(path, image::ImageFormat::Png)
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
        assert!(PreparedClipboard::new(&ClipboardContent::Text("x".to_string())).is_ok());
    }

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
