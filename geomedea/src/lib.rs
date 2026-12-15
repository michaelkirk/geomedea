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
use format::{FeatureLocation, PageHeader};
pub use geometry::{
    Geometry, GeometryCollection, LineString, LngLat, MultiLineString, MultiPoint, MultiPolygon,
    Point, Polygon,
};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FormatVersion {
    /// Predates the magic/version preamble. The file starts directly with `is_compressed`.
    V1 = 1,
    #[default]
    V2 = 2,
}

impl FormatVersion {
    /// V1 if the file starts with a V1 `is_compressed` bool, which can never be the first byte of MAGIC.
    /// Otherwise V2, though a V2 preamble may still turn out to be invalid.
    pub(crate) fn starting_with(first_byte: u8) -> Self {
        match first_byte {
            0 | 1 => Self::V1,
            _ => Self::V2,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Header {
    #[serde(skip)]
    format_version: FormatVersion,
    is_compressed: bool,
    // REVIEW: do we need page count?
    page_count: u64,
    feature_count: u64,
}

impl Header {
    #[cfg(feature = "writer")]
    fn new(is_compressed: bool) -> Self {
        Self {
            format_version: FormatVersion::V2,
            is_compressed,
            page_count: 0,
            feature_count: 0,
        }
    }

    pub fn format_version(&self) -> FormatVersion {
        self.format_version
    }

    pub(crate) fn encoded_len_for(format_version: FormatVersion) -> u64 {
        Self {
            format_version,
            is_compressed: false,
            page_count: 0,
            feature_count: 0,
        }
        .encoded_len()
    }

    pub(crate) fn encoded_len(&self) -> u64 {
        let preamble_len = match self.format_version {
            FormatVersion::V1 => 0,
            FormatVersion::V2 => MAGIC.len() as u64 + 1,
        };
        preamble_len + serialized_size(self).expect("header has a fixed size")
    }

    #[cfg(feature = "writer")]
    pub(crate) fn write_to(&self, mut writer: impl std::io::Write) -> Result<()> {
        assert_eq!(self.format_version, FormatVersion::V2);
        writer.write_all(&MAGIC)?;
        writer.write_all(&[self.format_version as u8])?;
        serialize_into(writer, self)
    }

    pub(crate) fn read_from(mut reader: impl std::io::Read) -> Result<Self> {
        use std::io::Read;

        let mut first_byte = [0u8; 1];
        reader.read_exact(&mut first_byte)?;

        if FormatVersion::starting_with(first_byte[0]) == FormatVersion::V1 {
            let mut header: Self = deserialize_from(first_byte.as_slice().chain(reader))?;
            header.format_version = FormatVersion::V1;
            return Ok(header);
        }

        let mut rest_of_preamble = [0u8; 3];
        reader.read_exact(&mut rest_of_preamble)?;
        let [magic_1, magic_2, version] = rest_of_preamble;
        if [first_byte[0], magic_1, magic_2] != MAGIC {
            return Err(Error::NotGeomedea);
        }
        let format_version = match version {
            2 => FormatVersion::V2,
            other => return Err(Error::UnsupportedFormatVersion(other)),
        };
        let mut header: Self = deserialize_from(reader)?;
        header.format_version = format_version;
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
        assert_eq!(output.len(), 33);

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
            format_version: FormatVersion::V2,
            is_compressed: false,
            page_count: 1,
            feature_count: 3,
        };
        let mut output = vec![];
        header.write_to(&mut output).unwrap();
        let expected: &[u8] = &[
            b'g', b'm', b'd', 0x02, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        assert_eq!(expected, &output);
        assert_eq!(header.encoded_len(), output.len() as u64);
    }

    #[test]
    fn read_v1() {
        let v2_bytes = test_data::small_pages(4, true);
        let v1_bytes = &v2_bytes[MAGIC.len() + 1..];

        let reader = Reader::new(v1_bytes).unwrap();
        assert_eq!(reader.header().format_version(), FormatVersion::V1);
        assert_eq!(reader.info().header_size(), 17);

        let mut features = reader.select_all().unwrap();
        let mut count = 0;
        while features.try_next().unwrap().is_some() {
            count += 1;
        }
        assert_eq!(count, 4);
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
