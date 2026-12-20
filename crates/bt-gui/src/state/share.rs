//! 共享剪贴板状态、后台会话接线与专页事件处理。

use std::collections::VecDeque;
use std::sync::Arc;

use bt_api::clipboard::{Clipboard as ShareClipboard, Kind, ShareEvent, PLATFORM_UNSUPPORTED_PREFIX};
use bt_app::clipboard::ShareEventReceiver;
use bt_core::{now_rfc3339, BtError, BtErrorKind, ClipboardSettings};
use crossbeam_channel::TryRecvError;

use super::{Page, UiState};

pub const SHARE_LOG_LIMIT: usize = 200;

/// 共享剪贴板服务的展示状态；只在本页使用，不进入状态栏。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareStatus {
    Disabled,
    Waiting,
    Connected,
    Disconnected,
    Error,
}

impl ShareStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Disabled => "已关闭",
            Self::Waiting => "等待对方在线互选",
            Self::Connected => "已连接",
            Self::Disconnected => "连接已断开",
            Self::Error => "运行异常",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareLogLevel {
    Info,
    Success,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareLogEntry {
    pub at: String,
    pub level: ShareLogLevel,
    pub message: String,
}

/// 专页有界内存日志：不写普通日志、记录与状态栏。
#[derive(Debug, Default)]
pub struct ShareLog {
    entries: VecDeque<ShareLogEntry>,
}

impl ShareLog {
    pub fn push(&mut self, level: ShareLogLevel, message: impl Into<String>) {
        self.entries.push_back(ShareLogEntry {
            at: now_rfc3339(),
            level,
            message: message.into(),
        });
        while self.entries.len() > SHARE_LOG_LIMIT {
            self.entries.pop_front();
        }
    }

    pub fn entries(&self) -> impl Iterator<Item = &ShareLogEntry> {
        self.entries.iter()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

pub const fn share_kind_label(kind: Kind) -> &'static str {
    match kind {
        Kind::Text => "文本",
        Kind::Files => "文件",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareProgress {
    pub sending: bool,
    pub kind: Kind,
    pub bytes: u64,
    pub total: u64,
}

impl ShareProgress {
    pub fn label(&self) -> String {
        format!(
            "{} {} {} / {}",
            if self.sending { "正在发送" } else { "正在接收" },
            share_kind_label(self.kind),
            crate::format::bytes(self.bytes),
            crate::format::bytes(self.total)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareAlert {
    TooLarge {
        sending: bool,
        kind: Kind,
        size: u64,
        limit: u64,
        remote: bool,
    },
    TooManyFiles {
        count: usize,
        limit: usize,
    },
}

impl ShareAlert {
    pub fn title(&self) -> &'static str {
        match self {
            Self::TooLarge { .. } => "剪贴板内容超限",
            Self::TooManyFiles { .. } => "剪贴板文件数量超限",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::TooLarge {
                sending,
                kind,
                size,
                limit,
                remote,
            } => {
                let kind = share_kind_label(*kind);
                let source = if *remote { "对方" } else { "本机" };
                let action = match (*sending, *remote) {
                    (true, true) => "对方拒收",
                    (true, false) => "未发送",
                    (false, true) => "对方未发送",
                    (false, false) => "未接收",
                };
                let advice = if *remote {
                    "请对方调高共享上限后重新复制"
                } else if *sending {
                    "请在共享剪贴板页调高上限或缩小内容后重新复制"
                } else {
                    "请在共享剪贴板页调高上限后让对方重新复制"
                };
                let extra = size.saturating_sub(*limit);
                let over = if extra > 0 {
                    format!("，超出 {extra} 字节")
                } else {
                    String::new()
                };
                let size_label = crate::format::bytes(*size);
                let limit_label = crate::format::bytes(*limit);
                let (size_label, limit_label) = if size_label == limit_label {
                    (format!("{size} 字节"), format!("{limit} 字节"))
                } else {
                    (size_label, limit_label)
                };
                format!("{action}：{kind}大小 {size_label} 超过{source}上限 {limit_label}{over}；{advice}")
            }
            Self::TooManyFiles { count, limit } => {
                format!("文件数量 {count} 个超过上限 {limit} 个；请减少文件数量后重新复制")
            }
        }
    }
}

pub(crate) trait ShareSession {
    fn events(&self) -> &ShareEventReceiver;
}

impl ShareSession for bt_app::clipboard::Sharing {
    fn events(&self) -> &ShareEventReceiver {
        &self.events
    }
}

pub(crate) type ShareStarter = Box<
    dyn Fn(&bt_app::AppPaths, ClipboardSettings, Arc<dyn ShareClipboard>) -> Result<Box<dyn ShareSession>, BtError>,
>;

pub struct SharePage {
    pub saved: ClipboardSettings,
    pub draft: ClipboardSettings,
    sharing: Option<Box<dyn ShareSession>>,
    pub status: ShareStatus,
    pub progress: Option<ShareProgress>,
    pub log: ShareLog,
    pub alert: Option<ShareAlert>,
    pub error: Option<String>,
    pub connection_issue: Option<String>,
    pub diagnostics: Option<String>,
    logged_connection_issue: Option<String>,
    waiting_logged: bool,
    session_connected: bool,
}

impl SharePage {
    fn new(saved: ClipboardSettings, error: Option<String>) -> Self {
        Self {
            draft: saved.clone(),
            saved,
            sharing: None,
            status: ShareStatus::Disabled,
            progress: None,
            log: ShareLog::default(),
            alert: None,
            error,
            connection_issue: None,
            diagnostics: None,
            logged_connection_issue: None,
            waiting_logged: false,
            session_connected: false,
        }
    }

    pub(super) fn load(paths: Option<&bt_app::AppPaths>) -> Self {
        let (saved, error) = match paths {
            Some(paths) => match bt_app::clipboard::load_settings(paths) {
                Ok(settings) => (settings, None),
                Err(error) => (
                    ClipboardSettings::default(),
                    Some(format!("读取共享剪贴板设置失败：{}；当前保持关闭", error.message())),
                ),
            },
            None => (ClipboardSettings::default(), None),
        };
        Self::new(saved, error)
    }

    pub fn dirty(&self) -> bool {
        self.draft != self.saved
    }

    pub fn sharing_active(&self) -> bool {
        self.sharing.is_some()
    }

    pub fn retry_available(&self) -> bool {
        self.saved.enabled
            && !self.sharing_active()
            && matches!(self.status, ShareStatus::Error | ShareStatus::Disconnected)
    }

    pub fn connection_issue_text(&self) -> Option<String> {
        self.connection_issue
            .as_ref()
            .map(|reason| format!("{reason}，将自动重试"))
    }
}

pub(crate) const MOCK_BLOCKED_MESSAGE: &str =
    "当前为 BT_BACKEND=mock 模拟后端，共享剪贴板不会启动真实蓝牙服务；请移除该环境变量并重启应用后重新保存";
const SANDBOX_BLOCKED_MESSAGE: &str = "自检模式不启动共享剪贴板";

fn real_share_starter() -> ShareStarter {
    Box::new(|paths, settings, clipboard| {
        if bt_app::mock_requested() {
            return Err(BtError::unsupported(MOCK_BLOCKED_MESSAGE));
        }
        bt_app::clipboard::start(paths, settings, clipboard).map(|sharing| Box::new(sharing) as Box<dyn ShareSession>)
    })
}

pub(crate) fn blocked_share_starter(reason: String) -> ShareStarter {
    Box::new(move |_, _, _| Err(BtError::unsupported(reason.clone())))
}

pub(crate) fn sandbox_share_starter() -> ShareStarter {
    blocked_share_starter(SANDBOX_BLOCKED_MESSAGE.to_string())
}

impl UiState {
    pub(crate) fn default_share_starter() -> ShareStarter {
        real_share_starter()
    }

    pub(super) fn start_saved_share(&mut self) {
        if self.share.saved.enabled {
            self.start_share_service();
        }
    }

    fn start_share_service(&mut self) {
        self.share.sharing = None;
        self.share.progress = None;
        self.share.alert = None;
        self.share.connection_issue = None;
        self.share.logged_connection_issue = None;
        self.share.waiting_logged = false;
        self.share.session_connected = false;
        let Some(paths) = self.app_paths.clone() else {
            let message = "无法确定应用数据目录，共享剪贴板未启动".to_string();
            self.share.status = ShareStatus::Error;
            self.share.error = Some(message.clone());
            self.share.log.push(ShareLogLevel::Error, message);
            return;
        };
        let settings = self.share.saved.clone();
        let clipboard = self.clipboard.clone();
        match (self.share_starter)(&paths, settings, clipboard) {
            Ok(session) => {
                self.share.sharing = Some(session);
                self.share.status = ShareStatus::Waiting;
            }
            Err(error) => {
                let message = if error.kind() == BtErrorKind::Unsupported {
                    error.message().to_string()
                } else {
                    format!(
                        "启动共享剪贴板失败：{}；请确认设备已配对并开启蓝牙后重新保存",
                        error.message()
                    )
                };
                self.share.status = ShareStatus::Error;
                self.share.error = Some(message.clone());
                self.share.log.push(ShareLogLevel::Error, message);
            }
        }
    }

    fn restart_share_service(&mut self, previous: &ClipboardSettings) {
        let had_session = self.share.sharing.take().is_some();
        self.share.progress = None;
        self.share.alert = None;
        self.share.connection_issue = None;
        self.share.logged_connection_issue = None;
        self.share.waiting_logged = false;
        self.share.session_connected = false;
        if !self.share.saved.enabled {
            self.share.status = ShareStatus::Disabled;
            if previous.enabled || had_session {
                self.share.log.push(ShareLogLevel::Info, "共享剪贴板已停用");
            }
            return;
        }
        self.share.error = None;
        self.start_share_service();
        if self.share.sharing.is_some() {
            let message = if previous.peer != self.share.saved.peer {
                match self.share.saved.peer {
                    Some(peer) => format!("共享剪贴板已切换到 {peer}，等待对方在线互选"),
                    None => "共享剪贴板已开启，等待对方在线互选".to_string(),
                }
            } else if !previous.enabled {
                "共享剪贴板已开启，等待对方在线互选".to_string()
            } else {
                "共享剪贴板设置已应用，等待双方在线互选".to_string()
            };
            self.share.log.push(ShareLogLevel::Info, message);
        }
    }

    pub(super) fn poll_share(&mut self) {
        let mut events = Vec::new();
        let mut closed = false;
        if let Some(session) = self.share.sharing.as_ref() {
            loop {
                match session.events().try_recv() {
                    Ok(event) => events.push(event),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        closed = true;
                        break;
                    }
                }
            }
        }
        for event in events {
            self.apply_share_event(event);
        }
        if closed {
            self.share.sharing = None;
            self.share.progress = None;
            self.share.connection_issue = None;
            self.share.logged_connection_issue = None;
            self.share.waiting_logged = false;
            if self.share.saved.enabled && self.share.status != ShareStatus::Error {
                if self.share.session_connected {
                    self.share.status = ShareStatus::Disconnected;
                    self.share
                        .log
                        .push(ShareLogLevel::Info, "共享剪贴板服务已停止；重新保存设置可再次启动");
                } else {
                    let message = "共享剪贴板服务已停止；请点击“重试保存”重新启动".to_string();
                    self.share.status = ShareStatus::Error;
                    self.share.error = Some(message.clone());
                    self.share.log.push(ShareLogLevel::Error, message);
                }
            }
            self.share.session_connected = false;
        }
    }

    pub(crate) fn apply_share_event(&mut self, event: ShareEvent) {
        match event {
            ShareEvent::Waiting => {
                self.share.status = ShareStatus::Waiting;
                self.share.progress = None;
                self.share.connection_issue = None;
                self.share.logged_connection_issue = None;
                if !self.share.waiting_logged {
                    self.share.log.push(ShareLogLevel::Info, "等待对方在线并互选");
                    self.share.waiting_logged = true;
                }
            }
            ShareEvent::Connected => {
                self.share.status = ShareStatus::Connected;
                self.share.error = None;
                self.share.connection_issue = None;
                self.share.logged_connection_issue = None;
                self.share.waiting_logged = false;
                self.share.session_connected = true;
                self.share
                    .log
                    .push(ShareLogLevel::Info, "对方已在线并互选，仅同步之后的新复制内容");
            }
            ShareEvent::ConnectionIssue(message) => {
                if self.share.status != ShareStatus::Connected {
                    self.share.status = ShareStatus::Waiting;
                    self.share.progress = None;
                    self.share.connection_issue = Some(message.clone());
                }
                if self.share.logged_connection_issue.as_deref() != Some(message.as_str()) {
                    self.share.logged_connection_issue = Some(message.clone());
                    self.share.log.push(ShareLogLevel::Error, message);
                }
            }
            ShareEvent::Progress {
                sending,
                kind,
                bytes,
                total,
            } => {
                self.share.progress = Some(ShareProgress {
                    sending,
                    kind,
                    bytes,
                    total,
                });
            }
            ShareEvent::TooLarge {
                sending,
                kind,
                size,
                limit,
                remote,
            } => {
                self.raise_share_alert(ShareAlert::TooLarge {
                    sending,
                    kind,
                    size,
                    limit,
                    remote,
                });
            }
            ShareEvent::TooManyFiles { count, limit } => {
                self.raise_share_alert(ShareAlert::TooManyFiles { count, limit });
            }
            ShareEvent::Completed { sending, kind, size } => {
                self.share.progress = None;
                self.share.status = ShareStatus::Connected;
                self.share.error = None;
                self.share.connection_issue = None;
                self.share.logged_connection_issue = None;
                self.share.waiting_logged = false;
                self.share.session_connected = true;
                self.share.log.push(
                    ShareLogLevel::Success,
                    format!(
                        "{}完成：{} {}",
                        if sending { "发送" } else { "接收" },
                        share_kind_label(kind),
                        crate::format::bytes(size)
                    ),
                );
            }
            ShareEvent::Error(message) => {
                self.share.progress = None;
                if message.starts_with(PLATFORM_UNSUPPORTED_PREFIX) {
                    self.share.status = ShareStatus::Error;
                    self.share.connection_issue = None;
                    self.share.session_connected = false;
                }
                let text = format!("共享剪贴板出错：{message}");
                self.share.error = Some(text.clone());
                self.share.log.push(ShareLogLevel::Error, text);
            }
            ShareEvent::Disconnected => {
                self.share.progress = None;
                self.share.status = ShareStatus::Disconnected;
                self.share.connection_issue = None;
                self.share.logged_connection_issue = None;
                self.share.waiting_logged = false;
                self.share
                    .log
                    .push(ShareLogLevel::Info, "连接已断开；重新上线后只同步之后的新复制内容");
            }
        }
    }

    fn raise_share_alert(&mut self, alert: ShareAlert) {
        let message = alert.message();
        self.share.progress = None;
        self.share.log.push(ShareLogLevel::Error, message);
        self.share.alert = Some(alert);
        self.focus_requested = true;
    }

    pub fn refresh_share_diagnostics(&mut self) {
        let Some(paths) = self.app_paths.as_ref() else {
            self.share.error = Some("无法确定应用数据目录，无法读取共享诊断日志".to_string());
            return;
        };
        match bt_app::clipboard::read_diagnostics(paths) {
            Ok(text) => {
                self.share.diagnostics = Some(text);
            }
            Err(error) => {
                self.share.diagnostics = Some(String::new());
                self.share.log.push(
                    ShareLogLevel::Error,
                    format!("读取共享诊断日志失败：{}", error.message()),
                );
            }
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn export_share_diagnostics_to(&mut self, destination: &std::path::Path) -> Result<u64, BtError> {
        let paths = self
            .app_paths
            .as_ref()
            .ok_or_else(|| BtError::invalid("无法确定应用数据目录，无法导出共享诊断日志"))?;
        let bytes = bt_app::clipboard::export_diagnostics(paths, destination)?;
        self.share.diagnostics = Some(bt_app::clipboard::read_diagnostics(paths)?);
        self.share
            .log
            .push(ShareLogLevel::Info, format!("共享诊断日志已导出：{bytes} 字节"));
        Ok(bytes)
    }

    pub fn export_share_diagnostics(&mut self) {
        let Some(paths) = self.app_paths.clone() else {
            self.share.log.push(
                ShareLogLevel::Error,
                "无法确定应用数据目录，无法导出共享诊断日志".to_string(),
            );
            return;
        };
        let default_name = format!(
            "bluetooth-clipboard-diagnostics-{}.log",
            bt_core::now_rfc3339().chars().take(10).collect::<String>()
        );
        self.spawn_task(move || {
            let picked = bt_platform::save_file("导出共享剪贴板诊断日志", &default_name, "log");
            let Some(path) = picked else {
                return Box::new(|_: &mut UiState| {});
            };
            let result = bt_app::clipboard::export_diagnostics(&paths, &path);
            Box::new(move |state: &mut UiState| match result {
                Ok(bytes) => state
                    .share
                    .log
                    .push(ShareLogLevel::Info, format!("共享诊断日志已导出：{bytes} 字节")),
                Err(error) => state.share.log.push(
                    ShareLogLevel::Error,
                    format!("导出共享诊断日志失败：{}", error.message()),
                ),
            })
        });
    }

    pub fn save_share_settings(&mut self) {
        let draft = self.share.draft.clone();
        self.share.error = None;
        if let Err(error) = draft.validate() {
            let mut message = format!("共享剪贴板设置无效：{}", error.message());
            if !draft.enabled && self.stop_share_for_disable() {
                message.push_str("；本次共享已立即停用");
            }
            self.share.error = Some(message);
            return;
        }
        let Some(paths) = self.app_paths.clone() else {
            let mut message = "无法确定应用数据目录，共享剪贴板设置未保存".to_string();
            if !draft.enabled && self.stop_share_for_disable() {
                message.push_str("；本次共享已立即停用");
            }
            self.share.error = Some(message);
            return;
        };
        if let Err(error) = bt_app::clipboard::save_settings(&paths, &draft) {
            let mut message = format!("保存共享剪贴板设置失败，设置未写入磁盘：{}", error.message());
            if !draft.enabled && self.stop_share_for_disable() {
                message.push_str("；本次共享已立即停用");
            }
            message.push_str("；请修复后重新保存");
            self.share.error = Some(message);
            return;
        }
        let previous = self.share.saved.clone();
        self.share.saved = draft;
        self.share.draft = self.share.saved.clone();
        self.restart_share_service(&previous);
    }

    fn stop_share_for_disable(&mut self) -> bool {
        let had_session = self.share.sharing.take().is_some();
        self.share.progress = None;
        self.share.alert = None;
        self.share.connection_issue = None;
        self.share.logged_connection_issue = None;
        self.share.waiting_logged = false;
        self.share.session_connected = false;
        self.share.status = ShareStatus::Disabled;
        if had_session {
            self.share.log.push(ShareLogLevel::Info, "已按关闭意图停用本次共享");
        }
        had_session
    }

    pub fn reset_share_settings(&mut self) {
        self.share.draft = ClipboardSettings::default();
        self.share.error = None;
    }

    pub fn dismiss_share_alert(&mut self) {
        self.share.alert = None;
    }

    pub fn open_share_page(&mut self) {
        self.share.alert = None;
        self.page = Page::Clipboard;
    }

    pub fn clear_share_log(&mut self) {
        self.share.log.clear();
        self.share.logged_connection_issue = None;
        self.share.waiting_logged = false;
    }
}

#[cfg(test)]
mod tests;
