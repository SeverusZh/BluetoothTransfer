//! 共享剪贴板单轮状态机：发送方与接收方的帧序列、事件与取消处理。

use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use bt_api::clipboard::{Content, Kind, ShareEvent};
use bt_core::{BtError, BtErrorKind, ClipboardSettings};
use bt_transport::TransportStream;

use super::files::{
    advance_finished, create_batch_files, open_source, parse_manifest, plan_source, source_stamp_matches,
    write_file_chunks, LocalIssue, ManifestIssue, PreparedSource, SourceFile, TempBatch,
};
use super::wire::{
    encode_frame, le_u64, read_frame_stream, write_all_active, write_frame_raw, WireFrame, WireKind, ABORT_CANCELED,
    ABORT_ERROR, ABORT_PROTOCOL, CHUNK_SIZE, COMPLETE_FAILED, COMPLETE_OK, COMPLETE_REASON_APPLY, COMPLETE_REASON_NONE,
    REJECT_INVALID, REJECT_STORAGE, REJECT_TOO_MANY_FILES,
};

const MAX_FILES_LIMIT: u32 = super::files::MAX_FILES as u32;

/// 一次共享轮次的上下文、上限、取消判定与事件出口。
pub struct Transfer<'a> {
    pub settings: &'a ClipboardSettings,
    pub cache: &'a Path,
    pub active: &'a dyn Fn() -> bool,
    pub emit: &'a dyn Fn(ShareEvent),
}

impl<'a> Transfer<'a> {
    /// 发送一个剪贴板轮次；`None` 发送空轮次以维持长连接同步。
    pub fn send(
        &self,
        stream: &mut dyn TransportStream,
        item: Option<&Content>,
        authorized: &dyn Fn() -> bool,
    ) -> Result<(), BtError> {
        self.send_with_boundary(stream, item, authorized, authorized)
    }

    /// 发送时在许可等控制点之外，每个数据块边界也检查授权，未知时暂停、撤权时中止。
    pub fn send_with_boundary(
        &self,
        stream: &mut dyn TransportStream,
        item: Option<&Content>,
        authorized: &dyn Fn() -> bool,
        boundary: &dyn Fn() -> bool,
    ) -> Result<(), BtError> {
        if !self.is_active() {
            let _ = write_frame_raw(stream, WireKind::Abort, &[ABORT_CANCELED]);
            return Err(BtError::canceled("共享已停止"));
        }
        let Some(item) = item else {
            return self.send_frame(stream, WireKind::Empty, &[]);
        };
        self.ensure_authorized(stream, authorized)?;
        let plan = match plan_source(item, self.settings) {
            Ok(plan) => plan,
            Err(issue) => {
                // plan_source 可能耗时；错误分支发送空轮次前同样刷新授权。
                self.ensure_authorized(stream, authorized)?;
                match issue {
                    LocalIssue::TooManyFiles { count, limit } => {
                        self.emit(ShareEvent::TooManyFiles { count, limit });
                    }
                    LocalIssue::TooLarge { kind, size, limit } => {
                        self.emit(ShareEvent::TooLarge {
                            sending: true,
                            kind,
                            size,
                            limit,
                            remote: false,
                        });
                    }
                    LocalIssue::Invalid(message) => self.emit_error(message),
                }
                return self.send_frame(stream, WireKind::Empty, &[]);
            }
        };
        // plan_source 可能耗时；完成后再执行强制授权刷新，不能沿用请求前的缓存状态。
        self.ensure_authorized(stream, authorized)?;
        let kind = plan.kind;
        let total = plan.total;
        let count = plan.count.to_le_bytes();
        let mut offer = Vec::with_capacity(13);
        offer.push(match kind {
            Kind::Text => 0,
            Kind::Files => 1,
        });
        offer.extend_from_slice(&total.to_le_bytes());
        offer.extend_from_slice(&count);
        self.send_frame(stream, WireKind::Offer, &offer)?;
        let response = self.read_frame_checked(stream)?;
        match response.kind {
            WireKind::Allow => {
                if !response.payload.is_empty() {
                    return Err(self.protocol_fail(stream, "许可帧载荷非法"));
                }
            }
            WireKind::TooLarge => {
                if response.payload.len() != 8 {
                    return Err(self.protocol_fail(stream, "超限帧载荷非法"));
                }
                let limit = le_u64(&response.payload);
                self.emit(ShareEvent::TooLarge {
                    sending: true,
                    kind,
                    size: total,
                    limit,
                    remote: true,
                });
                return Ok(());
            }
            WireKind::Reject => {
                if response.payload.len() != 1 {
                    return Err(self.protocol_fail(stream, "拒绝帧载荷非法"));
                }
                let Some(message) = reject_message(response.payload[0]) else {
                    return Err(self.protocol_fail(stream, "未知拒绝原因"));
                };
                self.emit_error(message);
                return Ok(());
            }
            WireKind::Abort => return self.handle_abort(&response.payload),
            _ => return Err(self.protocol_fail(stream, "等待传输许可时收到意外帧")),
        }
        self.ensure_authorized(stream, authorized)?;
        match plan.source {
            PreparedSource::Text { bytes } => self.send_text(stream, bytes, total, kind, boundary),
            PreparedSource::Files { files, manifest } => {
                self.send_files(stream, &files, &manifest, total, authorized, boundary)
            }
        }
    }

    /// 接收一个剪贴板轮次并在完整落盘后调用 `apply`。
    pub fn receive(
        &self,
        stream: &mut dyn TransportStream,
        apply: &mut dyn FnMut(Content) -> Result<(), BtError>,
    ) -> Result<(), BtError> {
        let authorized = || self.is_active();
        self.receive_with(stream, apply, &authorized)
    }

    /// 接收轮次并在许可与写回前调用额外授权检查；返回 false 时发送取消并终止当前连接。
    pub fn receive_with(
        &self,
        stream: &mut dyn TransportStream,
        apply: &mut dyn FnMut(Content) -> Result<(), BtError>,
        authorized: &dyn Fn() -> bool,
    ) -> Result<(), BtError> {
        self.receive_with_boundary(stream, apply, authorized, authorized)
    }

    /// 接收时在数据块边界独立检查授权，未知时暂停读取。
    pub fn receive_with_boundary(
        &self,
        stream: &mut dyn TransportStream,
        apply: &mut dyn FnMut(Content) -> Result<(), BtError>,
        authorized: &dyn Fn() -> bool,
        boundary: &dyn Fn() -> bool,
    ) -> Result<(), BtError> {
        if !self.is_active() {
            let _ = write_frame_raw(stream, WireKind::Abort, &[ABORT_CANCELED]);
            return Err(BtError::canceled("共享已停止"));
        }
        let frame = self.read_frame_checked(stream)?;
        match frame.kind {
            WireKind::Empty => {
                if !frame.payload.is_empty() {
                    return Err(self.protocol_fail(stream, "空轮次帧载荷非法"));
                }
                Ok(())
            }
            WireKind::Offer => self.receive_offer(stream, &frame.payload, apply, authorized, boundary),
            WireKind::Abort => self.handle_abort(&frame.payload),
            _ => Err(self.protocol_fail(stream, "等待共享请求时收到意外帧")),
        }
    }

    fn send_text(
        &self,
        stream: &mut dyn TransportStream,
        bytes: &[u8],
        total: u64,
        kind: Kind,
        boundary: &dyn Fn() -> bool,
    ) -> Result<(), BtError> {
        let mut sent = 0u64;
        for chunk in bytes.chunks(CHUNK_SIZE) {
            self.ensure_authorized(stream, boundary)?;
            self.send_frame(stream, WireKind::Data, chunk)?;
            sent += chunk.len() as u64;
            self.emit(ShareEvent::Progress {
                sending: true,
                kind,
                bytes: sent,
                total,
            });
        }
        if sent != total {
            return Err(self.protocol_fail(stream, "发送长度不符"));
        }
        self.ensure_authorized(stream, boundary)?;
        self.send_frame(stream, WireKind::End, &total.to_le_bytes())?;
        self.finish_send(stream, kind, total)
    }

    fn send_files(
        &self,
        stream: &mut dyn TransportStream,
        files: &[SourceFile],
        manifest: &[u8],
        total: u64,
        authorized: &dyn Fn() -> bool,
        boundary: &dyn Fn() -> bool,
    ) -> Result<(), BtError> {
        let kind = Kind::Files;
        self.send_frame(stream, WireKind::Manifest, manifest)?;
        let response = self.read_frame_checked(stream)?;
        match response.kind {
            WireKind::ManifestOk => {
                if !response.payload.is_empty() {
                    return Err(self.protocol_fail(stream, "清单确认帧载荷非法"));
                }
            }
            WireKind::Reject => {
                if response.payload.len() != 1 {
                    return Err(self.protocol_fail(stream, "拒绝帧载荷非法"));
                }
                let Some(message) = reject_message(response.payload[0]) else {
                    return Err(self.protocol_fail(stream, "未知拒绝原因"));
                };
                self.emit_error(message);
                return Ok(());
            }
            WireKind::Abort => return self.handle_abort(&response.payload),
            _ => return Err(self.protocol_fail(stream, "等待清单确认时收到意外帧")),
        }
        self.ensure_authorized(stream, authorized)?;
        let mut buffer = vec![0u8; CHUNK_SIZE];
        let mut sent = 0u64;
        for file in files {
            self.ensure_authorized(stream, boundary)?;
            let mut reader = match open_source(&file.path) {
                Ok(reader) => reader,
                Err(_) => return self.source_failure(stream, "源文件不可用"),
            };
            let Ok(metadata) = reader.metadata() else {
                return self.source_failure(stream, "源文件不可用");
            };
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() || !file.stamp.matches(&metadata) {
                return self.source_failure(stream, "源文件已变化");
            }
            let mut remaining = file.stamp.size;
            while remaining > 0 {
                self.ensure_authorized(stream, boundary)?;
                let want = remaining.min(CHUNK_SIZE as u64) as usize;
                let amount = loop {
                    match reader.read(&mut buffer[..want]) {
                        Ok(0) => break None,
                        Ok(read) => break Some(read),
                        Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => break None,
                    }
                };
                let Some(amount) = amount else {
                    return self.source_failure(stream, "源文件读取失败");
                };
                self.ensure_authorized(stream, boundary)?;
                self.send_frame(stream, WireKind::Data, &buffer[..amount])?;
                sent += amount as u64;
                remaining -= amount as u64;
                self.emit(ShareEvent::Progress {
                    sending: true,
                    kind,
                    bytes: sent,
                    total,
                });
            }
            let Ok(final_metadata) = reader.metadata() else {
                return self.source_failure(stream, "源文件不可用");
            };
            if !file.stamp.matches(&final_metadata) {
                return self.source_failure(stream, "源文件已变化");
            }
        }
        for file in files {
            if !source_stamp_matches(&file.path, &file.stamp) {
                return self.source_failure(stream, "源文件已变化");
            }
        }
        if sent != total {
            return Err(self.protocol_fail(stream, "发送长度不符"));
        }
        self.ensure_authorized(stream, boundary)?;
        self.send_frame(stream, WireKind::End, &total.to_le_bytes())?;
        self.finish_send(stream, kind, total)
    }

    fn finish_send(&self, stream: &mut dyn TransportStream, kind: Kind, total: u64) -> Result<(), BtError> {
        let frame = self.read_frame_checked(stream)?;
        match frame.kind {
            WireKind::Complete => {
                if frame.payload.len() != 2 {
                    return Err(self.protocol_fail(stream, "完成帧载荷非法"));
                }
                match (frame.payload[0], frame.payload[1]) {
                    (COMPLETE_OK, COMPLETE_REASON_NONE) => {
                        self.emit(ShareEvent::Completed {
                            sending: true,
                            kind,
                            size: total,
                        });
                        Ok(())
                    }
                    (COMPLETE_FAILED, COMPLETE_REASON_APPLY) => {
                        self.emit_error("对端写入剪贴板失败");
                        Ok(())
                    }
                    _ => Err(self.protocol_fail(stream, "完成帧状态无效")),
                }
            }
            WireKind::Abort => self.handle_abort(&frame.payload),
            _ => Err(self.protocol_fail(stream, "等待完成确认时收到意外帧")),
        }
    }

    fn ensure_authorized(
        &self,
        stream: &mut dyn TransportStream,
        authorized: &dyn Fn() -> bool,
    ) -> Result<(), BtError> {
        if authorized() {
            return Ok(());
        }
        let _ = write_frame_raw(stream, WireKind::Abort, &[ABORT_CANCELED]);
        Err(BtError::canceled("共享已停止"))
    }

    fn source_failure(&self, stream: &mut dyn TransportStream, message: &'static str) -> Result<(), BtError> {
        let written = write_frame_raw(stream, WireKind::Abort, &[ABORT_ERROR]);
        self.emit_error(message);
        written
    }

    fn receive_offer(
        &self,
        stream: &mut dyn TransportStream,
        payload: &[u8],
        apply: &mut dyn FnMut(Content) -> Result<(), BtError>,
        authorized: &dyn Fn() -> bool,
        boundary: &dyn Fn() -> bool,
    ) -> Result<(), BtError> {
        if payload.len() != 13 {
            return Err(self.protocol_fail(stream, "请求帧载荷非法"));
        }
        let kind = match payload[0] {
            0 => Kind::Text,
            1 => Kind::Files,
            _ => return Err(self.protocol_fail(stream, "请求类型无效")),
        };
        let mut total_bytes = [0u8; 8];
        total_bytes.copy_from_slice(&payload[1..9]);
        let total = u64::from_le_bytes(total_bytes);
        let mut count_bytes = [0u8; 4];
        count_bytes.copy_from_slice(&payload[9..13]);
        let count = u32::from_le_bytes(count_bytes);
        match kind {
            Kind::Text => {
                if count != 0 {
                    return self.reject_round(stream, REJECT_INVALID, "请求无效");
                }
                let limit = self.settings.limit(false);
                if total > limit {
                    self.send_frame(stream, WireKind::TooLarge, &limit.to_le_bytes())?;
                    self.emit(ShareEvent::TooLarge {
                        sending: false,
                        kind,
                        size: total,
                        limit,
                        remote: false,
                    });
                    return Ok(());
                }
                self.ensure_authorized(stream, authorized)?;
                self.send_frame(stream, WireKind::Allow, &[])?;
                self.receive_text(stream, total, apply, authorized, boundary)
            }
            Kind::Files => {
                if count == 0 {
                    return self.reject_round(stream, REJECT_INVALID, "文件列表为空");
                }
                if count > MAX_FILES_LIMIT {
                    return self.reject_round(stream, REJECT_TOO_MANY_FILES, "文件数量超出上限");
                }
                let limit = self.settings.limit(true);
                if total > limit {
                    self.send_frame(stream, WireKind::TooLarge, &limit.to_le_bytes())?;
                    self.emit(ShareEvent::TooLarge {
                        sending: false,
                        kind,
                        size: total,
                        limit,
                        remote: false,
                    });
                    return Ok(());
                }
                self.ensure_authorized(stream, authorized)?;
                self.send_frame(stream, WireKind::Allow, &[])?;
                self.receive_files(stream, total, count, apply, authorized, boundary)
            }
        }
    }

    fn receive_text(
        &self,
        stream: &mut dyn TransportStream,
        total: u64,
        apply: &mut dyn FnMut(Content) -> Result<(), BtError>,
        authorized: &dyn Fn() -> bool,
        boundary: &dyn Fn() -> bool,
    ) -> Result<(), BtError> {
        let mut data = Vec::new();
        let mut received = 0u64;
        loop {
            self.ensure_authorized(stream, boundary)?;
            let frame = self.read_frame_checked(stream)?;
            match frame.kind {
                WireKind::Data => {
                    if frame.payload.is_empty() || frame.payload.len() > CHUNK_SIZE {
                        return Err(self.protocol_fail(stream, "数据帧载荷非法"));
                    }
                    let len = frame.payload.len() as u64;
                    let Some(next) = received.checked_add(len).filter(|value| *value <= total) else {
                        return Err(self.protocol_fail(stream, "数据长度超出声明"));
                    };
                    data.extend_from_slice(&frame.payload);
                    received = next;
                    self.emit(ShareEvent::Progress {
                        sending: false,
                        kind: Kind::Text,
                        bytes: received,
                        total,
                    });
                }
                WireKind::End => {
                    if frame.payload.len() != 8 {
                        return Err(self.protocol_fail(stream, "结束帧载荷非法"));
                    }
                    let declared = le_u64(&frame.payload);
                    if declared != total || received != total {
                        return Err(self.protocol_fail(stream, "结束长度不符"));
                    }
                    break;
                }
                WireKind::Abort => return self.handle_abort(&frame.payload),
                _ => return Err(self.protocol_fail(stream, "文本传输中收到意外帧")),
            }
        }
        let Ok(text) = String::from_utf8(data) else {
            return Err(self.protocol_fail(stream, "文本不是合法 UTF-8"));
        };
        self.check_active_or_abort(stream)?;
        self.ensure_authorized(stream, authorized)?;
        match apply(Content::Text(text)) {
            Ok(()) => self.confirm_received(stream, Kind::Text, total),
            Err(error) => self.apply_failed(stream, error),
        }
    }

    fn receive_files(
        &self,
        stream: &mut dyn TransportStream,
        total: u64,
        count: u32,
        apply: &mut dyn FnMut(Content) -> Result<(), BtError>,
        authorized: &dyn Fn() -> bool,
        boundary: &dyn Fn() -> bool,
    ) -> Result<(), BtError> {
        let frame = self.read_frame_checked(stream)?;
        let entries = match frame.kind {
            WireKind::Manifest => match parse_manifest(&frame.payload, count, total) {
                Ok(entries) => entries,
                Err(ManifestIssue::Malformed(message)) => return Err(self.protocol_fail(stream, message)),
                Err(ManifestIssue::Rejected(message)) => {
                    return self.reject_round(stream, REJECT_INVALID, message);
                }
            },
            WireKind::Abort => return self.handle_abort(&frame.payload),
            _ => return Err(self.protocol_fail(stream, "等待文件清单时收到意外帧")),
        };
        self.check_active_or_abort(stream)?;
        let batch = match TempBatch::create(self.cache) {
            Ok(batch) => batch,
            Err(_) => return self.reject_round(stream, REJECT_STORAGE, "缓存目录不可用"),
        };
        let mut files = match create_batch_files(&batch, &entries) {
            Ok(files) => files,
            Err(_) => {
                drop(batch);
                return self.reject_round(stream, REJECT_STORAGE, "缓存目录不可用");
            }
        };
        self.ensure_authorized(stream, authorized)?;
        self.send_frame(stream, WireKind::ManifestOk, &[])?;
        self.ensure_authorized(stream, authorized)?;
        let mut received = 0u64;
        let mut file_index = 0usize;
        let mut file_written = 0u64;
        let mut write_failed: Option<&'static str> = None;
        loop {
            self.ensure_authorized(stream, boundary)?;
            let frame = self.read_frame_checked(stream)?;
            match frame.kind {
                WireKind::Data => {
                    if frame.payload.is_empty() || frame.payload.len() > CHUNK_SIZE {
                        return Err(self.protocol_fail(stream, "数据帧载荷非法"));
                    }
                    let len = frame.payload.len() as u64;
                    let Some(next) = received.checked_add(len).filter(|value| *value <= total) else {
                        return Err(self.protocol_fail(stream, "数据长度超出声明"));
                    };
                    if write_failed.is_none()
                        && write_file_chunks(&mut files, &entries, &mut file_index, &mut file_written, &frame.payload)
                            .is_err()
                    {
                        write_failed = Some("缓存写入失败");
                    }
                    received = next;
                    if write_failed.is_none() {
                        self.emit(ShareEvent::Progress {
                            sending: false,
                            kind: Kind::Files,
                            bytes: received,
                            total,
                        });
                    }
                }
                WireKind::End => {
                    if frame.payload.len() != 8 {
                        return Err(self.protocol_fail(stream, "结束帧载荷非法"));
                    }
                    let declared = le_u64(&frame.payload);
                    if declared != total || received != total {
                        return Err(self.protocol_fail(stream, "结束长度不符"));
                    }
                    break;
                }
                WireKind::Abort => return self.handle_abort(&frame.payload),
                _ => return Err(self.protocol_fail(stream, "文件传输中收到意外帧")),
            }
        }
        if let Some(message) = write_failed {
            drop(files);
            drop(batch);
            write_frame_raw(stream, WireKind::Abort, &[ABORT_ERROR])?;
            self.emit_error(message);
            return Ok(());
        }
        let flush_failed = files.iter_mut().any(|file| file.flush().is_err());
        if flush_failed {
            drop(files);
            drop(batch);
            write_frame_raw(stream, WireKind::Abort, &[ABORT_ERROR])?;
            self.emit_error("缓存写入失败");
            return Ok(());
        }
        advance_finished(&entries, &mut file_index, &mut file_written);
        if file_index != entries.len() || file_written != 0 {
            return Err(self.protocol_fail(stream, "文件写入长度不符"));
        }
        drop(files);
        self.check_active_or_abort(stream)?;
        self.ensure_authorized(stream, authorized)?;
        let paths: Vec<PathBuf> = entries.iter().map(|entry| batch.path().join(&entry.name)).collect();
        match apply(Content::Files(paths)) {
            Ok(()) => {
                batch.keep();
                self.confirm_received(stream, Kind::Files, total)
            }
            Err(error) => {
                if error.maybe_applied() {
                    batch.keep();
                }
                self.apply_failed(stream, error)
            }
        }
    }

    fn confirm_received(&self, stream: &mut dyn TransportStream, kind: Kind, total: u64) -> Result<(), BtError> {
        write_frame_raw(stream, WireKind::Complete, &[COMPLETE_OK, COMPLETE_REASON_NONE])?;
        self.emit(ShareEvent::Completed {
            sending: false,
            kind,
            size: total,
        });
        Ok(())
    }

    fn apply_failed(&self, stream: &mut dyn TransportStream, error: BtError) -> Result<(), BtError> {
        if error.kind() == BtErrorKind::Canceled {
            let _ = write_frame_raw(stream, WireKind::Abort, &[ABORT_CANCELED]);
            return Err(BtError::canceled("共享已停止"));
        }
        if error.kind() == BtErrorKind::Unsupported {
            // 平台不支持属于会话终态：尽力完成对端协议收尾，但不发通用写入失败错误。
            let _ = write_frame_raw(stream, WireKind::Complete, &[COMPLETE_FAILED, COMPLETE_REASON_APPLY]);
            return Err(error);
        }
        write_frame_raw(stream, WireKind::Complete, &[COMPLETE_FAILED, COMPLETE_REASON_APPLY])?;
        self.emit_error(apply_failure_message(&error));
        Ok(())
    }

    fn reject_round(&self, stream: &mut dyn TransportStream, reason: u8, message: &'static str) -> Result<(), BtError> {
        self.send_frame(stream, WireKind::Reject, &[reason])?;
        self.emit_error(message);
        Ok(())
    }

    fn handle_abort(&self, payload: &[u8]) -> Result<(), BtError> {
        if payload.len() != 1 {
            return Err(BtError::protocol("中止帧载荷非法"));
        }
        match payload[0] {
            ABORT_ERROR => {
                self.emit_error("对端中止传输");
                Ok(())
            }
            ABORT_CANCELED => Err(BtError::canceled("共享已停止")),
            ABORT_PROTOCOL => Err(BtError::protocol("对端报告协议错误")),
            _ => Err(BtError::protocol("未知中止码")),
        }
    }

    fn check_active_or_abort(&self, stream: &mut dyn TransportStream) -> Result<(), BtError> {
        if self.is_active() {
            return Ok(());
        }
        let _ = write_frame_raw(stream, WireKind::Abort, &[ABORT_CANCELED]);
        Err(BtError::canceled("共享已停止"))
    }

    fn read_frame_checked(&self, stream: &mut dyn TransportStream) -> Result<WireFrame, BtError> {
        if !self.is_active() {
            let _ = write_frame_raw(stream, WireKind::Abort, &[ABORT_CANCELED]);
            return Err(BtError::canceled("共享已停止"));
        }
        match read_frame_stream(stream, self.active) {
            Err(error) if error.kind() == BtErrorKind::Canceled && !self.is_active() => {
                let _ = write_frame_raw(stream, WireKind::Abort, &[ABORT_CANCELED]);
                Err(error)
            }
            other => other,
        }
    }

    fn send_frame(&self, stream: &mut dyn TransportStream, kind: WireKind, payload: &[u8]) -> Result<(), BtError> {
        if !self.is_active() {
            let _ = write_frame_raw(stream, WireKind::Abort, &[ABORT_CANCELED]);
            return Err(BtError::canceled("共享已停止"));
        }
        self.write_frame(stream, kind, payload)
    }

    fn write_frame(&self, stream: &mut dyn TransportStream, kind: WireKind, payload: &[u8]) -> Result<(), BtError> {
        let bytes = encode_frame(kind, payload)?;
        write_all_active(stream, self.active, &bytes)
    }

    fn protocol_fail(&self, stream: &mut dyn TransportStream, message: &'static str) -> BtError {
        let _ = write_frame_raw(stream, WireKind::Abort, &[ABORT_PROTOCOL]);
        BtError::protocol(message)
    }

    fn is_active(&self) -> bool {
        (self.active)()
    }

    fn emit(&self, event: ShareEvent) {
        (self.emit)(event);
    }

    fn emit_error(&self, message: &str) {
        self.emit(ShareEvent::Error(message.to_string()));
    }
}

fn apply_failure_message(error: &BtError) -> &'static str {
    if error.message().contains("复核") {
        return "剪贴板写入后复核失败";
    }
    match error.kind() {
        BtErrorKind::Busy | BtErrorKind::Locked => "剪贴板更新冲突",
        BtErrorKind::Permission => "剪贴板写入被拒绝",
        _ => "剪贴板写入失败",
    }
}

fn reject_message(reason: u8) -> Option<&'static str> {
    match reason {
        REJECT_INVALID => Some("对端拒绝了请求"),
        REJECT_TOO_MANY_FILES => Some("对端文件数量超出上限"),
        REJECT_STORAGE => Some("对端缓存不可用"),
        _ => None,
    }
}
