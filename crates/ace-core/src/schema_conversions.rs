use ace_engine_protocol::schemas::{
    LockState as LockStateSchema, ScheduleEntrySchema, ScriptInfo, SitePackSourceSchema,
};

impl From<crate::common::lock::LockState> for LockStateSchema {
    fn from(state: crate::common::lock::LockState) -> Self {
        match state {
            crate::common::lock::LockState::Inactive => Self {
                state: "inactive".to_string(),
                end: None,
            },
            crate::common::lock::LockState::SoftUnlockable => Self {
                state: "soft_unlockable".to_string(),
                end: None,
            },
            crate::common::lock::LockState::ActiveDuringSchedule => Self {
                state: "active_during_schedule".to_string(),
                end: None,
            },
            crate::common::lock::LockState::ActiveUntilLockEnd { end } => Self {
                state: "active_until_lock_end".to_string(),
                end: Some(end.to_rfc3339()),
            },
        }
    }
}

impl From<&crate::common::schedule::ScheduleEntry> for ScheduleEntrySchema {
    fn from(entry: &crate::common::schedule::ScheduleEntry) -> Self {
        let weekdays = entry.get_weekday_set();
        Self {
            id: *entry.get_id(),
            network_block_id: *entry.get_parent_list_id(),
            start_time: entry.get_start(),
            end_time: entry.get_end(),
            monday: weekdays.contains(chrono::Weekday::Mon),
            tuesday: weekdays.contains(chrono::Weekday::Tue),
            wednesday: weekdays.contains(chrono::Weekday::Wed),
            thursday: weekdays.contains(chrono::Weekday::Thu),
            friday: weekdays.contains(chrono::Weekday::Fri),
            saturday: weekdays.contains(chrono::Weekday::Sat),
            sunday: weekdays.contains(chrono::Weekday::Sun),
        }
    }
}

impl From<&crate::site_pack_types::SitePackSource> for SitePackSourceSchema {
    fn from(source: &crate::site_pack_types::SitePackSource) -> Self {
        Self {
            id: source.id.to_string(),
            site_pack_id: source.site_pack_id.to_string(),
            source: source.source.clone(),
            source_type: source.source_type,
            format: source.format,
        }
    }
}

impl From<crate::common::injectable_scripts::ScriptEntry> for ScriptInfo {
    fn from(entry: crate::common::injectable_scripts::ScriptEntry) -> Self {
        Self {
            id: (*entry.id).to_string(),
            domain: entry.domain,
            name: entry.name,
            description: entry.description,
            is_enabled: entry.enabled,
            requires_pro: entry.requires_pro,
        }
    }
}
