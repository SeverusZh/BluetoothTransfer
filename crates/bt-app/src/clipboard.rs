//! 图形助手的共享会话。独立的蓝牙服务和事件通道不接触普通任务与历史库。

mod cache;
mod session;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bt_api::clipboard::{Clipboard, Kind, ShareEvent};
use bt_core::{BtError, BtErrorKind, ClipboardSettings, DeviceId, ProtectionLevel};
use bt_store::config_file::{load_clipboard, save_clipboard};
use bt_transport::{AcceptHandler, BluetoothTransport, ServiceOptions, TransportStream, CLIPBOARD_UUID};
use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};

use crate::AppPaths;
use session::{issue, Role, SessionFailure};

#[cfg(not(test))]
const RETRY: Duration = Duration::from_secs(4);
#[cfg(test)]
const RETRY: Duration = Duration::from_millis(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);

pub fn load_settings(paths: &AppPaths) -> Result<ClipboardSettings, BtError> {
    load_clipboard(&paths.config_file.with_file_name("clipboard.toml"))
}

pub fn save_settings(paths: &AppPaths, settings: &ClipboardSettings) -> Result<(), BtError> {
    save_clipboard(&paths.config_file.with_file_name("clipboard.toml"), settings)
}

pub struct Sharing {
    pub events: Receiver<ShareEvent>,
    active: Arc<AtomicBool>,
    wake: Sender<()>,
}

impl Drop for Sharing {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        let _ = self.wake.try_send(());
    }
}

pub fn start(paths: &AppPaths, settings: ClipboardSettings, clipboard: Arc<dyn Clipboard>) -> Result<Sharing, BtError> {
    settings.validate()?;
    let peer = settings
        .peer
        .filter(|_| settings.enabled)
        .ok_or_else(|| BtError::invalid("未启用共享剪贴板"))?;
    let (tx, events) = bounded(128);
    let (wake, stop) = bounded(1);
    let active = Arc::new(AtomicBool::new(true));
    let worker = Worker {
        settings,
        peer,
        cache: paths.data_dir.join("clipboard"),
        clipboard,
        events: tx,
        active: active.clone(),
        stop,
    };
    std::thread::Builder::new()
        .name("bt-clipboard".into())
        .spawn(move || worker.run())?;
    Ok(Sharing { events, active, wake })
}

struct Worker {
    settings: ClipboardSettings,
    peer: DeviceId,
    cache: PathBuf,
    clipboard: Arc<dyn Clipboard>,
    events: Sender<ShareEvent>,
    active: Arc<AtomicBool>,
    stop: Receiver<()>,
}

impl Worker {
    fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    fn emit(&self, event: ShareEvent) {
        if matches!(event, ShareEvent::Progress { .. }) {
            if self.events.len() < 16 {
                let _ = self.events.try_send(event);
            }
        } else {
            let received_files = matches!(
                event,
                ShareEvent::Completed {
                    sending: false,
                    kind: Kind::Files,
                    ..
                }
            );
            let _ = self.events.send(event);
            if received_files {
                cache::prune(&self.cache, &*self.clipboard);
            }
        }
    }

    fn report_issue(&self, reason: String) {
        if self.active() {
            self.emit(ShareEvent::ConnectionIssue(reason));
        }
    }

    fn run(&self) {
        while self.active() {
            let result = bt_transport::clipboard_transport()
                .map_err(|error| session::prepare_issue(&error))
                .and_then(|transport| self.serve(&*transport));
            if let Err(reason) = result {
                self.report_issue(reason);
            }
            if !self.active() || self.stop.recv_timeout(RETRY).is_ok() {
                break;
            }
        }
    }

    fn serve(&self, transport: &dyn BluetoothTransport) -> Result<(), String> {
        let local = transport
            .local_address()
            .filter(|id| id != &self.peer && id.as_bytes() != &[0; 6] && id.as_bytes() != &[255; 6])
            .ok_or_else(|| "无法开始共享：本机蓝牙地址不可用".to_string())?;
        let role = if local < self.peer {
            Role::Initiator
        } else {
            Role::Listener
        };
        if !transport.is_paired(&self.peer) {
            return Err(issue(role, "核对配对状态失败", "共享主机未配对或配对状态无法确认"));
        }
        if !self.active() {
            return Ok(());
        }
        // 两端独立确定同一个拨号方，一条连接承载双向变化。
        if role == Role::Initiator {
            self.connect(transport)
        } else {
            self.listen(transport)
        }
    }

    fn connect(&self, transport: &dyn BluetoothTransport) -> Result<(), String> {
        let options = ServiceOptions {
            protection: ProtectionLevel::Encrypt,
            timeout: Some(CONNECT_TIMEOUT),
        };
        while self.active() {
            if !transport.is_paired(&self.peer) {
                return Err(issue(
                    Role::Initiator,
                    "核对配对状态失败",
                    "共享主机未配对或配对状态已失效",
                ));
            }
            match transport.connect_service_with_options(&self.peer, CLIPBOARD_UUID, options) {
                Ok(stream) => self.handle(transport, stream, true),
                Err(error) => {
                    if self.active() {
                        self.report_issue(session::error_issue(Role::Initiator, "查找或连接对端服务失败", &error));
                    }
                }
            }
            if !self.active() || self.stop.recv_timeout(RETRY).is_ok() {
                break;
            }
        }
        Ok(())
    }

    fn listen(&self, transport: &dyn BluetoothTransport) -> Result<(), String> {
        let (tx, rx) = bounded(1);
        let peer = self.peer;
        let active = self.active.clone();
        let start = Arc::new(ListenerStart::new(self.events.clone(), self.active.clone()));
        let handler_start = start.clone();
        let error_start = start.clone();
        let handler_active = active.clone();
        let handler: AcceptHandler = Arc::new(move |mut stream: Box<dyn TransportStream>| {
            if !handler_active.load(Ordering::Acquire) {
                return;
            }
            let rejection = match stream.peer() {
                None => Some(issue(
                    Role::Listener,
                    "核对对端身份失败",
                    "无法确认对端身份，已拒绝连接",
                )),
                Some(id) if id != peer => Some(issue(Role::Listener, "核对对端身份失败", "对端身份不匹配，已拒绝连接")),
                Some(_) => None,
            };
            if let Some(reason) = rejection {
                let _ = stream.close_stream();
                handler_start.report(reason);
                return;
            }
            if !handler_active.load(Ordering::Acquire) {
                return;
            }
            if let Err(error) = tx.try_send(stream) {
                let mut stream = match error {
                    TrySendError::Full(stream) | TrySendError::Disconnected(stream) => stream,
                };
                let _ = stream.close_stream();
            }
        });
        let error_active = active;
        let on_error: Arc<dyn Fn(BtError) + Send + Sync> = Arc::new(move |error| {
            if !error_active.load(Ordering::Acquire) {
                return;
            }
            error_start.report(session::listener_diagnostic_issue(&error));
        });
        transport
            .start_with_diagnostics(CLIPBOARD_UUID, handler, on_error)
            .map_err(|error| session::error_issue(Role::Listener, "启动监听服务失败", &error))?;
        if self.active() {
            self.emit(ShareEvent::Waiting);
        }
        start.open();
        let mut failure = None;
        while self.active() {
            crossbeam_channel::select! {
                recv(self.stop) -> _ => break,
                recv(rx) -> stream => match stream {
                    Ok(stream) => self.handle(transport, stream, false),
                    Err(_) => {
                        if self.active() {
                            failure = Some(issue(Role::Listener, "服务中断", "连接通道已关闭"));
                        }
                        break;
                    }
                },
                default(RETRY) => {
                    if !self.active() {
                        break;
                    }
                    if !transport.is_listening() {
                        failure = Some(issue(Role::Listener, "服务中断", "本机监听已停止"));
                        break;
                    }
                    if !transport.is_paired(&peer) {
                        failure = Some(issue(Role::Listener, "核对配对状态失败", "共享主机未配对或配对状态已失效"));
                        break;
                    }
                }
            }
        }
        let _ = transport.stop();
        match failure {
            Some(reason) => Err(reason),
            None => Ok(()),
        }
    }

    fn handle(&self, transport: &dyn BluetoothTransport, mut stream: Box<dyn TransportStream>, initiator: bool) {
        let result = self.session(transport, &mut *stream, initiator);
        let _ = stream.close_stream();
        if !self.active() {
            return;
        }
        match result {
            Ok(()) => {}
            Err(SessionFailure::BeforeOnline(reason)) => {
                self.emit(ShareEvent::ConnectionIssue(reason));
            }
            Err(SessionFailure::Online(error)) => {
                if !matches!(error.kind(), BtErrorKind::Io | BtErrorKind::Timeout) {
                    self.emit(ShareEvent::Error(error.message().to_owned()));
                }
                self.emit(ShareEvent::Disconnected);
            }
        }
    }
}

struct ListenerStart {
    state: Mutex<(bool, Option<String>)>,
    events: Sender<ShareEvent>,
    active: Arc<AtomicBool>,
}

impl ListenerStart {
    fn new(events: Sender<ShareEvent>, active: Arc<AtomicBool>) -> Self {
        Self {
            state: Mutex::new((false, None)),
            events,
            active,
        }
    }

    fn report(&self, reason: String) {
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.0 {
            let _ = self.events.try_send(ShareEvent::ConnectionIssue(reason));
        } else {
            state.1 = Some(reason);
        }
    }

    fn open(&self) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.0 = true;
        if let Some(reason) = state.1.take() {
            if self.active.load(Ordering::Acquire) {
                let _ = self.events.try_send(ShareEvent::ConnectionIssue(reason));
            }
        }
    }
}

#[cfg(test)]
mod tests;
