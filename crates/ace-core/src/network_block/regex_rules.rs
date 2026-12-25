use regex::{Error, RegexSet, RegexSetBuilder};

#[derive(Debug, Clone, PartialEq, Eq)]
enum HostScope {
    Exact(String),
    WithWww(String),
}

impl HostScope {
    fn matches(&self, host: &str) -> bool {
        let normalized = host.trim_matches(['[', ']']).trim_end_matches('.');
        match self {
            Self::Exact(scope) => normalized.eq_ignore_ascii_case(scope),
            Self::WithWww(scope) => {
                normalized.eq_ignore_ascii_case(scope)
                    || normalized
                        .get(..4)
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("www."))
                        && normalized[4..].eq_ignore_ascii_case(scope)
            }
        }
    }

    fn host(&self) -> &str {
        match self {
            Self::Exact(scope) | Self::WithWww(scope) => scope,
        }
    }
}

/// Conservatively extracts the literal host scope of a regex pattern when it is
/// mathematically guaranteed to match no other host (ignoring an optional `www.`
/// prefix when explicitly permitted by `(?:www\.)?`).
///
/// Returns `None` for path-only patterns, top-level alternations, leading
/// wildcards, unescaped dots, bare `:` terminators (which permit userinfo `@`),
/// inline flags, lookarounds, backreferences, or any complex syntax so callers
/// continue inspecting all hosts.
pub fn extract_literal_host_scope(pattern: &str) -> Option<String> {
    parse_host_scope(pattern).map(|scope| scope.host().to_owned())
}

fn is_valid_scope_domain(domain: &str) -> bool {
    if domain.is_empty() || domain.len() > 253 {
        return false;
    }
    let mut label_count = 0usize;
    for label in domain.split('.') {
        label_count += 1;
        let bytes = label.as_bytes();
        if bytes.is_empty()
            || bytes.len() > 63
            || !bytes[0].is_ascii_alphanumeric()
            || !bytes[bytes.len() - 1].is_ascii_alphanumeric()
            || !bytes
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        {
            return false;
        }
    }
    label_count >= 2
}

fn parse_host_scope(pattern: &str) -> Option<HostScope> {
    let after_anchor = pattern.strip_prefix('^')?;
    let after_scheme = after_anchor
        .strip_prefix("https?://")
        .or_else(|| after_anchor.strip_prefix("https://"))
        .or_else(|| after_anchor.strip_prefix("http://"))?;

    let (allow_www, rest) = if let Some(stripped) = after_scheme.strip_prefix(r"(?:www\.)?") {
        (true, stripped)
    } else {
        (false, after_scheme)
    };

    // Parse literal domain with escaped dots only (`\.`).
    let mut host = String::new();
    let bytes = rest.as_bytes();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        let byte = bytes[cursor];
        if byte.is_ascii_alphanumeric() || byte == b'-' {
            host.push(byte.to_ascii_lowercase() as char);
            cursor += 1;
        } else if byte == b'\\' && cursor + 1 < bytes.len() && bytes[cursor + 1] == b'.' {
            host.push('.');
            cursor += 2;
        } else {
            break;
        }
    }

    if !is_valid_scope_domain(&host) {
        return None;
    }

    let mut tail = &rest[cursor..];

    // Optional literal or digit-only port group.
    if let Some(after_port) = tail.strip_prefix(r"(?::\d+)?") {
        tail = after_port;
    } else if let Some(after_colon) = tail.strip_prefix(':') {
        let digits = after_colon
            .bytes()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits == 0 {
            return None;
        }
        tail = &after_colon[digits..];
    }

    // Require an unambiguous authority terminator (never `@` or bare `:`).
    if tail == "$" {
        return Some(if allow_www {
            HostScope::WithWww(host)
        } else {
            HostScope::Exact(host)
        });
    }

    let after_terminator = tail
        .strip_prefix("(?:[/?#]|$)")
        .or_else(|| tail.strip_prefix("[/?#]"))
        .or_else(|| tail.strip_prefix("(?:\\/|$)"))
        .or_else(|| tail.strip_prefix("(?:/|$)"))
        .or_else(|| tail.strip_prefix("\\/"))
        .or_else(|| tail.strip_prefix('/'))
        .or_else(|| tail.strip_prefix("\\?"))
        .or_else(|| tail.strip_prefix('#'))?;

    // Reject quantified terminators (e.g. `/?`, `/*`, `/{0,1}`, `(?:[/?#]|$)?`)
    // because making the delimiter optional lets the regex match `host.evil.com`.
    if after_terminator.starts_with(['?', '*', '{']) {
        return None;
    }

    if !is_safe_anchored_tail(after_terminator) {
        return None;
    }

    Some(if allow_www {
        HostScope::WithWww(host)
    } else {
        HostScope::Exact(host)
    })
}

fn is_safe_anchored_tail(tail: &str) -> bool {
    let bytes = tail.as_bytes();
    let mut index = 0usize;
    let mut depth = 0usize;
    let mut in_char_class = false;

    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'\\' {
            let Some(&next) = bytes.get(index + 1) else {
                return false;
            };
            // Reject numeric backreferences.
            if next.is_ascii_digit() {
                return false;
            }
            index += 2;
            continue;
        }

        if in_char_class {
            if byte == b']' {
                in_char_class = false;
            }
            index += 1;
            continue;
        }

        match byte {
            b'[' => in_char_class = true,
            b'|' if depth == 0 => return false,
            b'(' => {
                // Reject inline flags, lookarounds, and named groups.
                if bytes.get(index + 1) == Some(&b'?') && bytes.get(index + 2) != Some(&b':') {
                    return false;
                }
                depth += 1;
            }
            b')' => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            _ => {}
        }
        index += 1;
    }

    depth == 0 && !in_char_class
}

fn build_host_scopes(patterns: &[String]) -> Option<Vec<HostScope>> {
    patterns
        .iter()
        .map(|pattern| parse_host_scope(pattern))
        .collect()
}

#[derive(Debug, Clone)]
pub struct RegexRules {
    set: RegexSet, // The Single Source of Truth
    host_scopes: Option<Vec<HostScope>>,
}

impl Default for RegexRules {
    fn default() -> Self {
        Self {
            set: RegexSet::empty(),
            host_scopes: Some(Vec::new()),
        }
    }
}

impl RegexRules {
    pub fn new(patterns: Vec<String>) -> Result<Self, Error> {
        let set = Self::build_set(&patterns)?;
        let host_scopes = build_host_scopes(&patterns);
        Ok(Self { set, host_scopes })
    }

    pub fn add_patterns(&mut self, new_patterns: Vec<String>) -> Result<(), Error> {
        if new_patterns.is_empty() {
            return Ok(());
        }

        let mut all_patterns = self.set.patterns().to_vec();

        all_patterns.extend(new_patterns);

        self.set = Self::build_set(&all_patterns)?;
        self.host_scopes = build_host_scopes(&all_patterns);
        Ok(())
    }

    pub fn remove_pattern(&mut self, pattern: &str) -> Result<(), Error> {
        let mut all_patterns = self.set.patterns().to_vec();

        if let Some(pos) = all_patterns.iter().position(|x| x == pattern) {
            all_patterns.swap_remove(pos);

            self.set = Self::build_set(&all_patterns)?;
            self.host_scopes = build_host_scopes(&all_patterns);
        }
        Ok(())
    }

    pub fn contains(&self, entry: &str) -> bool {
        self.set.is_match(entry)
    }

    pub fn may_match_host(&self, host: &str) -> bool {
        if self.is_empty() {
            return false;
        }
        match &self.host_scopes {
            None => true,
            Some(scopes) => scopes.iter().any(|scope| scope.matches(host)),
        }
    }

    pub fn patterns(&self) -> &[String] {
        self.set.patterns()
    }

    pub fn is_empty(&self) -> bool {
        self.set.patterns().is_empty()
    }

    fn build_set(patterns: &[String]) -> Result<RegexSet, Error> {
        RegexSetBuilder::new(patterns)
            .size_limit(100 * (1 << 20)) // 100 MB limit
            .dfa_size_limit(50 * (1 << 20)) // 50 MB cache limit
            .build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_user_def_entries_basic_matching() {
        let patterns = vec![String::from("hello.com"), String::from("sample.net")];
        let user_def_entries = RegexRules::new(patterns).unwrap();

        assert!(user_def_entries.contains("hello.com"));
        assert!(user_def_entries.contains("hello.com/mypage"));
        assert!(user_def_entries.contains("sample.net/samplepage"));
        assert!(!user_def_entries.contains("sample"));
    }

    #[test]
    fn test_for_uri_path() {
        let patterns = vec![String::from("hello")];
        let user_def_entries = RegexRules::new(patterns).unwrap();

        assert!(user_def_entries.contains("hello"));
        assert!(user_def_entries.contains("mypage.com/hello"));
        assert!(user_def_entries.contains("mypage.com/hello2"));
    }

    #[test]
    fn test_add_patterns() {
        let mut entries = RegexRules::new(vec!["initial".to_string()]).unwrap();

        assert!(entries.contains("initial"));
        assert!(!entries.contains("added"));

        entries.add_patterns(vec!["added".to_string()]).unwrap();

        assert!(entries.contains("initial"));
        assert!(entries.contains("added"));
    }

    #[test]
    fn test_add_empty_pattern_list() {
        let mut entries = RegexRules::new(vec!["keep".to_string()]).unwrap();
        entries.add_patterns(vec![]).unwrap();

        assert!(entries.contains("keep"));
        assert_eq!(entries.patterns().len(), 1);
    }

    #[test]
    fn test_remove_pattern() {
        let mut entries = RegexRules::new(vec!["alpha".to_string(), "beta".to_string()]).unwrap();

        assert!(entries.contains("alpha"));
        assert!(entries.contains("beta"));

        entries.remove_pattern("alpha").unwrap();

        assert!(!entries.contains("alpha"));
        assert!(entries.contains("beta"));
    }

    #[test]
    fn test_remove_non_existent_pattern() {
        let mut entries = RegexRules::new(vec!["exist".to_string()]).unwrap();
        entries.remove_pattern("missing").unwrap();

        assert!(entries.contains("exist"));
        assert_eq!(entries.patterns().len(), 1);
    }

    #[test]
    fn test_default_implementation() {
        let mut entries = RegexRules::default();
        assert!(!entries.contains("anything"));

        entries.add_patterns(vec!["something".to_string()]).unwrap();
        assert!(entries.contains("something"));
    }

    #[test]
    fn test_complex_regex_anchors() {
        let patterns = vec![r"^\d{3}$".to_string()];
        let entries = RegexRules::new(patterns).unwrap();

        assert!(entries.contains("123"));
        assert!(!entries.contains("1234"));
        assert!(!entries.contains("a123"));
    }

    /// The seeded default-block rules (migration 0022) anchor their domains to
    /// host boundaries. Previously the seeds were bare domain strings matched
    /// with unanchored substring semantics, so `x.com` also matched
    /// `https://x.community/` and `https://notx.com/` — the over-match the
    /// founder's hybrid decision fixed. The engine tests rules against the full
    /// URI string, so the pattern requires a start / slash / dot before the
    /// host (bare host, scheme `://`, or subdomain) and a
    /// path/query/fragment/port separator or end after it.
    #[test]
    fn test_host_boundary_anchored_rules() {
        let patterns = vec![r"(?:^|[/.])x\.com(?:[/?#:]|$)".to_string()];
        let rules = RegexRules::new(patterns).unwrap();

        // The exact regressions from the over-match report:
        assert!(rules.contains("https://x.com/"));
        assert!(rules.contains("https://www.x.com/path"));
        assert!(!rules.contains("https://x.community/"));
        assert!(!rules.contains("https://notx.com/"));

        // Scheme, port, and bare-host variants of the same host still match.
        assert!(rules.contains("http://x.com/"));
        assert!(rules.contains("https://x.com:8443/path"));
        assert!(rules.contains("x.com"));

        // Hosts that merely contain `x.com` as a substring do not match.
        assert!(!rules.contains("https://x.com.evil.com/"));
        assert!(!rules.contains("https://evil.com/path?next=x.com"));
    }

    #[test]
    fn test_invalid_regex_error() {
        let patterns = vec![r"(".to_string()];
        let result = RegexRules::new(patterns);
        assert!(result.is_err());
    }

    #[test]
    fn test_pattern_list_retrieval() {
        let mut entries = RegexRules::new(vec!["a".to_string()]).unwrap();
        entries.add_patterns(vec!["b".to_string()]).unwrap();

        let patterns = entries.patterns();
        assert!(patterns.contains(&"a".to_string()));
        assert!(patterns.contains(&"b".to_string()));
        assert_eq!(patterns.len(), 2);
    }

    #[test]
    fn extract_literal_host_scope_accepts_strictly_anchored_hosts() {
        assert_eq!(
            extract_literal_host_scope(r"^https?://(?:www\.)?example\.com(?::\d+)?(?:[/?#]|$)"),
            Some("example.com".to_string())
        );
        assert_eq!(
            extract_literal_host_scope(r"^https?://example\.com(?::\d+)?/shorts(?:/|$)"),
            Some("example.com".to_string())
        );
        assert_eq!(
            extract_literal_host_scope(r"^https://example\.com/feed$"),
            Some("example.com".to_string())
        );
        assert_eq!(
            extract_literal_host_scope(r"^http://example\.com$"),
            Some("example.com".to_string())
        );
        assert_eq!(
            extract_literal_host_scope(r"^https?://example\.com:8443/(a|b)"),
            Some("example.com".to_string())
        );
    }

    #[test]
    fn extract_literal_host_scope_rejects_complex_or_unsafe_patterns() {
        for pattern in [
            r"/shorts(?:/|$)",
            r"^https?://example\.com",
            r"^https?://example\.com/a|evil\.com",
            r"^https?://(?:a\.com|b\.com)/",
            r"^https?://.*example\.com/",
            r"^https?://example.com/",
            r"(?m)^https?://example\.com/",
            r"^https?://example\.com/(?m)foo",
            r"^https?://example\.com/(?=foo)",
            r"^https?://example\.com/\1",
            r"^https?://example\.com(?:[/?#:]|$)",
            r"(?:^|[/.])x\.com(?:[/?#:]|$)",
            r"^https?://example\.com?$",
            r"^https?://example\.com?\.evil\.com/",
            r"^https?://example\.com/?\.evil\.com/",
            r"^https?://example\.com(?:[/?#]|$)?\.evil\.com/",
            r"^https?://example\.com\/*\.evil\.com/",
            r"^https?://example\.com/{0,1}\.evil\.com/",
        ] {
            assert_eq!(
                extract_literal_host_scope(pattern),
                None,
                "pattern {pattern:?} must not be narrowed"
            );
        }
    }

    #[test]
    fn regex_rules_host_scope_matching_respects_exact_and_www() {
        let exact = RegexRules::new(vec![r"^https?://example\.com(?::\d+)?/shorts".into()]).unwrap();
        assert!(exact.may_match_host("example.com"));
        assert!(exact.may_match_host("EXAMPLE.COM."));
        assert!(!exact.may_match_host("www.example.com"));
        assert!(!exact.may_match_host("sub.example.com"));
        assert!(!exact.may_match_host("example.com.evil.com"));
        assert!(!exact.may_match_host("other.com"));

        let with_www =
            RegexRules::new(vec![r"^https?://(?:www\.)?example\.com(?::\d+)?(?:[/?#]|$)".into()])
                .unwrap();
        assert!(with_www.may_match_host("example.com"));
        assert!(with_www.may_match_host("www.example.com"));
        assert!(with_www.may_match_host("WWW.EXAMPLE.COM."));
        assert!(!with_www.may_match_host("api.example.com"));
        assert!(!with_www.may_match_host("example.com.evil.com"));

        let mixed = RegexRules::new(vec![
            r"^https?://example\.com/shorts".into(),
            r"/global-block".into(),
        ])
        .unwrap();
        assert!(mixed.may_match_host("other.com"));
    }
}
