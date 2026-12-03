// SPDX-License-Identifier: GPL-3.0-or-later

//! Newline-delimited JSON framing with a hard size limit.

use tokio::io::{AsyncRead, AsyncReadExt};

use crate::error::BridgeError;

/// The largest protocol frame accepted from the bridge, 16 MiB.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Reads newline-delimited frames, rejecting anything larger than [`MAX_FRAME_BYTES`].
pub(crate) struct FrameReader<R> {
    inner: R,
    buffer: Vec<u8>,
    scanned: usize,
}

impl<R> FrameReader<R>
where
    R: AsyncRead + Unpin,
{
    /// Wraps an async byte stream.
    pub(crate) fn new(inner: R) -> Self {
        Self {
            inner,
            buffer: Vec::with_capacity(4096),
            scanned: 0,
        }
    }

    /// Reads the next frame without its trailing newline.
    pub(crate) async fn next_frame(&mut self) -> Result<Vec<u8>, BridgeError> {
        loop {
            if let Some(found) = self.buffer[self.scanned..]
                .iter()
                .position(|&byte| byte == b'\n')
            {
                let position = self.scanned + found;
                let mut frame: Vec<u8> = self.buffer.drain(..=position).collect();
                self.scanned = 0;
                frame.pop();
                if frame.last() == Some(&b'\r') {
                    frame.pop();
                }
                if frame.len() > MAX_FRAME_BYTES {
                    return Err(BridgeError::Protocol(format!(
                        "frame exceeds the {MAX_FRAME_BYTES} byte limit"
                    )));
                }
                return Ok(frame);
            }

            self.scanned = self.buffer.len();
            if self.buffer.len() > MAX_FRAME_BYTES {
                return Err(BridgeError::Protocol(format!(
                    "frame exceeds the {MAX_FRAME_BYTES} byte limit"
                )));
            }

            let mut chunk = [0u8; 8192];
            let read = self.inner.read(&mut chunk).await.map_err(|error| {
                BridgeError::Protocol(format!("could not read bridge frame: {error}"))
            })?;
            if read == 0 {
                return Err(if self.buffer.is_empty() {
                    BridgeError::Disconnected
                } else {
                    BridgeError::Protocol("frame ended without a newline".to_owned())
                });
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncWriteExt, duplex};

    #[tokio::test]
    async fn reads_frames_separated_by_newlines() {
        let (mut write, read) = duplex(4096);
        write.write_all(b"{\"id\":1}\n{\"id\":2}\n").await.unwrap();
        drop(write);
        let mut reader = FrameReader::new(read);

        assert_eq!(reader.next_frame().await.unwrap(), b"{\"id\":1}");
        assert_eq!(reader.next_frame().await.unwrap(), b"{\"id\":2}");
    }

    #[tokio::test]
    async fn rejects_a_frame_larger_than_the_cap() {
        let (mut write, read) = duplex(256 * 1024);
        let write_task = tokio::spawn(async move {
            let oversized = vec![b'x'; MAX_FRAME_BYTES + 1];
            let _ = write.write_all(&oversized).await;
        });
        let mut reader = FrameReader::new(read);

        assert!(matches!(
            reader.next_frame().await,
            Err(BridgeError::Protocol(_))
        ));
        write_task.abort();
    }

    #[tokio::test]
    async fn rejects_a_frame_closed_without_a_newline() {
        let (mut write, read) = duplex(4096);
        write.write_all(b"{\"id\":1}").await.unwrap();
        drop(write);
        let mut reader = FrameReader::new(read);

        assert!(matches!(
            reader.next_frame().await,
            Err(BridgeError::Protocol(_))
        ));
    }
}
