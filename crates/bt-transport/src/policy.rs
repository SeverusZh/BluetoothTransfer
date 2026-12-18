//! 跨平台可测试的蓝牙策略：Windows 入站身份解析、配对确认与保护级别。
#![cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]

use bt_core::{DeviceId, ProtectionLevel};

use crate::{PairAnswer, PairPromptKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdentityReject {
    Missing,
    SystemConflict,
    HostConflict,
    LocalAddress,
    UnknownFormat,
}

impl IdentityReject {
    pub(crate) const fn detail(self) -> &'static str {
        match self {
            Self::Missing => "未找到对端身份",
            Self::SystemConflict => "系统地址来源冲突",
            Self::HostConflict => "主机名地址来源冲突",
            Self::LocalAddress => "地址指向本机或本机段不匹配",
            Self::UnknownFormat => "地址格式未知",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct HostView<'a> {
    pub(crate) bluetooth: bool,
    pub(crate) names: [Option<&'a str>; 3],
}

fn parse_strict_mac(text: &str) -> Option<DeviceId> {
    let bytes = text.as_bytes();
    let valid = match bytes.len() {
        17 => {
            let separator = bytes[2];
            if separator != b':' && separator != b'-' {
                return None;
            }
            bytes.iter().enumerate().all(|(index, byte)| {
                if index % 3 == 2 {
                    *byte == separator
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
        }
        12 => bytes.iter().all(|byte| byte.is_ascii_hexdigit()),
        _ => false,
    };
    if !valid {
        return None;
    }
    DeviceId::parse(text).ok().filter(|id| valid_peer(*id))
}

fn valid_peer(id: DeviceId) -> bool {
    id.as_bytes() != &[0u8; 6] && id.as_bytes() != &[0xFFu8; 6]
}

fn parse_whole_mac(text: &str) -> Option<DeviceId> {
    let trimmed = text.trim();
    if let Some(id) = parse_strict_mac(trimmed) {
        return Some(id);
    }
    trimmed
        .strip_prefix('(')
        .and_then(|rest| rest.strip_suffix(')'))
        .and_then(parse_strict_mac)
}

fn split_leading_mac(text: &str) -> Option<(&str, &str)> {
    for length in [17usize, 12usize] {
        let candidate = text.get(..length)?;
        if parse_strict_mac(candidate).is_some() {
            return Some((candidate, &text[length..]));
        }
    }
    None
}

fn parse_classic_composite_id(text: &str, local_adapter: DeviceId) -> Result<Option<DeviceId>, IdentityReject> {
    let trimmed = text.trim();
    if trimmed.starts_with("BluetoothLE#BluetoothLE") {
        return Err(IdentityReject::UnknownFormat);
    }
    let Some(rest) = trimmed.strip_prefix("Bluetooth#Bluetooth") else {
        return Ok(None);
    };
    let (local_text, rest) = split_leading_mac(rest).ok_or(IdentityReject::UnknownFormat)?;
    let local = parse_strict_mac(local_text).ok_or(IdentityReject::UnknownFormat)?;
    if local != local_adapter {
        return Err(IdentityReject::LocalAddress);
    }
    let rest = rest.strip_prefix('-').ok_or(IdentityReject::UnknownFormat)?;
    let (remote_text, suffix) = split_leading_mac(rest).ok_or(IdentityReject::UnknownFormat)?;
    if !suffix.is_empty() && !suffix.starts_with('#') {
        return Err(IdentityReject::UnknownFormat);
    }
    let remote = parse_strict_mac(remote_text).ok_or(IdentityReject::UnknownFormat)?;
    if remote == local || remote == local_adapter {
        return Err(IdentityReject::LocalAddress);
    }
    Ok(Some(remote))
}

fn looks_like_address(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.starts_with("Bluetooth#") || trimmed.starts_with("BluetoothLE#") {
        return true;
    }
    if trimmed.contains(':') || trimmed.contains('-') {
        return trimmed.chars().filter(|ch| ch.is_ascii_hexdigit()).count() >= 8;
    }
    trimmed.len() >= 8 && trimmed.chars().all(|ch| ch.is_ascii_hexdigit())
}

fn merge_candidate(
    peer: &mut Option<DeviceId>,
    candidate: DeviceId,
    conflict: IdentityReject,
) -> Result<(), IdentityReject> {
    match *peer {
        Some(existing) if existing != candidate => Err(conflict),
        _ => {
            *peer = Some(candidate);
            Ok(())
        }
    }
}

fn check_remote(candidate: DeviceId, local: Option<DeviceId>) -> Result<DeviceId, IdentityReject> {
    if local.is_some_and(|local| candidate == local) {
        return Err(IdentityReject::LocalAddress);
    }
    Ok(candidate)
}

/// 优先采用套接字系统地址；仅 Bluetooth 类型主机名接受严格整串地址，经典复合 ID 校验本机段后兜底。
pub(crate) fn resolve_identity(
    system: &[DeviceId],
    hosts: &[HostView<'_>],
    local_adapter: Option<DeviceId>,
) -> Result<DeviceId, IdentityReject> {
    let mut peer = None;
    for candidate in system {
        let candidate = check_remote(*candidate, local_adapter)?;
        merge_candidate(&mut peer, candidate, IdentityReject::SystemConflict)?;
    }
    for host in hosts {
        for name in host.names.iter().flatten() {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            if host.bluetooth {
                if let Some(candidate) = parse_whole_mac(name) {
                    let candidate = check_remote(candidate, local_adapter)?;
                    merge_candidate(&mut peer, candidate, IdentityReject::HostConflict)?;
                    continue;
                }
                if looks_like_address(name) {
                    return Err(IdentityReject::UnknownFormat);
                }
            }
            if name.starts_with("Bluetooth#Bluetooth") || name.starts_with("BluetoothLE#BluetoothLE") {
                let local = local_adapter.ok_or(IdentityReject::LocalAddress)?;
                if let Some(candidate) = parse_classic_composite_id(name, local)? {
                    let candidate = check_remote(candidate, local_adapter)?;
                    merge_candidate(&mut peer, candidate, IdentityReject::HostConflict)?;
                }
            }
        }
    }
    peer.ok_or(IdentityReject::Missing)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowsClipboardProtection {
    EncryptedAuthenticated,
}

/// Windows 剪贴板通道始终要求认证加密，拒绝明文与未认证降级。
pub(crate) fn windows_clipboard_protection(requested: ProtectionLevel) -> Result<WindowsClipboardProtection, ()> {
    match requested {
        ProtectionLevel::Plain => Err(()),
        ProtectionLevel::Auto | ProtectionLevel::Encrypt => Ok(WindowsClipboardProtection::EncryptedAuthenticated),
    }
}

/// ConfirmPinMatch/DisplayPin 只接受用户明确选择的 Accept，不接受 PIN 文本作为确认。
pub(crate) fn accepts_confirmation(answer: &PairAnswer) -> bool {
    matches!(answer, PairAnswer::Accept)
}

pub(crate) fn parse_six_digit_passkey(text: &str) -> Option<u32> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 6 || !trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<u32>().ok().filter(|value| *value <= 999_999)
}

pub(crate) fn passkey_prompt_kind(passkey: Option<u32>) -> Option<PairPromptKind> {
    passkey.map(PairPromptKind::Passkey)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mac(text: &str) -> DeviceId {
        DeviceId::parse(text).unwrap()
    }

    fn host<'a>(bluetooth: bool, names: [Option<&'a str>; 3]) -> HostView<'a> {
        HostView { bluetooth, names }
    }

    #[test]
    fn system_address_wins_and_conflicts_are_rejected() {
        let local = mac("AA:BB:CC:00:11:22");
        let remote = mac("DD:EE:FF:00:11:33");
        let resolved = resolve_identity(
            &[remote],
            &[host(false, [Some("unrelated name"), Some("AA:BB:CC:DD:EE:99"), None])],
            Some(local),
        )
        .unwrap();
        assert_eq!(resolved, remote);

        let conflict = resolve_identity(&[remote, mac("11:22:33:44:55:66")], &[], Some(local)).unwrap_err();
        assert_eq!(conflict, IdentityReject::SystemConflict);

        let host_conflict = resolve_identity(
            &[remote],
            &[host(true, [Some("11:22:33:44:55:66"), None, None])],
            Some(local),
        )
        .unwrap_err();
        assert_eq!(host_conflict, IdentityReject::HostConflict);
    }

    #[test]
    fn strict_whole_address_requires_explicit_bluetooth_type() {
        let local = mac("AA:BB:CC:00:11:22");
        let remote = mac("DD:EE:FF:00:11:33");
        assert_eq!(
            resolve_identity(&[], &[host(true, [Some("DD:EE:FF:00:11:33"), None, None])], Some(local)).unwrap(),
            remote
        );
        assert_eq!(
            resolve_identity(
                &[],
                &[host(true, [Some("(DD:EE:FF:00:11:33)"), None, None])],
                Some(local)
            )
            .unwrap(),
            remote
        );
        assert_eq!(
            resolve_identity(
                &[],
                &[host(false, [Some("DD:EE:FF:00:11:33"), None, None])],
                Some(local)
            )
            .unwrap_err(),
            IdentityReject::Missing
        );
        for rejected in [
            "prefix DD:EE:FF:00:11:33 suffix",
            "Device (DD:EE:FF:00:11:33)",
            "DD:EE:FF:00:11",
            "DD-EE:FF:00:11:33",
            "DD:EE:FF:00:11:33 extra",
        ] {
            let error = resolve_identity(&[], &[host(true, [Some(rejected), None, None])], Some(local)).unwrap_err();
            assert_eq!(error, IdentityReject::UnknownFormat, "{rejected}");
        }
    }

    #[test]
    fn classic_composite_id_requires_matching_local_segment() {
        let local = mac("AA:BB:CC:00:11:22");
        let remote = mac("DD:EE:FF:00:11:33");
        let classic = "Bluetooth#BluetoothAA:BB:CC:00:11:22-DD:EE:FF:00:11:33#RFCOMM:00000000:{00001105-0000-1000-8000-00805f9b34fb}";
        assert_eq!(
            resolve_identity(&[], &[host(false, [Some("Device"), Some(classic), None])], Some(local)).unwrap(),
            remote
        );
        let wrong_local = "Bluetooth#Bluetooth00:11:22:33:44:55-DD:EE:FF:00:11:33";
        assert_eq!(
            resolve_identity(&[], &[host(false, [Some(wrong_local), None, None])], Some(local)).unwrap_err(),
            IdentityReject::LocalAddress
        );
        let le = "BluetoothLE#BluetoothLEAA:BB:CC:00:11:22-DD:EE:FF:00:11:33";
        assert_eq!(
            resolve_identity(&[], &[host(true, [Some(le), None, None])], Some(local)).unwrap_err(),
            IdentityReject::UnknownFormat
        );
        let self_target = "Bluetooth#BluetoothAA:BB:CC:00:11:22-AA:BB:CC:00:11:22";
        assert_eq!(
            resolve_identity(&[], &[host(false, [Some(self_target), None, None])], Some(local)).unwrap_err(),
            IdentityReject::LocalAddress
        );
        assert_eq!(
            resolve_identity(&[], &[host(false, [Some(classic), None, None])], None).unwrap_err(),
            IdentityReject::LocalAddress
        );
    }

    #[test]
    fn identity_rejections_never_expose_addresses() {
        for reject in [
            IdentityReject::Missing,
            IdentityReject::SystemConflict,
            IdentityReject::HostConflict,
            IdentityReject::LocalAddress,
            IdentityReject::UnknownFormat,
        ] {
            assert!(!reject.detail().contains("DD:EE"));
            assert!(!reject.detail().contains("AA:BB"));
        }
        let error = resolve_identity(
            &[mac("DD:EE:FF:00:11:33")],
            &[host(true, [Some("11:22:33:44:55:66"), None, None])],
            Some(mac("AA:BB:CC:00:11:22")),
        )
        .unwrap_err();
        assert!(!error.detail().contains("DD:EE"));
    }

    #[test]
    fn passkey_policy_requires_explicit_accept_and_six_digit_code() {
        assert!(accepts_confirmation(&PairAnswer::Accept));
        assert!(!accepts_confirmation(&PairAnswer::Reject));
        assert!(!accepts_confirmation(&PairAnswer::Pin("123456".to_string())));
        assert_eq!(parse_six_digit_passkey("012345"), Some(12345));
        assert_eq!(parse_six_digit_passkey("123456"), Some(123456));
        for bad in ["", "1234567", "12ab56", "-12345", " 12 345"] {
            assert_eq!(parse_six_digit_passkey(bad), None, "{bad}");
        }
        assert_eq!(passkey_prompt_kind(Some(7)), Some(PairPromptKind::Passkey(7)));
        assert_eq!(passkey_prompt_kind(None), None);
    }

    #[test]
    fn windows_clipboard_protection_is_fail_closed() {
        assert!(windows_clipboard_protection(ProtectionLevel::Plain).is_err());
        assert_eq!(
            windows_clipboard_protection(ProtectionLevel::Auto).unwrap(),
            WindowsClipboardProtection::EncryptedAuthenticated
        );
        assert_eq!(
            windows_clipboard_protection(ProtectionLevel::Encrypt).unwrap(),
            WindowsClipboardProtection::EncryptedAuthenticated
        );
    }
}
