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

impl TryFrom<crate::db::models::UserDefinedRuleModel> for UserDefinedRuleSchema {
    type Error = String;

    fn try_from(model: crate::db::models::UserDefinedRuleModel) -> Result<Self, Self::Error> {
        Ok(Self {
            id: model
                .id
                .parse()
                .map_err(|error| format!("invalid user rule id: {error}"))?,
            network_block_id: model
                .network_block_id
                .parse()
                .map_err(|error| format!("invalid network block id on user rule: {error}"))?,
            rule: model.rule,
            rule_type: model
                .rule_type
                .parse()
                .map_err(|error| format!("invalid user rule type: {error}"))?,
        })
    }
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

impl TryFrom<&crate::core::network_block::site_pack::SitePack> for SitePackSchema {
    type Error = crate::db::error::DBError;
    fn try_from(
        pack: &crate::core::network_block::site_pack::SitePack,
    ) -> Result<Self, Self::Error> {
        // The bundle-origin label reflects disk state: a `.bundled` marker
        // file exists next to `pack.db` exactly while the data came from the
        // installer bundle (any engine update swaps the whole directory and
        // clears it).
        let is_bundled = pack
            .get_db_path()
            .join(crate::service::bundled_site_packs::BUNDLED_MARKER_FILE)
            .is_file();
        Ok(Self {
            id: pack.get_id().to_string(),
            name: pack.get_name().to_string(),
            description: pack.get_description().unwrap_or_default().to_string(),
            // Older managed packs may have been registered before the engine
            // supported their canonical icon slug. Keep user-imported icons
            // untouched, but derive a stable display icon for remote packs.
            icon: pack.get_icon().map(str::to_string).or_else(|| {
                pack.is_remote()
                    .then(|| crate::db::site_pack_repo::derive_icon_from_name(pack.get_name()))
                    .flatten()
            }),
            is_synced: pack.is_synced(),
            is_bundled,
            entries_count: pack.get_entry_count()?,
            requires_pro: pack.requires_pro(),
            is_remote: pack.is_remote(),
            last_updated_at: pack.get_last_updated_at().map(|dt| dt.to_rfc3339()),
            version: pack.get_version().map(|v| v.to_string()),
            // Default false; the route enriches it with the manager's lock
            // predicate (a bare SitePack cannot know which blocks reference it).
            is_locked: false,
        })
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
