//! `mindmount hash`: the content hash of local files, as the server computes it, so a local
//! file can be compared with a stored one (`content_hash`) without downloading it.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::Args;
use mindmount_proto::content_hash::{ContentHash, ContentHasher};

use crate::commands::STDIN_MARKER;

/// Bytes read at a time; the hasher keeps one block's state, not the file.
const READ_CHUNK_BYTES: usize = 1 << 20;

#[derive(Args)]
pub struct HashArgs {
    /// Local files; `-` reads standard input.
    #[arg(required = true)]
    files: Vec<PathBuf>,
}

impl HashArgs {
    /// Prints `<hash>  <file>` per file, the `sha256sum` layout. A file that cannot be read
    /// is reported and the rest are still hashed; the command then fails.
    pub fn run(self) -> anyhow::Result<()> {
        let mut out = io::stdout().lock();
        let mut unreadable = 0;
        for file in &self.files {
            let hashed = if file.as_os_str() == STDIN_MARKER {
                hash_reader(io::stdin().lock())
            } else {
                hash_file(file)
            };
            match hashed {
                Ok(hash) => writeln!(out, "{hash}  {}", file.display())?,
                Err(error) => {
                    unreadable += 1;
                    eprintln!("mindmount hash: {}: {error:#}", file.display());
                }
            }
        }
        if unreadable > 0 {
            bail!("{unreadable} file(s) could not be read");
        }
        Ok(())
    }
}

/// The content hash of the local file at `path`.
fn hash_file(path: &Path) -> anyhow::Result<ContentHash> {
    let file = File::open(path).context("cannot open")?;
    hash_reader(file).context("cannot read")
}

pub fn hash_reader(mut reader: impl Read) -> anyhow::Result<ContentHash> {
    let mut hasher = ContentHasher::new();
    let mut chunk = vec![0u8; READ_CHUNK_BYTES];
    loop {
        let read = match reader.read(&mut chunk) {
            Ok(0) => return Ok(hasher.finish().0),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        hasher.update(&chunk[..read]);
    }
}
