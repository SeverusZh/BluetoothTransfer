use std::cell::Cell;
use std::io::ErrorKind;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use bt_api::clipboard::{Clipboard, Content, ShareEvent};
use bt_core::{BtError, BtErrorKind};
use bt_engine::clipboard::Transfer;
use bt_transport::{BluetoothTransport, TransportStream};

use super::Worker;

const HELLO: &[u8] = b"BTCLIP\x01?";
const ACCEPT: &[u8] = b"BTCLIP\x01!";
const TIMEOUT: Duration = Duration::from_secs(12);
// 新会话的观察基线必须晚于旧会话已提交给系统的写入。
static PUBLICATION: Mutex<()> = Mutex::new(());
#[cfg(not(test))]
const POLL_INTERVAL: Duration = Duration::from_millis(400);
#[cfg(test)]
const POLL_INTERVAL: Duration = Duration::from_millis(5);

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
}

pub(super) enum SessionFailure {
    BeforeOnline(String),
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
        BtErrorKind::Permission if message.contains("配对") => "共享主机未配对或配对状态无法确认".to_string(),
        BtErrorKind::Permission if message.contains("认证加密") => "蓝牙连接未满足认证加密要求".to_string(),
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
    if message.starts_with("监听") {
        message.to_string()
    } else {
        format!("监听：{message}")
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

fn handshake(stream: &mut dyn TransportStream, role: Role) -> Result<(), String> {
    stream
        .set_timeouts(Some(TIMEOUT), Some(TIMEOUT))
        .map_err(|error| error_issue(role, "设置握手超时失败", &error))?;
    let fail = |step: &str, error: std::io::Error| issue(role, step, &io_reason(&error));
    match role {
        Role::Initiator => {
            stream.write_all(HELLO).map_err(|error| fail("写握手请求失败", error))?;
            stream.flush().map_err(|error| fail("写握手请求失败", error))?;
            let mut response = [0u8; 8];
            stream
                .read_exact(&mut response)
                .map_err(|error| fail("等待握手应答失败", error))?;
            if response != ACCEPT {
                return Err(issue(role, "等待握手应答失败", "协议版本或握手内容不匹配"));
            }
        }
        Role::Listener => {
            let mut request = [0u8; 8];
            stream
                .read_exact(&mut request)
                .map_err(|error| fail("等待握手请求失败", error))?;
            if request != HELLO {
                return Err(issue(role, "等待握手请求失败", "协议版本或握手内容不匹配"));
            }
            stream
                .write_all(ACCEPT)
                .map_err(|error| fail("写握手应答失败", error))?;
            stream.flush().map_err(|error| fail("写握手应答失败", error))?;
        }
    }
    Ok(())
}

/// 没有系统变更序号时只保留当前快照，断开后立即释放。
struct Watch<'a> {
    clipboard: &'a dyn Clipboard,
    revision: Option<u64>,
    value: Option<Content>,
    echo: Option<(Content, Instant)>,
}

impl<'a> Watch<'a> {
    fn baseline(clipboard: &'a dyn Clipboard) -> Result<Self, BtError> {
        let _guard = PUBLICATION.lock().map_err(|_| BtError::internal("更新剪贴板失败"))?;
        let revision = clipboard.revision();
        let value = if revision.is_none() { clipboard.read()? } else { None };
        Ok(Self {
            clipboard,
            revision,
            value,
            echo: None,
        })
    }

    fn changed(&self) -> Result<bool, BtError> {
        match self.revision {
            Some(revision) => Ok(self.clipboard.revision() != Some(revision)),
            None => Ok(self.clipboard.read()? != self.value),
        }
    }

    fn next(&mut self) -> Result<Option<Content>, BtError> {
        if self
            .echo
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(1))
        {
            self.echo = None;
        }
        let revision = self.clipboard.revision();
        if revision.is_some() && revision == self.revision {
            return Ok(None);
        }
        if revision.is_some() != self.revision.is_some() {
            *self = Self::baseline(self.clipboard)?;
            return Ok(None);
        }
        let content = self.clipboard.read()?;
        if revision != self.clipboard.revision() {
            return Ok(None);
        }
        if revision.is_none() {
            if content == self.value {
                return Ok(None);
            }
            self.value.clone_from(&content);
        }
        self.revision = revision;
        if self
            .echo
            .take()
            .is_some_and(|(written, _)| Some(&written) == content.as_ref())
        {
            return Ok(None);
        }
        Ok(content)
    }

    fn apply(&mut self, item: Content, active: &dyn Fn() -> bool) -> Result<(), BtError> {
        let _guard = PUBLICATION.lock().map_err(|_| BtError::internal("更新剪贴板失败"))?;
        if self.changed()? {
            return Err(BtError::busy("本机有更新的复制，已保留本机剪贴板"));
        }
        self.clipboard.write_checked(item.clone(), &|| {
            if self.revision.is_some() && self.clipboard.revision() != self.revision {
                return Err(BtError::busy("剪贴板已更新"));
            }
            if !active() {
                return Err(BtError::canceled("已停止共享"));
            }
            Ok(())
        })?;
        if self.revision.is_none() {
            self.value = Some(item);
        } else {
            let revision = self.clipboard.revision();
            if self.clipboard.read().ok().flatten().as_ref() == Some(&item) {
                self.revision = revision;
            }
            self.echo = Some((item, Instant::now()));
        }
        Ok(())
    }
}

impl Worker {
    pub(super) fn session(
        &self,
        transport: &dyn BluetoothTransport,
        stream: &mut dyn TransportStream,
        initiator: bool,
    ) -> Result<(), SessionFailure> {
        let role = if initiator { Role::Initiator } else { Role::Listener };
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
        if !transport.is_paired(&self.peer) {
            return Err(SessionFailure::BeforeOnline(issue(
                role,
                "核对配对状态失败",
                "共享主机未配对或配对状态已失效",
            )));
        }
        handshake(stream, role).map_err(SessionFailure::BeforeOnline)?;
        if !self.active() {
            return Ok(());
        }
        let mut watch = Watch::baseline(self.clipboard.as_ref())
            .map_err(|error| SessionFailure::BeforeOnline(baseline_issue(role, &error)))?;
        if !self.active() {
            return Ok(());
        }
        let checked = Cell::new(Instant::now());
        let authorize_now = || {
            if !self.active() || !transport.is_paired(&self.peer) {
                return false;
            }
            checked.set(Instant::now());
            self.active()
        };
        let active = || self.active() && (checked.get().elapsed() < Duration::from_secs(1) || authorize_now());
        let transfer = Transfer {
            cache: &self.cache,
            settings: &self.settings,
            active: &active,
            emit: &|event| self.emit(event),
        };
        self.emit(ShareEvent::Connected);
        let mut read_failed = false;
        let mut sending = initiator;
        while self.active() {
            if sending {
                let item = match watch.next() {
                    Ok(item) => {
                        read_failed = false;
                        item
                    }
                    Err(_) => {
                        if !read_failed {
                            self.emit(ShareEvent::Error("暂时无法读取剪贴板，将自动重试".into()));
                            read_failed = true;
                        }
                        None
                    }
                };
                transfer
                    .send(stream, item.as_ref(), &authorize_now)
                    .map_err(SessionFailure::Online)?;
            } else {
                transfer
                    .receive(stream, &mut |item| {
                        if !authorize_now() {
                            return Err(BtError::canceled("共享主机已取消配对"));
                        }
                        watch.apply(item, &|| self.active())
                    })
                    .map_err(SessionFailure::Online)?;
                if initiator && self.stop.recv_timeout(POLL_INTERVAL).is_ok() {
                    break;
                }
            }
            sending = !sending;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    #[derive(Default)]
    struct Board {
        value: Mutex<Option<Content>>,
        serial: AtomicU64,
        before: AtomicBool,
        after: AtomicBool,
    }

    impl Clipboard for Board {
        fn revision(&self) -> Option<u64> {
            Some(self.serial.load(Ordering::SeqCst))
        }

        fn read(&self) -> Result<Option<Content>, BtError> {
            Ok(self.value.lock().unwrap().clone())
        }

        fn write(&self, content: Content) -> Result<(), BtError> {
            *self.value.lock().unwrap() = Some(content);
            self.serial.fetch_add(1, Ordering::SeqCst);
            Ok(())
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
    fn pending_or_concurrent_local_copies_survive_remote_publication() {
        let board = Board::default();
        let mut watch = Watch::baseline(&board).unwrap();
        let remote = Content::Text("远端".into());
        board.before.store(true, Ordering::SeqCst);
        assert!(watch.apply(remote.clone(), &|| true).is_err());
        assert_eq!(watch.next().unwrap(), Some(Content::Text("本地抢先".into())));
        board.after.store(true, Ordering::SeqCst);
        watch.apply(remote.clone(), &|| true).unwrap();
        assert_eq!(watch.next().unwrap(), Some(Content::Text("本地紧随".into())));
        assert!(watch.apply(remote, &|| false).is_err());
        assert_eq!(board.read().unwrap(), Some(Content::Text("本地紧随".into())));
    }

    #[test]
    fn delayed_notification_is_not_forwarded_and_user_can_copy_again() {
        let board = Board::default();
        let value = Content::Text("x".into());
        let mut watch = Watch::baseline(&board).unwrap();
        watch.apply(value.clone(), &|| true).unwrap();
        board.serial.fetch_add(1, Ordering::SeqCst);
        assert_eq!(watch.next().unwrap(), None);
        board.write(value.clone()).unwrap();
        assert_eq!(watch.next().unwrap(), Some(value));
        assert_eq!(watch.next().unwrap(), None);
    }
}
