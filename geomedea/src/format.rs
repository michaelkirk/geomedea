use crate::{deserialize_from, serialized_size, Error, Result};
use bytes::Bytes;
use ruzstd::decoding::{Dictionary, FrameDecoder, StreamingDecoder};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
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
    #[cfg(feature = "writer")]
    pub fn encoded_len_with_header(&self) -> u64 {
        Self::serialized_size() as u64 + self.encoded_page_length as u64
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

    /// Reads the header at the start of `page`, returning it and the page's content.
    pub fn split_page(page: Bytes) -> Result<(Self, Bytes)> {
        let header_len = Self::serialized_size();
        if page.len() < header_len {
            return Err(invalid_data("page is shorter than its header"));
        }
        let header: Self = deserialize_from(&page[..header_len])?;
        let content_end = header_len + header.encoded_page_length as usize;
        let content = page
            .get(header_len..content_end)
            .ok_or_else(|| invalid_data("page is shorter than its header says"))?;
        Ok((header, page.slice_ref(content)))
    }
}

/// How page contents are encoded.
#[derive(Debug, Clone)]
pub(crate) enum Compression {
    None,
    Zstd,
    ZstdWithDictionary(Arc<[u8]>),
}

impl Compression {
    pub fn new(is_compressed: bool, dictionary: Vec<u8>) -> Result<Self> {
        Ok(match (is_compressed, dictionary.is_empty()) {
            (false, _) => Self::None,
            (true, true) => Self::Zstd,
            (true, false) => {
                // Validate up front so page decoding can't fail on a bad dictionary.
                Dictionary::decode_dict(&dictionary).map_err(invalid_data)?;
                Self::ZstdWithDictionary(dictionary.into())
            }
        })
    }

    /// A zstd frame decoder with this file's dictionary, if any.
    pub fn frame_decoder(&self) -> FrameDecoder {
        let mut decoder = FrameDecoder::new();
        if let Self::ZstdWithDictionary(dictionary) = self {
            let dictionary = Dictionary::decode_dict(dictionary).expect("validated in `new`");
            decoder
                .add_dict(dictionary)
                .expect("add_dict is infallible");
        }
        decoder
    }

    /// Decodes a page's content, as stored after its header.
    pub fn decode_page(&self, content: Bytes, decoded_page_length: u32) -> Result<Bytes> {
        if let Self::None = self {
            return Ok(content);
        }
        let mut decoded = Vec::with_capacity(decoded_page_length as usize);
        StreamingDecoder::new_with_decoder(content.as_ref(), self.frame_decoder())
            .map_err(invalid_data)?
            .read_to_end(&mut decoded)?;
        Ok(decoded.into())
    }
}

pub(crate) fn invalid_data(e: impl std::fmt::Display) -> Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()).into()
}
