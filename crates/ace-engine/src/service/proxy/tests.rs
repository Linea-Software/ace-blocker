use super::*;
#[cfg(target_os = "linux")]
use super::certificates::{ensure_firefox_certificate_policy, publish_firefox_certificate};
#[cfg(target_os = "linux")]
use std::path::Path;

    #[cfg(target_os = "linux")]
    #[test]
    fn firefox_certificate_policy_preserves_existing_settings() {
        let directory = tempfile::tempdir().unwrap();
        let policy_path = directory.path().join("policies.json");
        std::fs::write(
            &policy_path,
            r#"{"policies":{"DisableTelemetry":true,"Certificates":{"Install":["/existing.pem"]}}}"#,
        )
        .unwrap();
        let cert_path = Path::new("/usr/local/share/AceBlocker/certs/mitm_ca.pem");

        assert!(ensure_firefox_certificate_policy(&policy_path, cert_path).unwrap());

        let policy: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&policy_path).unwrap()).unwrap();
        assert_eq!(policy["policies"]["DisableTelemetry"], true);
        let installs = policy["policies"]["Certificates"]["Install"]
            .as_array()
            .unwrap();
        assert!(installs.iter().any(|entry| entry == "/existing.pem"));
        assert!(
            installs
                .iter()
                .any(|entry| entry == cert_path.to_str().unwrap())
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn firefox_certificate_policy_is_idempotent() {
        let directory = tempfile::tempdir().unwrap();
        let policy_path = directory.path().join("policies.json");
        let cert_path = Path::new("/tmp/ace-test-ca.pem");

        assert!(ensure_firefox_certificate_policy(&policy_path, cert_path).unwrap());
        assert!(!ensure_firefox_certificate_policy(&policy_path, cert_path).unwrap());

        let policy: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&policy_path).unwrap()).unwrap();
        let installs = policy["policies"]["Certificates"]["Install"]
            .as_array()
            .unwrap();
        assert_eq!(
            installs
                .iter()
                .filter(|entry| entry.as_str() == cert_path.to_str())
                .count(),
            1
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn firefox_certificate_policy_does_not_overwrite_incompatible_policy() {
        let directory = tempfile::tempdir().unwrap();
        let policy_path = directory.path().join("policies.json");
        let original = r#"{"policies":{"Certificates":{"Install":"managed elsewhere"}}}"#;
        std::fs::write(&policy_path, original).unwrap();

        assert!(
            ensure_firefox_certificate_policy(&policy_path, Path::new("/tmp/ace-test-ca.pem"))
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(policy_path).unwrap(), original);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn firefox_public_certificate_and_policy_are_readable_without_private_key_access() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let private = directory.path().join("private");
        std::fs::create_dir(&private).unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
        let cert = private.join("mitm_ca.pem");
        std::fs::write(&cert, b"public certificate").unwrap();
        let key = private.join("mitm_ca.key");
        std::fs::write(&key, b"private key").unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        let policy = directory.path().join("firefox/policies/policies.json");
        assert!(publish_firefox_certificate(&policy, &cert).unwrap());
        assert!(!publish_firefox_certificate(&policy, &cert).unwrap());
        let public_cert = policy.parent().unwrap().join("ace-blocker-ca.crt");
        assert_eq!(std::fs::read(&public_cert).unwrap(), b"public certificate");
        assert!(!policy.parent().unwrap().join("mitm_ca.key").exists());
        for path in [&policy, &public_cert] {
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o644
            );
        }
        for path in [
            policy.parent().unwrap(),
            policy.parent().unwrap().parent().unwrap(),
        ] {
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
        assert_eq!(
            std::fs::metadata(&private).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&key).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&policy).unwrap()).unwrap();
        assert_eq!(
            document["policies"]["Certificates"]["Install"],
            serde_json::json!([public_cert])
        );
    }

    #[test]
    fn safe_search_replaces_conflicting_and_disguised_parameters() {
        for query in [
            "safe=off&not_safe=active",
            "safe=off&safe=active",
            "sa%66e=off",
        ] {
            let rewritten = enforced_query(query, "safe", "active").unwrap();
            let values: Vec<_> = url::form_urlencoded::parse(rewritten.as_bytes())
                .filter(|(key, _)| key == "safe")
                .map(|(_, value)| value.into_owned())
                .collect();
            assert_eq!(values, ["active"]);
            assert_eq!(enforced_query(&rewritten, "safe", "active"), None);
        }
    }

    #[test]
    fn safe_search_preserves_unrelated_query_encoding() {
        assert_eq!(
            enforced_query("q=some%20text&token=a%2Bb&safe=off", "safe", "active"),
            Some("q=some%20text&token=a%2Bb&safe=active".into())
        );
        assert_eq!(enforced_query("safe=active&q=test", "safe", "active"), None);
    }

    #[test]
    fn safe_search_redirect_preserves_non_get_methods() {
        let location: http::Uri = "https://example.com/search?safe=active".parse().unwrap();
        let response = safe_search_redirect(&location).expect("safe-search redirect should succeed");
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            response
                .headers()
                .get(http::header::LOCATION)
                .unwrap()
                .to_str()
                .unwrap(),
            location.to_string()
        );
    }

    #[tokio::test]
    async fn ip_connect_requires_inspection_when_dns_metadata_is_missing() {
        let (_manager, adapter) = adapter_with_resistance(false).await;
        let decider = ProxyInterceptDecider::new(adapter.policy.clone());
        for target in ["203.0.113.7:443", "[2001:db8::7]:443"] {
            let authority = target.parse().unwrap();
            let meta = ConnMeta {
                client_addr: "127.0.0.1:12345".parse().unwrap(),
                protocol: mitm_proxy::Protocol::Http1,
                is_tls: false,
                authority: target.into(),
            };
            assert!(matches!(
                adapter.inspect_connect(&meta, &authority).await,
                ConnectAction::Continue
            ));
            assert!(decider.should_intercept(&authority, None));
            assert!(adapter.should_terminate_tunnel(&authority, false).await);
            assert!(!adapter.should_terminate_tunnel(&authority, true).await);
            let mut upgraded_meta = meta;
            upgraded_meta.is_tls = true;
            assert!(
                !adapter
                    .should_terminate_upgraded(
                        &upgraded_meta,
                        &"https://ordinary.example/socket".parse().unwrap()
                    )
                    .await
            );
        }
    }

    #[tokio::test]
    async fn interception_is_opaque_by_default_and_enabled_only_by_policy() {
        let (manager, adapter) = adapter_with_resistance(false).await;
        let decider = ProxyInterceptDecider::new(adapter.policy.clone());
        let ordinary: http::uri::Authority = "ordinary.example:443".parse().unwrap();
        let inspected: http::uri::Authority = "example.com:443".parse().unwrap();

        assert!(!decider.should_intercept(&ordinary, None));
        assert!(!decider.should_intercept(&inspected, None));

        {
            let mut manager = manager.write().await;
            manager.set_resistance_mode_enabled(true).unwrap();
        }

        assert!(!decider.should_intercept(&ordinary, None));
        assert!(decider.should_intercept(&inspected, None));
    }

    #[tokio::test]
    async fn loopback_hosts_are_never_intercepted_even_with_regex_or_resistance_policy() {
        let (manager, adapter) = adapter_with_resistance(true).await;
        {
            let mut manager = manager.write().await;
            manager
                .get_resistance_mode_mut()
                .script_tree
                .insert("localhost", "console.log('loopback');".to_string());
            let block_id = manager
                .create_network_block("Regex Block".to_string())
                .unwrap();
            manager
                .add_user_defined_entries(
                    &block_id,
                    vec![crate::core::UserDefinedRule::new(
                        r".*".to_string(),
                        crate::core::UserDefinedRuleType::Regex,
                    )],
                )
                .unwrap();
        }
        let decider = ProxyInterceptDecider::new(adapter.policy.clone());
        for target in ["localhost:443", "127.0.0.1:443", "[::1]:443"] {
            let authority: http::uri::Authority = target.parse().unwrap();
            assert!(
                !decider.should_intercept(&authority, None),
                "loopback host {target} must never be MITM-intercepted in production"
            );
        }
    }

    #[tokio::test]
    async fn proxy_and_h3_policy_reads_never_block_under_network_manager_write_lock() {
        let (manager, adapter) = adapter_with_resistance(true).await;
        let decider = ProxyInterceptDecider::new(adapter.policy.clone());
        let inspected: http::uri::Authority = "example.com:443".parse().unwrap();

        // Hold an exclusive write lock on NetworkManager (simulating a backup
        // restore or policy save). Wait-free snapshot reads must still succeed.
        let _write_guard = manager.write().await;

        assert!(decider.should_intercept(&inspected, None));
        assert!(adapter.policy.load().has_scripts_of("example.com"));
        let meta = conn_meta("example.com");
        assert!(matches!(
            adapter.inspect_connect(&meta, &inspected).await,
            ConnectAction::Continue
        ));
    }

    #[tokio::test]
    async fn allowed_https_is_not_force_intercepted_or_given_block_headers() {
        let (_manager, adapter) = adapter_with_resistance(false).await;
        let authority: http::uri::Authority = "allowed.example:443".parse().unwrap();
        let meta = ConnMeta {
            client_addr: "127.0.0.1:12345".parse().unwrap(),
            protocol: mitm_proxy::Protocol::Http1,
            is_tls: false,
            authority: "allowed.example:443".into(),
        };
        assert!(matches!(
            adapter.inspect_connect(&meta, &authority).await,
            ConnectAction::Continue
        ));
        let decider = ProxyInterceptDecider::new(adapter.policy.clone());
        assert!(!decider.should_intercept(&authority, None));
        assert!(adapter.should_terminate_blocked_tunnel(&authority).await);

        let mut request = http::Request::builder()
            .uri("https://allowed.example/")
            .body(Bytes::new())
            .unwrap();
        assert!(matches!(
            adapter.inspect_request_head(&meta, &mut request).await,
            RequestAction::Continue
        ));
    }

    #[tokio::test]
    async fn synthetic_block_tunnel_exits_when_resistance_inspection_remains() {
        let (_manager, adapter) = adapter_with_resistance(true).await;
        let authority: http::uri::Authority = "example.com:443".parse().unwrap();
        // This origin is no longer blocked but still needs TLS inspection for
        // Resistance scripts. An ordinary intercepted tunnel may stay open;
        // a synthetic 404 tunnel must close and reconnect under new policy.
        assert!(!adapter.should_terminate_tunnel(&authority, true).await);
        assert!(adapter.should_terminate_blocked_tunnel(&authority).await);
    }

    #[tokio::test]
    async fn blocked_https_connect_is_intercepted_for_origin_response() {
        let (manager, adapter) = adapter_with_resistance(false).await;

        {
            let mut manager = manager.write().await;
            let list_id = manager
                .create_network_block("Opaque transport test".into())
                .unwrap();
            manager
                .add_schedule_entries(
                    &list_id,
                    vec![
                        crate::core::ScheduleEntry::from(
                            crate::core::ScheduleEntryId::from(uuid::Uuid::now_v7()),
                            list_id.clone(),
                            chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
                            chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
                            chrono::WeekdaySet::ALL,
                        )
                        .unwrap(),
                    ],
                )
                .unwrap();
            manager
                .add_user_defined_entries(
                    &list_id,
                    vec![
                        crate::core::UserDefinedRule::new(
                            "example.com".into(),
                            crate::core::UserDefinedRuleType::Domain,
                        ),
                        crate::core::UserDefinedRule::new(
                            "203.0.113.7".into(),
                            crate::core::UserDefinedRuleType::Domain,
                        ),
                    ],
                )
                .unwrap();
            manager
                .set_lock(
                    &list_id,
                    crate::core::Lock::from(crate::core::LockState::ActiveUntilLockEnd {
                        end: chrono::Local::now() + chrono::Duration::hours(1),
                    }),
                )
                .unwrap();
        }

        let meta = ConnMeta {
            client_addr: "127.0.0.1:12345".parse().unwrap(),
            protocol: mitm_proxy::Protocol::Http1,
            is_tls: false,
            authority: "example.com:443".into(),
        };
        let authority: http::uri::Authority = "example.com:443".parse().unwrap();

        assert!(matches!(
            adapter.inspect_connect(&meta, &authority).await,
            ConnectAction::Intercept(_)
        ));
        assert!(!adapter.should_terminate_tunnel(&authority, true).await);
        assert!(adapter.should_terminate_tunnel(&authority, false).await);
        assert!(!adapter.should_terminate_blocked_tunnel(&authority).await);

        let tls_meta = ConnMeta {
            is_tls: true,
            ..meta.clone()
        };
        let mut blocked_request = http::Request::builder()
            .uri("https://example.com/watch")
            .body(Bytes::new())
            .unwrap();
        match adapter
            .inspect_request_head(&tls_meta, &mut blocked_request)
            .await
        {
            RequestAction::Respond(response) => {
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
                assert_eq!(
                    response.headers()["clear-site-data"],
                    "\"cache\", \"storage\""
                );
                assert_eq!(response.headers()[http::header::CACHE_CONTROL], "no-store");
            }
            RequestAction::Continue => panic!("blocked HTTPS request must not reach origin"),
        }

        let non_https_authority: http::uri::Authority = "example.com:8443".parse().unwrap();
        assert!(matches!(
            adapter.inspect_connect(&meta, &non_https_authority).await,
            ConnectAction::Respond(_)
        ));

        let ip_authority: http::uri::Authority = "203.0.113.7:443".parse().unwrap();
        assert!(matches!(
            adapter.inspect_connect(&meta, &ip_authority).await,
            ConnectAction::Respond(_)
        ));
        assert!(adapter.should_terminate_tunnel(&ip_authority, true).await);

        let ip_meta = ConnMeta {
            authority: "203.0.113.7:443".into(),
            is_tls: true,
            ..meta
        };
        assert!(
            adapter
                .should_terminate_upgraded(&ip_meta, &"https://example.com/socket".parse().unwrap())
                .await,
            "an IP CONNECT upgrade must still obey its recovered request hostname"
        );
    }
    #[tokio::test]
    async fn proxy_readiness_requires_a_bound_listener() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        wait_for_proxy_listener(addr, std::time::Duration::from_millis(100))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn proxy_readiness_times_out_when_listener_is_absent() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        assert!(
            wait_for_proxy_listener(addr, std::time::Duration::from_millis(40))
                .await
                .is_err()
        );
    }
    use crate::db::EngineDB;
    use crate::manager::{AccountManager, NetworkManager};
    use http_body_util::BodyExt;

    /// Builds a ProxyAdapter whose network manager has a resistance script for
    /// `example.com` and whose account has a test-only verified Pro lease.
    /// No network calls or unsigned production entitlement flags are used.
    async fn adapter_with_resistance(
        resistance_enabled: bool,
    ) -> (Arc<RwLock<NetworkManager>>, ProxyAdapter) {
        let temp = tempfile::tempdir().unwrap();
        let db = Arc::new(
            EngineDB::from(&temp.path().join("test.sqlite")).expect("Failed to open test DB"),
        );
        Box::leak(Box::new(temp)); // keep the temp dir alive for the DB file

        let account_manager = AccountManager::from(db.clone()).unwrap();
        account_manager
            .update_account(
                Some(crate::core::ApiKey::try_new("test-key".to_string()).unwrap()),
                Some(chrono::Local::now().to_rfc3339()),
            )
            .await
            .unwrap();
        account_manager
            .update_is_pro_status(true)
            .expect("failed to set pro status");
        account_manager.grant_test_pro_entitlement();

        let mut manager = NetworkManager::new_empty(db.clone(), account_manager.clone());
        manager.get_resistance_mode_mut().enabled = resistance_enabled;
        manager
            .get_resistance_mode_mut()
            .script_tree
            .insert("example.com", "console.log('boom');".to_string());
        manager.sync_policy_snapshot();
        let policy = manager.policy_snapshot();
        let manager = Arc::new(RwLock::new(manager));

        let adapter = ProxyAdapter {
            policy,
            blocked_attempts: Arc::new(BlockedAttemptRecorder::default()),
            html_injection_semaphore: Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_HTML_INJECTIONS,
            )),
        };
        (manager, adapter)
    }

    fn html_response(body: &str) -> BufferedResponse {
        http::Response::builder()
            .status(StatusCode::OK)
            .header(http::header::CONTENT_TYPE, "text/html")
            .body(Bytes::from(body.to_string()))
            .unwrap()
    }

    fn document_request(host: &str) -> http::request::Parts {
        http::Request::builder()
            .method(http::Method::GET)
            .uri(format!("http://{}/", host))
            .header("sec-fetch-dest", "document")
            .header("host", host)
            .body(())
            .unwrap()
            .into_parts()
            .0
    }

    fn conn_meta(host: &str) -> ConnMeta {
        ConnMeta {
            client_addr: "127.0.0.1:12345".parse().unwrap(),
            protocol: mitm_proxy::Protocol::Http1,
            is_tls: false,
            authority: host.to_string(),
        }
    }

    const HTML: &str = "<!DOCTYPE html><html><head><title>t</title></head><body>hi</body></html>";

    #[tokio::test]
    async fn response_mode_buffers_only_html_documents() {
        let (_manager, adapter) = adapter_with_resistance(true).await;
        let meta = conn_meta("example.com");
        let document = document_request("example.com");
        let mut html = html_response(HTML);
        adapter
            .inspect_response_head(&meta, &document, &mut html)
            .await;
        assert_eq!(
            adapter.response_body_mode(&meta, &document, &html),
            ResponseBodyMode::Buffer
        );

        let events = http::Response::builder()
            .status(StatusCode::OK)
            .header(http::header::CONTENT_TYPE, "text/event-stream")
            .body(Bytes::new())
            .unwrap();
        assert_eq!(
            adapter.response_body_mode(&meta, &document, &events),
            ResponseBodyMode::Stream,
            "SSE must never wait for a complete response body"
        );

        let api_request = http::Request::builder()
            .method(http::Method::POST)
            .uri("https://example.com/api/stream")
            .header("host", "example.com")
            .body(())
            .unwrap()
            .into_parts()
            .0;
        let json = http::Response::builder()
            .status(StatusCode::OK)
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(Bytes::new())
            .unwrap();
        assert_eq!(
            adapter.response_body_mode(&meta, &api_request, &json),
            ResponseBodyMode::Stream
        );
    }

    #[tokio::test]
    async fn resistance_disabled_html_streams_without_buffering() {
        let (_manager, adapter) = adapter_with_resistance(false).await;
        let meta = conn_meta("example.com");
        let document = document_request("example.com");
        let mut html = html_response(HTML);
        adapter
            .inspect_response_head(&meta, &document, &mut html)
            .await;
        assert_eq!(
            adapter.response_body_mode(&meta, &document, &html),
            ResponseBodyMode::Stream
        );
    }

    #[tokio::test]
    async fn test_resistance_disabled_injects_nothing() {
        let (_manager, adapter) = adapter_with_resistance(false).await;

        let mut res = html_response(HTML);
        let action = adapter
            .inspect_response(
                &conn_meta("example.com"),
                &document_request("example.com"),
                &mut res,
            )
            .await;

        assert!(
            matches!(action, ResponseAction::Continue),
            "disabled resistance mode must not be blocked"
        );
        let body = String::from_utf8_lossy(res.body());
        assert!(
            !body.contains("__BOREDOM_INTENSITY__"),
            "disabled resistance mode must not inject legacy configuration"
        );
        assert!(!body.contains("console.log('boom')"));
        assert!(
            body.contains("<title>t</title>"),
            "body should be untouched"
        );
    }

    #[tokio::test]
    async fn free_script_injection_does_not_require_a_pro_lease() {
        let (manager, adapter) = adapter_with_resistance(true).await;
        manager
            .read()
            .await
            .get_account_manager()
            .update_is_pro_status(false)
            .unwrap();

        let meta = conn_meta("example.com");
        let document = document_request("example.com");
        let mut response = html_response(HTML);
        adapter
            .inspect_response_head(&meta, &document, &mut response)
            .await;
        assert_eq!(
            adapter.response_body_mode(&meta, &document, &response),
            ResponseBodyMode::Buffer,
            "the Free intervention should still trigger HTML buffering"
        );
        adapter
            .inspect_response(&meta, &document, &mut response)
            .await;
        assert!(
            String::from_utf8_lossy(response.body()).contains("console.log('boom')"),
            "a Free script must inject without a Pro lease"
        );
    }

    #[tokio::test]
    async fn test_resistance_enabled_injects_scripts() {
        let (_manager, adapter) = adapter_with_resistance(true).await;

        let mut res = html_response(HTML);
        res.headers_mut().insert(
            http::header::ETAG,
            http::HeaderValue::from_static("\"upstream\""),
        );
        res.headers_mut().insert(
            http::header::LAST_MODIFIED,
            http::HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
        );
        let action = adapter
            .inspect_response(
                &conn_meta("example.com"),
                &document_request("example.com"),
                &mut res,
            )
            .await;

        assert!(
            matches!(action, ResponseAction::Continue),
            "enabled resistance mode must not be blocked"
        );
        let body = String::from_utf8_lossy(res.body());
        assert!(!body.contains("__BOREDOM_INTENSITY__"));
        assert!(body.contains("console.log('boom')"));
        assert_eq!(
            res.headers().get(http::header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert!(res.headers().get(http::header::ETAG).is_none());
        assert!(res.headers().get(http::header::LAST_MODIFIED).is_none());
        assert!(
            res.headers()
                .get_all(http::header::VARY)
                .iter()
                .any(|value| value == "Sec-Fetch-Dest")
        );
    }

    #[tokio::test]
    async fn test_resistance_injection_rewrites_every_csp_policy_with_body_nonce() {
        let (_manager, adapter) = adapter_with_resistance(true).await;
        let html = "<!DOCTYPE html><html><head><meta http-equiv=\"Content-Security-Policy\" content=\"script-src 'self'; script-src-elem 'self'\"></head><body>hi</body></html>";
        let mut res = html_response(html);
        let csp_header = http::header::HeaderName::from_static("content-security-policy");
        res.headers_mut()
            .append(csp_header.clone(), "script-src 'self'".parse().unwrap());
        res.headers_mut().append(
            csp_header.clone(),
            "script-src-elem 'self'; sandbox allow-scripts"
                .parse()
                .unwrap(),
        );

        adapter
            .inspect_response(
                &conn_meta("example.com"),
                &document_request("example.com"),
                &mut res,
            )
            .await;

        let body = String::from_utf8_lossy(res.body());
        let nonce = body
            .split("nonce=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("injected script nonce");
        let nonce_source = format!("'nonce-{nonce}'");

        let csp_values: Vec<&str> = res
            .headers()
            .get_all(&csp_header)
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect();
        assert_eq!(csp_values.len(), 2);
        assert!(
            csp_values
                .iter()
                .all(|policy| policy.contains(&nonce_source))
        );
        assert!(csp_values[1].contains("sandbox allow-scripts"));
        assert!(
            body.contains(&nonce_source),
            "meta CSP must use the same nonce"
        );
    }

    #[tokio::test]
    async fn test_resistance_does_not_relax_csp_when_host_has_no_scripts() {
        let (_manager, adapter) = adapter_with_resistance(true).await;
        let mut res = html_response(HTML);
        let csp_header = http::header::HeaderName::from_static("content-security-policy");
        let original_csp = "script-src 'self'; sandbox";
        res.headers_mut()
            .insert(csp_header.clone(), original_csp.parse().unwrap());

        adapter
            .inspect_response(
                &conn_meta("other.example"),
                &document_request("other.example"),
                &mut res,
            )
            .await;

        assert_eq!(res.headers().get(&csp_header).unwrap(), original_csp);
        assert_eq!(String::from_utf8_lossy(res.body()), HTML);
    }

    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn response_mode_does_not_guess_document_from_accept_header() {
        let (_manager, adapter) = adapter_with_resistance(true).await;
        let meta = conn_meta("example.com");
        let request = http::Request::builder()
            .method(http::Method::GET)
            .uri("https://example.com/frame")
            .header("host", "example.com")
            .header(http::header::ACCEPT, "text/html")
            .body(())
            .unwrap()
            .into_parts()
            .0;
        let mut response = html_response(HTML);

        assert_eq!(
            adapter.response_body_mode(&meta, &request, &response),
            ResponseBodyMode::Stream
        );

        adapter
            .inspect_response(&meta, &request, &mut response)
            .await;
        assert_eq!(String::from_utf8_lossy(response.body()), HTML);
    }

    #[tokio::test]
    async fn resistance_injection_preserves_unsafe_inline_policy() {
        let (_manager, adapter) = adapter_with_resistance(true).await;
        let csp_header = http::header::HeaderName::from_static("content-security-policy");
        let original_csp = "script-src 'self' 'unsafe-inline'";
        let mut response = html_response(HTML);
        response
            .headers_mut()
            .insert(csp_header.clone(), original_csp.parse().unwrap());

        adapter
            .inspect_response(
                &conn_meta("example.com"),
                &document_request("example.com"),
                &mut response,
            )
            .await;

        assert_eq!(response.headers().get(&csp_header).unwrap(), original_csp);
        let body = String::from_utf8_lossy(response.body());
        assert!(body.contains("console.log('boom')"));
    }

    #[tokio::test]
    async fn resistance_injection_skips_blocking_csp_sandbox() {
        let (_manager, adapter) = adapter_with_resistance(true).await;
        let csp_header = http::header::HeaderName::from_static("content-security-policy");
        let original_csp = "script-src 'self'; sandbox allow-forms";
        let mut response = html_response(HTML);
        response
            .headers_mut()
            .insert(csp_header.clone(), original_csp.parse().unwrap());

        adapter
            .inspect_response(
                &conn_meta("example.com"),
                &document_request("example.com"),
                &mut response,
            )
            .await;

        assert_eq!(response.headers().get(&csp_header).unwrap(), original_csp);
        assert_eq!(String::from_utf8_lossy(response.body()), HTML);
    }

    #[tokio::test]
    async fn resistance_skips_304_204_and_redirect_html_responses() {
        let (_manager, adapter) = adapter_with_resistance(true).await;
        let meta = conn_meta("example.com");
        let document = document_request("example.com");

        for status in [
            StatusCode::NOT_MODIFIED,
            StatusCode::NO_CONTENT,
            StatusCode::FOUND,
            StatusCode::MOVED_PERMANENTLY,
        ] {
            let mut response = http::Response::builder()
                .status(status)
                .header(http::header::CONTENT_TYPE, "text/html; charset=utf-8")
                .body(Bytes::new())
                .unwrap();

            adapter
                .inspect_response_head(&meta, &document, &mut response)
                .await;
            assert_eq!(
                adapter.response_body_mode(&meta, &document, &response),
                ResponseBodyMode::Stream,
                "status {status} must stream without buffering or script injection"
            );

            adapter
                .inspect_response(&meta, &document, &mut response)
                .await;
            assert!(
                response.body().is_empty(),
                "status {status} must never receive an injected HTML body"
            );
        }
    }

    #[tokio::test]
    async fn resistance_handles_mixed_case_content_type_and_caps_oversized_html() {
        let (_manager, adapter) = adapter_with_resistance(true).await;
        let meta = conn_meta("example.com");
        let document = document_request("example.com");

        let mut mixed_case = http::Response::builder()
            .status(StatusCode::OK)
            .header(http::header::CONTENT_TYPE, "Text/HTML; charset=UTF-8")
            .body(Bytes::from_static(HTML.as_bytes()))
            .unwrap();
        adapter
            .inspect_response_head(&meta, &document, &mut mixed_case)
            .await;
        assert_eq!(
            adapter.response_body_mode(&meta, &document, &mixed_case),
            ResponseBodyMode::Buffer
        );
        adapter
            .inspect_response(&meta, &document, &mut mixed_case)
            .await;
        assert!(String::from_utf8_lossy(mixed_case.body()).contains("console.log('boom')"));

        let mut oversized = http::Response::builder()
            .status(StatusCode::OK)
            .header(http::header::CONTENT_TYPE, "text/html")
            .header(
                http::header::CONTENT_LENGTH,
                (MAX_PREFIX_INJECTABLE_HTML_BYTES + 1).to_string(),
            )
            .body(Bytes::new())
            .unwrap();
        adapter
            .inspect_response_head(&meta, &document, &mut oversized)
            .await;
        assert_eq!(
            adapter.response_body_mode(&meta, &document, &oversized),
            ResponseBodyMode::Stream,
            "oversized HTML responses must stream instead of buffering into memory"
        );
    }

    #[tokio::test]
    async fn resistance_prefix_injects_compressed_html_above_dom_threshold_and_caps_bombs() {
        use tokio::io::AsyncWriteExt;

        let (_manager, adapter) = adapter_with_resistance(true).await;
        let meta = conn_meta("example.com");
        let document = document_request("example.com");

        // 17 MiB decompressed HTML (> MAX_INJECTABLE_HTML_BYTES, <= MAX_PREFIX_INJECTABLE_HTML_BYTES)
        // compresses to only a few kilobytes and must still receive Resistance scripts.
        let mut large_html = String::with_capacity(MAX_INJECTABLE_HTML_BYTES + 1024 * 1024);
        large_html.push_str(
            r#"<!DOCTYPE html><html><head><meta http-equiv="Content-Security-Policy" content="script-src 'self'"></head><body>"#,
        );
        large_html.extend(std::iter::repeat_n('a', MAX_INJECTABLE_HTML_BYTES + 512 * 1024));
        large_html.push_str("</body></html>");

        let mut encoder = async_compression::tokio::write::GzipEncoder::new(Vec::new());
        encoder.write_all(large_html.as_bytes()).await.unwrap();
        encoder.shutdown().await.unwrap();
        let compressed = encoder.into_inner();
        assert!(compressed.len() < 1024 * 1024);

        let mut response = http::Response::builder()
            .status(StatusCode::OK)
            .header(http::header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(http::header::CONTENT_ENCODING, "gzip")
            .body(Bytes::from(compressed))
            .unwrap();

        adapter
            .inspect_response(&meta, &document, &mut response)
            .await;

        assert!(response.headers().get(http::header::CONTENT_ENCODING).is_none());
        assert!(response.body().len() > MAX_INJECTABLE_HTML_BYTES);
        let head_prefix = std::str::from_utf8(&response.body()[..1024]).unwrap();
        assert!(head_prefix.contains(r#"data-ace-resistance="script""#));
        assert!(head_prefix.contains("console.log('boom')"));
        assert!(head_prefix.contains("'nonce-"));

        // 33 MiB decompressed bomb exceeds MAX_PREFIX_INJECTABLE_HTML_BYTES and must stop safely.
        let mut bomb_encoder = async_compression::tokio::write::GzipEncoder::new(Vec::new());
        let bomb_header = b"<html><head></head><body>";
        bomb_encoder.write_all(bomb_header).await.unwrap();
        let chunk = vec![b'b'; 1024 * 1024];
        for _step in 0..33 {
            bomb_encoder.write_all(&chunk).await.unwrap();
        }
        bomb_encoder.write_all(b"</body></html>").await.unwrap();
        bomb_encoder.shutdown().await.unwrap();
        let bomb_bytes = Bytes::from(bomb_encoder.into_inner());
        let original_bomb_len = bomb_bytes.len();

        let mut bomb_response = http::Response::builder()
            .status(StatusCode::OK)
            .header(http::header::CONTENT_TYPE, "text/html")
            .header(http::header::CONTENT_ENCODING, "gzip")
            .body(bomb_bytes)
            .unwrap();

        adapter
            .inspect_response(&meta, &document, &mut bomb_response)
            .await;

        assert_eq!(
            bomb_response.headers().get(http::header::CONTENT_ENCODING).unwrap(),
            "gzip"
        );
        assert_eq!(bomb_response.body().len(), original_bomb_len);
    }

    #[tokio::test]
    async fn safe_search_enforces_uppercase_and_trailing_dot_and_respects_explicit_block() {
        let (manager, adapter) = adapter_with_resistance(false).await;
        let list_id = {
            let mut guard = manager.write().await;
            let list_id = guard
                .create_network_block("Safe Search Test".into())
                .unwrap();
            guard
                .add_schedule_entries(
                    &list_id,
                    vec![
                        crate::core::ScheduleEntry::from(
                            crate::core::ScheduleEntryId::from(uuid::Uuid::now_v7()),
                            list_id.clone(),
                            chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
                            chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
                            chrono::WeekdaySet::ALL,
                        )
                        .unwrap(),
                    ],
                )
                .unwrap();
            guard.set_network_block_safe_search(&list_id, true).unwrap();
            guard.insert_safe_search_enforcement(
                "www.google.com".into(),
                crate::core::SafeSearchEnforcement::QueryParameter {
                    key: "safe".into(),
                    value: "active".into(),
                },
            );
            list_id
        };

        let meta = conn_meta("www.google.com");
        let mut disguised_request = http::Request::builder()
            .method(http::Method::GET)
            .uri("https://WWW.GOOGLE.COM./search?q=test")
            .body(Bytes::new())
            .unwrap();
        match adapter
            .inspect_request_head(&meta, &mut disguised_request)
            .await
        {
            RequestAction::Respond(response) => {
                assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
            }
            RequestAction::Continue => {
                panic!("uppercase/trailing-dot host must not bypass Safe Search");
            }
        }

        // Now explicitly block www.google.com: block must win over Safe Search redirect.
        {
            let mut guard = manager.write().await;
            guard
                .add_user_defined_entries(
                    &list_id,
                    vec![crate::core::UserDefinedRule::new(
                        "www.google.com".into(),
                        crate::core::UserDefinedRuleType::Domain,
                    )],
                )
                .unwrap();
        }
        let mut blocked_search = http::Request::builder()
            .method(http::Method::GET)
            .uri("https://www.google.com/search?q=test")
            .body(Bytes::new())
            .unwrap();
        match adapter
            .inspect_request_head(&meta, &mut blocked_search)
            .await
        {
            RequestAction::Respond(response) => {
                assert_eq!(
                    response.status(),
                    StatusCode::NOT_FOUND,
                    "explicit domain block must take precedence over Safe Search redirect"
                );
            }
            RequestAction::Continue => panic!("explicitly blocked search engine must be blocked"),
        }
    }

    // Interception contract — end-to-end CONNECT regression tests
    // -----------------------------------------------------------------------

    /// Inspector that records whether a request ever reached the inspect
    /// point. A tunnel that is not MITM-terminated never produces a decrypted
    /// request, so the flag is a direct signal that interception ran.
    #[derive(Default)]
    struct RecordingInspector {
        saw_request: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl RequestInspector for RecordingInspector {
        async fn inspect_request(
            &self,
            _meta: &ConnMeta,
            _req: &mut BufferedRequest,
        ) -> RequestAction {
            self.saw_request
                .store(true, std::sync::atomic::Ordering::SeqCst);
            RequestAction::Continue
        }
    }

    #[async_trait]
    impl ResponseInspector for RecordingInspector {
        async fn inspect_response(
            &self,
            _meta: &ConnMeta,
            _req_head: &http::request::Parts,
            _res: &mut BufferedResponse,
        ) -> ResponseAction {
            ResponseAction::Continue
        }
    }

    /// Reserve an ephemeral TCP port, then release it so the proxy can bind it.
    async fn ephemeral_addr() -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral listener");
        let addr = listener.local_addr().unwrap();
        drop(listener);
        addr
    }

    /// Spawn a local HTTPS origin answering every request with a canned JSON
    /// body. The certificate is self-signed for `localhost`; the test config's
    /// `verify_upstream(false)` lets the proxy accept it.
    async fn spawn_https_echo_origin() -> (SocketAddr, String) {
        let key_pair = rcgen::KeyPair::generate().expect("generate origin key");
        let mut params = rcgen::CertificateParams::default();
        params.is_ca = rcgen::IsCa::NoCa;
        params.subject_alt_names.push(rcgen::SanType::DnsName(
            "localhost".try_into().expect("valid dns name"),
        ));
        let cert = params
            .self_signed(&key_pair)
            .expect("self-sign origin certificate");

        let cert_pem = cert.pem();
        let cert_der = rustls::pki_types::CertificateDer::from(cert.der().to_vec());
        let key_der = rustls::pki_types::PrivatePkcs8KeyDer::from(key_pair.serialize_der());
        let mut server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der.into())
            .expect("origin tls config");
        // Advertise only http/1.1: the origin speaks raw HTTP/1.1, so the
        // proxy's upstream client must not negotiate h2 here.
        server_config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind origin listener");
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => return,
                };
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut tls = match acceptor.accept(stream).await {
                        Ok(tls) => tls,
                        Err(_) => return,
                    };
                    // Read the request head, then answer with a canned echo.
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while head.len() < 16 * 1024 {
                        match tls.read(&mut byte).await {
                            Ok(0) | Err(_) => return,
                            Ok(_) => {
                                head.push(byte[0]);
                                if head.ends_with(b"\r\n\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    let body = r#"{"origin":"ace-engine-echo","intercepted":true}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
                         {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = tls.write_all(response.as_bytes()).await;
                });
            }
        });
        (addr, cert_pem)
    }

    /// CONNECT through the proxy and issue a GET, trusting the supplied CA.
    ///
    /// Returns `Err` when the tunnel was not MITM-terminated: a client that
    /// trusts only the proxy CA can only complete TLS against the proxy's
    /// per-host leaf, never against the self-signed origin an opaque
    /// (non-intercepted) tunnel would expose.
    async fn connect_get_through_proxy(
        proxy_addr: SocketAddr,
        ca_pem: &str,
        host: &str,
        port: u16,
    ) -> Result<(StatusCode, String), Box<dyn std::error::Error>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        use rustls::pki_types::pem::PemObject;
        let mut roots = rustls::RootCertStore::empty();
        for cert in rustls::pki_types::CertificateDer::pem_slice_iter(ca_pem.as_bytes())
            .filter_map(Result::ok)
        {
            roots.add(cert)?;
        }
        let mut tls_config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let tls_config = Arc::new(tls_config);

        let mut tcp = tokio::net::TcpStream::connect(proxy_addr).await?;
        tcp.set_nodelay(true)?;

        let connect_req = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n");
        tcp.write_all(connect_req.as_bytes()).await?;

        let mut buf = [0u8; 4096];
        let mut total = 0;
        let mut found_end = false;
        while total < buf.len() {
            let n = tcp.read(&mut buf[total..total + 1]).await?;
            if n == 0 {
                break;
            }
            total += n;
            if total >= 4 && &buf[total - 4..total] == b"\r\n\r\n" {
                found_end = true;
                break;
            }
        }
        if !found_end {
            return Err("CONNECT response was not terminated".into());
        }
        let head = String::from_utf8_lossy(&buf[..total]);
        if !head.contains("200") {
            return Err(format!("CONNECT did not return 200: {head}").into());
        }

        let tls_stream = tokio_rustls::TlsConnector::from(tls_config)
            .connect(
                rustls::pki_types::ServerName::try_from(host.to_string())?,
                tcp,
            )
            .await?;

        let io = hyper_util::rt::TokioIo::new(tls_stream);
        let request = http::Request::builder()
            .method(http::Method::GET)
            .uri("/echo")
            .header(http::header::HOST, host)
            .body(http_body_util::Full::new(Bytes::new()))?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(io).await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let response = sender.send_request(request).await?;
        let status = response.status();
        let body = response.into_body().collect().await?.to_bytes();
        Ok((status, String::from_utf8_lossy(&body).to_string()))
    }

    #[tokio::test]
    async fn ordinary_connect_tunnel_stays_opaque() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        let (origin_addr, origin_ca_pem) = spawn_https_echo_origin().await;
        let ca_dir = tempfile::tempdir().expect("ca tempdir");
        let listen_addr = ephemeral_addr().await;

        let saw_request = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let recording = Arc::new(RecordingInspector {
            saw_request: saw_request.clone(),
        });
        let (_manager, adapter) = adapter_with_resistance(false).await;
        let proxy = wire_interception(
            ProxyConfig::new(listen_addr, ca_dir.path()).verify_upstream(false),
            recording.clone() as Arc<dyn RequestInspector>,
            recording as Arc<dyn ResponseInspector>,
            adapter.policy.clone(),
        );
        let handle = tokio::spawn(async move {
            let _ = proxy.run().await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            connect_get_through_proxy(listen_addr, &origin_ca_pem, "localhost", origin_addr.port()),
        )
        .await;

        handle.abort();

        let (status, body) = result
            .expect("opaque CONNECT test must not hang")
            .expect("TLS must complete directly against the origin");
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("ace-engine-echo"));
        assert!(
            !saw_request.load(std::sync::atomic::Ordering::SeqCst),
            "an ordinary HTTPS request must not reach the decrypted request inspector"
        );
    }

    /// The interception contract, end-to-end: a real CONNECT through a proxy
    /// wired exactly like [`AceProxy::start`] (via [`wire_interception`]) must
    /// be MITM-terminated — the client completes TLS against the proxy CA and
    /// the decrypted request reaches the inspect point.
    ///
    /// Fails if interception is disabled, e.g. if a future mitm-proxy whose
    /// default decider intercepts nothing gets pulled in and this explicit
    /// wiring regresses — that would silently disable ALL HTTPS blocking.
    #[tokio::test]
    async fn connect_tunnel_is_mitm_intercepted() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        let (origin_addr, _origin_ca_pem) = spawn_https_echo_origin().await;
        let ca_dir = tempfile::tempdir().expect("ca tempdir");
        let listen_addr = ephemeral_addr().await;

        let saw_request = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let recording = Arc::new(RecordingInspector {
            saw_request: saw_request.clone(),
        });
        let (manager, adapter) = adapter_with_resistance(true).await;
        {
            let mut manager = manager.write().await;
            manager
                .get_resistance_mode_mut()
                .script_tree
                .insert("localhost", "console.log('intercept');".to_string());
            manager.sync_policy_snapshot();
        }
        let proxy = MitmProxy::new(
            ProxyConfig::new(listen_addr, ca_dir.path()).verify_upstream(false),
        )
        .with_request_inspector(recording.clone() as Arc<dyn RequestInspector>)
        .with_response_inspector(recording as Arc<dyn ResponseInspector>)
        .with_intercept_decider(Arc::new(
            ProxyInterceptDecider::new_allowing_loopback_for_test(adapter.policy.clone()),
        ));
        let handle = tokio::spawn(async move {
            let _ = proxy.run().await;
        });
        // Let the proxy bind its listener and generate the CA.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let ca_pem = std::fs::read_to_string(ca_dir.path().join("mitm_ca.pem"))
            .expect("proxy CA must be generated on startup");

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            connect_get_through_proxy(listen_addr, &ca_pem, "localhost", origin_addr.port()),
        )
        .await;

        handle.abort();

        let (status, body) = result
            .expect("CONNECT test must not hang")
            .expect("TLS through the proxy must succeed: the tunnel was not MITM-terminated");
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("intercepted"),
            "expected the origin echo body, got: {body}"
        );
        assert!(
            saw_request.load(std::sync::atomic::Ordering::SeqCst),
            "the decrypted request must reach the inspect point — interception did not happen"
        );
    }

    /// Negative control for [`connect_tunnel_is_mitm_intercepted`]: the same
    /// client setup against a proxy whose decider rejects the tunnel cannot
    /// complete TLS. This proves the positive test really measures
    /// interception and would catch a regressed engine wiring.
    #[tokio::test]
    async fn connect_tunnel_without_interception_fails_tls() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        let (origin_addr, _origin_ca_pem) = spawn_https_echo_origin().await;
        let ca_dir = tempfile::tempdir().expect("ca tempdir");
        let listen_addr = ephemeral_addr().await;

        let recording = Arc::new(RecordingInspector {
            saw_request: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });
        let proxy =
            MitmProxy::new(ProxyConfig::new(listen_addr, ca_dir.path()).verify_upstream(false))
                .with_request_inspector(recording.clone() as Arc<dyn RequestInspector>)
                .with_response_inspector(recording as Arc<dyn ResponseInspector>)
                .with_intercept_decider(Arc::new(mitm_proxy::NoInterceptDecider));
        let handle = tokio::spawn(async move {
            let _ = proxy.run().await;
        });
        // Let the proxy bind its listener and generate the CA.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let ca_pem = std::fs::read_to_string(ca_dir.path().join("mitm_ca.pem"))
            .expect("proxy CA must be generated on startup");

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            connect_get_through_proxy(listen_addr, &ca_pem, "localhost", origin_addr.port()),
        )
        .await;

        handle.abort();

        let result = result.expect("CONNECT test must not hang");
        assert!(
            result.is_err(),
            "a non-intercepted tunnel must not complete TLS with the proxy CA, got: {result:?}"
        );
    }

mod http3_readiness_tests {
    use super::super::*;

    // H3 cannot carry the browser's client certificate to a mutually
    // authenticated upstream origin. A hostname-level block does not connect
    // upstream at all and may be handled natively over H3; request-only rules
    // must retain the established TCP/CONNECT + client-cert probing path.
    #[test]
    fn h3_admission_restricts_unprobed_origins_to_host_level_blocks() {
        assert!(http3_host_policy_admits(
            crate::core::BlockingResult::Blocked,
            false,
        ));
        assert!(!http3_host_policy_admits(
            crate::core::BlockingResult::NotBlocked,
            true,
        ));
        assert!(!http3_host_policy_admits(
            crate::core::BlockingResult::NotBlocked,
            false,
        ));
    }

    #[tokio::test]
    async fn actual_quinn_listener_passes_readiness_without_a_tls_certificate() {
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp_addr = tcp.local_addr().unwrap();
        drop(tcp);
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_addr = udp.local_addr().unwrap();
        drop(udp);

        let ca_dir = tempfile::tempdir().unwrap();
        // No SNI is admitted. Readiness must not issue a certificate, require
        // a real account policy, or alter any engine-managed configuration.
        let proxy = MitmProxy::new(ProxyConfig::new(tcp_addr, ca_dir.path()).with_http3(udp_addr))
            .with_http3_sni_policy(Arc::new(|_host| false));
        let server = tokio::spawn(async move { proxy.run().await });
        let ready = wait_for_http3_listener(udp_addr, std::time::Duration::from_secs(3)).await;
        server.abort();
        assert!(ready.is_ok(), "QUIC listener never became ready: {ready:?}");
    }

    #[tokio::test]
    async fn arbitrary_udp_responses_cannot_fake_quic_readiness() {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut datagram = [0_u8; 1500];
            while let Ok((_, peer)) = socket.recv_from(&mut datagram).await {
                let _ = socket.send_to(b"not QUIC", peer).await;
            }
        });
        let ready = wait_for_http3_listener(addr, std::time::Duration::from_millis(250)).await;
        server.abort();
        assert!(
            ready.is_err(),
            "arbitrary UDP socket looked like a live QUIC listener"
        );
    }
}

mod tun_retry_tests {
    use super::super::tun_retry_delay_secs;
    #[test]
    fn retry_backoff_remains_periodic_after_initial_attempts() {
        assert_eq!(tun_retry_delay_secs(0), 5);
        assert_eq!(tun_retry_delay_secs(1), 15);
        assert_eq!(tun_retry_delay_secs(2), 30);
        assert_eq!(tun_retry_delay_secs(9), 60);
        assert_eq!(tun_retry_delay_secs(10), 60);
        assert_eq!(tun_retry_delay_secs(1_000_000), 60);
    }
}

mod injection_encoding_and_loopback_tests {
    use super::super::{
        ProxyAdapter, decompress_html_sync, enforced_query, hosts_equal_ignore_case,
        is_supported_injection_encoding,
    };
    use async_compression::tokio::write::{
        BrotliEncoder, DeflateEncoder, GzipEncoder, ZstdEncoder,
    };
    use bytes::Bytes;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn repeated_content_encoding_headers_are_rejected_for_injection() {
        let mut headers = http::HeaderMap::new();
        headers.append(
            http::header::CONTENT_ENCODING,
            http::HeaderValue::from_static("gzip"),
        );
        assert!(is_supported_injection_encoding(&headers));

        headers.append(
            http::header::CONTENT_ENCODING,
            http::HeaderValue::from_static("br"),
        );
        assert!(!is_supported_injection_encoding(&headers));
    }

    #[tokio::test]
    async fn decompress_html_sync_supports_gzip_deflate_br_and_zstd() {
        let payload = b"<!DOCTYPE html><html><head></head><body>hello ace</body></html>";

        let mut gzip_buf = Vec::new();
        let mut gzip = GzipEncoder::new(&mut gzip_buf);
        gzip.write_all(payload).await.unwrap();
        gzip.shutdown().await.unwrap();
        assert_eq!(
            decompress_html_sync("gzip", Bytes::from(gzip_buf), 1024).unwrap(),
            payload
        );

        let mut deflate_buf = Vec::new();
        let mut deflate = DeflateEncoder::new(&mut deflate_buf);
        deflate.write_all(payload).await.unwrap();
        deflate.shutdown().await.unwrap();
        assert_eq!(
            decompress_html_sync("deflate", Bytes::from(deflate_buf), 1024).unwrap(),
            payload
        );

        let mut brotli_buf = Vec::new();
        let mut brotli = BrotliEncoder::new(&mut brotli_buf);
        brotli.write_all(payload).await.unwrap();
        brotli.shutdown().await.unwrap();
        assert_eq!(
            decompress_html_sync("br", Bytes::from(brotli_buf), 1024).unwrap(),
            payload
        );

        let mut zstd_buf = Vec::new();
        let mut zstd = ZstdEncoder::new(&mut zstd_buf);
        zstd.write_all(payload).await.unwrap();
        zstd.shutdown().await.unwrap();
        assert_eq!(
            decompress_html_sync("zstd", Bytes::from(zstd_buf), 1024).unwrap(),
            payload
        );
    }

    #[test]
    fn decompress_html_sync_caps_output_at_limit_plus_one() {
        let payload = vec![b'a'; 2048];
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let compressed = rt.block_on(async {
            let mut gzip_buf = Vec::new();
            let mut gzip = GzipEncoder::new(&mut gzip_buf);
            gzip.write_all(&payload).await.unwrap();
            gzip.shutdown().await.unwrap();
            gzip_buf
        });

        let decoded = decompress_html_sync("gzip", Bytes::from(compressed), 128).unwrap();
        assert_eq!(decoded.len(), 129);
    }

    #[test]
    fn is_local_host_recognizes_all_loopback_addresses() {
        assert!(ProxyAdapter::is_local_host("localhost"));
        assert!(ProxyAdapter::is_local_host("LOCALHOST."));
        assert!(ProxyAdapter::is_local_host("127.0.0.1"));
        assert!(ProxyAdapter::is_local_host("127.0.0.2"));
        assert!(ProxyAdapter::is_local_host("::1"));
        assert!(ProxyAdapter::is_local_host("[::1]"));
        assert!(!ProxyAdapter::is_local_host("8.8.8.8"));
        assert!(!ProxyAdapter::is_local_host("example.com"));
    }

    #[test]
    fn enforced_query_avoids_rewrite_when_already_valid() {
        assert_eq!(enforced_query("q=rust&safe=active", "safe", "active"), None);
        assert_eq!(
            enforced_query("q=rust&safe=off", "safe", "active"),
            Some("q=rust&safe=active".to_string())
        );
        assert_eq!(
            enforced_query("safe=active&safe=off&q=1", "safe", "active"),
            Some("q=1&safe=active".to_string())
        );
        assert_eq!(
            enforced_query("", "safe", "active"),
            Some("safe=active".to_string())
        );
        assert!(hosts_equal_ignore_case("WWW.GOOGLE.COM.", "www.google.com"));
        assert!(!hosts_equal_ignore_case("google.com", "forcesafesearch.google.com"));
    }
}
