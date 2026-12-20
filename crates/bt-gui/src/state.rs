//! 界面状态：持有后端快照与全部页面状态，并把事件与后台任务归并到 UI 线程。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bt_api::clipboard::Clipboard as ShareClipboard;
use bt_api::{
    Device, Event, JobId, JobSnapshot, JobState, LogLevel, MigrateOptions, MigrateReport, PinPromptKind, PinRequest,
    ReceiveAsk, RecordQuery, ScanOptions, SelftestReport, SendItem, SharedBackend, Stats,
};
use bt_core::{
    now_rfc3339, BtError, BtErrorKind, Channel, Config, DeviceId, Direction, Record, RecordKind, RecordStatus,
    SendSource,
};
use crossbeam_channel::{Receiver, Sender};

use crate::log_sink::LogStore;
use crate::theme::FontReport;

mod share;
use share::ShareStarter;
pub use share::{
    share_kind_label, ShareAlert, ShareLog, ShareLogEntry, ShareLogLevel, SharePage, ShareProgress, ShareStatus,
    SHARE_LOG_LIMIT,
};

const RECORD_DISPLAY_LIMIT: u32 = 1000;
const EXTERNAL_DEBOUNCE: Duration = Duration::from_millis(400);
const RECEIVE_PROBE_INTERVAL: Duration = Duration::from_secs(8);
pub const NOTICE_INFO_TTL: Duration = Duration::from_secs(6);
pub const NOTICE_WARN_TTL: Duration = Duration::from_secs(12);

/// 页面标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Devices,
    Send,
    Queue,
    Receive,
    Clipboard,
    Records,
    Logs,
    Settings,
}

impl Page {
    pub const ALL: [Page; 8] = [
        Page::Devices,
        Page::Send,
        Page::Queue,
        Page::Receive,
        Page::Clipboard,
        Page::Records,
        Page::Logs,
        Page::Settings,
    ];

    /// 稳定的滚动状态标识，不随界面文案变化。
    pub const fn key(self) -> &'static str {
        match self {
            Page::Devices => "devices",
            Page::Send => "send",
            Page::Queue => "queue",
            Page::Receive => "receive",
            Page::Clipboard => "clipboard",
            Page::Records => "records",
            Page::Logs => "logs",
            Page::Settings => "settings",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Page::Devices => "设备",
            Page::Send => "发送",
            Page::Queue => "队列",
            Page::Receive => "接收",
            Page::Clipboard => "共享剪贴板",
            Page::Records => "记录",
            Page::Logs => "日志",
            Page::Settings => "设置",
        }
    }
}

/// 全局提示等级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub kind: NoticeKind,
    pub text: String,
    pub at: Instant,
}

impl Notice {
    pub fn new(kind: NoticeKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            at: Instant::now(),
        }
    }
}

/// 按档位判定消息是否过期：错误消息不自动过期，只能被新消息取代或手动关闭。
pub fn notice_expired(kind: NoticeKind, age: Duration) -> bool {
    match kind {
        NoticeKind::Info => age >= NOTICE_INFO_TTL,
        NoticeKind::Warn => age >= NOTICE_WARN_TTL,
        NoticeKind::Error => false,
    }
}

/// 发送通道选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelChoice {
    Auto,
    Assistant,
    Opp,
}

impl ChannelChoice {
    pub fn channel(self) -> Option<Channel> {
        match self {
            Self::Auto => None,
            Self::Assistant => Some(Channel::Assistant),
            Self::Opp => Some(Channel::Opp),
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "自动",
            Self::Assistant => "助手通道",
            Self::Opp => "OPP",
        }
    }
}

/// 状态栏指示灯色调。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusTone {
    Success,
    Neutral,
    Danger,
}

/// 单个指示灯的色调、文字标签与 hover 说明。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusIndicator {
    pub tone: StatusTone,
    pub label: &'static str,
    pub tooltip: String,
}

impl StatusIndicator {
    fn new(tone: StatusTone, label: &'static str, tooltip: impl Into<String>) -> Self {
        Self {
            tone,
            label,
            tooltip: tooltip.into(),
        }
    }
}

pub const STATUS_INDICATOR_COUNT: usize = 10;

/// 底部状态栏快照：后端、助手、接收、扫描、队列、待发送、通知、托盘、日志与最近操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusSnapshot {
    pub backend: StatusIndicator,
    pub assistant: StatusIndicator,
    pub receive: StatusIndicator,
    pub scan: StatusIndicator,
    pub queue: StatusIndicator,
    pub pending: StatusIndicator,
    pub notify: StatusIndicator,
    pub tray: StatusIndicator,
    pub logs: StatusIndicator,
    pub recent: StatusIndicator,
}

impl StatusSnapshot {
    pub fn entries(&self) -> [(&'static str, &StatusIndicator); STATUS_INDICATOR_COUNT] {
        [
            ("status-backend", &self.backend),
            ("status-assistant", &self.assistant),
            ("status-receive", &self.receive),
            ("status-scan", &self.scan),
            ("status-queue", &self.queue),
            ("status-pending", &self.pending),
            ("status-notify", &self.notify),
            ("status-tray", &self.tray),
            ("status-logs", &self.logs),
            ("status-recent", &self.recent),
        ]
    }
}

/// 发送页状态。
#[derive(Debug)]
pub struct SendPage {
    pub selected_device: Option<DeviceId>,
    pub channel: ChannelChoice,
    pub text: String,
    pub zip_single: bool,
    pub batch_zip_name: String,
    pub items: Vec<SendItem>,
    pub warnings: Vec<String>,
    pub busy: bool,
}

impl Default for SendPage {
    fn default() -> Self {
        Self {
            selected_device: None,
            channel: ChannelChoice::Auto,
            text: String::new(),
            zip_single: false,
            batch_zip_name: String::new(),
            items: Vec::new(),
            warnings: Vec::new(),
            busy: false,
        }
    }
}

/// 接收结果分类；用户拒绝与主动取消不计为失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiveOutcome {
    Completed,
    Rejected,
    Canceled,
    Failed,
}

impl ReceiveOutcome {
    fn classify(ok: bool, error: Option<&str>) -> Self {
        if ok {
            return Self::Completed;
        }
        let reason = error.unwrap_or_default();
        if reason.contains("已拒绝") {
            Self::Rejected
        } else if reason.contains("取消") {
            Self::Canceled
        } else {
            Self::Failed
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Completed => "完成",
            Self::Rejected => "已拒绝",
            Self::Canceled => "已取消",
            Self::Failed => "失败",
        }
    }

    pub const fn is_failure(self) -> bool {
        matches!(self, Self::Failed)
    }
}

/// 一条本会话接收记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedEntry {
    pub name: String,
    pub path: Option<PathBuf>,
    pub size: u64,
    pub outcome: ReceiveOutcome,
    pub error: Option<String>,
    pub at: String,
}

/// 接收页状态。
#[derive(Debug, Default)]
pub struct ReceivePage {
    pub listening: bool,
    pub active_name: Option<String>,
    pub active_bytes: u64,
    pub active_total: Option<u64>,
    pub pending_ask: Option<ReceiveAsk>,
    pub completed: Vec<ReceivedEntry>,
    /// 最近一次接收失败的原因；成功启动或成功接收后清除。
    pub last_error: Option<String>,
    pub standalone_running: bool,
    pub probe_running: bool,
    pub probe_due: Option<Instant>,
}

/// 记录筛选状态。
#[derive(Debug, Default)]
pub struct RecordsFilterState {
    pub direction: Option<Direction>,
    pub kind: Option<RecordKind>,
    pub status: Option<RecordStatus>,
    pub channel: Option<Channel>,
    pub device: Option<DeviceId>,
    pub search: String,
    pub dirty: bool,
    pub clear_confirm: bool,
    pub copying: bool,
}

/// 设置页状态。
#[derive(Debug)]
pub struct SettingsPage {
    pub draft: Config,
    pub receive_dir_text: String,
    pub auth_input: String,
    pub auth_set: bool,
    pub migration_root: String,
    pub migration_dry_run: bool,
    pub migration_report: Option<MigrateReport>,
    pub selftest_report: Option<SelftestReport>,
    pub shell_installed: bool,
    pub shell_label: String,
    pub autostart_enabled: bool,
    pub busy: bool,
}

/// 配对对话框状态。
#[derive(Debug, Clone)]
pub struct PairingState {
    pub request: PinRequest,
    pub device: Device,
    pub kind: PinPromptKind,
    operation: Option<bt_api::PairOperationId>,
    target: Option<DeviceId>,
}

pub type Task = Box<dyn FnOnce(&mut UiState) + Send>;

/// 界面持有的全部可变状态。
pub struct UiState {
    backend: SharedBackend,
    events: Receiver<Event>,
    task_tx: Sender<Task>,
    task_rx: Receiver<Task>,
    pub default_config: Config,
    pub page: Page,
    pub config: Config,
    pub devices: Vec<Device>,
    pub jobs: Vec<JobSnapshot>,
    pub records: Vec<Record>,
    pub records_truncated: bool,
    pub stats: Stats,
    pub logs: LogStore,
    pub status: String,
    pub notice: Option<Notice>,
    pub scanning: bool,
    pub scan_duration_s: u32,
    pub scan_paired_only: bool,
    pub pairing: Option<PairingState>,
    pairing_target: Option<DeviceId>,
    pairing_operation: Option<bt_api::PairOperationId>,
    pub pin_input: String,
    pub alias_edit: Option<(DeviceId, String)>,
    pub send: SendPage,
    pub receive: ReceivePage,
    pub share: SharePage,
    pub filter: RecordsFilterState,
    pub settings: SettingsPage,
    pub log_min_level: LogLevel,
    pub log_follow: bool,
    pub queue_clear_confirm: bool,
    pub events_seen: u64,
    pub data_dir: Option<PathBuf>,
    pub app_paths: Option<bt_app::AppPaths>,
    pub font: FontReport,
    pub backend_error: Option<String>,
    pub tray_active: bool,
    pub tray_note: Option<String>,
    pub pending_external: Vec<bt_platform::SendRequest>,
    pub external_deadline: Option<Instant>,
    pub temp_files: Vec<PathBuf>,
    pub zip_payloads: HashMap<JobId, PathBuf>,
    pub last_job_states: HashMap<JobId, JobState>,
    pub focus_requested: bool,
    pub inbox_draining: bool,
    pub allow_exit: bool,
    clipboard: Arc<dyn ShareClipboard>,
    share_starter: ShareStarter,
}

impl UiState {
    pub fn new(
        backend: SharedBackend,
        data_dir: Option<PathBuf>,
        app_paths: Option<bt_app::AppPaths>,
        default_config: Config,
        own_request: bt_platform::SendRequest,
    ) -> Self {
        Self::new_with_share_block(backend, data_dir, app_paths, default_config, own_request, None)
    }

    /// 运行期构造：模拟后端或回退后端使用空剪贴板并阻止共享服务。
    pub(crate) fn new_with_share_block(
        backend: SharedBackend,
        data_dir: Option<PathBuf>,
        app_paths: Option<bt_app::AppPaths>,
        default_config: Config,
        own_request: bt_platform::SendRequest,
        share_block_reason: Option<String>,
    ) -> Self {
        let block_reason =
            share_block_reason.or_else(|| bt_app::mock_requested().then(|| share::MOCK_BLOCKED_MESSAGE.to_string()));
        if let Some(reason) = block_reason {
            return Self::build(
                backend,
                data_dir,
                app_paths,
                default_config,
                own_request,
                crate::clipboard::inert_clipboard(),
                share::blocked_share_starter(reason),
            );
        }
        // Linux 平台在缺少 X11 DISPLAY 时会在 warmup 返回 Unsupported，必须透传到共享页面而不是吞掉。
        Self::new_after_warmup(
            backend,
            data_dir,
            app_paths,
            default_config,
            own_request,
            bt_platform::clipboard::warmup(),
        )
    }

    fn new_after_warmup(
        backend: SharedBackend,
        data_dir: Option<PathBuf>,
        app_paths: Option<bt_app::AppPaths>,
        default_config: Config,
        own_request: bt_platform::SendRequest,
        warmup: Result<(), BtError>,
    ) -> Self {
        match warmup {
            Ok(()) => Self::new_with_clipboard(
                backend,
                data_dir,
                app_paths,
                default_config,
                own_request,
                crate::clipboard::system_clipboard(),
            ),
            Err(error) if error.kind() == BtErrorKind::Unsupported => {
                let message = error.message().to_string();
                let mut state = Self::build(
                    backend,
                    data_dir,
                    app_paths,
                    default_config,
                    own_request,
                    crate::clipboard::system_clipboard(),
                    share::blocked_share_starter(message.clone()),
                );
                if !state.share.saved.enabled {
                    state.share.error = Some(message.clone());
                    state.share.log.push(share::ShareLogLevel::Error, message);
                }
                state
            }
            Err(error) => {
                let message = format!("剪贴板预热失败：{}", error.message());
                let mut state = Self::build(
                    backend,
                    data_dir,
                    app_paths,
                    default_config,
                    own_request,
                    crate::clipboard::system_clipboard(),
                    Self::default_share_starter(),
                );
                state.share.log.push(share::ShareLogLevel::Error, message.clone());
                if state.share.error.is_none() {
                    state.share.error = Some(message);
                }
                state
            }
        }
    }

    pub fn new_with_clipboard(
        backend: SharedBackend,
        data_dir: Option<PathBuf>,
        app_paths: Option<bt_app::AppPaths>,
        default_config: Config,
        own_request: bt_platform::SendRequest,
        clipboard: Arc<dyn ShareClipboard>,
    ) -> Self {
        Self::build(
            backend,
            data_dir,
            app_paths,
            default_config,
            own_request,
            clipboard,
            Self::default_share_starter(),
        )
    }

    /// 无硬件依赖构造：自检使用空剪贴板与拒绝启动的共享会话。
    pub(crate) fn new_sandboxed(
        backend: SharedBackend,
        data_dir: Option<PathBuf>,
        app_paths: Option<bt_app::AppPaths>,
        default_config: Config,
        own_request: bt_platform::SendRequest,
    ) -> Self {
        Self::build(
            backend,
            data_dir,
            app_paths,
            default_config,
            own_request,
            crate::clipboard::inert_clipboard(),
            share::sandbox_share_starter(),
        )
    }

    fn build(
        backend: SharedBackend,
        data_dir: Option<PathBuf>,
        app_paths: Option<bt_app::AppPaths>,
        default_config: Config,
        own_request: bt_platform::SendRequest,
        clipboard: Arc<dyn ShareClipboard>,
        share_starter: ShareStarter,
    ) -> Self {
        let events = backend.subscribe();
        let config = backend.config();
        let devices = backend.devices();
        let jobs = backend.jobs();
        let session = backend.receive_session();
        let (task_tx, task_rx) = crossbeam_channel::unbounded();
        let logs = data_dir
            .as_ref()
            .map(|dir| LogStore::open(&dir.join("logs")))
            .unwrap_or_default();
        let mut state = Self {
            backend,
            events,
            task_tx,
            task_rx,
            default_config: default_config.clone(),
            page: Page::Devices,
            config: config.clone(),
            devices,
            jobs,
            records: Vec::new(),
            records_truncated: false,
            stats: Stats::default(),
            logs,
            status: "就绪".to_string(),
            notice: None,
            scanning: false,
            scan_duration_s: 15,
            scan_paired_only: false,
            pairing: None,
            pairing_target: None,
            pairing_operation: None,
            pin_input: String::new(),
            alias_edit: None,
            send: SendPage::default(),
            receive: ReceivePage {
                listening: session.listening,
                ..ReceivePage::default()
            },
            share: SharePage::load(app_paths.as_ref()),
            filter: RecordsFilterState::default(),
            settings: SettingsPage {
                draft: config.clone(),
                receive_dir_text: config.receive_dir.display().to_string(),
                auth_input: String::new(),
                auth_set: false,
                migration_root: String::new(),
                migration_dry_run: true,
                migration_report: None,
                selftest_report: None,
                shell_installed: bt_platform::platform_shell().is_installed(),
                shell_label: bt_platform::platform_shell().label().to_string(),
                autostart_enabled: bt_platform::platform_autostart().is_enabled(),
                busy: false,
            },
            log_min_level: LogLevel::Info,
            log_follow: true,
            queue_clear_confirm: false,
            events_seen: 0,
            data_dir,
            app_paths,
            font: FontReport::default(),
            backend_error: None,
            tray_active: false,
            tray_note: None,
            pending_external: Vec::new(),
            external_deadline: None,
            temp_files: Vec::new(),
            zip_payloads: HashMap::new(),
            last_job_states: HashMap::new(),
            focus_requested: false,
            inbox_draining: false,
            allow_exit: false,
            clipboard,
            share_starter,
        };
        for job in &state.jobs {
            state.last_job_states.insert(job.id, job.state);
        }
        state.reload_records();
        state.logs.info("界面已启动");
        if !own_request.is_empty() {
            state.pending_external.push(own_request);
        }
        state.start_saved_share();
        state
    }

    pub fn backend(&self) -> &SharedBackend {
        &self.backend
    }

    pub fn set_backend_error(&mut self, message: String) {
        self.backend_error = Some(message.clone());
        self.logs.error(message.clone());
        self.notice = Some(Notice::new(NoticeKind::Error, message));
    }

    pub fn set_font_report(&mut self, report: FontReport) {
        if report.found() {
            self.logs.info(report.detail.clone());
        } else {
            self.logs.warn(report.detail.clone());
        }
        self.font = report;
    }

    pub fn set_tray(&mut self, active: bool, note: Option<String>) {
        self.tray_active = active;
        self.tray_note = note.clone();
        match note {
            Some(note) => {
                self.logs.warn(note.clone());
                self.notice = Some(Notice::new(NoticeKind::Warn, note));
            }
            None if active => self.logs.info("系统托盘已启动"),
            None => self.logs.warn("系统托盘不可用，关闭窗口将直接退出"),
        }
    }

    /// 把当前界面状态汇总为底部状态栏的 10 个指示灯。
    pub fn status_snapshot(&self) -> StatusSnapshot {
        let (backend_tone, backend_tooltip) = match self.backend_error.as_deref().filter(|error| !error.is_empty()) {
            Some(error) => (StatusTone::Danger, format!("后端降级：{error}")),
            None => (StatusTone::Success, "后端运行正常".to_string()),
        };
        let (assistant_tone, assistant_tooltip) = match self.send.selected_device {
            Some(id) => match self.devices.iter().find(|device| device.id == id) {
                Some(device) => match device.assistant_state {
                    bt_core::AssistantState::Available => {
                        (StatusTone::Success, format!("{} 的助手通道可用", device.label()))
                    }
                    bt_core::AssistantState::Unavailable => {
                        (StatusTone::Danger, format!("{} 未安装或未启用助手通道", device.label()))
                    }
                    _ => (
                        StatusTone::Neutral,
                        format!("{} 的助手通道状态未知或正在探测", device.label()),
                    ),
                },
                None => (StatusTone::Neutral, "目标设备已不在设备列表中，请重新选择".to_string()),
            },
            None => (
                StatusTone::Neutral,
                "未选择发送目标设备，选择后显示助手通道状态".to_string(),
            ),
        };
        let (receive_tone, receive_tooltip) = if self.receive.standalone_running {
            (
                StatusTone::Danger,
                "检测到独立的 btrecv 接收进程；请先关闭它，再在接收页启动监听".to_string(),
            )
        } else if let Some(error) = self.receive.last_error.as_deref().filter(|error| !error.is_empty()) {
            (
                StatusTone::Danger,
                format!("最近一次接收失败：{error}；重新启动接收或成功接收一次后恢复"),
            )
        } else if self.receive.listening {
            (StatusTone::Success, "接收服务正在监听".to_string())
        } else {
            (StatusTone::Neutral, "接收服务未启动，可在接收页开启监听".to_string())
        };
        let (scan_tone, scan_tooltip) = if self.scanning {
            (StatusTone::Success, "正在扫描附近的蓝牙设备".to_string())
        } else {
            (StatusTone::Neutral, "当前没有进行设备扫描".to_string())
        };
        let running = self
            .jobs
            .iter()
            .any(|job| job.state.is_running() || job.state == JobState::Queued);
        let failed = self.jobs.iter().filter(|job| job.state == JobState::Failed).count();
        let paused = self.jobs.iter().filter(|job| job.state == JobState::Paused).count();
        let (queue_tone, queue_tooltip) = if failed > 0 {
            (StatusTone::Danger, format!("{failed} 个任务失败，可在队列页重试或移除"))
        } else if running {
            (StatusTone::Success, "队列有运行中或排队中的任务".to_string())
        } else if paused > 0 {
            (
                StatusTone::Neutral,
                format!("{paused} 个任务已暂停，不占用运行中名额；可在队列页继续或取消"),
            )
        } else {
            (StatusTone::Neutral, "队列没有运行中或排队中的任务".to_string())
        };
        let pending_count = self.send.items.len();
        let (pending_tone, pending_tooltip) = if !self.send.warnings.is_empty() {
            (
                StatusTone::Danger,
                format!("待发送列表有 {} 条警告，处理后再发送", self.send.warnings.len()),
            )
        } else if self.send.busy {
            (StatusTone::Success, "正在打包待发送内容".to_string())
        } else if pending_count == 0 {
            (StatusTone::Neutral, "待发送列表为空，可拖入文件或选择内容".to_string())
        } else {
            (
                StatusTone::Neutral,
                format!("待发送列表有 {pending_count} 项，尚未发送"),
            )
        };
        let (notify_tone, notify_tooltip) = if self.config.notify_enabled {
            (StatusTone::Success, "传输完成与失败时发送系统通知".to_string())
        } else {
            (StatusTone::Neutral, "系统通知已关闭，可在设置页开启".to_string())
        };
        let (tray_tone, tray_tooltip) = if self.tray_active {
            (
                StatusTone::Success,
                "系统托盘可用，关闭窗口可按设置最小化到托盘".to_string(),
            )
        } else {
            let reason = self
                .tray_note
                .clone()
                .filter(|note| !note.is_empty())
                .unwrap_or_else(|| "系统托盘不可用，关闭窗口将直接退出".to_string());
            (StatusTone::Danger, reason)
        };
        let (logs_tone, logs_tooltip) = match self.logs.write_error.as_deref().filter(|error| !error.is_empty()) {
            Some(error) => (StatusTone::Danger, format!("日志写入失败：{error}")),
            None => (StatusTone::Success, "日志正在写入磁盘".to_string()),
        };
        let (recent_tone, recent_tooltip) = match self.notice.as_ref() {
            Some(notice) => {
                let tone = match notice.kind {
                    NoticeKind::Info => StatusTone::Success,
                    NoticeKind::Warn | NoticeKind::Error => StatusTone::Danger,
                };
                (tone, notice.text.clone())
            }
            None => (
                StatusTone::Neutral,
                format!("最近没有操作消息；当前状态：{}", self.status),
            ),
        };
        StatusSnapshot {
            backend: StatusIndicator::new(backend_tone, "后端", backend_tooltip),
            assistant: StatusIndicator::new(assistant_tone, "助手", assistant_tooltip),
            receive: StatusIndicator::new(receive_tone, "接收", receive_tooltip),
            scan: StatusIndicator::new(scan_tone, "扫描", scan_tooltip),
            queue: StatusIndicator::new(queue_tone, "队列", queue_tooltip),
            pending: StatusIndicator::new(pending_tone, "待发送", pending_tooltip),
            notify: StatusIndicator::new(notify_tone, "通知", notify_tooltip),
            tray: StatusIndicator::new(tray_tone, "托盘", tray_tooltip),
            logs: StatusIndicator::new(logs_tone, "日志", logs_tooltip),
            recent: StatusIndicator::new(recent_tone, "最近操作", recent_tooltip),
        }
    }

    pub fn info(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.status = message.clone();
        self.logs.info(message);
    }

    pub fn warn(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.logs.warn(message.clone());
        self.notice = Some(Notice::new(NoticeKind::Warn, message));
    }

    pub fn fail(&mut self, error: BtError) {
        let text = format!("{}（{}）", error.message(), error.kind());
        self.logs.error(text.clone());
        self.notice = Some(Notice::new(NoticeKind::Error, text));
    }

    pub fn succeed(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.logs.info(message.clone());
        self.notice = Some(Notice::new(NoticeKind::Info, message));
    }

    pub fn spawn_task<F>(&self, work: F)
    where
        F: FnOnce() -> Task + Send + 'static,
    {
        let sender = self.task_tx.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("bt-gui-task".to_string())
            .spawn(move || {
                let task = work();
                let _ = sender.send(task);
            })
        {
            let _ = error;
        }
    }

    /// 每帧调用：处理后端事件、后台任务、外部载荷去抖与接收进程探测。
    pub fn poll(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            self.apply_event(event);
        }
        let tasks = self.task_rx.clone();
        while let Ok(task) = tasks.try_recv() {
            task(self);
        }
        self.poll_share();
        self.poll_external_debounce();
        self.poll_receive_probe();
        if self.filter.dirty {
            self.filter.dirty = false;
            self.reload_records();
        }
        self.expire_notice(Instant::now());
    }

    /// 按档位过期最近消息；错误消息保留到被新消息取代或手动关闭。
    pub(crate) fn expire_notice(&mut self, now: Instant) {
        let Some(notice) = self.notice.as_ref() else {
            return;
        };
        if notice_expired(notice.kind, now.saturating_duration_since(notice.at)) {
            self.notice = None;
        }
    }

    fn apply_event(&mut self, event: Event) {
        self.events_seen += 1;
        match event {
            Event::Log { level, message, at } => self.logs.push(level, message, Some(at)),
            Event::ScanStarted => {
                self.scanning = true;
                self.status = "正在扫描设备".to_string();
            }
            Event::ScanFinished { count } => {
                self.scanning = false;
                self.status = format!("扫描结束，发现 {count} 台设备");
            }
            Event::DeviceList(devices) => self.devices = devices,
            Event::DeviceUpdated(device) => match self.devices.iter_mut().find(|entry| entry.id == device.id) {
                Some(existing) => *existing = device,
                None => self.devices.push(device),
            },
            Event::PairPrompt {
                request,
                device,
                kind,
                operation,
            } => {
                if request.device != device.id {
                    let _ = self.backend.answer_prompt(request.id, false);
                    self.warn("收到绑定不一致的配对请求，已拒绝");
                    return;
                }
                let active = self.pairing_target.is_some() || self.pairing_operation.is_some();
                if active && operation.is_none() {
                    let _ = self.backend.answer_prompt(request.id, false);
                    self.warn("主动配对期间拒绝同设备被动配对请求");
                    return;
                }
                if let Some(current_operation) = self.pairing_operation {
                    if operation != Some(current_operation) {
                        let _ = self.backend.answer_prompt(request.id, false);
                        self.warn("收到旧配对操作的请求，已拒绝");
                        return;
                    }
                }
                if let Some(target) = self.pairing_target {
                    if request.device != target || device.id != target {
                        let _ = self.backend.answer_prompt(request.id, false);
                        self.warn("收到非目标设备的配对请求，已拒绝");
                        return;
                    }
                }
                if let Some(current) = &self.pairing {
                    if current.request.id == request.id {
                        if current.request.device == request.device
                            && current.operation == operation
                            && current.target == self.pairing_target
                        {
                            return;
                        }
                        let _ = self.backend.answer_prompt(request.id, false);
                        self.warn("收到绑定不一致的重复配对请求，已拒绝");
                        return;
                    }
                    let _ = self.backend.answer_prompt(request.id, false);
                    self.warn("同时收到另一配对请求，已拒绝新请求并保留原请求");
                    return;
                }
                if let Some(operation) = operation {
                    self.pairing_operation = Some(operation);
                }
                self.pin_input.clear();
                self.pairing = Some(PairingState {
                    request,
                    device,
                    kind,
                    operation: self.pairing_operation,
                    target: self.pairing_target,
                });
                self.focus_requested = true;
                self.status = "等待配对确认".to_string();
            }
            Event::PairPromptClosed { request } => {
                let Some((request_id, operation, target)) = self
                    .pairing
                    .as_ref()
                    .map(|current| (current.request.id, current.operation, current.target))
                else {
                    self.pin_input.clear();
                    return;
                };
                if request_id != request {
                    return;
                }
                self.pairing = None;
                self.pin_input.clear();
                if operation == self.pairing_operation && target == self.pairing_target {
                    self.pairing_target = None;
                    self.pairing_operation = None;
                }
                self.warn("配对请求已取消或超时，请重新发起配对");
            }
            Event::PairResult {
                operation,
                device_id,
                ok,
                error,
            } => {
                if self.pairing_operation != Some(operation) {
                    return;
                }
                if self.pairing_target.is_some_and(|target| target != device_id) {
                    return;
                }
                let prompt_matches = self.pairing.as_ref().is_some_and(|pairing| {
                    pairing.request.device == device_id
                        && pairing.device.id == device_id
                        && pairing.operation == Some(operation)
                        && pairing.target == Some(device_id)
                });
                self.pairing_target = None;
                self.pairing_operation = None;
                if prompt_matches {
                    self.pairing = None;
                    self.pin_input.clear();
                }
                match (ok, error) {
                    (true, _) => self.succeed(format!("设备 {device_id} 配对成功")),
                    (false, Some(_)) => self.warn(format!("设备 {device_id} 配对失败，请确认两端提示后重试")),
                    (false, None) => self.warn(format!("设备 {device_id} 配对失败")),
                }
            }
            Event::AssistantStateChanged { device_id, state } => {
                if let Some(device) = self.devices.iter_mut().find(|entry| entry.id == device_id) {
                    device.assistant_state = state;
                }
            }
            Event::JobAdded { job } => {
                self.last_job_states.insert(job.id, job.state);
                match self.jobs.iter_mut().find(|entry| entry.id == job.id) {
                    Some(existing) => *existing = job,
                    None => self.jobs.push(job),
                }
            }
            Event::JobProgress {
                job_id,
                bytes,
                total,
                bps,
                eta_seconds,
            } => {
                if let Some(job) = self.jobs.iter_mut().find(|entry| entry.id == job_id) {
                    job.bytes_sent = bytes;
                    job.total_bytes = total;
                    job.bps = bps;
                    job.eta_seconds = eta_seconds;
                }
            }
            Event::JobStateChanged { job } => {
                let new_state = job.state;
                let job_id = job.id;
                let previous = self.last_job_states.insert(job.id, new_state);
                let terminal = new_state.is_terminal();
                let name = job.item.display_name.clone();
                let device = job.device_name.clone();
                let error = job.error.clone();
                match self.jobs.iter_mut().find(|entry| entry.id == job.id) {
                    Some(existing) => *existing = job,
                    None => self.jobs.push(job),
                }
                if terminal && previous != Some(new_state) {
                    self.settle_zip_payload(job_id);
                    self.notify_job(new_state, &name, &device, error.as_deref());
                }
                self.reload_records();
            }
            Event::QueueIdle => {
                if !self.jobs.is_empty() && self.jobs.iter().all(|job| job.state.is_terminal()) {
                    self.status = "队列空闲".to_string();
                }
            }
            Event::ReceiveListeningChanged { listening } => {
                self.receive.listening = listening;
                if listening {
                    self.receive.probe_due = None;
                }
            }
            Event::ReceiveProgress { bytes, total, name } => {
                self.receive.active_name = Some(name);
                self.receive.active_bytes = bytes;
                self.receive.active_total = total;
            }
            Event::ReceiveAsk { id, name, size } => {
                self.receive.pending_ask = Some(ReceiveAsk {
                    id,
                    name: name.clone(),
                    size,
                    device: None,
                });
                self.focus_requested = true;
                self.status = format!("收到接收请求：{name}");
            }
            Event::ReceiveDone { ok, path, error } => {
                let outcome = ReceiveOutcome::classify(ok, error.as_deref());
                let name = self
                    .receive
                    .active_name
                    .take()
                    .or_else(|| {
                        path.as_ref()
                            .and_then(|path| path.file_name().map(|name| name.to_string_lossy().into_owned()))
                    })
                    .unwrap_or_else(|| "接收文件".to_string());
                let size = self.receive.active_bytes;
                self.receive.active_bytes = 0;
                self.receive.active_total = None;
                self.receive.completed.push(ReceivedEntry {
                    name: name.clone(),
                    path: path.clone(),
                    size,
                    outcome,
                    error: error.clone(),
                    at: now_rfc3339(),
                });
                match outcome {
                    ReceiveOutcome::Completed => {
                        self.receive.last_error = None;
                        self.succeed(format!("接收完成：{name}"));
                    }
                    ReceiveOutcome::Rejected => self.info(format!("已拒绝接收：{name}")),
                    ReceiveOutcome::Canceled => self.info(format!("接收已取消：{name}")),
                    ReceiveOutcome::Failed => {
                        let reason = error.clone().unwrap_or_else(|| "未知原因".to_string());
                        self.receive.last_error = Some(format!("{name}：{reason}"));
                        self.warn(format!("接收失败：{name}（{reason}）"));
                    }
                }
                self.notify_receive(outcome, &name, error.as_deref());
                self.reload_records();
            }
            Event::ConfigChanged { config } => {
                let was_pristine = self.settings.draft == self.config;
                self.config = config.clone();
                if was_pristine {
                    self.settings.draft = config.clone();
                    self.settings.receive_dir_text = config.receive_dir.display().to_string();
                }
            }
            Event::RecordsChanged => {
                self.reload_records();
                self.refresh_stats();
            }
        }
    }

    /// 由 journal 终态决定 GUI 自产 zip 的去留：paused 保留，完成或取消清理。
    fn settle_zip_payload(&mut self, job: JobId) {
        let Some(path) = self.zip_payloads.remove(&job) else {
            return;
        };
        let Some(paths) = self.app_paths.as_ref() else {
            return;
        };
        bt_app::settle_owned_payload(paths, &path);
    }

    fn notify_receive(&mut self, outcome: ReceiveOutcome, name: &str, error: Option<&str>) {
        if !self.config.notify_enabled {
            return;
        }
        let notification = match outcome {
            ReceiveOutcome::Completed => bt_platform::Notification::new("接收完成", name),
            ReceiveOutcome::Rejected => bt_platform::Notification::new("接收已拒绝", name),
            ReceiveOutcome::Canceled => bt_platform::Notification::new("接收已取消", name),
            ReceiveOutcome::Failed => {
                bt_platform::Notification::new("接收失败", format!("{name}：{}", error.unwrap_or("未知原因"))).urgent()
            }
        };
        let notifier = bt_platform::platform_notifier();
        self.spawn_task(move || {
            let result = notifier.notify(&notification);
            Box::new(move |state: &mut UiState| {
                if let Err(error) = result {
                    state.logs.warn(error.message().to_string());
                }
            })
        });
    }

    fn notify_job(&mut self, state: JobState, name: &str, device: &str, error: Option<&str>) {
        if !self.config.notify_enabled {
            match state {
                JobState::Completed => self.logs.info(format!("发送完成：{name} → {device}")),
                JobState::Failed => self
                    .logs
                    .warn(format!("发送失败：{name}：{}", error.unwrap_or("未知原因"))),
                _ => {}
            }
            return;
        }
        let notification = match state {
            JobState::Completed => bt_platform::Notification::new("发送完成", format!("{name} → {device}")),
            JobState::Failed => {
                bt_platform::Notification::new("发送失败", format!("{name}：{}", error.unwrap_or("未知原因"))).urgent()
            }
            _ => return,
        };
        let notifier = bt_platform::platform_notifier();
        self.spawn_task(move || {
            let result = notifier.notify(&notification);
            Box::new(move |state: &mut UiState| {
                if let Err(error) = result {
                    state.logs.warn(error.message().to_string());
                }
            })
        });
    }

    fn poll_receive_probe(&mut self) {
        if self.page != Page::Receive {
            return;
        }
        if self.receive.probe_running {
            return;
        }
        let due = self.receive.probe_due.unwrap_or_else(Instant::now);
        if Instant::now() < due {
            return;
        }
        self.receive.probe_running = true;
        self.receive.probe_due = Some(Instant::now() + RECEIVE_PROBE_INTERVAL);
        self.spawn_task(|| {
            let running = bt_platform::process::standalone_receiver_running();
            Box::new(move |state: &mut UiState| {
                state.receive.standalone_running = running;
                if running {
                    state.receive.last_error =
                        Some("检测到独立的 btrecv 接收进程正在运行，界面接收无法启动".to_string());
                }
                state.receive.probe_running = false;
            })
        });
    }

    fn poll_external_debounce(&mut self) {
        let Some(deadline) = self.external_deadline else {
            return;
        };
        if Instant::now() < deadline || self.inbox_draining {
            return;
        }
        self.external_deadline = None;
        let requests = std::mem::take(&mut self.pending_external);
        let Some(root) = self.data_dir.as_ref().map(|dir| dir.join("inbox")) else {
            self.apply_external_requests(requests);
            return;
        };
        self.inbox_draining = true;
        let inbox = bt_platform::ExternalInbox::new(root);
        self.spawn_task(move || {
            let result = inbox.drain();
            Box::new(move |state: &mut UiState| {
                state.inbox_draining = false;
                let mut requests = requests;
                match result {
                    Ok(drain) => requests.push(bt_platform::SendRequest::from_inbox(drain.items, drain.warnings)),
                    Err(error) => state.logs.warn(format!("读取外部收件箱失败：{}", error.message())),
                }
                state.apply_external_requests(requests);
            })
        });
    }

    /// 收到二次启动或外部投递：重置 400ms 去抖计时器，窗口由调用方负责置前。
    pub fn schedule_external(&mut self, request: bt_platform::SendRequest) {
        if !request.items.is_empty() || !request.warnings.is_empty() {
            self.pending_external.push(request);
        }
        self.external_deadline = Some(Instant::now() + EXTERNAL_DEBOUNCE);
    }

    fn drain_inbox(&mut self) {
        let Some(root) = self.data_dir.as_ref().map(|dir| dir.join("inbox")) else {
            return;
        };
        let inbox = bt_platform::ExternalInbox::new(root);
        match inbox.drain() {
            Ok(drain) => {
                let has_warnings = !drain.warnings.is_empty();
                let items = drain.items;
                let warnings = drain.warnings;
                if !items.is_empty() || has_warnings {
                    self.pending_external
                        .push(bt_platform::SendRequest::from_inbox(items, warnings));
                }
            }
            Err(error) => self.logs.warn(format!("读取外部收件箱失败：{}", error.message())),
        }
    }

    /// 启动时排空收件箱，不做去抖。
    pub fn drain_inbox_now(&mut self) {
        self.drain_inbox();
        let requests = std::mem::take(&mut self.pending_external);
        self.apply_external_requests(requests);
    }

    fn apply_external_requests(&mut self, requests: Vec<bt_platform::SendRequest>) {
        let request = bt_platform::SendRequest::merge(requests);
        for warning in request.warnings {
            self.warn(warning);
        }
        if request.items.is_empty() {
            return;
        }
        let count = request.items.len();
        self.send.items.extend(request.items.into_iter().map(|item| {
            let source = match item.kind {
                bt_platform::SendKind::File => SendSource::File(item.path),
                bt_platform::SendKind::Folder => SendSource::Folder(item.path),
                bt_platform::SendKind::Text => SendSource::Text(item.text.unwrap_or_default()),
            };
            let mut send = SendItem::from_source(source);
            send.total_bytes = None;
            send
        }));
        self.page = Page::Send;
        self.succeed(format!("已加入 {count} 项待发送内容，请选择设备后发送"));
    }

    pub fn reload_records(&mut self) {
        let query = self.record_query(false);
        match self.backend.records(query) {
            Ok(records) => {
                self.records_truncated = records.len() >= RECORD_DISPLAY_LIMIT as usize;
                self.records = records;
            }
            Err(error) => self.fail(error),
        }
        self.refresh_stats();
    }

    fn refresh_stats(&mut self) {
        match self.backend.stats() {
            Ok(stats) => self.stats = stats,
            Err(error) => self.logs.warn(format!("读取统计失败：{}", error.message())),
        }
    }

    fn record_query(&self, all: bool) -> RecordQuery {
        RecordQuery {
            direction: self.filter.direction,
            channel: self.filter.channel,
            kind: self.filter.kind,
            status: self.filter.status,
            device_id: self.filter.device,
            search: {
                let search = self.filter.search.trim();
                if search.is_empty() {
                    None
                } else {
                    Some(search.to_string())
                }
            },
            from: None,
            to: None,
            limit: if all { None } else { Some(RECORD_DISPLAY_LIMIT) },
            offset: None,
        }
    }

    pub fn page(&mut self, page: Page) {
        self.page = page;
        if page == Page::Receive && self.receive.probe_due.is_none() {
            self.receive.probe_due = Some(Instant::now());
        }
    }
}

mod actions;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bt_api::{Backend, Device, JobId, JobSnapshot, MockBackend, SendItem};

    use super::*;

    fn state() -> UiState {
        let backend = Arc::new(MockBackend::default());
        let config = backend.config();
        UiState::new(backend, None, None, config, bt_platform::SendRequest::default())
    }

    fn device(id: &str, assistant: bt_core::AssistantState) -> Device {
        let mut device = Device::new(DeviceId::parse(id).unwrap(), "测试设备");
        device.assistant_state = assistant;
        device
    }

    fn job(id: u64, state: JobState) -> JobSnapshot {
        JobSnapshot {
            id: JobId(id),
            device_id: DeviceId::parse("AA:BB:CC:00:00:09").unwrap(),
            device_name: "测试设备".to_string(),
            item: SendItem::from_source(SendSource::Text("内容".to_string())),
            channel: Channel::Opp,
            state,
            bytes_sent: 0,
            total_bytes: 0,
            bps: 0,
            eta_seconds: None,
            attempts: 1,
            error: None,
            resumable: false,
            created_at: "2026-12-14T00:00:00Z".to_string(),
            updated_at: "2026-12-14T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn active_pair_target_rejects_wrong_device_prompt_before_target_arrives() {
        let first = DeviceId::parse("AA:BB:CC:00:00:01").unwrap();
        let second = DeviceId::parse("AA:BB:CC:00:00:02").unwrap();
        let backend = Arc::new(MockBackend::new(vec![
            Device::new(first, "目标设备"),
            Device::new(second, "错设备"),
        ]));
        let config = backend.config();
        let mut state = UiState::new(backend.clone(), None, None, config, bt_platform::SendRequest::default());
        backend.set_pair_prompt(bt_api::PinPromptKind::Pin);
        state.pair(&first);
        let operation = state.pairing_operation.expect("主动配对操作标识");
        assert_eq!(state.pairing_target, Some(first));
        let wrong_prompt = Event::PairPrompt {
            request: bt_api::PinRequest {
                id: bt_api::PinRequestId(99),
                device: second,
                kind: bt_api::PinPromptKind::Pin,
            },
            device: Device::new(second, "错设备"),
            kind: bt_api::PinPromptKind::Pin,
            operation: None,
        };
        state.apply_event(wrong_prompt);
        assert!(state.pairing.is_none(), "错设备首个请求不得弹出配对框");
        assert_eq!(state.pairing_target, Some(first), "仍应等待目标设备请求");
        assert_eq!(state.pairing_operation, Some(operation));

        state.poll();
        let pairing = state.pairing.clone().expect("目标设备请求应弹出");
        assert_eq!(pairing.device.id, first);
        assert_eq!(state.pairing_operation, Some(operation));
        state.answer_pairing(false);
        state.poll();
        assert!(state.pairing.is_none());
        assert_eq!(state.pairing_target, None, "拒绝/取消后应清理目标");

        backend.set_pair_prompt(bt_api::PinPromptKind::Confirm);
        state.pair(&first);
        state.poll();
        assert_eq!(state.pairing_target, Some(first));
        assert_eq!(state.pairing.as_ref().map(|pairing| pairing.device.id), Some(first));
        let request_id = state.pairing.as_ref().unwrap().request.id;
        assert!(backend.answer_prompt(request_id, false).is_ok());
        state.poll();
        assert!(state.pairing.is_none());
        assert_eq!(state.pairing_target, None, "PairResult 完成后应清理目标");
    }

    #[test]
    fn passive_same_device_and_old_operation_prompts_do_not_override_active_pairing() {
        let first = DeviceId::parse("AA:BB:CC:00:00:01").unwrap();
        let backend = Arc::new(MockBackend::new(vec![Device::new(first, "设备一")]));
        let config = backend.config();
        let mut state = UiState::new(backend.clone(), None, None, config, bt_platform::SendRequest::default());
        backend.set_pair_prompt(bt_api::PinPromptKind::Confirm);
        state.pair(&first);
        state.poll();
        let active_request = state.pairing.as_ref().expect("主动提示应弹出").request.id;
        let operation = state.pairing_operation.expect("主动操作标识");
        assert_eq!(state.pairing_target, Some(first));

        for (request_id, prompt_operation) in [(99, None), (100, Some(bt_api::PairOperationId(999)))] {
            state.apply_event(Event::PairPrompt {
                request: bt_api::PinRequest {
                    id: bt_api::PinRequestId(request_id),
                    device: first,
                    kind: bt_api::PinPromptKind::Confirm,
                },
                device: Device::new(first, "设备一"),
                kind: bt_api::PinPromptKind::Confirm,
                operation: prompt_operation,
            });
            assert_eq!(
                state.pairing.as_ref().map(|pairing| pairing.request.id),
                Some(active_request),
                "被动或旧操作提示不得覆盖主动弹窗"
            );
            assert_eq!(state.pairing_target, Some(first), "主动目标不得被破坏");
            assert_eq!(state.pairing_operation, Some(operation));
        }
        state.answer_pairing(false);
        state.poll();
        assert!(state.pairing.is_none());
        assert_eq!(state.pairing_target, None);
        assert!(state.pairing_operation.is_none());
    }

    #[test]
    fn prompt_closed_event_clears_expired_dialog_and_allows_next_pair() {
        let first = DeviceId::parse("AA:BB:CC:00:00:01").unwrap();
        let second = DeviceId::parse("AA:BB:CC:00:00:02").unwrap();
        let backend = Arc::new(MockBackend::new(vec![
            Device::new(first, "设备一"),
            Device::new(second, "设备二"),
        ]));
        let config = backend.config();
        let mut state = UiState::new(backend.clone(), None, None, config, bt_platform::SendRequest::default());
        backend.set_pair_prompt(bt_api::PinPromptKind::Confirm);
        state.pair(&first);
        state.poll();
        assert!(state.pairing.is_some());
        assert_eq!(state.pairing_target, Some(first));
        let closed = backend.cancel_pair_prompt().expect("存在悬挂请求");
        state.poll();
        assert!(state.pairing.is_none(), "匹配的取消/超时事件必须自动关闭弹窗");
        assert_eq!(state.pairing_target, None);
        assert!(state.pairing_operation.is_none());
        assert_eq!(closed, bt_api::PinRequestId(1));

        state.pair(&second);
        state.poll();
        assert_eq!(state.pairing.as_ref().map(|pairing| pairing.device.id), Some(second));
        assert_eq!(state.pairing_target, Some(second));
        state.answer_pairing(false);
        state.poll();
        assert!(state.pairing.is_none());
        assert_eq!(state.pairing_target, None);
    }

    #[test]
    fn expired_prompt_answer_clears_state_and_unblocks_later_pair() {
        let first = DeviceId::parse("AA:BB:CC:00:00:01").unwrap();
        let second = DeviceId::parse("AA:BB:CC:00:00:02").unwrap();
        let backend = Arc::new(MockBackend::new(vec![
            Device::new(first, "设备一"),
            Device::new(second, "设备二"),
        ]));
        let config = backend.config();
        let mut state = UiState::new(backend.clone(), None, None, config, bt_platform::SendRequest::default());
        backend.set_pair_prompt(bt_api::PinPromptKind::Confirm);
        state.pair(&first);
        state.poll();
        assert!(state.pairing.is_some());
        backend.cancel_pair_prompt();
        state.answer_pairing(false);
        assert!(state.pairing.is_none(), "应答过期请求返回不存在时必须清理弹窗");
        assert_eq!(state.pairing_target, None);
        assert!(state.pairing_operation.is_none());
        state.poll();
        state.pair(&second);
        state.poll();
        assert_eq!(state.pairing.as_ref().map(|pairing| pairing.device.id), Some(second));
        assert_eq!(state.pairing_target, Some(second));
    }

    #[test]
    fn stale_pair_result_for_old_operation_keeps_new_prompt_and_target() {
        let first = DeviceId::parse("AA:BB:CC:00:00:01").unwrap();
        let backend = Arc::new(MockBackend::new(vec![Device::new(first, "设备一")]));
        let config = backend.config();
        let mut state = UiState::new(backend.clone(), None, None, config, bt_platform::SendRequest::default());
        backend.set_pair_prompt(bt_api::PinPromptKind::Confirm);
        state.pair(&first);
        state.poll();
        let old_operation = state.pairing_operation.expect("首次操作标识");
        let old_request = state.pairing.as_ref().unwrap().request.id;
        backend.cancel_pair_prompt();
        state.poll();
        assert_eq!(old_request, bt_api::PinRequestId(1));
        state.pair(&first);
        state.poll();
        let new_operation = state.pairing_operation.expect("新操作标识");
        assert_ne!(new_operation, old_operation);
        let new_request = state.pairing.as_ref().unwrap().request.id;
        assert_eq!(state.pairing_target, Some(first));

        state.apply_event(Event::PairResult {
            operation: old_operation,
            device_id: first,
            ok: false,
            error: Some("旧操作失败".into()),
        });
        assert_eq!(state.pairing_target, Some(first), "旧结果不得清理新目标");
        assert_eq!(
            state.pairing.as_ref().map(|pairing| pairing.request.id),
            Some(new_request),
            "旧结果不得清理新提示"
        );
        assert_eq!(state.pairing_operation, Some(new_operation));

        state.answer_pairing(false);
        state.poll();
        assert!(state.pairing.is_none());
        assert_eq!(state.pairing_target, None);
        assert!(state.pairing_operation.is_none());
    }

    #[test]
    fn concurrent_pair_prompt_is_rejected_and_keeps_existing_request() {
        let first = DeviceId::parse("AA:BB:CC:00:00:01").unwrap();
        let second = DeviceId::parse("AA:BB:CC:00:00:02").unwrap();
        let backend = Arc::new(MockBackend::new(vec![
            Device::new(first, "设备一"),
            Device::new(second, "设备二"),
        ]));
        let config = backend.config();
        let mut state = UiState::new(backend.clone(), None, None, config, bt_platform::SendRequest::default());
        backend.set_pair_prompt(bt_api::PinPromptKind::Pin);
        backend.pair(&first).unwrap();
        state.poll();
        let first_request = state.pairing.as_ref().expect("首个请求应弹出").request.id;
        let second_event = Event::PairPrompt {
            request: bt_api::PinRequest {
                id: bt_api::PinRequestId(99),
                device: second,
                kind: bt_api::PinPromptKind::Confirm,
            },
            device: Device::new(second, "另一设备"),
            kind: bt_api::PinPromptKind::Confirm,
            operation: None,
        };
        state.apply_event(second_event);
        assert_eq!(
            state.pairing.as_ref().map(|pairing| pairing.request.id),
            Some(first_request),
            "并发请求不得覆盖原悬挂请求"
        );
        state.apply_event(Event::PairResult {
            operation: bt_api::PairOperationId(99),
            device_id: second,
            ok: false,
            error: None,
        });
        assert!(state.pairing.is_some(), "其他设备的配对结果不得清掉当前请求");
        state.answer_pairing(false);
        assert!(backend.has_call("answer_prompt"), "PIN 请求拒绝必须调用 answer_prompt");
        assert!(state.pairing.is_none());
    }

    #[test]
    fn status_snapshot_reports_idle_defaults() {
        let snapshot = state().status_snapshot();
        assert_eq!(snapshot.entries().len(), STATUS_INDICATOR_COUNT);
        let labels: Vec<_> = snapshot
            .entries()
            .iter()
            .map(|(_, indicator)| indicator.label)
            .collect();
        assert_eq!(
            labels,
            [
                "后端",
                "助手",
                "接收",
                "扫描",
                "队列",
                "待发送",
                "通知",
                "托盘",
                "日志",
                "最近操作"
            ]
        );
        assert_eq!(snapshot.backend.tone, StatusTone::Success);
        assert_eq!(snapshot.assistant.tone, StatusTone::Neutral);
        assert_eq!(snapshot.receive.tone, StatusTone::Neutral);
        assert_eq!(snapshot.scan.tone, StatusTone::Neutral);
        assert_eq!(snapshot.queue.tone, StatusTone::Neutral);
        assert_eq!(snapshot.pending.tone, StatusTone::Neutral);
        assert_eq!(snapshot.notify.tone, StatusTone::Success);
        assert_eq!(snapshot.tray.tone, StatusTone::Danger);
        assert_eq!(snapshot.logs.tone, StatusTone::Success);
        assert_eq!(snapshot.recent.tone, StatusTone::Neutral);
        assert!(snapshot.assistant.tooltip.contains("未选择发送目标设备"));
        assert!(snapshot.receive.tooltip.contains("接收服务未启动"));
        assert!(snapshot.scan.tooltip.contains("没有进行设备扫描"));
        assert!(snapshot.pending.tooltip.contains("待发送列表为空"));
    }

    #[test]
    fn status_snapshot_tracks_assistant_states() {
        let mut state = state();
        state
            .devices
            .push(device("AA:BB:CC:00:00:01", bt_core::AssistantState::Available));
        state.send.selected_device = Some(DeviceId::parse("AA:BB:CC:00:00:01").unwrap());
        assert_eq!(state.status_snapshot().assistant.tone, StatusTone::Success);
        assert_eq!(state.status_snapshot().assistant.label, "助手");
        assert!(state.status_snapshot().assistant.tooltip.contains("助手通道可用"));

        state.devices[0].assistant_state = bt_core::AssistantState::Probing;
        assert_eq!(state.status_snapshot().assistant.tone, StatusTone::Neutral);
        assert_eq!(state.status_snapshot().assistant.label, "助手");
        state.devices[0].assistant_state = bt_core::AssistantState::Unknown;
        assert_eq!(state.status_snapshot().assistant.tone, StatusTone::Neutral);
        assert_eq!(state.status_snapshot().assistant.label, "助手");
        state.devices[0].assistant_state = bt_core::AssistantState::Unavailable;
        assert_eq!(state.status_snapshot().assistant.tone, StatusTone::Danger);
        assert_eq!(state.status_snapshot().assistant.label, "助手");
        assert!(state.status_snapshot().assistant.tooltip.contains("未安装或未启用"));
    }

    #[test]
    fn status_snapshot_tracks_receive_and_queue() {
        let mut state = state();
        state.receive.listening = true;
        assert_eq!(state.status_snapshot().receive.tone, StatusTone::Success);
        assert_eq!(state.status_snapshot().receive.label, "接收");
        assert!(state.status_snapshot().receive.tooltip.contains("正在监听"));
        state.receive.standalone_running = true;
        assert_eq!(state.status_snapshot().receive.tone, StatusTone::Danger);
        assert_eq!(state.status_snapshot().receive.label, "接收");
        assert!(state.status_snapshot().receive.tooltip.contains("btrecv"));

        state.jobs.push(job(1, JobState::Sending));
        assert_eq!(state.status_snapshot().queue.tone, StatusTone::Success);
        assert_eq!(state.status_snapshot().queue.label, "队列");
        assert!(state.status_snapshot().queue.tooltip.contains("运行中或排队中"));
        state.jobs[0].state = JobState::Failed;
        assert_eq!(state.status_snapshot().queue.tone, StatusTone::Danger);
        assert_eq!(state.status_snapshot().queue.label, "队列");
        assert!(state.status_snapshot().queue.tooltip.contains("1 个任务失败"));
        state.jobs.clear();
        assert_eq!(state.status_snapshot().queue.tone, StatusTone::Neutral);
        state.jobs.push(job(3, JobState::Paused));
        let paused = state.status_snapshot().queue;
        assert_eq!(paused.tone, StatusTone::Neutral);
        assert_eq!(paused.label, "队列");
        assert!(paused.tooltip.contains("已暂停"), "{}", paused.tooltip);
    }

    #[test]
    fn receive_lamp_turns_red_after_failure_and_recovers_on_success() {
        let mut state = state();
        state.receive.listening = true;
        state.apply_event(Event::ReceiveDone {
            ok: false,
            path: None,
            error: Some("对端中断".to_string()),
        });
        assert!(state.receive.last_error.is_some());
        let snapshot = state.status_snapshot();
        assert_eq!(snapshot.receive.tone, StatusTone::Danger);
        assert_eq!(snapshot.receive.label, "接收");
        assert!(
            snapshot.receive.tooltip.contains("对端中断"),
            "{}",
            snapshot.receive.tooltip
        );

        state.apply_event(Event::ReceiveDone {
            ok: true,
            path: Some(PathBuf::from("/tmp/接收成功.bin")),
            error: None,
        });
        assert!(state.receive.last_error.is_none());
        let snapshot = state.status_snapshot();
        assert_eq!(snapshot.receive.tone, StatusTone::Success);
        assert_eq!(snapshot.receive.label, "接收");
        assert!(snapshot.receive.tooltip.contains("正在监听"));
    }

    #[test]
    fn standalone_receiver_conflict_sets_receive_error() {
        let mut state = state();
        state.receive.standalone_running = true;
        state.start_receive();
        assert!(
            state
                .receive
                .last_error
                .as_deref()
                .unwrap_or_default()
                .contains("btrecv"),
            "{:?}",
            state.receive.last_error
        );
        assert_eq!(state.status_snapshot().receive.tone, StatusTone::Danger);
        assert_eq!(state.status_snapshot().receive.label, "接收");
        assert!(state.status_snapshot().receive.tooltip.contains("btrecv"));
    }

    #[test]
    fn recent_indicator_follows_notice_kind() {
        let mut state = state();
        assert_eq!(state.status_snapshot().recent.tone, StatusTone::Neutral);
        assert_eq!(state.status_snapshot().recent.label, "最近操作");

        state.notice = Some(Notice::new(NoticeKind::Info, "保存成功"));
        let info = state.status_snapshot().recent;
        assert_eq!(info.tone, StatusTone::Success);
        assert_eq!(info.label, "最近操作");
        assert!(info.tooltip.contains("保存成功"), "{}", info.tooltip);

        state.notice = Some(Notice::new(NoticeKind::Warn, "路径无效"));
        assert_eq!(state.status_snapshot().recent.tone, StatusTone::Danger);
        assert_eq!(state.status_snapshot().recent.label, "最近操作");

        state.notice = Some(Notice::new(NoticeKind::Error, "写入失败"));
        assert_eq!(state.status_snapshot().recent.tone, StatusTone::Danger);
        assert_eq!(state.status_snapshot().recent.label, "最近操作");

        state.dismiss_notice();
        assert_eq!(state.status_snapshot().recent.tone, StatusTone::Neutral);
        assert_eq!(state.status_snapshot().recent.label, "最近操作");
    }

    #[test]
    fn transient_messages_do_not_replace_persistent_status() {
        let mut state = state();
        state.info("已加入 3 项待发送内容");

        state.warn("路径无效，已忽略");
        assert_eq!(state.status, "已加入 3 项待发送内容");
        assert_eq!(state.notice.as_ref().map(|notice| notice.kind), Some(NoticeKind::Warn));

        state.succeed("文件已加入队列");
        assert_eq!(state.status, "已加入 3 项待发送内容");
        assert_eq!(state.notice.as_ref().map(|notice| notice.kind), Some(NoticeKind::Info));

        state.fail(BtError::internal("写入失败"));
        assert_eq!(state.status, "已加入 3 项待发送内容");
        assert_eq!(state.notice.as_ref().map(|notice| notice.kind), Some(NoticeKind::Error));
    }

    #[test]
    fn rejected_and_canceled_receives_stay_neutral() {
        let mut state = state();
        state.receive.listening = true;

        state.apply_event(Event::ReceiveDone {
            ok: false,
            path: None,
            error: Some("已拒绝接收".to_string()),
        });
        assert!(state.receive.last_error.is_none(), "主动拒绝不得置为失败");
        assert!(state.notice.is_none(), "主动拒绝使用中性提示");
        assert!(state.status.contains("已拒绝接收"), "{}", state.status);
        assert_eq!(state.status_snapshot().receive.tone, StatusTone::Success);
        assert_eq!(
            state.receive.completed.last().map(|entry| entry.outcome),
            Some(ReceiveOutcome::Rejected)
        );

        state.apply_event(Event::ReceiveDone {
            ok: false,
            path: None,
            error: Some("传输已取消，半成品已保留以便续传".to_string()),
        });
        assert!(state.receive.last_error.is_none(), "主动取消不得置为失败");
        assert!(state.status.contains("接收已取消"), "{}", state.status);
        assert_eq!(
            state.receive.completed.last().map(|entry| entry.outcome),
            Some(ReceiveOutcome::Canceled)
        );
    }

    #[test]
    fn notice_expiry_follows_kind_and_boundaries() {
        assert!(!notice_expired(
            NoticeKind::Info,
            NOTICE_INFO_TTL - Duration::from_millis(1)
        ));
        assert!(notice_expired(NoticeKind::Info, NOTICE_INFO_TTL));
        assert!(!notice_expired(
            NoticeKind::Warn,
            NOTICE_WARN_TTL - Duration::from_millis(1)
        ));
        assert!(notice_expired(NoticeKind::Warn, NOTICE_WARN_TTL));
        assert!(!notice_expired(NoticeKind::Error, Duration::from_secs(24 * 60 * 60)));
    }

    #[test]
    fn expire_notice_clears_short_lived_messages_and_keeps_errors() {
        let mut state = state();
        state.notice = Some(Notice::new(NoticeKind::Info, "提示"));
        let info_at = state.notice.as_ref().expect("信息消息存在").at;
        state.expire_notice(info_at + NOTICE_INFO_TTL - Duration::from_millis(1));
        assert!(state.notice.is_some());
        state.expire_notice(info_at + NOTICE_INFO_TTL);
        assert!(state.notice.is_none());

        state.notice = Some(Notice::new(NoticeKind::Warn, "警告"));
        let warn_at = state.notice.as_ref().expect("警告消息存在").at;
        state.expire_notice(warn_at + NOTICE_WARN_TTL - Duration::from_millis(1));
        assert!(state.notice.is_some());
        state.expire_notice(warn_at + NOTICE_WARN_TTL);
        assert!(state.notice.is_none());

        state.notice = Some(Notice::new(NoticeKind::Error, "错误"));
        let error_at = state.notice.as_ref().expect("错误消息存在").at;
        state.expire_notice(error_at + Duration::from_secs(3600));
        assert!(state.notice.is_some(), "错误消息不得自动过期");
    }

    #[test]
    fn info_status_returns_after_masking_warning_expires() {
        let mut state = state();
        state.warn("旧警告");
        state.info("新状态");
        assert_eq!(state.status, "新状态");
        assert_eq!(state.status_snapshot().recent.tone, StatusTone::Danger);

        let warning_at = state.notice.as_ref().expect("警告消息存在").at;
        state.expire_notice(warning_at + NOTICE_WARN_TTL);

        assert!(state.notice.is_none());
        assert_eq!(state.status, "新状态", "旧警告过期后应恢复显示 status");
        assert_eq!(state.status_snapshot().recent.tone, StatusTone::Neutral);
    }

    #[test]
    fn status_snapshot_tracks_pending_notify_tray_backend_and_logs() {
        let mut state = state();
        state.send.warnings.push("路径不存在，已忽略".to_string());
        assert_eq!(state.status_snapshot().pending.tone, StatusTone::Danger);
        assert_eq!(state.status_snapshot().pending.label, "待发送");
        assert!(state.status_snapshot().pending.tooltip.contains("警告"));
        state.send.warnings.clear();
        state.send.busy = true;
        assert_eq!(state.status_snapshot().pending.tone, StatusTone::Success);
        assert_eq!(state.status_snapshot().pending.label, "待发送");
        assert!(state.status_snapshot().pending.tooltip.contains("正在打包"));
        state.send.busy = false;
        state
            .send
            .items
            .push(SendItem::from_source(SendSource::Text("内容".to_string())));
        assert_eq!(state.status_snapshot().pending.label, "待发送");
        assert!(state.status_snapshot().pending.tooltip.contains("1 项"));

        state.config.notify_enabled = false;
        assert_eq!(state.status_snapshot().notify.tone, StatusTone::Neutral);
        assert_eq!(state.status_snapshot().notify.label, "通知");
        assert!(state.status_snapshot().notify.tooltip.contains("已关闭"));
        state.set_tray(false, Some("托盘宿主不可用".to_string()));
        assert_eq!(state.status_snapshot().tray.tone, StatusTone::Danger);
        assert_eq!(state.status_snapshot().tray.label, "托盘");
        assert!(state.status_snapshot().tray.tooltip.contains("托盘宿主不可用"));
        state.set_tray(true, None);
        assert_eq!(state.status_snapshot().tray.tone, StatusTone::Success);
        assert_eq!(state.status_snapshot().tray.label, "托盘");
        assert!(state.status_snapshot().tray.tooltip.contains("系统托盘可用"));

        state.backend_error = Some("后端初始化失败".to_string());
        assert_eq!(state.status_snapshot().backend.tone, StatusTone::Danger);
        assert_eq!(state.status_snapshot().backend.label, "后端");
        assert!(state.status_snapshot().backend.tooltip.contains("后端初始化失败"));
        state.logs.write_error = Some("磁盘只读".to_string());
        assert_eq!(state.status_snapshot().logs.tone, StatusTone::Danger);
        assert_eq!(state.status_snapshot().logs.label, "日志");
        assert!(state.status_snapshot().logs.tooltip.contains("磁盘只读"));
    }

    #[test]
    fn pairing_prompt_termination_paths_clear_pin_input() {
        let first = DeviceId::parse("AA:BB:CC:00:00:21").unwrap();
        let backend = Arc::new(MockBackend::new(vec![Device::new(first, "目标设备")]));
        let config = backend.config();
        let mut state = UiState::new(backend.clone(), None, None, config, bt_platform::SendRequest::default());

        backend.set_pair_prompt(PinPromptKind::Pin);
        state.pair(&first);
        state.poll();
        assert!(state.pairing.is_some());
        state.pin_input = "123456".to_string();
        backend.cancel_pair_prompt();
        state.poll();
        assert!(state.pairing.is_none(), "PairPromptClosed 必须关闭弹窗");
        assert!(state.pin_input.is_empty(), "PairPromptClosed 必须清空 PIN");
        assert_eq!(state.pairing_target, None);
        assert!(state.pairing_operation.is_none());

        backend.set_pair_prompt(PinPromptKind::Pin);
        state.pair(&first);
        state.poll();
        state.pin_input = "654321".to_string();
        state.answer_pairing(false);
        assert!(state.pairing.is_none(), "拒绝必须关闭弹窗");
        assert!(state.pin_input.is_empty(), "拒绝必须清空 PIN");
        assert_eq!(state.pairing_target, None);
        assert!(state.pairing_operation.is_none());
        state.poll();

        backend.set_pair_prompt(PinPromptKind::Pin);
        state.pair(&first);
        state.poll();
        state.pin_input = "777777".to_string();
        state.answer_pairing(true);
        assert!(state.pairing.is_none(), "接受必须关闭弹窗");
        assert!(state.pin_input.is_empty(), "接受必须清空 PIN");
        state.poll();
        assert_eq!(state.pairing_target, None, "PairResult 必须清理目标");
        assert!(state.pin_input.is_empty());

        backend.set_pair_prompt(PinPromptKind::Pin);
        state.pair(&first);
        state.poll();
        state.pin_input = "888888".to_string();
        backend.cancel_pair_prompt();
        state.answer_pairing(false);
        assert!(state.pairing.is_none(), "NotFound 必须关闭弹窗");
        assert!(state.pin_input.is_empty(), "NotFound 必须清空 PIN");
        assert_eq!(state.pairing_target, None);
        assert!(state.pairing_operation.is_none());
        state.poll();

        backend.set_pair_prompt(PinPromptKind::Pin);
        state.pair(&first);
        state.poll();
        let operation = state.pairing_operation.expect("主动配对操作标识");
        state.pin_input = "999999".to_string();
        state.apply_event(Event::PairResult {
            operation,
            device_id: first,
            ok: true,
            error: None,
        });
        assert!(state.pairing.is_none(), "匹配的 PairResult 必须关闭弹窗");
        assert!(state.pin_input.is_empty(), "PairResult 必须清空 PIN");
        assert_eq!(state.pairing_target, None);
        assert!(state.pairing_operation.is_none());
    }

    #[test]
    fn pairing_prompt_is_bound_to_request_operation_and_target() {
        let first = DeviceId::parse("AA:BB:CC:00:00:22").unwrap();
        let second = DeviceId::parse("AA:BB:CC:00:00:23").unwrap();
        let backend = Arc::new(MockBackend::new(vec![
            Device::new(first, "目标设备"),
            Device::new(second, "其他设备"),
        ]));
        let config = backend.config();
        let mut state = UiState::new(backend.clone(), None, None, config, bt_platform::SendRequest::default());
        backend.set_pair_prompt(PinPromptKind::Pin);
        state.pair(&first);
        state.poll();
        let request_id = state.pairing.as_ref().expect("配对弹窗").request.id;
        let operation = state.pairing_operation.expect("配对操作");
        state.pin_input = "246810".to_string();

        state.apply_event(Event::PairPromptClosed {
            request: bt_api::PinRequestId(request_id.0 + 100),
        });
        assert!(state.pairing.is_some(), "其他请求的关闭事件不得关闭弹窗");
        assert_eq!(state.pin_input, "246810");

        state.apply_event(Event::PairResult {
            operation: bt_api::PairOperationId(operation.0 + 100),
            device_id: first,
            ok: false,
            error: Some("其他操作失败".into()),
        });
        assert!(state.pairing.is_some(), "其他操作的配对结果不得关闭弹窗");
        assert_eq!(state.pin_input, "246810");
        assert_eq!(state.pairing_operation, Some(operation));

        state.apply_event(Event::PairResult {
            operation,
            device_id: second,
            ok: false,
            error: None,
        });
        assert!(state.pairing.is_some(), "其他设备的配对结果不得关闭弹窗");
        assert_eq!(state.pin_input, "246810");
        assert_eq!(state.pairing_target, Some(first));

        state.apply_event(Event::PairPrompt {
            request: PinRequest {
                id: bt_api::PinRequestId(999),
                device: second,
                kind: PinPromptKind::Confirm,
            },
            device: Device::new(first, "目标设备"),
            kind: PinPromptKind::Confirm,
            operation: Some(operation),
        });
        assert_eq!(
            state.pairing.as_ref().map(|pairing| pairing.request.id),
            Some(request_id),
            "请求设备与事件设备不一致的配对请求必须拒绝"
        );
        assert_eq!(state.pin_input, "246810");

        backend.cancel_pair_prompt();
        state.poll();
        assert!(state.pairing.is_none());
        assert!(state.pin_input.is_empty());
    }

    #[test]
    fn pairing_failure_notice_never_embeds_raw_backend_error() {
        let first = DeviceId::parse("AA:BB:CC:00:00:24").unwrap();
        let backend = Arc::new(MockBackend::new(vec![Device::new(first, "目标设备")]));
        let config = backend.config();
        let mut state = UiState::new(backend.clone(), None, None, config, bt_platform::SendRequest::default());
        backend.set_pair_prompt(PinPromptKind::Confirm);
        state.pair(&first);
        state.poll();
        let operation = state.pairing_operation.expect("配对操作");
        state.pin_input = "135790".to_string();
        let raw = "后端原始错误 AA:BB:CC:DD:EE:FF /secret/path password=1234";
        state.apply_event(Event::PairResult {
            operation,
            device_id: first,
            ok: false,
            error: Some(raw.to_string()),
        });
        assert!(state.pairing.is_none());
        assert!(state.pin_input.is_empty());
        let notice = state.notice.as_ref().expect("配对失败通知");
        assert!(
            !notice.text.contains("AA:BB:CC:DD:EE:FF"),
            "通知不得包含后端原始地址：{}",
            notice.text
        );
        assert!(!notice.text.contains("/secret"), "通知不得包含路径：{}", notice.text);
        assert!(
            !notice.text.contains("password"),
            "通知不得包含原始错误：{}",
            notice.text
        );
        assert!(state
            .logs
            .entries()
            .all(|entry| !entry.message.contains("AA:BB:CC:DD:EE:FF") && !entry.message.contains("/secret")));
    }

    #[test]
    fn warmup_non_unsupported_error_is_recorded_and_displayed() {
        let backend = Arc::new(MockBackend::default());
        let config = backend.config();
        let state = UiState::new_after_warmup(
            backend,
            None,
            None,
            config,
            bt_platform::SendRequest::default(),
            Err(BtError::internal("预热失败细节")),
        );
        let error = state.share.error.clone().expect("预热失败必须显式展示");
        assert!(
            error.contains("剪贴板预热失败") && error.contains("预热失败细节"),
            "{error}"
        );
        assert!(state
            .share
            .log
            .entries()
            .any(|entry| entry.level == ShareLogLevel::Error && entry.message.contains("预热失败细节")));

        let backend = Arc::new(MockBackend::default());
        let config = backend.config();
        let state = UiState::new_after_warmup(
            backend,
            None,
            None,
            config,
            bt_platform::SendRequest::default(),
            Err(BtError::unsupported(
                "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）",
            )),
        );
        assert_eq!(
            state.share.error.as_deref(),
            Some("Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）")
        );
        assert!(!state.share.sharing_active());
    }
}
