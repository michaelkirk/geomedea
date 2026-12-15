use crate::feature::Feature;
use crate::geometry::Bounded;
use crate::io::async_ruszstd::MyRuzstdDecoder;
use crate::io::RangeFetcher;
use crate::packed_r_tree::{Node, PackedRTree, PackedRTreeHttpReader};
use crate::{deserialize_from, Bounds, FormatVersion, Header, Result, DEFAULT_PAGE_SIZE_GOAL};
use crate::{FeatureLocation, PageHeader};
use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt, TryStreamExt};
use std::collections::HashSet;
use std::ops::Range;
use std::pin::Pin;
use std::task::{Context, Poll};
use streaming_http_range_client::{HttpClient, HttpRange};

use crate::asyncio::{AsyncRead, AsyncReadExt, BufReader, Take};

/// How many index requests, and separately page requests, a query may have in flight by default.
const DEFAULT_MAX_CONCURRENT_REQUESTS: usize = 8;

/// How far past a page's start to fetch, since a page's length is only known once its header is read.
const EXPECTED_PAGE_LEN: u64 = DEFAULT_PAGE_SIZE_GOAL * 11 / 10;

/// How many found features to plan page requests for at once.
const MAX_LOCATIONS_PER_PLAN: usize = 4096;

/// Pages starting within this many bytes of the previous wanted page are fetched with the same request.
const MAX_PAGE_GAP: u64 = DEFAULT_PAGE_SIZE_GOAL * 2;

#[derive(Debug)]
pub struct HttpReader {
    fetcher: RangeFetcher,
    max_concurrent_requests: usize,
    header: Header,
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

    async fn new(mut http_client: HttpClient) -> Result<Self> {
        trace!("starting: opening http reader, reading header");

        // TODO: Figure out how big this should be
        fn estimate_index_size(levels: u32) -> usize {
            let nodes: usize = (0..levels).map(|level| 16usize.pow(level)).sum();
            nodes * Node::serialized_size()
        }

        let overfetch_by = estimate_index_size(3) as u64;
        let initial_len = Header::encoded_len_for(FormatVersion::V2) + overfetch_by;
        http_client.set_range(0..initial_len).await?;
        let mut prefix = Vec::with_capacity(initial_len as usize);
        // Read from a split-off client, so later clients can still start anywhere in the file.
        http_client
            .split_off()
            .take(initial_len)
            .read_to_end(&mut prefix)
            .await?;
        let header = Header::read_from(prefix.as_slice())?;
        Ok(Self {
            fetcher: RangeFetcher::new(http_client, Bytes::from(prefix)),
            max_concurrent_requests: DEFAULT_MAX_CONCURRENT_REQUESTS,
            header,
        })
    }

    pub async fn select_all(&mut self) -> Result<FeatureStream> {
        let mut http_client = self.fetcher.new_client();

        let features_count = self.header.feature_count;
        if features_count == 0 {
            warn!("features_count == 0");
        }
        let index_size = PackedRTree::new(features_count).index_size();

        // fast forward over index, and request all the feature data.
        let feature_base = self.header.encoded_len() + index_size;
        debug!("features_count: {features_count:?} index_size: {index_size:?} feature_base: {feature_base:?}");
        http_client
            .seek_to_range(HttpRange::RangeFrom(feature_base..))
            .await?;

        let stream = SelectAll::new(features_count)
            .into_feature_buffer_stream(self.header.is_compressed, http_client);
        Ok(FeatureStream::new(stream))
    }

    pub async fn select_bbox(&mut self, bounds: &Bounds) -> Result<FeatureStream> {
        let feature_count = self.header.feature_count;
        if feature_count == 0 {
            warn!("features_count == 0");
        }
        debug!("feature_count: {feature_count:?}");
        let index_starting_offset = self.header.encoded_len();
        let feature_start = index_starting_offset + PackedRTree::new(feature_count).index_size();

        let index_reader = PackedRTreeHttpReader::new(
            feature_count,
            self.fetcher.clone(),
            index_starting_offset,
            self.max_concurrent_requests,
        );
        let runs = PageRun::plan(index_reader.select_bbox(bounds));

        let fetcher = self.fetcher.clone();
        let is_compressed = self.header.is_compressed;
        let stream = runs
            .map_ok(move |run| run.fetch(fetcher.clone(), feature_start, is_compressed))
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

struct SelectAll {
    features_left_in_document: u64,
}

/// Nearby pages fetched with a single request.
struct PageRun {
    /// Within the feature data, guessing where the last page ends.
    range: Range<u64>,
    /// Where each wanted page starts, in order.
    page_starts: Vec<u64>,
}

impl PageRun {
    /// Groups the pages holding `locations` into runs of nearby pages, as soon as locations are found.
    fn plan(
        locations: impl Stream<Item = Result<FeatureLocation>> + 'static,
    ) -> impl Stream<Item = Result<Self>> {
        async_stream::try_stream! {
            let mut planned = HashSet::new();
            for await found in locations.ready_chunks(MAX_LOCATIONS_PER_PLAN) {
                let mut page_starts = vec![];
                for location in found {
                    let page_start = location?.page_starting_offset;
                    if planned.insert(page_start) {
                        page_starts.push(page_start);
                    }
                }
                page_starts.sort();
                for run in Self::merge(page_starts) {
                    yield run;
                }
            }
        }
    }

    /// Groups distinct pages, in file order, into runs of nearby pages.
    fn merge(page_starts: Vec<u64>) -> Vec<Self> {
        let mut runs: Vec<Self> = vec![];
        for page_start in page_starts {
            if let Some(run) = runs.last_mut() {
                if run.try_extend(page_start) {
                    continue;
                }
            }
            runs.push(Self::new(page_start));
        }
        runs
    }

    fn new(page_start: u64) -> Self {
        Self {
            range: page_start..page_start + EXPECTED_PAGE_LEN,
            page_starts: vec![page_start],
        }
    }

    /// Adds the page if it starts near the run's last page.
    fn try_extend(&mut self, page_start: u64) -> bool {
        let last_page_start = *self.page_starts.last().expect("a run has a page");
        debug_assert!(last_page_start < page_start, "distinct, in file order");
        if page_start >= last_page_start + MAX_PAGE_GAP {
            return false;
        }
        self.page_starts.push(page_start);
        self.range.end = page_start + EXPECTED_PAGE_LEN;
        true
    }

    /// Fetches the run's pages, returning the encoded features in them.
    async fn fetch(
        self,
        fetcher: RangeFetcher,
        feature_start: u64,
        is_compressed: bool,
    ) -> Result<Vec<Bytes>> {
        let run_start = feature_start + self.range.start;
        let mut bytes = BytesMut::from(
            fetcher
                .fetch_up_to(run_start..feature_start + self.range.end)
                .await?
                .as_ref(),
        );
        let mut features = vec![];
        for page_start in self.page_starts {
            let header_start = (page_start - self.range.start) as usize;
            let content_start = header_start + PageHeader::serialized_size();
            Self::fetch_rest(&fetcher, run_start, &mut bytes, content_start).await?;
            let header: PageHeader = deserialize_from(&bytes[header_start..content_start])?;
            let content_end = content_start + header.encoded_page_length() as usize;
            Self::fetch_rest(&fetcher, run_start, &mut bytes, content_end).await?;
            let decoded = header.decode(&bytes[content_start..content_end], is_compressed)?;
            Self::split_features(decoded, &mut features)?;
        }
        Ok(features)
    }

    /// Fetches what's missing from `bytes` up to `end`, for when a page is longer than expected.
    async fn fetch_rest(
        fetcher: &RangeFetcher,
        run_start: u64,
        bytes: &mut BytesMut,
        end: usize,
    ) -> Result<()> {
        if end <= bytes.len() {
            return Ok(());
        }
        let missing = run_start + bytes.len() as u64..run_start + end as u64;
        bytes.extend_from_slice(&fetcher.fetch(missing).await?);
        Ok(())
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

fn invalid_data(message: &str) -> crate::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message).into()
}

#[derive(Debug)]
struct AsyncPageReader {
    /// Only taken while advancing to the next page.
    page_decoder: Option<Box<dyn AsyncPageDecoder>>,
    is_compressed: bool,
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
    fn new(http_client: Take<HttpClient>, decoded_page_length: u32) -> Self {
        let buffered = BufReader::new(http_client);
        let zstd_decoder = MyRuzstdDecoder::new(buffered).take(decoded_page_length as u64);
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
    is_compressed: bool,
    decoded_page_length: u32,
) -> Box<dyn AsyncPageDecoder> {
    if is_compressed {
        Box::new(ZstdPageDecoder::new(inner, decoded_page_length))
    } else {
        Box::new(UncompressedPageDecoder::new(inner))
    }
}

impl AsyncPageReader {
    fn new(is_compressed: bool, reader: HttpClient) -> Self {
        // "fake" initial page decoder with an empty reader.
        let page_decoder = new_page_decoder(reader.take(0), is_compressed, 0);
        Self {
            page_decoder: Some(page_decoder),
            is_compressed,
        }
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

        let reader = http_client.take(next_page_header.encoded_page_length() as u64);
        self.page_decoder = Some(new_page_decoder(
            reader,
            self.is_compressed,
            next_page_header.decoded_page_length(),
        ));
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
        let page_decoder = self.page_decoder.as_mut().expect("always replaced");
        Pin::new(page_decoder).poll_read(cx, buf)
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
        let page_decoder = self.page_decoder.as_mut().expect("always replaced");
        Pin::new(page_decoder).poll_read(cx, buf)
    }
}

impl SelectAll {
    fn new(features_left: u64) -> Self {
        Self {
            features_left_in_document: features_left,
        }
    }

    fn into_feature_buffer_stream(
        mut self,
        is_compressed: bool,
        http_client: HttpClient,
    ) -> impl Stream<Item = Result<Bytes>> {
        let mut page_reader = AsyncPageReader::new(is_compressed, http_client);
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

    /// Drops features from fetched pages that don't intersect `bounds`.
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
    use crate::{ensure_logging, wkt, Error, Geometry, LngLat, MAGIC};

    #[tokio::test]
    async fn rejects_unsupported_version_before_parsing_header() {
        let with_garbage_header = |version: u8| {
            let mut bytes = MAGIC.to_vec();
            bytes.push(version);
            bytes.extend([0xff; 1024]);
            bytes
        };

        let err = HttpReader::test_reader(&with_garbage_header(FormatVersion::V2 as u8))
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
        let features: Vec<Feature> = reader
            .select_bbox(&bounds)
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        let mut geometries: Vec<String> = features
            .iter()
            .map(|feature| format!("{:?}", feature.geometry()))
            .collect();
        geometries.sort();
        let mut expected: Vec<String> = [wkt!(POINT(1 1)), wkt!(POINT(2 2)), wkt!(POINT(3 3))]
            .into_iter()
            .map(|point| format!("{:?}", Geometry::from(point)))
            .collect();
        expected.sort();
        assert_eq!(geometries, expected);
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
    async fn bbox_matches_file_reader() {
        for path in [
            "../test_fixtures/USCounties-compressed.geomedea",
            "../test_fixtures/USCounties-uncompressed.geomedea",
        ] {
            let bytes = std::fs::read(path).unwrap();
            for (min_lng, min_lat, max_lng, max_lat) in [
                (-125.0, 24.0, -66.0, 50.0),
                (-100.0, 30.0, -90.0, 40.0),
                (-122.5, 47.5, -122.0, 48.0),
                (-86.0, 10.0, -85.0, 40.0),
            ] {
                let bounds = Bounds::from_corners(
                    &LngLat::degrees(min_lng, min_lat),
                    &LngLat::degrees(max_lng, max_lat),
                );
                let mut expected = vec![];
                let mut features = crate::Reader::new(bytes.as_slice())
                    .unwrap()
                    .select_bbox(&bounds)
                    .unwrap();
                while let Some(feature) = features.try_next().unwrap() {
                    expected.push(format!("{feature:?}"));
                }

                let mut reader = HttpReader::test_reader(&bytes).await.unwrap();
                let features: Vec<Feature> = reader
                    .select_bbox(&bounds)
                    .await
                    .unwrap()
                    .try_collect()
                    .await
                    .unwrap();
                let mut actual: Vec<String> = features.iter().map(|f| format!("{f:?}")).collect();
                actual.sort();
                expected.sort();
                assert_eq!(actual, expected, "{path} {bounds:?}");
            }
        }
    }

    #[tokio::test]
    async fn bbox_reads_pages_longer_than_expected() {
        let mut writer = crate::Writer::new(vec![], false).unwrap();
        for feature_idx in 0..4 {
            let start = feature_idx as f64;
            let points = (0..10_000)
                .map(|i| i as f64 / 20_000.0)
                .map(|offset| LngLat::degrees(start + offset, offset))
                .collect();
            let geometry = crate::LineString::new(points).into();
            let mut properties = crate::Properties::empty();
            properties.insert("name".to_string(), format!("line-{feature_idx}").into());
            writer
                .add_feature(&Feature::new(geometry, properties))
                .unwrap();
        }
        let bytes = writer.finish().unwrap();

        let mut reader = HttpReader::test_reader(&bytes).await.unwrap();
        let bounds = wkt!(RECT(1.1 -1,2.1 1));
        let features: Vec<Feature> = reader
            .select_bbox(&bounds)
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        let mut names: Vec<_> = features
            .iter()
            .map(|feature| feature.property("name").unwrap().clone())
            .collect();
        names.sort_by_key(|name| format!("{name:?}"));
        assert_eq!(
            names,
            vec![
                PropertyValue::String("line-1".to_string()),
                PropertyValue::String("line-2".to_string())
            ]
        );
    }
}
