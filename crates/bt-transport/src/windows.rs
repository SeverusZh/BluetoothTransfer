//! Windows 平台适配：WinRT 负责发现、配对、服务广播与 RFCOMM 连接。
//!
//! 本轮只能在 Linux 上做 msvc 目标检查，实际蓝牙行为需在 Windows 真机验收。

mod clipboard;
mod diagnostics;
mod identity;

use std::collections::HashSet;
use std::future::IntoFuture;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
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
        })
    }
}

impl Read for RfcommStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let loaded = self
            .reader
            .LoadAsync(buffer.len() as u32)
            .and_then(|operation| operation.join())
            .map_err(|error| std::io::Error::other(format!("WinRT 读取失败：{error}")))?;
        if loaded == 0 {
            return Ok(0);
        }
        let mut bytes = vec![0u8; loaded as usize];
        self.reader
            .ReadBytes(&mut bytes)
            .map_err(|error| std::io::Error::other(format!("WinRT 读取缓冲失败：{error}")))?;
        buffer[..bytes.len()].copy_from_slice(&bytes);
        Ok(bytes.len())
    }
}

impl Write for RfcommStream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.writer
            .WriteBytes(buffer)
            .map_err(|error| std::io::Error::other(format!("WinRT 写入失败：{error}")))?;
        self.writer
            .StoreAsync()
            .and_then(|operation| operation.join())
            .map_err(|error| std::io::Error::other(format!("WinRT 提交写入失败：{error}")))?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer
            .StoreAsync()
            .and_then(|operation| operation.join())
            .map(|_| ())
            .map_err(|error| std::io::Error::other(format!("WinRT 刷新失败：{error}")))
    }
}

impl TransportStream for RfcommStream {
    fn set_timeouts(&mut self, read: Option<Duration>, _write: Option<Duration>) -> TransportResult<()> {
        self.read_timeout = read;
        Ok(())
    }

    fn peer(&self) -> Option<DeviceId> {
        self.peer
    }

    fn close_stream(&mut self) -> TransportResult<()> {
        let _ = self.reader.Close();
        let _ = self.writer.Close();
        let _ = self.socket.Close();
        Ok(())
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

    fn lookup_device(&self, device: &DeviceId) -> windows::core::Result<BluetoothDevice> {
        let address = address_to_u64(device);
        BluetoothDevice::FromBluetoothAddressAsync(address)?.join()
    }

    fn device_for(&self, device: &DeviceId) -> Result<BluetoothDevice, BtError> {
        self.lookup_device(device).map_err(winrt_error)
    }

    fn service_id(uuid: &str) -> Result<RfcommServiceId, BtError> {
        let value = parse_uuid(uuid)?;
        RfcommServiceId::FromUuid(GUID::from_u128(value)).map_err(winrt_error)
    }

    fn rfcomm_services_raw(
        bluetooth: &BluetoothDevice,
        service_id: &RfcommServiceId,
        clipboard: bool,
    ) -> Result<RfcommDeviceServicesResult, SdpLookupError> {
        // 远端服务可能在配对后才启动；SDP 缓存会漏掉新服务，服务发现必须实时查询。
        let operation = bluetooth
            .GetRfcommServicesForIdWithCacheModeAsync(service_id, BluetoothCacheMode::Uncached)
            .map_err(|error| SdpLookupError::winrt("服务发现", "GetRfcommServicesForIdWithCacheModeAsync", error))?;
        let result = if clipboard {
            let cancel = operation.clone();
            let deadline = Instant::now() + SDP_TIMEOUT;
            match clipboard::await_winrt(
                operation.into_future(),
                || {
                    let _ = cancel.Cancel();
                },
                deadline,
            )
            .map_err(|_| SdpLookupError::Timeout)?
            {
                Some(Ok(result)) => result,
                Some(Err(error)) => {
                    return Err(SdpLookupError::winrt(
                        "服务发现",
                        "GetRfcommServicesForIdWithCacheModeAsync",
                        error,
                    ))
                }
                None => return Err(SdpLookupError::Timeout),
            }
        } else {
            operation
                .join()
                .map_err(|error| SdpLookupError::winrt("服务发现", "GetRfcommServicesForIdWithCacheModeAsync", error))?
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
        Self::rfcomm_services_raw(bluetooth, service_id, clipboard).map_err(|error| error.into_bt_error(clipboard))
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
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("bt-local-address".to_string())
            .spawn(move || {
                let address = BluetoothAdapter::GetDefaultAsync()
                    .ok()
                    .and_then(|operation| operation.join().ok())
                    .and_then(|adapter| adapter.BluetoothAddress().ok());
                let _ = sender.send(address);
            })
            .ok()?;
        let address = receiver.recv_timeout(Duration::from_secs(5)).ok().flatten()?;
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
        let outcome = custom.PairAsync(kinds).and_then(|operation| operation.join());
        let _ = custom.RemovePairingRequested(requested);
        let leftover = active_request.lock().ok().and_then(|mut slot| slot.take());
        if let Some(token) = leftover {
            notify_cancel(&cancel_for_event, token);
        }
        let result = outcome.map_err(winrt_error)?;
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
        information
            .Pairing()
            .map_err(winrt_error)?
            .UnpairAsync()
            .map_err(winrt_error)?
            .join()
            .map_err(winrt_error)?;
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
        let bluetooth = self
            .lookup_device(device)
            .map_err(|error| map_error("设备查询", "FromBluetoothAddressAsync", error))?;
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
        let Some(timeout) = timeout else {
            if let Err(error) = operation.join() {
                let _ = socket.Close();
                return Err(map_error("连接", "ConnectWithProtectionLevelAsync", error));
            }
            return Ok(socket);
        };
        let canceled = Arc::new(AtomicBool::new(false));
        let worker_canceled = canceled.clone();
        let worker_socket = socket.clone();
        let worker_operation = operation.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("bt-rfcomm-connect".to_string())
            .spawn(move || {
                let result = match worker_operation.join() {
                    Ok(()) if worker_canceled.load(Ordering::Acquire) => {
                        let _ = worker_socket.Close();
                        Err(BtError::canceled("WinRT RFCOMM 连接已取消"))
                    }
                    Ok(()) => Ok(()),
                    Err(error) => {
                        let _ = worker_socket.Close();
                        Err(map_connect_error(
                            clipboard,
                            "连接",
                            "ConnectWithProtectionLevelAsync",
                            error,
                        ))
                    }
                };
                let _ = sender.send(result);
            });
        if let Err(error) = spawned {
            canceled.store(true, Ordering::Release);
            let _ = operation.Cancel();
            let _ = socket.Close();
            return Err(if clipboard {
                connect_thread_error(&error)
            } else {
                BtError::from(error)
            });
        }
        match receiver.recv_timeout(timeout) {
            Ok(Ok(())) => Ok(socket),
            Ok(Err(error)) => {
                let _ = socket.Close();
                Err(error)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                canceled.store(true, Ordering::Release);
                let _ = operation.Cancel();
                let _ = socket.Close();
                Err(if clipboard {
                    BtError::timeout("WinRT 连接失败：连接超时（ConnectWithProtectionLevelAsync）")
                } else {
                    BtError::timeout("WinRT RFCOMM 连接超时")
                })
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                canceled.store(true, Ordering::Release);
                let _ = operation.Cancel();
                let _ = socket.Close();
                Err(if clipboard {
                    BtError::internal("WinRT 连接失败：连接线程异常结束（ConnectWithProtectionLevelAsync）")
                } else {
                    BtError::timeout("WinRT RFCOMM 连接超时")
                })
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
        let provider = RfcommServiceProvider::CreateAsync(&service_id)
            .map_err(winrt_error)?
            .join()
            .map_err(winrt_error)?;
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
        if clipboard {
            listener
                .BindServiceNameWithProtectionLevelAsync(
                    &service_name,
                    SocketProtectionLevel::BluetoothEncryptionWithAuthentication,
                )
                .map_err(winrt_error)?
                .join()
                .map_err(winrt_error)?;
        } else {
            listener
                .BindServiceNameAsync(&service_name)
                .map_err(winrt_error)?
                .join()
                .map_err(winrt_error)?;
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
            Self::Timeout if clipboard => BtError::new(BtErrorKind::Io, "WinRT 连接失败：服务发现（超时）"),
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
    clipboard_accept_error(AcceptStage::Pairing, Some("超时".to_string()))
}

fn await_pairing_operation<T, F, C>(future: F, cancel: C, deadline: Instant) -> Result<T, BtError>
where
    F: std::future::Future<Output = windows::core::Result<T>>,
    C: FnOnce(),
{
    match clipboard::await_winrt(future, cancel, deadline).map_err(|_| pairing_timeout_error())? {
        Some(Ok(value)) => Ok(value),
        Some(Err(error)) => Err(pairing_error(error)),
        None => Err(pairing_timeout_error()),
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
}
