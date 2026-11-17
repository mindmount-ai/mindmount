//! Whether a cached answer is still valid (spec "5. The mount", "One trust check").

use std::time::{Duration, Instant};

use super::state::{FeedState, FolderFeed, FolderStatus};

/// What the trust check needs to know about a cached answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordFacts {
    /// When the answer's request was sent.
    pub sent_at: Instant,
    /// The answer is a link's entry.
    pub is_link: bool,
    /// A line covering the path arrived while the request was in flight.
    pub raced: bool,
}

/// The one trust check: whether the answer `record`, cached in `folder`, is valid at `now`.
///
/// One window bounds both ages below: the mount's `metadata_freshness` (default 1 s). The feed
/// never trusts an answer longer than that setting, and at 0 it trusts nothing.
///
/// It is valid when its request was sent less than `metadata_freshness` ago, as without the
/// feed. Past that, only when all of these hold:
/// - **It is not a link's entry.** A link shows only when the caller can see its target, and a
///   change of the target writes no row at the link's path, so no line would tell (decision 4).
/// - **Its request was sent after the mount received the folder's trust cursor.** Its read
///   then started after the cursor's snapshot, and the folder's catch-up sends every row
///   committed after that snapshot (decision 5).
/// - **No line covering the path arrived while the request was in flight.** The answer may
///   hold the state from before that line's change; the freshness window bounds it (decision 5).
/// - **The folder is confirmed on a connection whose last cursor's snapshot is younger than
///   `metadata_freshness`.** A confirmation means the catch-up ran on that connection, and its
///   cursor means every row up to the snapshot arrived; counting from the snapshot (arrival −
///   `age_ms` − the longest the cursor may have spent on the network, `FeedState::on_cursor`),
///   not the arrival, keeps a slow check, a queue on the server or a slow network from
///   stretching trust (decision 8). That network time is bounded by the largest round trip of
///   the connection's last pings (its connect round trip before the first pong), or by how
///   long its ping in flight has been out, if longer. A
///   setting below about the check interval plus a check's age lets trust lapse between
///   heartbeats: the user's choice. The connection is the current one or, during a reconnect,
///   the previous one: a new connection's cursors do not cover a folder before it confirmed it
///   (decision 7).
pub fn is_valid(
    record: &RecordFacts,
    folder: Option<&FolderFeed>,
    feed: &FeedState,
    now: Instant,
) -> bool {
    now.saturating_duration_since(record.sent_at) < feed.freshness()
        || feed_trust_left(record, folder, feed, now).is_some()
}

/// The time the feed's trust in `record` has left at `now`: until one `metadata_freshness`
/// after the snapshot of the folder's connection's last cursor, under the rules of
/// `is_valid` past the freshness window. `None` when the feed does not keep it valid. A
/// kernel cache of the answer must end by then: if no cursor follows, the feed may have
/// stopped, and the answer is not known to be right past that.
pub fn feed_trust_left(
    record: &RecordFacts,
    folder: Option<&FolderFeed>,
    feed: &FeedState,
    now: Instant,
) -> Option<Duration> {
    if record.is_link || record.raced {
        return None;
    }
    let folder = folder?;
    if record.sent_at <= folder.trust_cursor_at {
        return None;
    }
    let FolderStatus::Confirmed { connection } = folder.status else {
        return None;
    };
    let snapshot_at = feed.connection(connection)?.last_snapshot_at?;
    let left = feed
        .freshness()
        .checked_sub(now.saturating_duration_since(snapshot_at))?;
    (!left.is_zero()).then_some(left)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mindmount_proto::feed::{RefuseReason, Refused};
    use mindmount_proto::path::FsPath;

    /// The default `metadata_freshness`.
    const FRESHNESS: Duration = Duration::from_secs(1);

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    fn folder() -> FsPath {
        FsPath::parse("/a").unwrap()
    }

    /// `/a` confirmed on connection 1, whose `hello` (the folder's trust cursor) arrived at
    /// `t0` and whose last cursor's snapshot was taken at `t0 + 2 s`.
    fn confirmed(t0: Instant) -> FeedState {
        confirmed_with(FRESHNESS, t0)
    }

    fn confirmed_with(freshness: Duration, t0: Instant) -> FeedState {
        let mut feed = FeedState::new(freshness);
        feed.on_reconnect(1);
        feed.on_hello("hello".into(), 2_000, 20, t0);
        feed.subscribe_on_use(&folder(), t0);
        feed.take_subscribes();
        feed.on_confirmed(&[folder()], &[], t0);
        feed.on_cursor("c".into(), Duration::ZERO, t0 + ms(2_000));
        feed
    }

    /// An answer to a request sent just after the trust cursor arrived: past the freshness window.
    fn answer(t0: Instant) -> RecordFacts {
        RecordFacts {
            sent_at: t0 + ms(10),
            is_link: false,
            raced: false,
        }
    }

    fn valid(record: &RecordFacts, feed: &FeedState, now: Instant) -> bool {
        is_valid(record, feed.folder(&folder()), feed, now)
    }

    #[test]
    fn recent_answers_are_valid_without_a_feed() {
        let t0 = Instant::now();
        let feed = FeedState::new(FRESHNESS);
        let record = RecordFacts {
            sent_at: t0,
            is_link: true,
            raced: true,
        };
        assert!(is_valid(&record, None, &feed, t0 + ms(999)));
        assert!(!is_valid(&record, None, &feed, t0 + ms(1_000)));
    }

    #[test]
    fn a_link_entry_is_never_trusted_beyond_1s() {
        let t0 = Instant::now();
        let feed = confirmed(t0);
        let link = RecordFacts {
            is_link: true,
            ..answer(t0)
        };
        assert!(valid(&answer(t0), &feed, t0 + ms(2_500)));
        assert!(!valid(&link, &feed, t0 + ms(2_500)));
    }

    #[test]
    fn an_answer_sent_before_the_trust_cursor_is_not_trusted() {
        let t0 = Instant::now();
        let feed = confirmed(t0);
        // Sent as the trust cursor arrived: its read may have started before the snapshot.
        let early = RecordFacts {
            sent_at: t0,
            ..answer(t0)
        };
        assert!(valid(&answer(t0), &feed, t0 + ms(2_500)));
        assert!(!valid(&early, &feed, t0 + ms(2_500)));
    }

    #[test]
    fn a_raced_answer_is_not_trusted() {
        let t0 = Instant::now();
        let feed = confirmed(t0);
        let raced = RecordFacts {
            raced: true,
            ..answer(t0)
        };
        assert!(valid(&answer(t0), &feed, t0 + ms(2_500)));
        assert!(!valid(&raced, &feed, t0 + ms(2_500)));
    }

    #[test]
    fn an_unconfirmed_or_refused_folder_is_not_trusted() {
        let t0 = Instant::now();
        let mut feed = FeedState::new(FRESHNESS);
        feed.on_reconnect(1);
        feed.on_hello("hello".into(), 2_000, 20, t0);
        feed.subscribe_on_use(&folder(), t0);
        feed.take_subscribes();
        feed.on_cursor("c".into(), Duration::ZERO, t0 + ms(2_000));
        assert!(!valid(&answer(t0), &feed, t0 + ms(2_500)));

        let refused = Refused {
            path: folder(),
            reason: RefuseReason::Link,
        };
        feed.on_confirmed(&[], &[refused], t0);
        assert!(!valid(&answer(t0), &feed, t0 + ms(2_500)));
    }

    #[test]
    fn trust_counts_from_the_snapshot_not_the_arrival() {
        let t0 = Instant::now();
        let mut feed = confirmed(t0);
        // Arrives at t0 + 2 s, but its snapshot was taken 600 ms before.
        feed.on_cursor("slow check".into(), ms(600), t0 + ms(2_000));
        assert!(valid(&answer(t0), &feed, t0 + ms(2_300)));
        assert!(!valid(&answer(t0), &feed, t0 + ms(2_500)));
    }

    /// `/a` confirmed as in `confirmed_with`, with these round trips measured on its connection
    /// before its cursor arrived at `t0 + 2 s` with `age_ms` 0.
    fn confirmed_after(t0: Instant, connect: Duration, pings: &[u64]) -> FeedState {
        let mut feed = FeedState::new(FRESHNESS);
        feed.on_reconnect(1);
        feed.on_connect_round_trip(connect);
        feed.on_hello("hello".into(), 2_000, 20, t0);
        feed.subscribe_on_use(&folder(), t0);
        feed.take_subscribes();
        feed.on_confirmed(&[folder()], &[], t0);
        for ping in pings {
            feed.on_ping_round_trip(ms(*ping));
        }
        feed.on_cursor("c".into(), Duration::ZERO, t0 + ms(2_000));
        feed
    }

    #[test]
    fn the_network_time_counts_into_the_snapshot_age() {
        let t0 = Instant::now();
        let feed = confirmed_after(t0, ms(5), &[300]);
        let arrival = t0 + ms(2_000);
        // 900 ms after arrival − age, but the cursor may have spent up to 300 ms on the way.
        assert!(valid(&answer(t0), &feed, arrival + ms(699)));
        assert!(!valid(&answer(t0), &feed, arrival + ms(900)));
    }

    #[test]
    fn the_largest_of_the_last_round_trips_bounds_the_network_time() {
        let t0 = Instant::now();
        let arrival = t0 + ms(2_000);
        // A fast ping after a slow one: the slow one still counts.
        let feed = confirmed_after(t0, ms(5), &[300, 10]);
        assert!(!valid(&answer(t0), &feed, arrival + ms(900)));
        // Once ROUND_TRIPS_KEPT fast pings followed it, the slow one is gone.
        let fast = [10; crate::feed::state::ROUND_TRIPS_KEPT];
        let feed = confirmed_after(t0, ms(5), &[[300].as_slice(), &fast].concat());
        assert!(valid(&answer(t0), &feed, arrival + ms(900)));
    }

    #[test]
    fn a_ping_out_longer_than_the_measured_round_trips_bounds_the_network_time() {
        let t0 = Instant::now();
        let arrival = t0 + ms(2_000);
        let mut feed = FeedState::new(FRESHNESS);
        feed.on_reconnect(1);
        feed.on_connect_round_trip(ms(5));
        feed.on_hello("hello".into(), 2_000, 20, t0);
        feed.subscribe_on_use(&folder(), t0);
        feed.take_subscribes();
        feed.on_confirmed(&[folder()], &[], t0);
        feed.on_ping_round_trip(ms(10));
        // Sent 400 ms before the cursor arrived and still unanswered: the network is that slow now.
        feed.on_ping_in_flight(Some(t0 + ms(1_600)));
        feed.on_cursor("c".into(), Duration::ZERO, arrival);
        assert!(valid(&answer(t0), &feed, arrival + ms(599)));
        assert!(!valid(&answer(t0), &feed, arrival + ms(700)));
    }

    #[test]
    fn a_cursor_counts_from_its_checks_first_frame_not_from_its_read() {
        let t0 = Instant::now();
        let mut feed = confirmed(t0);
        // Its check's lines were read at t0 + 3 s; the mount read the cursor 2 s later.
        let lines_read = t0 + ms(3_000);
        feed.on_cursor_read(
            "late".into(),
            Duration::ZERO,
            lines_read,
            lines_read + ms(2_000),
        );
        assert!(valid(&answer(t0), &feed, lines_read + ms(999)));
        assert!(!valid(&answer(t0), &feed, lines_read + ms(2_000)));
    }

    #[test]
    fn before_the_first_pong_the_connect_round_trip_bounds_the_network_time() {
        let t0 = Instant::now();
        let arrival = t0 + ms(2_000);
        let feed = confirmed_after(t0, ms(300), &[]);
        assert!(valid(&answer(t0), &feed, arrival + ms(699)));
        assert!(!valid(&answer(t0), &feed, arrival + ms(900)));
        let feed = confirmed_after(t0, ms(300), &[10]);
        assert!(
            valid(&answer(t0), &feed, arrival + ms(900)),
            "a pong replaces it"
        );
    }

    #[test]
    fn a_new_connection_does_not_renew_trust_before_confirmation() {
        let t0 = Instant::now();
        let mut feed = confirmed(t0);
        feed.on_reconnect(2);
        feed.on_hello("hello 2".into(), 2_000, 20, t0 + ms(2_900));
        feed.on_cursor("c2".into(), Duration::ZERO, t0 + ms(3_000));
        assert!(!valid(&answer(t0), &feed, t0 + ms(3_100)));

        feed.on_confirmed(&[folder()], &[], t0);
        assert!(valid(&answer(t0), &feed, t0 + ms(3_100)));
    }

    #[test]
    fn the_previous_connection_keeps_trust_for_1s() {
        let t0 = Instant::now();
        let mut feed = confirmed(t0);
        feed.on_reconnect(2);
        assert!(valid(&answer(t0), &feed, t0 + ms(2_900)));
        assert!(!valid(&answer(t0), &feed, t0 + ms(3_000)));
    }

    #[test]
    fn the_window_is_the_freshness_setting() {
        let t0 = Instant::now();
        let feed = confirmed_with(Duration::from_millis(300), t0);
        let snapshot = t0 + ms(2_000);
        assert!(valid(&answer(t0), &feed, snapshot + ms(299)));
        assert!(!valid(&answer(t0), &feed, snapshot + ms(300)));
    }

    #[test]
    fn a_zero_freshness_trusts_nothing() {
        let t0 = Instant::now();
        let feed = confirmed_with(Duration::ZERO, t0);
        let fresh = RecordFacts {
            sent_at: t0 + ms(2_000),
            ..answer(t0)
        };
        assert!(!valid(&fresh, &feed, t0 + ms(2_000)));
        assert!(!valid(&answer(t0), &feed, t0 + ms(2_000)));
    }
    #[test]
    fn the_feeds_trust_ends_one_freshness_after_the_last_cursors_snapshot() {
        let t0 = Instant::now();
        let feed = confirmed(t0);
        let left = |now| feed_trust_left(&answer(t0), feed.folder(&folder()), &feed, now);
        assert_eq!(left(t0 + ms(2_300)), Some(ms(700)));
        assert_eq!(left(t0 + ms(2_999)), Some(ms(1)));
        assert_eq!(left(t0 + ms(3_000)), None);
    }
}
