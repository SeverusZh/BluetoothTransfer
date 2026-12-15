use std::future::{Future, IntoFuture};
use std::io::{Read, Write};
use std::pin::{pin, Pin};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use bt_core::DeviceId;
use windows::Networking::Sockets::StreamSocket;
use windows::Storage::Streams::{DataReader, DataReaderLoadOperation, DataWriter, InputStreamOptions};

use super::winrt_error;
use crate::{TransportResult, TransportStream};

const CLIPBOARD_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);
const CLIPBOARD_READ_CHUNK: usize = 64 * 1024;

pub(super) struct ClipboardStream {
    socket: StreamSocket,
    reader: DataReader,
    writer: DataWriter,
    peer: Option<DeviceId>,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
    pending_read: Option<Pin<Box<dyn Future<Output = windows::core::Result<u32>> + Send>>>,
    read_buffer: Vec<u8>,
    read_offset: usize,
    wake: Arc<WakeSignal>,
}

impl ClipboardStream {
    pub(super) fn new(socket: StreamSocket, peer: Option<DeviceId>) -> TransportResult<Self> {
        let input = socket.InputStream().map_err(winrt_error)?;
        let reader = DataReader::CreateDataReader(&input).map_err(winrt_error)?;
        reader
            .SetInputStreamOptions(InputStreamOptions::Partial)
            .map_err(winrt_error)?;
        let output = socket.OutputStream().map_err(winrt_error)?;
        let writer = DataWriter::CreateDataWriter(&output).map_err(winrt_error)?;
        Ok(Self {
            socket,
            reader,
            writer,
            peer,
            read_timeout: None,
            write_timeout: None,
            pending_read: None,
            read_buffer: Vec::new(),
            read_offset: 0,
            wake: Arc::new(WakeSignal::default()),
        })
    }
}

impl Read for ClipboardStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.read_offset >= self.read_buffer.len() {
            self.read_buffer.clear();
            self.read_offset = 0;
            if self.pending_read.is_none() {
                let operation = self
                    .reader
                    .LoadAsync(CLIPBOARD_READ_CHUNK as u32)
                    .map_err(|error| std::io::Error::other(format!("WinRT 读取失败：{error}")))?;
                self.pending_read = Some(Box::pin(operation.into_future()));
            }
            let Some(future) = self.pending_read.as_mut() else {
                return Err(std::io::Error::other("WinRT 读取状态缺失"));
            };
            let completed = poll_read_future(future, &self.wake, self.read_timeout)?;
            let Some(result) = completed else {
                return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "WinRT 读取超时"));
            };
            self.pending_read = None;
            let loaded = result.map_err(|error| std::io::Error::other(format!("WinRT 读取失败：{error}")))?;
            if loaded == 0 {
                return Ok(0);
            }
            let mut bytes = vec![0u8; loaded as usize];
            self.reader
                .ReadBytes(&mut bytes)
                .map_err(|error| std::io::Error::other(format!("WinRT 读取缓冲失败：{error}")))?;
            self.read_buffer = bytes;
        }
        let available = &self.read_buffer[self.read_offset..];
        let count = available.len().min(buffer.len());
        buffer[..count].copy_from_slice(&available[..count]);
        self.read_offset += count;
        if self.read_offset == self.read_buffer.len() {
            self.read_buffer.clear();
            self.read_offset = 0;
        }
        Ok(count)
    }
}

impl Write for ClipboardStream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        self.writer
            .WriteBytes(buffer)
            .map_err(|error| std::io::Error::other(format!("WinRT 写入失败：{error}")))?;
        let operation = self
            .writer
            .StoreAsync()
            .map_err(|error| std::io::Error::other(format!("WinRT 提交写入失败：{error}")))?;
        await_u32_operation(operation, self.write_timeout, "WinRT 写入超时")?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let operation = self
            .writer
            .StoreAsync()
            .map_err(|error| std::io::Error::other(format!("WinRT 刷新失败：{error}")))?;
        let timeout = self.write_timeout.or(Some(CLIPBOARD_FLUSH_TIMEOUT));
        await_u32_operation(operation, timeout, "WinRT 刷新超时")?;
        Ok(())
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
        self.pending_read = None;
        self.read_buffer.clear();
        self.read_offset = 0;
        let _ = self.reader.Close();
        let _ = self.writer.Close();
        let _ = self.socket.Close();
        Ok(())
    }
}

impl Drop for ClipboardStream {
    fn drop(&mut self) {
        let _ = self.close_stream();
    }
}

#[derive(Default)]
struct WakeSignal {
    notified: Mutex<bool>,
    condvar: Condvar,
}

impl Wake for WakeSignal {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let mut notified = match self.notified.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        };
        *notified = true;
        self.condvar.notify_all();
    }
}

fn deadline_after(timeout: Option<Duration>) -> std::io::Result<Option<Instant>> {
    timeout
        .map(|timeout| {
            Instant::now()
                .checked_add(timeout)
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "WinRT 超时值溢出"))
        })
        .transpose()
}

fn wait_until<F>(
    mut future: Pin<&mut F>,
    signal: &Arc<WakeSignal>,
    deadline: Option<Instant>,
) -> std::io::Result<Option<F::Output>>
where
    F: Future + ?Sized,
{
    let waker = Waker::from(signal.clone());
    let mut context = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return Ok(Some(output));
        }
        let now = Instant::now();
        if let Some(deadline) = deadline {
            if now >= deadline {
                return Ok(None);
            }
        }
        let mut notified = match signal.notified.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        };
        if !*notified {
            match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(now);
                    let wait = match signal.condvar.wait_timeout(notified, remaining) {
                        Ok(wait) => wait,
                        Err(poison) => poison.into_inner(),
                    };
                    notified = wait.0;
                    if wait.1.timed_out() && !*notified {
                        return Ok(None);
                    }
                }
                None => {
                    notified = match signal.condvar.wait(notified) {
                        Ok(guard) => guard,
                        Err(poison) => poison.into_inner(),
                    };
                }
            }
        }
        *notified = false;
    }
}

fn await_u32_operation(
    operation: DataReaderLoadOperation,
    timeout: Option<Duration>,
    timeout_message: &'static str,
) -> std::io::Result<u32> {
    let Some(deadline) = deadline_after(timeout)? else {
        return operation
            .join()
            .map_err(|error| std::io::Error::other(format!("WinRT 异步操作失败：{error}")));
    };
    let cancel_operation = operation.clone();
    let future = operation.into_future();
    let signal = Arc::new(WakeSignal::default());
    let mut future = pin!(future);
    match wait_until(future.as_mut(), &signal, Some(deadline))? {
        Some(result) => result.map_err(|error| std::io::Error::other(format!("WinRT 异步操作失败：{error}"))),
        None => {
            let _ = cancel_operation.Cancel();
            Err(std::io::Error::new(std::io::ErrorKind::TimedOut, timeout_message))
        }
    }
}

fn poll_read_future(
    future: &mut Pin<Box<dyn Future<Output = windows::core::Result<u32>> + Send>>,
    signal: &Arc<WakeSignal>,
    timeout: Option<Duration>,
) -> std::io::Result<Option<windows::core::Result<u32>>> {
    let deadline = deadline_after(timeout)?;
    wait_until(future.as_mut(), signal, deadline)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::future::pending;

    #[test]
    fn wait_until_returns_ready_result() {
        let signal = Arc::new(WakeSignal::default());
        let mut future = pin!(std::future::ready(Ok::<u32, windows::core::Error>(7)));
        let deadline = deadline_after(Some(Duration::from_millis(50))).unwrap().unwrap();
        let result = wait_until(future.as_mut(), &signal, Some(deadline))
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(result, 7);
    }

    #[test]
    fn wait_until_returns_none_when_deadline_expires() {
        let signal = Arc::new(WakeSignal::default());
        let mut future = pin!(pending::<windows::core::Result<u32>>());
        let deadline = deadline_after(Some(Duration::from_millis(20))).unwrap().unwrap();
        assert!(wait_until(future.as_mut(), &signal, Some(deadline)).unwrap().is_none());
    }

    #[test]
    fn pending_read_survives_timeout_and_completes_later() {
        let state = Arc::new(Mutex::new((false, None::<Waker>)));
        let poll_state = Arc::clone(&state);
        let mut future: Pin<Box<dyn Future<Output = windows::core::Result<u32>> + Send>> =
            Box::pin(std::future::poll_fn(move |context| {
                let mut guard = match poll_state.lock() {
                    Ok(guard) => guard,
                    Err(poison) => poison.into_inner(),
                };
                if guard.0 {
                    Poll::Ready(Ok(7))
                } else {
                    guard.1 = Some(context.waker().clone());
                    Poll::Pending
                }
            }));
        let signal = Arc::new(WakeSignal::default());
        let first = poll_read_future(&mut future, &signal, Some(Duration::from_millis(10))).unwrap();
        assert!(first.is_none());
        let wake_state = Arc::clone(&state);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let waker = {
                let mut guard = match wake_state.lock() {
                    Ok(guard) => guard,
                    Err(poison) => poison.into_inner(),
                };
                guard.0 = true;
                guard.1.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        });
        let result = poll_read_future(&mut future, &signal, Some(Duration::from_secs(1)))
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(result, 7);
    }
}
