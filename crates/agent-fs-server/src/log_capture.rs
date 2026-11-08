//! Captures what `tracing` events print, so a test can assert on a log line.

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

/// A subscriber that prints every event (down to DEBUG) into `buffer`.
fn subscriber(buffer: &Buffer) -> impl tracing::Subscriber + Send + Sync + 'static {
    tracing_subscriber::fmt()
        .with_writer(buffer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .finish()
}

fn text(buffer: &Buffer) -> String {
    String::from_utf8(
        buffer
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
    )
    .expect("log output is UTF-8")
}

/// Runs `body` with a subscriber that prints every event (down to DEBUG) into memory, and
/// returns what `body` returned and the printed text. Covers only this thread, so use it
/// around synchronous code.
pub fn capture_logs<T>(body: impl FnOnce() -> T) -> (T, String) {
    let buffer = Buffer::default();
    let result = tracing::subscriber::with_default(subscriber(&buffer), body);
    (result, text(&buffer))
}

/// As `capture_logs`, around a future. Covers this thread, so run the test on the default
/// single-threaded `#[tokio::test]` runtime.
pub async fn capture_logs_async<T>(body: impl Future<Output = T>) -> (T, String) {
    let buffer = Buffer::default();
    let _guard = tracing::subscriber::set_default(subscriber(&buffer));
    let result = body.await;
    (result, text(&buffer))
}
