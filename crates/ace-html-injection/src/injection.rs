//! HTML-side resistance injection. Response headers are handled by the proxy;
//! this module updates in-document CSP meta policies using the same nonce.

use std::borrow::Cow;

use dom_query::Document;
use tracing::info;

use crate::csp::modify_csp_header_value_with_nonce;

// Remove injected script tags after execution so their payload is not left
// in the DOM. The microtask runs after the current script body finishes.
const SCRIPT_NODE_CLEANUP_PRELUDE: &str =
    "(()=>{const s=document.currentScript;queueMicrotask(()=>s?.remove());})();";

/// Escapes case-insensitive `</script` sequences inside inline script bodies so
/// raw-text HTML serialization cannot prematurely close the injected `<script>` tag.
fn escape_script_end_tags(script: &str) -> Cow<'_, str> {
    const NEEDLE: &[u8] = b"</script";
    let bytes = script.as_bytes();
    let mut output: Option<String> = None;
    let mut copy_from = 0;
    let mut index = 0;

    while index + NEEDLE.len() <= bytes.len() {
        if bytes[index..index + NEEDLE.len()].eq_ignore_ascii_case(NEEDLE) {
            let buffer = output.get_or_insert_with(|| String::with_capacity(script.len() + 4));
            buffer.push_str(&script[copy_from..index]);
            buffer.push_str(r"<\/");
            copy_from = index + 2;
            index += NEEDLE.len();
        } else {
            index += 1;
        }
    }

    match output {
        Some(mut buffer) => {
            buffer.push_str(&script[copy_from..]);
            Cow::Owned(buffer)
        }
        None => Cow::Borrowed(script),
    }
}

fn modify_meta_csp_with_nonce(doc: &Document, nonce: &str) {
    let meta_tags = doc.select("meta[http-equiv]");

    for meta_tag in &meta_tags {
        let Some(http_equiv) = meta_tag.attr("http-equiv") else {
            continue;
        };
        if !http_equiv.eq_ignore_ascii_case("content-security-policy") {
            continue;
        }

        let Some(content) = meta_tag.attr("content") else {
            continue;
        };
        let modified = modify_csp_header_value_with_nonce(content.as_ref(), nonce);
        meta_tag.set_attr("content", &modified);
    }
}

/// Injects resistance scripts into HTML content with CSP nonce support.
///
/// Both response-header CSP and HTML `<meta http-equiv="Content-Security-Policy">`
/// policies must authorize the same nonce. The response layer rewrites headers;
/// this function rewrites meta policies before adding the scripts so a second
/// in-document policy cannot reject the injection.
///
/// # Arguments
/// * `host` - The hostname to get scripts for
/// * `html_content` - The original HTML content
/// * `scripts` - List of script contents to inject (from NetworkManager)
/// * `nonce` - CSP nonce to add to script tags
///
/// # Returns
/// Modified HTML content with injected scripts
pub fn inject_scripts_with_nonce(
    host: &str,
    html_content: String,
    scripts: &[String],
    nonce: &str,
) -> String {
    if scripts.is_empty() {
        return html_content;
    }

    info!(
        "Injecting {} interventions for host: {} with CSP nonce",
        scripts.len(),
        host
    );

    let doc = Document::from(html_content);
    modify_meta_csp_with_nonce(&doc, nonce);

    let head_id = doc.select("head").nodes().first().map(|node| node.id);
    let Some(head_id) = head_id else {
        return doc.html().to_string();
    };

    for script in scripts {
        let escaped_script = escape_script_end_tags(script);
        let mut script_body =
            String::with_capacity(SCRIPT_NODE_CLEANUP_PRELUDE.len() + 1 + escaped_script.len());
        script_body.push_str(SCRIPT_NODE_CLEANUP_PRELUDE);
        script_body.push('\n');
        script_body.push_str(&escaped_script);

        let script_node = doc.tree.new_element("script");
        script_node.set_attr("nonce", nonce);
        script_node.set_attr("data-ace-resistance", "script");
        script_node.append_child(&doc.tree.new_text(script_body));
        doc.tree.append_child_of(&head_id, &script_node.id);
    }

    doc.html().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_inject_scripts_with_nonce() {
        let html = r#"<!DOCTYPE html><html><head><title>Test</title></head><body></body></html>"#;
        let scripts = vec!["console.log('test');".to_string()];
        let nonce = "abc123";

        let result = inject_scripts_with_nonce("example.com", html.to_string(), &scripts, nonce);

        assert!(result.contains(r#"nonce="abc123""#));
        assert!(result.contains("console.log('test');"));
        assert!(!result.contains("__BOREDOM_INTENSITY__"));
        assert_eq!(result.matches("data-ace-resistance=").count(), 1);
        assert_eq!(result.matches(SCRIPT_NODE_CLEANUP_PRELUDE).count(), 1);
        assert!(
            result.rfind(SCRIPT_NODE_CLEANUP_PRELUDE).unwrap()
                < result.find("console.log('test');").unwrap()
        );
    }

    #[test]
    fn test_inject_scripts_rewrites_meta_csp_with_same_nonce() {
        let html = r#"<!DOCTYPE html><html><head>
            <meta http-equiv="Content-Security-Policy" content="default-src 'self'; script-src 'self'; script-src-elem 'self'">
        </head><body></body></html>"#;
        let scripts = vec!["console.log('test');".to_string()];

        let result = inject_scripts_with_nonce("example.com", html.to_string(), &scripts, "abc123");

        let result_doc = Document::from(result);
        let meta = result_doc.select("meta[http-equiv]").first();
        let content = meta.attr("content").unwrap();
        assert!(content.contains("script-src 'self' 'nonce-abc123'"));
        assert!(content.contains("script-src-elem 'self' 'nonce-abc123'"));
    }

    #[test]
    fn test_inject_scripts_rewrites_meta_csp_case_insensitively() {
        let html = r#"<!DOCTYPE html><html><head>
            <meta http-equiv="content-security-policy" content="default-src 'self'">
        </head><body></body></html>"#;
        let scripts = vec!["console.log('test');".to_string()];

        let result = inject_scripts_with_nonce("example.com", html.to_string(), &scripts, "abc123");

        let result_doc = Document::from(result);
        let content = result_doc
            .select("meta[http-equiv]")
            .first()
            .attr("content")
            .unwrap();
        assert!(content.contains("script-src 'self' 'nonce-abc123'"));
    }

    #[test]
    fn test_inject_scripts_with_available_intervention() {
        let html = r#"<!DOCTYPE html><html><head><title>Test</title></head><body></body></html>"#;
        let scripts = vec!["console.log('test');".to_string()];
        let nonce = "abc123";

        let result = inject_scripts_with_nonce("example.com", html.to_string(), &scripts, nonce);

        assert!(result.contains("console.log(\'test\');"));
    }

    #[test]
    fn test_inject_scripts_empty_scripts() {
        let html = r#"<!DOCTYPE html><html><head><title>Test</title></head><body></body></html>"#;
        let scripts: Vec<String> = vec![];
        let nonce = "abc123";

        let result = inject_scripts_with_nonce("example.com", html.to_string(), &scripts, nonce);

        assert_eq!(result, html);
    }

    #[test]
    fn test_inject_scripts_escapes_script_end_tag_breakout() {
        let html = r#"<!DOCTYPE html><html><head><title>Test</title></head><body></body></html>"#;
        let scripts = vec![
            r#"const a = "</script><img src=x onerror=alert(1)>"; const b = "</SCRIPT><p>x</p>";"#
                .to_string(),
        ];

        let result = inject_scripts_with_nonce("example.com", html.to_string(), &scripts, "abc123");
        let reparsed = Document::from(result.clone());

        assert_eq!(reparsed.select("script").length(), 1);
        assert_eq!(reparsed.select("img").length(), 0);
        assert_eq!(reparsed.select("p").length(), 0);
        assert!(result.contains(r"<\/script>"));
        assert!(result.contains(r"<\/SCRIPT>"));
    }

    #[test]
    fn test_inject_scripts_escapes_mixed_case_script_end_tag() {
        let html = r#"<!DOCTYPE html><html><head></head><body></body></html>"#;
        let scripts = vec![r#"const tag = "</ScRiPt "; const end = "</script/";"#.to_string()];

        let result = inject_scripts_with_nonce("example.com", html.to_string(), &scripts, "n1");
        let reparsed = Document::from(result.clone());

        assert_eq!(reparsed.select("script").length(), 1);
        assert!(result.contains(r"<\/ScRiPt "));
        assert!(result.contains(r"<\/script/"));
    }
}
