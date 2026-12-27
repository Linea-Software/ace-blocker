//! Small, versioned protocol shared by the engine and the userspace watchdog.
//!
//! The channel intentionally carries only availability metadata. Application
//! secrets, URLs, domains, user activity, and certificate material do not
//! belong here.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::Duration;
use uuid::Uuid;

macro_rules! uuid_newtype {
    ($(#[$meta:meta])* $vis:vis struct $name:ident;) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        $vis struct $name(Uuid);

        impl $name {
            pub const fn new(value: Uuid) -> Self {
                Self(value)
            }

            pub const fn into_inner(self) -> Uuid {
                self.0
            }
        }

        impl From<Uuid> for $name {
            fn from(value: Uuid) -> Self {
                Self(value)
            }
        }

        impl From<$name> for Uuid {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }
    };
}

uuid_newtype! {
    /// Uniquely identifies one engine process lifetime, not an installation.
    pub struct EngineInstanceId;
}

uuid_newtype! {
    /// Per-ping challenge echoed by the engine to bind each pong to its ping.
    pub struct WatchdogNonce;
}

pub const ENGINE_SERVICE_NAME: &str = "AceEngine";
pub const WATCHDOG_SERVICE_NAME: &str = "AceEngineWatchdog";
pub const WATCHDOG_PIPE_NAME: &str = r"\\.\pipe\AceBlocker\WatchdogV1";

/// Protected Windows service DACL shared by the MSI installer and runtime
/// mutual self-healing:
/// - `SY` (LocalSystem): `GA` (full control for SCM, MSI deferred actions, and
///   mutual engine/watchdog self-healing).
/// - `BA` (Administrators): query config/status, enumerate dependents,
///   interrogate, start, and read DACL (`sdshow`) — deliberately NO `DC`
///   (change config), `WP` (stop), `SD` (delete), `WD` (write DACL), or `WO`.
/// - `BU` (Users): read/query status only.
pub const SERVICE_SECURITY_SDDL: &str = "D:P(A;;GA;;;SY)(A;;CCLCSWRPLORC;;;BA)(A;;CCLCSWLO;;;BU)";

/// Protected Windows process DACL applied at startup by LocalSystem services:
/// - `SY` (LocalSystem): `GA` (keeps hang recovery between engine and watchdog
///   working).
/// - `BA` (Administrators): `SYNCHRONIZE | READ_CONTROL |
///   PROCESS_QUERY_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION`
///   (`0x00121400`) — allows monitoring PID/memory while denying
///   `PROCESS_TERMINATE`, `PROCESS_SUSPEND_RESUME`, `PROCESS_VM_WRITE`,
///   `WRITE_DAC`, and `WRITE_OWNER`.
pub const PROCESS_SECURITY_SDDL: &str = "D:P(A;;GA;;;SY)(A;;0x00121400;;;BA)";

/// Standard SCM restart delay applied by the installer and mutual self-healing.
pub const SERVICE_RESTART_DELAY: Duration = Duration::from_secs(2);
/// SCM failure-counter reset period (1 day).
pub const SERVICE_FAILURE_RESET_PERIOD: Duration = Duration::from_secs(86_400);

pub const LINUX_ENGINE_SERVICE_NAME: &str = "ace-engine.service";
pub const LINUX_WATCHDOG_SERVICE_NAME: &str = "ace-watchdog.service";
pub const LINUX_WATCHDOG_RUNTIME_DIR: &str = "/run/ace-blocker";
pub const LINUX_WATCHDOG_SOCKET_PATH: &str = "/run/ace-blocker/watchdog.sock";
pub const LINUX_WATCHDOG_PAUSE_PATH: &str = "/run/ace-blocker/watchdog-heartbeat.pause";

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(3);
// Windows first boots can be busy with certificate trust, WebView2 and Wintun
// initialization. Allow enough time for real progress before declaring the
// engine hung; Linux keeps its tighter watchdog timing.
#[cfg(windows)]
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(not(windows))]
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(windows)]
pub const HEARTBEAT_FAILURE_THRESHOLD: u32 = 4;
#[cfg(not(windows))]
pub const HEARTBEAT_FAILURE_THRESHOLD: u32 = 3;
#[cfg(windows)]
pub const ENGINE_STARTUP_GRACE: Duration = Duration::from_secs(60);
#[cfg(not(windows))]
pub const ENGINE_STARTUP_GRACE: Duration = Duration::from_secs(20);
/// Continuous healthy uptime required before resetting recovery backoff.
/// Short enough that manual process kills always recover within ~2s instead of
/// escalating into a 60s gap, while still throttling genuine startup crash loops.
pub const STABLE_RESET_INTERVAL: Duration = Duration::from_secs(30);
/// Maximum silence tolerated by the engine on an open watchdog IPC session
/// before treating the watchdog as hung or suspended.
pub const WATCHDOG_SILENCE_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_MAINTENANCE_TTL: Duration = Duration::from_secs(180);
pub const MIN_MAINTENANCE_TTL: Duration = Duration::from_secs(120);
pub const MAX_MAINTENANCE_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintenanceReason {
    UnlockedShutdown,
}

/// Engine heartbeats and bounded maintenance requests.
/// Maintenance is requested only after the authorized shutdown lock checks;
/// the watchdog does not independently evaluate the blocking policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
// Remoc binary codecs cannot decode internally tagged enums (deserialize_any).
#[serde(rename_all = "snake_case")]
pub enum EngineToWatchdog {
    Hello {
        engine_instance_id: EngineInstanceId,
    },
    Pong {
        sequence: u64,
        nonce: WatchdogNonce,
        engine_instance_id: EngineInstanceId,
    },
    BeginMaintenance {
        engine_instance_id: EngineInstanceId,
        ttl_ms: u64,
        reason: MaintenanceReason,
    },
}

/// Watchdog challenges and responses to maintenance requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
// Remoc binary codecs cannot decode internally tagged enums (deserialize_any).
#[serde(rename_all = "snake_case")]
pub enum WatchdogToEngine {
    Ping { sequence: u64, nonce: WatchdogNonce },
    MaintenanceAccepted { ttl_ms: u64 },
    MaintenanceRejected { reason: String },
}

/// Clamps a maintenance lease to the shared lower and upper protocol bounds.
pub fn clamp_maintenance_ttl(requested: Duration) -> Duration {
    requested.clamp(MIN_MAINTENANCE_TTL, MAX_MAINTENANCE_TTL)
}

/// Bounded recovery schedule used after watchdog-level recovery attempts.
///
/// SCM handles the first service failures. This schedule prevents the
/// watchdog itself from creating a rapid respawn loop when recovery keeps
/// failing.
pub fn recovery_delay(failure_count: u32) -> Duration {
    match failure_count {
        0 | 1 => Duration::from_secs(1),
        2 => Duration::from_secs(2),
        3 => Duration::from_secs(5),
        4 => Duration::from_secs(10),
        5 => Duration::from_secs(30),
        _ => Duration::from_secs(60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maintenance_ttl_is_bounded() {
        assert_eq!(
            clamp_maintenance_ttl(Duration::from_secs(5)),
            MIN_MAINTENANCE_TTL
        );
        assert_eq!(
            clamp_maintenance_ttl(Duration::from_secs(240)),
            Duration::from_secs(240)
        );
        assert_eq!(
            clamp_maintenance_ttl(Duration::from_secs(900)),
            MAX_MAINTENANCE_TTL
        );
    }

    #[test]
    fn recovery_delay_caps_at_one_minute() {
        assert_eq!(recovery_delay(1), Duration::from_secs(1));
        assert_eq!(recovery_delay(3), Duration::from_secs(5));
        assert_eq!(recovery_delay(100), Duration::from_secs(60));
    }

    #[tokio::test]
    async fn heartbeat_messages_round_trip_on_real_remoc_session() {
        use remoc::rch::base::{Receiver, Sender};

        let (client_stream, server_stream) = tokio::io::duplex(65_536);
        let (client_rx, client_tx) = tokio::io::split(client_stream);
        let (server_rx, server_tx) = tokio::io::split(server_stream);

        let (client, server) = tokio::join!(
            remoc::Connect::io(remoc::Cfg::default(), client_rx, client_tx),
            remoc::Connect::io(remoc::Cfg::default(), server_rx, server_tx)
        );
        let (client_connection, mut to_watchdog, mut from_watchdog): (
            _,
            Sender<EngineToWatchdog>,
            Receiver<WatchdogToEngine>,
        ) = client.unwrap();
        let (server_connection, mut to_engine, mut from_engine): (
            _,
            Sender<WatchdogToEngine>,
            Receiver<EngineToWatchdog>,
        ) = server.unwrap();
        let client_task = tokio::spawn(client_connection);
        let server_task = tokio::spawn(server_connection);

        let instance = EngineInstanceId::from(Uuid::new_v4());
        let nonce = WatchdogNonce::from(Uuid::new_v4());
        let messages = [
            EngineToWatchdog::Hello {
                engine_instance_id: instance,
            },
            EngineToWatchdog::Pong {
                sequence: 42,
                nonce,
                engine_instance_id: instance,
            },
            EngineToWatchdog::BeginMaintenance {
                engine_instance_id: instance,
                ttl_ms: 120_000,
                reason: MaintenanceReason::UnlockedShutdown,
            },
        ];
        for message in messages {
            to_watchdog.send(message.clone()).await.unwrap();
            assert_eq!(from_engine.recv().await.unwrap(), Some(message));
        }
        let replies = [
            WatchdogToEngine::Ping { sequence: 8, nonce },
            WatchdogToEngine::MaintenanceAccepted { ttl_ms: 120_000 },
            WatchdogToEngine::MaintenanceRejected {
                reason: "locked".to_string(),
            },
        ];
        for reply in replies {
            to_engine.send(reply.clone()).await.unwrap();
            assert_eq!(from_watchdog.recv().await.unwrap(), Some(reply));
        }
        client_task.abort();
        server_task.abort();
    }

    #[test]
    fn heartbeat_message_round_trips_as_json() {
        let message = EngineToWatchdog::Pong {
            sequence: 42,
            nonce: WatchdogNonce::from(Uuid::new_v4()),
            engine_instance_id: EngineInstanceId::from(Uuid::new_v4()),
        };
        let encoded = serde_json::to_string(&message).unwrap();
        let decoded: EngineToWatchdog = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, message);
    }

    #[test]
    fn service_sddl_restricts_administrators_and_users() {
        assert!(SERVICE_SECURITY_SDDL.contains("(A;;GA;;;SY)"));
        assert!(SERVICE_SECURITY_SDDL.contains("(A;;CCLCSWRPLORC;;;BA)"));
        assert!(SERVICE_SECURITY_SDDL.contains("(A;;CCLCSWLO;;;BU)"));
        assert!(!SERVICE_SECURITY_SDDL.contains("GA;;;BA"));
        assert!(!SERVICE_SECURITY_SDDL.contains("DC"));
        assert!(!SERVICE_SECURITY_SDDL.contains("WP"));
        assert!(!SERVICE_SECURITY_SDDL.contains("SD"));
        assert!(!SERVICE_SECURITY_SDDL.contains("WD"));
        assert!(!SERVICE_SECURITY_SDDL.contains("WO"));
    }

    #[test]
    fn process_sddl_keeps_system_full_control_and_read_only_admin_query() {
        assert!(PROCESS_SECURITY_SDDL.contains("(A;;GA;;;SY)"));
        assert!(PROCESS_SECURITY_SDDL.contains("(A;;0x00121400;;;BA)"));
        assert!(!PROCESS_SECURITY_SDDL.contains("GA;;;BA"));
    }
}
