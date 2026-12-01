//! Owned values and documents.

use std::sync::Arc;

use super::definitions::SharedDefinitions;
use super::encode::{EncodeOptions, Encoder, SobjOutput};
use super::layout::{FixedLayoutRecord, Layout, fixed_layout_record_bytes};
use super::types::{Type, tag};
use super::view::{DocumentView, ElementView};
use super::{DecodeOptions, Error, FLAG_ALIGNED, FORMAT_VERSION, LengthMode, MAGIC, Result};

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Boolean(bool),
    Uint8(u8),
    Int8(i8),
    Uint16(u16),
    Int16(i16),
    Uint32(u32),
    Int32(i32),
    Uint64(u64),
    Int64(i64),
    Float(f32),
    Double(f64),
    /// A 128-bit identifier in big-endian byte order.
    Id([u8; 16]),
    /// Nanoseconds since the Unix epoch.
    Timestamp(i64),
    /// A string. One the document's shared set lists is written as a name.
    String(String),
    Bytes(Vec<u8>),
    /// A present optional value.
    Some(Box<Value>),
    /// An ordered map. A structure, an instance and a variant read as one.
    Object(Object),
    /// A list of elements of any types. A list of like scalars is written as
    /// a typed list and reads back as one.
    List(Vec<Value>),
    TypedList(Box<TypedList>),
    Array(Box<Array>),
    Record(Box<Record>),
    /// An element of a kind this crate does not know, kept as its bytes.
    Extension {
        tag: u8,
        data: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Object {
    pub fields: Vec<Field>,
}

impl Object {
    pub fn new(fields: Vec<Field>) -> Self {
        Self { fields }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.fields
            .iter()
            .find(|field| field.key == key)
            .map(|field| &field.value)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub key: String,
    pub value: Value,
}

impl Field {
    pub fn new(key: impl Into<String>, value: Value) -> Self {
        Self {
            key: key.into(),
            value,
        }
    }
}

/// Values of one type, written without tags.
#[derive(Debug, Clone, PartialEq)]
pub struct TypedList {
    pub element_type: Type,
    pub values: Vec<Value>,
}

/// A rectangular block of fixed-size values in row-major order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Array {
    pub element_type: Type,
    pub dimensions: Vec<u64>,
    pub data: Vec<u8>,
}

/// A structure of a layout: its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub layout: Arc<Layout>,
    pub data: Vec<u8>,
}

impl Value {
    pub fn some(value: Value) -> Self {
        Self::Some(Box::new(value))
    }

    pub fn typed_list(element_type: Type, values: Vec<Value>) -> Self {
        Self::TypedList(Box::new(TypedList {
            element_type,
            values,
        }))
    }

    pub fn array(element_type: Type, dimensions: Vec<u64>, data: Vec<u8>) -> Self {
        Self::Array(Box::new(Array {
            element_type,
            dimensions,
            data,
        }))
    }

    pub fn record(layout: Arc<Layout>, data: Vec<u8>) -> Self {
        Self::Record(Box::new(Record { layout, data }))
    }

    /// The owned value of an element being read.
    pub fn from_view(view: &ElementView<'_>) -> Result<Self> {
        Ok(match view {
            ElementView::Null => Self::Null,
            ElementView::Boolean(value) => Self::Boolean(*value),
            ElementView::Uint8(value) => Self::Uint8(*value),
            ElementView::Int8(value) => Self::Int8(*value),
            ElementView::Uint16(value) => Self::Uint16(*value),
            ElementView::Int16(value) => Self::Int16(*value),
            ElementView::Uint32(value) => Self::Uint32(*value),
            ElementView::Int32(value) => Self::Int32(*value),
            ElementView::Uint64(value) => Self::Uint64(*value),
            ElementView::Int64(value) => Self::Int64(*value),
            ElementView::Float(value) => Self::Float(*value),
            ElementView::Double(value) => Self::Double(*value),
            ElementView::Id(value) => Self::Id(*value),
            ElementView::Timestamp(value) => Self::Timestamp(*value),
            ElementView::String(value) => Self::String((*value).to_owned()),
            ElementView::Bytes(value) => Self::Bytes(value.to_vec()),
            ElementView::Some(inner) => Self::some(Self::from_view(&inner.get()?)?),
            ElementView::Object(object) => {
                let mut fields = Vec::new();
                for field in object.fields() {
                    let (key, value) = field?;
                    fields.push(Field::new(key, Self::from_view(&value)?));
                }
                Self::Object(Object::new(fields))
            }
            ElementView::List(list) => {
                let mut values = Vec::new();
                for value in list.values() {
                    values.push(Self::from_view(&value?)?);
                }
                match list.element_type() {
                    Some(element_type) => Self::typed_list(element_type.clone(), values),
                    None => Self::List(values),
                }
            }
            ElementView::Array(array) => Self::array(
                array.element_type.clone(),
                array.dimensions.clone(),
                array.data.to_vec(),
            ),
            ElementView::Record(record) => {
                Self::record(record.layout().clone(), record.data().to_vec())
            }
            ElementView::Extension(extension) => Self::Extension {
                tag: extension.tag,
                data: extension.data.to_vec(),
            },
        })
    }
}

/// A document: how it is written, and its element.
#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    /// The application's version of the content.
    pub version_id: u16,
    pub length_mode: LengthMode,
    /// Whether values are placed at aligned offsets.
    pub aligned: bool,
    /// The shared set the document is written with.
    pub definitions: Option<&'static SharedDefinitions>,
    pub root: Value,
}

impl PartialEq for SharedDefinitions {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Document {
    /// A document written without a shared set.
    pub fn dynamic(version_id: u16, length_mode: LengthMode, root: Value) -> Self {
        Self {
            version_id,
            length_mode,
            aligned: false,
            definitions: None,
            root,
        }
    }

    pub fn with_definitions(mut self, definitions: &'static SharedDefinitions) -> Self {
        self.definitions = Some(definitions);
        self
    }

    /// Places the document's values at aligned offsets.
    pub fn aligned(mut self) -> Self {
        self.aligned = true;
        self
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.append_to(&mut out)?;
        Ok(out)
    }

    /// Appends the document to `out`.
    pub fn append_to(&self, out: &mut dyn SobjOutput) -> Result<()> {
        let mut encoder = Encoder::begin(
            out,
            EncodeOptions {
                content_version: self.version_id,
                mode: self.length_mode,
                aligned: self.aligned,
                shared: self.definitions,
            },
        )?;
        match write_element(&mut encoder, &self.root) {
            Ok(()) => encoder.finish().map(drop),
            Err(error) => {
                encoder.abandon();
                Err(error)
            }
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Self::from_bytes_with_options(bytes, DecodeOptions::default())
    }

    pub fn from_bytes_with_options(bytes: &[u8], options: DecodeOptions) -> Result<Self> {
        let view = DocumentView::parse_with_options(bytes, options)?;
        Ok(Self {
            version_id: view.version_id(),
            length_mode: view.length_mode(),
            aligned: view.header().aligned,
            definitions: view.shared_definitions(),
            root: Value::from_view(&view.root()?)?,
        })
    }
}

/// The bytes of a length in the encoder's mode.
fn push_length(out: &mut Vec<u8>, mode: LengthMode, value: u64) -> Result<()> {
    out.extend_from_slice(&mode.bytes(value)?[..mode.width()]);
    Ok(())
}

/// An element: its tag and its value.
fn write_element(encoder: &mut Encoder<'_>, value: &Value) -> Result<()> {
    match value {
        Value::Null => encoder.null(),
        Value::Boolean(value) => encoder.boolean(*value),
        Value::Uint8(value) => encoder.scalar(tag::UINT8, &value.to_le_bytes()),
        Value::Int8(value) => encoder.scalar(tag::INT8, &value.to_le_bytes()),
        Value::Uint16(value) => encoder.scalar(tag::UINT16, &value.to_le_bytes()),
        Value::Int16(value) => encoder.scalar(tag::INT16, &value.to_le_bytes()),
        Value::Uint32(value) => encoder.scalar(tag::UINT32, &value.to_le_bytes()),
        Value::Int32(value) => encoder.scalar(tag::INT32, &value.to_le_bytes()),
        Value::Uint64(value) => encoder.scalar(tag::UINT64, &value.to_le_bytes()),
        Value::Int64(value) => encoder.scalar(tag::INT64, &value.to_le_bytes()),
        Value::Float(value) => encoder.scalar(tag::FLOAT32, &value.to_le_bytes()),
        Value::Double(value) => encoder.scalar(tag::FLOAT64, &value.to_le_bytes()),
        Value::Id(value) => encoder.scalar(tag::ID, value),
        Value::Timestamp(value) => encoder.scalar(tag::TIMESTAMP, &value.to_le_bytes()),
        Value::String(value) => encoder.string(value),
        Value::Bytes(value) => encoder.bytes(value),
        Value::Some(inner) => {
            encoder.some()?;
            write_element(encoder, inner)
        }
        Value::Object(object) => {
            encoder.begin_object()?;
            write_pairs(encoder, object)?;
            encoder.end_object()
        }
        Value::List(values) => {
            encoder.begin_list()?;
            for value in values {
                write_element(encoder, value)?;
            }
            encoder.end_list()
        }
        Value::TypedList(list) => {
            // A definition stands before the element that needs it.
            encoder.define_layouts(&list.element_type)?;
            let mut head = vec![tag::TYPED_LIST];
            encoder.encode_type(&list.element_type, &mut head)?;
            encoder.begin_typed(
                &head,
                2 * encoder.mode().width(),
                list.element_type.alignment(),
            )?;
            write_typed_list(encoder, list)
        }
        Value::Array(array) => {
            encoder.define_layouts(&array.element_type)?;
            let mode = encoder.mode();
            let mut head = vec![tag::ARRAY];
            encoder.encode_type(&array.element_type, &mut head)?;
            write_array_head(&mut head, mode, array)?;
            encoder.begin_typed(&head, 0, array.element_type.alignment())?;
            encoder.raw(&array.data)
        }
        Value::Record(record) => {
            if record.data.len() as u64 != record.layout.size {
                return Err(Error::TypeMismatch);
            }
            let reference = encoder.layout_reference(&record.layout)?;
            let mut head = vec![tag::RECORD];
            push_length(&mut head, encoder.mode(), reference)?;
            encoder.begin_typed(&head, 0, record.layout.alignment)?;
            encoder.raw(&record.data)
        }
        Value::Extension { tag, data } => encoder.extension(*tag, data),
    }
}

fn write_pairs(encoder: &mut Encoder<'_>, object: &Object) -> Result<()> {
    for field in &object.fields {
        encoder.key(&field.key)?;
        write_element(encoder, &field.value)?;
    }
    Ok(())
}

fn write_typed_list(encoder: &mut Encoder<'_>, list: &TypedList) -> Result<()> {
    encoder.begin_region(true)?;
    for value in &list.values {
        write_value(encoder, value, &list.element_type)?;
    }
    encoder.end_region(Some(list.values.len() as u64))
}

/// What follows an array's element type: the size of one element, the rank
/// and the dimensions.
fn write_array_head(head: &mut Vec<u8>, mode: LengthMode, array: &Array) -> Result<()> {
    let element_size = array
        .element_type
        .fixed_size()
        .filter(|size| *size != 0)
        .ok_or(Error::ZeroArrayElementSize)?;
    let mut items = 1_u64;
    for dimension in &array.dimensions {
        items = items.checked_mul(*dimension).ok_or(Error::SizeOverflow)?;
    }
    if items.checked_mul(element_size) != Some(array.data.len() as u64) {
        return Err(Error::ArrayByteLengthMismatch);
    }
    push_length(head, mode, element_size)?;
    head.push(u8::try_from(array.dimensions.len()).map_err(|_| Error::LengthTooLarge)?);
    for dimension in &array.dimensions {
        push_length(head, mode, *dimension)?;
    }
    Ok(())
}

/// A value where a type gives it no tag.
fn write_value(encoder: &mut Encoder<'_>, value: &Value, ty: &Type) -> Result<()> {
    match (ty, value) {
        (Type::Boolean, Value::Boolean(value)) => encoder.raw(&[u8::from(*value)]),
        (Type::Uint8, Value::Uint8(value)) => encoder.raw(&value.to_le_bytes()),
        (Type::Int8, Value::Int8(value)) => encoder.raw(&value.to_le_bytes()),
        (Type::Uint16, Value::Uint16(value)) => encoder.raw(&value.to_le_bytes()),
        (Type::Int16, Value::Int16(value)) => encoder.raw(&value.to_le_bytes()),
        (Type::Uint32, Value::Uint32(value)) => encoder.raw(&value.to_le_bytes()),
        (Type::Int32, Value::Int32(value)) => encoder.raw(&value.to_le_bytes()),
        (Type::Uint64, Value::Uint64(value)) => encoder.raw(&value.to_le_bytes()),
        (Type::Int64, Value::Int64(value)) => encoder.raw(&value.to_le_bytes()),
        (Type::Float32, Value::Float(value)) => encoder.raw(&value.to_le_bytes()),
        (Type::Float64, Value::Double(value)) => encoder.raw(&value.to_le_bytes()),
        (Type::Id, Value::Id(value)) => encoder.raw(value),
        (Type::Timestamp, Value::Timestamp(value)) => encoder.raw(&value.to_le_bytes()),
        (Type::String, Value::String(value)) => {
            encoder.length(value.len() as u64)?;
            encoder.raw(value.as_bytes())
        }
        (Type::Bytes, Value::Bytes(value)) => {
            encoder.length(value.len() as u64)?;
            encoder.raw(value)
        }
        (Type::FixedBytes(length), Value::Bytes(value)) if value.len() as u64 == *length => {
            encoder.raw(value)
        }
        (Type::Name, Value::String(value)) => {
            let id = encoder.shared_name_id(value).ok_or(Error::TypeMismatch)?;
            encoder.raw(&id.to_le_bytes())
        }
        (Type::Optional(_), Value::Null) => encoder.raw(&[0]),
        (Type::Optional(inner), Value::Some(value)) => {
            encoder.raw(&[1])?;
            write_value(encoder, value, inner)
        }
        (Type::Object, Value::Object(object)) => {
            encoder.begin_object_value()?;
            write_pairs(encoder, object)?;
            encoder.end_object()
        }
        (Type::List, Value::List(values)) => {
            encoder.begin_list_value()?;
            for value in values {
                write_element(encoder, value)?;
            }
            encoder.end_list()
        }
        (Type::TypedList(inner), Value::TypedList(list)) if **inner == list.element_type => {
            write_typed_list(encoder, list)
        }
        (Type::Array(inner), Value::Array(array)) if **inner == array.element_type => {
            let mut head = Vec::new();
            write_array_head(&mut head, encoder.mode(), array)?;
            encoder.raw(&head)?;
            encoder.raw(&array.data)
        }
        (Type::Record(layout), Value::Record(record))
            if layout == &record.layout && record.data.len() as u64 == layout.size =>
        {
            encoder.raw(&record.data)
        }
        (Type::InlineArray(inner, count), Value::Array(array))
            if **inner == array.element_type && array.dimensions == [*count] =>
        {
            if inner.fixed_size().and_then(|size| size.checked_mul(*count))
                != Some(array.data.len() as u64)
            {
                return Err(Error::ArrayByteLengthMismatch);
            }
            encoder.raw(&array.data)
        }
        (Type::Any, value) => write_element(encoder, value),
        _ => Err(Error::TypeMismatch),
    }
}

/// A document in two pieces: a small head and a payload borrowed from the
/// caller, which a sender emits as separate slices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BorrowedDocumentParts<'a> {
    pub prefix: Vec<u8>,
    pub payload: &'a [u8],
}

impl<'a> BorrowedDocumentParts<'a> {
    pub fn document_len(&self) -> Result<usize> {
        self.prefix
            .len()
            .checked_add(self.payload.len())
            .ok_or(Error::SizeOverflow)
    }

    pub fn as_slices(&self) -> [&[u8]; 2] {
        [self.prefix.as_slice(), self.payload]
    }

    pub fn to_vec(self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        out.try_reserve(self.document_len()?)
            .map_err(|_| Error::ResourceExhausted {
                context: "borrowed document",
                requested_bytes: self.prefix.len().saturating_add(self.payload.len()),
            })?;
        out.extend_from_slice(&self.prefix);
        out.extend_from_slice(self.payload);
        Ok(out)
    }
}

/// The magic and the metadata of a document, with room for its length.
fn document_prefix(version_id: u16, mode: LengthMode, flags: u8) -> Result<Vec<u8>> {
    let mut prefix = Vec::with_capacity(64);
    prefix.extend_from_slice(MAGIC);
    prefix.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    prefix.push(mode.code());
    prefix.push(flags);
    prefix.extend_from_slice(&version_id.to_le_bytes());
    push_length(&mut prefix, mode, 0)?;
    Ok(prefix)
}

/// Fills in the length of a document whose head is `prefix` and whose
/// payload has `payload` bytes.
fn finish_prefix(prefix: &mut [u8], mode: LengthMode, payload: usize) -> Result<()> {
    let length = (prefix.len() as u64)
        .checked_add(payload as u64)
        .ok_or(Error::SizeOverflow)?;
    prefix[10..10 + mode.width()].copy_from_slice(&mode.bytes(length)?[..mode.width()]);
    Ok(())
}

/// The document whose element is `data` as bytes, without copying `data`.
pub fn bytes_document_parts(
    version_id: u16,
    length_mode: LengthMode,
    data: &[u8],
) -> Result<BorrowedDocumentParts<'_>> {
    let mut prefix = document_prefix(version_id, length_mode, 0)?;
    prefix.push(tag::BYTES);
    push_length(&mut prefix, length_mode, data.len() as u64)?;
    finish_prefix(&mut prefix, length_mode, data.len())?;
    Ok(BorrowedDocumentParts {
        prefix,
        payload: data,
    })
}

/// The document whose element is `records` as an array of one dimension,
/// without copying the records. The document defines their layout.
///
/// With `aligned`, the records begin at an offset from the document's start
/// that their alignment divides, so that a reader of a document placed at an
/// aligned address takes them as a typed slice.
pub fn fixed_layout_records_document_parts<T: FixedLayoutRecord>(
    version_id: u16,
    length_mode: LengthMode,
    records: &[T],
    aligned: bool,
) -> Result<BorrowedDocumentParts<'_>> {
    let payload = fixed_layout_record_bytes(records)?;
    let layout = T::layout();
    // The head is a document of an empty array; the payload follows it.
    let mut prefix = Vec::new();
    let mut encoder = Encoder::begin(
        &mut prefix,
        EncodeOptions {
            content_version: version_id,
            mode: length_mode,
            aligned,
            shared: None,
        },
    )?;
    let element_type = Type::Record(layout.clone());
    encoder.define_layouts(&element_type)?;
    let mut head = vec![tag::ARRAY];
    encoder.encode_type(&element_type, &mut head)?;
    push_length(&mut head, length_mode, layout.size)?;
    head.push(1);
    push_length(&mut head, length_mode, records.len() as u64)?;
    encoder.begin_typed(&head, 0, layout.alignment)?;
    encoder.finish()?;
    debug_assert_eq!(prefix[7] & FLAG_ALIGNED != 0, aligned);
    finish_prefix(&mut prefix, length_mode, payload.len())?;
    Ok(BorrowedDocumentParts { prefix, payload })
}
