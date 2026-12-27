//! The NFS client's mount options and the mount source (spec "Mount options").

use std::time::Duration;

use crate::config::Os;

/// The server listens on loopback only: the mount and the server are one process's work.
pub const LOOPBACK: &str = "127.0.0.1";
/// The export is named after the server's port, so the mount source alone tells which
/// port a mount uses: macOS's mount table carries no mount options.
const EXPORT_PREFIX: &str = "mindmount-";
/// The largest read and write the client sends in one request.
const TRANSFER_BYTES: u32 = 1_048_576;
/// Tenths of a second per try (60 s), and tries before a `soft` mount answers `EIO`: long
/// enough that ordinary slow answers (a save inside a `RENAME`, a large upload) never
/// become an NFS timeout, short enough that a dead mount process ends (measured 180 s on
/// Linux).
const TIMEO_DECISECONDS: u32 = 600;
const RETRANS: u32 = 2;
/// The client's attribute cache never goes below a second (`actimeo=0` turns it off).
const MIN_ACTIMEO_SECS: u64 = 1;

/// The `-o` value for `mount_nfs` (macOS) or `mount -t nfs` (Linux). `actimeo` is the
/// attribute TTL rounded up to whole seconds, at least 1. The server has no lock manager:
/// `nosuid`: a program on the mount runs as the user who starts it, whatever the server says.
/// macOS keeps locks in its own kernel (`locallocks`; `nolocks` makes `flock` fail), Linux
/// too (`nolock`), and the server has no ACLs (`noacl`).
pub fn mount_options(os: Os, port: u16, attr_ttl: Duration, read_only: bool) -> String {
    let actimeo = attr_ttl
        .as_nanos()
        .div_ceil(Duration::from_secs(1).as_nanos())
        .max(u128::from(MIN_ACTIMEO_SECS));
    let mut options = format!(
        "nosuid,nodev,vers=3,tcp,port={port},mountport={port},soft,timeo={TIMEO_DECISECONDS},\
         retrans={RETRANS},actimeo={actimeo},rsize={TRANSFER_BYTES},wsize={TRANSFER_BYTES}"
    );
    options.push_str(match os {
        Os::MacOs => ",locallocks",
        Os::Linux => ",nolock,noacl",
    });
    if read_only {
        options.push_str(match os {
            Os::MacOs => ",rdonly",
            Os::Linux => ",ro",
        });
    }
    options
}

/// The export path's name, without its slash: `mindmount-<port>`.
pub fn export_name(port: u16) -> String {
    format!("{EXPORT_PREFIX}{port}")
}

/// `127.0.0.1:/mindmount-<port>`.
pub fn mount_source(port: u16) -> String {
    format!("{LOOPBACK}:/{}", export_name(port))
}

/// The port a mount source of this backend names; `None` for any other source.
pub fn port_of_source(source: &str) -> Option<u16> {
    source
        .strip_prefix(LOOPBACK)?
        .strip_prefix(":/")?
        .strip_prefix(EXPORT_PREFIX)?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn options_for_linux() {
        assert_eq!(
            mount_options(Os::Linux, 40123, SECOND, false),
            "nosuid,nodev,vers=3,tcp,port=40123,mountport=40123,soft,timeo=600,retrans=2,actimeo=1,\
             rsize=1048576,wsize=1048576,nolock,noacl"
        );
    }

    #[test]
    fn options_for_macos() {
        assert_eq!(
            mount_options(Os::MacOs, 40123, SECOND, false),
            "nosuid,nodev,vers=3,tcp,port=40123,mountport=40123,soft,timeo=600,retrans=2,actimeo=1,\
             rsize=1048576,wsize=1048576,locallocks"
        );
    }

    #[test]
    fn actimeo_rounds_up_and_is_at_least_one() {
        let actimeo = |ttl: Duration| {
            mount_options(Os::Linux, 1, ttl, false)
                .split(',')
                .find_map(|option| option.strip_prefix("actimeo="))
                .map(str::to_owned)
                .expect("actimeo is set")
        };
        assert_eq!(actimeo(Duration::ZERO), "1");
        assert_eq!(actimeo(Duration::from_millis(1)), "1");
        assert_eq!(actimeo(SECOND), "1");
        assert_eq!(actimeo(Duration::from_millis(1001)), "2");
        assert_eq!(actimeo(Duration::from_millis(2500)), "3");
        assert_eq!(actimeo(Duration::from_secs(5)), "5");
    }

    #[test]
    fn read_only_adds_ro_or_rdonly() {
        let linux = mount_options(Os::Linux, 1, SECOND, true);
        assert!(linux.ends_with(",nolock,noacl,ro"), "{linux}");
        let macos = mount_options(Os::MacOs, 1, SECOND, true);
        assert!(macos.ends_with(",locallocks,rdonly"), "{macos}");
        assert!(!mount_options(Os::Linux, 1, SECOND, false).contains(",ro"));
        assert!(!mount_options(Os::MacOs, 1, SECOND, false).contains("rdonly"));
    }

    #[test]
    fn mount_source_names_the_port() {
        assert_eq!(export_name(40123), "mindmount-40123");
        assert_eq!(mount_source(40123), "127.0.0.1:/mindmount-40123");
        assert_eq!(port_of_source(&mount_source(40123)), Some(40123));
        assert_eq!(port_of_source("127.0.0.1:/"), None);
        assert_eq!(port_of_source("10.0.0.1:/mindmount-40123"), None);
        assert_eq!(port_of_source("127.0.0.1:/mindmount-x"), None);
    }
}
