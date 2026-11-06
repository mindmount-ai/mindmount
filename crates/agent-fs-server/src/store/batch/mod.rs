mod lookup;
mod read;
mod write;

pub use lookup::lookup;
pub use read::read_batch;
pub use write::write_batch;

use crate::error::{AppError, AppResult};

/// The newline that ends every NDJSON line.
const LINE_TERMINATOR_BYTES: usize = 1;

/// Counts the bytes written to it, to size a line without building it.
#[derive(Default)]
struct ByteCount(usize);

impl std::io::Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The bytes `line` takes in the NDJSON response, newline included.
pub(crate) fn line_bytes<T: serde::Serialize>(line: &T) -> AppResult<usize> {
    let mut count = ByteCount::default();
    serde_json::to_writer(&mut count, line)
        .map_err(|error| AppError::internal(error.to_string()))?;
    Ok(count.0 + LINE_TERMINATOR_BYTES)
}
