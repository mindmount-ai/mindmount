use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;

use base64::Engine;
use chrono::{DateTime, Utc};
use mindmount_proto::path::FsPath;
use serde::Deserialize;

use crate::errno::{Errno, LoggedOp};
use crate::feed::FeedReport;

/// The last `capacity` problems, newest last (spec "Status folder").
pub struct ErrorLog {
    lines: Mutex<VecDeque<String>>,
    capacity: usize,
}

impl ErrorLog {
    pub fn new(capacity: usize) -> Self {
        Self {
            lines: Mutex::new(VecDeque::with_capacity(capacity)),
            capacity,
        }
    }

    /// One line: time, operation, path, error, detail. The same line goes to the mount's log.
    pub fn record(&self, op: LoggedOp, path: &FsPath, errno: Errno, detail: &str) {
        let op = op.label();
        let detail = detail.replace(['\r', '\n'], " ");
        let line = format!(
            "{} {op} {path} {} {detail}",
            Utc::now().to_rfc3339(),
            errno.name()
        );
        tracing::warn!(target: "mindmount_mount", "{line}");
        if self.capacity == 0 {
            return;
        }
        let mut lines = self.lines.lock().unwrap();
        while lines.len() >= self.capacity {
            lines.pop_front();
        }
        lines.push_back(line);
    }

    pub fn render(&self) -> String {
        self.lines
            .lock()
            .unwrap()
            .iter()
            .map(|line| format!("{line}\n"))
            .collect()
    }
}

/// The status file's feed lines (spec "Status file"; the benchmark reads them):
/// `feed: connected|reconnecting|refused`, `feed folders: N`, `feed cursor age: N ms` (since the
/// last cursor's snapshot as trust counts it, the longest network time included; `none` before
/// the first cursor), `answers trusted by feed: N` and
/// `repeat requests in subscribed folders: N`.
pub fn feed_lines(report: &FeedReport) -> String {
    let cursor_age = report.cursor_age.map_or_else(
        || "none".to_owned(),
        |age| format!("{} ms", age.as_millis()),
    );
    format!(
        "feed: {}\nfeed folders: {}\nfeed cursor age: {cursor_age}\nanswers trusted by feed: {}\n\
         repeat requests in subscribed folders: {}\n",
        report.link.label(),
        report.folders,
        report.trusted_answers,
        report.repeat_requests,
    )
}

/// The one JWT claim the status file shows.
#[derive(Deserialize)]
struct ExpiryClaim {
    exp: i64,
}

/// The `exp` claim of the JWT in `token_file`, unverified (display only).
pub fn token_expiry(token_file: &Path) -> Option<DateTime<Utc>> {
    let token = std::fs::read_to_string(token_file).ok()?;
    let payload = token.trim().split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let claim: ExpiryClaim = serde_json::from_slice(&bytes).ok()?;
    DateTime::from_timestamp(claim.exp, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use crate::errno::Op;

    #[test]
    fn keeps_the_last_lines_only() {
        let log = ErrorLog::new(2);
        for name in ["a", "b", "c"] {
            log.record(
                Op::Save.into(),
                &FsPath::parse(&format!("/{name}")).unwrap(),
                Errno::ESTALE,
                "x",
            );
        }
        let text = log.render();
        assert!(!text.contains(" /a "));
        assert!(text.contains(" /b ESTALE x"));
        assert!(text.contains(" /c ESTALE x"));
    }

    #[test]
    fn a_zero_capacity_log_keeps_nothing() {
        let log = ErrorLog::new(0);
        log.record(
            Op::Save.into(),
            &FsPath::parse("/a").unwrap(),
            Errno::EIO,
            "x",
        );
        assert_eq!(log.render(), "");
    }

    #[test]
    fn each_entry_stays_on_one_line() {
        let log = ErrorLog::new(4);
        let path = FsPath::parse("/a").unwrap();
        log.record(Op::Save.into(), &path, Errno::EIO, "first\nsecond\r\nthird");
        assert_eq!(log.render().lines().count(), 1);
        assert!(log.render().contains("first second  third"));
    }

    #[test]
    fn the_feed_lines_have_their_fixed_text() {
        use crate::feed::Link;
        let report = FeedReport {
            link: Link::Connected,
            folders: 3,
            cursor_age: Some(Duration::from_millis(120)),
            trusted_answers: 7,
            repeat_requests: 1,
        };
        assert_eq!(
            feed_lines(&report),
            "feed: connected\nfeed folders: 3\nfeed cursor age: 120 ms\n\
             answers trusted by feed: 7\nrepeat requests in subscribed folders: 1\n"
        );
        let before = FeedReport {
            link: Link::Refused,
            cursor_age: None,
            ..report
        };
        assert!(feed_lines(&before).starts_with("feed: refused\n"));
        assert!(feed_lines(&before).contains("feed cursor age: none\n"));
    }

    #[test]
    fn reads_the_token_expiry() {
        let payload =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"exp":2000000000}"#);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("token");
        std::fs::write(&file, format!("h.{payload}.s")).unwrap();
        assert_eq!(token_expiry(&file).unwrap().timestamp(), 2_000_000_000);
    }
}
