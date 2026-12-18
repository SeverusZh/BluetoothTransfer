use std::cell::RefCell;
use std::fmt;
use std::marker::PhantomData;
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
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::clipboard::WriteCancelCheck;

pub(crate) const X11_COMMIT_TIMEOUT: Duration = Duration::from_secs(2);
const COMMIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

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

struct Observer {
    connection: RustConnection,
    clipboard: u32,
    serial: u64,
}

impl Observer {
    fn open() -> Option<Self> {
        let (connection, screen) = x11rb::connect(None).ok()?;
        let root = connection.setup().roots.get(screen)?.root;
        connection.xfixes_query_version(5, 0).ok()?.reply().ok()?;
        let clipboard = connection.intern_atom(false, b"CLIPBOARD").ok()?.reply().ok()?.atom;
        let mask = SelectionEventMask::SET_SELECTION_OWNER
            | SelectionEventMask::SELECTION_CLIENT_CLOSE
            | SelectionEventMask::SELECTION_WINDOW_DESTROY;
        connection
            .xfixes_select_selection_input(root, clipboard, mask)
            .ok()?
            .check()
            .ok()?;
        Some(Self {
            connection,
            clipboard,
            serial: 1,
        })
    }

    fn current(&mut self) -> Option<u64> {
        // arboard 的写入只刷新发送缓冲，等待服务器确认选区后才能消费本次变更。
        self.connection.get_selection_owner(self.clipboard).ok()?.reply().ok()?;
        while self.connection.poll_for_event().ok()?.is_some() {
            self.serial = self.serial.wrapping_add(1);
        }
        Some(self.serial)
    }
}

/// 监听 arboard 使用的 CLIPBOARD 选区，观察线程退出时释放 X11 连接。
pub(crate) fn revision() -> Option<u64> {
    thread_local! {
        static OBSERVER: RefCell<Option<Observer>> = RefCell::new(Observer::open());
    }
    OBSERVER.with(|observer| observer.borrow_mut().as_mut()?.current())
}

/// 查询 CLIPBOARD 选区当前公布的 TARGETS 列表；无所有者返回空列表。
pub fn clipboard_targets() -> Result<Vec<String>, ()> {
    let (connection, screen) = x11rb::connect(None).map_err(|_| ())?;
    let root = connection.setup().roots.get(screen).ok_or(())?.root;
    let clipboard = intern(&connection, b"CLIPBOARD")?;
    let owner = connection
        .get_selection_owner(clipboard)
        .map_err(|_| ())?
        .reply()
        .map_err(|_| ())?
        .owner;
    if owner == x11rb::NONE {
        return Ok(Vec::new());
    }
    let targets = intern(&connection, b"TARGETS")?;
    let property = intern(&connection, b"BT_CLIPBOARD_TARGETS")?;
    let window = connection.generate_id().map_err(|_| ())?;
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
            &CreateWindowAux::new(),
        )
        .map_err(|_| ())?
        .check()
        .map_err(|_| ())?;
    let result = query_targets(&connection, window, clipboard, targets, property);
    let _ = connection.destroy_window(window);
    let _ = connection.flush();
    result
}

fn intern(connection: &RustConnection, name: &[u8]) -> Result<u32, ()> {
    Ok(connection
        .intern_atom(false, name)
        .map_err(|_| ())?
        .reply()
        .map_err(|_| ())?
        .atom)
}

fn query_targets(
    connection: &RustConnection,
    window: u32,
    clipboard: u32,
    targets: u32,
    property: u32,
) -> Result<Vec<String>, ()> {
    connection
        .convert_selection(window, clipboard, targets, property, x11rb::CURRENT_TIME)
        .map_err(|_| ())?
        .check()
        .map_err(|_| ())?;
    connection.flush().map_err(|_| ())?;
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut notified = None;
    loop {
        while let Some(event) = connection.poll_for_event().map_err(|_| ())? {
            if let Event::SelectionNotify(event) = event {
                if event.requestor == window && event.selection == clipboard && event.target == targets {
                    notified = Some(event.property);
                    break;
                }
            }
        }
        if notified.is_some() {
            break;
        }
        if Instant::now() >= deadline {
            return Err(());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let notified = notified.ok_or(())?;
    if notified == x11rb::NONE {
        return Err(());
    }
    let reply = connection
        .get_property(false, window, notified, AtomEnum::ATOM, 0, 4096)
        .map_err(|_| ())?
        .reply()
        .map_err(|_| ())?;
    let Some(atoms) = reply.value32() else {
        return Err(());
    };
    let mut names = Vec::new();
    for atom in atoms {
        let name = connection
            .get_atom_name(atom)
            .map_err(|_| ())?
            .reply()
            .map_err(|_| ())?
            .name;
        names.push(String::from_utf8(name).map_err(|_| ())?);
    }
    Ok(names)
}

struct PreparedFileListSession {
    connection: RustConnection,
    window: u32,
    clipboard: u32,
    targets: u32,
    timestamp: u32,
    server_time: u32,
    uri_list_atom: u32,
    gnome_atom: u32,
    uri_list: Vec<u8>,
    gnome: Vec<u8>,
}

impl PreparedFileListSession {
    fn prepare(uri_list: Vec<u8>, gnome: Vec<u8>) -> Result<Self, ()> {
        let (connection, screen) = x11rb::connect(None).map_err(|_| ())?;
        let root = connection.setup().roots.get(screen).ok_or(())?.root;
        let clipboard = intern(&connection, b"CLIPBOARD")?;
        let targets = intern(&connection, b"TARGETS")?;
        let timestamp = intern(&connection, b"TIMESTAMP")?;
        let uri_list_atom = intern(&connection, b"text/uri-list")?;
        let gnome_atom = intern(&connection, b"x-special/gnome-copied-files")?;
        let window = connection.generate_id().map_err(|_| ())?;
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
                &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )
            .map_err(|_| ())?
            .check()
            .map_err(|_| ())?;
        let server_time = read_server_timestamp(&connection, window)?;
        Ok(Self {
            connection,
            window,
            clipboard,
            targets,
            timestamp,
            server_time,
            uri_list_atom,
            gnome_atom,
            uri_list,
            gnome,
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
            .map_err(|_| commit_error(BtErrorKind::Io, true))?
            .check()
            .map_err(|_| commit_error(BtErrorKind::Io, true))?;
        let owner = self
            .connection
            .get_selection_owner(self.clipboard)
            .map_err(|_| commit_error(BtErrorKind::Io, true))?
            .reply()
            .map_err(|_| commit_error(BtErrorKind::Io, true))?
            .owner;
        if owner != self.window {
            return Err(BtError::busy("剪贴板已更新"));
        }
        Ok(())
    }
}

fn read_server_timestamp(connection: &RustConnection, window: u32) -> Result<u32, ()> {
    let property = intern(connection, b"BT_CLIPBOARD_SERVER_TIME")?;
    connection
        .change_property8(PropMode::REPLACE, window, property, AtomEnum::STRING, &[])
        .map_err(|_| ())?
        .check()
        .map_err(|_| ())?;
    connection.flush().map_err(|_| ())?;
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        while let Some(event) = connection.poll_for_event().map_err(|_| ())? {
            if let Event::PropertyNotify(event) = event {
                if event.window == window && event.atom == property {
                    return Ok(event.time);
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn destroy_owned_window(connection: &RustConnection, window: u32) {
    let _ = connection.destroy_window(window);
    let _ = connection.flush();
}

trait OwnerSession: Send + 'static {
    fn on_prepared(&mut self) {}

    fn before_takeover(&mut self) {}

    fn prepared_timestamp(&self) -> u32;

    fn take_ownership(&mut self, cancel: &CancelToken, timestamp: u32) -> Result<(), BtError>;

    fn serve(self);

    fn destroy(self);
}

impl OwnerSession for PreparedFileListSession {
    fn prepared_timestamp(&self) -> u32 {
        PreparedFileListSession::prepared_timestamp(self)
    }

    fn take_ownership(&mut self, cancel: &CancelToken, timestamp: u32) -> Result<(), BtError> {
        PreparedFileListSession::take_ownership(self, cancel, timestamp)
    }

    fn serve(self) {
        let _ = serve_file_list(
            &self.connection,
            self.window,
            self.clipboard,
            self.targets,
            self.timestamp,
            self.uri_list_atom,
            self.gnome_atom,
            &self.uri_list,
            &self.gnome,
        );
        destroy_owned_window(&self.connection, self.window);
    }

    fn destroy(self) {
        destroy_owned_window(&self.connection, self.window);
    }
}

/// 在准备阶段预建 X11 资源并启动待提交线程，提交阶段只发送夺权命令。
pub(crate) struct PreparedFileList {
    owner: PreparedOwner<PreparedFileListSession>,
}

impl PreparedFileList {
    pub(crate) fn prepare(uri_list: Vec<u8>, gnome: Vec<u8>) -> Result<Self, ()> {
        let session = PreparedFileListSession::prepare(uri_list, gnome)?;
        let owner = PreparedOwner::spawn(session).map_err(|_| ())?;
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
            .name("bt-x11-file-clipboard".into())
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
                return Err(match outcome {
                    AbortOutcome::BeforeSend => commit_error(BtErrorKind::Canceled, false),
                    AbortOutcome::AfterSend => commit_error(BtErrorKind::Canceled, true),
                });
            }
            let now = Instant::now();
            if now >= deadline {
                if let Ok(result) = result_rx.try_recv() {
                    return result;
                }
                effective.cancel();
                let outcome = control.abort_during_commit();
                return Err(match outcome {
                    AbortOutcome::BeforeSend => commit_error(BtErrorKind::Timeout, false),
                    AbortOutcome::AfterSend => commit_error(BtErrorKind::Timeout, true),
                });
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
    Failed,
    Canceled,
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
            state.phase = OwnershipPhase::Canceled;
            return false;
        }
        state.phase = OwnershipPhase::Sending;
        true
    }

    fn finish_takeover(&self, success: bool) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if !success {
            state.phase = OwnershipPhase::Failed;
            return false;
        }
        if state.cancel_requested || state.phase == OwnershipPhase::Canceled {
            return false;
        }
        state.phase = OwnershipPhase::Owned;
        true
    }

    fn abort_during_commit(&self) -> AbortOutcome {
        let Ok(mut state) = self.state.lock() else {
            return AbortOutcome::AfterSend;
        };
        match state.phase {
            OwnershipPhase::Prepared => {
                state.phase = OwnershipPhase::Canceled;
                AbortOutcome::BeforeSend
            }
            OwnershipPhase::Sending | OwnershipPhase::Owned | OwnershipPhase::Failed | OwnershipPhase::Canceled => {
                state.cancel_requested = true;
                AbortOutcome::AfterSend
            }
        }
    }
}

fn commit_error(kind: BtErrorKind, maybe_applied: bool) -> BtError {
    let message = match kind {
        BtErrorKind::Canceled => "剪贴板文件列表写入已取消",
        BtErrorKind::Timeout => "剪贴板文件列表写入超时",
        _ => "剪贴板文件列表写入失败",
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
            if !control.finish_takeover(true) {
                session.destroy();
                let _ = result_tx.send(Err(commit_error(BtErrorKind::Canceled, true)));
                return;
            }
            let _ = result_tx.send(Ok(()));
            session.serve();
        }
        Err(error) => {
            control.finish_takeover(false);
            session.destroy();
            let _ = result_tx.send(Err(error));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn serve_file_list(
    connection: &RustConnection,
    window: u32,
    clipboard: u32,
    targets: u32,
    timestamp: u32,
    uri_list_atom: u32,
    gnome_atom: u32,
    uri_list: &[u8],
    gnome: &[u8],
) -> Result<(), ()> {
    loop {
        let event = connection.wait_for_event().map_err(|_| ())?;
        match event {
            Event::SelectionRequest(request) if request.selection == clipboard => {
                let property = if request.property == x11rb::NONE {
                    request.target
                } else {
                    request.property
                };
                let changed = if request.target == targets {
                    connection
                        .change_property32(
                            PropMode::REPLACE,
                            request.requestor,
                            property,
                            AtomEnum::ATOM,
                            &[targets, timestamp, uri_list_atom, gnome_atom],
                        )
                        .is_ok_and(|cookie| cookie.check().is_ok())
                } else if request.target == timestamp {
                    connection
                        .change_property32(
                            PropMode::REPLACE,
                            request.requestor,
                            property,
                            AtomEnum::INTEGER,
                            &[request.time],
                        )
                        .is_ok_and(|cookie| cookie.check().is_ok())
                } else if request.target == uri_list_atom {
                    connection
                        .change_property8(PropMode::REPLACE, request.requestor, property, uri_list_atom, uri_list)
                        .is_ok_and(|cookie| cookie.check().is_ok())
                } else if request.target == gnome_atom {
                    connection
                        .change_property8(PropMode::REPLACE, request.requestor, property, gnome_atom, gnome)
                        .is_ok_and(|cookie| cookie.check().is_ok())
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
            Event::SelectionClear(clear) if clear.owner == window && clear.selection == clipboard => return Ok(()),
            _ => {}
        }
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

        fn take_ownership(&mut self, _cancel: &CancelToken, timestamp: u32) -> Result<(), BtError> {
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
    fn cancel_while_waiting_before_takeover_prevents_late_ownership_grab() {
        let log = Arc::new(FakeLog::default());
        let (before_tx, before_rx) = channel();
        let (release_tx, release_rx) = channel();
        let session = FakeSession {
            before_tx: Some(before_tx),
            before_release: Some(release_rx),
            ..FakeSession::new(log.clone())
        };
        let cancel = CancelToken::new();
        let cancel_thread = cancel.clone();
        let commit_thread = std::thread::spawn(move || {
            let started = Instant::now();
            let error = commit_session(session, &cancel, Duration::from_secs(2)).unwrap_err();
            (started.elapsed(), error)
        });
        before_rx.recv().unwrap();
        cancel_thread.cancel();
        let (elapsed, error) = commit_thread.join().unwrap();
        assert!(elapsed < Duration::from_secs(1));
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        assert!(!error.maybe_applied());
        let _ = release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(1);
        while *log.destroyed.lock().unwrap() == 0 {
            assert!(Instant::now() < deadline, "工作线程未退出");
            std::thread::sleep(Duration::from_millis(5));
        }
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
