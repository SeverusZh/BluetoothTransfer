use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bt_core::{BtError, BtErrorKind};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, Property,
    SelectionNotifyEvent, SelectionRequestEvent, WindowClass, SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::wrapper::ConnectionExt as _;

use crate::clipboard::CLIPBOARD_MAX_BYTES;

mod connection;
mod incr;
mod ownership;
#[cfg(test)]
mod tests;
mod uri;

use connection::{connect_x11, deadline_after, operation_budget, with_operation_deadline, X11Connection};
use incr::{append_limited, fits_single_request, IncrDeleteAction, IncrSender};
pub(crate) use ownership::CancelToken;
use ownership::{commit_error, OwnerSession, PreparedOwner};
use uri::parse_file_uri_list;

pub(crate) const X11_COMMIT_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const X11_CLEANUP_WAIT: Duration = Duration::from_secs(1);
pub(crate) const X11_IO_POLL_TIMEOUT: Duration = Duration::from_secs(1);
pub(crate) const X11_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
pub(crate) const X11_OPERATION_TIMEOUT: Duration = Duration::from_secs(1);
const X11_READ_TIMEOUT: Duration = Duration::from_secs(1);
const X11_INCR_CHUNK_TIMEOUT: Duration = Duration::from_secs(1);
const X11_INCR_TOTAL_TIMEOUT: Duration = Duration::from_secs(5);
const X11_INCR_SEND_TIMEOUT: Duration = Duration::from_secs(10);
const X11_PREPARE_TIMEOUT: Duration = Duration::from_secs(2);
const X11_SERVER_TIME_TIMEOUT: Duration = Duration::from_secs(1);
const X11_SERVE_REQUEST_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_TARGETS: usize = 4096;

pub(crate) fn x11_unsupported(message: impl Into<String>) -> BtError {
    BtError::new(
        BtErrorKind::Unsupported,
        format!("Linux 剪贴板当前需要 X11/XWayland：{}", message.into()),
    )
}

pub(crate) fn error_is_timeout(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(source) = current {
        if let Some(io_error) = source.downcast_ref::<std::io::Error>() {
            if io_error.kind() == std::io::ErrorKind::TimedOut {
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

pub(crate) fn x11_map<E: std::error::Error + 'static>(context: &str, error: E) -> BtError {
    let kind = if error_is_timeout(&error) {
        BtErrorKind::Timeout
    } else {
        BtErrorKind::Io
    };
    BtError::new(kind, format!("X11 剪贴板{context}失败：{error}"))
}

pub(crate) fn x11_timeout(context: &str) -> BtError {
    BtError::new(BtErrorKind::Timeout, format!("X11 剪贴板{context}超时"))
}

fn x11_commit_error(context: &str, error: impl std::error::Error + 'static, maybe_applied: bool) -> BtError {
    let error = x11_map(context, error);
    if maybe_applied {
        error.with_maybe_applied()
    } else {
        error
    }
}

fn wait_event_until<T>(
    context: &str,
    connection: &X11Connection,
    deadline: Instant,
    mut poll: impl FnMut() -> Result<Option<T>, BtError>,
) -> Result<T, BtError> {
    with_operation_deadline(connection, deadline, || loop {
        if Instant::now() >= deadline {
            return Err(x11_timeout(context));
        }
        if let Some(value) = poll()? {
            if Instant::now() >= deadline {
                return Err(x11_timeout(context));
            }
            return Ok(value);
        }
        if Instant::now() >= deadline {
            return Err(x11_timeout(context));
        }
        connection
            .stream()
            .wait_readable_until(deadline)
            .map_err(|error| x11_map(context, error))?;
    })
}

fn poll_event_until(connection: &X11Connection, deadline: Instant, context: &str) -> Result<Option<Event>, BtError> {
    if Instant::now() >= deadline {
        return Err(x11_timeout(context));
    }
    let event = connection.poll_for_event().map_err(|error| x11_map(context, error))?;
    if Instant::now() >= deadline {
        return Err(x11_timeout(context));
    }
    Ok(event)
}

fn intern(connection: &X11Connection, name: &[u8]) -> Result<u32, BtError> {
    operation_budget(connection, X11_OPERATION_TIMEOUT, || {
        connection
            .intern_atom(false, name)
            .map_err(|error| x11_map("准备", error))?
            .reply()
            .map_err(|error| x11_map("准备", error))
            .map(|reply| reply.atom)
    })
}

fn create_window(connection: &X11Connection, root: u32, mask: EventMask) -> Result<u32, BtError> {
    operation_budget(connection, X11_OPERATION_TIMEOUT, || {
        let window = connection.generate_id().map_err(|error| x11_map("准备", error))?;
        match connection.create_window(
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
        ) {
            Ok(cookie) => cookie.ignore_error(),
            Err(error) => return Err(x11_map("准备", error)),
        }
        connection.flush().map_err(|error| x11_map("准备", error))?;
        Ok(window)
    })
}

fn destroy_owned_window(connection: &X11Connection, window: u32) {
    let _ = operation_budget(connection, X11_OPERATION_TIMEOUT, || {
        if let Ok(cookie) = connection.destroy_window(window) {
            cookie.ignore_error();
        }
        let _ = connection.flush();
        Ok::<(), BtError>(())
    });
}

fn delete_property_best_effort(connection: &X11Connection, window: u32, property: u32) {
    let _ = operation_budget(connection, X11_OPERATION_TIMEOUT, || {
        if let Ok(cookie) = connection.delete_property(window, property) {
            cookie.ignore_error();
        }
        let _ = connection.flush();
        Ok::<(), BtError>(())
    });
}

fn read_server_timestamp(connection: &X11Connection, window: u32) -> Result<u32, BtError> {
    let property = intern(connection, b"BT_CLIPBOARD_SERVER_TIME")?;
    let deadline = deadline_after(X11_SERVER_TIME_TIMEOUT);
    with_operation_deadline(connection, deadline, || {
        if let Ok(cookie) = connection.change_property8(PropMode::REPLACE, window, property, AtomEnum::STRING, &[]) {
            cookie.ignore_error();
        }
        connection.flush().map_err(|error| x11_map("读取服务器时间戳", error))?;
        let timestamp = wait_event_until("读取服务器时间戳", connection, deadline, || {
            while let Some(event) = poll_event_until(connection, deadline, "读取服务器时间戳")? {
                if let Event::PropertyNotify(event) = event {
                    if event.window == window && event.atom == property && event.state == Property::NEW_VALUE {
                        return Ok(Some(event.time));
                    }
                }
            }
            Ok(None)
        })?;
        delete_property_best_effort(connection, window, property);
        if timestamp == x11rb::CURRENT_TIME {
            return Err(BtError::new(
                BtErrorKind::Io,
                "X11 剪贴板读取服务器时间戳失败：服务器返回 x11rb::CURRENT_TIME",
            ));
        }
        Ok(timestamp)
    })
}

static NEXT_OBSERVER_REVISION: AtomicU64 = AtomicU64::new(1);

fn next_observer_revision() -> u64 {
    loop {
        let revision = NEXT_OBSERVER_REVISION.fetch_add(1, Ordering::Relaxed);
        if revision != 0 {
            return revision;
        }
    }
}

struct Observer {
    connection: X11Connection,
    clipboard: u32,
    revision: u64,
}

impl Observer {
    fn open() -> Option<Self> {
        let (connection, screen) = connect_x11().ok()?;
        Self::open_on(connection, screen)
    }

    fn open_on(connection: X11Connection, screen: usize) -> Option<Self> {
        let root = connection.setup().roots.get(screen)?.root;
        let opened = with_operation_deadline(&connection, deadline_after(X11_OPERATION_TIMEOUT), || {
            Ok((|| -> Option<u32> {
                let version = connection.xfixes_query_version(5, 0).ok()?.reply().ok()?;
                if version.major_version < 2 {
                    return None;
                }
                let clipboard = intern(&connection, b"CLIPBOARD").ok()?;
                let mask = SelectionEventMask::SET_SELECTION_OWNER
                    | SelectionEventMask::SELECTION_CLIENT_CLOSE
                    | SelectionEventMask::SELECTION_WINDOW_DESTROY;
                connection
                    .xfixes_select_selection_input(root, clipboard, mask)
                    .ok()?
                    .check()
                    .ok()?;
                connection.flush().ok()?;
                Some(clipboard)
            })())
        })
        .ok()
        .flatten()?;
        Some(Self {
            connection,
            clipboard: opened,
            revision: next_observer_revision(),
        })
    }

    fn current(&mut self) -> Option<u64> {
        let deadline = deadline_after(X11_OPERATION_TIMEOUT);
        with_operation_deadline(&self.connection, deadline, || {
            Ok((|| -> Option<u64> {
                self.connection.get_selection_owner(self.clipboard).ok()?.reply().ok()?;
                loop {
                    match poll_event_until(&self.connection, deadline, "读取") {
                        Ok(Some(Event::XfixesSelectionNotify(event))) if event.selection == self.clipboard => {
                            self.revision = next_observer_revision();
                        }
                        Ok(Some(Event::Error(_))) => return None,
                        Ok(Some(_)) => {}
                        Ok(None) => break,
                        Err(_) => return None,
                    }
                }
                Some(self.revision)
            })())
        })
        .ok()
        .flatten()
    }
}

fn refresh_observer(open: impl FnOnce() -> Option<Observer>, slot: &mut Option<Observer>) -> Option<u64> {
    if slot.is_none() {
        *slot = open();
    }
    let revision = slot.as_mut().and_then(Observer::current);
    if revision.is_none() {
        *slot = None;
    }
    revision
}

/// 监听 X11 CLIPBOARD 选区，观察线程退出时释放 X11 连接。
pub(crate) fn revision() -> Option<u64> {
    thread_local! {
        static OBSERVER: RefCell<Option<Observer>> = const { RefCell::new(None) };
    }
    OBSERVER.with(|slot| refresh_observer(Observer::open, &mut slot.borrow_mut()))
}

struct PropertyValue {
    type_atom: u32,
    format: u8,
    value: Vec<u8>,
}

struct SelectionProperty {
    type_atom: u32,
    format: u8,
    value: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PropertyKind {
    AtomList,
    Bytes,
}

struct PropertyExpectation {
    kind: PropertyKind,
    format: u8,
    allowed_types: Vec<u32>,
    canonical_type: u32,
    invalid_direct_message: &'static str,
}

impl PropertyExpectation {
    fn targets() -> Self {
        Self {
            kind: PropertyKind::AtomList,
            format: 32,
            allowed_types: vec![u32::from(AtomEnum::ATOM)],
            canonical_type: u32::from(AtomEnum::ATOM),
            invalid_direct_message: "X11 剪贴板读取失败：TARGETS 格式非法",
        }
    }

    fn bytes(target: u32, allowed_types: Vec<u32>) -> Self {
        Self {
            kind: PropertyKind::Bytes,
            format: 8,
            allowed_types,
            canonical_type: target,
            invalid_direct_message: "X11 剪贴板读取失败：属性类型或格式非法",
        }
    }

    fn matches(&self, type_atom: u32, format: u8, value: &[u8]) -> bool {
        format == self.format
            && self.allowed_types.contains(&type_atom)
            && (self.kind != PropertyKind::AtomList || value.len().is_multiple_of(4))
    }

    fn validate_direct(&self, property: &PropertyValue) -> Result<(), BtError> {
        if self.matches(property.type_atom, property.format, &property.value) {
            Ok(())
        } else {
            Err(BtError::new(BtErrorKind::Io, self.invalid_direct_message))
        }
    }

    fn validate_chunk(&self, property: &PropertyValue) -> Result<(), BtError> {
        if self.matches(property.type_atom, property.format, &property.value) {
            Ok(())
        } else {
            Err(BtError::invalid("X11 INCR 剪贴板格式不受支持"))
        }
    }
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

    fn clipboard_atom(&self) -> Result<u32, BtError> {
        self.atom(b"CLIPBOARD")
    }

    fn read_property_value(
        &self,
        window: u32,
        property: u32,
        max_bytes: usize,
        limit_message: &'static str,
        deadline: Instant,
    ) -> Result<PropertyValue, BtError> {
        with_operation_deadline(&self.connection, deadline, || {
            let long_length = u32::try_from(max_bytes.div_ceil(4)).unwrap_or(u32::MAX);
            let reply = self
                .connection
                .get_property(false, window, property, AtomEnum::ANY, 0, long_length)
                .map_err(|error| x11_map("读取", error))?
                .reply()
                .map_err(|error| x11_map("读取", error))?;
            if reply.bytes_after != 0 || reply.value.len() > max_bytes || reply.value.len() > CLIPBOARD_MAX_BYTES {
                return Err(BtError::invalid(limit_message));
            }
            Ok(PropertyValue {
                type_atom: reply.type_,
                format: reply.format,
                value: reply.value,
            })
        })
    }

    fn wait_selection_notify(
        &self,
        window: u32,
        selection: u32,
        target: u32,
        deadline: Instant,
    ) -> Result<u32, BtError> {
        wait_event_until("读取", &self.connection, deadline, || {
            while let Some(event) = poll_event_until(&self.connection, deadline, "读取")? {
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
        wait_event_until("读取", &self.connection, deadline, || {
            while let Some(event) = poll_event_until(&self.connection, deadline, "读取")? {
                if let Event::PropertyNotify(event) = event {
                    if event.window == window && event.atom == property && event.state == Property::NEW_VALUE {
                        return Ok(Some(()));
                    }
                }
            }
            Ok(None)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn request_selection_property(
        &self,
        window: u32,
        selection: u32,
        target: u32,
        property: u32,
        expectation: &PropertyExpectation,
        overall_deadline: Instant,
        max_bytes: usize,
        limit_message: &'static str,
    ) -> Result<SelectionProperty, BtError> {
        let initial_deadline = deadline_after(X11_READ_TIMEOUT).min(overall_deadline);
        operation_budget(&self.connection, X11_OPERATION_TIMEOUT, || {
            self.connection
                .convert_selection(window, selection, target, property, x11rb::CURRENT_TIME)
                .map_err(|error| x11_map("读取", error))?
                .ignore_error();
            self.connection.flush().map_err(|error| x11_map("读取", error))?;
            Ok::<(), BtError>(())
        })?;
        let notify_property = self.wait_selection_notify(window, selection, target, initial_deadline)?;
        if notify_property == x11rb::NONE {
            return Err(BtError::new(BtErrorKind::Io, "X11 剪贴板读取失败：所有者未返回数据"));
        }
        let first = match self.read_property_value(window, notify_property, max_bytes, limit_message, initial_deadline)
        {
            Ok(value) => value,
            Err(error) => {
                delete_property_best_effort(&self.connection, window, notify_property);
                return Err(error);
            }
        };
        let incr_atom = match operation_budget(&self.connection, X11_OPERATION_TIMEOUT, || self.atom(b"INCR")) {
            Ok(atom) => atom,
            Err(error) => {
                delete_property_best_effort(&self.connection, window, notify_property);
                return Err(error);
            }
        };
        if first.type_atom == incr_atom {
            if first.format != 32 {
                delete_property_best_effort(&self.connection, window, notify_property);
                return Err(BtError::invalid("X11 INCR 剪贴板格式不受支持"));
            }
            let marker_len = if first.value.len() >= 4 {
                let bytes = &first.value[..4];
                Some(u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize)
            } else {
                None
            };
            delete_property_best_effort(&self.connection, window, notify_property);
            let Some(marker_len) = marker_len else {
                return Err(BtError::invalid("X11 INCR 剪贴板格式不受支持"));
            };
            if marker_len > max_bytes {
                return Err(BtError::invalid(limit_message));
            }
            let mut data = Vec::new();
            loop {
                if Instant::now() >= overall_deadline {
                    delete_property_best_effort(&self.connection, window, notify_property);
                    return Err(x11_timeout("读取"));
                }
                let chunk_deadline = deadline_after(X11_INCR_CHUNK_TIMEOUT).min(overall_deadline);
                if let Err(error) = self.wait_property_notify(window, notify_property, chunk_deadline) {
                    delete_property_best_effort(&self.connection, window, notify_property);
                    return Err(error);
                }
                let chunk =
                    match self.read_property_value(window, notify_property, max_bytes, limit_message, chunk_deadline) {
                        Ok(value) => value,
                        Err(error) => {
                            delete_property_best_effort(&self.connection, window, notify_property);
                            return Err(error);
                        }
                    };
                delete_property_best_effort(&self.connection, window, notify_property);
                expectation.validate_chunk(&chunk)?;
                if chunk.value.is_empty() {
                    if data.len() < marker_len {
                        return Err(BtError::invalid("X11 INCR 剪贴板数据不完整"));
                    }
                    break;
                }
                append_limited(&mut data, &chunk.value, max_bytes, limit_message)?;
            }
            Ok(SelectionProperty {
                type_atom: expectation.canonical_type,
                format: expectation.format,
                value: data,
            })
        } else {
            delete_property_best_effort(&self.connection, window, notify_property);
            expectation.validate_direct(&first)?;
            Ok(SelectionProperty {
                type_atom: first.type_atom,
                format: first.format,
                value: first.value,
            })
        }
    }

    fn read_target(
        &self,
        selection: u32,
        target_name: &str,
        max_bytes: usize,
        limit_message: &'static str,
    ) -> Result<Vec<u8>, BtError> {
        let root = self.root()?;
        let deadline = deadline_after(X11_INCR_TOTAL_TIMEOUT);
        with_operation_deadline(&self.connection, deadline, || {
            let target = self.atom(target_name.as_bytes())?;
            let property = self.atom(b"BT_CLIPBOARD_DATA")?;
            let mut allowed_types = vec![target];
            if is_plain_text_target(target_name) {
                for legacy in [&b"UTF8_STRING"[..], &b"STRING"[..], &b"TEXT"[..], &b"COMPOUND_TEXT"[..]] {
                    let atom = self.atom(legacy)?;
                    if !allowed_types.contains(&atom) {
                        allowed_types.push(atom);
                    }
                }
            }
            let expectation = PropertyExpectation::bytes(target, allowed_types);
            let window = create_window(&self.connection, root, EventMask::PROPERTY_CHANGE)?;
            let result = (|| -> Result<Vec<u8>, BtError> {
                let data = self.request_selection_property(
                    window,
                    selection,
                    target,
                    property,
                    &expectation,
                    deadline,
                    max_bytes,
                    limit_message,
                )?;
                Ok(data.value)
            })();
            destroy_owned_window(&self.connection, window);
            result
        })
    }

    pub(crate) fn targets(&self) -> Result<Vec<String>, BtError> {
        let deadline = deadline_after(X11_INCR_TOTAL_TIMEOUT);
        with_operation_deadline(&self.connection, deadline, || {
            let clipboard = self.clipboard_atom()?;
            let owner = operation_budget(&self.connection, X11_OPERATION_TIMEOUT, || {
                self.connection
                    .get_selection_owner(clipboard)
                    .map_err(|error| x11_map("读取", error))?
                    .reply()
                    .map_err(|error| x11_map("读取", error))
                    .map(|reply| reply.owner)
            })?;
            if owner == x11rb::NONE {
                return Ok(Vec::new());
            }
            let root = self.root()?;
            let targets_atom = self.atom(b"TARGETS")?;
            let property = self.atom(b"BT_CLIPBOARD_TARGETS")?;
            let window = create_window(&self.connection, root, EventMask::PROPERTY_CHANGE)?;
            let result = (|| -> Result<Vec<String>, BtError> {
                let max_bytes = MAX_TARGETS * 4;
                let limit_message = "X11 剪贴板读取失败：TARGETS 数量超限";
                let expectation = PropertyExpectation::targets();
                let data = self.request_selection_property(
                    window,
                    clipboard,
                    targets_atom,
                    property,
                    &expectation,
                    deadline,
                    max_bytes,
                    limit_message,
                )?;
                let atoms = parse_target_atoms(&data)?;
                let mut names = Vec::with_capacity(atoms.len());
                for atom in atoms {
                    if Instant::now() >= deadline {
                        return Err(x11_timeout("读取"));
                    }
                    let reply = operation_budget(&self.connection, X11_OPERATION_TIMEOUT, || {
                        self.connection
                            .get_atom_name(atom)
                            .map_err(|error| x11_map("读取", error))?
                            .reply()
                            .map_err(|error| x11_map("读取", error))
                    })?;
                    let name = String::from_utf8(reply.name)
                        .map_err(|_| BtError::new(BtErrorKind::Io, "X11 剪贴板读取失败：TARGETS 编码非法"))?;
                    names.push(name);
                }
                Ok(names)
            })();
            destroy_owned_window(&self.connection, window);
            result
        })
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
        let data = self.read_target(clipboard, target_name, CLIPBOARD_MAX_BYTES, "剪贴板内容超过 64MB 上限")?;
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
        let data = self.read_target(clipboard, mime, CLIPBOARD_MAX_BYTES, "剪贴板内容超过 64MB 上限")?;
        decode_text_bytes(mime, &data)
    }

    pub(crate) fn read_image(&self, targets: &[String]) -> Result<Option<Vec<u8>>, BtError> {
        if !targets.iter().any(|target| target == "image/png") {
            return Ok(None);
        }
        let clipboard = self.clipboard_atom()?;
        let data = self.read_target(clipboard, "image/png", CLIPBOARD_MAX_BYTES, "剪贴板内容超过 64MB 上限")?;
        Ok(Some(data))
    }
}

fn parse_target_atoms(data: &SelectionProperty) -> Result<Vec<u32>, BtError> {
    let limit_message = "X11 剪贴板读取失败：TARGETS 数量超限";
    if data.type_atom != u32::from(AtomEnum::ATOM) || data.format != 32 {
        return Err(BtError::new(BtErrorKind::Io, "X11 剪贴板读取失败：TARGETS 格式非法"));
    }
    if !data.value.len().is_multiple_of(4) {
        return Err(BtError::new(BtErrorKind::Io, "X11 剪贴板读取失败：TARGETS 格式非法"));
    }
    let atoms: Vec<u32> = data
        .value
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| u32::from_ne_bytes(*chunk))
        .collect();
    if atoms.len() > MAX_TARGETS {
        return Err(BtError::new(BtErrorKind::Io, limit_message));
    }
    Ok(atoms)
}

const PLAIN_TEXT_MIME_PRIORITY: [&str; 7] = [
    "UTF8_STRING",
    "text/plain;charset=utf-8",
    "text/plain;charset=UTF-8",
    "text/plain",
    "TEXT",
    "STRING",
    "COMPOUND_TEXT",
];

fn is_plain_text_target(name: &str) -> bool {
    PLAIN_TEXT_MIME_PRIORITY.contains(&name)
}

fn select_plain_text_mime(targets: &[String]) -> Option<&'static str> {
    PLAIN_TEXT_MIME_PRIORITY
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

struct PreparedSelectionSession {
    connection: X11Connection,
    window: u32,
    clipboard: u32,
    targets_atom: u32,
    timestamp_atom: u32,
    incr_atom: u32,
    server_time: u32,
    max_request_bytes: usize,
    entries: Vec<(u32, Arc<[u8]>)>,
}

impl PreparedSelectionSession {
    fn prepare(targets: Vec<(String, Arc<[u8]>)>) -> Result<Self, BtError> {
        let (connection, screen) = connect_x11()?;
        let root = connection
            .setup()
            .roots
            .get(screen)
            .map(|screen| screen.root)
            .ok_or_else(|| x11_unsupported("X11 显示没有可用屏幕"))?;
        let deadline = deadline_after(X11_PREPARE_TIMEOUT);
        let fields = with_operation_deadline(&connection, deadline, || {
            let clipboard = intern(&connection, b"CLIPBOARD")?;
            let targets_atom = intern(&connection, b"TARGETS")?;
            let timestamp_atom = intern(&connection, b"TIMESTAMP")?;
            let incr_atom = intern(&connection, b"INCR")?;
            let mut entries = Vec::with_capacity(targets.len());
            for (mime, bytes) in targets {
                if mime.is_empty() {
                    return Err(BtError::invalid("剪贴板目标格式为空"));
                }
                if bytes.len() > CLIPBOARD_MAX_BYTES {
                    return Err(BtError::invalid("剪贴板内容超过 64MB 上限"));
                }
                let atom = intern(&connection, mime.as_bytes())?;
                entries.push((atom, bytes));
            }
            let window = create_window(&connection, root, EventMask::PROPERTY_CHANGE)?;
            let server_time = read_server_timestamp(&connection, window)?;
            let max_request_bytes = connection.maximum_request_bytes();
            if Instant::now() >= deadline {
                return Err(x11_timeout("准备"));
            }
            Ok((
                window,
                clipboard,
                targets_atom,
                timestamp_atom,
                incr_atom,
                server_time,
                max_request_bytes,
                entries,
            ))
        })?;
        Ok(Self {
            connection,
            window: fields.0,
            clipboard: fields.1,
            targets_atom: fields.2,
            timestamp_atom: fields.3,
            incr_atom: fields.4,
            server_time: fields.5,
            max_request_bytes: fields.6,
            entries: fields.7,
        })
    }

    fn prepared_timestamp(&self) -> u32 {
        self.server_time
    }

    fn take_ownership(&mut self, timestamp: u32) -> Result<(), BtError> {
        if timestamp == x11rb::CURRENT_TIME {
            return Err(commit_error(BtErrorKind::Io, false));
        }
        operation_budget(&self.connection, X11_COMMIT_TIMEOUT, || {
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
        })
    }
}

impl OwnerSession for PreparedSelectionSession {
    fn prepared_timestamp(&self) -> u32 {
        PreparedSelectionSession::prepared_timestamp(self)
    }

    fn take_ownership(&mut self, timestamp: u32) -> Result<(), BtError> {
        PreparedSelectionSession::take_ownership(self, timestamp)
    }

    fn serve(self) {
        let result = {
            let server = SelectionServer {
                connection: &self.connection,
                window: self.window,
                clipboard: self.clipboard,
                targets_atom: self.targets_atom,
                timestamp_atom: self.timestamp_atom,
                incr_atom: self.incr_atom,
                server_time: self.server_time,
                max_request_bytes: self.max_request_bytes,
                entries: &self.entries,
                drain_batch_timeout: X11_OPERATION_TIMEOUT,
                incr_send_timeout: X11_INCR_SEND_TIMEOUT,
            };
            server.serve()
        };
        let _ = result;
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
    pub(crate) fn prepare(targets: Vec<(String, Arc<[u8]>)>) -> Result<Self, BtError> {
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

fn write_checked_bytes(
    connection: &X11Connection,
    requestor: u32,
    property: u32,
    type_atom: u32,
    data: &[u8],
    max_request_bytes: usize,
    deadline: Instant,
) -> bool {
    if !fits_single_request(data.len(), max_request_bytes) {
        return false;
    }
    with_operation_deadline(connection, deadline, || {
        match connection.change_property8(PropMode::REPLACE, requestor, property, type_atom, data) {
            Ok(cookie) => Ok(cookie.check().is_ok()),
            Err(_) => Ok(false),
        }
    })
    .unwrap_or(false)
}

fn write_checked_words(
    connection: &X11Connection,
    requestor: u32,
    property: u32,
    type_atom: u32,
    values: &[u32],
    max_request_bytes: usize,
    deadline: Instant,
) -> bool {
    let byte_len = values.len().saturating_mul(4);
    if !fits_single_request(byte_len, max_request_bytes) {
        return false;
    }
    with_operation_deadline(connection, deadline, || {
        match connection.change_property32(PropMode::REPLACE, requestor, property, type_atom, values) {
            Ok(cookie) => Ok(cookie.check().is_ok()),
            Err(_) => Ok(false),
        }
    })
    .unwrap_or(false)
}

fn set_property_event_mask(connection: &X11Connection, window: u32, deadline: Instant) -> bool {
    with_operation_deadline(connection, deadline, || {
        let aux = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
        match connection.change_window_attributes(window, &aux) {
            Ok(cookie) => Ok(cookie.check().is_ok()),
            Err(_) => Ok(false),
        }
    })
    .unwrap_or(false)
}

fn clear_property_event_mask(connection: &X11Connection, window: u32) {
    let _ = operation_budget(connection, X11_OPERATION_TIMEOUT, || {
        let aux = ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT);
        if let Ok(cookie) = connection.change_window_attributes(window, &aux) {
            cookie.ignore_error();
        }
        let _ = connection.flush();
        Ok::<(), BtError>(())
    });
}

fn wait_for_event(connection: &X11Connection, deadline: Option<Instant>) -> Result<bool, ()> {
    let fd = connection.stream().raw_fd();
    loop {
        let timeout_ms = match deadline {
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    return Ok(false);
                }
                let millis = deadline.saturating_duration_since(now).as_millis();
                if millis == 0 {
                    1
                } else {
                    millis.min(i32::MAX as u128) as i32
                }
            }
            None => -1,
        };
        let mut poll_fd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // 安全性：fd 由存活至本次 poll 返回的 X11Connection 持有。
        let ready = unsafe { libc::poll(&mut poll_fd, 1, timeout_ms) };
        if ready > 0 {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Ok(false);
            }
            return Ok(true);
        }
        if ready == 0 {
            return Ok(false);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(());
    }
}

struct SelectionServer<'a> {
    connection: &'a X11Connection,
    window: u32,
    clipboard: u32,
    targets_atom: u32,
    timestamp_atom: u32,
    incr_atom: u32,
    server_time: u32,
    max_request_bytes: usize,
    entries: &'a [(u32, Arc<[u8]>)],
    drain_batch_timeout: Duration,
    incr_send_timeout: Duration,
}

impl SelectionServer<'_> {
    fn serve(self) -> Result<(), ()> {
        let entry_atoms: Vec<u32> = self.entries.iter().map(|(atom, _)| *atom).collect();
        let entry_lens: Vec<usize> = self.entries.iter().map(|(_, data)| data.len()).collect();
        let mut sender = IncrSender::new(&entry_atoms, &entry_lens, self.max_request_bytes);
        let mut target_atoms = Vec::with_capacity(entry_atoms.len() + 2);
        target_atoms.push(self.targets_atom);
        target_atoms.push(self.timestamp_atom);
        target_atoms.extend_from_slice(&entry_atoms);
        loop {
            let expired = sender.expire(Instant::now());
            for window in expired {
                clear_property_event_mask(self.connection, window);
            }
            let drain_deadline = deadline_after(self.drain_batch_timeout);
            let mut drained = false;
            loop {
                let event = match with_operation_deadline(self.connection, drain_deadline, || {
                    self.connection.poll_for_event().map_err(|error| x11_map("服务", error))
                }) {
                    Ok(Some(event)) => event,
                    Ok(None) => {
                        drained = true;
                        break;
                    }
                    Err(error) if error.kind() == BtErrorKind::Timeout => {
                        drained = true;
                        break;
                    }
                    Err(_) => return Err(()),
                };
                match event {
                    Event::SelectionRequest(request) if request.selection == self.clipboard => {
                        self.handle_selection_request(request, &target_atoms, &entry_atoms, &mut sender);
                    }
                    Event::PropertyNotify(event) if event.state == Property::DELETE => {
                        self.handle_property_delete(event.window, event.atom, &mut sender);
                    }
                    Event::SelectionClear(clear) if clear.owner == self.window && clear.selection == self.clipboard => {
                        let windows = sender.clear_all();
                        for window in windows {
                            clear_property_event_mask(self.connection, window);
                        }
                        return Ok(());
                    }
                    _ => {}
                }
                let expired_now = sender.expire(Instant::now());
                for window in expired_now {
                    clear_property_event_mask(self.connection, window);
                }
                if Instant::now() >= drain_deadline {
                    break;
                }
            }
            let now = Instant::now();
            let windows = sender.expire(now);
            for window in windows {
                clear_property_event_mask(self.connection, window);
            }
            // 批次因时间片让出时并未观测到队列为空，必须先继续排空 x11rb 已缓冲事件，
            // 否则 fd 不再可读时直接 poll 会无限搁置已入队的 SelectionRequest/SelectionClear。
            if !drained {
                continue;
            }
            if !wait_for_event(self.connection, sender.next_deadline())? {
                continue;
            }
        }
    }

    fn handle_selection_request(
        &self,
        request: SelectionRequestEvent,
        target_atoms: &[u32],
        entry_atoms: &[u32],
        sender: &mut IncrSender,
    ) {
        let property = if request.property == x11rb::NONE {
            request.target
        } else {
            request.property
        };
        let deadline = deadline_after(X11_SERVE_REQUEST_TIMEOUT);
        let delivered = if request.target == self.targets_atom {
            write_checked_words(
                self.connection,
                request.requestor,
                property,
                AtomEnum::ATOM.into(),
                target_atoms,
                self.max_request_bytes,
                deadline,
            )
        } else if request.target == self.timestamp_atom {
            write_checked_words(
                self.connection,
                request.requestor,
                property,
                AtomEnum::INTEGER.into(),
                &[self.server_time],
                self.max_request_bytes,
                deadline,
            )
        } else if let Some(index) = entry_atoms.iter().position(|atom| *atom == request.target) {
            let data = &self.entries[index].1;
            if fits_single_request(data.len(), self.max_request_bytes) {
                write_checked_bytes(
                    self.connection,
                    request.requestor,
                    property,
                    request.target,
                    data,
                    self.max_request_bytes,
                    deadline,
                )
            } else {
                self.start_incr(request, property, index, data.len(), sender, deadline)
            }
        } else {
            false
        };
        let reply_property = if delivered { property } else { x11rb::NONE };
        self.send_selection_notify(request, reply_property);
    }

    #[allow(clippy::too_many_arguments)]
    fn start_incr(
        &self,
        request: SelectionRequestEvent,
        property: u32,
        entry_index: usize,
        data_len: usize,
        sender: &mut IncrSender,
        deadline: Instant,
    ) -> bool {
        if sender.begin_allowed(request.requestor, property, entry_index).is_err() {
            return false;
        }
        if data_len > CLIPBOARD_MAX_BYTES || data_len > u32::MAX as usize {
            return false;
        }
        let need_mask = sender.reserve_window(request.requestor);
        if need_mask && !set_property_event_mask(self.connection, request.requestor, deadline) {
            let clear = sender.release_window(request.requestor);
            if clear {
                clear_property_event_mask(self.connection, request.requestor);
            }
            return false;
        }
        let written = write_checked_words(
            self.connection,
            request.requestor,
            property,
            self.incr_atom,
            &[data_len as u32],
            self.max_request_bytes,
            deadline,
        );
        if !written {
            let clear = sender.release_window(request.requestor);
            if clear {
                clear_property_event_mask(self.connection, request.requestor);
            }
            return false;
        }
        sender.start_transfer(
            request.requestor,
            property,
            entry_index,
            deadline_after(self.incr_send_timeout),
        );
        true
    }

    fn handle_property_delete(&self, window: u32, property: u32, sender: &mut IncrSender) {
        let Some(action) = sender.on_delete(window, property) else {
            return;
        };
        match action {
            IncrDeleteAction::Chunk {
                requestor,
                property,
                type_atom,
                entry_index,
                start,
                end,
            } => {
                let deadline = deadline_after(X11_SERVE_REQUEST_TIMEOUT);
                let data = &self.entries[entry_index].1[start..end];
                let written = write_checked_bytes(
                    self.connection,
                    requestor,
                    property,
                    type_atom,
                    data,
                    self.max_request_bytes,
                    deadline,
                );
                if !written {
                    let clear = sender.abort(requestor, property);
                    if clear {
                        clear_property_event_mask(self.connection, requestor);
                    }
                }
            }
            IncrDeleteAction::Finish {
                requestor,
                property,
                type_atom,
                clear_event_mask,
            } => {
                let deadline = deadline_after(X11_SERVE_REQUEST_TIMEOUT);
                let _ = write_checked_bytes(
                    self.connection,
                    requestor,
                    property,
                    type_atom,
                    &[],
                    self.max_request_bytes,
                    deadline,
                );
                if clear_event_mask {
                    clear_property_event_mask(self.connection, requestor);
                }
            }
        }
    }

    fn send_selection_notify(&self, request: SelectionRequestEvent, property: u32) {
        let notify = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property,
        };
        let _ = operation_budget(self.connection, X11_OPERATION_TIMEOUT, || {
            if let Ok(cookie) = self
                .connection
                .send_event(false, request.requestor, EventMask::NO_EVENT, notify)
            {
                cookie.ignore_error();
            }
            let _ = self.connection.flush();
            Ok::<(), BtError>(())
        });
    }
}
