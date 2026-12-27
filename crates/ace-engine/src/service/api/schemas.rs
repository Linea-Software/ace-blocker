pub use ace_engine_protocol::schemas::*;

/// Converts a `BaseScheduleEntrySchema` DTO into a domain `ScheduleEntry`.
pub fn schedule_entry_from_schema(
    schema: &BaseScheduleEntrySchema,
    entry_id: crate::core::ScheduleEntryId,
    network_block_id: crate::core::NetworkBlockId,
) -> Result<crate::core::ScheduleEntry, crate::core::common::schedule::ScheduleEntryError> {
    crate::core::ScheduleEntry::from(
        entry_id,
        network_block_id,
        schema.start_time,
        schema.end_time,
        schema.to_weekday_set(),
    )
}

pub fn network_block_to_schema(
    block: &crate::core::NetworkBlock,
    now: &chrono::DateTime<chrono::Local>,
) -> NetworkBlockSchema {
    NetworkBlockSchema {
        id: *block.get_id(),
        name: block.get_name(),
        enabled: block.is_enabled(),
        schedule_mode: block.schedule_mode(),
        is_active: block.is_active(now),
        is_locked: block.is_locked(now),
        lock_state: block.get_lock().get_state().into(),
        safe_search: block.is_safe_search_enabled(),
        icon: block.get_icon(),
    }
}

// --- Lock state schema (already has From<core::LockState>) ---

pub fn network_list_lock_schema_from_lock(
    lock: &crate::core::Lock,
    network_block_id: uuid::Uuid,
    is_active: bool,
) -> NetworkListLockSchema {
    NetworkListLockSchema {
        network_block_id,
        is_active,
        lock_state: lock.get_state().into(),
        lock_end: lock.get_end_time().map(|end| end.to_rfc3339()),
    }
}

#[cfg(test)]
mod site_pack_origin_tests {
    use super::*;
    use crate::core::{RemoteSitePackId, SitePack, SitePackId};

    #[test]
    fn exposes_remote_origin_in_the_pack_schema_independently_of_local_id() {
        let directory = tempfile::tempdir().unwrap();
        let local_id = SitePackId::try_new(uuid::Uuid::now_v7().to_string()).unwrap();
        let remote_id = RemoteSitePackId::try_new("pack-gaming-pro".to_owned()).unwrap();
        let pack = SitePack::from(
            local_id,
            Some(remote_id),
            "Gaming Websites — Pro".into(),
            None,
            true,
            None,
            None,
            directory.path(),
            vec![],
            None,
        )
        .unwrap();
        let schema = SitePackSchema::try_from(&pack).unwrap();
        assert!(schema.is_remote);
        assert!(schema.requires_pro);
        assert!(schema.id.parse::<uuid::Uuid>().is_ok());
        let json = serde_json::to_value(schema).unwrap();
        assert_eq!(json["isRemote"], true);
    }
}
