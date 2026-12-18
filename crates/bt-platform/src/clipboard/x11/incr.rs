use std::collections::HashMap;
use std::time::Instant;

use bt_core::BtError;

pub(crate) const CHANGE_PROPERTY_HEADER_BYTES: usize = 24;
pub(crate) const INCR_CHUNK_LIMIT: usize = 64 * 1024;
pub(crate) const MAX_ACTIVE_INCR_TRANSFERS: usize = 16;
/// x11rb 在请求长度超过 u16::MAX 个 4 字节单元时插入 BIG-REQUESTS 扩展长度头。
pub(crate) const BIG_REQUESTS_THRESHOLD_BYTES: usize = u16::MAX as usize * 4;
pub(crate) const BIG_REQUESTS_EXTRA_BYTES: usize = 4;

/// 单次 ChangeProperty 请求在线上传输的总字节数，含 24 字节请求头、按 4 字节补齐的数据，
/// 以及触发 BIG-REQUESTS 时 x11rb 插入的额外 4 字节扩展长度字段。
pub(crate) fn change_property_request_len(data_len: usize) -> usize {
    let padded = data_len.div_ceil(4).saturating_mul(4);
    let base = CHANGE_PROPERTY_HEADER_BYTES.saturating_add(padded);
    if base > BIG_REQUESTS_THRESHOLD_BYTES {
        base.saturating_add(BIG_REQUESTS_EXTRA_BYTES)
    } else {
        base
    }
}

pub(crate) fn fits_single_request(data_len: usize, max_request_bytes: usize) -> bool {
    change_property_request_len(data_len) <= max_request_bytes
}

/// 在不超过 `maximum_request_bytes` 的前提下，单次 ChangeProperty 能携带的最大 4 字节对齐载荷。
pub(crate) fn max_change_property_payload(max_request_bytes: usize) -> usize {
    let mut payload = max_request_bytes.saturating_sub(CHANGE_PROPERTY_HEADER_BYTES) / 4 * 4;
    while payload > 0 && !fits_single_request(payload, max_request_bytes) {
        payload -= 4;
    }
    if fits_single_request(payload, max_request_bytes) {
        payload
    } else {
        0
    }
}

pub(crate) fn incr_chunk_size(max_request_bytes: usize) -> usize {
    max_change_property_payload(max_request_bytes).min(INCR_CHUNK_LIMIT)
}

pub(crate) fn checked_new_len(
    existing: usize,
    chunk: usize,
    max_bytes: usize,
    message: &'static str,
) -> Result<usize, BtError> {
    let total = existing.checked_add(chunk).ok_or_else(|| BtError::invalid(message))?;
    if total > max_bytes {
        return Err(BtError::invalid(message));
    }
    Ok(total)
}

pub(crate) fn append_limited(
    data: &mut Vec<u8>,
    chunk: &[u8],
    max_bytes: usize,
    message: &'static str,
) -> Result<(), BtError> {
    checked_new_len(data.len(), chunk.len(), max_bytes, message)?;
    data.extend_from_slice(chunk);
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IncrBeginError {
    OutOfRange,
    NotNeeded,
    CannotChunk,
    TooManyTransfers,
    Duplicate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IncrDeleteAction {
    Chunk {
        requestor: u32,
        property: u32,
        type_atom: u32,
        entry_index: usize,
        start: usize,
        end: usize,
    },
    Finish {
        requestor: u32,
        property: u32,
        type_atom: u32,
        clear_event_mask: bool,
    },
}

struct IncrTransferState {
    requestor: u32,
    property: u32,
    entry_index: usize,
    offset: usize,
    total_len: usize,
    deadline: Instant,
}

/// INCR 发送纯状态机：只保存选区索引、偏移与截止时间，不复制载荷。
pub(crate) struct IncrSender {
    entry_atoms: Vec<u32>,
    entry_lens: Vec<usize>,
    max_request_bytes: usize,
    chunk_size: usize,
    transfers: Vec<IncrTransferState>,
    window_refs: HashMap<u32, usize>,
}

impl IncrSender {
    pub(crate) fn new(entry_atoms: &[u32], entry_lens: &[usize], max_request_bytes: usize) -> Self {
        debug_assert_eq!(entry_atoms.len(), entry_lens.len());
        Self {
            entry_atoms: entry_atoms.to_vec(),
            entry_lens: entry_lens.to_vec(),
            max_request_bytes,
            chunk_size: incr_chunk_size(max_request_bytes),
            transfers: Vec::new(),
            window_refs: HashMap::new(),
        }
    }

    pub(crate) fn needs_incr(&self, data_len: usize) -> bool {
        !fits_single_request(data_len, self.max_request_bytes)
    }

    #[cfg(test)]
    pub(crate) fn chunk_size(&self) -> usize {
        self.chunk_size
    }

    #[cfg(test)]
    pub(crate) fn active_transfers(&self) -> usize {
        self.transfers.len()
    }

    #[cfg(test)]
    pub(crate) fn window_refcount(&self, window: u32) -> usize {
        self.window_refs.get(&window).copied().unwrap_or(0)
    }

    pub(crate) fn begin_allowed(
        &self,
        requestor: u32,
        property: u32,
        entry_index: usize,
    ) -> Result<(), IncrBeginError> {
        let Some(&len) = self.entry_lens.get(entry_index) else {
            return Err(IncrBeginError::OutOfRange);
        };
        if !self.needs_incr(len) {
            return Err(IncrBeginError::NotNeeded);
        }
        if self.chunk_size == 0 {
            return Err(IncrBeginError::CannotChunk);
        }
        if self.transfers.len() >= MAX_ACTIVE_INCR_TRANSFERS {
            return Err(IncrBeginError::TooManyTransfers);
        }
        if self
            .transfers
            .iter()
            .any(|transfer| transfer.requestor == requestor && transfer.property == property)
        {
            return Err(IncrBeginError::Duplicate);
        }
        Ok(())
    }

    /// 返回 true 表示该窗口引用计数从 0 变为 1，需要先为它选择 PROPERTY_CHANGE 事件掩码。
    pub(crate) fn reserve_window(&mut self, window: u32) -> bool {
        let count = self.window_refs.entry(window).or_insert(0);
        *count += 1;
        *count == 1
    }

    /// 返回 true 表示该窗口引用计数归零，可以清理事件掩码。
    pub(crate) fn release_window(&mut self, window: u32) -> bool {
        let Some(count) = self.window_refs.get_mut(&window) else {
            return false;
        };
        if *count <= 1 {
            self.window_refs.remove(&window);
            true
        } else {
            *count -= 1;
            false
        }
    }

    pub(crate) fn start_transfer(&mut self, requestor: u32, property: u32, entry_index: usize, deadline: Instant) {
        let total_len = self.entry_lens[entry_index];
        self.transfers.push(IncrTransferState {
            requestor,
            property,
            entry_index,
            offset: 0,
            total_len,
            deadline,
        });
    }

    pub(crate) fn on_delete(&mut self, requestor: u32, property: u32) -> Option<IncrDeleteAction> {
        let index = self
            .transfers
            .iter()
            .position(|transfer| transfer.requestor == requestor && transfer.property == property)?;
        let transfer = &mut self.transfers[index];
        let type_atom = self.entry_atoms[transfer.entry_index];
        if transfer.offset >= transfer.total_len {
            let entry_index = transfer.entry_index;
            let total_len = transfer.total_len;
            self.transfers.swap_remove(index);
            let clear_event_mask = self.release_window(requestor);
            let _ = (entry_index, total_len);
            return Some(IncrDeleteAction::Finish {
                requestor,
                property,
                type_atom,
                clear_event_mask,
            });
        }
        let start = transfer.offset;
        let end = start.saturating_add(self.chunk_size).min(transfer.total_len);
        transfer.offset = end;
        Some(IncrDeleteAction::Chunk {
            requestor,
            property,
            type_atom,
            entry_index: transfer.entry_index,
            start,
            end,
        })
    }

    pub(crate) fn abort(&mut self, requestor: u32, property: u32) -> bool {
        let Some(index) = self
            .transfers
            .iter()
            .position(|transfer| transfer.requestor == requestor && transfer.property == property)
        else {
            return false;
        };
        self.transfers.swap_remove(index);
        self.release_window(requestor)
    }

    pub(crate) fn expire(&mut self, now: Instant) -> Vec<u32> {
        let mut clear_windows = Vec::new();
        let mut index = 0;
        while index < self.transfers.len() {
            if self.transfers[index].deadline <= now {
                let transfer = self.transfers.swap_remove(index);
                if self.release_window(transfer.requestor) {
                    clear_windows.push(transfer.requestor);
                }
            } else {
                index += 1;
            }
        }
        clear_windows
    }

    pub(crate) fn clear_all(&mut self) -> Vec<u32> {
        let transfers = std::mem::take(&mut self.transfers);
        let mut clear_windows = Vec::new();
        for transfer in transfers {
            if self.release_window(transfer.requestor) {
                clear_windows.push(transfer.requestor);
            }
        }
        clear_windows
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.transfers.iter().map(|transfer| transfer.deadline).min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bt_core::BtErrorKind;
    use std::time::Duration;

    #[test]
    fn change_property_request_len_counts_header_and_padding() {
        assert_eq!(change_property_request_len(0), 24);
        assert_eq!(change_property_request_len(1), 28);
        assert_eq!(change_property_request_len(4), 28);
        assert_eq!(change_property_request_len(5), 32);
        assert_eq!(change_property_request_len(INCR_CHUNK_LIMIT), 24 + INCR_CHUNK_LIMIT);
        assert!(fits_single_request(4, 28));
        assert!(!fits_single_request(5, 28));
        assert_eq!(incr_chunk_size(28), 4);
        assert_eq!(incr_chunk_size(23), 0);
        assert_eq!(incr_chunk_size(24), 0);
        assert_eq!(incr_chunk_size(1024), 1000);
        assert_eq!(incr_chunk_size(1024 * 1024), 64 * 1024);
        assert_eq!(BIG_REQUESTS_THRESHOLD_BYTES, 262_140);
    }

    #[test]
    fn direct_request_boundary_accounts_for_big_requests_header() {
        // 普通请求上限 262,140：24 字节头 + 262,116 字节载荷刚好直写。
        let plain_limit = 262_140usize;
        assert_eq!(change_property_request_len(262_116), plain_limit);
        assert!(fits_single_request(262_116, plain_limit));
        assert!(!fits_single_request(262_117, plain_limit));
        assert_eq!(change_property_request_len(262_120), plain_limit + 8);
        assert_eq!(max_change_property_payload(plain_limit), 262_116);

        // 超过 262,140 后 x11rb 追加 4 字节扩展长度头，必须计入上限。
        assert!(!fits_single_request(262_120, 262_144));
        assert!(fits_single_request(262_116, 262_144));
        assert_eq!(max_change_property_payload(262_144), 262_116);

        assert!(fits_single_request(262_120, 262_148));
        assert!(!fits_single_request(262_121, 262_148));
        assert_eq!(max_change_property_payload(262_148), 262_120);

        assert_eq!(change_property_request_len(299_972), 300_000);
        assert!(fits_single_request(299_972, 300_000));
        assert!(!fits_single_request(299_973, 300_000));
        assert!(!fits_single_request(299_976, 300_000));
        assert_eq!(max_change_property_payload(300_000), 299_972);
        assert_eq!(incr_chunk_size(300_000), INCR_CHUNK_LIMIT);
    }

    #[test]
    fn checked_new_len_rejects_overflow_and_over_limit() {
        let message = "超过上限";
        let error = checked_new_len(usize::MAX - 1, 10, usize::MAX, message).unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::InvalidArgument);
        let error = checked_new_len(4, 5, 8, message).unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::InvalidArgument);
        assert_eq!(checked_new_len(4, 4, 8, message).unwrap(), 8);

        let mut data = vec![1u8, 2];
        append_limited(&mut data, &[3, 4], 4, message).unwrap();
        assert_eq!(data, vec![1, 2, 3, 4]);
        assert!(append_limited(&mut data, &[5], 4, message).is_err());
        assert_eq!(data, vec![1, 2, 3, 4], "超限失败不得修改原缓冲");
    }

    #[test]
    fn incr_sender_streams_chunks_after_deletes_and_ignores_begin_errors() {
        let mut sender = IncrSender::new(&[10, 11], &[100, 3000], 1024);
        assert_eq!(sender.chunk_size(), 1000);
        assert_eq!(sender.begin_allowed(7, 8, 0), Err(IncrBeginError::NotNeeded));
        assert_eq!(sender.begin_allowed(7, 8, 9), Err(IncrBeginError::OutOfRange));
        assert_eq!(sender.begin_allowed(7, 8, 1), Ok(()));

        assert!(sender.reserve_window(7));
        sender.start_transfer(7, 8, 1, Instant::now() + Duration::from_secs(10));
        assert_eq!(sender.begin_allowed(7, 8, 1), Err(IncrBeginError::Duplicate));
        assert!(!sender.reserve_window(7));
        sender.start_transfer(7, 9, 1, Instant::now() + Duration::from_secs(10));
        assert_eq!(sender.window_refcount(7), 2);
        assert_eq!(sender.active_transfers(), 2);

        assert_eq!(
            sender.on_delete(7, 8),
            Some(IncrDeleteAction::Chunk {
                requestor: 7,
                property: 8,
                type_atom: 11,
                entry_index: 1,
                start: 0,
                end: 1000
            })
        );
        assert_eq!(
            sender.on_delete(7, 8),
            Some(IncrDeleteAction::Chunk {
                requestor: 7,
                property: 8,
                type_atom: 11,
                entry_index: 1,
                start: 1000,
                end: 2000
            })
        );
        assert_eq!(
            sender.on_delete(7, 8),
            Some(IncrDeleteAction::Chunk {
                requestor: 7,
                property: 8,
                type_atom: 11,
                entry_index: 1,
                start: 2000,
                end: 3000
            })
        );
        assert_eq!(
            sender.on_delete(7, 8),
            Some(IncrDeleteAction::Finish {
                requestor: 7,
                property: 8,
                type_atom: 11,
                clear_event_mask: false,
            })
        );
        assert_eq!(sender.window_refcount(7), 1);
        assert_eq!(
            sender.on_delete(7, 9),
            Some(IncrDeleteAction::Chunk {
                requestor: 7,
                property: 9,
                type_atom: 11,
                entry_index: 1,
                start: 0,
                end: 1000
            })
        );
        let _ = sender.on_delete(7, 9);
        let _ = sender.on_delete(7, 9);
        assert_eq!(
            sender.on_delete(7, 9),
            Some(IncrDeleteAction::Finish {
                requestor: 7,
                property: 9,
                type_atom: 11,
                clear_event_mask: true,
            })
        );
        assert_eq!(sender.window_refcount(7), 0);
        assert_eq!(sender.active_transfers(), 0);
        assert_eq!(sender.on_delete(7, 9), None);
    }

    #[test]
    fn incr_sender_enforces_concurrency_limits_and_cleans_up() {
        let mut sender = IncrSender::new(&[10], &[2000], 1024);
        for index in 0..MAX_ACTIVE_INCR_TRANSFERS {
            let requestor = 100 + index as u32;
            assert_eq!(sender.begin_allowed(requestor, 20, 0), Ok(()));
            sender.reserve_window(requestor);
            sender.start_transfer(requestor, 20, 0, Instant::now() + Duration::from_secs(10));
        }
        assert_eq!(sender.begin_allowed(999, 20, 0), Err(IncrBeginError::TooManyTransfers));
        let cleared = sender.clear_all();
        assert_eq!(cleared.len(), MAX_ACTIVE_INCR_TRANSFERS);
        assert_eq!(sender.active_transfers(), 0);

        let mut sender = IncrSender::new(&[10], &[2000], 1024);
        sender.reserve_window(5);
        sender.reserve_window(5);
        let deadline = Instant::now() + Duration::from_millis(1);
        sender.start_transfer(5, 1, 0, deadline);
        sender.start_transfer(5, 2, 0, deadline);
        std::thread::sleep(Duration::from_millis(5));
        let cleared = sender.expire(Instant::now());
        assert_eq!(cleared, vec![5]);
        assert_eq!(sender.active_transfers(), 0);
        assert_eq!(sender.window_refcount(5), 0);

        let sender = IncrSender::new(&[10], &[2000], 24);
        assert_eq!(sender.chunk_size(), 0);
        assert_eq!(sender.begin_allowed(1, 2, 0), Err(IncrBeginError::CannotChunk));
        assert_eq!(sender.next_deadline(), None);

        let mut sender = IncrSender::new(&[10], &[2000], 1024);
        sender.reserve_window(3);
        sender.start_transfer(3, 4, 0, Instant::now() + Duration::from_secs(10));
        assert!(sender.abort(3, 4));
        assert_eq!(sender.window_refcount(3), 0);
        assert!(!sender.abort(3, 4));
    }
}
