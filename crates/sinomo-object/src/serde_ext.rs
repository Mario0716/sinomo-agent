//! Writing and reading values through serde.
//!
//! A value is written straight into a document's bytes and read straight out
//! of them; no tree is built on either side. A struct is a structure, whose
//! keys the first of its kind carries; a map is an object; sequences and
//! tuples are lists; a variant without content is its name and one with
//! content is a variant element.

use std::ops::Range;

use serde::Serialize;
use serde::de::{self, DeserializeOwned};
use serde::ser::{self, Impossible};

use super::definitions::SharedDefinitions;
pub use super::encode::SobjOutput;
use super::encode::{EncodeOptions, Encoder, Structure};
use super::id_text::id_from_text;
use super::input::{ChunkCursor, ChunkInput, SliceInput};
use super::serde_de::De;
use super::types::tag;
use super::value::{Document, Value};
use super::{DecodeOptions, Error, LengthMode, Result};

/// The name of the newtype struct an id serializes itself as. The serializer
/// of this format writes the id's 16 bytes for it; every other serializer
/// sees the id's text.
pub const ID_NEWTYPE: &str = "$sinomo::Id";

/// The name of the newtype struct a timestamp serializes itself as. The
/// serializer of this format is then not human readable and takes the instant
/// as nanoseconds since the Unix epoch, and its reader hands them back.
pub const TIMESTAMP_NEWTYPE: &str = "$sinomo::Timestamp";

impl ser::Error for Error {
    fn custom<T: std::fmt::Display>(message: T) -> Self {
        Self::Serde(message.to_string())
    }
}

impl de::Error for Error {
    fn custom<T: std::fmt::Display>(message: T) -> Self {
        Self::Serde(message.to_string())
    }
}

fn options(
    version_id: u16,
    length_mode: LengthMode,
    shared: Option<&'static SharedDefinitions>,
) -> EncodeOptions {
    EncodeOptions {
        content_version: version_id,
        mode: length_mode,
        aligned: false,
        shared,
    }
}

/// The document of `value`. `version_id` is the application's version of the
/// content.
pub fn to_bytes<T: Serialize + ?Sized>(
    value: &T,
    version_id: u16,
    length_mode: LengthMode,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    append_document(&mut out, value, options(version_id, length_mode, None))?;
    Ok(out)
}

/// The document of `value` written with a shared set: every string the set
/// lists, as a key or as a value, is written as its id, and every structure
/// of a template the set lists is written without its keys.
pub fn to_bytes_with_definitions<T: Serialize + ?Sized>(
    value: &T,
    version_id: u16,
    length_mode: LengthMode,
    definitions: &'static SharedDefinitions,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    append_document(
        &mut out,
        value,
        options(version_id, length_mode, Some(definitions)),
    )?;
    Ok(out)
}

/// Appends the document of `value` to `out`. Returns where it lies.
pub fn append_bytes<T: Serialize + ?Sized>(
    out: &mut Vec<u8>,
    value: &T,
    version_id: u16,
    length_mode: LengthMode,
) -> Result<Range<usize>> {
    append_document(out, value, options(version_id, length_mode, None))
}

/// Appends the document of `value` to a sink that may hold its bytes in
/// pieces. The returned range uses the sink's logical offsets and covers only
/// the document. Every sink gets the same bytes.
pub fn append_bytes_to_output<T, O>(
    out: &mut O,
    value: &T,
    version_id: u16,
    length_mode: LengthMode,
) -> Result<Range<usize>>
where
    T: Serialize + ?Sized,
    O: SobjOutput + ?Sized,
{
    append_document(
        &mut Forward(out),
        value,
        options(version_id, length_mode, None),
    )
}

/// Appends like [`append_bytes_to_output`], writing with a shared set.
pub fn append_bytes_with_definitions<T, O>(
    out: &mut O,
    value: &T,
    version_id: u16,
    length_mode: LengthMode,
    definitions: &'static SharedDefinitions,
) -> Result<Range<usize>>
where
    T: Serialize + ?Sized,
    O: SobjOutput + ?Sized,
{
    append_document(
        &mut Forward(out),
        value,
        options(version_id, length_mode, Some(definitions)),
    )
}

/// Lets a sink of any size stand behind one pointer.
struct Forward<'a, O: ?Sized>(&'a mut O);

impl<O: SobjOutput + ?Sized> SobjOutput for Forward<'_, O> {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn append(&mut self, bytes: &[u8], context: &'static str) -> Result<()> {
        self.0.append(bytes, context)
    }

    fn patch(&mut self, offset: usize, bytes: &[u8]) -> Result<()> {
        self.0.patch(offset, bytes)
    }

    fn truncate(&mut self, len: usize) {
        self.0.truncate(len);
    }

    fn as_vec(&mut self) -> Option<&mut Vec<u8>> {
        self.0.as_vec()
    }
}

// Keep the sink's type out of the serializer: only the forwarding above
// specializes for it.
fn append_document<T: Serialize + ?Sized>(
    out: &mut dyn SobjOutput,
    value: &T,
    options: EncodeOptions,
) -> Result<Range<usize>> {
    let mut encoder = Encoder::begin(out, options)?;
    match value.serialize(Ser::plain(&mut encoder)) {
        Ok(()) => encoder.finish(),
        Err(error) => {
            encoder.abandon();
            Err(error)
        }
    }
}

/// The value tree of `value`.
pub fn to_value<T: Serialize + ?Sized>(value: &T) -> Result<Value> {
    Ok(to_document(value, 0, LengthMode::U64)?.root)
}

/// The document of `value` as a tree.
pub fn to_document<T: Serialize + ?Sized>(
    value: &T,
    version_id: u16,
    length_mode: LengthMode,
) -> Result<Document> {
    Document::from_bytes(&to_bytes(value, version_id, length_mode)?)
}

/// Reads a value out of a tree.
pub fn from_value<T: DeserializeOwned>(value: &Value) -> Result<T> {
    from_bytes(&Document::dynamic(0, LengthMode::U64, value.clone()).to_bytes()?)
}

pub fn from_bytes<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    from_borrowed_bytes_with_options(bytes, DecodeOptions::default())
}

pub fn from_bytes_with_options<T: DeserializeOwned>(
    bytes: &[u8],
    options: DecodeOptions,
) -> Result<T> {
    from_borrowed_bytes_with_options(bytes, options)
}

/// Reads a value that may keep strings and bytes of the document.
pub fn from_borrowed_bytes<'de, T>(bytes: &'de [u8]) -> Result<T>
where
    T: serde::Deserialize<'de>,
{
    from_borrowed_bytes_with_options(bytes, DecodeOptions::default())
}

pub fn from_borrowed_bytes_with_options<'de, T>(
    bytes: &'de [u8],
    options: DecodeOptions,
) -> Result<T>
where
    T: serde::Deserialize<'de>,
{
    let mut input = SliceInput::open(bytes, &options)?;
    let value = T::deserialize(De::root(&mut input))?;
    input.finish()?;
    Ok(value)
}

/// Reads one document from chunks that are not joined.
///
/// `document_bytes` is the length of the document, which the chunks must end
/// at. The reader keeps only the chunk it is in and copies each string and
/// bytes value straight into the value's own allocation. The iterator may
/// block waiting for the next chunk.
pub fn from_chunk_iter_with_options<T, I, B>(
    chunks: I,
    document_bytes: usize,
    options: DecodeOptions,
) -> Result<T>
where
    T: DeserializeOwned,
    I: IntoIterator<Item = Result<B>>,
    B: AsRef<[u8]>,
{
    let document_bytes = u64::try_from(document_bytes).map_err(|_| Error::LengthTooLarge)?;
    let mut source = ChunkCursor::new(chunks.into_iter());
    let mut input = ChunkInput::open(&mut source, document_bytes, &options)?;
    read_chunked(&mut input)
}

// Keep the chunks' types out of the reader: it specializes for the value
// alone.
fn read_chunked<T: DeserializeOwned>(input: &mut ChunkInput<'_>) -> Result<T> {
    let value = T::deserialize(De::root(input))?;
    input.finish()?;
    Ok(value)
}

/// How the serializer takes the next value.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Taking {
    Plain,
    /// The text of an id, which is written as the id's bytes.
    Id,
    /// A timestamp, which arrives as nanoseconds.
    Timestamp,
}

struct Ser<'e, 'o> {
    encoder: &'e mut Encoder<'o>,
    taking: Taking,
}

impl<'e, 'o> Ser<'e, 'o> {
    fn plain(encoder: &'e mut Encoder<'o>) -> Self {
        Self {
            encoder,
            taking: Taking::Plain,
        }
    }
}

impl<'e, 'o> ser::Serializer for Ser<'e, 'o> {
    type Ok = ();
    type Error = Error;
    type SerializeSeq = Compound<'e, 'o>;
    type SerializeTuple = Compound<'e, 'o>;
    type SerializeTupleStruct = Compound<'e, 'o>;
    type SerializeTupleVariant = Compound<'e, 'o>;
    type SerializeMap = Compound<'e, 'o>;
    type SerializeStruct = Compound<'e, 'o>;
    type SerializeStructVariant = Compound<'e, 'o>;

    fn is_human_readable(&self) -> bool {
        self.taking != Taking::Timestamp
    }

    fn serialize_bool(self, value: bool) -> Result<()> {
        self.encoder.boolean(value)
    }

    fn serialize_i8(self, value: i8) -> Result<()> {
        self.encoder.scalar(tag::INT8, &value.to_le_bytes())
    }

    fn serialize_i16(self, value: i16) -> Result<()> {
        self.encoder.scalar(tag::INT16, &value.to_le_bytes())
    }

    fn serialize_i32(self, value: i32) -> Result<()> {
        self.encoder.scalar(tag::INT32, &value.to_le_bytes())
    }

    fn serialize_i64(self, value: i64) -> Result<()> {
        let tag = if self.taking == Taking::Timestamp {
            tag::TIMESTAMP
        } else {
            tag::INT64
        };
        self.encoder.scalar(tag, &value.to_le_bytes())
    }

    fn serialize_u8(self, value: u8) -> Result<()> {
        self.encoder.scalar(tag::UINT8, &value.to_le_bytes())
    }

    fn serialize_u16(self, value: u16) -> Result<()> {
        self.encoder.scalar(tag::UINT16, &value.to_le_bytes())
    }

    fn serialize_u32(self, value: u32) -> Result<()> {
        self.encoder.scalar(tag::UINT32, &value.to_le_bytes())
    }

    fn serialize_u64(self, value: u64) -> Result<()> {
        self.encoder.scalar(tag::UINT64, &value.to_le_bytes())
    }

    fn serialize_f32(self, value: f32) -> Result<()> {
        self.encoder.scalar(tag::FLOAT32, &value.to_le_bytes())
    }

    fn serialize_f64(self, value: f64) -> Result<()> {
        self.encoder.scalar(tag::FLOAT64, &value.to_le_bytes())
    }

    fn serialize_char(self, value: char) -> Result<()> {
        self.encoder.string(value.encode_utf8(&mut [0_u8; 4]))
    }

    fn serialize_str(self, value: &str) -> Result<()> {
        if self.taking == Taking::Id
            && let Some(id) = id_from_text(value)
        {
            return self.encoder.scalar(tag::ID, &id);
        }
        self.encoder.string(value)
    }

    fn serialize_bytes(self, value: &[u8]) -> Result<()> {
        self.encoder.bytes(value)
    }

    fn serialize_none(self) -> Result<()> {
        self.encoder.null()
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<()> {
        self.encoder.some()?;
        value.serialize(Ser::plain(self.encoder))
    }

    fn serialize_unit(self) -> Result<()> {
        self.encoder.null()
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<()> {
        self.encoder.null()
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> Result<()> {
        self.encoder.string(variant)
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        value: &T,
    ) -> Result<()> {
        let taking = if name == ID_NEWTYPE {
            Taking::Id
        } else if name == TIMESTAMP_NEWTYPE {
            Taking::Timestamp
        } else {
            Taking::Plain
        };
        value.serialize(Ser {
            encoder: self.encoder,
            taking,
        })
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<()> {
        self.encoder.variant(variant)?;
        value.serialize(Ser::plain(self.encoder))
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Compound<'e, 'o>> {
        self.encoder.begin_list()?;
        Ok(Compound {
            encoder: self.encoder,
            shape: Shape::List,
        })
    }

    fn serialize_tuple(self, len: usize) -> Result<Compound<'e, 'o>> {
        self.serialize_seq(Some(len))
    }

    fn serialize_tuple_struct(self, _name: &'static str, len: usize) -> Result<Compound<'e, 'o>> {
        self.serialize_seq(Some(len))
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Compound<'e, 'o>> {
        self.encoder.variant(variant)?;
        self.serialize_seq(Some(len))
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Compound<'e, 'o>> {
        self.encoder.begin_object()?;
        Ok(Compound {
            encoder: self.encoder,
            shape: Shape::Object,
        })
    }

    fn serialize_struct(self, name: &'static str, len: usize) -> Result<Compound<'e, 'o>> {
        let structure = self.encoder.begin_structure(name, len)?;
        Ok(Compound {
            encoder: self.encoder,
            shape: Shape::Structure(structure),
        })
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Compound<'e, 'o>> {
        // The variant's name tells its kind of structure.
        self.encoder.variant(variant)?;
        self.serialize_struct(variant, len)
    }
}

/// What a compound value is written as.
enum Shape {
    List,
    Object,
    Structure(Structure),
}

/// A list, an object or a structure being written.
struct Compound<'e, 'o> {
    encoder: &'e mut Encoder<'o>,
    shape: Shape,
}

impl Compound<'_, '_> {
    fn element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        value.serialize(Ser::plain(self.encoder))
    }

    fn field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<()> {
        let Shape::Structure(structure) = &mut self.shape else {
            unreachable!("a field is written into a structure");
        };
        self.encoder.structure_key(structure, key)?;
        value.serialize(Ser::plain(self.encoder))
    }

    fn end(self) -> Result<()> {
        match self.shape {
            Shape::List => self.encoder.end_list(),
            Shape::Object => self.encoder.end_object(),
            Shape::Structure(structure) => self.encoder.end_structure(structure),
        }
    }
}

impl ser::SerializeSeq for Compound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        self.element(value)
    }

    fn end(self) -> Result<()> {
        Compound::end(self)
    }
}

impl ser::SerializeTuple for Compound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        self.element(value)
    }

    fn end(self) -> Result<()> {
        Compound::end(self)
    }
}

impl ser::SerializeTupleStruct for Compound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        self.element(value)
    }

    fn end(self) -> Result<()> {
        Compound::end(self)
    }
}

impl ser::SerializeTupleVariant for Compound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        self.element(value)
    }

    fn end(self) -> Result<()> {
        Compound::end(self)
    }
}

impl ser::SerializeMap for Compound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<()> {
        key.serialize(KeySer {
            encoder: self.encoder,
        })
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        self.element(value)
    }

    fn end(self) -> Result<()> {
        Compound::end(self)
    }
}

impl ser::SerializeStruct for Compound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<()> {
        self.field(key, value)
    }

    fn end(self) -> Result<()> {
        Compound::end(self)
    }
}

impl ser::SerializeStructVariant for Compound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<()> {
        self.field(key, value)
    }

    fn end(self) -> Result<()> {
        Compound::end(self)
    }
}

/// Writes the key of a map. A key is text: a string, or a number, a boolean
/// or a variant's name as its text.
struct KeySer<'e, 'o> {
    encoder: &'e mut Encoder<'o>,
}

impl KeySer<'_, '_> {
    fn text(self, key: impl std::fmt::Display) -> Result<()> {
        self.encoder.key(&key.to_string())
    }
}

fn not_a_key<T>(what: &str) -> Result<T> {
    Err(Error::Serde(format!(
        "{what} cannot be the key of an object"
    )))
}

macro_rules! text_keys {
    ($($method:ident: $ty:ty,)*) => {
        $(
            fn $method(self, value: $ty) -> Result<()> {
                self.text(value)
            }
        )*
    };
}

impl ser::Serializer for KeySer<'_, '_> {
    type Ok = ();
    type Error = Error;
    type SerializeSeq = Impossible<(), Error>;
    type SerializeTuple = Impossible<(), Error>;
    type SerializeTupleStruct = Impossible<(), Error>;
    type SerializeTupleVariant = Impossible<(), Error>;
    type SerializeMap = Impossible<(), Error>;
    type SerializeStruct = Impossible<(), Error>;
    type SerializeStructVariant = Impossible<(), Error>;

    text_keys! {
        serialize_bool: bool,
        serialize_i8: i8,
        serialize_i16: i16,
        serialize_i32: i32,
        serialize_i64: i64,
        serialize_u8: u8,
        serialize_u16: u16,
        serialize_u32: u32,
        serialize_u64: u64,
        serialize_f32: f32,
        serialize_f64: f64,
    }

    fn serialize_char(self, value: char) -> Result<()> {
        self.encoder.key(value.encode_utf8(&mut [0_u8; 4]))
    }

    fn serialize_str(self, value: &str) -> Result<()> {
        self.encoder.key(value)
    }

    fn serialize_bytes(self, _value: &[u8]) -> Result<()> {
        not_a_key("bytes")
    }

    fn serialize_none(self) -> Result<()> {
        not_a_key("an absent value")
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<()> {
        value.serialize(self)
    }

    fn serialize_unit(self) -> Result<()> {
        not_a_key("a unit")
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<()> {
        not_a_key("a unit")
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> Result<()> {
        self.encoder.key(variant)
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<()> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _value: &T,
    ) -> Result<()> {
        not_a_key("a variant with content")
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq> {
        not_a_key("a sequence")
    }

    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple> {
        not_a_key("a tuple")
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct> {
        not_a_key("a tuple")
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant> {
        not_a_key("a variant with content")
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap> {
        not_a_key("a map")
    }

    fn serialize_struct(self, _name: &'static str, _len: usize) -> Result<Self::SerializeStruct> {
        not_a_key("a struct")
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant> {
        not_a_key("a variant with content")
    }
}
