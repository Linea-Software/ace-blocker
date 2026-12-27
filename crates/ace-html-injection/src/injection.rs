//! HTML-side resistance injection. Response headers are handled by the proxy;
//! this module updates in-document CSP meta policies using the same nonce.

use std::borrow::Cow;

use tracing::info;

use crate::csp::modify_csp_header_value_with_nonce;

// Remove injected script tags after execution so their payload is not left
// in the DOM. The microtask runs after the current script body finishes.
const SCRIPT_NODE_CLEANUP_PRELUDE: &str =
    "(()=>{const s=document.currentScript;queueMicrotask(()=>s?.remove());})();";

// Bound the DOM-free prefix scanner so oversized HTML documents never spend
// unbounded CPU searching a missing or malformed `<head>`.
const MAX_PREFIX_HEAD_SCAN_BYTES: usize = 2 * 1024 * 1024;

/// Result of DOM-free prefix `<head>` injection for oversized HTML documents.
#[derive(Debug, PartialEq, Eq)]
pub enum PrefixInjectionOutcome {
    /// Scripts were inserted before `</head>` (or implicit `<body>`) and any
    /// in-head `<meta http-equiv="Content-Security-Policy">` policies were updated.
    Injected(String),
    /// No safe `<head>` / `</head>` / `<body>` insertion point was found within
    /// the bounded prefix scan window.
    HeadNotFound,
}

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

/// Injects resistance scripts into HTML content with CSP nonce support.
///
/// Both response-header CSP and HTML `<meta http-equiv="Content-Security-Policy">`
/// policies must authorize the same nonce. The response layer rewrites headers;
/// this function rewrites meta policies before adding the scripts so a second
/// in-document policy cannot reject the injection.
///
/// Uses the DOM-free HTML5 scanner so no full DOM tree (`html5ever`/`dom_query`)
/// is allocated or compiled.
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

    let scan_limit = html_content.len();
    match scan_and_inject(html_content, scripts, nonce, scan_limit, true) {
        PrefixInjectionOutcome::Injected(output) => output,
        PrefixInjectionOutcome::HeadNotFound => unreachable!("fallback always produces output"),
    }
}

fn build_serialized_script_tags(scripts: &[String], nonce: &str) -> String {
    let mut output = String::new();
    for script in scripts {
        let escaped_script = escape_script_end_tags(script);
        output.push_str(r#"<script nonce=""#);
        output.push_str(nonce);
        output.push_str(r#"" data-ace-resistance="script">"#);
        output.push_str(SCRIPT_NODE_CLEANUP_PRELUDE);
        output.push('\n');
        output.push_str(&escaped_script);
        output.push_str("</script>");
    }
    output
}

fn is_tag_name_boundary(byte: u8) -> bool {
    byte.is_ascii_whitespace() || byte == b'/' || byte == b'>'
}

fn is_raw_text_tag(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"script")
        || name.eq_ignore_ascii_case(b"style")
        || name.eq_ignore_ascii_case(b"noscript")
        || name.eq_ignore_ascii_case(b"textarea")
        || name.eq_ignore_ascii_case(b"title")
        || name.eq_ignore_ascii_case(b"xmp")
        || name.eq_ignore_ascii_case(b"noembed")
        || name.eq_ignore_ascii_case(b"noframes")
        || name.eq_ignore_ascii_case(b"iframe")
}

/// Find the end offset (byte right after `>`) of an opening/closing tag starting
/// at `tag_start` (`bytes[tag_start] == b'<'`), following HTML5 attribute-value
/// quoting so quotes inside unquoted attributes (e.g. `content=it's`) do not
/// swallow `>`.
fn find_tag_end(bytes: &[u8], tag_start: usize, scan_limit: usize) -> Option<usize> {
    let end = bytes.len().min(scan_limit);
    let mut index = tag_start + 1;
    if index >= end {
        return None;
    }

    // Declarations (`<!...>`) and processing instructions (`<?...>`) end at the first `>`.
    if bytes[index] == b'!' || bytes[index] == b'?' {
        return bytes[index..end]
            .iter()
            .position(|&byte| byte == b'>')
            .map(|rel| index + rel + 1);
    }

    // Skip closing `/` and tag name.
    if bytes[index] == b'/' {
        index += 1;
    }
    while index < end && !is_tag_name_boundary(bytes[index]) {
        index += 1;
    }

    // Parse attributes with HTML5 quoting rules.
    while index < end {
        while index < end && (bytes[index].is_ascii_whitespace() || bytes[index] == b'/') {
            index += 1;
        }
        if index >= end {
            return None;
        }
        if bytes[index] == b'>' {
            return Some(index + 1);
        }

        // Attribute name.
        while index < end
            && !bytes[index].is_ascii_whitespace()
            && bytes[index] != b'='
            && bytes[index] != b'>'
            && bytes[index] != b'/'
        {
            index += 1;
        }

        while index < end && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= end {
            return None;
        }
        if bytes[index] == b'>' {
            return Some(index + 1);
        }
        if bytes[index] != b'=' {
            continue;
        }

        // Attribute value.
        index += 1;
        while index < end && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= end {
            return None;
        }
        if bytes[index] == b'"' || bytes[index] == b'\'' {
            let active_quote = bytes[index];
            index += 1;
            while index < end && bytes[index] != active_quote {
                index += 1;
            }
            if index >= end {
                return None;
            }
            index += 1;
        } else {
            // Unquoted attribute value: ends at ASCII whitespace or `>`.
            while index < end && !bytes[index].is_ascii_whitespace() && bytes[index] != b'>' {
                index += 1;
            }
        }
    }
    None
}

/// Find the byte offset right after an HTML5 comment ending (`-->` or `--!>`),
/// handling abruptly closed comments (`<!-->`, `<!--->`).
fn find_comment_end(bytes: &[u8], comment_start: usize, scan_limit: usize) -> Option<usize> {
    let slice = &bytes[comment_start..scan_limit];
    if slice.starts_with(b"<!-->") {
        return Some(comment_start + 5);
    }
    if slice.starts_with(b"<!--->") {
        return Some(comment_start + 6);
    }
    let mut index = comment_start + 4;
    while index + 2 < scan_limit {
        if bytes[index] == b'-' && bytes[index + 1] == b'-' {
            if bytes[index + 2] == b'>' {
                return Some(index + 3);
            }
            if bytes[index + 2] == b'!' && index + 3 < scan_limit && bytes[index + 3] == b'>' {
                return Some(index + 4);
            }
        }
        index += 1;
    }
    None
}

/// Find the byte offset right after the matching closing raw-text tag (e.g. `</script>`).
fn find_raw_text_end(bytes: &[u8], start: usize, tag_name: &[u8], scan_limit: usize) -> Option<usize> {
    let mut index = start;
    let end = bytes.len().min(scan_limit);
    while index + 2 + tag_name.len() <= end {
        if bytes[index] == b'<'
            && bytes[index + 1] == b'/'
            && bytes[index + 2..index + 2 + tag_name.len()].eq_ignore_ascii_case(tag_name)
        {
            let after_name = index + 2 + tag_name.len();
            if after_name < end && is_tag_name_boundary(bytes[after_name]) {
                return find_tag_end(bytes, index, scan_limit);
            }
        }
        index += 1;
    }
    None
}

struct MetaAttrSpan {
    value_start: usize,
    value_end: usize,
    quote: Option<u8>,
}

fn decode_html_char_ref(after_amp: &str) -> Option<(char, usize)> {
    let semi_rel = after_amp.find(';')?;
    let body = &after_amp[1..semi_rel];
    let consumed = semi_rel + 1;
    if let Some(num) = body.strip_prefix('#') {
        let code = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
            if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            u32::from_str_radix(hex, 16).ok()?
        } else {
            if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            num.parse::<u32>().ok()?
        };
        return char::from_u32(code).map(|ch| (ch, consumed));
    }

    let decoded = if body.eq_ignore_ascii_case("amp") {
        '&'
    } else if body.eq_ignore_ascii_case("quot") {
        '"'
    } else if body.eq_ignore_ascii_case("apos") {
        '\''
    } else if body.eq_ignore_ascii_case("lt") {
        '<'
    } else if body.eq_ignore_ascii_case("gt") {
        '>'
    } else if body.eq_ignore_ascii_case("semi") {
        ';'
    } else if body.eq_ignore_ascii_case("colon") {
        ':'
    } else {
        return None;
    };
    Some((decoded, consumed))
}

fn decode_basic_html_entities(input: &str) -> Cow<'_, str> {
    if !input.contains('&') {
        return Cow::Borrowed(input);
    }
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp_index) = rest.find('&') {
        output.push_str(&rest[..amp_index]);
        let after_amp = &rest[amp_index..];
        if let Some((ch, consumed)) = decode_html_char_ref(after_amp) {
            output.push(ch);
            rest = &after_amp[consumed..];
        } else {
            output.push('&');
            rest = &after_amp[1..];
        }
    }
    output.push_str(rest);
    Cow::Owned(output)
}

fn encode_html_attr_value(value: &str, quote: Option<u8>) -> String {
    let mut output = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => output.push_str("&amp;"),
            '"' if quote != Some(b'\'') => output.push_str("&quot;"),
            '\'' if quote == Some(b'\'') => output.push_str("&#39;"),
            _ => output.push(ch),
        }
    }
    output
}

/// Inspect a `<meta ...>` opening tag and return its `content` attribute span
/// when `http-equiv` is `content-security-policy` (case-insensitive).
fn parse_meta_csp_content_span(tag_bytes: &[u8], tag_start: usize) -> Option<MetaAttrSpan> {
    // Advance past `<meta`.
    let mut index = 5;
    let mut seen_http_equiv = false;
    let mut is_csp = false;
    let mut content_span: Option<MetaAttrSpan> = None;

    while index < tag_bytes.len() {
        while index < tag_bytes.len()
            && (tag_bytes[index].is_ascii_whitespace() || tag_bytes[index] == b'/')
        {
            index += 1;
        }
        if index >= tag_bytes.len() || tag_bytes[index] == b'>' {
            break;
        }

        let name_start = index;
        while index < tag_bytes.len()
            && !tag_bytes[index].is_ascii_whitespace()
            && tag_bytes[index] != b'='
            && tag_bytes[index] != b'>'
            && tag_bytes[index] != b'/'
        {
            index += 1;
        }
        let attr_name = &tag_bytes[name_start..index];

        while index < tag_bytes.len() && tag_bytes[index].is_ascii_whitespace() {
            index += 1;
        }

        let (value_start, value_end, quote) =
            if index < tag_bytes.len() && tag_bytes[index] == b'=' {
                index += 1;
                while index < tag_bytes.len() && tag_bytes[index].is_ascii_whitespace() {
                    index += 1;
                }
                if index < tag_bytes.len()
                    && (tag_bytes[index] == b'"' || tag_bytes[index] == b'\'')
                {
                    let active_quote = tag_bytes[index];
                    index += 1;
                    let start = index;
                    while index < tag_bytes.len() && tag_bytes[index] != active_quote {
                        index += 1;
                    }
                    let end = index;
                    if index < tag_bytes.len() {
                        index += 1;
                    }
                    (start, end, Some(active_quote))
                } else {
                    let start = index;
                    while index < tag_bytes.len()
                        && !tag_bytes[index].is_ascii_whitespace()
                        && tag_bytes[index] != b'>'
                    {
                        index += 1;
                    }
                    (start, index, None)
                }
            } else {
                (index, index, None)
            };

        // HTML5 ignores duplicate attributes after the first occurrence.
        if attr_name.eq_ignore_ascii_case(b"http-equiv") {
            if !seen_http_equiv {
                seen_http_equiv = true;
                let value_str = std::str::from_utf8(&tag_bytes[value_start..value_end]).ok()?;
                if decode_basic_html_entities(value_str)
                    .trim()
                    .eq_ignore_ascii_case("content-security-policy")
                {
                    is_csp = true;
                }
            }
        } else if attr_name.eq_ignore_ascii_case(b"content") && content_span.is_none() {
            content_span = Some(MetaAttrSpan {
                value_start: tag_start + value_start,
                value_end: tag_start + value_end,
                quote,
            });
        }
    }

    if is_csp { content_span } else { None }
}

/// Injects resistance scripts into oversized HTML documents by scanning only
/// the bounded `<head>` prefix instead of building a full DOM tree.
///
/// The document body is copied verbatim without parsing, keeping memory usage
/// proportional to the original payload while preserving CSP meta nonce
/// rewriting, CSP sandbox respect, and `</script` escaping.
pub fn inject_scripts_prefix_with_nonce(
    host: &str,
    html_content: String,
    scripts: &[String],
    nonce: &str,
) -> PrefixInjectionOutcome {
    if scripts.is_empty() {
        return PrefixInjectionOutcome::Injected(html_content);
    }

    let scan_limit = html_content.len().min(MAX_PREFIX_HEAD_SCAN_BYTES);
    let outcome = scan_and_inject(html_content, scripts, nonce, scan_limit, false);
    if matches!(outcome, PrefixInjectionOutcome::Injected(_)) {
        info!(
            "Injecting {} interventions for oversized host: {} via prefix head rewrite",
            scripts.len(),
            host
        );
    }
    outcome
}

fn scan_and_inject(
    html_content: String,
    scripts: &[String],
    nonce: &str,
    scan_limit: usize,
    allow_fallback: bool,
) -> PrefixInjectionOutcome {
    let bytes = html_content.as_bytes();
    let scan_limit = bytes.len().min(scan_limit);
    let mut index = 0;
    let mut template_depth = 0usize;
    let mut meta_edits: Vec<(usize, usize, String)> = Vec::new();
    let mut insert_at: Option<usize> = None;
    let mut after_head_open: Option<usize> = None;
    let mut after_html_open: Option<usize> = None;
    let mut after_doctype: Option<usize> = None;

    while index < scan_limit {
        if bytes[index] != b'<' {
            index += 1;
            continue;
        }

        // Skip HTML5 comments (`<!-- ... -->`, `<!-->`, `<!--->`, `--!>`).
        if bytes[index..scan_limit].starts_with(b"<!--") {
            if let Some(comment_end) = find_comment_end(bytes, index, scan_limit) {
                index = comment_end;
                continue;
            }
            if !allow_fallback {
                return PrefixInjectionOutcome::HeadNotFound;
            }
            break;
        }

        let Some(tag_end) = find_tag_end(bytes, index, scan_limit) else {
            if !allow_fallback {
                return PrefixInjectionOutcome::HeadNotFound;
            }
            break;
        };

        // Ignore declarations (`<!DOCTYPE ...>`) and processing instructions (`<?...>`).
        if index + 1 >= tag_end || bytes[index + 1] == b'!' || bytes[index + 1] == b'?' {
            if after_doctype.is_none()
                && bytes[index..tag_end].len() >= 9
                && bytes[index..index + 9].eq_ignore_ascii_case(b"<!doctype")
            {
                after_doctype = Some(tag_end);
            }
            index = tag_end;
            continue;
        }

        let is_closing = bytes[index + 1] == b'/';
        let name_start = if is_closing { index + 2 } else { index + 1 };
        let mut name_end = name_start;
        while name_end < tag_end && !is_tag_name_boundary(bytes[name_end]) {
            name_end += 1;
        }
        let tag_name = &bytes[name_start..name_end];

        if tag_name.eq_ignore_ascii_case(b"template") {
            if is_closing {
                template_depth = template_depth.saturating_sub(1);
            } else {
                template_depth += 1;
            }
            index = tag_end;
            continue;
        }

        // Elements inside `<template>` are inert and never close `<head>` or enforce CSP.
        if template_depth > 0 {
            if !is_closing && is_raw_text_tag(tag_name) {
                if let Some(raw_end) = find_raw_text_end(bytes, tag_end, tag_name, scan_limit) {
                    index = raw_end;
                    continue;
                }
                if !allow_fallback {
                    return PrefixInjectionOutcome::HeadNotFound;
                }
                break;
            }
            index = tag_end;
            continue;
        }

        if is_closing {
            if tag_name.eq_ignore_ascii_case(b"head") {
                insert_at = Some(index);
                break;
            }
            index = tag_end;
            continue;
        }

        if tag_name.eq_ignore_ascii_case(b"head") && after_head_open.is_none() {
            after_head_open = Some(tag_end);
            index = tag_end;
            continue;
        }

        if tag_name.eq_ignore_ascii_case(b"html") && after_html_open.is_none() {
            after_html_open = Some(tag_end);
            index = tag_end;
            continue;
        }

        if tag_name.eq_ignore_ascii_case(b"body") {
            // HTML5 allows implicit `</head>` right before `<body>`.
            insert_at = Some(index);
            break;
        }

        if tag_name.eq_ignore_ascii_case(b"meta") {
            if let Some(span) = parse_meta_csp_content_span(&bytes[index..tag_end], index) {
                let raw_value = &html_content[span.value_start..span.value_end];
                let decoded = decode_basic_html_entities(raw_value);
                // Per W3C CSP Level 3, `sandbox` is ignored in `<meta>` elements
                // (only HTTP response headers enforce sandbox), so rewrite normally.
                let updated = modify_csp_header_value_with_nonce(&decoded, nonce);
                let encoded = encode_html_attr_value(&updated, span.quote);
                let replacement = if span.quote.is_none() {
                    format!(r#""{encoded}""#)
                } else {
                    encoded
                };
                meta_edits.push((span.value_start, span.value_end, replacement));
            }
            index = tag_end;
            continue;
        }

        if is_raw_text_tag(tag_name) {
            if let Some(raw_end) = find_raw_text_end(bytes, tag_end, tag_name, scan_limit) {
                index = raw_end;
                continue;
            }
            if !allow_fallback {
                return PrefixInjectionOutcome::HeadNotFound;
            }
            break;
        }

        index = tag_end;
    }

    let insert_pos = match insert_at {
        Some(pos) => pos,
        None if allow_fallback => after_head_open
            .or(after_html_open)
            .or(after_doctype)
            .unwrap_or(0),
        None => return PrefixInjectionOutcome::HeadNotFound,
    };

    let injected_tags = build_serialized_script_tags(scripts, nonce);
    let mut final_len = html_content.len() + injected_tags.len();
    for (start, end, replacement) in &meta_edits {
        final_len = final_len + replacement.len() - (end - start);
    }

    let mut output = String::with_capacity(final_len);
    let mut cursor = 0;
    let mut inserted = false;
    for (start, end, replacement) in meta_edits {
        if !inserted && insert_pos <= start {
            output.push_str(&html_content[cursor..insert_pos]);
            output.push_str(&injected_tags);
            cursor = insert_pos;
            inserted = true;
        }
        output.push_str(&html_content[cursor..start]);
        output.push_str(&replacement);
        cursor = end;
    }
    if !inserted {
        output.push_str(&html_content[cursor..insert_pos]);
        output.push_str(&injected_tags);
        cursor = insert_pos;
    }
    output.push_str(&html_content[cursor..]);

    PrefixInjectionOutcome::Injected(output)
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

        assert!(result.contains("script-src 'self' 'nonce-abc123'"));
        assert!(result.contains("script-src-elem 'self' 'nonce-abc123'"));
    }

    #[test]
    fn test_inject_scripts_rewrites_meta_csp_case_insensitively() {
        let html = r#"<!DOCTYPE html><html><head>
            <meta http-equiv="content-security-policy" content="default-src 'self'">
        </head><body></body></html>"#;
        let scripts = vec!["console.log('test');".to_string()];

        let result = inject_scripts_with_nonce("example.com", html.to_string(), &scripts, "abc123");

        assert!(result.contains("script-src 'self' 'nonce-abc123'"));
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

        assert_eq!(result.matches("<script ").count(), 1);
        assert_eq!(result.matches("</script>").count(), 1);
        assert!(!result.contains("</script><img"));
        assert!(!result.contains("</SCRIPT><p>"));
        assert!(result.contains(r"<\/script>"));
        assert!(result.contains(r"<\/SCRIPT>"));
    }

    #[test]
    fn test_inject_scripts_escapes_mixed_case_script_end_tag() {
        let html = r#"<!DOCTYPE html><html><head></head><body></body></html>"#;
        let scripts = vec![r#"const tag = "</ScRiPt "; const end = "</script/";"#.to_string()];

        let result = inject_scripts_with_nonce("example.com", html.to_string(), &scripts, "n1");

        assert_eq!(result.matches("<script ").count(), 1);
        assert_eq!(result.matches("</script>").count(), 1);
        assert!(result.contains(r"<\/ScRiPt "));
        assert!(result.contains(r"<\/script/"));
    }

    #[test]
    fn test_prefix_injection_inserts_before_head_and_rewrites_meta_csp() {
        let html = concat!(
            r#"<!DOCTYPE html><html><head>"#,
            r#"<!-- </head> inside comment -->"#,
            r#"<script>const x = "</head>";</script>"#,
            r#"<meta http-equiv="Content-Security-Policy" content="script-src 'self' &quot;foo&quot;">"#,
            r#"<title>Big Page</title>"#,
            r#"</head><body><main>"#,
            "x",
            r#"</main></body></html>"#,
        );
        let scripts = vec![r#"const s = "</script>";"#.to_string()];

        let PrefixInjectionOutcome::Injected(result) =
            inject_scripts_prefix_with_nonce("example.com", html.to_string(), &scripts, "nonce42")
        else {
            panic!("expected prefix injection to succeed");
        };

        assert!(result.contains(r#"nonce="nonce42" data-ace-resistance="script""#));
        assert!(result.contains(r"<\/script>"));
        assert!(result.contains(r#"script-src 'self' &quot;foo&quot; 'nonce-nonce42'"#));
        assert!(
            result.find(r#"data-ace-resistance="script""#).unwrap()
                < result.rfind("</head>").unwrap()
        );
        assert!(result.contains(r#"<!-- </head> inside comment -->"#));
        assert!(result.contains(r#"<script>const x = "</head>";</script>"#));
    }

    #[test]
    fn test_prefix_injection_handles_implicit_head_before_body() {
        let html = r#"<!DOCTYPE html><html><title>No Head Tag</title><body><p>Hi</p></body></html>"#;
        let scripts = vec!["window.__ace = 1;".to_string()];

        let PrefixInjectionOutcome::Injected(result) =
            inject_scripts_prefix_with_nonce("example.com", html.to_string(), &scripts, "n2")
        else {
            panic!("expected implicit head injection before <body>");
        };

        assert!(result.find(r#"nonce="n2""#).unwrap() < result.find("<body>").unwrap());
    }

    #[test]
    fn test_prefix_injection_ignores_meta_csp_sandbox_and_reports_missing_head() {
        // Per W3C CSP Level 3, `sandbox` in `<meta>` is ignored by browsers,
        // so Resistance scripts must still be injected (matching the DOM path).
        let sandboxed = r#"<html><head><meta http-equiv="content-security-policy" content="sandbox allow-forms; script-src 'self'"></head><body></body></html>"#;
        let scripts = vec!["window.__ace = 1;".to_string()];
        let PrefixInjectionOutcome::Injected(result) =
            inject_scripts_prefix_with_nonce("example.com", sandboxed.to_string(), &scripts, "n3")
        else {
            panic!("expected injection even when meta CSP contains sandbox");
        };
        assert!(result.contains(r#"nonce="n3""#));
        assert!(result.contains("'nonce-n3'"));

        let no_head_or_body = "plain fragment without head or body";
        assert_eq!(
            inject_scripts_prefix_with_nonce(
                "example.com",
                no_head_or_body.to_string(),
                &scripts,
                "n3"
            ),
            PrefixInjectionOutcome::HeadNotFound
        );
    }

    #[test]
    fn test_prefix_injection_handles_noscript_template_comments_unquoted_and_duplicates() {
        let html = concat!(
            r#"<!DOCTYPE html><html><head>"#,
            r#"<!--> <!---> <!-- closed --!>"#,
            r#"<meta name=description content=it's fine>"#,
            r#"<noscript></head></noscript>"#,
            r#"<template><meta http-equiv="Content-Security-Policy" content="script-src 'none'"></head></template>"#,
            r#"<meta http-equiv="Content-Security&#x2d;Policy" content="script-src &#039;self&#039;" content="default-src *">"#,
            r#"</head><body></body></html>"#,
        );
        let scripts = vec!["window.__ace = 1;".to_string()];

        let PrefixInjectionOutcome::Injected(result) =
            inject_scripts_prefix_with_nonce("example.com", html.to_string(), &scripts, "n6")
        else {
            panic!("expected injection past noscript/template/comments");
        };

        assert!(
            result.find(r#"nonce="n6""#).unwrap() > result.find("</template>").unwrap(),
            "script must be inserted before the real </head>, not inside <noscript>/<template>"
        );
        assert!(result.contains(r#"content="script-src 'self' 'nonce-n6'""#));
        assert!(result.contains(r#"content="default-src *""#));
    }

    #[test]
    fn test_prefix_injection_handles_unquoted_and_reversed_meta_csp() {
        let html = r#"<html><head><meta content="script-src 'none'" http-equiv=Content-Security-Policy></head><body></body></html>"#;
        let scripts = vec!["window.__ace = 1;".to_string()];

        let PrefixInjectionOutcome::Injected(result) =
            inject_scripts_prefix_with_nonce("example.com", html.to_string(), &scripts, "n4")
        else {
            panic!("expected reversed meta csp injection");
        };

        assert!(result.contains(r#"content="script-src 'nonce-n4'""#));
    }

    #[test]
    fn test_prefix_injection_handles_html_entities_in_single_quoted_meta_csp() {
        let html = r#"<html><head><meta http-equiv='Content-Security-Policy' content='script-src &#39;self&#39;'></head><body></body></html>"#;
        let scripts = vec!["window.__ace = 1;".to_string()];

        let PrefixInjectionOutcome::Injected(result) =
            inject_scripts_prefix_with_nonce("example.com", html.to_string(), &scripts, "n5")
        else {
            panic!("expected single-quoted meta csp injection");
        };

        assert!(result.contains(r#"content='script-src &#39;self&#39; &#39;nonce-n5&#39;'"#));
    }
}
