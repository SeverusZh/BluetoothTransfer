use std::cell::{Cell, RefCell};
use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bt_api::clipboard::{Clipboard, Content, ShareEvent, Snapshot, WriteCancelCheck};
use bt_core::{BtError, BtErrorKind, DeviceId};
use bt_engine::clipboard::Transfer;
use bt_transport::{BluetoothTransport, TransportStream};
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender, TrySendError};

use super::log::{duration_ms, error_reason, numeric_code, ClipboardLog};
use super::Worker;

const HELLO: &[u8] = b"BTCLIP\x01?";
const ACCEPT: &[u8] = b"BTCLIP\x01!";
pub(super) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const READ_TIMEOUT: Duration = Duration::from_secs(20);
pub(super) const WRITE_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const DIAL_TIMEOUT: Duration = Duration::from_secs(8);
#[cfg(not(test))]
const PAIR_IDLE_INTERVAL: Duration = Duration::from_secs(5);
#[cfg(test)]
const PAIR_IDLE_INTERVAL: Duration = Duration::from_millis(200);
#[cfg(not(test))]
const PAIR_FAST_INTERVAL: Duration = Duration::from_secs(1);
#[cfg(test)]
const PAIR_FAST_INTERVAL: Duration = Duration::from_millis(20);
#[cfg(not(test))]
pub(super) const PAIR_UNKNOWN_DEADLINE: Duration = Duration::from_secs(3);
#[cfg(test)]
pub(super) const PAIR_UNKNOWN_DEADLINE: Duration = Duration::from_millis(250);
#[cfg(not(test))]
const PAIR_FRESHNESS_TTL: Duration = Duration::from_secs(2);
#[cfg(test)]
const PAIR_FRESHNESS_TTL: Duration = Duration::from_millis(100);
pub(super) const WRITE_RETRY_ATTEMPTS: u32 = 3;
pub(super) const WRITE_RETRY_DELAY: Duration = Duration::from_millis(20);
// 新会话的观察基线必须晚于旧会话已提交给系统的写入。
pub(super) static PUBLICATION: Mutex<()> = Mutex::new(());
#[cfg(not(test))]
const POLL_INTERVAL: Duration = Duration::from_millis(400);
#[cfg(test)]
const POLL_INTERVAL: Duration = Duration::from_millis(5);
#[cfg(not(test))]
pub(super) const ACTOR_RESET_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(test)]
pub(super) const ACTOR_RESET_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(not(test))]
pub(super) const ACTOR_NEXT_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(test)]
pub(super) const ACTOR_NEXT_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(not(test))]
pub(super) const ACTOR_APPLY_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(test)]
pub(super) const ACTOR_APPLY_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(not(test))]
pub(super) const ACTOR_CURRENT_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
pub(super) const ACTOR_CURRENT_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(not(test))]
const ACTOR_DROP_GRACE: Duration = Duration::from_millis(250);
#[cfg(test)]
const ACTOR_DROP_GRACE: Duration = Duration::from_millis(60);
pub(super) const MAX_DETACHED_ACTORS: usize = 2;
// 调用方超时撤销与 actor 系统写入提交经同一原子状态互斥竞争。
const APPLY_PENDING: u8 = 0;
const APPLY_COMMITTED: u8 = 1;
const APPLY_CANCELED: u8 = 2;
type AnchorReply<T> = (Result<T, BtError>, Option<CrossThreadAnchor>);
type RecoverReply<T> = (Result<T, BtError>, CrossThreadAnchor);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    Initiator,
    Listener,
}

impl Role {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Initiator => "主动连接",
            Self::Listener => "监听",
        }
    }

    pub(super) const fn log_label(self) -> &'static str {
        match self {
            Self::Initiator => "initiator",
            Self::Listener => "listener",
        }
    }
}

pub(super) enum SessionFailure {
    BeforeOnline(String),
    Unsupported(BtError),
    Online(BtError),
}

fn winrt_hresult(text: &str) -> Option<String> {
    let rest = text.strip_prefix("WinRT ")?;
    for marker in ["HRESULT 0x", "(0x", "（0x", "：0x"] {
        let mut search = rest;
        while let Some((_, tail)) = search.split_once(marker) {
            if let Some(hex) = tail.get(..8) {
                let boundary = tail.as_bytes().get(8).is_none_or(|byte| !byte.is_ascii_hexdigit());
                if boundary && hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return Some(format!("0x{}", hex.to_ascii_uppercase()));
                }
            }
            search = tail;
        }
    }
    None
}

fn append_winrt(reason: &str, error: &BtError) -> String {
    match winrt_hresult(error.message()) {
        Some(code) => format!("{reason}（WinRT HRESULT {code}）"),
        None => reason.to_string(),
    }
}

const WINRT_STAGES: [&str; 12] = [
    "设备查询",
    "服务发现",
    "服务枚举",
    "服务端点",
    "套接字创建",
    "连接请求",
    "连接",
    "保护校验",
    "流构造",
    "连接超时",
    "连接线程启动",
    "连接线程异常结束",
];

fn winrt_stage(text: &str) -> Option<&'static str> {
    let body = text.strip_prefix("WinRT 连接失败：")?;
    let stage = body.split_once('（').map_or(body, |(stage, _)| stage);
    let stage = stage.split('(').next().unwrap_or(stage).trim();
    WINRT_STAGES.iter().copied().find(|known| *known == stage)
}

pub(super) fn issue(role: Role, step: &str, reason: &str) -> String {
    format!("{}：{step}：{reason}", role.label())
}

fn classify(error: &BtError) -> String {
    let message = error.message();
    match error.kind() {
        BtErrorKind::NotFound => "对端服务不存在".to_string(),
        BtErrorKind::Permission if message.contains("认证加密") => {
            "蓝牙连接未满足认证加密要求；旧配对可能未启用认证加密，请在系统蓝牙设置中核对配对码并重新配对".to_string()
        }
        BtErrorKind::Permission if message.contains("配对") => "共享主机未配对或配对状态无法确认".to_string(),
        BtErrorKind::Permission => "权限不足".to_string(),
        BtErrorKind::Protocol => "协议不匹配".to_string(),
        BtErrorKind::Unsupported | BtErrorKind::NotImplemented => "平台不支持".to_string(),
        BtErrorKind::Canceled => "已取消".to_string(),
        BtErrorKind::InvalidArgument => "参数无效".to_string(),
        BtErrorKind::Timeout => "超时".to_string(),
        _ => match winrt_stage(message) {
            Some(stage) => append_winrt(&format!("{stage}失败"), error),
            None => append_winrt("蓝牙通信失败", error),
        },
    }
}

pub(super) fn prepare_issue(error: &BtError) -> String {
    if matches!(error.kind(), BtErrorKind::Unsupported | BtErrorKind::NotImplemented) {
        let text = error.message();
        let hint = if text.contains("D-Bus") || text.contains("BlueZ 服务") {
            "请确认 BlueZ 服务已启动"
        } else if text.contains("适配器") {
            "请确认蓝牙适配器已启用"
        } else if text.contains("RFCOMM") || text.contains("传输实现") {
            "请确认系统蓝牙支持蓝牙剪贴板传输"
        } else {
            "请确认系统蓝牙服务已启用"
        };
        return format!("无法开始共享：蓝牙传输不可用（{hint}）");
    }
    format!("无法开始共享：蓝牙传输不可用（{}）", classify(error))
}

pub(super) fn error_issue(role: Role, step: &str, error: &BtError) -> String {
    issue(role, step, &classify(error))
}

pub(super) fn baseline_issue(role: Role, error: &BtError) -> String {
    let reason = match error.kind() {
        BtErrorKind::Permission => "无法读取剪贴板，权限不足",
        _ => "无法读取剪贴板",
    };
    issue(role, "建立剪贴板基线失败", &append_winrt(reason, error))
}

pub(super) fn listener_diagnostic_issue(error: &BtError) -> String {
    let message = error.message().trim();
    if message.is_empty() {
        return "监听：服务异常".to_string();
    }
    let base = if message.starts_with("监听") {
        message.to_string()
    } else {
        format!("监听：{message}")
    };
    if message.starts_with("WinRT 连接失败：") && message.contains("认证加密") {
        format!("{base}；旧配对可能未启用认证加密，请在系统蓝牙设置中核对配对码并重新配对")
    } else {
        base
    }
}

fn io_reason(error: &std::io::Error) -> String {
    match error.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => "超时".to_string(),
        ErrorKind::UnexpectedEof | ErrorKind::WriteZero => "连接提前关闭".to_string(),
        ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe | ErrorKind::NotConnected => {
            "连接被重置".to_string()
        }
        ErrorKind::PermissionDenied => "权限不足".to_string(),
        ErrorKind::ConnectionRefused => "连接被拒绝".to_string(),
        _ => match winrt_hresult(&error.to_string()) {
            Some(code) => format!("蓝牙通信失败（WinRT HRESULT {code}）"),
            None => "读写失败".to_string(),
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PairState {
    Paired,
    Unpaired,
    Unknown,
}

pub(super) type InterruptFn = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub(super) struct PairMonitor {
    shared: Arc<PairMonitorShared>,
}

struct PairMonitorShared {
    active: Arc<AtomicBool>,
    stop: AtomicBool,
    fast: AtomicBool,
    state: Mutex<PairMonitorState>,
    cv: Condvar,
    logger: Option<Arc<ClipboardLog>>,
    interrupt: Arc<Mutex<Option<InterruptFn>>>,
}

struct PairMonitorState {
    status: PairState,
    revoked: bool,
    last_query_at: Instant,
    confirmed_at: Option<Instant>,
    request: u64,
    served: u64,
}

impl Drop for PairMonitor {
    fn drop(&mut self) {
        if Arc::strong_count(&self.shared) == 1 {
            self.shared.stop.store(true, Ordering::SeqCst);
            self.shared.cv.notify_all();
        }
    }
}

impl PairMonitor {
    pub(super) fn spawn<'scope>(
        scope: &'scope std::thread::Scope<'scope, '_>,
        transport: &'scope dyn BluetoothTransport,
        peer: DeviceId,
        active: Arc<AtomicBool>,
        logger: Option<Arc<ClipboardLog>>,
        interrupt: Arc<Mutex<Option<InterruptFn>>>,
    ) -> Self {
        let now = Instant::now();
        let shared = Arc::new(PairMonitorShared {
            active,
            stop: AtomicBool::new(false),
            fast: AtomicBool::new(false),
            state: Mutex::new(PairMonitorState {
                status: PairState::Unknown,
                revoked: false,
                last_query_at: now.checked_sub(PAIR_IDLE_INTERVAL).unwrap_or(now),
                confirmed_at: None,
                request: 0,
                served: 0,
            }),
            cv: Condvar::new(),
            logger,
            interrupt,
        });
        let thread_shared = shared.clone();
        scope.spawn(move || monitor_loop(thread_shared, transport, peer));
        Self { shared }
    }

    pub(super) fn stop(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.cv.notify_all();
    }

    pub(super) fn set_busy(&self, busy: bool) {
        if self.shared.fast.swap(busy, Ordering::SeqCst) != busy {
            self.shared.cv.notify_all();
        }
    }

    pub(super) fn current(&self) -> PairState {
        let Ok(mut state) = self.shared.state.lock() else {
            return PairState::Unknown;
        };
        if state.revoked {
            return PairState::Unpaired;
        }
        if state.status == PairState::Paired {
            if state.confirmed_at.is_some_and(|at| at.elapsed() <= PAIR_FRESHNESS_TTL) {
                return PairState::Paired;
            }
            state.status = PairState::Unknown;
            state.confirmed_at = None;
            return PairState::Unknown;
        }
        state.status
    }

    pub(super) fn force_refresh(&self, active: &dyn Fn() -> bool, timeout: Duration) -> PairState {
        let deadline = Instant::now() + timeout;
        let seq = {
            let Ok(mut state) = self.shared.state.lock() else {
                return PairState::Unknown;
            };
            if state.revoked {
                return PairState::Unpaired;
            }
            state.request = state.request.saturating_add(1);
            let seq = state.request;
            self.shared.cv.notify_all();
            seq
        };
        let Ok(mut state) = self.shared.state.lock() else {
            return PairState::Unknown;
        };
        loop {
            if state.revoked {
                return PairState::Unpaired;
            }
            if !active() || self.shared.stop.load(Ordering::SeqCst) {
                return PairState::Unknown;
            }
            if state.served >= seq {
                return state.status;
            }
            let now = Instant::now();
            if now >= deadline {
                return PairState::Unknown;
            }
            let wait = (deadline - now).min(Duration::from_millis(50));
            match self.shared.cv.wait_timeout(state, wait) {
                Ok((guard, _)) => state = guard,
                Err(_) => return PairState::Unknown,
            }
        }
    }
}

fn record_pair_result(logger: Option<&Arc<ClipboardLog>>, result: &Result<bool, BtError>, started: Instant) {
    let Some(logger) = logger else {
        return;
    };
    match result {
        Ok(true) => logger.record("service", "pairing", "paired", 0, duration_ms(started)),
        Ok(false) => logger.record("service", "pairing", "unpaired", 0, duration_ms(started)),
        Err(error) => logger.record(
            "service",
            "pairing",
            "unknown_pairing",
            numeric_code(error),
            duration_ms(started),
        ),
    }
}

fn monitor_loop(shared: Arc<PairMonitorShared>, transport: &dyn BluetoothTransport, peer: DeviceId) {
    loop {
        let target = {
            let Ok(mut state) = shared.state.lock() else {
                return;
            };
            loop {
                if shared.stop.load(Ordering::SeqCst) || !shared.active.load(Ordering::Acquire) {
                    return;
                }
                if state.revoked {
                    return;
                }
                let now = Instant::now();
                if state.request > state.served {
                    break Some(state.request);
                }
                let interval = if shared.fast.load(Ordering::Acquire) {
                    PAIR_FAST_INTERVAL
                } else {
                    PAIR_IDLE_INTERVAL
                };
                let elapsed = now.saturating_duration_since(state.last_query_at);
                if elapsed >= interval {
                    break None;
                }
                let wait = (interval - elapsed).min(Duration::from_millis(100));
                match shared.cv.wait_timeout(state, wait) {
                    Ok((guard, _)) => state = guard,
                    Err(_) => return,
                }
            }
        };
        let started = Instant::now();
        let result = transport.query_paired(&peer);
        let unpaired = matches!(result, Ok(false));
        let new_status = match &result {
            Ok(true) => PairState::Paired,
            Ok(false) => PairState::Unpaired,
            Err(_) => PairState::Unknown,
        };
        let changed = {
            let Ok(mut state) = shared.state.lock() else {
                return;
            };
            if state.revoked {
                return;
            }
            let previous = state.status;
            if unpaired {
                state.revoked = true;
                state.status = PairState::Unpaired;
                state.confirmed_at = None;
                state.last_query_at = Instant::now();
                state.served = state.request;
            } else {
                state.status = new_status;
                state.confirmed_at = (new_status == PairState::Paired).then(Instant::now);
                state.last_query_at = Instant::now();
                if let Some(target) = target {
                    state.served = state.served.max(target);
                }
            }
            shared.cv.notify_all();
            previous != state.status
        };
        if unpaired {
            let interrupt = shared.interrupt.lock().ok().and_then(|slot| slot.clone());
            if let Some(interrupt) = interrupt {
                interrupt();
            }
            record_pair_result(shared.logger.as_ref(), &result, started);
            return;
        }
        if changed {
            record_pair_result(shared.logger.as_ref(), &result, started);
        }
    }
}

const AUTH_OK: u8 = 0;
const AUTH_UNPAIRED: u8 = 1;
const AUTH_UNKNOWN: u8 = 2;
const AUTH_STOPPED: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AuthFailure {
    None,
    Unpaired,
    Unknown,
    Stopped,
}

impl AuthFailure {
    const fn code(self) -> u8 {
        match self {
            Self::None => AUTH_OK,
            Self::Unpaired => AUTH_UNPAIRED,
            Self::Unknown => AUTH_UNKNOWN,
            Self::Stopped => AUTH_STOPPED,
        }
    }

    const fn from_code(code: u8) -> Self {
        match code {
            AUTH_UNPAIRED => Self::Unpaired,
            AUTH_UNKNOWN => Self::Unknown,
            AUTH_STOPPED => Self::Stopped,
            _ => Self::None,
        }
    }

    pub(super) const fn log_reason(self) -> &'static str {
        match self {
            Self::None => "ok",
            Self::Unpaired => "revoked",
            Self::Unknown => "unknown_pairing",
            Self::Stopped => "stopped",
        }
    }

    pub(super) fn into_bt_error(self) -> BtError {
        match self {
            Self::Unpaired => BtError::canceled("共享主机已取消配对"),
            Self::Unknown => BtError::canceled("无法确认共享主机配对状态，已暂停并重试"),
            Self::Stopped => BtError::canceled("共享已停止"),
            Self::None => BtError::internal("授权状态异常"),
        }
    }
}

#[derive(Clone)]
pub(super) struct SessionAuth {
    active: Arc<AtomicBool>,
    monitor: PairMonitor,
    failure: Arc<AtomicU8>,
    revoked: Arc<AtomicBool>,
}

impl SessionAuth {
    pub(super) fn new(active: Arc<AtomicBool>, monitor: PairMonitor) -> Self {
        Self {
            active,
            monitor,
            failure: Arc::new(AtomicU8::new(AUTH_OK)),
            revoked: Arc::new(AtomicBool::new(false)),
        }
    }

    fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub(super) fn failure(&self) -> AuthFailure {
        if self.revoked.load(Ordering::Acquire) {
            return AuthFailure::Unpaired;
        }
        if self.monitor.current() == PairState::Unpaired {
            self.set_failure(AuthFailure::Unpaired);
            return AuthFailure::Unpaired;
        }
        AuthFailure::from_code(self.failure.load(Ordering::Acquire))
    }

    fn set_failure(&self, failure: AuthFailure) {
        if failure == AuthFailure::Unpaired {
            self.revoked.store(true, Ordering::Release);
        }
        self.failure.store(failure.code(), Ordering::Release);
    }

    fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }

    pub(super) fn quick(&self) -> bool {
        if !self.active() || self.is_revoked() {
            return false;
        }
        if self.monitor.current() == PairState::Unpaired {
            self.set_failure(AuthFailure::Unpaired);
            return false;
        }
        true
    }

    /// 数据块边界检查：缓存为已配对时直接通过，未知时暂停限时重试，撤权锁存后立即拒绝。
    pub(super) fn boundary(&self, deadline: Duration) -> bool {
        if !self.quick() {
            return false;
        }
        match self.monitor.current() {
            PairState::Paired => true,
            PairState::Unpaired => {
                self.set_failure(AuthFailure::Unpaired);
                false
            }
            PairState::Unknown => self.force(deadline).is_ok(),
        }
    }

    /// 持锁写入前的非阻塞授权快照；撤权、停止或未知状态立即拒绝，不发起查询。
    pub(super) fn fast_authorized(&self) -> Result<(), AuthFailure> {
        if !self.active() {
            return Err(AuthFailure::Stopped);
        }
        if self.is_revoked() {
            self.set_failure(AuthFailure::Unpaired);
            return Err(AuthFailure::Unpaired);
        }
        match self.monitor.current() {
            PairState::Paired => match AuthFailure::from_code(self.failure.load(Ordering::Acquire)) {
                AuthFailure::Unknown => Err(AuthFailure::Unknown),
                AuthFailure::Unpaired => {
                    self.set_failure(AuthFailure::Unpaired);
                    Err(AuthFailure::Unpaired)
                }
                AuthFailure::Stopped => Err(AuthFailure::Stopped),
                AuthFailure::None => Ok(()),
            },
            PairState::Unpaired => {
                self.set_failure(AuthFailure::Unpaired);
                Err(AuthFailure::Unpaired)
            }
            PairState::Unknown => {
                self.set_failure(AuthFailure::Unknown);
                Err(AuthFailure::Unknown)
            }
        }
    }

    pub(super) fn force(&self, deadline: Duration) -> Result<(), AuthFailure> {
        if self.is_revoked() {
            self.set_failure(AuthFailure::Unpaired);
            return Err(AuthFailure::Unpaired);
        }
        let until = Instant::now() + deadline;
        loop {
            if self.is_revoked() {
                self.set_failure(AuthFailure::Unpaired);
                return Err(AuthFailure::Unpaired);
            }
            if !self.active() {
                self.set_failure(AuthFailure::Stopped);
                return Err(AuthFailure::Stopped);
            }
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.set_failure(AuthFailure::Unknown);
                return Err(AuthFailure::Unknown);
            }
            match self.monitor.force_refresh(&|| self.active(), remaining) {
                PairState::Paired => {
                    if self.is_revoked() {
                        self.set_failure(AuthFailure::Unpaired);
                        return Err(AuthFailure::Unpaired);
                    }
                    self.set_failure(AuthFailure::None);
                    return Ok(());
                }
                PairState::Unpaired => {
                    self.set_failure(AuthFailure::Unpaired);
                    return Err(AuthFailure::Unpaired);
                }
                PairState::Unknown => {
                    if !self.active() {
                        self.set_failure(AuthFailure::Stopped);
                        return Err(AuthFailure::Stopped);
                    }
                    let now = Instant::now();
                    if now >= until {
                        self.set_failure(AuthFailure::Unknown);
                        return Err(AuthFailure::Unknown);
                    }
                    let pause = (until - now).min(Duration::from_millis(10));
                    std::thread::sleep(pause);
                }
            }
        }
    }
}

pub(super) fn check_pairing(
    monitor: &PairMonitor,
    active: &Arc<AtomicBool>,
    deadline: Duration,
) -> Result<(), AuthFailure> {
    let auth = SessionAuth::new(active.clone(), monitor.clone());
    auth.force(deadline)
}

pub(super) fn auth_issue(role: Role, failure: AuthFailure) -> String {
    let reason = match failure {
        AuthFailure::Unpaired => "共享主机已取消配对",
        AuthFailure::Unknown => "配对状态无法确认，已暂停并重试",
        AuthFailure::Stopped => "共享已停止",
        AuthFailure::None => "配对状态异常",
    };
    issue(role, "核对配对状态失败", reason)
}

fn io_log_code(error: &std::io::Error) -> i64 {
    error.raw_os_error().map(i64::from).unwrap_or(0)
}

fn log_handshake(logger: Option<&ClipboardLog>, role: Role, reason: &'static str, code: i64, elapsed: u64) {
    if let Some(logger) = logger {
        logger.record(role.log_label(), "handshake", reason, code, elapsed);
    }
}

fn arm_handshake(
    stream: &mut dyn TransportStream,
    deadline: Instant,
    started: Instant,
    role: Role,
    logger: Option<&ClipboardLog>,
    step: &'static str,
) -> Result<(), String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        log_handshake(logger, role, "timeout", 0, duration_ms(started));
        return Err(issue(role, step, "超时"));
    }
    stream.set_timeouts(Some(remaining), Some(remaining)).map_err(|error| {
        log_handshake(
            logger,
            role,
            "timeout_setup",
            numeric_code(&error),
            duration_ms(started),
        );
        error_issue(role, "设置握手超时失败", &error)
    })
}

fn handshake_write(
    stream: &mut dyn TransportStream,
    bytes: &[u8],
    deadline: Instant,
    started: Instant,
    role: Role,
    logger: Option<&ClipboardLog>,
    step: &'static str,
) -> Result<(), String> {
    let mut offset = 0usize;
    while offset < bytes.len() {
        arm_handshake(stream, deadline, started, role, logger, step)?;
        match stream.write(&bytes[offset..]) {
            Ok(0) => {
                log_handshake(logger, role, "write_failed", 0, duration_ms(started));
                return Err(issue(role, step, "连接提前关闭"));
            }
            Ok(written) => offset += written,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => {
                log_handshake(logger, role, "write_failed", io_log_code(&error), duration_ms(started));
                return Err(issue(role, step, &io_reason(&error)));
            }
        }
    }
    arm_handshake(stream, deadline, started, role, logger, step)?;
    match stream.flush() {
        Ok(()) => Ok(()),
        Err(error) => {
            log_handshake(logger, role, "write_failed", io_log_code(&error), duration_ms(started));
            Err(issue(role, step, &io_reason(&error)))
        }
    }
}

fn handshake_read(
    stream: &mut dyn TransportStream,
    buffer: &mut [u8],
    deadline: Instant,
    started: Instant,
    role: Role,
    logger: Option<&ClipboardLog>,
    step: &'static str,
) -> Result<(), String> {
    let mut offset = 0usize;
    while offset < buffer.len() {
        arm_handshake(stream, deadline, started, role, logger, step)?;
        match stream.read(&mut buffer[offset..]) {
            Ok(0) => {
                log_handshake(logger, role, "read_failed", 0, duration_ms(started));
                return Err(issue(role, step, "连接提前关闭"));
            }
            Ok(read) => offset += read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => {
                log_handshake(logger, role, "read_failed", io_log_code(&error), duration_ms(started));
                return Err(issue(role, step, &io_reason(&error)));
            }
        }
    }
    Ok(())
}

fn handshake(
    stream: &mut dyn TransportStream,
    role: Role,
    auth: &SessionAuth,
    logger: Option<&ClipboardLog>,
) -> Result<(), String> {
    handshake_until(stream, role, auth, logger, HANDSHAKE_TIMEOUT)
}

fn handshake_until(
    stream: &mut dyn TransportStream,
    role: Role,
    auth: &SessionAuth,
    logger: Option<&ClipboardLog>,
    timeout: Duration,
) -> Result<(), String> {
    if let Err(failure) = auth.force(PAIR_UNKNOWN_DEADLINE) {
        log_handshake(logger, role, failure.log_reason(), 0, 0);
        return Err(auth_issue(role, failure));
    }
    let started = Instant::now();
    let deadline = started + timeout;
    let result = match role {
        Role::Initiator => {
            handshake_write(stream, HELLO, deadline, started, role, logger, "写握手请求失败")?;
            let mut response = [0u8; 8];
            handshake_read(
                stream,
                &mut response,
                deadline,
                started,
                role,
                logger,
                "等待握手应答失败",
            )?;
            if response != ACCEPT {
                log_handshake(logger, role, "protocol", 0, duration_ms(started));
                Err(issue(role, "等待握手应答失败", "协议版本或握手内容不匹配"))
            } else {
                Ok(())
            }
        }
        Role::Listener => {
            let mut request = [0u8; 8];
            handshake_read(
                stream,
                &mut request,
                deadline,
                started,
                role,
                logger,
                "等待握手请求失败",
            )?;
            if request != HELLO {
                log_handshake(logger, role, "protocol", 0, duration_ms(started));
                return Err(issue(role, "等待握手请求失败", "协议版本或握手内容不匹配"));
            }
            handshake_write(stream, ACCEPT, deadline, started, role, logger, "写握手应答失败")?;
            Ok(())
        }
    };
    if result.is_ok() {
        log_handshake(logger, role, "ok", 0, duration_ms(started));
    }
    result
}

#[derive(Clone, Debug)]
pub(super) enum CrossThreadAnchor {
    ColdUnknown,
    ChangedUnknown,
    Known(Snapshot),
}

const STABLE_SAMPLE_ATTEMPTS: u32 = 3;

struct StableState {
    revision: Option<u64>,
    snapshot: Snapshot,
}

enum StableSample {
    Stable(StableState),
    ObserverLost(Snapshot),
    Unstable,
}

struct SampleOutcome {
    sample: StableSample,
    drifted: bool,
}

fn sample_stable_state(clipboard: &Arc<dyn Clipboard>, max_attempts: u32) -> Result<SampleOutcome, BtError> {
    let mut drifted = false;
    for _ in 0..max_attempts.max(1) {
        let revision_before = clipboard.revision();
        let snapshot = clipboard.snapshot()?;
        let revision_after = clipboard.revision();
        if matches!((revision_before, revision_after), (Some(left), Some(right)) if left != right) {
            drifted = true;
        }
        if revision_before == revision_after {
            return Ok(SampleOutcome {
                sample: StableSample::Stable(StableState {
                    revision: revision_before,
                    snapshot,
                }),
                drifted,
            });
        }
        if revision_before.is_none() || revision_after.is_none() {
            return Ok(SampleOutcome {
                sample: StableSample::ObserverLost(snapshot),
                drifted,
            });
        }
    }
    Ok(SampleOutcome {
        sample: StableSample::Unstable,
        drifted,
    })
}

fn drifted_anchor(old_anchor: &CrossThreadAnchor, drifted: bool) -> CrossThreadAnchor {
    match old_anchor {
        CrossThreadAnchor::ColdUnknown if drifted => CrossThreadAnchor::ChangedUnknown,
        other => other.clone(),
    }
}

/// 没有系统变更序号时保留严格快照基线，断开后立即释放。
pub(super) struct Watch {
    clipboard: Arc<dyn Clipboard>,
    revision: Option<u64>,
    value: Option<Content>,
    pub(super) baseline_snapshot: Option<Snapshot>,
    anchor: CrossThreadAnchor,
    pending: Option<Snapshot>,
    echo: Option<(Content, Instant)>,
    suppressed: Option<Content>,
}

impl Watch {
    pub(super) fn baseline(clipboard: Arc<dyn Clipboard>) -> Result<Self, BtError> {
        clipboard.capability()?;
        let _guard = PUBLICATION.lock().map_err(|_| BtError::internal("更新剪贴板失败"))?;
        let revision = clipboard.revision();
        let (value, baseline_snapshot, anchor) = if revision.is_none() {
            match clipboard.snapshot() {
                Ok(snapshot) => (
                    content_from_snapshot(&snapshot),
                    Some(snapshot.clone()),
                    CrossThreadAnchor::Known(snapshot),
                ),
                Err(error) if error.kind() == BtErrorKind::Unsupported => return Err(error),
                Err(_) => (None, None, CrossThreadAnchor::ColdUnknown),
            }
        } else {
            (None, None, CrossThreadAnchor::ColdUnknown)
        };
        Ok(Self {
            clipboard,
            revision,
            value,
            baseline_snapshot,
            anchor,
            pending: None,
            echo: None,
            suppressed: None,
        })
    }

    fn from_reanchor(clipboard: Arc<dyn Clipboard>, revision: Option<u64>, snapshot: Snapshot) -> Self {
        let (value, baseline_snapshot) = if revision.is_none() {
            (content_from_snapshot(&snapshot), Some(snapshot.clone()))
        } else {
            (None, None)
        };
        Self {
            clipboard,
            revision,
            value,
            baseline_snapshot,
            anchor: CrossThreadAnchor::Known(snapshot),
            pending: None,
            echo: None,
            suppressed: None,
        }
    }

    fn probe_recovery(clipboard: &Arc<dyn Clipboard>) -> Result<SampleOutcome, BtError> {
        clipboard.capability()?;
        let _guard = PUBLICATION.lock().map_err(|_| BtError::internal("更新剪贴板失败"))?;
        sample_stable_state(clipboard, STABLE_SAMPLE_ATTEMPTS)
    }

    fn recover_next(
        clipboard: Arc<dyn Clipboard>,
        old_anchor: &CrossThreadAnchor,
    ) -> (Result<(Self, Option<Content>), BtError>, CrossThreadAnchor) {
        let outcome = match Self::probe_recovery(&clipboard) {
            Ok(outcome) => outcome,
            Err(error) => return (Err(error), old_anchor.clone()),
        };
        let effective = drifted_anchor(old_anchor, outcome.drifted);
        match outcome.sample {
            StableSample::Stable(state) => {
                let item = gap_shareable(&effective, &state.snapshot);
                let watch = Self::from_reanchor(clipboard, state.revision, state.snapshot);
                let anchor = watch.cross_thread_anchor();
                (Ok((watch, item)), anchor)
            }
            StableSample::ObserverLost(snapshot) => {
                if matches!(effective, CrossThreadAnchor::ChangedUnknown) {
                    let mut watch = Self::from_reanchor(clipboard, None, snapshot);
                    watch.anchor = CrossThreadAnchor::ChangedUnknown;
                    watch.baseline_snapshot = None;
                    watch.value = None;
                    let anchor = watch.cross_thread_anchor();
                    (Ok((watch, None)), anchor)
                } else {
                    let item = gap_shareable(&effective, &snapshot);
                    let watch = Self::from_reanchor(clipboard, None, snapshot);
                    let anchor = watch.cross_thread_anchor();
                    (Ok((watch, item)), anchor)
                }
            }
            StableSample::Unstable => (Err(BtError::busy("剪贴板已更新")), effective),
        }
    }

    fn recover_apply(
        clipboard: Arc<dyn Clipboard>,
        old_anchor: &CrossThreadAnchor,
    ) -> (Result<(Self, bool), BtError>, CrossThreadAnchor) {
        let outcome = match Self::probe_recovery(&clipboard) {
            Ok(outcome) => outcome,
            Err(error) => return (Err(error), old_anchor.clone()),
        };
        let effective = drifted_anchor(old_anchor, outcome.drifted);
        let state = match outcome.sample {
            StableSample::Stable(state) => state,
            StableSample::ObserverLost(snapshot) => StableState {
                revision: None,
                snapshot,
            },
            StableSample::Unstable => return (Err(BtError::busy("剪贴板已更新")), effective),
        };
        let allowed = anchor_matches(&effective, &state.snapshot);
        let pending = if !allowed && gap_shareable(&effective, &state.snapshot).is_some() {
            Some(state.snapshot.clone())
        } else {
            None
        };
        let mut watch = Self::from_reanchor(clipboard, state.revision, state.snapshot);
        if !allowed {
            watch.anchor = effective.clone();
            if watch.revision.is_none() {
                match &effective {
                    CrossThreadAnchor::Known(old) => {
                        watch.baseline_snapshot = Some(old.clone());
                        watch.value = content_from_snapshot(old);
                    }
                    CrossThreadAnchor::ColdUnknown | CrossThreadAnchor::ChangedUnknown => {
                        watch.baseline_snapshot = None;
                        watch.value = None;
                    }
                }
            }
        }
        watch.pending = pending;
        let anchor = watch.cross_thread_anchor();
        (Ok((watch, allowed)), anchor)
    }

    fn cross_thread_anchor(&self) -> CrossThreadAnchor {
        self.anchor.clone()
    }

    fn mark_local_change_if_cold(&mut self) {
        if matches!(self.anchor, CrossThreadAnchor::ColdUnknown) {
            self.anchor = CrossThreadAnchor::ChangedUnknown;
        }
    }

    fn invalidate_revision_preserve(&mut self) {
        if self.revision.is_some() {
            self.revision = None;
            self.value = None;
            if self.baseline_snapshot.is_none() {
                self.baseline_snapshot = match &self.anchor {
                    CrossThreadAnchor::Known(snapshot) => Some(snapshot.clone()),
                    CrossThreadAnchor::ColdUnknown | CrossThreadAnchor::ChangedUnknown => None,
                };
            }
        }
    }

    fn capture_pending(&mut self, snapshot: Snapshot, allow_unknown: bool) {
        if self.pending.is_some() || content_from_snapshot(&snapshot).is_none() {
            return;
        }
        let differs = match &self.anchor {
            CrossThreadAnchor::Known(old) => !snapshot_matches(Some(old), &snapshot),
            CrossThreadAnchor::ChangedUnknown => true,
            CrossThreadAnchor::ColdUnknown => allow_unknown,
        };
        if differs {
            self.pending = Some(snapshot);
        }
    }

    fn next(&mut self) -> Result<Option<Content>, BtError> {
        let revision = self.clipboard.revision();
        if revision.is_some() && revision == self.revision {
            self.expire_echo();
            if let Some(pending) = self.pending.take() {
                self.anchor = CrossThreadAnchor::Known(pending.clone());
                return Ok(self.finish_observed(content_from_snapshot(&pending)));
            }
            return Ok(None);
        }
        if revision.is_none() && self.revision.is_some() {
            self.invalidate_revision_preserve();
            self.expire_echo();
            return Ok(None);
        }
        if revision.is_none() {
            return self.next_unordered();
        }
        if self.revision.is_none() {
            return self.next_ordered_after_switch();
        }
        self.next_ordered_changed()
    }

    fn next_unordered(&mut self) -> Result<Option<Content>, BtError> {
        let snapshot = match self.clipboard.snapshot() {
            Ok(snapshot) => snapshot,
            Err(error) if error.kind() == BtErrorKind::Unsupported => return Err(error),
            Err(_) => return Ok(None),
        };
        let pending = self.pending.take();
        if self.baseline_snapshot.is_none() {
            let observed_change = pending.is_some() || matches!(self.anchor, CrossThreadAnchor::ChangedUnknown);
            self.baseline_snapshot = Some(snapshot.clone());
            self.value = content_from_snapshot(&snapshot);
            self.anchor = CrossThreadAnchor::Known(snapshot.clone());
            self.expire_echo();
            if observed_change {
                return Ok(self.finish_observed(content_from_snapshot(&snapshot)));
            }
            return Ok(None);
        }
        if poll_snapshot_unchanged(self.baseline_snapshot.as_ref(), &snapshot) {
            self.anchor = CrossThreadAnchor::Known(snapshot.clone());
            let matched = pending
                .as_ref()
                .is_some_and(|pending| snapshot_matches(Some(pending), &snapshot));
            if matched {
                let content = content_from_snapshot(&snapshot);
                self.value = content.clone();
                self.expire_echo();
                return Ok(self.finish_observed(content));
            }
            self.expire_echo();
            return Ok(None);
        }
        self.baseline_snapshot = Some(snapshot.clone());
        let content = content_from_snapshot(&snapshot);
        self.value = content.clone();
        self.anchor = CrossThreadAnchor::Known(snapshot);
        self.expire_echo();
        Ok(self.finish_observed(content))
    }

    fn next_ordered_after_switch(&mut self) -> Result<Option<Content>, BtError> {
        let outcome = sample_stable_state(&self.clipboard, STABLE_SAMPLE_ATTEMPTS)?;
        if outcome.drifted {
            self.mark_local_change_if_cold();
        }
        match outcome.sample {
            StableSample::Stable(state) => match state.revision {
                Some(revision) => {
                    let snapshot = state.snapshot;
                    let pending = self.pending.take();
                    if pending
                        .as_ref()
                        .is_some_and(|pending| snapshot_matches(Some(pending), &snapshot))
                    {
                        self.revision = Some(revision);
                        self.anchor = CrossThreadAnchor::Known(snapshot.clone());
                        self.baseline_snapshot = None;
                        self.value = None;
                        self.expire_echo();
                        return Ok(self.finish_observed(content_from_snapshot(&snapshot)));
                    }
                    let local_change = pending.is_some() || matches!(self.anchor, CrossThreadAnchor::ChangedUnknown);
                    let known = matches!(self.anchor, CrossThreadAnchor::Known(_));
                    let unchanged = anchor_matches(&self.anchor, &snapshot);
                    self.revision = Some(revision);
                    self.anchor = CrossThreadAnchor::Known(snapshot.clone());
                    self.baseline_snapshot = None;
                    self.value = None;
                    self.expire_echo();
                    if (known && !unchanged) || local_change {
                        return Ok(self.finish_observed(content_from_snapshot(&snapshot)));
                    }
                    Ok(None)
                }
                None => {
                    self.revision = None;
                    if self.baseline_snapshot.is_none() {
                        self.baseline_snapshot = match &self.anchor {
                            CrossThreadAnchor::Known(snapshot) => Some(snapshot.clone()),
                            CrossThreadAnchor::ColdUnknown | CrossThreadAnchor::ChangedUnknown => None,
                        };
                    }
                    self.capture_pending(state.snapshot, false);
                    self.expire_echo();
                    Ok(None)
                }
            },
            StableSample::ObserverLost(snapshot) => {
                self.revision = None;
                if self.baseline_snapshot.is_none() {
                    self.baseline_snapshot = match &self.anchor {
                        CrossThreadAnchor::Known(old) => Some(old.clone()),
                        CrossThreadAnchor::ColdUnknown | CrossThreadAnchor::ChangedUnknown => None,
                    };
                }
                self.capture_pending(snapshot, false);
                self.expire_echo();
                Ok(None)
            }
            StableSample::Unstable => {
                self.invalidate_revision_preserve();
                self.expire_echo();
                Ok(None)
            }
        }
    }

    fn next_ordered_changed(&mut self) -> Result<Option<Content>, BtError> {
        self.mark_local_change_if_cold();
        let outcome = sample_stable_state(&self.clipboard, STABLE_SAMPLE_ATTEMPTS)?;
        if outcome.drifted {
            self.mark_local_change_if_cold();
        }
        match outcome.sample {
            StableSample::Stable(state) => match state.revision {
                Some(revision) => {
                    let snapshot = state.snapshot;
                    let pending = self.pending.take();
                    if pending
                        .as_ref()
                        .is_some_and(|pending| snapshot_matches(Some(pending), &snapshot))
                    {
                        self.revision = Some(revision);
                        self.anchor = CrossThreadAnchor::Known(snapshot.clone());
                        self.baseline_snapshot = None;
                        self.value = None;
                        self.expire_echo();
                        return Ok(self.finish_observed(content_from_snapshot(&snapshot)));
                    }
                    self.revision = Some(revision);
                    self.anchor = CrossThreadAnchor::Known(snapshot.clone());
                    self.baseline_snapshot = None;
                    self.value = None;
                    self.expire_echo();
                    Ok(self.finish_observed(content_from_snapshot(&snapshot)))
                }
                None => {
                    self.invalidate_revision_preserve();
                    self.capture_pending(state.snapshot, true);
                    self.expire_echo();
                    Ok(None)
                }
            },
            StableSample::ObserverLost(snapshot) => {
                self.invalidate_revision_preserve();
                self.capture_pending(snapshot, true);
                self.expire_echo();
                Ok(None)
            }
            StableSample::Unstable => {
                self.invalidate_revision_preserve();
                self.expire_echo();
                Ok(None)
            }
        }
    }

    fn finish_observed(&mut self, content: Option<Content>) -> Option<Content> {
        if let Some(suppressed) = self.suppressed.as_ref() {
            if Some(suppressed) == content.as_ref() {
                self.suppressed = None;
                self.echo = None;
                return None;
            }
            self.suppressed = None;
        }
        if self
            .echo
            .take()
            .is_some_and(|(written, _)| Some(&written) == content.as_ref())
        {
            return None;
        }
        content
    }

    fn expire_echo(&mut self) {
        if self
            .echo
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(1))
        {
            self.echo = None;
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn apply(
        &mut self,
        item: Content,
        authorize: &dyn Fn() -> Result<(), BtError>,
        authorize_fast: &dyn Fn() -> Result<(), BtError>,
    ) -> Result<(), BtError> {
        self.apply_cancellable(item, authorize, authorize_fast, None, None)
    }

    fn apply_cancellable(
        &mut self,
        item: Content,
        authorize: &dyn Fn() -> Result<(), BtError>,
        authorize_fast: &dyn Fn() -> Result<(), BtError>,
        cancel: Option<&WriteCancelCheck>,
        commit: Option<&AtomicU8>,
    ) -> Result<(), BtError> {
        item.validate_write()?;
        authorize()?;
        if self.pending.is_some() || matches!(self.anchor, CrossThreadAnchor::ChangedUnknown) {
            return Err(BtError::busy("剪贴板已更新"));
        }
        let observed_revision = self.clipboard.revision();
        if observed_revision.is_none() {
            self.invalidate_revision_preserve();
        }
        let expected_revision = self.revision;
        let observed_mismatch = matches!(
            (observed_revision, expected_revision),
            (Some(observed), Some(expected)) if observed != expected
        );
        if observed_mismatch {
            self.mark_local_change_if_cold();
            self.invalidate_revision_preserve();
        }
        if !observed_mismatch && self.revision.is_none() {
            if observed_revision.is_some() {
                let snapshot = self.clipboard.snapshot()?;
                if !anchor_matches(&self.anchor, &snapshot) {
                    if gap_shareable(&self.anchor, &snapshot).is_some() && self.pending.is_none() {
                        self.pending = Some(snapshot);
                    }
                    return Err(BtError::busy("剪贴板已更新"));
                }
                self.revision = observed_revision;
                self.anchor = CrossThreadAnchor::Known(snapshot);
                self.baseline_snapshot = None;
                self.value = None;
            } else if self.baseline_snapshot.is_none() {
                if let CrossThreadAnchor::Known(snapshot) = &self.anchor {
                    self.baseline_snapshot = Some(snapshot.clone());
                }
            }
        }
        let mut prepared = match self.clipboard.prepare_write(item) {
            Ok(prepared) => prepared,
            Err(_) if observed_mismatch => return Err(BtError::busy("剪贴板已更新")),
            Err(error) => return Err(error),
        };
        let written = match prepared.content() {
            Ok(written) => written,
            Err(_) if observed_mismatch => return Err(BtError::busy("剪贴板已更新")),
            Err(error) => return Err(error),
        };
        let guard = PUBLICATION.lock().map_err(|_| BtError::internal("更新剪贴板失败"))?;
        let revision = expected_revision;
        let snapshot_needed = expected_revision.is_none();
        let observer_lost = Cell::new(false);
        let revision_changed = Cell::new(false);
        let mismatched = RefCell::new(None);
        let mut attempts = 0u32;
        let result = loop {
            let result = prepared.commit_cancellable(
                snapshot_needed,
                &|snapshot| {
                    match revision {
                        Some(revision) => {
                            let current = self.clipboard.revision();
                            let current_mismatch = current != Some(revision);
                            if current_mismatch {
                                if current.is_none() {
                                    observer_lost.set(true);
                                } else {
                                    revision_changed.set(true);
                                }
                            }
                            if observed_mismatch || current_mismatch {
                                return Err(BtError::busy("剪贴板已更新"));
                            }
                        }
                        None => {
                            if !snapshot_matches(self.baseline_snapshot.as_ref(), snapshot) {
                                *mismatched.borrow_mut() = Some(snapshot.clone());
                                return Err(BtError::busy("剪贴板已更新"));
                            }
                        }
                    }
                    authorize_fast()?;
                    if let Some(commit) = commit {
                        match commit.compare_exchange(
                            APPLY_PENDING,
                            APPLY_COMMITTED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        ) {
                            Ok(_) | Err(APPLY_COMMITTED) => {}
                            Err(_) => return Err(BtError::canceled("剪贴板写入已取消")),
                        }
                    }
                    Ok(())
                },
                cancel,
            );
            match result {
                Ok(()) => break Ok(()),
                Err(error)
                    if error.kind() == BtErrorKind::Busy
                        && error.message() == "剪贴板被占用"
                        && attempts < WRITE_RETRY_ATTEMPTS =>
                {
                    attempts += 1;
                    std::thread::sleep(WRITE_RETRY_DELAY);
                }
                Err(error) => break Err(error),
            }
        };
        drop(prepared);
        if observer_lost.get() || revision_changed.get() || observed_mismatch {
            self.mark_local_change_if_cold();
            self.invalidate_revision_preserve();
        }
        if let Err(error) = result {
            if error.kind() == BtErrorKind::Busy && error.message() == "剪贴板已更新" {
                if let Some(snapshot) = mismatched.borrow_mut().take() {
                    if gap_shareable(&self.anchor, &snapshot).is_some() && self.pending.is_none() {
                        self.pending = Some(snapshot);
                    }
                }
            }
            if error.maybe_applied() {
                self.echo = Some((written.clone(), Instant::now()));
                self.suppressed = Some(written);
                self.anchor = CrossThreadAnchor::ColdUnknown;
            }
            return Err(error);
        }
        drop(guard);
        self.suppressed = None;
        self.pending = None;
        let written_snapshot = Snapshot::from_content(Some(&written));
        if self.revision.is_none() {
            self.value = Some(written);
            self.baseline_snapshot = Some(written_snapshot.clone());
            self.anchor = CrossThreadAnchor::Known(written_snapshot);
            return Ok(());
        }
        let revision = self.clipboard.revision();
        let read = self.clipboard.read();
        if let Err(error) = &read {
            if error.kind() == BtErrorKind::Unsupported {
                self.revision = None;
                self.value = None;
                self.baseline_snapshot = None;
                self.echo = Some((written.clone(), Instant::now()));
                self.suppressed = Some(written);
                self.anchor = CrossThreadAnchor::ColdUnknown;
                return Err(error.clone().with_maybe_applied());
            }
        }
        let read_back = matches!(&read, Ok(current) if current.as_ref() == Some(&written));
        self.echo = Some((written.clone(), Instant::now()));
        self.anchor = CrossThreadAnchor::Known(written_snapshot.clone());
        if read_back {
            match revision {
                Some(revision) => {
                    self.revision = Some(revision);
                    self.value = None;
                    self.baseline_snapshot = None;
                }
                None => {
                    self.revision = None;
                    self.value = Some(written);
                    self.baseline_snapshot = Some(written_snapshot);
                }
            }
            return Ok(());
        }
        self.revision = None;
        self.baseline_snapshot = Some(written_snapshot);
        self.value = None;
        if let Ok(Some(current)) = read {
            let snapshot = Snapshot::from_content(Some(&current));
            if content_from_snapshot(&snapshot).is_some() {
                self.pending = Some(snapshot);
            }
        }
        Ok(())
    }
}

fn anchor_matches(anchor: &CrossThreadAnchor, snapshot: &Snapshot) -> bool {
    matches!(anchor, CrossThreadAnchor::Known(old) if snapshot_matches(Some(old), snapshot))
}

fn gap_shareable(anchor: &CrossThreadAnchor, snapshot: &Snapshot) -> Option<Content> {
    match anchor {
        CrossThreadAnchor::Known(old) if !snapshot_matches(Some(old), snapshot) => content_from_snapshot(snapshot),
        CrossThreadAnchor::ChangedUnknown => content_from_snapshot(snapshot),
        CrossThreadAnchor::Known(_) | CrossThreadAnchor::ColdUnknown => None,
    }
}

fn content_from_snapshot(snapshot: &Snapshot) -> Option<Content> {
    match snapshot {
        Snapshot::Text(text) => Some(Content::Text(text.clone())),
        Snapshot::Files(paths) => Some(Content::Files(paths.clone())),
        Snapshot::Empty | Snapshot::Other => None,
    }
}

fn poll_snapshot_unchanged(baseline: Option<&Snapshot>, snapshot: &Snapshot) -> bool {
    match (baseline, snapshot) {
        (Some(Snapshot::Empty), Snapshot::Empty) => true,
        (Some(Snapshot::Text(left)), Snapshot::Text(right)) => left == right,
        (Some(Snapshot::Files(left)), Snapshot::Files(right)) => left == right,
        (Some(Snapshot::Other), Snapshot::Other) => true,
        _ => false,
    }
}

fn snapshot_matches(baseline: Option<&Snapshot>, snapshot: &Snapshot) -> bool {
    if matches!(snapshot, Snapshot::Other) || matches!(baseline, None | Some(Snapshot::Other)) {
        return false;
    }
    match (baseline, snapshot) {
        (Some(Snapshot::Empty), Snapshot::Empty) => true,
        (Some(Snapshot::Text(left)), Snapshot::Text(right)) => left == right,
        (Some(Snapshot::Files(left)), Snapshot::Files(right)) => left == right,
        _ => false,
    }
}

// 已摘除但线程尚未退出的观察线程预算，线程退出时自动归还。
pub(super) struct ActorBudget {
    detached: AtomicUsize,
}

impl ActorBudget {
    pub(super) fn new() -> Self {
        Self {
            detached: AtomicUsize::new(0),
        }
    }

    pub(super) fn detached(&self) -> usize {
        self.detached.load(Ordering::Acquire)
    }
}

const LIFECYCLE_LIVE: u8 = 0;
const LIFECYCLE_DETACHED: u8 = 1;
const LIFECYCLE_EXITED: u8 = 2;

struct ActorLifecycle {
    budget: Arc<ActorBudget>,
    state: AtomicU8,
}

impl ActorLifecycle {
    fn new(budget: Arc<ActorBudget>) -> Self {
        Self {
            budget,
            state: AtomicU8::new(LIFECYCLE_LIVE),
        }
    }

    fn mark_detached(&self) {
        self.budget.detached.fetch_add(1, Ordering::AcqRel);
        loop {
            match self.state.load(Ordering::Acquire) {
                LIFECYCLE_LIVE => {
                    if self
                        .state
                        .compare_exchange(LIFECYCLE_LIVE, LIFECYCLE_DETACHED, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        return;
                    }
                }
                _ => {
                    self.budget.detached.fetch_sub(1, Ordering::AcqRel);
                    return;
                }
            }
        }
    }

    fn mark_exited(&self) {
        loop {
            match self.state.load(Ordering::Acquire) {
                LIFECYCLE_LIVE => {
                    if self
                        .state
                        .compare_exchange(LIFECYCLE_LIVE, LIFECYCLE_EXITED, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        return;
                    }
                }
                LIFECYCLE_DETACHED => {
                    if self
                        .state
                        .compare_exchange(
                            LIFECYCLE_DETACHED,
                            LIFECYCLE_EXITED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        self.budget.detached.fetch_sub(1, Ordering::AcqRel);
                        return;
                    }
                }
                _ => return,
            }
        }
    }
}

struct ActorThreadExit {
    lifecycle: Arc<ActorLifecycle>,
}

impl Drop for ActorThreadExit {
    fn drop(&mut self) {
        self.lifecycle.mark_exited();
    }
}

pub(super) struct ClipboardActor {
    tx: Option<Sender<ClipCommand>>,
    handle: Arc<Mutex<Option<JoinHandle<()>>>>,
    faulted: AtomicBool,
    logger: Option<Arc<ClipboardLog>>,
    lifecycle: Arc<ActorLifecycle>,
}

enum ClipCommand {
    Reset {
        reply: Sender<AnchorReply<()>>,
    },
    RecoverNext {
        old_anchor: CrossThreadAnchor,
        reply: Sender<RecoverReply<Option<Content>>>,
    },
    RecoverApply {
        old_anchor: CrossThreadAnchor,
        reply: Sender<RecoverReply<bool>>,
    },
    Next {
        reply: Sender<AnchorReply<Option<Content>>>,
    },
    Apply {
        content: Content,
        auth: SessionAuth,
        role: &'static str,
        commit: Arc<AtomicU8>,
        reply: Sender<AnchorReply<()>>,
    },
    Current {
        reply: Sender<Result<Option<Content>, BtError>>,
    },
}

impl ClipboardActor {
    #[cfg(test)]
    pub(super) fn start(clipboard: Arc<dyn Clipboard>, logger: Option<Arc<ClipboardLog>>) -> Result<Self, BtError> {
        Self::start_with_budget(clipboard, logger, Arc::new(ActorBudget::new()))
    }

    fn start_with_budget(
        clipboard: Arc<dyn Clipboard>,
        logger: Option<Arc<ClipboardLog>>,
        budget: Arc<ActorBudget>,
    ) -> Result<Self, BtError> {
        let (tx, rx) = bounded(1);
        let loop_logger = logger.clone();
        let lifecycle = Arc::new(ActorLifecycle::new(budget));
        let thread_lifecycle = lifecycle.clone();
        let handle = std::thread::Builder::new()
            .name("bt-clipboard-copy".into())
            .spawn(move || {
                let _exit = ActorThreadExit {
                    lifecycle: thread_lifecycle,
                };
                clipboard_actor_loop(clipboard, loop_logger, rx);
            })?;
        Ok(Self {
            tx: Some(tx),
            handle: Arc::new(Mutex::new(Some(handle))),
            faulted: AtomicBool::new(false),
            logger,
            lifecycle,
        })
    }

    fn faulted(&self) -> bool {
        self.faulted.load(Ordering::Acquire)
    }

    fn send(&self, command: ClipCommand) -> Result<(), BtError> {
        if self.faulted.load(Ordering::Acquire) {
            return Err(BtError::timeout("剪贴板观察线程已超时"));
        }
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| BtError::internal("剪贴板观察线程已停止"))?;
        match tx.try_send(command) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                self.faulted.store(true, Ordering::Release);
                Err(BtError::timeout("剪贴板观察线程繁忙"))
            }
            Err(TrySendError::Disconnected(_)) => {
                self.faulted.store(true, Ordering::Release);
                Err(BtError::internal("剪贴板观察线程已停止"))
            }
        }
    }

    fn receive<T>(
        &self,
        rx: Receiver<T>,
        timeout: Duration,
        on_timeout: impl FnOnce() -> BtError,
    ) -> Result<T, BtError> {
        match rx.recv_timeout(timeout) {
            Ok(value) => Ok(value),
            Err(RecvTimeoutError::Timeout) => {
                self.faulted.store(true, Ordering::Release);
                Err(on_timeout())
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.faulted.store(true, Ordering::Release);
                Err(BtError::internal("剪贴板观察线程已停止"))
            }
        }
    }

    fn reset_with_anchor(&self) -> AnchorReply<()> {
        let (reply, rx) = bounded(1);
        if let Err(error) = self.send(ClipCommand::Reset { reply }) {
            return (Err(error), None);
        }
        match rx.recv_timeout(ACTOR_RESET_TIMEOUT) {
            Ok(response) => response,
            Err(RecvTimeoutError::Timeout) => {
                self.faulted.store(true, Ordering::Release);
                (Err(BtError::timeout("建立剪贴板基线超时")), None)
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.faulted.store(true, Ordering::Release);
                (Err(BtError::internal("剪贴板观察线程已停止")), None)
            }
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn reset(&self) -> Result<(), BtError> {
        self.reset_with_anchor().0
    }

    fn recover_next(&self, old_anchor: CrossThreadAnchor) -> RecoverReply<Option<Content>> {
        let (reply, rx) = bounded(1);
        if let Err(error) = self.send(ClipCommand::RecoverNext {
            old_anchor: old_anchor.clone(),
            reply,
        }) {
            return (Err(error), old_anchor);
        }
        match rx.recv_timeout(ACTOR_NEXT_TIMEOUT) {
            Ok(response) => response,
            Err(RecvTimeoutError::Timeout) => {
                self.faulted.store(true, Ordering::Release);
                (Err(BtError::timeout("读取剪贴板超时")), old_anchor)
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.faulted.store(true, Ordering::Release);
                (Err(BtError::internal("剪贴板观察线程已停止")), old_anchor)
            }
        }
    }

    fn recover_apply(&self, old_anchor: CrossThreadAnchor) -> RecoverReply<bool> {
        let (reply, rx) = bounded(1);
        if let Err(error) = self.send(ClipCommand::RecoverApply {
            old_anchor: old_anchor.clone(),
            reply,
        }) {
            return (Err(error), old_anchor);
        }
        match rx.recv_timeout(ACTOR_RESET_TIMEOUT) {
            Ok(response) => response,
            Err(RecvTimeoutError::Timeout) => {
                self.faulted.store(true, Ordering::Release);
                (Err(BtError::timeout("恢复剪贴板基线超时")), old_anchor)
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.faulted.store(true, Ordering::Release);
                (Err(BtError::internal("剪贴板观察线程已停止")), old_anchor)
            }
        }
    }

    fn next_baseline(&self) -> AnchorReply<Option<Content>> {
        let (reply, rx) = bounded(1);
        if let Err(error) = self.send(ClipCommand::Next { reply }) {
            return (Err(error), None);
        }
        match rx.recv_timeout(ACTOR_NEXT_TIMEOUT) {
            Ok(response) => response,
            Err(RecvTimeoutError::Timeout) => {
                self.faulted.store(true, Ordering::Release);
                (Err(BtError::timeout("读取剪贴板超时")), None)
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.faulted.store(true, Ordering::Release);
                (Err(BtError::internal("剪贴板观察线程已停止")), None)
            }
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn next(&self) -> Result<Option<Content>, BtError> {
        self.next_baseline().0
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn apply(&self, content: Content, auth: SessionAuth, role: &'static str) -> Result<(), BtError> {
        self.apply_with_timeout(content, auth, role, ACTOR_APPLY_TIMEOUT)
    }

    fn apply_baseline(&self, content: Content, auth: SessionAuth, role: &'static str) -> AnchorReply<()> {
        self.apply_baseline_with_timeout(content, auth, role, ACTOR_APPLY_TIMEOUT)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn apply_with_timeout(
        &self,
        content: Content,
        auth: SessionAuth,
        role: &'static str,
        timeout: Duration,
    ) -> Result<(), BtError> {
        self.apply_baseline_with_timeout(content, auth, role, timeout).0
    }

    fn apply_baseline_with_timeout(
        &self,
        content: Content,
        auth: SessionAuth,
        role: &'static str,
        timeout: Duration,
    ) -> AnchorReply<()> {
        let (reply, rx) = bounded(1);
        let commit = Arc::new(AtomicU8::new(APPLY_PENDING));
        if let Err(error) = self.send(ClipCommand::Apply {
            content,
            auth,
            role,
            commit: commit.clone(),
            reply,
        }) {
            let _ = commit.compare_exchange(APPLY_PENDING, APPLY_CANCELED, Ordering::AcqRel, Ordering::Acquire);
            return (Err(error), None);
        }
        match rx.recv_timeout(timeout) {
            Ok(response) => response,
            Err(RecvTimeoutError::Timeout) => {
                self.faulted.store(true, Ordering::Release);
                let error = BtError::timeout("写入剪贴板超时");
                (Err(apply_timeout_error(&commit, error)), None)
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.faulted.store(true, Ordering::Release);
                let error = BtError::internal("剪贴板观察线程已停止");
                (Err(apply_timeout_error(&commit, error)), None)
            }
        }
    }

    pub(super) fn current(&self) -> Result<Option<Content>, BtError> {
        let (reply, rx) = bounded(1);
        self.send(ClipCommand::Current { reply })?;
        self.receive(rx, ACTOR_CURRENT_TIMEOUT, || BtError::timeout("读取当前剪贴板超时"))?
    }

    fn detach(mut self) {
        let started = Instant::now();
        self.tx.take();
        self.lifecycle.mark_detached();
        let handle = self.handle.lock().ok().and_then(|mut slot| slot.take());
        let Some(handle) = handle else {
            return;
        };
        if handle.is_finished() {
            let _ = handle.join();
            return;
        }
        let logger = self.logger.clone();
        let _ = std::thread::Builder::new()
            .name("bt-clipboard-reap".into())
            .spawn(move || {
                let deadline = Instant::now() + ACTOR_DROP_GRACE;
                while !handle.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(2));
                }
                if handle.is_finished() {
                    let _ = handle.join();
                    return;
                }
                if let Some(logger) = logger.as_ref() {
                    logger.record("service", "actor", "shutdown_timeout", 0, duration_ms(started));
                }
            });
    }
}

fn apply_timeout_error(commit: &Arc<AtomicU8>, error: BtError) -> BtError {
    match commit.compare_exchange(APPLY_PENDING, APPLY_CANCELED, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) | Err(APPLY_CANCELED) => error,
        Err(_) => error.with_maybe_applied(),
    }
}

impl Drop for ClipboardActor {
    fn drop(&mut self) {
        let started = Instant::now();
        self.tx.take();
        let handle = self.handle.lock().ok().and_then(|mut slot| slot.take());
        let Some(handle) = handle else {
            return;
        };
        let deadline = Instant::now() + ACTOR_DROP_GRACE;
        while !handle.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        if handle.is_finished() {
            let _ = handle.join();
            return;
        }
        if let Some(logger) = self.logger.as_ref() {
            logger.record("service", "actor", "shutdown_timeout", 0, duration_ms(started));
        }
    }
}

struct PoolState {
    actor: Option<ClipboardActor>,
    needs_baseline: bool,
    baseline_established: bool,
    anchor: CrossThreadAnchor,
}

// 共享同一预算的观察线程池：故障 actor 摘除后按预算重建，并用跨线程内容快照锚点恢复。
pub(super) struct ClipboardActorPool {
    clipboard: Arc<dyn Clipboard>,
    budget: Arc<ActorBudget>,
    state: Mutex<PoolState>,
}

impl ClipboardActorPool {
    pub(super) fn new(clipboard: Arc<dyn Clipboard>, budget: Arc<ActorBudget>) -> Self {
        Self {
            clipboard,
            budget,
            state: Mutex::new(PoolState {
                actor: None,
                needs_baseline: true,
                baseline_established: false,
                anchor: CrossThreadAnchor::ColdUnknown,
            }),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn evict_if_faulted(&self, state: &mut PoolState) {
        if state.actor.as_ref().is_some_and(ClipboardActor::faulted) {
            if let Some(actor) = state.actor.take() {
                actor.detach();
            }
            state.needs_baseline = true;
        }
    }

    fn ensure_actor(&self, state: &mut PoolState, logger: Option<Arc<ClipboardLog>>) -> Result<(), BtError> {
        self.evict_if_faulted(state);
        if state.actor.is_some() {
            return Ok(());
        }
        if self.budget.detached() >= MAX_DETACHED_ACTORS {
            return Err(BtError::timeout("剪贴板观察线程连续超时，等待恢复"));
        }
        let actor = ClipboardActor::start_with_budget(self.clipboard.clone(), logger, self.budget.clone())?;
        state.actor = Some(actor);
        state.needs_baseline = true;
        Ok(())
    }

    fn reset_locked(&self, state: &mut PoolState) -> Result<(), BtError> {
        state.needs_baseline = true;
        let (result, anchor) = match state.actor.as_ref() {
            Some(actor) => actor.reset_with_anchor(),
            None => (Err(BtError::internal("剪贴板观察未初始化")), None),
        };
        if let Some(anchor) = anchor {
            state.anchor = anchor;
        }
        match result {
            Ok(()) => {
                state.needs_baseline = false;
                state.baseline_established = true;
                Ok(())
            }
            Err(error) => {
                self.evict_if_faulted(state);
                Err(error)
            }
        }
    }

    fn recover_next_locked(&self, state: &mut PoolState) -> Result<Option<Content>, BtError> {
        let (result, anchor) = match state.actor.as_ref() {
            Some(actor) => actor.recover_next(state.anchor.clone()),
            None => return Err(BtError::internal("剪贴板观察未初始化")),
        };
        state.anchor = anchor;
        match result {
            Ok(item) => {
                state.needs_baseline = false;
                state.baseline_established = true;
                Ok(item)
            }
            Err(error) => {
                self.evict_if_faulted(state);
                Err(error)
            }
        }
    }

    fn recover_after_next_fault(
        &self,
        state: &mut PoolState,
        logger: Option<Arc<ClipboardLog>>,
        fault: BtError,
    ) -> Result<Option<Content>, BtError> {
        if let Err(error) = self.ensure_actor(state, logger) {
            return Err(if error.kind() == BtErrorKind::Unsupported {
                error
            } else {
                fault
            });
        }
        match self.recover_next_locked(state) {
            Ok(Some(item)) => Ok(Some(item)),
            Ok(None) => Err(fault),
            Err(error) => {
                if error.kind() == BtErrorKind::Unsupported {
                    Err(error)
                } else {
                    Err(fault)
                }
            }
        }
    }

    pub(super) fn reset(&self, logger: Option<Arc<ClipboardLog>>) -> Result<(), BtError> {
        let mut state = self.lock_state();
        self.ensure_actor(&mut state, logger)?;
        self.reset_locked(&mut state)
    }

    pub(super) fn next(&self, logger: Option<Arc<ClipboardLog>>) -> Result<Option<Content>, BtError> {
        let mut state = self.lock_state();
        self.ensure_actor(&mut state, logger.clone())?;
        if state.needs_baseline {
            if !state.baseline_established {
                self.reset_locked(&mut state)?;
            } else {
                return self.recover_next_locked(&mut state);
            }
        }
        let (result, anchor) = match state.actor.as_ref() {
            Some(actor) => actor.next_baseline(),
            None => return Err(BtError::internal("剪贴板观察未初始化")),
        };
        if let Some(anchor) = anchor {
            state.anchor = anchor;
        }
        match result {
            Ok(item) => Ok(item),
            Err(error) => {
                let faulted = state.actor.as_ref().is_some_and(ClipboardActor::faulted);
                self.evict_if_faulted(&mut state);
                if error.kind() == BtErrorKind::Unsupported || !faulted {
                    return Err(error);
                }
                self.recover_after_next_fault(&mut state, logger, error)
            }
        }
    }

    pub(super) fn apply(
        &self,
        logger: Option<Arc<ClipboardLog>>,
        content: Content,
        auth: SessionAuth,
        role: &'static str,
    ) -> Result<(), BtError> {
        let mut state = self.lock_state();
        self.ensure_actor(&mut state, logger)?;
        if state.needs_baseline {
            if !state.baseline_established {
                self.reset_locked(&mut state)?;
            } else {
                let (recovery, anchor) = match state.actor.as_ref() {
                    Some(actor) => actor.recover_apply(state.anchor.clone()),
                    None => return Err(BtError::internal("剪贴板观察未初始化")),
                };
                state.anchor = anchor;
                match recovery {
                    Ok(allowed) => {
                        state.needs_baseline = false;
                        state.baseline_established = true;
                        if !allowed {
                            return Err(BtError::busy("剪贴板已更新"));
                        }
                    }
                    Err(error) => {
                        self.evict_if_faulted(&mut state);
                        return Err(error);
                    }
                }
            }
        }
        let (result, anchor) = match state.actor.as_ref() {
            Some(actor) => actor.apply_baseline(content, auth, role),
            None => return Err(BtError::internal("剪贴板观察未初始化")),
        };
        if let Some(anchor) = anchor {
            state.anchor = anchor;
        }
        match result {
            Ok(()) => Ok(()),
            Err(error) => {
                if error.maybe_applied() {
                    state.anchor = CrossThreadAnchor::ColdUnknown;
                }
                self.evict_if_faulted(&mut state);
                Err(error)
            }
        }
    }

    pub(super) fn current(&self, logger: Option<Arc<ClipboardLog>>) -> Result<Option<Content>, BtError> {
        let mut state = self.lock_state();
        self.ensure_actor(&mut state, logger)?;
        let result = match state.actor.as_ref() {
            Some(actor) => actor.current(),
            None => Err(BtError::internal("剪贴板观察未初始化")),
        };
        self.evict_if_faulted(&mut state);
        result
    }

    #[cfg(test)]
    pub(super) fn detached(&self) -> usize {
        self.budget.detached()
    }
}

fn clipboard_actor_loop(clipboard: Arc<dyn Clipboard>, logger: Option<Arc<ClipboardLog>>, rx: Receiver<ClipCommand>) {
    let mut watch: Option<Watch> = None;
    while let Ok(command) = rx.recv() {
        match command {
            ClipCommand::Reset { reply } => {
                let response = match Watch::baseline(clipboard.clone()) {
                    Ok(initialized) => {
                        let anchor = initialized.cross_thread_anchor();
                        watch = Some(initialized);
                        (Ok(()), Some(anchor))
                    }
                    Err(error) => {
                        watch = None;
                        (Err(error), None)
                    }
                };
                let _ = reply.send(response);
            }
            ClipCommand::RecoverNext { old_anchor, reply } => {
                let (result, anchor) = Watch::recover_next(clipboard.clone(), &old_anchor);
                let result = match result {
                    Ok((recovered, item)) => {
                        watch = Some(recovered);
                        Ok(item)
                    }
                    Err(error) => {
                        watch = None;
                        Err(error)
                    }
                };
                let _ = reply.send((result, anchor));
            }
            ClipCommand::RecoverApply { old_anchor, reply } => {
                let (result, anchor) = Watch::recover_apply(clipboard.clone(), &old_anchor);
                let result = match result {
                    Ok((recovered, allowed)) => {
                        watch = Some(recovered);
                        Ok(allowed)
                    }
                    Err(error) => {
                        watch = None;
                        Err(error)
                    }
                };
                let _ = reply.send((result, anchor));
            }
            ClipCommand::Next { reply } => {
                let response = match watch.as_mut() {
                    Some(watch) => {
                        let result = watch.next();
                        (result, Some(watch.cross_thread_anchor()))
                    }
                    None => (Err(BtError::internal("剪贴板观察未初始化")), None),
                };
                let _ = reply.send(response);
            }
            ClipCommand::Apply {
                content,
                auth,
                role,
                commit,
                reply,
            } => {
                let started = Instant::now();
                let result = apply_with_auth(&mut watch, content, &auth, commit);
                if let Some(logger) = logger.as_ref() {
                    match &result {
                        Ok(()) => logger.record(role, "writeback", "ok", 0, duration_ms(started)),
                        Err(error) => logger.record(
                            role,
                            "writeback",
                            error_reason(error),
                            numeric_code(error),
                            duration_ms(started),
                        ),
                    }
                }
                let anchor = watch.as_ref().map(Watch::cross_thread_anchor);
                let _ = reply.send((result, anchor));
            }
            ClipCommand::Current { reply } => {
                let result = clipboard.read();
                let _ = reply.send(result);
            }
        }
    }
}

fn apply_with_auth(
    watch: &mut Option<Watch>,
    content: Content,
    auth: &SessionAuth,
    commit: Arc<AtomicU8>,
) -> Result<(), BtError> {
    let watch = watch.as_mut().ok_or_else(|| BtError::internal("剪贴板观察未初始化"))?;
    let authorize = || auth.force(PAIR_UNKNOWN_DEADLINE).map_err(AuthFailure::into_bt_error);
    let authorize_fast = || auth.fast_authorized().map_err(AuthFailure::into_bt_error);
    let cancel_auth = auth.clone();
    let cancel_commit = commit.clone();
    let cancel: WriteCancelCheck = Arc::new(move || {
        cancel_commit.load(Ordering::Acquire) == APPLY_CANCELED || cancel_auth.fast_authorized().is_err()
    });
    watch.apply_cancellable(
        content,
        &authorize,
        &authorize_fast,
        Some(&cancel),
        Some(commit.as_ref()),
    )
}

struct InterruptRegistration {
    slot: Arc<Mutex<Option<InterruptFn>>>,
    token: Option<InterruptFn>,
}

impl InterruptRegistration {
    fn new(slot: Arc<Mutex<Option<InterruptFn>>>, token: Option<InterruptFn>) -> Self {
        if let Ok(mut current) = slot.lock() {
            *current = token.clone();
        }
        Self { slot, token }
    }
}

impl Drop for InterruptRegistration {
    fn drop(&mut self) {
        if let Ok(mut current) = self.slot.lock() {
            let same = current
                .as_ref()
                .is_some_and(|existing| self.token.as_ref().is_some_and(|token| Arc::ptr_eq(existing, token)));
            if same || self.token.is_none() {
                *current = None;
            }
        }
    }
}

impl Worker {
    #[cfg(test)]
    pub(super) fn session(
        &self,
        transport: &dyn BluetoothTransport,
        stream: &mut dyn TransportStream,
        initiator: bool,
    ) -> Result<(), SessionFailure> {
        std::thread::scope(|scope| {
            let monitor = PairMonitor::spawn(
                scope,
                transport,
                self.peer,
                self.active.clone(),
                self.logger.clone(),
                self.interrupt.clone(),
            );
            let result = self.session_monitored(transport, stream, initiator, &monitor);
            monitor.stop();
            result
        })
    }

    pub(super) fn session_monitored(
        &self,
        transport: &dyn BluetoothTransport,
        stream: &mut dyn TransportStream,
        initiator: bool,
        monitor: &PairMonitor,
    ) -> Result<(), SessionFailure> {
        let role = if initiator { Role::Initiator } else { Role::Listener };
        let started = Instant::now();
        if !self.active() {
            return Ok(());
        }
        let peer = stream.peer();
        if peer.is_none() || peer != Some(self.peer) {
            let reason = if peer.is_none() {
                "无法确认对端身份"
            } else {
                "对端身份不匹配"
            };
            return Err(SessionFailure::BeforeOnline(issue(role, "核对对端身份失败", reason)));
        }
        let _interrupt_guard = InterruptRegistration::new(self.interrupt.clone(), stream.interrupt_handle());
        let auth = SessionAuth::new(self.active.clone(), monitor.clone());
        monitor.set_busy(true);
        let result = self.run_session(transport, stream, role, initiator, monitor, &auth, started);
        monitor.set_busy(false);
        if let Some(logger) = self.logger.as_ref() {
            let reason = match &result {
                Ok(()) => "stopped",
                Err(SessionFailure::BeforeOnline(_)) => "before_online",
                Err(SessionFailure::Unsupported(_)) => "unsupported",
                Err(SessionFailure::Online(error)) => error_reason(error),
            };
            let code = match &result {
                Err(SessionFailure::Unsupported(error)) | Err(SessionFailure::Online(error)) => numeric_code(error),
                _ => 0,
            };
            logger.record(role.log_label(), "session", reason, code, duration_ms(started));
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn run_session(
        &self,
        _transport: &dyn BluetoothTransport,
        stream: &mut dyn TransportStream,
        role: Role,
        initiator: bool,
        monitor: &PairMonitor,
        auth: &SessionAuth,
        started: Instant,
    ) -> Result<(), SessionFailure> {
        if !self.active() {
            return Ok(());
        }
        if let Err(failure) = auth.force(PAIR_UNKNOWN_DEADLINE) {
            if let Some(logger) = self.logger.as_ref() {
                logger.record(role.log_label(), "pairing", failure.log_reason(), 0, 0);
            }
            return Err(SessionFailure::BeforeOnline(auth_issue(role, failure)));
        }
        handshake(stream, role, auth, self.logger.as_deref()).map_err(SessionFailure::BeforeOnline)?;
        if !self.active() {
            return Ok(());
        }
        if let Err(failure) = auth.force(PAIR_UNKNOWN_DEADLINE) {
            if let Some(logger) = self.logger.as_ref() {
                logger.record(role.log_label(), "pairing", failure.log_reason(), 0, 0);
            }
            return Err(SessionFailure::BeforeOnline(auth_issue(role, failure)));
        }
        stream
            .set_timeouts(Some(READ_TIMEOUT), Some(WRITE_TIMEOUT))
            .map_err(|error| SessionFailure::BeforeOnline(error_issue(role, "设置传输超时失败", &error)))?;
        let baseline_started = Instant::now();
        self.clipboard_actor_reset().map_err(|error| {
            if error.kind() == BtErrorKind::Unsupported {
                SessionFailure::Unsupported(error)
            } else {
                SessionFailure::BeforeOnline(baseline_issue(role, &error))
            }
        })?;
        if let Some(logger) = self.logger.as_ref() {
            logger.record(role.log_label(), "baseline", "ok", 0, duration_ms(baseline_started));
        }
        if !self.active() {
            return Ok(());
        }
        let transfer = Transfer {
            cache: &self.cache,
            settings: &self.settings,
            active: &|| auth.quick(),
            emit: &|event| self.emit(event),
        };
        self.emit(ShareEvent::Connected);
        if let Some(logger) = self.logger.as_ref() {
            logger.record(role.log_label(), "session", "online", 0, duration_ms(started));
        }
        let authorized = || auth.force(PAIR_UNKNOWN_DEADLINE).is_ok();
        let boundary = || auth.boundary(PAIR_UNKNOWN_DEADLINE);
        let mut read_failed = false;
        let mut sending = initiator;
        while self.active() {
            let outcome = if sending {
                let item = match self.clipboard_actor_next() {
                    Ok(item) => {
                        read_failed = false;
                        item
                    }
                    Err(error) if error.kind() == BtErrorKind::Unsupported => {
                        return Err(SessionFailure::Unsupported(error));
                    }
                    Err(_) => {
                        if !read_failed {
                            self.emit(ShareEvent::Error("暂时无法读取剪贴板，将自动重试".into()));
                            read_failed = true;
                        }
                        None
                    }
                };
                transfer.send_with_boundary(stream, item.as_ref(), &authorized, &boundary)
            } else {
                let mut apply = |item: Content| self.clipboard_actor_apply(item, auth.clone(), role.log_label());
                transfer.receive_with_boundary(stream, &mut apply, &authorized, &boundary)
            };
            if let Err(error) = outcome {
                if error.kind() == BtErrorKind::Unsupported {
                    return Err(SessionFailure::Unsupported(error));
                }
                let failure = auth.failure();
                if failure == AuthFailure::Unpaired {
                    return Err(SessionFailure::Online(BtError::canceled("共享主机已取消配对")));
                }
                if error.kind() == BtErrorKind::Canceled && failure == AuthFailure::Unknown {
                    return Err(SessionFailure::Online(BtError::permission(
                        "无法确认共享主机配对状态，已暂停并重试后中止",
                    )));
                }
                return Err(SessionFailure::Online(error));
            }
            sending = !sending;
            if !sending && initiator && self.stop.recv_timeout(POLL_INTERVAL).is_ok() {
                break;
            }
        }
        let _ = monitor;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    #[derive(Default)]
    struct Board {
        value: Mutex<Option<Content>>,
        serial: AtomicU64,
        before: AtomicBool,
        after: AtomicBool,
        occupied: AtomicU64,
        written: AtomicU64,
    }

    impl Clipboard for Board {
        fn revision(&self) -> Option<u64> {
            Some(self.serial.load(Ordering::SeqCst))
        }

        fn read(&self) -> Result<Option<Content>, BtError> {
            Ok(self.value.lock().unwrap().clone())
        }

        fn write(&self, content: Content) -> Result<(), BtError> {
            self.written.fetch_add(1, Ordering::SeqCst);
            if self.occupied.load(Ordering::SeqCst) > 0 {
                self.occupied.fetch_sub(1, Ordering::SeqCst);
                return Err(BtError::busy("剪贴板被占用"));
            }
            *self.value.lock().unwrap() = Some(content);
            self.serial.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
            Ok(bt_api::clipboard::legacy_prepared(self, content))
        }

        fn write_checked(&self, content: Content, check: &dyn Fn() -> Result<(), BtError>) -> Result<(), BtError> {
            if self.before.swap(false, Ordering::SeqCst) {
                self.write(Content::Text("本地抢先".into()))?;
            }
            check()?;
            self.write(content)?;
            if self.after.swap(false, Ordering::SeqCst) {
                self.write(Content::Text("本地紧随".into()))?;
            }
            Ok(())
        }
    }

    #[test]
    fn unpaired_monitor_without_interrupt_is_bounded_and_stoppable() {
        use std::sync::{Arc, Mutex};
        let transport = bt_transport::mock::MockTransport::new(vec![bt_transport::DiscoveredDevice {
            id: DeviceId::from_bytes([2; 6]),
            name: "peer".into(),
            rssi: None,
            paired: false,
            connected: true,
            channels: vec![],
        }]);
        let active = Arc::new(AtomicBool::new(true));
        let started = Instant::now();
        std::thread::scope(|scope| {
            let monitor = PairMonitor::spawn(
                scope,
                &transport,
                DeviceId::from_bytes([2; 6]),
                active.clone(),
                None,
                Arc::new(Mutex::new(None)),
            );
            std::thread::sleep(Duration::from_millis(350));
            monitor.stop();
            active.store(false, Ordering::Release);
        });
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "无中断句柄时撤权循环必须可唤醒退出"
        );
        let queries = transport.paired_queries();
        assert!(queries <= 8, "无中断句柄且未配对不得忙等查询锁，实际查询 {queries} 次");
    }

    #[test]
    fn handshake_cumulative_deadline_rejects_slow_trickle() {
        use std::io::{Read, Write};
        use std::sync::{Arc, Mutex};
        struct TrickleStream {
            peer: DeviceId,
            reads: usize,
        }
        impl Read for TrickleStream {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                if buffer.is_empty() {
                    return Ok(0);
                }
                std::thread::sleep(Duration::from_millis(30));
                self.reads += 1;
                buffer[0] = b'B';
                Ok(1)
            }
        }
        impl Write for TrickleStream {
            fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
                Ok(buffer.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl TransportStream for TrickleStream {
            fn set_timeouts(&mut self, _: Option<Duration>, _: Option<Duration>) -> Result<(), BtError> {
                Ok(())
            }
            fn peer(&self) -> Option<DeviceId> {
                Some(self.peer)
            }
            fn close_stream(&mut self) -> Result<(), BtError> {
                Ok(())
            }
        }
        let peer = DeviceId::from_bytes([2; 6]);
        let transport = bt_transport::mock::MockTransport::new(vec![bt_transport::DiscoveredDevice {
            id: peer,
            name: "peer".into(),
            rssi: None,
            paired: true,
            connected: true,
            channels: vec![],
        }]);
        let active = Arc::new(AtomicBool::new(true));
        std::thread::scope(|scope| {
            let monitor = PairMonitor::spawn(
                scope,
                &transport,
                peer,
                active.clone(),
                None,
                Arc::new(Mutex::new(None)),
            );
            let auth = SessionAuth::new(active.clone(), monitor.clone());
            let mut stream = TrickleStream { peer, reads: 0 };
            let started = Instant::now();
            let error =
                handshake_until(&mut stream, Role::Initiator, &auth, None, Duration::from_millis(150)).unwrap_err();
            assert!(error.contains("等待握手应答失败") && error.contains("超时"), "{error}");
            let elapsed = started.elapsed();
            assert!(
                elapsed >= Duration::from_millis(100) && elapsed < Duration::from_millis(700),
                "握手总截止时间应累计：{elapsed:?}"
            );
            assert!(stream.reads < 8, "不得每步重置满超时：{}", stream.reads);
            monitor.stop();
            active.store(false, Ordering::Release);
        });
    }

    #[test]
    fn pending_or_concurrent_local_copies_survive_remote_publication() {
        let board = Arc::new(Board::default());
        let mut watch = Watch::baseline(board.clone()).unwrap();
        let remote = Content::Text("远端".into());
        board.before.store(true, Ordering::SeqCst);
        assert!(watch.apply(remote.clone(), &|| Ok(()), &|| Ok(())).is_err());
        assert_eq!(watch.next().unwrap(), Some(Content::Text("本地抢先".into())));
        board.after.store(true, Ordering::SeqCst);
        watch.apply(remote.clone(), &|| Ok(()), &|| Ok(())).unwrap();
        assert_eq!(watch.next().unwrap(), Some(Content::Text("本地紧随".into())));
        assert!(watch
            .apply(remote, &|| Err(BtError::canceled("共享已停止")), &|| Err(
                BtError::canceled("共享已停止")
            ),)
            .is_err());
        assert_eq!(board.read().unwrap(), Some(Content::Text("本地紧随".into())));
    }

    #[test]
    fn delayed_notification_is_not_forwarded_and_user_can_copy_again() {
        let board = Arc::new(Board::default());
        let value = Content::Text("x".into());
        let mut watch = Watch::baseline(board.clone()).unwrap();
        watch.apply(value.clone(), &|| Ok(()), &|| Ok(())).unwrap();
        board.serial.fetch_add(1, Ordering::SeqCst);
        assert_eq!(watch.next().unwrap(), None);
        board.write(value.clone()).unwrap();
        assert_eq!(watch.next().unwrap(), Some(value));
        assert_eq!(watch.next().unwrap(), None);
    }

    #[test]
    fn clipboard_occupied_failures_retry_limited_times_only() {
        let board = Arc::new(Board::default());
        let mut watch = Watch::baseline(board.clone()).unwrap();
        board.occupied.store(2, Ordering::SeqCst);
        watch
            .apply(Content::Text("远端".into()), &|| Ok(()), &|| Ok(()))
            .unwrap();
        assert_eq!(board.written.load(Ordering::SeqCst), 3);
        assert_eq!(board.read().unwrap(), Some(Content::Text("远端".into())));

        let board = Arc::new(Board::default());
        let mut watch = Watch::baseline(board.clone()).unwrap();
        board.occupied.store(10, Ordering::SeqCst);
        let error = watch
            .apply(Content::Text("远端".into()), &|| Ok(()), &|| Ok(()))
            .unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Busy);
        assert_eq!(board.written.load(Ordering::SeqCst), WRITE_RETRY_ATTEMPTS as u64 + 1);
        assert_eq!(board.read().unwrap(), None, "重试耗尽后不得写入");
    }

    #[test]
    fn snapshot_merges_rapid_local_copies_to_latest() {
        let board = Arc::new(Board::default());
        let mut watch = Watch::baseline(board.clone()).unwrap();
        board.write(Content::Text("一".into())).unwrap();
        board.write(Content::Text("二".into())).unwrap();
        board.write(Content::Text("三".into())).unwrap();
        assert_eq!(watch.next().unwrap(), Some(Content::Text("三".into())));
        assert_eq!(watch.next().unwrap(), None);
    }

    struct PrepareProbe {
        snapshot: Mutex<Snapshot>,
        external_during_prepare: Mutex<Option<Snapshot>>,
        normalize_paths: bool,
        order: Mutex<Vec<&'static str>>,
        prepare_calls: AtomicUsize,
        writes: AtomicUsize,
    }

    impl PrepareProbe {
        fn new(snapshot: Snapshot, normalize_paths: bool) -> Self {
            Self {
                snapshot: Mutex::new(snapshot),
                external_during_prepare: Mutex::new(None),
                normalize_paths,
                order: Mutex::new(Vec::new()),
                prepare_calls: AtomicUsize::new(0),
                writes: AtomicUsize::new(0),
            }
        }

        fn note(&self, marker: &'static str) {
            self.order.lock().unwrap().push(marker);
        }
    }

    impl Clipboard for PrepareProbe {
        fn read(&self) -> Result<Option<Content>, BtError> {
            Ok(content_from_snapshot(&self.snapshot.lock().unwrap()))
        }

        fn snapshot(&self) -> Result<Snapshot, BtError> {
            Ok(self.snapshot.lock().unwrap().clone())
        }

        fn write(&self, _content: Content) -> Result<(), BtError> {
            unreachable!("准备对象负责提交")
        }

        fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
            self.prepare_calls.fetch_add(1, Ordering::SeqCst);
            self.note("prepare-start");
            std::thread::sleep(Duration::from_millis(20));
            let normalized = if self.normalize_paths {
                match content {
                    Content::Files(paths) => {
                        let mut out = Vec::with_capacity(paths.len());
                        for path in paths {
                            out.push(std::fs::canonicalize(&path).map_err(|_| BtError::invalid("路径不可用"))?);
                        }
                        Content::Files(out)
                    }
                    other => other,
                }
            } else {
                content
            };
            if let Some(external) = self.external_during_prepare.lock().unwrap().take() {
                *self.snapshot.lock().unwrap() = external;
            }
            self.note("prepare-done");
            Ok(Box::new(PrepareProbeWrite {
                board: self,
                content: normalized,
            }))
        }
    }

    struct PrepareProbeWrite<'a> {
        board: &'a PrepareProbe,
        content: Content,
    }

    impl bt_api::clipboard::PreparedWrite for PrepareProbeWrite<'_> {
        fn content(&self) -> Result<Content, BtError> {
            Ok(self.content.clone())
        }

        fn commit(
            &mut self,
            snapshot_needed: bool,
            check: &dyn Fn(&Snapshot) -> Result<(), BtError>,
        ) -> Result<(), BtError> {
            assert!(snapshot_needed);
            self.board.note("commit");
            let snapshot = self.board.snapshot.lock().unwrap().clone();
            check(&snapshot)?;
            self.board.note("write");
            *self.board.snapshot.lock().unwrap() = Snapshot::from_content(Some(&self.content));
            self.board.writes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct SnapshotFailBoard {
        snapshot: Mutex<Result<Snapshot, BtError>>,
        writes: AtomicUsize,
    }

    impl SnapshotFailBoard {
        fn new(snapshot: Snapshot) -> Self {
            Self {
                snapshot: Mutex::new(Ok(snapshot)),
                writes: AtomicUsize::new(0),
            }
        }
    }

    impl Clipboard for SnapshotFailBoard {
        fn read(&self) -> Result<Option<Content>, BtError> {
            match &*self.snapshot.lock().unwrap() {
                Ok(snapshot) => Ok(content_from_snapshot(snapshot)),
                Err(error) => Err(error.clone()),
            }
        }

        fn snapshot(&self) -> Result<Snapshot, BtError> {
            self.snapshot.lock().unwrap().clone()
        }

        fn write(&self, _content: Content) -> Result<(), BtError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Err(BtError::busy("剪贴板占用复核失败").with_maybe_applied())
        }

        fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
            Ok(bt_api::clipboard::legacy_prepared(self, content))
        }
    }

    #[test]
    fn temporary_snapshot_failure_preserves_baseline_echo_and_suppression() {
        let board = Arc::new(SnapshotFailBoard::new(Snapshot::Text("旧内容".into())));
        let mut watch = Watch::baseline(board.clone()).unwrap();
        let error = watch
            .apply(Content::Text("远端".into()), &|| Ok(()), &|| Ok(()))
            .unwrap_err();
        assert!(error.maybe_applied());
        assert_eq!(board.writes.load(Ordering::SeqCst), 1);
        assert_eq!(watch.suppressed, Some(Content::Text("远端".into())));
        assert!(watch.echo.is_some());

        *board.snapshot.lock().unwrap() = Err(BtError::new(BtErrorKind::Io, "读取失败"));
        assert_eq!(watch.next().unwrap(), None, "读取失败当轮不得 Offer");
        assert_eq!(watch.baseline_snapshot, Some(Snapshot::Text("旧内容".into())));
        assert_eq!(watch.suppressed, Some(Content::Text("远端".into())));
        assert!(watch.echo.is_some(), "读取失败不得清掉 echo 抑制状态");

        *board.snapshot.lock().unwrap() = Ok(Snapshot::Text("旧内容".into()));
        assert_eq!(watch.next().unwrap(), None, "恢复可信基线一致时不得反向 Offer");
        assert_eq!(watch.baseline_snapshot, Some(Snapshot::Text("旧内容".into())));
        assert_eq!(watch.suppressed, Some(Content::Text("远端".into())));

        *board.snapshot.lock().unwrap() = Ok(Snapshot::Text("新内容".into()));
        assert_eq!(watch.next().unwrap(), Some(Content::Text("新内容".into())));
        assert!(watch.suppressed.is_none());
        assert!(watch.echo.is_none());

        *board.snapshot.lock().unwrap() = Err(BtError::new(BtErrorKind::Io, "读取失败"));
        let error = watch
            .apply(Content::Text("远端二".into()), &|| Ok(()), &|| Ok(()))
            .unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Io);
        assert_eq!(board.writes.load(Ordering::SeqCst), 1, "写回时读取快照失败必须拒写");
        assert_eq!(watch.baseline_snapshot, Some(Snapshot::Text("新内容".into())));
    }

    #[test]
    fn mixed_format_read_failure_preserves_baseline_and_never_offers_old_text() {
        let board = Arc::new(SnapshotFailBoard::new(Snapshot::Text("旧内容".into())));
        let mut watch = Watch::baseline(board.clone()).unwrap();
        *board.snapshot.lock().unwrap() = Err(BtError::new(BtErrorKind::Io, "混合格式读取失败"));
        assert_eq!(watch.next().unwrap(), None, "混合格式读取失败当轮不得 Offer");
        assert_eq!(watch.baseline_snapshot, Some(Snapshot::Text("旧内容".into())));
        *board.snapshot.lock().unwrap() = Ok(Snapshot::Text("旧内容".into()));
        assert_eq!(watch.next().unwrap(), None, "恢复后与可信基线一致不得反向 Offer 旧内容");
        assert_eq!(watch.baseline_snapshot, Some(Snapshot::Text("旧内容".into())));
        *board.snapshot.lock().unwrap() = Ok(Snapshot::Text("新内容".into()));
        assert_eq!(watch.next().unwrap(), Some(Content::Text("新内容".into())));
        assert_eq!(watch.baseline_snapshot, Some(Snapshot::Text("新内容".into())));
    }

    #[test]
    fn initial_snapshot_failure_builds_baseline_on_first_recovery_only() {
        let board = Arc::new(SnapshotFailBoard::new(Snapshot::Text("旧内容".into())));
        *board.snapshot.lock().unwrap() = Err(BtError::new(BtErrorKind::Io, "读取失败"));
        let mut watch = Watch::baseline(board.clone()).unwrap();
        assert!(watch.baseline_snapshot.is_none(), "初读失败不得设置可信基线");
        assert_eq!(watch.next().unwrap(), None);
        assert!(watch.baseline_snapshot.is_none());
        *board.snapshot.lock().unwrap() = Ok(Snapshot::Text("旧内容".into()));
        assert_eq!(watch.next().unwrap(), None, "首次恢复只建立基线，不 Offer 旧内容");
        assert_eq!(watch.baseline_snapshot, Some(Snapshot::Text("旧内容".into())));
        assert_eq!(watch.next().unwrap(), None);
        *board.snapshot.lock().unwrap() = Ok(Snapshot::Text("新内容".into()));
        assert_eq!(watch.next().unwrap(), Some(Content::Text("新内容".into())));
    }

    struct EmptySnapshotBoard {
        snapshot: Mutex<Snapshot>,
        writes: Mutex<Vec<Content>>,
    }

    impl EmptySnapshotBoard {
        fn new(snapshot: Snapshot) -> Self {
            Self {
                snapshot: Mutex::new(snapshot),
                writes: Mutex::new(Vec::new()),
            }
        }
    }

    impl Clipboard for EmptySnapshotBoard {
        fn read(&self) -> Result<Option<Content>, BtError> {
            Ok(content_from_snapshot(&self.snapshot.lock().unwrap()))
        }

        fn snapshot(&self) -> Result<Snapshot, BtError> {
            Ok(self.snapshot.lock().unwrap().clone())
        }

        fn write(&self, content: Content) -> Result<(), BtError> {
            *self.snapshot.lock().unwrap() = Snapshot::from_content(Some(&content));
            self.writes.lock().unwrap().push(content);
            Ok(())
        }

        fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
            Ok(bt_api::clipboard::legacy_prepared(self, content))
        }
    }

    #[test]
    fn empty_snapshot_establishes_baseline_accepts_remote_and_sends_first_local_copy() {
        let board = Arc::new(EmptySnapshotBoard::new(Snapshot::Empty));
        let mut watch = Watch::baseline(board.clone()).unwrap();
        assert_eq!(watch.baseline_snapshot, Some(Snapshot::Empty));
        assert_eq!(watch.next().unwrap(), None, "空基线不得产生 Offer");
        watch
            .apply(Content::Text("远端内容".into()), &|| Ok(()), &|| Ok(()))
            .unwrap();
        assert_eq!(board.writes.lock().unwrap().len(), 1);
        assert_eq!(*board.snapshot.lock().unwrap(), Snapshot::Text("远端内容".into()));
        assert_eq!(watch.next().unwrap(), None, "远端写回不得反向 Offer");
        *board.snapshot.lock().unwrap() = Snapshot::Text("首次本地复制".into());
        assert_eq!(
            watch.next().unwrap(),
            Some(Content::Text("首次本地复制".into())),
            "空基线建立后首次本地复制必须正常发送"
        );
    }

    struct CancelProbeBoard {
        snapshot: Mutex<Snapshot>,
        writes: AtomicUsize,
        cancelled: AtomicBool,
        trigger: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl CancelProbeBoard {
        fn new(snapshot: Snapshot) -> Self {
            Self {
                snapshot: Mutex::new(snapshot),
                writes: AtomicUsize::new(0),
                cancelled: AtomicBool::new(false),
                trigger: Mutex::new(None),
            }
        }
    }

    impl Clipboard for CancelProbeBoard {
        fn read(&self) -> Result<Option<Content>, BtError> {
            Ok(content_from_snapshot(&self.snapshot.lock().unwrap()))
        }

        fn snapshot(&self) -> Result<Snapshot, BtError> {
            Ok(self.snapshot.lock().unwrap().clone())
        }

        fn write(&self, _content: Content) -> Result<(), BtError> {
            unreachable!("取消探针由准备对象提交")
        }

        fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
            Ok(Box::new(CancelProbeWrite { board: self, content }))
        }
    }

    struct CancelProbeWrite<'a> {
        board: &'a CancelProbeBoard,
        content: Content,
    }

    impl bt_api::clipboard::PreparedWrite for CancelProbeWrite<'_> {
        fn content(&self) -> Result<Content, BtError> {
            Ok(self.content.clone())
        }

        fn commit(
            &mut self,
            snapshot_needed: bool,
            check: &dyn Fn(&Snapshot) -> Result<(), BtError>,
        ) -> Result<(), BtError> {
            self.commit_cancellable(snapshot_needed, check, None)
        }

        fn commit_cancellable(
            &mut self,
            snapshot_needed: bool,
            check: &dyn Fn(&Snapshot) -> Result<(), BtError>,
            cancel: Option<&WriteCancelCheck>,
        ) -> Result<(), BtError> {
            let snapshot = if snapshot_needed {
                self.board.snapshot()?
            } else {
                Snapshot::Empty
            };
            check(&snapshot)?;
            if let Some(trigger) = self.board.trigger.lock().unwrap().take() {
                trigger();
            }
            if cancel.is_some_and(|cancelled| cancelled()) {
                self.board.cancelled.store(true, Ordering::SeqCst);
                return Err(BtError::canceled("修剪剪贴板写入已取消"));
            }
            *self.board.snapshot.lock().unwrap() = Snapshot::from_content(Some(&self.content));
            self.board.writes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn session_stop_and_revocation_cancel_write_at_takeover_point() {
        let peer = DeviceId::from_bytes([2; 6]);
        let transport = bt_transport::mock::MockTransport::new(vec![bt_transport::DiscoveredDevice {
            id: peer,
            name: "peer".into(),
            rssi: None,
            paired: true,
            connected: true,
            channels: vec![],
        }]);
        let active = Arc::new(AtomicBool::new(true));
        std::thread::scope(|scope| {
            let monitor = PairMonitor::spawn(
                scope,
                &transport,
                peer,
                active.clone(),
                None,
                Arc::new(Mutex::new(None)),
            );
            let deadline = Instant::now() + Duration::from_secs(1);
            while monitor.current() != PairState::Paired {
                assert!(Instant::now() < deadline, "初始配对状态应变为已配对");
                std::thread::sleep(Duration::from_millis(5));
            }

            let auth = SessionAuth::new(active.clone(), monitor.clone());
            let board = Arc::new(CancelProbeBoard::new(Snapshot::Text("旧内容".into())));
            let active_trigger = active.clone();
            *board.trigger.lock().unwrap() = Some(Box::new(move || active_trigger.store(false, Ordering::Release)));
            let watch = Watch::baseline(board.clone()).unwrap();
            let mut watch = Some(watch);
            let error = apply_with_auth(
                &mut watch,
                Content::Text("远端".into()),
                &auth,
                Arc::new(AtomicU8::new(APPLY_PENDING)),
            )
            .unwrap_err();
            assert_eq!(error.kind(), BtErrorKind::Canceled);
            assert!(board.cancelled.load(Ordering::SeqCst), "停机信号必须触发取消检查");
            assert_eq!(board.writes.load(Ordering::SeqCst), 0, "停机后绝不得发布剪贴板内容");

            let active = Arc::new(AtomicBool::new(true));
            let monitor = PairMonitor::spawn(
                scope,
                &transport,
                peer,
                active.clone(),
                None,
                Arc::new(Mutex::new(None)),
            );
            let deadline = Instant::now() + Duration::from_secs(1);
            while monitor.current() != PairState::Paired {
                assert!(Instant::now() < deadline, "第二个配对监控应变为已配对");
                std::thread::sleep(Duration::from_millis(5));
            }
            let auth = SessionAuth::new(active.clone(), monitor.clone());
            let board = Arc::new(CancelProbeBoard::new(Snapshot::Text("旧内容".into())));
            let revoke_auth = auth.clone();
            *board.trigger.lock().unwrap() = Some(Box::new(move || revoke_auth.set_failure(AuthFailure::Unpaired)));
            let watch = Watch::baseline(board.clone()).unwrap();
            let mut watch = Some(watch);
            let error = apply_with_auth(
                &mut watch,
                Content::Text("远端".into()),
                &auth,
                Arc::new(AtomicU8::new(APPLY_PENDING)),
            )
            .unwrap_err();
            assert_eq!(error.kind(), BtErrorKind::Canceled);
            assert!(board.cancelled.load(Ordering::SeqCst), "撤权信号必须触发取消检查");
            assert_eq!(board.writes.load(Ordering::SeqCst), 0, "撤权后绝不得发布剪贴板内容");

            monitor.stop();
            active.store(false, Ordering::Release);
        });
    }

    #[test]
    fn snapshot_matching_rejects_unknown_other_and_different_content() {
        assert_ne!(Snapshot::Other, Snapshot::Other);
        assert_ne!(Snapshot::Other, Snapshot::Empty);
        assert!(snapshot_matches(Some(&Snapshot::Empty), &Snapshot::Empty));
        assert!(!snapshot_matches(None, &Snapshot::Empty));
        assert!(!snapshot_matches(Some(&Snapshot::Other), &Snapshot::Other));
        assert!(!snapshot_matches(Some(&Snapshot::Empty), &Snapshot::Other));
        assert!(!snapshot_matches(Some(&Snapshot::Other), &Snapshot::Empty));
        assert!(!snapshot_matches(
            Some(&Snapshot::Text("旧".into())),
            &Snapshot::Text("新".into())
        ));
        assert!(snapshot_matches(
            Some(&Snapshot::Text("同".into())),
            &Snapshot::Text("同".into())
        ));
    }

    #[test]
    fn embedded_nul_text_and_paths_are_rejected_before_authorization_or_write() {
        let board = Arc::new(PrepareProbe::new(Snapshot::Empty, false));
        let mut watch = Watch::baseline(board.clone()).unwrap();
        let authorized = AtomicUsize::new(0);
        let auth = || {
            authorized.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        let text_error = watch
            .apply(Content::Text("bad\0text".into()), &auth, &|| Ok(()))
            .unwrap_err();
        assert_eq!(text_error.kind(), BtErrorKind::InvalidArgument);
        let path_error = watch
            .apply(Content::Files(vec![PathBuf::from("bad\0path")]), &auth, &|| Ok(()))
            .unwrap_err();
        assert_eq!(path_error.kind(), BtErrorKind::InvalidArgument);
        assert_eq!(authorized.load(Ordering::SeqCst), 0);
        assert_eq!(board.prepare_calls.load(Ordering::SeqCst), 0);
        assert_eq!(board.writes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn slow_prepare_completes_before_final_check_and_normalizes_paths() {
        let board = Arc::new(PrepareProbe::new(Snapshot::Empty, true));
        let mut watch = Watch::baseline(board.clone()).unwrap();
        let started = Instant::now();
        watch
            .apply(
                Content::Files(vec![PathBuf::from("Cargo.toml")]),
                &|| {
                    board.note("slow-auth");
                    Ok(())
                },
                &|| {
                    board.note("fast-auth");
                    Ok(())
                },
            )
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(15));
        let order = board.order.lock().unwrap().clone();
        let position = |marker: &str| order.iter().position(|item| *item == marker).unwrap();
        assert_eq!(order[0], "slow-auth");
        assert!(position("prepare-done") < position("commit"));
        assert!(position("commit") < position("fast-auth"));
        assert!(position("fast-auth") < position("write"));
        assert_eq!(
            order.iter().filter(|item| **item == "prepare-start").count(),
            1,
            "检查与写入后不得再次执行慢准备：{order:?}"
        );
        assert_eq!(board.prepare_calls.load(Ordering::SeqCst), 1);
        assert_eq!(board.writes.load(Ordering::SeqCst), 1);
        let Some(Content::Files(paths)) = content_from_snapshot(&board.snapshot.lock().unwrap()) else {
            panic!("应写入规范化后的文件路径");
        };
        assert!(paths[0].is_absolute());
        assert!(paths[0].ends_with("Cargo.toml"));
    }

    #[test]
    fn external_update_during_slow_prepare_is_rejected_after_preparation() {
        let board = Arc::new(PrepareProbe::new(Snapshot::Empty, false));
        let mut watch = Watch::baseline(board.clone()).unwrap();
        *board.external_during_prepare.lock().unwrap() = Some(Snapshot::Text("准备期间外部复制".into()));
        let error = watch
            .apply(
                Content::Text("远端".into()),
                &|| {
                    board.note("slow-auth");
                    Ok(())
                },
                &|| {
                    board.note("fast-auth");
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Busy);
        assert_eq!(board.writes.load(Ordering::SeqCst), 0);
        let order = board.order.lock().unwrap().clone();
        let position = |marker: &str| order.iter().position(|item| *item == marker).unwrap();
        assert!(position("prepare-done") < position("commit"));
        assert!(!order.contains(&"fast-auth"), "本机变更核对失败应先于快路径授权");
        assert!(!order.contains(&"write"));
        assert_eq!(
            board.snapshot.lock().unwrap().clone(),
            Snapshot::Text("准备期间外部复制".into())
        );
    }

    #[test]
    fn revoked_during_slow_prepare_is_rejected_by_fast_auth_after_local_check() {
        let board = Arc::new(PrepareProbe::new(Snapshot::Empty, false));
        let mut watch = Watch::baseline(board.clone()).unwrap();
        let error = watch
            .apply(
                Content::Text("远端".into()),
                &|| {
                    board.note("slow-auth");
                    Ok(())
                },
                &|| {
                    board.note("fast-auth");
                    Err(BtError::canceled("已撤权"))
                },
            )
            .unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        assert_eq!(board.writes.load(Ordering::SeqCst), 0);
        let order = board.order.lock().unwrap().clone();
        let position = |marker: &str| order.iter().position(|item| *item == marker).unwrap();
        assert!(position("prepare-done") < position("commit"));
        assert!(position("commit") < position("fast-auth"));
        assert!(!order.contains(&"write"));
        assert_eq!(board.prepare_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn plan_completion_observes_forced_pairing_query_before_offer() {
        let peer = DeviceId::from_bytes([2; 6]);
        let transport = bt_transport::mock::MockTransport::new(vec![bt_transport::DiscoveredDevice {
            id: peer,
            name: "peer".into(),
            rssi: None,
            paired: true,
            connected: true,
            channels: vec![],
        }]);
        let active = Arc::new(AtomicBool::new(true));
        let root = std::env::temp_dir().join(format!(
            "bt-session-plan-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("source.txt");
        std::fs::write(&file, b"planned").unwrap();
        let cache = root.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let settings = bt_core::ClipboardSettings {
            enabled: true,
            peer: Some(peer),
            ..Default::default()
        };
        std::thread::scope(|scope| {
            let monitor = PairMonitor::spawn(
                scope,
                &transport,
                peer,
                active.clone(),
                None,
                Arc::new(Mutex::new(None)),
            );
            let deadline = Instant::now() + Duration::from_secs(1);
            while monitor.current() != PairState::Paired {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            let queries_before = transport.paired_queries();
            let mut scripted = vec![Ok(true)];
            scripted.extend((0..160).map(|_| Err(BtError::new(BtErrorKind::Io, "查询失败"))));
            transport.queue_paired_results(scripted);
            let auth = SessionAuth::new(active.clone(), monitor.clone());
            let active_check = || auth.quick();
            let authorized = || auth.force(PAIR_UNKNOWN_DEADLINE).is_ok();
            let boundary = || auth.boundary(PAIR_UNKNOWN_DEADLINE);
            let emit = |_event: ShareEvent| {};
            let transfer = Transfer {
                settings: &settings,
                cache: &cache,
                active: &active_check,
                emit: &emit,
            };
            let mut stream = bt_transport::mock::MockStream::new(None, Vec::new());
            let started = Instant::now();
            let error = transfer
                .send_with_boundary(
                    &mut stream,
                    Some(&Content::Files(vec![file.clone()])),
                    &authorized,
                    &boundary,
                )
                .unwrap_err();
            assert_eq!(error.kind(), BtErrorKind::Canceled);
            assert!(
                started.elapsed() >= Duration::from_millis(200),
                "未知状态应等待强制查询截止时间"
            );
            assert!(
                transport.paired_queries() > queries_before + 1,
                "plan_source 完成后必须触发新的强制查询，而非仅读旧缓存"
            );
            let written = stream.written();
            assert!(written.len() >= 7, "应写出中止帧");
            assert_eq!(written[6], 11, "强制查询 Unknown 时不得发送 Offer，只发送 Abort");
            monitor.stop();
            active.store(false, Ordering::Release);
        });
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn revocation_interrupts_active_stream_before_pairing_log_write() {
        let dir = std::env::temp_dir().join(format!(
            "bt-session-revoke-log-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let logger = Arc::new(ClipboardLog::open(&dir));
        let peer = DeviceId::from_bytes([2; 6]);
        let transport = bt_transport::mock::MockTransport::new(vec![bt_transport::DiscoveredDevice {
            id: peer,
            name: "peer".into(),
            rssi: None,
            paired: false,
            connected: false,
            channels: vec![],
        }]);
        let active = Arc::new(AtomicBool::new(true));
        let interrupt_slot = Arc::new(Mutex::new(None));
        let observed = Arc::new(Mutex::new(None));
        let log_dir = dir.clone();
        let observed_in_interrupt = observed.clone();
        let interrupt: InterruptFn = Arc::new(move || {
            let text = crate::clipboard::log::read_text(&log_dir).unwrap_or_default();
            *observed_in_interrupt.lock().unwrap() = Some(text.contains("reason=unpaired"));
        });
        *interrupt_slot.lock().unwrap() = Some(interrupt);
        std::thread::scope(|scope| {
            let monitor = PairMonitor::spawn(scope, &transport, peer, active.clone(), Some(logger), interrupt_slot);
            let deadline = Instant::now() + Duration::from_secs(1);
            while observed.lock().unwrap().is_none() {
                assert!(Instant::now() < deadline, "撤权应触发中断");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(
                *observed.lock().unwrap(),
                Some(false),
                "中断必须在写 unpaired 诊断日志之前执行"
            );
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                let text = crate::clipboard::log::read_text(&dir).unwrap_or_default();
                if text.contains("reason=unpaired") {
                    break;
                }
                assert!(Instant::now() < deadline, "撤权日志最终应写入");
                std::thread::sleep(Duration::from_millis(5));
            }
            monitor.stop();
            active.store(false, Ordering::Release);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_paired_cache_expires_to_unknown_and_blocks_send_and_writeback_checks() {
        let peer = DeviceId::from_bytes([2; 6]);
        let transport = bt_transport::mock::MockTransport::new(vec![bt_transport::DiscoveredDevice {
            id: peer,
            name: "peer".into(),
            rssi: None,
            paired: true,
            connected: true,
            channels: vec![],
        }]);
        let active = Arc::new(AtomicBool::new(true));
        std::thread::scope(|scope| {
            let monitor = PairMonitor::spawn(
                scope,
                &transport,
                peer,
                active.clone(),
                None,
                Arc::new(Mutex::new(None)),
            );
            let deadline = Instant::now() + Duration::from_secs(1);
            while monitor.current() != PairState::Paired {
                assert!(Instant::now() < deadline, "初始配对状态应变为已配对");
                std::thread::sleep(Duration::from_millis(5));
            }
            let gate = transport.gate_next_paired_query();
            assert!(gate.wait_entered(Duration::from_secs(1)), "监控应挂起在系统查询");
            let deadline = Instant::now() + PAIR_FRESHNESS_TTL + Duration::from_millis(200);
            while monitor.current() != PairState::Unknown {
                assert!(Instant::now() < deadline, "超过新鲜度上限必须退化为 Unknown");
                std::thread::sleep(Duration::from_millis(5));
            }
            let auth = SessionAuth::new(active.clone(), monitor.clone());
            assert_eq!(auth.fast_authorized(), Err(AuthFailure::Unknown));
            let started = Instant::now();
            assert!(
                !auth.boundary(Duration::from_millis(60)),
                "缓存过期后发送边界必须强制重查并因挂起而拒绝"
            );
            assert!(
                started.elapsed() >= Duration::from_millis(45),
                "边界应等待强制查询截止时间"
            );
            gate.release();
            monitor.stop();
            active.store(false, Ordering::Release);
        });
    }

    struct ThreadBoard {
        value: Mutex<Option<Content>>,
        serial: AtomicU64,
        threads: Mutex<Vec<std::thread::ThreadId>>,
    }

    impl ThreadBoard {
        fn note(&self) {
            self.threads.lock().unwrap().push(std::thread::current().id());
        }
    }

    impl Clipboard for ThreadBoard {
        fn revision(&self) -> Option<u64> {
            self.note();
            Some(self.serial.load(Ordering::SeqCst))
        }

        fn read(&self) -> Result<Option<Content>, BtError> {
            self.note();
            Ok(self.value.lock().unwrap().clone())
        }

        fn write(&self, content: Content) -> Result<(), BtError> {
            self.note();
            *self.value.lock().unwrap() = Some(content);
            self.serial.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
            Ok(bt_api::clipboard::legacy_prepared(self, content))
        }
    }

    #[test]
    fn clipboard_actor_executes_on_one_fixed_thread() {
        let board = Arc::new(ThreadBoard {
            value: Mutex::new(Some(Content::Text("基线".into()))),
            serial: AtomicU64::new(1),
            threads: Mutex::new(Vec::new()),
        });
        let actor = ClipboardActor::start(board.clone(), None).unwrap();
        actor.reset().unwrap();
        board.threads.lock().unwrap().clear();
        *board.value.lock().unwrap() = Some(Content::Text("本地".into()));
        board.serial.fetch_add(1, Ordering::SeqCst);
        assert_eq!(actor.next().unwrap(), Some(Content::Text("本地".into())));
        let observed = board.threads.lock().unwrap().clone();
        assert!(!observed.is_empty());
        let actor_thread = observed[0];
        assert_ne!(actor_thread, std::thread::current().id());
        assert!(
            observed.iter().all(|thread| *thread == actor_thread),
            "Watch 的读取与序号查询必须在同一固定线程"
        );
        drop(actor);
    }
    struct UnsupportedWatchBoard {
        snapshot: Mutex<Result<Snapshot, BtError>>,
        prepare_unsupported: bool,
    }

    impl Clipboard for UnsupportedWatchBoard {
        fn read(&self) -> Result<Option<Content>, BtError> {
            Err(BtError::unsupported(
                "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）",
            ))
        }

        fn snapshot(&self) -> Result<Snapshot, BtError> {
            self.snapshot.lock().unwrap().clone()
        }

        fn write(&self, _content: Content) -> Result<(), BtError> {
            Err(BtError::unsupported(
                "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）",
            ))
        }

        fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
            if self.prepare_unsupported {
                return Err(BtError::unsupported(
                    "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）",
                ));
            }
            Ok(bt_api::clipboard::legacy_prepared(self, content))
        }
    }

    #[test]
    fn watch_propagates_unsupported_snapshot_and_write_errors() {
        let board = Arc::new(UnsupportedWatchBoard {
            snapshot: Mutex::new(Err(BtError::unsupported(
                "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）",
            ))),
            prepare_unsupported: true,
        });
        let error = match Watch::baseline(board.clone()) {
            Ok(_) => panic!("Unsupported 快照不得被吞成空基线"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), BtErrorKind::Unsupported);
        *board.snapshot.lock().unwrap() = Ok(Snapshot::Empty);
        let mut watch = Watch::baseline(board.clone()).unwrap();
        *board.snapshot.lock().unwrap() = Err(BtError::unsupported(
            "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）",
        ));
        let error = watch.next().unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Unsupported);
        *board.snapshot.lock().unwrap() = Ok(Snapshot::Empty);
        let error = watch
            .apply(Content::Text("远端".into()), &|| Ok(()), &|| Ok(()))
            .unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Unsupported);
    }

    struct GateBoard {
        revision: Option<u64>,
        serial: AtomicU64,
        gate: Mutex<Option<Arc<bt_transport::mock::ConnectGate>>>,
        capability_gate: Mutex<Option<Arc<bt_transport::mock::ConnectGate>>>,
        prepare_gate: Mutex<Option<Arc<bt_transport::mock::ConnectGate>>>,
        write_gate: Mutex<Option<Arc<bt_transport::mock::ConnectGate>>>,
        value: Mutex<Option<Content>>,
        writes: AtomicUsize,
    }

    impl GateBoard {
        fn new(revision: Option<u64>) -> Self {
            Self {
                revision,
                serial: AtomicU64::new(0),
                gate: Mutex::new(None),
                capability_gate: Mutex::new(None),
                prepare_gate: Mutex::new(None),
                write_gate: Mutex::new(None),
                value: Mutex::new(None),
                writes: AtomicUsize::new(0),
            }
        }

        fn install_gate(&self) -> Arc<bt_transport::mock::ConnectGate> {
            let gate = Arc::new(bt_transport::mock::ConnectGate::default());
            *self.gate.lock().unwrap() = Some(gate.clone());
            gate
        }

        fn install_capability_gate(&self) -> Arc<bt_transport::mock::ConnectGate> {
            let gate = Arc::new(bt_transport::mock::ConnectGate::default());
            *self.capability_gate.lock().unwrap() = Some(gate.clone());
            gate
        }

        fn install_prepare_gate(&self) -> Arc<bt_transport::mock::ConnectGate> {
            let gate = Arc::new(bt_transport::mock::ConnectGate::default());
            *self.prepare_gate.lock().unwrap() = Some(gate.clone());
            gate
        }

        fn install_write_gate(&self) -> Arc<bt_transport::mock::ConnectGate> {
            let gate = Arc::new(bt_transport::mock::ConnectGate::default());
            *self.write_gate.lock().unwrap() = Some(gate.clone());
            gate
        }
    }

    impl Clipboard for GateBoard {
        fn capability(&self) -> Result<(), BtError> {
            let gate = self.capability_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.wait();
            }
            Ok(())
        }

        fn revision(&self) -> Option<u64> {
            self.revision.map(|_| self.serial.load(Ordering::SeqCst))
        }

        fn read(&self) -> Result<Option<Content>, BtError> {
            let gate = self.gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.wait();
            }
            Ok(self.value.lock().unwrap().clone())
        }

        fn write(&self, content: Content) -> Result<(), BtError> {
            let gate = self.write_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.wait();
            }
            *self.value.lock().unwrap() = Some(content);
            self.serial.fetch_add(1, Ordering::SeqCst);
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
            let gate = self.prepare_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.wait();
            }
            Ok(bt_api::clipboard::legacy_prepared(self, content))
        }
    }

    #[test]
    fn clipboard_actor_reset_timeout_marks_faulted_without_queueing() {
        let board = Arc::new(GateBoard::new(None));
        let gate = board.install_capability_gate();
        let actor = ClipboardActor::start(board.clone(), None).unwrap();
        let started = Instant::now();
        let error = actor.reset().unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        assert!(
            started.elapsed() >= ACTOR_RESET_TIMEOUT && started.elapsed() < Duration::from_secs(2),
            "reset 必须按测试超时有界返回：{:?}",
            started.elapsed()
        );
        let again = Instant::now();
        let error = actor.next().unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        assert!(
            again.elapsed() < Duration::from_millis(100),
            "faulted 后不得继续入队等待"
        );
        gate.release();
        drop(actor);
    }

    #[test]
    fn clipboard_actor_next_timeout_faults_and_prepare_timeout_cancels_without_write() {
        let board = Arc::new(GateBoard::new(Some(0)));
        let actor = ClipboardActor::start(board.clone(), None).unwrap();
        actor.reset().unwrap();
        let gate = board.install_gate();
        board.serial.fetch_add(1, Ordering::SeqCst);
        let error = actor.next().unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        let again = Instant::now();
        assert_eq!(actor.next().unwrap_err().kind(), BtErrorKind::Timeout);
        assert!(again.elapsed() < Duration::from_millis(100));
        gate.release();
        drop(actor);

        let peer = DeviceId::from_bytes([2; 6]);
        let transport = bt_transport::mock::MockTransport::new(vec![bt_transport::DiscoveredDevice {
            id: peer,
            name: "peer".into(),
            rssi: None,
            paired: true,
            connected: true,
            channels: vec![],
        }]);
        let active = Arc::new(AtomicBool::new(true));
        let mut outcome = None;
        std::thread::scope(|scope| {
            let monitor = PairMonitor::spawn(
                scope,
                &transport,
                peer,
                active.clone(),
                None,
                Arc::new(Mutex::new(None)),
            );
            let deadline = Instant::now() + Duration::from_secs(1);
            while monitor.current() != PairState::Paired {
                assert!(Instant::now() < deadline, "配对监控应变为已配对");
                std::thread::sleep(Duration::from_millis(5));
            }
            let auth = SessionAuth::new(active.clone(), monitor.clone());
            let board = Arc::new(GateBoard::new(None));
            let actor = ClipboardActor::start(board.clone(), None).unwrap();
            actor.reset().unwrap();
            let gate = board.install_prepare_gate();
            let error = actor.apply(Content::Text("远端".into()), auth, "listener").unwrap_err();
            let entered = gate.wait_entered(Duration::from_secs(1));
            gate.release();
            drop(actor);
            outcome = Some((board, error, entered));
            monitor.stop();
            active.store(false, Ordering::Release);
        });
        let (board, error, entered) = outcome.expect("慢准备超时应返回错误");
        assert!(entered, "准备阶段应确实进入闸门");
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        assert!(!error.maybe_applied(), "提交点前超时撤销后确定未写入");
        assert_eq!(
            board.writes.load(Ordering::SeqCst),
            0,
            "慢准备阶段超时后放行准备绝不得调用底层 Clipboard::write"
        );
    }

    #[test]
    fn apply_timeout_after_commit_point_preserves_maybe_applied() {
        let peer = DeviceId::from_bytes([2; 6]);
        let transport = bt_transport::mock::MockTransport::new(vec![bt_transport::DiscoveredDevice {
            id: peer,
            name: "peer".into(),
            rssi: None,
            paired: true,
            connected: true,
            channels: vec![],
        }]);
        let active = Arc::new(AtomicBool::new(true));
        let mut outcome = None;
        std::thread::scope(|scope| {
            let monitor = PairMonitor::spawn(
                scope,
                &transport,
                peer,
                active.clone(),
                None,
                Arc::new(Mutex::new(None)),
            );
            let deadline = Instant::now() + Duration::from_secs(1);
            while monitor.current() != PairState::Paired {
                assert!(Instant::now() < deadline, "配对监控应变为已配对");
                std::thread::sleep(Duration::from_millis(5));
            }
            let auth = SessionAuth::new(active.clone(), monitor.clone());
            let board = Arc::new(GateBoard::new(None));
            let actor = ClipboardActor::start(board.clone(), None).unwrap();
            actor.reset().unwrap();
            let gate = board.install_write_gate();
            let error = actor
                .apply_with_timeout(
                    Content::Text("远端".into()),
                    auth,
                    "listener",
                    Duration::from_millis(60),
                )
                .unwrap_err();
            let entered = gate.wait_entered(Duration::from_millis(300));
            gate.release();
            drop(actor);
            outcome = Some((board, error, entered));
            monitor.stop();
            active.store(false, Ordering::Release);
        });
        let (board, error, entered) = outcome.expect("越过提交点后超时应返回错误");
        assert!(entered, "系统写入应确实阻塞在闸门内");
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        assert!(error.maybe_applied(), "已越过提交点后超时必须保留不确定写入语义");
        let deadline = Instant::now() + Duration::from_secs(1);
        while board.writes.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(board.writes.load(Ordering::SeqCst), 1, "越过提交点的写入必须完成");
        assert_eq!(
            board.read().unwrap(),
            Some(Content::Text("远端".into())),
            "已提交的系统写入不得被超时回滚"
        );
    }

    struct CapabilityOnlyBoard {
        capability_calls: AtomicUsize,
        snapshot_calls: AtomicUsize,
        read_calls: AtomicUsize,
    }

    impl Clipboard for CapabilityOnlyBoard {
        fn capability(&self) -> Result<(), BtError> {
            self.capability_calls.fetch_add(1, Ordering::SeqCst);
            Err(BtError::unsupported(
                "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）",
            ))
        }

        fn read(&self) -> Result<Option<Content>, BtError> {
            self.read_calls.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }

        fn snapshot(&self) -> Result<Snapshot, BtError> {
            self.snapshot_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Snapshot::Empty)
        }

        fn write(&self, _content: Content) -> Result<(), BtError> {
            Ok(())
        }

        fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
            Ok(bt_api::clipboard::legacy_prepared(self, content))
        }
    }

    #[test]
    fn watch_baseline_checks_capability_before_any_snapshot_read() {
        let board = Arc::new(CapabilityOnlyBoard {
            capability_calls: AtomicUsize::new(0),
            snapshot_calls: AtomicUsize::new(0),
            read_calls: AtomicUsize::new(0),
        });
        let error = Watch::baseline(board.clone()).err().expect("能力 Unsupported 必须失败");
        assert_eq!(error.kind(), BtErrorKind::Unsupported);
        assert_eq!(board.capability_calls.load(Ordering::SeqCst), 1);
        assert_eq!(board.snapshot_calls.load(Ordering::SeqCst), 0);
        assert_eq!(board.read_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn transport_unsupported_issue_keeps_actionable_hint_without_leaking_targets() {
        let dbus = BtError::unsupported(
            "无法连接系统 D-Bus：org.freedesktop.DBus.Error.ServiceUnknown AA:BB:CC:DD:EE:FF /run/user/1000/secret（请确认 BlueZ 服务已启动）",
        );
        let issue = prepare_issue(&dbus);
        assert!(issue.contains("请确认 BlueZ 服务已启动"), "{issue}");
        assert!(!issue.contains("AA:BB"), "{issue}");
        assert!(!issue.contains("/run/user"), "{issue}");
        let adapter = BtError::unsupported("BlueZ 没有可用蓝牙适配器（请确认适配器已启用）");
        let issue = prepare_issue(&adapter);
        assert!(issue.contains("请确认蓝牙适配器已启用"), "{issue}");
        assert!(
            !issue.contains("平台不支持："),
            "传输层提示不得与剪贴板 Unsupported 终态混淆：{issue}"
        );
    }
}
