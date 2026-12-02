//! Linux descriptor headroom for the system-wide relay, IPC and firewall.
use std::io;

const TARGET_SOFT_LIMIT: libc::rlim_t = 16_384;

fn desired_soft_limit(soft: libc::rlim_t, hard: libc::rlim_t) -> libc::rlim_t {
    soft.max(TARGET_SOFT_LIMIT.min(hard))
}

/// Raise only the inherited soft limit, never the administrator's hard limit.
/// Also covers debug console launches which do not inherit our systemd unit.
pub(crate) fn prepare_descriptor_limit() {
    let mut limits = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: limits is a valid writable rlimit for the current process.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) } != 0 {
        tracing::warn!(error = %io::Error::last_os_error(), "could not read descriptor limit");
        return;
    }
    let target = desired_soft_limit(limits.rlim_cur, limits.rlim_max);
    if target > limits.rlim_cur {
        let requested = libc::rlimit {
            rlim_cur: target,
            rlim_max: limits.rlim_max,
        };
        // SAFETY: requested preserves the hard limit and is valid for setrlimit.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &requested) } == 0 {
            limits.rlim_cur = target;
        } else {
            tracing::warn!(error = %io::Error::last_os_error(), "could not raise descriptor soft limit");
        }
    }
    tracing::info!(
        soft = limits.rlim_cur,
        hard = limits.rlim_max,
        "engine descriptor limits"
    );
}

/// Keep periodic aggregate evidence for investigating sustained FD growth.
/// No path, endpoint or individual descriptor is logged.
pub(crate) async fn log_descriptor_usage() {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        match std::fs::read_dir("/proc/self/fd") {
            Ok(entries) => tracing::info!(
                open_descriptors = entries.count().saturating_sub(1),
                "engine descriptor usage"
            ),
            Err(error) => tracing::warn!(%error, "could not sample engine descriptor usage"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_target_respects_hard_limit_and_never_lowers_soft_limit() {
        assert_eq!(desired_soft_limit(1024, 1_048_576), 16_384);
        assert_eq!(desired_soft_limit(1024, 4096), 4096);
        assert_eq!(desired_soft_limit(65_536, 1_048_576), 65_536);
        assert_eq!(desired_soft_limit(1024, 1024), 1024);
    }
}
