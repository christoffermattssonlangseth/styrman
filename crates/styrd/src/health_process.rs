//! Read this process only. No shell, child process, or per-descriptor scan.
use std::io;

pub(super) fn nofile() -> io::Result<Option<u64>> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: limit is writable for the entire call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((limit.rlim_cur != libc::RLIM_INFINITY).then_some(limit.rlim_cur as u64))
}

#[cfg(target_os = "macos")]
pub(super) fn open_files() -> io::Result<u64> {
    // The size query is only an estimate. Count the records actually returned,
    // retrying a full buffer so that a growing descriptor table isn't truncated.
    let mut capacity = 256;
    loop {
        let mut records = Vec::<libc::proc_fdinfo>::with_capacity(capacity);
        let bytes = (capacity * size_of::<libc::proc_fdinfo>())
            .try_into()
            .map_err(|_| io::Error::other("descriptor table too large"))?;
        // SAFETY: the aligned allocation has room for bytes. We only use the
        // byte count, never read or assume initialization of any record.
        let n = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDLISTFDS,
                0,
                records.as_mut_ptr().cast(),
                bytes,
            )
        };
        if n <= 0 {
            return Err(io::Error::last_os_error());
        }
        if n < bytes {
            return Ok((n / libc::PROC_PIDLISTFD_SIZE) as u64);
        }
        capacity *= 2;
    }
}

#[cfg(target_os = "macos")]
pub(super) fn threads_and_rss() -> io::Result<(u64, u64)> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::uninit();
    let bytes = size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: the buffer matches PROC_PIDTASKINFO and is read only after a full write.
    unsafe {
        if libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            bytes,
        ) != bytes
        {
            return Err(io::Error::last_os_error());
        }
        let info = info.assume_init();
        Ok((info.pti_threadnum as u64, info.pti_resident_size))
    }
}

#[cfg(target_os = "linux")]
pub(super) fn open_files() -> io::Result<u64> {
    // Exclude the directory descriptor we just opened.
    std::fs::read_dir("/proc/self/fd")?
        .try_fold(0_u64, |n, entry| entry.map(|_| n + 1))
        .map(|n| n.saturating_sub(1))
}

#[cfg(target_os = "linux")]
pub(super) fn threads_and_rss() -> io::Result<(u64, u64)> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    let field = |key| -> io::Result<u64> {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .and_then(|s| s.split_whitespace().next()?.parse().ok())
            .ok_or_else(|| io::Error::other(format!("missing {key} in /proc/self/status")))
    };
    Ok((field("Threads:")?, field("VmRSS:")? * 1024))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) fn open_files() -> io::Result<u64> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) fn threads_and_rss() -> io::Result<(u64, u64)> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
#[test]
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn reads_the_running_process() {
    assert!(open_files().unwrap() > 0);
    nofile().unwrap();
    let (threads, bytes) = threads_and_rss().unwrap();
    assert!(threads > 0 && bytes > 0);
}
