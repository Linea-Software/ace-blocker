use super::*;
use super::remote::TempFileCleanup;
use crate::core::{RemoteSitePackId, SitePackVersion};
    use crate::core::network_block::uri_hash::UriHash;
    use crate::core::{Lock, LockState, SitePackId};
    use crate::db::EngineDB;
    use crate::settings::Settings;
    use chrono::Local;
    use std::sync::Arc;
    use tempfile::tempdir;

    struct TestContext {
        manager: NetworkManager,
        _temp_dir: tempfile::TempDir,
    }

    fn typed_remote_id(value: &str) -> RemoteSitePackId {
        RemoteSitePackId::try_new(value.to_string()).unwrap()
    }

    fn typed_version(value: &str) -> SitePackVersion {
        SitePackVersion::try_new(value.to_string()).unwrap()
    }

    fn setup_test_manager() -> TestContext {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("test_db.sqlite");

        // One shared process-wide sites dir for all unit tests (TESTINFRA-01).
        Settings::set_test_sites_dir(Settings::shared_test_sites_dir());

        let db = EngineDB::from(&db_path).unwrap();
        let db_lock = Arc::new(db);
        let account_manager = crate::manager::AccountManager::from(db_lock.clone()).unwrap();
        let mut manager = NetworkManager::from(db_lock, account_manager).unwrap();
        manager.set_debug_pro_policy(crate::manager::network::DebugProPolicy::Pro);

        TestContext {
            manager,
            _temp_dir: temp_dir,
        }
    }

    fn local_source(id: &SitePackId, path: &std::path::Path) -> SitePackSource {
        SitePackSource {
            id: SitePackSourceId::from(Uuid::now_v7()),
            site_pack_id: id.clone(),
            source: path.to_string_lossy().into_owned(),
            source_type: SitePackSourceType::File,
            format: SitePackFormat::WildCardDomains,
        }
    }

    fn seed_pack(pack: &Arc<RwLock<SitePack>>, hostname: &str) {
        use crate::core::network_block::site_pack::site_pack_db::{NewPackMetaModel, hash_host};
        let path = pack.read().unwrap().get_db_path().join("pack.db");
        let db = SitePackDB::from(&path).unwrap();
        db.insert_entries(&[hash_host(hostname)]).unwrap();
        db.insert_pack_meta(NewPackMetaModel {
            id: pack.read().unwrap().get_id().to_string(),
            format_version: "1.0".into(),
            name: None,
            entry_count: 1,
            built_at: chrono::Utc::now().to_rfc3339(),
        })
        .unwrap();
        drop(db);
        pack.write().unwrap().reload_db().unwrap();
    }

    #[tokio::test]
    async fn local_resync_preserves_live_data_on_failure_then_swaps_on_success() {
        use futures::StreamExt;

        let mut ctx = setup_test_manager();
        let pack = ctx
            .manager
            .add_local_site_pack("Staged Resync", None, None)
            .await
            .unwrap();
        seed_pack(&pack, "old.example");
        let id = pack.read().unwrap().get_id().clone();

        let missing = ctx._temp_dir.path().join("missing.txt");
        let guard = ctx.manager.begin_site_pack_sync(&id).unwrap();
        let failed: Vec<_> = run_local_import(
            pack.clone(),
            vec![local_source(&id, &missing)],
            id.clone(),
            ctx.manager.db.clone(),
            guard,
            ctx.manager.policy_snapshot(),
        )
        .collect()
        .await;
        assert!(matches!(
            failed.last(),
            Some(SitePackCreationStatus::Failed { .. })
        ));
        assert!(
            pack.read()
                .unwrap()
                .blocking_result("old.example")
                .is_blocked()
        );
        assert!(!ctx.manager.is_site_pack_syncing(&id));

        let new_source = ctx._temp_dir.path().join("new.txt");
        std::fs::write(&new_source, "new.example\n").unwrap();
        let guard = ctx.manager.begin_site_pack_sync(&id).unwrap();
        let mut stream = run_local_import(
            pack.clone(),
            vec![local_source(&id, &new_source)],
            id.clone(),
            ctx.manager.db.clone(),
            guard,
            ctx.manager.policy_snapshot(),
        );
        assert!(matches!(
            stream.next().await,
            Some(SitePackCreationStatus::Started { .. })
        ));
        // Parsing happens only when the stream advances; enforcement stays live.
        assert!(
            pack.read()
                .unwrap()
                .blocking_result("old.example")
                .is_blocked()
        );
        let statuses: Vec<_> = stream.collect().await;
        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert!(
            pack.read()
                .unwrap()
                .blocking_result("new.example")
                .is_blocked()
        );
        assert!(
            !pack
                .read()
                .unwrap()
                .blocking_result("old.example")
                .is_blocked()
        );
        assert!(!ctx.manager.is_site_pack_syncing(&id));
    }

    #[tokio::test]
    async fn cancelling_local_resync_preserves_pack_and_releases_sync_slot() {
        use futures::StreamExt;

        let mut ctx = setup_test_manager();
        let pack = ctx
            .manager
            .add_local_site_pack("Cancelled Resync", None, None)
            .await
            .unwrap();
        seed_pack(&pack, "old.example");
        let id = pack.read().unwrap().get_id().clone();
        let source = ctx._temp_dir.path().join("new.txt");
        std::fs::write(&source, "new.example\n").unwrap();
        let guard = ctx.manager.begin_site_pack_sync(&id).unwrap();
        let mut stream = run_local_import(
            pack.clone(),
            vec![local_source(&id, &source)],
            id.clone(),
            ctx.manager.db.clone(),
            guard,
            ctx.manager.policy_snapshot(),
        );
        assert!(matches!(
            stream.next().await,
            Some(SitePackCreationStatus::Started { .. })
        ));
        drop(stream);
        assert!(
            pack.read()
                .unwrap()
                .blocking_result("old.example")
                .is_blocked()
        );
        assert!(!ctx.manager.is_site_pack_syncing(&id));
        let live_dir = pack.read().unwrap().get_db_path().clone();
        let staged_prefix = format!(".{id}.staging-");
        assert!(
            !std::fs::read_dir(live_dir.parent().unwrap())
                .unwrap()
                .any(|entry| {
                    entry
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with(&staged_prefix)
                })
        );
    }

    #[tokio::test]
    async fn test_add_and_get_site_pack() {
        let mut ctx = setup_test_manager();
        let name = "Test Site List";

        let site_pack_arc = ctx
            .manager
            .add_local_site_pack(name, None, None)
            .await
            .unwrap();
        site_pack_arc.write().unwrap().reload_db().unwrap();

        let site_pack_uuid = site_pack_arc.read().unwrap().get_id().to_string();

        let site_pack = ctx
            .manager
            .get_site_pack(&SitePackId::try_new(site_pack_uuid.clone()).unwrap())
            .unwrap();
        assert_eq!(site_pack.get_id().to_string(), site_pack_uuid);
        assert_eq!(site_pack.get_name(), name);
    }

    #[tokio::test]
    async fn local_pack_insert_failure_does_not_publish_a_ghost_pack() {
        use diesel::connection::SimpleConnection;
        let mut ctx = setup_test_manager();
        ctx.manager
            .get_db()
            .get_db_connection()
            .unwrap()
            .batch_execute("DROP TABLE site_packs")
            .unwrap();
        let before = ctx.manager.site_packs.len();
        assert!(
            ctx.manager
                .add_local_site_pack("Failure", None, None)
                .await
                .is_err()
        );
        assert_eq!(ctx.manager.site_packs.len(), before);
    }

    #[tokio::test]
    async fn import_source_insert_failure_rolls_back_the_new_pack() {
        use diesel::connection::SimpleConnection;
        let mut ctx = setup_test_manager();
        let before = ctx.manager.get_db().get_all_site_packs().unwrap().len();
        let before_live = ctx.manager.site_packs.len();
        ctx.manager
            .get_db()
            .get_db_connection()
            .unwrap()
            .batch_execute("DROP TABLE site_pack_sources")
            .unwrap();
        let source = local_source(
            &SitePackId::try_new("provisional".to_string()).unwrap(),
            std::path::Path::new("invalid-list.txt"),
        );
        assert!(
            ctx.manager
                .import_site_pack("Failure", None, None, vec![source])
                .await
                .is_err()
        );
        assert_eq!(
            ctx.manager.get_db().get_all_site_packs().unwrap().len(),
            before
        );
        assert_eq!(ctx.manager.site_packs.len(), before_live);
    }

    #[tokio::test]
    async fn test_get_all_site_packs() {
        let mut ctx = setup_test_manager();

        let l1 = ctx
            .manager
            .add_local_site_pack("List 1", None, None)
            .await
            .unwrap();
        l1.write().unwrap().reload_db().unwrap();
        let id1 = l1.read().unwrap().get_id().to_string();

        let l2 = ctx
            .manager
            .add_local_site_pack("List 2", None, None)
            .await
            .unwrap();
        l2.write().unwrap().reload_db().unwrap();
        let id2 = l2.read().unwrap().get_id().to_string();

        let all_lists = ctx.manager.get_all_site_packs().unwrap();

        let found1 = all_lists.iter().any(|l| **l.get_id() == id1);
        let found2 = all_lists.iter().any(|l| **l.get_id() == id2);

        assert!(found1, "List 1 should be found");
        assert!(found2, "List 2 should be found");
    }

    #[tokio::test]
    async fn test_delete_site_pack() {
        let mut ctx = setup_test_manager();

        let list = ctx
            .manager
            .add_local_site_pack("Delete Me", None, None)
            .await
            .unwrap();
        list.write().unwrap().reload_db().unwrap();
        let site_pack_uuid = list.read().unwrap().get_id().to_string();
        let db_path = list.read().unwrap().get_db_path().clone();

        // Verify it's there
        assert!(
            ctx.manager
                .site_packs
                .contains_key(&SitePackId::try_new(site_pack_uuid.clone()).unwrap())
        );

        // DROP the list reference so RocksDB can close the DB before we delete the directory
        drop(list);

        ctx.manager
            .delete_site_pack(&SitePackId::try_new(site_pack_uuid.clone()).unwrap())
            .unwrap();

        // Verify it's gone from memory
        assert!(
            !ctx.manager
                .site_packs
                .contains_key(&SitePackId::try_new(site_pack_uuid).unwrap())
        );
        // Verify DB directory is gone
        assert!(!db_path.exists());
    }

    #[tokio::test]
    async fn test_delete_locked_site_pack_fails() {
        let mut ctx = setup_test_manager();

        let list = ctx
            .manager
            .add_local_site_pack("Blocked List", None, None)
            .await
            .unwrap();
        list.write().unwrap().reload_db().unwrap();
        let site_pack_uuid = list.read().unwrap().get_id().to_string();

        let block_id = ctx
            .manager
            .create_network_block("Test Block".to_string())
            .unwrap();
        ctx.manager
            .add_network_block_to_site_pack(
                &block_id,
                &SitePackId::try_new(site_pack_uuid.clone()).unwrap(),
            )
            .unwrap();

        // Lock the block
        let lock_end_time = Local::now() + chrono::Duration::hours(1);
        let lock = Lock::from(LockState::ActiveUntilLockEnd { end: lock_end_time });
        ctx.manager.set_lock(&block_id, lock).unwrap();

        let result = ctx
            .manager
            .delete_site_pack(&SitePackId::try_new(site_pack_uuid).unwrap());
        assert!(matches!(
            result,
            Err(NetworkManagerOpErr::SitePackIsLocked { .. })
        ));
    }

    // ── Lock-state rule (Issue 3 canonical invariant) ──────────────────

    /// Builds a synced local pack attached to a fresh block, returning the
    /// pack id and the block id.
    async fn attach_pack_to_block(
        ctx: &mut TestContext,
    ) -> (SitePackId, crate::core::NetworkBlockId) {
        let list = ctx
            .manager
            .add_local_site_pack("Lock Rule Pack", None, None)
            .await
            .unwrap();
        list.write().unwrap().reload_db().unwrap();
        let pack_id = list.read().unwrap().get_id().clone();

        let block_id = ctx
            .manager
            .create_network_block("Lock Rule Block".to_string())
            .unwrap();
        ctx.manager
            .add_network_block_to_site_pack(&block_id, &pack_id)
            .unwrap();

        (pack_id, block_id)
    }

    #[tokio::test]
    async fn site_pack_assignment_sql_failures_do_not_change_live_links() {
        use diesel::connection::SimpleConnection;

        let mut ctx = setup_test_manager();
        let (pack_id, attached_block_id) = attach_pack_to_block(&mut ctx).await;
        let detached_block_id = ctx
            .manager
            .create_network_block("Unattached block".to_string())
            .unwrap();

        // Remove only the join table in this isolated test database to cause
        // deterministic failures for both link mutation directions.
        ctx.manager
            .get_db()
            .get_db_connection()
            .unwrap()
            .batch_execute("DROP TABLE network_block_to_site_pack")
            .unwrap();

        assert!(matches!(
            ctx.manager
                .add_network_block_to_site_pack(&detached_block_id, &pack_id),
            Err(NetworkManagerOpErr::DatabaseError { .. })
        ));
        assert!(
            !ctx.manager
                .get_network_block_from(&detached_block_id)
                .unwrap()
                .has_site_pack(&pack_id)
        );

        assert!(matches!(
            ctx.manager
                .remove_network_block_to_site_pack(&attached_block_id, &pack_id),
            Err(NetworkManagerOpErr::DatabaseError { .. })
        ));
        assert!(
            ctx.manager
                .get_network_block_from(&attached_block_id)
                .unwrap()
                .has_site_pack(&pack_id)
        );
    }

    fn lock_block_until_end(manager: &mut NetworkManager, block_id: &crate::core::NetworkBlockId) {
        let lock_end_time = Local::now() + chrono::Duration::hours(1);
        manager
            .set_lock(
                block_id,
                Lock::from(LockState::ActiveUntilLockEnd { end: lock_end_time }),
            )
            .unwrap();
    }

    #[tokio::test]
    async fn test_site_pack_unlocked_when_only_unlocked_block_references_it() {
        let mut ctx = setup_test_manager();
        let (pack_id, _block_id) = attach_pack_to_block(&mut ctx).await;

        // Synced and referenced, but the referencing block is NOT locked.
        assert!(!ctx.manager.is_site_pack_locked(&pack_id));
    }

    #[tokio::test]
    async fn test_site_pack_locked_when_one_locked_block_references_it() {
        let mut ctx = setup_test_manager();
        let (pack_id, block_id) = attach_pack_to_block(&mut ctx).await;
        lock_block_until_end(&mut ctx.manager, &block_id);

        assert!(ctx.manager.is_site_pack_locked(&pack_id));
    }

    #[tokio::test]
    async fn test_site_pack_locked_when_any_of_multiple_blocks_is_locked() {
        let mut ctx = setup_test_manager();
        let (pack_id, first_block) = attach_pack_to_block(&mut ctx).await;

        // Second block also references the pack but stays unlocked.
        let second_block = ctx
            .manager
            .create_network_block("Unlocked Ref".to_string())
            .unwrap();
        ctx.manager
            .add_network_block_to_site_pack(&second_block, &pack_id)
            .unwrap();

        assert!(!ctx.manager.is_site_pack_locked(&pack_id));

        lock_block_until_end(&mut ctx.manager, &first_block);
        assert!(
            ctx.manager.is_site_pack_locked(&pack_id),
            "one locked referencing block must lock the pack even with unlocked refs"
        );
    }

    #[tokio::test]
    async fn test_unsynced_site_pack_is_never_locked() {
        let mut ctx = setup_test_manager();
        let (pack_id, block_id) = attach_pack_to_block(&mut ctx).await;
        lock_block_until_end(&mut ctx.manager, &block_id);
        assert!(ctx.manager.is_site_pack_locked(&pack_id));

        // The pack loses its data (e.g. cache cleared): it enforces nothing,
        // so the lock rule no longer applies — it must stay resyncable so the
        // locked block can re-acquire data.
        ctx.manager
            .site_packs
            .get(&pack_id)
            .unwrap()
            .write()
            .unwrap()
            .close_db();
        assert!(!ctx.manager.is_site_pack_locked(&pack_id));
    }

    #[tokio::test]
    async fn test_delete_site_pack_source_refused_when_locked() {
        let mut ctx = setup_test_manager();
        let (pack_id, block_id) = attach_pack_to_block(&mut ctx).await;
        ctx.manager
            .add_site_pack_source(
                &pack_id,
                "https://example.com/list.txt",
                SitePackSourceType::Url,
                SitePackFormat::Standard,
            )
            .unwrap();
        let source_id = *ctx.manager.get_site_pack_sources(&pack_id).unwrap()[0].id;
        lock_block_until_end(&mut ctx.manager, &block_id);

        let result = ctx.manager.delete_site_pack_source(source_id);
        assert!(matches!(
            result,
            Err(NetworkManagerOpErr::SitePackIsLocked { .. })
        ));
    }

    #[tokio::test]
    async fn test_site_pack_busy_guard_rejects_concurrent_syncs() {
        let mut ctx = setup_test_manager();
        let (pack_id, _block_id) = attach_pack_to_block(&mut ctx).await;

        let guard = ctx.manager.begin_site_pack_sync(&pack_id).unwrap();
        assert!(ctx.manager.is_site_pack_syncing(&pack_id));

        // A second begin for the same pack is refused.
        let second = ctx.manager.begin_site_pack_sync(&pack_id);
        assert!(matches!(
            second,
            Err(NetworkManagerOpErr::SitePackBusy { .. })
        ));

        // Delete while syncing is refused too.
        let delete = ctx.manager.delete_site_pack(&pack_id);
        assert!(matches!(
            delete,
            Err(NetworkManagerOpErr::SitePackBusy { .. })
        ));

        // Dropping the guard (stream end/cancel) releases the slot.
        drop(guard);
        assert!(!ctx.manager.is_site_pack_syncing(&pack_id));
        assert!(ctx.manager.begin_site_pack_sync(&pack_id).is_ok());
    }

    #[tokio::test]
    async fn test_site_pack_sources() {
        let mut ctx = setup_test_manager();
        let list = ctx
            .manager
            .add_local_site_pack("Sources List", None, None)
            .await
            .unwrap();
        list.write().unwrap().reload_db().unwrap();
        let site_pack_uuid = list.read().unwrap().get_id().to_string();

        ctx.manager
            .add_site_pack_source(
                &SitePackId::try_new(site_pack_uuid.clone()).unwrap(),
                "https://example.com/list.txt",
                SitePackSourceType::Url,
                SitePackFormat::Standard,
            )
            .unwrap();

        let sources = ctx
            .manager
            .get_site_pack_sources(&SitePackId::try_new(site_pack_uuid.clone()).unwrap())
            .unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].source, "https://example.com/list.txt");

        let source_uuid = *sources[0].id;

        ctx.manager.delete_site_pack_source(source_uuid).unwrap();

        let sources_after = ctx
            .manager
            .get_site_pack_sources(&SitePackId::try_new(site_pack_uuid).unwrap())
            .unwrap();
        assert_eq!(sources_after.len(), 0);
    }

    // ── commit_site_pack_update ───────────────────────────────────────

    use crate::core::network_block::site_pack::site_pack_db::{NewPackMetaModel, hash_host};
    use crate::service::content_updater::{StagedContentUpdate, StagedSitePack};

    /// Builds a staged site-pack update whose staging directory contains a
    /// valid pack database with `hosts`.
    fn make_staged_site_pack(
        parent: &std::path::Path,
        remote_id: &str,
        version: &str,
        hosts: &[&str],
    ) -> StagedSitePack {
        let unique = Uuid::new_v4();
        let staging_dir = parent.join(format!(".staging-{unique}"));
        std::fs::create_dir_all(&staging_dir).unwrap();

        let db = SitePackDB::from(&staging_dir.join("pack.db")).unwrap();
        let hashes: Vec<UriHash> = hosts.iter().map(|host| hash_host(host)).collect();
        db.insert_entries(&hashes).unwrap();
        db.insert_pack_meta(NewPackMetaModel {
            id: remote_id.to_string(),
            format_version: "1.0".to_string(),
            name: None,
            entry_count: hosts.len() as i32,
            built_at: chrono::Utc::now().to_rfc3339(),
        })
        .unwrap();

        StagedSitePack {
            remote_id: typed_remote_id(remote_id),
            new_version: typed_version(version),
            archive_path: parent.join("backup.zip"),
            staging_dir,
        }
    }

    #[tokio::test]
    async fn extends_existing_category_only_after_sync_and_preserves_lock_on_downgrade() {
        use crate::manager::network::DebugProPolicy;
        let mut ctx = setup_test_manager();
        let free_id = SitePackId::try_new("pack-gambling-free".to_string()).unwrap();
        let block_id = ctx
            .manager
            .get_all_network_blocks()
            .into_iter()
            .find(|block| block.get_site_packs().contains_key(&free_id))
            .unwrap()
            .get_id();
        let remote = typed_remote_id("pack-gambling-pro");
        ctx.manager
            .add_remote_site_pack_from_updater(
                &remote,
                "Gambling Extended",
                None,
                true,
                &typed_version("1.0.0"),
            )
            .await
            .unwrap();
        let pro_id = SitePackId::try_new(
            ctx.manager
                .db
                .get_site_pack_by_remote_id(&remote)
                .unwrap()
                .id,
        )
        .unwrap();
        ctx.manager.attach_ready_extended_categories().unwrap();
        assert!(
            !ctx.manager
                .get_network_block_from(&block_id)
                .unwrap()
                .get_site_packs()
                .contains_key(&pro_id)
        );
        ctx.manager
            .commit_site_pack_update(make_staged_site_pack(
                ctx._temp_dir.path(),
                "pack-gambling-pro",
                "1.0.0",
                &["extended.example.com"],
            ))
            .unwrap();
        ctx.manager.set_debug_pro_policy(DebugProPolicy::Free);
        ctx.manager.attach_ready_extended_categories().unwrap();
        assert!(
            !ctx.manager
                .get_network_block_from(&block_id)
                .unwrap()
                .get_site_packs()
                .contains_key(&pro_id)
        );
        ctx.manager
            .set_lock(
                &block_id,
                Lock::from(LockState::ActiveUntilLockEnd {
                    end: Local::now() + chrono::Duration::hours(1),
                }),
            )
            .unwrap();
        ctx.manager.set_debug_pro_policy(DebugProPolicy::Pro);
        ctx.manager.attach_ready_extended_categories().unwrap();
        ctx.manager.attach_ready_extended_categories().unwrap();
        ctx.manager.set_debug_pro_policy(DebugProPolicy::Free);
        ctx.manager.attach_ready_extended_categories().unwrap();
        let block = ctx.manager.get_network_block_from(&block_id).unwrap();
        assert!(block.get_site_packs().contains_key(&free_id));
        assert!(block.get_site_packs().contains_key(&pro_id));
        assert_eq!(block.get_site_packs().len(), 2);
        assert!(block.is_locked(&crate::trusted_time::locking_now()));
    }

    #[tokio::test]
    async fn commit_site_pack_update_applies_in_place_and_keeps_block_references() {
        let mut ctx = setup_test_manager();
        let temp = ctx._temp_dir.path().to_path_buf();

        // A remote pack, first synced with v1.0 content, then connected to a
        // network block. (Registered at 0.9 so the staged 1.0 commit applies.)
        ctx.manager
            .add_remote_site_pack_from_updater(
                &typed_remote_id("remote-1"),
                "Remote Pack",
                None,
                false,
                &typed_version("0.9.0"),
            )
            .await
            .unwrap();
        ctx.manager
            .commit_site_pack_update(make_staged_site_pack(
                &temp,
                "remote-1",
                "1.0.0",
                &["old.example.com"],
            ))
            .unwrap();
        let pack_id = ctx
            .manager
            .db
            .get_site_pack_by_remote_id("remote-1")
            .unwrap()
            .id;
        let pack_id = SitePackId::try_new(pack_id).unwrap();

        let block_id = ctx
            .manager
            .create_network_block("Test Block".to_string())
            .unwrap();
        ctx.manager
            .add_network_block_to_site_pack(&block_id, &pack_id)
            .unwrap();

        // Commit a staged update (as the content updater would produce it).
        let staged = make_staged_site_pack(&temp, "remote-1", "1.1.0", &["new.example.com"]);
        ctx.manager.commit_site_pack_update(staged).unwrap();

        // The SAME pack id is still referenced by the block (MGR-01: no
        // UUID churn, no re-pointing, no orphaned join rows).
        let block = ctx.manager.get_network_block_from(&block_id).unwrap();
        assert!(
            block.has_site_pack(&pack_id),
            "the block must still reference the same pack id"
        );
        let pack = ctx.manager.get_site_pack(&pack_id).unwrap();
        assert!(pack.blocking_result("new.example.com").is_blocked());
        assert!(!pack.blocking_result("old.example.com").is_blocked());
        assert_eq!(pack.get_version().map(AsRef::as_ref), Some("1.1.0"));

        // The DB row is the same row, now with the new version.
        let row = ctx
            .manager
            .db
            .get_site_pack_by_remote_id("remote-1")
            .unwrap();
        assert_eq!(row.id, pack_id.to_string());
        assert_eq!(row.version.as_deref(), Some("1.1.0"));

        // No staging/old litter remains in the packs dir.
        let leftovers: Vec<String> = std::fs::read_dir(&temp)
            .unwrap()
            .filter_map(|error| error.ok())
            .map(|error| error.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains("staging") || name.contains(".old-"))
            .collect();
        assert!(leftovers.is_empty(), "staging/old dirs must be cleaned up");
    }

    #[tokio::test]
    async fn commit_site_pack_update_recovers_missing_data_at_same_version() {
        let mut ctx = setup_test_manager();
        let temp = ctx._temp_dir.path().to_path_buf();

        ctx.manager
            .add_remote_site_pack_from_updater(
                &typed_remote_id("remote-missing"),
                "Remote Pack",
                None,
                false,
                &typed_version("1.0.0"),
            )
            .await
            .unwrap();
        let pack_id = SitePackId::try_new(
            ctx.manager
                .db
                .get_site_pack_by_remote_id("remote-missing")
                .unwrap()
                .id,
        )
        .unwrap();
        assert!(!ctx.manager.get_site_pack(&pack_id).unwrap().is_synced());

        ctx.manager
            .commit_site_pack_update(make_staged_site_pack(
                &temp,
                "remote-missing",
                "1.0.0",
                &["restored.example.com"],
            ))
            .unwrap();

        let pack = ctx.manager.get_site_pack(&pack_id).unwrap();
        assert!(pack.is_synced());
        assert!(pack.blocking_result("restored.example.com").is_blocked());
        assert_eq!(pack.get_version().map(AsRef::as_ref), Some("1.0.0"));
    }

    #[tokio::test]
    async fn commit_site_pack_update_skips_when_not_newer() {
        let mut ctx = setup_test_manager();
        let temp = ctx._temp_dir.path().to_path_buf();

        ctx.manager
            .add_remote_site_pack_from_updater(
                &typed_remote_id("remote-1"),
                "Remote Pack",
                None,
                false,
                &typed_version("1.0.0"),
            )
            .await
            .unwrap();

        ctx.manager
            .commit_site_pack_update(make_staged_site_pack(
                &temp,
                "remote-1",
                "1.1.0",
                &["v1.example.com"],
            ))
            .unwrap();

        // A concurrent/duplicate caller staging the SAME version must be a
        // defined no-op: Ok, and nothing changes (SVC-02 requirement 3).
        let duplicate = make_staged_site_pack(&temp, "remote-1", "1.1.0", &["v2.example.com"]);
        ctx.manager.commit_site_pack_update(duplicate).unwrap();

        let pack_id = ctx
            .manager
            .db
            .get_site_pack_by_remote_id("remote-1")
            .unwrap()
            .id;
        {
            let pack = ctx
                .manager
                .get_site_pack(&SitePackId::try_new(pack_id.clone()).unwrap())
                .unwrap();
            assert!(
                pack.blocking_result("v1.example.com").is_blocked(),
                "the first committed content must be unchanged"
            );
            assert!(!pack.blocking_result("v2.example.com").is_blocked());
        }

        // An OLDER version is also a no-op.
        ctx.manager
            .commit_site_pack_update(make_staged_site_pack(
                &temp,
                "remote-1",
                "1.0.0",
                &["old.example.com"],
            ))
            .unwrap();
        let pack = ctx
            .manager
            .get_site_pack(&SitePackId::try_new(pack_id).unwrap())
            .unwrap();
        assert!(pack.blocking_result("v1.example.com").is_blocked());
        assert_eq!(pack.get_version().map(AsRef::as_ref), Some("1.1.0"));
    }

    #[tokio::test]
    async fn commit_site_pack_update_failure_preserves_the_previous_pack() {
        let mut ctx = setup_test_manager();
        let temp = ctx._temp_dir.path().to_path_buf();

        ctx.manager
            .add_remote_site_pack_from_updater(
                &typed_remote_id("remote-1"),
                "Remote Pack",
                None,
                false,
                &typed_version("1.0.0"),
            )
            .await
            .unwrap();
        ctx.manager
            .commit_site_pack_update(make_staged_site_pack(
                &temp,
                "remote-1",
                "1.1.0",
                &["v1.example.com"],
            ))
            .unwrap();

        // A staged "update" whose database is garbage must fail the commit
        // and leave the previous valid pack fully usable.
        let unique = Uuid::new_v4();
        let bad_staging = temp.join(format!(".staging-{unique}"));
        std::fs::create_dir_all(&bad_staging).unwrap();
        std::fs::write(bad_staging.join("pack.db"), "not a sqlite file").unwrap();
        let bad = StagedSitePack {
            remote_id: typed_remote_id("remote-1"),
            new_version: typed_version("1.2.0"),
            archive_path: temp.join("backup.zip"),
            staging_dir: bad_staging,
        };

        let result = ctx.manager.commit_site_pack_update(bad);
        assert!(result.is_err(), "a corrupt staged database must fail");

        let pack_id = ctx
            .manager
            .db
            .get_site_pack_by_remote_id("remote-1")
            .unwrap()
            .id;
        let pack = ctx
            .manager
            .get_site_pack(&SitePackId::try_new(pack_id).unwrap())
            .unwrap();
        assert!(
            pack.blocking_result("v1.example.com").is_blocked(),
            "the previous pack must survive a failed update"
        );
        assert_eq!(pack.get_version().map(AsRef::as_ref), Some("1.1.0"));
    }

    #[tokio::test]
    async fn concurrent_commits_have_defined_behavior() {
        let ctx = setup_test_manager();
        let temp = ctx._temp_dir.path().to_path_buf();

        // Move the manager behind the same Arc<RwLock> the engine uses.
        let manager_arc: Arc<tokio::sync::RwLock<NetworkManager>> =
            Arc::new(tokio::sync::RwLock::new(ctx.manager));
        {
            let mut manager = manager_arc.write().await;
            manager
                .add_remote_site_pack_from_updater(
                    &typed_remote_id("remote-1"),
                    "Remote Pack",
                    None,
                    false,
                    &typed_version("1.0.0"),
                )
                .await
                .unwrap();
        }

        // Two callers stage and commit the same pack update concurrently
        // (error.g. background loop racing a user-triggered update). The commit
        // re-checks the version under the lock, so exactly one applies the
        // data and the other is a no-op — no corruption, no error.
        let first = {
            let staged = StagedContentUpdate {
                site_packs: vec![make_staged_site_pack(
                    &temp,
                    "remote-1",
                    "1.1.0",
                    &["a.example.com"],
                )],
                resistance_scripts: None,
                staging_errors: Vec::new(),
            };
            let manager = manager_arc.clone();
            tokio::spawn(async move {
                manager
                    .write()
                    .await
                    .apply_staged_content_updates(staged)
                    .await
            })
        };
        let second = {
            let staged = StagedContentUpdate {
                site_packs: vec![make_staged_site_pack(
                    &temp,
                    "remote-1",
                    "1.1.0",
                    &["b.example.com"],
                )],
                resistance_scripts: None,
                staging_errors: Vec::new(),
            };
            let manager = manager_arc.clone();
            tokio::spawn(async move {
                manager
                    .write()
                    .await
                    .apply_staged_content_updates(staged)
                    .await
            })
        };

        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();

        // Final state is consistent: one version, one row, one pack.
        let contains_a;
        let contains_b;
        {
            let manager = manager_arc.read().await;
            let pack_id = manager
                .db
                .get_site_pack_by_remote_id("remote-1")
                .unwrap()
                .id;
            let pack = manager
                .get_site_pack(&SitePackId::try_new(pack_id).unwrap())
                .unwrap();
            assert_eq!(pack.get_version().map(AsRef::as_ref), Some("1.1.0"));
            contains_a = pack.blocking_result("a.example.com").is_blocked();
            contains_b = pack.blocking_result("b.example.com").is_blocked();
        }
        assert!(
            contains_a ^ contains_b,
            "exactly one of the concurrent commits must have applied (a={contains_a}, b={contains_b})"
        );

        // One row only.
        let count = ctx._temp_dir.path().join("test_db.sqlite");
        let db = EngineDB::from(&count).unwrap();
        let rows = db.get_site_pack_by_remote_id("remote-1").unwrap();
        assert_eq!(rows.remote_id.as_deref(), Some("remote-1"));
    }

    #[tokio::test]
    async fn add_remote_site_pack_db_failure_does_not_publish_memory() {
        use diesel::connection::SimpleConnection;

        let mut ctx = setup_test_manager();
        let mut connection = ctx.manager.db.get_db_connection().unwrap();
        connection
            .batch_execute(
                "CREATE TRIGGER reject_remote_pack BEFORE INSERT ON site_packs
                 BEGIN SELECT RAISE(ABORT, 'injected remote pack write failure'); END;",
            )
            .unwrap();
        drop(connection);

        let before_count = ctx.manager.site_packs.len();
        let result = ctx
            .manager
            .add_remote_site_pack_from_updater(
                &typed_remote_id("remote-fail"),
                "Remote Fail",
                None,
                false,
                &typed_version("1.0.0"),
            )
            .await;

        assert!(result.is_err());
        assert_eq!(
            ctx.manager.site_packs.len(),
            before_count,
            "failed DB insert must never leave a ghost pack in memory"
        );
    }

    #[tokio::test]
    async fn failed_new_local_import_stays_unsynced_without_empty_pack_db() {
        use futures::StreamExt;

        let mut ctx = setup_test_manager();
        let missing_file = ctx._temp_dir.path().join("does-not-exist.txt");
        let source = local_source(
            &SitePackId::try_new("provisional".to_string()).unwrap(),
            &missing_file,
        );
        let mut stream = ctx
            .manager
            .import_site_pack("Unpopulated Pack", None, None, vec![source])
            .await
            .unwrap();

        let mut pack_id = None;
        let mut saw_failed = false;
        while let Some(status) = stream.next().await {
            match status {
                SitePackCreationStatus::Started { site_pack_id, .. } => {
                    pack_id = Some(site_pack_id);
                }
                SitePackCreationStatus::Failed { .. } => {
                    saw_failed = true;
                }
                _ => {}
            }
        }
        assert!(saw_failed);
        let pack_id = pack_id.expect("started event should include site pack id");
        let pack = ctx.manager.get_site_pack(&pack_id).unwrap();
        assert!(
            !pack.is_synced(),
            "a newly created local pack whose initial import failed must stay unsynced"
        );
        assert!(
            !pack.get_db_path().join("pack.db").exists(),
            "no empty pack.db should exist on disk before a valid import completes"
        );
    }

    #[test]
    fn temp_file_cleanup_removes_archive_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("temp_archive.zip");
        std::fs::write(&zip_path, b"dummy").unwrap();
        assert!(zip_path.exists());
        {
            let _cleanup = TempFileCleanup(zip_path.clone());
        }
        assert!(
            !zip_path.exists(),
            "TempFileCleanup must delete temporary archive on drop"
        );
    }
