//! 蓝牙传输抽象层。
//!
//! Linux 走 BlueZ D-Bus 加 AF_BLUETOOTH RFCOMM，Windows 走 WinRT RFCOMM 与配对代理；
//! 两侧共用本 crate 的 trait，引擎与上层不感知平台差异。

pub mod mock;
pub(crate) mod policy;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "windows")]
pub mod windows;

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bt_core::{BtError, Channel, DeviceId, ProtectionLevel};

pub type TransportResult<T> = Result<T, BtError>;

/// 服务端接受连接后的回调类型。
pub type AcceptHandler = Arc<dyn Fn(Box<dyn TransportStream>) + Send + Sync>;

/// 配对交互类型，与上层 DTO 解耦。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairPromptKind {
    Pin,
    Confirm,
    Passkey(u32),
}

/// 单个配对请求的唯一取消令牌，供传输层与后端在登记前锁存早取消。
#[derive(Debug, Clone)]
pub struct PairRequestToken {
    id: u64,
    canceled: Arc<AtomicBool>,
}

impl PairRequestToken {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::SeqCst),
            canceled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn cancel(&self) {
        self.canceled.store(true, Ordering::SeqCst);
    }

    pub fn is_canceled(&self) -> bool {
        self.canceled.load(Ordering::SeqCst)
    }
}

impl Default for PairRequestToken {
    fn default() -> Self {
        Self::new()
    }
}

impl PartialEq for PairRequestToken {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for PairRequestToken {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairPrompt {
    pub device: DeviceId,
    pub kind: PairPromptKind,
    /// 是否由主动 `pair()` 操作触发；被动入站请求为 `false`。
    pub active_pairing: bool,
    pub request: PairRequestToken,
}

/// 配对交互应答：确认接受、拒绝，或携带用户输入的 PIN。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairAnswer {
    Accept,
    Reject,
    Pin(String),
}

impl PairAnswer {
    pub fn accepted(&self) -> bool {
        !matches!(self, Self::Reject)
    }

    pub fn pin(&self) -> Option<&str> {
        match self {
            Self::Pin(pin) => Some(pin),
            _ => None,
        }
    }
}

/// 配对交互回调：返回应答；PIN 类请求必须回填 PIN。
pub type PromptHandler = Arc<dyn Fn(PairPrompt) -> PairAnswer + Send + Sync>;

/// 系统配对 Agent 取消当前交互时的通知回调，携带被取消请求的唯一令牌。
pub type PromptCancelHandler = Arc<dyn Fn(PairRequestToken) + Send + Sync>;

/// 扫描结果条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredDevice {
    pub id: DeviceId,
    pub name: String,
    pub rssi: Option<i16>,
    pub paired: bool,
    pub connected: bool,
    pub channels: Vec<Channel>,
}

/// 已建立的 RFCOMM 字节流，带超时与关闭语义。
pub trait TransportStream: Read + Write + Send {
    fn set_timeouts(&mut self, read: Option<Duration>, write: Option<Duration>) -> TransportResult<()>;

    fn peer(&self) -> Option<DeviceId>;

    fn close_stream(&mut self) -> TransportResult<()>;

    /// 返回可跨线程调用的中断句柄；停止共享时用它唤醒阻塞中的读写。
    fn interrupt_handle(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        None
    }
}

/// 设备发现。
pub trait Discovery: Send + Sync {
    fn start_scan(&self, duration: Option<Duration>) -> TransportResult<()>;

    fn cancel_scan(&self) -> TransportResult<()>;

    fn devices(&self) -> Vec<DiscoveredDevice>;

    /// 本机蓝牙适配器地址；平台不支持或适配器不可用时返回 `None`。
    fn local_address(&self) -> Option<DeviceId> {
        None
    }

    /// 实时查询设备配对状态：`Ok(true)` 已配对、`Ok(false)` 明确未配对，`Err` 视为未知。
    ///
    /// 默认实现读取扫描快照，平台实现应覆盖为系统实时查询。
    fn query_paired(&self, device: &DeviceId) -> TransportResult<bool> {
        Ok(self
            .devices()
            .into_iter()
            .any(|entry| entry.id == *device && entry.paired))
    }

    /// 兼容布尔查询；查询失败按未配对处理，权限敏感路径应直接使用 `query_paired`。
    fn is_paired(&self, device: &DeviceId) -> bool {
        self.query_paired(device).unwrap_or(false)
    }
}

/// 配对与配对交互应答。
pub trait Pairing: Send + Sync {
    fn pair(&self, device: &DeviceId) -> TransportResult<()>;

    /// 应答当前挂起的配对交互。
    fn answer(&self, accept: bool) -> TransportResult<()>;

    fn unpair(&self, device: &DeviceId) -> TransportResult<()>;

    fn set_prompt_handler(&self, handler: Option<PromptHandler>);

    /// 安装当前配对交互被系统取消时的通知；默认平台忽略。
    fn set_prompt_cancel_handler(&self, _handler: Option<PromptCancelHandler>) {}
}

/// 连接选项：保护级别与连接超时；平台按能力实现，不支持时退化为默认连接。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceOptions {
    pub protection: ProtectionLevel,
    pub timeout: Option<Duration>,
}

impl Default for ServiceOptions {
    fn default() -> Self {
        Self {
            protection: ProtectionLevel::Auto,
            timeout: None,
        }
    }
}

/// RFCOMM 客户端连接。
pub trait RfcommConnector: Send + Sync {
    fn connect_channel(&self, device: &DeviceId, channel: u8) -> TransportResult<Box<dyn TransportStream>>;

    /// 按 SDP 服务 UUID 连接，跨平台推荐路径。
    fn connect_service(&self, device: &DeviceId, uuid: &str) -> TransportResult<Box<dyn TransportStream>>;

    /// 带保护级别与超时的服务连接；默认实现忽略选项。
    fn connect_service_with_options(
        &self,
        device: &DeviceId,
        uuid: &str,
        _options: ServiceOptions,
    ) -> TransportResult<Box<dyn TransportStream>> {
        self.connect_service(device, uuid)
    }

    /// 查询服务对应的 RFCOMM 通道号。
    fn find_service(&self, device: &DeviceId, uuid: &str) -> TransportResult<Option<u8>>;
}

/// RFCOMM 服务端广播。
pub trait RfcommService: Send + Sync {
    /// 开始监听并返回实际通道号。
    fn start(&self, uuid: &str, handler: AcceptHandler) -> TransportResult<u8>;

    /// 开始监听并通过回调上报接受连接路径上的脱敏失败；默认忽略诊断回调。
    fn start_with_diagnostics(
        &self,
        uuid: &str,
        handler: AcceptHandler,
        _on_error: Arc<dyn Fn(BtError) + Send + Sync>,
    ) -> TransportResult<u8> {
        self.start(uuid, handler)
    }

    fn stop(&self) -> TransportResult<()>;

    fn is_listening(&self) -> bool;

    fn channel(&self) -> Option<u8>;
}

/// 平台适配器需要同时具备四类能力。
pub trait BluetoothTransport: Discovery + Pairing + RfcommConnector + RfcommService {}

impl<T> BluetoothTransport for T where T: Discovery + Pairing + RfcommConnector + RfcommService {}

/// 标准 OPP 服务的常用 RFCOMM 通道号，仅作 SDP 不可用时的回退。
pub const OPP_FALLBACK_CHANNEL: u8 = 10;

/// 标准 OPP 服务 UUID。
pub const OPP_SERVICE_UUID: &str = "00001105-0000-1000-8000-00805F9B34FB";

/// 剪贴板同步服务 UUID。
pub const CLIPBOARD_UUID: &str = "5F65F395-0990-4E48-888B-624C49D8F952";

/// 创建独立的剪贴板传输实例。
///
/// Linux 不注册配对 Agent 并使用独立 D-Bus 连接与对象路径，不影响普通接收服务；
/// 剪贴板实例的连接与服务端校验要求系统配对及认证加密。
pub fn clipboard_transport() -> Result<Arc<dyn BluetoothTransport>, BtError> {
    #[cfg(target_os = "linux")]
    {
        let transport = linux::BlueZTransport::connect_clipboard()?;
        Ok(Arc::new(transport))
    }
    #[cfg(target_os = "windows")]
    {
        let transport = windows::WinRtTransport::new_clipboard()?;
        Ok(Arc::new(transport))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        Err(BtError::unsupported("当前平台没有蓝牙剪贴板传输实现"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(text: &str, paired: bool) -> DiscoveredDevice {
        DiscoveredDevice {
            id: DeviceId::parse(text).unwrap(),
            name: text.to_string(),
            rssi: None,
            paired,
            connected: false,
            channels: vec![Channel::Opp],
        }
    }

    #[test]
    fn clipboard_uuid_matches_contract() {
        assert_eq!(CLIPBOARD_UUID, "5F65F395-0990-4E48-888B-624C49D8F952");
        assert_eq!(CLIPBOARD_UUID.len(), 36);
    }

    #[test]
    fn default_is_paired_uses_scan_snapshot() {
        let paired = DeviceId::parse("AA:BB:CC:DD:EE:01").unwrap();
        let unpaired = DeviceId::parse("AA:BB:CC:DD:EE:02").unwrap();
        let unknown = DeviceId::parse("AA:BB:CC:DD:EE:03").unwrap();
        let transport = mock::MockTransport::new(vec![
            device("AA:BB:CC:DD:EE:01", true),
            device("AA:BB:CC:DD:EE:02", false),
        ]);
        assert!(Discovery::is_paired(&transport, &paired));
        assert!(!Discovery::is_paired(&transport, &unpaired));
        assert!(!Discovery::is_paired(&transport, &unknown));
    }
}
