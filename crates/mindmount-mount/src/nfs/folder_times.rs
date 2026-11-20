//! Spec "What the client caches": the time an NFS folder answers with. The NFS client drops a
//! folder's names, its "not found" answers and its listing only when that time changes, and
//! tools such as `tar`, `make` and `find -newer` read it as the folder's modification time.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::SystemTime;

use super::attrs::whole_second;
use crate::attr::Ino;

/// The last time each folder answered with, so the next answer is never earlier.
#[derive(Default)]
pub struct FolderTimes {
    kept: Mutex<HashMap<Ino, FolderTime>>,
}

/// What a folder answered with last, and the run of the feed's trust it answered under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderTime {
    pub answered: SystemTime,
    pub vouched: Option<Vouched>,
}

/// A run of the feed's trust in a folder (`FolderFeed::trust_run`), and when this folder first
/// answered under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vouched {
    pub run: u64,
    pub since: SystemTime,
}

impl FolderTimes {
    /// The time folder `ino` answers with now (see `next`).
    pub fn answer(&self, ino: Ino, vouch: Option<u64>, changed: SystemTime) -> SystemTime {
        let mut kept = self.kept.lock().unwrap();
        let time = next(kept.get(&ino).copied(), vouch, changed, SystemTime::now());
        kept.insert(ino, time);
        time.answered
    }
}

/// The folder's next time, after `kept`:
/// - While the feed vouches for the folder (`vouch` is its trust run), every change to its
///   names reaches the mount, and `changed` (the later of the folder's own time and the last
///   change of its names the mount saw) moves with each. The answer is the later of `changed`
///   and when the folder first answered under this run: a run that starts again (after a
///   `start_over`, a new subscription, a lapse) may follow changes that arrived as no line, so
///   its first answer is a new time the client has not seen, and it then stays put while
///   nothing changes.
/// - Otherwise a change elsewhere may not reach the mount, so the answer is the current whole
///   second: each check the client makes after `actimeo` sees a change and asks again.
///
/// Never earlier than the last answer, so a folder never goes back in time (after a lapse, or
/// a rename that took its noted changes with the old path).
pub fn next(
    kept: Option<FolderTime>,
    vouch: Option<u64>,
    changed: SystemTime,
    now: SystemTime,
) -> FolderTime {
    let vouched = vouch.map(|run| {
        let since = kept
            .and_then(|kept| kept.vouched)
            .filter(|vouched| vouched.run == run)
            .map_or(now, |vouched| vouched.since);
        Vouched { run, since }
    });
    let candidate = match vouched {
        // A server clock ahead of this machine would pin the answer in the future, and no
        // later change here or new run could move it until that time passed.
        Some(vouched) => changed.min(now).max(vouched.since),
        None => whole_second(now),
    };
    let answered = kept.map_or(candidate, |kept| kept.answered.max(candidate));
    FolderTime { answered, vouched }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    const RUN: u64 = 7;

    fn at(seconds: u64, millis: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_800_000_000 + seconds) + Duration::from_millis(millis)
    }

    #[test]
    fn a_vouched_folder_stays_put_while_nothing_changes() {
        let changed = at(0, 0);
        let first = next(None, Some(RUN), changed, at(10, 100));
        let later = next(Some(first), Some(RUN), changed, at(15, 900));
        assert_eq!(later.answered, first.answered);
    }

    #[test]
    fn a_change_moves_a_vouched_folder() {
        let first = next(None, Some(RUN), at(0, 0), at(10, 100));
        let changed = next(Some(first), Some(RUN), at(11, 0), at(11, 500));
        assert_eq!(changed.answered, at(11, 0));
    }

    #[test]
    fn a_new_trust_run_moves_the_time_once() {
        let changed = at(0, 0);
        let first = next(None, Some(RUN), changed, at(10, 100));
        let restarted = next(Some(first), Some(RUN + 1), changed, at(20, 300));
        assert!(restarted.answered > first.answered);
        let again = next(Some(restarted), Some(RUN + 1), changed, at(25, 0));
        assert_eq!(again.answered, restarted.answered);
    }

    #[test]
    fn a_time_from_a_server_clock_ahead_is_cut_to_now() {
        let ahead = at(100, 0);
        let first = next(None, Some(RUN), ahead, at(10, 100));
        assert_eq!(first.answered, at(10, 100));
        let lapsed = next(Some(first), None, ahead, at(12, 500));
        assert_eq!(lapsed.answered, at(12, 0), "the current second moves it");
        let restarted = next(Some(lapsed), Some(RUN + 1), ahead, at(13, 0));
        assert!(restarted.answered > lapsed.answered, "a new run moves it");
    }

    #[test]
    fn a_folder_not_vouched_answers_the_current_whole_second() {
        assert_eq!(next(None, None, at(0, 0), at(10, 700)).answered, at(10, 0));
    }

    #[test]
    fn the_time_never_goes_back_after_a_lapse() {
        let changed = at(0, 0);
        let vouched = next(None, Some(RUN), changed, at(10, 100));
        let lapsed = next(Some(vouched), None, changed, at(30, 400));
        let resumed = next(Some(lapsed), Some(RUN), changed, at(31, 0));
        assert!(resumed.answered >= lapsed.answered);
        let later = next(Some(resumed), Some(RUN), changed, at(40, 0));
        assert_eq!(later.answered, resumed.answered);
    }

    #[test]
    fn the_time_never_goes_back_when_the_noted_changes_are_lost() {
        let vouched = next(None, Some(RUN), at(12, 0), at(12, 500));
        // A rename here: the change noted at the old path no longer counts.
        let renamed = next(Some(vouched), Some(RUN), at(0, 0), at(13, 0));
        assert_eq!(renamed.answered, vouched.answered);
    }
}
