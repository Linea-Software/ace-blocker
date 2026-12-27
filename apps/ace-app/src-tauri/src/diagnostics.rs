//! Opt-in recovery reports from the unprivileged desktop process.
//! No engine calls, account credentials, raw errors or filesystem inspection.
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[cfg(debug_assertions)]
const SITE_ORIGIN: &str = "http://localhost:5173";
#[cfg(not(debug_assertions))]
const SITE_ORIGIN: &str = "https://aceblocker.com";
const MAX_REPORT_BYTES: usize = 1024;
const MAX_REPLY_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Connection {
    Starting,
    Reconnecting,
    Unavailable,
    Connected,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum LastCheck {
    Pending,
    ConnectionFailed,
    StatusFailed,
    Ok,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Snapshot {
    connection: Connection,
    last_check: LastCheck,
    checked_at: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Report {
    schema_version: u8,
    app_version: String,
    platform: String,
    arch: String,
    connection: Connection,
    last_check: LastCheck,
    checked_at: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    id: String,
}

fn platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "windows",
        "linux" => "linux",
        "macos" => "macos",
        _ => "other",
    }
}

fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        _ => "other",
    }
}

// Accept only the fixed UTC representation emitted by Date.toISOString().
// Do not forward arbitrary WebView strings as diagnostics.
fn valid_timestamp(value: &str) -> bool {
    let b = value.as_bytes();
    if b.len() != 24
        || !b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            10 => *c == b'T',
            13 | 16 => *c == b':',
            19 => *c == b'.',
            23 => *c == b'Z',
            _ => c.is_ascii_digit(),
        })
    {
        return false;
    }
    let number = |start: usize, end: usize| {
        b[start..end]
            .iter()
            .fold(0u32, |n, c| n * 10 + u32::from(*c - b'0'))
    };
    let year = number(0, 4);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match number(5, 7) {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    year > 0
        && (1..=days).contains(&number(8, 10))
        && number(11, 13) < 24
        && number(14, 16) < 60
        && number(17, 19) < 60
}

fn build_preview(snapshot: Snapshot) -> Result<String, &'static str> {
    if snapshot
        .checked_at
        .as_deref()
        .is_some_and(|s| !valid_timestamp(s))
    {
        return Err("invalid_report");
    }
    let report = Report {
        schema_version: 1,
        app_version: env!("CARGO_PKG_VERSION").into(),
        platform: platform().into(),
        arch: arch().into(),
        connection: snapshot.connection,
        last_check: snapshot.last_check,
        checked_at: snapshot.checked_at,
    };
    serde_json::to_string_pretty(&report).map_err(|_| "invalid_report")
}

// Reconstruct the native report, checking the exact serialized preview rather
// than trusting appVersion/platform/arch or any other WebView-supplied data.
fn approved_body(preview: &str, consent: bool) -> Result<String, &'static str> {
    if !consent {
        return Err("consent_required");
    }
    if preview.len() > MAX_REPORT_BYTES {
        return Err("invalid_report");
    }
    let report: Report = serde_json::from_str(preview).map_err(|_| "invalid_report")?;
    let canonical = build_preview(Snapshot {
        connection: report.connection,
        last_check: report.last_check,
        checked_at: report.checked_at,
    })?;
    if canonical != preview {
        return Err("invalid_report");
    }
    Ok(canonical)
}

fn parse_receipt(bytes: &[u8]) -> Result<Receipt, &'static str> {
    let reply: Receipt = serde_json::from_slice(bytes).map_err(|_| "submission_failed")?;
    if reply.id.is_empty()
        || reply.id.len() > 128
        || !reply
            .id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("submission_failed");
    }
    Ok(reply)
}

#[tauri::command]
pub fn diagnostics_preview(snapshot: Snapshot) -> Result<String, &'static str> {
    build_preview(snapshot)
}

#[tauri::command]
pub async fn diagnostics_submit(preview: String, consent: bool) -> Result<Receipt, &'static str> {
    let body = approved_body(&preview, consent)?;
    // No ambient proxy credentials, cookie store, authorization, redirects or
    // automatic retries. A timeout is ambiguous; only the user may try again.
    let bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, &'static str> {
        let config = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(4)))
            .timeout_global(Some(Duration::from_secs(10)))
            .max_redirects(0)
            .proxy(None)
            .http_status_as_error(false)
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .provider(ureq::tls::TlsProvider::NativeTls)
                    .build(),
            )
            .build();
        let agent = ureq::Agent::new_with_config(config);
        let mut response = agent
            .post(format!("{SITE_ORIGIN}/api/v1/diagnostics"))
            .header("content-type", "application/json")
            .send(body.as_bytes())
            .map_err(|_| "submission_failed")?;
        let content_length = response
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        if !response.status().is_success()
            || content_length.is_some_and(|n| n > MAX_REPLY_BYTES as u64)
        {
            return Err("submission_failed");
        }
        response
            .body_mut()
            .with_config()
            .limit(MAX_REPLY_BYTES as u64)
            .read_to_vec()
            .map_err(|_| "submission_failed")
    })
    .await
    .map_err(|_| "submission_failed")??;
    parse_receipt(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snapshot() -> Snapshot {
        Snapshot {
            connection: Connection::Unavailable,
            last_check: LastCheck::ConnectionFailed,
            checked_at: Some("2026-12-02T10:00:00.123Z".into()),
        }
    }

    #[test]
    fn exact_schema_and_native_metadata() {
        let preview = build_preview(snapshot()).unwrap();
        let value: serde_json::Value = serde_json::from_str(&preview).unwrap();
        assert_eq!(
            value,
            json!({
                "schemaVersion": 1,
                "appVersion": env!("CARGO_PKG_VERSION"),
                "platform": platform(),
                "arch": arch(),
                "connection": "unavailable",
                "lastCheck": "connection_failed",
                "checkedAt": "2026-12-02T10:00:00.123Z"
            })
        );
        assert_eq!(approved_body(&preview, true).unwrap(), preview);
        assert!(approved_body(&preview, false).is_err());
    }

    #[test]
    fn arbitrary_or_modified_payloads_are_denied() {
        let preview = build_preview(snapshot()).unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&preview).unwrap();
        for (key, replacement) in [
            ("appVersion", json!("spoofed")),
            ("platform", json!("spoofed")),
            ("arch", json!("spoofed")),
            ("schemaVersion", json!(2)),
            ("connection", json!("raw error")),
            ("checkedAt", json!("arbitrary data")),
            ("extra", json!("secret")),
        ] {
            let original = value
                .as_object_mut()
                .unwrap()
                .insert(key.into(), replacement);
            assert!(approved_body(&serde_json::to_string_pretty(&value).unwrap(), true).is_err());
            if let Some(original) = original {
                value[key] = original;
            } else {
                value.as_object_mut().unwrap().remove(key);
            }
        }
        assert!(approved_body(&format!("{preview}\n"), true).is_err());
        assert!(approved_body(&"x".repeat(MAX_REPORT_BYTES + 1), true).is_err());
    }

    #[test]
    fn timestamps_and_null_are_bounded() {
        assert!(valid_timestamp("2024-02-29T23:59:59.999Z"));
        for invalid in [
            "2026-02-29T00:00:00.000Z",
            "2026-12-02T24:00:00.000Z",
            "2026-12-02T00:00:00.000+01:00",
            "2026-12-02T00:00:00.00xZ",
            "secret",
        ] {
            assert!(!valid_timestamp(invalid));
        }
        let preview = build_preview(Snapshot {
            checked_at: None,
            ..snapshot()
        })
        .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&preview).unwrap()["checkedAt"],
            json!(null)
        );
        assert!(approved_body(&preview, true).is_ok());
    }

    #[test]
    fn response_contains_only_safe_id() {
        assert_eq!(parse_receipt(br#"{"id":"abc-123"}"#).unwrap().id, "abc-123");
        for invalid in [
            br#"{"id":""}"#.as_slice(),
            br#"{"id":"<script>"}"#.as_slice(),
            br#"{"id":"abc","details":"raw"}"#.as_slice(),
            b"server error".as_slice(),
        ] {
            assert!(parse_receipt(invalid).is_err());
        }
    }
}
