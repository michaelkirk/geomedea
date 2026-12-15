use crate::asyncio::AsyncReadExt;
use crate::Result;
use bytes::Bytes;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use streaming_http_range_client::HttpClient;

/// Fetches byte ranges of a remote file concurrently, serving the prefix read at open from memory.
#[derive(Debug, Clone)]
pub(crate) struct RangeFetcher {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    /// Only used to create new clients sharing its connection pool.
    client: Mutex<HttpClient>,
    /// The first bytes of the file.
    prefix: Bytes,
}

impl RangeFetcher {
    // HttpClient is only Send on native.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    pub fn new(client: HttpClient, prefix: Bytes) -> Self {
        Self {
            inner: Arc::new(Inner {
                client: Mutex::new(client),
                prefix,
            }),
        }
    }

    /// A client for streaming a range of its own.
    pub fn new_client(&self) -> HttpClient {
        self.inner.client.lock().expect("not poisoned").split_off()
    }

    /// Whether `range` is served from memory.
    pub fn is_prefetched(&self, range: &Range<u64>) -> bool {
        range.end <= self.inner.prefix.len() as u64
    }

    pub async fn fetch(&self, range: Range<u64>) -> Result<Bytes> {
        if self.is_prefetched(&range) {
            return Ok(self
                .inner
                .prefix
                .slice(range.start as usize..range.end as usize));
        }
        let mut client = self.new_client();
        client.set_range(range.clone()).await?;
        let mut bytes = vec![0; (range.end - range.start) as usize];
        client.read_exact(&mut bytes).await?;
        Ok(bytes.into())
    }
}
