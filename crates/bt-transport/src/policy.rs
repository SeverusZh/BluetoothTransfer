//! 跨平台可测试的蓝牙策略：Windows 入站身份解析、配对确认与保护级别。
#![cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]

use std::collections::HashSet;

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

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct HostView<'a> {
    pub(crate) bluetooth: bool,
    pub(crate) names: [Option<&'a str>; 3],
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct IdentitySource<'a> {
    pub(crate) system: Option<DeviceId>,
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
        let Some(candidate) = text.get(..length) else {
            continue;
        };
        if parse_strict_mac(candidate).is_some() {
            return Some((candidate, &text[length..]));
        }
    }
    None
}

fn parse_classic_composite_id(text: &str, local_adapter: Option<DeviceId>) -> Result<Option<DeviceId>, IdentityReject> {
    let trimmed = text.trim();
    if trimmed.starts_with("BluetoothLE#BluetoothLE") {
        return Err(IdentityReject::UnknownFormat);
    }
    let Some(rest) = trimmed.strip_prefix("Bluetooth#Bluetooth") else {
        return Ok(None);
    };
    let (local_text, rest) = split_leading_mac(rest).ok_or(IdentityReject::UnknownFormat)?;
    let local = parse_strict_mac(local_text).ok_or(IdentityReject::UnknownFormat)?;
    let Some(adapter) = local_adapter else {
        return Err(IdentityReject::LocalAddress);
    };
    if local != adapter {
        return Err(IdentityReject::LocalAddress);
    }
    let rest = rest.strip_prefix('-').ok_or(IdentityReject::UnknownFormat)?;
    let (remote_text, suffix) = split_leading_mac(rest).ok_or(IdentityReject::UnknownFormat)?;
    if !suffix.is_empty() && !suffix.starts_with('#') {
        return Err(IdentityReject::UnknownFormat);
    }
    let remote = parse_strict_mac(remote_text).ok_or(IdentityReject::UnknownFormat)?;
    if remote == local || local_adapter.is_some_and(|adapter| remote == adapter) {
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

/// 保留全部身份来源并分别校验；系统地址优先，严格整串地址仅信任明确 Bluetooth 类型，经典复合 ID 校验本机段后兜底。
pub(crate) fn resolve_sources(
    sources: &[IdentitySource<'_>],
    local_adapter: Option<DeviceId>,
) -> Result<DeviceId, IdentityReject> {
    let mut peer = None;
    let mut untrusted = None;
    for source in sources {
        if let Some(candidate) = source.system {
            let candidate = check_remote(candidate, local_adapter)?;
            merge_candidate(&mut peer, candidate, IdentityReject::SystemConflict)?;
        }
        for name in source.names.iter().flatten() {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            if name.starts_with("BluetoothLE#BluetoothLE") {
                return Err(IdentityReject::UnknownFormat);
            }
            if name.starts_with("Bluetooth#Bluetooth") {
                if let Some(candidate) = parse_classic_composite_id(name, local_adapter)? {
                    let candidate = check_remote(candidate, local_adapter)?;
                    merge_candidate(&mut peer, candidate, IdentityReject::HostConflict)?;
                }
                continue;
            }
            if source.bluetooth {
                if let Some(candidate) = parse_whole_mac(name) {
                    let candidate = check_remote(candidate, local_adapter)?;
                    merge_candidate(&mut peer, candidate, IdentityReject::HostConflict)?;
                    continue;
                }
                if looks_like_address(name) {
                    return Err(IdentityReject::UnknownFormat);
                }
            } else if let Some(candidate) = parse_whole_mac(name) {
                let candidate = check_remote(candidate, local_adapter)?;
                match untrusted {
                    Some(existing) if existing != candidate => return Err(IdentityReject::HostConflict),
                    _ => untrusted = Some(candidate),
                }
            }
        }
    }
    if let (Some(confirmed), Some(untrusted)) = (peer, untrusted) {
        if confirmed != untrusted {
            return Err(IdentityReject::HostConflict);
        }
    }
    peer.ok_or(IdentityReject::Missing)
}

/// 兼容按系统地址与主机名两组来源的调用；内部逐来源独立校验。
#[allow(dead_code)]
pub(crate) fn resolve_identity(
    system: &[DeviceId],
    hosts: &[HostView<'_>],
    local_adapter: Option<DeviceId>,
) -> Result<DeviceId, IdentityReject> {
    let mut sources = Vec::with_capacity(system.len() + hosts.len());
    for candidate in system {
        sources.push(IdentitySource {
            system: Some(*candidate),
            bluetooth: false,
            names: [None, None, None],
        });
    }
    for host in hosts {
        sources.push(IdentitySource {
            system: None,
            bluetooth: host.bluetooth,
            names: host.names,
        });
    }
    resolve_sources(&sources, local_adapter)
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PairedEnumeration {
    pub(crate) ids: HashSet<DeviceId>,
    pub(crate) unresolved: bool,
}

/// 逐条收集配对枚举结果：无效条目标记为不完整但不中止整个枚举。
pub(crate) fn collect_paired_records(items: impl IntoIterator<Item = Option<DeviceId>>) -> PairedEnumeration {
    let mut result = PairedEnumeration::default();
    for item in items {
        match item {
            Some(id) => {
                result.ids.insert(id);
            }
            None => result.unresolved = true,
        }
    }
    result
}

/// 目标精确查询：已列出则确认已配对；未列出但枚举不完整时无法判断，返回 None 进入未知策略。
pub(crate) fn target_pair_status(device: &DeviceId, enumeration: &PairedEnumeration) -> Option<bool> {
    if enumeration.ids.contains(device) {
        Some(true)
    } else if enumeration.unresolved {
        None
    } else {
        Some(false)
    }
}

/// 普通扫描降级：整体配对枚举失败时返回空集合继续发现设备，不中止扫描。
pub(crate) fn scan_paired_ids<T>(result: Result<PairedEnumeration, T>) -> HashSet<DeviceId> {
    result.map(|enumeration| enumeration.ids).unwrap_or_default()
}

/// 共享剪贴板精确查询：整体枚举失败原样返回错误，结果不完整且未命中目标时返回指定的未知错误。
pub(crate) fn query_paired_status<T>(
    device: &DeviceId,
    result: Result<PairedEnumeration, T>,
    incomplete: impl FnOnce() -> T,
) -> Result<bool, T> {
    let enumeration = result?;
    target_pair_status(device, &enumeration).ok_or_else(incomplete)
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
            &[host(false, [Some("unrelated name"), None, None])],
            Some(local),
        )
        .unwrap();
        assert_eq!(resolved, remote);

        let suspicious = resolve_identity(
            &[remote],
            &[host(false, [Some("unrelated name"), Some("AA:BB:CC:DD:EE:99"), None])],
            Some(local),
        )
        .unwrap_err();
        assert_eq!(suspicious, IdentityReject::HostConflict);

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
            IdentityReject::LocalAddress,
            "无法取得本机适配器时经典复合 ID 无法校验本机段，必须拒绝"
        );
        assert_eq!(
            resolve_identity(&[], &[host(true, [Some(classic), None, None])], Some(local)).unwrap(),
            remote,
            "Bluetooth 类型主机名携带经典复合 ID 时不得提前按未知格式拒绝"
        );
        let malformed = "Bluetooth#BluetoothAA:BB:CC:00:11:22-";
        assert_eq!(
            resolve_identity(&[], &[host(true, [Some(malformed), None, None])], Some(local)).unwrap_err(),
            IdentityReject::UnknownFormat
        );
    }

    #[test]
    fn overlapping_sources_are_validated_independently() {
        let local = mac("AA:BB:CC:00:11:22");
        let first = mac("DD:EE:FF:00:11:33");
        let second = mac("11:22:33:44:55:66");
        let overlap = "DD:EE:FF:00:11:33";
        let conflict = resolve_sources(
            &[
                IdentitySource {
                    system: Some(first),
                    bluetooth: true,
                    names: [Some(overlap), None, None],
                },
                IdentitySource {
                    system: Some(second),
                    bluetooth: true,
                    names: [Some(overlap), None, None],
                },
            ],
            Some(local),
        )
        .unwrap_err();
        assert_eq!(conflict, IdentityReject::SystemConflict);

        let source_conflict = resolve_sources(
            &[
                IdentitySource {
                    system: Some(first),
                    bluetooth: true,
                    names: [Some(overlap), None, None],
                },
                IdentitySource {
                    system: None,
                    bluetooth: true,
                    names: [Some(overlap), Some("11:22:33:44:55:66"), None],
                },
            ],
            Some(local),
        )
        .unwrap_err();
        assert_eq!(source_conflict, IdentityReject::HostConflict);

        let consistent = resolve_sources(
            &[
                IdentitySource {
                    system: Some(first),
                    bluetooth: true,
                    names: [Some(overlap), None, None],
                },
                IdentitySource {
                    system: Some(first),
                    bluetooth: false,
                    names: [Some("DD-EE-FF-00-11-33"), None, None],
                },
            ],
            Some(local),
        )
        .unwrap();
        assert_eq!(consistent, first);

        let suspicious_untrusted = resolve_sources(
            &[
                IdentitySource {
                    system: Some(first),
                    bluetooth: false,
                    names: [None, None, None],
                },
                IdentitySource {
                    system: None,
                    bluetooth: false,
                    names: [Some("11:22:33:44:55:66"), None, None],
                },
            ],
            Some(local),
        )
        .unwrap_err();
        assert_eq!(suspicious_untrusted, IdentityReject::HostConflict);
    }

    #[test]
    fn composite_id_forgery_and_boundaries_are_rejected() {
        let local = mac("AA:BB:CC:00:11:22");
        let remote = mac("DD:EE:FF:00:11:33");
        assert_eq!(
            resolve_identity(
                &[],
                &[host(
                    false,
                    [
                        Some("Bluetooth#BluetoothAA:BB:CC:00:11:22-DD:EE:FF:00:11:33"),
                        None,
                        None,
                    ]
                )],
                Some(local)
            )
            .unwrap(),
            remote
        );
        assert_eq!(
            resolve_identity(
                &[],
                &[host(
                    false,
                    [
                        Some("Bluetooth#BluetoothAA:BB:CC:00:11:22-DD:EE:FF:00:11:33x"),
                        None,
                        None,
                    ]
                )],
                Some(local)
            )
            .unwrap_err(),
            IdentityReject::UnknownFormat
        );
        assert_eq!(
            resolve_identity(
                &[],
                &[host(
                    false,
                    [
                        Some("Bluetooth#BluetoothDD:EE:FF:00:11:33-AA:BB:CC:00:11:22"),
                        None,
                        None,
                    ]
                )],
                Some(local)
            )
            .unwrap_err(),
            IdentityReject::LocalAddress
        );
        assert_eq!(
            resolve_identity(
                &[],
                &[host(
                    false,
                    [
                        Some("Bluetooth#BluetoothAA:BB:CC:00:11:22-00:00:00:00:00:00"),
                        None,
                        None,
                    ]
                )],
                Some(local)
            )
            .unwrap_err(),
            IdentityReject::UnknownFormat
        );
    }

    #[test]
    fn compact_composite_segments_are_accepted_without_loosening_rejection() {
        let local = mac("AA:BB:CC:00:11:22");
        let remote = mac("DD:EE:FF:00:11:33");
        let compact = "Bluetooth#BluetoothAABBCC001122-DDEEFF001133";
        assert_eq!(
            resolve_identity(&[], &[host(false, [Some(compact), None, None])], Some(local)).unwrap(),
            remote
        );
        let compact_with_suffix = "Bluetooth#BluetoothAABBCC001122-DDEEFF001133#RFCOMM:00000000";
        assert_eq!(
            resolve_identity(&[], &[host(true, [Some(compact_with_suffix), None, None])], Some(local)).unwrap(),
            remote
        );
        let wrong_compact_local = "Bluetooth#Bluetooth112233445566-DDEEFF001133";
        assert_eq!(
            resolve_identity(
                &[],
                &[host(false, [Some(wrong_compact_local), None, None])],
                Some(local)
            )
            .unwrap_err(),
            IdentityReject::LocalAddress
        );
        let self_compact = "Bluetooth#BluetoothAABBCC001122-AABBCC001122";
        assert_eq!(
            resolve_identity(&[], &[host(false, [Some(self_compact), None, None])], Some(local)).unwrap_err(),
            IdentityReject::LocalAddress
        );
        let missing_remote = "Bluetooth#BluetoothAABBCC001122-";
        assert_eq!(
            resolve_identity(&[], &[host(false, [Some(missing_remote), None, None])], Some(local)).unwrap_err(),
            IdentityReject::UnknownFormat
        );
        let no_local_adapter = resolve_identity(&[], &[host(false, [Some(compact), None, None])], None).unwrap_err();
        assert_eq!(no_local_adapter, IdentityReject::LocalAddress);
    }

    #[test]
    fn partial_pairing_enumeration_does_not_break_scan_but_keeps_target_unknown() {
        let peer = mac("DD:EE:FF:00:11:33");
        let other = mac("11:22:33:44:55:66");
        let collected = collect_paired_records([Some(peer), None, Some(other)]);
        assert!(collected.ids.contains(&peer));
        assert!(collected.ids.contains(&other));
        assert!(collected.unresolved);
        assert_eq!(target_pair_status(&peer, &collected), Some(true));
        assert_eq!(target_pair_status(&other, &collected), Some(true));
        assert_eq!(target_pair_status(&mac("AA:BB:CC:00:11:22"), &collected), None);

        let complete = collect_paired_records([Some(peer)]);
        assert!(!complete.unresolved);
        assert_eq!(target_pair_status(&peer, &complete), Some(true));
        assert_eq!(target_pair_status(&other, &complete), Some(false));

        let broken = collect_paired_records([None, None]);
        assert!(broken.ids.is_empty());
        assert!(broken.unresolved);
        assert_eq!(target_pair_status(&peer, &broken), None);

        assert!(
            scan_paired_ids::<()>(Err(())).is_empty(),
            "普通扫描整体枚举失败应降级为空集"
        );
        assert!(scan_paired_ids(Ok::<_, ()>(collected.clone())).contains(&peer));
        assert_eq!(
            query_paired_status::<()>(&peer, Err(()), || ()),
            Err(()),
            "目标查询整体枚举失败必须返回错误进入 Unknown"
        );
        assert_eq!(
            query_paired_status::<()>(&mac("AA:BB:CC:00:11:22"), Ok(collected), || ()),
            Err(()),
            "目标查询不完整未命中必须返回错误进入 Unknown"
        );
        assert_eq!(
            query_paired_status::<()>(&other, Ok(complete.clone()), || ()),
            Ok(false)
        );
        assert_eq!(query_paired_status::<()>(&peer, Ok(complete), || ()), Ok(true));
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
