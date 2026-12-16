use std::sync::Arc;

use bt_core::{BtError, BtErrorKind};
use windows::core::HRESULT;
use windows::Networking::Sockets::SocketProtectionLevel;

pub(super) type AcceptDiagnostics = Arc<dyn Fn(BtError) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AcceptStage {
    SocketAccess,
    Identity,
    Pairing,
    Protection,
    ThreadStart,
}

impl AcceptStage {
    fn label(self) -> &'static str {
        match self {
            Self::SocketAccess => "socket 访问",
            Self::Identity => "身份无法确认",
            Self::Pairing => "系统配对状态",
            Self::Protection => "认证加密",
            Self::ThreadStart => "线程启动",
        }
    }

    fn kind(self) -> BtErrorKind {
        match self {
            Self::SocketAccess => BtErrorKind::Io,
            Self::Identity | Self::Pairing | Self::Protection => BtErrorKind::Permission,
            Self::ThreadStart => BtErrorKind::Internal,
        }
    }
}

pub(super) fn clipboard_accept_error(stage: AcceptStage, detail: Option<String>) -> BtError {
    let message = match detail {
        Some(detail) if !detail.is_empty() => {
            format!("WinRT 连接失败：{}（{detail}）", stage.label())
        }
        _ => format!("WinRT 连接失败：{}", stage.label()),
    };
    BtError::new(stage.kind(), message)
}

pub(super) fn emit(diagnostics: Option<&AcceptDiagnostics>, error: BtError) {
    if let Some(diagnostics) = diagnostics {
        diagnostics(error);
    }
}

pub(super) fn hresult_detail(code: HRESULT) -> String {
    format!("HRESULT 0x{:08X}", code.0 as u32)
}

pub(super) fn io_error_detail(error: &std::io::Error) -> String {
    match error.raw_os_error() {
        Some(code) => format!("OS 错误码 {code}"),
        None => format!("IO 类别 {:?}", error.kind()),
    }
}

pub(super) fn protection_category(level: SocketProtectionLevel) -> &'static str {
    if level == SocketProtectionLevel::BluetoothEncryptionWithAuthentication {
        "蓝牙认证加密"
    } else if level == SocketProtectionLevel::BluetoothEncryptionAllowNullAuthentication {
        "蓝牙加密未认证"
    } else if level == SocketProtectionLevel::PlainSocket {
        "明文"
    } else {
        "非蓝牙认证加密"
    }
}

pub(super) fn connect_stage_error(stage: &str, method: &str, error: windows::core::Error) -> BtError {
    BtError::new(
        BtErrorKind::Io,
        format!("WinRT 连接失败：{stage}（{method}，{}）", hresult_detail(error.code())),
    )
}

pub(super) fn connect_thread_error(error: &std::io::Error) -> BtError {
    BtError::new(
        BtErrorKind::Internal,
        format!("WinRT 连接失败：连接线程启动（{}）", io_error_detail(error)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_diagnostics_keep_only_stage_and_category() {
        let socket = clipboard_accept_error(
            AcceptStage::SocketAccess,
            Some(hresult_detail(HRESULT(0x8007_0005u32 as i32))),
        );
        assert_eq!(socket.kind(), BtErrorKind::Io);
        assert_eq!(socket.message(), "WinRT 连接失败：socket 访问（HRESULT 0x80070005）");

        let identity = clipboard_accept_error(AcceptStage::Identity, None);
        assert_eq!(identity.kind(), BtErrorKind::Permission);
        assert_eq!(identity.message(), "WinRT 连接失败：身份无法确认");

        let thread = clipboard_accept_error(
            AcceptStage::ThreadStart,
            Some(io_error_detail(&std::io::Error::from_raw_os_error(1450))),
        );
        assert_eq!(thread.kind(), BtErrorKind::Internal);
        assert_eq!(thread.message(), "WinRT 连接失败：线程启动（OS 错误码 1450）");

        let protection = clipboard_accept_error(
            AcceptStage::Protection,
            Some(format!(
                "实际保护级别 {}",
                protection_category(SocketProtectionLevel::PlainSocket)
            )),
        );
        assert_eq!(protection.message(), "WinRT 连接失败：认证加密（实际保护级别 明文）");

        let secret = std::io::Error::other("AA:BB:CC:DD:EE:FF");
        assert!(!io_error_detail(&secret).contains("AA:BB"));
        assert!(!connect_thread_error(&secret).message().contains("AA:BB"));
    }

    #[test]
    fn connect_errors_preserve_stage_method_and_hresult() {
        let error = connect_stage_error(
            "服务发现",
            "GetRfcommServicesForIdWithCacheModeAsync",
            windows::core::Error::from_hresult(HRESULT(0x8007_0005u32 as i32)),
        );
        assert_eq!(error.kind(), BtErrorKind::Io);
        assert_eq!(
            error.message(),
            "WinRT 连接失败：服务发现（GetRfcommServicesForIdWithCacheModeAsync，HRESULT 0x80070005）"
        );
    }
}
