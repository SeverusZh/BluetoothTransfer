//! Linux 平台适配：BlueZ D-Bus 负责发现与配对，AF_BLUETOOTH RFCOMM 负责连接与服务广播。
//!
//! 运行期依赖系统的 BlueZ 与系统 D-Bus；本机无蓝牙硬件时只在编译层验证。

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bt_core::{BtError, BtErrorKind, Channel, DeviceId, ProtectionLevel};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Str};

use crate::{
    AcceptHandler, DiscoveredDevice, Discovery, PairAnswer, PairPrompt, PairPromptKind, PairRequestToken, Pairing,
    PromptCancelHandler, PromptHandler, RfcommConnector, RfcommService, ServiceOptions, TransportResult,
    TransportStream,
};

mod sdp;

const BTPROTO_RFCOMM: i32 = 3;
const BTPROTO_L2CAP: i32 = 0;
const SOL_BLUETOOTH: i32 = 274;
const BT_SECURITY: i32 = 4;
const BT_SECURITY_LOW: u8 = 1;
const BT_SECURITY_MEDIUM: u8 = 2;
const BT_SECURITY_HIGH: u8 = 3;

#[repr(C)]
struct BtSecurity {
    level: u8,
    key_size: u8,
}
const RFCOMM_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const CLIPBOARD_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const SDP_TIMEOUT: Duration = Duration::from_secs(5);
const CLIPBOARD_PAIR_QUERY_TIMEOUT: Duration = Duration::from_millis(1500);
const MAX_SDP_RESPONSE: usize = 5 + u16::MAX as usize;
const AGENT_PATH: &str = "/org/bluetoothtransfer/agent";

type ManagedObjects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;
const PROFILE_PATH: &str = "/org/bluetoothtransfer/profile";
const CLIPBOARD_PROFILE_PATH: &str = "/org/bluetoothtransfer/clipboard/profile";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransportRole {
    Standard,
    Clipboard,
}

impl TransportRole {
    fn profile_path(self) -> &'static str {
        match self {
            Self::Standard => PROFILE_PATH,
            Self::Clipboard => CLIPBOARD_PROFILE_PATH,
        }
    }

    fn is_clipboard(self) -> bool {
        matches!(self, Self::Clipboard)
    }
}

#[repr(C)]
struct SockaddrRc {
    rc_family: u16,
    rc_bdaddr: [u8; 6],
    rc_channel: u8,
}

#[repr(C)]
struct SockaddrL2 {
    l2_family: u16,
    l2_psm: u16,
    l2_bdaddr: [u8; 6],
    l2_cid: u16,
    l2_bdaddr_type: u8,
}

fn bdaddr(device: &DeviceId) -> [u8; 6] {
    let mut bytes = *device.as_bytes();
    bytes.reverse();
    bytes
}

fn timeval(duration: Option<Duration>) -> libc::timeval {
    match duration {
        Some(duration) => libc::timeval {
            tv_sec: duration.as_secs() as libc::time_t,
            tv_usec: duration.subsec_micros() as libc::suseconds_t,
        },
        None => libc::timeval { tv_sec: 0, tv_usec: 0 },
    }
}

fn set_fd_timeouts(fd: std::os::fd::RawFd, read: Option<Duration>, write: Option<Duration>) -> std::io::Result<()> {
    for (option, duration) in [(libc::SO_RCVTIMEO, read), (libc::SO_SNDTIMEO, write)] {
        let value = timeval(duration);
        // 安全性：fd 来自有效的 socket，timeval 指针与长度都指向本栈变量。
        let result = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                option,
                &value as *const libc::timeval as *const libc::c_void,
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            )
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

struct FdStream {
    file: Arc<File>,
    peer: Option<DeviceId>,
}

impl FdStream {
    fn from_fd(fd: OwnedFd, peer: Option<DeviceId>) -> Self {
        Self {
            file: Arc::new(File::from(fd)),
            peer,
        }
    }
}

impl Read for FdStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        (&*self.file).read(buffer)
    }
}

impl Write for FdStream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        (&*self.file).write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        (&*self.file).flush()
    }
}

impl TransportStream for FdStream {
    fn set_timeouts(&mut self, read: Option<Duration>, write: Option<Duration>) -> TransportResult<()> {
        set_fd_timeouts(self.file.as_raw_fd(), read, write)?;
        Ok(())
    }

    fn peer(&self) -> Option<DeviceId> {
        self.peer
    }

    fn close_stream(&mut self) -> TransportResult<()> {
        // 安全性：文件描述符在本结构体内存活，shutdown 只发送关闭信号。
        unsafe {
            libc::shutdown(self.file.as_raw_fd(), libc::SHUT_RDWR);
        }
        Ok(())
    }

    fn interrupt_handle(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let file = self.file.clone();
        Some(Arc::new(move || {
            // 安全性：Arc 保持 fd 存活到 shutdown 调用期间，仅发送关闭信号。
            unsafe {
                libc::shutdown(file.as_raw_fd(), libc::SHUT_RDWR);
            }
        }))
    }
}

struct ActiveRequest {
    token: PairRequestToken,
    cancel: async_channel::Sender<()>,
    device: DeviceId,
}

struct ArmedPairing {
    generation: u64,
    device: DeviceId,
    early_cancel: bool,
}

#[derive(Default)]
struct ActiveRequests {
    active: Vec<ActiveRequest>,
    armed: Option<ArmedPairing>,
    next_generation: u64,
}

impl ActiveRequests {
    fn arm(&mut self, device: DeviceId) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let generation = self.next_generation;
        self.armed = Some(ArmedPairing {
            generation,
            device,
            early_cancel: false,
        });
        generation
    }

    fn disarm(&mut self, generation: u64) {
        if self.armed.as_ref().is_some_and(|armed| armed.generation == generation) {
            self.armed = None;
        }
    }
}

struct Agent {
    prompt_handler: Arc<Mutex<Option<PromptHandler>>>,
    cancel_handler: Arc<Mutex<Option<PromptCancelHandler>>>,
    active_pair_target: Arc<Mutex<Option<DeviceId>>>,
    active_requests: Arc<Mutex<ActiveRequests>>,
}

impl Agent {
    fn register_request(&self, device: DeviceId) -> (PairRequestToken, async_channel::Receiver<()>) {
        let token = PairRequestToken::new();
        let (cancel_tx, cancel_rx) = async_channel::bounded(1);
        if let Ok(mut slot) = self.active_requests.lock() {
            let is_armed_target = slot.armed.as_ref().is_some_and(|armed| armed.device == device);
            let early_cancel = if is_armed_target {
                slot.armed.take().is_some_and(|armed| armed.early_cancel)
            } else {
                false
            };
            if early_cancel {
                token.cancel();
                let _ = cancel_tx.try_send(());
            } else {
                slot.active.push(ActiveRequest {
                    token: token.clone(),
                    cancel: cancel_tx,
                    device,
                });
            }
        }
        (token, cancel_rx)
    }

    fn remove_request(&self, id: u64) {
        if let Ok(mut slot) = self.active_requests.lock() {
            slot.active.retain(|request| request.token.id() != id);
        }
    }

    fn spawn_prompt(
        &self,
        handler: PromptHandler,
        prompt: PairPrompt,
        result_tx: async_channel::Sender<PairAnswer>,
    ) -> bool {
        if prompt.request.is_canceled() {
            return false;
        }
        std::thread::Builder::new()
            .name("bt-agent-prompt".into())
            .spawn(move || {
                let answer = handler(prompt);
                let _ = result_tx.send_blocking(answer);
            })
            .is_ok()
    }

    async fn ask_async(&self, device: &str, kind: PairPromptKind) -> PairAnswer {
        let device = device_id_from_path(device);
        // BlueZ Agent 回调不携带主动/被动来源字段，同设备并发时只能按目标推断并靠单槽位串行拒绝冲突。
        let active_pairing = self
            .active_pair_target
            .lock()
            .ok()
            .and_then(|target| *target)
            .is_some_and(|target| target == device);
        let Some(handler) = self.prompt_handler.lock().ok().and_then(|handler| handler.clone()) else {
            return PairAnswer::Reject;
        };
        let (result_tx, result_rx) = async_channel::bounded(1);
        let (token, cancel_rx) = self.register_request(device);
        let prompt = PairPrompt {
            device,
            kind,
            active_pairing,
            request: token.clone(),
        };
        if !self.spawn_prompt(handler, prompt, result_tx) {
            self.remove_request(token.id());
            return PairAnswer::Reject;
        }
        let answer = await_pair_answer(&token, &cancel_rx, &result_rx).await;
        self.remove_request(token.id());
        answer
    }

    fn cancel_pending(&self) {
        let active = self
            .active_requests
            .lock()
            .ok()
            .map(|mut slot| {
                if slot.active.is_empty() {
                    if let Some(armed) = slot.armed.as_mut() {
                        armed.early_cancel = true;
                    }
                    Vec::new()
                } else {
                    let active = std::mem::take(&mut slot.active);
                    if let Some(armed) = slot.armed.as_mut() {
                        if active.iter().any(|request| request.device == armed.device) {
                            armed.early_cancel = false;
                        }
                    }
                    active
                }
            })
            .unwrap_or_default();
        let handler = self.cancel_handler.lock().ok().and_then(|slot| slot.clone());
        for request in active {
            request.token.cancel();
            let _ = request.cancel.try_send(());
            if let Some(handler) = handler.as_ref() {
                handler(request.token);
            }
        }
    }
}

async fn await_pair_answer(
    token: &PairRequestToken,
    cancel_rx: &async_channel::Receiver<()>,
    result_rx: &async_channel::Receiver<PairAnswer>,
) -> PairAnswer {
    if token.is_canceled() || cancel_rx.try_recv().is_ok() {
        return PairAnswer::Reject;
    }
    let received = futures_lite::future::race(
        async {
            let answer = result_rx.recv().await.unwrap_or(PairAnswer::Reject);
            if token.is_canceled() || cancel_rx.try_recv().is_ok() {
                None
            } else {
                Some(answer)
            }
        },
        async {
            let _ = cancel_rx.recv().await;
            None
        },
    )
    .await;
    match received {
        Some(answer) => {
            if token.is_canceled() || cancel_rx.try_recv().is_ok() {
                PairAnswer::Reject
            } else {
                answer
            }
        }
        None => PairAnswer::Reject,
    }
}

#[zbus::interface(name = "org.bluez.Agent1")]
impl Agent {
    fn release(&self) {}

    async fn request_confirmation(&self, device: OwnedObjectPath, passkey: u32) -> zbus::fdo::Result<()> {
        if matches!(
            self.ask_async(device.as_str(), PairPromptKind::Passkey(passkey)).await,
            PairAnswer::Accept
        ) {
            Ok(())
        } else {
            Err(zbus::fdo::Error::AuthFailed("用户拒绝配对".to_string()))
        }
    }

    async fn request_authorization(&self, device: OwnedObjectPath) -> zbus::fdo::Result<()> {
        if matches!(
            self.ask_async(device.as_str(), PairPromptKind::Confirm).await,
            PairAnswer::Accept
        ) {
            Ok(())
        } else {
            Err(zbus::fdo::Error::AuthFailed("用户拒绝授权".to_string()))
        }
    }

    async fn authorize_service(&self, device: OwnedObjectPath, _uuid: String) -> zbus::fdo::Result<()> {
        if matches!(
            self.ask_async(device.as_str(), PairPromptKind::Confirm).await,
            PairAnswer::Accept
        ) {
            Ok(())
        } else {
            Err(zbus::fdo::Error::AuthFailed("用户拒绝服务授权".to_string()))
        }
    }

    async fn request_pin_code(&self, device: OwnedObjectPath) -> zbus::fdo::Result<String> {
        match self.ask_async(device.as_str(), PairPromptKind::Pin).await {
            PairAnswer::Pin(pin) if !pin.is_empty() => Ok(pin),
            _ => Err(zbus::fdo::Error::AuthFailed("用户拒绝或未提供 PIN".to_string())),
        }
    }

    async fn display_passkey(&self, device: OwnedObjectPath, passkey: u32, _entered: u16) {
        let _ = self.ask_async(device.as_str(), PairPromptKind::Passkey(passkey)).await;
    }

    fn cancel(&self) {
        self.cancel_pending();
    }
}

type ProfileDiagnostics = Arc<dyn Fn(BtError) + Send + Sync>;

struct ProfileIface {
    handler: Arc<Mutex<Option<AcceptHandler>>>,
    role: TransportRole,
    adapter: String,
    connection: Option<Connection>,
    diagnostics: Option<ProfileDiagnostics>,
}

fn profile_reject_error(stage: &'static str, reason: i64, code: i64) -> BtError {
    let guidance = if reason == 3 {
        "；旧配对可能未启用认证加密，请在系统蓝牙设置中核对配对码并重新配对"
    } else {
        ""
    };
    BtError::permission(format!(
        "监听：profile 拒绝（阶段={stage}，原因码={reason}，数值码={code}）{guidance}"
    ))
}

impl ProfileIface {
    fn report_reject(&self, stage: &'static str, reason: i64, code: i64) {
        if self.role.is_clipboard() {
            if let Some(diagnostics) = self.diagnostics.as_ref() {
                diagnostics(profile_reject_error(stage, reason, code));
            }
        }
    }
}

#[zbus::interface(name = "org.bluez.Profile1")]
impl ProfileIface {
    fn new_connection(
        &self,
        device: OwnedObjectPath,
        fd: zbus::zvariant::OwnedFd,
        _properties: HashMap<String, OwnedValue>,
    ) {
        let fd: OwnedFd = fd.into();
        let handler = self.handler.lock().ok().and_then(|handler| handler.clone());
        if !self.role.is_clipboard() {
            let stream = Box::new(FdStream::from_fd(fd, Some(device_id_from_path(device.as_str()))));
            if let Some(handler) = handler {
                std::thread::spawn(move || handler(stream));
            }
            return;
        }
        if !path_belongs_to_adapter(device.as_str(), &self.adapter) {
            self.report_reject("profile_path", 1, 0);
            return;
        }
        let Some(peer) = device_id_from_path_checked(device.as_str()) else {
            self.report_reject("profile_address", 2, 0);
            return;
        };
        if !socket_security_ok(fd.as_raw_fd()) {
            let level = socket_security_level(fd.as_raw_fd()).unwrap_or(0);
            self.report_reject("profile_security", 3, i64::from(level));
            return;
        }
        if let Err(error) = make_fd_blocking(fd.as_raw_fd()) {
            let code = error.raw_os_error().map(i64::from).unwrap_or(0);
            self.report_reject("profile_blocking", 4, code);
            return;
        }
        let Some(handler) = handler else {
            self.report_reject("profile_handler", 5, 0);
            return;
        };
        let Some(connection) = self.connection.clone() else {
            self.report_reject("profile_pairing", 8, 0);
            return;
        };
        let stream = Box::new(FdStream::from_fd(fd, Some(peer)));
        let device_path = device.as_str().to_string();
        let diagnostics = self.diagnostics.clone();
        let timeout =
            clipboard_dbus_timeout(self.role, ClipboardDbusCall::InboundQuery).expect("剪贴板入站配对查询必须有界");
        let deadline = clipboard_query_deadline(timeout);
        std::thread::spawn(move || {
            let result: Result<bool, i64> = device_paired_path_until(&connection, &device_path, deadline)
                .map_err(|error| if error.kind() == BtErrorKind::Timeout { 110 } else { 1 });
            match result {
                Ok(true) => handler(stream),
                Ok(false) => {
                    if let Some(diagnostics) = diagnostics.as_ref() {
                        diagnostics(profile_reject_error("profile_pairing", 6, 0));
                    }
                }
                Err(code) => {
                    if let Some(diagnostics) = diagnostics.as_ref() {
                        diagnostics(profile_reject_error("profile_pairing", 7, code));
                    }
                }
            }
        });
    }

    fn request_disconnection(&self, _device: OwnedObjectPath) {}

    fn release(&self) {
        if let Ok(mut handler) = self.handler.lock() {
            *handler = None;
        }
    }
}

pub struct BlueZTransport {
    connection: Connection,
    adapter: String,
    role: TransportRole,
    scanning: Arc<AtomicBool>,
    scan_generation: Arc<AtomicU64>,
    prompt_handler: Arc<Mutex<Option<PromptHandler>>>,
    prompt_cancel_handler: Arc<Mutex<Option<PromptCancelHandler>>>,
    active_pair_target: Arc<Mutex<Option<DeviceId>>>,
    active_requests: Arc<Mutex<ActiveRequests>>,
    profile_handler: Mutex<Option<Arc<Mutex<Option<AcceptHandler>>>>>,
    profile_uuid: Mutex<Option<String>>,
    profile_diagnostics: Mutex<Option<ProfileDiagnostics>>,
}

impl std::fmt::Debug for BlueZTransport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BlueZTransport")
            .field("adapter", &self.adapter)
            .finish_non_exhaustive()
    }
}

impl BlueZTransport {
    pub fn connect() -> Result<Self, BtError> {
        Self::open(TransportRole::Standard)
    }

    pub(crate) fn connect_clipboard() -> Result<Self, BtError> {
        Self::open(TransportRole::Clipboard)
    }

    fn open(role: TransportRole) -> Result<Self, BtError> {
        let connection = open_system_connection(role)?;
        let adapter = if let Some(deadline) = clipboard_dbus_deadline(role, ClipboardDbusCall::FindAdapter) {
            find_adapter_until(&connection, deadline)?
        } else {
            find_adapter(&connection)?
        };
        let prompt_handler: Arc<Mutex<Option<PromptHandler>>> = Arc::new(Mutex::new(None));
        let prompt_cancel_handler: Arc<Mutex<Option<PromptCancelHandler>>> = Arc::new(Mutex::new(None));
        let active_pair_target: Arc<Mutex<Option<DeviceId>>> = Arc::new(Mutex::new(None));
        let active_requests: Arc<Mutex<ActiveRequests>> = Arc::new(Mutex::new(ActiveRequests::default()));
        if registers_pairing_agent(role) {
            let _ = connection.object_server().at(
                AGENT_PATH,
                Agent {
                    prompt_handler: prompt_handler.clone(),
                    cancel_handler: prompt_cancel_handler.clone(),
                    active_pair_target: active_pair_target.clone(),
                    active_requests: active_requests.clone(),
                },
            );
            let manager =
                Proxy::new(&connection, "org.bluez", "/org/bluez", "org.bluez.AgentManager1").map_err(dbus_error)?;
            let agent_path = ObjectPath::try_from(AGENT_PATH)
                .map_err(|error| BtError::internal(format!("非法对象路径：{error}")))?;
            let _: Result<(), zbus::Error> = manager.call("RegisterAgent", &(agent_path, "DisplayYesNo"));
            let default_path = ObjectPath::try_from(AGENT_PATH)
                .map_err(|error| BtError::internal(format!("非法对象路径：{error}")))?;
            let _: Result<(), zbus::Error> = manager.call("RequestDefaultAgent", &(default_path,));
        }
        Ok(Self {
            connection,
            adapter,
            role,
            scanning: Arc::new(AtomicBool::new(false)),
            scan_generation: Arc::new(AtomicU64::new(1)),
            prompt_handler,
            prompt_cancel_handler,
            active_pair_target,
            active_requests,
            profile_handler: Mutex::new(None),
            profile_uuid: Mutex::new(None),
            profile_diagnostics: Mutex::new(None),
        })
    }

    fn managed_objects(&self) -> Result<ManagedObjects, BtError> {
        if let Some(deadline) = clipboard_dbus_deadline(self.role, ClipboardDbusCall::ManagedObjects) {
            return self.managed_objects_until(deadline);
        }
        let proxy =
            Proxy::new(&self.connection, "org.bluez", "/", "org.freedesktop.DBus.ObjectManager").map_err(dbus_error)?;
        let objects = proxy
            .call::<_, _, ManagedObjects>("GetManagedObjects", &())
            .map_err(dbus_error)?;
        Ok(objects)
    }

    fn managed_objects_until(&self, deadline: Instant) -> Result<ManagedObjects, BtError> {
        let connection = self.connection.inner().clone();
        bounded_query_until(
            async move {
                let proxy = zbus::Proxy::new(&connection, "org.bluez", "/", "org.freedesktop.DBus.ObjectManager")
                    .await
                    .map_err(dbus_error)?;
                proxy
                    .call::<_, _, ManagedObjects>("GetManagedObjects", &())
                    .await
                    .map_err(dbus_error)
            },
            deadline,
        )
    }

    fn device_path(&self, device: &DeviceId) -> Result<String, BtError> {
        let objects = self.managed_objects()?;
        device_path_from_objects(&objects, &self.adapter, device)
            .ok_or_else(|| BtError::not_found(format!("BlueZ 中未找到设备 {}，请先扫描或配对", device)))
    }

    fn adapter_address(&self) -> Option<DeviceId> {
        self.adapter_address_result().ok().flatten()
    }

    fn adapter_address_result(&self) -> Result<Option<DeviceId>, BtError> {
        if let Some(deadline) = clipboard_dbus_deadline(self.role, ClipboardDbusCall::AdapterAddress) {
            let connection = self.connection.inner().clone();
            let adapter = self.adapter.clone();
            let address = bounded_query_until(
                async move {
                    let proxy = zbus::Proxy::new(&connection, "org.bluez", adapter.as_str(), "org.bluez.Adapter1")
                        .await
                        .map_err(dbus_error)?;
                    proxy.get_property::<String>("Address").await.map_err(dbus_error)
                },
                deadline,
            );
            match address {
                Ok(address) => return Ok(DeviceId::parse(&address).ok()),
                Err(error) if error.kind() == BtErrorKind::Timeout => return Err(error),
                Err(_) => {}
            }
            let objects = self.managed_objects_until(deadline)?;
            for (path, interfaces) in objects {
                if path.as_str() != self.adapter.as_str() {
                    continue;
                }
                let Some(properties) = interfaces.get("org.bluez.Adapter1") else {
                    continue;
                };
                let Some(address) = owned_string(properties, "Address") else {
                    continue;
                };
                return Ok(DeviceId::parse(&address).ok());
            }
            return Ok(None);
        }
        if let Ok(proxy) = self.adapter_proxy() {
            if let Ok(address) = proxy.get_property::<String>("Address") {
                if let Ok(id) = DeviceId::parse(&address) {
                    return Ok(Some(id));
                }
            }
        }
        let objects = match self.managed_objects() {
            Ok(objects) => objects,
            Err(_) => return Ok(None),
        };
        for (path, interfaces) in objects {
            if path.as_str() != self.adapter.as_str() {
                continue;
            }
            let Some(properties) = interfaces.get("org.bluez.Adapter1") else {
                continue;
            };
            let Some(address) = owned_string(properties, "Address") else {
                continue;
            };
            return Ok(DeviceId::parse(&address).ok());
        }
        Ok(None)
    }

    fn require_adapter_address(&self) -> TransportResult<DeviceId> {
        self.adapter_address_result()?
            .ok_or_else(|| BtError::unsupported("BlueZ 适配器缺少本地地址"))
    }

    fn adapter_proxy(&self) -> Result<Proxy<'_>, BtError> {
        Proxy::new(
            &self.connection,
            "org.bluez",
            self.adapter.as_str(),
            "org.bluez.Adapter1",
        )
        .map_err(dbus_error)
    }

    fn stop_discovery(&self) {
        if let Ok(proxy) = self.adapter_proxy() {
            let _: Result<(), zbus::Error> = proxy.call("StopDiscovery", &());
        }
        self.scanning.store(false, Ordering::SeqCst);
    }
}

impl Discovery for BlueZTransport {
    fn start_scan(&self, duration: Option<Duration>) -> TransportResult<()> {
        let proxy = self.adapter_proxy()?;
        proxy.call::<_, _, ()>("StartDiscovery", &()).map_err(dbus_error)?;
        self.scanning.store(true, Ordering::SeqCst);
        if let Some(duration) = duration {
            let generation = self.scan_generation.fetch_add(1, Ordering::SeqCst) + 1;
            let connection = self.connection.clone();
            let adapter = self.adapter.clone();
            let scanning = self.scanning.clone();
            let expected = self.scan_generation.clone();
            std::thread::spawn(move || {
                std::thread::sleep(duration);
                if expected.load(Ordering::SeqCst) == generation && scanning.load(Ordering::SeqCst) {
                    if let Ok(proxy) = Proxy::new(&connection, "org.bluez", adapter.as_str(), "org.bluez.Adapter1") {
                        let _: Result<(), zbus::Error> = proxy.call("StopDiscovery", &());
                    }
                    scanning.store(false, Ordering::SeqCst);
                }
            });
        }
        Ok(())
    }

    fn cancel_scan(&self) -> TransportResult<()> {
        self.scan_generation.fetch_add(1, Ordering::SeqCst);
        self.stop_discovery();
        Ok(())
    }

    fn devices(&self) -> Vec<DiscoveredDevice> {
        let Ok(objects) = self.managed_objects() else {
            return Vec::new();
        };
        let mut devices = Vec::new();
        for (path, interfaces) in objects {
            if !path_belongs_to_adapter(path.as_str(), &self.adapter) {
                continue;
            }
            let Some(properties) = interfaces.get("org.bluez.Device1") else {
                continue;
            };
            let Some(address) = owned_string(properties, "Address") else {
                continue;
            };
            let Ok(id) = DeviceId::parse(&address) else {
                continue;
            };
            let name = owned_string(properties, "Alias")
                .or_else(|| owned_string(properties, "Name"))
                .unwrap_or_else(|| address.clone());
            devices.push(DiscoveredDevice {
                id,
                name,
                rssi: owned_i16(properties, "RSSI"),
                paired: owned_bool(properties, "Paired").unwrap_or(false),
                connected: owned_bool(properties, "Connected").unwrap_or(false),
                channels: vec![Channel::Opp],
            });
        }
        devices.sort_by(|left, right| left.name.cmp(&right.name));
        devices
    }

    fn local_address(&self) -> Option<DeviceId> {
        self.adapter_address()
    }

    fn query_paired(&self, device: &DeviceId) -> TransportResult<bool> {
        if self.role.is_clipboard() {
            let deadline =
                clipboard_dbus_deadline(self.role, ClipboardDbusCall::PairQuery).expect("剪贴板配对查询必须有界");
            let objects = self.managed_objects_until(deadline)?;
            let Some(path) = device_path_from_objects(&objects, &self.adapter, device) else {
                return Ok(false);
            };
            return device_paired_path_until(&self.connection, &path, deadline);
        }
        let objects = self.managed_objects()?;
        let Some(path) = device_path_from_objects(&objects, &self.adapter, device) else {
            return Ok(false);
        };
        device_paired_path(&self.connection, &path)
    }
}

impl Pairing for BlueZTransport {
    fn pair(&self, device: &DeviceId) -> TransportResult<()> {
        let path = self.device_path(device)?;
        let proxy =
            Proxy::new(&self.connection, "org.bluez", path.as_str(), "org.bluez.Device1").map_err(dbus_error)?;
        let _guard = ActivePairGuard::set(self.active_pair_target.clone(), self.active_requests.clone(), *device);
        proxy.call::<_, _, ()>("Pair", &()).map_err(dbus_error)?;
        let _: Result<(), zbus::fdo::Error> = proxy.set_property("Trusted", true);
        Ok(())
    }

    fn answer(&self, _accept: bool) -> TransportResult<()> {
        Ok(())
    }

    fn unpair(&self, device: &DeviceId) -> TransportResult<()> {
        let path = self.device_path(device)?;
        let proxy = self.adapter_proxy()?;
        let object =
            ObjectPath::try_from(path.as_str()).map_err(|error| BtError::internal(format!("非法对象路径：{error}")))?;
        proxy.call::<_, _, ()>("RemoveDevice", &(object,)).map_err(dbus_error)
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

impl RfcommConnector for BlueZTransport {
    fn connect_channel(&self, device: &DeviceId, channel: u8) -> TransportResult<Box<dyn TransportStream>> {
        let (protection, local_adapter, timeout) = if self.role.is_clipboard() {
            ensure_clipboard_paired(self, device)?;
            (
                ProtectionLevel::Encrypt,
                Some(self.require_adapter_address()?),
                Some(CLIPBOARD_CONNECT_TIMEOUT),
            )
        } else {
            (ProtectionLevel::Auto, None, None)
        };
        let stream = rfcomm_connect_with(self.role, local_adapter, device, channel, protection, timeout)?;
        Ok(Box::new(stream))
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
        let (protection, local_adapter) = if self.role.is_clipboard() {
            ensure_clipboard_paired(self, device)?;
            let protection = clipboard_protection(options.protection)
                .ok_or_else(|| BtError::permission("剪贴板通道要求蓝牙认证加密"))?;
            let local_adapter = self.require_adapter_address()?;
            (protection, Some(local_adapter))
        } else {
            (options.protection, None)
        };
        let channel = query_rfcomm_channel(device, uuid, local_adapter, self.role.is_clipboard())?
            .ok_or_else(|| BtError::not_found(format!("设备 {device} 未声明服务 {uuid}")))?;
        let stream = rfcomm_connect_with(self.role, local_adapter, device, channel, protection, options.timeout)?;
        Ok(Box::new(stream))
    }

    fn find_service(&self, device: &DeviceId, uuid: &str) -> TransportResult<Option<u8>> {
        let local_adapter = if self.role.is_clipboard() {
            Some(self.require_adapter_address()?)
        } else {
            None
        };
        query_rfcomm_channel(device, uuid, local_adapter, self.role.is_clipboard())
    }
}

impl BlueZTransport {
    fn start_profile(
        &self,
        uuid: &str,
        handler: AcceptHandler,
        diagnostics: Option<ProfileDiagnostics>,
    ) -> TransportResult<u8> {
        let handler_slot = Arc::new(Mutex::new(Some(handler)));
        let profile_path = self.role.profile_path();
        let iface = ProfileIface {
            handler: handler_slot.clone(),
            role: self.role,
            adapter: self.adapter.clone(),
            connection: Some(self.connection.clone()),
            diagnostics: diagnostics.clone(),
        };
        self.connection
            .object_server()
            .at(profile_path, iface)
            .map_err(dbus_error)?;
        let options = profile_options(self.role);
        let registration = if let Some(timeout) = clipboard_dbus_timeout(self.role, ClipboardDbusCall::ProfileRegister)
        {
            let connection = self.connection.inner().clone();
            let path = profile_path.to_string();
            let uuid = uuid.to_string();
            clipboard_bounded_query(
                async move {
                    let manager = zbus::Proxy::new(&connection, "org.bluez", "/org/bluez", "org.bluez.ProfileManager1")
                        .await
                        .map_err(dbus_error)?;
                    let profile_path = ObjectPath::try_from(path.as_str())
                        .map_err(|error| BtError::internal(format!("非法对象路径：{error}")))?;
                    manager
                        .call::<_, _, ()>("RegisterProfile", &(profile_path, uuid.as_str(), options))
                        .await
                        .map_err(dbus_error)
                },
                timeout,
            )
        } else {
            (|| -> TransportResult<()> {
                let manager = Proxy::new(&self.connection, "org.bluez", "/org/bluez", "org.bluez.ProfileManager1")
                    .map_err(dbus_error)?;
                let profile_path = ObjectPath::try_from(profile_path)
                    .map_err(|error| BtError::internal(format!("非法对象路径：{error}")))?;
                manager
                    .call::<_, _, ()>("RegisterProfile", &(profile_path, uuid, options))
                    .map_err(dbus_error)?;
                Ok(())
            })()
        };
        if let Err(error) = registration {
            let _ = self.connection.object_server().remove::<ProfileIface, _>(profile_path);
            if let Ok(mut inner) = handler_slot.lock() {
                *inner = None;
            }
            return Err(error);
        }
        if let Ok(mut slot) = self.profile_uuid.lock() {
            *slot = Some(uuid.to_string());
        }
        if let Ok(mut slot) = self.profile_handler.lock() {
            *slot = Some(handler_slot);
        }
        if let Ok(mut slot) = self.profile_diagnostics.lock() {
            *slot = diagnostics;
        }
        Ok(0)
    }
}

impl RfcommService for BlueZTransport {
    fn start(&self, uuid: &str, handler: AcceptHandler) -> TransportResult<u8> {
        self.start_profile(uuid, handler, None)
    }

    fn start_with_diagnostics(
        &self,
        uuid: &str,
        handler: AcceptHandler,
        on_error: Arc<dyn Fn(BtError) + Send + Sync>,
    ) -> TransportResult<u8> {
        self.start_profile(uuid, handler, Some(on_error))
    }

    fn stop(&self) -> TransportResult<()> {
        let profile_path = self.role.profile_path();
        let uuid = self.profile_uuid.lock().ok().and_then(|mut slot| slot.take());
        if let Some(uuid) = uuid {
            if let Some(timeout) = profile_unregister_timeout(self.role) {
                let connection = self.connection.inner().clone();
                let path = profile_path.to_string();
                let _ = clipboard_bounded_query(
                    async move {
                        let manager =
                            zbus::Proxy::new(&connection, "org.bluez", "/org/bluez", "org.bluez.ProfileManager1")
                                .await
                                .map_err(dbus_error)?;
                        let profile_path = ObjectPath::try_from(path.as_str())
                            .map_err(|error| BtError::internal(format!("非法对象路径：{error}")))?;
                        manager
                            .call::<_, _, ()>("UnregisterProfile", &(profile_path,))
                            .await
                            .map_err(dbus_error)
                    },
                    timeout,
                );
            } else if let Ok(manager) =
                Proxy::new(&self.connection, "org.bluez", "/org/bluez", "org.bluez.ProfileManager1")
            {
                if let Ok(profile_path) = ObjectPath::try_from(profile_path) {
                    let _: Result<(), zbus::Error> = manager.call("UnregisterProfile", &(profile_path,));
                }
            }
            let _ = uuid;
        }
        if let Ok(mut slot) = self.profile_handler.lock() {
            if let Some(handler) = slot.take() {
                if let Ok(mut inner) = handler.lock() {
                    *inner = None;
                }
            }
        }
        if let Ok(mut slot) = self.profile_diagnostics.lock() {
            *slot = None;
        }
        let _ = self.connection.object_server().remove::<ProfileIface, _>(profile_path);
        Ok(())
    }

    fn is_listening(&self) -> bool {
        self.profile_uuid.lock().map(|slot| slot.is_some()).unwrap_or(false)
    }

    fn channel(&self) -> Option<u8> {
        if self.is_listening() {
            Some(0)
        } else {
            None
        }
    }
}

fn device_path_from_objects(objects: &ManagedObjects, adapter: &str, device: &DeviceId) -> Option<String> {
    let address = device.to_string();
    for (path, interfaces) in objects {
        if !path_belongs_to_adapter(path.as_str(), adapter) {
            continue;
        }
        let Some(properties) = interfaces.get("org.bluez.Device1") else {
            continue;
        };
        if owned_string(properties, "Address").as_deref() == Some(address.as_str()) {
            return Some(path.as_str().to_string());
        }
    }
    None
}

fn ensure_clipboard_paired(transport: &BlueZTransport, device: &DeviceId) -> TransportResult<()> {
    match transport.query_paired(device) {
        Ok(true) => Ok(()),
        Ok(false) => Err(BtError::permission("剪贴板通道要求设备已在系统中配对")),
        Err(_) => Err(BtError::permission(
            "无法确认共享主机配对状态；请确认蓝牙服务正常后重试",
        )),
    }
}

fn open_system_connection(role: TransportRole) -> Result<Connection, BtError> {
    if let Some(timeout) = clipboard_dbus_timeout(role, ClipboardDbusCall::Connect) {
        let deadline = clipboard_query_deadline(timeout);
        return bounded_query_until(
            async move {
                let builder = zbus::connection::Builder::system().map_err(dbus_error)?;
                let connection = builder.method_timeout(timeout).build().await.map_err(dbus_error)?;
                Ok(Connection::from(connection))
            },
            deadline,
        );
    }
    Connection::system()
        .map_err(|error| BtError::unsupported(format!("无法连接系统 D-Bus：{error}（请确认 BlueZ 服务已启动）")))
}

fn adapter_from_objects(objects: ManagedObjects) -> Result<String, BtError> {
    let mut adapters: Vec<String> = objects
        .into_iter()
        .filter(|(_, interfaces)| interfaces.contains_key("org.bluez.Adapter1"))
        .map(|(path, _)| path.as_str().to_string())
        .collect();
    adapters.sort();
    adapters
        .into_iter()
        .next()
        .ok_or_else(|| BtError::unsupported("BlueZ 没有可用蓝牙适配器（请确认适配器已启用）"))
}

fn find_adapter(connection: &Connection) -> Result<String, BtError> {
    let proxy = Proxy::new(connection, "org.bluez", "/", "org.freedesktop.DBus.ObjectManager").map_err(dbus_error)?;
    let objects = proxy
        .call::<_, _, ManagedObjects>("GetManagedObjects", &())
        .map_err(dbus_error)?;
    adapter_from_objects(objects)
}

fn find_adapter_until(connection: &Connection, deadline: Instant) -> Result<String, BtError> {
    let connection = connection.inner().clone();
    let objects = bounded_query_until(
        async move {
            let proxy = zbus::Proxy::new(&connection, "org.bluez", "/", "org.freedesktop.DBus.ObjectManager")
                .await
                .map_err(dbus_error)?;
            proxy
                .call::<_, _, ManagedObjects>("GetManagedObjects", &())
                .await
                .map_err(dbus_error)
        },
        deadline,
    )?;
    adapter_from_objects(objects)
}

fn connect_fd_with_timeout(
    fd: i32,
    address: *const libc::sockaddr,
    length: libc::socklen_t,
    timeout: Duration,
    context: &str,
) -> Result<(), std::io::Error> {
    // 安全性：fd 为有效 socket，address 指向与 length 一致的 C 布局结构。
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let result = libc::connect(fd, address, length);
        if result == 0 {
            libc::fcntl(fd, libc::F_SETFL, flags);
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINPROGRESS) {
            libc::fcntl(fd, libc::F_SETFL, flags);
            return Err(error);
        }
        let mut descriptor = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        let milliseconds = timeout.as_millis().min(u32::MAX as u128) as i32;
        let ready = libc::poll(&mut descriptor, 1, milliseconds);
        libc::fcntl(fd, libc::F_SETFL, flags);
        if ready == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("{context}超时"),
            ));
        }
        if ready < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut socket_error: i32 = 0;
        let mut error_length = std::mem::size_of::<i32>() as libc::socklen_t;
        if libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            &mut socket_error as *mut i32 as *mut libc::c_void,
            &mut error_length,
        ) < 0
        {
            return Err(std::io::Error::last_os_error());
        }
        if socket_error != 0 {
            return Err(std::io::Error::from_raw_os_error(socket_error));
        }
        Ok(())
    }
}

fn permission_guidance() -> BtError {
    BtError::permission(
        "剪贴板通道未满足认证加密要求：旧配对可能未启用认证加密，请在系统蓝牙设置中核对配对码并重新配对（原因码 4）",
    )
}

fn socket_error_code(error: &std::io::Error) -> i64 {
    i64::from(error.raw_os_error().unwrap_or(0))
}

fn io_fixed_error(context: &str, error: &std::io::Error) -> BtError {
    BtError::new(
        BtErrorKind::Io,
        format!("{context}（错误码 {}）", socket_error_code(error)),
    )
}

fn rfcomm_socket_error(role: TransportRole, context: &str, error: &std::io::Error) -> BtError {
    let auth_failure = matches!(
        error.raw_os_error(),
        Some(libc::EACCES)
            | Some(libc::EPERM)
            | Some(libc::ENOKEY)
            | Some(libc::EKEYEXPIRED)
            | Some(libc::EKEYREVOKED)
            | Some(libc::EKEYREJECTED)
    );
    if role.is_clipboard() && auth_failure {
        return permission_guidance();
    }
    io_fixed_error(context, error)
}

fn rfcomm_connect_with(
    role: TransportRole,
    local_adapter: Option<DeviceId>,
    device: &DeviceId,
    channel: u8,
    protection: ProtectionLevel,
    timeout: Option<Duration>,
) -> Result<FdStream, BtError> {
    // 安全性：socket 系统调用无指针参数，返回值在下方检查。
    let fd = unsafe {
        libc::socket(
            libc::AF_BLUETOOTH,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            BTPROTO_RFCOMM,
        )
    };
    if fd < 0 {
        return Err(io_error("创建 RFCOMM socket 失败"));
    }
    // 安全性：fd 刚创建成功且所有权唯一，立即移交 OwnedFd，所有失败路径自动关闭。
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let fd = owned.as_raw_fd();
    if let Some(level) = security_level(role, protection) {
        if let Err(error) = set_security_level(fd, level) {
            return Err(rfcomm_socket_error(role, "设置 RFCOMM 保护级别失败", &error));
        }
    }
    if let Some(local) = local_adapter {
        bind_rfcomm_local(fd, &local)?;
    }
    let address = SockaddrRc {
        rc_family: libc::AF_BLUETOOTH as u16,
        rc_bdaddr: bdaddr(device),
        rc_channel: channel,
    };
    let result = if let Some(timeout) = timeout {
        connect_fd_with_timeout(
            fd,
            &address as *const SockaddrRc as *const libc::sockaddr,
            std::mem::size_of::<SockaddrRc>() as libc::socklen_t,
            timeout,
            "RFCOMM 连接",
        )
    } else {
        // 安全性：address 为按 C ABI 布局的栈变量，长度与类型一致。
        let result = unsafe {
            libc::connect(
                fd,
                &address as *const SockaddrRc as *const libc::sockaddr,
                std::mem::size_of::<SockaddrRc>() as libc::socklen_t,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    };
    if let Err(error) = result {
        if error.kind() == std::io::ErrorKind::TimedOut {
            return Err(BtError::timeout("RFCOMM 连接超时"));
        }
        return Err(rfcomm_socket_error(role, "RFCOMM 连接失败", &error));
    }
    set_fd_timeouts(fd, Some(RFCOMM_CONNECT_TIMEOUT), Some(RFCOMM_CONNECT_TIMEOUT))?;
    Ok(FdStream::from_fd(owned, Some(*device)))
}

fn bind_rfcomm_local(fd: std::os::fd::RawFd, local: &DeviceId) -> Result<(), BtError> {
    let address = SockaddrRc {
        rc_family: libc::AF_BLUETOOTH as u16,
        rc_bdaddr: bdaddr(local),
        rc_channel: 0,
    };
    // 安全性：fd 为有效 RFCOMM socket，address 为按 C ABI 布局的栈变量。
    let result = unsafe {
        libc::bind(
            fd,
            &address as *const SockaddrRc as *const libc::sockaddr,
            std::mem::size_of::<SockaddrRc>() as libc::socklen_t,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io_error("绑定本地 RFCOMM 适配器失败"))
    }
}

fn bind_l2cap_local(fd: std::os::fd::RawFd, local: &DeviceId) -> Result<(), BtError> {
    let address = SockaddrL2 {
        l2_family: libc::AF_BLUETOOTH as u16,
        l2_psm: 0,
        l2_bdaddr: bdaddr(local),
        l2_cid: 0,
        l2_bdaddr_type: 0,
    };
    // 安全性：fd 为有效 L2CAP socket，address 为按 C ABI 布局的栈变量。
    let result = unsafe {
        libc::bind(
            fd,
            &address as *const SockaddrL2 as *const libc::sockaddr,
            std::mem::size_of::<SockaddrL2>() as libc::socklen_t,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io_error("绑定本地 L2CAP 适配器失败"))
    }
}

fn query_rfcomm_channel(
    device: &DeviceId,
    uuid: &str,
    local_adapter: Option<DeviceId>,
    clipboard: bool,
) -> Result<Option<u8>, BtError> {
    // 安全性：socket 系统调用无指针参数，返回值在下方检查。
    let fd = unsafe {
        libc::socket(
            libc::AF_BLUETOOTH,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            BTPROTO_L2CAP,
        )
    };
    if fd < 0 {
        return Err(io_error("创建 L2CAP socket 失败"));
    }
    // 安全性：fd 刚创建成功且所有权唯一，立即移交 OwnedFd，所有失败路径自动关闭。
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let fd = owned.as_raw_fd();
    if let Some(local) = local_adapter {
        bind_l2cap_local(fd, &local)?;
    }
    let address = SockaddrL2 {
        l2_family: libc::AF_BLUETOOTH as u16,
        l2_psm: sdp::SDP_PSM.to_le(),
        l2_bdaddr: bdaddr(device),
        l2_cid: 0,
        l2_bdaddr_type: 0,
    };
    let deadline = clipboard.then(|| Instant::now() + SDP_TIMEOUT);
    if let Some(until) = deadline {
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(BtError::timeout("SDP 连接超时"));
        }
        connect_fd_with_timeout(
            fd,
            &address as *const SockaddrL2 as *const libc::sockaddr,
            std::mem::size_of::<SockaddrL2>() as libc::socklen_t,
            remaining,
            "SDP 连接",
        )
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::TimedOut {
                BtError::timeout("SDP 连接超时")
            } else {
                io_fixed_error("连接 SDP 服务失败", &error)
            }
        })?;
    } else {
        // 标准服务保持原有阻塞连接语义，避免全局 SDP 限时影响普通传输。
        let result = unsafe {
            libc::connect(
                fd,
                &address as *const SockaddrL2 as *const libc::sockaddr,
                std::mem::size_of::<SockaddrL2>() as libc::socklen_t,
            )
        };
        if result != 0 {
            return Err(io_fixed_error("连接 SDP 服务失败", &std::io::Error::last_os_error()));
        }
    }
    let mut file = File::from(owned);
    let transaction = transaction_id();
    let request = sdp::service_search_attribute_request(uuid, transaction)?;
    if let Some(until) = deadline {
        apply_sdp_deadline(file.as_raw_fd(), until)?;
    } else {
        set_fd_timeouts(file.as_raw_fd(), Some(SDP_TIMEOUT), Some(SDP_TIMEOUT))?;
    }
    match deadline {
        Some(_) => file
            .write_all(&request)
            .map_err(|error| sdp_transport_error("发送 SDP 请求失败", &error))?,
        None => file.write_all(&request)?,
    }
    let mut response = vec![0u8; 4096];
    let mut filled = 0usize;
    loop {
        if filled == response.len() {
            if response.len() >= MAX_SDP_RESPONSE {
                break;
            }
            let next = (response.len() * 2).min(MAX_SDP_RESPONSE);
            response.resize(next, 0);
        }
        if let Some(until) = deadline {
            apply_sdp_deadline(file.as_raw_fd(), until)?;
        }
        let read = match file.read(&mut response[filled..]) {
            Ok(read) => read,
            Err(error) => {
                if deadline.is_some() {
                    return Err(sdp_transport_error("读取 SDP 响应失败", &error));
                }
                return Err(error.into());
            }
        };
        if read == 0 {
            break;
        }
        filled += read;
        if let Some(expected) = sdp::response_length(&response[..filled]) {
            if filled >= expected {
                break;
            }
        }
    }
    if filled < 5 {
        return Err(BtError::protocol("SDP 响应为空"));
    }
    sdp::parse_rfcomm_channel(&response[..filled], transaction)
}

fn apply_sdp_deadline(fd: std::os::fd::RawFd, deadline: Instant) -> Result<(), BtError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(BtError::timeout("SDP 查询超时"));
    }
    set_fd_timeouts(fd, Some(remaining), Some(remaining))?;
    Ok(())
}

fn sdp_transport_error(context: &str, error: &std::io::Error) -> BtError {
    if matches!(
        error.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    ) {
        BtError::timeout("SDP 查询超时")
    } else {
        io_fixed_error(context, error)
    }
}

fn transaction_id() -> u16 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.subsec_nanos() as u16)
        .unwrap_or(1)
}

fn device_id_from_path(path: &str) -> DeviceId {
    device_id_from_path_checked(path).unwrap_or_else(|| DeviceId::from_bytes([0u8; 6]))
}

fn device_id_from_path_checked(path: &str) -> Option<DeviceId> {
    let fragment = path.rsplit('/').next()?;
    let hex = fragment.strip_prefix("dev_")?;
    let digits: String = hex.chars().filter(|ch| *ch != '_').collect();
    let id = DeviceId::parse(&digits).ok()?;
    (id != DeviceId::from_bytes([0u8; 6])).then_some(id)
}

fn device_paired_path(connection: &Connection, path: &str) -> Result<bool, BtError> {
    let proxy = Proxy::new(connection, "org.bluez", path, "org.bluez.Device1").map_err(dbus_error)?;
    proxy.get_property::<bool>("Paired").map_err(dbus_error)
}

fn security_level(role: TransportRole, protection: ProtectionLevel) -> Option<u8> {
    match protection {
        ProtectionLevel::Plain => Some(BT_SECURITY_LOW),
        ProtectionLevel::Encrypt => Some(if role.is_clipboard() {
            BT_SECURITY_HIGH
        } else {
            BT_SECURITY_MEDIUM
        }),
        ProtectionLevel::Auto => None,
    }
}

fn set_security_level(fd: std::os::fd::RawFd, level: u8) -> std::io::Result<()> {
    let security = BtSecurity { level, key_size: 0 };
    // 安全性：fd 为有效 socket，security 为栈上两字节配置结构。
    let result = unsafe {
        libc::setsockopt(
            fd,
            SOL_BLUETOOTH,
            BT_SECURITY,
            &security as *const BtSecurity as *const libc::c_void,
            std::mem::size_of::<BtSecurity>() as libc::socklen_t,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn socket_security_level(fd: std::os::fd::RawFd) -> std::io::Result<u8> {
    let mut security = BtSecurity { level: 0, key_size: 0 };
    let mut length = std::mem::size_of::<BtSecurity>() as libc::socklen_t;
    // 安全性：fd 为有效 socket，security 长度与类型同内核 BT_SECURITY 结构一致。
    let result = unsafe {
        libc::getsockopt(
            fd,
            SOL_BLUETOOTH,
            BT_SECURITY,
            &mut security as *mut BtSecurity as *mut libc::c_void,
            &mut length,
        )
    };
    if result == 0 {
        Ok(security.level)
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn socket_security_ok(fd: std::os::fd::RawFd) -> bool {
    let level = socket_security_level(fd).unwrap_or(BT_SECURITY_LOW);
    clipboard_socket_level_ok(level)
}

// BlueZ profile 监听将 RequireAuthentication 映射为 MEDIUM；RFCOMM 已连接套接字的
// getsockopt 返回继承的监听等级而非实际链路等级，因此服务端只拒绝低于 MEDIUM 的连接。
fn clipboard_socket_level_ok(level: u8) -> bool {
    level >= BT_SECURITY_MEDIUM
}

fn path_belongs_to_adapter(path: &str, adapter: &str) -> bool {
    path.rsplit_once('/')
        .map(|(parent, _)| parent == adapter)
        .unwrap_or(false)
}

fn blocking_flags(flags: i32) -> i32 {
    flags & !libc::O_NONBLOCK
}

fn make_fd_blocking(fd: std::os::fd::RawFd) -> std::io::Result<()> {
    // 安全性：fd 为有效 socket，fcntl 的 F_GETFL/F_SETFL 只读写整数标志。
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let blocking = blocking_flags(flags);
    if blocking == flags {
        return Ok(());
    }
    // 安全性：fd 为有效 socket，blocking 为 F_GETFL 返回后仅清除 O_NONBLOCK 的标志值。
    if unsafe { libc::fcntl(fd, libc::F_SETFL, blocking) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn registers_pairing_agent(role: TransportRole) -> bool {
    matches!(role, TransportRole::Standard)
}

fn clipboard_protection(requested: ProtectionLevel) -> Option<ProtectionLevel> {
    match requested {
        ProtectionLevel::Plain => None,
        ProtectionLevel::Auto | ProtectionLevel::Encrypt => Some(ProtectionLevel::Encrypt),
    }
}

fn profile_options(role: TransportRole) -> HashMap<String, OwnedValue> {
    let mut options: HashMap<String, OwnedValue> = HashMap::new();
    options.insert("Name".to_string(), OwnedValue::from(Str::from("BluetoothTransfer")));
    options.insert("Role".to_string(), OwnedValue::from(Str::from("server")));
    options.insert(
        "RequireAuthentication".to_string(),
        OwnedValue::from(role.is_clipboard()),
    );
    options.insert("RequireAuthorization".to_string(), OwnedValue::from(false));
    options.insert("Channel".to_string(), OwnedValue::from(0u16));
    options
}

fn owned_string(map: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    map.get(key).and_then(|value| value.downcast_ref::<String>().ok())
}

fn owned_bool(map: &HashMap<String, OwnedValue>, key: &str) -> Option<bool> {
    map.get(key).and_then(|value| value.downcast_ref::<bool>().ok())
}

fn owned_i16(map: &HashMap<String, OwnedValue>, key: &str) -> Option<i16> {
    map.get(key).and_then(|value| value.downcast_ref::<i16>().ok())
}

struct ActivePairGuard {
    slot: Arc<Mutex<Option<DeviceId>>>,
    requests: Arc<Mutex<ActiveRequests>>,
    device: DeviceId,
    generation: Option<u64>,
}

impl ActivePairGuard {
    fn set(slot: Arc<Mutex<Option<DeviceId>>>, requests: Arc<Mutex<ActiveRequests>>, device: DeviceId) -> Self {
        let generation = requests.lock().ok().map(|mut state| state.arm(device));
        if let Ok(mut active) = slot.lock() {
            *active = Some(device);
        }
        Self {
            slot,
            requests,
            device,
            generation,
        }
    }
}

impl Drop for ActivePairGuard {
    fn drop(&mut self) {
        if let Some(generation) = self.generation {
            if let Ok(mut state) = self.requests.lock() {
                state.disarm(generation);
            }
        }
        if let Ok(mut active) = self.slot.lock() {
            if *active == Some(self.device) {
                *active = None;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClipboardDbusCall {
    Connect,
    FindAdapter,
    ManagedObjects,
    AdapterAddress,
    ProfileRegister,
    ProfileUnregister,
    InboundQuery,
    PairQuery,
}

fn clipboard_dbus_timeout(role: TransportRole, _call: ClipboardDbusCall) -> Option<Duration> {
    role.is_clipboard().then_some(CLIPBOARD_PAIR_QUERY_TIMEOUT)
}

fn clipboard_query_deadline(timeout: Duration) -> Instant {
    Instant::now() + timeout
}

fn clipboard_dbus_deadline(role: TransportRole, call: ClipboardDbusCall) -> Option<Instant> {
    clipboard_dbus_timeout(role, call).map(clipboard_query_deadline)
}

fn profile_unregister_timeout(role: TransportRole) -> Option<Duration> {
    clipboard_dbus_timeout(role, ClipboardDbusCall::ProfileUnregister)
}

fn clipboard_bounded_query<F, T>(future: F, timeout: Duration) -> Result<T, BtError>
where
    F: std::future::Future<Output = Result<T, BtError>>,
{
    bounded_query_until(future, clipboard_query_deadline(timeout))
}

fn bounded_query_until<F, T>(future: F, deadline: Instant) -> Result<T, BtError>
where
    F: std::future::Future<Output = Result<T, BtError>>,
{
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(BtError::new(BtErrorKind::Timeout, "BlueZ D-Bus 调用超时"));
    }
    futures_lite::future::block_on(futures_lite::future::or(future, async move {
        async_io::Timer::after(remaining).await;
        Err(BtError::new(BtErrorKind::Timeout, "BlueZ D-Bus 调用超时"))
    }))
}

fn device_paired_path_until(connection: &Connection, path: &str, deadline: Instant) -> Result<bool, BtError> {
    let connection = connection.inner().clone();
    let path = path.to_string();
    bounded_query_until(
        async move {
            let proxy = zbus::Proxy::new(&connection, "org.bluez", path, "org.bluez.Device1")
                .await
                .map_err(dbus_error)?;
            proxy.get_property::<bool>("Paired").await.map_err(dbus_error)
        },
        deadline,
    )
}

fn dbus_error(error: zbus::Error) -> BtError {
    BtError::new(BtErrorKind::Io, format!("BlueZ D-Bus 调用失败：{error}"))
}

fn io_error(context: &str) -> BtError {
    BtError::new(
        BtErrorKind::Io,
        format!("{context}：{}", std::io::Error::last_os_error()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;
    use std::time::Instant;

    #[test]
    fn bluetooth_address_is_reversed_for_sockaddr() {
        let device = DeviceId::parse("AA:BB:CC:DD:EE:FF").unwrap();
        assert_eq!(bdaddr(&device), [0xff, 0xee, 0xdd, 0xcc, 0xbb, 0xaa]);
    }

    #[test]
    fn device_path_is_parsed() {
        let id = device_id_from_path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01");
        assert_eq!(id.to_string(), "AA:BB:CC:DD:EE:01");
        assert_eq!(device_id_from_path("garbage"), DeviceId::from_bytes([0u8; 6]));
    }

    #[test]
    fn request_confirmation_passes_passkey_and_requires_accept() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let slot = seen.clone();
        let agent = Agent {
            prompt_handler: Arc::new(Mutex::new(Some(Arc::new(move |prompt: PairPrompt| {
                slot.lock().unwrap().push((prompt.kind, prompt.active_pairing));
                PairAnswer::Accept
            })))),
            cancel_handler: Arc::new(Mutex::new(None)),
            active_pair_target: Arc::new(Mutex::new(None)),
            active_requests: Arc::new(Mutex::new(ActiveRequests::default())),
        };
        let device = OwnedObjectPath::try_from("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01").unwrap();
        assert!(futures_lite::future::block_on(agent.request_confirmation(device, 123456)).is_ok());
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[(PairPromptKind::Passkey(123456), false)]
        );

        let agent = Agent {
            prompt_handler: Arc::new(Mutex::new(Some(Arc::new(|_prompt: PairPrompt| PairAnswer::Reject)))),
            cancel_handler: Arc::new(Mutex::new(None)),
            active_pair_target: Arc::new(Mutex::new(None)),
            active_requests: Arc::new(Mutex::new(ActiveRequests::default())),
        };
        let device = OwnedObjectPath::try_from("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01").unwrap();
        assert!(futures_lite::future::block_on(agent.request_confirmation(device, 123456)).is_err());
    }

    #[test]
    fn agent_cancel_latches_registered_token_before_worker_starts() {
        let canceled = Arc::new(Mutex::new(Vec::new()));
        let flag = canceled.clone();
        let agent = Agent {
            prompt_handler: Arc::new(Mutex::new(None)),
            cancel_handler: Arc::new(Mutex::new(Some(Arc::new(move |token: PairRequestToken| {
                flag.lock().unwrap().push(token.id());
            })))),
            active_pair_target: Arc::new(Mutex::new(None)),
            active_requests: Arc::new(Mutex::new(ActiveRequests::default())),
        };
        let device = DeviceId::from_bytes([1u8; 6]);
        let (token, cancel_rx) = agent.register_request(device);
        agent.cancel_pending();
        assert!(token.is_canceled(), "Cancel 必须在登记后立即锁存取消状态");
        assert_eq!(*canceled.lock().unwrap(), vec![token.id()]);
        assert!(cancel_rx.try_recv().is_ok(), "Cancel 必须解除异步等待");
        agent.cancel_pending();
        assert_eq!(canceled.lock().unwrap().len(), 1, "无活动请求时不得重复通知陈旧令牌");

        let called = Arc::new(AtomicBool::new(false));
        let called_thread = called.clone();
        let handler: PromptHandler = Arc::new(move |_prompt: PairPrompt| {
            called_thread.store(true, Ordering::SeqCst);
            PairAnswer::Accept
        });
        let (result_tx, _result_rx) = async_channel::bounded(1);
        let prompt = PairPrompt {
            device: DeviceId::from_bytes([0u8; 6]),
            kind: PairPromptKind::Confirm,
            active_pairing: false,
            request: token,
        };
        assert!(
            !agent.spawn_prompt(handler, prompt, result_tx),
            "工作线程启动前已取消的请求不得再调用 PromptHandler"
        );
        std::thread::sleep(Duration::from_millis(20));
        assert!(!called.load(Ordering::SeqCst));
    }

    #[test]
    fn armed_pairing_window_cancels_request_registered_before_slot_established() {
        let canceled = Arc::new(Mutex::new(Vec::new()));
        let flag = canceled.clone();
        let requests = Arc::new(Mutex::new(ActiveRequests::default()));
        let target = Arc::new(Mutex::new(None));
        let agent = Agent {
            prompt_handler: Arc::new(Mutex::new(None)),
            cancel_handler: Arc::new(Mutex::new(Some(Arc::new(move |token: PairRequestToken| {
                flag.lock().unwrap().push(token.id());
            })))),
            active_pair_target: target.clone(),
            active_requests: requests.clone(),
        };
        let device = DeviceId::from_bytes([1u8; 6]);
        let guard = ActivePairGuard::set(target.clone(), requests.clone(), device);
        agent.cancel_pending();
        assert!(canceled.lock().unwrap().is_empty(), "槽位未登记前取消只锁存不回调");
        assert!(agent
            .active_requests
            .lock()
            .unwrap()
            .armed
            .as_ref()
            .is_some_and(|armed| armed.early_cancel));
        let (token, cancel_rx) = agent.register_request(device);
        assert!(token.is_canceled(), "配对预登记窗口内早到 Cancel 必须取消本次配对");
        assert!(agent.active_requests.lock().unwrap().armed.is_none());
        assert!(agent.active_requests.lock().unwrap().active.is_empty());
        let (result_tx, result_rx) = async_channel::bounded(1);
        result_tx.try_send(PairAnswer::Accept).unwrap();
        assert_eq!(
            futures_lite::future::block_on(await_pair_answer(&token, &cancel_rx, &result_rx)),
            PairAnswer::Reject,
            "早取消锁存的请求即使应答就绪也必须拒绝"
        );
        let called = Arc::new(AtomicBool::new(false));
        let called_thread = called.clone();
        let handler: PromptHandler = Arc::new(move |_prompt: PairPrompt| {
            called_thread.store(true, Ordering::SeqCst);
            PairAnswer::Accept
        });
        let (prompt_tx, _prompt_rx) = async_channel::bounded(1);
        assert!(
            !agent.spawn_prompt(
                handler,
                PairPrompt {
                    device: DeviceId::from_bytes([0u8; 6]),
                    kind: PairPromptKind::Confirm,
                    active_pairing: false,
                    request: token,
                },
                prompt_tx,
            ),
            "早取消锁存的请求不得调用 PromptHandler"
        );
        drop(guard);
        assert!(target.lock().unwrap().is_none());
    }

    #[test]
    fn late_cancel_without_armed_pairing_window_is_ignored_for_next_device() {
        let canceled = Arc::new(Mutex::new(Vec::new()));
        let flag = canceled.clone();
        let requests = Arc::new(Mutex::new(ActiveRequests::default()));
        let target = Arc::new(Mutex::new(None));
        let agent = Agent {
            prompt_handler: Arc::new(Mutex::new(None)),
            cancel_handler: Arc::new(Mutex::new(Some(Arc::new(move |token: PairRequestToken| {
                flag.lock().unwrap().push(token.id());
            })))),
            active_pair_target: target.clone(),
            active_requests: requests.clone(),
        };
        let first_device = DeviceId::parse("AA:BB:CC:00:00:01").unwrap();
        let next_device = DeviceId::parse("AA:BB:CC:00:00:02").unwrap();
        let guard = ActivePairGuard::set(target.clone(), requests.clone(), first_device);
        let (first_token, _first_cancel_rx) = agent.register_request(first_device);
        agent.remove_request(first_token.id());
        drop(guard);
        assert!(target.lock().unwrap().is_none());
        assert!(agent.active_requests.lock().unwrap().armed.is_none());

        agent.cancel_pending();
        let state = agent.active_requests.lock().unwrap();
        assert!(state.armed.is_none(), "无在途配对窗口时迟到的 Cancel 必须被忽略");
        assert!(state.active.is_empty());
        drop(state);

        let _next_guard = ActivePairGuard::set(target.clone(), requests.clone(), next_device);
        let (next_token, _next_cancel_rx) = agent.register_request(next_device);
        assert!(
            !next_token.is_canceled(),
            "上一配对结束后的迟到 Cancel 不得误拒下一台无关设备"
        );
        assert_eq!(agent.active_requests.lock().unwrap().active.len(), 1);
        assert!(canceled.lock().unwrap().is_empty());
    }

    #[test]
    fn pairing_window_exit_clears_unused_early_cancel_latch() {
        let canceled = Arc::new(Mutex::new(Vec::new()));
        let flag = canceled.clone();
        let requests = Arc::new(Mutex::new(ActiveRequests::default()));
        let target = Arc::new(Mutex::new(None));
        let agent = Agent {
            prompt_handler: Arc::new(Mutex::new(None)),
            cancel_handler: Arc::new(Mutex::new(Some(Arc::new(move |token: PairRequestToken| {
                flag.lock().unwrap().push(token.id());
            })))),
            active_pair_target: target.clone(),
            active_requests: requests.clone(),
        };
        let guard = ActivePairGuard::set(target.clone(), requests.clone(), DeviceId::from_bytes([1u8; 6]));
        agent.cancel_pending();
        assert!(agent
            .active_requests
            .lock()
            .unwrap()
            .armed
            .as_ref()
            .is_some_and(|armed| armed.early_cancel));
        drop(guard);
        let state = agent.active_requests.lock().unwrap();
        assert!(
            state.armed.is_none(),
            "配对窗口异常退出必须清除整个预登记条目与早取消锁存"
        );
        drop(state);

        let next_device = DeviceId::from_bytes([2u8; 6]);
        let _next_guard = ActivePairGuard::set(target.clone(), requests.clone(), next_device);
        let (next_token, _next_cancel_rx) = agent.register_request(next_device);
        assert!(!next_token.is_canceled(), "异常退出残留不得污染后续新配对");
        assert_eq!(agent.active_requests.lock().unwrap().active.len(), 1);
        assert!(canceled.lock().unwrap().is_empty());
    }

    #[test]
    fn unrelated_device_register_never_consumes_target_early_cancel_latch() {
        let canceled = Arc::new(Mutex::new(Vec::new()));
        let flag = canceled.clone();
        let requests = Arc::new(Mutex::new(ActiveRequests::default()));
        let target = Arc::new(Mutex::new(None));
        let agent = Agent {
            prompt_handler: Arc::new(Mutex::new(None)),
            cancel_handler: Arc::new(Mutex::new(Some(Arc::new(move |token: PairRequestToken| {
                flag.lock().unwrap().push(token.id());
            })))),
            active_pair_target: target.clone(),
            active_requests: requests.clone(),
        };
        let device_a = DeviceId::parse("AA:BB:CC:00:00:01").unwrap();
        let device_b = DeviceId::parse("AA:BB:CC:00:00:02").unwrap();
        let guard = ActivePairGuard::set(target.clone(), requests.clone(), device_a);
        agent.cancel_pending();
        assert!(agent
            .active_requests
            .lock()
            .unwrap()
            .armed
            .as_ref()
            .is_some_and(|armed| armed.early_cancel));

        let (token_b, cancel_rx_b) = agent.register_request(device_b);
        assert!(!token_b.is_canceled(), "无关设备 B 不得被 A 的早取消误拒");
        assert!(cancel_rx_b.try_recv().is_err());
        {
            let state = agent.active_requests.lock().unwrap();
            assert_eq!(state.active.len(), 1, "B 必须正常登记为活动请求");
            assert_eq!(state.active[0].token.id(), token_b.id());
            let armed = state.armed.as_ref().expect("无关设备 B 不得清除 A 的预登记窗口");
            assert_eq!(armed.device, device_a);
            assert!(armed.early_cancel, "无关设备 B 不得消费 A 的早取消锁存");
        }
        assert!(canceled.lock().unwrap().is_empty());

        let (token_a, cancel_rx_a) = agent.register_request(device_a);
        assert!(token_a.is_canceled(), "目标设备 A 必须消费自己的早取消锁存并取消");
        assert!(cancel_rx_a.try_recv().is_ok(), "A 的取消必须解除异步等待");
        {
            let state = agent.active_requests.lock().unwrap();
            assert!(state.armed.is_none());
            assert_eq!(state.active.len(), 1, "仅无关设备 B 留在活动列表");
            assert_eq!(state.active[0].token.id(), token_b.id());
        }
        assert!(canceled.lock().unwrap().is_empty(), "早取消锁存不触发活动请求回调");
        drop(guard);
        assert!(target.lock().unwrap().is_none());
    }

    #[test]
    fn unrelated_active_request_cancel_preserves_target_early_cancel_latch() {
        let canceled = Arc::new(Mutex::new(Vec::new()));
        let flag = canceled.clone();
        let requests = Arc::new(Mutex::new(ActiveRequests::default()));
        let target = Arc::new(Mutex::new(None));
        let agent = Agent {
            prompt_handler: Arc::new(Mutex::new(None)),
            cancel_handler: Arc::new(Mutex::new(Some(Arc::new(move |token: PairRequestToken| {
                flag.lock().unwrap().push(token.id());
            })))),
            active_pair_target: target.clone(),
            active_requests: requests.clone(),
        };
        let device_a = DeviceId::parse("AA:BB:CC:00:00:01").unwrap();
        let device_b = DeviceId::parse("AA:BB:CC:00:00:02").unwrap();
        let guard = ActivePairGuard::set(target.clone(), requests.clone(), device_a);
        agent.cancel_pending();
        assert!(agent
            .active_requests
            .lock()
            .unwrap()
            .armed
            .as_ref()
            .is_some_and(|armed| armed.early_cancel));

        let (token_b, cancel_rx_b) = agent.register_request(device_b);
        assert!(!token_b.is_canceled());
        assert!(cancel_rx_b.try_recv().is_err());

        agent.cancel_pending();
        assert!(token_b.is_canceled(), "活动请求 B 必须被取消");
        assert!(cancel_rx_b.try_recv().is_ok(), "B 的取消必须解除异步等待");
        assert_eq!(canceled.lock().unwrap().as_slice(), &[token_b.id()]);
        {
            let state = agent.active_requests.lock().unwrap();
            assert!(state.active.is_empty());
            let armed = state.armed.as_ref().expect("取消 B 不得清除 A 的预登记窗口");
            assert_eq!(armed.device, device_a);
            assert!(armed.early_cancel, "取消无关活动请求 B 不得清除 A 的早取消锁存");
        }

        let (token_a, cancel_rx_a) = agent.register_request(device_a);
        assert!(
            token_a.is_canceled(),
            "设备 A 到达登记时必须消费自己的早取消锁存并立即取消"
        );
        assert!(cancel_rx_a.try_recv().is_ok(), "A 的早取消必须解除异步等待");
        {
            let state = agent.active_requests.lock().unwrap();
            assert!(state.armed.is_none());
            assert!(state.active.is_empty());
        }
        drop(guard);
        assert!(target.lock().unwrap().is_none());
    }

    #[test]
    fn agent_async_request_yields_and_cancel_unblocks_while_handler_waits() {
        let (entered_tx, entered_rx) = async_channel::bounded(1);
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let agent = Arc::new(Agent {
            prompt_handler: Arc::new(Mutex::new(Some(Arc::new(move |_prompt: PairPrompt| {
                let _ = entered_tx.send_blocking(());
                if let Ok(receiver) = release_rx.lock() {
                    let _ = receiver.recv();
                }
                PairAnswer::Reject
            })))),
            cancel_handler: Arc::new(Mutex::new(Some(Arc::new(move |_token: PairRequestToken| {
                let _ = release_tx.send(());
            })))),
            active_pair_target: Arc::new(Mutex::new(None)),
            active_requests: Arc::new(Mutex::new(ActiveRequests::default())),
        });
        let device = OwnedObjectPath::try_from("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01").unwrap();
        let cancel_agent = agent.clone();
        let started = Instant::now();
        let canceled = futures_lite::future::block_on(async move {
            let request = agent.request_confirmation(device, 123456);
            let cancel = async move {
                let _ = entered_rx.recv().await;
                cancel_agent.cancel_pending();
            };
            let (result, ()) = futures_lite::future::zip(request, cancel).await;
            result
        });
        assert!(canceled.is_err(), "Cancel 应解除 Agent 异步等待");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "Cancel 必须在不阻塞 zbus 执行器的情况下立即分派"
        );
    }

    #[test]
    fn clipboard_dbus_query_timeout_is_bounded() {
        assert_eq!(CLIPBOARD_PAIR_QUERY_TIMEOUT, Duration::from_millis(1500));
        let started = Instant::now();
        let error = clipboard_bounded_query(std::future::pending::<Result<(), BtError>>(), Duration::from_millis(40))
            .unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(
            profile_unregister_timeout(TransportRole::Clipboard),
            Some(CLIPBOARD_PAIR_QUERY_TIMEOUT)
        );
        assert_eq!(profile_unregister_timeout(TransportRole::Standard), None);
        let expired = Instant::now();
        let error = bounded_query_until(
            std::future::pending::<Result<(), BtError>>(),
            Instant::now().checked_sub(Duration::from_millis(1)).unwrap(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        assert!(expired.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn clipboard_inbound_and_profile_unregister_queries_are_bounded() {
        let timeout = profile_unregister_timeout(TransportRole::Clipboard).expect("剪贴板注销必须限时");
        assert_eq!(timeout, CLIPBOARD_PAIR_QUERY_TIMEOUT);
        assert_eq!(profile_unregister_timeout(TransportRole::Standard), None);
        let started = Instant::now();
        let error = clipboard_bounded_query(std::future::pending::<Result<(), BtError>>(), Duration::from_millis(40))
            .unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        assert!(started.elapsed() < Duration::from_secs(1));
        let deadline = clipboard_query_deadline(timeout);
        assert!(bounded_query_until(async { Ok::<u8, BtError>(7) }, deadline).is_ok());
    }

    #[test]
    fn clipboard_query_stages_share_single_deadline() {
        let deadline = Instant::now() + Duration::from_millis(220);
        let started = Instant::now();
        bounded_query_until(
            async {
                async_io::Timer::after(Duration::from_millis(150)).await;
                Ok::<(), BtError>(())
            },
            deadline,
        )
        .unwrap();
        let second_started = Instant::now();
        let error = bounded_query_until(std::future::pending::<Result<(), BtError>>(), deadline).unwrap_err();
        let second_elapsed = second_started.elapsed();
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        assert!(
            second_elapsed < Duration::from_millis(160),
            "第二段只能使用剩余预算，不得重新获得完整 1.5s：{second_elapsed:?}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(360),
            "两段总耗时不得超过共享截止时间：{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn agent_cancel_has_priority_over_simultaneous_ready_answer() {
        let token = PairRequestToken::new();
        let (cancel_tx, cancel_rx) = async_channel::bounded(1);
        let (result_tx, result_rx) = async_channel::bounded(1);
        result_tx.try_send(PairAnswer::Accept).unwrap();
        cancel_tx.try_send(()).unwrap();
        assert_eq!(
            futures_lite::future::block_on(await_pair_answer(&token, &cancel_rx, &result_rx)),
            PairAnswer::Reject,
            "双就绪时取消必须优先"
        );

        let token = PairRequestToken::new();
        token.cancel();
        let (_cancel_tx, cancel_rx) = async_channel::bounded(1);
        let (result_tx, result_rx) = async_channel::bounded(1);
        result_tx.try_send(PairAnswer::Accept).unwrap();
        assert_eq!(
            futures_lite::future::block_on(await_pair_answer(&token, &cancel_rx, &result_rx)),
            PairAnswer::Reject,
            "令牌已取消时即使应答就绪也不得接受"
        );

        let token = PairRequestToken::new();
        let (_cancel_tx, cancel_rx) = async_channel::bounded(1);
        let (result_tx, result_rx) = async_channel::bounded(1);
        result_tx.try_send(PairAnswer::Accept).unwrap();
        assert_eq!(
            futures_lite::future::block_on(await_pair_answer(&token, &cancel_rx, &result_rx)),
            PairAnswer::Accept
        );
    }

    #[test]
    fn agent_cancel_wins_when_handler_answers_accept_after_cancel() {
        let (entered_tx, entered_rx) = async_channel::bounded(1);
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let agent = Arc::new(Agent {
            prompt_handler: Arc::new(Mutex::new(Some(Arc::new(move |_prompt: PairPrompt| {
                let _ = entered_tx.send_blocking(());
                if let Ok(receiver) = release_rx.lock() {
                    let _ = receiver.recv();
                }
                PairAnswer::Accept
            })))),
            cancel_handler: Arc::new(Mutex::new(None)),
            active_pair_target: Arc::new(Mutex::new(None)),
            active_requests: Arc::new(Mutex::new(ActiveRequests::default())),
        });
        let device = OwnedObjectPath::try_from("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01").unwrap();
        let cancel_agent = agent.clone();
        let canceled = futures_lite::future::block_on(async move {
            let request = agent.request_confirmation(device, 123456);
            let cancel = async move {
                let _ = entered_rx.recv().await;
                cancel_agent.cancel_pending();
                let _ = release_tx.send(());
            };
            let (result, ()) = futures_lite::future::zip(request, cancel).await;
            result
        });
        assert!(canceled.is_err(), "取消后即使工作线程返回 Accept 也绝不得接受配对");
    }

    #[test]
    fn clipboard_dbus_connect_register_address_query_and_unregister_budgets_are_bounded() {
        for call in [
            ClipboardDbusCall::Connect,
            ClipboardDbusCall::FindAdapter,
            ClipboardDbusCall::ManagedObjects,
            ClipboardDbusCall::AdapterAddress,
            ClipboardDbusCall::ProfileRegister,
            ClipboardDbusCall::ProfileUnregister,
            ClipboardDbusCall::InboundQuery,
            ClipboardDbusCall::PairQuery,
        ] {
            assert_eq!(
                clipboard_dbus_timeout(TransportRole::Clipboard, call),
                Some(CLIPBOARD_PAIR_QUERY_TIMEOUT),
                "{call:?} 必须纳入剪贴板超时预算"
            );
            assert_eq!(clipboard_dbus_timeout(TransportRole::Standard, call), None);
            assert!(clipboard_dbus_deadline(TransportRole::Clipboard, call).is_some());
            assert!(clipboard_dbus_deadline(TransportRole::Standard, call).is_none());
        }
        let started = Instant::now();
        let error = clipboard_bounded_query(std::future::pending::<Result<(), BtError>>(), Duration::from_millis(40))
            .unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        assert!(started.elapsed() < Duration::from_secs(1));
        let expired = Instant::now().checked_sub(Duration::from_millis(1)).unwrap();
        assert_eq!(
            bounded_query_until(std::future::pending::<Result<(), BtError>>(), expired)
                .unwrap_err()
                .kind(),
            BtErrorKind::Timeout
        );
    }

    #[test]
    fn clipboard_role_never_registers_pairing_agent() {
        assert!(registers_pairing_agent(TransportRole::Standard));
        assert!(!registers_pairing_agent(TransportRole::Clipboard));
    }

    #[test]
    fn profile_rejections_notify_clipboard_diagnostics() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let iface = ProfileIface {
            handler: Arc::new(Mutex::new(None)),
            role: TransportRole::Clipboard,
            adapter: "/org/bluez/hci0".to_string(),
            connection: None,
            diagnostics: Some(Arc::new(move |error| sink.lock().unwrap().push(error))),
        };
        iface.report_reject("profile_security", 3, 1);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].message().contains("阶段=profile_security"));
        assert!(seen[0].message().contains("原因码=3"));
        assert!(seen[0].message().contains("系统蓝牙设置"));

        let standard = ProfileIface {
            handler: Arc::new(Mutex::new(None)),
            role: TransportRole::Standard,
            adapter: "/org/bluez/hci0".to_string(),
            connection: None,
            diagnostics: iface.diagnostics.clone(),
        };
        standard.report_reject("profile_security", 3, 1);
        assert_eq!(seen.len(), 1, "标准服务不触发剪贴板诊断");
    }

    #[test]
    fn profile_rejections_use_fixed_stage_and_numeric_codes() {
        let error = profile_reject_error("profile_security", 3, 1);
        assert_eq!(error.kind(), BtErrorKind::Permission);
        assert!(error
            .message()
            .starts_with("监听：profile 拒绝（阶段=profile_security，原因码=3，数值码=1）"));
        assert!(error.message().contains("系统蓝牙设置"));
        let path_error = profile_reject_error("profile_path", 1, 0);
        assert_eq!(
            path_error.message(),
            "监听：profile 拒绝（阶段=profile_path，原因码=1，数值码=0）"
        );
        let guidance = permission_guidance();
        assert_eq!(guidance.kind(), BtErrorKind::Permission);
        assert!(guidance.message().contains("认证加密"));
        assert!(guidance.message().contains("系统蓝牙设置"));
        assert!(guidance.message().contains("重新配对"));
    }

    #[test]
    fn property_helpers_tolerate_missing_values() {
        let map = HashMap::new();
        assert!(owned_string(&map, "Name").is_none());
        assert!(owned_bool(&map, "Paired").is_none());
        assert!(owned_i16(&map, "RSSI").is_none());
    }

    #[test]
    fn security_levels_follow_linux_bt_security_values() {
        assert_eq!(security_level(TransportRole::Standard, ProtectionLevel::Plain), Some(1));
        assert_eq!(
            security_level(TransportRole::Standard, ProtectionLevel::Encrypt),
            Some(2)
        );
        assert_eq!(security_level(TransportRole::Standard, ProtectionLevel::Auto), None);
        assert_eq!(
            security_level(TransportRole::Clipboard, ProtectionLevel::Plain),
            Some(1)
        );
        assert_eq!(
            security_level(TransportRole::Clipboard, ProtectionLevel::Encrypt),
            Some(3)
        );
        assert_eq!(security_level(TransportRole::Clipboard, ProtectionLevel::Auto), None);
        assert_eq!(BT_SECURITY_LOW, 1);
        assert_eq!(BT_SECURITY_MEDIUM, 2);
        assert_eq!(BT_SECURITY_HIGH, 3);
    }

    #[test]
    fn clipboard_protection_rejects_plain_and_forces_encryption() {
        assert_eq!(clipboard_protection(ProtectionLevel::Plain), None);
        assert_eq!(
            clipboard_protection(ProtectionLevel::Auto),
            Some(ProtectionLevel::Encrypt)
        );
        assert_eq!(
            clipboard_protection(ProtectionLevel::Encrypt),
            Some(ProtectionLevel::Encrypt)
        );
    }

    #[test]
    fn clipboard_profile_requires_authentication_but_standard_does_not() {
        let standard = profile_options(TransportRole::Standard);
        let clipboard = profile_options(TransportRole::Clipboard);
        assert_eq!(
            standard
                .get("RequireAuthentication")
                .and_then(|value| value.downcast_ref::<bool>().ok()),
            Some(false)
        );
        assert_eq!(
            clipboard
                .get("RequireAuthentication")
                .and_then(|value| value.downcast_ref::<bool>().ok()),
            Some(true)
        );
        for options in [&standard, &clipboard] {
            assert_eq!(
                options
                    .get("Channel")
                    .and_then(|value| value.downcast_ref::<u16>().ok()),
                Some(0)
            );
            assert_eq!(
                options
                    .get("RequireAuthorization")
                    .and_then(|value| value.downcast_ref::<bool>().ok()),
                Some(false)
            );
            assert_eq!(
                options
                    .get("Role")
                    .and_then(|value| value.downcast_ref::<String>().ok())
                    .as_deref(),
                Some("server")
            );
        }
        assert_eq!(TransportRole::Standard.profile_path(), PROFILE_PATH);
        assert_eq!(TransportRole::Clipboard.profile_path(), CLIPBOARD_PROFILE_PATH);
        assert_ne!(PROFILE_PATH, CLIPBOARD_PROFILE_PATH);
    }

    #[test]
    fn checked_device_path_requires_a_real_peer_address() {
        assert_eq!(
            device_id_from_path_checked("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01")
                .map(|id| id.to_string())
                .as_deref(),
            Some("AA:BB:CC:DD:EE:01")
        );
        assert!(device_id_from_path_checked("garbage").is_none());
        assert!(device_id_from_path_checked("/org/bluez/hci0/dev_AA_BB_CC_DD_EE").is_none());
        assert!(device_id_from_path_checked("/org/bluez/hci0/dev_00_00_00_00_00_00").is_none());
    }

    #[test]
    fn clipboard_accept_requires_authenticated_level_or_higher() {
        assert!(!clipboard_socket_level_ok(BT_SECURITY_LOW));
        assert!(clipboard_socket_level_ok(BT_SECURITY_MEDIUM));
        assert!(clipboard_socket_level_ok(BT_SECURITY_HIGH));
    }

    #[test]
    fn device_paths_are_scoped_to_their_adapter() {
        assert!(path_belongs_to_adapter(
            "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01",
            "/org/bluez/hci0"
        ));
        assert!(!path_belongs_to_adapter(
            "/org/bluez/hci10/dev_AA_BB_CC_DD_EE_01",
            "/org/bluez/hci1"
        ));
        assert!(!path_belongs_to_adapter("/org/bluez/hci1", "/org/bluez/hci1"));
        assert!(!path_belongs_to_adapter(
            "/org/bluez/hci1/dev_AA_BB_CC_DD_EE_01/child",
            "/org/bluez/hci1"
        ));
    }

    #[test]
    fn blocking_flags_preserve_all_bits_except_nonblocking() {
        let flags = libc::O_RDWR | libc::O_APPEND | libc::O_NONBLOCK;
        assert_eq!(blocking_flags(flags), libc::O_RDWR | libc::O_APPEND);
        assert_eq!(blocking_flags(libc::O_RDONLY), libc::O_RDONLY);
    }

    fn blocking_pair() -> (FdStream, UnixStream) {
        let (writer, reader) = UnixStream::pair().unwrap();
        // 安全性：fd 为有效 Unix socket，fcntl 的 F_GETFL/F_SETFL 只读写整数标志。
        let flags = unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        // 安全性：fd 为有效 Unix socket，flags 来自 F_GETFL，仅添加 O_NONBLOCK。
        assert_eq!(
            unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        // 安全性：reader 的所有权唯一转交给 OwnedFd，之后不再使用 reader。
        let owned = unsafe { OwnedFd::from_raw_fd(reader.into_raw_fd()) };
        // 安全性：fd 为有效 Unix socket，仅查询整数标志。
        assert_eq!(
            unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_GETFL) } & libc::O_NONBLOCK,
            libc::O_NONBLOCK
        );
        make_fd_blocking(owned.as_raw_fd()).unwrap();
        // 安全性：fd 为有效 Unix socket，仅查询整数标志。
        assert_eq!(
            unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_GETFL) } & libc::O_NONBLOCK,
            0
        );
        (FdStream::from_fd(owned, None), writer)
    }

    #[test]
    fn clipboard_inbound_stream_waits_for_delayed_write() {
        let (mut stream, mut writer) = blocking_pair();
        stream
            .set_timeouts(Some(Duration::from_millis(800)), Some(Duration::from_millis(800)))
            .unwrap();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            writer.write_all(b"hello").unwrap();
        });
        let mut received = [0u8; 5];
        stream.read_exact(&mut received).unwrap();
        handle.join().unwrap();
        assert_eq!(&received, b"hello");
    }

    #[test]
    fn clipboard_inbound_stream_reports_real_read_timeout() {
        let (mut stream, _writer) = blocking_pair();
        stream
            .set_timeouts(Some(Duration::from_millis(100)), Some(Duration::from_millis(100)))
            .unwrap();
        let start = Instant::now();
        let mut byte = [0u8; 1];
        let error = stream.read(&mut byte).unwrap_err();
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ));
        assert!(start.elapsed() >= Duration::from_millis(50));
    }
}
