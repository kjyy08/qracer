//! Line-delimited JSON frames with a size limit.

use qracer_core::protocol::MAX_FRAME_BYTES;
use qracer_core::{Error, ErrorCode};
use serde::Serialize;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// Reads one `\n`-terminated frame without the newline. `Ok(None)` at end of
/// stream. A frame longer than `max` fails with `output_limit` without
/// buffering the rest.
pub async fn read_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> Result<Option<Vec<u8>>, Error> {
    let mut frame = Vec::new();
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|e| Error::new(ErrorCode::DaemonUnavailable, format!("read failed: {e}")))?;
        if available.is_empty() {
            return if frame.is_empty() {
                Ok(None)
            } else {
                Err(Error::new(
                    ErrorCode::DaemonUnavailable,
                    "connection closed in the middle of a frame",
                ))
            };
        }
        let (chunk, done) = match available.iter().position(|b| *b == b'\n') {
            Some(index) => (&available[..index], Some(index + 1)),
            None => (available, None),
        };
        if frame.len() + chunk.len() > max {
            return Err(Error::new(
                ErrorCode::OutputLimit,
                format!("frame exceeds {max} bytes"),
            ));
        }
        frame.extend_from_slice(chunk);
        match done {
            Some(consumed) => {
                reader.consume(consumed);
                return Ok(Some(frame));
            }
            None => {
                let consumed = available.len();
                reader.consume(consumed);
            }
        }
    }
}

/// Writes `value` as one JSON line and flushes.
pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> Result<(), Error> {
    let mut line = serde_json::to_vec(value)
        .map_err(|e| Error::adapter_failed(format!("cannot encode frame: {e}")))?;
    if line.len() > MAX_FRAME_BYTES {
        return Err(Error::new(
            ErrorCode::OutputLimit,
            format!("frame exceeds {MAX_FRAME_BYTES} bytes"),
        ));
    }
    line.push(b'\n');
    writer
        .write_all(&line)
        .await
        .map_err(|e| Error::new(ErrorCode::DaemonUnavailable, format!("write failed: {e}")))?;
    writer
        .flush()
        .await
        .map_err(|e| Error::new(ErrorCode::DaemonUnavailable, format!("write failed: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn reads_frames_and_enforces_limit() {
        let data: &[u8] = b"{\"a\":1}\n{\"b\":2}\npartial";
        let mut reader = BufReader::with_capacity(4, data);
        assert_eq!(
            read_frame(&mut reader, 64).await.unwrap().unwrap(),
            b"{\"a\":1}"
        );
        assert_eq!(
            read_frame(&mut reader, 64).await.unwrap().unwrap(),
            b"{\"b\":2}"
        );
        assert!(read_frame(&mut reader, 64).await.is_err());

        let big = [b'x'; 100];
        let mut reader = BufReader::with_capacity(8, &big[..]);
        let error = read_frame(&mut reader, 50).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::OutputLimit);

        let mut reader = BufReader::new(&b""[..]);
        assert!(read_frame(&mut reader, 10).await.unwrap().is_none());
    }
}
