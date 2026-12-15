#[macro_use]
extern crate log;

mod bounds;
mod error;
mod feature;
mod geometry;
mod http_reader;

use bincode::config::{Configuration, Fixint, LittleEndian};
use bincode::enc::write::SizeWriter;
pub use http_reader::{FeatureStream, HttpReader};
mod format;
pub mod inspector;
pub(crate) mod io;
mod packed_r_tree;
mod reader;
#[cfg(test)]
#[cfg(feature = "writer")]
mod test_data;
mod wkt;

#[cfg(feature = "writer")]
mod writer;

pub use bounds::Bounds;
pub use error::{Error, Result};
use format::{Compression, PageHeader};
pub use geometry::{
    Geometry, GeometryCollection, LineString, LngLat, MultiLineString, MultiPoint, MultiPolygon,
    Point, Polygon,
};
use packed_r_tree::PackedRTree;
pub use reader::{FeatureIter, Reader};
#[cfg(feature = "writer")]
pub use writer::Writer;

#[cfg(target_arch = "wasm32")]
use futures_util::io as asyncio;
#[cfg(not(target_arch = "wasm32"))]
use tokio::io as asyncio;

pub use crate::feature::{Feature, Properties, PropertyValue};
use serde::{Deserialize, Serialize};

// How large should we make each page of feature data
// before starting a new page.
#[cfg(feature = "writer")]
pub(crate) const DEFAULT_PAGE_SIZE_GOAL: u64 = 1024 * 64;

// The new `standard()` encoding enables variable int encoding, so we stick with "legacy".
//
// Firstly, varints are unacceptable index nodes, which need to be a fixed size so we can
// randomly seek to specific nodes without deserializing the entire index.
// Secondly, though we could in theory use varint encoding for feature data, and it is significantly
// space saving for uncompressed data, it's a much more modest space improvement when applying
// generic (zstd) compression.
static BINCODE_CONFIG: Configuration<LittleEndian, Fixint> = bincode::config::legacy();

pub(crate) fn serialized_size<T>(value: &T) -> Result<u64>
where
    T: serde::Serialize + ?Sized,
{
    let mut size_writer = SizeWriter::default();
    bincode::serde::encode_into_writer(value, &mut size_writer, BINCODE_CONFIG)?;
    Ok(size_writer
        .bytes_written
        .try_into()
        .expect("non-negative total size"))
}

#[cfg(feature = "writer")]
pub(crate) fn serialize_into<W, T>(mut writer: W, value: &T) -> Result<()>
where
    W: std::io::Write,
    T: serde::Serialize + ?Sized,
{
    let _write_len = bincode::serde::encode_into_std_write(value, &mut writer, BINCODE_CONFIG)?;
    Ok(())
}

pub fn deserialize_from<R, T>(mut reader: R) -> Result<T>
where
    R: std::io::Read,
    T: serde::de::DeserializeOwned,
{
    Ok(bincode::serde::decode_from_std_read(
        &mut reader,
        BINCODE_CONFIG,
    )?)
}

const MAGIC: [u8; 3] = *b"gmd";
const FORMAT_VERSION: u8 = 2;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Header {
    is_compressed: bool,
    // REVIEW: do we need page count?
    page_count: u64,
    feature_count: u64,
    /// Uncompressed bytes per page the writer aimed for. Readers size their HTTP requests by it.
    page_size_goal: u32,
    /// Length of the zstd dictionary that follows the index. 0 if pages don't use one.
    dictionary_len: u32,
    /// Length of all pages, with their headers.
    feature_data_len: u64,
}

impl Header {
    fn new(is_compressed: bool) -> Self {
        Self {
            is_compressed,
            page_count: 0,
            feature_count: 0,
            page_size_goal: 0,
            dictionary_len: 0,
            feature_data_len: 0,
        }
    }

    pub fn page_size_goal(&self) -> u64 {
        self.page_size_goal as u64
    }

    pub fn dictionary_len(&self) -> u64 {
        self.dictionary_len as u64
    }

    pub fn feature_data_len(&self) -> u64 {
        self.feature_data_len
    }

    /// Levels in the spatial index, including the leaves.
    pub fn index_depth(&self) -> usize {
        self.index().node_ranges_by_level().len()
    }

    /// The spatial index, with one leaf per page.
    pub(crate) fn index(&self) -> PackedRTree {
        PackedRTree::new(self.page_count)
    }

    pub(crate) fn encoded_len() -> u64 {
        let header = Self::new(false);
        MAGIC.len() as u64 + 1 + serialized_size(&header).expect("header has a fixed size")
    }

    /// Where the spatial index begins, right after the header.
    pub(crate) fn index_offset(&self) -> u64 {
        Self::encoded_len()
    }

    pub(crate) fn dictionary_offset(&self) -> u64 {
        self.index_offset() + self.index().index_size()
    }

    /// Where the pages begin, after the header, index, and dictionary.
    pub(crate) fn feature_data_offset(&self) -> u64 {
        self.dictionary_offset() + self.dictionary_len()
    }

    #[cfg(feature = "writer")]
    pub(crate) fn write_to(&self, mut writer: impl std::io::Write) -> Result<()> {
        writer.write_all(&MAGIC)?;
        writer.write_all(&[FORMAT_VERSION])?;
        serialize_into(writer, self)
    }

    pub(crate) fn read_from(mut reader: impl std::io::Read) -> Result<Self> {
        let mut preamble = [0u8; 4];
        reader.read_exact(&mut preamble)?;
        let [magic @ .., version] = preamble;
        if magic != MAGIC {
            return Err(Error::NotGeomedea);
        }
        if version != FORMAT_VERSION {
            return Err(Error::UnsupportedFormatVersion(version));
        }
        let header: Self = deserialize_from(reader)?;
        if !header.is_compressed && header.dictionary_len > 0 {
            return Err(Error::InvalidHeader("dictionary without compression"));
        }
        Ok(header)
    }
}

#[cfg(test)]
fn ensure_logging() {
    use std::io::Write;

    let debug = true;
    let result = if debug {
        env_logger::builder()
            .format(|buf, record| {
                let file = record.file().unwrap_or("?");
                let line = record
                    .line()
                    .map(|line| line.to_string())
                    .unwrap_or("?".to_string());
                let file_location = format!("{file}:{line:3}");
                let module = record.module_path().unwrap_or("?");
                writeln!(
                    buf,
                    "[ {log_level} {module} {file_location} ] {args}",
                    log_level = record.level(),
                    args = record.args()
                )
            })
            .try_init()
    } else {
        env_logger::try_init()
    };
    if let Err(e) = result {
        eprintln!("Error setting up logging: {e:?}")
    }
}

#[cfg(feature = "writer")]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::feature::Properties;

    #[test]
    fn empty_uncompressed() {
        empty(false)
    }
    #[test]
    fn empty_compressed() {
        empty(true)
    }

    fn empty(is_compressed: bool) {
        let mut output = vec![];
        {
            let writer = Writer::new(&mut output, is_compressed).unwrap();
            writer.finish().unwrap();
        }
        assert_eq!(output.len(), 71);

        let reader = Reader::new(output.as_slice()).unwrap();
        assert!(reader.select_all().unwrap().try_next().unwrap().is_none());
    }

    #[test]
    fn roundtrip() {
        let mut output = vec![];
        {
            let mut writer = Writer::new(&mut output, false).unwrap();
            let geometry = Geometry::from(wkt! { POINT(1 2) });

            let feature = Feature::new(geometry, Properties::empty());
            writer.add_feature(&feature).unwrap();
            writer.finish().unwrap();
        }

        let reader = Reader::new(output.as_slice()).unwrap();
        let mut features = reader.select_all().unwrap();
        let feature = features.try_next().unwrap().unwrap();
        assert_eq!(
            feature.geometry(),
            &Geometry::Point(LngLat::degrees(1.0, 2.0))
        );
        assert!(features.try_next().unwrap().is_none());
    }

    #[test]
    fn serialize_header() {
        let header = Header {
            is_compressed: false,
            page_count: 1,
            feature_count: 3,
            page_size_goal: 0x10000,
            dictionary_len: 0x20,
            feature_data_len: 0x30,
        };
        let mut output = vec![];
        header.write_to(&mut output).unwrap();
        #[rustfmt::skip]
        let expected: &[u8] = &[
            b'g', b'm', b'd', 0x02,
            0x00, // is_compressed
            0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // page_count
            0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // feature_count
            0x00, 0x00, 0x01, 0x00, // page_size_goal
            0x20, 0x00, 0x00, 0x00, // dictionary_len
            0x30, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // feature_data_len
        ];
        assert_eq!(expected, &output);
        assert_eq!(Header::encoded_len(), output.len() as u64);
    }

    #[test]
    fn reject_unrecognized_preamble() {
        let mut bytes = test_data::small_pages(4, true);

        bytes[MAGIC.len()] = 3;
        let err = Reader::new(bytes.as_slice()).unwrap_err();
        assert!(matches!(err, Error::UnsupportedFormatVersion(3)), "{err:?}");

        bytes[0] = b'x';
        let err = Reader::new(bytes.as_slice()).unwrap_err();
        assert!(matches!(err, Error::NotGeomedea), "{err:?}");
    }
}
