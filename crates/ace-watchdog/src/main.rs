#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

#[cfg(any(target_os = "windows", target_os = "linux"))]
#[allow(dead_code)]
// this binary reuses a protocol module that also exposes engine-only constants
use ace_watchdog_protocol as watchdog_protocol;

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn main() {
    eprintln!("ace-watchdog is only supported on Windows and Linux");
}

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod linux_impl;

#[cfg(target_os = "windows")]
fn main() {
    if let Err(error) = windows_impl::run_dispatcher() {
        windows_impl::log_event(&format!("watchdog dispatcher failed: {error:#}"));
        std::process::exit(1);
    }
}

#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() {
    if let Err(error) = linux_impl::run().await {
        eprintln!("ace-watchdog failed: {error:#}");
        std::process::exit(1);
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use crate::watchdog_protocol::{
        ENGINE_SERVICE_NAME, ENGINE_STARTUP_GRACE, EngineInstanceId, EngineToWatchdog,
        HEARTBEAT_FAILURE_THRESHOLD, HEARTBEAT_INTERVAL, HEARTBEAT_TIMEOUT, PROCESS_SECURITY_SDDL,
        SERVICE_FAILURE_RESET_PERIOD, SERVICE_RESTART_DELAY, SERVICE_SECURITY_SDDL,
        STABLE_RESET_INTERVAL, WATCHDOG_PIPE_NAME, WATCHDOG_SERVICE_NAME, WatchdogNonce,
        WatchdogToEngine, clamp_maintenance_ttl, recovery_delay,
    };
    use eyre::{Context, Result, eyre};
    use interprocess::os::windows::security_descriptor::{
        AsSecurityDescriptor, SecurityDescriptor,
    };
    use remoc::rch::base::{Receiver, Sender};
    use std::ffi::OsString;
    use std::io::Write;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use tokio::time;
    use uuid::Uuid;
    use widestring::U16CString;
    use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SE_KERNEL_OBJECT, SE_SERVICE,
        SetNamedSecurityInfoW, SetSecurityInfo,
    };
    use windows::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    };
    use windows::Win32::System::Pipes::GetNamedPipeClientProcessId;
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, PROCESS_TERMINATE, TerminateProcess,
    };
    use windows::core::{BOOL, PCWSTR};
    use windows_service::{
        define_windows_service,
        service::{
            ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
            ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo,
            ServiceStartType, ServiceState, ServiceStatus, ServiceType,
        },
        service_control_handler::{self, ServiceControlHandlerResult, ServiceStatusHandle},
        service_dispatcher,
        service_manager::{ServiceManager, ServiceManagerAccess},
    };

    const MONITOR_INTERVAL: Duration = Duration::from_secs(2);
    const SCM_RECOVERY_GRACE: Duration = Duration::from_secs(3);
    const HARDENING_AUDIT_INTERVAL: Duration = Duration::from_secs(30);
    const PIPE_HELLO_TIMEOUT: Duration = Duration::from_secs(5);
    const MAX_WATCHDOG_LOG_BYTES: u64 = 2 * 1024 * 1024;

    define_windows_service!(ffi_watchdog_main, watchdog_service_main);

    #[allow(dead_code)]
    #[derive(Debug)]
    enum WatchdogState {
        Starting {
            process_id: Option<u32>,
        },
        Healthy {
            process_id: u32,
            instance_id: EngineInstanceId,
        },
        Unhealthy {
            process_id: u32,
            failures: u32,
        },
        Recovering {
            process_id: Option<u32>,
            attempt: u32,
        },
        Maintenance {
            until: Instant,
        },
        Backoff {
            until: Instant,
            failures: u32,
        },
    }

    #[derive(Clone, Debug, Default)]
    struct HeartbeatSnapshot {
        client_process_id: Option<u32>,
        engine_instance_id: Option<EngineInstanceId>,
        last_success: Option<Instant>,
        consecutive_failures: u32,
        maintenance_until: Option<Instant>,
    }

    #[derive(Clone, Copy, Debug)]
    struct EngineServiceStatus {
        state: ServiceState,
        process_id: Option<u32>,
    }

    struct MonitorContext {
        state: WatchdogState,
        observed_process_id: Option<u32>,
        process_observed_at: Instant,
        ever_healthy_for_process: bool,
        stopped_since: Option<Instant>,
        disconnected_failures: u32,
        recovery_failures: u32,
        next_recovery_at: Instant,
        stable_since: Option<Instant>,
        last_hardening_audit: Option<Instant>,
    }

    impl MonitorContext {
        fn new() -> Self {
            Self {
                state: WatchdogState::Starting { process_id: None },
                observed_process_id: None,
                process_observed_at: Instant::now(),
                ever_healthy_for_process: false,
                stopped_since: None,
                disconnected_failures: 0,
                recovery_failures: 0,
                next_recovery_at: Instant::now(),
                stable_since: None,
                last_hardening_audit: None,
            }
        }

        fn observe_process(&mut self, process_id: u32, now: Instant) {
            if self.observed_process_id != Some(process_id) {
                self.observed_process_id = Some(process_id);
                self.process_observed_at = now;
                self.ever_healthy_for_process = false;
                self.disconnected_failures = 0;
                self.stable_since = None;
            }
        }

        fn should_audit_hardening(&self, now: Instant) -> bool {
            self.last_hardening_audit
                .is_none_or(|last| now.saturating_duration_since(last) >= HARDENING_AUDIT_INTERVAL)
        }

        fn transition(&mut self, next: WatchdogState) {
            if std::mem::discriminant(&self.state) != std::mem::discriminant(&next) {
                log_event(&format!("watchdog state: {next:?}"));
            }
            self.state = next;
        }

        fn note_recovery_attempt(&mut self, now: Instant) {
            self.recovery_failures = self.recovery_failures.saturating_add(1);
            self.next_recovery_at = now + recovery_delay(self.recovery_failures);
            self.stable_since = None;
        }

        fn note_stable(&mut self, now: Instant) {
            let stable_since = self.stable_since.get_or_insert(now);
            if now.saturating_duration_since(*stable_since) >= STABLE_RESET_INTERVAL {
                self.recovery_failures = 0;
                self.next_recovery_at = now;
            }
        }
    }

    pub fn run_dispatcher() -> Result<()> {
        service_dispatcher::start(WATCHDOG_SERVICE_NAME, ffi_watchdog_main)
            .wrap_err("StartServiceCtrlDispatcherW failed")?;
        Ok(())
    }

    fn watchdog_service_main(_arguments: Vec<OsString>) {
        if let Err(error) = harden_current_process_dacl() {
            log_event(&format!(
                "failed to harden watchdog process DACL: {error:#}"
            ));
        }

        #[cfg(feature = "experimental-ace-guard")]
        if let Err(error) =
            ace_engine::ace_guard::register_self(ace_engine::ace_guard::AceGuardRole::Watchdog)
        {
            log_event(&format!(
                "Ace Guard watchdog registration unavailable: {error}"
            ));
        } else {
            log_event("registered AceEngineWatchdog with Ace Guard");
        }

        let stop_requested = Arc::new(AtomicBool::new(false));
        let handler_stop = Arc::clone(&stop_requested);
        let shared_health = Arc::new(Mutex::new(HeartbeatSnapshot::default()));
        let handler_health = Arc::clone(&shared_health);
        let status_cell = Arc::new(OnceLock::<ServiceStatusHandle>::new());
        let handler_status = Arc::clone(&status_cell);
        let status_handle =
            match service_control_handler::register(WATCHDOG_SERVICE_NAME, move |control_event| {
                match control_event {
                    ServiceControl::Stop => {
                        let maintenance_is_active = lock_health(&handler_health)
                            .maintenance_until
                            .is_some_and(|until| Instant::now() < until);
                        if maintenance_is_active {
                            // SCM must see STOP_PENDING before the worker exits.
                            // Do not perform blocking log I/O in its control callback.
                            if let Some(handle) = handler_status.get() {
                                if handle
                                    .set_service_status(ServiceStatus {
                                        service_type: ServiceType::OWN_PROCESS,
                                        current_state: ServiceState::StopPending,
                                        controls_accepted: ServiceControlAccept::empty(),
                                        exit_code: ServiceExitCode::NO_ERROR,
                                        checkpoint: 1,
                                        wait_hint: Duration::from_secs(15),
                                        process_id: None,
                                    })
                                    .is_err()
                                {
                                    return ServiceControlHandlerResult::Other(1061);
                                }
                            } else {
                                return ServiceControlHandlerResult::Other(1061);
                            }
                            handler_stop.store(true, Ordering::Release);
                            ServiceControlHandlerResult::NoError
                        } else {
                            ServiceControlHandlerResult::Other(5)
                        }
                    }
                    ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                    _ => ServiceControlHandlerResult::NotImplemented,
                }
            }) {
                Ok(handle) => handle,
                Err(error) => {
                    log_event(&format!(
                        "failed to register watchdog control handler: {error}"
                    ));
                    return;
                }
            };

        let _ = status_cell.set(status_handle);
        if let Err(error) = set_running_controls(&status_cell, false) {
            log_event(&format!(
                "failed to report watchdog SERVICE_RUNNING: {error:#}"
            ));
            return;
        }

        log_event("watchdog started");
        let runtime = match tokio::runtime::Runtime::new() {
            Ok(runtime) => runtime,
            Err(error) => {
                log_event(&format!("failed to create watchdog runtime: {error}"));
                let _ = status_handle.set_service_status(stopped_status(1));
                return;
            }
        };

        let outcome = runtime.block_on(run_watchdog(
            Arc::clone(&stop_requested),
            shared_health,
            Arc::clone(&status_cell),
        ));
        match outcome {
            Ok(()) => {
                log_event("watchdog stopped");
                let _ = status_handle.set_service_status(stopped_status(0));
            }
            Err(error) => {
                log_event(&format!("watchdog service failed: {error:#}"));
                let _ = status_handle.set_service_status(stopped_status(1));
            }
        }
    }

    fn set_running_controls(
        status_cell: &OnceLock<ServiceStatusHandle>,
        accept_stop: bool,
    ) -> Result<()> {
        let Some(handle) = status_cell.get() else {
            return Ok(());
        };
        let controls_accepted = if accept_stop {
            ServiceControlAccept::STOP
        } else {
            ServiceControlAccept::empty()
        };
        handle
            .set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state: ServiceState::Running,
                controls_accepted,
                exit_code: ServiceExitCode::NO_ERROR,
                checkpoint: 0,
                wait_hint: Duration::ZERO,
                process_id: None,
            })
            .wrap_err("failed to update watchdog service controls")
    }

    fn stopped_status(error_code: u32) -> ServiceStatus {
        ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Stopped,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code: if error_code == 0 {
                ServiceExitCode::NO_ERROR
            } else {
                ServiceExitCode::ServiceSpecific(error_code)
            },
            checkpoint: 0,
            wait_hint: Duration::ZERO,
            process_id: None,
        }
    }

    async fn run_watchdog(
        stop_requested: Arc<AtomicBool>,
        shared_health: Arc<Mutex<HeartbeatSnapshot>>,
        status_cell: Arc<OnceLock<ServiceStatusHandle>>,
    ) -> Result<()> {
        tokio::try_join!(
            monitor_engine(
                Arc::clone(&shared_health),
                Arc::clone(&stop_requested),
                Arc::clone(&status_cell),
            ),
            run_pipe_server(shared_health, stop_requested, status_cell),
        )?;
        Ok(())
    }

    async fn monitor_engine(
        shared_health: Arc<Mutex<HeartbeatSnapshot>>,
        stop_requested: Arc<AtomicBool>,
        status_cell: Arc<OnceLock<ServiceStatusHandle>>,
    ) -> Result<()> {
        let mut context = MonitorContext::new();
        let mut interval = time::interval(MONITOR_INTERVAL);
        interval.set_missed_tick_behavior(time::MissedTickBehavior::Delay);

        loop {
            interval.tick().await;
            if stop_requested.load(Ordering::Acquire) {
                return Ok(());
            }

            let now = Instant::now();
            if expire_maintenance_if_needed(&shared_health, now)
                && let Err(error) = set_running_controls(&status_cell, false)
            {
                log_event(&format!(
                    "failed to revoke STOP control after maintenance expiry: {error:#}"
                ));
            }
            let snapshot = snapshot_health(&shared_health);
            if let Some(until) = snapshot.maintenance_until.filter(|until| *until > now) {
                context.transition(WatchdogState::Maintenance { until });
                continue;
            }

            if context.should_audit_hardening(now) {
                context.last_hardening_audit = Some(now);
                if let Err(error) = repair_engine_service_hardening_async().await {
                    log_event(&format!(
                        "periodic AceEngine SCM hardening check failed: {error:#}"
                    ));
                }
            }

            let service_status = match query_engine_service_async().await {
                Ok(status) => status,
                Err(error) => {
                    context.recovery_failures = context.recovery_failures.saturating_add(1);
                    context.next_recovery_at = now + recovery_delay(context.recovery_failures);
                    log_event(&format!("failed to query AceEngine service: {error:#}"));
                    context.transition(WatchdogState::Backoff {
                        until: context.next_recovery_at,
                        failures: context.recovery_failures,
                    });
                    continue;
                }
            };

            let Some(service_status) = service_status else {
                log_event("AceEngine service registration is missing");
                context.transition(WatchdogState::Backoff {
                    until: now + Duration::from_secs(60),
                    failures: context.recovery_failures,
                });
                continue;
            };

            match service_status.state {
                ServiceState::Stopped => {
                    handle_stopped_engine(&mut context, now).await?;
                }
                ServiceState::StartPending
                | ServiceState::StopPending
                | ServiceState::ContinuePending
                | ServiceState::PausePending => {
                    context.transition(WatchdogState::Starting {
                        process_id: service_status.process_id,
                    });
                }
                ServiceState::Running => {
                    let Some(process_id) = service_status.process_id else {
                        context.transition(WatchdogState::Starting { process_id: None });
                        continue;
                    };
                    handle_running_engine(&mut context, &snapshot, process_id, now).await?;
                }
                ServiceState::Paused => {
                    handle_paused_engine(&mut context, service_status.process_id, now).await?;
                }
            }
        }
    }

    async fn handle_stopped_engine(context: &mut MonitorContext, now: Instant) -> Result<()> {
        context.observed_process_id = None;
        context.ever_healthy_for_process = false;
        context.stable_since = None;
        if context.stopped_since.is_none() {
            context.stopped_since = Some(now);
            context.next_recovery_at = now + SCM_RECOVERY_GRACE;
            log_event("engine unexpectedly stopped; allowing SCM recovery grace period");
        }

        if now < context.next_recovery_at {
            context.transition(WatchdogState::Backoff {
                until: context.next_recovery_at,
                failures: context.recovery_failures,
            });
            return Ok(());
        }

        // Ensure a tampered Disabled start-type or stripped FailureActions
        // cannot block SCM from restarting AceEngine.
        if let Err(error) = repair_engine_service_hardening_async().await {
            log_event(&format!(
                "AceEngine SCM hardening repair before restart failed: {error:#}"
            ));
        }

        log_event("engine restart requested through SCM");
        context.transition(WatchdogState::Recovering {
            process_id: None,
            attempt: context.recovery_failures.saturating_add(1),
        });
        match start_engine_service_async().await {
            Ok(()) => {
                log_event("engine restart request accepted by SCM");
                context.note_recovery_attempt(now);
            }
            Err(error) => {
                log_event(&format!("engine restart request failed: {error:#}"));
                context.note_recovery_attempt(now);
            }
        }
        Ok(())
    }

    async fn handle_paused_engine(
        context: &mut MonitorContext,
        process_id: Option<u32>,
        now: Instant,
    ) -> Result<()> {
        context.transition(WatchdogState::Unhealthy {
            process_id: process_id.unwrap_or_default(),
            failures: HEARTBEAT_FAILURE_THRESHOLD,
        });
        if now < context.next_recovery_at {
            return Ok(());
        }
        log_event("AceEngine unexpectedly paused; attempting SCM resume");
        if let Err(error) = resume_engine_service_async().await {
            log_event(&format!(
                "AceEngine resume failed ({error:#}); attempting verified process recovery"
            ));
            if let Some(pid) = process_id {
                let _ = terminate_verified_engine_process_async(pid).await;
            }
        }
        context.note_recovery_attempt(now);
        Ok(())
    }

    async fn handle_running_engine(
        context: &mut MonitorContext,
        snapshot: &HeartbeatSnapshot,
        process_id: u32,
        now: Instant,
    ) -> Result<()> {
        context.stopped_since = None;
        context.observe_process(process_id, now);

        let heartbeat_is_fresh = snapshot.client_process_id == Some(process_id)
            && snapshot.engine_instance_id.is_some()
            && snapshot.consecutive_failures < HEARTBEAT_FAILURE_THRESHOLD
            && snapshot.last_success.is_some_and(|last_success| {
                now.saturating_duration_since(last_success)
                    <= HEARTBEAT_INTERVAL + HEARTBEAT_TIMEOUT + Duration::from_secs(1)
            });

        if heartbeat_is_fresh {
            let Some(instance_id) = snapshot.engine_instance_id else {
                return Ok(());
            };
            // Once the engine proves healthy with a valid challenge/response,
            // exit startup grace immediately so a subsequent freeze or suspend
            // does not get a free 60-second window.
            context.ever_healthy_for_process = true;
            context.disconnected_failures = 0;
            context.note_stable(now);
            context.transition(WatchdogState::Healthy {
                process_id,
                instance_id,
            });
            return Ok(());
        }

        if !context.ever_healthy_for_process
            && now.saturating_duration_since(context.process_observed_at) < ENGINE_STARTUP_GRACE
        {
            context.transition(WatchdogState::Starting {
                process_id: Some(process_id),
            });
            return Ok(());
        }

        let failures = if snapshot.client_process_id == Some(process_id) {
            snapshot.consecutive_failures
        } else {
            context.disconnected_failures = context.disconnected_failures.saturating_add(1);
            context.disconnected_failures
        };
        context.transition(WatchdogState::Unhealthy {
            process_id,
            failures,
        });

        if failures < HEARTBEAT_FAILURE_THRESHOLD {
            return Ok(());
        }
        if now < context.next_recovery_at {
            context.transition(WatchdogState::Backoff {
                until: context.next_recovery_at,
                failures: context.recovery_failures,
            });
            return Ok(());
        }

        if let Err(error) = repair_engine_service_hardening_async().await {
            log_event(&format!(
                "AceEngine SCM hardening repair before hang termination failed: {error:#}"
            ));
        }

        log_event(&format!(
            "engine declared hung after {failures} heartbeat failures; verifying SCM PID {process_id}"
        ));
        if let Err(error) = terminate_verified_engine_process_async(process_id).await {
            // The process may have exited or SCM may have restarted it since
            // our status query. Keep the watchdog service alive and retry after
            // backoff rather than crashing on an access-denied race.
            log_event(&format!(
                "verified engine termination was not completed for PID {process_id}: {error:#}; retrying after backoff"
            ));
            context.note_recovery_attempt(now);
            context.transition(WatchdogState::Backoff {
                until: context.next_recovery_at,
                failures: context.recovery_failures,
            });
            return Ok(());
        }
        log_event(&format!(
            "verified engine PID {process_id} terminated; SCM recovery will run"
        ));
        context.note_recovery_attempt(now);
        context.next_recovery_at =
            now + SCM_RECOVERY_GRACE.max(recovery_delay(context.recovery_failures));
        context.transition(WatchdogState::Recovering {
            process_id: Some(process_id),
            attempt: context.recovery_failures,
        });
        Ok(())
    }

    async fn run_pipe_server(
        shared_health: Arc<Mutex<HeartbeatSnapshot>>,
        stop_requested: Arc<AtomicBool>,
        status_cell: Arc<OnceLock<ServiceStatusHandle>>,
    ) -> Result<()> {
        // Only LocalSystem can connect. A PID comparison against SCM is also
        // mandatory; pipe access and remoc are not proof of engine identity.
        let sddl = U16CString::from_str("D:P(A;;GA;;;SY)")
            .wrap_err("invalid watchdog pipe security descriptor text")?;
        let descriptor = SecurityDescriptor::deserialize(&sddl)
            .wrap_err("failed to build watchdog pipe security descriptor")?;
        // Keep the SYSTEM-only DACL and remote-client rejection. Tokio's
        // native byte stream avoids blocking FlushFileBuffers on a dead peer.
        let create_server = |first: bool| -> std::io::Result<NamedPipeServer> {
            let mut attributes = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor.as_sd().cast_mut(),
                bInheritHandle: false.into(),
            };
            // SAFETY: the descriptor and attributes remain valid for this
            // synchronous CreateNamedPipeW call; the handle is not inherited.
            unsafe {
                ServerOptions::new()
                    .first_pipe_instance(first)
                    .reject_remote_clients(true)
                    .create_with_security_attributes_raw(
                        WATCHDOG_PIPE_NAME,
                        (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
                    )
            }
        };
        let mut listener =
            create_server(true).wrap_err("failed to create restricted watchdog named pipe")?;

        loop {
            if stop_requested.load(Ordering::Acquire) {
                return Ok(());
            }
            let connected = tokio::select! {
                connected = listener.connect() => connected,
                _ = wait_for_stop(Arc::clone(&stop_requested)) => return Ok(()),
            };
            if let Err(error) = connected {
                // A client can disappear before ConnectNamedPipe completes.
                // Retain the restricted pipe name while replacing its instance.
                log_event(&format!("watchdog pipe connect failed: {error}"));
                let replacement = create_server(false).wrap_err("recreating watchdog pipe")?;
                listener = replacement;
                time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            let server = listener;
            listener = create_server(false).wrap_err("failed creating next watchdog pipe")?;
            let mut client_process_id = 0;
            // SAFETY: server owns a live named-pipe handle and PID output is valid.
            if let Err(error) = unsafe {
                GetNamedPipeClientProcessId(HANDLE(server.as_raw_handle()), &mut client_process_id)
            } {
                log_event(&format!("rejecting disconnected watchdog client: {error}"));
                continue;
            }
            if current_engine_process_id_async().await.ok().flatten() != Some(client_process_id) {
                log_event(&format!(
                    "rejected watchdog pipe client PID {client_process_id}: not current SCM-owned AceEngine PID"
                ));
                continue;
            }
            if let Err(error) = serve_engine_connection(
                server,
                client_process_id,
                &shared_health,
                Arc::clone(&stop_requested),
                Arc::clone(&status_cell),
            )
            .await
            {
                log_event(&format!("engine heartbeat connection ended: {error:#}"));
            }
            clear_connection(&shared_health, client_process_id);
        }
    }

    async fn serve_engine_connection(
        server: NamedPipeServer,
        client_process_id: u32,
        shared_health: &Arc<Mutex<HeartbeatSnapshot>>,
        stop_requested: Arc<AtomicBool>,
        status_cell: Arc<OnceLock<ServiceStatusHandle>>,
    ) -> Result<()> {
        let (read_half, write_half) = tokio::io::split(server);
        let (connection, mut writer, mut reader): (
            _,
            Sender<WatchdogToEngine>,
            Receiver<EngineToWatchdog>,
        ) = tokio::select! {
            handshake = time::timeout(
                PIPE_HELLO_TIMEOUT,
                remoc::Connect::io(remoc::Cfg::default(), read_half, write_half),
            ) => handshake
                .wrap_err("watchdog remoc handshake timed out")?
                .wrap_err("failed to establish watchdog remoc session")?,
            _ = wait_for_stop(Arc::clone(&stop_requested)) => return Ok(()),
        };
        let connection_task = tokio::spawn(connection);

        let outcome = async {
            let hello = time::timeout(PIPE_HELLO_TIMEOUT, reader.recv())
                .await
                .wrap_err("timed out waiting for engine watchdog hello")?
                .wrap_err("failed reading engine watchdog hello")?
                .ok_or_else(|| eyre!("engine closed watchdog pipe before hello"))?;
            let engine_instance_id = match hello {
                EngineToWatchdog::Hello { engine_instance_id } => engine_instance_id,
                _ => return Err(eyre!("first watchdog pipe message was not hello")),
            };
            if current_engine_process_id_async().await? != Some(client_process_id) {
                return Err(eyre!("AceEngine SCM PID changed during watchdog handshake"));
            }
            set_connected_engine(shared_health, client_process_id, &engine_instance_id);
            log_event(&format!(
                "engine heartbeat connected: SCM PID {client_process_id}, instance {engine_instance_id}"
            ));

            let mut sequence = 0_u64;
            let mut pending_ping: Option<(u64, WatchdogNonce, Instant)> = None;
            let mut interval = time::interval(HEARTBEAT_INTERVAL);
            interval.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
            interval.tick().await;

            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        if let Some((_, _, sent_at)) = &pending_ping {
                            if sent_at.elapsed() < HEARTBEAT_TIMEOUT {
                                // A delayed but valid pong must still match
                                // its challenge. Do not overwrite the pending
                                // nonce on each interval tick.
                                continue;
                            }
                            note_heartbeat_failure(shared_health);
                            pending_ping.take();
                        }
                        sequence = sequence.wrapping_add(1);
                        let nonce = WatchdogNonce::from(Uuid::new_v4());
                        writer.send(WatchdogToEngine::Ping {
                            sequence, nonce
                        }).await.wrap_err("failed to send watchdog ping")?;
                        pending_ping = Some((sequence, nonce, Instant::now()));
                    }
                    received = reader.recv() => {
                        let message = received
                            .wrap_err("failed receiving engine heartbeat")?
                            .ok_or_else(|| eyre!("engine closed heartbeat pipe"))?;
                        handle_engine_message(
                            message, client_process_id, &engine_instance_id,
                            &mut pending_ping, shared_health, &mut writer, &status_cell,
                        ).await?;
                    }
                    _ = wait_for_stop(Arc::clone(&stop_requested)) => return Ok(()),
                }
            }
        }.await;
        connection_task.abort();
        outcome
    }

    async fn handle_engine_message(
        message: EngineToWatchdog,
        client_process_id: u32,
        expected_instance_id: &EngineInstanceId,
        pending_ping: &mut Option<(u64, WatchdogNonce, Instant)>,
        shared_health: &Arc<Mutex<HeartbeatSnapshot>>,
        writer: &mut Sender<WatchdogToEngine>,
        status_cell: &OnceLock<ServiceStatusHandle>,
    ) -> Result<()> {
        match message {
            EngineToWatchdog::Hello { engine_instance_id } => {
                if engine_instance_id != *expected_instance_id {
                    return Err(eyre!(
                        "engine instance identity changed on an existing pipe"
                    ));
                }
            }
            EngineToWatchdog::Pong {
                sequence,
                nonce,
                engine_instance_id,
            } => {
                let matches_challenge =
                    pending_ping
                        .as_ref()
                        .is_some_and(|(expected_sequence, expected_nonce, _)| {
                            *expected_sequence == sequence && *expected_nonce == nonce
                        });
                if engine_instance_id != *expected_instance_id || !matches_challenge {
                    log_event("ignored heartbeat pong with mismatched instance/challenge");
                    return Ok(());
                }
                pending_ping.take();
                note_heartbeat_success(shared_health, client_process_id, expected_instance_id);
            }
            EngineToWatchdog::BeginMaintenance {
                engine_instance_id,
                ttl_ms,
                reason,
            } => {
                if engine_instance_id != *expected_instance_id
                    || current_engine_process_id_async().await? != Some(client_process_id)
                {
                    writer
                        .send(WatchdogToEngine::MaintenanceRejected {
                            reason: "engine identity no longer matches SCM service instance"
                                .to_string(),
                        })
                        .await
                        .wrap_err("failed to reject watchdog maintenance")?;
                    return Ok(());
                }
                let requested = Duration::from_millis(ttl_ms);
                let ttl = clamp_maintenance_ttl(requested);
                let until = Instant::now() + ttl;
                {
                    let mut health = lock_health(shared_health);
                    health.maintenance_until = Some(until);
                }
                if let Err(error) = set_running_controls(status_cell, true) {
                    log_event(&format!(
                        "failed to enable STOP control during maintenance: {error:#}"
                    ));
                }
                log_event(&format!(
                    "maintenance window opened for {} seconds ({reason:?})",
                    ttl.as_secs()
                ));
                writer
                    .send(WatchdogToEngine::MaintenanceAccepted {
                        ttl_ms: u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX),
                    })
                    .await
                    .wrap_err("failed to acknowledge watchdog maintenance")?;
            }
        }
        Ok(())
    }

    async fn query_engine_service_async() -> Result<Option<EngineServiceStatus>> {
        tokio::task::spawn_blocking(query_engine_service)
            .await
            .wrap_err("SCM query task panicked")?
    }

    async fn current_engine_process_id_async() -> Result<Option<u32>> {
        tokio::task::spawn_blocking(current_engine_process_id)
            .await
            .wrap_err("SCM PID query task panicked")?
    }

    async fn start_engine_service_async() -> Result<()> {
        tokio::task::spawn_blocking(start_engine_service)
            .await
            .wrap_err("SCM start task panicked")?
    }

    async fn resume_engine_service_async() -> Result<()> {
        tokio::task::spawn_blocking(resume_engine_service)
            .await
            .wrap_err("SCM resume task panicked")?
    }

    async fn repair_engine_service_hardening_async() -> Result<()> {
        tokio::task::spawn_blocking(repair_engine_service_hardening)
            .await
            .wrap_err("SCM hardening task panicked")?
    }

    async fn terminate_verified_engine_process_async(expected_process_id: u32) -> Result<()> {
        tokio::task::spawn_blocking(move || terminate_verified_engine_process(expected_process_id))
            .await
            .wrap_err("verified engine termination task panicked")?
    }

    fn harden_current_process_dacl() -> Result<()> {
        let sddl_wide: Vec<u16> = PROCESS_SECURITY_SDDL
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `sddl_wide` is NUL-terminated; `descriptor` is freed with LocalFree below.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl_wide.as_ptr()),
                1,
                &mut descriptor,
                None,
            )?;
        }
        let result = (|| -> Result<()> {
            let mut present = BOOL(0);
            let mut defaulted = BOOL(0);
            let mut dacl: *mut ACL = std::ptr::null_mut();
            // SAFETY: `descriptor` was allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
            unsafe {
                GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted)?;
            }
            if !present.as_bool() || dacl.is_null() {
                eyre::bail!("refusing absent or null process DACL");
            }
            // SAFETY: `GetCurrentProcess()` returns a valid pseudo-handle and `dacl` lives until LocalFree.
            let status = unsafe {
                SetSecurityInfo(
                    GetCurrentProcess(),
                    SE_KERNEL_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    Some(dacl.cast_const()),
                    None,
                )
            };
            if status != ERROR_SUCCESS {
                return Err(std::io::Error::from_raw_os_error(status.0 as i32).into());
            }
            Ok(())
        })();
        unsafe {
            let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        }
        result
    }

    fn apply_service_dacl(service_name: &str) -> Result<()> {
        let name_wide: Vec<u16> = service_name.encode_utf16().chain(Some(0)).collect();
        let sddl_wide: Vec<u16> = SERVICE_SECURITY_SDDL
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `sddl_wide` is NUL-terminated; `descriptor` is freed with LocalFree below.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl_wide.as_ptr()),
                1,
                &mut descriptor,
                None,
            )?;
        }
        let result = (|| -> Result<()> {
            let mut present = BOOL(0);
            let mut defaulted = BOOL(0);
            let mut dacl: *mut ACL = std::ptr::null_mut();
            // SAFETY: `descriptor` was allocated above.
            unsafe {
                GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted)?;
            }
            if !present.as_bool() || dacl.is_null() {
                eyre::bail!("refusing absent or null service DACL");
            }
            // SAFETY: `name_wide` is NUL-terminated and `dacl` remains valid until LocalFree.
            let status = unsafe {
                SetNamedSecurityInfoW(
                    PCWSTR(name_wide.as_ptr()),
                    SE_SERVICE,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    Some(dacl.cast_const()),
                    None,
                )
            };
            if status != ERROR_SUCCESS {
                return Err(std::io::Error::from_raw_os_error(status.0 as i32).into());
            }
            Ok(())
        })();
        unsafe {
            let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        }
        result
    }

    fn repair_engine_service_hardening() -> Result<()> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .wrap_err("failed to connect to SCM")?;
        let service = match manager.open_service(
            ENGINE_SERVICE_NAME,
            ServiceAccess::QUERY_CONFIG
                | ServiceAccess::CHANGE_CONFIG
                | ServiceAccess::START
                | ServiceAccess::QUERY_STATUS,
        ) {
            Ok(service) => service,
            Err(windows_service::Error::Winapi(error)) if error.raw_os_error() == Some(1060) => {
                return Ok(());
            }
            Err(error) => {
                return Err(error).wrap_err("failed to open AceEngine for hardening repair");
            }
        };

        let config = service
            .query_config()
            .wrap_err("failed to query AceEngine service config")?;
        if config.start_type != ServiceStartType::AutoStart {
            let info = ServiceInfo {
                name: OsString::from(ENGINE_SERVICE_NAME),
                display_name: config.display_name,
                service_type: config.service_type,
                start_type: ServiceStartType::AutoStart,
                error_control: config.error_control,
                executable_path: config.executable_path,
                launch_arguments: Vec::new(),
                dependencies: config.dependencies,
                account_name: config.account_name,
                account_password: None,
            };
            service
                .change_config(&info)
                .wrap_err("failed to restore AceEngine StartType to AutoStart")?;
            log_event("repaired AceEngine StartType back to AutoStart");
        }

        let restart_action = ServiceAction {
            action_type: ServiceActionType::Restart,
            delay: SERVICE_RESTART_DELAY,
        };
        service
            .update_failure_actions(ServiceFailureActions {
                reset_period: ServiceFailureResetPeriod::After(SERVICE_FAILURE_RESET_PERIOD),
                reboot_msg: None,
                command: None,
                actions: Some(vec![
                    restart_action.clone(),
                    restart_action.clone(),
                    restart_action,
                ]),
            })
            .wrap_err("failed to restore AceEngine SCM failure actions")?;
        service
            .set_failure_actions_on_non_crash_failures(true)
            .wrap_err("failed to restore AceEngine non-crash failure flag")?;

        apply_service_dacl(ENGINE_SERVICE_NAME).wrap_err("failed to restore AceEngine DACL")?;
        Ok(())
    }

    fn resume_engine_service() -> Result<()> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .wrap_err("failed to connect to SCM")?;
        let service = manager
            .open_service(
                ENGINE_SERVICE_NAME,
                ServiceAccess::PAUSE_CONTINUE | ServiceAccess::QUERY_STATUS,
            )
            .wrap_err("failed to open AceEngine for resume")?;
        service
            .resume()
            .wrap_err("failed to resume paused AceEngine service")?;
        Ok(())
    }

    fn query_engine_service() -> Result<Option<EngineServiceStatus>> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .wrap_err("failed to connect to SCM")?;
        let service = match manager.open_service(
            ENGINE_SERVICE_NAME,
            ServiceAccess::QUERY_STATUS | ServiceAccess::START,
        ) {
            Ok(service) => service,
            Err(windows_service::Error::Winapi(error)) if error.raw_os_error() == Some(1060) => {
                return Ok(None);
            }
            Err(error) => return Err(error).wrap_err("failed to open AceEngine service"),
        };
        let status = service
            .query_status()
            .wrap_err("failed to query AceEngine service status")?;
        Ok(Some(EngineServiceStatus {
            state: status.current_state,
            process_id: status.process_id,
        }))
    }

    fn current_engine_process_id() -> Result<Option<u32>> {
        Ok(query_engine_service()?.and_then(|status| {
            matches!(
                status.state,
                ServiceState::Running | ServiceState::StartPending
            )
            .then_some(status.process_id)
            .flatten()
        }))
    }

    fn start_engine_service() -> Result<()> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .wrap_err("failed to connect to SCM")?;
        let service = manager
            .open_service(
                ENGINE_SERVICE_NAME,
                ServiceAccess::START | ServiceAccess::QUERY_STATUS,
            )
            .wrap_err("failed to open AceEngine for start")?;
        match service.start(&[] as &[&std::ffi::OsStr]) {
            Ok(()) => Ok(()),
            Err(error) => {
                let status = service
                    .query_status()
                    .wrap_err("engine start failed and status re-check failed")?;
                if matches!(
                    status.current_state,
                    ServiceState::Running | ServiceState::StartPending
                ) {
                    Ok(())
                } else {
                    Err(error).wrap_err("StartService(AceEngine) failed")
                }
            }
        }
    }

    fn terminate_verified_engine_process(expected_process_id: u32) -> Result<()> {
        let status = query_engine_service()?
            .ok_or_else(|| eyre!("AceEngine service disappeared before termination"))?;
        if status.state != ServiceState::Running || status.process_id != Some(expected_process_id) {
            return Err(eyre!(
                "AceEngine SCM PID changed before termination; refusing to target PID {expected_process_id}"
            ));
        }

        let process = unsafe {
            // SAFETY: OpenProcess validates the PID and returns an owned kernel
            // handle; only PROCESS_TERMINATE is requested.
            OpenProcess(PROCESS_TERMINATE, false, expected_process_id)
        }
        .wrap_err("failed to open verified AceEngine process for termination")?;
        let terminate_result = unsafe {
            // SAFETY: `process` is the live handle returned by OpenProcess above.
            TerminateProcess(process, 1)
        };
        let close_result = unsafe {
            // SAFETY: `process` is no longer used after this point.
            CloseHandle(process)
        };
        terminate_result.wrap_err("TerminateProcess(AceEngine) failed")?;
        close_result.wrap_err("CloseHandle(AceEngine) failed")?;
        Ok(())
    }

    fn snapshot_health(shared_health: &Arc<Mutex<HeartbeatSnapshot>>) -> HeartbeatSnapshot {
        lock_health(shared_health).clone()
    }

    fn set_connected_engine(
        shared_health: &Arc<Mutex<HeartbeatSnapshot>>,
        process_id: u32,
        instance_id: &EngineInstanceId,
    ) {
        let mut health = lock_health(shared_health);
        health.client_process_id = Some(process_id);
        health.engine_instance_id = Some(*instance_id);
        health.last_success = None;
        health.consecutive_failures = 0;
    }

    fn clear_connection(shared_health: &Arc<Mutex<HeartbeatSnapshot>>, process_id: u32) {
        let mut health = lock_health(shared_health);
        if health.client_process_id == Some(process_id) {
            health.client_process_id = None;
            health.engine_instance_id = None;
            health.last_success = None;
            health.consecutive_failures = 0;
        }
    }

    fn note_heartbeat_failure(shared_health: &Arc<Mutex<HeartbeatSnapshot>>) {
        let mut health = lock_health(shared_health);
        health.consecutive_failures = health.consecutive_failures.saturating_add(1);
        if health.consecutive_failures == 1 {
            log_event("engine heartbeat failure detected; waiting for threshold");
        }
    }

    fn note_heartbeat_success(
        shared_health: &Arc<Mutex<HeartbeatSnapshot>>,
        process_id: u32,
        instance_id: &EngineInstanceId,
    ) {
        let mut health = lock_health(shared_health);
        if health.consecutive_failures > 0 {
            log_event("engine heartbeat recovered");
        }
        health.client_process_id = Some(process_id);
        health.engine_instance_id = Some(*instance_id);
        health.last_success = Some(Instant::now());
        health.consecutive_failures = 0;
    }

    fn expire_maintenance_if_needed(
        shared_health: &Arc<Mutex<HeartbeatSnapshot>>,
        now: Instant,
    ) -> bool {
        let mut health = lock_health(shared_health);
        if health.maintenance_until.is_some_and(|until| now >= until) {
            health.maintenance_until = None;
            log_event("maintenance window expired; recovery resumed");
            return true;
        }
        false
    }

    fn lock_health(
        shared_health: &Arc<Mutex<HeartbeatSnapshot>>,
    ) -> MutexGuard<'_, HeartbeatSnapshot> {
        match shared_health.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    async fn wait_for_stop(stop_requested: Arc<AtomicBool>) {
        while !stop_requested.load(Ordering::Acquire) {
            time::sleep(Duration::from_millis(250)).await;
        }
    }

    fn rotate_log_if_oversized(path: &Path, max_bytes: u64) {
        if let Ok(metadata) = std::fs::metadata(path)
            && metadata.len() >= max_bytes
        {
            let rotated = path.with_extension("log.1");
            let _ = std::fs::remove_file(&rotated);
            let _ = std::fs::rename(path, &rotated);
        }
    }

    pub fn log_event(message: &str) {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or_default();
        let line = format!("[{timestamp}] {message}\n");
        let path = watchdog_log_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        rotate_log_if_oversized(&path, MAX_WATCHDOG_LOG_BYTES);
        let write_result = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut file| file.write_all(line.as_bytes()));
        if write_result.is_err() {
            eprint!("{line}");
        }
    }

    fn watchdog_log_path() -> PathBuf {
        let base = std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join("LineaSoftware")
            .join("AceBlocker")
            .join("logs")
            .join("ace-watchdog.log")
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn monitor_context_exits_startup_grace_and_resets_backoff_after_stable_interval() {
            let start = Instant::now();
            let mut context = MonitorContext::new();
            context.observe_process(4242, start);
            assert!(!context.ever_healthy_for_process);

            context.note_recovery_attempt(start);
            context.note_recovery_attempt(start);
            assert_eq!(context.recovery_failures, 2);

            context.ever_healthy_for_process = true;
            context.note_stable(start);
            assert_eq!(context.recovery_failures, 2);

            let after_stable = start + STABLE_RESET_INTERVAL;
            context.note_stable(after_stable);
            assert_eq!(context.recovery_failures, 0);
            assert_eq!(context.next_recovery_at, after_stable);
        }

        #[test]
        fn log_rotation_moves_oversized_log_file() {
            let temp =
                std::env::temp_dir().join(format!("ace-watchdog-log-rotate-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&temp).unwrap();
            let log_path = temp.join("ace-watchdog.log");
            std::fs::write(&log_path, vec![b'x'; 256]).unwrap();

            rotate_log_if_oversized(&log_path, 128);

            assert!(!log_path.exists());
            assert!(temp.join("ace-watchdog.log.1").exists());
            let _ = std::fs::remove_dir_all(&temp);
        }
    }
}
