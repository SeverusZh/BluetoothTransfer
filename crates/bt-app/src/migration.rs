//! 一次性数据迁移：清理旧版本错误解析遗留的本机适配器设备记录。

use bt_core::{BtError, DeviceId};
use bt_store::Store;

const LOCAL_ADAPTER_CLEANUP_KEY: &str = "cleanup_local_adapter_v1";

/// 删除地址等于本机适配器地址的持久化设备记录，并用 meta 标记保证只执行一次。
pub(crate) fn cleanup_local_adapter_devices(
    store: &Store,
    local: impl FnOnce() -> Option<DeviceId>,
) -> Result<usize, BtError> {
    if store.meta_get(LOCAL_ADAPTER_CLEANUP_KEY)?.is_some() {
        return Ok(0);
    }
    let Some(local) = local() else {
        return Ok(0);
    };
    let removed = store.delete_device(&local)?;
    store.meta_set(LOCAL_ADAPTER_CLEANUP_KEY, "done")?;
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bt_store::DeviceRecord;

    fn record(id: DeviceId) -> DeviceRecord {
        DeviceRecord {
            id,
            name: "PC-01952".into(),
            alias: None,
            favorite: true,
            last_seen: None,
            last_connected: None,
        }
    }

    #[test]
    fn removes_local_adapter_record_only_once() {
        let store = Store::open_in_memory().unwrap();
        let local = DeviceId::parse("AA:BB:CC:00:11:22").unwrap();
        let peer = DeviceId::parse("DD:EE:FF:00:11:33").unwrap();
        store.upsert_device(&record(local)).unwrap();
        store.upsert_device(&record(peer)).unwrap();

        assert_eq!(cleanup_local_adapter_devices(&store, || Some(local)).unwrap(), 1);
        let devices = store.devices().unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, peer);

        store.upsert_device(&record(local)).unwrap();
        assert_eq!(cleanup_local_adapter_devices(&store, || Some(local)).unwrap(), 0);
        assert_eq!(store.devices().unwrap().len(), 2);
    }

    #[test]
    fn unavailable_local_address_keeps_records_and_retries_later() {
        let store = Store::open_in_memory().unwrap();
        let local = DeviceId::parse("AA:BB:CC:00:11:22").unwrap();
        store.upsert_device(&record(local)).unwrap();

        assert_eq!(cleanup_local_adapter_devices(&store, || None).unwrap(), 0);
        assert_eq!(store.devices().unwrap().len(), 1);
        assert!(store.meta_get(LOCAL_ADAPTER_CLEANUP_KEY).unwrap().is_none());
    }

    #[test]
    fn marked_migration_skips_local_address_lookup() {
        let store = Store::open_in_memory().unwrap();
        store.meta_set(LOCAL_ADAPTER_CLEANUP_KEY, "done").unwrap();
        let called = std::cell::Cell::new(false);
        assert_eq!(
            cleanup_local_adapter_devices(&store, || {
                called.set(true);
                None
            })
            .unwrap(),
            0
        );
        assert!(!called.get());
    }
}
