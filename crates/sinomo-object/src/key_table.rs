//! Short stand-ins for the names a serde encoding writes over and over.
//!
//! A dynamic object carries every field name with every instance, and a
//! tagged enum carries its variant name as a string. An application whose
//! records repeat a fixed set of such names gives the serde encoder and
//! decoder a [`KeyTable`]: the encoder writes a two- or three-byte token in
//! place of every string equal to a listed name, whether it is a field name, a
//! variant, a map key or a string value, and the decoder gives the name back
//! wherever it reads a token. The result is a standard document whose strings
//! are shorter; a reader without the table sees the tokens as they are.
//!
//! A token is a string that begins with [`TOKEN_ONE`] or [`TOKEN_TWO`]. Text
//! that is not listed and begins with one of those bytes, or with [`ESCAPE`],
//! is written behind one [`ESCAPE`] byte, so a decoded token is never such
//! text. Text the table does not list is otherwise written as it is: the table
//! shortens a document, and no document needs it to be complete.
//!
//! The order of the names is the encoding. Listing a new name after the
//! existing ones keeps every earlier document readable; reordering or
//! removing a name does not.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use crate::{
    Document, DocumentView, ElementView, Error, Field, LengthMode, List, Object, OptionalValue,
    Payload, PayloadView, Result, Value,
};

/// First byte of the token of one of the first [`DIGITS`] names.
const TOKEN_ONE: u8 = 0x01;
/// First byte of the token of a later name.
const TOKEN_TWO: u8 = 0x02;
/// First byte of text that itself begins with a token byte or this byte.
const ESCAPE: u8 = 0x03;
/// A token digit is one byte in `DIGIT_ZERO..DIGIT_ZERO + DIGITS`, all of
/// them single-byte UTF-8.
const DIGIT_ZERO: u8 = 0x04;
const DIGITS: usize = 0x80 - DIGIT_ZERO as usize;

/// The names an application's records repeat, in the order that fixes their
/// tokens.
pub struct KeyTable {
    names: Vec<&'static str>,
    tokens: Vec<Box<str>>,
    index: HashMap<&'static str, usize, BuildHasherDefault<NameHasher>>,
    /// Length of the longest name; longer text is not looked up.
    longest: usize,
    /// The first bytes names begin with; other text is not looked up. Names
    /// are identifiers, and most text a record carries beside them begins
    /// with a digit or a separator.
    first_bytes: [bool; 256],
}

/// FNV-1a. The encoder looks every string of a document up, the names are
/// fixed when the table is built, and a miss must cost little.
struct NameHasher(u64);

impl Default for NameHasher {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher for NameHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = (self.0 ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}

/// What a decoder reads where a token may stand.
pub(crate) enum KeyText<'a> {
    /// The listed name a token stood for.
    Name(&'static str),
    /// Text the value supplied, without the escape byte it was written behind.
    Literal(&'a str),
}

impl KeyTable {
    /// A table whose tokens follow the order of `names`. The first names get
    /// the shortest tokens, so the most frequent names belong first.
    pub fn new(names: &[&'static str]) -> Result<Self> {
        if names.len() > DIGITS * DIGITS {
            return Err(Error::Serde(format!(
                "a key table holds at most {} names",
                DIGITS * DIGITS
            )));
        }
        let mut tokens = Vec::with_capacity(names.len());
        let mut index = HashMap::with_capacity_and_hasher(names.len(), Default::default());
        for (position, name) in names.iter().enumerate() {
            if name.is_empty() || Self::needs_escape(name) {
                return Err(Error::Serde(
                    "a key table name is empty or begins like a token".to_owned(),
                ));
            }
            if index.insert(*name, position).is_some() {
                return Err(Error::Serde(format!("key table repeats `{name}`")));
            }
            let bytes = if position < DIGITS {
                vec![TOKEN_ONE, DIGIT_ZERO + position as u8]
            } else {
                vec![
                    TOKEN_TWO,
                    DIGIT_ZERO + (position / DIGITS) as u8,
                    DIGIT_ZERO + (position % DIGITS) as u8,
                ]
            };
            tokens.push(
                String::from_utf8(bytes)
                    .expect("token bytes are single-byte UTF-8")
                    .into_boxed_str(),
            );
        }
        let mut first_bytes = [false; 256];
        for name in names {
            first_bytes[usize::from(name.as_bytes()[0])] = true;
        }
        Ok(Self {
            names: names.to_vec(),
            tokens,
            index,
            longest: names.iter().map(|name| name.len()).max().unwrap_or(0),
            first_bytes,
        })
    }

    pub fn len(&self) -> usize {
        self.names.len()
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// The token written in place of `text`, when the table lists it.
    pub(crate) fn token(&self, text: &str) -> Option<&str> {
        let first = *text.as_bytes().first()?;
        if !self.first_bytes[usize::from(first)] || text.len() > self.longest {
            return None;
        }
        self.index
            .get(text)
            .map(|position| self.tokens[*position].as_ref())
    }

    /// Whether `text` must be written behind an escape byte to stay text.
    pub(crate) fn needs_escape(text: &str) -> bool {
        matches!(
            text.as_bytes().first(),
            Some(&(TOKEN_ONE | TOKEN_TWO | ESCAPE))
        )
    }

    /// The escape byte, as the one-byte string a writer puts before text.
    pub(crate) const ESCAPE_PREFIX: &'static str = "\u{3}";

    /// The name behind a token, or the text behind an escape byte, or `text`.
    pub(crate) fn resolve<'a>(&self, text: &'a str) -> Result<KeyText<'a>> {
        let bytes = text.as_bytes();
        let digit = |byte: u8| -> Result<usize> {
            if (DIGIT_ZERO..0x80).contains(&byte) {
                Ok(usize::from(byte - DIGIT_ZERO))
            } else {
                Err(Error::Serde("malformed key token".to_owned()))
            }
        };
        let position = match bytes {
            [TOKEN_ONE, low] => digit(*low)?,
            [TOKEN_TWO, high, low] => digit(*high)? * DIGITS + digit(*low)?,
            [TOKEN_ONE | TOKEN_TWO, ..] => {
                return Err(Error::Serde("malformed key token".to_owned()));
            }
            [ESCAPE, ..] => return Ok(KeyText::Literal(&text[1..])),
            _ => return Ok(KeyText::Literal(text)),
        };
        self.names
            .get(position)
            .map(|name| KeyText::Name(name))
            .ok_or_else(|| Error::Serde("key token names no entry of the key table".to_owned()))
    }
}

impl KeyTable {
    /// The document a writer without the table would have written for the
    /// same value: every token replaced by its name and every escape byte
    /// removed, with each type and the format number as they are. The length
    /// mode is kept too, unless the names no longer fit 16-bit lengths, which
    /// then become 32-bit. A reader that walks documents without a type to
    /// decode into reads this in place of a document written through the
    /// table.
    pub fn plain_document(&self, bytes: &[u8]) -> Result<Vec<u8>> {
        let view = DocumentView::parse(bytes)?;
        let payload = match &view.payload {
            PayloadView::Dynamic(element) => Payload::Dynamic(self.plain_value(element)?),
            PayloadView::Schema { .. } => {
                return Err(Error::Serde(
                    "a key table applies to dynamic documents only".to_owned(),
                ));
            }
        };
        let mut document = Document {
            metadata: view.metadata,
            schema: view.schema,
            payload,
        };
        match document.to_bytes() {
            Err(Error::LengthOverflow(_)) if document.metadata.length_mode == LengthMode::U16 => {
                document.metadata.length_mode = LengthMode::U32;
                document.to_bytes()
            }
            result => result,
        }
    }

    fn plain_text(&self, text: &str) -> Result<String> {
        Ok(match self.resolve(text)? {
            KeyText::Name(name) => name.to_owned(),
            KeyText::Literal(literal) => literal.to_owned(),
        })
    }

    fn plain_value(&self, element: &ElementView<'_>) -> Result<Value> {
        Ok(match element {
            ElementView::Boolean(value) => Value::Boolean(*value),
            ElementView::Uint8(value) => Value::Uint8(*value),
            ElementView::Int8(value) => Value::Int8(*value),
            ElementView::Uint16(value) => Value::Uint16(*value),
            ElementView::Int16(value) => Value::Int16(*value),
            ElementView::Uint32(value) => Value::Uint32(*value),
            ElementView::Int32(value) => Value::Int32(*value),
            ElementView::Uint64(value) => Value::Uint64(*value),
            ElementView::Int64(value) => Value::Int64(*value),
            ElementView::Float(value) => Value::Float(*value),
            ElementView::Double(value) => Value::Double(*value),
            ElementView::String(text) => Value::String(self.plain_text(text)?),
            ElementView::Bytes(bytes) => Value::Bytes(bytes.to_vec()),
            ElementView::Object(object) => Value::Object(Object::new(
                object
                    .fields
                    .iter()
                    .map(|field| {
                        Ok(Field::new(
                            self.plain_text(field.key)?,
                            self.plain_value(&field.value)?,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?,
            )),
            ElementView::List(list) => Value::list(List::new(
                list.element_type.clone(),
                list.values
                    .iter()
                    .map(|value| self.plain_value(value))
                    .collect::<Result<Vec<_>>>()?,
            )),
            ElementView::Array(array) => Value::array(crate::Array {
                element_type: array.element_type.clone(),
                element_size: array.element_size,
                dimensions: array.dimensions.clone(),
                data: array.data.to_vec(),
            }),
            ElementView::Optional(optional) => Value::Optional(Box::new(OptionalValue {
                element_type: optional.element_type.clone(),
                value: match &optional.value {
                    Some(value) => Some(Box::new(self.plain_value(value)?)),
                    None => None,
                },
            })),
        })
    }
}

impl std::fmt::Debug for KeyTable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("KeyTable")
            .field("names", &self.names.len())
            .finish()
    }
}

/// Two tables are the same encoding only when they are the same table.
impl PartialEq for KeyTable {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}
impl Eq for KeyTable {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_follow_the_order_of_the_names_and_resolve_back() {
        let names: Vec<&'static str> = (0..DIGITS + 3)
            .map(|index| &*Box::leak(format!("name_{index}").into_boxed_str()))
            .collect();
        let table = KeyTable::new(&names).unwrap();
        assert_eq!(table.token("name_0").unwrap().len(), 2);
        assert_eq!(table.token(names[DIGITS - 1]).unwrap().len(), 2);
        assert_eq!(table.token(names[DIGITS]).unwrap().len(), 3);
        for name in &names {
            let token = table.token(name).unwrap();
            assert!(KeyTable::needs_escape(token));
            assert!(matches!(table.resolve(token), Ok(KeyText::Name(found)) if found == *name));
        }
        assert!(table.token("unlisted").is_none());
    }

    #[test]
    fn text_is_itself_unless_it_was_escaped_and_a_bad_token_is_refused() {
        let table = KeyTable::new(&["first"]).unwrap();
        assert!(matches!(
            table.resolve("plain"),
            Ok(KeyText::Literal("plain"))
        ));
        assert!(matches!(table.resolve(""), Ok(KeyText::Literal(""))));
        assert!(matches!(
            table.resolve("\u{3}\u{1}\u{4}"),
            Ok(KeyText::Literal("\u{1}\u{4}"))
        ));
        // A token of a name the table does not hold, and malformed tokens.
        assert!(table.resolve("\u{1}\u{5}").is_err());
        assert!(table.resolve("\u{1}").is_err());
        assert!(table.resolve("\u{1}ab").is_err());
        assert!(table.resolve("\u{2}\u{4}").is_err());
        assert!(table.resolve("\u{1}\u{3}").is_err());
    }

    #[test]
    fn a_table_refuses_names_it_could_not_tell_apart() {
        assert!(KeyTable::new(&["same", "same"]).is_err());
        assert!(KeyTable::new(&[""]).is_err());
        assert!(KeyTable::new(&["\u{1}x"]).is_err());
    }
}
