//! Captures what `tracing` events print, so a test can assert on a log line. Mirrors the
//! lib's `log_capture`, which integration tests cannot see.

use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};

use tracing_subscriber::fmt::MakeWriter;

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Buffer {
    type Writer = Buffer;

    fn make_writer(&'a self) -> Buffer {
        self.clone()
    }
}

pub struct Logs(Buffer);

impl Logs {
    pub fn text(&self) -> String {
        String::from_utf8(
            self.0
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
        .expect("log output is UTF-8")
    }
}

/// Prints every event (down to DEBUG) into memory until the guard drops. The guard covers
/// this thread, so it holds across awaits only on a single-threaded runtime
/// (`#[tokio::test]`).
pub fn capture() -> (tracing::subscriber::DefaultGuard, Logs) {
    let buffer = Buffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buffer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .finish();
    (tracing::subscriber::set_default(subscriber), Logs(buffer))
}
