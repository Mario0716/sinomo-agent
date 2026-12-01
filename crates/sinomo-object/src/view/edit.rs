//! Changing one value of a document in place.
//!
//! An editor of documents changes a scalar or a key and leaves every other
//! byte as it is: the padding, the widths, the structures and what refers to
//! them. A value of another length moves what follows it, so the sizes of the
//! containers around it, the document's length, and the references to what
//! moved are written again.
//!
//! A value is found by its path: at each step the index of a child, counted
//! as [`ElementView::children`] counts them.

use super::{DocumentView, ElementView, KnownTypes, read_array, read_presence, skip_value};
use crate::reader::Reader;
use crate::types::{Type, tag};
use crate::value::Value;
use crate::{DecodeOptions, Error, LengthMode, Result};

/// Where the editor is: at an element, at a value whose type its container
/// gave, or at a value of a fixed size inside an array or a record.
enum At<'a> {
    Element(Reader<'a>),
    Typed(Reader<'a>, Type),
    Fixed(usize, Type),
}

fn no_child<T>() -> Result<T> {
    Err(Error::Text(
        "the path names no value of the document".to_owned(),
    ))
}

fn not_editable<T>(what: &str) -> Result<T> {
    Err(Error::Text(format!("{what} cannot be changed in place")))
}

/// Finds values by their path, and keeps where the sizes of the containers
/// it has entered lie.
struct Finder<'d, 'a> {
    view: &'d DocumentView<'a>,
    sizes: Vec<u64>,
}

impl<'a> Finder<'_, 'a> {
    /// Reads past definitions and padding to the tag of the element.
    fn tag(reader: &mut Reader<'a>) -> Result<u8> {
        loop {
            match reader.tag()? {
                tag::LAYOUT => {
                    reader.sized()?;
                }
                code => return Ok(code),
            }
        }
    }

    fn skip_element(&self, reader: &mut Reader<'a>) -> Result<()> {
        self.view.resolver().skip_known(reader)
    }

    fn skip_typed(&self, reader: &mut Reader<'a>, ty: &Type) -> Result<()> {
        let resolver = self.view.resolver();
        skip_value(reader, ty, &mut |reference, _| {
            resolver.known_layout(reference).map(|layout| layout.size)
        })
    }

    /// Enters a container whose size comes next.
    fn enter(&mut self, reader: &mut Reader<'a>) -> Result<Reader<'a>> {
        self.sizes.push(reader.offset());
        reader.sized()
    }

    /// The pair at `index` of the pairs a reader is at. Returns the reader at
    /// the pair's key.
    fn pair(&self, mut body: Reader<'a>, index: usize) -> Result<Reader<'a>> {
        for _ in 0..index {
            self.view.resolver().key(&mut body)?;
            self.skip_element(&mut body)?;
        }
        if body.is_empty() {
            return no_child();
        }
        Ok(body)
    }

    /// The pairs of an object, a structure or a variant whose tag is read:
    /// the reader at the first key and how many pairs there are.
    fn keyed(&mut self, code: u8, reader: &mut Reader<'a>) -> Result<(Reader<'a>, u64)> {
        if code == tag::VARIANT {
            return Ok((*reader, 1));
        }
        let mut body = self.enter(reader)?;
        let count = body.length()?;
        Ok((body, count))
    }

    /// The reader at the key of the pair at `index` of an instance, when the
    /// pair is one of its own; `None` when its key is the template's. Leaves
    /// `body` at the pair's element either way.
    fn instance_pair(
        &self,
        partial: bool,
        body: &mut Reader<'a>,
        index: usize,
    ) -> Result<Option<Reader<'a>>> {
        let mut tail = false;
        let mut passed = 0;
        loop {
            if body.is_empty() {
                return no_child();
            }
            if partial && !tail && body.peek_tag() == Some(tag::TAIL) {
                body.tag()?;
                tail = true;
                continue;
            }
            let key = tail.then_some(*body);
            if tail {
                self.view.resolver().key(body)?;
            }
            if passed == index {
                return Ok(key);
            }
            self.skip_element(body)?;
            passed += 1;
        }
    }

    fn element_child(&mut self, mut reader: Reader<'a>, index: usize) -> Result<At<'a>> {
        let code = Self::tag(&mut reader)?;
        match code {
            tag::SOME if index == 0 => Ok(At::Element(reader)),
            tag::VARIANT | tag::OBJECT | tag::STRUCTURE => {
                let (body, count) = self.keyed(code, &mut reader)?;
                if index as u64 >= count {
                    return no_child();
                }
                let mut pair = self.pair(body, index)?;
                self.view.resolver().key(&mut pair)?;
                Ok(At::Element(pair))
            }
            tag::INSTANCE | tag::PARTIAL_INSTANCE => {
                reader.length()?;
                let mut body = self.enter(&mut reader)?;
                self.instance_pair(code == tag::PARTIAL_INSTANCE, &mut body, index)?;
                Ok(At::Element(body))
            }
            tag::LIST => {
                let mut body = self.enter(&mut reader)?;
                if index as u64 >= body.length()? {
                    return no_child();
                }
                for _ in 0..index {
                    self.skip_element(&mut body)?;
                }
                Ok(At::Element(body))
            }
            tag::TYPED_LIST => {
                let ty = Type::decode(&mut KnownTypes {
                    reader: &mut reader,
                    resolver: self.view.resolver(),
                })?;
                self.typed_list_child(reader, ty, index)
            }
            tag::ARRAY => {
                let ty = Type::decode(&mut KnownTypes {
                    reader: &mut reader,
                    resolver: self.view.resolver(),
                })?;
                Self::array_child(reader, ty, index)
            }
            tag::RECORD => {
                let reference = reader.length()?;
                let layout = self.view.resolver().known_layout(reference)?.clone();
                Self::fixed_child(reader.offset() as usize, &Type::Record(layout), index)
            }
            _ => no_child(),
        }
    }

    fn typed_list_child(
        &mut self,
        mut reader: Reader<'a>,
        ty: Type,
        index: usize,
    ) -> Result<At<'a>> {
        let mut body = self.enter(&mut reader)?;
        if index as u64 >= body.length()? {
            return no_child();
        }
        if let Some(size) = ty.fixed_size() {
            return Ok(At::Fixed(
                body.offset() as usize + index * size as usize,
                ty,
            ));
        }
        for _ in 0..index {
            self.skip_typed(&mut body, &ty)?;
        }
        Ok(At::Typed(body, ty))
    }

    fn array_child(mut reader: Reader<'a>, ty: Type, index: usize) -> Result<At<'a>> {
        let array = read_array(&mut reader, ty)?;
        if index as u64 >= array.len() {
            return no_child();
        }
        let data = reader.offset() as usize - array.data.len();
        Ok(At::Fixed(
            data + index * array.element_size as usize,
            array.element_type,
        ))
    }

    fn typed_child(&mut self, mut reader: Reader<'a>, ty: Type, index: usize) -> Result<At<'a>> {
        match ty {
            Type::Optional(inner) if index == 0 && read_presence(&mut reader)? => {
                Ok(match inner.fixed_size() {
                    Some(_) => At::Fixed(reader.offset() as usize, *inner),
                    None => At::Typed(reader, *inner),
                })
            }
            Type::Object => {
                let (body, count) = self.keyed(tag::OBJECT, &mut reader)?;
                if index as u64 >= count {
                    return no_child();
                }
                let mut pair = self.pair(body, index)?;
                self.view.resolver().key(&mut pair)?;
                Ok(At::Element(pair))
            }
            Type::List => {
                let mut body = self.enter(&mut reader)?;
                if index as u64 >= body.length()? {
                    return no_child();
                }
                for _ in 0..index {
                    self.skip_element(&mut body)?;
                }
                Ok(At::Element(body))
            }
            Type::TypedList(inner) => self.typed_list_child(reader, *inner, index),
            Type::Array(inner) => Self::array_child(reader, *inner, index),
            Type::Any => self.element_child(reader, index),
            _ => no_child(),
        }
    }

    fn fixed_child(offset: usize, ty: &Type, index: usize) -> Result<At<'a>> {
        match ty {
            Type::Record(layout) => match layout.fields.get(index) {
                Some(field) => Ok(At::Fixed(offset + field.offset as usize, field.ty.clone())),
                None => no_child(),
            },
            Type::InlineArray(inner, count) if (index as u64) < *count => Ok(At::Fixed(
                offset + index * inner.fixed_size().ok_or(Error::TypeMismatch)? as usize,
                (**inner).clone(),
            )),
            _ => no_child(),
        }
    }

    fn child(&mut self, at: At<'a>, index: usize) -> Result<At<'a>> {
        match at {
            At::Element(reader) => self.element_child(reader, index),
            At::Typed(reader, ty) => self.typed_child(reader, ty, index),
            At::Fixed(offset, ty) => Self::fixed_child(offset, &ty, index),
        }
    }

    fn find(&mut self, path: &[usize]) -> Result<At<'a>> {
        let mut at = At::Element(self.view.root_reader());
        for index in path {
            at = self.child(at, *index)?;
        }
        Ok(at)
    }
}

/// A length and that many bytes.
fn lengthed(mode: LengthMode, prefix: Option<u8>, bytes: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len() + 9);
    out.extend(prefix);
    out.extend_from_slice(&mode.bytes(bytes.len() as u64)?[..mode.width()]);
    out.extend_from_slice(bytes);
    Ok(out)
}

/// The bytes of `value` as a value of the fixed-size type `ty`.
fn fixed_bytes(value: &Value, ty: &Type) -> Result<Vec<u8>> {
    Ok(match (ty, value) {
        (Type::Boolean, Value::Boolean(value)) => vec![u8::from(*value)],
        (Type::Uint8, Value::Uint8(value)) => value.to_le_bytes().to_vec(),
        (Type::Int8, Value::Int8(value)) => value.to_le_bytes().to_vec(),
        (Type::Uint16, Value::Uint16(value)) => value.to_le_bytes().to_vec(),
        (Type::Int16, Value::Int16(value)) => value.to_le_bytes().to_vec(),
        (Type::Uint32, Value::Uint32(value)) => value.to_le_bytes().to_vec(),
        (Type::Int32, Value::Int32(value)) => value.to_le_bytes().to_vec(),
        (Type::Uint64, Value::Uint64(value)) => value.to_le_bytes().to_vec(),
        (Type::Int64, Value::Int64(value)) => value.to_le_bytes().to_vec(),
        (Type::Float32, Value::Float(value)) => value.to_le_bytes().to_vec(),
        (Type::Float64, Value::Double(value)) => value.to_le_bytes().to_vec(),
        (Type::Id, Value::Id(value)) => value.to_vec(),
        (Type::Timestamp, Value::Timestamp(value)) => value.to_le_bytes().to_vec(),
        (Type::FixedBytes(length), Value::Bytes(value)) if value.len() as u64 == *length => {
            value.clone()
        }
        _ => return Err(Error::TypeMismatch),
    })
}

/// What a change replaces: the bytes from `start` to `end` of the document
/// with `bytes`.
struct Splice {
    start: usize,
    end: usize,
    bytes: Vec<u8>,
}

/// The replacement of the scalar at `at` with `value`, which is of its kind.
fn scalar_splice(at: At<'_>, value: &Value, mode: LengthMode) -> Result<Splice> {
    match at {
        At::Fixed(start, ty) => {
            let bytes = fixed_bytes(value, &ty)?;
            Ok(Splice {
                start,
                end: start + bytes.len(),
                bytes,
            })
        }
        At::Typed(mut reader, ty) => {
            let start = reader.offset() as usize;
            let bytes = match (&ty, value) {
                (Type::String, Value::String(value)) => lengthed(mode, None, value.as_bytes())?,
                (Type::Bytes, Value::Bytes(value)) => lengthed(mode, None, value)?,
                _ => return not_editable("this value"),
            };
            reader.sized()?;
            Ok(Splice {
                start,
                end: reader.offset() as usize,
                bytes,
            })
        }
        At::Element(mut reader) => {
            let code = Finder::tag(&mut reader)?;
            let start = reader.offset() as usize - 1;
            let bytes = match (code, value) {
                (tag::FALSE | tag::TRUE, Value::Boolean(value)) => {
                    vec![if *value { tag::TRUE } else { tag::FALSE }]
                }
                (tag::STRING | tag::NAME, Value::String(value)) => {
                    lengthed(mode, Some(tag::STRING), value.as_bytes())?
                }
                (tag::BYTES, Value::Bytes(value)) => lengthed(mode, Some(tag::BYTES), value)?,
                (code, value) => {
                    let ty = Type::of_scalar_tag(code);
                    let Some(ty) = ty else {
                        return not_editable("this element");
                    };
                    let mut bytes = vec![code];
                    bytes.extend(fixed_bytes(value, &ty)?);
                    bytes
                }
            };
            match code {
                tag::FALSE | tag::TRUE => {}
                tag::STRING | tag::BYTES => {
                    reader.sized()?;
                }
                tag::NAME => {
                    reader.take(2)?;
                }
                code => {
                    reader.take(tag::scalar_size(code).ok_or(Error::InvalidTypeId(code))?)?;
                }
            }
            Ok(Splice {
                start,
                end: reader.offset() as usize,
                bytes,
            })
        }
    }
}

/// Writes the document with `splice` applied: the bytes replaced, and every
/// size, length and reference that the move of what follows changes.
fn apply(
    document: &[u8],
    view: &DocumentView<'_>,
    sizes: &[u64],
    references: &[(u64, u64)],
    splice: Splice,
    options: DecodeOptions,
) -> Result<Vec<u8>> {
    let Splice { start, end, bytes } = splice;
    let mode = view.length_mode();
    let width = mode.width();
    let mut out = Vec::with_capacity(document.len() - (end - start) + bytes.len());
    out.extend_from_slice(&document[..start]);
    out.extend_from_slice(&bytes);
    out.extend_from_slice(&document[end..]);
    let delta = bytes.len() as i64 - (end - start) as i64;
    if delta != 0 {
        if view.header().aligned {
            return Err(Error::Text(
                "a value of another length moves the values of an aligned document".to_owned(),
            ));
        }
        let moved = |offset: u64| {
            if offset >= end as u64 {
                offset.checked_add_signed(delta).ok_or(Error::SizeOverflow)
            } else {
                Ok(offset)
            }
        };
        let mut write = |at: u64, value: u64| -> Result<()> {
            let at = at as usize;
            out[at..at + width].copy_from_slice(&mode.bytes(value)?[..width]);
            Ok(())
        };
        // The document's length, and the sizes of the containers around the
        // change, which lie before it.
        write(10, moved(document.len() as u64)?)?;
        for size in sizes {
            let old = mode.read(&document[*size as usize..]);
            write(
                *size,
                old.checked_add_signed(delta).ok_or(Error::SizeOverflow)?,
            )?;
        }
        // The references to what lies after the change.
        for (at, target) in references {
            if *target >= end as u64 {
                let target = moved(*target)?;
                if target >= mode.flag() {
                    return Err(Error::LengthOverflow(target));
                }
                write(moved(*at)?, target)?;
            }
        }
    }
    DocumentView::parse_with_options(&out, options)?;
    Ok(out)
}

/// The document with the scalar at `path` replaced by `value`. The value is
/// of the kind the scalar is: a number of the same type, a boolean, a string,
/// bytes, an id or a timestamp. Every other byte of the document stays as it
/// is, but for the sizes and references a value of another length changes.
pub fn replace_scalar(
    document: &[u8],
    path: &[usize],
    value: &Value,
    options: DecodeOptions,
) -> Result<Vec<u8>> {
    let (view, references) = DocumentView::parse_noting(document, options, true)?;
    let mut finder = Finder {
        view: &view,
        sizes: Vec::new(),
    };
    let at = finder.find(path)?;
    let splice = scalar_splice(at, value, view.length_mode())?;
    apply(document, &view, &finder.sizes, &references, splice, options)
}

/// The document with the key of the pair at `index` of the object at `path`
/// replaced by `key`. A key that a structure shares with its instances is
/// renamed for all of them; a key an instance takes from its structure is
/// renamed there.
pub fn rename_key(
    document: &[u8],
    path: &[usize],
    index: usize,
    key: &str,
    options: DecodeOptions,
) -> Result<Vec<u8>> {
    let (view, references) = DocumentView::parse_noting(document, options, true)?;
    let mode = view.length_mode();
    let mut finder = Finder {
        view: &view,
        sizes: Vec::new(),
    };
    let mut at_key = match finder.find(path)? {
        At::Element(mut reader) => {
            let code = Finder::tag(&mut reader)?;
            match code {
                tag::VARIANT | tag::OBJECT | tag::STRUCTURE => {
                    let (body, count) = finder.keyed(code, &mut reader)?;
                    if index as u64 >= count {
                        return no_child();
                    }
                    finder.pair(body, index)?
                }
                tag::INSTANCE | tag::PARTIAL_INSTANCE => {
                    reader.length()?;
                    let mut body = finder.enter(&mut reader)?;
                    match finder.instance_pair(code == tag::PARTIAL_INSTANCE, &mut body, index)? {
                        Some(key) => key,
                        None => return not_editable("a key the structure takes from another"),
                    }
                }
                _ => return not_editable("the key of a value that is no object"),
            }
        }
        At::Typed(mut reader, Type::Object) => {
            let (body, count) = finder.keyed(tag::OBJECT, &mut reader)?;
            if index as u64 >= count {
                return no_child();
            }
            finder.pair(body, index)?
        }
        _ => return not_editable("the key of a value that is no object"),
    };
    let start = at_key.offset() as usize;
    if key.len() as u64 >= mode.flag() {
        return Err(Error::LengthOverflow(key.len() as u64));
    }
    let bytes = lengthed(mode, None, key.as_bytes())?;
    view.resolver().key(&mut at_key)?;
    let splice = Splice {
        start,
        end: at_key.offset() as usize,
        bytes,
    };
    apply(document, &view, &finder.sizes, &references, splice, options)
}

impl<'a> ElementView<'a> {
    /// How many children the value has: the pairs of an object, the values of
    /// a list or an array, the fields of a record, the value an optional one
    /// holds. `None` for a value that holds no others.
    pub fn child_count(&self) -> Option<u64> {
        Some(match self {
            Self::Some(_) => 1,
            Self::Object(object) => object.len(),
            Self::List(list) => list.len(),
            Self::Array(array) => array.len(),
            Self::Record(record) => record.layout().fields.len() as u64,
            _ => return None,
        })
    }

    /// Up to `count` children from the one at `start`, each with its name:
    /// a pair's key, a field's name, or the position of a value.
    pub fn children(&self, start: u64, count: u64) -> Result<Vec<(String, ElementView<'a>)>> {
        let end = start.saturating_add(count);
        let position = |index: u64| format!("[{index}]");
        match self {
            Self::Some(present) if start == 0 && count != 0 => {
                Ok(vec![("value".to_owned(), present.get()?)])
            }
            Self::Object(object) => {
                let mut fields = object.fields();
                for _ in 0..start {
                    match fields.next_key() {
                        Some(key) => key?,
                        None => return Ok(Vec::new()),
                    };
                    object.resolver.skip_known(&mut fields.reader)?;
                }
                fields
                    .take(count as usize)
                    .map(|field| field.map(|(key, value)| (key.to_owned(), value)))
                    .collect()
            }
            Self::List(list) => {
                let mut values = list.values();
                values.skip_values(start)?;
                values
                    .take(count as usize)
                    .zip(start..)
                    .map(|(value, index)| Ok((position(index), value?)))
                    .collect()
            }
            Self::Array(array) => (start..end.min(array.len()))
                .map(|index| Ok((position(index), array.value(index)?)))
                .collect(),
            Self::Record(record) => record
                .layout()
                .fields
                .iter()
                .zip(record.fields())
                .skip(start as usize)
                .take(count as usize)
                .map(|(field, value)| Ok((field.name.clone(), value?)))
                .collect(),
            _ => Ok(Vec::new()),
        }
    }
}
