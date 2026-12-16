use bt_core::{BtError, DeviceId};
use std::future::{Future, IntoFuture};
use std::time::Instant;

use windows::Devices::Bluetooth::BluetoothDevice;
use windows::Networking::Sockets::StreamSocketInformation;
use windows::Networking::{HostName, HostNameType};

use super::diagnostics::{clipboard_accept_error, hresult_detail, AcceptStage};
use super::u64_to_device_id;

const WINDOWS_BLUETOOTH_PREFIXES: [&str; 2] = ["Bluetooth#Bluetooth", "BluetoothLE#BluetoothLE"];

fn parse_windows_device_id(text: &str) -> Option<DeviceId> {
    let trimmed = text.trim();
    for prefix in WINDOWS_BLUETOOTH_PREFIXES {
        let Some(rest) = trimmed.strip_prefix(prefix) else {
            continue;
        };
        let Some((local_text, rest)) = split_leading_mac(rest) else {
            continue;
        };
        let Some(rest) = rest.strip_prefix('-') else {
            continue;
        };
        let Some((remote_text, suffix)) = split_leading_mac(rest) else {
            continue;
        };
        if !suffix.is_empty() && !suffix.starts_with('#') {
            continue;
        }
        let Some(local) = parse_strict_mac(local_text) else {
            continue;
        };
        let Some(remote) = parse_strict_mac(remote_text) else {
            continue;
        };
        if valid_peer(local).is_some() {
            if let Some(remote) = valid_peer(remote) {
                return Some(remote);
            }
        }
    }
    None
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
    DeviceId::parse(text).ok()
}

fn valid_peer(id: DeviceId) -> Option<DeviceId> {
    (id != DeviceId::from_bytes([0u8; 6])).then_some(id)
}

fn parse_host_address(text: &str) -> Option<DeviceId> {
    let trimmed = text.trim();
    if let Some(id) = parse_strict_mac(trimmed) {
        return valid_peer(id);
    }
    if let Some(inner) = trimmed.strip_prefix('(').and_then(|rest| rest.strip_suffix(')')) {
        return parse_strict_mac(inner).and_then(valid_peer);
    }
    parse_windows_device_id(trimmed)
}

pub(super) fn socket_peer_from_information(
    information: &StreamSocketInformation,
    deadline: Instant,
) -> Result<DeviceId, BtError> {
    let mut access_error = None;
    let remote_address = match information.RemoteAddress() {
        Ok(host) => Some(host),
        Err(error) => {
            access_error = Some(error.code());
            None
        }
    };
    let remote_host = match information.RemoteHostName() {
        Ok(host) => Some(host),
        Err(error) => {
            if access_error.is_none() {
                access_error = Some(error.code());
            }
            None
        }
    };
    if remote_address.is_none() && remote_host.is_none() {
        return Err(clipboard_accept_error(
            AcceptStage::SocketAccess,
            access_error.map(hresult_detail),
        ));
    }
    let mut peer = None;
    let mut lookup_detail = None;
    let mut first_names = None;
    if let Some(host) = remote_address.as_ref() {
        let names = host_names(host);
        let bluetooth = host.Type().ok() == Some(HostNameType::Bluetooth);
        let system = resolve_system_peer(host, deadline, &mut lookup_detail)?;
        if let Some(id) = system {
            merge_peer(&mut peer, id)?;
        }
        merge_host_names(&mut peer, bluetooth || system.is_some(), &names)?;
        first_names = Some(names);
    }
    if let Some(host) = remote_host.as_ref() {
        let names = host_names(host);
        let duplicate = first_names.as_ref().is_some_and(|first| same_names(first, &names));
        let system = if !duplicate && peer.is_none() {
            let system = resolve_system_peer(host, deadline, &mut lookup_detail)?;
            if let Some(id) = system {
                merge_peer(&mut peer, id)?;
            }
            system
        } else {
            None
        };
        let bluetooth = host.Type().ok() == Some(HostNameType::Bluetooth);
        merge_host_names(&mut peer, bluetooth || system.is_some(), &names)?;
    }
    peer.ok_or_else(|| clipboard_accept_error(AcceptStage::Identity, lookup_detail))
}

fn resolve_system_peer(
    host: &HostName,
    deadline: Instant,
    lookup_detail: &mut Option<String>,
) -> Result<Option<DeviceId>, BtError> {
    let operation = match BluetoothDevice::FromHostNameAsync(host) {
        Ok(operation) => operation,
        Err(error) => {
            *lookup_detail = Some(hresult_detail(error.code()));
            return Ok(None);
        }
    };
    let cancel = operation.clone();
    let Some(result) = await_identity(
        operation.into_future(),
        || {
            let _ = cancel.Cancel();
        },
        deadline,
    )?
    else {
        return Err(clipboard_accept_error(AcceptStage::Identity, Some("超时".to_string())));
    };
    let device = match result {
        Ok(device) => device,
        Err(error) => {
            *lookup_detail = Some(hresult_detail(error.code()));
            return Ok(None);
        }
    };
    match device.BluetoothAddress() {
        Ok(address) => Ok(valid_peer(u64_to_device_id(address))),
        Err(error) => {
            *lookup_detail = Some(hresult_detail(error.code()));
            Ok(None)
        }
    }
}

fn await_identity<T, F, C>(future: F, cancel: C, deadline: Instant) -> Result<Option<windows::core::Result<T>>, BtError>
where
    F: Future<Output = windows::core::Result<T>>,
    C: FnOnce(),
{
    super::clipboard::await_winrt(future, cancel, deadline)
        .map_err(|_| clipboard_accept_error(AcceptStage::Identity, Some("等待失败".to_string())))
}

fn host_names(host: &HostName) -> [Option<String>; 3] {
    [
        host.RawName().ok().map(|name| name.to_string()),
        host.DisplayName().ok().map(|name| name.to_string()),
        host.CanonicalName().ok().map(|name| name.to_string()),
    ]
}

fn same_names(left: &[Option<String>; 3], right: &[Option<String>; 3]) -> bool {
    left.iter().flatten().any(|left| {
        let left = left.trim();
        !left.is_empty() && right.iter().flatten().any(|right| right.trim() == left)
    })
}

fn merge_host_names(peer: &mut Option<DeviceId>, trusted: bool, names: &[Option<String>; 3]) -> Result<(), BtError> {
    if !trusted {
        return Ok(());
    }
    for name in names.iter().flatten() {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        if let Some(id) = parse_host_address(name) {
            merge_peer(peer, id)?;
        }
    }
    Ok(())
}

fn merge_peer(peer: &mut Option<DeviceId>, candidate: DeviceId) -> Result<(), BtError> {
    match *peer {
        Some(existing) if existing != candidate => Err(clipboard_accept_error(
            AcceptStage::Identity,
            Some("系统地址来源冲突".to_string()),
        )),
        _ => {
            *peer = Some(candidate);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_mac_is_parsed_from_winrt_id() {
        let id = "Bluetooth#BluetoothAA:BB:CC:00:11:22-DD:EE:FF:00:11:33";
        assert_eq!(parse_windows_device_id(id).unwrap().to_string(), "DD:EE:FF:00:11:33");

        let service = "Bluetooth#BluetoothAA:BB:CC:00:11:22-AA:BB:CC:00:11:44#RFCOMM:00000000:{00001105-0000-1000-8000-00805f9b34fb}";
        assert_eq!(
            parse_windows_device_id(service).unwrap().to_string(),
            "AA:BB:CC:00:11:44"
        );
    }

    #[test]
    fn local_only_or_malformed_ids_do_not_yield_a_peer() {
        assert!(parse_windows_device_id("Bluetooth#BluetoothAA:BB:CC:00:11:22").is_none());
        assert!(parse_windows_device_id("Bluetooth#BluetoothAA:BB:CC:00:11:22-9F3C0E2A").is_none());
        assert!(parse_windows_device_id("Bluetooth#BluetoothAA:BB:CC:00:11:22-DD:EE:FF:00:11:33x").is_none());
        assert!(parse_windows_device_id("Garbage#BluetoothAA:BB:CC:00:11:22-DD:EE:FF:00:11:33").is_none());
        assert!(parse_windows_device_id("Bluetooth#BluetoothAA:BB:CC:00:11:22-(DD:EE:FF:00:11:33)").is_none());
        assert!(parse_windows_device_id("").is_none());
    }

    #[test]
    fn host_addresses_parse_from_system_host_names() {
        assert_eq!(
            parse_host_address("AA:BB:CC:DD:EE:FF").unwrap().to_string(),
            "AA:BB:CC:DD:EE:FF"
        );
        assert_eq!(
            parse_host_address("aa-bb-cc-dd-ee-01").unwrap().to_string(),
            "AA:BB:CC:DD:EE:01"
        );
        assert_eq!(
            parse_host_address("(AA:BB:CC:DD:EE:02)").unwrap().to_string(),
            "AA:BB:CC:DD:EE:02"
        );
        assert_eq!(
            parse_host_address("AABBCCDDEE03").unwrap().to_string(),
            "AA:BB:CC:DD:EE:03"
        );
        assert_eq!(
            parse_host_address("Bluetooth#BluetoothAA:BB:CC:00:11:22-DD:EE:FF:00:11:33")
                .unwrap()
                .to_string(),
            "DD:EE:FF:00:11:33"
        );
        assert_eq!(
            parse_host_address(
                "Bluetooth#BluetoothAA:BB:CC:00:11:22-dd:ee:ff:00:11:33#RFCOMM:00000000:{00001105-0000-1000-8000-00805f9b34fb}"
            )
            .unwrap()
            .to_string(),
            "DD:EE:FF:00:11:33"
        );
        assert_eq!(
            parse_host_address("BluetoothLE#BluetoothLEAA:BB:CC:00:11:22-DD:EE:FF:00:11:33")
                .unwrap()
                .to_string(),
            "DD:EE:FF:00:11:33"
        );
        assert!(parse_host_address("00:00:00:00:00:00").is_none());
        assert!(parse_host_address("not-a-bluetooth-address").is_none());
        assert!(parse_host_address("AA:BB:CC:DD:EE").is_none());
        assert!(parse_host_address("AA:BB:CC:DD:EE:FF extra").is_none());
        assert!(parse_host_address("AA-BB:CC:DD:EE:FF").is_none());
        assert!(parse_host_address("prefix-AA:BB:CC:DD:EE:FF-suffix").is_none());
        assert!(parse_host_address("Device (AA:BB:CC:DD:EE:FF)").is_none());
        assert!(parse_host_address("prefix(AA:BB:CC:DD:EE:FF)").is_none());
        assert!(parse_host_address("(AA:BB:CC:DD:EE:FF").is_none());
        assert!(parse_host_address("AA:BB:CC:DD:EE:FF)").is_none());
        assert!(parse_host_address("Bluetooth#BluetoothAA:BB:CC:DD:EE:02").is_none());
        assert!(parse_host_address("Bluetooth#BluetoothAA:BB:CC:00:11:22-").is_none());
        assert!(parse_host_address("Bluetooth#BluetoothAA:BB:CC:00:11:22-DD:EE:FF:00:11:33x").is_none());
        assert!(parse_host_address("Bluetooth#BluetoothAA:BB:CC:00:11:22-(DD:EE:FF:00:11:33)").is_none());
        assert!(parse_host_address("").is_none());
    }

    fn names(raw: Option<&str>, display: Option<&str>, canonical: Option<&str>) -> [Option<String>; 3] {
        [
            raw.map(str::to_string),
            display.map(str::to_string),
            canonical.map(str::to_string),
        ]
    }

    #[test]
    fn remote_hostname_missing_uses_remote_address_only() {
        let mut peer = None;
        merge_host_names(&mut peer, true, &names(Some("AA:BB:CC:DD:EE:01"), None, None)).unwrap();
        assert_eq!(peer.unwrap().to_string(), "AA:BB:CC:DD:EE:01");
    }

    #[test]
    fn distinct_remote_hostname_confirms_after_untrusted_remote_address() {
        let mut peer = None;
        let address = names(Some("AABBCCDDEEFF"), None, None);
        merge_host_names(&mut peer, false, &address).unwrap();
        assert!(peer.is_none());
        let host = names(None, None, Some("(AA:BB:CC:DD:EE:01)"));
        merge_host_names(&mut peer, true, &host).unwrap();
        assert_eq!(peer.unwrap().to_string(), "AA:BB:CC:DD:EE:01");
    }

    #[test]
    fn duplicate_hostnames_are_detected() {
        let first = names(
            Some("AA:BB:CC:DD:EE:01"),
            Some("(AA:BB:CC:DD:EE:01)"),
            Some("(AA:BB:CC:DD:EE:01)"),
        );
        let duplicate = names(Some("aa-bb-cc-dd-ee-01"), Some("(AA:BB:CC:DD:EE:01)"), None);
        let other = names(None, Some("(DD:EE:FF:00:11:33)"), None);
        assert!(same_names(&first, &duplicate));
        assert!(!same_names(&first, &other));
    }

    #[test]
    fn system_bluetooth_address_is_preferred_and_must_agree_with_names() {
        let peer = DeviceId::parse("DD:EE:FF:00:11:33").unwrap();
        let mut found = Some(peer);
        merge_host_names(
            &mut found,
            true,
            &names(
                Some("unrelated name"),
                Some("Bluetooth#BluetoothAA:BB:CC:00:11:22-DD:EE:FF:00:11:33"),
                None,
            ),
        )
        .unwrap();
        assert_eq!(found.unwrap(), peer);

        let mut conflict = Some(DeviceId::parse("11:22:33:44:55:66").unwrap());
        let error = merge_host_names(&mut conflict, true, &names(Some("DD:EE:FF:00:11:33"), None, None)).unwrap_err();
        assert_eq!(error.kind(), bt_core::BtErrorKind::Permission);
        assert!(error.message().contains("身份无法确认"));
        assert!(!error.message().contains("DD:EE"));
    }

    #[test]
    fn composite_id_resolves_remote_and_rejects_conflicting_properties() {
        let mut peer = None;
        merge_host_names(
            &mut peer,
            true,
            &names(
                None,
                None,
                Some("Bluetooth#BluetoothAA:BB:CC:00:11:22-DD:EE:FF:00:11:33"),
            ),
        )
        .unwrap();
        assert_eq!(peer.unwrap().to_string(), "DD:EE:FF:00:11:33");

        let mut peer = Some(DeviceId::parse("11:22:33:44:55:66").unwrap());
        let host = names(
            None,
            None,
            Some("Bluetooth#BluetoothAA:BB:CC:00:11:22-DD:EE:FF:00:11:33"),
        );
        assert!(merge_host_names(&mut peer, true, &host).is_err());
    }

    #[test]
    fn embedded_or_prefixed_addresses_do_not_confirm_identity() {
        let mut peer = None;
        let host = names(
            Some("prefix AA:BB:CC:DD:EE:FF suffix"),
            Some("Device (AA:BB:CC:DD:EE:FF)"),
            Some("Bluetooth#BluetoothAA:BB:CC:DD:EE:FF"),
        );
        merge_host_names(&mut peer, true, &host).unwrap();
        assert!(peer.is_none());
    }

    #[test]
    fn non_bluetooth_dns_names_do_not_confirm_identity() {
        let mut peer = None;
        let host = names(
            Some("AABBCCDDEE03"),
            Some("AA:BB:CC:DD:EE:FF"),
            Some("(AA:BB:CC:DD:EE:FF)"),
        );
        merge_host_names(&mut peer, false, &host).unwrap();
        assert!(peer.is_none());
    }

    #[test]
    fn bluetooth_host_parenthesized_names_confirm_identity() {
        let mut peer = None;
        let host = names(
            Some("02:00:00:00:00:01"),
            Some("(02:00:00:00:00:01)"),
            Some("(02:00:00:00:00:01)"),
        );
        merge_host_names(&mut peer, true, &host).unwrap();
        assert_eq!(peer.unwrap().to_string(), "02:00:00:00:00:01");
    }
}
