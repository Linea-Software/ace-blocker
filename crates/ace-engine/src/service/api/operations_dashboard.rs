use chrono::Local;

use crate::core::NetworkBlockId;
use crate::service::api::{AppState, error::ApiError, schemas::*};

/// A lock is not active merely because a Network Block is enforcing.
/// In particular, an enabled Always block may have no lock at all.
fn block_lock_snapshot(
    block: &crate::core::NetworkBlock,
    now: &chrono::DateTime<Local>,
) -> NetworkListLockSchema {
    super::schemas::network_list_lock_schema_from_lock(
        block.get_lock(),
        *block.get_id(),
        block.is_locked(now),
    )
}

pub(super) async fn get_dashboard_snapshot(
    state: AppState,
) -> Result<DashboardSnapshotResponse, ApiError> {
    let manager = state.network_manager.read().await;
    let db = manager.get_db();
    let now = Local::now();

    // ── Gather all network blocks with their nested data ──
    let block_ids: Vec<NetworkBlockId> = {
        let blocks = manager.get_all_network_blocks();
        blocks.iter().map(|b| b.get_id().clone()).collect()
    };

    let mut snapshots: Vec<NetworkBlockSnapshot> = Vec::with_capacity(block_ids.len());

    for block_id_ref in &block_ids {
        // Extract immutable data first, then drop the immutable borrow
        // before calling mutable methods on the manager.
        let block_data = {
            let network_block = manager
                .get_network_block_from(block_id_ref)
                .ok_or_else(|| {
                    ApiError::NotFound(format!(
                        "Network block {} vanished during snapshot",
                        block_id_ref
                    ))
                })?;

            (
                network_block.get_name(),
                network_block.get_icon(),
                network_block.is_enabled(),
                network_block.schedule_mode(),
                network_block.is_active(&now),
                network_block.is_locked(&now),
                network_block.is_safe_search_enabled(),
                network_block.get_lock().get_state(),
            )
        };
        // Immutable borrow of `manager` is now dropped.

        let (
            block_name,
            block_icon,
            enabled,
            schedule_mode,
            is_active,
            is_locked,
            safe_search,
            core_lock_state,
        ) = block_data;

        // Convert block_id_ref to owned uuid::Uuid for schema usage.
        // NetworkBlockId: Deref<Target = Uuid> + Copy is not derived,
        // so we use AsRef<Uuid> and deref the result.
        let block_id_owned = block_id_ref.clone();
        let block_uuid: uuid::Uuid = *block_id_owned.as_ref();

        // Lock activity and block enforcement are separate dimensions.
        let lock_schema = manager
            .get_network_block_from(block_id_ref)
            .map(|block| block_lock_snapshot(block, &now));

        // Schedule entries
        let schedule_entries = manager
            .get_schedule_entries_of(block_id_ref)?
            .iter()
            .map(ScheduleEntrySchema::from)
            .collect::<Vec<_>>();

        // Site pack connections count — only packs with usable local rules
        // count as coverage. A connected-but-unsynced pack (metadata row with
        // no data yet) enforces nothing, so reporting it would be a "ghost"
        // claim in the UI (onboarding, block cards).
        let site_pack_connection_count = manager.count_synced_site_packs_of(block_id_ref)?;

        // User-defined rules count (already in memory)
        let user_rules_count = manager
            .get_network_block_from(block_id_ref)
            .ok_or_else(|| {
                ApiError::NotFound(format!(
                    "Network block {} vanished during snapshot",
                    block_id_ref
                ))
            })?
            .get_user_defined_rules()
            .rules()
            .len();

        snapshots.push(NetworkBlockSnapshot {
            block: NetworkBlockSchema {
                id: block_uuid,
                name: block_name,
                enabled,
                schedule_mode,
                is_active,
                is_locked,
                lock_state: core_lock_state.into(),
                safe_search,
                icon: block_icon,
            },
            lock: lock_schema,
            schedule_entries,
            site_pack_connection_count,
            user_rules_count,
        });
    }

    // ── Resistance mode settings ──
    let resistance_mode_settings = Some(manager.resistance_mode_settings_schema());

    // Database I/O happens off the async executor after releasing the policy lock.
    drop(manager);
    let today = now.date_naive();
    let fourteen_days_ago = today - chrono::Duration::days(13);
    let seven_days_ago = today - chrono::Duration::days(6);

    let metrics_result = db
        .run(move |db| -> Result<(u64, DashboardMetrics), ace_db::DBError> {
            let blocked_daily_raw = db.get_blocked_attempts_range(fourteen_days_ago, today)?;
            let resistance_daily_raw =
                db.get_resistance_interventions_range(fourteen_days_ago, today)?;
            let blocked_by_block_raw =
                db.get_blocked_attempts_by_block_range(seven_days_ago, today)?;
            let blocked_by_hour =
                db.get_blocked_attempts_hourly_range(seven_days_ago, today)?;

            let blocked_today = blocked_daily_raw.last().map(|(_, c)| *c).unwrap_or(0);
            let resistance_today = resistance_daily_raw.last().map(|(_, c)| *c).unwrap_or(0);

            let metrics = DashboardMetrics {
                blocked_attempts_daily: blocked_daily_raw
                    .into_iter()
                    .map(|(date, count)| DailyMetricPoint {
                        date: date.to_string(),
                        count,
                    })
                    .collect(),
                resistance_interventions_daily: resistance_daily_raw
                    .into_iter()
                    .map(|(date, count)| DailyMetricPoint {
                        date: date.to_string(),
                        count,
                    })
                    .collect(),
                resistance_interventions_today: resistance_today,
                blocked_by_block: blocked_by_block_raw
                    .into_iter()
                    .map(|(network_block_id, attempts_last_7_days)| BlockMetricSummary {
                        network_block_id,
                        attempts_last_7_days,
                    })
                    .collect(),
                blocked_by_hour: blocked_by_hour.to_vec(),
            };
            Ok((blocked_today, metrics))
        })
        .await;

    let (blocked_attempts, metrics) = metrics_result.unwrap_or_else(|error| {
        tracing::warn!(%error, "could not load dashboard metrics");
        (0, DashboardMetrics::default())
    });

    Ok(DashboardSnapshotResponse {
        blocks: snapshots,
        blocked_attempts,
        resistance_mode_settings,
        metrics,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        Lock, LockState, NetworkBlock, NetworkBlockId, RegexRules, Schedule, ScheduleMode,
        UserDefinedRules,
    };
    use std::collections::HashMap;

    #[test]
    fn enabled_always_block_is_not_implicitly_locked_in_dashboard() {
        let id = NetworkBlockId::from(uuid::Uuid::now_v7());
        let mut block = NetworkBlock::from(
            id,
            "Always".into(),
            true,
            Schedule::default(),
            Lock::default(),
            HashMap::new(),
            UserDefinedRules::default(),
            RegexRules::default(),
            false,
        );
        block.set_schedule_mode(ScheduleMode::Always);
        let now = Local::now();
        assert!(block.is_active(&now));
        assert!(!block.is_locked(&now));
        let lock = block_lock_snapshot(&block, &now);
        assert!(!lock.is_active, "enforcing does not imply a lock");

        block.set_lock(Lock::from(LockState::ActiveDuringSchedule));
        let lock = block_lock_snapshot(&block, &now);
        assert!(
            lock.is_active,
            "Always schedule locks stay active continuously"
        );
    }

    #[tokio::test]
    async fn dashboard_and_resistance_endpoint_agree_on_settings_schema() {
        use crate::db::EngineDB;
        use crate::manager::{AccountManager, NetworkManager};
        use crate::service::api::operations_resistance_mode::get_resistance_mode_settings;
        use std::sync::{Arc, atomic::AtomicBool};
        use tokio::sync::{Mutex, RwLock, watch};

        let temp_dir = tempfile::tempdir().unwrap();
        let db = Arc::new(EngineDB::from(&temp_dir.path().join("test.sqlite")).unwrap());
        let account_manager = AccountManager::from(db.clone()).unwrap();
        let mut manager = NetworkManager::from(db.clone(), account_manager.clone()).unwrap();
        #[cfg(debug_assertions)]
        manager.set_debug_pro_policy(crate::manager::network::DebugProPolicy::Pro);
        manager.set_resistance_mode_enabled(true).unwrap();
        let lock_end = Local::now() + chrono::Duration::hours(2);
        manager
            .set_resistance_mode_lock(Lock::from(LockState::ActiveUntilLockEnd { end: lock_end }))
            .unwrap();

        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        let state = AppState {
            network_manager: Arc::new(RwLock::new(manager)),
            account_manager,
            content_update_service: Arc::new(Mutex::new(
                crate::service::content_updater::ContentUpdateService::from(db),
            )),
            update_check_interval: Arc::new(RwLock::new(std::time::Duration::from_secs(3600))),
            shutdown_tx,
            shutdown_committed: Arc::new(AtomicBool::new(false)),
            require_watchdog_maintenance: false,
            unlock_challenges: Arc::new(Mutex::new(HashMap::new())),
            capability_token: None,
            enforce_capability: false,
        };
        let dashboard = get_dashboard_snapshot(state.clone()).await.unwrap();
        let resistance = get_resistance_mode_settings(state).await;

        let dashboard_resistance = dashboard
            .resistance_mode_settings
            .expect("dashboard must include resistance settings");
        assert_eq!(dashboard_resistance.enabled, resistance.enabled);
        assert_eq!(dashboard_resistance.lock_state, resistance.lock_state);
        assert_eq!(dashboard_resistance.lock_end, resistance.lock_end);
        assert_eq!(
            dashboard_resistance.scripts_enabled,
            resistance.scripts_enabled
        );
        assert_eq!(
            dashboard_resistance.scripts_total,
            resistance.scripts_total
        );
        assert!(
            chrono::DateTime::parse_from_rfc3339(
                dashboard_resistance
                    .lock_end
                    .as_deref()
                    .expect("timed lock should format lock_end")
            )
            .is_ok(),
            "lock_end must be valid RFC 3339"
        );
    }
}
