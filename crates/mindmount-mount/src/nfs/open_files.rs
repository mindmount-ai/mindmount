//! The process's open-files limit (spec "The runner"). An NFS session keeps its file open
//! for the idle time after its last request, so `git clone` or a parallel `grep` holds
//! hundreds of files open at once; macOS starts a Terminal process with a soft limit of 256,
//! and past it every new open fails with `EMFILE`. The runner raises the soft limit to the
//! hard one at start, as Go and cargo do.

use std::io;

use crate::config::Os;

/// macOS's `OPEN_MAX` (`sys/syslimits.h`): the cap when `kern.maxfilesperproc` cannot be
/// read.
const MACOS_OPEN_MAX: u64 = 10_240;

/// The soft limit to set, or `None` when `soft` is already as high as allowed. macOS
/// refuses a soft limit above `kern.maxfilesperproc` (`max_per_proc`), even with an
/// unlimited hard limit, so it is capped there.
pub(crate) fn raised_soft_limit(
    soft: u64,
    hard: u64,
    os: Os,
    max_per_proc: Option<u64>,
) -> Option<u64> {
    let allowed = match os {
        Os::Linux => hard,
        Os::MacOs => hard.min(max_per_proc.unwrap_or(MACOS_OPEN_MAX)),
    };
    (allowed > soft).then_some(allowed)
}

/// Raises the soft open-files limit as far as allowed and logs the limit the mount runs
/// with. A failure is logged, not fatal: the mount still works with fewer open files.
pub(crate) fn raise(os: Os) {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid `rlimit` the call fills.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        let error = io::Error::last_os_error();
        tracing::warn!(%error, "cannot read the open-files limit");
        return;
    }
    let (soft, hard) = (limit.rlim_cur, limit.rlim_max);
    let Some(raised) = raised_soft_limit(soft, hard, os, max_files_per_process()) else {
        tracing::info!(open_files = soft, "open-files limit");
        return;
    };
    let wanted = libc::rlimit {
        rlim_cur: raised,
        rlim_max: limit.rlim_max,
    };
    // SAFETY: `wanted` is a valid `rlimit` the call reads.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &wanted) } != 0 {
        let error = io::Error::last_os_error();
        tracing::warn!(%error, open_files = soft, wanted = raised, "cannot raise the open-files limit");
        return;
    }
    tracing::info!(
        open_files = raised,
        was = soft,
        "raised the open-files limit"
    );
}

/// `kern.maxfilesperproc`: the most files one process may open.
#[cfg(target_os = "macos")]
fn max_files_per_process() -> Option<u64> {
    let mut value: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    // SAFETY: the name is NUL-terminated; `value` and `size` describe a `c_int` the call
    // fills; no new value is set.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            (&raw mut value).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    u64::try_from(value).ok()
}

/// Only macOS caps the soft limit below the hard one.
#[cfg(not(target_os = "macos"))]
fn max_files_per_process() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `RLIM_INFINITY` is on macOS.
    const MACOS_UNLIMITED: u64 = (1 << 63) - 1;

    #[test]
    fn linux_raises_the_soft_limit_to_the_hard_one() {
        assert_eq!(
            raised_soft_limit(1_024, 524_288, Os::Linux, None),
            Some(524_288)
        );
        assert_eq!(
            raised_soft_limit(256, 65_536, Os::Linux, None),
            Some(65_536)
        );
    }

    #[test]
    fn macos_caps_the_limit_at_its_files_per_process() {
        assert_eq!(
            raised_soft_limit(256, MACOS_UNLIMITED, Os::MacOs, Some(245_760)),
            Some(245_760)
        );
        assert_eq!(
            raised_soft_limit(256, 10_000, Os::MacOs, Some(245_760)),
            Some(10_000)
        );
    }

    #[test]
    fn macos_without_its_files_per_process_caps_at_open_max() {
        assert_eq!(
            raised_soft_limit(256, MACOS_UNLIMITED, Os::MacOs, None),
            Some(MACOS_OPEN_MAX)
        );
    }

    #[test]
    fn a_limit_already_as_high_as_allowed_stays() {
        assert_eq!(raised_soft_limit(65_536, 65_536, Os::Linux, None), None);
        assert_eq!(
            raised_soft_limit(245_760, MACOS_UNLIMITED, Os::MacOs, Some(245_760)),
            None
        );
        assert_eq!(raised_soft_limit(20_000, 20_000, Os::MacOs, None), None);
    }
}
