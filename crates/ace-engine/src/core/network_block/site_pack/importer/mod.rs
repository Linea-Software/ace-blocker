// The inner module is intentionally named after its directory
// (`importer/importer.rs`); the lint is a false positive here.
#![expect(clippy::module_inception)]

pub mod importer;
pub mod stream;

pub use importer::Importer;
pub use stream::{SitePackCreationStatus, SitePackImportPhase, SitePackImportStream};

use nutype::nutype;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

pub use ace_engine_protocol::types::{SitePackFormat, SitePackId, SitePackSourceType};

#[nutype(derive(Debug, Clone, PartialEq, Eq, From, Into, Display, Deref, AsRef))]
pub struct SitePackSourceId(Uuid);

#[derive(Debug, Clone)]
pub struct SitePackSource {
    pub id: SitePackSourceId,
    pub site_pack_id: SitePackId,
    pub source: String,
    pub source_type: SitePackSourceType,
    pub format: SitePackFormat,
}

#[derive(Debug, Clone, Error)]
pub enum SitePackImportError {
    #[error("Failed to download the source: {message}")]
    DownloadFailure { message: String },
    #[error("Failed to read or write a file: {message}")]
    IoFailure { message: String },
    #[error("Failed to parse a line of the source: {message}")]
    ParsingFailure { message: String },
    #[error("Failed to access the site pack database: {message}")]
    DatabaseFailure { message: String },
    #[error("Failed to restore the site pack from backup: {message}")]
    BackupFailure { message: String },
}

impl From<crate::db::error::DBError> for SitePackImportError {
    fn from(error: crate::db::error::DBError) -> Self {
        SitePackImportError::DatabaseFailure {
            message: error.to_string(),
        }
    }
}

impl From<ace_domain_blocklist::DomainLineParsingError> for SitePackImportError {
    fn from(error: ace_domain_blocklist::DomainLineParsingError) -> Self {
        SitePackImportError::ParsingFailure {
            message: error.to_string(),
        }
    }
}

#[cfg(test)]
mod site_pack_id_tests {
    use super::SitePackId;

    #[test]
    fn rejects_unsafe_identifiers_and_serialized_empty_ids() {
        for invalid in [
            "",
            ".",
            "..",
            "../etc",
            "C:foo",
            "folder/child",
            "CON",
            "pack?",
        ] {
            assert!(SitePackId::try_new(invalid).is_err(), "{invalid}");
        }
        assert!(serde_json::from_str::<SitePackId>(r#""""#).is_err());
        assert!(SitePackId::try_new("pack-adult-free").is_ok());
    }
}
