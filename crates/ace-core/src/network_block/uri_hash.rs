use std::fmt::{self, Write as _};

use nutype::nutype;
use xxhash_rust::xxh3::{Xxh3, xxh3_64};

struct Xxh3Writer(Xxh3);

impl fmt::Write for Xxh3Writer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0.update(s.as_bytes());
        Ok(())
    }
}

#[nutype(derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Display, AsRef))]
pub struct UriHash(u64);

impl UriHash {
    pub fn from_uri(uri: &http::uri::Uri) -> UriHash {
        let mut writer = Xxh3Writer(Xxh3::new());
        // Formatting into an in-memory hasher is infallible and matches `uri.to_string()` bytes.
        let _ = write!(writer, "{uri}");
        UriHash::new(writer.0.digest())
    }

    pub fn from_text(uri: &str) -> UriHash {
        UriHash::new(xxh3_64(uri.as_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_uri_matches_from_text_display() {
        for raw in [
            "/",
            "/path/to/page?a=1&b=2",
            "https://example.com/",
            "https://example.com:8443/search?q=test",
            "http://[::1]:8080/health",
        ] {
            let uri: http::uri::Uri = raw.parse().unwrap();
            assert_eq!(UriHash::from_uri(&uri), UriHash::from_text(&uri.to_string()));
        }
    }
}
