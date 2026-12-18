//! UiState 的动作方法：所有后端调用集中在此，页面只负责布局与触发。

use std::path::{Path, PathBuf};

use bt_api::{ConfigPatch, ExportFormat, JobState, ReceiveOptions, SendItem};
use bt_core::{BtError, BtErrorKind, DeviceId, Record, SendSource};

use super::*;
use crate::copy::{apply_copy_plan, CopyOutcome};

enum ClipboardPayload {
    Paths(Vec<PathBuf>),
    File { path: PathBuf, display_name: String },
}

fn ensure_temp_dir() -> Result<PathBuf, BtError> {
    let dir = temp_dir();
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

#[cfg(unix)]
fn secure_private_file(path: &Path) -> Result<(), BtError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn secure_private_file(_path: &Path) -> Result<(), BtError> {
    Ok(())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), BtError> {
    std::fs::write(path, bytes)?;
    secure_private_file(path)
}

fn retained_temp_paths(jobs: &[bt_api::JobSnapshot], temp_files: &[PathBuf]) -> Vec<PathBuf> {
    jobs.iter()
        .filter(|job| !job.state.is_terminal() || job.resumable)
        .filter_map(|job| match &job.item.source {
            SendSource::File(path) if temp_files.contains(path) => Some(path.clone()),
            _ => None,
        })
        .collect()
}

/// 重试失败文案：NotFound 多为任务已被移除，仅载荷错误才提示重新打包。
fn retry_not_found_message(error: &BtError) -> &'static str {
    let message = error.message();
    if message.contains("文件不存在") || message.contains("NotFound") {
        "源文件已清理，请重新选择并打包"
    } else {
        "任务不存在，可能已被移除"
    }
}

fn collect_clipboard_payload(clipboard: &dyn bt_platform::Clipboard) -> Result<Option<ClipboardPayload>, BtError> {
    let paths = match clipboard.get_paths() {
        Ok(paths) => paths,
        Err(error) if error.kind() == BtErrorKind::Unsupported => Vec::new(),
        Err(error) => return Err(error),
    };
    if !paths.is_empty() {
        return Ok(Some(ClipboardPayload::Paths(paths)));
    }
    let image = match clipboard.get_image() {
        Ok(image) => image,
        Err(error) if error.kind() == BtErrorKind::Unsupported => None,
        Err(error) => return Err(error),
    };
    if let Some(image) = image {
        let dir = ensure_temp_dir()?;
        let name = format!("剪贴板图片-{}.png", now_stamp());
        let path = dir.join(&name);
        bt_platform::clipboard::save_png(&path, &image)?;
        secure_private_file(&path)?;
        return Ok(Some(ClipboardPayload::File {
            path,
            display_name: name,
        }));
    }
    if let Some(text) = clipboard.get_text()? {
        if !text.trim().is_empty() {
            let dir = ensure_temp_dir()?;
            let name = format!("剪贴板文本-{}.txt", now_stamp());
            let path = dir.join(&name);
            write_private_file(&path, text.as_bytes())?;
            return Ok(Some(ClipboardPayload::File {
                path,
                display_name: name,
            }));
        }
    }
    Ok(None)
}

fn pairing_answer_failure(error: &BtError) -> String {
    match error.kind() {
        BtErrorKind::NotFound => "配对请求已失效，请重新发起配对".to_string(),
        BtErrorKind::Canceled => "配对已取消".to_string(),
        BtErrorKind::Timeout => "配对请求超时，请重试".to_string(),
        BtErrorKind::Busy => "已有配对操作进行中，请先完成或拒绝当前配对".to_string(),
        BtErrorKind::Permission => "配对权限不足，请检查系统蓝牙设置后重试".to_string(),
        _ => "配对操作失败，请确认两端提示后重试".to_string(),
    }
}

impl UiState {
    fn fail_pairing(&mut self, error: &BtError) {
        let text = pairing_answer_failure(error);
        self.logs.error(text.clone());
        self.notice = Some(Notice::new(NoticeKind::Error, text));
    }

    pub fn dismiss_notice(&mut self) {
        self.notice = None;
    }

    pub fn start_scan(&mut self) {
        if self.scanning {
            self.warn("扫描已在进行中");
            return;
        }
        let options = ScanOptions {
            duration_s: Some(self.scan_duration_s.clamp(1, 300)),
            refresh_paired: true,
        };
        match self.backend.start_scan(options) {
            Ok(()) => self.status = "已请求扫描".to_string(),
            Err(error) => self.fail(error),
        }
    }

    pub fn cancel_scan(&mut self) {
        match self.backend.cancel_scan() {
            Ok(()) => self.info("已请求停止扫描"),
            Err(error) => self.fail(error),
        }
    }

    pub fn pair(&mut self, device: &DeviceId) {
        if self.pairing_target.is_some() || self.pairing.is_some() {
            self.warn("已有配对操作正在进行，请先完成或拒绝当前配对");
            return;
        }
        match self.backend.pair(device) {
            Ok(operation) => {
                self.pairing_target = Some(*device);
                self.pairing_operation = Some(operation);
                self.status = "已请求配对，请确认两端提示".to_string();
            }
            Err(error) => {
                self.fail_pairing(&error);
            }
        }
    }

    pub fn answer_pairing(&mut self, accept: bool) {
        let Some(pairing) = self.pairing.clone() else {
            return;
        };
        let pin = self.pin_input.trim().to_string();
        let result = match pairing.kind {
            bt_api::PinPromptKind::Pin if accept => {
                if pin.is_empty() {
                    self.warn("请输入对端显示的 PIN");
                    return;
                }
                self.backend.answer_pin(pairing.request.id, &pin)
            }
            _ => self.backend.answer_prompt(pairing.request.id, accept),
        };
        match result {
            Ok(()) => {
                self.pairing = None;
                self.pin_input.clear();
                if accept {
                    self.info("已允许配对");
                } else {
                    self.pairing_target = None;
                    self.pairing_operation = None;
                    self.info("已拒绝配对");
                }
            }
            Err(error) if error.kind() == BtErrorKind::NotFound => {
                self.pairing = None;
                self.pin_input.clear();
                self.pairing_target = None;
                self.pairing_operation = None;
                self.fail_pairing(&error);
            }
            Err(error) => self.fail_pairing(&error),
        }
    }

    pub fn toggle_favorite(&mut self, device: &bt_api::Device) {
        match self.backend.set_favorite(&device.id, !device.favorite) {
            Ok(()) => self.info(if device.favorite {
                format!("已取消收藏 {}", device.label())
            } else {
                format!("已收藏 {}", device.label())
            }),
            Err(error) => self.fail(error),
        }
    }

    pub fn begin_alias(&mut self, device: &bt_api::Device) {
        self.alias_edit = Some((device.id, device.alias.clone().unwrap_or_default()));
    }

    pub fn cancel_alias(&mut self) {
        self.alias_edit = None;
    }

    pub fn save_alias(&mut self) {
        let Some((device, alias)) = self.alias_edit.clone() else {
            return;
        };
        let trimmed = alias.trim().to_string();
        let value = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.as_str())
        };
        match self.backend.set_alias(&device, value) {
            Ok(()) => {
                self.alias_edit = None;
                self.info(if trimmed.is_empty() {
                    "别名已清除".to_string()
                } else {
                    format!("别名已保存：{trimmed}")
                });
            }
            Err(error) => self.fail(error),
        }
    }

    pub fn detect(&mut self, device: &DeviceId) {
        match self.backend.detect(device) {
            Ok(()) => self.status = "正在探测助手通道".to_string(),
            Err(error) => self.fail(error),
        }
    }

    pub fn open_bluetooth_settings(&mut self) {
        match self.backend.open_bluetooth_settings() {
            Ok(()) => self.info("已请求打开系统蓝牙设置"),
            Err(error) => self.fail(error),
        }
    }

    pub fn set_send_device(&mut self, device: DeviceId) {
        self.send.selected_device = Some(device);
        self.page = Page::Send;
        self.status = "已选择发送目标".to_string();
    }

    pub fn add_paths(&mut self, paths: Vec<PathBuf>) {
        let mut files = Vec::new();
        let mut folders = Vec::new();
        for path in paths {
            if path.is_dir() {
                folders.push(path);
            } else if path.is_file() {
                files.push(path);
            } else {
                self.send
                    .warnings
                    .push(format!("路径不存在，已忽略：{}", path.display()));
            }
        }
        if !files.is_empty() {
            self.add_files(files);
        }
        for folder in folders {
            self.add_folder(folder);
        }
    }

    pub fn add_files(&mut self, paths: Vec<PathBuf>) {
        let mut added = 0usize;
        for path in paths {
            let source = SendSource::File(path.clone());
            if self.send.items.iter().any(|item| item.source == source) {
                continue;
            }
            let mut item = SendItem::from_source(source);
            item.total_bytes = std::fs::metadata(&path).ok().map(|metadata| metadata.len());
            self.send.items.push(item);
            added += 1;
        }
        if added > 0 {
            self.page = Page::Send;
            self.info(format!("已加入 {added} 个文件"));
        }
    }

    pub fn add_folder(&mut self, path: PathBuf) {
        let source = SendSource::Folder(path.clone());
        if self.send.items.iter().any(|item| item.source == source) {
            return;
        }
        self.send.items.push(SendItem::from_source(source));
        self.page = Page::Send;
        self.info(format!("已加入文件夹：{}", path.display()));
    }

    pub fn remove_send_item(&mut self, index: usize) {
        if self.send.busy {
            self.warn("正在打包待发送内容，完成后再修改待发送列表");
            return;
        }
        let temp_path = self.send.items.get(index).and_then(|item| match &item.source {
            SendSource::File(path) if is_own_temp_file(path) => Some(path.clone()),
            _ => None,
        });
        if let Some(path) = temp_path {
            self.discard_temp_file(&path);
        }
        if index < self.send.items.len() {
            self.send.items.remove(index);
        }
    }

    pub fn clear_send_items(&mut self) {
        if self.send.busy {
            self.warn("正在打包待发送内容，完成后再修改待发送列表");
            return;
        }
        let temp_paths: Vec<PathBuf> = self
            .send
            .items
            .iter()
            .filter_map(|item| match &item.source {
                SendSource::File(path) if is_own_temp_file(path) => Some(path.clone()),
                _ => None,
            })
            .collect();
        for path in temp_paths {
            self.discard_temp_file(&path);
        }
        self.send.items.clear();
        self.send.warnings.clear();
    }

    fn same_pending_item(sent: &SendItem, current: &SendItem) -> bool {
        sent.source == current.source
            && sent.display_name == current.display_name
            && sent.total_bytes == current.total_bytes
    }

    /// 只移除本次打包快照中的条目与同名警告；打包期间新加入的条目与警告保留。
    fn discard_sent_snapshot(&mut self, snapshot: &[SendItem], warnings: &[String]) {
        let mut pending = snapshot.to_vec();
        let mut temp_paths = Vec::new();
        self.send.items.retain(|item| {
            let Some(index) = pending.iter().position(|sent| Self::same_pending_item(sent, item)) else {
                return true;
            };
            pending.remove(index);
            if let SendSource::File(path) = &item.source {
                if is_own_temp_file(path) {
                    temp_paths.push(path.clone());
                }
            }
            false
        });
        for path in temp_paths {
            self.discard_temp_file(&path);
        }
        let mut remaining = warnings.to_vec();
        self.send
            .warnings
            .retain(|warning| match remaining.iter().position(|entry| entry == warning) {
                Some(index) => {
                    remaining.remove(index);
                    false
                }
                None => true,
            });
    }

    fn discard_temp_file(&mut self, path: &Path) {
        if is_own_temp_file(path) {
            let _ = std::fs::remove_file(path);
        }
        self.temp_files.retain(|entry| entry != path);
    }

    pub fn choose_send_files(&mut self) {
        if self.send.busy {
            self.warn("正在打包待发送内容，完成后再修改待发送列表");
            return;
        }
        self.spawn_task(|| {
            let picked = bt_platform::pick_files("选择要发送的文件");
            Box::new(move |state: &mut UiState| {
                if !picked.paths.is_empty() {
                    state.add_files(picked.paths);
                }
            })
        });
    }

    pub fn choose_settings_receive_dir(&mut self) {
        let start = self.settings.draft.receive_dir.clone();
        self.spawn_task(move || {
            let picked = bt_platform::pick_folder("选择接收文件保存目录", Some(&start));
            Box::new(move |state: &mut UiState| {
                if let Some(path) = picked {
                    state.settings.receive_dir_text = path.display().to_string();
                    state.settings.draft.receive_dir = path;
                }
            })
        });
    }

    pub fn choose_send_folder(&mut self) {
        if self.send.busy {
            self.warn("正在打包待发送内容，完成后再修改待发送列表");
            return;
        }
        self.spawn_task(|| {
            let picked = bt_platform::pick_folder("选择要发送的文件夹", None);
            Box::new(move |state: &mut UiState| {
                if let Some(path) = picked {
                    state.add_folder(path);
                }
            })
        });
    }

    pub fn read_clipboard_text(&mut self) {
        self.spawn_task(|| {
            let clipboard = bt_platform::platform_clipboard();
            let result = clipboard.get_text();
            Box::new(move |state: &mut UiState| match result {
                Ok(Some(text)) if !text.trim().is_empty() => {
                    if !state.send.text.is_empty() {
                        state.send.text.push('\n');
                    }
                    state.send.text.push_str(&text);
                    state.info("已读取剪贴板文本");
                }
                Ok(_) => state.warn("剪贴板里没有可发送的文本"),
                Err(error) => state.fail(error),
            })
        });
    }

    pub fn read_clipboard_content(&mut self) {
        if self.send.busy {
            self.warn("正在打包待发送内容，完成后再修改待发送列表");
            return;
        }
        self.spawn_task(|| {
            let clipboard = bt_platform::platform_clipboard();
            let result = collect_clipboard_payload(clipboard.as_ref());
            Box::new(move |state: &mut UiState| match result {
                Ok(Some(ClipboardPayload::Paths(paths))) => state.add_paths(paths),
                Ok(Some(ClipboardPayload::File { path, display_name })) => {
                    state.temp_files.push(path.clone());
                    state.add_named_file(path, display_name);
                }
                Ok(None) => state.warn("剪贴板里没有可发送的内容"),
                Err(error) => state.fail(error),
            })
        });
    }

    fn add_named_file(&mut self, path: PathBuf, display_name: String) {
        let mut item = SendItem::from_source(SendSource::File(path.clone()));
        item.display_name = display_name;
        item.total_bytes = std::fs::metadata(&path).ok().map(|metadata| metadata.len());
        self.send.items.push(item);
        self.page = Page::Send;
        self.info("已把剪贴板内容加入待发送");
    }

    pub fn send_text(&mut self) {
        let Some(device) = self.send.selected_device else {
            self.warn("请先在设备页选择发送目标");
            return;
        };
        let text = self.send.text.clone();
        if text.trim().is_empty() {
            self.warn("文本为空，未加入队列");
            return;
        }
        let mut item = SendItem::from_source(SendSource::Text(text.clone()));
        item.total_bytes = Some(text.len() as u64);
        let channel = self.send.channel.channel();
        match self.backend.enqueue(&device, vec![item], channel) {
            Ok(ids) => {
                self.send.text.clear();
                self.succeed(format!("文本已加入队列（{} 项）", ids.len()));
            }
            Err(error) => self.fail(error),
        }
    }

    fn normalize_send_file_names(items: &mut [SendItem]) -> Result<(), String> {
        for item in items {
            if matches!(&item.source, SendSource::File(_)) {
                if item.display_name.trim().is_empty() {
                    return Err("文件名不能为空，未加入队列".to_string());
                }
                item.display_name = bt_core::paths::sanitize_file_name(&item.display_name);
            }
        }
        Ok(())
    }

    fn zip_wire_name(name: &str) -> String {
        let name = bt_core::paths::sanitize_file_name(name);
        if name.to_ascii_lowercase().ends_with(".zip") {
            return name;
        }
        let limit = bt_core::paths::MAX_FILE_NAME_CHARS.saturating_sub(4);
        let mut stem: String = name.chars().take(limit).collect();
        stem.push_str(".zip");
        stem
    }

    fn reject_pending_sources(&mut self, items: &[SendItem]) -> bool {
        let Some(paths) = self.app_paths.as_ref() else {
            return true;
        };
        let pending = items.iter().find_map(|item| match &item.source {
            SendSource::File(path) if bt_app::is_pending_source(paths, path) => Some(path.clone()),
            _ => None,
        });
        let Some(path) = pending else {
            return true;
        };
        self.fail(BtError::invalid(format!(
            "源文件位于待续传目录 pending/：{}；请把源文件移出该目录后再发送，该目录只存放本应用生成的待续传载荷",
            path.display()
        )));
        false
    }

    pub fn send_pending(&mut self) {
        if self.send.busy {
            return;
        }
        let Some(device) = self.send.selected_device else {
            self.warn("请先在设备页选择发送目标");
            return;
        };
        if self.send.items.is_empty() {
            self.warn("待发送列表为空");
            return;
        }
        if let Err(message) = Self::normalize_send_file_names(&mut self.send.items) {
            self.warn(message);
            return;
        }
        let items = self.send.items.clone();
        if !self.reject_pending_sources(&items) {
            return;
        }
        let channel = self.send.channel.channel();
        let zip_single = self.send.zip_single;
        if zip_single && items.len() > 1 {
            self.warn("单文件 zip 只对单个文件生效，本次按原样发送");
        }
        if zip_single && items.len() == 1 {
            if let SendSource::File(source_path) = &items[0].source {
                let Some(paths) = self.app_paths.clone() else {
                    self.warn("无法确定应用数据目录，单文件 zip 不可用");
                    return;
                };
                let wire_name = Self::zip_wire_name(&items[0].display_name);
                let source = source_path.clone();
                let snapshot = items.clone();
                let warnings = self.send.warnings.clone();
                let backend = self.backend.clone();
                self.send.busy = true;
                self.spawn_task(move || {
                    let mut archive = None;
                    let result = (|| -> Result<(Vec<bt_api::JobId>, PathBuf), BtError> {
                        let packed = bt_app::pack_zip_file_in(&paths, &source)?;
                        archive = Some(packed.path.clone());
                        let size = std::fs::metadata(&packed.path)
                            .map_err(|error| BtError::storage(format!("读取 zip 失败：{error}")))?
                            .len();
                        let produced = packed.owned;
                        let mut item = SendItem::from_source(SendSource::File(packed.path.clone()));
                        item.display_name = wire_name;
                        item.total_bytes = Some(size);
                        item.produced = produced;
                        let ids = backend.enqueue(&device, vec![item], channel)?;
                        Ok((ids, packed.path))
                    })();
                    if result.is_err() {
                        if let Some(path) = archive {
                            bt_app::settle_owned_payload(&paths, &path);
                        }
                    }
                    Box::new(move |state: &mut UiState| {
                        state.send.busy = false;
                        match result {
                            Ok((ids, archive)) => {
                                for id in &ids {
                                    state.zip_payloads.insert(*id, archive.clone());
                                }
                                for id in &ids {
                                    let terminal =
                                        state.jobs.iter().any(|job| job.id == *id && job.state.is_terminal());
                                    if terminal {
                                        state.settle_zip_payload(*id);
                                    }
                                }
                                state.discard_sent_snapshot(&snapshot, &warnings);
                                state.succeed("已打包为 zip 并加入队列");
                            }
                            Err(error) => state.fail(error),
                        }
                    })
                });
                return;
            }
            self.warn("文件夹发送时会自动打包，单文件 zip 仅对单个文件生效");
        }
        match self.backend.enqueue(&device, items, channel) {
            Ok(ids) => {
                self.send.items.clear();
                self.send.warnings.clear();
                self.succeed(format!("已加入队列（{} 项）", ids.len()));
            }
            Err(error) => self.fail(error),
        }
    }

    /// 把待发送列表整体打包为一个 zip，作为单个任务入队。
    pub fn send_pending_as_zip(&mut self) {
        if self.send.busy {
            return;
        }
        let Some(device) = self.send.selected_device else {
            self.warn("请先在设备页选择发送目标");
            return;
        };
        if self.send.items.is_empty() {
            self.warn("待发送列表为空");
            return;
        }
        if let Err(message) = Self::normalize_send_file_names(&mut self.send.items) {
            self.warn(message);
            return;
        }
        let items = self.send.items.clone();
        if !self.reject_pending_sources(&items) {
            return;
        }
        let Some(paths) = self.app_paths.clone() else {
            self.warn("无法确定应用数据目录，批量 zip 不可用");
            return;
        };
        let channel = self.send.channel.channel();
        let count = items.len();
        let archive_name = resolved_batch_zip_name(&self.send.batch_zip_name);
        let snapshot = items.clone();
        let warnings = self.send.warnings.clone();
        let backend = self.backend.clone();
        self.send.busy = true;
        self.spawn_task(move || {
            let mut archive = None;
            let result = (|| -> Result<(Vec<bt_api::JobId>, PathBuf), BtError> {
                let packed = bt_app::pack_zip_send_items_in(&paths, &items, &archive_name)?;
                archive = Some(packed.path.clone());
                let size = std::fs::metadata(&packed.path)
                    .map_err(|error| BtError::storage(format!("读取 zip 失败：{error}")))?
                    .len();
                let mut item = SendItem::from_source(SendSource::File(packed.path.clone()));
                item.display_name = packed.display_name;
                item.total_bytes = Some(size);
                item.produced = packed.owned;
                item.recovered = false;
                let ids = backend.enqueue(&device, vec![item], channel)?;
                Ok((ids, packed.path))
            })();
            if result.is_err() {
                if let Some(path) = &archive {
                    bt_app::settle_owned_payload(&paths, path);
                }
            }
            Box::new(move |state: &mut UiState| {
                state.send.busy = false;
                match result {
                    Ok((ids, archive)) => {
                        for id in &ids {
                            state.zip_payloads.insert(*id, archive.clone());
                        }
                        for id in &ids {
                            let terminal = state.jobs.iter().any(|job| job.id == *id && job.state.is_terminal());
                            if terminal {
                                state.settle_zip_payload(*id);
                            }
                        }
                        state.discard_sent_snapshot(&snapshot, &warnings);
                        state.send.batch_zip_name.clear();
                        state.succeed(format!("已打包 {count} 项为 zip 并加入队列"));
                    }
                    Err(error) => state.fail(error),
                }
            })
        });
    }

    pub fn pause_job(&mut self, job: JobId) {
        match self.backend.pause_job(job) {
            Ok(()) => self.info("任务已暂停"),
            Err(error) => self.fail(error),
        }
    }

    pub fn resume_job(&mut self, job: JobId) {
        match self.backend.resume_job(job) {
            Ok(()) => self.info("任务已继续"),
            Err(error) => self.fail(error),
        }
    }

    pub fn cancel_job(&mut self, job: JobId) {
        match self.backend.cancel_job(job) {
            Ok(()) => self.info("已请求取消任务"),
            Err(error) => self.fail(error),
        }
    }

    pub fn cancel_current_job(&mut self) {
        let current = self
            .jobs
            .iter()
            .find(|job| job.state.is_running() || job.state == JobState::Queued)
            .map(|job| job.id);
        match current {
            Some(id) => self.cancel_job(id),
            None => self.warn("没有正在进行的任务"),
        }
    }

    /// 重试前确认本应用生成的载荷仍然存在；引擎直到执行阶段才会发现文件缺失。
    fn produced_payload_missing(&self, job: JobId) -> bool {
        if self.zip_payloads.get(&job).is_some_and(|path| !path.is_file()) {
            return true;
        }
        let Some(entry) = self.jobs.iter().find(|entry| entry.id == job) else {
            return false;
        };
        if !entry.item.produced {
            return false;
        }
        match &entry.item.source {
            SendSource::File(path) => !path.is_file(),
            SendSource::Files(paths) => paths.iter().any(|path| !path.is_file()),
            SendSource::Folder(path) => !path.is_dir(),
            SendSource::Text(_) => false,
        }
    }

    pub fn retry_job(&mut self, job: JobId) {
        if self.produced_payload_missing(job) {
            self.warn("源文件已清理，请重新选择并打包");
            return;
        }
        match self.backend.retry_job(job) {
            Ok(()) => self.info("任务已重新加入队列"),
            Err(error) if error.kind() == BtErrorKind::NotFound => {
                self.warn(retry_not_found_message(&error));
            }
            Err(error) => self.fail(error),
        }
    }

    pub fn remove_job(&mut self, job: JobId) {
        match self.backend.remove_job(job) {
            Ok(()) => {
                self.jobs.retain(|entry| entry.id != job);
                self.settle_zip_payload(job);
                self.info("任务已从队列移除");
            }
            Err(error) => self.fail(error),
        }
    }

    /// 只移除终态任务，正在运行与暂停的任务保留；后端已不存在的任务视为已清除，失败逐条聚合后提示。
    pub fn clear_finished_jobs(&mut self) {
        let finished: Vec<JobId> = self
            .jobs
            .iter()
            .filter(|job| job.state.is_terminal())
            .map(|job| job.id)
            .collect();
        if finished.is_empty() {
            self.warn("没有已结束的任务可清空");
            return;
        }
        let mut removed = 0usize;
        let mut failures = Vec::new();
        for id in finished {
            let cleared = match self.backend.remove_job(id) {
                Ok(()) => true,
                Err(error) if error.kind() == BtErrorKind::NotFound => true,
                Err(error) => {
                    failures.push(format!("{}：{}", id.0, error.message()));
                    false
                }
            };
            if cleared {
                self.jobs.retain(|job| job.id != id);
                self.settle_zip_payload(id);
                removed += 1;
            }
        }
        if failures.is_empty() {
            self.succeed(format!("已移除 {removed} 个已结束任务"));
            return;
        }
        let detail = failures.join("；");
        if removed > 0 {
            self.warn(format!(
                "已移除 {removed} 个已结束任务，{} 个移除失败：{detail}",
                failures.len()
            ));
        } else {
            self.warn(format!("已结束任务移除失败：{detail}"));
        }
    }

    pub fn cancel_all_jobs(&mut self) {
        match self.backend.cancel_all_jobs() {
            Ok(()) => self.info("已请求取消全部任务"),
            Err(error) => self.fail(error),
        }
    }

    pub fn start_receive(&mut self) {
        if self.receive.standalone_running {
            self.receive.last_error = Some("检测到独立的 btrecv 接收进程正在运行，界面接收无法启动".to_string());
            self.fail(BtError::busy(
                "检测到独立的 btrecv 接收进程正在运行，请先关闭它，再启动界面接收",
            ));
            return;
        }
        let options = ReceiveOptions {
            dir: Some(self.config.receive_dir.clone()),
            ask: Some(self.config.receive_ask),
        };
        match self.backend.start_receive(options) {
            Ok(()) => {
                self.receive.listening = true;
                self.receive.last_error = None;
                self.succeed(format!("接收服务已启动，保存到 {}", self.config.receive_dir.display()));
            }
            Err(error) if error.kind() == BtErrorKind::Busy => {
                let message = format!(
                    "接收服务启动失败：{}；请确认没有其它接收进程占用蓝牙服务",
                    error.message()
                );
                self.receive.last_error = Some(message.clone());
                self.fail(BtError::busy(message));
            }
            Err(error) => {
                self.receive.last_error = Some(format!("接收服务启动失败：{}", error.message()));
                self.fail(error);
            }
        }
    }

    pub fn stop_receive(&mut self) {
        match self.backend.stop_receive() {
            Ok(()) => {
                self.receive.listening = false;
                self.info("接收服务已停止");
            }
            Err(error) => self.fail(error),
        }
    }

    pub fn choose_receive_dir(&mut self) {
        let start = self.config.receive_dir.clone();
        self.spawn_task(move || {
            let picked = bt_platform::pick_folder("选择接收文件保存目录", Some(&start));
            Box::new(move |state: &mut UiState| {
                if let Some(path) = picked {
                    state.set_receive_dir(path);
                }
            })
        });
    }

    pub fn set_receive_dir(&mut self, path: PathBuf) {
        let was_pristine = self.settings.draft == self.config;
        let was_listening = self.backend.receive_session().listening;
        if was_listening {
            if let Err(error) = self.backend.stop_receive() {
                self.fail(error);
                return;
            }
        }
        let patch = ConfigPatch {
            receive_dir: Some(path.clone()),
            ..Default::default()
        };
        match self.backend.update_config(patch) {
            Ok(config) => {
                self.config = config.clone();
                if was_pristine {
                    self.settings.draft = config.clone();
                    self.settings.receive_dir_text = config.receive_dir.display().to_string();
                }
                if was_listening {
                    self.start_receive();
                } else {
                    self.succeed(format!("接收目录已保存：{}", path.display()));
                }
            }
            Err(error) => self.fail(error),
        }
    }

    pub fn set_receive_ask(&mut self, ask: bool) {
        let was_pristine = self.settings.draft == self.config;
        let was_listening = self.backend.receive_session().listening;
        if was_listening {
            if let Err(error) = self.backend.stop_receive() {
                self.fail(error);
                return;
            }
        }
        let patch = ConfigPatch {
            receive_ask: Some(ask),
            ..Default::default()
        };
        match self.backend.update_config(patch) {
            Ok(config) => {
                self.config = config.clone();
                if was_pristine {
                    self.settings.draft = config.clone();
                }
                if was_listening {
                    self.start_receive();
                } else {
                    self.succeed(if ask {
                        "已开启每次接收前询问".to_string()
                    } else {
                        "已关闭接收前询问".to_string()
                    });
                }
            }
            Err(error) => self.fail(error),
        }
    }

    /// 只清空本会话列表，已保存文件与记录库不受影响。
    pub fn clear_received(&mut self) {
        let count = self.receive.completed.len();
        if count == 0 {
            return;
        }
        self.receive.completed.clear();
        self.succeed(format!(
            "已清空本会话接收列表（{count} 项）；已落盘文件与记录库不受影响"
        ));
    }

    pub fn answer_receive(&mut self, accept: bool) {
        let Some(ask) = self.receive.pending_ask.take() else {
            return;
        };
        match self.backend.answer_receive_ask(ask.id, accept) {
            Ok(Some(path)) => self.succeed(format!("已接收：{}", path.display())),
            Ok(None) => self.info("已拒绝本次接收"),
            Err(error) => self.fail(error),
        }
    }

    pub fn refresh_receive_probe(&mut self) {
        self.receive.probe_due = Some(Instant::now());
    }

    pub fn mark_filter_dirty(&mut self) {
        self.filter.dirty = true;
    }

    pub fn delete_record(&mut self, id: i64) {
        match self.backend.delete_record(id) {
            Ok(true) => {
                self.records.retain(|record| record.id != id);
                self.refresh_stats();
                self.info("记录已删除");
            }
            Ok(false) => self.warn("记录不存在，可能已被其它操作删除"),
            Err(error) => self.fail(error),
        }
    }

    pub fn confirm_clear_records(&mut self) {
        match self.backend.clear_records() {
            Ok(count) => {
                self.filter.clear_confirm = false;
                self.reload_records();
                self.succeed(format!("已清空 {count} 条记录（含失败记录）"));
            }
            Err(error) => self.fail(error),
        }
    }

    pub fn copy_record(&mut self, record: Record) {
        if record.status == RecordStatus::Running {
            self.warn("记录仍在进行中，完成后才能复制");
            return;
        }
        let backend = self.backend.clone();
        self.spawn_task(move || {
            let outcome = match backend.copy_plan(&[record.id]) {
                Ok(plan) => apply_copy_plan(&plan, &record),
                Err(error) => CopyOutcome::Failure(error.message().to_string()),
            };
            Box::new(move |state: &mut UiState| match outcome {
                CopyOutcome::Success(message) => state.succeed(message),
                CopyOutcome::Failure(message) => state.warn(message),
            })
        });
    }

    pub fn choose_export(&mut self, format: ExportFormat) {
        let backend = self.backend.clone();
        let query = self.record_query(true);
        let extension = format.extension().to_string();
        self.spawn_task(move || {
            let default_name = format!("bluetooth-records-{}.{}", now_date(), extension);
            let picked = bt_platform::save_file("导出传输记录", &default_name, &extension);
            let Some(path) = picked else {
                return Box::new(|_: &mut UiState| {});
            };
            let result = backend.export(query, format, path);
            Box::new(move |state: &mut UiState| match result {
                Ok(summary) => state.succeed(export_message(&summary)),
                Err(error) => state.fail(error),
            })
        });
    }

    pub fn export_diagnostics(&mut self) {
        let default_name = format!("bluetooth-diagnostics-{}.txt", now_date());
        let extra = vec![
            (
                "数据目录",
                self.data_dir
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default(),
            ),
            ("配置", format!("{:?}", self.config)),
            ("设备数", self.devices.len().to_string()),
            ("任务数", self.jobs.len().to_string()),
            ("记录数", self.stats.total.to_string()),
        ];
        let text = self.logs.diagnostics(&extra);
        self.spawn_task(move || {
            let picked = bt_platform::save_file("导出诊断信息", &default_name, "txt");
            let Some(path) = picked else {
                return Box::new(|_: &mut UiState| {});
            };
            let result = std::fs::write(&path, text).map_err(BtError::from);
            Box::new(move |state: &mut UiState| match result {
                Ok(()) => state.succeed(format!("诊断信息已导出：{}", path.display())),
                Err(error) => state.fail(error),
            })
        });
    }

    pub fn open_log_dir(&mut self) {
        let Some(dir) = self.data_dir.as_ref().map(|path| path.join("logs")) else {
            self.warn("日志目录尚未确定");
            return;
        };
        if let Err(error) = bt_platform::open::open_path(&dir) {
            self.fail(error);
        }
    }

    /// 清空内存日志并复位自动滚动；已落盘日志文件保留。
    pub fn clear_logs(&mut self) {
        self.logs.clear();
        self.logs.flush();
        self.log_follow = true;
        let text = "内存日志已清空；已落盘日志文件保留，可在日志目录中查看".to_string();
        self.notice = Some(Notice::new(NoticeKind::Info, text));
    }

    pub fn open_receive_dir(&mut self) {
        if let Err(error) = bt_platform::open::open_path(&self.config.receive_dir) {
            self.fail(error);
        }
    }

    pub fn open_data_dir(&mut self) {
        let Some(dir) = self.data_dir.clone() else {
            self.warn("数据目录尚未确定");
            return;
        };
        if let Err(error) = bt_platform::open::open_path(&dir) {
            self.fail(error);
        }
    }

    pub fn save_settings(&mut self) {
        self.settings.draft.receive_dir = PathBuf::from(self.settings.receive_dir_text.trim());
        let draft = self.settings.draft.clone();
        if let Err(error) = draft.validate() {
            self.fail(error);
            return;
        }
        let patch = Self::config_patch(&draft);
        let old_dir = self.config.receive_dir.clone();
        let old_ask = self.config.receive_ask;
        match self.backend.update_config(patch) {
            Ok(config) => {
                self.config = config.clone();
                self.settings.draft = config.clone();
                self.settings.receive_dir_text = config.receive_dir.display().to_string();
                let receive_changed = config.receive_dir != old_dir || config.receive_ask != old_ask;
                if receive_changed && self.receive.listening {
                    if let Err(error) = self.backend.stop_receive() {
                        self.fail(error);
                        return;
                    }
                    self.start_receive();
                }
                self.succeed("设置已保存");
            }
            Err(error) => self.fail(error),
        }
    }

    fn config_patch(draft: &Config) -> ConfigPatch {
        ConfigPatch {
            opp_chunk_size: Some(draft.opp_chunk_size),
            opp_connect_timeout_s: Some(draft.opp_connect_timeout_s),
            opp_send_idle_timeout_s: Some(draft.opp_send_idle_timeout_s),
            opp_retry_count: Some(draft.opp_retry_count),
            opp_retry_delay_s: Some(draft.opp_retry_delay_s),
            opp_protection: Some(draft.opp_protection),
            opp_name_bom: Some(draft.opp_name_bom),
            assistant_chunk_size: Some(draft.assistant_chunk_size),
            push_text_file_name: Some(draft.push_text_file_name.clone()),
            receive_dir: Some(draft.receive_dir.clone()),
            receive_ask: Some(draft.receive_ask),
            mode: Some(draft.mode),
            notify_enabled: Some(draft.notify_enabled),
            close_to_tray: Some(draft.close_to_tray),
        }
    }

    pub fn reset_settings(&mut self) {
        self.settings.draft = self.default_config.clone();
        self.settings.receive_dir_text = self.default_config.receive_dir.display().to_string();
        self.info("已恢复默认值，点击保存后生效");
    }

    pub fn set_auth_password(&mut self) {
        let password = self.settings.auth_input.clone();
        if password.is_empty() {
            self.warn("认证密码为空，未设置");
            return;
        }
        match self.backend.set_auth_password(Some(&password)) {
            Ok(()) => {
                self.settings.auth_input.clear();
                self.settings.auth_set = true;
                self.succeed("认证密码已设置，输入框与配置文件都不会保留明文");
            }
            Err(error) => self.fail(error),
        }
    }

    pub fn clear_auth_password(&mut self) {
        match self.backend.set_auth_password(None) {
            Ok(()) => {
                self.settings.auth_input.clear();
                self.settings.auth_set = false;
                self.info("认证密码已清除");
            }
            Err(error) => self.fail(error),
        }
    }

    pub fn run_selftest(&mut self) {
        let backend = self.backend.clone();
        self.spawn_task(move || {
            let result = backend.selftest();
            Box::new(move |state: &mut UiState| match result {
                Ok(report) => {
                    let passed = report.passed();
                    let failed: Vec<String> = report.failed_names().iter().map(|name| name.to_string()).collect();
                    state.settings.selftest_report = Some(report);
                    if passed {
                        state.succeed("后端自检全部通过");
                    } else {
                        state.warn(format!("后端自检未通过：{}", failed.join("、")));
                    }
                }
                Err(error) => state.fail(error),
            })
        });
    }

    pub fn choose_migration_root(&mut self) {
        self.spawn_task(|| {
            let picked = bt_platform::pick_folder("选择旧版本数据目录", None);
            Box::new(move |state: &mut UiState| {
                if let Some(path) = picked {
                    state.settings.migration_root = path.display().to_string();
                }
            })
        });
    }

    pub fn run_migration(&mut self) {
        let root = PathBuf::from(self.settings.migration_root.trim());
        if root.as_os_str().is_empty() {
            self.warn("请先选择旧版本数据目录");
            return;
        }
        if !root.is_dir() {
            self.warn(format!("旧数据目录不存在：{}", root.display()));
            return;
        }
        let backend = self.backend.clone();
        let dry_run = self.settings.migration_dry_run;
        self.settings.busy = true;
        self.spawn_task(move || {
            let options = MigrateOptions {
                legacy_root: root,
                target_dir: None,
                dry_run,
            };
            let result = backend.migrate_legacy(options);
            Box::new(move |state: &mut UiState| {
                state.settings.busy = false;
                match result {
                    Ok(report) => {
                        let summary = format!(
                            "迁移{}：记录 {} 条，配置 {}，文件 {} 个，跳过 {}",
                            if report.dry_run { "预演" } else { "完成" },
                            report.imported_records,
                            if report.imported_config {
                                "已导入"
                            } else {
                                "未导入"
                            },
                            report.copied_files,
                            report.skipped
                        );
                        state.settings.migration_report = Some(report);
                        state.reload_records();
                        state.succeed(summary);
                    }
                    Err(error) => state.fail(error),
                }
            })
        });
    }

    pub fn install_shell(&mut self) {
        self.spawn_task(|| {
            let shell = bt_platform::platform_shell();
            let result = shell.install();
            Box::new(move |state: &mut UiState| {
                state.settings.shell_installed = bt_platform::platform_shell().is_installed();
                match result {
                    Ok(report) => {
                        if report.warnings.is_empty() {
                            state.succeed(report.summary);
                        } else {
                            state.notice = Some(Notice::new(
                                NoticeKind::Info,
                                format!("{}；{}", report.summary, report.warnings.join("；")),
                            ));
                            state.status = report.summary;
                        }
                    }
                    Err(error) => state.fail(error),
                }
            })
        });
    }

    pub fn uninstall_shell(&mut self) {
        self.spawn_task(|| {
            let shell = bt_platform::platform_shell();
            let result = shell.uninstall();
            Box::new(move |state: &mut UiState| {
                state.settings.shell_installed = bt_platform::platform_shell().is_installed();
                match result {
                    Ok(report) => state.succeed(report.summary),
                    Err(error) => state.fail(error),
                }
            })
        });
    }

    pub fn toggle_autostart(&mut self) {
        let autostart = bt_platform::platform_autostart();
        if autostart.is_enabled() {
            match autostart.disable() {
                Ok(()) => {
                    self.settings.autostart_enabled = false;
                    self.info("已关闭开机自启");
                }
                Err(error) => self.autostart_failed("关闭", error),
            }
            return;
        }
        let exe = match bt_platform::shell::current_exe() {
            Ok(exe) => exe,
            Err(error) => {
                self.autostart_failed("开启", error);
                return;
            }
        };
        let entry = bt_platform::AutostartEntry::new(exe).with_args(vec!["--minimized".to_string()]);
        match autostart.enable(&entry) {
            Ok(()) => {
                self.settings.autostart_enabled = true;
                self.info("已开启开机自启（最小化到托盘）");
            }
            Err(error) => self.autostart_failed("开启", error),
        }
    }

    fn autostart_failed(&mut self, action: &str, error: BtError) {
        self.warn(format!(
            "开机自启{action}失败：{}；请检查当前用户对配置目录或自启项的写入权限后重试",
            error.message()
        ));
    }

    pub fn cleanup_temp_files(&mut self) {
        // 可续传任务仍引用这些临时载荷，退出时保留。
        let retained = retained_temp_paths(&self.jobs, &self.temp_files);
        for path in self.temp_files.drain(..) {
            if retained.contains(&path) {
                continue;
            }
            if is_own_temp_file(&path) {
                let _ = std::fs::remove_file(path);
            }
        }
        let dir = temp_dir();
        if dir.starts_with(std::env::temp_dir()) {
            let _ = std::fs::remove_dir(&dir);
        }
    }
}

pub fn temp_dir() -> PathBuf {
    bt_core::paths::app_temp_dir()
}

pub(super) fn is_own_temp_file(path: &std::path::Path) -> bool {
    let dir = temp_dir();
    path.starts_with(&dir) && path.is_file()
}

fn default_batch_zip_name() -> String {
    format!("待发送内容-{}.zip", now_stamp())
}

fn resolved_batch_zip_name(input: &str) -> String {
    let input = input.trim();
    if input.is_empty() {
        default_batch_zip_name()
    } else {
        input.to_string()
    }
}

fn now_stamp() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!(
        "{}-{}-{}",
        std::process::id(),
        nanos,
        COUNTER.fetch_add(1, Ordering::SeqCst)
    )
}

fn now_date() -> String {
    let value = bt_core::now_rfc3339();
    value.chars().take(10).collect()
}

fn export_message(summary: &bt_api::ExportSummary) -> String {
    format!(
        "已导出 {} 条记录到 {}（{} 字节）",
        summary.rows,
        summary.path.display(),
        summary.bytes
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use bt_api::Backend;
    use bt_platform::{Clipboard, ClipboardContent, ClipboardImage};
    use std::path::PathBuf;
    use std::sync::Arc;

    fn headless_state() -> (UiState, Arc<bt_api::MockBackend>) {
        let backend = Arc::new(bt_api::MockBackend::default());
        let config = backend.config();
        let state = UiState::new(backend.clone(), None, None, config, bt_platform::SendRequest::default());
        (state, backend)
    }

    struct FakeClipboard {
        paths: Vec<PathBuf>,
        text: Option<String>,
        image: Option<ClipboardImage>,
    }

    impl Clipboard for FakeClipboard {
        fn set(&self, _content: ClipboardContent) -> Result<(), BtError> {
            Ok(())
        }

        fn get_text(&self) -> Result<Option<String>, BtError> {
            Ok(self.text.clone())
        }

        fn get_image(&self) -> Result<Option<ClipboardImage>, BtError> {
            Ok(self.image.clone())
        }

        fn get_paths(&self) -> Result<Vec<PathBuf>, BtError> {
            Ok(self.paths.clone())
        }
    }

    fn pixel_image() -> ClipboardImage {
        ClipboardImage {
            width: 1,
            height: 1,
            rgba: vec![255, 0, 0, 255],
        }
    }

    #[test]
    fn file_display_name_is_normalized_before_send() {
        let mut items = vec![SendItem::from_source(SendSource::File(PathBuf::from("a/b.txt")))];
        items[0].display_name = "../renamed.txt".into();
        UiState::normalize_send_file_names(&mut items).unwrap();
        assert_eq!(items[0].display_name, "renamed.txt");

        items[0].display_name = "   ".into();
        assert!(UiState::normalize_send_file_names(&mut items).is_err());
    }

    #[test]
    fn zip_wire_name_keeps_a_zip_suffix() {
        assert_eq!(UiState::zip_wire_name("renamed.txt"), "renamed.txt.zip");
        assert_eq!(UiState::zip_wire_name("renamed.ZIP"), "renamed.ZIP");
    }

    #[test]
    fn zip_wire_name_reserves_suffix_for_long_names() {
        let name = UiState::zip_wire_name(&"a".repeat(bt_core::paths::MAX_FILE_NAME_CHARS));
        assert!(name.ends_with(".zip"));
        assert_eq!(name.chars().count(), bt_core::paths::MAX_FILE_NAME_CHARS);
    }

    #[test]
    fn clipboard_paths_take_priority() {
        let paths = vec![PathBuf::from("a/b.txt")];
        let clipboard = FakeClipboard {
            paths: paths.clone(),
            text: Some("ignored".into()),
            image: Some(pixel_image()),
        };
        match collect_clipboard_payload(&clipboard).unwrap() {
            Some(ClipboardPayload::Paths(actual)) => assert_eq!(actual, paths),
            _ => panic!("剪贴板文件列表应优先"),
        }
    }

    #[test]
    fn clipboard_text_is_written_as_txt_file() {
        let clipboard = FakeClipboard {
            paths: Vec::new(),
            text: Some("剪贴板文本".into()),
            image: None,
        };
        match collect_clipboard_payload(&clipboard).unwrap() {
            Some(ClipboardPayload::File { path, display_name }) => {
                assert!(display_name.ends_with(".txt"));
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "剪贴板文本");
                let _ = std::fs::remove_file(path);
            }
            _ => panic!("剪贴板文本应生成 txt 文件"),
        }
    }

    #[test]
    fn clipboard_image_is_written_as_png_file() {
        let clipboard = FakeClipboard {
            paths: Vec::new(),
            text: Some("ignored".into()),
            image: Some(pixel_image()),
        };
        match collect_clipboard_payload(&clipboard).unwrap() {
            Some(ClipboardPayload::File { path, display_name }) => {
                assert!(display_name.ends_with(".png"));
                assert!(std::fs::read(&path).unwrap().starts_with(&[0x89, b'P', b'N', b'G']));
                let _ = std::fs::remove_file(path);
            }
            _ => panic!("剪贴板图片应生成 png 文件"),
        }
    }

    #[test]
    fn empty_clipboard_yields_nothing() {
        let clipboard = FakeClipboard {
            paths: Vec::new(),
            text: Some("   ".into()),
            image: None,
        };
        assert!(collect_clipboard_payload(&clipboard).unwrap().is_none());
    }

    struct ErrorClipboard;

    impl Clipboard for ErrorClipboard {
        fn set(&self, _content: ClipboardContent) -> Result<(), BtError> {
            Ok(())
        }

        fn get_text(&self) -> Result<Option<String>, BtError> {
            Ok(None)
        }

        fn get_image(&self) -> Result<Option<ClipboardImage>, BtError> {
            Ok(None)
        }

        fn get_paths(&self) -> Result<Vec<PathBuf>, BtError> {
            Err(BtError::new(BtErrorKind::Io, "读取剪贴板失败"))
        }
    }

    #[test]
    fn clipboard_io_error_is_reported() {
        assert!(collect_clipboard_payload(&ErrorClipboard).is_err());
    }

    fn job_snapshot(state: JobState, resumable: bool, path: &Path) -> bt_api::JobSnapshot {
        bt_api::JobSnapshot {
            id: bt_api::JobId(1),
            device_id: DeviceId::parse("AA:BB:CC:00:11:22").unwrap(),
            device_name: "Peer".into(),
            item: SendItem::from_source(SendSource::File(path.to_path_buf())),
            channel: bt_core::Channel::Opp,
            state,
            bytes_sent: 0,
            total_bytes: 0,
            bps: 0,
            eta_seconds: None,
            attempts: 1,
            error: None,
            resumable,
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
        }
    }

    #[test]
    fn resumable_jobs_keep_temporary_payloads() {
        let dir = ensure_temp_dir().unwrap();
        let path = dir.join(format!("retain-{}.txt", now_stamp()));
        write_private_file(&path, b"x").unwrap();
        let temp_files = vec![path.clone()];

        assert!(retained_temp_paths(&[job_snapshot(JobState::Paused, false, &path)], &temp_files).contains(&path));
        assert!(!retained_temp_paths(&[job_snapshot(JobState::Completed, false, &path)], &temp_files).contains(&path));
        assert!(retained_temp_paths(&[job_snapshot(JobState::Failed, true, &path)], &temp_files).contains(&path));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn clear_received_empties_only_the_session_list() {
        let (mut state, _) = headless_state();
        state.receive.completed.push(crate::state::ReceivedEntry {
            name: "接收.bin".to_string(),
            path: Some(PathBuf::from("/tmp/接收.bin")),
            size: 1024,
            outcome: crate::state::ReceiveOutcome::Completed,
            error: None,
            at: "2026-12-08T10:00:00Z".to_string(),
        });
        state.clear_received();
        assert!(state.receive.completed.is_empty());
        let notice = state.notice.as_ref().expect("清空后应有提示");
        assert!(notice.text.contains("已落盘文件与记录库不受影响"));
    }

    #[test]
    fn clear_finished_jobs_removes_terminal_jobs_and_keeps_active() {
        let device = DeviceId::parse("AA:BB:CC:DD:EE:01").unwrap();
        let backend = Arc::new(bt_api::MockBackend::new(vec![bt_api::Device::new(device, "Peer")]));
        let items = vec![
            SendItem::from_source(SendSource::Text("一".to_string())),
            SendItem::from_source(SendSource::Text("二".to_string())),
        ];
        let ids = backend.enqueue(&device, items, None).expect("入队成功");
        assert_eq!(ids.len(), 2);
        let config = backend.config();
        let mut state = UiState::new(backend.clone(), None, None, config, bt_platform::SendRequest::default());
        let mut active = state.jobs[0].clone();
        active.id = bt_api::JobId(99);
        active.state = JobState::Paused;
        state.jobs.push(active);

        state.clear_finished_jobs();

        assert_eq!(state.jobs.len(), 1);
        assert_eq!(state.jobs[0].id, bt_api::JobId(99));
        assert_eq!(state.jobs[0].state, JobState::Paused);
        assert!(backend.jobs().is_empty(), "终态任务应从后端移除");
        let notice = state.notice.as_ref().expect("清空后应有提示");
        assert!(notice.text.contains("已移除 2 个已结束任务"));
    }

    #[test]
    fn clear_finished_jobs_keeps_removal_failures_and_aggregates_them() {
        let device = DeviceId::parse("AA:BB:CC:DD:EE:02").unwrap();
        let backend = Arc::new(bt_api::MockBackend::new(vec![bt_api::Device::new(device, "Peer")]));
        let items = vec![
            SendItem::from_source(SendSource::Text("一".to_string())),
            SendItem::from_source(SendSource::Text("二".to_string())),
        ];
        let ids = backend.enqueue(&device, items, None).expect("入队成功");
        backend.pause_job(ids[1]).expect("任务应可暂停");
        let config = backend.config();
        let mut state = UiState::new(backend.clone(), None, None, config, bt_platform::SendRequest::default());
        state
            .jobs
            .iter_mut()
            .find(|job| job.id == ids[1])
            .expect("任务快照存在")
            .state = JobState::Completed;

        state.clear_finished_jobs();

        assert_eq!(state.jobs.len(), 1, "后端拒绝移除的任务应保留");
        assert_eq!(state.jobs[0].id, ids[1]);
        assert_eq!(backend.jobs().len(), 1, "被拒绝的任务应留在后端");
        let notice = state.notice.as_ref().expect("移除失败应有提示");
        assert!(
            notice.text.contains("已移除 1 个已结束任务，1 个移除失败"),
            "{}",
            notice.text
        );
        assert!(notice.text.contains(&ids[1].0.to_string()), "{}", notice.text);
    }

    #[test]
    fn clear_finished_jobs_treats_missing_backend_job_as_removed() {
        let (mut state, _) = headless_state();
        let mut orphan = job_snapshot(JobState::Completed, false, Path::new("/tmp/孤儿.bin"));
        orphan.id = bt_api::JobId(42);
        state.jobs = vec![orphan];

        state.clear_finished_jobs();

        assert!(state.jobs.is_empty(), "后端已不存在的终态任务应从界面移除");
        let notice = state.notice.as_ref().expect("清空后应有提示");
        assert!(notice.text.contains("已移除 1 个已结束任务"), "{}", notice.text);
        assert!(!notice.text.contains("失败"), "{}", notice.text);
    }

    #[test]
    fn clear_finished_jobs_is_idempotent() {
        let device = DeviceId::parse("AA:BB:CC:DD:EE:03").unwrap();
        let backend = Arc::new(bt_api::MockBackend::new(vec![bt_api::Device::new(device, "Peer")]));
        let items = vec![SendItem::from_source(SendSource::Text("一".to_string()))];
        backend.enqueue(&device, items, None).expect("入队成功");
        let config = backend.config();
        let mut state = UiState::new(backend.clone(), None, None, config, bt_platform::SendRequest::default());

        state.clear_finished_jobs();
        assert!(state.jobs.is_empty());
        assert!(backend.jobs().is_empty());
        let calls = backend.take_calls();
        assert!(calls.iter().any(|call| call.method() == "remove_job"));

        state.clear_finished_jobs();

        assert!(state.jobs.is_empty(), "重复清空不应改变界面");
        assert!(backend.jobs().is_empty(), "重复清空不应再次调用后端移除");
        assert!(!backend.has_call("remove_job"), "重复清空不应再次调用后端移除");
        let notice = state.notice.as_ref().expect("重复清空应有提示");
        assert!(notice.text.contains("没有已结束的任务可清空"), "{}", notice.text);
    }

    #[test]
    fn clear_logs_empties_memory_and_resets_follow() {
        let (mut state, _) = headless_state();
        state.logs.info("清屏前");
        assert!(!state.logs.is_empty());
        state.log_follow = false;

        state.clear_logs();

        assert!(state.logs.is_empty(), "内存日志应清空");
        assert!(state.log_follow, "清屏后自动滚动应复位");
        let notice = state.notice.as_ref().expect("清屏后应有提示");
        assert!(notice.text.contains("日志文件保留"));
    }

    #[test]
    fn disabled_notifications_still_log_job_outcome() {
        let (mut state, _) = headless_state();
        state.config.notify_enabled = false;
        let before = state.logs.len();

        state.notify_job(JobState::Completed, "文件.bin", "Peer", None);

        assert_eq!(state.logs.len(), before + 1, "关闭通知后完成事件仍应写日志");
        let entry = state.logs.entries().last().expect("应有日志条目");
        assert!(entry.message.contains("发送完成"));
        assert!(entry.message.contains("文件.bin"));
    }

    #[test]
    fn config_patch_carries_behavior_switches_from_draft() {
        let draft = Config {
            notify_enabled: false,
            close_to_tray: false,
            ..Config::default()
        };

        let patch = UiState::config_patch(&draft);

        assert_eq!(patch.notify_enabled, Some(false));
        assert_eq!(patch.close_to_tray, Some(false));
    }

    #[test]
    fn save_settings_applies_behavior_switches_immediately() {
        let (mut state, backend) = headless_state();
        state.settings.draft.notify_enabled = false;
        state.settings.draft.close_to_tray = false;

        state.save_settings();

        assert!(!state.config.notify_enabled);
        assert!(!state.config.close_to_tray);
        assert!(!backend.config().notify_enabled);
        assert!(!backend.config().close_to_tray);
    }

    #[test]
    fn reset_settings_restores_behavior_switch_defaults() {
        let (mut state, _) = headless_state();
        state.settings.draft.notify_enabled = false;
        state.settings.draft.close_to_tray = false;

        state.reset_settings();

        assert!(state.settings.draft.notify_enabled);
        assert!(state.settings.draft.close_to_tray);
    }

    #[cfg(unix)]
    #[test]
    fn temp_files_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = ensure_temp_dir().unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        let path = dir.join(format!("perm-{}.txt", now_stamp()));
        write_private_file(&path, b"x").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let _ = std::fs::remove_file(path);
    }

    fn temp_root(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "bt-gui-actions-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or(0)
        ))
    }

    fn wait_until(mut predicate: impl FnMut() -> bool, message: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if predicate() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("{message}");
    }

    #[test]
    fn batch_zip_default_name_uses_unique_timestamps() {
        let first = resolved_batch_zip_name("   ");
        let second = resolved_batch_zip_name("");

        assert!(first.starts_with("待发送内容-"), "{first}");
        assert!(first.ends_with(".zip"), "{first}");
        assert_ne!(first, "待发送内容.zip");
        let stem = first
            .strip_prefix("待发送内容-")
            .and_then(|name| name.strip_suffix(".zip"))
            .expect("默认名应包含时间戳部分");
        assert!(!stem.is_empty(), "{first}");
        assert!(stem.chars().all(|ch| ch.is_ascii_digit() || ch == '-'), "{stem}");
        assert_ne!(first, second);
    }

    #[test]
    fn batch_zip_custom_name_is_trimmed_and_keeps_user_suffix() {
        assert_eq!(resolved_batch_zip_name("  项目交付  "), "项目交付");
        assert_eq!(resolved_batch_zip_name("项目交付.zip"), "项目交付.zip");
    }

    #[test]
    fn batch_zip_rejects_empty_list() {
        let (mut state, backend) = headless_state();
        state.send.selected_device = Some(DeviceId::parse("AA:BB:CC:00:00:01").unwrap());
        state.send_pending_as_zip();
        assert!(!state.send.busy, "拒绝时不得进入后台打包");
        assert!(backend.jobs().is_empty(), "拒绝时不得入队");
        let notice = state.notice.as_ref().expect("必须给出拒绝提示");
        assert_eq!(notice.kind, crate::state::NoticeKind::Warn);
        assert!(notice.text.contains("待发送列表为空"), "{}", notice.text);
    }

    #[test]
    fn batch_zip_rejects_missing_device() {
        let (mut state, backend) = headless_state();
        state
            .send
            .items
            .push(SendItem::from_source(SendSource::Text("内容".to_string())));
        state.send_pending_as_zip();
        assert!(!state.send.busy, "拒绝时不得进入后台打包");
        assert!(backend.jobs().is_empty(), "拒绝时不得入队");
        let notice = state.notice.as_ref().expect("必须给出拒绝提示");
        assert_eq!(notice.kind, crate::state::NoticeKind::Warn);
        assert!(notice.text.contains("选择发送目标"), "{}", notice.text);
    }

    #[test]
    fn batch_zip_rejects_pending_source() {
        let root = temp_root("batch-pending");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = bt_app::AppPaths::under(&root);
        paths.create_dirs().unwrap();
        let source = paths.pending_dir.join("user-source.txt");
        std::fs::write(&source, b"user data").unwrap();
        let backend: bt_api::SharedBackend = Arc::new(bt_app::mock_backend(&paths).unwrap());
        let config = backend.config();
        let mut state = UiState::new(
            backend.clone(),
            Some(root.clone()),
            Some(paths.clone()),
            config,
            bt_platform::SendRequest::default(),
        );
        state.add_files(vec![source.clone()]);
        state.send.selected_device = Some(DeviceId::parse("AA:BB:CC:00:00:21").unwrap());
        state.send_pending_as_zip();
        assert!(!state.send.busy, "拒绝时不得进入后台打包");
        assert!(backend.jobs().is_empty(), "拒绝时不得入队");
        let notice = state.notice.as_ref().expect("必须给出拒绝提示").text.clone();
        assert!(notice.contains("pending"), "{notice}");
        assert!(notice.contains("移出"), "{notice}");
        assert!(source.is_file(), "源文件不得被删除");
        let entries = std::fs::read_dir(&paths.pending_dir).unwrap().count();
        assert_eq!(entries, 1, "不得在 pending 生成新的打包产物");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn batch_zip_failure_keeps_items_and_pending_clean() {
        let root = temp_root("batch-failure");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = bt_app::AppPaths::under(&root);
        paths.create_dirs().unwrap();
        let source = root.join("source.txt");
        std::fs::write(&source, b"source").unwrap();
        let backend: bt_api::SharedBackend = Arc::new(bt_app::mock_backend(&paths).unwrap());
        let config = backend.config();
        let mut state = UiState::new(
            backend.clone(),
            Some(root.clone()),
            Some(paths.clone()),
            config,
            bt_platform::SendRequest::default(),
        );
        state.add_files(vec![source]);
        state
            .send
            .items
            .push(SendItem::from_source(SendSource::Text("临时".to_string())));
        state
            .send
            .items
            .push(SendItem::from_source(SendSource::Folder(root.join("missing-folder"))));
        state.send.selected_device = Some(DeviceId::parse("AA:BB:CC:00:00:21").unwrap());
        state.send.batch_zip_name = "失败后保留".to_string();
        let before = state.send.items.len();
        state.send_pending_as_zip();
        assert!(state.send.busy, "打包期间应保持 busy");
        wait_until(
            || {
                state.poll();
                !state.send.busy
            },
            "批量打包未结束",
        );
        state.poll();
        assert_eq!(state.send.items.len(), before, "打包失败必须保留待发送列表");
        assert!(backend.jobs().is_empty(), "打包失败不得入队");
        let notice = state.notice.as_ref().expect("必须给出失败提示");
        assert_eq!(notice.kind, crate::state::NoticeKind::Error);
        assert!(notice.text.contains("目录不存在"), "{}", notice.text);
        assert_eq!(state.send.batch_zip_name, "失败后保留", "打包失败后应保留用户输入");
        let pending = std::fs::read_dir(&paths.pending_dir).unwrap().count();
        assert_eq!(pending, 0, "失败路径不得残留 pending 产物");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn batch_zip_keeps_items_added_while_packaging() {
        let root = temp_root("batch-keep");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = bt_app::AppPaths::under(&root);
        paths.create_dirs().unwrap();
        let first = root.join("first.txt");
        let later = root.join("later.txt");
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&later, b"later").unwrap();
        let backend: bt_api::SharedBackend = Arc::new(bt_app::mock_backend(&paths).unwrap());
        let config = backend.config();
        let mut state = UiState::new(
            backend.clone(),
            Some(root.clone()),
            Some(paths.clone()),
            config,
            bt_platform::SendRequest::default(),
        );
        state.add_files(vec![first]);
        state.send.selected_device = Some(DeviceId::parse("AA:BB:CC:00:00:01").unwrap());
        state.send.batch_zip_name = "  交付材料  ".to_string();
        state.send.warnings.push("打包前的警告".to_string());

        state.send_pending_as_zip();
        assert!(state.send.busy, "打包应进入后台");
        state.add_files(vec![later.clone()]);
        state.send.warnings.push("打包期间的警告".to_string());
        assert_eq!(state.send.items.len(), 2, "打包期间应允许拖放或外部投递加入");

        wait_until(
            || {
                state.poll();
                !state.send.busy
            },
            "批量打包未结束",
        );
        state.poll();
        assert_eq!(state.send.items.len(), 1, "打包完成后只移除快照中的旧项");
        assert_eq!(
            state.send.items[0].source,
            SendSource::File(later),
            "打包期间新加入的项应保留"
        );
        assert_eq!(
            state.send.warnings,
            vec!["打包期间的警告".to_string()],
            "只清理打包前的警告，打包期间新产生的警告保留"
        );
        assert_eq!(backend.jobs().len(), 1, "打包应入队一个任务");
        assert_eq!(backend.jobs()[0].item.display_name, "交付材料.zip");
        assert!(state.send.batch_zip_name.is_empty(), "成功后应清空自定义名称");
        let notice = state.notice.as_ref().expect("应有成功提示");
        assert_eq!(notice.kind, crate::state::NoticeKind::Info);
        assert!(notice.text.contains("已打包 1 项"), "{}", notice.text);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn batch_zip_uses_timestamped_default_name_when_input_is_empty() {
        let root = temp_root("batch-default-name");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = bt_app::AppPaths::under(&root);
        paths.create_dirs().unwrap();
        let first = root.join("first.txt");
        let second = root.join("second.txt");
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&second, b"second").unwrap();
        let backend: bt_api::SharedBackend = Arc::new(bt_app::mock_backend(&paths).unwrap());
        let config = backend.config();
        let mut state = UiState::new(
            backend.clone(),
            Some(root.clone()),
            Some(paths.clone()),
            config,
            bt_platform::SendRequest::default(),
        );
        state.add_files(vec![first, second]);
        state.send.selected_device = Some(DeviceId::parse("AA:BB:CC:00:00:01").unwrap());
        state.send.batch_zip_name = "   ".to_string();

        state.send_pending_as_zip();
        wait_until(
            || {
                state.poll();
                !state.send.busy
            },
            "批量打包未结束",
        );
        state.poll();

        let jobs = backend.jobs();
        assert_eq!(jobs.len(), 1, "批量打包应入队一个任务");
        let name = &jobs[0].item.display_name;
        assert!(name.starts_with("待发送内容-"), "{name}");
        assert!(name.ends_with(".zip"), "{name}");
        let stem = name
            .strip_prefix("待发送内容-")
            .and_then(|name| name.strip_suffix(".zip"))
            .expect("默认名应包含时间戳部分");
        assert!(!stem.is_empty(), "{name}");
        assert!(stem.chars().all(|ch| ch.is_ascii_digit() || ch == '-'), "{stem}");
        assert!(state.send.batch_zip_name.is_empty(), "成功后应恢复默认名称输入");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn single_zip_keeps_items_added_while_packaging() {
        let root = temp_root("single-keep");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = bt_app::AppPaths::under(&root);
        paths.create_dirs().unwrap();
        let first = root.join("first.txt");
        let later = root.join("later.txt");
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&later, b"later").unwrap();
        let backend: bt_api::SharedBackend = Arc::new(bt_app::mock_backend(&paths).unwrap());
        let config = backend.config();
        let mut state = UiState::new(
            backend.clone(),
            Some(root.clone()),
            Some(paths.clone()),
            config,
            bt_platform::SendRequest::default(),
        );
        state.add_files(vec![first]);
        state.send.selected_device = Some(DeviceId::parse("AA:BB:CC:00:00:01").unwrap());
        state.send.zip_single = true;
        state.send.warnings.push("打包前的警告".to_string());

        state.send_pending();
        assert!(state.send.busy, "单文件 zip 应进入后台");
        state.add_files(vec![later.clone()]);
        state.send.warnings.push("打包期间的警告".to_string());

        wait_until(
            || {
                state.poll();
                !state.send.busy
            },
            "单文件 zip 打包未结束",
        );
        state.poll();
        assert_eq!(state.send.items.len(), 1, "单文件 zip 完成后只移除本次打包的项");
        assert_eq!(
            state.send.items[0].source,
            SendSource::File(later),
            "打包期间新加入的项应保留"
        );
        assert_eq!(
            state.send.warnings,
            vec!["打包期间的警告".to_string()],
            "只清理打包前的警告"
        );
        assert_eq!(backend.jobs().len(), 1, "打包应入队一个任务");
        let notice = state.notice.as_ref().expect("应有成功提示");
        assert_eq!(notice.kind, crate::state::NoticeKind::Info);
        assert!(notice.text.contains("已打包为 zip"), "{}", notice.text);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn packaging_busy_blocks_list_editing_actions() {
        let (mut state, _) = headless_state();
        state.send.items = vec![
            SendItem::from_source(SendSource::Text("一".to_string())),
            SendItem::from_source(SendSource::Text("二".to_string())),
        ];
        state.send.busy = true;
        let before = state.send.items.len();

        state.clear_send_items();
        state.remove_send_item(0);

        assert_eq!(state.send.items.len(), before, "打包期间不得修改待发送列表");
        let notice = state.notice.as_ref().expect("应提示打包期间不能修改列表");
        assert!(notice.text.contains("正在打包"), "{}", notice.text);

        state.send.busy = false;
        state.remove_send_item(0);
        assert_eq!(state.send.items.len(), before - 1, "打包结束后应恢复逐项移除");
    }

    #[test]
    fn retry_missing_job_reports_removed_job() {
        let (mut state, _) = headless_state();
        state.retry_job(bt_api::JobId(404));
        let notice = state.notice.as_ref().expect("重试失败应有提示");
        assert_eq!(notice.kind, crate::state::NoticeKind::Warn);
        assert!(notice.text.contains("任务不存在，可能已被移除"), "{}", notice.text);
        assert!(
            !notice.text.contains("源文件已清理"),
            "任务不存在时不得误报源文件已清理：{}",
            notice.text
        );
    }

    #[test]
    fn retry_not_found_messages_follow_error_semantics() {
        assert_eq!(
            retry_not_found_message(&BtError::not_found("任务不存在 404")),
            "任务不存在，可能已被移除"
        );
        assert_eq!(
            retry_not_found_message(&BtError::not_found("源文件不存在：/tmp/gone.zip")),
            "源文件已清理，请重新选择并打包"
        );
        assert_eq!(
            retry_not_found_message(&BtError::not_found("payload NotFound")),
            "源文件已清理，请重新选择并打包"
        );
    }

    #[test]
    fn retry_cleaned_produced_payload_reports_reselect() {
        let (mut state, _) = headless_state();
        let missing = temp_root("retry-missing").join("gone.zip");
        let mut job = job_snapshot(JobState::Failed, false, &missing);
        job.item.produced = true;
        state.jobs.push(job);

        state.retry_job(bt_api::JobId(1));

        let notice = state.notice.as_ref().expect("重试失败应有提示");
        assert_eq!(notice.kind, crate::state::NoticeKind::Warn);
        assert!(
            notice.text.contains("源文件已清理，请重新选择并打包"),
            "{}",
            notice.text
        );
        assert!(
            !notice.text.contains("任务不存在"),
            "载荷缺失不得误报任务不存在：{}",
            notice.text
        );
    }
}
