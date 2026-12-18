use std::cell::RefCell;
use std::fmt;
use std::io;
use std::marker::PhantomData;
use std::net::{TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bt_core::{BtError, BtErrorKind};
use x11rb::connection::Connection;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, SelectionNotifyEvent, WindowClass,
    SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::reexports::x11rb_protocol::parse_display::{parse_display, ConnectAddress, ParsedDisplay};
use x11rb::reexports::x11rb_protocol::xauth::get_auth;
use x11rb::rust_connection::{DefaultStream, PollMode, RustConnection, Stream};
use x11rb::utils::RawFdContainer;
use x11rb::wrapper::ConnectionExt as _;

use crate::clipboard::WriteCancelCheck;

pub(crate) const X11_COMMIT_TIMEOUT: Duration = Duration::from_secs(2);
const X11_IO_TIMEOUT: Duration = Duration::from_secs(1);
const X11_READ_TIMEOUT: Duration = Duration::from_secs(1);
const X11_SERVER_TIME_TIMEOUT: Duration = Duration::from_secs(1);
const X11_CLEANUP_WAIT: Duration = Duration::from_secs(1);
const COMMIT_POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_CLIPBOARD_BYTES: usize = 64 * 1024 * 1024;
const GET_PROPERTY_LONG_LENGTH: u32 = (MAX_CLIPBOARD_BYTES / 4) as u32;
const MAX_TARGETS: usize = 4096;

#[derive(Clone)]
pub(crate) struct CancelToken {
    canceled: Arc<AtomicBool>,
    predicate: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl fmt::Debug for CancelToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CancelToken")
            .field("canceled", &self.is_canceled())
            .finish()
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub(crate) fn new() -> Self {
        Self {
            canceled: Arc::new(AtomicBool::new(false)),
            predicate: None,
        }
    }

    pub(crate) fn from_check(check: &WriteCancelCheck) -> Self {
        let check = check.clone();
        Self {
            canceled: Arc::new(AtomicBool::new(false)),
            predicate: Some(Arc::new(move || check())),
        }
    }

    fn child(&self) -> Self {
        let parent = self.clone();
        Self {
            canceled: Arc::new(AtomicBool::new(false)),
            predicate: Some(Arc::new(move || parent.is_canceled())),
        }
    }

    pub(crate) fn cancel(&self) {
        self.canceled.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_canceled(&self) -> bool {
        self.canceled.load(Ordering::SeqCst) || self.predicate.as_ref().is_some_and(|check| check())
    }
}

#[derive(Debug)]
struct BoundedStream {
    inner: DefaultStream,
    timeout: Duration,
}

impl BoundedStream {
    fn new(inner: DefaultStream) -> Self {
        Self {
            inner,
            timeout: X11_IO_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn with_timeout(inner: DefaultStream, timeout: Duration) -> Self {
        Self { inner, timeout }
    }
}

impl Stream for BoundedStream {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        let fd = self.inner.as_raw_fd();
        let events =
            (if mode.readable() { libc::POLLIN } else { 0 }) | (if mode.writable() { libc::POLLOUT } else { 0 });
        let deadline = Instant::now() + self.timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "X11 操作超时"));
            }
            let remaining = deadline.saturating_duration_since(now);
            let wait_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
            let mut poll_fd = libc::pollfd { fd, events, revents: 0 };
            // 安全性：fd 由存活至调用期间的 BoundedStream 持有，pollfd 为有效栈上结构。
            let ready = unsafe { libc::poll(&mut poll_fd, 1, wait_ms) };
            if ready > 0 {
                return Ok(());
            }
            if ready == 0 {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "X11 操作超时"));
            }
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
    }

    fn read(&self, buf: &mut [u8], fd_storage: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.inner.read(buf, fd_storage)
    }

    fn write(&self, buf: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.inner.write(buf, fds)
    }
}

type X11Connection = RustConnection<BoundedStream>;

fn x11_unsupported(message: impl Into<String>) -> BtError {
    BtError::new(
        BtErrorKind::Unsupported,
        format!("Linux 剪贴板当前需要 X11/XWayland：{}", message.into()),
    )
}

fn error_is_timeout(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(source) = current {
        if let Some(io_error) = source.downcast_ref::<io::Error>() {
            if io_error.kind() == io::ErrorKind::TimedOut {
                return true;
            }
        }
        if source.to_string().contains("X11 操作超时") {
            return true;
        }
        current = source.source();
    }
    false
}

fn x11_map<E: std::error::Error + 'static>(context: &str, error: E) -> BtError {
    let kind = if error_is_timeout(&error) {
        BtErrorKind::Timeout
    } else {
        BtErrorKind::Io
    };
    BtError::new(kind, format!("X11 剪贴板{context}失败：{error}"))
}

fn x11_timeout(context: &str) -> BtError {
    BtError::new(BtErrorKind::Timeout, format!("X11 剪贴板{context}超时"))
}

fn wait_event_until<T>(
    context: &str,
    deadline: Instant,
    mut poll: impl FnMut() -> Result<Option<T>, BtError>,
) -> Result<T, BtError> {
    loop {
        if let Some(value) = poll()? {
            return Ok(value);
        }
        if Instant::now() >= deadline {
            return Err(x11_timeout(context));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn x11_commit_error(context: &str, error: impl std::error::Error + 'static, maybe_applied: bool) -> BtError {
    let error = x11_map(context, error);
    if maybe_applied {
        error.with_maybe_applied()
    } else {
        error
    }
}

fn connect_parsed(parsed: &ParsedDisplay) -> Result<(X11Connection, usize), BtError> {
    let screen = usize::from(parsed.screen);
    let mut last_error = None;
    for address in parsed.connect_instruction() {
        let connected = match &address {
            ConnectAddress::Hostname(host, port) => {
                let deadline = Instant::now() + X11_IO_TIMEOUT;
                let mut last = None;
                let mut connected = None;
                match (*host, *port).to_socket_addrs() {
                    Ok(addresses) => {
                        for socket_address in addresses {
                            let now = Instant::now();
                            if now >= deadline {
                                last = Some(io::Error::new(io::ErrorKind::TimedOut, "X11 操作超时"));
                                break;
                            }
                            match TcpStream::connect_timeout(&socket_address, deadline.saturating_duration_since(now)) {
                                Ok(stream) => match DefaultStream::from_tcp_stream(stream) {
                                    Ok(value) => {
                                        connected = Some(value);
                                        break;
                                    }
                                    Err(error) => last = Some(error),
                                },
                                Err(error) => {
                                    let timed_out = error.kind() == io::ErrorKind::TimedOut;
                                    last = Some(error);
                                    if timed_out {
                                        break;
                                    }
                                }
                            }
                        }
                        connected.ok_or_else(|| {
                            last.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "无可用地址"))
                        })
                    }
                    Err(error) => Err(error),
                }
            }
            _ => DefaultStream::connect(&address).map_err(|error| io::Error::new(error.kind(), error.to_string())),
        };
        let (stream, peer_address) = match connected {
            Ok(value) => value,
            Err(error) => {
                let mapped = x11_map("连接", error);
                if mapped.kind() == BtErrorKind::Timeout {
                    return Err(mapped);
                }
                last_error = Some(mapped.message().to_string());
                continue;
            }
        };
        let (family, address) = peer_address;
        let (auth_name, auth_data) = get_auth(family, &address, parsed.display)
            .ok()
            .flatten()
            .unwrap_or_default();
        match X11Connection::connect_to_stream_with_auth_info(BoundedStream::new(stream), screen, auth_name, auth_data)
        {
            Ok(connection) => return Ok((connection, screen)),
            Err(error) => {
                let mapped = x11_map("连接", error);
                if mapped.kind() == BtErrorKind::Timeout {
                    return Err(mapped);
                }
                last_error = Some(mapped.message().to_string());
            }
        }
    }
    Err(x11_unsupported(format!(
        "无法连接 X11：{}",
        last_error.unwrap_or_else(|| "无可用地址".to_string())
    )))
}

fn connect_x11() -> Result<(X11Connection, usize), BtError> {
    let parsed = parse_display(None).map_err(|error| x11_unsupported(format!("无法解析 DISPLAY：{error}")))?;
    connect_parsed(&parsed)
}

fn intern(connection: &X11Connection, name: &[u8]) -> Result<u32, BtError> {
    connection
        .intern_atom(false, name)
        .map_err(|error| x11_map("准备", error))?
        .reply()
        .map_err(|error| x11_map("准备", error))
        .map(|reply| reply.atom)
}

fn create_window(connection: &X11Connection, root: u32, mask: EventMask) -> Result<u32, BtError> {
    let window = connection.generate_id().map_err(|error| x11_map("准备", error))?;
    connection
        .create_window(
            0,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(mask),
        )
        .map_err(|error| x11_map("准备", error))?
        .ignore_error();
    connection.flush().map_err(|error| x11_map("准备", error))?;
    Ok(window)
}

fn destroy_owned_window(connection: &X11Connection, window: u32) {
    let _ = connection.destroy_window(window);
    let _ = connection.flush();
}

fn read_server_timestamp(connection: &X11Connection, window: u32) -> Result<u32, BtError> {
    let property = intern(connection, b"BT_CLIPBOARD_SERVER_TIME")?;
    connection
        .change_property8(PropMode::REPLACE, window, property, AtomEnum::STRING, &[])
        .map_err(|error| x11_map("读取服务器时间戳", error))?
        .ignore_error();
    connection.flush().map_err(|error| x11_map("读取服务器时间戳", error))?;
    let deadline = Instant::now() + X11_SERVER_TIME_TIMEOUT;
    wait_event_until("读取服务器时间戳", deadline, || {
        while let Some(event) = connection
            .poll_for_event()
            .map_err(|error| x11_map("读取服务器时间戳", error))?
        {
            if let Event::PropertyNotify(event) = event {
                if event.window == window && event.atom == property {
                    return Ok(Some(event.time));
                }
            }
        }
        Ok(None)
    })
}

struct Observer {
    connection: X11Connection,
    clipboard: u32,
    serial: u64,
}

impl Observer {
    fn open() -> Option<Self> {
        let (connection, screen) = connect_x11().ok()?;
        let root = connection.setup().roots.get(screen)?.root;
        connection.xfixes_query_version(5, 0).ok()?.reply().ok()?;
        let clipboard = intern(&connection, b"CLIPBOARD").ok()?;
        let mask = SelectionEventMask::SET_SELECTION_OWNER
            | SelectionEventMask::SELECTION_CLIENT_CLOSE
            | SelectionEventMask::SELECTION_WINDOW_DESTROY;
        connection
            .xfixes_select_selection_input(root, clipboard, mask)
            .ok()?
            .ignore_error();
        connection.flush().ok()?;
        Some(Self {
            connection,
            clipboard,
            serial: 1,
        })
    }

    fn current(&mut self) -> Option<u64> {
        self.connection.get_selection_owner(self.clipboard).ok()?.reply().ok()?;
        while self.connection.poll_for_event().ok()?.is_some() {
            self.serial = self.serial.wrapping_add(1);
        }
        Some(self.serial)
    }
}

/// 监听 X11 CLIPBOARD 选区，观察线程退出时释放 X11 连接。
pub(crate) fn revision() -> Option<u64> {
    thread_local! {
        static OBSERVER: RefCell<Option<Observer>> = RefCell::new(Observer::open());
    }
    OBSERVER.with(|observer| observer.borrow_mut().as_mut()?.current())
}

struct PropertyValue {
    type_atom: u32,
    format: u8,
    value: Vec<u8>,
    value32: Option<Vec<u32>>,
}

pub(crate) struct X11Clipboard {
    connection: X11Connection,
    screen: usize,
}

impl X11Clipboard {
    pub(crate) fn open() -> Result<Self, BtError> {
        let (connection, screen) = connect_x11()?;
        Ok(Self { connection, screen })
    }

    fn root(&self) -> Result<u32, BtError> {
        self.connection
            .setup()
            .roots
            .get(self.screen)
            .map(|screen| screen.root)
            .ok_or_else(|| x11_unsupported("X11 显示没有可用屏幕"))
    }

    fn atom(&self, name: &[u8]) -> Result<u32, BtError> {
        intern(&self.connection, name)
    }

    fn read_property_value(&self, window: u32, property: u32) -> Result<PropertyValue, BtError> {
        let reply = self
            .connection
            .get_property(false, window, property, AtomEnum::ANY, 0, GET_PROPERTY_LONG_LENGTH)
            .map_err(|error| x11_map("读取", error))?
            .reply()
            .map_err(|error| x11_map("读取", error))?;
        if reply.bytes_after != 0 || reply.value.len() > MAX_CLIPBOARD_BYTES {
            return Err(BtError::invalid("剪贴板属性超过 64MB 上限"));
        }
        let value32 = if reply.format == 32 {
            reply.value32().map(|values| values.collect())
        } else {
            None
        };
        Ok(PropertyValue {
            type_atom: reply.type_,
            format: reply.format,
            value: reply.value,
            value32,
        })
    }

    fn wait_selection_notify(
        &self,
        window: u32,
        selection: u32,
        target: u32,
        deadline: Instant,
    ) -> Result<u32, BtError> {
        wait_event_until("读取", deadline, || {
            while let Some(event) = self
                .connection
                .poll_for_event()
                .map_err(|error| x11_map("读取", error))?
            {
                if let Event::SelectionNotify(event) = event {
                    if event.requestor == window && event.selection == selection && event.target == target {
                        return Ok(Some(event.property));
                    }
                }
            }
            Ok(None)
        })
    }

    fn wait_property_notify(&self, window: u32, property: u32, deadline: Instant) -> Result<(), BtError> {
        wait_event_until("读取", deadline, || {
            while let Some(event) = self
                .connection
                .poll_for_event()
                .map_err(|error| x11_map("读取", error))?
            {
                if let Event::PropertyNotify(event) = event {
                    if event.window == window && event.atom == property {
                        return Ok(Some(()));
                    }
                }
            }
            Ok(None)
        })
    }

    fn request_selection_data(
        &self,
        window: u32,
        selection: u32,
        target: u32,
        property: u32,
        deadline: Instant,
    ) -> Result<Vec<u8>, BtError> {
        self.connection
            .convert_selection(window, selection, target, property, x11rb::CURRENT_TIME)
            .map_err(|error| x11_map("读取", error))?
            .ignore_error();
        self.connection.flush().map_err(|error| x11_map("读取", error))?;
        let notify_property = self.wait_selection_notify(window, selection, target, deadline)?;
        if notify_property == x11rb::NONE {
            return Err(BtError::new(BtErrorKind::Io, "X11 剪贴板读取失败：所有者未返回数据"));
        }
        let incr_atom = self.atom(b"INCR")?;
        let first = self.read_property_value(window, notify_property)?;
        if first.type_atom == incr_atom {
            let _ = self.connection.delete_property(window, notify_property);
            let _ = self.connection.flush();
            let mut data = Vec::new();
            loop {
                self.wait_property_notify(window, notify_property, deadline)?;
                let chunk = self.read_property_value(window, notify_property)?;
                let _ = self.connection.delete_property(window, notify_property);
                let _ = self.connection.flush();
                if chunk.format != 8 {
                    return Err(BtError::invalid("X11 INCR 剪贴板格式不受支持"));
                }
                if chunk.value.is_empty() {
                    break;
                }
                if data.len() + chunk.value.len() > MAX_CLIPBOARD_BYTES {
                    return Err(BtError::invalid("剪贴板内容超过 64MB 上限"));
                }
                data.extend(chunk.value);
                if Instant::now() >= deadline {
                    return Err(x11_timeout("读取"));
                }
            }
            Ok(data)
        } else {
            let _ = self.connection.delete_property(window, notify_property);
            let _ = self.connection.flush();
            if first.format != 8 {
                return Err(BtError::new(
                    BtErrorKind::Io,
                    "X11 剪贴板读取失败：属性格式不是 8 位字节",
                ));
            }
            Ok(first.value)
        }
    }

    fn clipboard_atom(&self) -> Result<u32, BtError> {
        self.atom(b"CLIPBOARD")
    }

    fn read_target(&self, selection: u32, target_name: &str) -> Result<Vec<u8>, BtError> {
        let root = self.root()?;
        let target = self.atom(target_name.as_bytes())?;
        let property = self.atom(b"BT_CLIPBOARD_DATA")?;
        let window = create_window(&self.connection, root, EventMask::PROPERTY_CHANGE)?;
        let deadline = Instant::now() + X11_READ_TIMEOUT;
        let result = self.request_selection_data(window, selection, target, property, deadline);
        destroy_owned_window(&self.connection, window);
        result
    }

    pub(crate) fn targets(&self) -> Result<Vec<String>, BtError> {
        let clipboard = self.clipboard_atom()?;
        let owner = self
            .connection
            .get_selection_owner(clipboard)
            .map_err(|error| x11_map("读取", error))?
            .reply()
            .map_err(|error| x11_map("读取", error))?
            .owner;
        if owner == x11rb::NONE {
            return Ok(Vec::new());
        }
        let root = self.root()?;
        let targets_atom = self.atom(b"TARGETS")?;
        let property = self.atom(b"BT_CLIPBOARD_TARGETS")?;
        let window = create_window(&self.connection, root, EventMask::PROPERTY_CHANGE)?;
        let deadline = Instant::now() + X11_READ_TIMEOUT;
        let result = (|| -> Result<Vec<String>, BtError> {
            self.connection
                .convert_selection(window, clipboard, targets_atom, property, x11rb::CURRENT_TIME)
                .map_err(|error| x11_map("读取", error))?
                .ignore_error();
            self.connection.flush().map_err(|error| x11_map("读取", error))?;
            let notify_property = self.wait_selection_notify(window, clipboard, targets_atom, deadline)?;
            if notify_property == x11rb::NONE {
                return Err(BtError::new(BtErrorKind::Io, "X11 剪贴板读取失败：无法查询 TARGETS"));
            }
            let value = self.read_property_value(window, notify_property)?;
            let _ = self.connection.delete_property(window, notify_property);
            let _ = self.connection.flush();
            let atoms = value
                .value32
                .ok_or_else(|| BtError::new(BtErrorKind::Io, "X11 剪贴板读取失败：TARGETS 格式非法"))?;
            if atoms.len() > MAX_TARGETS {
                return Err(BtError::new(BtErrorKind::Io, "X11 剪贴板读取失败：TARGETS 数量超限"));
            }
            let mut names = Vec::with_capacity(atoms.len());
            for atom in atoms {
                if Instant::now() >= deadline {
                    return Err(x11_timeout("读取"));
                }
                let reply = self
                    .connection
                    .get_atom_name(atom)
                    .map_err(|error| x11_map("读取", error))?
                    .reply()
                    .map_err(|error| x11_map("读取", error))?;
                let name = String::from_utf8(reply.name)
                    .map_err(|_| BtError::new(BtErrorKind::Io, "X11 剪贴板读取失败：TARGETS 编码非法"))?;
                names.push(name);
            }
            Ok(names)
        })();
        destroy_owned_window(&self.connection, window);
        result
    }

    pub(crate) fn read_files(&self, targets: &[String]) -> Result<Vec<PathBuf>, BtError> {
        let (target_name, gnome) = if targets.iter().any(|target| target == "text/uri-list") {
            ("text/uri-list", false)
        } else if targets.iter().any(|target| target == "x-special/gnome-copied-files") {
            ("x-special/gnome-copied-files", true)
        } else {
            return Err(BtError::new(BtErrorKind::Io, "X11 剪贴板读取失败：缺少文件列表 target"));
        };
        let clipboard = self.clipboard_atom()?;
        let data = self.read_target(clipboard, target_name)?;
        let paths = parse_file_uri_list(&data, gnome)?;
        if paths.is_empty() {
            return Err(BtError::new(BtErrorKind::Io, "X11 剪贴板文件列表为空"));
        }
        Ok(paths)
    }

    pub(crate) fn read_text(&self, targets: &[String]) -> Result<String, BtError> {
        let mime = select_plain_text_mime(targets)
            .ok_or_else(|| BtError::new(BtErrorKind::Io, "X11 剪贴板读取失败：缺少可读纯文本 target"))?;
        let clipboard = self.clipboard_atom()?;
        let data = self.read_target(clipboard, mime)?;
        decode_text_bytes(mime, &data)
    }

    pub(crate) fn read_image(&self, targets: &[String]) -> Result<Option<Vec<u8>>, BtError> {
        if !targets.iter().any(|target| target == "image/png") {
            return Ok(None);
        }
        let clipboard = self.clipboard_atom()?;
        let data = self.read_target(clipboard, "image/png")?;
        Ok(Some(data))
    }
}

fn select_plain_text_mime(targets: &[String]) -> Option<&'static str> {
    const PRIORITY: [&str; 7] = [
        "UTF8_STRING",
        "text/plain;charset=utf-8",
        "text/plain;charset=UTF-8",
        "text/plain",
        "TEXT",
        "STRING",
        "COMPOUND_TEXT",
    ];
    PRIORITY
        .into_iter()
        .find(|mime| targets.iter().any(|target| target == mime))
}

fn decode_text_bytes(mime: &str, bytes: &[u8]) -> Result<String, BtError> {
    if mime == "STRING" {
        return Ok(bytes.iter().map(|byte| char::from(*byte)).collect());
    }
    match String::from_utf8(bytes.to_vec()) {
        Ok(text) => Ok(text),
        Err(_) if matches!(mime, "TEXT" | "COMPOUND_TEXT") => Ok(bytes.iter().map(|byte| char::from(*byte)).collect()),
        Err(_) => Err(BtError::new(BtErrorKind::Io, "X11 剪贴板文本编码非法")),
    }
}

fn parse_file_uri_list(bytes: &[u8], gnome: bool) -> Result<Vec<PathBuf>, BtError> {
    let mut paths = Vec::new();
    for raw_line in bytes.split(|byte| *byte == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        if gnome && (line == b"copy" || line == b"cut") {
            continue;
        }
        let Some(encoded) = line.strip_prefix(b"file://") else {
            continue;
        };
        let decoded = percent_decode(encoded)?;
        let path =
            String::from_utf8(decoded).map_err(|_| BtError::new(BtErrorKind::Io, "X11 剪贴板文件 URI 编码非法"))?;
        paths.push(PathBuf::from(path));
    }
    Ok(paths)
}

fn percent_decode(bytes: &[u8]) -> Result<Vec<u8>, BtError> {
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err(BtError::new(BtErrorKind::Io, "X11 剪贴板文件 URI 百分号编码非法"));
            }
            let high = hex_value(bytes[index + 1])
                .ok_or_else(|| BtError::new(BtErrorKind::Io, "X11 剪贴板文件 URI 百分号编码非法"))?;
            let low = hex_value(bytes[index + 2])
                .ok_or_else(|| BtError::new(BtErrorKind::Io, "X11 剪贴板文件 URI 百分号编码非法"))?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    Ok(decoded)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

struct PreparedSelectionSession {
    connection: X11Connection,
    window: u32,
    clipboard: u32,
    targets_atom: u32,
    timestamp_atom: u32,
    server_time: u32,
    entries: Vec<(u32, Vec<u8>)>,
}

impl PreparedSelectionSession {
    fn prepare(targets: Vec<(String, Vec<u8>)>) -> Result<Self, BtError> {
        let (connection, screen) = connect_x11()?;
        let root = connection
            .setup()
            .roots
            .get(screen)
            .map(|screen| screen.root)
            .ok_or_else(|| x11_unsupported("X11 显示没有可用屏幕"))?;
        let clipboard = intern(&connection, b"CLIPBOARD")?;
        let targets_atom = intern(&connection, b"TARGETS")?;
        let timestamp_atom = intern(&connection, b"TIMESTAMP")?;
        let mut entries = Vec::with_capacity(targets.len());
        for (mime, bytes) in targets {
            if mime.is_empty() {
                return Err(BtError::invalid("剪贴板目标格式为空"));
            }
            let atom = intern(&connection, mime.as_bytes())?;
            entries.push((atom, bytes));
        }
        let window = create_window(&connection, root, EventMask::PROPERTY_CHANGE)?;
        let server_time = read_server_timestamp(&connection, window)?;
        Ok(Self {
            connection,
            window,
            clipboard,
            targets_atom,
            timestamp_atom,
            server_time,
            entries,
        })
    }

    fn prepared_timestamp(&self) -> u32 {
        self.server_time
    }

    fn take_ownership(&mut self, cancel: &CancelToken, timestamp: u32) -> Result<(), BtError> {
        if cancel.is_canceled() {
            return Err(commit_error(BtErrorKind::Canceled, false));
        }
        self.connection
            .set_selection_owner(self.window, self.clipboard, timestamp)
            .map_err(|error| x11_commit_error("写入", error, false))?
            .ignore_error();
        self.connection
            .flush()
            .map_err(|error| x11_commit_error("写入", error, true))?;
        let owner = self
            .connection
            .get_selection_owner(self.clipboard)
            .map_err(|error| x11_commit_error("确认选区", error, true))?
            .reply()
            .map_err(|error| x11_commit_error("确认选区", error, true))?
            .owner;
        if owner != self.window {
            return Err(BtError::busy("剪贴板已更新"));
        }
        Ok(())
    }
}

trait OwnerSession: Send + 'static {
    fn on_prepared(&mut self) {}

    fn before_takeover(&mut self) {}

    fn prepared_timestamp(&self) -> u32;

    fn take_ownership(&mut self, cancel: &CancelToken, timestamp: u32) -> Result<(), BtError>;

    fn serve(self);

    fn destroy(self);
}

impl OwnerSession for PreparedSelectionSession {
    fn prepared_timestamp(&self) -> u32 {
        PreparedSelectionSession::prepared_timestamp(self)
    }

    fn take_ownership(&mut self, cancel: &CancelToken, timestamp: u32) -> Result<(), BtError> {
        PreparedSelectionSession::take_ownership(self, cancel, timestamp)
    }

    fn serve(self) {
        let _ = serve_selection(
            &self.connection,
            self.window,
            self.clipboard,
            self.targets_atom,
            self.timestamp_atom,
            self.server_time,
            &self.entries,
        );
        destroy_owned_window(&self.connection, self.window);
    }

    fn destroy(self) {
        destroy_owned_window(&self.connection, self.window);
    }
}

/// 在准备阶段预建 X11 资源并启动待提交线程，提交阶段只发送夺权命令。
pub(crate) struct PreparedSelection {
    owner: PreparedOwner<PreparedSelectionSession>,
}

impl PreparedSelection {
    pub(crate) fn prepare(targets: Vec<(String, Vec<u8>)>) -> Result<Self, BtError> {
        let session = PreparedSelectionSession::prepare(targets)?;
        let owner = PreparedOwner::spawn(session)?;
        Ok(Self { owner })
    }

    pub(crate) fn discard(self) {
        self.owner.discard();
    }

    pub(crate) fn commit(self, cancel: &CancelToken, timeout: Duration) -> Result<(), BtError> {
        self.owner.commit(cancel, timeout)
    }
}

enum OwnerCommand {
    Commit {
        cancel: CancelToken,
        control: Arc<OwnershipControl>,
        result: SyncSender<Result<(), BtError>>,
    },
}

struct PreparedOwner<S: OwnerSession> {
    command_tx: Option<Sender<OwnerCommand>>,
    handle: Option<JoinHandle<()>>,
    marker: PhantomData<S>,
}

impl<S: OwnerSession> PreparedOwner<S> {
    fn spawn(session: S) -> Result<Self, BtError> {
        let (command_tx, command_rx) = channel();
        let handle = std::thread::Builder::new()
            .name("bt-x11-clipboard".into())
            .spawn(move || owner_worker(session, command_rx))
            .map_err(|error| BtError::new(BtErrorKind::Io, format!("X11 提交线程启动失败：{error}")))?;
        Ok(Self {
            command_tx: Some(command_tx),
            handle: Some(handle),
            marker: PhantomData,
        })
    }

    fn discard(mut self) {
        self.command_tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    fn commit(mut self, cancel: &CancelToken, timeout: Duration) -> Result<(), BtError> {
        if cancel.is_canceled() {
            self.discard();
            return Err(commit_error(BtErrorKind::Canceled, false));
        }
        let effective = cancel.child();
        let control = Arc::new(OwnershipControl::new());
        let (result_tx, result_rx) = sync_channel(1);
        let Some(command_tx) = self.command_tx.take() else {
            self.discard();
            return Err(commit_error(BtErrorKind::Io, false));
        };
        if command_tx
            .send(OwnerCommand::Commit {
                cancel: effective.clone(),
                control: control.clone(),
                result: result_tx,
            })
            .is_err()
        {
            let _ = self.handle.take();
            return Err(commit_error(BtErrorKind::Io, false));
        }
        let _ = self.handle.take();
        let deadline = Instant::now().checked_add(timeout).unwrap_or_else(Instant::now);
        loop {
            if effective.is_canceled() {
                if let Ok(result) = result_rx.try_recv() {
                    return result;
                }
                let outcome = control.abort_during_commit();
                let maybe_applied = outcome == AbortOutcome::AfterSend;
                return match result_rx.recv_timeout(X11_CLEANUP_WAIT) {
                    Ok(result) => result,
                    Err(_) => Err(commit_error(BtErrorKind::Canceled, maybe_applied)),
                };
            }
            let now = Instant::now();
            if now >= deadline {
                if let Ok(result) = result_rx.try_recv() {
                    return result;
                }
                effective.cancel();
                let outcome = control.abort_during_commit();
                return match outcome {
                    AbortOutcome::BeforeSend => match result_rx.recv_timeout(X11_CLEANUP_WAIT) {
                        Ok(result) => result,
                        Err(_) => Err(commit_error(BtErrorKind::Timeout, false)),
                    },
                    AbortOutcome::AfterSend => Err(commit_error(BtErrorKind::Timeout, true)),
                };
            }
            let wait = (deadline - now).min(COMMIT_POLL_INTERVAL);
            match result_rx.recv_timeout(wait) {
                Ok(result) => return result,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    let outcome = control.abort_during_commit();
                    let maybe_applied = outcome == AbortOutcome::AfterSend;
                    return Err(commit_error(BtErrorKind::Io, maybe_applied));
                }
            }
        }
    }
}

impl<S: OwnerSession> Drop for PreparedOwner<S> {
    fn drop(&mut self) {
        self.command_tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn owner_worker<S: OwnerSession>(mut session: S, command_rx: Receiver<OwnerCommand>) {
    session.on_prepared();
    match command_rx.recv() {
        Ok(OwnerCommand::Commit {
            cancel,
            control,
            result,
        }) => run_owner_session(session, control, cancel, result),
        Err(_) => session.destroy(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OwnershipPhase {
    Prepared,
    Sending,
    Owned,
    FailedNotSent,
    FailedMaybeSent,
    CanceledBeforeSend,
}

struct OwnershipState {
    phase: OwnershipPhase,
    cancel_requested: bool,
}

struct OwnershipControl {
    state: Mutex<OwnershipState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AbortOutcome {
    BeforeSend,
    AfterSend,
}

impl OwnershipControl {
    fn new() -> Self {
        Self {
            state: Mutex::new(OwnershipState {
                phase: OwnershipPhase::Prepared,
                cancel_requested: false,
            }),
        }
    }

    fn begin_takeover(&self, cancel: &CancelToken) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if cancel.is_canceled() || state.phase != OwnershipPhase::Prepared {
            state.phase = OwnershipPhase::CanceledBeforeSend;
            return false;
        }
        state.phase = OwnershipPhase::Sending;
        true
    }

    fn finish_takeover_ok(&self) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if state.cancel_requested || state.phase == OwnershipPhase::CanceledBeforeSend {
            state.phase = OwnershipPhase::FailedMaybeSent;
            return false;
        }
        state.phase = OwnershipPhase::Owned;
        true
    }

    fn finish_takeover_error(&self, maybe_applied: bool) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.phase = if maybe_applied {
            OwnershipPhase::FailedMaybeSent
        } else {
            OwnershipPhase::FailedNotSent
        };
    }

    fn abort_during_commit(&self) -> AbortOutcome {
        let Ok(mut state) = self.state.lock() else {
            return AbortOutcome::AfterSend;
        };
        match state.phase {
            OwnershipPhase::Prepared => {
                state.phase = OwnershipPhase::CanceledBeforeSend;
                AbortOutcome::BeforeSend
            }
            OwnershipPhase::Sending | OwnershipPhase::Owned | OwnershipPhase::FailedMaybeSent => {
                state.cancel_requested = true;
                AbortOutcome::AfterSend
            }
            OwnershipPhase::FailedNotSent | OwnershipPhase::CanceledBeforeSend => {
                state.cancel_requested = true;
                AbortOutcome::BeforeSend
            }
        }
    }
}

fn commit_error(kind: BtErrorKind, maybe_applied: bool) -> BtError {
    let message = match kind {
        BtErrorKind::Canceled => "剪贴板写入已取消",
        BtErrorKind::Timeout => "剪贴板写入超时",
        _ => "剪贴板写入失败",
    };
    let error = BtError::new(kind, message);
    if maybe_applied {
        error.with_maybe_applied()
    } else {
        error
    }
}

fn run_owner_session<S: OwnerSession>(
    mut session: S,
    control: Arc<OwnershipControl>,
    cancel: CancelToken,
    result_tx: SyncSender<Result<(), BtError>>,
) {
    let timestamp = session.prepared_timestamp();
    session.before_takeover();
    if !control.begin_takeover(&cancel) {
        session.destroy();
        let _ = result_tx.send(Err(commit_error(BtErrorKind::Canceled, false)));
        return;
    }
    match session.take_ownership(&cancel, timestamp) {
        Ok(()) => {
            if !control.finish_takeover_ok() {
                session.destroy();
                let _ = result_tx.send(Err(commit_error(BtErrorKind::Canceled, true)));
                return;
            }
            let _ = result_tx.send(Ok(()));
            session.serve();
        }
        Err(error) => {
            let maybe_applied = error.maybe_applied();
            control.finish_takeover_error(maybe_applied);
            session.destroy();
            let _ = result_tx.send(Err(error));
        }
    }
}

fn change_property_ok(
    result: Result<x11rb::cookie::VoidCookie<'_, X11Connection>, x11rb::errors::ConnectionError>,
) -> bool {
    match result {
        Ok(cookie) => {
            cookie.ignore_error();
            true
        }
        Err(_) => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn serve_selection(
    connection: &X11Connection,
    window: u32,
    clipboard: u32,
    targets_atom: u32,
    timestamp_atom: u32,
    server_time: u32,
    entries: &[(u32, Vec<u8>)],
) -> Result<(), ()> {
    let mut target_atoms = vec![targets_atom, timestamp_atom];
    target_atoms.extend(entries.iter().map(|(atom, _)| *atom));
    loop {
        while let Some(event) = connection.poll_for_event().map_err(|_| ())? {
            match event {
                Event::SelectionRequest(request) if request.selection == clipboard => {
                    let property = if request.property == x11rb::NONE {
                        request.target
                    } else {
                        request.property
                    };
                    let changed = if request.target == targets_atom {
                        change_property_ok(connection.change_property32(
                            PropMode::REPLACE,
                            request.requestor,
                            property,
                            AtomEnum::ATOM,
                            &target_atoms,
                        ))
                    } else if request.target == timestamp_atom {
                        change_property_ok(connection.change_property32(
                            PropMode::REPLACE,
                            request.requestor,
                            property,
                            AtomEnum::INTEGER,
                            &[server_time],
                        ))
                    } else if let Some((_, data)) = entries.iter().find(|(atom, _)| *atom == request.target) {
                        change_property_ok(connection.change_property8(
                            PropMode::REPLACE,
                            request.requestor,
                            property,
                            request.target,
                            data,
                        ))
                    } else {
                        false
                    };
                    let reply_property = if changed { property } else { x11rb::NONE };
                    let notify = SelectionNotifyEvent {
                        response_type: SELECTION_NOTIFY_EVENT,
                        sequence: 0,
                        time: request.time,
                        requestor: request.requestor,
                        selection: request.selection,
                        target: request.target,
                        property: reply_property,
                    };
                    let _ = connection.send_event(false, request.requestor, EventMask::NO_EVENT, notify);
                    let _ = connection.flush();
                }
                Event::SelectionClear(clear) if clear.owner == window && clear.selection == clipboard => {
                    return Ok(());
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::{Clipboard, ClipboardContent, SystemClipboard};

    #[test]
    #[ignore = "需要专用 Xvfb，测试会修改该虚拟桌面的剪贴板"]
    fn isolated_x11_copy_and_paste() {
        let display = std::env::var("BT_TEST_XVFB").expect("仅在隔离显示器中运行");
        assert_eq!(std::env::var("DISPLAY").as_deref(), Ok(display.as_str()));
        let clipboard = SystemClipboard;
        let mut last = crate::clipboard::revision().unwrap();
        for _ in 0..12 {
            let text = "重复复制 🖇".to_string();
            clipboard.set(ClipboardContent::Text(text.clone())).unwrap();
            let after_write = crate::clipboard::revision().unwrap();
            assert_ne!(after_write, last);
            assert!(clipboard.get_paths().unwrap().is_empty());
            assert_eq!(clipboard.get_text().unwrap(), Some(text));
            assert_eq!(crate::clipboard::revision(), Some(after_write));
            last = after_write;
        }
        let files = vec![std::env::current_exe().unwrap()];
        clipboard.set(ClipboardContent::Paths(files.clone())).unwrap();
        assert_ne!(crate::clipboard::revision(), Some(last));
        assert_eq!(clipboard.get_paths().unwrap(), files);
    }

    #[derive(Default)]
    struct FakeLog {
        prepared: Mutex<usize>,
        takeovers: Mutex<usize>,
        destroyed: Mutex<usize>,
        served: Mutex<usize>,
        takeover_timestamp: Mutex<Option<u32>>,
    }

    struct FakeSession {
        log: Arc<FakeLog>,
        owner: Option<Arc<Mutex<Option<u8>>>>,
        prepared_tx: Option<Sender<()>>,
        before_tx: Option<Sender<()>>,
        before_release: Option<Receiver<()>>,
        before_action: Option<Box<dyn FnOnce() + Send>>,
        ownership_entered_tx: Option<Sender<()>>,
        ownership_gate: Option<Receiver<()>>,
        started_tx: Option<Sender<()>>,
        release: Option<Receiver<()>>,
        timestamp: u32,
        foreign_owner: Option<u8>,
        result: Option<Result<(), BtError>>,
    }

    impl FakeSession {
        fn new(log: Arc<FakeLog>) -> Self {
            Self {
                log,
                owner: None,
                prepared_tx: None,
                before_tx: None,
                before_release: None,
                before_action: None,
                ownership_entered_tx: None,
                ownership_gate: None,
                started_tx: None,
                release: None,
                timestamp: 0x1234_5678,
                foreign_owner: None,
                result: Some(Ok(())),
            }
        }
    }

    impl OwnerSession for FakeSession {
        fn on_prepared(&mut self) {
            *self.log.prepared.lock().unwrap() += 1;
            if let Some(tx) = self.prepared_tx.take() {
                let _ = tx.send(());
            }
        }

        fn before_takeover(&mut self) {
            if let Some(tx) = self.before_tx.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.before_release.take() {
                let _ = rx.recv();
            }
            if let Some(action) = self.before_action.take() {
                action();
            }
        }

        fn prepared_timestamp(&self) -> u32 {
            self.timestamp
        }

        fn take_ownership(&mut self, cancel: &CancelToken, timestamp: u32) -> Result<(), BtError> {
            if let Some(tx) = self.ownership_entered_tx.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.ownership_gate.take() {
                let _ = rx.recv();
            }
            if cancel.is_canceled() {
                return Err(commit_error(BtErrorKind::Canceled, false));
            }
            *self.log.takeover_timestamp.lock().unwrap() = Some(timestamp);
            *self.log.takeovers.lock().unwrap() += 1;
            if let Some(owner) = self.owner.as_ref() {
                *owner.lock().unwrap() = Some(self.foreign_owner.unwrap_or(1));
            }
            if self.foreign_owner.is_some() {
                return Err(BtError::busy("剪贴板已更新"));
            }
            if let Some(tx) = self.started_tx.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release.take() {
                let _ = rx.recv();
            }
            self.result.take().unwrap_or(Ok(()))
        }

        fn serve(self) {
            *self.log.served.lock().unwrap() += 1;
        }

        fn destroy(self) {
            *self.log.destroyed.lock().unwrap() += 1;
            if let Some(owner) = self.owner.as_ref() {
                let mut state = owner.lock().unwrap();
                if *state == Some(1) {
                    *state = None;
                }
            }
        }
    }

    fn commit_session(session: FakeSession, cancel: &CancelToken, timeout: Duration) -> Result<(), BtError> {
        let owner = PreparedOwner::spawn(session)?;
        owner.commit(cancel, timeout)
    }

    #[test]
    fn prepared_worker_starts_before_commit_and_discard_destroys_owned_window() {
        let log = Arc::new(FakeLog::default());
        let (prepared_tx, prepared_rx) = channel();
        let session = FakeSession {
            prepared_tx: Some(prepared_tx),
            ..FakeSession::new(log.clone())
        };
        let owner = PreparedOwner::spawn(session).unwrap();
        prepared_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("工作线程必须在最终核对前完成准备并等待提交");
        assert_eq!(*log.prepared.lock().unwrap(), 1);
        assert_eq!(*log.destroyed.lock().unwrap(), 0);
        owner.discard();
        assert_eq!(*log.destroyed.lock().unwrap(), 1);
        assert_eq!(*log.takeovers.lock().unwrap(), 0);
    }

    #[test]
    fn canceled_before_takeover_never_sends_selection_owner() {
        let log = Arc::new(FakeLog::default());
        let cancel = CancelToken::new();
        cancel.cancel();
        let error = commit_session(FakeSession::new(log.clone()), &cancel, Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        assert!(!error.maybe_applied());
        assert_eq!(*log.takeovers.lock().unwrap(), 0);
        assert_eq!(*log.destroyed.lock().unwrap(), 1);

        let control = OwnershipControl::new();
        assert_eq!(control.abort_during_commit(), AbortOutcome::BeforeSend);
        assert!(!control.begin_takeover(&CancelToken::new()));
    }

    #[test]
    fn live_cancel_predicate_blocks_takeover_at_commit_point() {
        let log = Arc::new(FakeLog::default());
        let armed = Arc::new(AtomicBool::new(false));
        let check = {
            let armed = armed.clone();
            Arc::new(move || armed.load(Ordering::SeqCst)) as WriteCancelCheck
        };
        let cancel = CancelToken::from_check(&check);
        armed.store(true, Ordering::SeqCst);
        let error = commit_session(FakeSession::new(log.clone()), &cancel, Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        assert!(!error.maybe_applied());
        assert_eq!(*log.takeovers.lock().unwrap(), 0);
        assert_eq!(*log.destroyed.lock().unwrap(), 1);
    }

    #[test]
    fn cancel_flipped_before_takeover_blocks_selection_owner() {
        let log = Arc::new(FakeLog::default());
        let armed = Arc::new(AtomicBool::new(false));
        let check = {
            let armed = armed.clone();
            Arc::new(move || armed.load(Ordering::SeqCst)) as WriteCancelCheck
        };
        let action_armed = armed.clone();
        let session = FakeSession {
            before_action: Some(Box::new(move || action_armed.store(true, Ordering::SeqCst))),
            ..FakeSession::new(log.clone())
        };
        let error = commit_session(session, &CancelToken::from_check(&check), Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        assert!(!error.maybe_applied());
        assert_eq!(
            *log.takeovers.lock().unwrap(),
            0,
            "夺权点前取消不得发送 SetSelectionOwner"
        );
        assert_eq!(*log.destroyed.lock().unwrap(), 1);
    }

    #[test]
    fn cancel_while_waiting_before_takeover_waits_for_destroy_and_prevents_late_grab() {
        let log = Arc::new(FakeLog::default());
        let (before_tx, before_rx) = channel();
        let (release_tx, release_rx) = channel();
        let (done_tx, done_rx) = channel();
        let session = FakeSession {
            before_tx: Some(before_tx),
            before_release: Some(release_rx),
            ..FakeSession::new(log.clone())
        };
        let cancel = CancelToken::new();
        let cancel_thread = cancel.clone();
        let commit_thread = std::thread::spawn(move || {
            let started = Instant::now();
            let result = commit_session(session, &cancel, Duration::from_secs(2));
            let _ = done_tx.send(());
            (started.elapsed(), result)
        });
        before_rx.recv().unwrap();
        cancel_thread.cancel();
        assert!(
            done_rx.recv_timeout(Duration::from_millis(60)).is_err(),
            "取消路径必须等待工作线程销毁自有窗口后才能返回"
        );
        let _ = release_tx.send(());
        let (elapsed, result) = commit_thread.join().unwrap();
        let error = result.unwrap_err();
        assert!(elapsed < Duration::from_secs(1));
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        assert!(!error.maybe_applied());
        assert_eq!(*log.destroyed.lock().unwrap(), 1, "返回结果前必须已销毁窗口");
        assert_eq!(*log.takeovers.lock().unwrap(), 0, "取消后不得迟到夺权");
    }

    #[test]
    fn timeout_after_takeover_started_is_maybe_applied_and_only_destroys_owned_window() {
        let log = Arc::new(FakeLog::default());
        let owner_state = Arc::new(Mutex::new(None));
        let (started_tx, started_rx) = channel();
        let (release_tx, release_rx) = channel();
        let session = FakeSession {
            owner: Some(owner_state.clone()),
            started_tx: Some(started_tx),
            release: Some(release_rx),
            ..FakeSession::new(log.clone())
        };
        let started = Instant::now();
        let error = commit_session(session, &CancelToken::new(), Duration::from_millis(80)).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        assert!(error.maybe_applied(), "已发出夺权后的不确定超时必须标记 maybe_applied");
        assert!(started_rx.recv_timeout(Duration::from_secs(1)).is_ok());
        assert_eq!(*log.takeovers.lock().unwrap(), 1);
        *owner_state.lock().unwrap() = Some(2);
        let _ = release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(1);
        while *log.destroyed.lock().unwrap() == 0 {
            assert!(Instant::now() < deadline, "取消后未销毁自有窗口");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            *owner_state.lock().unwrap(),
            Some(2),
            "清理只销毁自有窗口，不可误清其他客户端已接管的新选区所有者"
        );
    }

    #[test]
    fn takeover_uses_prepared_server_timestamp_not_current_time() {
        let log = Arc::new(FakeLog::default());
        let session = FakeSession {
            timestamp: 0x0BAD_5EED,
            ..FakeSession::new(log.clone())
        };
        commit_session(session, &CancelToken::new(), Duration::from_secs(1)).unwrap();
        assert_eq!(
            *log.takeover_timestamp.lock().unwrap(),
            Some(0x0BAD_5EED),
            "夺权必须使用准备阶段读取的服务器时间戳"
        );
        assert_ne!(
            *log.takeover_timestamp.lock().unwrap(),
            Some(x11rb::CURRENT_TIME),
            "不得以 CURRENT_TIME 夺权覆盖核对后的外部新复制"
        );
    }

    #[test]
    fn ownership_mismatch_is_unapplied_failure_and_destroy_finishes_before_result() {
        let log = Arc::new(FakeLog::default());
        let owner_state = Arc::new(Mutex::new(None));
        let session = FakeSession {
            owner: Some(owner_state.clone()),
            foreign_owner: Some(2),
            ..FakeSession::new(log.clone())
        };
        let error = commit_session(session, &CancelToken::new(), Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Busy);
        assert!(error.message().contains("剪贴板已更新"));
        assert!(!error.maybe_applied(), "未成为所有者不得标记可能已生效");
        assert_eq!(*log.destroyed.lock().unwrap(), 1, "返回结果前必须已销毁自有窗口");
        assert_eq!(
            *owner_state.lock().unwrap(),
            Some(2),
            "外部占有的新选区不得被清理动作清除"
        );
    }

    #[test]
    fn cancel_before_takeover_destroys_owned_window_before_returning_result() {
        let log = Arc::new(FakeLog::default());
        let armed = Arc::new(AtomicBool::new(false));
        let check = {
            let armed = armed.clone();
            Arc::new(move || armed.load(Ordering::SeqCst)) as WriteCancelCheck
        };
        let action_armed = armed.clone();
        let session = FakeSession {
            before_action: Some(Box::new(move || action_armed.store(true, Ordering::SeqCst))),
            ..FakeSession::new(log.clone())
        };
        let error = commit_session(session, &CancelToken::from_check(&check), Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        assert!(!error.maybe_applied());
        assert_eq!(*log.destroyed.lock().unwrap(), 1, "取消结果返回时自有窗口必须已销毁");
        assert_eq!(*log.takeovers.lock().unwrap(), 0);
    }

    #[test]
    fn text_write_takeover_uses_prepared_timestamp_and_foreign_owner_is_unapplied() {
        let log = Arc::new(FakeLog::default());
        let owner_state = Arc::new(Mutex::new(None));
        let session = FakeSession {
            owner: Some(owner_state.clone()),
            timestamp: 0x1357_2468,
            foreign_owner: Some(2),
            ..FakeSession::new(log.clone())
        };
        let error = commit_session(session, &CancelToken::new(), Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Busy);
        assert!(!error.maybe_applied(), "外部抢先后未生效失败不得标记可能已生效");
        assert_eq!(*log.takeover_timestamp.lock().unwrap(), Some(0x1357_2468));
        assert_ne!(*log.takeover_timestamp.lock().unwrap(), Some(x11rb::CURRENT_TIME));
        assert_eq!(*log.destroyed.lock().unwrap(), 1, "结果返回前必须销毁自有窗口");
        assert_eq!(*owner_state.lock().unwrap(), Some(2));
    }

    #[test]
    fn ownership_control_distinguishes_before_send_and_uncertain_after_send() {
        let control = OwnershipControl::new();
        let canceled = CancelToken::new();
        canceled.cancel();
        assert!(!control.begin_takeover(&canceled));
        assert_eq!(control.abort_during_commit(), AbortOutcome::BeforeSend);

        let control = OwnershipControl::new();
        assert!(control.begin_takeover(&CancelToken::new()));
        control.finish_takeover_error(false);
        assert_eq!(control.abort_during_commit(), AbortOutcome::BeforeSend);

        let control = OwnershipControl::new();
        assert!(control.begin_takeover(&CancelToken::new()));
        control.finish_takeover_error(true);
        assert_eq!(control.abort_during_commit(), AbortOutcome::AfterSend);

        let control = OwnershipControl::new();
        assert!(control.begin_takeover(&CancelToken::new()));
        assert_eq!(control.abort_during_commit(), AbortOutcome::AfterSend);
    }

    fn fake_connection(timeout: Duration) -> (X11Connection, std::net::TcpStream) {
        use std::net::{TcpListener, TcpStream};
        use x11rb::protocol::xproto::{ImageOrder, Setup};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let (stream, _) = DefaultStream::from_tcp_stream(client).unwrap();
        let setup = Setup {
            status: 1,
            protocol_major_version: 11,
            protocol_minor_version: 0,
            length: 0,
            release_number: 0,
            resource_id_base: 0x0200_0000,
            resource_id_mask: 0x001f_ffff,
            motion_buffer_size: 0,
            maximum_request_length: 4096,
            image_byte_order: ImageOrder::LSB_FIRST,
            bitmap_format_bit_order: ImageOrder::LSB_FIRST,
            bitmap_format_scanline_unit: 32,
            bitmap_format_scanline_pad: 32,
            min_keycode: 8,
            max_keycode: 255,
            vendor: b"test".to_vec(),
            pixmap_formats: Vec::new(),
            roots: Vec::new(),
        };
        let connection =
            RustConnection::for_connected_stream(BoundedStream::with_timeout(stream, timeout), setup).unwrap();
        (connection, server)
    }

    #[test]
    fn x11_timestamp_wait_deadline_is_bounded() {
        use std::io::Write;
        let (connection, mut server) = fake_connection(Duration::from_millis(100));
        let mut intern_reply = [0u8; 32];
        intern_reply[0] = 1;
        intern_reply[2..4].copy_from_slice(&1u16.to_le_bytes());
        intern_reply[8..12].copy_from_slice(&42u32.to_le_bytes());
        server.write_all(&intern_reply).unwrap();
        let started = Instant::now();
        let error = read_server_timestamp(&connection, 1).unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        assert!(
            elapsed >= Duration::from_millis(900),
            "应等待属性通知到截止时间：{elapsed:?}"
        );
        assert!(elapsed < Duration::from_millis(1600), "取时等待必须有界：{elapsed:?}");
    }

    #[test]
    fn x11_property_and_selection_read_deadlines_are_bounded() {
        let (connection, _server) = fake_connection(Duration::from_millis(100));
        let clipboard = X11Clipboard { connection, screen: 0 };
        let started = Instant::now();
        let property_error = clipboard
            .wait_property_notify(1, 2, Instant::now() + Duration::from_millis(60))
            .unwrap_err();
        assert_eq!(property_error.kind(), BtErrorKind::Timeout);
        let selection_error = clipboard
            .wait_selection_notify(1, 2, 3, Instant::now() + Duration::from_millis(60))
            .unwrap_err();
        assert_eq!(selection_error.kind(), BtErrorKind::Timeout);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "属性/选区读取超时必须及时返回：{elapsed:?}"
        );
    }

    #[test]
    fn bounded_stream_poll_times_out_on_hung_fd() {
        let (client, _server) = std::os::unix::net::UnixStream::pair().unwrap();
        let (stream, _) = x11rb::rust_connection::DefaultStream::from_unix_stream(client).unwrap();
        let bounded = BoundedStream::with_timeout(stream, Duration::from_millis(60));
        let started = Instant::now();
        let error = bounded.poll(PollMode::Readable).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1), "轮询必须在有界时间内超时");
    }

    #[test]
    fn x11_handshake_timeout_is_bounded() {
        let (client, _server) = std::os::unix::net::UnixStream::pair().unwrap();
        let (stream, _) = x11rb::rust_connection::DefaultStream::from_unix_stream(client).unwrap();
        let bounded = BoundedStream::with_timeout(stream, Duration::from_millis(80));
        let started = Instant::now();
        let result = X11Connection::connect_to_stream_with_auth_info(bounded, 0, Vec::new(), Vec::new());
        let error = x11_map("连接", result.unwrap_err());
        assert_eq!(
            error.kind(),
            BtErrorKind::Timeout,
            "握手超时必须归类超时而非普通 IO/不支持"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "X11 握手必须按截止时间退出，不能无限阻塞准备线程"
        );
    }

    #[test]
    fn file_uri_list_parser_handles_percent_escapes_and_gnome_format() {
        let paths = parse_file_uri_list(
            b"# comment
file:///tmp/%E7%A9%BA%20%E6%A0%BC.txt
",
            false,
        )
        .unwrap();
        assert_eq!(paths, vec![PathBuf::from("/tmp/空 格.txt")]);
        let gnome = b"copy
file:///tmp/a%23b.txt
";
        assert_eq!(
            parse_file_uri_list(gnome, true).unwrap(),
            vec![PathBuf::from("/tmp/a#b.txt")]
        );
        assert_eq!(
            parse_file_uri_list(
                b"file:///tmp/a
",
                true
            )
            .unwrap()
            .len(),
            1
        );
        assert!(parse_file_uri_list(
            b"file:///tmp/%ZZ
",
            false
        )
        .is_err());
    }

    #[test]
    fn plain_text_target_selection_never_picks_html() {
        let targets = vec!["text/html".to_string(), "text/plain".to_string()];
        assert_eq!(select_plain_text_mime(&targets), Some("text/plain"));
        assert_eq!(select_plain_text_mime(&["text/html".to_string()]), None);
        assert_eq!(select_plain_text_mime(&["image/png".to_string()]), None);
        assert_eq!(decode_text_bytes("UTF8_STRING", "共享".as_bytes()).unwrap(), "共享");
        assert_eq!(decode_text_bytes("STRING", &[0x41, 0x20, 0xE9]).unwrap(), "A é");
        assert!(decode_text_bytes("UTF8_STRING", &[0xFF]).is_err());
    }

    #[test]
    fn cancel_before_selection_owner_send_is_unapplied_and_waits_for_destroy() {
        let log = Arc::new(FakeLog::default());
        let (entered_tx, entered_rx) = channel();
        let (gate_tx, gate_rx) = channel();
        let session = FakeSession {
            ownership_entered_tx: Some(entered_tx),
            ownership_gate: Some(gate_rx),
            ..FakeSession::new(log.clone())
        };
        let cancel = CancelToken::new();
        let cancel_clone = cancel.clone();
        let commit_thread = std::thread::spawn(move || {
            let started = Instant::now();
            let result = commit_session(session, &cancel, Duration::from_secs(2));
            (started.elapsed(), result)
        });
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        cancel_clone.cancel();
        std::thread::sleep(Duration::from_millis(40));
        let _ = gate_tx.send(());
        let (elapsed, result) = commit_thread.join().unwrap();
        let error = result.unwrap_err();
        assert!(elapsed < Duration::from_secs(1));
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        assert!(
            !error.maybe_applied(),
            "未发出 SetSelectionOwner 的取消不得标记可能已生效"
        );
        assert_eq!(*log.takeovers.lock().unwrap(), 0);
        assert_eq!(*log.destroyed.lock().unwrap(), 1, "取消返回前必须完成自有窗口销毁");
    }

    #[test]
    fn successful_commit_takes_ownership_once_and_serves() {
        let log = Arc::new(FakeLog::default());
        commit_session(
            FakeSession::new(log.clone()),
            &CancelToken::new(),
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(*log.takeovers.lock().unwrap(), 1);
        let deadline = Instant::now() + Duration::from_secs(1);
        while *log.served.lock().unwrap() == 0 {
            assert!(Instant::now() < deadline, "服务线程未启动");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
