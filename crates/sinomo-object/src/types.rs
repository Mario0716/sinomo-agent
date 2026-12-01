//! Element tags and the types of values that carry no tag.

use std::sync::Arc;

use super::layout::Layout;
use super::{Error, LengthMode, Result};

/// The one-byte tags of elements and the codes of types.
pub mod tag {
    pub const PADDING: u8 = 0x00;
    pub const NULL: u8 = 0x01;
    pub const FALSE: u8 = 0x02;
    pub const TRUE: u8 = 0x03;
    /// The code of the boolean type; as an element a boolean is `FALSE` or `TRUE`.
    pub const BOOLEAN: u8 = 0x02;
    pub const UINT8: u8 = 0x04;
    pub const INT8: u8 = 0x05;
    pub const UINT16: u8 = 0x06;
    pub const INT16: u8 = 0x07;
    pub const UINT32: u8 = 0x08;
    pub const INT32: u8 = 0x09;
    pub const UINT64: u8 = 0x0A;
    pub const INT64: u8 = 0x0B;
    pub const FLOAT32: u8 = 0x0C;
    pub const FLOAT64: u8 = 0x0D;
    pub const ID: u8 = 0x0E;
    pub const TIMESTAMP: u8 = 0x0F;
    pub const STRING: u8 = 0x10;
    pub const BYTES: u8 = 0x11;
    pub const NAME: u8 = 0x12;
    /// The element `some`, and the code of the optional type.
    pub const SOME: u8 = 0x13;
    pub const VARIANT: u8 = 0x14;
    pub const OBJECT: u8 = 0x20;
    pub const LIST: u8 = 0x21;
    pub const TYPED_LIST: u8 = 0x22;
    pub const ARRAY: u8 = 0x23;
    pub const RECORD: u8 = 0x24;
    pub const STRUCTURE: u8 = 0x25;
    pub const INSTANCE: u8 = 0x26;
    pub const PARTIAL_INSTANCE: u8 = 0x27;
    /// A layout's definition, which stands where padding may.
    pub const LAYOUT: u8 = 0x28;
    /// Begins the pairs a partial instance adds to its keys.
    pub const TAIL: u8 = 0x29;
    pub const ANY: u8 = 0x30;
    pub const FIXED_BYTES: u8 = 0x31;
    pub const INLINE_ARRAY: u8 = 0x32;
    pub const EXTENSION_FIRST: u8 = 0x80;

    /// The size of the scalar with this tag, for the tags `UINT8..=TIMESTAMP`.
    #[inline]
    pub const fn scalar_size(tag: u8) -> Option<usize> {
        match tag {
            UINT8 | INT8 => Some(1),
            UINT16 | INT16 => Some(2),
            UINT32 | INT32 | FLOAT32 => Some(4),
            UINT64 | INT64 | FLOAT64 | TIMESTAMP => Some(8),
            ID => Some(16),
            _ => None,
        }
    }

    /// The alignment of the scalar with this tag: its size, except that an
    /// id is bytes.
    #[inline]
    pub const fn scalar_alignment(tag: u8) -> usize {
        match tag {
            UINT16 | INT16 => 2,
            UINT32 | INT32 | FLOAT32 => 4,
            UINT64 | INT64 | FLOAT64 | TIMESTAMP => 8,
            _ => 1,
        }
    }
}

/// The type of values written without a tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Type {
    Boolean,
    Uint8,
    Int8,
    Uint16,
    Int16,
    Uint32,
    Int32,
    Uint64,
    Int64,
    Float32,
    Float64,
    Id,
    Timestamp,
    String,
    Bytes,
    Name,
    Optional(Box<Type>),
    Object,
    List,
    TypedList(Box<Type>),
    Array(Box<Type>),
    /// The bytes of a structure with this layout.
    Record(Arc<Layout>),
    Any,
    FixedBytes(u64),
    /// A fixed number of values of a fixed-size type, one after another.
    InlineArray(Box<Type>, u64),
}

/// How deep a type may nest; a type is written by hand or by a derive, never
/// by data, so a small bound loses nothing.
const MAX_TYPE_DEPTH: usize = 16;

/// Where the encoding of a type is read from.
pub(crate) trait TypeSource {
    fn u8(&mut self) -> Result<u8>;
    fn length(&mut self) -> Result<u64>;
    /// The layout a reference names.
    fn layout(&mut self, reference: u64) -> Result<Arc<Layout>>;
}

impl Type {
    /// The type of the scalar with this element tag.
    pub const fn of_scalar_tag(tag: u8) -> Option<Self> {
        Some(match tag {
            tag::UINT8 => Self::Uint8,
            tag::INT8 => Self::Int8,
            tag::UINT16 => Self::Uint16,
            tag::INT16 => Self::Int16,
            tag::UINT32 => Self::Uint32,
            tag::INT32 => Self::Int32,
            tag::UINT64 => Self::Uint64,
            tag::INT64 => Self::Int64,
            tag::FLOAT32 => Self::Float32,
            tag::FLOAT64 => Self::Float64,
            tag::ID => Self::Id,
            tag::TIMESTAMP => Self::Timestamp,
            _ => return None,
        })
    }

    /// The first byte of the type's encoding.
    pub const fn code(&self) -> u8 {
        match self {
            Self::Boolean => tag::BOOLEAN,
            Self::Uint8 => tag::UINT8,
            Self::Int8 => tag::INT8,
            Self::Uint16 => tag::UINT16,
            Self::Int16 => tag::INT16,
            Self::Uint32 => tag::UINT32,
            Self::Int32 => tag::INT32,
            Self::Uint64 => tag::UINT64,
            Self::Int64 => tag::INT64,
            Self::Float32 => tag::FLOAT32,
            Self::Float64 => tag::FLOAT64,
            Self::Id => tag::ID,
            Self::Timestamp => tag::TIMESTAMP,
            Self::String => tag::STRING,
            Self::Bytes => tag::BYTES,
            Self::Name => tag::NAME,
            Self::Optional(_) => tag::SOME,
            Self::Object => tag::OBJECT,
            Self::List => tag::LIST,
            Self::TypedList(_) => tag::TYPED_LIST,
            Self::Array(_) => tag::ARRAY,
            Self::Record(_) => tag::RECORD,
            Self::Any => tag::ANY,
            Self::FixedBytes(_) => tag::FIXED_BYTES,
            Self::InlineArray(..) => tag::INLINE_ARRAY,
        }
    }

    /// Appends the type's encoding. `reference` gives the reference of a
    /// layout, which the document defines before the type.
    pub(crate) fn encode(
        &self,
        out: &mut Vec<u8>,
        mode: LengthMode,
        reference: &mut dyn FnMut(&Arc<Layout>) -> Result<u64>,
    ) -> Result<()> {
        out.push(self.code());
        let length = |out: &mut Vec<u8>, value: u64| -> Result<()> {
            out.extend_from_slice(&mode.bytes(value)?[..mode.width()]);
            Ok(())
        };
        match self {
            Self::Optional(inner) | Self::TypedList(inner) | Self::Array(inner) => {
                inner.encode(out, mode, reference)
            }
            Self::Record(layout) => {
                let reference = reference(layout)?;
                length(out, reference)
            }
            Self::FixedBytes(bytes) => length(out, *bytes),
            Self::InlineArray(inner, count) => {
                inner.encode(out, mode, reference)?;
                length(out, *count)
            }
            _ => Ok(()),
        }
    }

    pub(crate) fn decode<S: TypeSource + ?Sized>(source: &mut S) -> Result<Self> {
        Self::decode_at(source, 0)
    }

    fn decode_at<S: TypeSource + ?Sized>(source: &mut S, depth: usize) -> Result<Self> {
        if depth > MAX_TYPE_DEPTH {
            return Err(Error::DecodeLimitExceeded {
                limit: "type nesting depth",
                max: MAX_TYPE_DEPTH as u64,
                actual: depth as u64,
            });
        }
        let code = source.u8()?;
        if let Some(scalar) = Self::of_scalar_tag(code) {
            return Ok(scalar);
        }
        Ok(match code {
            tag::BOOLEAN => Self::Boolean,
            tag::STRING => Self::String,
            tag::BYTES => Self::Bytes,
            tag::NAME => Self::Name,
            tag::SOME => Self::Optional(Box::new(Self::decode_at(source, depth + 1)?)),
            tag::OBJECT => Self::Object,
            tag::LIST => Self::List,
            tag::TYPED_LIST => Self::TypedList(Box::new(Self::decode_at(source, depth + 1)?)),
            tag::ARRAY => {
                let inner = Self::decode_at(source, depth + 1)?;
                if inner.fixed_size().is_none() {
                    return Err(Error::TypeMismatch);
                }
                Self::Array(Box::new(inner))
            }
            tag::RECORD => {
                let reference = source.length()?;
                Self::Record(source.layout(reference)?)
            }
            tag::ANY => Self::Any,
            tag::FIXED_BYTES => match source.length()? {
                0 => return Err(Error::EmptyFixedBytes),
                bytes => Self::FixedBytes(bytes),
            },
            tag::INLINE_ARRAY => {
                let inner = Self::decode_at(source, depth + 1)?;
                if inner.fixed_size().is_none() {
                    return Err(Error::TypeMismatch);
                }
                Self::InlineArray(Box::new(inner), source.length()?)
            }
            other if other >= tag::EXTENSION_FIRST => return Err(Error::UnsupportedTypeId(other)),
            other => return Err(Error::InvalidTypeId(other)),
        })
    }

    /// Steps over the encoding of a type without resolving what it names.
    pub(crate) fn skip<S: TypeSource + ?Sized>(source: &mut S) -> Result<()> {
        Self::skip_at(source, 0)
    }

    fn skip_at<S: TypeSource + ?Sized>(source: &mut S, depth: usize) -> Result<()> {
        if depth > MAX_TYPE_DEPTH {
            return Err(Error::DecodeLimitExceeded {
                limit: "type nesting depth",
                max: MAX_TYPE_DEPTH as u64,
                actual: depth as u64,
            });
        }
        match source.u8()? {
            tag::SOME | tag::TYPED_LIST | tag::ARRAY => Self::skip_at(source, depth + 1),
            tag::RECORD | tag::FIXED_BYTES => source.length().map(drop),
            tag::INLINE_ARRAY => {
                Self::skip_at(source, depth + 1)?;
                source.length().map(drop)
            }
            _ => Ok(()),
        }
    }

    /// The size of every value of this type, when it has one.
    pub fn fixed_size(&self) -> Option<u64> {
        match self {
            Self::Boolean => Some(1),
            Self::FixedBytes(bytes) => Some(*bytes),
            Self::Record(layout) => Some(layout.size),
            Self::InlineArray(inner, count) => inner.fixed_size()?.checked_mul(*count),
            other => tag::scalar_size(other.code()).map(|size| size as u64),
        }
    }

    /// The alignment a value of this type needs to be read in place.
    pub fn alignment(&self) -> u64 {
        match self {
            Self::Record(layout) => layout.alignment,
            Self::InlineArray(inner, _) => inner.alignment(),
            other => tag::scalar_alignment(other.code()) as u64,
        }
    }

    /// Whether every sequence of bytes of the type's size is a value of it.
    pub(crate) fn any_bytes_are_values(&self) -> bool {
        match self {
            Self::Boolean => false,
            Self::Record(layout) => layout.any_bytes_are_values(),
            Self::InlineArray(inner, _) => inner.any_bytes_are_values(),
            other => other.fixed_size().is_some(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Bytes<'a>(&'a [u8], usize, Vec<Arc<Layout>>);

    impl TypeSource for Bytes<'_> {
        fn u8(&mut self) -> Result<u8> {
            let byte = *self.0.get(self.1).ok_or(Error::UnexpectedEof)?;
            self.1 += 1;
            Ok(byte)
        }

        fn length(&mut self) -> Result<u64> {
            let bytes = self.0.get(self.1..self.1 + 4).ok_or(Error::UnexpectedEof)?;
            self.1 += 4;
            Ok(LengthMode::U32.read(bytes))
        }

        fn layout(&mut self, reference: u64) -> Result<Arc<Layout>> {
            self.2
                .get(reference as usize)
                .cloned()
                .ok_or(Error::InvalidReference(reference))
        }
    }

    #[test]
    fn a_type_reads_back_as_it_was_written() {
        let point = Arc::new(
            Layout::new(
                "point",
                8,
                4,
                vec![
                    crate::LayoutField::new("x", Type::Int32, 0),
                    crate::LayoutField::new("y", Type::Int32, 4),
                ],
            )
            .unwrap(),
        );
        let types = [
            Type::Boolean,
            Type::Uint64,
            Type::Id,
            Type::Timestamp,
            Type::Name,
            Type::Optional(Box::new(Type::String)),
            Type::TypedList(Box::new(Type::Array(Box::new(Type::Float32)))),
            Type::Record(point.clone()),
            Type::InlineArray(Box::new(Type::Record(point.clone())), 4),
            Type::Any,
            Type::FixedBytes(32),
            Type::Object,
            Type::List,
        ];
        for ty in types {
            let mut out = Vec::new();
            ty.encode(&mut out, LengthMode::U32, &mut |_| Ok(0))
                .unwrap();
            let mut source = Bytes(&out, 0, vec![point.clone()]);
            assert_eq!(Type::decode(&mut source).unwrap(), ty);
            assert_eq!(source.1, out.len());
        }
    }

    #[test]
    fn only_types_of_one_size_have_a_fixed_size() {
        let pair = Arc::new(Layout::new("pair", 12, 4, Vec::new()).unwrap());
        assert_eq!(Type::Uint32.fixed_size(), Some(4));
        assert_eq!(Type::Id.fixed_size(), Some(16));
        assert_eq!(Type::FixedBytes(5).fixed_size(), Some(5));
        assert_eq!(Type::Record(pair.clone()).fixed_size(), Some(12));
        assert_eq!(
            Type::InlineArray(Box::new(Type::Record(pair.clone())), 3).fixed_size(),
            Some(36)
        );
        assert_eq!(Type::String.fixed_size(), None);
        assert_eq!(Type::Optional(Box::new(Type::Uint8)).fixed_size(), None);
        assert_eq!(Type::Uint64.alignment(), 8);
        assert_eq!(Type::Id.alignment(), 1);
        assert_eq!(Type::Record(pair).alignment(), 4);
        assert_eq!(Type::InlineArray(Box::new(Type::Uint16), 9).alignment(), 2);
    }
}
