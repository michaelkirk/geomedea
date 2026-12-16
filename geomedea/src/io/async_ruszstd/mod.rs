use std::any::type_name;
use std::fmt::{Debug, Formatter};
use std::io::{Error, ErrorKind, Read, Result};
use std::pin::Pin;
use std::task::{ready, Context, Poll};

use ruzstd::decoding::FrameDecoder;

use crate::asyncio::{AsyncBufRead, AsyncRead, BufReader};

/// Decompresses a single zstd frame as it's read.
pub struct MyRuzstdDecoder<R> {
    reader: BufReader<R>,
    frame: FrameBuffer,
}

impl<R> Debug for MyRuzstdDecoder<R> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", type_name::<Self>())
    }
}

impl<R: AsyncRead + Unpin> MyRuzstdDecoder<R> {
    pub fn new(reader: R, frame_decoder: FrameDecoder) -> Self {
        Self {
            reader: BufReader::new(reader),
            frame: FrameBuffer::new(frame_decoder),
        }
    }

    pub fn get_ref(&self) -> &R {
        self.reader.get_ref()
    }

    pub fn into_inner(self) -> R {
        self.reader.into_inner()
    }

    fn poll_decode(&mut self, cx: &mut Context<'_>, output: &mut [u8]) -> Poll<Result<usize>> {
        loop {
            let written = self.frame.decode(output)?;
            if written > 0 || output.is_empty() || self.frame.is_finished() {
                return Poll::Ready(Ok(written));
            }

            let input = ready!(Pin::new(&mut self.reader).poll_fill_buf(cx))?;
            if input.is_empty() {
                return Poll::Ready(Err(ErrorKind::UnexpectedEof.into()));
            }
            let input_len = input.len();
            self.frame.compressed.extend_from_slice(input);
            Pin::new(&mut self.reader).consume(input_len);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<R: AsyncRead + Unpin> AsyncRead for MyRuzstdDecoder<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<Result<()>> {
        let written = ready!(self.poll_decode(cx, buf.initialize_unfilled()))?;
        buf.advance(written);
        Poll::Ready(Ok(()))
    }
}

#[cfg(target_arch = "wasm32")]
impl<R: AsyncRead + Unpin> AsyncRead for MyRuzstdDecoder<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<Result<usize>> {
        self.poll_decode(cx, buf)
    }
}

struct FrameBuffer {
    decoder: FrameDecoder,
    compressed: Vec<u8>,
    frame_started: bool,
}

/// Magic number plus the largest possible frame header.
const MAX_FRAME_HEADER_LEN: usize = 4 + 14;

impl FrameBuffer {
    fn new(decoder: FrameDecoder) -> Self {
        Self {
            decoder,
            compressed: Vec::new(),
            frame_started: false,
        }
    }

    fn is_finished(&self) -> bool {
        self.frame_started && self.decoder.is_finished()
    }

    fn decode(&mut self, output: &mut [u8]) -> Result<usize> {
        // The frame header may arrive split across reads, but ruzstd needs all of it at once.
        if !self.frame_started {
            let mut source = self.compressed.as_slice();
            match self.decoder.init(&mut source) {
                Ok(()) => {
                    let header_len = self.compressed.len() - source.len();
                    self.compressed.drain(..header_len);
                    self.frame_started = true;
                }
                Err(_) if self.compressed.len() < MAX_FRAME_HEADER_LEN => return Ok(0),
                Err(e) => return Err(Error::other(e.to_string())),
            }
        }

        if self.decoder.is_finished() {
            return self.decoder.read(output);
        }

        let (bytes_read, bytes_written) = self
            .decoder
            .decode_from_to(&self.compressed, output)
            .map_err(|e| Error::other(e.to_string()))?;
        self.compressed.drain(..bytes_read);
        Ok(bytes_written)
    }
}

#[cfg(test)]
#[cfg(feature = "writer")]
mod tests {
    use super::*;
    use crate::asyncio::AsyncReadExt;

    #[tokio::test]
    async fn frame_header_split_across_reads() {
        let content = b"some page content".repeat(100);
        let compressed = zstd::encode_all(content.as_slice(), 0).unwrap();
        let (first_read, rest) = compressed.split_at(3);
        let reader = AsyncReadExt::chain(first_read, rest);

        let mut decoder = MyRuzstdDecoder::new(reader, FrameDecoder::new());
        let mut decoded = vec![0; content.len()];
        decoder.read_exact(&mut decoded).await.unwrap();
        assert_eq!(decoded, content);
    }
}
