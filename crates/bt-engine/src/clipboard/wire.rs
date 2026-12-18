//! 共享剪贴板线协议：小端帧头、帧类型与受限读写。

use std::io::ErrorKind;
#[cfg(test)]
use std::io::Read;
use std::time::{Duration, Instant};

use bt_core::{BtError, BtErrorKind};
use bt_transport::TransportStream;

pub(crate) const MAGIC: u8 = 0x43;
pub(crate) const VERSION: u8 = 1;
pub(crate) const HEADER_LEN: usize = 7;
pub(crate) const MAX_FRAME_SIZE: usize = 256 * 1024;
pub(crate) const MAX_PAYLOAD: usize = MAX_FRAME_SIZE - HEADER_LEN;
pub(crate) const CHUNK_SIZE: usize = 64 * 1024;
#[cfg(not(test))]
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(test)]
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_millis(250);
pub(crate) const FRAME_READ_TIMEOUT: Duration = Duration::from_secs(20);
pub(crate) const FRAME_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const READ_RETRY_DELAY: Duration = Duration::from_millis(10);

pub(crate) const REJECT_INVALID: u8 = 0;
pub(crate) const REJECT_TOO_MANY_FILES: u8 = 1;
pub(crate) const REJECT_STORAGE: u8 = 2;

pub(crate) const COMPLETE_OK: u8 = 0;
pub(crate) const COMPLETE_FAILED: u8 = 1;
pub(crate) const COMPLETE_REASON_NONE: u8 = 0;
pub(crate) const COMPLETE_REASON_APPLY: u8 = 1;

pub(crate) const ABORT_ERROR: u8 = 0;
pub(crate) const ABORT_CANCELED: u8 = 1;
pub(crate) const ABORT_PROTOCOL: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum WireKind {
    Empty = 1,
    Offer = 2,
    Allow = 3,
    TooLarge = 4,
    Reject = 5,
    Manifest = 6,
    ManifestOk = 7,
    Data = 8,
    End = 9,
    Complete = 10,
    Abort = 11,
}

impl WireKind {
    pub(crate) fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Empty),
            2 => Some(Self::Offer),
            3 => Some(Self::Allow),
            4 => Some(Self::TooLarge),
            5 => Some(Self::Reject),
            6 => Some(Self::Manifest),
            7 => Some(Self::ManifestOk),
            8 => Some(Self::Data),
            9 => Some(Self::End),
            10 => Some(Self::Complete),
            11 => Some(Self::Abort),
            _ => None,
        }
    }

    pub(crate) const fn as_byte(self) -> u8 {
        self as u8
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WireFrame {
    pub(crate) kind: WireKind,
    pub(crate) payload: Vec<u8>,
}

pub(crate) fn encode_frame(kind: WireKind, payload: &[u8]) -> Result<Vec<u8>, BtError> {
    if payload.len() > MAX_PAYLOAD {
        return Err(BtError::protocol("帧载荷超出上限"));
    }
    let total = HEADER_LEN + payload.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.push(MAGIC);
    out.push(VERSION);
    out.push(kind.as_byte());
    out.extend_from_slice(payload);
    Ok(out)
}

fn parse_header(header: &[u8; HEADER_LEN]) -> Result<(usize, WireKind), BtError> {
    let total = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if !(HEADER_LEN..=MAX_FRAME_SIZE).contains(&total) {
        return Err(BtError::protocol("帧长度非法"));
    }
    if header[4] != MAGIC {
        return Err(BtError::protocol("帧魔数不匹配"));
    }
    if header[5] != VERSION {
        return Err(BtError::protocol("协议版本不支持"));
    }
    let Some(kind) = WireKind::from_byte(header[6]) else {
        return Err(BtError::protocol("未知帧类型"));
    };
    Ok((total, kind))
}

#[cfg(test)]
pub(crate) fn read_frame<R: Read + ?Sized>(reader: &mut R, active: &dyn Fn() -> bool) -> Result<WireFrame, BtError> {
    let mut header = [0u8; HEADER_LEN];
    read_exact_active(reader, active, &mut header)?;
    let (total, kind) = parse_header(&header)?;
    let mut payload = vec![0u8; total - HEADER_LEN];
    read_exact_active(reader, active, &mut payload)?;
    Ok(WireFrame { kind, payload })
}

/// 在真实流上读取一帧：每次读取前按空闲截止时间收紧 socket 超时，保证总等待不超过空闲预算。
pub(crate) fn read_frame_stream(
    stream: &mut dyn TransportStream,
    active: &dyn Fn() -> bool,
) -> Result<WireFrame, BtError> {
    let mut deadline = Instant::now() + IDLE_TIMEOUT;
    let mut header = [0u8; HEADER_LEN];
    read_exact_stream(stream, active, &mut header, &mut deadline)?;
    let (total, kind) = parse_header(&header)?;
    let mut payload = vec![0u8; total - HEADER_LEN];
    read_exact_stream(stream, active, &mut payload, &mut deadline)?;
    Ok(WireFrame { kind, payload })
}

fn read_exact_stream(
    stream: &mut dyn TransportStream,
    active: &dyn Fn() -> bool,
    buffer: &mut [u8],
    deadline: &mut Instant,
) -> Result<(), BtError> {
    let mut offset = 0usize;
    while offset < buffer.len() {
        if !active() {
            return Err(BtError::canceled("共享已停止"));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(BtError::timeout("等待对端超时"));
        }
        let read_timeout = remaining.min(FRAME_READ_TIMEOUT);
        stream
            .set_timeouts(Some(read_timeout), Some(FRAME_WRITE_TIMEOUT))
            .map_err(|_| BtError::new(BtErrorKind::Io, "设置读取超时失败"))?;
        match stream.read(&mut buffer[offset..]) {
            Ok(0) => return Err(BtError::new(BtErrorKind::Io, "连接已关闭")),
            Ok(read) => {
                offset += read;
                *deadline = Instant::now() + IDLE_TIMEOUT;
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                if !active() {
                    return Err(BtError::canceled("共享已停止"));
                }
                let now = Instant::now();
                if now >= *deadline {
                    return Err(BtError::timeout("等待对端超时"));
                }
                let pause = READ_RETRY_DELAY.min(deadline.saturating_duration_since(now));
                if !pause.is_zero() {
                    std::thread::sleep(pause);
                }
            }
            Err(_) => return Err(BtError::new(BtErrorKind::Io, "读取对端数据失败")),
        }
    }
    Ok(())
}

#[cfg(test)]
fn read_exact_active<R: Read + ?Sized>(
    reader: &mut R,
    active: &dyn Fn() -> bool,
    buffer: &mut [u8],
) -> Result<(), BtError> {
    read_exact_until(reader, active, buffer, Instant::now() + IDLE_TIMEOUT)
}

#[cfg(test)]
fn read_exact_until<R: Read + ?Sized>(
    reader: &mut R,
    active: &dyn Fn() -> bool,
    buffer: &mut [u8],
    deadline: Instant,
) -> Result<(), BtError> {
    let mut offset = 0usize;
    let mut deadline = deadline;
    while offset < buffer.len() {
        if !active() {
            return Err(BtError::canceled("共享已停止"));
        }
        match reader.read(&mut buffer[offset..]) {
            Ok(0) => return Err(BtError::new(BtErrorKind::Io, "连接已关闭")),
            Ok(read) => {
                offset += read;
                deadline = Instant::now() + IDLE_TIMEOUT;
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                if !active() {
                    return Err(BtError::canceled("共享已停止"));
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(BtError::timeout("等待对端超时"));
                }
                std::thread::sleep(READ_RETRY_DELAY.min(deadline.saturating_duration_since(now)));
            }
            Err(_) => return Err(BtError::new(BtErrorKind::Io, "读取对端数据失败")),
        }
    }
    Ok(())
}

pub(crate) fn write_frame_raw(stream: &mut dyn TransportStream, kind: WireKind, payload: &[u8]) -> Result<(), BtError> {
    let bytes = encode_frame(kind, payload)?;
    match stream.write_all(&bytes) {
        Ok(()) => {}
        Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
            return Err(BtError::timeout("写入对端超时"));
        }
        Err(_) => return Err(BtError::new(BtErrorKind::Io, "写入对端失败")),
    }
    match stream.flush() {
        Ok(()) => Ok(()),
        Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
            Err(BtError::timeout("刷新对端超时"))
        }
        Err(_) => Err(BtError::new(BtErrorKind::Io, "刷新对端失败")),
    }
}

pub(crate) fn write_all_active(
    stream: &mut dyn TransportStream,
    active: &dyn Fn() -> bool,
    bytes: &[u8],
) -> Result<(), BtError> {
    let mut offset = 0usize;
    while offset < bytes.len() {
        if !active() {
            return Err(BtError::canceled("共享已停止"));
        }
        match stream.write(&bytes[offset..]) {
            Ok(0) => return Err(BtError::new(BtErrorKind::Io, "写入对端失败")),
            Ok(written) => offset += written,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                if !active() {
                    return Err(BtError::canceled("共享已停止"));
                }
                return Err(BtError::timeout("写入对端超时"));
            }
            Err(_) => return Err(BtError::new(BtErrorKind::Io, "写入对端失败")),
        }
    }
    match stream.flush() {
        Ok(()) => Ok(()),
        Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
            if active() {
                Err(BtError::timeout("刷新对端超时"))
            } else {
                Err(BtError::canceled("共享已停止"))
            }
        }
        Err(_) => Err(BtError::new(BtErrorKind::Io, "刷新对端失败")),
    }
}

pub(crate) fn le_u64(bytes: &[u8]) -> u64 {
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}
