use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use std::ops::{Add, AddAssign, Deref, Mul, Sub, SubAssign};
use std::str::FromStr;
use strum::{AsRefStr, Display, EnumString};

/// IDs stored as directory names must be safe single components on Windows
/// and Unix; canonical catalog IDs (e.g. pack-adult-free) need not be UUIDs.
pub fn is_safe_site_pack_id(value: &str) -> bool {
    if value.is_empty()
        || value.len() > 128
        || value.starts_with('.')
        || value.ends_with('.')
        || value.contains("..")
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return false;
    }

    // Windows device basenames are reserved even with an extension.
    let basename = value.split('.').next().unwrap_or("");
    let basename = basename.to_ascii_uppercase();
    !matches!(
        basename.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SitePackIdError;

impl fmt::Display for SitePackIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid site pack ID")
    }
}

impl std::error::Error for SitePackIdError {}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct SitePackId(String);

impl SitePackId {
    pub fn try_new(value: impl Into<String>) -> Result<Self, SitePackIdError> {
        let value = value.into();
        if is_safe_site_pack_id(&value) {
            Ok(Self(value))
        } else {
            Err(SitePackIdError)
        }
    }

    pub fn into_inner(self) -> String {
        self.0
    }

    /// Generates a new UUIDv7 site-pack identifier.
    ///
    /// Canonical hyphenated UUID strings always satisfy [`is_safe_site_pack_id`].
    pub fn generate() -> Self {
        Self::from_uuid(uuid::Uuid::now_v7())
    }

    /// Converts a UUID into a [`SitePackId`].
    ///
    /// Canonical hyphenated UUID strings always satisfy [`is_safe_site_pack_id`].
    pub fn from_uuid(value: uuid::Uuid) -> Self {
        Self::try_new(value.to_string()).expect("canonical UUID must be a safe site pack ID")
    }
}

impl TryFrom<String> for SitePackId {
    type Error = SitePackIdError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl TryFrom<&str> for SitePackId {
    type Error = SitePackIdError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl FromStr for SitePackId {
    type Err = SitePackIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s)
    }
}

impl fmt::Display for SitePackId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Deref for SitePackId {
    type Target = String;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for SitePackId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for SitePackId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct Percentage(f64);

impl Percentage {
    pub fn new(value: f64) -> Self {
        Self(value.clamp(0.0, 100.0))
    }

    pub const fn into_inner(self) -> f64 {
        self.0
    }
}

impl fmt::Display for Percentage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl<'de> Deserialize<'de> for Percentage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = f64::deserialize(deserializer)?;
        Ok(Self::new(raw))
    }
}

impl Add for Percentage {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Percentage::new(self.into_inner() + other.into_inner())
    }
}

impl AddAssign for Percentage {
    fn add_assign(&mut self, other: Self) {
        *self = Percentage::new(self.into_inner() + other.into_inner());
    }
}

impl Sub for Percentage {
    type Output = Self;

    fn sub(self, other: Self) -> Self {
        Percentage::new(self.into_inner() - other.into_inner())
    }
}

impl SubAssign for Percentage {
    fn sub_assign(&mut self, other: Self) {
        *self = Percentage::new(self.into_inner() - other.into_inner());
    }
}

impl Mul for Percentage {
    type Output = Self;

    fn mul(self, rhs: Self) -> Self {
        Percentage::new((self.into_inner() * rhs.into_inner()) / 100.0)
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Display, EnumString,
)]
#[serde(rename_all = "lowercase")]
pub enum SitePackFormat {
    #[strum(serialize = "standard")]
    Standard,
    #[strum(serialize = "wildcard")]
    WildCardDomains,
    /// Let the engine detect the format by sampling the file content.
    #[serde(rename = "auto")]
    #[strum(serialize = "auto")]
    Auto,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Display, EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum SitePackSourceType {
    Url,
    File,
    /// Inline blocklist content, persisted with the source metadata.
    Text,
}

/// Represents the current phase of a site pack import/resync operation.
#[derive(Serialize, Deserialize, Display, AsRefStr, Clone, Debug, PartialEq)]
#[strum(serialize_all = "SCREAMING_SNAKE_CASE")]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SitePackImportPhase {
    Initializing,
    Downloading,
    Extracting,
    Importing,
    Restoring,
    Finalizing,
    Completed,
}

#[derive(Serialize, Deserialize, Display, AsRefStr, Clone, Debug, PartialEq)]
#[strum(serialize_all = "SCREAMING_SNAKE_CASE")]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SitePackCreationStatus {
    Started {
        site_pack_id: SitePackId,
        progress: Percentage,
        phase: SitePackImportPhase,
    },
    InProgress {
        site_pack_id: SitePackId,
        progress: Percentage,
        phase: SitePackImportPhase,
    },
    Completed {
        site_pack_id: SitePackId,
        progress: Percentage,
        phase: SitePackImportPhase,
    },
    Failed {
        error: String,
        phase: Option<SitePackImportPhase>,
    },
}

/// Whether an enabled block enforces continuously or only in configured windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleMode {
    Always,
    Scheduled,
}

impl ScheduleMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Scheduled => "scheduled",
        }
    }

    pub fn parse_persisted(value: &str) -> Option<Self> {
        match value {
            "always" => Some(Self::Always),
            "scheduled" => Some(Self::Scheduled),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserDefinedRuleType {
    Domain,
    Regex,
}

impl std::fmt::Display for UserDefinedRuleType {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Domain => "domain",
            Self::Regex => "regex",
        })
    }
}

impl std::str::FromStr for UserDefinedRuleType {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "domain" => Ok(Self::Domain),
            "regex" => Ok(Self::Regex),
            other => Err(format!("invalid user rule type: {other}")),
        }
    }
}

/// Machine-readable enforcement status for Resistance Mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnforcementStatus {
    Operational,
    Disabled,
    ScriptsMissing,
    ScriptsInvalid,
    NoScriptsEnabled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserDefinedRule {
    pub rule: String,
    pub rule_type: UserDefinedRuleType,
}

impl UserDefinedRule {
    pub fn new(rule: String, rule_type: UserDefinedRuleType) -> Self {
        Self { rule, rule_type }
    }
}

/// Development-only entitlement override shared with the engine control RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DebugProPolicy {
    Pro,
    Free,
    Default,
}

impl DebugProPolicy {
    pub const fn to_u8(self) -> u8 {
        match self {
            Self::Default => 0,
            Self::Pro => 1,
            Self::Free => 2,
        }
    }

    pub const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Pro,
            2 => Self::Free,
            _ => Self::Default,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BackupSitePackSource {
    pub source: String,
    pub source_type: String,
    pub format: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BackupSitePack {
    pub id: String,
    #[serde(default)]
    pub remote_id: Option<String>,
    #[serde(default)]
    pub requires_pro: bool,
    #[serde(default)]
    pub version: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub icon: Option<String>,
    pub sources: Vec<BackupSitePackSource>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BackupScheduleEntry {
    pub start_time: String,
    pub end_time: String,
    pub monday: bool,
    pub tuesday: bool,
    pub wednesday: bool,
    pub thursday: bool,
    pub friday: bool,
    pub saturday: bool,
    pub sunday: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BackupNetworkBlock {
    pub id: uuid::Uuid,
    pub name: String,
    pub enabled: bool,
    pub schedule_mode: ScheduleMode,
    pub safe_search: bool,
    pub icon: Option<String>,
    pub schedule_timezone: String,
    pub schedules: Vec<BackupScheduleEntry>,
    pub user_rules: Vec<UserDefinedRule>,
    pub connected_site_packs: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EngineBackup {
    pub version: String,
    pub custom_site_packs: Vec<BackupSitePack>,
    pub network_blocks: Vec<BackupNetworkBlock>,
    pub deactivated_resistance_scripts: Vec<String>,
    #[serde(default)]
    pub activated_resistance_scripts: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::SitePackId;

    #[test]
    fn site_pack_id_constructors_produce_valid_ids() {
        let generated = SitePackId::generate();
        let nil = SitePackId::from_uuid(uuid::Uuid::nil());
        assert!(uuid::Uuid::parse_str(generated.as_ref()).is_ok());
        assert_eq!(nil.as_ref(), "00000000-0000-0000-0000-000000000000");
    }
}
