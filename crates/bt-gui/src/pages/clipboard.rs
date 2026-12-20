//! 共享剪贴板页：开关、互选设备、文本与文件上限、运行状态与专属日志。

use bt_core::ClipboardSettings;
use eframe::egui::{self, RichText};

use super::{
    empty_state, primary_button, record_control, record_primary_control, section_title, status_chip, StatusKind,
};
use crate::format;
use crate::state::{ShareLogLevel, ShareStatus, UiState};
use crate::theme;

pub fn show(state: &mut UiState, ui: &mut egui::Ui) {
    section_title(ui, "共享剪贴板");
    let mut enabled = state.share.draft.enabled;
    let toggle = ui.checkbox(&mut enabled, "启用共享剪贴板");
    record_control(ui.ctx(), "share-enabled", "启用共享剪贴板", true);
    if toggle.changed() {
        state.share.draft.enabled = enabled;
        state.share.error = None;
    }

    let paired: Vec<(bt_core::DeviceId, String)> = state
        .devices
        .iter()
        .filter(|device| device.paired || state.share.draft.peer == Some(device.id))
        .map(|device| (device.id, format!("{}  {}", device.label(), device.id)))
        .collect();
    let selected_id = state.share.draft.peer;
    let selected_text = match selected_id {
        Some(id) => paired
            .iter()
            .find(|(device_id, _)| *device_id == id)
            .map(|(_, label)| label.clone())
            .unwrap_or_else(|| format!("设备 {id}")),
        None => "选择已配对设备".to_string(),
    };
    let mut chosen = None;
    ui.horizontal(|ui| {
        ui.label("共享设备");
        ui.add_enabled_ui(!paired.is_empty(), |ui| {
            egui::ComboBox::from_id_salt("share-peer")
                .selected_text(&selected_text)
                .width(300.0)
                .show_ui(ui, |ui| {
                    for (device_id, label) in &paired {
                        if ui.selectable_label(selected_id == Some(*device_id), label).clicked() {
                            chosen = Some(*device_id);
                        }
                    }
                });
        });
        record_control(ui.ctx(), "share-peer", &selected_text, !paired.is_empty());
    });
    if let Some(device_id) = chosen {
        state.share.draft.peer = Some(device_id);
        state.share.error = None;
    }
    if paired.is_empty() {
        ui.label(hint("暂无已配对设备，请先在设备页完成配对"));
    }

    let mut text_mib = state.share.draft.text_mib;
    let mut files_mib = state.share.draft.files_mib;
    egui::Grid::new("share-limits")
        .num_columns(2)
        .spacing([16.0, 8.0])
        .show(ui, |ui| {
            ui.label("文本上限");
            ui.horizontal(|ui| {
                ui.add(
                    egui::DragValue::new(&mut text_mib)
                        .range(1..=ClipboardSettings::MAX_TEXT_MIB)
                        .suffix(" MiB"),
                );
            });
            ui.end_row();
            ui.label("文件合计上限");
            ui.horizontal(|ui| {
                ui.add(
                    egui::DragValue::new(&mut files_mib)
                        .range(1..=ClipboardSettings::MAX_FILES_MIB)
                        .suffix(" MiB"),
                );
            });
            ui.end_row();
        });
    if text_mib != state.share.draft.text_mib {
        state.share.draft.text_mib = text_mib;
        state.share.error = None;
    }
    if files_mib != state.share.draft.files_mib {
        state.share.draft.files_mib = files_mib;
        state.share.error = None;
    }
    record_control(
        ui.ctx(),
        "share-text-mib",
        &state.share.draft.text_mib.to_string(),
        true,
    );
    record_control(
        ui.ctx(),
        "share-files-mib",
        &state.share.draft.files_mib.to_string(),
        true,
    );

    let dirty = state.share.dirty();
    let retry = state.share.retry_available();
    let can_save = dirty || retry;
    let save_label = if !dirty && retry {
        "重试保存"
    } else {
        "保存并应用"
    };
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let save = primary_button(ui, save_label, can_save);
        record_primary_control(ui.ctx(), "share-save", save_label, can_save);
        if save.clicked() {
            state.save_share_settings();
        }
        if ui.button("恢复默认值").clicked() {
            state.reset_share_settings();
        }
        if dirty {
            status_chip(ui, "有未保存的修改", StatusKind::Warning);
        }
    });
    if let Some(error) = &state.share.error {
        ui.label(RichText::new(error).size(12.0).color(theme::DANGER));
    }

    section_title(ui, "运行状态");
    let status = state.share.status;
    let status_kind = match status {
        ShareStatus::Disabled | ShareStatus::Disconnected => StatusKind::Neutral,
        ShareStatus::Waiting => StatusKind::Warning,
        ShareStatus::Connected => StatusKind::Success,
        ShareStatus::Error => StatusKind::Danger,
    };
    ui.horizontal_wrapped(|ui| {
        status_chip(ui, status.label(), status_kind);
        if let Some(peer) = state.share.saved.peer {
            let target = state
                .devices
                .iter()
                .find(|device| device.id == peer)
                .map(|device| format!("{}  {}", device.label(), device.id))
                .unwrap_or_else(|| format!("设备 {peer}"));
            ui.label(
                RichText::new(format!("共享对象：{target}"))
                    .size(12.0)
                    .color(theme::TEXT_SECONDARY),
            );
        }
    });
    record_control(ui.ctx(), "share-status", status.label(), true);
    if let Some(issue) = state.share.connection_issue_text() {
        ui.label(RichText::new(issue).size(12.0).color(theme::DANGER));
    }
    if let Some(progress) = &state.share.progress {
        record_control(ui.ctx(), "share-progress", &progress.label(), true);
        let ratio = if progress.total == 0 {
            0.0
        } else {
            (progress.bytes.min(progress.total) as f32 / progress.total as f32).clamp(0.0, 1.0)
        };
        ui.add(
            egui::ProgressBar::new(ratio)
                .text(progress.label())
                .desired_width(360.0),
        );
    }
    ui.label(hint("双方在线互选后只同步新复制的内容；重连不补发"));

    section_title(ui, "共享记录");
    let empty = state.share.log.is_empty();
    ui.horizontal(|ui| {
        let clear = ui
            .add_enabled(!empty, egui::Button::new("清空"))
            .on_disabled_hover_text("共享记录已经为空");
        record_control(ui.ctx(), "share-clear-log", "清空", clear.enabled());
        if clear.clicked() {
            state.clear_share_log();
        }
    });
    if state.share.log.is_empty() {
        empty_state(ui, "暂无共享记录", "复制文本或文件后，结果会显示在这里");
    } else {
        for entry in state.share.log.entries() {
            let color = match entry.level {
                ShareLogLevel::Info => theme::TEXT,
                ShareLogLevel::Success => theme::SUCCESS,
                ShareLogLevel::Error => theme::DANGER,
            };
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format::timestamp(&entry.at))
                        .monospace()
                        .size(11.0)
                        .color(theme::TEXT_SECONDARY),
                );
                ui.label(RichText::new(&entry.message).size(12.0).color(color));
            });
        }
    }

    section_title(ui, "诊断日志");
    ui.horizontal(|ui| {
        let refresh = ui.button("查看日志");
        record_control(ui.ctx(), "share-logs-refresh", "查看日志", true);
        if refresh.clicked() {
            state.refresh_share_diagnostics();
        }
        let export = ui.button("导出日志");
        record_control(ui.ctx(), "share-logs-export", "导出日志", true);
        if export.clicked() {
            state.export_share_diagnostics();
        }
    });
    ui.label(hint("独立目录轮转保存，仅记录固定阶段、原因、耗时、角色与数值码"));
    if let Some(text) = &state.share.diagnostics {
        if text.trim().is_empty() {
            ui.label(hint("暂无诊断日志"));
        } else {
            let lines: Vec<&str> = text.lines().rev().take(200).collect();
            egui::ScrollArea::vertical()
                .id_salt("share-diagnostics")
                .max_height(180.0)
                .show(ui, |ui| {
                    for line in lines.into_iter().rev() {
                        ui.label(RichText::new(line).monospace().size(11.0).color(theme::TEXT));
                    }
                });
        }
    }
}

/// 超限拒传提示：任意页面与托盘隐藏状态下都可见，可关闭且不阻塞线程。
pub fn show_alert(state: &mut UiState, ctx: &egui::Context) {
    let Some(alert) = state.share.alert.clone() else {
        return;
    };
    let message = alert.message();
    let title = alert.title();
    let mut open_page = false;
    let response = egui::Modal::new(egui::Id::unique("share-alert-dialog")).show(ctx, |ui| {
        ui.set_width(420.0);
        ui.label(RichText::new(title).strong().size(15.0));
        ui.add_space(4.0);
        ui.label(message);
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let open = primary_button(ui, "前往共享剪贴板", true);
            record_primary_control(ui.ctx(), "share-alert-open", "前往共享剪贴板", true);
            if open.clicked() {
                open_page = true;
            }
            let close = ui.button("关闭");
            record_control(ui.ctx(), "share-alert-close", "关闭", true);
            close.clicked()
        })
        .inner
    });
    if open_page {
        state.open_share_page();
    } else if response.inner || response.should_close() {
        state.dismiss_share_alert();
    }
}

fn hint(text: &str) -> RichText {
    RichText::new(text).size(11.0).color(theme::TEXT_SECONDARY)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bt_api::{Backend, Device, MockBackend};
    use bt_core::DeviceId;
    use eframe::egui;

    use crate::pages::control_state;
    use crate::state::{Page, UiState};

    fn state_with_device() -> UiState {
        let backend = Arc::new(MockBackend::default());
        let config = backend.config();
        let mut state = UiState::new_sandboxed(backend, None, None, config, bt_platform::SendRequest::default());
        let mut device = Device::new(DeviceId::parse("AA:BB:CC:DD:EE:31").unwrap(), "手机");
        device.paired = true;
        state.devices.push(device);
        state
    }

    fn render(ctx: &egui::Context, state: &mut UiState) {
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            crate::pages::show(Page::Clipboard, state, ui);
        });
        output.drop_without_applying_deltas();
    }

    fn render_texts(ctx: &egui::Context, state: &mut UiState) -> Vec<String> {
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            crate::pages::show(Page::Clipboard, state, ui);
        });
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_texts(&clipped.shape, &mut texts);
        }
        output.drop_without_applying_deltas();
        texts
    }

    fn collect_texts(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_texts(shape, out);
                }
            }
            _ => {}
        }
    }

    fn setup() -> (egui::Context, UiState) {
        let ctx = egui::Context::default();
        crate::theme::apply_theme(&ctx);
        crate::pages::enable_probe();
        (ctx, state_with_device())
    }

    #[test]
    fn clipboard_page_reflects_defaults_and_dirty_settings() {
        let (ctx, mut state) = setup();
        render(&ctx, &mut state);
        assert_eq!(control_state(&ctx, "share-enabled").unwrap().text, "启用共享剪贴板");
        let peer = control_state(&ctx, "share-peer").unwrap();
        assert_eq!(peer.text, "选择已配对设备");
        assert!(peer.enabled, "存在已配对设备时应可选择");
        assert_eq!(control_state(&ctx, "share-text-mib").unwrap().text, "1");
        assert_eq!(control_state(&ctx, "share-files-mib").unwrap().text, "20");
        let save = control_state(&ctx, "share-save").unwrap();
        assert_eq!(save.text, "保存并应用");
        assert!(!save.enabled, "未修改时保存按钮应禁用");
        assert!(save.primary, "保存按钮应为主按钮");
        assert!(!control_state(&ctx, "share-clear-log").unwrap().enabled);
        assert_eq!(control_state(&ctx, "share-status").unwrap().text, "已关闭");

        let device_id = DeviceId::parse("AA:BB:CC:DD:EE:31").unwrap();
        state.share.draft.enabled = true;
        state.share.draft.peer = Some(device_id);
        state.share.draft.text_mib = 2;
        state.share.draft.files_mib = 32;
        render(&ctx, &mut state);
        let peer = control_state(&ctx, "share-peer").unwrap();
        assert!(peer.text.contains("手机"), "{}", peer.text);
        assert!(peer.text.contains("AA:BB:CC:DD:EE:31"), "{}", peer.text);
        assert!(control_state(&ctx, "share-save").unwrap().enabled);
        assert_eq!(control_state(&ctx, "share-text-mib").unwrap().text, "2");
        assert_eq!(control_state(&ctx, "share-files-mib").unwrap().text, "32");
    }

    #[test]
    fn clipboard_page_shows_saved_peer_without_paired_snapshot() {
        let (ctx, mut state) = setup();
        state.devices.clear();
        let saved = DeviceId::parse("AA:BB:CC:DD:EE:32").unwrap();
        state.share.draft.peer = Some(saved);
        render(&ctx, &mut state);
        let peer = control_state(&ctx, "share-peer").unwrap();
        assert!(peer.text.contains("AA:BB:CC:DD:EE:32"), "{}", peer.text);
        assert!(!peer.enabled, "没有已配对设备时不可新选");

        let mut device = Device::new(saved, "旧设备");
        device.paired = false;
        state.devices.push(device);
        render(&ctx, &mut state);
        let peer = control_state(&ctx, "share-peer").unwrap();
        assert!(
            peer.text.contains("旧设备") && peer.text.contains("AA:BB:CC:DD:EE:32"),
            "{}",
            peer.text
        );
    }

    #[test]
    fn clipboard_page_renders_status_and_progress() {
        let (ctx, mut state) = setup();
        use bt_api::clipboard::{Kind, ShareEvent};
        state.apply_share_event(ShareEvent::Waiting);
        state.apply_share_event(ShareEvent::Connected);
        state.apply_share_event(ShareEvent::Progress {
            sending: false,
            kind: Kind::Text,
            bytes: 512,
            total: 1024,
        });
        render(&ctx, &mut state);
        assert_eq!(control_state(&ctx, "share-status").unwrap().text, "已连接");
        assert_eq!(
            control_state(&ctx, "share-progress").unwrap().text,
            "正在接收 文本 512 B / 1.0 KiB"
        );
        assert!(
            control_state(&ctx, "share-log-count").is_none(),
            "共享记录不再显示内存条数"
        );
        assert!(control_state(&ctx, "share-clear-log").unwrap().enabled);
        assert_eq!(
            state
                .logs
                .entries()
                .filter(|entry| entry.message.contains("互选"))
                .count(),
            0,
            "共享状态不得进入普通日志"
        );
    }

    #[test]
    fn clipboard_page_omits_redundant_hints_and_memory_count() {
        let (ctx, mut state) = setup();
        state.devices.clear();
        let texts = render_texts(&ctx, &mut state);
        for removed in [
            "只与选中的已配对设备共享",
            "1–16 MiB",
            "每次文件合计 1–1024 MiB",
            "内存 0 条",
            "状态、进度与结果只显示在本页",
        ] {
            assert!(
                !texts.iter().any(|text| text.contains(removed)),
                "不应渲染“{removed}”：{texts:?}"
            );
        }
        assert!(texts
            .iter()
            .any(|text| text == "双方在线互选后只同步新复制的内容；重连不补发"));
        assert!(texts.iter().any(|text| text == "暂无已配对设备，请先在设备页完成配对"));
        assert!(texts.iter().any(|text| text == "复制文本或文件后，结果会显示在这里"));
        assert!(control_state(&ctx, "share-log-count").is_none());
    }

    #[test]
    fn clipboard_page_allows_retry_after_start_failure() {
        let (ctx, mut state) = setup();
        let peer = DeviceId::parse("AA:BB:CC:DD:EE:33").unwrap();
        let saved = bt_core::ClipboardSettings {
            enabled: true,
            peer: Some(peer),
            ..bt_core::ClipboardSettings::default()
        };
        state.share.saved = saved.clone();
        state.share.draft = saved;
        state.share.status = crate::state::ShareStatus::Error;
        state.share.error = Some("启动共享剪贴板失败".to_string());
        render(&ctx, &mut state);
        let save = control_state(&ctx, "share-save").unwrap();
        assert!(save.enabled, "启动失败且配置未变时保存按钮应可用于重试");
        assert_eq!(save.text, "重试保存");
        assert!(save.primary);
        assert!(!state.share.dirty());
    }

    #[test]
    fn clipboard_page_views_and_exports_persistent_diagnostics() {
        let root = std::env::temp_dir().join(format!(
            "bt-gui-share-logs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or(0)
        ));
        let paths = bt_app::AppPaths::under(&root);
        paths.create_dirs().unwrap();
        let log_line = "2026-01-01T00:00:00Z role=initiator stage=writeback reason=ok code=0 duration_ms=12";
        std::fs::create_dir_all(&paths.clipboard_log_dir).unwrap();
        std::fs::write(paths.clipboard_log_dir.join("clipboard.log"), format!("{log_line}\n")).unwrap();
        let backend = Arc::new(MockBackend::default());
        let config = backend.config();
        let mut state = UiState::new(
            backend,
            Some(root.clone()),
            Some(paths),
            config,
            bt_platform::SendRequest::default(),
        );
        state.page = Page::Clipboard;
        let logs_before = state.logs.len();
        let ctx = egui::Context::default();
        crate::theme::apply_theme(&ctx);
        crate::pages::enable_probe();
        render(&ctx, &mut state);
        assert_eq!(control_state(&ctx, "share-logs-refresh").unwrap().text, "查看日志");
        assert_eq!(control_state(&ctx, "share-logs-export").unwrap().text, "导出日志");
        state.refresh_share_diagnostics();
        let texts = render_texts(&ctx, &mut state);
        assert!(texts.iter().any(|text| text == log_line), "{texts:?}");
        let dest = root.join("clipboard-export.log");
        assert_eq!(
            state.export_share_diagnostics_to(&dest).unwrap() as usize,
            log_line.len() + 1
        );
        assert_eq!(std::fs::read_to_string(&dest).unwrap().trim_end(), log_line);
        assert_eq!(state.logs.len(), logs_before, "共享诊断日志不得写入普通日志");
        drop(state);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clipboard_page_shows_connection_issue_while_waiting_and_keeps_connected_session() {
        let (ctx, mut state) = setup();
        use bt_api::clipboard::ShareEvent;
        let timeout = "主动连接：等待握手应答超时";
        let third_party = "监听：对端身份不匹配，已拒绝连接";
        state.apply_share_event(ShareEvent::Waiting);
        state.apply_share_event(ShareEvent::ConnectionIssue(timeout.to_string()));
        let texts = render_texts(&ctx, &mut state);
        assert_eq!(control_state(&ctx, "share-status").unwrap().text, "等待对方在线互选");
        assert!(
            texts.iter().any(|text| text == &format!("{timeout}，将自动重试")),
            "页面应显示失败原因和自动重试提示：{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == timeout),
            "共享记录应显示具体原因：{texts:?}"
        );
        assert!(!texts.iter().any(|text| text == "已连接"));

        state.apply_share_event(ShareEvent::Connected);
        let texts = render_texts(&ctx, &mut state);
        assert_eq!(control_state(&ctx, "share-status").unwrap().text, "已连接");
        assert!(
            texts.iter().all(|text| !text.ends_with("将自动重试")),
            "连接成功后应清除最近失败原因：{texts:?}"
        );

        state.apply_share_event(ShareEvent::ConnectionIssue(third_party.to_string()));
        let texts = render_texts(&ctx, &mut state);
        assert_eq!(
            control_state(&ctx, "share-status").unwrap().text,
            "已连接",
            "在线期间的连接问题不得把有效会话显示为离线"
        );
        assert!(
            texts.iter().any(|text| text == third_party),
            "连接问题应记入专页日志：{texts:?}"
        );
        assert!(
            texts.iter().all(|text| !text.ends_with("将自动重试")),
            "在线期间的连接问题不得显示成正在重试：{texts:?}"
        );
    }
}
