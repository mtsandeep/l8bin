//! File byte streams for token-gated agent downloads.

use std::io;
use std::path::PathBuf;

use bytes::Bytes;
use futures_util::Stream;
use tokio::io::AsyncReadExt;

/// Stream a file in 64 KiB chunks.
pub fn file_stream(path: PathBuf) -> impl Stream<Item = Result<Bytes, io::Error>> + Send + 'static {
    async_stream::try_stream! {
        let mut file = tokio::fs::File::open(path).await?;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = file.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            yield Bytes::copy_from_slice(&buf[..n]);
        }
    }
}
