//! How API commands print. A command builds a value and hands it to the `Printer`; the
//! printer alone reads `--json`, so a command sends the same requests in both modes.

use std::fmt::{self, Write as _};
use std::io::{self, Write};

use mindmount_client::{ClientError, UnrecognizedError};
use mindmount_proto::api::TruncatedReason;
use mindmount_proto::error::ApiError;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use serde::Serialize;

/// The human form of a command's result: one record per line, tab-separated fields.
pub trait Text {
    fn text(&self, out: &mut dyn Write) -> io::Result<()>;

    /// Lines about the result that are not part of it (cut short, more pages). The printer
    /// writes them to stderr, so a pipe of the result stays clean; `--json` has the same facts
    /// as fields.
    fn notices(&self) -> Vec<String> {
        Vec::new()
    }
}

/// A name or path as text output prints it: a control character becomes its escape (`\n`,
/// `\u{1b}`), so one record stays one line and a name cannot drive the terminal. `--json` has
/// the exact name. Other text, a backslash or non-ASCII letters included, is unchanged.
pub struct Escaped<'a>(pub &'a str);

impl fmt::Display for Escaped<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for character in self.0.chars() {
            if character.is_control() {
                write!(formatter, "{}", character.escape_default())?;
            } else {
                formatter.write_char(character)?;
            }
        }
        Ok(())
    }
}

/// A printable result. Implemented for every `Serialize + Text` type; commands pass
/// `&dyn Output` (`Serialize` itself is not object-safe).
pub trait Output {
    fn write_json(&self, out: &mut dyn Write) -> io::Result<()>;
    fn write_text(&self, out: &mut dyn Write) -> io::Result<()>;
    fn notices(&self) -> Vec<String>;
}

impl<T: Serialize + Text> Output for T {
    fn write_json(&self, out: &mut dyn Write) -> io::Result<()> {
        json_line(self, out)
    }

    fn write_text(&self, out: &mut dyn Write) -> io::Result<()> {
        self.text(out)
    }

    fn notices(&self) -> Vec<String> {
        Text::notices(self)
    }
}

/// `value` as one line of JSON.
fn json_line<T: Serialize + ?Sized>(value: &T, out: &mut dyn Write) -> io::Result<()> {
    serde_json::to_writer(&mut *out, value)?;
    writeln!(out)
}

pub struct Printer {
    json: bool,
}

impl Printer {
    pub fn new(json: bool) -> Self {
        Self { json }
    }

    pub fn is_json(&self) -> bool {
        self.json
    }

    pub fn print(&self, output: &dyn Output) -> anyhow::Result<()> {
        self.render(output, &mut io::stdout().lock())
            .map_err(stdout_error)?;
        self.render_notices(output, &mut io::stderr().lock())?;
        Ok(())
    }

    /// Prints `value` as JSON, for a command with no text form of its result: `cat` streams
    /// the bytes in text mode and calls this only with `--json`.
    pub fn print_json<T: Serialize>(&self, value: &T) -> anyhow::Result<()> {
        json_line(value, &mut io::stdout().lock()).map_err(stdout_error)
    }

    fn render(&self, output: &dyn Output, out: &mut dyn Write) -> io::Result<()> {
        if self.json {
            output.write_json(out)
        } else {
            output.write_text(out)
        }
    }

    /// Text mode only: in `--json` the notices' facts are fields of the document.
    fn render_notices(&self, output: &dyn Output, err: &mut dyn Write) -> io::Result<()> {
        if self.json {
            return Ok(());
        }
        for notice in output.notices() {
            writeln!(err, "{notice}")?;
        }
        Ok(())
    }

    /// Writes `error` to stderr: the server's `code: message`, or its `ApiError` JSON.
    pub fn error(&self, error: &anyhow::Error) {
        let mut err = io::stderr().lock();
        // Nothing useful is left to do if stderr itself fails.
        let _ = self.render_error(error, &mut err);
    }

    fn render_error(&self, error: &anyhow::Error, out: &mut dyn Write) -> io::Result<()> {
        let server_error = match error.downcast_ref::<ClientError>() {
            Some(ClientError::Api {
                error: Some(api), ..
            }) => Some(ServerError::Known(api)),
            Some(ClientError::Api {
                unrecognized: Some(unrecognized),
                ..
            }) => Some(ServerError::Unrecognized(unrecognized)),
            _ => None,
        };
        match (self.json, server_error) {
            (true, Some(server_error)) => {
                serde_json::to_writer(&mut *out, &server_error)?;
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
            (false, Some(ServerError::Known(api))) => {
                writeln!(out, "{}: {}", api.code, api.message)
            }
            (false, Some(ServerError::Unrecognized(other))) => {
                writeln!(out, "{}: {}", other.code, other.message)
            }
            (false, None) => writeln!(out, "error: {error:#}"),
        }
    }
}

/// An error body the server sent: one this client's `ApiError` reads, or one with a code it
/// does not know.
#[derive(Serialize)]
#[serde(untagged)]
enum ServerError<'a> {
    Known(&'a ApiError),
    Unrecognized(&'a UnrecognizedError),
}

/// The `code` of an error that did not come from the server (connection, timeout, I/O).
const CLIENT_ERROR_CODE: &str = "client_error";

/// The notice of a search or walk that the server cut short.
pub fn truncated_notice(reason: TruncatedReason) -> String {
    format!("results truncated: {reason}")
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

/// `diff` found a difference: exit 1, nothing more to print.
#[derive(Debug)]
pub struct Differs;

impl std::fmt::Display for Differs {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the files differ")
    }
}

impl std::error::Error for Differs {}

/// Stdout was closed by its reader (`mindmount ls / | head -1`). Like Unix tools, the command
/// stops there and exits 0 without a message. Only stdout counts: a failed stderr write stays
/// an error.
#[derive(Debug)]
pub struct StdoutClosed;

impl std::fmt::Display for StdoutClosed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("stdout was closed")
    }
}

impl std::error::Error for StdoutClosed {}

/// The error of a stdout write, with a closed pipe turned into `StdoutClosed`.
pub fn stdout_error(error: io::Error) -> anyhow::Error {
    if error.kind() == io::ErrorKind::BrokenPipe {
        return StdoutClosed.into();
    }
    error.into()
}

/// The result of a route that answers with no body, so `--json` still prints a document:
/// `{"deleted": "/a.txt"}`. The text form is empty, as Unix `rm` prints nothing.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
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

/// A write's resulting entry (`put`, `edit`, `meta set`): the full entry in
/// JSON, `<path> (version N)` in text.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub struct Written(pub EntryMeta);

impl Text for Written {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        match self.0.version {
            Some(version) => writeln!(out, "{} (version {version})", Escaped(self.0.path.as_str())),
            None => writeln!(out, "{} (version unknown)", Escaped(self.0.path.as_str())),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use mindmount_proto::error::ErrorCode;
    use mindmount_proto::ids::Version;
    use serde::de::DeserializeOwned;
    use serde_json::json;

    use super::*;

    pub(crate) const ID_1: &str = "00000000-0000-0000-0000-000000000001";
    pub(crate) const ID_2: &str = "00000000-0000-0000-0000-000000000002";

    /// What `printer` prints for `output`.
    pub(crate) fn printed(json: bool, output: &dyn Output) -> String {
        let mut out = Vec::new();
        Printer::new(json).render(output, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    /// What `--json` prints for `output`, parsed.
    pub(crate) fn printed_json(output: &dyn Output) -> serde_json::Value {
        serde_json::from_str(&printed(true, output)).unwrap()
    }

    /// What `printer` writes to stderr for `output`, after the result.
    pub(crate) fn noticed(json: bool, output: &dyn Output) -> String {
        let mut err = Vec::new();
        Printer::new(json).render_notices(output, &mut err).unwrap();
        String::from_utf8(err).unwrap()
    }

    /// Reads `wire` as `T` and asserts `--json` prints exactly `wire` again, so a renamed,
    /// added or dropped field of `command`'s output fails.
    pub(crate) fn assert_json_round_trip<T>(command: &str, wire: serde_json::Value)
    where
        T: DeserializeOwned + Serialize + Text,
    {
        let value: T = serde_json::from_value(wire.clone())
            .unwrap_or_else(|error| panic!("{command}: {error}"));
        assert_eq!(printed_json(&value), wire, "{command}");
    }

    /// An entry with every field set, as `stat` and every write return it.
    pub(crate) fn entry_wire() -> serde_json::Value {
        json!({
            "path": "/w/a.md",
            "name": "a.md",
            "kind": "file",
            "implicit": false,
            "node_id": ID_1,
            "size_bytes": 5,
            "media_type": "text/markdown",
            "version": 3,
            "etag": format!("\"{ID_1}:3\""),
            "content_hash": "ab12",
            "created_at": "2026-01-02T03:04:05Z",
            "created_by": "ann",
            "modified_at": "2026-01-02T04:05:06Z",
            "modified_by": "bob",
            "can_write": true,
            "acl_id": ID_2,
            "link_target": null,
            "traverse": null,
            "executable": null,
            "metadata": {"owner": "bob"}
        })
    }

    fn api_error(code: ErrorCode, message: &str) -> anyhow::Error {
        let body = serde_json::json!({
            "code": code, "message": message, "request_id": "r1"
        });
        anyhow::Error::new(ClientError::Api {
            status: 404,
            error: Some(serde_json::from_value(body).unwrap()),
            unrecognized: None,
        })
    }

    #[test]
    fn an_unrecognized_error_prints_its_code_and_message() {
        let error = anyhow::Error::new(ClientError::Api {
            status: 409,
            error: None,
            unrecognized: Some(Box::new(UnrecognizedError {
                code: "brand_new_code".into(),
                message: "the newer reason".into(),
                request_id: Some("r1".into()),
            })),
        });
        assert_eq!(
            rendered_error(false, &error),
            "brand_new_code: the newer reason\n"
        );
        let json: serde_json::Value = serde_json::from_str(&rendered_error(true, &error)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "code": "brand_new_code", "message": "the newer reason", "request_id": "r1"
            })
        );
    }

    fn rendered_error(json: bool, error: &anyhow::Error) -> String {
        let mut out = Vec::new();
        Printer::new(json).render_error(error, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn control_characters_are_escaped_and_other_text_is_not() {
        assert_eq!(
            Escaped("a\nb\tc\u{1b}[31m").to_string(),
            "a\\nb\\tc\\u{1b}[31m"
        );
        assert_eq!(Escaped("caf\u{e9} a\\b").to_string(), "caf\u{e9} a\\b");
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
        entry.version = Some(Version::new(3));
        assert_eq!(
            printed(false, &Written(entry.clone())),
            "/a.md (version 3)\n"
        );
        entry.version = None;
        assert_eq!(printed(false, &Written(entry)), "/a.md (version unknown)\n");
    }

    #[test]
    fn done_and_written_keep_their_json_contract() {
        let path = |raw: &str| FsPath::parse(raw).unwrap();
        let cases = [
            (
                "rm",
                Done::Deleted(path("/a.md")),
                json!({"deleted": "/a.md"}),
            ),
            (
                "ln -d",
                Done::Unlinked(path("/l")),
                json!({"unlinked": "/l"}),
            ),
            (
                "acl clear",
                Done::AclCleared(path("/s")),
                json!({"acl_cleared": "/s"}),
            ),
            (
                "anchor rm",
                Done::AnchorRemoved(path("/n")),
                json!({"anchor_removed": "/n"}),
            ),
        ];
        for (command, done, expected) in cases {
            assert_eq!(printed_json(&done), expected, "{command}");
        }
        let entry: EntryMeta = serde_json::from_value(entry_wire()).unwrap();
        assert_eq!(
            printed_json(&Written(entry)),
            entry_wire(),
            "put, edit and meta set print the whole entry"
        );
    }

    #[test]
    fn a_truncation_notice_names_the_reason_as_the_wire_does() {
        let cases = [
            (TruncatedReason::Time, "time"),
            (TruncatedReason::Bytes, "bytes"),
            (TruncatedReason::Scopes, "scopes"),
            (TruncatedReason::Limit, "limit"),
        ];
        for (reason, name) in cases {
            assert_eq!(
                truncated_notice(reason),
                format!("results truncated: {name}")
            );
        }
    }
}
