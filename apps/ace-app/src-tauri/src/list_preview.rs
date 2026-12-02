//! Read-only preview of manually entered websites. Uses the same parser as the
//! engine; accepts no file paths or URLs to fetch and never changes protection.
use ace_domain_blocklist::{detect_format, DomainLineParsingResult, DomainListFormatKind};
use ace_engine::core::network_block::site_pack::site_pack_db::hash_host;
use serde::Serialize;
use std::collections::HashSet;

const MAX_PREVIEW_BYTES: usize = 256 * 1024;
const MAX_LINE_BYTES: usize = 16 * 1024;

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListPreview {
    valid_websites: usize,
    duplicates: usize,
    invalid_entries: usize,
}

#[tauri::command]
pub fn preview_custom_list(text: String, format: String) -> Result<ListPreview, &'static str> {
    if text.len() > MAX_PREVIEW_BYTES {
        return Err("list_too_large");
    }
    let kind = match format.as_str() {
        "auto" => {
            let sample: String = text
                .split_inclusive('\n')
                .take(ace_domain_blocklist::DETECTION_SAMPLE_LINES)
                .filter(|line| line.len() <= MAX_LINE_BYTES)
                .collect();
            detect_format(&sample)
        }
        "standard" => DomainListFormatKind::Hosts,
        "wildcarddomains" => DomainListFormatKind::Wildcard,
        _ => return Err("invalid_format"),
    };
    let mut hashes = HashSet::new();
    let mut duplicates = 0;
    let mut invalid_entries = 0;
    for line in text.split_inclusive('\n') {
        if line.len() > MAX_LINE_BYTES {
            invalid_entries += 1;
            continue;
        }
        match kind.parse_line(line) {
            Ok(DomainLineParsingResult::Skip) => {}
            Ok(DomainLineParsingResult::Domains(domains)) => {
                for domain in domains {
                    if !hashes.insert(hash_host(&domain.into_inner())) {
                        duplicates += 1;
                    }
                }
            }
            Err(_) => invalid_entries += 1,
        }
    }
    Ok(ListPreview {
        valid_websites: hashes.len(),
        duplicates,
        invalid_entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_counts_duplicates_invalid_and_comments() {
        let result = preview_custom_list(
            "# example\nexample.com\nexample.com\nother.com\nhttps://bad.example/path\n".into(),
            "auto".into(),
        )
        .unwrap();
        assert_eq!(
            result,
            ListPreview {
                valid_websites: 2,
                duplicates: 1,
                invalid_entries: 1
            }
        );
    }
    #[test]
    fn preview_supports_hosts_and_adblock() {
        let result = preview_custom_list(
            "0.0.0.0 example.com\n0.0.0.0 other.com\n".into(),
            "auto".into(),
        )
        .unwrap();
        assert_eq!(result.valid_websites, 2);
        let result =
            preview_custom_list("||example.com^\n||other.com^\n".into(), "auto".into()).unwrap();
        assert_eq!(result.valid_websites, 2);
    }
    #[test]
    fn preview_rejects_unbounded_text_and_unknown_format() {
        assert!(preview_custom_list("x".repeat(MAX_PREVIEW_BYTES + 1), "auto".into()).is_err());
        assert!(preview_custom_list("example.com".into(), "unknown".into()).is_err());
    }
}
