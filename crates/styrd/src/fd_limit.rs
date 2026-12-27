//! Open-file limit for the daemon.
//!
//! launchd gives agents a soft `RLIMIT_NOFILE` of 256 on macOS. Every helper
//! agent holds a few unix sockets (hooks, `styr turn` waiters, peers), so a
//! dozen busy helpers exhaust 256 and the daemon stops accepting connections
//! ("Too many open files"). The daemon raises its own soft limit at startup.

/// macOS refuses a soft limit above `OPEN_MAX` (10240) when the hard limit is
/// unlimited, so that is the most we ask for.
pub const WANTED_NOFILE: u64 = 10_240;

/// The soft limit to set, or `None` when the current soft limit already
/// satisfies the target. Never lowers the limit.
pub fn target_soft_limit(soft: u64, hard: u64) -> Option<u64> {
    let wanted = hard.min(WANTED_NOFILE);
    (wanted > soft).then_some(wanted)
}

/// Raises the soft open-file limit as far as allowed, logs before and after,
/// and returns the limit in force afterwards (soft, hard).
pub fn raise_nofile_limit() -> Option<(u64, u64)> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, writable rlimit for the duration of the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        tracing::warn!(
            "could not read open file limit: {}",
            std::io::Error::last_os_error()
        );
        return None;
    }
    let (soft, hard) = (limit.rlim_cur as u64, limit.rlim_max as u64);
    let Some(target) = target_soft_limit(soft, hard) else {
        tracing::info!(soft, hard, "open file limit already sufficient");
        return Some((soft, hard));
    };
    limit.rlim_cur = target as libc::rlim_t;
    // SAFETY: `limit` is a valid rlimit; the soft limit is at most the hard limit.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        tracing::warn!(
            soft,
            hard,
            wanted = target,
            "could not raise open file limit: {}",
            std::io::Error::last_os_error()
        );
        return Some((soft, hard));
    }
    tracing::info!(
        before = soft,
        after = target,
        hard,
        "raised open file limit"
    );
    Some((target, hard))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raises_launchd_default_to_the_cap() {
        // launchd default soft 256, hard unlimited (reported as a huge value).
        assert_eq!(target_soft_limit(256, i64::MAX as u64), Some(WANTED_NOFILE));
    }

    #[test]
    fn never_above_the_hard_limit() {
        assert_eq!(target_soft_limit(256, 1_000), Some(1_000));
        assert_eq!(target_soft_limit(256, 256), None);
    }

    #[test]
    fn never_lowers_a_higher_soft_limit() {
        assert_eq!(target_soft_limit(20_000, i64::MAX as u64), None);
        assert_eq!(target_soft_limit(10_240, i64::MAX as u64), None);
    }

    #[test]
    fn raise_reports_a_limit_at_least_the_old_one() {
        let mut before = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: valid writable rlimit.
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut before) };
        let (soft, _) = raise_nofile_limit().expect("limit readable");
        assert!(soft >= before.rlim_cur as u64);
    }
}
