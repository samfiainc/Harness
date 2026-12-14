use std::io;

use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Allocation and framing limits for an LSP byte stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FramingLimits {
    pub max_header_bytes: usize,
    pub max_message_bytes: usize,
}

#[derive(Debug, Error)]
pub enum FramingError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("LSP headers exceed the {limit}-byte limit")]
    HeaderTooLarge { limit: usize },
    #[error("LSP header is not valid UTF-8")]
    InvalidHeaderEncoding(#[from] std::str::Utf8Error),
    #[error("malformed LSP header: {0}")]
    MalformedHeader(String),
    #[error("missing Content-Length header")]
    MissingContentLength,
    #[error("duplicate Content-Length header")]
    DuplicateContentLength,
    #[error("invalid Content-Length header: {0}")]
    InvalidContentLength(String),
    #[error("LSP message is {length} bytes, exceeding the {limit}-byte limit")]
    MessageTooLarge { length: usize, limit: usize },
}

/// Read one LSP frame, returning `None` only for EOF before a new header.
pub async fn read_frame<R>(
    reader: &mut R,
    limits: FramingLimits,
) -> Result<Option<Vec<u8>>, FramingError>
where
    R: AsyncRead + Unpin,
{
    let mut header_bytes: usize = 0;
    let mut content_length = None;

    loop {
        let Some(line) = read_header_line(reader, limits.max_header_bytes).await? else {
            return if header_bytes == 0 && content_length.is_none() {
                Ok(None)
            } else {
                Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated LSP headers").into())
            };
        };

        // Include the line ending in the budget. Counting CRLF for LF-only peers
        // is conservative and keeps the total read strictly bounded.
        header_bytes = header_bytes.saturating_add(line.len().saturating_add(2));
        if header_bytes > limits.max_header_bytes {
            return Err(FramingError::HeaderTooLarge { limit: limits.max_header_bytes });
        }

        if line.is_empty() {
            break;
        }

        let line = std::str::from_utf8(&line)?;
        let (name, value) =
            line.split_once(':').ok_or_else(|| FramingError::MalformedHeader(line.to_owned()))?;
        if name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err(FramingError::DuplicateContentLength);
            }
            let value = value.trim();
            let length = value
                .parse::<usize>()
                .map_err(|_| FramingError::InvalidContentLength(value.to_owned()))?;
            content_length = Some(length);
        }
    }

    let length = content_length.ok_or(FramingError::MissingContentLength)?;
    if length > limits.max_message_bytes {
        return Err(FramingError::MessageTooLarge { length, limit: limits.max_message_bytes });
    }

    let mut body = vec![0; length];
    reader.read_exact(&mut body).await?;
    Ok(Some(body))
}

pub async fn write_frame<W>(
    writer: &mut W,
    body: &[u8],
    limits: FramingLimits,
) -> Result<(), FramingError>
where
    W: AsyncWrite + Unpin,
{
    if body.len() > limits.max_message_bytes {
        return Err(FramingError::MessageTooLarge {
            length: body.len(),
            limit: limits.max_message_bytes,
        });
    }

    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await?;
    Ok(())
}

/// Read a header line without allowing a peer to grow the allocation past `limit`.
async fn read_header_line<R>(reader: &mut R, limit: usize) -> Result<Option<Vec<u8>>, FramingError>
where
    R: AsyncRead + Unpin,
{
    let mut line = Vec::new();
    loop {
        let mut byte = [0];
        match reader.read(&mut byte).await {
            Ok(0) if line.is_empty() => return Ok(None),
            Ok(0) => {
                return Err(
                    io::Error::new(io::ErrorKind::UnexpectedEof, "truncated LSP header").into()
                );
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }

        if byte[0] == b'\n' {
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(Some(line));
        }

        if line.len() == limit {
            return Err(FramingError::HeaderTooLarge { limit });
        }
        line.push(byte[0]);
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncWriteExt, duplex};

    use super::*;

    const LIMITS: FramingLimits = FramingLimits { max_header_bytes: 128, max_message_bytes: 64 };

    #[tokio::test]
    async fn reads_fragmented_frames_and_ignores_content_type() {
        let (mut writer, mut reader) = duplex(128);
        let body = br#"{"jsonrpc":"2.0"}"#;
        let frame = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );

        let write = tokio::spawn(async move {
            for byte in frame.as_bytes().iter().chain(body) {
                writer.write_all(&[*byte]).await.unwrap();
            }
        });

        assert_eq!(read_frame(&mut reader, LIMITS).await.unwrap(), Some(body.to_vec()));
        write.await.unwrap();
    }

    #[tokio::test]
    async fn reads_consecutive_frames_and_clean_eof() {
        let (mut writer, mut reader) = duplex(128);
        write_frame(&mut writer, b"first", LIMITS).await.unwrap();
        write_frame(&mut writer, b"second", LIMITS).await.unwrap();
        drop(writer);

        assert_eq!(read_frame(&mut reader, LIMITS).await.unwrap(), Some(b"first".to_vec()));
        assert_eq!(read_frame(&mut reader, LIMITS).await.unwrap(), Some(b"second".to_vec()));
        assert_eq!(read_frame(&mut reader, LIMITS).await.unwrap(), None);
    }

    #[tokio::test]
    async fn rejects_oversized_body_before_allocating_it() {
        let (mut writer, mut reader) = duplex(128);
        writer.write_all(b"Content-Length: 65\r\n\r\n").await.unwrap();

        let error = read_frame(&mut reader, LIMITS).await.unwrap_err();
        assert!(matches!(error, FramingError::MessageTooLarge { length: 65, limit: 64 }));
    }

    #[tokio::test]
    async fn rejects_unbounded_headers() {
        let (mut writer, mut reader) = duplex(256);
        writer.write_all(b"X-Ignore: ").await.unwrap();
        writer.write_all(&[b'a'; 129]).await.unwrap();

        let error = read_frame(&mut reader, LIMITS).await.unwrap_err();
        assert!(matches!(error, FramingError::HeaderTooLarge { limit: 128 }));
    }

    #[tokio::test]
    async fn rejects_missing_and_duplicate_content_lengths() {
        let (mut writer, mut reader) = duplex(128);
        writer.write_all(b"Content-Type: text/plain\r\n\r\n").await.unwrap();
        assert!(matches!(
            read_frame(&mut reader, LIMITS).await.unwrap_err(),
            FramingError::MissingContentLength
        ));

        let (mut writer, mut reader) = duplex(128);
        writer.write_all(b"Content-Length: 1\r\nContent-Length: 1\r\n\r\n").await.unwrap();
        assert!(matches!(
            read_frame(&mut reader, LIMITS).await.unwrap_err(),
            FramingError::DuplicateContentLength
        ));
    }

    #[tokio::test]
    async fn rejects_oversized_outgoing_messages() {
        let (mut writer, _reader) = duplex(128);
        let error = write_frame(&mut writer, &[0; 65], LIMITS).await.unwrap_err();
        assert!(matches!(error, FramingError::MessageTooLarge { length: 65, limit: 64 }));
    }
}
