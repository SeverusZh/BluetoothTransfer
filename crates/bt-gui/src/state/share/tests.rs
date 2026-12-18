use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bt_api::clipboard::{Content as ShareContent, Kind, ShareEvent, PLATFORM_UNSUPPORTED_PREFIX};
use bt_api::Backend;
use bt_app::clipboard::ShareEventReceiver;
use bt_core::{BtError, ClipboardSettings, DeviceId};
use crossbeam_channel::Sender;

use super::*;
use crate::state::Page;

struct ShareClipboardStub;

impl bt_api::clipboard::Clipboard for ShareClipboardStub {
    fn read(&self) -> Result<Option<ShareContent>, BtError> {
        Ok(None)
    }

    fn write(&self, _content: ShareContent) -> Result<(), BtError> {
        Ok(())
    }

    fn prepare_write(&self, content: ShareContent) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
        Ok(bt_api::clipboard::legacy_prepared(self, content))
    }
}

struct FakeShareSession {
    rx: ShareEventReceiver,
    dropped: Arc<AtomicUsize>,
}

impl ShareSession for FakeShareSession {
    fn events(&self) -> &ShareEventReceiver {
        &self.rx
    }
}

impl Drop for FakeShareSession {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

struct ShareHarness {
    paths: bt_app::AppPaths,
    root: PathBuf,
    started: Arc<Mutex<Vec<ClipboardSettings>>>,
    senders: Arc<Mutex<Vec<Sender<ShareEvent>>>>,
    dropped: Arc<AtomicUsize>,
    fail_start: Arc<AtomicBool>,
    clipboard_ptr: Arc<Mutex<Option<usize>>>,
    expected_clipboard: usize,
}

impl ShareHarness {
    fn start_count(&self) -> usize {
        self.started.lock().expect("启动记录锁有效").len()
    }

    fn last_settings(&self) -> Option<ClipboardSettings> {
        self.started.lock().expect("启动记录锁有效").last().cloned()
    }

    fn send(&self, index: usize, event: ShareEvent) -> bool {
        self.senders
            .lock()
            .expect("发送端锁有效")
            .get(index)
            .is_some_and(|sender| sender.send(event).is_ok())
    }

    fn dropped(&self) -> usize {
        self.dropped.load(Ordering::SeqCst)
    }

    fn clipboard_uses_injected(&self) -> bool {
        *self.clipboard_ptr.lock().expect("剪贴板记录锁有效") == Some(self.expected_clipboard)
    }

    fn cleanup(self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn temp_root(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "bt-gui-share-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0)
    ))
}

fn headless_state() -> (UiState, Arc<bt_api::MockBackend>) {
    let backend = Arc::new(bt_api::MockBackend::default());
    let config = backend.config();
    let state = UiState::new(backend.clone(), None, None, config, bt_platform::SendRequest::default());
    (state, backend)
}

fn share_state_in(root: PathBuf) -> (UiState, ShareHarness) {
    let paths = bt_app::AppPaths::under(&root);
    paths.create_dirs().unwrap();
    let backend = Arc::new(bt_api::MockBackend::default());
    let config = backend.config();
    let clipboard: Arc<dyn bt_api::clipboard::Clipboard> = Arc::new(ShareClipboardStub);
    let expected_clipboard = Arc::as_ptr(&clipboard) as *const () as usize;
    let started = Arc::new(Mutex::new(Vec::new()));
    let senders = Arc::new(Mutex::new(Vec::new()));
    let dropped = Arc::new(AtomicUsize::new(0));
    let fail_start = Arc::new(AtomicBool::new(false));
    let clipboard_ptr = Arc::new(Mutex::new(None));
    let starter = {
        let started = started.clone();
        let senders = senders.clone();
        let dropped = dropped.clone();
        let fail_start = fail_start.clone();
        let clipboard_ptr = clipboard_ptr.clone();
        Box::new(
            move |_paths: &bt_app::AppPaths,
                  settings: ClipboardSettings,
                  clipboard_arg: Arc<dyn bt_api::clipboard::Clipboard>|
                  -> Result<Box<dyn ShareSession>, BtError> {
                *clipboard_ptr.lock().expect("剪贴板记录锁有效") =
                    Some(Arc::as_ptr(&clipboard_arg) as *const () as usize);
                if fail_start.load(Ordering::SeqCst) {
                    return Err(BtError::permission("蓝牙适配器不可用"));
                }
                started.lock().expect("启动记录锁有效").push(settings);
                let (tx, rx) = crossbeam_channel::unbounded();
                senders.lock().expect("发送端锁有效").push(tx);
                Ok(Box::new(FakeShareSession {
                    rx: ShareEventReceiver::from_receiver(rx),
                    dropped: dropped.clone(),
                }) as Box<dyn ShareSession>)
            },
        )
    };
    let state = UiState::build(
        backend,
        None,
        Some(paths.clone()),
        config,
        bt_platform::SendRequest::default(),
        clipboard,
        starter,
    );
    let harness = ShareHarness {
        paths,
        root,
        started,
        senders,
        dropped,
        fail_start,
        clipboard_ptr,
        expected_clipboard,
    };
    (state, harness)
}

fn share_state(tag: &str) -> (UiState, ShareHarness) {
    let root = temp_root(tag);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    share_state_in(root)
}

fn paired_device(address: &str, name: &str) -> bt_api::Device {
    let mut device = bt_api::Device::new(DeviceId::parse(address).unwrap(), name);
    device.paired = true;
    device
}

#[test]
fn share_defaults_disabled_and_absent_from_status_bar() {
    let (state, harness) = share_state("defaults");
    assert_eq!(state.share.saved, ClipboardSettings::default());
    assert_eq!(
        (
            state.share.saved.enabled,
            state.share.saved.peer,
            state.share.saved.text_mib,
            state.share.saved.files_mib
        ),
        (false, None, 1, 20)
    );
    assert!(!state.share.sharing_active());
    assert_eq!(state.share.status, ShareStatus::Disabled);
    assert!(state.share.log.is_empty());
    assert_eq!(harness.start_count(), 0, "默认关闭时不得启动后台服务");
    let snapshot = state.status_snapshot();
    let labels: Vec<_> = snapshot
        .entries()
        .iter()
        .map(|(_, indicator)| indicator.label)
        .collect();
    assert_eq!(labels.len(), 10);
    assert!(!labels.iter().any(|label| label.contains("剪贴板")));
    drop(state);
    harness.cleanup();
}

#[test]
fn share_settings_persist_restore_and_start_service() {
    let root = temp_root("persist");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let (mut state, harness) = share_state_in(root.clone());
    let peer = DeviceId::parse("AA:BB:CC:DD:EE:21").unwrap();
    state.share.draft.enabled = true;
    state.share.draft.peer = Some(peer);
    state.share.draft.text_mib = 16;
    state.share.draft.files_mib = 1024;
    state.save_share_settings();
    assert!(state.share.error.is_none(), "{:?}", state.share.error);
    assert_eq!(state.share.saved, state.share.draft);
    assert!(state.share.sharing_active());
    assert_eq!(state.share.status, ShareStatus::Waiting);
    assert_eq!(harness.start_count(), 1);
    assert_eq!(harness.last_settings().as_ref(), Some(&state.share.saved));
    assert!(harness.clipboard_uses_injected(), "服务必须使用注入的剪贴板适配器");
    let saved = state.share.saved.clone();
    assert_eq!(bt_app::clipboard::load_settings(&harness.paths).unwrap(), saved);
    assert!(
        state.logs.entries().all(|entry| !entry.message.contains("共享")),
        "共享设置日志不得进入普通日志"
    );
    drop(state);
    assert_eq!(harness.dropped(), 1, "丢弃界面状态必须停止旧共享会话");
    drop(harness);

    let (state, harness) = share_state_in(root.clone());
    assert_eq!(state.share.saved, saved);
    assert_eq!(state.share.draft, saved);
    assert!(state.share.sharing_active(), "下次启动应按已保存设置恢复共享服务");
    assert_eq!(state.share.status, ShareStatus::Waiting);
    assert_eq!(harness.start_count(), 1);
    assert_eq!(harness.last_settings().as_ref(), Some(&saved));
    assert!(state.devices.is_empty(), "恢复不得依赖扫描快照中的配对标记");
    drop(state);
    harness.cleanup();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn share_settings_validation_and_missing_paths_stay_in_page() {
    let (mut state, harness) = share_state("invalid");
    let logs_before = state.logs.len();
    let status_before = state.status.clone();
    let notice_before = state.notice.clone();

    state.share.draft.text_mib = 0;
    state.save_share_settings();
    let error = state.share.error.clone().expect("文本上限越界应提示");
    assert!(error.contains("文本上限") && error.contains("1–16 MiB"), "{error}");
    assert_eq!(state.share.saved, ClipboardSettings::default());
    assert_eq!(harness.start_count(), 0);

    state.share.draft.text_mib = 17;
    state.share.error = None;
    state.save_share_settings();
    assert!(state.share.error.as_deref().unwrap_or_default().contains("文本上限"));

    state.share.draft.text_mib = 1;
    state.share.draft.files_mib = 1025;
    state.share.error = None;
    state.save_share_settings();
    assert!(state.share.error.as_deref().unwrap_or_default().contains("文件上限"));

    state.share.draft.files_mib = 20;
    state.share.draft.enabled = true;
    state.share.draft.peer = None;
    state.share.error = None;
    state.save_share_settings();
    let error = state.share.error.clone().expect("未选设备应提示");
    assert!(error.contains("请选择共享主机"), "{error}");
    assert_eq!(state.logs.len(), logs_before);
    assert_eq!(state.status, status_before);
    assert_eq!(state.notice, notice_before);

    let peer = DeviceId::parse("AA:BB:CC:DD:EE:22").unwrap();
    state.share.draft.enabled = false;
    state.share.draft.peer = Some(peer);
    state.share.draft.text_mib = 4;
    state.share.draft.files_mib = 64;
    state.save_share_settings();
    assert!(state.share.error.is_none(), "{:?}", state.share.error);
    assert!(!state.share.sharing_active());
    assert_eq!(state.share.status, ShareStatus::Disabled);
    assert_eq!(harness.start_count(), 0);
    assert_eq!(
        bt_app::clipboard::load_settings(&harness.paths).unwrap(),
        state.share.saved
    );
    assert_eq!(state.logs.len(), logs_before);
    assert_eq!(state.status, status_before);
    assert_eq!(state.notice, notice_before);

    let (mut missing, _) = headless_state();
    missing.share.draft.text_mib = 2;
    missing.save_share_settings();
    let error = missing.share.error.clone().expect("缺少数据目录应提示");
    assert!(error.contains("无法确定应用数据目录"), "{error}");
    assert_eq!(missing.share.saved, ClipboardSettings::default());
    assert!(missing.notice.is_none(), "共享设置错误不得进入状态栏提示");
    assert!(missing.logs.entries().all(|entry| !entry.message.contains("共享")));
    drop(state);
    harness.cleanup();
}

#[test]
fn share_disable_or_peer_change_drops_old_session_and_stale_events() {
    let (mut state, harness) = share_state("switch");
    let first = DeviceId::parse("AA:BB:CC:DD:EE:23").unwrap();
    let second = DeviceId::parse("AA:BB:CC:DD:EE:24").unwrap();
    state.devices.push(paired_device("AA:BB:CC:DD:EE:23", "设备甲"));
    state.devices.push(paired_device("AA:BB:CC:DD:EE:24", "设备乙"));
    state.share.draft.enabled = true;
    state.share.draft.peer = Some(first);
    state.save_share_settings();
    assert!(state.share.sharing_active());
    assert_eq!(harness.start_count(), 1);
    assert!(harness.send(0, ShareEvent::Waiting));
    assert!(harness.send(0, ShareEvent::Connected));
    state.poll();
    assert_eq!(state.share.status, ShareStatus::Connected);
    assert!(state
        .share
        .log
        .entries()
        .any(|entry| entry.message.contains("对方已在线并互选")));

    assert!(harness.send(
        0,
        ShareEvent::TooLarge {
            sending: true,
            kind: Kind::Files,
            size: 100,
            limit: 10,
            remote: false,
        }
    ));
    state.focus_requested = false;
    state.share.draft.peer = Some(second);
    state.save_share_settings();
    assert!(state.share.error.is_none(), "{:?}", state.share.error);
    assert_eq!(harness.dropped(), 1, "改选必须丢弃旧会话");
    assert_eq!(harness.start_count(), 2);
    assert!(state.share.sharing_active());
    assert_eq!(state.share.status, ShareStatus::Waiting);
    state.poll();
    assert!(state.share.alert.is_none(), "旧会话遗留的超限事件不得弹窗");
    assert!(!state.focus_requested);
    assert!(state.share.progress.is_none());
    assert_eq!(state.share.status, ShareStatus::Waiting);
    assert_eq!(harness.last_settings().and_then(|settings| settings.peer), Some(second));

    assert!(harness.send(
        1,
        ShareEvent::Completed {
            sending: true,
            kind: Kind::Text,
            size: 10,
        }
    ));
    state.share.draft.enabled = false;
    state.save_share_settings();
    assert!(!state.share.sharing_active());
    assert_eq!(harness.dropped(), 2);
    assert_eq!(state.share.status, ShareStatus::Disabled);
    assert_eq!(harness.start_count(), 2, "停用不得启动新服务");
    assert!(state.share.log.entries().any(|entry| entry.message.contains("已停用")));
    assert!(!harness.send(0, ShareEvent::Connected), "旧会话发送端应已关闭");
    assert!(!harness.send(1, ShareEvent::Connected), "停用后的发送端应已关闭");
    let log_count = state.share.log.len();
    state.poll();
    assert_eq!(state.share.log.len(), log_count, "停用后旧会话事件不得再被处理");
    assert!(state.share.progress.is_none());

    state.share.draft.peer = Some(first);
    state.save_share_settings();
    assert_eq!(harness.start_count(), 2);
    assert!(!state.share.sharing_active());
    assert_eq!(state.share.saved.peer, Some(first));
    drop(state);
    harness.cleanup();
}

#[test]
fn share_start_failure_is_reported_in_page_only() {
    let (mut state, harness) = share_state("start-fail");
    harness.fail_start.store(true, Ordering::SeqCst);
    let logs_before = state.logs.len();
    let status_before = state.status.clone();
    let peer = DeviceId::parse("AA:BB:CC:DD:EE:25").unwrap();
    state.share.draft.enabled = true;
    state.share.draft.peer = Some(peer);
    state.share.draft.text_mib = 3;
    state.save_share_settings();
    assert_eq!(state.share.saved.text_mib, 3, "保存成功后应保留已保存设置");
    assert_eq!(bt_app::clipboard::load_settings(&harness.paths).unwrap().text_mib, 3);
    assert!(!state.share.sharing_active());
    assert_eq!(state.share.status, ShareStatus::Error);
    let error = state.share.error.clone().expect("启动失败应在页面提示");
    assert!(error.contains("启动共享剪贴板失败"), "{error}");
    assert!(error.contains("蓝牙适配器不可用"), "{error}");
    assert!(error.contains("配对"), "{error}");
    assert!(state
        .share
        .log
        .entries()
        .any(|entry| entry.level == ShareLogLevel::Error));
    assert_eq!(state.logs.len(), logs_before);
    assert_eq!(state.status, status_before);
    assert!(state.notice.is_none());
    assert!(harness.clipboard_uses_injected());
    drop(state);
    harness.cleanup();
}

#[test]
fn share_progress_updates_bar_without_adding_log_lines() {
    let (mut state, harness) = share_state("progress");
    let peer = DeviceId::parse("AA:BB:CC:DD:EE:29").unwrap();
    state.share.draft.enabled = true;
    state.share.draft.peer = Some(peer);
    state.save_share_settings();
    let logged = state.share.log.len();
    assert!(harness.send(
        0,
        ShareEvent::Progress {
            sending: false,
            kind: Kind::Text,
            bytes: 512,
            total: 1024,
        }
    ));
    state.poll();
    let progress = state.share.progress.clone().expect("进度应更新进度条");
    assert_eq!(progress.label(), "正在接收 文本 512 B / 1.0 KiB");
    assert_eq!(state.share.log.len(), logged, "进度事件不得追加日志行");
    assert!(harness.send(
        0,
        ShareEvent::Completed {
            sending: false,
            kind: Kind::Text,
            size: 1024,
        }
    ));
    state.poll();
    assert!(state.share.progress.is_none());
    assert_eq!(state.share.log.len(), logged + 1, "完成事件应记录一行成功日志");
    assert!(state
        .share
        .log
        .entries()
        .last()
        .is_some_and(|entry| entry.level == ShareLogLevel::Success && entry.message.contains("接收完成")));
    drop(state);
    harness.cleanup();
}

#[test]
fn share_events_stay_in_bounded_page_log_and_alert_is_specific() {
    let (mut state, harness) = share_state("events");
    let peer = DeviceId::parse("AA:BB:CC:DD:EE:26").unwrap();
    state.share.draft.enabled = true;
    state.share.draft.peer = Some(peer);
    state.save_share_settings();
    assert_eq!(harness.start_count(), 1);
    let logs_before = state.logs.len();
    let status_before = state.status.clone();
    let notice_before = state.notice.clone();
    let jobs_before = state.jobs.len();
    let records_before = state.records.len();
    let pending_before = state.send.items.len();
    let snapshot_before = state.status_snapshot();
    for event in [
        ShareEvent::Waiting,
        ShareEvent::Connected,
        ShareEvent::Progress {
            sending: true,
            kind: Kind::Files,
            bytes: 1024,
            total: 4096,
        },
        ShareEvent::TooLarge {
            sending: true,
            kind: Kind::Files,
            size: 64 * 1024 * 1024,
            limit: 20 * 1024 * 1024,
            remote: false,
        },
        ShareEvent::Completed {
            sending: true,
            kind: Kind::Files,
            size: 4096,
        },
        ShareEvent::Error("对端中断".to_string()),
        ShareEvent::Disconnected,
    ] {
        assert!(harness.send(0, event));
    }
    state.poll();
    assert_eq!(state.logs.len(), logs_before, "共享事件不得写入普通日志");
    assert_eq!(state.status, status_before, "共享事件不得改写常驻状态");
    assert_eq!(state.notice, notice_before);
    assert_eq!(state.jobs.len(), jobs_before);
    assert_eq!(state.records.len(), records_before);
    assert_eq!(state.send.items.len(), pending_before);
    assert_eq!(state.status_snapshot(), snapshot_before, "状态栏不得反映共享剪贴板状态");
    assert_eq!(state.share.status, ShareStatus::Disconnected);
    assert!(state.share.progress.is_none());
    let alert = state.share.alert.clone().expect("超限事件应触发弹窗");
    assert!(state.focus_requested, "超限事件应请求窗口前置，托盘下也能看到弹窗");
    let message = alert.message();
    assert!(
        message.contains("未发送")
            && message.contains("超过本机上限")
            && message.contains("调高上限或缩小内容")
            && message.contains("超出 46137344 字节")
            && message.contains("文件"),
        "{message}"
    );
    let cases = [
        (
            false,
            Kind::Text,
            2 * 1024 * 1024,
            1024 * 1024,
            false,
            ["未接收", "超过本机上限", "让对方重新复制"],
        ),
        (
            false,
            Kind::Files,
            20,
            10,
            true,
            ["对方未发送", "超过对方上限", "请对方调高"],
        ),
        (
            true,
            Kind::Text,
            20,
            10,
            true,
            ["对方拒收", "超过对方上限", "请对方调高"],
        ),
    ];
    for (sending, kind, size, limit, remote, expected) in cases {
        let message = ShareAlert::TooLarge {
            sending,
            kind,
            size,
            limit,
            remote,
        }
        .message();
        for part in expected {
            assert!(message.contains(part), "提示缺少“{part}”：{message}");
        }
    }
    let one_byte_over = ShareAlert::TooLarge {
        sending: true,
        kind: Kind::Text,
        size: 1024 * 1024 + 1,
        limit: 1024 * 1024,
        remote: false,
    }
    .message();
    assert!(
        one_byte_over.contains("1048577 字节")
            && one_byte_over.contains("1048576 字节")
            && one_byte_over.contains("超出 1 字节")
            && !one_byte_over.contains("1.0 MiB 超过本机上限 1.0 MiB"),
        "仅超过 1 字节时应改用精确字节数：{one_byte_over}"
    );
    let too_many = ShareAlert::TooManyFiles { count: 12, limit: 10 };
    assert_eq!(too_many.title(), "剪贴板文件数量超限");
    let too_many_message = too_many.message();
    assert!(
        too_many_message.contains("文件数量 12 个")
            && too_many_message.contains("上限 10 个")
            && too_many_message.contains("减少文件数量"),
        "{too_many_message}"
    );
    let messages: Vec<_> = state.share.log.entries().map(|entry| entry.message.clone()).collect();
    for expected in [
        "等待对方在线并互选",
        "对方已在线并互选",
        "发送完成：文件",
        "共享剪贴板出错：对端中断",
        "连接已断开",
    ] {
        assert!(
            messages.iter().any(|message| message.contains(expected)),
            "专页日志缺少“{expected}”：{messages:?}"
        );
    }
    assert!(
        !messages.iter().any(|message| message.contains("正在发送")),
        "进度事件不得写入日志：{messages:?}"
    );

    state.share.log.clear();
    for index in 0..(SHARE_LOG_LIMIT + 25) {
        state.share.log.push(ShareLogLevel::Info, format!("条目 {index}"));
    }
    assert_eq!(state.share.log.len(), SHARE_LOG_LIMIT);
    let first = state
        .share
        .log
        .entries()
        .next()
        .map(|entry| entry.message.clone())
        .expect("有界日志非空");
    let last = state
        .share
        .log
        .entries()
        .last()
        .map(|entry| entry.message.clone())
        .expect("有界日志非空");
    assert_eq!(first, "条目 25", "有界日志应丢弃最旧条目");
    assert_eq!(last, format!("条目 {}", SHARE_LOG_LIMIT + 24));
    state.clear_share_log();
    assert!(state.share.log.is_empty());
    assert_eq!(state.logs.len(), logs_before);
    drop(state);
    harness.cleanup();
}

#[test]
fn share_peer_is_independent_from_send_target() {
    let (mut state, harness) = share_state("peer-independent");
    let send_target = DeviceId::parse("AA:BB:CC:DD:EE:27").unwrap();
    let share_peer = DeviceId::parse("AA:BB:CC:DD:EE:28").unwrap();
    state.devices.push(paired_device("AA:BB:CC:DD:EE:27", "发送设备"));
    state.devices.push(paired_device("AA:BB:CC:DD:EE:28", "共享设备"));
    state.send.selected_device = Some(send_target);
    state.share.draft.peer = Some(share_peer);
    state.save_share_settings();
    assert!(state.share.error.is_none(), "{:?}", state.share.error);
    assert_eq!(state.send.selected_device, Some(send_target));
    assert_eq!(state.share.saved.peer, Some(share_peer));
    state.send.selected_device = None;
    assert_eq!(state.share.saved.peer, Some(share_peer));
    drop(state);
    harness.cleanup();
}

#[test]
fn share_error_keeps_session_online_and_success_clears_stale_error() {
    let (mut state, harness) = share_state("error-recovery");
    let peer = DeviceId::parse("AA:BB:CC:DD:EE:2A").unwrap();
    state.share.draft.enabled = true;
    state.share.draft.peer = Some(peer);
    state.save_share_settings();
    assert!(state.share.sharing_active());
    assert!(harness.send(0, ShareEvent::Connected));
    state.poll();
    assert_eq!(state.share.status, ShareStatus::Connected);
    assert!(harness.send(0, ShareEvent::Error("当前复制内容包含不支持的文件夹".to_string())));
    state.poll();
    assert_eq!(
        state.share.status,
        ShareStatus::Connected,
        "单次发送错误不应把在线会话显示为离线"
    );
    let error = state.share.error.clone().expect("错误应显示在共享页");
    assert!(error.contains("不支持的文件夹"), "{error}");
    assert!(state.share.sharing_active(), "后台会话应保持在线");
    assert!(harness.send(
        0,
        ShareEvent::Completed {
            sending: true,
            kind: Kind::Text,
            size: 12,
        }
    ));
    state.poll();
    assert_eq!(state.share.status, ShareStatus::Connected);
    assert!(state.share.error.is_none(), "后续成功应清除过期错误");
    assert!(state.share.progress.is_none());
    assert!(state
        .share
        .log
        .entries()
        .last()
        .is_some_and(|entry| entry.level == ShareLogLevel::Success && entry.message.contains("发送完成")));
    drop(state);
    harness.cleanup();
}

#[test]
fn share_save_failure_still_disables_active_session() {
    let (mut state, harness) = share_state("save-fail-disable");
    let peer = DeviceId::parse("AA:BB:CC:DD:EE:2B").unwrap();
    state.share.draft.enabled = true;
    state.share.draft.peer = Some(peer);
    state.save_share_settings();
    assert!(state.share.sharing_active());
    assert!(harness.send(0, ShareEvent::Connected));
    state.poll();
    let blocked = harness.paths.config_file.with_file_name("clipboard.toml.tmp");
    std::fs::create_dir(&blocked).expect("应能阻塞配置临时文件");
    let saved = state.share.saved.clone();
    state.share.draft.enabled = false;
    state.save_share_settings();
    let error = state.share.error.clone().expect("保存失败应提示");
    assert!(error.contains("保存共享剪贴板设置失败"), "{error}");
    assert!(error.contains("设置未写入磁盘"), "{error}");
    assert!(error.contains("本次共享已立即停用"), "{error}");
    assert!(!state.share.sharing_active(), "关闭意图下保存失败也必须停用会话");
    assert_eq!(harness.dropped(), 1, "旧共享会话必须被丢弃");
    assert_eq!(state.share.status, ShareStatus::Disabled);
    assert_eq!(state.share.saved, saved, "保存失败不得改写已保存快照");
    assert!(!state.share.draft.enabled);
    assert!(state.share.dirty(), "设置未持久化时应保留未保存标记");
    assert_eq!(harness.start_count(), 1, "关闭意图不得启动新会话");
    assert!(!harness.send(0, ShareEvent::Connected), "旧会话发送端应已关闭");
    assert!(state
        .share
        .log
        .entries()
        .any(|entry| entry.message.contains("已按关闭意图停用本次共享")));
    std::fs::remove_dir(&blocked).expect("应能解除阻止");
    state.save_share_settings();
    assert!(state.share.error.is_none(), "{:?}", state.share.error);
    assert!(!state.share.saved.enabled);
    assert!(!state.share.sharing_active());
    assert_eq!(state.share.status, ShareStatus::Disabled);
    assert!(!state.share.dirty());
    assert!(!bt_app::clipboard::load_settings(&harness.paths).unwrap().enabled);
    drop(state);
    harness.cleanup();
}

#[test]
fn mock_backend_blocks_real_share_without_hardware() {
    struct EnvGuard(Option<std::ffi::OsString>);

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(value) => std::env::set_var("BT_BACKEND", value),
                None => std::env::remove_var("BT_BACKEND"),
            }
        }
    }

    let root = temp_root("mock-block");
    let paths = bt_app::AppPaths::under(&root);
    paths.create_dirs().unwrap();
    let peer = DeviceId::parse("AA:BB:CC:DD:EE:2C").unwrap();
    let saved = ClipboardSettings {
        enabled: true,
        peer: Some(peer),
        ..ClipboardSettings::default()
    };
    bt_app::clipboard::save_settings(&paths, &saved).unwrap();
    let backend = Arc::new(bt_api::MockBackend::default());
    let config = backend.config();
    let _env = EnvGuard(std::env::var_os("BT_BACKEND"));
    std::env::set_var("BT_BACKEND", "mock");
    let state = UiState::new(
        backend,
        Some(root.clone()),
        Some(paths),
        config,
        bt_platform::SendRequest::default(),
    );
    assert!(!state.share.sharing_active(), "模拟后端不得启动真实共享会话");
    assert_eq!(state.share.status, ShareStatus::Error);
    assert_eq!(state.share.saved, saved);
    let error = state.share.error.clone().expect("模拟后端应给出明确提示");
    assert!(error.contains("BT_BACKEND=mock"), "{error}");
    assert!(error.contains("不会启动真实蓝牙服务"), "{error}");
    assert!(state
        .share
        .log
        .entries()
        .any(|entry| entry.level == ShareLogLevel::Error && entry.message.contains("BT_BACKEND=mock")));
    drop(state);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn sandbox_starter_never_starts_a_session() {
    let root = temp_root("sandbox");
    let paths = bt_app::AppPaths::under(&root);
    let peer = DeviceId::parse("AA:BB:CC:DD:EE:2D").unwrap();
    let settings = ClipboardSettings {
        enabled: true,
        peer: Some(peer),
        ..ClipboardSettings::default()
    };
    let starter = super::sandbox_share_starter();
    let result = starter(&paths, settings, Arc::new(ShareClipboardStub));
    let error = match result {
        Ok(_) => panic!("自检启动器不得创建共享会话"),
        Err(error) => error,
    };
    assert!(
        error.message().contains("自检模式不启动共享剪贴板"),
        "{}",
        error.message()
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn share_start_failure_allows_retry_with_unchanged_settings() {
    let (mut state, harness) = share_state("retry-unchanged");
    harness.fail_start.store(true, Ordering::SeqCst);
    let peer = DeviceId::parse("AA:BB:CC:DD:EE:2E").unwrap();
    state.share.draft.enabled = true;
    state.share.draft.peer = Some(peer);
    state.save_share_settings();
    assert_eq!(state.share.status, ShareStatus::Error);
    assert!(state.share.retry_available(), "启动失败且配置未变时应允许重试");
    assert!(!state.share.dirty());
    let saved = state.share.saved.clone();
    assert_eq!(harness.start_count(), 0, "失败启动不应计为成功启动");
    harness.fail_start.store(false, Ordering::SeqCst);
    state.save_share_settings();
    assert!(state.share.error.is_none(), "{:?}", state.share.error);
    assert_eq!(state.share.saved, saved);
    assert!(!state.share.dirty());
    assert!(state.share.sharing_active());
    assert_eq!(state.share.status, ShareStatus::Waiting);
    assert_eq!(harness.start_count(), 1, "重试成功应新增一次启动");
    drop(state);
    harness.cleanup();
}

#[test]
fn share_too_many_files_alert_logs_and_opens_clipboard_page() {
    let (mut state, harness) = share_state("too-many");
    let peer = DeviceId::parse("AA:BB:CC:DD:EE:2F").unwrap();
    state.share.draft.enabled = true;
    state.share.draft.peer = Some(peer);
    state.save_share_settings();
    assert!(harness.send(0, ShareEvent::Connected));
    state.poll();
    assert!(harness.send(0, ShareEvent::TooManyFiles { count: 12, limit: 10 }));
    state.poll();
    assert_eq!(state.share.status, ShareStatus::Connected, "文件数超限不应显示为离线");
    let alert = state.share.alert.clone().expect("文件数超限应弹窗");
    assert_eq!(alert, ShareAlert::TooManyFiles { count: 12, limit: 10 });
    assert_eq!(alert.title(), "剪贴板文件数量超限");
    let message = alert.message();
    assert!(
        message.contains("文件数量 12 个") && message.contains("上限 10 个") && message.contains("减少文件数量"),
        "{message}"
    );
    assert!(state.focus_requested, "文件数超限应请求窗口前置");
    assert!(state
        .share
        .log
        .entries()
        .last()
        .is_some_and(|entry| entry.level == ShareLogLevel::Error && entry.message == message));
    state.page = Page::Devices;
    state.open_share_page();
    assert_eq!(state.page, Page::Clipboard, "前往按钮应定位到共享剪贴板页");
    assert!(state.share.alert.is_none(), "前往共享页应关闭超限弹窗");
    drop(state);
    harness.cleanup();
}

#[test]
fn fallback_mock_backend_blocks_share_with_valid_paths() {
    let root = temp_root("fallback-block");
    let paths = bt_app::AppPaths::under(&root);
    paths.create_dirs().unwrap();
    let peer = DeviceId::parse("AA:BB:CC:DD:EE:30").unwrap();
    let saved = ClipboardSettings {
        enabled: true,
        peer: Some(peer),
        ..ClipboardSettings::default()
    };
    bt_app::clipboard::save_settings(&paths, &saved).unwrap();
    let backend = Arc::new(bt_api::MockBackend::default());
    let config = backend.config();
    let reason =
        "应用后端初始化失败，当前使用内存后端，共享剪贴板不会启动真实蓝牙服务；请修复后重启应用再保存：记录库损坏";
    let state = UiState::new_with_share_block(
        backend,
        Some(root.clone()),
        Some(paths),
        config,
        bt_platform::SendRequest::default(),
        Some(reason.to_string()),
    );
    assert!(!state.share.sharing_active(), "回退内存后端不得启动真实共享会话");
    assert_eq!(state.share.status, ShareStatus::Error);
    assert_eq!(state.share.saved, saved);
    assert_eq!(state.share.error.as_deref(), Some(reason));
    assert!(state.share.retry_available(), "回退模式下配置未变也应允许重试");
    assert!(state
        .share
        .log
        .entries()
        .any(|entry| entry.level == ShareLogLevel::Error && entry.message.contains("不会启动真实蓝牙服务")));
    drop(state);
    let _ = std::fs::remove_dir_all(&root);
}

fn share_messages(state: &UiState) -> Vec<String> {
    state.share.log.entries().map(|entry| entry.message.clone()).collect()
}

fn count_log_message(state: &UiState, text: &str) -> usize {
    share_messages(state)
        .into_iter()
        .filter(|message| message.as_str() == text)
        .count()
}

#[test]
fn share_connection_issue_waits_merges_and_recovers() {
    let (mut state, harness) = share_state("connection-issue");
    let peer = DeviceId::parse("AA:BB:CC:DD:EE:34").unwrap();
    state.share.draft.enabled = true;
    state.share.draft.peer = Some(peer);
    state.save_share_settings();
    let logs_before = state.logs.len();
    let status_before = state.status.clone();
    let notice_before = state.notice.clone();
    let reason = "主动连接：等待握手应答失败：连接提前关闭";
    let changed = "监听：等待握手请求超时";
    for event in [
        ShareEvent::Waiting,
        ShareEvent::ConnectionIssue(reason.to_string()),
        ShareEvent::ConnectionIssue(reason.to_string()),
        ShareEvent::ConnectionIssue(changed.to_string()),
    ] {
        assert!(harness.send(0, event));
    }
    state.poll();
    assert_eq!(state.share.status, ShareStatus::Waiting);
    assert_eq!(state.share.connection_issue.as_deref(), Some(changed));
    assert_eq!(
        state.share.connection_issue_text(),
        Some(format!("{changed}，将自动重试"))
    );
    assert_eq!(count_log_message(&state, reason), 1, "重复原因应合并");
    assert_eq!(count_log_message(&state, changed), 1, "变化原因应新增");
    assert!(state
        .share
        .log
        .entries()
        .any(|entry| entry.level == ShareLogLevel::Error && entry.message == reason));
    assert!(harness.send(0, ShareEvent::Connected));
    state.poll();
    assert_eq!(state.share.status, ShareStatus::Connected);
    assert!(state.share.connection_issue.is_none());
    assert!(state.share.connection_issue_text().is_none());

    assert!(harness.send(0, ShareEvent::Error("当前复制内容包含不支持的文件夹".to_string())));
    assert!(harness.send(
        0,
        ShareEvent::Progress {
            sending: false,
            kind: Kind::Text,
            bytes: 1,
            total: 2,
        }
    ));
    state.poll();
    let error = state.share.error.clone();
    let progress = state.share.progress.clone();
    let third_party = "监听：对端身份不匹配，已拒绝连接";
    for _ in 0..2 {
        assert!(harness.send(0, ShareEvent::ConnectionIssue(third_party.to_string())));
    }
    state.poll();
    assert_eq!(state.share.status, ShareStatus::Connected, "在线期间不得标记离线");
    assert!(state.share.error == error && state.share.progress == progress);
    assert!(state.share.connection_issue.is_none());
    assert_eq!(count_log_message(&state, third_party), 1);

    assert!(harness.send(0, ShareEvent::Disconnected));
    state.poll();
    assert_eq!(state.share.status, ShareStatus::Disconnected);
    assert!(harness.send(0, ShareEvent::ConnectionIssue(reason.to_string())));
    state.poll();
    assert_eq!(state.share.status, ShareStatus::Waiting);
    assert_eq!(count_log_message(&state, reason), 2, "成功后重试失败应重新记录");
    assert!(harness.send(0, ShareEvent::Connected));
    state.poll();
    assert!(state.share.connection_issue.is_none());
    assert_eq!(state.logs.len(), logs_before);
    assert_eq!(state.status, status_before);
    assert_eq!(state.notice, notice_before);
    drop(state);
    harness.cleanup();
}

#[test]
fn share_connection_issue_clear_and_switch_reset_tracking() {
    let (mut state, harness) = share_state("connection-issue-reset");
    let first = DeviceId::parse("AA:BB:CC:DD:EE:35").unwrap();
    let second = DeviceId::parse("AA:BB:CC:DD:EE:36").unwrap();
    state.share.draft.enabled = true;
    state.share.draft.peer = Some(first);
    state.save_share_settings();
    let reason = "主动连接：等待握手应答超时";
    assert!(harness.send(0, ShareEvent::ConnectionIssue(reason.to_string())));
    state.poll();
    assert_eq!(count_log_message(&state, reason), 1);
    state.clear_share_log();
    assert!(state.share.log.is_empty());
    assert_eq!(
        state.share.connection_issue.as_deref(),
        Some(reason),
        "清空记录不应丢失当前失败原因"
    );
    assert!(harness.send(0, ShareEvent::ConnectionIssue(reason.to_string())));
    state.poll();
    assert_eq!(count_log_message(&state, reason), 1, "清空后相同错误应重新记录");

    state.share.draft.peer = Some(second);
    assert_eq!(
        state.share.connection_issue.as_deref(),
        Some(reason),
        "仅编辑主机不应清除当前重试状态"
    );
    state.save_share_settings();
    assert_eq!(harness.start_count(), 2);
    assert!(state.share.connection_issue.is_none(), "切换主机应清除旧主机失败原因");
    assert!(harness.send(1, ShareEvent::ConnectionIssue(reason.to_string())));
    state.poll();
    assert_eq!(state.share.connection_issue.as_deref(), Some(reason));
    assert_eq!(count_log_message(&state, reason), 2, "新会话应重新记录相同原因");

    state.share.draft.enabled = false;
    state.save_share_settings();
    assert_eq!(state.share.status, ShareStatus::Disabled);
    assert!(state.share.connection_issue.is_none());
    state.share.draft.enabled = true;
    state.save_share_settings();
    assert_eq!(state.share.status, ShareStatus::Waiting);
    assert_eq!(harness.start_count(), 3);
    assert!(state.share.connection_issue.is_none());
    drop(state);
    harness.cleanup();
}

#[test]
fn share_waiting_recovers_and_closes_before_or_after_connected() {
    let (mut state, harness) = share_state("connection-close");
    let peer = DeviceId::parse("AA:BB:CC:DD:EE:37").unwrap();
    state.share.draft.enabled = true;
    state.share.draft.peer = Some(peer);
    state.save_share_settings();
    let reason = "监听：等待握手请求超时";
    assert!(harness.send(0, ShareEvent::Waiting));
    assert!(harness.send(0, ShareEvent::Waiting));
    state.poll();
    assert_eq!(count_log_message(&state, "等待对方在线并互选"), 1, "重复等待不得刷屏");
    assert!(harness.send(0, ShareEvent::ConnectionIssue(reason.to_string())));
    state.poll();
    assert_eq!(state.share.connection_issue.as_deref(), Some(reason));
    assert!(harness.send(0, ShareEvent::Waiting));
    state.poll();
    assert!(state.share.connection_issue.is_none(), "Waiting 恢复应清除失败原因");
    assert_eq!(count_log_message(&state, "等待对方在线并互选"), 1);
    assert!(harness.send(0, ShareEvent::ConnectionIssue(reason.to_string())));
    state.poll();
    assert_eq!(count_log_message(&state, reason), 2, "Waiting 恢复应重置去重标记");

    harness.senders.lock().expect("发送端锁有效").clear();
    state.poll();
    assert_eq!(state.share.status, ShareStatus::Error, "未连接时通道关闭不得报断开");
    assert!(state.share.retry_available());
    let error = state.share.error.clone().expect("应提示共享服务已停止可重试");
    assert!(
        error.contains("共享剪贴板服务已停止") && error.contains("重试保存"),
        "{error}"
    );
    assert!(state.share.connection_issue.is_none());

    state.save_share_settings();
    assert_eq!(harness.start_count(), 2);
    assert_eq!(state.share.status, ShareStatus::Waiting);
    assert!(state.share.error.is_none());
    assert!(harness.send(0, ShareEvent::Connected));
    state.poll();
    assert_eq!(state.share.status, ShareStatus::Connected);
    harness.senders.lock().expect("发送端锁有效").clear();
    state.poll();
    assert_eq!(
        state.share.status,
        ShareStatus::Disconnected,
        "已连接后通道关闭才报真正断开"
    );
    drop(state);
    harness.cleanup();
}

#[test]
fn share_unsupported_error_sets_error_status_and_never_connected() {
    let (mut state, harness) = share_state("unsupported-event");
    let message = "平台不支持：Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）";
    state.apply_share_event(ShareEvent::Error(message.to_string()));
    assert_eq!(state.share.status, ShareStatus::Error);
    assert!(state.share.error.as_deref().is_some_and(|text| text.contains(message)));
    assert!(!state.share.session_connected);
    assert!(state
        .share
        .log
        .entries()
        .any(|entry| entry.level == ShareLogLevel::Error && entry.message.contains("X11/XWayland")));
    drop(state);
    harness.cleanup();
}

#[test]
fn share_unsupported_start_reason_is_reported_without_generic_wrapper() {
    let root = temp_root("unsupported-start");
    let paths = bt_app::AppPaths::under(&root);
    paths.create_dirs().unwrap();
    let backend = Arc::new(bt_api::MockBackend::default());
    let config = backend.config();
    let peer = DeviceId::parse("AA:BB:CC:DD:EE:2F").unwrap();
    let saved = ClipboardSettings {
        enabled: true,
        peer: Some(peer),
        ..ClipboardSettings::default()
    };
    bt_app::clipboard::save_settings(&paths, &saved).unwrap();
    let reason = "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）";
    let state = UiState::new_with_share_block(
        backend,
        Some(root.clone()),
        Some(paths),
        config,
        bt_platform::SendRequest::default(),
        Some(reason.to_string()),
    );
    assert!(!state.share.sharing_active());
    assert_eq!(state.share.status, ShareStatus::Error);
    assert_eq!(state.share.error.as_deref(), Some(reason));
    assert!(state
        .share
        .log
        .entries()
        .any(|entry| entry.level == ShareLogLevel::Error && entry.message == reason));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn share_platform_unsupported_after_connected_enters_error_without_restart() {
    let (mut state, harness) = share_state("unsupported-after-connected");
    let peer = DeviceId::parse("AA:BB:CC:DD:EE:38").unwrap();
    state.share.draft.enabled = true;
    state.share.draft.peer = Some(peer);
    state.save_share_settings();
    assert_eq!(harness.start_count(), 1);
    assert!(harness.send(0, ShareEvent::Waiting));
    assert!(harness.send(0, ShareEvent::Connected));
    assert!(harness.send(
        0,
        ShareEvent::Progress {
            sending: true,
            kind: Kind::Text,
            bytes: 1,
            total: 4,
        }
    ));
    state.poll();
    assert_eq!(state.share.status, ShareStatus::Connected);
    assert!(state.share.session_connected);
    let message = format!("{PLATFORM_UNSUPPORTED_PREFIX}Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）");
    assert!(harness.send(0, ShareEvent::Error(message.clone())));
    state.poll();
    assert_eq!(state.share.status, ShareStatus::Error);
    assert!(!state.share.session_connected);
    assert!(state.share.connection_issue.is_none());
    assert!(state.share.progress.is_none());
    assert!(
        state.share.error.as_deref().is_some_and(|text| text.contains(&message)),
        "{:?}",
        state.share.error
    );
    harness.senders.lock().expect("发送端锁有效").clear();
    state.poll();
    assert_eq!(
        state.share.status,
        ShareStatus::Error,
        "平台不支持终态不得被关闭事件覆盖"
    );
    assert_eq!(harness.start_count(), 1, "平台不支持终态不得自动重启");
    assert!(!state.share.sharing_active());
    assert!(
        state.share.error.as_deref().is_some_and(|text| text.contains(&message)),
        "关闭会话不得清掉平台不支持原因"
    );
    drop(state);
    harness.cleanup();
}

#[test]
fn share_unsupported_starter_reason_is_reported_without_wrapper_and_blocks_start() {
    let root = temp_root("unsupported-starter");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let paths = bt_app::AppPaths::under(&root);
    paths.create_dirs().unwrap();
    let peer = DeviceId::parse("AA:BB:CC:DD:EE:39").unwrap();
    let saved = ClipboardSettings {
        enabled: true,
        peer: Some(peer),
        ..ClipboardSettings::default()
    };
    bt_app::clipboard::save_settings(&paths, &saved).unwrap();
    let backend = Arc::new(bt_api::MockBackend::default());
    let config = backend.config();
    let reason = "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）".to_string();
    let starter: ShareStarter = {
        let reason = reason.clone();
        Box::new(move |_, _, _| Err(BtError::unsupported(reason.clone())))
    };
    let clipboard: Arc<dyn bt_api::clipboard::Clipboard> = Arc::new(ShareClipboardStub);
    let state = UiState::build(
        backend,
        Some(root.clone()),
        Some(paths),
        config,
        bt_platform::SendRequest::default(),
        clipboard,
        starter,
    );
    assert!(!state.share.sharing_active());
    assert_eq!(state.share.status, ShareStatus::Error);
    assert_eq!(state.share.error.as_deref(), Some(reason.as_str()));
    assert!(!state.share.session_connected);
    assert!(state.share.connection_issue.is_none());
    assert!(state.share.retry_available());
    drop(state);
    let _ = std::fs::remove_dir_all(&root);
}
