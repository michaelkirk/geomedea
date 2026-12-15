use crate::geometry::Bounded;
use crate::io::CountingReader;
use crate::packed_r_tree::PackedRTreeReader;
use crate::{deserialize_from, Bounds, Compression, Error, Feature, Header, PageHeader, Result};
use ruzstd::{decoding::FrameDecoder, decoding::StreamingDecoder as ZstdDecoder};
use std::io::{Read, Take};
use std::marker::PhantomData;

struct PageReader<'r, R: Read + 'r> {
    // Getting rid of this Option would be nice
    // But it's tricky... when we advance pages we need to move the Reader out of the CurrentPage
    // Maybe there's a way we can mutate CurrentPage instead of moving things out of it.
    current_page: Option<CurrentPage<'r, R>>,
    compression: Compression,
}

struct CurrentPage<'r, R: Read> {
    page_starting_offset: u64,
    page_decoder: Box<dyn PageDecoder<'r, R>>,
}

impl<'r, R: Read + 'r> PageReader<'r, R> {
    fn new(reader: R, compression: Compression) -> Result<Self> {
        let mut reader = CountingReader::new(reader, "PageReader");

        // PERF: This might be a waste for bbox queries which might not even use the first page
        let header: PageHeader = deserialize_from(&mut reader)?;
        let page_decoder = new_page_decoder(
            reader.take(header.encoded_page_length() as u64),
            &compression,
            header.decoded_page_length(),
        )?;

        let current_page = Some(CurrentPage {
            page_starting_offset: 0,
            page_decoder,
        });

        Ok(Self {
            current_page,
            compression,
        })
    }

    fn ff_past_any_header(&mut self) -> Result<()> {
        let current_page = self
            .current_page
            .take()
            .expect("current_page is always replaced");
        if !current_page.page_decoder.was_read_to_end() {
            self.current_page = Some(current_page);
            return Ok(());
        }
        let mut reader = current_page.page_decoder.into_inner();
        let page_starting_offset = reader.total_bytes_read();
        let header: PageHeader = deserialize_from(&mut reader)?;
        debug!("opening new page: {header:?}");
        let page_decoder = new_page_decoder(
            reader.take(header.encoded_page_length() as u64),
            &self.compression,
            header.decoded_page_length(),
        )?;
        self.current_page = Some(CurrentPage {
            page_decoder,
            page_starting_offset,
        });
        Ok(())
    }

    /// Positions the reader at the first feature of the page starting at `page_starting_offset`.
    fn ff_to_page(&mut self, page_starting_offset: u64) -> Result<()> {
        let current_page = self
            .current_page
            .take()
            .expect("current_page is always replaced");
        if current_page.page_starting_offset == page_starting_offset {
            trace!("We've already started reading into the correct page.");
            self.current_page = Some(current_page);
            return Ok(());
        }
        assert!(
            page_starting_offset > current_page.page_starting_offset,
            "Trying to rewind to page {page_starting_offset} from page {}",
            current_page.page_starting_offset
        );
        let reader = current_page.page_decoder.into_inner();
        let distance = page_starting_offset
            .checked_sub(reader.total_bytes_read())
            .ok_or_else(|| crate::format::invalid_data("pages overlap"))?;
        let mut reader = {
            let mut ff = reader.take(distance);
            std::io::copy(&mut ff, &mut std::io::sink())?;
            ff.into_inner()
        };
        let header: PageHeader = deserialize_from(&mut reader)?;
        let page_decoder = new_page_decoder(
            reader.take(header.encoded_page_length() as u64),
            &self.compression,
            header.decoded_page_length(),
        )?;
        self.current_page = Some(CurrentPage {
            page_decoder,
            page_starting_offset,
        });
        Ok(())
    }

    fn is_page_done(&self) -> bool {
        self.current_page
            .as_ref()
            .expect("current_page is always replaced")
            .page_decoder
            .was_read_to_end()
    }
}

impl<'r, R: Read + 'r> PageReader<'r, R> {
    fn read_feature(&mut self) -> Result<Feature> {
        let _feature_len: u64 = deserialize_from(&mut *self)?;
        let feature = deserialize_from(&mut *self)?;
        debug!("read feature: {feature:?}");
        Ok(feature)
    }
}

impl<'r, R: Read + 'r> Read for PageReader<'r, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let current_page = self
            .current_page
            .as_mut()
            .expect("current_page is always replaced");
        let read_size = Read::read(&mut current_page.page_decoder, buf)?;

        Ok(read_size)
    }
}

trait PageDecoder<'r, R: Read + 'r>: Read + 'r {
    fn was_read_to_end(&self) -> bool;
    fn into_inner(self: Box<Self>) -> CountingReader<R>;
}

struct ZstdPageDecoder<R: Read> {
    zstd_decoder: Take<ZstdDecoder<Take<CountingReader<R>>, FrameDecoder>>,
}

impl<R: Read> ZstdPageDecoder<R> {
    fn new(
        read: Take<CountingReader<R>>,
        decoded_page_length: u32,
        frame_decoder: FrameDecoder,
    ) -> Result<Self> {
        let zstd_decoder = ZstdDecoder::new_with_decoder(read, frame_decoder)
            .map_err(|e| {
                Error::IO(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("Error creating ZstdDecoder: {e:?}"),
                ))
            })?
            .take(decoded_page_length as u64);
        Ok(Self { zstd_decoder })
    }
}

impl<'r, R: Read + 'r> PageDecoder<'r, R> for ZstdPageDecoder<R> {
    fn was_read_to_end(&self) -> bool {
        self.zstd_decoder.limit() == 0
    }

    fn into_inner(self: Box<Self>) -> CountingReader<R> {
        let (read, _enc) = self.zstd_decoder.into_inner().into_parts();
        read.into_inner()
    }
}

impl<'r, R: Read + 'r> Read for ZstdPageDecoder<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        Read::read(&mut self.zstd_decoder, buf)
    }
}

struct UncompressedPageDecoder<R: Read> {
    inner: Take<CountingReader<R>>,
}

impl<R: Read> UncompressedPageDecoder<R> {
    fn new(inner: Take<CountingReader<R>>) -> Self {
        Self { inner }
    }
}

impl<R: Read> Read for UncompressedPageDecoder<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        Read::read(&mut self.inner, buf)
    }
}

impl<'r, R: Read + 'r> PageDecoder<'r, R> for UncompressedPageDecoder<R> {
    fn was_read_to_end(&self) -> bool {
        self.inner.limit() == 0
    }

    fn into_inner(self: Box<Self>) -> CountingReader<R> {
        self.inner.into_inner()
    }
}

#[derive(Debug)]
pub struct Reader<'r, R: Read + 'r> {
    inner: R,
    header: Header,
    _marker: &'r PhantomData<()>,
}

#[derive(Debug, Clone)]
pub struct FileInfo {
    header: Header,
    index_size: u64,
}
impl FileInfo {
    pub fn index_size(&self) -> u64 {
        self.index_size
    }
    pub fn header_size(&self) -> u64 {
        Header::encoded_len()
    }
    /// Where the pages begin.
    pub fn feature_data_offset(&self) -> u64 {
        self.header.feature_data_offset()
    }
}

impl<'r, R: Read + 'r> Reader<'r, R> {
    pub fn new(mut reader: R) -> Result<Self> {
        let header = Header::read_from(&mut reader)?;
        Ok(Self {
            inner: reader,
            header,
            _marker: &PhantomData,
        })
    }

    /// Reads the dictionary, which follows the index.
    fn read_compression(header: &Header, reader: &mut R) -> Result<Compression> {
        let mut dictionary = vec![0; header.dictionary_len() as usize];
        reader.read_exact(&mut dictionary)?;
        Compression::new(header.is_compressed, dictionary)
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    pub fn info(&self) -> FileInfo {
        FileInfo {
            header: self.header.clone(),
            index_size: self.header.index().index_size(),
        }
    }

    pub fn select_all(self) -> Result<FeatureIter<'r, R>> {
        let mut reader = {
            let index_size = self.header.index().index_size();
            let mut index_reader = self.inner.take(index_size);
            std::io::copy(&mut index_reader, &mut std::io::sink())?;
            index_reader.into_inner()
        };
        let compression = Self::read_compression(&self.header, &mut reader)?;
        let page_reader = PageReader::new(reader, compression)?;
        Ok(FeatureIter {
            selection: Selection::All {
                features_left: self.header.feature_count,
            },
            page_reader,
        })
    }

    pub fn select_bbox(self, bounds: &Bounds) -> Result<FeatureIter<'r, R>> {
        let (page_offsets, mut reader) = {
            let index = self.header.index();
            let mut index_reader = self.inner.take(index.index_size());
            let rtree_reader = PackedRTreeReader::new(index, &mut index_reader);
            debug!("select_bbox with bounds: {bounds:?}");
            let page_offsets = rtree_reader.select_bbox(bounds)?;
            debug!("page offsets: {page_offsets:?}");
            // Skip past any remaining index bytes
            std::io::copy(&mut index_reader, &mut std::io::sink())?;
            (page_offsets, index_reader.into_inner())
        };
        let compression = Self::read_compression(&self.header, &mut reader)?;
        let page_reader = PageReader::new(reader, compression)?;
        Ok(FeatureIter {
            selection: Selection::Bbox {
                page_offsets: page_offsets.into_iter(),
                is_in_selected_page: false,
                bounds: bounds.clone(),
            },
            page_reader,
        })
    }
}

fn new_page_decoder<'r, R: Read + 'r>(
    inner: Take<CountingReader<R>>,
    compression: &Compression,
    decoded_page_length: u32,
) -> Result<Box<dyn PageDecoder<'r, R>>> {
    let page_decoder: Box<dyn PageDecoder<'r, R>> = match compression {
        Compression::None => Box::new(UncompressedPageDecoder::new(inner)),
        // else we error when trying to read the header from an empty reader.
        // zstd does not require this workaround - is this a bug in ruzstd?
        Compression::Zstd | Compression::ZstdWithDictionary(_) if decoded_page_length == 0 => {
            Box::new(UncompressedPageDecoder::new(inner))
        }
        Compression::Zstd | Compression::ZstdWithDictionary(_) => Box::new(
            ZstdPageDecoder::<R>::new(inner, decoded_page_length, compression.frame_decoder())?,
        ),
    };
    Ok(page_decoder)
}

enum Selection {
    All {
        features_left: u64,
    },
    Bbox {
        /// Pages whose bounds intersect `bounds`, so whose features might.
        page_offsets: std::vec::IntoIter<u64>,
        is_in_selected_page: bool,
        bounds: Bounds,
    },
}

// TODO: can we remove this lifetime?
pub struct FeatureIter<'r, R: Read> {
    page_reader: PageReader<'r, R>,
    selection: Selection,
}

impl<R: Read> FeatureIter<'_, R> {
    pub fn try_next(&mut self) -> Result<Option<Feature>> {
        match &mut self.selection {
            Selection::All { features_left } => {
                if *features_left == 0 {
                    return Ok(None);
                }
                *features_left -= 1;
                self.page_reader.ff_past_any_header()?;
                self.page_reader.read_feature().map(Some)
            }
            Selection::Bbox {
                page_offsets,
                is_in_selected_page,
                bounds,
            } => loop {
                if !*is_in_selected_page || self.page_reader.is_page_done() {
                    let Some(page_offset) = page_offsets.next() else {
                        return Ok(None);
                    };
                    self.page_reader.ff_to_page(page_offset)?;
                    *is_in_selected_page = true;
                }
                let feature = self.page_reader.read_feature()?;
                if feature.geometry().bounds().intersects(bounds) {
                    return Ok(Some(feature));
                }
            },
        }
    }
}

#[cfg(test)]
#[cfg(feature = "writer")]
mod tests {
    use super::*;
    use crate::geometry::Bounded;
    use crate::{ensure_logging, test_data, wkt, Geometry};

    #[test]
    fn select_all_with_uncompressed_single_page() {
        select_all(false, false);
    }

    #[test]
    fn select_all_with_uncompressed_multiple_pages() {
        select_all(false, true);
    }

    #[test]
    fn select_all_with_compressed_single_page() {
        select_all(true, false);
    }

    #[test]
    fn select_all_with_compressed_multiple_pages() {
        select_all(true, true);
    }

    fn select_all(is_compressed: bool, multiple_pages: bool) {
        ensure_logging();
        let output = if multiple_pages {
            test_data::small_pages(4, is_compressed)
        } else {
            test_data::points(4, is_compressed)
        };

        let reader = Reader::new(output.as_slice()).unwrap();
        let mut feature_iter = reader.select_all().unwrap();

        let mut geometries = vec![];
        while let Some(feature) = feature_iter.try_next().unwrap() {
            geometries.push(feature.geometry().clone());
        }

        // slightly re-ordered vs. input because of hilbert
        assert_eq!(
            geometries,
            vec![
                Geometry::Point(wkt!(POINT(3 3))),
                Geometry::Point(wkt!(POINT(2 2))),
                Geometry::Point(wkt!(POINT(1 1))),
                Geometry::Point(wkt!(POINT(0 0))),
            ]
        );
    }

    #[test]
    fn bbox_with_uncompressed_single_page() {
        bbox(false, false);
    }

    #[test]
    fn bbox_with_uncompressed_multiple_pages() {
        bbox(false, true);
    }

    #[test]
    fn bbox_with_compressed_single_page() {
        bbox(true, false);
    }

    #[test]
    fn bbox_with_compressed_multiple_pages() {
        bbox(true, true);
    }

    fn bbox(is_compressed: bool, multiple_pages: bool) {
        let output = if multiple_pages {
            test_data::small_pages(4, is_compressed)
        } else {
            test_data::points(4, is_compressed)
        };
        let reader = Reader::new(output.as_slice()).unwrap();

        let bounds = wkt!(RECT(1 1,2 2));
        let mut features = reader.select_bbox(&bounds).unwrap();
        assert_eq!(
            features.try_next().unwrap().unwrap().geometry(),
            &wkt!(POINT(2 2)).into()
        );
        assert_eq!(
            features.try_next().unwrap().unwrap().geometry(),
            &wkt!(POINT(1 1)).into()
        );
        assert!(features.try_next().unwrap().is_none());
    }

    #[test]
    fn dictionary() {
        let bytes = test_data::small_pages_with_dictionary(1000);
        let reader = Reader::new(bytes.as_slice()).unwrap();
        assert!(reader.header().dictionary_len() > 0);
        assert!(reader.header().page_count > 1);

        let mut features = reader.select_all().unwrap();
        let mut count = 0;
        while let Some(feature) = features.try_next().unwrap() {
            assert!(feature.property("name").is_some());
            count += 1;
        }
        assert_eq!(count, 1000);

        let reader = Reader::new(bytes.as_slice()).unwrap();
        let bounds = wkt!(RECT(100 100,199 199));
        let mut features = reader.select_bbox(&bounds).unwrap();
        let mut count = 0;
        while let Some(feature) = features.try_next().unwrap() {
            assert!(bounds.intersects(&feature.geometry().bounds()));
            count += 1;
        }
        assert_eq!(count, 100);
    }

    #[test]
    fn bbox_matches_brute_force() {
        let features = test_data::grid_features();
        let bytes = test_data::write_with_index(&features);
        for bounds in test_data::grid_queries() {
            let reader = Reader::new(bytes.as_slice()).unwrap();
            let mut results = reader.select_bbox(&bounds).unwrap();
            let mut names = vec![];
            while let Some(feature) = results.try_next().unwrap() {
                names.push(test_data::feature_name(&feature));
            }
            names.sort();
            assert_eq!(
                names,
                test_data::expected_names(&features, &bounds),
                "{bounds:?}"
            );
        }
    }
}
