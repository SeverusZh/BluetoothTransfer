use std::future::{Future, IntoFuture};
use std::io::{Read, Write};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bt_core::DeviceId;
use windows::Devices::Bluetooth::BluetoothDevice;
use windows::Devices::Bluetooth::Rfcomm::RfcommDeviceService;
use windows::Networking::Sockets::{SocketProtectionLevel, StreamSocket};
use windows::Storage::Streams::{DataReader, DataReaderLoadOperation, DataWriter, InputStreamOptions};

use super::diagnostics::{
    clipboard_accept_error, connect_stage_error, emit, hresult_detail, protection_category, AcceptDiagnostics,
    AcceptStage,
};
use super::identity::socket_peer_from_information;
use super::query_system_paired_result;
use crate::{AcceptHandler, TransportResult, TransportStream};

const CLIPBOARD_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct ClipboardStream {
    socket: StreamSocket,
    reader: DataReader,
    writer: DataWriter,
    peer: Option<DeviceId>,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
    pending: super::PendingRead<windows::core::Error>,
    canceled: Arc<AtomicBool>,
    _service_lifetime: Option<ClipboardServiceObjects>,
}

struct ClipboardServiceObjects {
    _bluetooth: BluetoothDevice,
    _service: RfcommDeviceService,
}

pub(super) fn accepts_clipboard_protection(level: SocketProtectionLevel) -> bool {
    level == SocketProtectionLevel::BluetoothEncryptionWithAuthentication
}

fn resolve_incoming(socket: &StreamSocket) -> TransportResult<DeviceId> {
    let deadline = Instant::now() + super::INCOMING_QUERY_TIMEOUT;
    let information = socket
        .Information()
        .map_err(|error| clipboard_accept_error(AcceptStage::SocketAccess, Some(hresult_detail(error.code()))))?;
    let peer = socket_peer_from_information(&information, deadline)?;
    let protection = information
        .ProtectionLevel()
        .map_err(|error| clipboard_accept_error(AcceptStage::Protection, Some(hresult_detail(error.code()))))?;
    if !accepts_clipboard_protection(protection) {
        return Err(clipboard_accept_error(
            AcceptStage::Protection,
            Some(format!("实际保护级别 {}", protection_category(protection))),
        ));
    }
    if query_system_paired_result(&peer, deadline)? {
        Ok(peer)
    } else {
        Err(clipboard_accept_error(AcceptStage::Pairing, Some("未配对".to_string())))
    }
}

pub(super) fn accept_socket(socket: StreamSocket, callback: AcceptHandler, diagnostics: Option<AcceptDiagnostics>) {
    let peer = match resolve_incoming(&socket) {
        Ok(peer) => peer,
        Err(error) => {
            emit(diagnostics.as_ref(), error);
            let _ = socket.Close();
            return;
        }
    };
    match ClipboardStream::new(socket, Some(peer)) {
        Ok(stream) => callback(Box::new(stream)),
        Err(error) => emit(diagnostics.as_ref(), error),
    }
}

impl ClipboardStream {
    pub(super) fn new(socket: StreamSocket, peer: Option<DeviceId>) -> TransportResult<Self> {
        Self::create(socket, peer, None)
    }

    pub(super) fn with_service(
        socket: StreamSocket,
        peer: Option<DeviceId>,
        bluetooth: BluetoothDevice,
        service: RfcommDeviceService,
    ) -> TransportResult<Self> {
        Self::create(
            socket,
            peer,
            Some(ClipboardServiceObjects {
                _bluetooth: bluetooth,
                _service: service,
            }),
        )
    }

    fn create(
        socket: StreamSocket,
        peer: Option<DeviceId>,
        service_lifetime: Option<ClipboardServiceObjects>,
    ) -> TransportResult<Self> {
        let input = socket
            .InputStream()
            .map_err(|error| connect_stage_error("流构造", "StreamSocket.InputStream", error))?;
        let reader = DataReader::CreateDataReader(&input)
            .map_err(|error| connect_stage_error("流构造", "DataReader.CreateDataReader", error))?;
        reader
            .SetInputStreamOptions(InputStreamOptions::Partial)
            .map_err(|error| connect_stage_error("流构造", "DataReader.SetInputStreamOptions", error))?;
        let output = socket
            .OutputStream()
            .map_err(|error| connect_stage_error("流构造", "StreamSocket.OutputStream", error))?;
        let writer = DataWriter::CreateDataWriter(&output)
            .map_err(|error| connect_stage_error("流构造", "DataWriter.CreateDataWriter", error))?;
        Ok(Self {
            socket,
            reader,
            writer,
            peer,
            read_timeout: None,
            write_timeout: None,
            pending: super::PendingRead::default(),
            canceled: Arc::new(AtomicBool::new(false)),
            _service_lifetime: service_lifetime,
        })
    }

    fn start_read(&mut self) -> std::io::Result<()> {
        if self.pending.has_pending() {
            return Ok(());
        }
        let operation = self
            .reader
            .LoadAsync(super::WINRT_READ_CHUNK)
            .map_err(|error| std::io::Error::other(format!("WinRT 读取失败：{error}")))?;
        let cancel = operation.clone();
        let future = Box::pin(operation.into_future());
        self.pending.start_load(
            Box::new(move || {
                let _ = cancel.Cancel();
            }),
            future,
        );
        Ok(())
    }
}

impl Read for ClipboardStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.canceled.load(Ordering::Acquire) {
            return Err(canceled_error("WinRT 读取已取消"));
        }
        let staged = self.pending.copy_buffered(buffer);
        if staged > 0 {
            return Ok(staged);
        }
        self.start_read()?;
        let timeout = self.read_timeout.unwrap_or(super::DEFAULT_STREAM_IO_TIMEOUT);
        let deadline = super::operation_deadline(timeout)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string()))?;
        match self.pending.await_pending(deadline, Some(&self.canceled)) {
            super::PendingPoll::Loaded(0) => Ok(0),
            super::PendingPoll::Loaded(loaded) => {
                let mut bytes = vec![0u8; loaded as usize];
                if let Err(error) = self.reader.ReadBytes(&mut bytes) {
                    self.pending.cancel_and_drain(super::WINRT_CANCEL_CLEANUP_TIMEOUT);
                    return Err(std::io::Error::other(format!("WinRT 读取缓冲失败：{error}")));
                }
                self.pending.stage_loaded(bytes);
                let count = self.pending.copy_buffered(buffer);
                if count == 0 {
                    return Err(std::io::Error::other("WinRT 读取未返回任何字节"));
                }
                Ok(count)
            }
            super::PendingPoll::Winrt(error) => {
                self.pending.cancel_and_drain(super::WINRT_CANCEL_CLEANUP_TIMEOUT);
                Err(std::io::Error::other(format!("WinRT 读取失败：{error}")))
            }
            super::PendingPoll::TimedOut => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "WinRT 读取超时")),
            super::PendingPoll::Canceled => {
                self.pending.cancel_and_drain(super::WINRT_CANCEL_CLEANUP_TIMEOUT);
                Err(canceled_error("WinRT 读取已取消"))
            }
            super::PendingPoll::Idle => Err(std::io::Error::other("WinRT 读取状态缺失")),
        }
    }
}

impl Write for ClipboardStream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.canceled.load(Ordering::Acquire) {
            return Err(canceled_error("WinRT 写入已取消"));
        }
        self.writer
            .WriteBytes(buffer)
            .map_err(|error| std::io::Error::other(format!("WinRT 写入失败：{error}")))?;
        let operation = self
            .writer
            .StoreAsync()
            .map_err(|error| std::io::Error::other(format!("WinRT 提交写入失败：{error}")))?;
        let timeout = self.write_timeout.unwrap_or(super::DEFAULT_STREAM_IO_TIMEOUT);
        let written = await_u32_operation(operation, timeout, Some(&self.canceled), "WinRT 写入超时")?;
        ensure_store_complete(written, buffer.len())?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let pending = self
            .writer
            .UnstoredBufferLength()
            .map_err(|error| std::io::Error::other(format!("WinRT 读取待写长度失败：{error}")))?;
        if pending == 0 {
            return Ok(());
        }
        if self.canceled.load(Ordering::Acquire) {
            return Err(canceled_error("WinRT 刷新已取消"));
        }
        let operation = self
            .writer
            .StoreAsync()
            .map_err(|error| std::io::Error::other(format!("WinRT 刷新失败：{error}")))?;
        let timeout = self.write_timeout.unwrap_or(CLIPBOARD_FLUSH_TIMEOUT);
        let written = await_u32_operation(operation, timeout, Some(&self.canceled), "WinRT 刷新超时")?;
        ensure_store_complete(written, pending as usize)
    }
}

fn canceled_error(message: &'static str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::ConnectionAborted, message)
}

fn ensure_store_complete(written: u32, expected: usize) -> std::io::Result<()> {
    if written as usize == expected {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::WriteZero,
            format!("WinRT 写入长度不一致：{written}/{expected}"),
        ))
    }
}

impl TransportStream for ClipboardStream {
    fn set_timeouts(&mut self, read: Option<Duration>, write: Option<Duration>) -> TransportResult<()> {
        self.read_timeout = read;
        self.write_timeout = write;
        Ok(())
    }

    fn peer(&self) -> Option<DeviceId> {
        self.peer
    }

    fn close_stream(&mut self) -> TransportResult<()> {
        self.canceled.store(true, Ordering::Release);
        self.pending.cancel_and_drain(super::WINRT_CANCEL_CLEANUP_TIMEOUT);
        self.pending.clear_buffered();
        let _ = self.reader.Close();
        let _ = self.writer.Close();
        let _ = self.socket.Close();
        Ok(())
    }

    fn interrupt_handle(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let socket = self.socket.clone();
        let canceled = self.canceled.clone();
        Some(Arc::new(move || {
            canceled.store(true, Ordering::Release);
            let _ = socket.Close();
        }))
    }
}

impl Drop for ClipboardStream {
    fn drop(&mut self) {
        let _ = self.close_stream();
    }
}

pub(super) fn await_winrt<T, F, C>(
    future: F,
    cancel: C,
    deadline: Instant,
) -> std::io::Result<Option<windows::core::Result<T>>>
where
    F: Future<Output = windows::core::Result<T>>,
    C: FnOnce(),
{
    let signal = Arc::new(super::WaitSignal::default());
    let mut future = pin!(future);
    match super::wait_future_until(future.as_mut(), &signal, deadline, None) {
        super::WaitOutcome::Ready(result) => Ok(Some(result)),
        super::WaitOutcome::TimedOut | super::WaitOutcome::Canceled => {
            cancel();
            Ok(None)
        }
    }
}

fn await_u32_operation(
    operation: DataReaderLoadOperation,
    timeout: Duration,
    cancel_flag: Option<&AtomicBool>,
    timeout_message: &'static str,
) -> std::io::Result<u32> {
    let deadline = super::operation_deadline(timeout)?;
    let cancel_operation = operation.clone();
    let signal = Arc::new(super::WaitSignal::default());
    let mut future = pin!(operation.into_future());
    match super::wait_future_until(future.as_mut(), &signal, deadline, cancel_flag) {
        super::WaitOutcome::Ready(result) => {
            result.map_err(|error| std::io::Error::other(format!("WinRT 异步操作失败：{error}")))
        }
        super::WaitOutcome::TimedOut => {
            let _ = cancel_operation.Cancel();
            super::drain_future_bounded(future.as_mut(), super::WINRT_CANCEL_CLEANUP_TIMEOUT);
            Err(std::io::Error::new(std::io::ErrorKind::TimedOut, timeout_message))
        }
        super::WaitOutcome::Canceled => {
            let _ = cancel_operation.Cancel();
            super::drain_future_bounded(future.as_mut(), super::WINRT_CANCEL_CLEANUP_TIMEOUT);
            Err(canceled_error("WinRT 异步操作已取消"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::task::Poll;

    #[test]
    fn await_winrt_returns_ready_result() {
        let deadline = Instant::now() + Duration::from_millis(50);
        let result = await_winrt(std::future::ready(Ok::<u32, windows::core::Error>(7)), || {}, deadline)
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(result, 7);
    }

    #[test]
    fn await_winrt_timeout_cancels_and_returns_none() {
        let canceled = Arc::new(AtomicBool::new(false));
        let flag = canceled.clone();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(20);
        let result = await_winrt(
            std::future::pending::<windows::core::Result<u32>>(),
            move || flag.store(true, Ordering::SeqCst),
            deadline,
        )
        .unwrap();
        assert!(result.is_none(), "超时必须返回 None 而不是无限阻塞");
        assert!(canceled.load(Ordering::SeqCst));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn clipboard_pending_read_survives_timeout_and_completes_later() {
        use std::future::Future;
        use std::pin::Pin;

        let ready = Arc::new(AtomicBool::new(false));
        let poll_ready = ready.clone();
        let mut state: super::super::PendingRead<()> = super::super::PendingRead::default();
        let future: Pin<Box<dyn Future<Output = Result<u32, ()>> + Send>> = Box::pin(std::future::poll_fn(move |_| {
            if poll_ready.load(Ordering::Acquire) {
                Poll::Ready(Ok(7))
            } else {
                Poll::Pending
            }
        }));
        let canceled = Arc::new(AtomicBool::new(false));
        let cancel_flag = canceled.clone();
        state.start_load(Box::new(move || cancel_flag.store(true, Ordering::SeqCst)), future);
        let first = state.await_pending(Instant::now() + Duration::from_millis(10), None);
        assert!(matches!(first, super::super::PendingPoll::TimedOut));
        assert!(state.has_pending(), "读超时不得销毁未完成的 LoadAsync");
        assert!(!canceled.load(Ordering::SeqCst), "读超时不得取消在途 LoadAsync");
        ready.store(true, Ordering::Release);
        let second = state.await_pending(Instant::now() + Duration::from_secs(1), None);
        assert!(matches!(second, super::super::PendingPoll::Loaded(7)));
        assert!(!state.has_pending());
    }

    #[test]
    fn canceled_error_is_terminal_for_write_all() {
        let error = canceled_error("WinRT 写入已取消");
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted);
        assert_ne!(error.kind(), std::io::ErrorKind::Interrupted);

        struct CanceledProbe {
            canceled: Arc<AtomicBool>,
            write_calls: usize,
        }
        impl Write for CanceledProbe {
            fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
                self.write_calls += 1;
                if self.canceled.load(Ordering::Acquire) {
                    return Err(canceled_error("WinRT 写入已取消"));
                }
                Ok(buffer.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                if self.canceled.load(Ordering::Acquire) {
                    return Err(canceled_error("WinRT 刷新已取消"));
                }
                Ok(())
            }
        }

        let canceled = Arc::new(AtomicBool::new(true));
        let mut probe = CanceledProbe {
            canceled: canceled.clone(),
            write_calls: 0,
        };
        let error = probe.write_all(b"abort-frame").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted);
        assert_eq!(probe.write_calls, 1, "永久取消后 write_all 必须立即失败，不得自旋重试");
        assert_eq!(probe.flush().unwrap_err().kind(), std::io::ErrorKind::ConnectionAborted);
    }

    #[test]
    fn short_store_is_reported_as_write_failure() {
        assert!(ensure_store_complete(4, 4).is_ok());
        let error = ensure_store_complete(3, 4).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WriteZero);
    }

    #[test]
    fn clipboard_requires_authenticated_encryption() {
        assert!(accepts_clipboard_protection(
            SocketProtectionLevel::BluetoothEncryptionWithAuthentication
        ));
        assert!(!accepts_clipboard_protection(
            SocketProtectionLevel::BluetoothEncryptionAllowNullAuthentication
        ));
        assert!(!accepts_clipboard_protection(SocketProtectionLevel::PlainSocket));
    }
}
