//! Windows 平台适配：WinRT 负责发现、配对、服务广播与 RFCOMM 连接。
//!
//! 本轮只能在 Linux 上做 msvc 目标检查，实际蓝牙行为需在 Windows 真机验收。

mod clipboard;
mod diagnostics;
mod identity;

use std::collections::HashSet;
use std::future::{Future, IntoFuture};
use std::io::{Read, Write};
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use bt_core::{BtError, BtErrorKind, Channel, DeviceId, ProtectionLevel};
use windows::core::{Ref, GUID, HSTRING};
use windows::Devices::Bluetooth::Rfcomm::{RfcommDeviceServicesResult, RfcommServiceId, RfcommServiceProvider};
use windows::Devices::Bluetooth::{BluetoothAdapter, BluetoothCacheMode, BluetoothDevice, BluetoothError};
use windows::Devices::Enumeration::{
    DeviceInformation, DeviceInformationUpdate, DevicePairingKinds, DevicePairingRequestedEventArgs,
    DevicePairingResultStatus, DeviceWatcher,
};
use windows::Foundation::TypedEventHandler;
use windows::Networking::Sockets::{SocketProtectionLevel, StreamSocket, StreamSocketListener};
use windows::Storage::Streams::{DataReader, DataWriter, InputStreamOptions};

use crate::{
    AcceptHandler, DiscoveredDevice, Discovery, PairAnswer, PairPrompt, PairPromptKind, PairRequestToken, Pairing,
    PromptCancelHandler, PromptHandler, RfcommConnector, RfcommService, ServiceOptions, TransportResult,
    TransportStream,
};

use crate::policy::{
    accepts_confirmation, parse_six_digit_passkey, passkey_prompt_kind, windows_clipboard_protection,
    WindowsClipboardProtection,
};
use clipboard::ClipboardStream;

use diagnostics::{
    clipboard_accept_error, connect_stage_error, connect_thread_error, emit, hresult_detail, io_error_detail,
    AcceptDiagnostics, AcceptStage,
};

const INCOMING_QUERY_TIMEOUT: Duration = Duration::from_secs(5);
const SDP_TIMEOUT: Duration = Duration::from_secs(5);
const DEVICE_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
const PAIR_OPERATION_TIMEOUT: Duration = Duration::from_secs(60);
const UNPAIR_OPERATION_TIMEOUT: Duration = Duration::from_secs(15);
const SERVICE_START_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_RFCOMM_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_STREAM_IO_TIMEOUT: Duration = Duration::from_secs(30);
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(20);
const WINRT_CANCEL_CLEANUP_TIMEOUT: Duration = Duration::from_millis(500);
const WINRT_READ_CHUNK: u32 = 64 * 1024;

#[derive(Debug)]
enum AwaitError {
    Winrt(windows::core::Error),
    Timeout,
    Canceled,
}

#[derive(Default)]
struct WaitSignal {
    notified: Mutex<bool>,
    condvar: Condvar,
}

impl Wake for WaitSignal {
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

fn operation_deadline(timeout: Duration) -> std::io::Result<Instant> {
    Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "WinRT 超时值溢出"))
}

enum WaitOutcome<T> {
    Ready(T),
    TimedOut,
    Canceled,
}

fn wait_future_until<F>(
    mut future: Pin<&mut F>,
    signal: &Arc<WaitSignal>,
    deadline: Instant,
    cancel_flag: Option<&AtomicBool>,
) -> WaitOutcome<F::Output>
where
    F: Future + ?Sized,
{
    let waker = Waker::from(signal.clone());
    let mut context = Context::from_waker(&waker);
    loop {
        if let Some(flag) = cancel_flag {
            if flag.load(Ordering::Acquire) {
                return WaitOutcome::Canceled;
            }
        }
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return WaitOutcome::Ready(output);
        }
        let now = Instant::now();
        if now >= deadline {
            return WaitOutcome::TimedOut;
        }
        let mut notified = match signal.notified.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        };
        if !*notified {
            let remaining = deadline.saturating_duration_since(now);
            let wait_for = if cancel_flag.is_some() {
                remaining.min(CANCEL_POLL_INTERVAL)
            } else {
                remaining
            };
            let (guard, _) = match signal.condvar.wait_timeout(notified, wait_for) {
                Ok(wait) => wait,
                Err(poison) => poison.into_inner(),
            };
            notified = guard;
        }
        *notified = false;
    }
}

fn drain_future_bounded<F>(future: Pin<&mut F>, timeout: Duration)
where
    F: Future + ?Sized,
{
    let Some(deadline) = Instant::now().checked_add(timeout) else {
        return;
    };
    let signal = Arc::new(WaitSignal::default());
    let _ = wait_future_until(future, &signal, deadline, None);
}

fn await_winrt_operation<T, F, C>(
    future: F,
    cancel: C,
    deadline: Instant,
    cancel_flag: Option<&AtomicBool>,
) -> Result<T, AwaitError>
where
    F: Future<Output = windows::core::Result<T>>,
    C: FnOnce(),
{
    let mut cancel_action = Some(cancel);
    let signal = Arc::new(WaitSignal::default());
    let mut future = pin!(future);
    match wait_future_until(future.as_mut(), &signal, deadline, cancel_flag) {
        WaitOutcome::Ready(result) => result.map_err(AwaitError::Winrt),
        WaitOutcome::TimedOut => {
            if let Some(action) = cancel_action.take() {
                action();
            }
            Err(AwaitError::Timeout)
        }
        WaitOutcome::Canceled => {
            if let Some(action) = cancel_action.take() {
                action();
            }
            Err(AwaitError::Canceled)
        }
    }
}

struct PendingLoad<E> {
    cancel: Box<dyn FnMut() + Send>,
    future: Pin<Box<dyn Future<Output = Result<u32, E>> + Send>>,
}

struct PendingRead<E> {
    pending: Option<PendingLoad<E>>,
    buffered: Vec<u8>,
    buffer_offset: usize,
}

impl<E> Default for PendingRead<E> {
    fn default() -> Self {
        Self {
            pending: None,
            buffered: Vec::new(),
            buffer_offset: 0,
        }
    }
}

enum PendingPoll<E> {
    Loaded(u32),
    Winrt(E),
    TimedOut,
    Canceled,
    Idle,
}

impl<E> PendingRead<E> {
    fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    fn start_load(
        &mut self,
        cancel: Box<dyn FnMut() + Send>,
        future: Pin<Box<dyn Future<Output = Result<u32, E>> + Send>>,
    ) {
        debug_assert!(self.pending.is_none(), "不得并行启动第二个 WinRT LoadAsync");
        debug_assert!(self.buffer_offset >= self.buffered.len(), "新读取前必须消费完暂存字节");
        self.buffered.clear();
        self.buffer_offset = 0;
        self.pending = Some(PendingLoad { cancel, future });
    }

    fn copy_buffered(&mut self, target: &mut [u8]) -> usize {
        if target.is_empty() {
            return 0;
        }
        let available = self.buffered.len().saturating_sub(self.buffer_offset);
        let count = available.min(target.len());
        if count == 0 {
            return 0;
        }
        let end = self.buffer_offset + count;
        target[..count].copy_from_slice(&self.buffered[self.buffer_offset..end]);
        self.buffer_offset = end;
        if self.buffer_offset == self.buffered.len() {
            self.buffered.clear();
            self.buffer_offset = 0;
        }
        count
    }

    fn stage_loaded(&mut self, bytes: Vec<u8>) {
        debug_assert!(self.buffer_offset >= self.buffered.len());
        self.buffered = bytes;
        self.buffer_offset = 0;
    }

    fn await_pending(&mut self, deadline: Instant, cancel_flag: Option<&AtomicBool>) -> PendingPoll<E> {
        let signal = Arc::new(WaitSignal::default());
        let waker = Waker::from(signal.clone());
        let mut context = Context::from_waker(&waker);
        loop {
            if cancel_flag.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return PendingPoll::Canceled;
            }
            let ready = match self.pending.as_mut() {
                Some(pending) => match pending.future.as_mut().poll(&mut context) {
                    Poll::Ready(result) => Some(result),
                    Poll::Pending => None,
                },
                None => return PendingPoll::Idle,
            };
            if let Some(result) = ready {
                return match result {
                    Ok(loaded) => {
                        self.pending = None;
                        PendingPoll::Loaded(loaded)
                    }
                    Err(error) => {
                        if let Some(mut pending) = self.pending.take() {
                            (pending.cancel)();
                        }
                        PendingPoll::Winrt(error)
                    }
                };
            }
            let now = Instant::now();
            if now >= deadline {
                return PendingPoll::TimedOut;
            }
            let mut notified = match signal.notified.lock() {
                Ok(guard) => guard,
                Err(poison) => poison.into_inner(),
            };
            if !*notified {
                let remaining = deadline.saturating_duration_since(now);
                let wait_for = if cancel_flag.is_some() {
                    remaining.min(CANCEL_POLL_INTERVAL)
                } else {
                    remaining
                };
                let (guard, _) = match signal.condvar.wait_timeout(notified, wait_for) {
                    Ok(wait) => wait,
                    Err(poison) => poison.into_inner(),
                };
                notified = guard;
            }
            *notified = false;
        }
    }

    fn cancel_and_drain(&mut self, cleanup_timeout: Duration) {
        let Some(mut pending) = self.pending.take() else {
            return;
        };
        (pending.cancel)();
        drain_future_bounded(pending.future.as_mut(), cleanup_timeout);
    }

    fn clear_buffered(&mut self) {
        self.buffered.clear();
        self.buffer_offset = 0;
    }
}

fn await_bt_operation<T, F, C>(
    future: F,
    cancel: C,
    timeout: Duration,
    cancel_flag: Option<&AtomicBool>,
    map_error: impl FnOnce(windows::core::Error) -> BtError,
    timeout_error: impl FnOnce() -> BtError,
) -> Result<T, BtError>
where
    F: Future<Output = windows::core::Result<T>>,
    C: FnOnce(),
{
    let deadline = match operation_deadline(timeout) {
        Ok(deadline) => deadline,
        Err(_) => return Err(timeout_error()),
    };
    match await_winrt_operation(future, cancel, deadline, cancel_flag) {
        Ok(value) => Ok(value),
        Err(AwaitError::Winrt(error)) => Err(map_error(error)),
        Err(AwaitError::Timeout) => Err(timeout_error()),
        Err(AwaitError::Canceled) => Err(BtError::canceled("WinRT 操作已取消")),
    }
}

struct ScanSession {
    watcher: DeviceWatcher,
    tokens: Vec<i64>,
    cancel: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<()>,
}

struct ServiceSession {
    provider: RfcommServiceProvider,
    listener: StreamSocketListener,
    handler: AcceptHandler,
    uuid: String,
}

struct RfcommStream {
    socket: StreamSocket,
    reader: DataReader,
    writer: DataWriter,
    peer: Option<DeviceId>,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
    pending: PendingRead<windows::core::Error>,
    canceled: Arc<AtomicBool>,
}

impl RfcommStream {
    fn new(socket: StreamSocket, peer: Option<DeviceId>) -> TransportResult<Self> {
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
            pending: PendingRead::default(),
            canceled: Arc::new(AtomicBool::new(false)),
        })
    }
}

impl Read for RfcommStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.canceled.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "WinRT 读取已取消",
            ));
        }
        let staged = self.pending.copy_buffered(buffer);
        if staged > 0 {
            return Ok(staged);
        }
        if !self.pending.has_pending() {
            let operation = self
                .reader
                .LoadAsync(WINRT_READ_CHUNK)
                .map_err(|error| std::io::Error::other(format!("WinRT 读取失败：{error}")))?;
            let cancel = operation.clone();
            let future = Box::pin(operation.into_future());
            self.pending.start_load(
                Box::new(move || {
                    let _ = cancel.Cancel();
                }),
                future,
            );
        }
        let timeout = self.read_timeout.unwrap_or(DEFAULT_STREAM_IO_TIMEOUT);
        let deadline = operation_deadline(timeout)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string()))?;
        match self.pending.await_pending(deadline, Some(&self.canceled)) {
            PendingPoll::Loaded(0) => Ok(0),
            PendingPoll::Loaded(loaded) => {
                let mut bytes = vec![0u8; loaded as usize];
                if let Err(error) = self.reader.ReadBytes(&mut bytes) {
                    self.pending.cancel_and_drain(WINRT_CANCEL_CLEANUP_TIMEOUT);
                    return Err(std::io::Error::other(format!("WinRT 读取缓冲失败：{error}")));
                }
                self.pending.stage_loaded(bytes);
                let count = self.pending.copy_buffered(buffer);
                if count == 0 {
                    return Err(std::io::Error::other("WinRT 读取未返回任何字节"));
                }
                Ok(count)
            }
            PendingPoll::Winrt(error) => {
                self.pending.cancel_and_drain(WINRT_CANCEL_CLEANUP_TIMEOUT);
                Err(std::io::Error::other(format!("WinRT 读取失败：{error}")))
            }
            PendingPoll::TimedOut => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "WinRT 读取超时")),
            PendingPoll::Canceled => {
                self.pending.cancel_and_drain(WINRT_CANCEL_CLEANUP_TIMEOUT);
                Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionAborted,
                    "WinRT 读取已取消",
                ))
            }
            PendingPoll::Idle => Err(std::io::Error::other("WinRT 读取状态缺失")),
        }
    }
}

impl Write for RfcommStream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.writer
            .WriteBytes(buffer)
            .map_err(|error| std::io::Error::other(format!("WinRT 写入失败：{error}")))?;
        let timeout = self.write_timeout.unwrap_or(DEFAULT_STREAM_IO_TIMEOUT);
        let deadline = operation_deadline(timeout)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string()))?;
        let operation = self
            .writer
            .StoreAsync()
            .map_err(|error| std::io::Error::other(format!("WinRT 提交写入失败：{error}")))?;
        let cancel = operation.clone();
        match await_winrt_operation(
            operation.into_future(),
            || {
                let _ = cancel.Cancel();
            },
            deadline,
            Some(&self.canceled),
        ) {
            Ok(_) => Ok(buffer.len()),
            Err(AwaitError::Winrt(error)) => Err(std::io::Error::other(format!("WinRT 提交写入失败：{error}"))),
            Err(AwaitError::Timeout) => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "WinRT 写入超时")),
            Err(AwaitError::Canceled) => Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "WinRT 写入已取消",
            )),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let timeout = self.write_timeout.unwrap_or(DEFAULT_STREAM_IO_TIMEOUT);
        let deadline = operation_deadline(timeout)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string()))?;
        let operation = self
            .writer
            .StoreAsync()
            .map_err(|error| std::io::Error::other(format!("WinRT 刷新失败：{error}")))?;
        let cancel = operation.clone();
        match await_winrt_operation(
            operation.into_future(),
            || {
                let _ = cancel.Cancel();
            },
            deadline,
            Some(&self.canceled),
        ) {
            Ok(_) => Ok(()),
            Err(AwaitError::Winrt(error)) => Err(std::io::Error::other(format!("WinRT 刷新失败：{error}"))),
            Err(AwaitError::Timeout) => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "WinRT 刷新超时")),
            Err(AwaitError::Canceled) => Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "WinRT 刷新已取消",
            )),
        }
    }
}

impl TransportStream for RfcommStream {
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
        self.pending.cancel_and_drain(WINRT_CANCEL_CLEANUP_TIMEOUT);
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

impl Drop for RfcommStream {
    fn drop(&mut self) {
        let _ = self.close_stream();
    }
}

pub struct WinRtTransport {
    devices: Arc<Mutex<Vec<DiscoveredDevice>>>,
    scan: Mutex<Option<ScanSession>>,
    prompt_handler: Arc<Mutex<Option<PromptHandler>>>,
    prompt_cancel_handler: Arc<Mutex<Option<PromptCancelHandler>>>,
    service: Mutex<Option<ServiceSession>>,
    clipboard: bool,
}

impl std::fmt::Debug for WinRtTransport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("WinRtTransport").finish_non_exhaustive()
    }
}

impl WinRtTransport {
    pub fn new() -> Result<Self, BtError> {
        Self::with_role(false)
    }

    pub(crate) fn new_clipboard() -> Result<Self, BtError> {
        Self::with_role(true)
    }

    fn with_role(clipboard: bool) -> Result<Self, BtError> {
        Ok(Self {
            devices: Arc::new(Mutex::new(Vec::new())),
            scan: Mutex::new(None),
            prompt_handler: Arc::new(Mutex::new(None)),
            prompt_cancel_handler: Arc::new(Mutex::new(None)),
            service: Mutex::new(None),
            clipboard,
        })
    }

    fn snapshot(&self) -> Vec<DiscoveredDevice> {
        self.devices.lock().map(|devices| devices.clone()).unwrap_or_default()
    }

    fn stop_watcher(&self) {
        let session = self.scan.lock().ok().and_then(|mut scan| scan.take());
        if let Some(session) = session {
            session.cancel.store(true, Ordering::SeqCst);
            let _ = session.watcher.Stop();
            for token in &session.tokens {
                let _ = session.watcher.RemoveAdded(*token);
            }
            let _ = session.handle.join();
        }
    }

    fn lookup_device(&self, device: &DeviceId) -> Result<BluetoothDevice, BtError> {
        let address = address_to_u64(device);
        let pending = BluetoothDevice::FromBluetoothAddressAsync(address)
            .map_err(|error| map_connect_error(self.clipboard, "设备查询", "FromBluetoothAddressAsync", error))?;
        let cancel = pending.clone();
        let clipboard = self.clipboard;
        await_bt_operation(
            pending.into_future(),
            || {
                let _ = cancel.Cancel();
            },
            DEVICE_LOOKUP_TIMEOUT,
            None,
            |error| map_connect_error(clipboard, "设备查询", "FromBluetoothAddressAsync", error),
            || {
                if clipboard {
                    BtError::timeout("WinRT 连接失败：设备查询（超时）")
                } else {
                    BtError::timeout("WinRT 设备查询超时")
                }
            },
        )
    }

    fn device_for(&self, device: &DeviceId) -> Result<BluetoothDevice, BtError> {
        self.lookup_device(device)
    }

    fn service_id(uuid: &str) -> Result<RfcommServiceId, BtError> {
        let value = parse_uuid(uuid)?;
        RfcommServiceId::FromUuid(GUID::from_u128(value)).map_err(winrt_error)
    }

    fn rfcomm_services_raw(
        bluetooth: &BluetoothDevice,
        service_id: &RfcommServiceId,
    ) -> Result<RfcommDeviceServicesResult, SdpLookupError> {
        // 远端服务可能在配对后才启动；SDP 缓存会漏掉新服务，服务发现必须实时查询。
        let operation = bluetooth
            .GetRfcommServicesForIdWithCacheModeAsync(service_id, BluetoothCacheMode::Uncached)
            .map_err(|error| SdpLookupError::winrt("服务发现", "GetRfcommServicesForIdWithCacheModeAsync", error))?;
        let cancel = operation.clone();
        let deadline = operation_deadline(SDP_TIMEOUT).map_err(|_| SdpLookupError::Timeout)?;
        let result = match await_winrt_operation(
            operation.into_future(),
            || {
                let _ = cancel.Cancel();
            },
            deadline,
            None,
        ) {
            Ok(result) => result,
            Err(AwaitError::Winrt(error)) => {
                return Err(SdpLookupError::winrt(
                    "服务发现",
                    "GetRfcommServicesForIdWithCacheModeAsync",
                    error,
                ))
            }
            Err(AwaitError::Timeout | AwaitError::Canceled) => return Err(SdpLookupError::Timeout),
        };
        let status = result
            .Error()
            .map_err(|error| SdpLookupError::winrt("服务发现", "RfcommDeviceServicesResult.Error", error))?;
        if status == BluetoothError::Success {
            Ok(result)
        } else {
            Err(SdpLookupError::Status(status))
        }
    }

    fn rfcomm_services(
        bluetooth: &BluetoothDevice,
        service_id: &RfcommServiceId,
        clipboard: bool,
    ) -> Result<RfcommDeviceServicesResult, BtError> {
        Self::rfcomm_services_raw(bluetooth, service_id).map_err(|error| error.into_bt_error(clipboard))
    }

    fn paired_device_ids(deadline: Instant) -> Result<crate::policy::PairedEnumeration, BtError> {
        let selector = BluetoothDevice::GetDeviceSelectorFromPairingState(true).map_err(pairing_error)?;
        let operation = DeviceInformation::FindAllAsyncAqsFilter(&selector).map_err(pairing_error)?;
        let cancel = operation.clone();
        let found = await_pairing_operation(
            operation.into_future(),
            || {
                let _ = cancel.Cancel();
            },
            deadline,
        )?;
        let size = found.Size().map_err(pairing_error)?;
        let mut entries = Vec::with_capacity(size as usize);
        for index in 0..size {
            let entry = found
                .GetAt(index)
                .ok()
                .and_then(|info| info.Id().ok())
                .and_then(|id| parse_mac_from_id(&id.to_string()));
            entries.push(entry);
        }
        Ok(crate::policy::collect_paired_records(entries))
    }
}

impl Discovery for WinRtTransport {
    fn start_scan(&self, duration: Option<Duration>) -> TransportResult<()> {
        self.stop_watcher();
        let devices = self.devices.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let paired = Arc::new(crate::policy::scan_paired_ids(Self::paired_device_ids(
            Instant::now() + INCOMING_QUERY_TIMEOUT,
        )));
        let selector = BluetoothDevice::GetDeviceSelector().map_err(winrt_error)?;
        let watcher = DeviceInformation::CreateWatcherAqsFilter(&selector).map_err(winrt_error)?;
        let added_store = devices.clone();
        let added_paired = paired.clone();
        let added = watcher
            .Added(&TypedEventHandler::new(move |_sender, info: Ref<DeviceInformation>| {
                if let Some(info) = info.as_ref() {
                    if let Some(mut device) = device_from_information(info) {
                        mark_paired(&mut device, &added_paired);
                        if let Ok(mut devices) = added_store.lock() {
                            upsert_device(&mut devices, device);
                        }
                    }
                }
                Ok(())
            }))
            .map_err(winrt_error)?;
        let updated = watcher
            .Updated(&TypedEventHandler::new(
                move |_sender, update: Ref<DeviceInformationUpdate>| {
                    if let Some(update) = update.as_ref() {
                        let _ = update.Id();
                    }
                    Ok(())
                },
            ))
            .map_err(winrt_error)?;
        let removed_store = devices.clone();
        let removed = watcher
            .Removed(&TypedEventHandler::new(
                move |_sender, update: Ref<DeviceInformationUpdate>| {
                    if let Some(update) = update.as_ref() {
                        if let Some(mac) = parse_mac_from_id(&update.Id().unwrap_or_default().to_string()) {
                            if let Ok(mut devices) = removed_store.lock() {
                                devices.retain(|device| device.id != mac);
                            }
                        }
                    }
                    Ok(())
                },
            ))
            .map_err(winrt_error)?;
        watcher.Start().map_err(winrt_error)?;
        let timer_watcher = watcher.clone();
        let timer_cancel = cancel.clone();
        let handle = std::thread::spawn(move || {
            let deadline = duration
                .map(|duration| std::time::Instant::now() + duration)
                .unwrap_or_else(|| std::time::Instant::now() + Duration::from_secs(10));
            while std::time::Instant::now() < deadline && !timer_cancel.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(200));
            }
            let _ = timer_watcher.Stop();
        });
        *self.scan.lock().map_err(|_| BtError::internal("扫描状态被投毒"))? = Some(ScanSession {
            watcher,
            tokens: vec![added, updated, removed],
            cancel,
            handle,
        });
        Ok(())
    }

    fn cancel_scan(&self) -> TransportResult<()> {
        self.stop_watcher();
        Ok(())
    }

    fn devices(&self) -> Vec<DiscoveredDevice> {
        self.snapshot()
    }

    fn local_address(&self) -> Option<DeviceId> {
        let operation = BluetoothAdapter::GetDefaultAsync().ok()?;
        let cancel = operation.clone();
        let deadline = operation_deadline(INCOMING_QUERY_TIMEOUT).ok()?;
        let adapter = await_winrt_operation(
            operation.into_future(),
            || {
                let _ = cancel.Cancel();
            },
            deadline,
            None,
        )
        .ok()?;
        let address = adapter.BluetoothAddress().ok()?;
        (address != 0).then(|| u64_to_device_id(address))
    }

    fn query_paired(&self, device: &DeviceId) -> TransportResult<bool> {
        query_system_paired_result(device, Instant::now() + INCOMING_QUERY_TIMEOUT)
    }
}

impl Pairing for WinRtTransport {
    fn pair(&self, device: &DeviceId) -> TransportResult<()> {
        let bluetooth = self.device_for(device)?;
        let information = bluetooth.DeviceInformation().map_err(winrt_error)?;
        let pairing = information.Pairing().map_err(winrt_error)?;
        let custom = pairing.Custom().map_err(winrt_error)?;
        let prompt_handler = self.prompt_handler.clone();
        let prompt_cancel_handler = self.prompt_cancel_handler.clone();
        let active_request: Arc<Mutex<Option<PairRequestToken>>> = Arc::new(Mutex::new(None));
        let active_for_event = active_request.clone();
        let cancel_for_event = prompt_cancel_handler.clone();
        let cancel_in_event = cancel_for_event.clone();
        let target = *device;
        let requested = custom
            .PairingRequested(&TypedEventHandler::new(
                move |_sender, args: Ref<DevicePairingRequestedEventArgs>| {
                    if let Some(args) = args.as_ref() {
                        handle_pairing_request(args, target, &prompt_handler, &cancel_in_event, &active_for_event);
                    }
                    Ok(())
                },
            ))
            .map_err(winrt_error)?;
        let kinds = pairing_kinds();
        let operation = match custom.PairAsync(kinds) {
            Ok(operation) => operation,
            Err(error) => {
                let _ = custom.RemovePairingRequested(requested);
                return Err(winrt_error(error));
            }
        };
        let cancel = operation.clone();
        let outcome = match operation_deadline(PAIR_OPERATION_TIMEOUT) {
            Ok(deadline) => await_winrt_operation(
                operation.into_future(),
                || {
                    let _ = cancel.Cancel();
                },
                deadline,
                None,
            ),
            Err(_) => Err(AwaitError::Timeout),
        };
        let _ = custom.RemovePairingRequested(requested);
        let leftover = active_request.lock().ok().and_then(|mut slot| slot.take());
        if let Some(token) = leftover {
            notify_cancel(&cancel_for_event, token);
        }
        let result = match outcome {
            Ok(result) => result,
            Err(AwaitError::Winrt(error)) => return Err(winrt_error(error)),
            Err(AwaitError::Timeout) => {
                return Err(BtError::timeout(format!(
                    "WinRT 配对超时（{} 秒）",
                    PAIR_OPERATION_TIMEOUT.as_secs()
                )))
            }
            Err(AwaitError::Canceled) => return Err(BtError::canceled("WinRT 配对已取消")),
        };
        match result.Status().map_err(winrt_error)? {
            DevicePairingResultStatus::Paired | DevicePairingResultStatus::AlreadyPaired => {
                if let Ok(mut devices) = self.devices.lock() {
                    set_device_paired(&mut devices, *device, true);
                }
                Ok(())
            }
            other => Err(BtError::new(
                BtErrorKind::Permission,
                format!("WinRT 配对未成功：{other:?}"),
            )),
        }
    }

    fn answer(&self, _accept: bool) -> TransportResult<()> {
        Ok(())
    }

    fn unpair(&self, device: &DeviceId) -> TransportResult<()> {
        let bluetooth = self.device_for(device)?;
        let information = bluetooth.DeviceInformation().map_err(winrt_error)?;
        let operation = information
            .Pairing()
            .map_err(winrt_error)?
            .UnpairAsync()
            .map_err(winrt_error)?;
        let cancel = operation.clone();
        await_bt_operation(
            operation.into_future(),
            || {
                let _ = cancel.Cancel();
            },
            UNPAIR_OPERATION_TIMEOUT,
            None,
            winrt_error,
            || BtError::timeout("WinRT 取消配对超时"),
        )?;
        if let Ok(mut devices) = self.devices.lock() {
            set_device_paired(&mut devices, *device, false);
        }
        Ok(())
    }

    fn set_prompt_handler(&self, handler: Option<PromptHandler>) {
        if let Ok(mut slot) = self.prompt_handler.lock() {
            *slot = handler;
        }
    }

    fn set_prompt_cancel_handler(&self, handler: Option<PromptCancelHandler>) {
        if let Ok(mut slot) = self.prompt_cancel_handler.lock() {
            *slot = handler;
        }
    }
}

fn pairing_kinds() -> DevicePairingKinds {
    DevicePairingKinds::ConfirmOnly
        | DevicePairingKinds::ProvidePin
        | DevicePairingKinds::DisplayPin
        | DevicePairingKinds::ConfirmPinMatch
}

fn clear_active_request(active: &Arc<Mutex<Option<PairRequestToken>>>, token: &PairRequestToken) {
    if let Ok(mut slot) = active.lock() {
        if slot.as_ref().is_some_and(|current| current.id() == token.id()) {
            *slot = None;
        }
    }
}

fn notify_cancel(cancel_handler: &Arc<Mutex<Option<PromptCancelHandler>>>, token: PairRequestToken) {
    token.cancel();
    let handler = cancel_handler.lock().ok().and_then(|slot| slot.clone());
    if let Some(handler) = handler {
        handler(token);
    }
}

fn reject_pairing_request(
    active: &Arc<Mutex<Option<PairRequestToken>>>,
    cancel_handler: &Arc<Mutex<Option<PromptCancelHandler>>>,
    token: &PairRequestToken,
) {
    // WinRT 的 DevicePairingRequestedEventArgs 没有 Reject 方法：回调返回且不调用 Accept 即拒绝，
    // 同时向取消回调通知该令牌，确保后端不会遗留等待应答的配对提示。
    clear_active_request(active, token);
    notify_cancel(cancel_handler, token.clone());
}

fn accept_pairing_request(
    args: &DevicePairingRequestedEventArgs,
    active: &Arc<Mutex<Option<PairRequestToken>>>,
    cancel_handler: &Arc<Mutex<Option<PromptCancelHandler>>>,
    token: &PairRequestToken,
    pin: Option<&str>,
) {
    let accepted = match pin {
        Some(pin) => args.AcceptWithPin(&HSTRING::from(pin)),
        None => args.Accept(),
    };
    match accepted {
        Ok(()) => clear_active_request(active, token),
        Err(_) => reject_pairing_request(active, cancel_handler, token),
    }
}

fn handle_pairing_request(
    args: &DevicePairingRequestedEventArgs,
    device: DeviceId,
    handler: &Arc<Mutex<Option<PromptHandler>>>,
    cancel_handler: &Arc<Mutex<Option<PromptCancelHandler>>>,
    active: &Arc<Mutex<Option<PairRequestToken>>>,
) {
    let token = PairRequestToken::new();
    if let Ok(mut slot) = active.lock() {
        if let Some(previous) = slot.replace(token.clone()) {
            notify_cancel(cancel_handler, previous);
        }
    }
    let ask = |kind: PairPromptKind| {
        handler
            .lock()
            .ok()
            .and_then(|handler| handler.clone())
            .map(|handler| {
                handler(PairPrompt {
                    device,
                    kind,
                    active_pairing: true,
                    request: token.clone(),
                })
            })
            .unwrap_or(PairAnswer::Reject)
    };
    let Ok(pairing_kind) = args.PairingKind() else {
        reject_pairing_request(active, cancel_handler, &token);
        return;
    };
    match pairing_kind {
        DevicePairingKinds::ConfirmOnly => {
            if accepts_confirmation(&ask(PairPromptKind::Confirm)) {
                accept_pairing_request(args, active, cancel_handler, &token, None);
            } else {
                reject_pairing_request(active, cancel_handler, &token);
            }
        }
        DevicePairingKinds::DisplayPin | DevicePairingKinds::ConfirmPinMatch => {
            let passkey = args
                .Pin()
                .ok()
                .and_then(|pin| parse_six_digit_passkey(&pin.to_string()));
            let Some(prompt_kind) = passkey_prompt_kind(passkey) else {
                reject_pairing_request(active, cancel_handler, &token);
                return;
            };
            if accepts_confirmation(&ask(prompt_kind)) {
                accept_pairing_request(args, active, cancel_handler, &token, None);
            } else {
                reject_pairing_request(active, cancel_handler, &token);
            }
        }
        DevicePairingKinds::ProvidePin => match ask(PairPromptKind::Pin) {
            PairAnswer::Pin(pin) if !pin.is_empty() => {
                accept_pairing_request(args, active, cancel_handler, &token, Some(&pin));
            }
            _ => reject_pairing_request(active, cancel_handler, &token),
        },
        _ => {
            if accepts_confirmation(&ask(PairPromptKind::Confirm)) {
                accept_pairing_request(args, active, cancel_handler, &token, None);
            } else {
                reject_pairing_request(active, cancel_handler, &token);
            }
        }
    }
}

impl RfcommConnector for WinRtTransport {
    fn connect_channel(&self, device: &DeviceId, _channel: u8) -> TransportResult<Box<dyn TransportStream>> {
        let _ = device;
        Err(BtError::unsupported("WinRT 不暴露 RFCOMM 通道号，请按服务 UUID 连接"))
    }

    fn connect_service(&self, device: &DeviceId, uuid: &str) -> TransportResult<Box<dyn TransportStream>> {
        self.connect_service_with_options(device, uuid, ServiceOptions::default())
    }

    fn connect_service_with_options(
        &self,
        device: &DeviceId,
        uuid: &str,
        options: ServiceOptions,
    ) -> TransportResult<Box<dyn TransportStream>> {
        if self.clipboard {
            match self.query_paired(device) {
                Ok(true) => {}
                Ok(false) => return Err(BtError::permission("剪贴板通道要求设备已在系统中配对")),
                Err(_) => {
                    return Err(BtError::permission(
                        "无法确认共享主机配对状态；请确认蓝牙服务正常后重试",
                    ))
                }
            }
        }
        let clipboard = self.clipboard;
        let map_error = |stage: &'static str, method: &'static str, error: windows::core::Error| {
            map_connect_error(clipboard, stage, method, error)
        };
        let bluetooth = self.lookup_device(device)?;
        let service_id = Self::service_id(uuid)?;
        let services = Self::rfcomm_services(&bluetooth, &service_id, clipboard)?;
        let services = services
            .Services()
            .map_err(|error| map_error("服务枚举", "RfcommDeviceServicesResult.Services", error))?;
        if services.Size().unwrap_or(0) == 0 {
            return Err(BtError::not_found(format!("设备 {device} 未声明服务 {uuid}")));
        }
        let service = services
            .GetAt(0)
            .map_err(|error| map_error("服务枚举", "RfcommDeviceServicesResult.GetAt", error))?;
        let protection = if self.clipboard {
            match windows_clipboard_protection(options.protection) {
                Ok(WindowsClipboardProtection::EncryptedAuthenticated) => {
                    SocketProtectionLevel::BluetoothEncryptionWithAuthentication
                }
                Err(()) => return Err(BtError::permission("剪贴板通道要求蓝牙认证加密")),
            }
        } else {
            match options.protection {
                ProtectionLevel::Plain => SocketProtectionLevel::PlainSocket,
                ProtectionLevel::Encrypt => SocketProtectionLevel::BluetoothEncryptionWithAuthentication,
                ProtectionLevel::Auto => match service.ProtectionLevel() {
                    Ok(level) if level != SocketProtectionLevel::PlainSocket => level,
                    _ => SocketProtectionLevel::PlainSocket,
                },
            }
        };
        let socket = self.open_socket(&service, protection, options.timeout)?;
        if self.clipboard {
            let actual = match socket_protection(&socket) {
                Ok(level) => level,
                Err(error) => {
                    let _ = socket.Close();
                    return Err(error);
                }
            };
            if !clipboard::accepts_clipboard_protection(actual) {
                let _ = socket.Close();
                return Err(BtError::permission("剪贴板通道未能建立认证加密连接"));
            }
        }
        if self.clipboard {
            return Ok(Box::new(ClipboardStream::with_service(
                socket,
                Some(*device),
                bluetooth,
                service,
            )?));
        }
        Ok(Box::new(RfcommStream::new(socket, Some(*device))?))
    }

    fn find_service(&self, device: &DeviceId, uuid: &str) -> TransportResult<Option<u8>> {
        let bluetooth = self.device_for(device)?;
        let service_id = Self::service_id(uuid)?;
        let services = Self::rfcomm_services(&bluetooth, &service_id, self.clipboard)?;
        let services = services.Services().map_err(winrt_error)?;
        if services.Size().unwrap_or(0) == 0 {
            Ok(None)
        } else {
            Ok(Some(0))
        }
    }
}

impl WinRtTransport {
    fn open_socket(
        &self,
        service: &windows::Devices::Bluetooth::Rfcomm::RfcommDeviceService,
        protection: SocketProtectionLevel,
        timeout: Option<Duration>,
    ) -> Result<StreamSocket, BtError> {
        let clipboard = self.clipboard;
        let map_error = |stage: &'static str, method: &'static str, error: windows::core::Error| {
            map_connect_error(clipboard, stage, method, error)
        };
        let socket = StreamSocket::new().map_err(|error| map_error("套接字创建", "StreamSocket", error))?;
        let hostname = service.ConnectionHostName().map_err(|error| {
            let _ = socket.Close();
            map_error("服务端点", "RfcommDeviceService.ConnectionHostName", error)
        })?;
        let service_name = service.ConnectionServiceName().map_err(|error| {
            let _ = socket.Close();
            map_error("服务端点", "RfcommDeviceService.ConnectionServiceName", error)
        })?;
        let operation = socket
            .ConnectWithProtectionLevelAsync(&hostname, &service_name, protection)
            .map_err(|error| {
                let _ = socket.Close();
                map_error("连接请求", "ConnectWithProtectionLevelAsync", error)
            })?;
        let budget = timeout.unwrap_or(DEFAULT_RFCOMM_CONNECT_TIMEOUT);
        let deadline = match operation_deadline(budget) {
            Ok(deadline) => deadline,
            Err(error) => {
                let _ = socket.Close();
                return Err(if clipboard {
                    connect_thread_error(&error)
                } else {
                    BtError::from(error)
                });
            }
        };
        let cancel = operation.clone();
        match await_winrt_operation(
            operation.into_future(),
            || {
                let _ = cancel.Cancel();
            },
            deadline,
            None,
        ) {
            Ok(()) => Ok(socket),
            Err(AwaitError::Winrt(error)) => {
                let _ = socket.Close();
                Err(map_error("连接", "ConnectWithProtectionLevelAsync", error))
            }
            Err(AwaitError::Timeout) => {
                let _ = socket.Close();
                Err(if clipboard {
                    BtError::timeout("WinRT 连接失败：连接超时（ConnectWithProtectionLevelAsync）")
                } else {
                    BtError::timeout("WinRT RFCOMM 连接超时")
                })
            }
            Err(AwaitError::Canceled) => {
                let _ = socket.Close();
                Err(BtError::canceled(if clipboard {
                    "WinRT 连接失败：连接已取消（ConnectWithProtectionLevelAsync）"
                } else {
                    "WinRT RFCOMM 连接已取消"
                }))
            }
        }
    }
}

impl WinRtTransport {
    fn start_service(
        &self,
        uuid: &str,
        handler: AcceptHandler,
        diagnostics: Option<AcceptDiagnostics>,
    ) -> TransportResult<u8> {
        let service_id = Self::service_id(uuid)?;
        let provider_operation = RfcommServiceProvider::CreateAsync(&service_id).map_err(winrt_error)?;
        let cancel_provider = provider_operation.clone();
        let provider = await_bt_operation(
            provider_operation.into_future(),
            || {
                let _ = cancel_provider.Cancel();
            },
            SERVICE_START_TIMEOUT,
            None,
            winrt_error,
            || BtError::timeout("WinRT 服务启动超时（CreateAsync）"),
        )?;
        let listener = StreamSocketListener::new().map_err(winrt_error)?;
        let clipboard = self.clipboard;
        let callback = handler.clone();
        let accept_diagnostics = if clipboard { diagnostics } else { None };
        listener
            .ConnectionReceived(&TypedEventHandler::new(
                move |_sender, args: Ref<
                    windows::Networking::Sockets::StreamSocketListenerConnectionReceivedEventArgs,
                >| {
                    if let Some(args) = args.as_ref() {
                        match args.Socket() {
                            Ok(socket) => {
                                if clipboard {
                                    let accept = callback.clone();
                                    let worker_diagnostics = accept_diagnostics.clone();
                                    let worker_socket = socket.clone();
                                    let spawned = std::thread::Builder::new()
                                        .name("bt-rfcomm-accept".to_string())
                                        .spawn(move || {
                                            clipboard::accept_socket(worker_socket, accept, worker_diagnostics)
                                        });
                                    if let Err(error) = spawned {
                                        let _ = socket.Close();
                                        emit(
                                            accept_diagnostics.as_ref(),
                                            clipboard_accept_error(
                                                AcceptStage::ThreadStart,
                                                Some(io_error_detail(&error)),
                                            ),
                                        );
                                    }
                                } else if let Ok(stream) = RfcommStream::new(socket, None) {
                                    callback(Box::new(stream));
                                }
                            }
                            Err(error) => {
                                if clipboard {
                                    emit(
                                        accept_diagnostics.as_ref(),
                                        clipboard_accept_error(
                                            AcceptStage::SocketAccess,
                                            Some(hresult_detail(error.code())),
                                        ),
                                    );
                                }
                            }
                        }
                    }
                    Ok(())
                },
            ))
            .map_err(winrt_error)?;
        let service_name = provider
            .ServiceId()
            .map_err(winrt_error)?
            .AsString()
            .map_err(winrt_error)?;
        let bind_operation = if clipboard {
            listener
                .BindServiceNameWithProtectionLevelAsync(
                    &service_name,
                    SocketProtectionLevel::BluetoothEncryptionWithAuthentication,
                )
                .map_err(winrt_error)?
        } else {
            listener.BindServiceNameAsync(&service_name).map_err(winrt_error)?
        };
        let cancel_bind = bind_operation.clone();
        if let Err(error) = await_bt_operation(
            bind_operation.into_future(),
            || {
                let _ = cancel_bind.Cancel();
            },
            SERVICE_START_TIMEOUT,
            None,
            winrt_error,
            || BtError::timeout("WinRT 服务绑定超时"),
        ) {
            let _ = listener.Close();
            return Err(error);
        }
        provider.StartAdvertising(&listener).map_err(winrt_error)?;
        *self.service.lock().map_err(|_| BtError::internal("服务状态被投毒"))? = Some(ServiceSession {
            provider,
            listener,
            handler,
            uuid: uuid.to_string(),
        });
        Ok(0)
    }
}

impl RfcommService for WinRtTransport {
    fn start(&self, uuid: &str, handler: AcceptHandler) -> TransportResult<u8> {
        self.start_service(uuid, handler, None)
    }

    fn start_with_diagnostics(
        &self,
        uuid: &str,
        handler: AcceptHandler,
        on_error: Arc<dyn Fn(BtError) + Send + Sync>,
    ) -> TransportResult<u8> {
        if self.clipboard {
            self.start_service(uuid, handler, Some(on_error))
        } else {
            self.start_service(uuid, handler, None)
        }
    }

    fn stop(&self) -> TransportResult<()> {
        let session = self.service.lock().ok().and_then(|mut service| service.take());
        if let Some(session) = session {
            let _ = session.provider.StopAdvertising();
            let _ = session.listener.Close();
            let _ = session.uuid;
            drop(session.handler);
        }
        Ok(())
    }

    fn is_listening(&self) -> bool {
        self.service.lock().map(|service| service.is_some()).unwrap_or(false)
    }

    fn channel(&self) -> Option<u8> {
        if self.is_listening() {
            Some(0)
        } else {
            None
        }
    }
}

fn device_from_information(info: &DeviceInformation) -> Option<DiscoveredDevice> {
    let id = info.Id().ok()?.to_string();
    let mac = parse_mac_from_id(&id)?;
    let name = info
        .Name()
        .ok()
        .map(|name| name.to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| mac.to_string());
    let paired = info
        .Pairing()
        .ok()
        .and_then(|pairing| pairing.IsPaired().ok())
        .unwrap_or(false);
    Some(DiscoveredDevice {
        id: mac,
        name,
        rssi: None,
        paired,
        connected: false,
        channels: vec![Channel::Opp],
    })
}

fn upsert_device(devices: &mut Vec<DiscoveredDevice>, device: DiscoveredDevice) {
    match devices.iter_mut().find(|existing| existing.id == device.id) {
        Some(existing) => *existing = device,
        None => devices.push(device),
    }
}

fn mark_paired(device: &mut DiscoveredDevice, paired: &HashSet<DeviceId>) {
    if paired.contains(&device.id) {
        device.paired = true;
    }
}

fn set_device_paired(devices: &mut [DiscoveredDevice], id: DeviceId, paired: bool) {
    if let Some(device) = devices.iter_mut().find(|device| device.id == id) {
        device.paired = paired;
    }
}

fn parse_mac_from_id(id: &str) -> Option<DeviceId> {
    let (_, remote) = id.split_once('-')?;
    let candidate = remote.get(..17)?;
    if !is_mac(candidate) {
        return None;
    }
    let terminated = match remote.as_bytes().get(17) {
        None => true,
        Some(byte) => *byte == b'#',
    };
    if !terminated {
        return None;
    }
    DeviceId::parse(candidate).ok()
}

fn is_mac(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 17 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        if index % 3 == 2 {
            if *byte != b':' {
                return false;
            }
        } else if !byte.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

enum SdpLookupError {
    WinRt {
        stage: &'static str,
        method: &'static str,
        error: windows::core::Error,
    },
    Status(BluetoothError),
    Timeout,
}

impl SdpLookupError {
    fn winrt(stage: &'static str, method: &'static str, error: windows::core::Error) -> Self {
        Self::WinRt { stage, method, error }
    }

    fn into_bt_error(self, clipboard: bool) -> BtError {
        match self {
            Self::WinRt { stage, method, error } => map_connect_error(clipboard, stage, method, error),
            Self::Status(status) if clipboard => BtError::new(
                BtErrorKind::Io,
                format!("WinRT 连接失败：服务发现（BluetoothError {status:?}）"),
            ),
            Self::Status(status) => BtError::new(BtErrorKind::Io, format!("WinRT SDP 查询失败：{status:?}")),
            Self::Timeout if clipboard => BtError::timeout("WinRT 连接失败：服务发现（超时）"),
            Self::Timeout => BtError::timeout("WinRT SDP 查询超时"),
        }
    }
}

fn map_connect_error(
    clipboard: bool,
    stage: &'static str,
    method: &'static str,
    error: windows::core::Error,
) -> BtError {
    if clipboard {
        if matches!(stage, "连接" | "连接请求") && error.code().0 as u32 == 0x8007_0005 {
            return BtError::permission(
                "剪贴板通道未满足认证加密要求：旧配对可能未启用认证加密，请在系统蓝牙设置中核对配对码并重新配对（原因码 4）",
            );
        }
        connect_stage_error(stage, method, error)
    } else {
        winrt_error(error)
    }
}

fn address_to_u64(device: &DeviceId) -> u64 {
    let bytes = device.as_bytes();
    u64::from_be_bytes([0, 0, bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]])
}

fn u64_to_device_id(address: u64) -> DeviceId {
    let bytes = address.to_be_bytes();
    DeviceId::from_bytes([bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7]])
}

fn parse_uuid(text: &str) -> Result<u128, BtError> {
    let digits: String = text.chars().filter(|ch| *ch != '-').collect();
    if digits.len() != 32 {
        return Err(BtError::invalid(format!("UUID 长度非法 {text}")));
    }
    u128::from_str_radix(&digits, 16).map_err(|_| BtError::invalid(format!("UUID 解析失败 {text}")))
}

fn socket_protection(socket: &StreamSocket) -> Result<SocketProtectionLevel, BtError> {
    let information = socket
        .Information()
        .map_err(|error| connect_stage_error("保护校验", "StreamSocket.Information", error))?;
    information
        .ProtectionLevel()
        .map_err(|error| connect_stage_error("保护校验", "StreamSocketInformation.ProtectionLevel", error))
}

fn query_system_paired_result(device: &DeviceId, deadline: Instant) -> Result<bool, BtError> {
    let operation = BluetoothDevice::FromBluetoothAddressAsync(address_to_u64(device)).map_err(pairing_error)?;
    let cancel = operation.clone();
    let bluetooth = await_pairing_operation(
        operation.into_future(),
        || {
            let _ = cancel.Cancel();
        },
        deadline,
    )?;
    let information = bluetooth.DeviceInformation().map_err(pairing_error)?;
    let pairing = information.Pairing().map_err(pairing_error)?;
    if pairing.IsPaired().map_err(pairing_error)? {
        return Ok(true);
    }
    crate::policy::query_paired_status(
        device,
        WinRtTransport::paired_device_ids(deadline),
        pairing_incomplete_error,
    )
}

fn pairing_incomplete_error() -> BtError {
    clipboard_accept_error(AcceptStage::Pairing, Some("枚举结果不完整".to_string()))
}

fn pairing_error(error: windows::core::Error) -> BtError {
    clipboard_accept_error(AcceptStage::Pairing, Some(hresult_detail(error.code())))
}

fn pairing_timeout_error() -> BtError {
    BtError::timeout("WinRT 连接失败：系统配对状态（超时）")
}

fn await_pairing_operation<T, F, C>(future: F, cancel: C, deadline: Instant) -> Result<T, BtError>
where
    F: Future<Output = windows::core::Result<T>>,
    C: FnOnce(),
{
    match await_winrt_operation(future, cancel, deadline, None) {
        Ok(value) => Ok(value),
        Err(AwaitError::Winrt(error)) => Err(pairing_error(error)),
        Err(AwaitError::Timeout | AwaitError::Canceled) => Err(pairing_timeout_error()),
    }
}

fn winrt_error(error: windows::core::Error) -> BtError {
    BtError::new(BtErrorKind::Io, format!("WinRT 调用失败：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_mac_is_parsed_from_winrt_id() {
        let id = "Bluetooth#BluetoothAA:BB:CC:00:11:22-DD:EE:FF:00:11:33";
        assert_eq!(parse_mac_from_id(id).unwrap().to_string(), "DD:EE:FF:00:11:33");

        let service = "Bluetooth#BluetoothAA:BB:CC:00:11:22-AA:BB:CC:00:11:44#RFCOMM:00000000:{00001105-0000-1000-8000-00805f9b34fb}";
        assert_eq!(parse_mac_from_id(service).unwrap().to_string(), "AA:BB:CC:00:11:44");
    }

    #[test]
    fn local_only_or_malformed_ids_do_not_yield_a_peer() {
        assert!(parse_mac_from_id("Bluetooth#BluetoothAA:BB:CC:00:11:22").is_none());
        assert!(parse_mac_from_id("Bluetooth#BluetoothAA:BB:CC:00:11:22-9F3C0E2A").is_none());
        assert!(parse_mac_from_id("Bluetooth#BluetoothAA:BB:CC:00:11:22-DD:EE:FF:00:11:33x").is_none());
        assert!(parse_mac_from_id("").is_none());
    }

    #[test]
    fn known_paired_ids_override_aep_pairing_state() {
        let known = DeviceId::parse("DD:EE:FF:00:11:33").unwrap();
        let paired = HashSet::from([known]);
        let mut device = DiscoveredDevice {
            id: known,
            name: "Peer PC".to_string(),
            rssi: None,
            paired: false,
            connected: false,
            channels: vec![Channel::Opp],
        };
        mark_paired(&mut device, &paired);
        assert!(device.paired);

        let mut other = DiscoveredDevice {
            id: DeviceId::parse("AA:BB:CC:00:11:44").unwrap(),
            name: "Other Device".to_string(),
            rssi: None,
            paired: false,
            connected: false,
            channels: vec![Channel::Opp],
        };
        mark_paired(&mut other, &paired);
        assert!(!other.paired);
    }

    #[test]
    fn pairing_updates_cached_device_state() {
        let id = DeviceId::parse("DD:EE:FF:00:11:33").unwrap();
        let mut devices = vec![DiscoveredDevice {
            id,
            name: "Peer PC".to_string(),
            rssi: None,
            paired: false,
            connected: false,
            channels: vec![Channel::Opp],
        }];
        set_device_paired(&mut devices, id, true);
        assert!(devices[0].paired);
        set_device_paired(&mut devices, id, false);
        assert!(!devices[0].paired);
    }

    #[test]
    fn uuid_and_address_helpers_round_trip() {
        const ASSISTANT_UUID: u128 = 0x9F3C0E2A_1B4D_4E6F_8A9B_0C1D2E3F4A5B;
        assert_eq!(
            parse_uuid("9F3C0E2A-1B4D-4E6F-8A9B-0C1D2E3F4A5B").unwrap(),
            ASSISTANT_UUID
        );
        let device = DeviceId::parse("AA:BB:CC:DD:EE:FF").unwrap();
        assert_eq!(address_to_u64(&device), 0x0000_AABB_CCDD_EEFF);
        let paired = DeviceId::parse("00:11:22:33:44:55").unwrap();
        assert_eq!(address_to_u64(&paired), 0x0000_0011_2233_4455);
        assert_eq!(u64_to_device_id(0x0000_0011_2233_4455), paired);
    }

    #[test]
    fn live_pairing_resolves_aep_false_negative_and_partial_is_unknown() {
        let peer = DeviceId::parse("DD:EE:FF:00:11:33").unwrap();
        let listed = crate::policy::PairedEnumeration {
            ids: HashSet::from([peer, DeviceId::parse("AA:BB:CC:00:11:44").unwrap()]),
            unresolved: false,
        };
        assert_eq!(crate::policy::target_pair_status(&peer, &listed), Some(true));
        let other = DeviceId::parse("11:22:33:44:55:66").unwrap();
        assert_eq!(crate::policy::target_pair_status(&other, &listed), Some(false));
        let partial = crate::policy::PairedEnumeration {
            ids: HashSet::new(),
            unresolved: true,
        };
        assert_eq!(crate::policy::target_pair_status(&peer, &partial), None);
        let error = pairing_incomplete_error();
        assert!(error.message().contains("系统配对状态"));
        let transport_error = pairing_error(windows::core::Error::from_hresult(windows::core::HRESULT(
            0x8007_0005u32 as i32,
        )));
        assert!(transport_error.message().contains("系统配对状态"));
    }

    #[test]
    fn pairing_kinds_include_numeric_comparison() {
        let kinds = pairing_kinds();
        assert_eq!(
            kinds & DevicePairingKinds::ConfirmPinMatch,
            DevicePairingKinds::ConfirmPinMatch
        );
        assert_eq!(kinds & DevicePairingKinds::DisplayPin, DevicePairingKinds::DisplayPin);
        assert_eq!(kinds & DevicePairingKinds::ProvidePin, DevicePairingKinds::ProvidePin);
    }

    #[test]
    fn pairing_wait_times_out_and_cancels() {
        let canceled = Arc::new(Mutex::new(false));
        let flag = canceled.clone();
        let error = await_pairing_operation(
            std::future::pending::<windows::core::Result<bool>>(),
            move || {
                if let Ok(mut guard) = flag.lock() {
                    *guard = true;
                }
            },
            Instant::now() + Duration::from_millis(10),
        )
        .unwrap_err();
        assert!(error.message().contains("系统配对状态"));
        assert!(error.message().contains("超时"));
        assert!(canceled.lock().map(|guard| *guard).unwrap_or(false));
    }
    #[test]
    fn bounded_wait_returns_ready_value_before_deadline() {
        let value = await_winrt_operation(
            std::future::ready(Ok::<u32, windows::core::Error>(7)),
            || {},
            Instant::now() + Duration::from_millis(50),
            None,
        )
        .unwrap();
        assert_eq!(value, 7);
    }

    #[test]
    fn bounded_wait_times_out_and_cancels_operation() {
        let canceled = Arc::new(Mutex::new(false));
        let flag = canceled.clone();
        let started = Instant::now();
        let error = await_winrt_operation(
            std::future::pending::<windows::core::Result<u32>>(),
            move || {
                if let Ok(mut guard) = flag.lock() {
                    *guard = true;
                }
            },
            Instant::now() + Duration::from_millis(20),
            None,
        )
        .unwrap_err();
        assert!(matches!(error, AwaitError::Timeout), "应返回超时：{error:?}");
        assert!(canceled.lock().map(|guard| *guard).unwrap_or(false));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn bounded_wait_honors_cancel_signal_and_cancels_operation() {
        let cancel_signal = Arc::new(AtomicBool::new(false));
        let worker_flag = cancel_signal.clone();
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            worker_flag.store(true, Ordering::Release);
        });
        let canceled = Arc::new(Mutex::new(false));
        let flag = canceled.clone();
        let started = Instant::now();
        let error = await_winrt_operation(
            std::future::pending::<windows::core::Result<u32>>(),
            move || {
                if let Ok(mut guard) = flag.lock() {
                    *guard = true;
                }
            },
            Instant::now() + Duration::from_secs(2),
            Some(&cancel_signal),
        )
        .unwrap_err();
        worker.join().unwrap();
        assert!(matches!(error, AwaitError::Canceled), "应返回取消：{error:?}");
        assert!(canceled.lock().map(|guard| *guard).unwrap_or(false));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn bounded_bt_operation_maps_timeout_and_cancel_to_error_kinds() {
        let expired = await_bt_operation(
            std::future::pending::<windows::core::Result<()>>(),
            || {},
            Duration::from_millis(10),
            None,
            winrt_error,
            || BtError::timeout("WinRT 测试超时"),
        )
        .unwrap_err();
        assert_eq!(expired.kind(), BtErrorKind::Timeout);

        let cancel_signal = AtomicBool::new(true);
        let canceled = await_bt_operation(
            std::future::pending::<windows::core::Result<()>>(),
            || {},
            Duration::from_secs(1),
            Some(&cancel_signal),
            winrt_error,
            || BtError::timeout("WinRT 测试超时"),
        )
        .unwrap_err();
        assert_eq!(canceled.kind(), BtErrorKind::Canceled);
    }

    #[test]
    fn pending_read_reuses_inflight_load_across_timeouts_without_canceling_or_dropping() {
        use std::sync::atomic::AtomicUsize;

        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let ready = Arc::new(AtomicBool::new(false));
        let poll_ready = ready.clone();
        let dropped = Arc::new(AtomicBool::new(false));
        let drop_flag = DropFlag(dropped.clone());
        let future: Pin<Box<dyn Future<Output = Result<u32, ()>> + Send>> = Box::pin(std::future::poll_fn(move |_| {
            let _keep_alive = drop_flag.0.load(Ordering::Relaxed);
            if poll_ready.load(Ordering::Acquire) {
                Poll::Ready(Ok(5))
            } else {
                Poll::Pending
            }
        }));
        let cancel_count = Arc::new(AtomicUsize::new(0));
        let cancel_counter = cancel_count.clone();
        let mut state: PendingRead<()> = PendingRead::default();
        state.start_load(
            Box::new(move || {
                cancel_counter.fetch_add(1, Ordering::SeqCst);
            }),
            future,
        );
        let first = state.await_pending(Instant::now() + Duration::from_millis(10), None);
        assert!(matches!(first, PendingPoll::TimedOut));
        assert!(state.has_pending(), "超时必须保留同一个在途 LoadAsync");
        assert!(!dropped.load(Ordering::SeqCst), "超时不得丢弃 LoadAsync Future");
        assert_eq!(cancel_count.load(Ordering::SeqCst), 0, "超时不得调用 Cancel");
        let second = state.await_pending(Instant::now() + Duration::from_millis(10), None);
        assert!(matches!(second, PendingPoll::TimedOut));
        assert!(state.has_pending());
        assert_eq!(cancel_count.load(Ordering::SeqCst), 0);
        ready.store(true, Ordering::Release);
        let third = state.await_pending(Instant::now() + Duration::from_secs(1), None);
        assert!(matches!(third, PendingPoll::Loaded(5)));
        assert!(!state.has_pending());
        assert!(dropped.load(Ordering::SeqCst), "完成后释放原 Future");
        assert_eq!(cancel_count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn pending_read_stages_loaded_bytes_across_arbitrary_buffer_sizes() {
        let mut state: PendingRead<()> = PendingRead::default();
        state.stage_loaded(vec![1, 2, 3, 4, 5, 6, 7]);
        let mut first = [0u8; 3];
        assert_eq!(state.copy_buffered(&mut first), 3);
        assert_eq!(first, [1, 2, 3]);
        let mut one = [0u8; 1];
        assert_eq!(state.copy_buffered(&mut one), 1);
        assert_eq!(one, [4]);
        let mut rest = [0u8; 8];
        assert_eq!(state.copy_buffered(&mut rest), 3);
        assert_eq!(&rest[..3], [5, 6, 7]);
        assert_eq!(state.copy_buffered(&mut rest), 0, "暂存耗尽后不得重复返回旧字节");
        let mut after = [0u8; 4];
        assert_eq!(state.copy_buffered(&mut after), 0);
    }

    #[test]
    fn pending_read_cancel_and_drain_is_bounded_and_cancels_once() {
        use std::sync::atomic::AtomicUsize;

        let cancel_count = Arc::new(AtomicUsize::new(0));
        let cancel_counter = cancel_count.clone();
        let mut state: PendingRead<()> = PendingRead::default();
        state.start_load(
            Box::new(move || {
                cancel_counter.fetch_add(1, Ordering::SeqCst);
            }),
            Box::pin(std::future::pending()),
        );
        let started = Instant::now();
        state.cancel_and_drain(Duration::from_millis(20));
        assert!(started.elapsed() < Duration::from_secs(1), "取消清理必须有界");
        assert_eq!(cancel_count.load(Ordering::SeqCst), 1);
        assert!(!state.has_pending());
        state.cancel_and_drain(Duration::from_millis(20));
        assert_eq!(cancel_count.load(Ordering::SeqCst), 1, "已清理的条目不得重复取消");
    }

    #[test]
    fn pending_read_cancel_flag_and_fatal_error_clear_inflight_state() {
        use std::sync::atomic::AtomicUsize;

        let cancel_count = Arc::new(AtomicUsize::new(0));
        let cancel_counter = cancel_count.clone();
        let mut state: PendingRead<()> = PendingRead::default();
        state.start_load(
            Box::new(move || {
                cancel_counter.fetch_add(1, Ordering::SeqCst);
            }),
            Box::pin(std::future::ready(Ok(9))),
        );
        let cancel_flag = AtomicBool::new(true);
        let canceled = state.await_pending(Instant::now() + Duration::from_secs(1), Some(&cancel_flag));
        assert!(matches!(canceled, PendingPoll::Canceled), "取消标志必须优先于就绪结果");
        assert!(state.has_pending(), "取消结果交由调用方执行有界取消清理");
        state.cancel_and_drain(Duration::from_millis(20));
        assert_eq!(cancel_count.load(Ordering::SeqCst), 1);
        assert!(!state.has_pending());

        let fatal_cancel_count = Arc::new(AtomicUsize::new(0));
        let fatal_cancel_counter = fatal_cancel_count.clone();
        let mut state: PendingRead<&'static str> = PendingRead::default();
        state.start_load(
            Box::new(move || {
                fatal_cancel_counter.fetch_add(1, Ordering::SeqCst);
            }),
            Box::pin(std::future::ready(Err::<u32, &'static str>("boom"))),
        );
        match state.await_pending(Instant::now() + Duration::from_secs(1), None) {
            PendingPoll::Winrt("boom") => {}
            _ => panic!("必须返回 WinRT 错误"),
        }
        assert!(!state.has_pending());
        assert_eq!(
            fatal_cancel_count.load(Ordering::SeqCst),
            1,
            "致命错误路径必须显式 Cancel 已结束的在途操作"
        );
    }
}
