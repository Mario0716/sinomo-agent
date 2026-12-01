//! The serde reader: one value straight out of a document's bytes.
//!
//! The reader checks what it reads as it reads it. What a value does not
//! take, such as a field its type does not know, is stepped over by its size
//! and not examined.
//!
//! A structure that refers to the keys of an earlier one is read by position
//! when those keys are the fields of the type being read, in order: no key is
//! then looked at.

use std::collections::HashSet;
use std::rc::Rc;

use serde::de::value::{SeqDeserializer, StrDeserializer};
use serde::de::{self, DeserializeSeed, EnumAccess, MapAccess, SeqAccess, VariantAccess, Visitor};

use super::id_text::{id_text_bytes, timestamp_to_text};
use super::input::{Blob, Input, Template, Text, read_type};
use super::keys::SeenKeys;
use super::serde_ext::TIMESTAMP_NEWTYPE;
use super::types::{Type, tag};
use super::view::enter;
use super::{Error, Result};

/// What the reader is at: an element with its tag, or a value whose type the
/// container around it gave.
#[derive(Clone, Copy)]
pub(crate) enum Slot<'t> {
    Element,
    Typed(&'t Type),
}

/// What the next value is, told before any of it is read: the tag of an
/// element, which stays unread, or the type of a value.
#[derive(Clone, Copy)]
enum Kind<'t> {
    Tag(u8),
    Typed(&'t Type),
}

fn unsupported<T>(what: &str) -> Result<T> {
    Err(Error::Serde(format!(
        "{what} are read through views, not through serde"
    )))
}

fn too_many<T>(what: &str) -> Result<T> {
    Err(Error::Serde(format!("the {what} than the value takes")))
}

fn presence<'de, I: Input<'de> + ?Sized>(input: &mut I) -> Result<bool> {
    match input.u8()? {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(Error::InvalidBoolean(other)),
    }
}

#[inline]
fn visit_text<'de, V: Visitor<'de>>(text: Text<'de>, visitor: V) -> Result<V::Value> {
    match text {
        Text::Borrowed(text) => visitor.visit_borrowed_str(text),
        Text::Owned(text) => visitor.visit_string(text),
    }
}

#[inline]
fn visit_blob<'de, V: Visitor<'de>>(bytes: Blob<'de>, visitor: V) -> Result<V::Value> {
    match bytes {
        Blob::Borrowed(bytes) => visitor.visit_borrowed_bytes(bytes),
        Blob::Owned(bytes) => visitor.visit_byte_buf(bytes),
    }
}

// An id and a timestamp read as their text wherever a value does not ask for
// them by their own kind.
fn visit_id<'de, V: Visitor<'de>>(id: [u8; 16], visitor: V) -> Result<V::Value> {
    let text = id_text_bytes(&id);
    visitor.visit_str(std::str::from_utf8(&text).expect("base32 text is ASCII"))
}

fn visit_timestamp<'de, V: Visitor<'de>>(nanoseconds: i64, visitor: V) -> Result<V::Value> {
    visitor.visit_string(timestamp_to_text(nanoseconds))
}

/// The reader at one value.
pub(crate) struct De<'r, 't, I: ?Sized> {
    pub(crate) input: &'r mut I,
    pub(crate) slot: Slot<'t>,
    /// How deep the value is nested.
    pub(crate) depth: usize,
}

impl<'r, 't, I: ?Sized> De<'r, 't, I> {
    pub(crate) fn root(input: &'r mut I) -> Self {
        Self {
            input,
            slot: Slot::Element,
            depth: 0,
        }
    }
}

impl<'r, 't, 'de, I: Input<'de> + ?Sized> De<'r, 't, I> {
    #[inline]
    fn kind(&mut self) -> Result<Kind<'t>> {
        match self.slot {
            Slot::Element | Slot::Typed(Type::Any) => self.input.peek_tag().map(Kind::Tag),
            Slot::Typed(ty) => Ok(Kind::Typed(ty)),
        }
    }

    /// Reads the tag that [`De::kind`] told. Returns where it lies.
    #[inline]
    fn take_tag(&mut self) -> Result<u64> {
        let offset = self.input.offset();
        self.input.u8()?;
        Ok(offset)
    }

    /// Hands the value to the visitor as the kind it is.
    #[inline]
    fn any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let De { input, slot, depth } = self;
        match slot {
            Slot::Element | Slot::Typed(Type::Any) => any_element(input, depth, visitor),
            Slot::Typed(ty) => any_typed(input, ty, depth, visitor),
        }
    }

    /// Hands a container to the visitor of a value that is read from one: a
    /// struct, a map or a sequence. Any other value is refused here, so that
    /// such a visitor is not expanded over every kind of value.
    fn container<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let De { input, slot, depth } = self;
        match slot {
            Slot::Element | Slot::Typed(Type::Any) => {
                let code = input.tag()?;
                let offset = input.offset() - 1;
                match code {
                    tag::OBJECT => visit_keyed(input, depth, Shape::Object(None), visitor),
                    tag::STRUCTURE => {
                        visit_keyed(input, depth, Shape::Object(Some(offset)), visitor)
                    }
                    tag::INSTANCE | tag::PARTIAL_INSTANCE => {
                        visit_keyed(input, depth, Shape::Instance(code, offset), visitor)
                    }
                    tag::VARIANT => visit_keyed(input, depth, Shape::Pair, visitor),
                    tag::LIST => visit_elements(Elements::list(input, None, depth)?, visitor),
                    tag::TYPED_LIST => {
                        let ty = read_type(input)?;
                        visit_elements(Elements::list(input, Some(ty), depth)?, visitor)
                    }
                    code => Err(refuse_element(code, &visitor)),
                }
            }
            Slot::Typed(Type::Object) => visit_keyed(input, depth, Shape::Object(None), visitor),
            Slot::Typed(Type::List) => visit_elements(Elements::list(input, None, depth)?, visitor),
            Slot::Typed(Type::TypedList(inner)) => visit_elements(
                Elements::list(input, Some((**inner).clone()), depth)?,
                visitor,
            ),
            Slot::Typed(ty) => Err(refuse_type(ty, &visitor)),
        }
    }
}

// A derived value's `visit_map` and `visit_seq` are expanded once for each
// input: every map-shaped value is read through one accessor and one call,
// and every sequence through another. The value's reader is not expanded
// into the reader of the value around it either.

/// What a map-shaped value is entered as. Its tag is read.
enum Shape<'de> {
    /// An object, or a structure that begins at the offset given, whose keys
    /// an input that cannot go back keeps.
    Object(Option<u64>),
    /// An instance or a partial instance, by its tag, that begins at an
    /// offset.
    Instance(u8, u64),
    /// An instance that is entered, read by its template's keys.
    Template {
        template: Rc<Template<'de>>,
        offset: u64,
        outer: u64,
    },
    /// A variant element.
    Pair,
}

/// Enters a map-shaped value, hands it to its visitor and leaves it.
#[inline(never)]
fn visit_keyed<'de, I, V>(
    input: &mut I,
    depth: usize,
    shape: Shape<'de>,
    visitor: V,
) -> Result<V::Value>
where
    I: Input<'de> + ?Sized,
    V: Visitor<'de>,
{
    let mut access = match shape {
        Shape::Object(structure) => Keyed::object(input, structure, depth)?,
        shape => Keyed::enter(input, shape, depth)?,
    };
    let value = visitor.visit_map(&mut access)?;
    access.end()?;
    Ok(value)
}

/// Hands a sequence to its visitor and leaves it.
#[inline(never)]
fn visit_elements<'de, I, V>(mut access: Elements<'_, I>, visitor: V) -> Result<V::Value>
where
    I: Input<'de> + ?Sized,
    V: Visitor<'de>,
{
    let value = visitor.visit_seq(&mut access)?;
    access.end()?;
    Ok(value)
}

/// Enters an instance whose tag at `offset` is read. Returns its template,
/// what leaving it takes, and its depth.
#[inline(never)]
fn enter_instance<'de, I: Input<'de> + ?Sized>(
    input: &mut I,
    offset: u64,
    depth: usize,
) -> Result<(Rc<Template<'de>>, u64, usize)> {
    let depth = enter(depth, input.limits())?;
    let reference = input.length()?;
    let template = input.template(reference, offset)?;
    let outer = input.enter_sized()?;
    Ok((template, outer, depth))
}

/// The refusal of an element that is no container, worded as a visitor's own
/// refusal of a value it does not take.
#[cold]
#[inline(never)]
fn refuse_element(code: u8, expected: &dyn de::Expected) -> Error {
    let found = match code {
        tag::NULL => "null",
        tag::FALSE | tag::TRUE => "a boolean",
        tag::UINT8..=tag::FLOAT64 => "a number",
        tag::ID => "an id",
        tag::TIMESTAMP => "a timestamp",
        tag::STRING | tag::NAME => "a string",
        tag::BYTES => "bytes",
        tag::SOME => "an optional value",
        tag::ARRAY => return unsupported::<()>("arrays").unwrap_err(),
        tag::RECORD => return unsupported::<()>("records").unwrap_err(),
        code if code >= tag::EXTENSION_FIRST => return Error::UnsupportedTypeId(code),
        code => return Error::InvalidTypeId(code),
    };
    de::Error::invalid_type(de::Unexpected::Other(found), expected)
}

/// The refusal of a typed value that is no container.
#[cold]
#[inline(never)]
fn refuse_type(ty: &Type, expected: &dyn de::Expected) -> Error {
    let found = match ty {
        Type::Boolean => "a boolean",
        Type::Id => "an id",
        Type::Timestamp => "a timestamp",
        Type::String | Type::Name => "a string",
        Type::Bytes | Type::FixedBytes(_) => "bytes",
        Type::Optional(_) => "an optional value",
        Type::Array(_) | Type::InlineArray(..) => return unsupported::<()>("arrays").unwrap_err(),
        Type::Record(_) => return unsupported::<()>("records").unwrap_err(),
        _ => "a number",
    };
    de::Error::invalid_type(de::Unexpected::Other(found), expected)
}

/// The bytes of a typed list of bytes, which is entered and left.
fn list_bytes<'de, I: Input<'de> + ?Sized>(input: &mut I) -> Result<Blob<'de>> {
    let outer = input.enter_sized()?;
    let count = input.count()?;
    let bytes = input.blob(count)?;
    input.leave(outer)?;
    Ok(bytes)
}

fn some<'de, 't, I, V>(input: &mut I, slot: Slot<'t>, depth: usize, visitor: V) -> Result<V::Value>
where
    I: Input<'de> + ?Sized,
    V: Visitor<'de>,
{
    let depth = enter(depth, input.limits())?;
    visitor.visit_some(De { input, slot, depth })
}

#[inline]
fn any_element<'de, I, V>(input: &mut I, depth: usize, visitor: V) -> Result<V::Value>
where
    I: Input<'de> + ?Sized,
    V: Visitor<'de>,
{
    let code = input.tag()?;
    match code {
        tag::NULL => visitor.visit_unit(),
        tag::FALSE => visitor.visit_bool(false),
        tag::TRUE => visitor.visit_bool(true),
        tag::UINT8 => visitor.visit_u8(input.u8()?),
        tag::INT8 => visitor.visit_i8(input.u8()? as i8),
        tag::UINT16 => visitor.visit_u16(u16::from_le_bytes(input.fixed()?)),
        tag::INT16 => visitor.visit_i16(i16::from_le_bytes(input.fixed()?)),
        tag::UINT32 => visitor.visit_u32(u32::from_le_bytes(input.fixed()?)),
        tag::INT32 => visitor.visit_i32(i32::from_le_bytes(input.fixed()?)),
        tag::UINT64 => visitor.visit_u64(u64::from_le_bytes(input.fixed()?)),
        tag::INT64 => visitor.visit_i64(i64::from_le_bytes(input.fixed()?)),
        tag::FLOAT32 => visitor.visit_f32(f32::from_le_bytes(input.fixed()?)),
        tag::FLOAT64 => visitor.visit_f64(f64::from_le_bytes(input.fixed()?)),
        tag::ID => visit_id(input.fixed()?, visitor),
        tag::TIMESTAMP => visit_timestamp(i64::from_le_bytes(input.fixed()?), visitor),
        tag::STRING => visit_text(input.string()?, visitor),
        tag::BYTES => visit_blob(input.bytes()?, visitor),
        tag::NAME => visit_text(input.name()?, visitor),
        tag::SOME => some(input, Slot::Element, depth, visitor),
        tag::VARIANT => visit_keyed(input, depth, Shape::Pair, visitor),
        tag::OBJECT => visit_keyed(input, depth, Shape::Object(None), visitor),
        tag::STRUCTURE => {
            let offset = input.offset() - 1;
            visit_keyed(input, depth, Shape::Object(Some(offset)), visitor)
        }
        tag::INSTANCE | tag::PARTIAL_INSTANCE => {
            let offset = input.offset() - 1;
            visit_keyed(input, depth, Shape::Instance(code, offset), visitor)
        }
        tag::LIST => visit_elements(Elements::list(input, None, depth)?, visitor),
        tag::TYPED_LIST => {
            let ty = read_type(input)?;
            visit_elements(Elements::list(input, Some(ty), depth)?, visitor)
        }
        tag::ARRAY => unsupported("arrays"),
        tag::RECORD => unsupported("records"),
        code if code >= tag::EXTENSION_FIRST => Err(Error::UnsupportedTypeId(code)),
        code => Err(Error::InvalidTypeId(code)),
    }
}

#[inline]
fn any_typed<'de, I, V>(input: &mut I, ty: &Type, depth: usize, visitor: V) -> Result<V::Value>
where
    I: Input<'de> + ?Sized,
    V: Visitor<'de>,
{
    match ty {
        Type::Boolean => visitor.visit_bool(presence(input)?),
        Type::Uint8 => visitor.visit_u8(input.u8()?),
        Type::Int8 => visitor.visit_i8(input.u8()? as i8),
        Type::Uint16 => visitor.visit_u16(u16::from_le_bytes(input.fixed()?)),
        Type::Int16 => visitor.visit_i16(i16::from_le_bytes(input.fixed()?)),
        Type::Uint32 => visitor.visit_u32(u32::from_le_bytes(input.fixed()?)),
        Type::Int32 => visitor.visit_i32(i32::from_le_bytes(input.fixed()?)),
        Type::Uint64 => visitor.visit_u64(u64::from_le_bytes(input.fixed()?)),
        Type::Int64 => visitor.visit_i64(i64::from_le_bytes(input.fixed()?)),
        Type::Float32 => visitor.visit_f32(f32::from_le_bytes(input.fixed()?)),
        Type::Float64 => visitor.visit_f64(f64::from_le_bytes(input.fixed()?)),
        Type::Id => visit_id(input.fixed()?, visitor),
        Type::Timestamp => visit_timestamp(i64::from_le_bytes(input.fixed()?), visitor),
        Type::String => visit_text(input.string()?, visitor),
        Type::Bytes => visit_blob(input.bytes()?, visitor),
        Type::FixedBytes(length) => visit_blob(input.blob(*length)?, visitor),
        Type::Name => visit_text(input.name()?, visitor),
        Type::Optional(inner) => {
            if presence(input)? {
                some(input, Slot::Typed(inner), depth, visitor)
            } else {
                visitor.visit_unit()
            }
        }
        Type::Object => visit_keyed(input, depth, Shape::Object(None), visitor),
        Type::List => visit_elements(Elements::list(input, None, depth)?, visitor),
        Type::TypedList(inner) => visit_elements(
            Elements::list(input, Some((**inner).clone()), depth)?,
            visitor,
        ),
        Type::Any => any_element(input, depth, visitor),
        Type::Array(_) | Type::InlineArray(..) => unsupported("arrays"),
        Type::Record(_) => unsupported("records"),
    }
}

impl<'de, I: Input<'de> + ?Sized> de::Deserializer<'de> for De<'_, '_, I> {
    type Error = Error;

    #[inline]
    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        self.any(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(mut self, visitor: V) -> Result<V::Value> {
        match self.kind()? {
            Kind::Tag(tag::NULL) => {
                self.take_tag()?;
                visitor.visit_none()
            }
            Kind::Tag(tag::SOME) => {
                self.take_tag()?;
                some(self.input, Slot::Element, self.depth, visitor)
            }
            Kind::Typed(Type::Optional(inner)) => {
                if presence(self.input)? {
                    some(self.input, Slot::Typed(inner), self.depth, visitor)
                } else {
                    visitor.visit_none()
                }
            }
            // A value that is not optional is one that is present.
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_unit<V: Visitor<'de>>(mut self, visitor: V) -> Result<V::Value> {
        let empty_object = match self.kind()? {
            Kind::Tag(tag::NULL) => {
                self.take_tag()?;
                false
            }
            Kind::Tag(tag::OBJECT | tag::STRUCTURE) => {
                self.take_tag()?;
                true
            }
            Kind::Typed(Type::Optional(_)) if !presence(self.input)? => false,
            Kind::Typed(Type::Object) => true,
            _ => return Err(Error::Serde("expected unit".to_owned())),
        };
        if empty_object {
            let outer = self.input.enter_sized()?;
            if self.input.count()? != 0 {
                return Err(Error::Serde("expected unit".to_owned()));
            }
            self.input.leave(outer)?;
        }
        visitor.visit_unit()
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value> {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        mut self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value> {
        if name == TIMESTAMP_NEWTYPE {
            // The timestamp's own reader takes the instant as it is stored.
            match self.kind()? {
                Kind::Tag(tag::TIMESTAMP) => {
                    self.take_tag()?;
                    return visitor.visit_i64(i64::from_le_bytes(self.input.fixed()?));
                }
                Kind::Typed(Type::Timestamp) => {
                    return visitor.visit_i64(i64::from_le_bytes(self.input.fixed()?));
                }
                _ => return self.any(visitor),
            }
        }
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_bytes<V: Visitor<'de>>(mut self, visitor: V) -> Result<V::Value> {
        match self.kind()? {
            Kind::Tag(tag::ID) => {
                self.take_tag()?;
                visitor.visit_bytes(&self.input.fixed::<16>()?)
            }
            Kind::Typed(Type::Id) => visitor.visit_bytes(&self.input.fixed::<16>()?),
            // A typed list of bytes is the bytes.
            Kind::Tag(tag::TYPED_LIST) => {
                self.take_tag()?;
                match read_type(self.input)? {
                    Type::Uint8 => visit_blob(list_bytes(self.input)?, visitor),
                    ty => {
                        visit_elements(Elements::list(self.input, Some(ty), self.depth)?, visitor)
                    }
                }
            }
            Kind::Typed(Type::TypedList(inner)) if **inner == Type::Uint8 => {
                visit_blob(list_bytes(self.input)?, visitor)
            }
            _ => self.any(visitor),
        }
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        self.deserialize_bytes(visitor)
    }

    fn deserialize_seq<V: Visitor<'de>>(mut self, visitor: V) -> Result<V::Value> {
        // Bytes are a sequence of their bytes.
        let bytes = match self.kind()? {
            Kind::Tag(tag::BYTES) => {
                self.take_tag()?;
                self.input.bytes()?
            }
            Kind::Typed(Type::Bytes) => self.input.bytes()?,
            Kind::Typed(Type::FixedBytes(length)) => self.input.blob(*length)?,
            Kind::Tag(tag::ID) => {
                self.take_tag()?;
                Blob::Owned(self.input.fixed::<16>()?.to_vec())
            }
            Kind::Typed(Type::Id) => Blob::Owned(self.input.fixed::<16>()?.to_vec()),
            _ => return self.container(visitor),
        };
        visitor.visit_seq(SeqDeserializer::<_, Error>::new(
            bytes.as_slice().iter().copied(),
        ))
    }

    fn deserialize_tuple<V: Visitor<'de>>(self, _len: usize, visitor: V) -> Result<V::Value> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value> {
        self.deserialize_seq(visitor)
    }

    // A struct's fields re-enter the reader. Keep the call boundary instead
    // of expanding every derived field into its caller.
    #[inline(never)]
    fn deserialize_struct<V: Visitor<'de>>(
        mut self,
        _name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value> {
        let Kind::Tag(tag::INSTANCE) = self.kind()? else {
            return self.container(visitor);
        };
        let offset = self.take_tag()?;
        let De { input, depth, .. } = self;
        let (template, outer, depth) = enter_instance(input, offset, depth)?;
        if template.is(fields) {
            // The keys are the type's fields in order: the elements are taken
            // by position and no key is looked at.
            let items = Items::Sized;
            visit_elements(
                Elements {
                    input,
                    depth,
                    outer,
                    items,
                },
                visitor,
            )
        } else {
            let shape = Shape::Template {
                template,
                offset,
                outer,
            };
            visit_keyed(input, depth, shape, visitor)
        }
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        self.container(visitor)
    }

    // An enum's content re-enters the reader. Keep the call boundary instead
    // of expanding every derived variant into its caller.
    #[inline(never)]
    fn deserialize_enum<V: Visitor<'de>>(
        mut self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value> {
        // A variant without content is its name; one with content is a
        // variant element, or an object of one pair.
        let variant = match self.kind()? {
            Kind::Tag(tag::STRING) => {
                self.take_tag()?;
                self.input.string()?
            }
            Kind::Tag(tag::NAME) => {
                self.take_tag()?;
                self.input.name()?
            }
            Kind::Typed(Type::String) => self.input.string()?,
            Kind::Typed(Type::Name) => self.input.name()?,
            Kind::Tag(tag::VARIANT) => {
                self.take_tag()?;
                let depth = enter(self.depth, self.input.limits())?;
                let variant = self.input.key()?;
                return visitor.visit_enum(VariantDe {
                    input: self.input,
                    variant,
                    depth,
                });
            }
            Kind::Tag(tag::OBJECT | tag::STRUCTURE) | Kind::Typed(Type::Object) => {
                if let Kind::Tag(_) = self.kind()? {
                    self.take_tag()?;
                }
                let depth = enter(self.depth, self.input.limits())?;
                let outer = self.input.enter_sized()?;
                if self.input.count()? != 1 {
                    return Err(Error::Serde(
                        "expected an object of one field for an enum variant".to_owned(),
                    ));
                }
                let variant = self.input.key()?;
                let value = visitor.visit_enum(VariantDe {
                    input: &mut *self.input,
                    variant,
                    depth,
                })?;
                self.input.leave(outer)?;
                return Ok(value);
            }
            _ => return Err(Error::Serde("expected an enum variant".to_owned())),
        };
        visitor.visit_enum(StrDeserializer::<Error>::new(variant.as_str()))
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        match self.slot {
            Slot::Element | Slot::Typed(Type::Any) => {
                self.input.skip_element()?;
                visitor.visit_unit()
            }
            Slot::Typed(_) => self.any(visitor),
        }
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string
        identifier
    }
}

/// A key as a seed reads it: one the document lends may be kept by the value.
fn key_de<'k, 'de>(key: &'k Text<'de>) -> KeyDe<'k, 'de> {
    match key {
        Text::Borrowed(key) => KeyDe::Borrowed(key),
        Text::Owned(key) => KeyDe::Transient(key),
    }
}

/// Where the keys of a map-shaped value come from.
enum Keys<'de> {
    /// An object or a structure: each pair carries its key.
    Read {
        remaining: u64,
        /// The keys the document lent.
        seen: SeenKeys<'de>,
        /// The keys copied out of a document that arrives in chunks.
        owned: Option<HashSet<String>>,
        /// Where a structure begins and its keys in order, when the input
        /// keeps the keys of the structures it passes.
        kept: Option<(u64, Vec<Text<'de>>)>,
        /// What leaving the value takes.
        outer: u64,
    },
    /// An instance: its first keys are a template's, and a partial instance
    /// may add pairs of its own after them.
    Template {
        template: Rc<Template<'de>>,
        /// How many of the template's keys have had their element.
        taken: usize,
        /// Whether pairs of the structure's own may follow its elements.
        partial: bool,
        /// The keys of the structure's own pairs, once their marker is read.
        tail: Option<Vec<Text<'de>>>,
        /// Where the instance begins.
        offset: u64,
        /// What leaving the value takes.
        outer: u64,
    },
    /// A variant element: its one pair.
    Pair { read: bool },
}

/// A map-shaped value, entered: an object, a structure, an instance or a
/// variant element.
struct Keyed<'r, 'de, I: ?Sized> {
    input: &'r mut I,
    depth: usize,
    keys: Keys<'de>,
    /// The key last read from the input.
    key: Option<Text<'de>>,
}

impl<'r, 'de, I: Input<'de> + ?Sized> Keyed<'r, 'de, I> {
    fn new(input: &'r mut I, depth: usize, keys: Keys<'de>) -> Self {
        Self {
            input,
            depth,
            keys,
            key: None,
        }
    }

    /// An object or a structure. `structure` is where a structure begins.
    #[inline]
    fn object(input: &'r mut I, structure: Option<u64>, depth: usize) -> Result<Self> {
        let depth = enter(depth, input.limits())?;
        let outer = input.enter_sized()?;
        let remaining = input.count()?;
        let kept = structure
            .filter(|_| input.keeps_keys())
            .map(|offset| (offset, Vec::new()));
        let keys = Keys::Read {
            remaining,
            seen: SeenKeys::new(),
            owned: None,
            kept,
            outer,
        };
        Ok(Self::new(input, depth, keys))
    }

    /// A map-shaped value of any shape.
    #[inline(never)]
    fn enter(input: &'r mut I, shape: Shape<'de>, depth: usize) -> Result<Self> {
        let (depth, keys) = match shape {
            Shape::Object(structure) => return Self::object(input, structure, depth),
            Shape::Instance(code, offset) => {
                let (template, outer, depth) = enter_instance(input, offset, depth)?;
                let keys = Keys::Template {
                    template,
                    taken: 0,
                    partial: code == tag::PARTIAL_INSTANCE,
                    tail: None,
                    offset,
                    outer,
                };
                (depth, keys)
            }
            Shape::Template {
                template,
                offset,
                outer,
            } => {
                let keys = Keys::Template {
                    template,
                    taken: 0,
                    partial: false,
                    tail: None,
                    offset,
                    outer,
                };
                (depth, keys)
            }
            Shape::Pair => (enter(depth, input.limits())?, Keys::Pair { read: false }),
        };
        Ok(Self::new(input, depth, keys))
    }

    /// Moves to the next pair and tells its key, or that there is none.
    #[inline]
    fn next_key(&mut self) -> Result<Option<KeyDe<'_, 'de>>> {
        // An object whose keys the document lends is read in line: a reader
        // of stored bytes meets one at every value it takes by key.
        if !self.input.keeps_keys()
            && let Keys::Read {
                remaining,
                seen,
                owned: None,
                kept: None,
                ..
            } = &mut self.keys
        {
            if *remaining == 0 {
                return Ok(None);
            }
            *remaining -= 1;
            return match self.input.key()? {
                Text::Borrowed(key) if seen.insert(key) => Ok(Some(KeyDe::Borrowed(key))),
                Text::Borrowed(key) => Err(Error::DuplicateKey(key.to_owned())),
                key => self.first_copied_key(key),
            };
        }
        self.next_key_of_any()
    }

    /// Takes the first key of an object that the document does not lend.
    #[cold]
    #[inline(never)]
    fn first_copied_key(&mut self, key: Text<'de>) -> Result<Option<KeyDe<'_, 'de>>> {
        if let Keys::Read { seen, owned, .. } = &mut self.keys {
            if seen.contains(key.as_str()) {
                return Err(Error::DuplicateKey(key.as_str().to_owned()));
            }
            // The keys after this one are compared with it as well.
            owned.get_or_insert_default();
        }
        Ok(Some(key_de(self.key.insert(key))))
    }

    /// Moves to the next pair of a value of any shape.
    #[inline(never)]
    fn next_key_of_any(&mut self) -> Result<Option<KeyDe<'_, 'de>>> {
        match &mut self.keys {
            Keys::Read {
                remaining,
                seen,
                owned,
                kept,
                ..
            } => {
                // The key before this one is now one of the keys seen.
                if let Some(Text::Owned(previous)) = self.key.take() {
                    owned.get_or_insert_default().insert(previous);
                }
                if *remaining == 0 {
                    return Ok(None);
                }
                *remaining -= 1;
                let key = self.input.key()?;
                let copied = |key: &str| owned.as_ref().is_some_and(|keys| keys.contains(key));
                let repeated = match &key {
                    Text::Borrowed(key) => copied(key) || !seen.insert(key),
                    Text::Owned(key) => copied(key) || seen.contains(key),
                };
                if repeated {
                    return Err(Error::DuplicateKey(key.as_str().to_owned()));
                }
                if let Some((_, kept)) = kept {
                    kept.push(key.clone());
                }
                Ok(Some(key_de(self.key.insert(key))))
            }
            Keys::Template {
                template,
                taken,
                partial,
                tail,
                ..
            } => {
                if self.input.remaining() == 0 {
                    return Ok(None);
                }
                if tail.is_none() {
                    if !*partial || self.input.peek_tag()? != tag::TAIL {
                        let key = template
                            .keys
                            .get(*taken)
                            .ok_or(Error::ContainerSizeMismatch)?;
                        *taken += 1;
                        return Ok(Some(key_de(key)));
                    }
                    self.input.tag()?;
                    *tail = Some(Vec::new());
                    if self.input.remaining() == 0 {
                        return Ok(None);
                    }
                }
                let key = self.input.key()?;
                let tail = tail.as_mut().expect("the tail is begun");
                if template.keys[..*taken]
                    .iter()
                    .chain(tail.iter())
                    .any(|earlier| earlier.as_str() == key.as_str())
                {
                    return Err(Error::DuplicateKey(key.as_str().to_owned()));
                }
                tail.push(key);
                Ok(tail.last().map(key_de))
            }
            Keys::Pair { read } => {
                if std::mem::replace(read, true) {
                    return Ok(None);
                }
                let key = self.input.key()?;
                Ok(Some(key_de(self.key.insert(key))))
            }
        }
    }

    /// Leaves the value once its visitor has returned.
    #[inline]
    fn end(&mut self) -> Result<()> {
        if let Keys::Read {
            remaining: 0,
            kept: None,
            outer,
            ..
        } = &self.keys
        {
            return self.input.leave(*outer);
        }
        self.end_of_any()
    }

    /// Leaves a value of any shape.
    #[inline(never)]
    fn end_of_any(&mut self) -> Result<()> {
        match &mut self.keys {
            Keys::Read {
                remaining,
                kept,
                outer,
                ..
            } => {
                if *remaining != 0 {
                    return too_many("object has more fields");
                }
                self.input.leave(*outer)?;
                if let Some((offset, keys)) = kept.take() {
                    self.input.keep_keys(offset, keys);
                }
            }
            Keys::Template {
                template,
                taken,
                partial,
                tail,
                offset,
                outer,
            } => {
                if self.input.remaining() != 0 {
                    return too_many("structure has more fields");
                }
                self.input.leave(*outer)?;
                if *partial && self.input.keeps_keys() {
                    // A later instance may refer to these keys.
                    let mut keys = template.keys[..*taken].to_vec();
                    keys.extend(tail.take().unwrap_or_default());
                    self.input.keep_keys(*offset, keys);
                }
            }
            Keys::Pair { read } => {
                if !*read {
                    // The visitor took no pair: step over it.
                    self.input.key()?;
                    self.input.skip_element()?;
                }
            }
        }
        Ok(())
    }
}

impl<'de, I: Input<'de> + ?Sized> MapAccess<'de> for Keyed<'_, 'de, I> {
    type Error = Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>> {
        match self.next_key()? {
            Some(key) => seed.deserialize(key).map(Some),
            None => Ok(None),
        }
    }

    // Keep the value's own reader out of the visitor around it.
    #[inline(never)]
    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value> {
        seed.deserialize(De {
            input: &mut *self.input,
            slot: Slot::Element,
            depth: self.depth,
        })
    }

    fn size_hint(&self) -> Option<usize> {
        match &self.keys {
            Keys::Read { remaining, .. } => usize::try_from(*remaining).ok(),
            Keys::Template {
                template,
                taken,
                partial,
                ..
            } => (!partial).then(|| template.keys.len() - taken),
            Keys::Pair { read } => Some(usize::from(!read)),
        }
    }
}

/// Which elements a sequence has.
enum Items {
    /// The elements of an instance, taken by position to the end of its size.
    Sized,
    /// A list's count of elements, of one type when the list is typed.
    Counted { remaining: u64, ty: Option<Type> },
}

/// A sequence, entered: a list, or an instance read by position.
struct Elements<'r, I: ?Sized> {
    input: &'r mut I,
    depth: usize,
    /// What leaving the value takes.
    outer: u64,
    items: Items,
}

impl<'r, 'de, I: Input<'de> + ?Sized> Elements<'r, I> {
    /// A list whose tag, and whose type when it is typed, are read.
    #[inline(never)]
    fn list(input: &'r mut I, ty: Option<Type>, depth: usize) -> Result<Self> {
        let depth = enter(depth, input.limits())?;
        let outer = input.enter_sized()?;
        let remaining = input.count()?;
        Ok(Self {
            input,
            depth,
            outer,
            items: Items::Counted { remaining, ty },
        })
    }

    /// Leaves the value once its visitor has returned.
    #[inline]
    fn end(&mut self) -> Result<()> {
        match self.items {
            Items::Sized if self.input.remaining() != 0 => {
                return too_many("structure has more fields");
            }
            Items::Counted { remaining, .. } if remaining != 0 => {
                return too_many("list has more elements");
            }
            _ => {}
        }
        self.input.leave(self.outer)
    }
}

impl<'de, I: Input<'de> + ?Sized> SeqAccess<'de> for Elements<'_, I> {
    type Error = Error;

    // Keep the element's own reader out of the visitor around it.
    #[inline(never)]
    fn next_element_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<Option<T::Value>> {
        let slot = match &mut self.items {
            Items::Sized => {
                if self.input.remaining() == 0 {
                    return Ok(None);
                }
                Slot::Element
            }
            Items::Counted { remaining, ty } => {
                if *remaining == 0 {
                    return Ok(None);
                }
                *remaining -= 1;
                match ty {
                    Some(ty) => Slot::Typed(ty),
                    None => Slot::Element,
                }
            }
        };
        seed.deserialize(De {
            input: &mut *self.input,
            slot,
            depth: self.depth,
        })
        .map(Some)
    }

    fn size_hint(&self) -> Option<usize> {
        match &self.items {
            Items::Sized => None,
            Items::Counted { remaining, .. } => usize::try_from(*remaining).ok(),
        }
    }
}

/// A variant with content. Its key is read and its content follows.
struct VariantDe<'r, 'de, I: ?Sized> {
    input: &'r mut I,
    variant: Text<'de>,
    depth: usize,
}

impl<'r, 'de, I: Input<'de> + ?Sized> VariantDe<'r, 'de, I> {
    fn content(self) -> De<'r, 'static, I> {
        De {
            input: self.input,
            slot: Slot::Element,
            depth: self.depth,
        }
    }
}

impl<'de, I: Input<'de> + ?Sized> EnumAccess<'de> for VariantDe<'_, 'de, I> {
    type Error = Error;
    type Variant = Self;

    fn variant_seed<V: DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, Self)> {
        let variant = seed.deserialize(key_de(&self.variant))?;
        Ok((variant, self))
    }
}

impl<'de, I: Input<'de> + ?Sized> VariantAccess<'de> for VariantDe<'_, 'de, I> {
    type Error = Error;

    fn unit_variant(self) -> Result<()> {
        // A variant without content is written as its name alone. One that
        // comes with content here has content this reader does not take.
        self.input.skip_element()
    }

    #[inline(never)]
    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value> {
        seed.deserialize(self.content())
    }

    #[inline(never)]
    fn tuple_variant<V: Visitor<'de>>(self, _len: usize, visitor: V) -> Result<V::Value> {
        de::Deserializer::deserialize_seq(self.content(), visitor)
    }

    #[inline(never)]
    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value> {
        de::Deserializer::deserialize_struct(self.content(), "", fields, visitor)
    }
}

/// A key or a variant's name. A key that the document lends may be kept by
/// the value; one that was copied out may not.
enum KeyDe<'k, 'de> {
    Borrowed(&'de str),
    Transient(&'k str),
}

impl KeyDe<'_, '_> {
    fn text(&self) -> &str {
        match self {
            Self::Borrowed(text) => text,
            Self::Transient(text) => text,
        }
    }

    fn parse<T: std::str::FromStr>(&self) -> Result<T> {
        self.text().parse().map_err(|_| {
            Error::Serde(format!(
                "the key `{}` is not the number its map takes",
                self.text()
            ))
        })
    }
}

macro_rules! parsed_key {
    ($($method:ident => $visit:ident,)*) => {
        $(
            fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
                visitor.$visit(self.parse()?)
            }
        )*
    };
}

impl<'de> de::Deserializer<'de> for KeyDe<'_, 'de> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        match self {
            Self::Borrowed(text) => visitor.visit_borrowed_str(text),
            Self::Transient(text) => visitor.visit_str(text),
        }
    }

    // A map whose keys are numbers has them written as their text.
    parsed_key! {
        deserialize_bool => visit_bool,
        deserialize_i8 => visit_i8,
        deserialize_i16 => visit_i16,
        deserialize_i32 => visit_i32,
        deserialize_i64 => visit_i64,
        deserialize_u8 => visit_u8,
        deserialize_u16 => visit_u16,
        deserialize_u32 => visit_u32,
        deserialize_u64 => visit_u64,
        deserialize_f32 => visit_f32,
        deserialize_f64 => visit_f64,
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value> {
        visitor.visit_enum(StrDeserializer::<Error>::new(self.text()))
    }

    serde::forward_to_deserialize_any! {
        char str string bytes byte_buf unit unit_struct seq tuple tuple_struct
        map struct identifier ignored_any
    }
}
