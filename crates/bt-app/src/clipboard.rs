//! 图形助手的共享会话。独立的蓝牙服务和事件通道不接触普通任务与历史库。

mod cache;
mod log;
mod session;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bt_api::clipboard::{Clipboard, Kind, ShareEvent};
use bt_core::{BtError, BtErrorKind, ClipboardSettings, DeviceId, ProtectionLevel};
use bt_store::config_file::{load_clipboard, save_clipboard};
use bt_transport::{AcceptHandler, BluetoothTransport, ServiceOptions, TransportStream, CLIPBOARD_UUID};
use crossbeam_channel::{bounded, unbounded, Receiver, Sender, TrySendError};

use crate::AppPaths;
use log::{duration_ms, error_reason, numeric_code, ClipboardLog};
use session::{
    auth_issue, check_pairing, error_issue, issue, prepare_issue, AuthFailure, ClipboardActor, PairMonitor, Role,
    SessionFailure, DIAL_TIMEOUT, PAIR_UNKNOWN_DEADLINE,
};

#[cfg(not(test))]
const RETRY: Duration = Duration::from_secs(4);
#[cfg(test)]
const RETRY: Duration = Duration::from_millis(20);
const SHUTDOWN_JOIN_WAIT: Duration = Duration::from_millis(100);

pub fn load_settings(paths: &AppPaths) -> Result<ClipboardSettings, BtError> {
    load_clipboard(&paths.config_file.with_file_name("clipboard.toml"))
}

pub fn save_settings(paths: &AppPaths, settings: &ClipboardSettings) -> Result<(), BtError> {
    save_clipboard(&paths.config_file.with_file_name("clipboard.toml"), settings)
}

/// 读取独立共享诊断日志文本；目录不存在时返回空字符串。
pub fn read_diagnostics(paths: &AppPaths) -> Result<String, BtError> {
    log::read_text(&paths.clipboard_log_dir)
}

/// 导出独立共享诊断日志到指定路径，返回写入字节数。
pub fn export_diagnostics(paths: &AppPaths, destination: &Path) -> Result<u64, BtError> {
    log::export(&paths.clipboard_log_dir, destination)
}

/// 诊断日志目录；仅供界面显示与打开目录，历史内容不写入普通日志。
pub fn diagnostics_directory(paths: &AppPaths) -> &Path {
    &paths.clipboard_log_dir
}

pub struct Sharing {
    pub events: Receiver<ShareEvent>,
    active: Arc<AtomicBool>,
    wake: Sender<()>,
    interrupt: Arc<Mutex<Option<session::InterruptFn>>>,
    worker: Option<JoinHandle<()>>,
}

impl Sharing {
    fn shutdown(&mut self) {
        self.active.store(false, Ordering::Release);
        let _ = self.wake.try_send(());
        let interrupt = self.interrupt.lock().ok().and_then(|mut slot| slot.take());
        if let Some(interrupt) = interrupt {
            interrupt();
        }
        let Some(worker) = self.worker.take() else {
            return;
        };
        let deadline = Instant::now() + SHUTDOWN_JOIN_WAIT;
        while !worker.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        if worker.is_finished() {
            let _ = worker.join();
        } else {
            let _ = std::thread::Builder::new()
                .name("bt-clipboard-reaper".into())
                .spawn(move || {
                    let _ = worker.join();
                });
        }
    }
}

impl Drop for Sharing {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub type TransportFactory = Arc<dyn Fn() -> Result<Arc<dyn BluetoothTransport>, BtError> + Send + Sync>;

pub fn start(paths: &AppPaths, settings: ClipboardSettings, clipboard: Arc<dyn Clipboard>) -> Result<Sharing, BtError> {
    let factory: TransportFactory = Arc::new(bt_transport::clipboard_transport);
    start_with_factory(paths, settings, clipboard, factory)
}

pub(crate) fn start_with_factory(
    paths: &AppPaths,
    settings: ClipboardSettings,
    clipboard: Arc<dyn Clipboard>,
    factory: TransportFactory,
) -> Result<Sharing, BtError> {
    settings.validate()?;
    let peer = settings
        .peer
        .filter(|_| settings.enabled)
        .ok_or_else(|| BtError::invalid("未启用共享剪贴板"))?;
    let (tx, events) = unbounded();
    let (wake, stop) = bounded(1);
    let active = Arc::new(AtomicBool::new(true));
    let interrupt: Arc<Mutex<Option<session::InterruptFn>>> = Arc::new(Mutex::new(None));
    let logger = Arc::new(ClipboardLog::open(&paths.clipboard_log_dir));
    let worker = Worker {
        settings,
        peer,
        cache: paths.data_dir.join("clipboard"),
        clipboard,
        events: tx,
        active: active.clone(),
        stop,
        interrupt: interrupt.clone(),
        logger: Some(logger),
        factory,
        actor: OnceLock::new(),
    };
    let handle = std::thread::Builder::new()
        .name("bt-clipboard".into())
        .spawn(move || worker.run())?;
    Ok(Sharing {
        events,
        active,
        wake,
        interrupt,
        worker: Some(handle),
    })
}

struct Worker {
    settings: ClipboardSettings,
    peer: DeviceId,
    cache: PathBuf,
    clipboard: Arc<dyn Clipboard>,
    events: Sender<ShareEvent>,
    active: Arc<AtomicBool>,
    stop: Receiver<()>,
    interrupt: Arc<Mutex<Option<session::InterruptFn>>>,
    logger: Option<Arc<ClipboardLog>>,
    factory: TransportFactory,
    actor: OnceLock<ClipboardActor>,
}

impl Worker {
    fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    fn log(&self, role: &'static str, stage: &'static str, reason: &'static str, code: i64, duration: u64) {
        if let Some(logger) = self.logger.as_ref() {
            logger.record(role, stage, reason, code, duration);
        }
    }

    fn emit(&self, event: ShareEvent) {
        if matches!(event, ShareEvent::Progress { .. }) {
            if self.events.len() < 16 {
                let _ = self.events.send(event);
            }
            return;
        }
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

    fn report_issue(&self, reason: String) {
        if self.active() {
            self.emit(ShareEvent::ConnectionIssue(reason));
        }
    }

    fn clipboard_actor(&self) -> Result<&ClipboardActor, BtError> {
        if self.actor.get().is_none() {
            let actor = ClipboardActor::start(self.clipboard.clone(), self.logger.clone())?;
            let _ = self.actor.set(actor);
        }
        self.actor.get().ok_or_else(|| BtError::internal("剪贴板观察未初始化"))
    }

    fn run(&self) {
        let started = std::time::Instant::now();
        self.log("service", "lifecycle", "start", 0, 0);
        while self.active() {
            let result = match (self.factory)() {
                Ok(transport) => {
                    self.log("service", "transport", "ready", 0, 0);
                    self.serve(&*transport)
                }
                Err(error) => {
                    self.log("service", "transport", "unavailable", numeric_code(&error), 0);
                    Err(prepare_issue(&error))
                }
            };
            if let Err(reason) = result {
                self.report_issue(reason);
            }
            if !self.active() || self.stop.recv_timeout(RETRY).is_ok() {
                break;
            }
        }
        self.log("service", "lifecycle", "stop", 0, duration_ms(started));
    }

    fn serve(&self, transport: &dyn BluetoothTransport) -> Result<(), String> {
        std::thread::scope(|scope| {
            let monitor = PairMonitor::spawn(
                scope,
                transport,
                self.peer,
                self.active.clone(),
                self.logger.clone(),
                self.interrupt.clone(),
            );
            let result = self.serve_monitored(transport, &monitor);
            monitor.stop();
            result
        })
    }

    fn serve_monitored(&self, transport: &dyn BluetoothTransport, monitor: &PairMonitor) -> Result<(), String> {
        let started = std::time::Instant::now();
        let local = transport
            .local_address()
            .filter(|id| id != &self.peer && id.as_bytes() != &[0; 6] && id.as_bytes() != &[255; 6])
            .ok_or_else(|| {
                self.log("service", "connect", "address_unavailable", 0, duration_ms(started));
                "无法开始共享：本机蓝牙地址不可用".to_string()
            })?;
        let role = if local < self.peer {
            Role::Initiator
        } else {
            Role::Listener
        };
        self.log(role.log_label(), "lifecycle", "role_ready", 0, duration_ms(started));
        if let Err(failure) = check_pairing(monitor, &self.active, PAIR_UNKNOWN_DEADLINE) {
            self.log(
                role.log_label(),
                "pairing",
                failure.log_reason(),
                0,
                duration_ms(started),
            );
            return Err(auth_issue(role, failure));
        }
        self.log(role.log_label(), "pairing", "ok", 0, duration_ms(started));
        if !self.active() {
            return Ok(());
        }
        // 两端独立确定同一个拨号方，一条连接承载双向变化。
        if role == Role::Initiator {
            self.connect_monitored(transport, monitor)
        } else {
            self.listen_monitored(transport, monitor)
        }
    }

    #[cfg(test)]
    fn connect(&self, transport: &dyn BluetoothTransport) -> Result<(), String> {
        std::thread::scope(|scope| {
            let monitor = PairMonitor::spawn(
                scope,
                transport,
                self.peer,
                self.active.clone(),
                self.logger.clone(),
                self.interrupt.clone(),
            );
            let result = self.connect_monitored(transport, &monitor);
            monitor.stop();
            result
        })
    }

    fn connect_monitored(&self, transport: &dyn BluetoothTransport, monitor: &PairMonitor) -> Result<(), String> {
        let options = ServiceOptions {
            protection: ProtectionLevel::Encrypt,
            timeout: Some(DIAL_TIMEOUT),
        };
        while self.active() {
            if let Err(failure) = check_pairing(monitor, &self.active, PAIR_UNKNOWN_DEADLINE) {
                self.log("initiator", "pairing", failure.log_reason(), 0, 0);
                return Err(auth_issue(Role::Initiator, failure));
            }
            let started = std::time::Instant::now();
            match transport.connect_service_with_options(&self.peer, CLIPBOARD_UUID, options) {
                Ok(stream) => {
                    self.log("initiator", "connect", "ok", 0, duration_ms(started));
                    self.handle_monitored(transport, stream, true, monitor);
                }
                Err(error) => {
                    if self.active() {
                        self.log(
                            "initiator",
                            "connect",
                            error_reason(&error),
                            numeric_code(&error),
                            duration_ms(started),
                        );
                        self.report_issue(error_issue(Role::Initiator, "查找或连接对端服务失败", &error));
                    }
                }
            }
            if !self.active() || self.stop.recv_timeout(RETRY).is_ok() {
                break;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    #[allow(dead_code)]
    fn listen(&self, transport: &dyn BluetoothTransport) -> Result<(), String> {
        std::thread::scope(|scope| {
            let monitor = PairMonitor::spawn(
                scope,
                transport,
                self.peer,
                self.active.clone(),
                self.logger.clone(),
                self.interrupt.clone(),
            );
            let result = self.listen_monitored(transport, &monitor);
            monitor.stop();
            result
        })
    }

    fn listen_monitored(&self, transport: &dyn BluetoothTransport, monitor: &PairMonitor) -> Result<(), String> {
        let started = std::time::Instant::now();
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
        let error_logger = self.logger.clone();
        let on_error: Arc<dyn Fn(BtError) + Send + Sync> = Arc::new(move |error| {
            if !error_active.load(Ordering::Acquire) {
                return;
            }
            if let Some(logger) = error_logger.as_ref() {
                logger.record("listener", "profile", error_reason(&error), numeric_code(&error), 0);
            }
            error_start.report(session::listener_diagnostic_issue(&error));
        });
        if let Err(error) = transport.start_with_diagnostics(CLIPBOARD_UUID, handler, on_error) {
            self.log(
                "listener",
                "listen",
                error_reason(&error),
                numeric_code(&error),
                duration_ms(started),
            );
            return Err(error_issue(Role::Listener, "启动监听服务失败", &error));
        }
        self.log("listener", "listen", "started", 0, duration_ms(started));
        if self.active() {
            self.emit(ShareEvent::Waiting);
        }
        start.open();
        let mut failure = None;
        while self.active() {
            crossbeam_channel::select! {
                recv(self.stop) -> _ => break,
                recv(rx) -> stream => match stream {
                    Ok(stream) => self.handle_monitored(transport, stream, false, monitor),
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
                    if monitor.current() == session::PairState::Unpaired {
                        failure = Some(auth_issue(Role::Listener, AuthFailure::Unpaired));
                        break;
                    }
                }
            }
        }
        let _ = transport.stop();
        self.log("listener", "listen", "stopped", 0, duration_ms(started));
        match failure {
            Some(reason) => Err(reason),
            None => Ok(()),
        }
    }

    #[cfg(test)]
    fn handle(&self, transport: &dyn BluetoothTransport, stream: Box<dyn TransportStream>, initiator: bool) {
        std::thread::scope(|scope| {
            let monitor = PairMonitor::spawn(
                scope,
                transport,
                self.peer,
                self.active.clone(),
                self.logger.clone(),
                self.interrupt.clone(),
            );
            self.handle_monitored(transport, stream, initiator, &monitor);
            monitor.stop();
        });
    }

    fn handle_monitored(
        &self,
        transport: &dyn BluetoothTransport,
        mut stream: Box<dyn TransportStream>,
        initiator: bool,
        monitor: &PairMonitor,
    ) {
        let started = std::time::Instant::now();
        let result = self.session_monitored(transport, &mut *stream, initiator, monitor);
        let _ = stream.close_stream();
        if !self.active() {
            return;
        }
        let role = if initiator { Role::Initiator } else { Role::Listener };
        match result {
            Ok(()) => {}
            Err(SessionFailure::BeforeOnline(reason)) => {
                self.log(role.log_label(), "session", "before_online", 0, duration_ms(started));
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
            let _ = self.events.send(ShareEvent::ConnectionIssue(reason));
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
                let _ = self.events.send(ShareEvent::ConnectionIssue(reason));
            }
        }
    }
}

#[cfg(test)]
mod tests;
