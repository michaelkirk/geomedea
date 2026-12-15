use thiserror::Error;

#[derive(Error, Debug)]
pub enum Error {
    #[error(transparent)]
    BincodeDecode(#[from] bincode::error::DecodeError),
    #[error(transparent)]
    BincodeEncode(#[from] bincode::error::EncodeError),
    #[error(transparent)]
    IO(#[from] std::io::Error),
    #[error(transparent)]
    HTTP(#[from] streaming_http_range_client::Error),
    #[error("Invalid header: {0}")]
    InvalidHeader(&'static str),
    #[error("Not a geomedea file")]
    NotGeomedea,
    #[error("Unsupported geomedea format version: {0}")]
    UnsupportedFormatVersion(u8),
}
pub type Result<T> = std::result::Result<T, Error>;
