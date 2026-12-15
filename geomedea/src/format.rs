use crate::{serialized_size, Result};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::io::Read;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FeatureLocation {
    /// How far into the feature data does this feature's page start?
    pub(crate) page_starting_offset: u64,
    /// The byte offset of this feature within its (uncompressed) page
    pub(crate) feature_offset: u32,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub(crate) struct PageHeader {
    /// The number of bytes on disk. The actual content bytes might be more or less if
    /// the page is compressed. (hopefully less!)
    encoded_page_length: u32,

    /// The number of bytes after decompression. This is the number of bytes that will be
    /// read from the page to decode the features.
    decoded_page_length: u32,

    /// How many features are in this page.
    feature_count: u32,
}

impl PageHeader {
    #[cfg(feature = "writer")]
    pub fn new(encoded_page_length: u32, decoded_page_length: u32, feature_count: u32) -> Self {
        Self {
            encoded_page_length,
            decoded_page_length,
            feature_count,
        }
    }

    pub fn serialized_size() -> usize {
        // Assumes the PageHeader serialization is fixed. We'll have to revisit if this every changes.
        let value = serialized_size(&Self::default()).expect("valid serialization size");
        debug_assert_eq!(value, 12, "If PageHeader fields are changed, this assertion can be updated, but it *must* remain a fixed size - e.g. no dynamically sized types like a Vec");
        value as usize
    }
    pub fn encoded_page_length(&self) -> u32 {
        self.encoded_page_length
    }
    pub fn feature_count(&self) -> u32 {
        self.feature_count
    }
    pub fn decoded_page_length(&self) -> u32 {
        self.decoded_page_length
    }

    /// Decodes the page content stored after this header.
    pub fn decode(&self, content: &[u8], is_compressed: bool) -> Result<Bytes> {
        if !is_compressed {
            return Ok(Bytes::copy_from_slice(content));
        }
        let mut decoded = Vec::with_capacity(self.decoded_page_length as usize);
        ruzstd::decoding::StreamingDecoder::new(content)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?
            .read_to_end(&mut decoded)?;
        Ok(decoded.into())
    }
}
