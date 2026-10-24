use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;

use agent_fs_proto::path::FsPath;
use base64::Engine;
use chrono::{DateTime, Utc};

use crate::errno::Errno;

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

    /// One line: time, operation, path, error, detail. The same line goes to stderr.
    pub fn record(&self, op: &str, path: &FsPath, errno: Errno, detail: &str) {
        let line = format!(
            "{} {op} {path} {} {detail}",
            Utc::now().to_rfc3339(),
            errno.name()
        );
        tracing::warn!(target: "agent_fs_mount", "{line}");
        let mut lines = self.lines.lock().unwrap();
        if lines.len() == self.capacity {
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

/// The `exp` claim of the JWT in `token_file`, unverified (display only).
pub fn token_expiry(token_file: &Path) -> Option<DateTime<Utc>> {
    let token = std::fs::read_to_string(token_file).ok()?;
    let payload = token.trim().split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    DateTime::from_timestamp(claims.get("exp")?.as_i64()?, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_last_lines_only() {
        let log = ErrorLog::new(2);
        for name in ["a", "b", "c"] {
            log.record(
                "save",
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
    fn reads_the_token_expiry() {
        let payload =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"exp":2000000000}"#);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("token");
        std::fs::write(&file, format!("h.{payload}.s")).unwrap();
        assert_eq!(token_expiry(&file).unwrap().timestamp(), 2_000_000_000);
    }
}
