    use super::*;
    use crate::core::network_block::UriHash;
    use crate::core::network_block::site_pack::importer::{
        SitePackFormat, SitePackId, SitePackSource, SitePackSourceId, SitePackSourceType,
    };
    use crate::core::network_block::site_pack::site_pack_db::hash_host;
    use axum::routing::get;
    use std::path::Path;
    use tempfile::tempdir;
    use uuid::Uuid;

    fn test_db(db_path: &Path) -> SitePackDB {
        SitePackDB::from(db_path).expect("failed to create test site pack db")
    }

    fn file_source(path: &str, format: SitePackFormat) -> SitePackSource {
        SitePackSource {
            id: SitePackSourceId::new(Uuid::now_v7()),
            site_pack_id: SitePackId::try_new("test-pack").unwrap(),
            source: path.to_string(),
            source_type: SitePackSourceType::File,
            format,
        }
    }

    fn url_source(url: String, format: SitePackFormat) -> SitePackSource {
        SitePackSource {
            id: SitePackSourceId::new(Uuid::now_v7()),
            site_pack_id: SitePackId::try_new("test-pack").unwrap(),
            source: url,
            source_type: SitePackSourceType::Url,
            format,
        }
    }

    async fn run_import(
        db: &SitePackDB,
        sources: Vec<SitePackSource>,
    ) -> Vec<SitePackCreationStatus> {
        let temp = tempdir().unwrap();
        Importer::import_sources(
            db,
            sources,
            temp.path().to_path_buf(),
            SitePackId::try_new("test-pack").unwrap(),
        )
        .collect()
        .await
    }

    fn text_source(text: &str) -> SitePackSource {
        SitePackSource {
            source_type: SitePackSourceType::Text,
            ..file_source(text, SitePackFormat::Auto)
        }
    }

    #[tokio::test]
    async fn inline_sources_import_and_deduplicate_on_reimport() {
        let temp = tempdir().unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let sources = vec![
            text_source("# comment\r\nexample.com\r\nexample.com\ninvalid..com\n"),
            text_source("0.0.0.0 example.com ads.example.com\n"),
            text_source("||tracker.example.com^\n"),
        ];
        for _ in 0..2 {
            let statuses = run_import(&db, sources.clone()).await;
            assert!(matches!(
                statuses.last(),
                Some(SitePackCreationStatus::Completed { .. })
            ));
            assert_eq!(db.count_entries().unwrap(), 3);
            assert_eq!(db.get_entry_count().unwrap(), 3);
            for domain in ["example.com", "ads.example.com", "tracker.example.com"] {
                assert!(db.blocking_result(&hash_host(domain)).unwrap().is_blocked());
            }
        }
    }

    #[tokio::test]
    async fn invalid_inline_sources_fail_before_clearing_existing_entries() {
        let temp = tempdir().unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(&db, vec![text_source("example.com")]).await;
        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        for invalid in [
            "",
            "  \n# comment\n",
            "bad..com",
            "https://example.com",
            "@@||example.com^",
        ] {
            let statuses = run_import(&db, vec![text_source(invalid)]).await;
            assert!(matches!(
                statuses.last(),
                Some(SitePackCreationStatus::Failed { .. })
            ));
            assert_eq!(db.count_entries().unwrap(), 1);
        }
        let oversized = " ".repeat(MAX_INLINE_SOURCE_BYTES + 1);
        assert!(Importer::validate_inline_source(&oversized, SitePackFormat::Auto).is_err());
    }

    #[tokio::test]
    async fn inline_sources_survive_database_reopen_and_backup_restore() {
        use crate::db::{
            EngineDB,
            models::{SitePackModel, SitePackSourceModel},
        };
        use crate::manager::network::backup::BackupSitePackSource;

        let temp = tempdir().unwrap();
        let db_path = temp.path().join("engine.db");
        let source = text_source("# my list\r\nexample.com\r\nads.example.com");
        let pack_id = source.site_pack_id.to_string();
        {
            let engine_db = EngineDB::from(&db_path).unwrap();
            engine_db
                .add_local_site_pack_with_sources(
                    &pack_id,
                    "Inline pack",
                    None,
                    None,
                    std::slice::from_ref(&source),
                )
                .unwrap();
        }
        let engine_db = EngineDB::from(&db_path).unwrap();
        let persisted = engine_db
            .get_site_pack_sources(&pack_id)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(persisted.source, source.source);
        assert_eq!(persisted.source_type, "text");
        assert_eq!(persisted.format, "auto");

        let backup = BackupSitePackSource {
            source: persisted.source,
            source_type: persisted.source_type,
            format: persisted.format,
        };
        let json = serde_json::to_string(&backup).unwrap();
        let restored: BackupSitePackSource = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, backup);

        let restored_db = EngineDB::from(&temp.path().join("restored.db")).unwrap();
        let restored_source = SitePackSourceModel {
            id: Uuid::now_v7().to_string(),
            site_pack_id: pack_id.clone(),
            source: restored.source,
            source_type: restored.source_type,
            format: restored.format,
        };
        let pack = SitePackModel {
            id: pack_id.clone(),
            remote_id: None,
            name: "Inline pack".into(),
            description: None,
            requires_pro: true,
            last_updated_at: None,
            version: None,
            is_ignored: false,
            icon: None,
        };
        assert!(
            restored_db
                .restore_missing_site_pack(&pack, &[restored_source])
                .unwrap()
        );
        let row = restored_db
            .get_site_pack_sources(&pack_id)
            .unwrap()
            .pop()
            .unwrap();
        let reconstructed = SitePackSource {
            id: SitePackSourceId::from(Uuid::parse_str(&row.id).unwrap()),
            site_pack_id: SitePackId::try_new(row.site_pack_id).unwrap(),
            source: row.source,
            source_type: row.source_type.parse().unwrap(),
            format: row.format.parse().unwrap(),
        };
        let pack_db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(&pack_db, vec![reconstructed]).await;
        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(pack_db.count_entries().unwrap(), 2);
    }

    #[tokio::test]
    async fn imports_wildcard_file_with_hashes() {
        let temp = tempdir().unwrap();
        let list_path = temp.path().join("list.txt");
        std::fs::write(&list_path, "# comment\nexample.com\nads.example.com\n").unwrap();

        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                list_path.to_str().unwrap(),
                SitePackFormat::WildCardDomains,
            )],
        )
        .await;

        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 2);
        assert_eq!(db.get_entry_count().unwrap(), 2);
        assert!(
            db.blocking_result(&hash_host("example.com"))
                .unwrap()
                .is_blocked()
        );
        assert!(
            db.blocking_result(&hash_host("ads.example.com"))
                .unwrap()
                .is_blocked()
        );
        assert!(
            !db.blocking_result(&hash_host("not-in-list.com"))
                .unwrap()
                .is_blocked()
        );
    }

    #[tokio::test]
    async fn auto_detects_hosts_format() {
        let temp = tempdir().unwrap();
        let list_path = temp.path().join("list.txt");
        std::fs::write(
            &list_path,
            "# comment\n0.0.0.0 example.com\n127.0.0.1 www.example.com\n",
        )
        .unwrap();

        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                list_path.to_str().unwrap(),
                SitePackFormat::Auto,
            )],
        )
        .await;

        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 2);
        assert!(
            db.blocking_result(&hash_host("www.example.com"))
                .unwrap()
                .is_blocked()
        );
    }

    #[tokio::test]
    async fn auto_detects_adblock_format_and_ignores_exceptions() {
        let temp = tempdir().unwrap();
        let list_path = temp.path().join("list.txt");
        std::fs::write(
            &list_path,
            "[Adblock Plus]\n! Title: Light\n||example.com^\n@@||allowed.com^\n||ads.example.com^\n",
        )
        .unwrap();

        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                list_path.to_str().unwrap(),
                SitePackFormat::Auto,
            )],
        )
        .await;

        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 2);
        assert!(
            db.blocking_result(&hash_host("example.com"))
                .unwrap()
                .is_blocked()
        );
        assert!(
            !db.blocking_result(&hash_host("allowed.com"))
                .unwrap()
                .is_blocked()
        );
    }

    #[tokio::test]
    async fn inserts_in_batches_of_5000() {
        let temp = tempdir().unwrap();
        let list_path = temp.path().join("list.txt");
        let mut content = String::new();
        for index in 0..12_000 {
            content.push_str(&format!("domain{index}.com\n"));
        }
        std::fs::write(&list_path, content).unwrap();

        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                list_path.to_str().unwrap(),
                SitePackFormat::WildCardDomains,
            )],
        )
        .await;

        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 12_000);
        assert!(
            db.blocking_result(&hash_host("domain11999.com"))
                .unwrap()
                .is_blocked()
        );
    }

    #[test]
    fn flush_entry_batch_sorts_and_deduplicates_signed_hashes() {
        let temp = tempdir().unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let mut batch = vec![
            EntryModel {
                host_hash: u64::MAX as i64,
            },
            EntryModel { host_hash: 1 },
            EntryModel {
                host_hash: u64::MAX as i64,
            },
            EntryModel { host_hash: 0 },
            EntryModel { host_hash: 1 },
        ];
        let cancel = AtomicBool::new(false);

        assert_eq!(flush_entry_batch(&db, &mut batch, &cancel).unwrap(), Some(3));
        assert!(batch.is_empty());
        assert_eq!(db.count_entries().unwrap(), 3);
        for hash in [0, 1, u64::MAX] {
            assert!(
                db.blocking_result(&UriHash::new(hash))
                    .unwrap()
                    .is_blocked()
            );
        }
    }

    #[test]
    fn flush_entry_batch_honors_cooperative_cancellation() {
        let temp = tempdir().unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let mut batch: Vec<EntryModel> = (0..1_000)
            .map(|value| EntryModel { host_hash: value })
            .collect();
        let cancel = AtomicBool::new(true);

        assert_eq!(flush_entry_batch(&db, &mut batch, &cancel).unwrap(), None);
        assert!(batch.is_empty());
        assert_eq!(db.count_entries().unwrap(), 0);
    }

    #[tokio::test]
    async fn writer_pipeline_handles_multiple_full_batches_and_duplicates() {
        let temp = tempdir().unwrap();
        let list_path = temp.path().join("large-list.txt");
        let mut content = String::with_capacity(3_000_000);
        for index in 0..115_000 {
            content.push_str(&format!("domain{index}.com\n"));
        }
        for index in 0..5_000 {
            content.push_str(&format!("domain{index}.com\n"));
        }
        std::fs::write(&list_path, content).unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                list_path.to_str().unwrap(),
                SitePackFormat::WildCardDomains,
            )],
        )
        .await;
        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 115_000);
        assert!(
            db.blocking_result(&hash_host("domain114999.com"))
                .unwrap()
                .is_blocked()
        );
    }

    #[tokio::test]
    async fn duplicate_domains_are_ignored() {
        let temp = tempdir().unwrap();
        let list_path = temp.path().join("list.txt");
        std::fs::write(&list_path, "example.com\nexample.com\nexample.com\n").unwrap();

        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                list_path.to_str().unwrap(),
                SitePackFormat::WildCardDomains,
            )],
        )
        .await;

        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 1);
    }

    #[tokio::test]
    async fn oversized_line_is_drained_without_unbounded_allocation() {
        let mut data = vec![b'x'; MAX_IMPORT_LINE_BYTES * 128];
        data.extend_from_slice(b"\nexample.com\n");
        let mut reader = BufReader::new(data.as_slice());
        let mut line = Vec::new();
        let (consumed, oversized) = read_bounded_line(&mut reader, &mut line).await.unwrap();
        assert!(oversized);
        assert_eq!(consumed, MAX_IMPORT_LINE_BYTES * 128 + 1);
        assert!(line.capacity() <= MAX_IMPORT_LINE_BYTES * 2);
        let (consumed, oversized) = read_bounded_line(&mut reader, &mut line).await.unwrap();
        assert!(!oversized);
        assert_eq!(consumed, "example.com\n".len());
        assert_eq!(line, b"example.com\n");
    }

    #[tokio::test]
    async fn oversized_host_rule_is_skipped_and_valid_rule_after_it_imported() {
        let temp = tempdir().unwrap();
        let list_path = temp.path().join("oversized.txt");
        let mut input = vec![b'x'; MAX_IMPORT_LINE_BYTES * 8];
        input.extend_from_slice(b"\nexample.com\n");
        std::fs::write(&list_path, input).unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                list_path.to_str().unwrap(),
                SitePackFormat::WildCardDomains,
            )],
        )
        .await;
        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 1);
    }

    #[tokio::test]
    async fn malformed_lines_are_skipped() {
        // Real-world lists contain bare IPs, underscore domains and odd
        // lines: valid entries must be imported and the rest skipped.
        let temp = tempdir().unwrap();
        let list_path = temp.path().join("list.txt");
        std::fs::write(
            &list_path,
            "example.com\n1.0.0.4\n_domainkey.youtube.com\nbad..com\n0.0.0.0 hosts-line.com\n",
        )
        .unwrap();

        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                list_path.to_str().unwrap(),
                SitePackFormat::WildCardDomains,
            )],
        )
        .await;

        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        // example.com, 1.0.0.4 (accepted as an entry) and the underscore
        // domain are imported; "bad..com" and the hosts-format line are
        // skipped.
        assert_eq!(db.count_entries().unwrap(), 3);
        assert!(
            db.blocking_result(&hash_host("example.com"))
                .unwrap()
                .is_blocked()
        );
        assert!(
            db.blocking_result(&hash_host("1.0.0.4"))
                .unwrap()
                .is_blocked()
        );
        assert!(
            db.blocking_result(&hash_host("_domainkey.youtube.com"))
                .unwrap()
                .is_blocked()
        );
        assert!(
            !db.blocking_result(&hash_host("hosts-line.com"))
                .unwrap()
                .is_blocked()
        );
    }

    #[tokio::test]
    async fn missing_file_fails_the_import() {
        let temp = tempdir().unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                temp.path().join("does-not-exist.txt").to_str().unwrap(),
                SitePackFormat::WildCardDomains,
            )],
        )
        .await;

        assert!(statuses.iter().any(|status| matches!(
            status,
            SitePackCreationStatus::Failed {
                phase: Some(SitePackImportPhase::Importing),
                ..
            }
        )));
    }

    #[tokio::test]
    async fn reports_progress_and_completion() {
        let temp = tempdir().unwrap();
        let list_path = temp.path().join("list.txt");
        let mut content = String::new();
        for index in 0..200 {
            content.push_str(&format!("domain{index}.com\n"));
        }
        std::fs::write(&list_path, content).unwrap();

        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                list_path.to_str().unwrap(),
                SitePackFormat::WildCardDomains,
            )],
        )
        .await;

        assert!(matches!(
            statuses.first(),
            Some(SitePackCreationStatus::Started { .. })
        ));
        assert!(statuses.iter().any(|status| matches!(
            status,
            SitePackCreationStatus::InProgress {
                phase: SitePackImportPhase::Importing,
                ..
            }
        )));
        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
    }

    #[tokio::test]
    async fn imports_from_url() {
        let router =
            axum::Router::new().route("/list.txt", get(|| async { "example.com\nother.com\n" }));
        let server = axum_test::TestServer::builder()
            .transport(axum_test::Transport::HttpRandomPort)
            .build(router);
        let url = server.server_url("/list.txt").unwrap();

        let temp = tempdir().unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![url_source(url.to_string(), SitePackFormat::WildCardDomains)],
        )
        .await;

        assert!(statuses.iter().any(|status| matches!(
            status,
            SitePackCreationStatus::InProgress {
                phase: SitePackImportPhase::Downloading,
                ..
            }
        )));
        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 2);
        assert!(
            db.blocking_result(&hash_host("example.com"))
                .unwrap()
                .is_blocked()
        );
    }
    #[tokio::test]
    async fn downloads_multiple_sources_concurrently_before_importing() {
        let rendezvous = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let first = rendezvous.clone();
        let second = rendezvous.clone();
        let router = axum::Router::new()
            .route(
                "/first",
                get(move || {
                    let rendezvous = first.clone();
                    async move {
                        rendezvous.wait().await;
                        "example.com\n"
                    }
                }),
            )
            .route(
                "/second",
                get(move || {
                    let rendezvous = second.clone();
                    async move {
                        rendezvous.wait().await;
                        "second.example\n"
                    }
                }),
            );
        let server = axum_test::TestServer::builder()
            .transport(axum_test::Transport::HttpRandomPort)
            .build(router);
        let first_url = server.server_url("/first").unwrap();
        let second_url = server.server_url("/second").unwrap();
        let temp = tempdir().unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let statuses = tokio::time::timeout(
            Duration::from_secs(4),
            run_import(
                &db,
                vec![
                    url_source(first_url.to_string(), SitePackFormat::WildCardDomains),
                    url_source(second_url.to_string(), SitePackFormat::WildCardDomains),
                ],
            ),
        )
        .await
        .expect("downloads should overlap rather than wait for each other");
        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 2);
        let mut previous = 0.0;
        for status in statuses {
            if let SitePackCreationStatus::InProgress { progress, .. } = status {
                assert!(progress.into_inner() >= previous);
                previous = progress.into_inner();
            }
        }
    }

    #[tokio::test]
    async fn downloading_many_sources_uses_bounded_groups() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let active = std::sync::Arc::new(AtomicUsize::new(0));
        let peak = std::sync::Arc::new(AtomicUsize::new(0));
        let requests = active.clone();
        let maximum = peak.clone();
        let router = axum::Router::new().route(
            "/list",
            get(move || {
                let active = requests.clone();
                let peak = maximum.clone();
                async move {
                    let in_flight = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(in_flight, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    "example.com\n"
                }
            }),
        );
        let server = axum_test::TestServer::builder()
            .transport(axum_test::Transport::HttpRandomPort)
            .build(router);
        let url = server.server_url("/list").unwrap().to_string();
        let temp = tempdir().unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let sources = (0..5)
            .map(|_| url_source(url.clone(), SitePackFormat::WildCardDomains))
            .collect();
        let statuses = tokio::time::timeout(Duration::from_secs(5), run_import(&db, sources))
            .await
            .unwrap();
        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 1);
        assert!(peak.load(Ordering::SeqCst) <= MAX_CONCURRENT_DOWNLOADS);
        let mut previous = 0.0;
        for status in statuses {
            if let SitePackCreationStatus::InProgress { progress, .. } = status {
                assert!(progress.into_inner() >= previous);
                previous = progress.into_inner();
            }
        }
    }

    #[tokio::test]
    async fn http_error_during_import_emits_download_failure() {
        let router = axum::Router::new().route(
            "/error",
            get(|| async { (axum::http::StatusCode::BAD_GATEWAY, "temporary failure") }),
        );
        let server = axum_test::TestServer::builder()
            .transport(axum_test::Transport::HttpRandomPort)
            .build(router);
        let url = server.server_url("/error").unwrap();
        let temp = tempdir().unwrap();
        let db = test_db(&temp.path().join("pack.db"));

        let statuses = run_import(
            &db,
            vec![url_source(url.to_string(), SitePackFormat::WildCardDomains)],
        )
        .await;
        assert!(statuses.iter().any(|status| matches!(
            status,
            SitePackCreationStatus::Failed {
                phase: Some(SitePackImportPhase::Downloading),
                ..
            }
        )));
        assert_eq!(db.count_entries().unwrap(), 0);
    }
