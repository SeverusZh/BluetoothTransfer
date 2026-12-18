//! 图形助手的共享会话。独立的蓝牙服务和事件通道不接触普通任务与历史库。

mod cache;
mod log;
mod session;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use bt_api::clipboard::{Clipboard, Content, Kind, ShareEvent, PLATFORM_UNSUPPORTED_PREFIX};
use bt_core::{BtError, BtErrorKind, ClipboardSettings, DeviceId, ProtectionLevel};
use bt_store::config_file::{load_clipboard, save_clipboard};
use bt_transport::{AcceptHandler, BluetoothTransport, ServiceOptions, TransportStream, CLIPBOARD_UUID};
use crossbeam_channel::{bounded, Receiver, RecvError, RecvTimeoutError, Sender, TryRecvError, TrySendError};

use crate::AppPaths;
use log::{duration_ms, error_reason, numeric_code, ClipboardLog};
use session::{
    auth_issue, check_pairing, error_issue, issue, prepare_issue, AuthFailure, ClipboardActorPool, PairMonitor, Role,
    SessionAuth, SessionFailure, DIAL_TIMEOUT, PAIR_UNKNOWN_DEADLINE,
};

#[cfg(not(test))]
const RETRY: Duration = Duration::from_secs(4);
#[cfg(test)]
const RETRY: Duration = Duration::from_millis(20);
const EVENT_QUEUE_CAPACITY: usize = 64;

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

#[derive(Clone)]
struct EventSink {
    store: Arc<EventStore>,
}

struct EventStore {
    state: Mutex<EventQueueState>,
    cv: Condvar,
}

struct EventQueueState {
    queue: VecDeque<ShareEvent>,
    closed: bool,
}

impl EventStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(EventQueueState {
                queue: VecDeque::new(),
                closed: false,
            }),
            cv: Condvar::new(),
        })
    }

    fn submit(&self, event: ShareEvent) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.closed {
            return;
        }
        match &event {
            ShareEvent::Progress { sending, kind, .. } => {
                let same_series = matches!(
                    state.queue.back(),
                    Some(ShareEvent::Progress {
                        sending: queued_sending,
                        kind: queued_kind,
                        ..
                    }) if *queued_sending == *sending && *queued_kind == *kind
                );
                if same_series {
                    if let Some(last) = state.queue.back_mut() {
                        *last = event;
                    }
                } else if state.queue.len() < EVENT_QUEUE_CAPACITY || evict_oldest_nonterminal(&mut state.queue) {
                    state.queue.push_back(event);
                }
            }
            ShareEvent::ConnectionIssue(_) => {
                state
                    .queue
                    .retain(|queued| !matches!(queued, ShareEvent::ConnectionIssue(_)));
                if state.queue.len() < EVENT_QUEUE_CAPACITY || evict_oldest_nonterminal(&mut state.queue) {
                    state.queue.push_back(event);
                }
            }
            ShareEvent::Waiting => {
                if matches!(state.queue.back(), Some(ShareEvent::Waiting)) {
                    return;
                }
                state.queue.retain(|queued| !matches!(queued, ShareEvent::Waiting));
                if state.queue.len() < EVENT_QUEUE_CAPACITY || evict_oldest_nonterminal(&mut state.queue) {
                    state.queue.push_back(event);
                }
            }
            _ => {
                if state.queue.len() >= EVENT_QUEUE_CAPACITY && !evict_oldest_nonterminal(&mut state.queue) {
                    state.queue.pop_front();
                }
                state.queue.push_back(event);
            }
        }
        self.cv.notify_all();
    }

    fn try_pop(&self) -> Result<ShareEvent, TryRecvError> {
        let Ok(mut state) = self.state.lock() else {
            return Err(TryRecvError::Disconnected);
        };
        if let Some(event) = state.queue.pop_front() {
            self.cv.notify_all();
            return Ok(event);
        }
        if state.closed {
            Err(TryRecvError::Disconnected)
        } else {
            Err(TryRecvError::Empty)
        }
    }

    fn recv_until(&self, deadline: Option<std::time::Instant>) -> Result<ShareEvent, RecvTimeoutError> {
        let Ok(mut state) = self.state.lock() else {
            return Err(RecvTimeoutError::Disconnected);
        };
        loop {
            if let Some(event) = state.queue.pop_front() {
                self.cv.notify_all();
                return Ok(event);
            }
            if state.closed {
                return Err(RecvTimeoutError::Disconnected);
            }
            match deadline {
                None => {
                    state = match self.cv.wait(state) {
                        Ok(guard) => guard,
                        Err(_) => return Err(RecvTimeoutError::Disconnected),
                    };
                }
                Some(deadline) => {
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        return Err(RecvTimeoutError::Timeout);
                    }
                    let wait = deadline.saturating_duration_since(now);
                    match self.cv.wait_timeout(state, wait) {
                        Ok((guard, outcome)) => {
                            state = guard;
                            if outcome.timed_out() && state.queue.is_empty() && !state.closed {
                                return Err(RecvTimeoutError::Timeout);
                            }
                        }
                        Err(_) => return Err(RecvTimeoutError::Disconnected),
                    }
                }
            }
        }
    }

    fn len(&self) -> usize {
        self.state.lock().map(|state| state.queue.len()).unwrap_or(0)
    }

    fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.closed = true;
        }
        self.cv.notify_all();
    }
}

fn evict_oldest_nonterminal(queue: &mut VecDeque<ShareEvent>) -> bool {
    if let Some(index) = queue.iter().position(|event| {
        matches!(
            event,
            ShareEvent::Progress { .. } | ShareEvent::Waiting | ShareEvent::ConnectionIssue(_)
        )
    }) {
        queue.remove(index);
        true
    } else {
        false
    }
}

impl EventSink {
    fn emit(&self, event: ShareEvent) {
        self.store.submit(event);
    }
}

struct EventQueueGuard {
    store: Arc<EventStore>,
}

impl EventQueueGuard {
    fn close(&mut self) {
        self.store.close();
    }
}

impl Drop for EventQueueGuard {
    fn drop(&mut self) {
        self.close();
    }
}

/// 共享事件接收端：有界队列，合并进度与连接问题等非终态事件，保留关键/终态事件。
#[derive(Clone)]
pub struct ShareEventReceiver {
    source: EventSource,
}

#[derive(Clone)]
enum EventSource {
    Queue(Arc<EventStore>),
    Channel(Receiver<ShareEvent>),
}

impl ShareEventReceiver {
    /// 包装普通通道，供测试替身或适配器复用同一接收接口。
    pub fn from_receiver(receiver: Receiver<ShareEvent>) -> Self {
        Self {
            source: EventSource::Channel(receiver),
        }
    }

    pub fn try_recv(&self) -> Result<ShareEvent, TryRecvError> {
        match &self.source {
            EventSource::Queue(store) => store.try_pop(),
            EventSource::Channel(receiver) => receiver.try_recv(),
        }
    }

    pub fn recv(&self) -> Result<ShareEvent, RecvError> {
        match &self.source {
            EventSource::Queue(store) => store.recv_until(None).map_err(|_| RecvError),
            EventSource::Channel(receiver) => receiver.recv(),
        }
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<ShareEvent, RecvTimeoutError> {
        match &self.source {
            EventSource::Queue(store) => store.recv_until(Some(std::time::Instant::now() + timeout)),
            EventSource::Channel(receiver) => receiver.recv_timeout(timeout),
        }
    }

    pub fn recv_deadline(&self, deadline: std::time::Instant) -> Result<ShareEvent, RecvTimeoutError> {
        match &self.source {
            EventSource::Queue(store) => store.recv_until(Some(deadline)),
            EventSource::Channel(receiver) => receiver.recv_deadline(deadline),
        }
    }

    pub fn try_iter(&self) -> std::vec::IntoIter<ShareEvent> {
        let mut events = Vec::new();
        while let Ok(event) = self.try_recv() {
            events.push(event);
        }
        events.into_iter()
    }

    pub fn len(&self) -> usize {
        match &self.source {
            EventSource::Queue(store) => store.len(),
            EventSource::Channel(receiver) => receiver.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn event_channel() -> (EventSink, ShareEventReceiver, EventQueueGuard) {
    let store = EventStore::new();
    (
        EventSink { store: store.clone() },
        ShareEventReceiver {
            source: EventSource::Queue(store.clone()),
        },
        EventQueueGuard { store },
    )
}

struct GenerationControl {
    active: Arc<AtomicBool>,
    wake: Sender<()>,
    interrupt: Arc<Mutex<Option<session::InterruptFn>>>,
    events: Arc<EventStore>,
}

impl GenerationControl {
    fn cancel(&self) {
        self.active.store(false, Ordering::Release);
        let _ = self.wake.try_send(());
        let interrupt = self.interrupt.lock().ok().and_then(|mut slot| slot.take());
        if let Some(interrupt) = interrupt {
            interrupt();
        }
        self.events.close();
    }
}

struct GenerationGate {
    state: Mutex<GenerationState>,
    cv: Condvar,
    actor_budget: Arc<session::ActorBudget>,
}

struct GenerationState {
    latest: u64,
    active: bool,
    active_control: Option<Arc<GenerationControl>>,
}

struct GenerationLease {
    gate: Arc<GenerationGate>,
    control: Arc<GenerationControl>,
}

impl Drop for GenerationLease {
    fn drop(&mut self) {
        if let Ok(mut state) = self.gate.state.lock() {
            state.active = false;
            if state
                .active_control
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, &self.control))
            {
                state.active_control = None;
            }
        }
        self.gate.cv.notify_all();
    }
}

impl GenerationGate {
    fn register(&self) -> u64 {
        let Ok(mut state) = self.state.lock() else {
            return 0;
        };
        state.latest = state.latest.saturating_add(1);
        let id = state.latest;
        if let Some(active) = state.active_control.as_ref() {
            active.cancel();
        }
        self.cv.notify_all();
        id
    }

    fn acquire(self: &Arc<Self>, id: u64, control: Arc<GenerationControl>) -> Option<GenerationLease> {
        let Ok(mut state) = self.state.lock() else {
            return None;
        };
        loop {
            if id == 0 || id != state.latest {
                return None;
            }
            if !state.active {
                state.active = true;
                state.active_control = Some(control.clone());
                return Some(GenerationLease {
                    gate: Arc::clone(self),
                    control,
                });
            }
            state = self.cv.wait(state).ok()?;
        }
    }
}

fn generation_gate(key: &Path) -> Arc<GenerationGate> {
    static GATES: OnceLock<Mutex<HashMap<PathBuf, Arc<GenerationGate>>>> = OnceLock::new();
    let gates = GATES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut gates = gates.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    gates
        .entry(key.to_path_buf())
        .or_insert_with(|| {
            Arc::new(GenerationGate {
                state: Mutex::new(GenerationState {
                    latest: 0,
                    active: false,
                    active_control: None,
                }),
                cv: Condvar::new(),
                actor_budget: Arc::new(session::ActorBudget::new()),
            })
        })
        .clone()
}

pub struct Sharing {
    pub events: ShareEventReceiver,
    active: Arc<AtomicBool>,
    wake: Sender<()>,
    interrupt: Arc<Mutex<Option<session::InterruptFn>>>,
    worker: Option<JoinHandle<()>>,
    event_queue: Option<EventQueueGuard>,
}

impl Sharing {
    fn shutdown(&mut self) {
        self.active.store(false, Ordering::Release);
        let _ = self.wake.try_send(());
        let interrupt = self.interrupt.lock().ok().and_then(|mut slot| slot.take());
        if let Some(interrupt) = interrupt {
            interrupt();
        }
        let _ = self.worker.take();
        if let Some(mut queue) = self.event_queue.take() {
            queue.close();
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
    clipboard.capability()?;
    let (events, events_rx, event_queue) = event_channel();
    let (wake, stop) = bounded(1);
    let active = Arc::new(AtomicBool::new(true));
    let interrupt: Arc<Mutex<Option<session::InterruptFn>>> = Arc::new(Mutex::new(None));
    let log_dir = paths.clipboard_log_dir.clone();
    let control = Arc::new(GenerationControl {
        active: active.clone(),
        wake: wake.clone(),
        interrupt: interrupt.clone(),
        events: event_queue.store.clone(),
    });
    let gate = generation_gate(&paths.data_dir);
    let actor_budget = Arc::clone(&gate.actor_budget);
    let worker = Worker {
        settings,
        peer,
        cache: paths.data_dir.join("clipboard"),
        events,
        active: active.clone(),
        stop,
        interrupt: interrupt.clone(),
        logger: None,
        log_dir,
        factory,
        actors: ClipboardActorPool::new(clipboard, actor_budget),
    };
    let thread_store = event_queue.store.clone();
    let thread_gate = gate.clone();
    let (ready_tx, ready_rx) = bounded::<u64>(1);
    let handle = std::thread::Builder::new().name("bt-clipboard".into()).spawn(move || {
        let _queue_guard = EventQueueGuard { store: thread_store };
        let generation = match ready_rx.recv() {
            Ok(generation) => generation,
            Err(_) => return,
        };
        let Some(lease) = thread_gate.acquire(generation, control) else {
            return;
        };
        let mut worker = worker;
        worker.logger = Some(Arc::new(ClipboardLog::open(&worker.log_dir)));
        worker.run();
        drop(worker);
        drop(lease);
    })?;
    // 新线程创建成功后才取消旧代并注册新代，避免启动失败留下无活动代的真空状态。
    let generation = gate.register();
    if ready_tx.send(generation).is_err() {
        return Err(BtError::internal("共享剪贴板线程提前退出"));
    }
    Ok(Sharing {
        events: events_rx,
        active,
        wake,
        interrupt,
        worker: Some(handle),
        event_queue: Some(event_queue),
    })
}

struct Worker {
    settings: ClipboardSettings,
    peer: DeviceId,
    cache: PathBuf,
    events: EventSink,
    active: Arc<AtomicBool>,
    stop: Receiver<()>,
    interrupt: Arc<Mutex<Option<session::InterruptFn>>>,
    logger: Option<Arc<ClipboardLog>>,
    log_dir: PathBuf,
    factory: TransportFactory,
    actors: ClipboardActorPool,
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
        let received_files = matches!(
            event,
            ShareEvent::Completed {
                sending: false,
                kind: Kind::Files,
                ..
            }
        );
        self.events.emit(event);
        if received_files {
            let current = match self.current_clipboard() {
                Ok(content) => cache::CurrentClipboard::from_read(Ok(content)),
                Err(error) if error.kind() == BtErrorKind::Unsupported => {
                    self.terminate_unsupported(&error);
                    cache::CurrentClipboard::Unavailable
                }
                Err(_) => cache::CurrentClipboard::Unavailable,
            };
            cache::prune_paths(&self.cache, &current);
        }
    }

    fn terminate_unsupported(&self, error: &BtError) {
        if self.active.swap(false, Ordering::AcqRel) {
            self.events.emit(ShareEvent::Error(format!(
                "{PLATFORM_UNSUPPORTED_PREFIX}{}",
                error.message()
            )));
        }
    }

    fn report_issue(&self, reason: String) {
        if self.active() {
            self.emit(ShareEvent::ConnectionIssue(reason));
        }
    }

    fn clipboard_actor_reset(&self) -> Result<(), BtError> {
        self.actors.reset(self.logger.clone())
    }

    fn clipboard_actor_next(&self) -> Result<Option<Content>, BtError> {
        self.actors.next(self.logger.clone())
    }

    fn clipboard_actor_apply(&self, content: Content, auth: SessionAuth, role: &'static str) -> Result<(), BtError> {
        self.actors.apply(self.logger.clone(), content, auth, role)
    }

    fn current_clipboard(&self) -> Result<Option<Content>, BtError> {
        self.actors.current(self.logger.clone())
    }

    fn run(&self) {
        let started = std::time::Instant::now();
        self.log("service", "lifecycle", "start", 0, 0);
        while self.active() {
            let result = match (self.factory)() {
                Ok(transport) => {
                    if !self.active() {
                        break;
                    }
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
        let result = self.session_monitored(transport, &mut *stream, initiator, monitor);
        let _ = stream.close_stream();
        match result {
            Ok(()) => {}
            Err(SessionFailure::BeforeOnline(reason)) => {
                if self.active() {
                    self.emit(ShareEvent::ConnectionIssue(reason));
                }
            }
            Err(SessionFailure::Unsupported(error)) => {
                self.terminate_unsupported(&error);
            }
            Err(SessionFailure::Online(error)) => {
                if !self.active() {
                    return;
                }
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
    events: EventSink,
    active: Arc<AtomicBool>,
}

impl ListenerStart {
    fn new(events: EventSink, active: Arc<AtomicBool>) -> Self {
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
            self.events.emit(ShareEvent::ConnectionIssue(reason));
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
                self.events.emit(ShareEvent::ConnectionIssue(reason));
            }
        }
    }
}

#[cfg(test)]
mod tests;
