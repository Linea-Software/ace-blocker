use std::fmt;
use std::ops::Deref;
use uuid::Uuid;

pub use ace_engine_protocol::types::{SitePackFormat, SitePackId, SitePackSourceType};

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NetworkBlockId(Uuid);

impl NetworkBlockId {
    pub const fn new(value: Uuid) -> Self {
        Self(value)
    }

    pub const fn into_inner(self) -> Uuid {
        self.0
    }
}

impl From<Uuid> for NetworkBlockId {
    fn from(value: Uuid) -> Self {
        Self(value)
    }
}

impl From<NetworkBlockId> for Uuid {
    fn from(value: NetworkBlockId) -> Self {
        value.0
    }
}

impl fmt::Display for NetworkBlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl Deref for NetworkBlockId {
    type Target = Uuid;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<Uuid> for NetworkBlockId {
    fn as_ref(&self) -> &Uuid {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SitePackSourceId(Uuid);

impl SitePackSourceId {
    pub const fn new(value: Uuid) -> Self {
        Self(value)
    }

    pub const fn into_inner(self) -> Uuid {
        self.0
    }
}

impl From<Uuid> for SitePackSourceId {
    fn from(value: Uuid) -> Self {
        Self(value)
    }
}

impl From<SitePackSourceId> for Uuid {
    fn from(value: SitePackSourceId) -> Self {
        value.0
    }
}

impl fmt::Display for SitePackSourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl Deref for SitePackSourceId {
    type Target = Uuid;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<Uuid> for SitePackSourceId {
    fn as_ref(&self) -> &Uuid {
        &self.0
    }
}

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
