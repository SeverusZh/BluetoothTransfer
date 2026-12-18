use bt_core::{BtError, DeviceId};
use std::future::{Future, IntoFuture};
use std::time::Instant;

use windows::Devices::Bluetooth::{BluetoothAdapter, BluetoothDevice};
use windows::Networking::Sockets::StreamSocketInformation;
use windows::Networking::{HostName, HostNameType};

use super::diagnostics::{clipboard_accept_error, hresult_detail, AcceptStage};
use super::u64_to_device_id;
use crate::policy::{resolve_identity, HostView};

fn valid_peer(id: DeviceId) -> Option<DeviceId> {
    let bytes = id.as_bytes();
    (bytes != &[0u8; 6] && bytes != &[0xFFu8; 6]).then_some(id)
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
    let mut lookup_detail = None;
    let mut systems = Vec::new();
    let mut first_names = None;
    if let Some(host) = remote_address.as_ref() {
        let names = host_names(host);
        let system = resolve_system_peer(host, deadline, &mut lookup_detail)?;
        if let Some(id) = system {
            systems.push(id);
        }
        first_names = Some(names);
    }
    if let Some(host) = remote_host.as_ref() {
        let names = host_names(host);
        let duplicate = first_names.as_ref().is_some_and(|first| same_names(first, &names));
        if !duplicate {
            let system = resolve_system_peer(host, deadline, &mut lookup_detail)?;
            if let Some(id) = system {
                systems.push(id);
            }
        }
    }
    let local_deadline = deadline.min(Instant::now() + std::time::Duration::from_secs(1));
    let local_adapter = local_adapter_address(local_deadline);
    let mut owned_names: Vec<[Option<String>; 3]> = Vec::new();
    let mut bluetooth_flags = Vec::new();
    for host in [remote_address.as_ref(), remote_host.as_ref()].into_iter().flatten() {
        let names = host_names(host);
        if owned_names.iter().any(|existing| same_names(existing, &names)) {
            if let Some(index) = owned_names.iter().position(|existing| same_names(existing, &names)) {
                bluetooth_flags[index] = bluetooth_flags[index] || host.Type().ok() == Some(HostNameType::Bluetooth);
            }
            continue;
        }
        owned_names.push(names);
        bluetooth_flags.push(host.Type().ok() == Some(HostNameType::Bluetooth));
    }
    let views: Vec<HostView<'_>> = owned_names
        .iter()
        .zip(bluetooth_flags.iter())
        .map(|(names, bluetooth)| HostView {
            bluetooth: *bluetooth,
            names: [names[0].as_deref(), names[1].as_deref(), names[2].as_deref()],
        })
        .collect();
    resolve_identity(&systems, &views, local_adapter).map_err(|reject| {
        let detail = if reject == crate::policy::IdentityReject::Missing {
            lookup_detail.clone().unwrap_or_else(|| reject.detail().to_string())
        } else {
            reject.detail().to_string()
        };
        clipboard_accept_error(AcceptStage::Identity, Some(detail))
    })
}

fn local_adapter_address(deadline: Instant) -> Option<DeviceId> {
    let operation = BluetoothAdapter::GetDefaultAsync().ok()?;
    let cancel = operation.clone();
    let Some(result) = super::clipboard::await_winrt(
        operation.into_future(),
        || {
            let _ = cancel.Cancel();
        },
        deadline,
    )
    .ok()
    .flatten() else {
        return None;
    };
    let adapter = result.ok()?;
    let address = adapter.BluetoothAddress().ok()?;
    valid_peer(u64_to_device_id(address))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::IdentityReject;

    fn mac(text: &str) -> DeviceId {
        DeviceId::parse(text).unwrap()
    }

    #[test]
    fn host_name_helpers_do_not_parse_addresses_themselves() {
        let first = [
            Some("AA:BB:CC:DD:EE:01".to_string()),
            Some("(AA:BB:CC:DD:EE:01)".to_string()),
            None,
        ];
        let duplicate = [
            Some("aa-bb-cc-dd-ee-01".to_string()),
            Some("(AA:BB:CC:DD:EE:01)".to_string()),
            None,
        ];
        let other = [None, Some("(DD:EE:FF:00:11:33)".to_string()), None];
        assert!(same_names(&first, &duplicate));
        assert!(!same_names(&first, &other));
    }

    #[test]
    fn identity_errors_are_sanitized() {
        let reject = IdentityReject::HostConflict;
        let error = clipboard_accept_error(AcceptStage::Identity, Some(reject.detail().to_string()));
        assert_eq!(error.kind(), bt_core::BtErrorKind::Permission);
        assert!(error.message().contains("身份无法确认"));
        assert!(!error.message().contains("AA:BB"));
        assert!(!error.message().contains("DD:EE"));
        assert_eq!(mac("AA:BB:CC:DD:EE:01").to_string(), "AA:BB:CC:DD:EE:01");
    }
}
