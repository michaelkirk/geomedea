use crate::bounds::Bounds;
use crate::geometry::Bounded;
use crate::io::CountingWriter;
use crate::packed_r_tree::PackedRTreeWriter;
use crate::{
    deserialize_from, serialize_into, serialized_size, Feature, Header, PageHeader, Result,
    DEFAULT_PAGE_SIZE_GOAL,
};
use byteorder::{LittleEndian, WriteBytesExt};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::marker::PhantomData;
use tempfile::tempfile;

mod hilbert;

#[derive(Debug)]
pub struct Writer<W: Write> {
    inner: W,
    feature_tempfile: CountingWriter<BufWriter<File>>,
    feature_entries: Vec<FeatureEntry>,
    extent: Bounds,
    header: Header,
    /// How many bytes before rolling over to a new page, note we don't switch to a new page until
    /// after this limit is hit, so pages will be slightly larger than this size.
    page_size_goal: u64,
    /// Train a zstd dictionary of this many bytes, shared by all pages.
    dictionary_size: Option<usize>,
}

impl<W: Write> Writer<W> {
    pub fn new(inner: W, is_compressed: bool) -> Result<Self> {
        let header = Header::new(is_compressed);
        Ok(Self {
            inner,
            feature_tempfile: CountingWriter::new(BufWriter::new(tempfile()?), "feature_tempfile"),
            feature_entries: vec![],
            extent: Bounds::empty(),
            header,
            page_size_goal: DEFAULT_PAGE_SIZE_GOAL,
            dictionary_size: None,
        })
    }

    pub fn page_size_goal(&self) -> u64 {
        self.page_size_goal
    }

    pub fn set_page_size_goal(&mut self, page_size_goal: u64) {
        self.page_size_goal = page_size_goal;
    }

    /// Compress pages with a zstd dictionary of `dictionary_size` bytes trained on this file's features.
    pub fn set_dictionary_size(&mut self, dictionary_size: usize) {
        assert!(
            self.header.is_compressed,
            "a dictionary requires compression"
        );
        self.dictionary_size = Some(dictionary_size);
    }

    pub fn add_feature(&mut self, feature: &Feature) -> Result<()> {
        self.header.feature_count += 1;

        let tmp_offset = self.feature_tempfile.total_bytes_written();
        let bounds = feature.geometry().bounds();
        self.extent.extend(&bounds);
        self.feature_entries
            .push(FeatureEntry { bounds, tmp_offset });
        serialize_into(&mut self.feature_tempfile, feature)?;

        Ok(())
    }

    // TODO: do on drop?
    pub fn finish(mut self) -> Result<W> {
        let total_feature_bytes = self.feature_tempfile.total_bytes_written();
        let mut feature_buffer = self
            .feature_tempfile
            .into_inner()
            .into_inner()
            .map_err(|e| e.into_error())?;
        feature_buffer.rewind()?;
        let mut feature_reader = BufReader::new(feature_buffer);

        self.feature_entries.sort_by(|a, b| {
            // PERF: memoize hilbert on node
            let ha = hilbert::scaled_hilbert(&a.bounds.center(), &self.extent);
            let hb = hilbert::scaled_hilbert(&b.bounds.center(), &self.extent);
            hb.cmp(&ha)
        });

        let dictionary = match self.dictionary_size {
            Some(dictionary_size) => Self::train_dictionary(
                &self.feature_entries,
                &mut feature_reader,
                total_feature_bytes,
                dictionary_size,
            )?,
            None => vec![],
        };

        let (pages, page_contents) = {
            if self.header.is_compressed {
                let mut page_writer = FeatureWriter::<_, ZstdPageEncoder<_>>::new(
                    BufWriter::new(tempfile()?),
                    self.page_size_goal,
                    &dictionary,
                );
                page_writer.write_features(&self.feature_entries, &mut feature_reader)?;
                page_writer.finish()?
            } else {
                let mut page_writer = FeatureWriter::<_, UncompressedPageEncoder<_>>::new(
                    BufWriter::new(tempfile()?),
                    self.page_size_goal,
                    &dictionary,
                );
                page_writer.write_features(&self.feature_entries, &mut feature_reader)?;
                page_writer.finish()?
            }
        };

        let mut packed_r_tree = PackedRTreeWriter::new();
        let mut page_offset = 0;
        for (page_header, page_bounds) in &pages {
            packed_r_tree.push_leaf(page_bounds.clone(), page_offset);
            page_offset += page_header.encoded_len_with_header();
        }
        let page_headers: Vec<PageHeader> = pages.into_iter().map(|(header, _)| header).collect();

        self.header.page_count = page_headers.len() as u64;
        self.header.feature_data_len = page_offset;
        self.header.page_size_goal =
            u32::try_from(self.page_size_goal).expect("page_size_goal must fit in u32");
        self.header.dictionary_len =
            u32::try_from(dictionary.len()).expect("dictionary must fit in u32");

        self.header.write_to(&mut self.inner)?;
        packed_r_tree.write(&mut self.inner)?;
        self.inner.write_all(&dictionary)?;

        // Copy ordered features from tmp location to after the index
        let mut page_contents = page_contents.into_inner().map_err(|r| r.into_error())?;
        page_contents.rewind()?;
        for (page_idx, page_header) in page_headers.iter().enumerate() {
            debug!("serializing page #{page_idx} {page_header:?}");
            serialize_into(&mut self.inner, &page_header)?;
            std::io::copy(
                &mut BufReader::new(
                    (&mut page_contents).take(page_header.encoded_page_length() as u64),
                ),
                &mut self.inner,
            )?;
        }

        self.inner.flush()?;
        Ok(self.inner)
    }

    /// Samples features evenly along the (sorted) file, about 100x the dictionary size, as zstd recommends.
    fn train_dictionary<R: Read + Seek>(
        feature_entries: &[FeatureEntry],
        mut feature_reader: R,
        total_feature_bytes: u64,
        dictionary_size: usize,
    ) -> Result<Vec<u8>> {
        let sample_budget = dictionary_size as u64 * 100;
        let stride = total_feature_bytes.div_ceil(sample_budget).max(1) as usize;
        let mut samples = vec![];
        for entry in feature_entries.iter().step_by(stride) {
            feature_reader.seek(SeekFrom::Start(entry.tmp_offset))?;
            let feature: Feature = deserialize_from(&mut feature_reader)?;
            // Match the page layout: each feature is prefixed by its length.
            let mut sample = serialized_size(&feature)?.to_le_bytes().to_vec();
            serialize_into(&mut sample, &feature)?;
            samples.push(sample);
        }
        Ok(zstd::dict::from_samples(&samples, dictionary_size)?)
    }
}

trait PageEncoder<W: Write>: Write + Sized {
    fn new(inner: W, dictionary: &[u8]) -> Result<Self>;
    fn total_bytes_in(&self) -> u64;
    #[allow(unused)]
    fn total_bytes_out(&self) -> u64;
    fn finish(self) -> Result<CountingWriter<W>>;
}

#[derive(Debug)]
struct FeatureEntry {
    bounds: Bounds,
    tmp_offset: u64,
}

enum CurrentPage<W: Write, PE: PageEncoder<W>> {
    Started { page: Page<W, PE> },
    Unstarted { writer: W, next_page_id: u32 },
}

#[derive(Debug)]
struct Page<W: Write, PE: PageEncoder<W>> {
    bounds: Bounds,
    page_id: u32,
    feature_count: u32,
    encoder: PE,
    _marker: PhantomData<W>, // Do I need this?
}

impl<W: Write + Seek, PE: PageEncoder<W>> Page<W, PE> {
    pub fn new(page_id: u32, writer: W, dictionary: &[u8]) -> Result<Self> {
        let encoder = PE::new(writer, dictionary)?;
        Ok(Self {
            page_id,
            bounds: Bounds::empty(),
            feature_count: 0,
            encoder,
            _marker: PhantomData,
        })
    }

    pub fn extend(&mut self, bounds: &Bounds) {
        self.bounds.extend(bounds)
    }

    /// Returns the page's uncompressed size so far.
    fn add_feature(&mut self, feature: &Feature) -> Result<u64> {
        self.extend(&feature.geometry().bounds());
        self.feature_count += 1;

        let serialized_size = serialized_size(feature)?;
        if let Err(e) = self.encoder.write_u64::<LittleEndian>(serialized_size) {
            todo!("Error while serializing size: {e:?}. Poison state to make it clear the writer is corrupted and not usable from this point");
        }
        if let Err(e) = serialize_into(&mut self.encoder, feature) {
            todo!("Error while serializing: {e:?}. Poison state to make it clear the writer is corrupted and not usable from this point");
        }
        debug!("wrote {feature:?} to page {}", self.page_id);

        let page_size = self.encoder.total_bytes_in();
        debug!("page size (uncompressed): {page_size}");

        Ok(page_size)
    }

    fn finish(self) -> Result<((PageHeader, Bounds), CountingWriter<W>)> {
        let decoded_page_length = self.encoder.total_bytes_in() as u32;
        let writer = self.encoder.finish()?;
        let encoded_page_length =
            u32::try_from(writer.total_bytes_written()).expect("page must be less than u32 bytes");
        let header = PageHeader::new(encoded_page_length, decoded_page_length, self.feature_count);
        Ok(((header, self.bounds), writer))
    }
}

struct FeatureWriter<'d, W: Write, PE: PageEncoder<W>> {
    dictionary: &'d [u8],
    current_page: Option<CurrentPage<W, PE>>,
    finished_pages: Vec<(PageHeader, Bounds)>,
    page_size_goal: u64,
}

impl<'d, W: Write + Seek, PE: PageEncoder<W>> FeatureWriter<'d, W, PE> {
    fn new(writer: W, page_size_goal: u64, dictionary: &'d [u8]) -> Self {
        let current_page = CurrentPage::Unstarted {
            writer,
            next_page_id: 0,
        };
        Self {
            dictionary,
            current_page: Some(current_page),
            finished_pages: vec![],
            page_size_goal,
        }
    }

    fn finish(mut self) -> Result<(Vec<(PageHeader, Bounds)>, W)> {
        let writer = match self
            .current_page
            .take()
            .expect("we always replace current_page")
        {
            CurrentPage::Started { page } => {
                let (finished_page, writer) = page.finish()?;
                self.finished_pages.push(finished_page);
                writer.into_inner()
            }
            CurrentPage::Unstarted { writer, .. } => writer,
        };

        if self.finished_pages.is_empty() {
            self.finished_pages
                .push((PageHeader::new(0, 0, 0), Bounds::empty()));
        }
        Ok((self.finished_pages, writer))
    }

    fn write_features<R: Read + Seek>(
        &mut self,
        feature_entries: &[FeatureEntry],
        mut feature_reader: R,
    ) -> Result<()> {
        for tmp_feature in feature_entries {
            feature_reader.seek(SeekFrom::Start(tmp_feature.tmp_offset))?;
            let feature: Feature = deserialize_from(&mut feature_reader)?;
            self.add_feature(&feature)?;
        }
        Ok(())
    }

    /// If this method errors, this writer may be left in a corrupt state. You must create a new
    /// writer.
    ///
    fn add_feature(&mut self, feature: &Feature) -> Result<()> {
        let mut page = match self
            .current_page
            .take()
            .expect("we always replace page_writer")
        {
            CurrentPage::Started { page } => page,
            CurrentPage::Unstarted {
                writer,
                next_page_id,
            } => Page::new(next_page_id, writer, self.dictionary)?,
        };

        let page_size = page.add_feature(feature)?;

        // TODO: move this into CurrentPage?
        let next_page = if page_size > self.page_size_goal {
            let page_id = page.page_id;
            let next_page_id = page.page_id + 1;
            let (finished_page, writer) = page.finish()?;
            self.finished_pages.push(finished_page);
            assert_eq!(next_page_id as usize, self.finished_pages.len());

            debug!(
                "Finished page {page_id} with {bytes_written} bytes written to output.",
                bytes_written = writer.total_bytes_written(),
            );

            CurrentPage::Unstarted {
                writer: writer.into_inner(),
                next_page_id,
            }
        } else {
            CurrentPage::Started { page }
        };

        std::mem::swap(&mut self.current_page, &mut Some(next_page));
        Ok(())
    }
}

struct ZstdPageEncoder<W: Write> {
    counting_zstd_encoder: CountingWriter<zstd::Encoder<'static, CountingWriter<W>>>,
}

impl<W: Write> PageEncoder<W> for ZstdPageEncoder<W> {
    fn new(write: W, dictionary: &[u8]) -> Result<Self> {
        let counting_writer = CountingWriter::new(write, "ZstdPageEncoder output");
        let counting_zstd_encoder = CountingWriter::new(
            zstd::Encoder::with_dictionary(counting_writer, 0, dictionary)?,
            "ZstdPageEncoder input",
        );
        Ok(Self {
            counting_zstd_encoder,
        })
    }

    fn total_bytes_in(&self) -> u64 {
        self.counting_zstd_encoder.total_bytes_written()
    }

    fn total_bytes_out(&self) -> u64 {
        self.counting_zstd_encoder
            .inner()
            .get_ref()
            .total_bytes_written()
    }

    fn finish(self) -> Result<CountingWriter<W>> {
        Ok(self.counting_zstd_encoder.into_inner().finish()?)
    }
}

impl<W: Write> Write for ZstdPageEncoder<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        Write::write(&mut self.counting_zstd_encoder, buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Write::flush(&mut self.counting_zstd_encoder)
    }
}

struct UncompressedPageEncoder<W: Write> {
    inner: CountingWriter<W>,
}

impl<W: Write> PageEncoder<W> for UncompressedPageEncoder<W> {
    fn new(inner: W, dictionary: &[u8]) -> Result<Self> {
        assert!(
            dictionary.is_empty(),
            "uncompressed pages can't use a dictionary"
        );
        Ok(Self {
            inner: CountingWriter::new(inner, "UncompressedPageEncoder"),
        })
    }

    fn total_bytes_in(&self) -> u64 {
        self.inner.total_bytes_written()
    }

    fn total_bytes_out(&self) -> u64 {
        self.inner.total_bytes_written()
    }

    fn finish(self) -> Result<CountingWriter<W>> {
        Ok(self.inner)
    }
}

impl<W: Write> Write for UncompressedPageEncoder<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        Write::write(&mut self.inner, buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Write::flush(&mut self.inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ensure_logging, wkt};

    mod test_sizes {
        use super::*;
        use crate::feature::Properties;

        #[test]
        fn uncompressed_page_offsets() {
            test_page_offsets(false)
        }

        #[test]
        fn compressed_page_offsets() {
            test_page_offsets(true)
        }

        fn test_page_offsets(is_compressed: bool) {
            ensure_logging();
            let multipoint = wkt! { MULTIPOINT(1 2,11 12,-1 -2,-11 -12) };
            let mut output = vec![];
            {
                let mut writer = Writer::new(&mut output, is_compressed).unwrap();
                writer.page_size_goal = 15;
                for point in multipoint.points() {
                    let geometry = point.clone().into();
                    let feature = Feature::new(geometry, Properties::empty());
                    writer.add_feature(&feature).unwrap();
                }
                writer.finish().unwrap();
            }

            if is_compressed {
                assert_eq!(321, output.len());
            } else {
                assert_eq!(301, output.len());
            }
        }
    }
}
