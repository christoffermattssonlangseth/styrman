// The suites open daemons, SQLite DBs, Git subprocesses and multiple phone
// connections per concurrent test. macOS commonly inherits a soft limit of
// only 256 descriptors, making unrelated tests fail with EMFILE under load.
pub(crate) fn allow_parallel_test_files() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: both calls use a valid rlimit pointer; only the test process's
        // soft limit is changed, never above its existing hard limit.
        unsafe {
            let mut limit: libc::rlimit = std::mem::zeroed();
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
                let wanted = 4096.min(limit.rlim_max);
                if limit.rlim_cur < wanted {
                    limit.rlim_cur = wanted;
                    if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                        eprintln!(
                            "could not raise test file descriptor limit: {}",
                            std::io::Error::last_os_error()
                        );
                    }
                }
            }
        }
    });
}

