//! `cat`: one `GET` per path. Text mode streams the bytes, as Unix `cat`; `--json` prints
//! what each `GET` returned. A failing path is reported and the others are still printed.

use std::io::{self, Write};

use agent_fs_client::Client;
use agent_fs_client::reqwest::Response;
use agent_fs_client::reqwest::header::{CONTENT_TYPE, ETAG};
use agent_fs_proto::path::FsPath;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures::StreamExt;
use serde::Serialize;

use crate::output::{Printer, Reported, Text};

/// One file as `cat --json` prints it: only what the `GET` itself returned, so every field
/// describes exactly the bytes read. The full entry is `stat`'s job.
#[derive(Debug, Serialize)]
pub struct CatFile {
    pub path: FsPath,
    pub etag: Option<String>,
    pub media_type: Option<String>,
    pub size_bytes: u64,
    #[serde(flatten)]
    pub content: Content,
}

/// UTF-8 text as a JSON string; anything else as base64, since JSON cannot hold raw bytes.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Content {
    Content(String),
    ContentBase64(String),
}

impl CatFile {
    pub fn new(
        path: FsPath,
        etag: Option<String>,
        media_type: Option<String>,
        bytes: &[u8],
    ) -> Self {
        let content = match std::str::from_utf8(bytes) {
            Ok(text) => Content::Content(text.to_owned()),
            Err(_) => Content::ContentBase64(BASE64.encode(bytes)),
        };
        Self {
            path,
            etag,
            media_type,
            size_bytes: bytes.len() as u64,
            content,
        }
    }

    async fn read(path: FsPath, response: Response) -> anyhow::Result<Self> {
        let header = |name| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        let etag = header(ETAG);
        let media_type = header(CONTENT_TYPE);
        let bytes = response.bytes().await?;
        Ok(Self::new(path, etag, media_type, &bytes))
    }
}

impl Text for CatFile {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        match &self.content {
            Content::Content(text) => out.write_all(text.as_bytes()),
            Content::ContentBase64(encoded) => writeln!(out, "{encoded}"),
        }
    }
}

impl Text for Vec<CatFile> {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        self.iter().try_for_each(|file| file.text(out))
    }
}

pub async fn cat(
    client: &Client,
    printer: &Printer,
    paths: Vec<FsPath>,
    at: Option<i64>,
) -> anyhow::Result<()> {
    let requested = paths.len();
    let mut read = Vec::new();
    let mut failed = false;
    for path in paths {
        let response = match at {
            Some(change_id) => client.read_at(&path, change_id).await,
            None => client.read_response(&path).await,
        };
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                printer.error(&error.into());
                failed = true;
                continue;
            }
        };
        // A body that fails mid-read is a failing path like any other; in text mode the
        // bytes already streamed stay on stdout, as with Unix `cat`.
        let body = if printer.is_json() {
            CatFile::read(path, response)
                .await
                .map(|file| read.push(file))
        } else {
            stream_to_stdout(response).await
        };
        if let Err(error) = body {
            printer.error(&error);
            failed = true;
        }
    }
    if printer.is_json() {
        match (requested, read.pop()) {
            (1, Some(only)) => printer.print(&only)?,
            (1, None) => {}
            (_, last) => {
                read.extend(last);
                printer.print(&read)?;
            }
        }
    }
    if failed {
        return Err(Reported.into());
    }
    Ok(())
}

async fn stream_to_stdout(response: Response) -> anyhow::Result<()> {
    let mut stream = response.bytes_stream();
    let mut out = io::stdout().lock();
    while let Some(chunk) = stream.next().await {
        out.write_all(&chunk?)?;
    }
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path() -> FsPath {
        FsPath::parse("/a.txt").unwrap()
    }

    #[test]
    fn text_content_is_a_string() {
        let file = CatFile::new(
            path(),
            Some("\"e1\"".into()),
            Some("text/plain".into()),
            b"hi\n",
        );
        let json = serde_json::to_value(&file).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "path": "/a.txt", "etag": "\"e1\"", "media_type": "text/plain",
                "size_bytes": 3, "content": "hi\n"
            })
        );
    }

    #[test]
    fn non_utf8_content_is_base64() {
        let file = CatFile::new(path(), None, None, &[0xff, 0x00]);
        assert_eq!(
            serde_json::to_value(&file).unwrap(),
            serde_json::json!({
                "path": "/a.txt", "etag": null, "media_type": null,
                "size_bytes": 2, "content_base64": "/wA="
            })
        );
    }

    #[test]
    fn several_files_are_a_json_array() {
        let files = vec![
            CatFile::new(path(), None, None, b"a"),
            CatFile::new(FsPath::parse("/b.bin").unwrap(), None, None, &[0xff]),
        ];
        assert_eq!(
            crate::output::tests::printed_json(&files),
            serde_json::json!([
                {"path": "/a.txt", "etag": null, "media_type": null, "size_bytes": 1,
                 "content": "a"},
                {"path": "/b.bin", "etag": null, "media_type": null, "size_bytes": 1,
                 "content_base64": "/w=="}
            ])
        );
    }
}
