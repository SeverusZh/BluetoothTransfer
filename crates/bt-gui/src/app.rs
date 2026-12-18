//! 主窗口：面板布局、平台事件、窗口状态持久化与对话框。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use bt_api::SharedBackend;
use bt_core::Config;
use eframe::egui::{self, RichText};

use crate::pages;
use crate::state::{NoticeKind, Page, UiState};
use crate::theme;

/// 打开窗口所需的运行期数据。
pub struct GuiRuntime {
    pub backend: SharedBackend,
    pub backend_error: Option<String>,
    pub share_block_reason: Option<String>,
    pub default_config: Config,
    pub data_dir: Option<PathBuf>,
    pub app_paths: Option<bt_app::AppPaths>,
    pub window_file: Option<PathBuf>,
    pub inbox_root: Option<PathBuf>,
    pub own_request: bt_platform::SendRequest,
    pub minimized: bool,
    pub guard: Option<bt_platform::InstanceGuard>,
    pub window_state: bt_platform::WindowState,
}

pub struct BtApp {
    state: UiState,
    guard: Option<bt_platform::InstanceGuard>,
    tray: Option<Box<dyn bt_platform::TrayHandle>>,
    window_file: Option<PathBuf>,
    window_state: bt_platform::WindowState,
    last_window_save: Instant,
    minimized: bool,
    minimized_handled: bool,
    hidden_for_tray: bool,
    allow_exit: bool,
    cleaned: bool,
}

impl BtApp {
    pub fn new(cc: &eframe::CreationContext<'_>, runtime: GuiRuntime) -> Self {
        theme::apply_theme(&cc.egui_ctx);
        let font = theme::install_cjk_font(&cc.egui_ctx);
        let mut state = UiState::new_with_share_block(
            runtime.backend,
            runtime.data_dir.clone(),
            runtime.app_paths,
            runtime.default_config,
            runtime.own_request,
            runtime.share_block_reason,
        );
        state.set_font_report(font);
        if let Some(error) = runtime.backend_error {
            state.set_backend_error(error);
        }
        let menu_state = bt_platform::TrayMenuState {
            integration_installed: state.settings.shell_installed,
        };
        let tray = match bt_platform::platform_tray(menu_state) {
            Ok(handle) => {
                let note = handle.unavailable_reason();
                let active = note.is_none();
                state.set_tray(active, note);
                Some(handle)
            }
            Err(error) => {
                state.set_tray(
                    false,
                    Some(format!("系统托盘不可用：{}；关闭窗口将直接退出", error.message())),
                );
                None
            }
        };
        if let Some(root) = runtime.inbox_root.clone() {
            let inbox = bt_platform::ExternalInbox::new(root);
            state.spawn_task(move || {
                let result = inbox.clean_residue(bt_platform::inbox::RESIDUE_MAX_AGE);
                Box::new(move |state: &mut UiState| match result {
                    Ok(0) => {}
                    Ok(count) => state.logs.info(format!("已清理 {count} 个过期的外部发送残留")),
                    Err(error) => state.logs.warn(format!("清理外部发送残留失败：{}", error.message())),
                })
            });
        }
        state.drain_inbox_now();
        Self {
            state,
            guard: runtime.guard,
            tray,
            window_file: runtime.window_file,
            window_state: runtime.window_state,
            last_window_save: Instant::now(),
            minimized: runtime.minimized,
            minimized_handled: false,
            hidden_for_tray: false,
            allow_exit: false,
            cleaned: false,
        }
    }

    pub fn state(&self) -> &UiState {
        &self.state
    }

    fn poll_platform(&mut self, ctx: &egui::Context) {
        if let Some(guard) = &self.guard {
            while let Ok(message) = guard.messages().try_recv() {
                let request = bt_platform::SendRequest::parse_cli(&message.args);
                self.state.schedule_external(request);
                self.hidden_for_tray = false;
                show_and_focus(ctx);
            }
        }
        if self.state.focus_requested {
            self.state.focus_requested = false;
            self.hidden_for_tray = false;
            show_and_focus(ctx);
        }
        let mut commands = Vec::new();
        if let Some(tray) = &self.tray {
            while let Ok(command) = tray.commands().try_recv() {
                commands.push(command);
            }
            let reason = tray.unavailable_reason();
            match (reason, self.state.tray_active) {
                (Some(reason), true) => {
                    self.state.set_tray(false, Some(reason));
                    if self.hidden_for_tray {
                        self.hidden_for_tray = false;
                        show_and_focus(ctx);
                        self.state.info("系统托盘已中断，主窗口已恢复");
                    }
                }
                (None, false) => {
                    self.state.set_tray(true, None);
                }
                _ => {}
            }
        }
        for command in commands {
            match command {
                bt_platform::TrayCommand::Show => {
                    self.hidden_for_tray = false;
                    show_and_focus(ctx);
                }
                bt_platform::TrayCommand::Hide => {
                    if !self.state.tray_active {
                        continue;
                    }
                    self.save_window_state(ctx);
                    self.hidden_for_tray = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                }
                bt_platform::TrayCommand::Exit => {
                    self.allow_exit = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                bt_platform::TrayCommand::InstallIntegration => self.state.install_shell(),
                bt_platform::TrayCommand::UninstallIntegration => self.state.uninstall_shell(),
            }
        }

        if !self.minimized_handled {
            self.minimized_handled = true;
            if self.minimized && self.state.tray_active {
                self.hidden_for_tray = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
        }

        if ctx.input(|input| input.viewport().close_requested()) {
            if self.allow_exit {
                return;
            }
            if self.state.tray_active && self.state.config.close_to_tray {
                self.save_window_state(ctx);
                self.hidden_for_tray = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.state.info("已隐藏到系统托盘，可从托盘菜单退出");
            } else {
                self.allow_exit = true;
            }
        }

        if self.last_window_save.elapsed() >= Duration::from_secs(2) {
            self.last_window_save = Instant::now();
            self.save_window_state(ctx);
        }
    }

    fn save_window_state(&mut self, ctx: &egui::Context) {
        let Some(path) = &self.window_file else {
            return;
        };
        let info = ctx.input(|input| {
            let viewport = input.viewport();
            (viewport.outer_rect, viewport.inner_rect, viewport.maximized)
        });
        if let Some(outer) = info.0 {
            self.window_state.x = outer.min.x;
            self.window_state.y = outer.min.y;
            self.window_state.width = outer.width();
            self.window_state.height = outer.height();
        } else if let Some(inner) = info.1 {
            self.window_state.width = inner.width();
            self.window_state.height = inner.height();
        }
        if let Some(maximized) = info.2 {
            self.window_state.maximized = maximized;
        }
        let _ = self.window_state.save(path);
    }

    fn request_repaint_if_needed(&self, ctx: &egui::Context) {
        let busy = self.state.scanning
            || self.state.receive.listening
            || self
                .state
                .jobs
                .iter()
                .any(|job| job.state.is_running() || job.state == bt_api::JobState::Queued)
            || self.state.send.busy;
        let busy = busy || self.state.share.sharing_active();
        if busy {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }
}

impl eframe::App for BtApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.state.poll();
        self.poll_platform(ctx);
        // 隐藏到托盘后仍需轮询托盘命令、二次启动消息与后台任务。
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let dropped: Vec<PathBuf> = ctx.input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                .map(|file| file.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            self.state.add_paths(dropped);
            self.hidden_for_tray = false;
            show_and_focus(&ctx);
        }
        show_chrome(&mut self.state, ui);
        show_pairing_dialog(&mut self.state, &ctx);
        self.request_repaint_if_needed(&ctx);
    }
}

impl Drop for BtApp {
    fn drop(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        self.state.backend().shutdown();
        self.state.cleanup_temp_files();
        self.state.logs.flush();
        self.tray.take();
    }
}

/// 根面板布局；自检复用同一路径，保证无窗口也能覆盖全部页面。
pub fn show_chrome(state: &mut UiState, ui: &mut egui::Ui) {
    egui::Panel::top("app-top").show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            ui.label(RichText::new("蓝牙传输").strong().size(18.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if state.scanning {
                    ui.spinner();
                    ui.label("扫描中");
                }
                if state.receive.listening {
                    ui.label(RichText::new("接收中").color(theme::SUCCESS));
                }
                if state.tray_active {
                    ui.label(RichText::new("托盘已启用").size(11.0).color(theme::TEXT_SECONDARY));
                } else {
                    ui.label(RichText::new("托盘不可用").size(11.0).color(theme::TEXT_SECONDARY));
                }
            });
        });
    });
    show_status_bar(state, ui);
    egui::Panel::left("app-nav")
        .default_size(128.0)
        .resizable(false)
        .show(ui, |ui| {
            ui.add_space(6.0);
            for page in Page::ALL {
                let selected = state.page == page;
                if ui
                    .add_sized(
                        [ui.available_width(), 30.0],
                        egui::Button::new(page.label()).selected(selected),
                    )
                    .clicked()
                {
                    state.page(page);
                }
            }
        });
    egui::CentralPanel::default().show(ui, |ui| {
        pages::show(state.page, state, ui);
    });
    let ctx = ui.ctx().clone();
    pages::clipboard::show_alert(state, &ctx);
}

/// 底部状态栏：左侧 10 个指示灯，中间最近消息与关闭按钮，右侧版本号；窄窗口按行换行。
fn show_status_bar(state: &mut UiState, ui: &mut egui::Ui) {
    let snapshot = state.status_snapshot();
    egui::Panel::bottom("app-status").show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
            for (key, indicator) in snapshot.entries() {
                pages::status_dot(ui, indicator.tone, indicator.label, &indicator.tooltip);
                pages::record_control(ui.ctx(), key, indicator.label, true);
            }
            ui.separator();
            let (message, color) = match &state.notice {
                Some(notice) => (
                    notice.text.clone(),
                    match notice.kind {
                        NoticeKind::Info => theme::TEXT_SECONDARY,
                        NoticeKind::Warn => theme::WARNING,
                        NoticeKind::Error => theme::DANGER,
                    },
                ),
                None => (state.status.clone(), theme::TEXT_SECONDARY),
            };
            let has_notice = state.notice.is_some();
            pages::record_control(ui.ctx(), "status-message", &message, true);
            let remaining = (ui.max_rect().right() - ui.next_widget_position().x).max(80.0);
            let reserved = if has_notice { 80.0 } else { 56.0 };
            let message_width = (remaining - reserved).max(80.0);
            ui.add_sized(
                [message_width, 16.0],
                egui::Label::new(RichText::new(&message).size(11.0).color(color)).truncate(),
            )
            .on_hover_text(&message);
            if has_notice {
                let dismiss = ui
                    .scope(|ui| {
                        ui.spacing_mut().button_padding = egui::vec2(2.0, 2.0);
                        ui.add_sized(
                            [16.0, 16.0],
                            egui::Button::new(RichText::new("×").size(12.0)).frame(false),
                        )
                    })
                    .inner;
                pages::record_control(ui.ctx(), "notice-dismiss", "×", true);
                if dismiss
                    .on_hover_text("关闭最近消息；错误消息会保留到被新消息取代或手动关闭")
                    .clicked()
                {
                    state.dismiss_notice();
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                        .size(11.0)
                        .color(theme::TEXT_SECONDARY),
                );
            });
        });
    });
}

/// 配对确认、PIN 与匹配口令对话框。
pub fn show_pairing_dialog(state: &mut UiState, ctx: &egui::Context) {
    let Some(pairing) = state.pairing.clone() else {
        return;
    };
    let mut pin = state.pin_input.clone();
    let response = egui::Modal::new(egui::Id::unique("pairing-dialog")).show(ctx, |ui| {
        ui.set_width(400.0);
        ui.label(RichText::new("配对请求").strong().size(15.0));
        ui.add_space(4.0);
        ui.label(format!("设备 {}  {}", pairing.device.label(), pairing.device.id));
        ui.add_space(6.0);
        match pairing.kind {
            bt_api::PinPromptKind::Confirm => {
                ui.label("请确认设备两端显示的配对请求一致。");
            }
            bt_api::PinPromptKind::Passkey(code) => {
                ui.label(format!("对端显示的口令：{code:06}"));
                ui.label("核对一致后再允许。");
            }
            bt_api::PinPromptKind::Pin => {
                ui.label("输入对端显示的 PIN：");
                ui.add(egui::TextEdit::singleline(&mut pin).password(true).desired_width(180.0));
                ui.label(
                    RichText::new("PIN 只用于本次配对，不写入日志与记录")
                        .size(11.0)
                        .color(theme::TEXT_SECONDARY),
                );
            }
        }
        ui.add_space(10.0);
        let pin_ready = !matches!(pairing.kind, bt_api::PinPromptKind::Pin) || !pin.trim().is_empty();
        ui.horizontal(|ui| {
            let accept = ui.add_enabled(pin_ready, egui::Button::new("允许")).clicked();
            let reject = ui.button("拒绝").clicked();
            (accept, reject)
        })
        .inner
    });
    state.pin_input = pin;
    let (accept, reject) = response.inner;
    if accept {
        state.answer_pairing(true);
    } else if reject {
        state.answer_pairing(false);
    }
}

/// 自检入口：把根面板渲染到临时 Context，不创建窗口。
pub fn render_headless(state: &mut UiState, ctx: &egui::Context) {
    let input = egui::RawInput::default();
    let output = ctx.run_ui(input, |ui| {
        show_chrome(state, ui);
    });
    output.drop_without_applying_deltas();
}

fn show_and_focus(ctx: &egui::Context) {
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bt_api::{Backend, JobId, JobSnapshot, JobState, MockBackend, SendItem};

    use super::*;
    use crate::state::{Notice, NoticeKind, UiState, NOTICE_WARN_TTL};

    fn headless_state() -> UiState {
        let backend = Arc::new(MockBackend::default());
        let config = backend.config();
        UiState::new(backend, None, None, config, bt_platform::SendRequest::default())
    }

    fn status_text(state: &mut UiState) -> String {
        let ctx = egui::Context::default();
        theme::apply_theme(&ctx);
        pages::enable_probe();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            show_chrome(state, ui);
        });
        output.drop_without_applying_deltas();
        pages::control_state(&ctx, "status-message")
            .expect("状态栏应渲染正文")
            .text
    }

    fn collect_text_shapes(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
        match shape {
            egui::Shape::Text(text) => out.push((text.galley.text().to_owned(), text.visual_bounding_rect())),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_text_shapes(shape, out);
                }
            }
            _ => {}
        }
    }

    fn status_label_rects(state: &mut UiState, viewport: [f32; 2]) -> Vec<(&'static str, egui::Rect)> {
        let ctx = egui::Context::default();
        theme::apply_theme(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(viewport[0], viewport[1]));
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| show_chrome(state, ui),
        );
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_text_shapes(&clipped.shape, &mut texts);
        }
        output.drop_without_applying_deltas();
        let fixed_labels = [
            "后端",
            "助手",
            "接收",
            "扫描",
            "队列",
            "待发送",
            "通知",
            "托盘",
            "日志",
            "最近操作",
        ];
        fixed_labels
            .into_iter()
            .map(|label| {
                let matches: Vec<_> = texts
                    .iter()
                    .filter(|(text, rect)| text.as_str() == label && rect.min.y > viewport[1] - 60.0)
                    .collect();
                assert_eq!(matches.len(), 1, "底栏应只有一个“{label}”标签：{matches:?}");
                (label, matches[0].1)
            })
            .collect()
    }

    #[test]
    fn passkey_dialog_requires_explicit_accept_and_uses_answer_prompt() {
        let ctx = egui::Context::default();
        theme::apply_theme(&ctx);
        pages::enable_probe();
        let device_id = bt_core::DeviceId::parse("AA:BB:CC:DD:EE:01").unwrap();
        let backend = Arc::new(MockBackend::new(vec![bt_api::Device::new(device_id, "对端")]));
        let config = backend.config();
        let mut state = UiState::new(backend.clone(), None, None, config, bt_platform::SendRequest::default());
        backend.set_pair_prompt(bt_api::PinPromptKind::Passkey(123456));
        backend.pair(&device_id).unwrap();
        state.poll();
        assert!(matches!(
            state.pairing.as_ref().map(|pairing| pairing.kind),
            Some(bt_api::PinPromptKind::Passkey(123456))
        ));
        let output = ctx.run_ui(egui::RawInput::default(), |_ui| {
            show_pairing_dialog(&mut state, &ctx);
        });
        output.drop_without_applying_deltas();
        assert!(state.pairing.is_some(), "渲染对话框不得自动接受配对");
        assert!(!backend.has_call("answer_prompt"));
        state.answer_pairing(true);
        assert!(backend.has_call("answer_prompt"));
        assert!(state.pairing.is_none());
    }

    #[test]
    fn dismissing_notice_restores_latest_info_status() {
        let mut state = headless_state();
        state.info("已加入 3 项待发送内容");
        state.warn("路径无效，已忽略");
        assert_eq!(state.status, "已加入 3 项待发送内容", "警告不得覆写常驻状态");
        assert_eq!(status_text(&mut state), "路径无效，已忽略");

        state.dismiss_notice();
        assert_eq!(status_text(&mut state), "已加入 3 项待发送内容");

        let mut fresh = headless_state();
        fresh.warn("路径无效，已忽略");
        fresh.dismiss_notice();
        assert_eq!(status_text(&mut fresh), "就绪");
    }

    #[test]
    fn expired_notice_without_followup_restores_ready_status() {
        let mut state = headless_state();
        state.warn("待发送打包失败");
        let at = state.notice.as_ref().expect("警告消息存在").at;
        state.expire_notice(at + NOTICE_WARN_TTL);

        assert!(state.notice.is_none());
        assert_eq!(status_text(&mut state), "就绪");
    }

    #[test]
    fn expired_notice_reveals_later_info_status() {
        let mut state = headless_state();
        state.warn("待发送打包失败");
        state.info("任务已暂停");
        assert_eq!(status_text(&mut state), "待发送打包失败", "信息消息不覆盖未过期警告");

        let at = state.notice.as_ref().expect("警告消息存在").at;
        state.expire_notice(at + NOTICE_WARN_TTL);
        assert_eq!(status_text(&mut state), "任务已暂停");
    }

    #[test]
    fn status_bar_renders_ten_indicators_with_dismiss_and_without_top_notice() {
        let ctx = egui::Context::default();
        theme::apply_theme(&ctx);
        pages::enable_probe();
        let mut state = headless_state();
        state.notice = Some(Notice::new(NoticeKind::Warn, "测试警告"));
        let base = std::cell::Cell::new(egui::Id::NULL);
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            base.set(ui.scope_id());
            show_chrome(&mut state, ui);
        });
        output.drop_without_applying_deltas();
        let base = base.get();
        assert!(
            egui::PanelState::load(&ctx, base.with("app-status")).is_some(),
            "底部状态栏应渲染"
        );
        assert!(
            egui::PanelState::load(&ctx, base.with("app-notice")).is_none(),
            "顶部提示条不应再渲染"
        );
        let snapshot = state.status_snapshot();
        assert_eq!(snapshot.entries().len(), 10);
        for (key, indicator) in snapshot.entries() {
            let control = pages::control_state(&ctx, key).unwrap_or_else(|| panic!("{key} 未渲染"));
            assert_eq!(control.text, indicator.label, "{key}");
        }
        let dismiss = pages::control_state(&ctx, "notice-dismiss").expect("有消息时应渲染关闭按钮");
        assert_eq!(dismiss.text, "×");
        assert!(dismiss.enabled);
    }

    #[test]
    fn status_bar_indicator_geometry_stays_fixed_when_states_change() {
        for viewport in [[900.0, 600.0], [1200.0, 720.0]] {
            let mut idle = headless_state();
            let idle_rects = status_label_rects(&mut idle, viewport);

            let mut changed = headless_state();
            changed.backend_error = Some("后端初始化失败".to_string());
            let device_id = bt_core::DeviceId::parse("AA:BB:CC:DD:EE:01").unwrap();
            let mut device = bt_api::Device::new(device_id, "测试设备");
            device.assistant_state = bt_core::AssistantState::Unavailable;
            changed.devices.push(device);
            changed.send.selected_device = Some(device_id);
            changed.receive.listening = true;
            changed.receive.last_error = Some("对端中断".to_string());
            changed.scanning = true;
            changed.jobs.push(JobSnapshot {
                id: JobId(1),
                device_id,
                device_name: "测试设备".to_string(),
                item: SendItem::from_source(bt_core::SendSource::Text("内容".to_string())),
                channel: bt_core::Channel::Opp,
                state: JobState::Paused,
                bytes_sent: 0,
                total_bytes: 0,
                bps: 0,
                eta_seconds: None,
                attempts: 1,
                error: None,
                resumable: false,
                created_at: "2026-12-15T00:00:00Z".to_string(),
                updated_at: "2026-12-15T00:00:00Z".to_string(),
            });
            changed.send.busy = true;
            changed.config.notify_enabled = false;
            changed.set_tray(false, Some("托盘宿主不可用".to_string()));
            changed.logs.write_error = Some("磁盘只读".to_string());
            changed.warn("一条较长的状态提示，用于验证消息变化不会挤压底部指示灯");
            let changed_rects = status_label_rects(&mut changed, viewport);

            assert_eq!(
                changed
                    .status_snapshot()
                    .entries()
                    .iter()
                    .map(|(_, indicator)| indicator.label)
                    .collect::<Vec<_>>(),
                idle_rects.iter().map(|(label, _)| *label).collect::<Vec<_>>(),
                "状态切换后指示项名称必须保持不变"
            );
            assert_eq!(
                changed_rects, idle_rects,
                "视口 {viewport:?} 下状态切换不得改变底栏指示灯的尺寸或位置"
            );
        }
    }

    #[test]
    fn share_alert_renders_on_every_page_and_escape_dismisses() {
        let ctx = egui::Context::default();
        theme::apply_theme(&ctx);
        pages::enable_probe();
        let mut state = headless_state();
        let logs_before = state.logs.len();
        for page in Page::ALL {
            state.page = page;
            state.notice = None;
            state.status = "就绪".to_string();
            state.focus_requested = false;
            state.apply_share_event(bt_api::clipboard::ShareEvent::TooLarge {
                sending: true,
                kind: bt_api::clipboard::Kind::Files,
                size: 30 * 1024 * 1024,
                limit: 20 * 1024 * 1024,
                remote: false,
            });
            assert!(state.focus_requested, "超限事件必须请求窗口前置");
            assert!(state.notice.is_none(), "超限弹窗不得占用状态栏消息");
            let first = ctx.run_ui(egui::RawInput::default(), |ui| show_chrome(&mut state, ui));
            first.drop_without_applying_deltas();
            let output = ctx.run_ui(egui::RawInput::default(), |ui| show_chrome(&mut state, ui));
            let mut texts = Vec::new();
            for clipped in &output.shapes {
                collect_text_shapes(&clipped.shape, &mut texts);
            }
            output.drop_without_applying_deltas();
            let close = pages::control_state(&ctx, "share-alert-close").expect("任意页面都应渲染超限弹窗关闭按钮");
            assert_eq!(close.text, "关闭");
            let open = pages::control_state(&ctx, "share-alert-open").expect("任意页面都应渲染前往共享剪贴板按钮");
            assert_eq!(open.text, "前往共享剪贴板");
            assert!(open.primary, "前往共享剪贴板应为主按钮");
            assert!(
                texts.iter().any(|(text, _)| text.contains("剪贴板内容超限")),
                "页面 {} 缺少超限标题",
                page.label()
            );
            assert!(
                texts.iter().any(|(text, _)| text.contains("未发送")
                    && text.contains("超过本机上限")
                    && text.contains("超出 10485760 字节")
                    && text.contains("请在共享剪贴板页")),
                "页面 {} 缺少具体超限说明",
                page.label()
            );
            assert_eq!(
                pages::control_state(&ctx, "status-message")
                    .expect("状态栏消息应渲染")
                    .text,
                "就绪",
                "超限弹窗不得写入状态栏消息"
            );
            assert_eq!(state.logs.len(), logs_before, "超限事件不得写入普通日志");
            let esc = egui::RawInput {
                events: vec![egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            };
            let output = ctx.run_ui(esc, |ui| show_chrome(&mut state, ui));
            output.drop_without_applying_deltas();
            assert!(
                state.share.alert.is_none(),
                "Esc 应关闭超限弹窗（页面 {}）",
                page.label()
            );
        }
        assert_eq!(state.logs.len(), logs_before);
    }

    #[test]
    fn share_too_many_files_alert_renders_and_opens_clipboard_page() {
        let ctx = egui::Context::default();
        theme::apply_theme(&ctx);
        pages::enable_probe();
        let mut state = headless_state();
        state.page = Page::Devices;
        state.apply_share_event(bt_api::clipboard::ShareEvent::TooManyFiles { count: 300, limit: 256 });
        assert!(state.focus_requested, "文件数超限必须请求窗口前置");
        let first = ctx.run_ui(egui::RawInput::default(), |ui| show_chrome(&mut state, ui));
        first.drop_without_applying_deltas();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| show_chrome(&mut state, ui));
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_text_shapes(&clipped.shape, &mut texts);
        }
        output.drop_without_applying_deltas();
        assert!(texts.iter().any(|(text, _)| text.contains("剪贴板文件数量超限")));
        assert!(texts
            .iter()
            .any(|(text, _)| text.contains("文件数量 300 个超过上限 256 个")));
        assert!(texts.iter().any(|(text, _)| text.contains("减少文件数量")));
        let open = pages::control_state(&ctx, "share-alert-open").expect("文件数超限弹窗应提供前往按钮");
        assert_eq!(open.text, "前往共享剪贴板");
        state.open_share_page();
        assert_eq!(state.page, Page::Clipboard);
        assert!(state.share.alert.is_none(), "前往共享页应关闭弹窗");
    }
}
