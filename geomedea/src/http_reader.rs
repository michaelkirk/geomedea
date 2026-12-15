use crate::feature::Feature;
use crate::format::invalid_data;
use crate::geometry::Bounded;
use crate::io::async_ruszstd::MyRuzstdDecoder;
use crate::io::RangeFetcher;
use crate::packed_r_tree::PackedRTreeHttpReader;
use crate::PageHeader;
use crate::{deserialize_from, Bounds, Compression, Header, Result};
use async_lock::OnceCell;
use bytes::{Bytes, BytesMut};
use futures_util::{FutureExt, Stream, StreamExt, TryStreamExt};
use ruzstd::decoding::FrameDecoder;
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use streaming_http_range_client::HttpClient;

use crate::asyncio::{AsyncRead, AsyncReadExt, BufReader, Take};

/// How much to fetch along with the header at open. The index follows the header, so this holds its top levels.
const INITIAL_FETCH_LEN: u64 = 128 * 1024;

/// How many found pages to plan requests for at once.
const MAX_PAGES_PER_PLAN: usize = 1024;

/// How many index requests, and separately page requests, a query may have in flight by default.
const DEFAULT_MAX_CONCURRENT_REQUESTS: usize = 8;

#[derive(Debug)]
pub struct HttpReader {
    fetcher: RangeFetcher,
    max_concurrent_requests: usize,
    header: Header,
    compression: LazyCompression,
}

impl HttpReader {
    #[cfg(feature = "writer")]
    pub async fn test_reader(data: &[u8]) -> Result<Self> {
        let http_client = HttpClient::test_client(data);
        Self::new(http_client).await
    }

    pub async fn open(url: &str) -> Result<Self> {
        let http_client = HttpClient::new(url);
        Self::new(http_client).await
    }

    /// Reads the header and the top of the index in one request.
    async fn new(mut http_client: HttpClient) -> Result<Self> {
        let initial_len = Header::encoded_len() + INITIAL_FETCH_LEN;
        http_client.set_range(0..initial_len).await?;
        let mut prefix = Vec::with_capacity(initial_len as usize);
        (&mut http_client)
            .take(initial_len)
            .read_to_end(&mut prefix)
            .await?;
        let header = Header::read_from(prefix.as_slice())?;
        let fetcher = RangeFetcher::new(http_client, Bytes::from(prefix));
        let compression = LazyCompression::new(&header, fetcher.clone());
        Ok(Self {
            fetcher,
            max_concurrent_requests: DEFAULT_MAX_CONCURRENT_REQUESTS,
            header,
            compression,
        })
    }

    pub async fn select_all(&mut self) -> Result<FeatureStream> {
        let compression = self.compression.get().await?;
        let feature_start = self.header.feature_data_offset();
        let mut http_client = self.fetcher.new_client();
        if self.header.feature_data_len() > 0 {
            http_client
                .set_range(feature_start..feature_start + self.header.feature_data_len())
                .await?;
        }
        let stream = SelectAll::new(self.header.feature_count)
            .into_feature_buffer_stream(compression, http_client);
        Ok(FeatureStream::new(stream))
    }

    pub async fn select_bbox(&mut self, bounds: &Bounds) -> Result<FeatureStream> {
        let index_reader = PackedRTreeHttpReader::new(
            self.header.index(),
            self.fetcher.clone(),
            self.header.index_offset(),
            self.header.feature_data_len(),
            self.max_concurrent_requests,
        );
        let runs = PageRun::plan(
            index_reader.select_bbox(bounds),
            self.header.page_size_goal(),
        );

        let feature_start = self.header.feature_data_offset();
        let fetcher = self.fetcher.clone();
        let compression = self.compression.clone();
        let page_fetches = runs.map_ok(move |run| {
            run.fetch(fetcher.clone(), feature_start, compression.clone())
                .boxed_local()
        });
        // Takes an idle request slot while the index is still being searched.
        let dictionary_fetch = self.compression.clone().prefetch().boxed_local();
        let stream = futures_util::stream::once(std::future::ready(Ok(dictionary_fetch)))
            .chain(page_fetches)
            .try_buffer_unordered(self.max_concurrent_requests)
            .map_ok(|features| futures_util::stream::iter(features).map(Ok))
            .try_flatten();
        Ok(FeatureStream::within(stream, bounds.clone()))
    }

    /// Limits how many index requests, and separately page requests, a query may have in flight.
    pub fn set_max_concurrent_requests(&mut self, max_concurrent_requests: usize) {
        self.max_concurrent_requests = max_concurrent_requests;
    }

    pub fn header(&self) -> &Header {
        &self.header
    }
}

/// How pages are compressed, fetching the dictionary the first time it's needed.
#[derive(Debug, Clone)]
struct LazyCompression {
    is_compressed: bool,
    /// Where the dictionary is in the file.
    dictionary: Range<u64>,
    fetcher: RangeFetcher,
    loaded: Arc<OnceCell<Compression>>,
}

impl LazyCompression {
    fn new(header: &Header, fetcher: RangeFetcher) -> Self {
        Self {
            is_compressed: header.is_compressed,
            dictionary: header.dictionary_offset()..header.feature_data_offset(),
            fetcher,
            loaded: Arc::new(OnceCell::new()),
        }
    }

    async fn get(&self) -> Result<Compression> {
        let compression = self
            .loaded
            .get_or_try_init(|| async {
                let dictionary = match self.dictionary.is_empty() {
                    true => vec![],
                    false => self.fetcher.fetch(self.dictionary.clone()).await?.to_vec(),
                };
                Compression::new(self.is_compressed, dictionary)
            })
            .await?;
        Ok(compression.clone())
    }

    /// Loads the dictionary, yielding no features.
    async fn prefetch(self) -> Result<Vec<Bytes>> {
        self.get().await?;
        Ok(vec![])
    }
}

struct SelectAll {
    features_left_in_document: u64,
}

/// Nearby pages fetched with a single request.
struct PageRun {
    /// Within the feature data.
    range: Range<u64>,
    /// The pages wanted from `range`, in order.
    pages: Vec<Range<u64>>,
}

impl PageRun {
    /// Groups pages as they're found, merging those at most `max_gap` bytes apart into one run.
    fn plan(
        pages: impl Stream<Item = Result<Range<u64>>> + 'static,
        max_gap: u64,
    ) -> impl Stream<Item = Result<Self>> {
        async_stream::try_stream! {
            for await found in pages.ready_chunks(MAX_PAGES_PER_PLAN) {
                let mut found = found.into_iter().collect::<Result<Vec<_>>>()?;
                found.sort_by_key(|page| page.start);
                for run in Self::merge(found, max_gap) {
                    yield run;
                }
            }
        }
    }

    /// Groups pages, in file order, merging those at most `max_gap` bytes apart.
    fn merge(pages: Vec<Range<u64>>, max_gap: u64) -> Vec<Self> {
        let mut runs: Vec<Self> = vec![];
        for page in pages {
            if let Some(run) = runs.last_mut() {
                if run.try_extend(&page, max_gap) {
                    continue;
                }
            }
            runs.push(Self {
                range: page.clone(),
                pages: vec![page],
            });
        }
        runs
    }

    /// Adds the page if it starts within `max_gap` of the run.
    fn try_extend(&mut self, page: &Range<u64>, max_gap: u64) -> bool {
        debug_assert!(self.range.end <= page.start, "in file order");
        if page.start > self.range.end + max_gap {
            return false;
        }
        self.range.end = page.end;
        self.pages.push(page.clone());
        true
    }

    /// Fetches the run's bytes, returning the encoded features of its pages.
    async fn fetch(
        self,
        fetcher: RangeFetcher,
        feature_start: u64,
        compression: LazyCompression,
    ) -> Result<Vec<Bytes>> {
        let (bytes, compression) = futures_util::future::try_join(
            fetcher.fetch(feature_start + self.range.start..feature_start + self.range.end),
            compression.get(),
        )
        .await?;

        let mut features = vec![];
        for page in self.pages {
            let page_bytes = bytes.slice(
                (page.start - self.range.start) as usize..(page.end - self.range.start) as usize,
            );
            let (header, content) = PageHeader::split_page(page_bytes)?;
            let decoded = compression.decode_page(content, header.decoded_page_length())?;
            Self::split_features(decoded, &mut features)?;
        }
        Ok(features)
    }

    /// Appends each feature in a page's decoded content.
    fn split_features(decoded: Bytes, features: &mut Vec<Bytes>) -> Result<()> {
        let mut pos = 0;
        while pos < decoded.len() {
            let len_end = pos + 8;
            let len_bytes = decoded
                .get(pos..len_end)
                .ok_or_else(|| invalid_data("page ended inside a feature's length"))?;
            let feature_len = u64::from_le_bytes(len_bytes.try_into().expect("8 bytes")) as usize;
            pos = len_end + feature_len;
            if pos > decoded.len() {
                return Err(invalid_data("feature extends past the end of its page"));
            }
            features.push(decoded.slice(len_end..pos));
        }
        Ok(())
    }
}

#[derive(Debug)]
struct AsyncPageReader {
    /// Only taken while advancing to the next page.
    page_decoder: Option<Box<dyn AsyncPageDecoder>>,
    compression: Compression,
}

#[async_trait::async_trait(?Send)]
trait AsyncPageDecoder: std::fmt::Debug + AsyncRead + Unpin {
    fn was_read_to_end(&self) -> bool;
    fn into_inner(self: Box<Self>) -> HttpClient;
}

#[derive(Debug)]
struct ZstdPageDecoder {
    zstd_decoder: Take<MyRuzstdDecoder<BufReader<Take<HttpClient>>>>,
}

impl ZstdPageDecoder {
    // MJK DEBUG:  decoded_page_length = 0, first time through as part of init
    // MJK DEBUG:  decoded_page_length = 156
    fn new(
        http_client: Take<HttpClient>,
        decoded_page_length: u32,
        frame_decoder: FrameDecoder,
    ) -> Self {
        // TODO: implement BufReader for http_client?
        let buffered = BufReader::new(http_client);
        // let zstd_decoder = ZstdDecoder::new(buffered).take(decoded_page_length as u64);
        let zstd_decoder =
            MyRuzstdDecoder::new(buffered, frame_decoder).take(decoded_page_length as u64);
        Self { zstd_decoder }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl AsyncRead for ZstdPageDecoder {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.zstd_decoder).poll_read(cx, buf)
    }
}

#[cfg(target_arch = "wasm32")]
impl AsyncRead for ZstdPageDecoder {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        debug!("ZstdPageDecoder.poll_read");
        Pin::new(&mut self.zstd_decoder).poll_read(cx, buf)
    }
}

#[async_trait::async_trait(?Send)]
impl AsyncPageDecoder for ZstdPageDecoder {
    fn was_read_to_end(&self) -> bool {
        self.zstd_decoder.get_ref().get_ref().buffer().is_empty() && self.zstd_decoder.limit() == 0
    }

    fn into_inner(self: Box<Self>) -> HttpClient {
        self.zstd_decoder
            .into_inner()
            .into_inner()
            .into_inner()
            .into_inner()
    }
}

#[derive(Debug)]
struct UncompressedPageDecoder {
    inner: Take<HttpClient>,
}

impl UncompressedPageDecoder {
    fn new(inner: Take<HttpClient>) -> Self {
        Self { inner }
    }
}

#[async_trait::async_trait(?Send)]
impl AsyncPageDecoder for UncompressedPageDecoder {
    fn was_read_to_end(&self) -> bool {
        self.inner.limit() == 0
    }

    fn into_inner(self: Box<Self>) -> HttpClient {
        self.inner.into_inner()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl AsyncRead for UncompressedPageDecoder {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

#[cfg(target_arch = "wasm32")]
impl AsyncRead for UncompressedPageDecoder {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

fn new_page_decoder(
    inner: Take<HttpClient>,
    compression: &Compression,
    decoded_page_length: u32,
) -> Box<dyn AsyncPageDecoder> {
    match compression {
        Compression::None => Box::new(UncompressedPageDecoder::new(inner)),
        Compression::Zstd | Compression::ZstdWithDictionary(_) => Box::new(ZstdPageDecoder::new(
            inner,
            decoded_page_length,
            compression.frame_decoder(),
        )),
    }
}

impl AsyncPageReader {
    fn new(compression: Compression, reader: HttpClient) -> Self {
        // "fake" initial page decoder with an empty reader.
        let page_decoder = new_page_decoder(reader.take(0), &compression, 0);
        Self {
            page_decoder: Some(page_decoder),
            compression,
        }
    }

    fn page_decoder(&mut self) -> &mut Box<dyn AsyncPageDecoder> {
        self.page_decoder.as_mut().expect("always replaced")
    }

    fn current_page_was_read_to_end(&self) -> bool {
        self.page_decoder
            .as_ref()
            .expect("always replaced")
            .was_read_to_end()
    }

    async fn next_page(&mut self) -> Result<()> {
        assert!(self.current_page_was_read_to_end());
        let page_decoder = self.page_decoder.take().expect("always replaced");
        let mut http_client: HttpClient = page_decoder.into_inner();

        let mut page_header_buffer = vec![0u8; PageHeader::serialized_size()];
        // TODO poison on error
        http_client.read_exact(&mut page_header_buffer).await?;

        let next_page_header: PageHeader = deserialize_from(&*page_header_buffer)?;
        info!("read next PageHeader: {next_page_header:?}");

        // dbg!(&next_page_header);
        let reader = http_client.take(next_page_header.encoded_page_length() as u64);
        let next_page_decoder = new_page_decoder(
            reader,
            &self.compression,
            next_page_header.decoded_page_length(),
        );

        self.page_decoder = Some(next_page_decoder);
        Ok(())
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl AsyncRead for AsyncPageReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(self.page_decoder()).poll_read(cx, buf)
    }
}

#[cfg(target_arch = "wasm32")]
impl AsyncRead for AsyncPageReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        debug!("AsyncPageReader.poll_read");
        Pin::new(self.page_decoder()).poll_read(cx, buf)
    }
}

impl SelectAll {
    fn new(features_left: u64) -> Self {
        // let mut page_header_buffer = vec![0u8; PageHeader::serialized_size()];
        // http_client.read_exact(&mut page_header_buffer).await?;
        // let page_header: PageHeader = deserialize_from(&*page_header_buffer)?;
        Self {
            features_left_in_document: features_left,
        }
    }
}

impl SelectAll {
    pub fn into_feature_buffer_stream(
        mut self,
        compression: Compression,
        http_client: HttpClient,
    ) -> impl Stream<Item = Result<Bytes>> {
        let mut page_reader = AsyncPageReader::new(compression, http_client);
        async_stream::try_stream! {
            while let Some(feature) = self.next_feature_buffer(&mut page_reader).await? {
                yield feature
            }
        }
    }

    async fn next_feature_buffer(
        &mut self,
        page_reader: &mut AsyncPageReader,
    ) -> Result<Option<Bytes>> {
        if self.features_left_in_document == 0 {
            // TODO: restore this assert on wasm32
            #[cfg(not(target_arch = "wasm32"))]
            debug_assert!(page_reader.read_u8().await.is_err(), "should be empty");
            return Ok(None);
        }
        if page_reader.current_page_was_read_to_end() {
            page_reader.next_page().await?;
        }
        self.features_left_in_document -= 1;

        let mut len_bytes = [0u8; 8];
        page_reader.read_exact(&mut len_bytes).await?;
        let feature_len = u64::from_le_bytes(len_bytes);

        let mut feature_buffer = BytesMut::zeroed(feature_len as usize);
        page_reader.read_exact(&mut feature_buffer).await?;

        Ok(Some(feature_buffer.freeze()))
    }
}

pub struct FeatureStream {
    inner: Box<dyn Stream<Item = Result<Feature>> + Unpin>,
}

impl FeatureStream {
    fn new(stream: impl Stream<Item = Result<Bytes>> + 'static) -> Self {
        let inner = stream.map(move |feature_buffer| {
            let feature = deserialize_from::<_, Feature>(feature_buffer?.as_ref())?;
            // trace!("yielding feature: {feature:?}");
            Ok(feature)
        });
        Self {
            inner: Box::new(Box::pin(inner)),
        }
    }

    /// Drops features the index matched only through their page's bounds.
    fn within(stream: impl Stream<Item = Result<Bytes>> + 'static, bounds: Bounds) -> Self {
        let inner = Self::new(stream).inner.try_filter(move |feature| {
            std::future::ready(feature.geometry().bounds().intersects(&bounds))
        });
        Self {
            inner: Box::new(inner),
        }
    }
}

impl Stream for FeatureStream {
    type Item = Result<Feature>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

#[cfg(test)]
#[cfg(feature = "writer")]
mod test {
    use super::*;
    use crate::feature::PropertyValue;
    use crate::geometry::Bounded;
    use crate::{ensure_logging, wkt, Error, Geometry, LngLat, FORMAT_VERSION, MAGIC};

    #[tokio::test]
    async fn rejects_unsupported_version_before_parsing_header() {
        let with_garbage_header = |version: u8| {
            let mut bytes = MAGIC.to_vec();
            bytes.push(version);
            bytes.extend([0xff; 1024]);
            bytes
        };

        let err = HttpReader::test_reader(&with_garbage_header(FORMAT_VERSION))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::BincodeDecode(_)), "{err:?}");

        let err = HttpReader::test_reader(&with_garbage_header(255))
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::UnsupportedFormatVersion(255)),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn select_all_uncompressed() {
        select_all(false).await
    }

    #[tokio::test]
    async fn select_all_compressed() {
        select_all(true).await
    }

    async fn select_all(is_compressed: bool) {
        ensure_logging();
        let bytes = crate::test_data::small_pages(4, is_compressed);

        let mut reader = HttpReader::test_reader(&bytes).await.unwrap();
        let mut stream = reader.select_all().await.unwrap();

        let first_feature = stream.next().await.unwrap().unwrap();
        let Geometry::Point(point) = first_feature.geometry() else {
            panic!("unexpected geometry");
        };
        let expected = wkt!(POINT(3 3));
        assert_eq!(point, &expected);
        assert_eq!(
            &PropertyValue::String("prop-3".to_string()),
            first_feature.property("name").unwrap()
        );

        let remainder: Vec<_> = stream.collect().await;
        let remainder: Vec<Feature> = remainder.into_iter().collect::<Result<Vec<_>>>().unwrap();
        assert_eq!(remainder.len(), 3);

        let stream = reader.select_all().await.unwrap();
        let remainder: Vec<_> = stream.collect().await;
        let remainder: Vec<Feature> = remainder.into_iter().collect::<Result<Vec<_>>>().unwrap();
        assert_eq!(remainder.len(), 4);
    }

    #[tokio::test]
    async fn bbox_uncompressed() {
        bbox(false).await
    }

    #[tokio::test]
    async fn bbox_compressed() {
        bbox(true).await
    }

    async fn bbox(is_compressed: bool) {
        ensure_logging();

        let bytes = crate::test_data::small_pages(4, is_compressed);

        let mut reader = HttpReader::test_reader(&bytes).await.unwrap();
        let bounds = wkt!(RECT(1 1,3 3));
        let mut stream = reader.select_bbox(&bounds).await.unwrap();

        let next = stream.next().await.unwrap().unwrap();
        assert_eq!(next.geometry(), &wkt!(POINT(3 3)).into());

        let next = stream.next().await.unwrap().unwrap();
        assert_eq!(next.geometry(), &wkt!(POINT(2 2)).into());

        let next = stream.next().await.unwrap().unwrap();
        assert_eq!(next.geometry(), &wkt!(POINT(1 1)).into());

        assert!(stream.next().await.transpose().unwrap().is_none());

        let mut reader = HttpReader::test_reader(&bytes).await.unwrap();
        let stream = reader.select_bbox(&bounds).await.unwrap();
        let remainder: Vec<_> = stream.collect().await;
        let remainder: Vec<Feature> = remainder.into_iter().collect::<Result<Vec<_>>>().unwrap();
        assert_eq!(remainder.len(), 3);
    }

    #[tokio::test]
    async fn bbox_compressed_larger_file() {
        ensure_logging();

        let bytes = std::fs::read("../test_fixtures/USCounties-compressed.geomedea").unwrap();
        let mut reader = HttpReader::test_reader(&bytes).await.unwrap();
        let bounds =
            Bounds::from_corners(&LngLat::degrees(-86.0, 10.0), &LngLat::degrees(-85.0, 40.0));
        let mut features = reader.select_bbox(&bounds).await.unwrap();
        let mut count = 0;
        while let Some(feature) = features.next().await.transpose().unwrap() {
            let Geometry::MultiPolygon(_multi_polygon) = feature.geometry() else {
                panic!("expected MultiPolygon, got {:?}", feature.geometry());
            };
            count += 1;
        }
        assert_eq!(count, 140);
    }

    #[tokio::test]
    async fn dictionary() {
        ensure_logging();
        let bytes = crate::test_data::small_pages_with_dictionary(1000);

        let mut reader = HttpReader::test_reader(&bytes).await.unwrap();
        assert!(reader.header().dictionary_len() > 0);
        let features: Vec<_> = reader.select_all().await.unwrap().collect().await;
        let features = features.into_iter().collect::<Result<Vec<_>>>().unwrap();
        assert_eq!(features.len(), 1000);

        let bounds = wkt!(RECT(100 100,199 199));
        let mut reader = HttpReader::test_reader(&bytes).await.unwrap();
        let features: Vec<_> = reader.select_bbox(&bounds).await.unwrap().collect().await;
        let features = features.into_iter().collect::<Result<Vec<_>>>().unwrap();
        assert_eq!(features.len(), 100);
        for feature in features {
            assert!(bounds.intersects(&feature.geometry().bounds()));
        }
    }

    #[tokio::test]
    async fn bbox_matches_brute_force() {
        let features = crate::test_data::grid_features();
        let bytes = crate::test_data::write_with_index(&features);
        for bounds in crate::test_data::grid_queries() {
            let mut reader = HttpReader::test_reader(&bytes).await.unwrap();
            let mut stream = reader.select_bbox(&bounds).await.unwrap();
            let mut names = vec![];
            while let Some(feature) = stream.next().await {
                names.push(crate::test_data::feature_name(&feature.unwrap()));
            }
            names.sort();
            assert_eq!(
                names,
                crate::test_data::expected_names(&features, &bounds),
                "{bounds:?}"
            );
        }
    }
}
