//! How API commands print. A command builds a value and hands it to the `Printer`; the
//! printer alone reads `--json`, so a command sends the same requests in both modes.

use std::io::{self, Write};

use agent_fs_client::ClientError;
use agent_fs_proto::error::ErrorCode;
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;
use serde::Serialize;

/// The human form of a command's result: one record per line, tab-separated fields.
pub trait Text {
    fn text(&self, out: &mut dyn Write) -> io::Result<()>;
}

/// A printable result. Implemented for every `Serialize + Text` type; commands pass
/// `&dyn Output` (`Serialize` itself is not object-safe).
pub trait Output {
    fn write_json(&self, out: &mut dyn Write) -> io::Result<()>;
    fn write_text(&self, out: &mut dyn Write) -> io::Result<()>;
}

impl<T: Serialize + Text> Output for T {
    fn write_json(&self, out: &mut dyn Write) -> io::Result<()> {
        serde_json::to_writer(&mut *out, self)?;
        writeln!(out)
    }

    fn write_text(&self, out: &mut dyn Write) -> io::Result<()> {
        self.text(out)
    }
}

pub struct Printer {
    json: bool,
}

impl Printer {
    pub fn new(json: bool) -> Self {
        Self { json }
    }

    #[expect(dead_code, reason = "`cat` reads it once it prints JSON (Task 5)")]
    pub fn is_json(&self) -> bool {
        self.json
    }

    pub fn print(&self, output: &dyn Output) -> anyhow::Result<()> {
        let mut out = io::stdout().lock();
        self.render(output, &mut out)?;
        Ok(())
    }

    fn render(&self, output: &dyn Output, out: &mut dyn Write) -> io::Result<()> {
        if self.json {
            output.write_json(out)
        } else {
            output.write_text(out)
        }
    }

    /// Writes `error` to stderr: the server's `code: message`, or its `ApiError` JSON.
    pub fn error(&self, error: &anyhow::Error) {
        let mut err = io::stderr().lock();
        // Nothing useful is left to do if stderr itself fails.
        let _ = self.render_error(error, &mut err);
    }

    fn render_error(&self, error: &anyhow::Error, out: &mut dyn Write) -> io::Result<()> {
        let api_error = match error.downcast_ref::<ClientError>() {
            Some(ClientError::Api {
                error: Some(api), ..
            }) => Some(api),
            _ => None,
        };
        match (self.json, api_error) {
            (true, Some(api)) => {
                serde_json::to_writer(&mut *out, api)?;
                writeln!(out)
            }
            (true, None) => {
                let body = serde_json::json!({
                    "code": CLIENT_ERROR_CODE,
                    "message": format!("{error:#}"),
                });
                serde_json::to_writer(&mut *out, &body)?;
                writeln!(out)
            }
            (false, Some(api)) => writeln!(out, "{}: {}", code_name(api.code), api.message),
            (false, None) => writeln!(out, "error: {error:#}"),
        }
    }
}

/// The `code` of an error that did not come from the server (connection, timeout, I/O).
const CLIENT_ERROR_CODE: &str = "client_error";

/// The wire name of `code` (`not_found`), as the server's JSON spells it.
fn code_name(code: ErrorCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{code:?}"))
}

/// The error of a command that already printed its errors (`cat` with a failing path):
/// exit 1 without printing again.
#[derive(Debug)]
pub struct Reported;

impl std::fmt::Display for Reported {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("errors were reported above")
    }
}

impl std::error::Error for Reported {}

/// The result of a route that answers with no body, so `--json` still prints a document:
/// `{"deleted": "/a.txt"}`. The text form is empty, as Unix `rm` prints nothing.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
#[expect(
    dead_code,
    reason = "the link, ACL and anchor commands build the other variants"
)]
pub enum Done {
    Deleted(FsPath),
    Unlinked(FsPath),
    AclCleared(FsPath),
    AnchorRemoved(FsPath),
}

impl Text for Done {
    fn text(&self, _out: &mut dyn Write) -> io::Result<()> {
        Ok(())
    }
}

/// A write's resulting entry (`put`, `edit`, `meta set`, `restore`): the full entry in
/// JSON, `<path> (version N)` in text.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub struct Written(pub EntryMeta);

impl Text for Written {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        match self.0.version {
            Some(version) => writeln!(out, "{} (version {version})", self.0.path),
            None => writeln!(out, "{} (version unknown)", self.0.path),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// What `printer` prints for `output`.
    pub(crate) fn printed(json: bool, output: &dyn Output) -> String {
        let mut out = Vec::new();
        Printer::new(json).render(output, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn api_error(code: ErrorCode, message: &str) -> anyhow::Error {
        let body = serde_json::json!({
            "code": code, "message": message, "request_id": "r1"
        });
        anyhow::Error::new(ClientError::Api {
            status: 404,
            error: Some(serde_json::from_value(body).unwrap()),
        })
    }

    fn rendered_error(json: bool, error: &anyhow::Error) -> String {
        let mut out = Vec::new();
        Printer::new(json).render_error(error, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn done_is_a_json_object_and_prints_nothing_as_text() {
        let done = Done::Deleted(FsPath::parse("/a.txt").unwrap());
        assert_eq!(printed(true, &done), "{\"deleted\":\"/a.txt\"}\n");
        assert_eq!(printed(false, &done), "");
    }

    #[test]
    fn a_server_error_prints_its_code_and_message() {
        let error = api_error(ErrorCode::NotFound, "no such file: /a");
        assert_eq!(
            rendered_error(false, &error),
            "not_found: no such file: /a\n"
        );
        let json: serde_json::Value = serde_json::from_str(&rendered_error(true, &error)).unwrap();
        assert_eq!(json["code"], "not_found");
        assert_eq!(json["request_id"], "r1");
    }

    #[test]
    fn a_client_error_is_json_with_the_client_error_code() {
        let error = anyhow::Error::new(ClientError::Timeout);
        let json: serde_json::Value = serde_json::from_str(&rendered_error(true, &error)).unwrap();
        assert_eq!(json["code"], CLIENT_ERROR_CODE);
        assert_eq!(json["message"], "request timed out");
        assert_eq!(rendered_error(false, &error), "error: request timed out\n");
    }

    #[test]
    fn a_write_shows_its_version_or_says_it_is_unknown() {
        let mut entry = EntryMeta::implicit_dir(FsPath::parse("/a.md").unwrap(), true);
        entry.version = Some(3);
        assert_eq!(
            printed(false, &Written(entry.clone())),
            "/a.md (version 3)\n"
        );
        entry.version = None;
        assert_eq!(printed(false, &Written(entry)), "/a.md (version unknown)\n");
    }
}
