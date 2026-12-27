//! Core domain types, scheduling, lock semantics, rules, and shared errors.

pub mod common;
pub mod db_error;
pub mod network_block;
mod schema_conversions;
pub mod site_pack_types;

pub use common::constants;
pub use common::domain_types::{
    ApiKey, BundleSchemaVersion, PackDbFormatVersion, RemoteSitePackId, Sha256Digest,
    SitePackVersion,
};
pub use common::lock::{Lock, LockState};
pub use common::percentage::Percentage;
pub use common::safe_search::SafeSearchEnforcement;
pub use common::schedule::{
    Schedule, ScheduleEntry, ScheduleEntryId, bitmask_to_weekday_set, weekday_set_to_bitmask,
};
pub use db_error::DBError;
pub use network_block::{CacheCounters, CacheMetricsSnapshot};
pub use network_block::regex_rules::RegexRules;
pub use network_block::uri_hash::UriHash;
pub use network_block::user_defined_rules::{
    UserDefinedRule, UserDefinedRuleType, UserDefinedRules, UserDefinedRulesError,
};
pub use site_pack_types::{
    BlockingResult, NetworkBlockId, SitePackFormat, SitePackId, SitePackSource, SitePackSourceId,
    SitePackSourceType,
};
