//! Sinomo Object: the binary format Sinomo exchanges and stores structured
//! data in.
//!
//! The format is specified in `docs/sinomo-object-format.md`. This crate
//! holds its owned values, its borrowed views, the encoder that the value
//! tree and serde both write through, the serde reader, the layouts that
//! describe a structure's memory, and the shared definitions that give names
//! and templates their ids.

use thiserror::Error;

mod definitions;
mod encode;
mod id_text;
#[cfg(feature = "serde")]
mod input;
mod keys;
mod layout;
mod reader;
#[cfg(feature = "serde")]
mod serde_de;
#[cfg(feature = "serde")]
pub mod serde_ext;
pub mod text;
mod types;
mod value;
mod view;

#[cfg(all(test, feature = "serde"))]
mod tests;

pub use definitions::{SharedDefinitions, SharedTemplate};
pub use encode::SobjOutput;
pub use id_text::{id_from_text, id_text_bytes, id_to_text, timestamp_to_text};
pub use layout::{
    FixedLayoutRecord, Layout, LayoutField, LayoutValue, fixed_layout_record_bytes,
    fixed_layout_records_from_bytes,
};
pub use types::{Type, tag};
pub use value::{
    Array, BorrowedDocumentParts, Document, Field, Object, Record, TypedList, Value,
    bytes_document_parts, fixed_layout_records_document_parts,
};
pub use view::edit::{rename_key, replace_scalar};
pub use view::{
    ArrayView, DocumentHeader, DocumentView, ElementView, ExtensionView, ListValues, ListView,
    ObjectFields, ObjectView, RecordFields, RecordView, SomeView, document_header,
};

/// The first four bytes of every document.
pub const MAGIC: &[u8; 4] = b"SOBJ";

/// The version of the format this crate writes and reads.
pub const FORMAT_VERSION: u16 = 2;

/// The header flag of a document whose values lie at aligned offsets.
pub(crate) const FLAG_ALIGNED: u8 = 1;
/// The header flag of a document written with a shared set.
pub(crate) const FLAG_SHARED: u8 = 2;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum Error {
    #[error("unexpected end of input")]
    UnexpectedEof,
    #[error("invalid magic")]
    InvalidMagic,
    #[error("format version {0} is not the version this reader implements")]
    UnsupportedFormatVersion(u16),
    #[error("invalid length mode {0}")]
    InvalidLengthMode(u8),
    #[error("reserved document flags are set: 0x{0:02X}")]
    InvalidFlags(u8),
    #[error("document length mismatch: expected {expected}, actual {actual}")]
    DocumentLengthMismatch { expected: u64, actual: u64 },
    #[error("unexpected content version: expected {expected}, actual {actual}")]
    UnexpectedVersionId { expected: u16, actual: u16 },
    #[error("decode limit `{limit}` exceeded: maximum {max}, actual {actual}")]
    DecodeLimitExceeded {
        limit: &'static str,
        max: u64,
        actual: u64,
    },
    #[error("invalid type id 0x{0:02X}")]
    InvalidTypeId(u8),
    #[error("unsupported type id 0x{0:02X}")]
    UnsupportedTypeId(u8),
    #[error("invalid utf-8 string")]
    InvalidUtf8,
    #[error("invalid boolean byte {0}")]
    InvalidBoolean(u8),
    #[error("length {0} does not fit the document's length mode")]
    LengthOverflow(u64),
    #[error("length value does not fit in usize")]
    LengthTooLarge,
    #[error("duplicate object key `{0}`")]
    DuplicateKey(String),
    #[error("definitions repeat the name `{0}`")]
    DuplicateName(String),
    #[error("shared name {0} is not defined")]
    UnknownName(u64),
    #[error("shared template {0} is not defined")]
    UnknownTemplate(u64),
    #[error("the reference {0} names no definition that begins before it")]
    InvalidReference(u64),
    #[error(
        "the document refers to shared definitions {shared_id}, which the reader does not hold"
    )]
    UnknownDefinitions { shared_id: u64 },
    #[error("the document's shared definitions differ from the reader's")]
    DefinitionsMismatch,
    #[error("value does not match declared type")]
    TypeMismatch,
    #[error("a container's content does not end at its size")]
    ContainerSizeMismatch,
    #[error("bytes follow the document's element")]
    TrailingBytes,
    #[error("array element size is zero")]
    ZeroArrayElementSize,
    #[error("array byte length mismatch")]
    ArrayByteLengthMismatch,
    #[error("invalid layout: {0}")]
    InvalidLayout(&'static str),
    #[error("a fixed-bytes type has no bytes")]
    EmptyFixedBytes,
    #[error("fixed-layout payload is not aligned to {alignment}-byte boundary")]
    UnalignedFixedLayoutPayload { alignment: usize },
    #[error("fixed-layout payload requires a little-endian target")]
    UnsupportedFixedLayoutEndian,
    #[error("integer overflow while calculating size")]
    SizeOverflow,
    #[error("resource exhausted while allocating {requested_bytes} bytes for {context}")]
    ResourceExhausted {
        context: &'static str,
        requested_bytes: usize,
    },
    #[error("text format error: {0}")]
    Text(String),
    #[cfg(feature = "serde")]
    #[error("serde error: {0}")]
    Serde(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// The width of every length, count, size, offset and reference of a
/// document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LengthMode {
    U16,
    U32,
    U64,
}

impl LengthMode {
    /// The mode's code in a document's metadata: its width in bytes.
    pub const fn code(self) -> u8 {
        self.width() as u8
    }

    pub fn from_code(code: u8) -> Result<Self> {
        match code {
            2 => Ok(Self::U16),
            4 => Ok(Self::U32),
            8 => Ok(Self::U64),
            other => Err(Error::InvalidLengthMode(other)),
        }
    }

    pub const fn width(self) -> usize {
        match self {
            Self::U16 => 2,
            Self::U32 => 4,
            Self::U64 => 8,
        }
    }

    /// The largest value a length of this mode holds.
    pub const fn max(self) -> u64 {
        match self {
            Self::U16 => u16::MAX as u64,
            Self::U32 => u32::MAX as u64,
            Self::U64 => u64::MAX,
        }
    }

    /// The high bit of a length, which marks a key or a reference as the id
    /// of a shared definition.
    pub(crate) const fn flag(self) -> u64 {
        1 << (8 * self.width() - 1)
    }

    /// The bytes of `value` as a length; the first [`LengthMode::width`]
    /// bytes of the result.
    #[inline]
    pub(crate) fn bytes(self, value: u64) -> Result<[u8; 8]> {
        if value > self.max() {
            return Err(Error::LengthOverflow(value));
        }
        Ok(value.to_le_bytes())
    }

    /// Reads a length from the first [`LengthMode::width`] bytes of `bytes`.
    #[inline]
    pub(crate) fn read(self, bytes: &[u8]) -> u64 {
        match self {
            Self::U16 => u64::from(u16::from_le_bytes([bytes[0], bytes[1]])),
            Self::U32 => u64::from(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
            Self::U64 => u64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]),
        }
    }
}

/// Resource limits applied while decoding an untrusted document.
///
/// The default bounds only the depth of nesting. Network and storage
/// boundaries select tighter values for their own budgets through
/// [`DecodeOptions`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeLimits {
    pub max_document_bytes: u64,
    pub max_nesting_depth: usize,
    pub max_container_items: u64,
    pub max_string_bytes: u64,
    pub max_bytes_value_bytes: u64,
}

impl DecodeLimits {
    pub const fn standard() -> Self {
        Self {
            max_document_bytes: u64::MAX,
            max_nesting_depth: 128,
            max_container_items: u64::MAX,
            max_string_bytes: u64::MAX,
            max_bytes_value_bytes: u64::MAX,
        }
    }
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self::standard()
    }
}

/// Decode policy shared by views and the serde adapters.
#[derive(Debug, Clone, Copy, Default)]
pub struct DecodeOptions {
    /// The content version the application expects the document to declare.
    pub expected_version_id: Option<u16>,
    pub limits: DecodeLimits,
    /// The shared definitions the reader holds. A document that is written
    /// with a shared set is read only with that set.
    pub definitions: Option<&'static SharedDefinitions>,
}

impl DecodeOptions {
    pub const fn new(limits: DecodeLimits) -> Self {
        Self {
            expected_version_id: None,
            limits,
            definitions: None,
        }
    }

    /// Requires the document to declare this content version.
    pub const fn with_expected_version_id(mut self, version_id: u16) -> Self {
        self.expected_version_id = Some(version_id);
        self
    }

    pub const fn with_definitions(mut self, definitions: &'static SharedDefinitions) -> Self {
        self.definitions = Some(definitions);
        self
    }
}

pub(crate) fn ensure_limit(limit: &'static str, actual: u64, max: u64) -> Result<()> {
    if actual > max {
        return Err(Error::DecodeLimitExceeded { limit, max, actual });
    }
    Ok(())
}
