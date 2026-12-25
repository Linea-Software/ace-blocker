use nutype::nutype;
use uuid::Uuid;

pub use ace_engine_protocol::types::{SitePackFormat, SitePackId, SitePackSourceType};

#[nutype(derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, From, Into, Display, Deref, AsRef
))]
pub struct NetworkBlockId(Uuid);

#[nutype(derive(Debug, Clone, PartialEq, Eq, From, Into, Display, Deref, AsRef))]
pub struct SitePackSourceId(Uuid);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockingResult {
    NotBlocked,
    Blocked,
}

impl BlockingResult {
    pub fn is_blocked(&self) -> bool {
        matches!(self, Self::Blocked)
    }
}

#[derive(Debug, Clone)]
pub struct SitePackSource {
    pub id: SitePackSourceId,
    pub site_pack_id: SitePackId,
    pub source: String,
    pub source_type: SitePackSourceType,
    pub format: SitePackFormat,
}
