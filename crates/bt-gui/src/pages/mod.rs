//! 页面渲染：每个页面只读取 UiState 快照并调用动作方法。

pub mod clipboard;
pub mod devices;
pub mod logs;
pub mod queue;
pub mod receive;
pub mod records;
pub mod send;
pub mod settings;

use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui::{self, Color32, CornerRadius, RichText, Stroke};

use crate::state::{StatusTone, UiState};
use crate::theme;

/// 一帧页面渲染后的滚动度量，供无头测试断言滚动容器生效。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PageView {
    pub content_height: f32,
    pub viewport_height: f32,
    pub scroll_offset: f32,
}

/// 渲染页面：纵向滚动容器统一在这里创建，页面内容不再各自嵌套纵向滚动区域。
pub fn show(page: crate::state::Page, state: &mut UiState, ui: &mut egui::Ui) -> PageView {
    let mut area = egui::ScrollArea::vertical()
        .id_salt(("page-scroll", page.key()))
        .auto_shrink([false, false]);
    if page == crate::state::Page::Logs {
        area = area.stick_to_bottom(state.log_follow);
    }
    let output = area.show(ui, |ui| match page {
        crate::state::Page::Devices => devices::show(state, ui),
        crate::state::Page::Send => send::show(state, ui),
        crate::state::Page::Queue => queue::show(state, ui),
        crate::state::Page::Receive => receive::show(state, ui),
        crate::state::Page::Clipboard => clipboard::show(state, ui),
        crate::state::Page::Records => records::show(state, ui),
        crate::state::Page::Logs => logs::show(state, ui),
        crate::state::Page::Settings => settings::show(state, ui),
    });
    PageView {
        content_height: output.content_size.y,
        viewport_height: output.inner_rect.height(),
        scroll_offset: output.state.clamped_offset().y,
    }
}

pub fn section_title(ui: &mut egui::Ui, text: &str) {
    ui.add_space(2.0);
    ui.label(RichText::new(text).strong().size(15.0));
}

/// 主按钮：品牌蓝底白字，悬停与按下加深；禁用时改为浅灰底与次要文字色。
pub fn primary_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    ui.scope(|ui| {
        let visuals = &mut ui.style_mut().visuals;
        let fill = if enabled { theme::BRAND } else { theme::BORDER };
        let text_color = if enabled { Color32::WHITE } else { theme::TEXT_SECONDARY };
        paint_primary(&mut visuals.widgets.inactive, fill, text_color);
        if enabled {
            paint_primary(&mut visuals.widgets.hovered, theme::BRAND_DARK, Color32::WHITE);
            paint_primary(&mut visuals.widgets.active, theme::BRAND_DARK, Color32::WHITE);
        } else {
            visuals.disabled_alpha = 1.0;
            paint_primary(&mut visuals.widgets.hovered, fill, text_color);
            paint_primary(&mut visuals.widgets.active, fill, text_color);
        }
        ui.add_enabled(enabled, egui::Button::new(text).corner_radius(CornerRadius::same(6)))
    })
    .inner
}

fn paint_primary(widget: &mut egui::style::WidgetVisuals, fill: Color32, text: Color32) {
    widget.weak_bg_fill = fill;
    widget.bg_fill = fill;
    widget.bg_stroke = Stroke::NONE;
    widget.fg_stroke = Stroke::new(1.0, text);
}

pub fn chip(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::new()
        .fill(color)
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.0).color(Color32::WHITE));
        });
}

pub fn status_chip(ui: &mut egui::Ui, text: &str, kind: StatusKind) {
    let color = match kind {
        StatusKind::Success => theme::SUCCESS,
        StatusKind::Warning => theme::WARNING,
        StatusKind::Danger => theme::DANGER,
        StatusKind::Neutral => theme::TEXT_SECONDARY,
    };
    egui::Frame::new()
        .fill(Color32::from_rgb(245, 247, 250))
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.0).color(color));
        });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusKind {
    Success,
    Warning,
    Danger,
    Neutral,
}

/// 状态栏指示灯：8px 圆点加文字标签，中性态用白色填充加深色描边保证在浅色面板上可见。
pub fn status_dot(ui: &mut egui::Ui, tone: StatusTone, label: &str, tooltip: &str) -> egui::Response {
    let (rect, dot) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
    let center = rect.center();
    let painter = ui.painter();
    match tone {
        StatusTone::Success => {
            painter.circle_filled(center, 4.0, theme::SUCCESS);
        }
        StatusTone::Danger => {
            painter.circle_filled(center, 4.0, theme::DANGER);
        }
        StatusTone::Neutral => {
            painter.circle_filled(center, 4.0, Color32::WHITE);
            painter.circle_stroke(center, 4.0, egui::Stroke::new(1.5, theme::TEXT_SECONDARY));
        }
    }
    let text = ui.label(RichText::new(label).size(11.0).color(theme::TEXT_SECONDARY));
    dot.union(text).on_hover_text(tooltip)
}

pub fn empty_state(ui: &mut egui::Ui, title: &str, hint: &str) {
    ui.add_space(24.0);
    ui.vertical_centered(|ui| {
        ui.label(RichText::new(title).color(theme::TEXT_SECONDARY).size(14.0));
        ui.add_space(4.0);
        ui.label(RichText::new(hint).color(theme::TEXT_SECONDARY).size(12.0));
    });
    ui.add_space(24.0);
}

static PROBE_ENABLED: AtomicBool = AtomicBool::new(false);

/// 控件渲染状态，供无头测试与自检读取。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlState {
    pub text: String,
    pub enabled: bool,
    pub primary: bool,
}

/// 开启控件探针；正常运行时保持关闭，不产生额外记录。
pub fn enable_probe() {
    PROBE_ENABLED.store(true, Ordering::Relaxed);
}

pub fn record_control(ctx: &egui::Context, key: &str, text: &str, enabled: bool) {
    record_control_state(ctx, key, text, enabled, false);
}

/// 记录主按钮状态，供无头测试校验主次层级。
pub fn record_primary_control(ctx: &egui::Context, key: &str, text: &str, enabled: bool) {
    record_control_state(ctx, key, text, enabled, true);
}

fn record_control_state(ctx: &egui::Context, key: &str, text: &str, enabled: bool, primary: bool) {
    if !PROBE_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    ctx.data_mut(|data| {
        data.insert_temp(
            egui::Id::unique(("ui-control", key)),
            ControlState {
                text: text.to_string(),
                enabled,
                primary,
            },
        );
    });
}

pub fn control_state(ctx: &egui::Context, key: &str) -> Option<ControlState> {
    ctx.data(|data| data.get_temp::<ControlState>(egui::Id::unique(("ui-control", key))))
}

pub fn path_label(ui: &mut egui::Ui, path: &std::path::Path) {
    ui.label(
        RichText::new(path.display().to_string())
            .size(12.0)
            .color(theme::TEXT_SECONDARY),
    );
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use bt_api::{Backend, Device, JobSnapshot, JobState, LogLevel, MockBackend, SendItem};
    use bt_core::{Channel, DeviceId, Direction, Record, RecordKind, RecordStatus, SendSource};

    use super::*;
    use crate::state::{Page, ReceiveOutcome, ReceivedEntry, UiState};

    const VIEWPORT: [f32; 2] = [520.0, 220.0];

    fn screen() -> egui::Rect {
        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(VIEWPORT[0], VIEWPORT[1]))
    }

    fn frame_input(time: f64, events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(screen()),
            time: Some(time),
            events,
            ..Default::default()
        }
    }

    fn wheel_event() -> egui::Event {
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -6.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn pointer_event() -> egui::Event {
        egui::Event::PointerMoved(egui::pos2(VIEWPORT[0] / 2.0, VIEWPORT[1] / 2.0))
    }

    fn key_event(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn seeded_state() -> UiState {
        let backend = Arc::new(MockBackend::default());
        let config = backend.config();
        let mut state = UiState::new(backend, None, None, config, bt_platform::SendRequest::default());
        let device_id = DeviceId::parse("AA:BB:CC:DD:EE:01").expect("设备地址合法");
        state.devices = (0..4)
            .map(|index| {
                let mut device = Device::new(device_id, format!("设备 {index}"));
                device.paired = index % 2 == 0;
                device.connected = index == 0;
                device.rssi = Some(-40 - index as i16);
                device.assistant_state = bt_core::AssistantState::Available;
                device
            })
            .collect();
        state.jobs = (0..6)
            .map(|index| JobSnapshot {
                id: bt_api::JobId(index + 1),
                device_id,
                device_name: "设备 0".to_string(),
                item: SendItem::from_source(SendSource::File(PathBuf::from(format!("/tmp/样本-{index}.bin")))),
                channel: Channel::Opp,
                state: JobState::Sending,
                bytes_sent: 1024,
                total_bytes: 4096,
                bps: 2048,
                eta_seconds: Some(3),
                attempts: 1,
                error: None,
                resumable: true,
                created_at: "2026-11-27T10:00:00Z".to_string(),
                updated_at: "2026-11-27T10:00:05Z".to_string(),
            })
            .collect();
        state.records = (0..8)
            .map(|index| {
                let mut record = Record::running(
                    Direction::Send,
                    Channel::Opp,
                    RecordKind::File,
                    format!("样本-{index}.bin"),
                    "2026-11-27T10:00:00Z",
                );
                record.id = index + 1;
                record.device_name = "设备 0".to_string();
                record.status = RecordStatus::Completed;
                record.byte_size = 1024 * (index as u64 + 1);
                record.transferred = record.byte_size;
                record.finished_at = Some("2026-11-27T10:00:10Z".to_string());
                record
            })
            .collect();
        state.receive.completed = (0..6)
            .map(|index| ReceivedEntry {
                name: format!("接收-{index}.bin"),
                path: Some(PathBuf::from(format!("/tmp/接收-{index}.bin"))),
                size: 2048,
                outcome: if index % 3 != 0 {
                    ReceiveOutcome::Completed
                } else {
                    ReceiveOutcome::Failed
                },
                error: None,
                at: "2026-11-27T10:00:00Z".to_string(),
            })
            .collect();
        state.send.items = (0..6)
            .map(|index| SendItem::from_source(SendSource::File(PathBuf::from(format!("/tmp/待发-{index}.bin")))))
            .collect();
        for index in 0..24 {
            state.logs.push(
                LogLevel::Info,
                format!("日志条目 {index}"),
                Some("2026-11-27T10:00:00Z".to_string()),
            );
        }
        state
    }

    fn render(state: &mut UiState, page: Page, ctx: &egui::Context, input: egui::RawInput) -> PageView {
        let mut view = PageView::default();
        let output = ctx.run_ui(input, |ui| {
            state.page = page;
            view = show(page, state, ui);
        });
        output.drop_without_applying_deltas();
        view
    }

    fn settle(ctx: &egui::Context, state: &mut UiState, page: Page, start: f64) -> f64 {
        let mut time = start;
        render(state, page, ctx, frame_input(time, Vec::new()));
        time += 0.016;
        time
    }

    fn primary_button_fills(ctx: &egui::Context, enabled: bool) -> Vec<Color32> {
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            primary_button(ui, "发送待发送项", enabled);
        });
        let fills = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(rect) => Some(rect.fill),
                _ => None,
            })
            .collect();
        output.drop_without_applying_deltas();
        fills
    }

    fn status_dot_circles(ctx: &egui::Context, tone: StatusTone) -> Vec<(Color32, Stroke)> {
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            status_dot(ui, tone, "状态", "说明");
        });
        let circles = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Circle(circle) => Some((circle.fill, circle.stroke)),
                _ => None,
            })
            .collect();
        output.drop_without_applying_deltas();
        circles
    }

    #[test]
    fn every_page_exceeds_small_viewport() {
        let ctx = egui::Context::default();
        crate::theme::apply_theme(&ctx);
        let mut state = seeded_state();
        let mut time = 0.0;
        for page in Page::ALL {
            time = settle(&ctx, &mut state, page, time);
            let view = render(&mut state, page, &ctx, frame_input(time, Vec::new()));
            time += 0.016;
            assert!(
                view.viewport_height > 100.0,
                "页面 {} 视口高度 {} 异常，滚动容器没有占满可用区域",
                page.label(),
                view.viewport_height
            );
            assert!(
                view.content_height > view.viewport_height,
                "页面 {} 内容高度 {} 未超过视口 {}",
                page.label(),
                view.content_height,
                view.viewport_height
            );
        }
    }

    #[test]
    fn wheel_scrolls_settings_page() {
        let ctx = egui::Context::default();
        crate::theme::apply_theme(&ctx);
        let mut state = seeded_state();
        let time = settle(&ctx, &mut state, Page::Settings, 0.0);
        let view = render(
            &mut state,
            Page::Settings,
            &ctx,
            frame_input(time, vec![pointer_event(), wheel_event()]),
        );
        assert!(
            view.scroll_offset > 0.0,
            "设置页滚轮未生效，滚动偏移 {}",
            view.scroll_offset
        );
    }

    #[test]
    fn wheel_scrolls_every_page() {
        let ctx = egui::Context::default();
        crate::theme::apply_theme(&ctx);
        let mut state = seeded_state();
        let mut time = 0.0;
        for page in Page::ALL {
            time = settle(&ctx, &mut state, page, time);
            let view = render(
                &mut state,
                page,
                &ctx,
                frame_input(time, vec![pointer_event(), wheel_event()]),
            );
            time += 0.016;
            assert!(
                view.scroll_offset > 0.0,
                "页面 {} 滚轮未生效，滚动偏移 {}",
                page.label(),
                view.scroll_offset
            );
        }
    }

    #[test]
    fn clear_controls_render_and_disable_when_empty() {
        let ctx = egui::Context::default();
        crate::theme::apply_theme(&ctx);
        enable_probe();
        let mut state = seeded_state();
        let mut time = 0.0;

        time = settle(&ctx, &mut state, Page::Receive, time);
        let receive = control_state(&ctx, "receive-clear").expect("接收页应渲染清空列表按钮");
        assert_eq!(receive.text, "清空列表");
        assert!(receive.enabled, "接收列表非空时清空按钮应可用");
        state.clear_received();
        time = settle(&ctx, &mut state, Page::Receive, time);
        assert!(
            !control_state(&ctx, "receive-clear")
                .expect("接收页应渲染清空列表按钮")
                .enabled,
            "接收列表为空时清空按钮应禁用"
        );

        state.jobs[0].state = JobState::Completed;
        time = settle(&ctx, &mut state, Page::Queue, time);
        let queue = control_state(&ctx, "queue-clear-finished").expect("队列页应渲染清空已完成按钮");
        assert_eq!(queue.text, "清空已完成");
        assert!(queue.enabled, "存在终态任务时清空按钮应可用");
        state.jobs.retain(|job| !job.state.is_terminal());
        time = settle(&ctx, &mut state, Page::Queue, time);
        assert!(
            !control_state(&ctx, "queue-clear-finished")
                .expect("队列页应渲染清空已完成按钮")
                .enabled,
            "没有终态任务时清空按钮应禁用"
        );

        time = settle(&ctx, &mut state, Page::Logs, time);
        let logs = control_state(&ctx, "logs-clear").expect("日志页应渲染清屏按钮");
        assert_eq!(logs.text, "清屏");
        assert!(logs.enabled, "有内存日志时清屏按钮应可用");
        state.clear_logs();
        time = settle(&ctx, &mut state, Page::Logs, time);
        assert!(
            !control_state(&ctx, "logs-clear").expect("日志页应渲染清屏按钮").enabled,
            "内存日志为空时清屏按钮应禁用"
        );
        let _ = time;
    }

    #[test]
    fn send_pending_button_is_primary_and_gated_by_availability() {
        let ctx = egui::Context::default();
        crate::theme::apply_theme(&ctx);
        enable_probe();
        let mut state = seeded_state();
        let mut time = 0.0;

        state.send.selected_device = None;
        time = settle(&ctx, &mut state, Page::Send, time);
        let no_device = control_state(&ctx, "send-pending").expect("发送页应渲染发送按钮");
        assert_eq!(no_device.text, "发送待发送项");
        assert!(!no_device.enabled, "未选设备时发送按钮应禁用");
        assert!(no_device.primary, "发送按钮应为主按钮");
        let empty_name = control_state(&ctx, "send-batch-zip-name").expect("发送页应渲染压缩包名输入框");
        assert_eq!(empty_name.text, "");
        assert!(empty_name.enabled, "压缩包名输入不应依赖设备或发送列表");

        let device = state.devices.first().map(|device| device.id);
        state.send.selected_device = device;
        state.send.items.clear();
        time = settle(&ctx, &mut state, Page::Send, time);
        assert!(
            !control_state(&ctx, "send-pending")
                .expect("发送页应渲染发送按钮")
                .enabled,
            "待发送列表为空时发送按钮应禁用"
        );

        state
            .send
            .items
            .push(SendItem::from_source(SendSource::Text("自检".to_string())));
        time = settle(&ctx, &mut state, Page::Send, time);
        let ready = control_state(&ctx, "send-pending").expect("发送页应渲染发送按钮");
        assert!(ready.enabled, "有设备且有内容时发送按钮应可用");
        assert!(ready.primary, "发送按钮应为主按钮");
        let batch = control_state(&ctx, "send-batch-zip").expect("发送页应渲染批量打包按钮");
        assert!(!batch.primary, "批量打包按钮应保持次要样式");
        assert!(batch.enabled, "有内容时批量打包按钮应可用");
        state.send.batch_zip_name = "交付材料".to_string();
        time = settle(&ctx, &mut state, Page::Send, time);
        let custom_name = control_state(&ctx, "send-batch-zip-name").expect("发送页应渲染压缩包名输入框");
        assert_eq!(custom_name.text, "交付材料", "输入框应显示用户输入的压缩包名");
        assert!(custom_name.enabled, "未打包时压缩包名输入应可用");

        state.send.busy = true;
        time = settle(&ctx, &mut state, Page::Send, time);
        assert!(
            !control_state(&ctx, "send-pending")
                .expect("发送页应渲染发送按钮")
                .enabled,
            "打包期间发送按钮应禁用"
        );
        assert!(
            !control_state(&ctx, "send-batch-zip")
                .expect("发送页应渲染批量打包按钮")
                .enabled,
            "打包期间批量打包按钮应禁用"
        );
        assert!(
            !control_state(&ctx, "send-batch-zip-name")
                .expect("发送页应渲染压缩包名输入框")
                .enabled,
            "打包期间压缩包名输入应禁用"
        );
        let _ = time;
    }

    #[test]
    fn primary_button_paints_brand_fill_and_gray_disabled_fill() {
        let ctx = egui::Context::default();
        crate::theme::apply_theme(&ctx);
        let enabled = primary_button_fills(&ctx, true);
        assert!(enabled.contains(&theme::BRAND), "启用态应填充品牌蓝：{enabled:?}");
        let disabled = primary_button_fills(&ctx, false);
        assert!(disabled.contains(&theme::BORDER), "禁用态应填充浅灰：{disabled:?}");
        assert!(!disabled.contains(&theme::BRAND), "禁用态不得使用品牌蓝");
    }

    #[test]
    fn neutral_status_dot_is_outlined_and_visible_on_light_panel() {
        let ctx = egui::Context::default();
        crate::theme::apply_theme(&ctx);
        let circles = status_dot_circles(&ctx, StatusTone::Neutral);
        let white_fill = circles
            .iter()
            .any(|(fill, stroke)| *fill == Color32::WHITE && stroke.width == 0.0);
        let outline = circles
            .iter()
            .any(|(_, stroke)| stroke.width >= 1.5 && stroke.color == theme::TEXT_SECONDARY);
        assert!(
            white_fill && outline,
            "中性灯应为白色填充加 1.5px 深色描边：{circles:?}"
        );
        assert!(
            !circles.iter().any(|(fill, _)| *fill == theme::BACKGROUND),
            "中性灯不得与浅色面板同色：{circles:?}"
        );
        for (tone, expected) in [
            (StatusTone::Success, theme::SUCCESS),
            (StatusTone::Danger, theme::DANGER),
        ] {
            let circles = status_dot_circles(&ctx, tone);
            assert!(
                circles.iter().any(|(fill, _)| *fill == expected),
                "{tone:?} 灯应保持主题色：{circles:?}"
            );
        }
    }

    #[test]
    fn packaging_busy_disables_list_editing_controls() {
        let ctx = egui::Context::default();
        crate::theme::apply_theme(&ctx);
        enable_probe();
        let mut state = seeded_state();
        let mut time = 0.0;
        time = settle(&ctx, &mut state, Page::Send, time);
        for key in [
            "send-clear",
            "send-remove",
            "send-choose-files",
            "send-choose-folder",
            "send-clipboard-content",
            "send-batch-zip-name",
        ] {
            assert!(
                control_state(&ctx, key).is_some_and(|control| control.enabled),
                "空闲时 {key} 应可用"
            );
        }

        state.send.busy = true;
        time = settle(&ctx, &mut state, Page::Send, time);
        for key in [
            "send-clear",
            "send-remove",
            "send-choose-files",
            "send-choose-folder",
            "send-clipboard-content",
            "send-batch-zip-name",
        ] {
            assert!(
                control_state(&ctx, key).is_some_and(|control| !control.enabled),
                "打包期间 {key} 应禁用"
            );
        }
        let _ = time;
    }

    #[test]
    fn queue_clear_modal_escape_cancels_without_clearing() {
        let ctx = egui::Context::default();
        crate::theme::apply_theme(&ctx);
        let mut state = seeded_state();
        state.jobs[0].state = JobState::Completed;
        state.queue_clear_confirm = true;
        let time = settle(&ctx, &mut state, Page::Queue, 0.0);
        assert!(state.queue_clear_confirm, "无输入时确认弹窗应保持打开");

        render(
            &mut state,
            Page::Queue,
            &ctx,
            frame_input(time, vec![key_event(egui::Key::Escape)]),
        );

        assert!(!state.queue_clear_confirm, "Esc 应关闭清空确认弹窗");
        assert_eq!(state.jobs.len(), 6, "Esc 关闭弹窗不得移除任何任务");
        assert_eq!(state.jobs[0].state, JobState::Completed);
    }
}
