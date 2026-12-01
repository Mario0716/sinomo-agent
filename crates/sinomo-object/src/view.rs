//! Reading a document in place.
//!
//! [`DocumentView`] checks a whole document once and then hands out views
//! that borrow from it. A view parses only the head of what it shows: a
//! container's size lets a reader step over it, so reaching one field of an
//! object costs the keys before it and not their values.

use std::collections::HashMap;
use std::sync::Arc;

use super::definitions::{
    SHARED_REFERENCE_BYTES, Shared, SharedDefinitions, shared_name, shared_template,
};
use super::keys::SeenKeys;
use super::layout::{FixedLayoutRecord, Layout, LayoutField, fixed_layout_records_from_bytes};
use super::reader::Reader;
use super::types::{Type, TypeSource, tag};
use super::{
    DecodeLimits, DecodeOptions, Error, FLAG_ALIGNED, FLAG_SHARED, FORMAT_VERSION, LengthMode,
    MAGIC, Result, ensure_limit,
};

pub mod edit;

/// The head of a document: what a reader learns before the content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentHeader {
    /// The version of the format the document is written in.
    pub format_version: u16,
    pub length_mode: LengthMode,
    /// Whether the document's values lie at aligned offsets.
    pub aligned: bool,
    /// Whether the document is written with a shared set.
    pub shared: bool,
    /// The application's version of the content.
    pub content_version: u16,
    /// The length of the whole document.
    pub document_length: u64,
    /// The length of the head: the magic, the metadata, and the reference to
    /// the shared set when there is one.
    pub head_len: usize,
}

/// Reads the head of a document from its first bytes. The content need not be
/// there yet: a receiver learns from the head how many bytes to wait for.
pub fn document_header(bytes: &[u8]) -> Result<DocumentHeader> {
    let fixed = bytes.get(..10).ok_or(Error::UnexpectedEof)?;
    if &fixed[..4] != MAGIC {
        return Err(Error::InvalidMagic);
    }
    let format_version = u16::from_le_bytes([fixed[4], fixed[5]]);
    if format_version != FORMAT_VERSION {
        return Err(Error::UnsupportedFormatVersion(format_version));
    }
    let length_mode = LengthMode::from_code(fixed[6])?;
    let flags = fixed[7];
    if flags & !(FLAG_ALIGNED | FLAG_SHARED) != 0 {
        return Err(Error::InvalidFlags(flags));
    }
    let width = length_mode.width();
    let length = bytes.get(10..10 + width).ok_or(Error::UnexpectedEof)?;
    let shared = flags & FLAG_SHARED != 0;
    Ok(DocumentHeader {
        format_version,
        length_mode,
        aligned: flags & FLAG_ALIGNED != 0,
        shared,
        content_version: u16::from_le_bytes([fixed[8], fixed[9]]),
        document_length: length_mode.read(length),
        head_len: 10 + width + if shared { SHARED_REFERENCE_BYTES } else { 0 },
    })
}

/// Checks a document's head against what the reader accepts. Returns the
/// head and the shared set the document is written with.
pub(crate) fn open_document(
    bytes: &[u8],
    options: &DecodeOptions,
) -> Result<(DocumentHeader, Option<Shared>)> {
    ensure_limit(
        "document bytes",
        bytes.len() as u64,
        options.limits.max_document_bytes,
    )?;
    let header = document_header(bytes)?;
    if header.document_length != bytes.len() as u64 {
        return Err(Error::DocumentLengthMismatch {
            expected: header.document_length,
            actual: bytes.len() as u64,
        });
    }
    if let Some(expected) = options.expected_version_id
        && expected != header.content_version
    {
        return Err(Error::UnexpectedVersionId {
            expected,
            actual: header.content_version,
        });
    }
    let shared = if header.shared {
        let reference = bytes
            .get(header.head_len - SHARED_REFERENCE_BYTES..header.head_len)
            .ok_or(Error::UnexpectedEof)?;
        Some(Shared::read(
            reference.try_into().expect("the reference's length"),
            options,
        )?)
    } else {
        None
    };
    if bytes.len() < header.head_len {
        return Err(Error::UnexpectedEof);
    }
    Ok((header, shared))
}

#[inline]
pub(crate) fn enter(depth: usize, limits: &DecodeLimits) -> Result<usize> {
    let depth = depth + 1;
    if depth > limits.max_nesting_depth {
        return Err(Error::DecodeLimitExceeded {
            limit: "nesting depth",
            max: limits.max_nesting_depth as u64,
            actual: depth as u64,
        });
    }
    Ok(depth)
}

/// Reads a count and checks it against what the container can hold: every
/// item takes at least one byte.
#[inline]
fn read_count(reader: &mut Reader<'_>, limits: &DecodeLimits) -> Result<u64> {
    let count = reader.length()?;
    ensure_limit("container items", count, limits.max_container_items)?;
    if count > reader.remaining() as u64 {
        return Err(Error::UnexpectedEof);
    }
    Ok(count)
}

#[inline]
fn read_string<'a>(reader: &mut Reader<'a>, limits: &DecodeLimits) -> Result<&'a str> {
    let length = reader.length()?;
    ensure_limit("string bytes", length, limits.max_string_bytes)?;
    reader.str(length)
}

#[inline]
fn read_bytes<'a>(reader: &mut Reader<'a>, limits: &DecodeLimits) -> Result<&'a [u8]> {
    let length = reader.length()?;
    ensure_limit("bytes value bytes", length, limits.max_bytes_value_bytes)?;
    reader.take_long(length)
}

/// Reads a boolean or a presence byte.
#[inline]
fn read_presence(reader: &mut Reader<'_>) -> Result<bool> {
    match reader.u8()? {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(Error::InvalidBoolean(other)),
    }
}

/// Checks that a container's content ended at its size.
#[inline]
fn ended(body: &Reader<'_>) -> Result<()> {
    if body.is_empty() {
        Ok(())
    } else {
        Err(Error::ContainerSizeMismatch)
    }
}

/// Reads an array after its element type.
fn read_array<'a>(reader: &mut Reader<'a>, element_type: Type) -> Result<ArrayView<'a>> {
    let element_size = reader.length()?;
    let type_size = element_type.fixed_size().ok_or(Error::TypeMismatch)?;
    if element_size == 0 {
        return Err(Error::ZeroArrayElementSize);
    }
    if element_size != type_size {
        return Err(Error::ArrayByteLengthMismatch);
    }
    let rank = reader.u8()?;
    let mut dimensions = Vec::with_capacity(usize::from(rank));
    let mut items = 1_u64;
    for _ in 0..rank {
        let dimension = reader.length()?;
        items = items.checked_mul(dimension).ok_or(Error::SizeOverflow)?;
        dimensions.push(dimension);
    }
    let length = items.checked_mul(element_size).ok_or(Error::SizeOverflow)?;
    let data = reader.take_long(length)?;
    Ok(ArrayView {
        element_type,
        element_size,
        dimensions,
        data,
    })
}

/// Steps over one element without examining what it holds. `record_size`
/// gives the size of the layout a record refers to.
pub(crate) fn skip_element(
    reader: &mut Reader<'_>,
    record_size: &mut dyn FnMut(u64, u64) -> Result<u64>,
) -> Result<()> {
    loop {
        let code = reader.tag()?;
        let offset = reader.offset() - 1;
        return match code {
            tag::NULL | tag::FALSE | tag::TRUE => Ok(()),
            tag::SOME => continue,
            // A definition is not the element; the element follows it.
            tag::LAYOUT => {
                reader.sized()?;
                continue;
            }
            tag::VARIANT => {
                let key = reader.length()?;
                if key & reader.mode().flag() == 0 {
                    reader.take_long(key)?;
                }
                continue;
            }
            tag::STRING | tag::BYTES | tag::OBJECT | tag::LIST | tag::STRUCTURE => {
                reader.sized().map(drop)
            }
            tag::NAME => reader.take(2).map(drop),
            tag::TYPED_LIST => {
                Type::skip(reader)?;
                reader.sized().map(drop)
            }
            tag::ARRAY => {
                Type::skip(reader)?;
                let element_size = reader.length()?;
                let mut items = 1_u64;
                for _ in 0..reader.u8()? {
                    items = items
                        .checked_mul(reader.length()?)
                        .ok_or(Error::SizeOverflow)?;
                }
                reader
                    .take_long(items.checked_mul(element_size).ok_or(Error::SizeOverflow)?)
                    .map(drop)
            }
            tag::RECORD => {
                let reference = reader.length()?;
                let size = record_size(reference, offset)?;
                reader.take_long(size).map(drop)
            }
            tag::INSTANCE | tag::PARTIAL_INSTANCE => {
                reader.length()?;
                reader.sized().map(drop)
            }
            code if code >= tag::EXTENSION_FIRST => reader.sized().map(drop),
            code => match tag::scalar_size(code) {
                Some(size) => reader.take(size).map(drop),
                None => Err(Error::InvalidTypeId(code)),
            },
        };
    }
}

/// Steps over one value of `ty` without examining what it holds.
fn skip_value(
    reader: &mut Reader<'_>,
    ty: &Type,
    record_size: &mut dyn FnMut(u64, u64) -> Result<u64>,
) -> Result<()> {
    match ty {
        Type::String | Type::Bytes | Type::Object | Type::List | Type::TypedList(_) => {
            reader.sized().map(drop)
        }
        Type::Name => reader.take(2).map(drop),
        Type::Optional(inner) => {
            if read_presence(reader)? {
                skip_value(reader, inner, record_size)
            } else {
                Ok(())
            }
        }
        Type::Array(inner) => read_array(reader, (**inner).clone()).map(drop),
        Type::Any => skip_element(reader, record_size),
        fixed => {
            let size = fixed.fixed_size().ok_or(Error::TypeMismatch)?;
            reader.take_long(size).map(drop)
        }
    }
}

impl TypeSource for Reader<'_> {
    fn u8(&mut self) -> Result<u8> {
        Reader::u8(self)
    }

    fn length(&mut self) -> Result<u64> {
        Reader::length(self)
    }

    fn layout(&mut self, reference: u64) -> Result<Arc<Layout>> {
        Err(Error::InvalidReference(reference))
    }
}

/// How many definitions a reference may lead through.
const MAX_REFERENCE_DEPTH: usize = 32;

/// What a document's references name: the keys of its structures, its
/// layouts, and its shared set.
///
/// A reference by offset is resolved by reading the definition where it
/// lies, once.
#[derive(Debug)]
pub(crate) struct Resolver<'a> {
    document: &'a [u8],
    mode: LengthMode,
    shared: Option<Shared>,
    keys: HashMap<u64, Arc<[&'a str]>>,
    layouts: HashMap<u64, Arc<Layout>>,
    /// Where the document's references by offset lie and what each names,
    /// kept when an editor asks for them.
    references: Option<std::sync::Mutex<Vec<(u64, u64)>>>,
}

/// Reads the types of a definition, whose layouts are resolved as they are
/// named.
struct ResolvingTypes<'r, 'a> {
    reader: &'r mut Reader<'a>,
    resolver: &'r mut Resolver<'a>,
    before: u64,
    depth: usize,
}

impl TypeSource for ResolvingTypes<'_, '_> {
    fn u8(&mut self) -> Result<u8> {
        self.reader.u8()
    }

    fn length(&mut self) -> Result<u64> {
        self.reader.length()
    }

    fn layout(&mut self, reference: u64) -> Result<Arc<Layout>> {
        self.resolver.note_last(self.reader, reference);
        self.resolver.layout_at(reference, self.before, self.depth)
    }
}

/// Reads types whose layouts the document has defined before.
struct KnownTypes<'r, 'a> {
    reader: &'r mut Reader<'a>,
    resolver: &'r Resolver<'a>,
}

impl TypeSource for KnownTypes<'_, '_> {
    fn u8(&mut self) -> Result<u8> {
        self.reader.u8()
    }

    fn length(&mut self) -> Result<u64> {
        self.reader.length()
    }

    fn layout(&mut self, reference: u64) -> Result<Arc<Layout>> {
        self.resolver.note_last(self.reader, reference);
        self.resolver.known_layout(reference).cloned()
    }
}

impl<'a> Resolver<'a> {
    pub(crate) fn new(document: &'a [u8], mode: LengthMode, shared: Option<Shared>) -> Self {
        Self {
            document,
            mode,
            shared,
            keys: HashMap::new(),
            layouts: HashMap::new(),
            references: None,
        }
    }

    /// Keeps where the document's references by offset lie from here on.
    pub(crate) fn record_references(&mut self) {
        self.references = Some(Default::default());
    }

    /// The references kept since [`Resolver::record_references`]: where each
    /// lies and the offset it names.
    pub(crate) fn take_references(&mut self) -> Vec<(u64, u64)> {
        let mut references = self
            .references
            .take()
            .and_then(|references| references.into_inner().ok())
            .unwrap_or_default();
        references.sort_unstable();
        references.dedup();
        references
    }

    /// Notes the reference `reader` has just read.
    fn note_last(&self, reader: &Reader<'a>, reference: u64) {
        if let Some(references) = &self.references
            && reference & self.mode.flag() == 0
            && let Ok(mut references) = references.lock()
        {
            references.push((reader.offset() - self.mode.width() as u64, reference));
        }
    }

    pub(crate) fn shared(&self) -> Option<&Shared> {
        self.shared.as_ref()
    }

    #[cfg(feature = "serde")]
    pub(crate) const fn mode(&self) -> LengthMode {
        self.mode
    }

    /// Reads a key: the id of a shared name, or text in place.
    #[inline]
    pub(crate) fn key(&self, reader: &mut Reader<'a>) -> Result<&'a str> {
        let key = reader.length()?;
        let flag = self.mode.flag();
        if key & flag != 0 {
            shared_name(self.shared.as_ref(), key & !flag)
        } else {
            reader.str(key)
        }
    }

    /// The keys a reference names. `before` is where the element that refers
    /// to them begins: a definition lies before what refers to it.
    pub(crate) fn keys(&mut self, reference: u64, before: u64) -> Result<Arc<[&'a str]>> {
        self.keys_at(reference, before, 0)
    }

    fn keys_at(&mut self, reference: u64, before: u64, depth: usize) -> Result<Arc<[&'a str]>> {
        if let Some(keys) = self.keys.get(&reference) {
            return Ok(keys.clone());
        }
        let flag = self.mode.flag();
        let keys: Arc<[&'a str]> = if reference & flag != 0 {
            let template = shared_template(self.shared.as_ref(), reference & !flag)?;
            template.keys.iter().copied().collect()
        } else {
            if reference >= before || depth > MAX_REFERENCE_DEPTH {
                return Err(Error::InvalidReference(reference));
            }
            let start = usize::try_from(reference).map_err(|_| Error::LengthTooLarge)?;
            let document = self.document;
            let mut reader = Reader::at(
                document
                    .get(start..)
                    .ok_or(Error::InvalidReference(reference))?,
                self.mode,
                start,
            );
            let mut keys = Vec::new();
            match reader.u8()? {
                tag::STRUCTURE => {
                    let mut body = reader.sized()?;
                    let count = body.length()?;
                    if count > body.remaining() as u64 {
                        return Err(Error::UnexpectedEof);
                    }
                    for _ in 0..count {
                        keys.push(self.key(&mut body)?);
                        self.skip(&mut body)?;
                    }
                }
                tag::PARTIAL_INSTANCE => {
                    let prefix = reader.length()?;
                    self.note_last(&reader, prefix);
                    let prefix = self.keys_at(prefix, reference, depth + 1)?;
                    let mut body = reader.sized()?;
                    let mut tail = false;
                    while !body.is_empty() {
                        if body.peek_tag() == Some(tag::TAIL) {
                            body.tag()?;
                            tail = true;
                            break;
                        }
                        let key = prefix
                            .get(keys.len())
                            .ok_or(Error::InvalidReference(reference))?;
                        keys.push(*key);
                        self.skip(&mut body)?;
                    }
                    while tail && !body.is_empty() {
                        keys.push(self.key(&mut body)?);
                        self.skip(&mut body)?;
                    }
                }
                _ => return Err(Error::InvalidReference(reference)),
            }
            keys.into()
        };
        self.keys.insert(reference, keys.clone());
        Ok(keys)
    }

    /// The layout a reference names.
    pub(crate) fn layout(&mut self, reference: u64, before: u64) -> Result<Arc<Layout>> {
        self.layout_at(reference, before, 0)
    }

    fn layout_at(&mut self, reference: u64, before: u64, depth: usize) -> Result<Arc<Layout>> {
        if let Some(layout) = self.layouts.get(&reference) {
            return Ok(layout.clone());
        }
        if reference >= before || depth > MAX_REFERENCE_DEPTH {
            return Err(Error::InvalidReference(reference));
        }
        let start = usize::try_from(reference).map_err(|_| Error::LengthTooLarge)?;
        let document = self.document;
        let mut reader = Reader::at(
            document
                .get(start..)
                .ok_or(Error::InvalidReference(reference))?,
            self.mode,
            start,
        );
        if reader.u8()? != tag::LAYOUT {
            return Err(Error::InvalidReference(reference));
        }
        let mut body = reader.sized()?;
        let name = self.key(&mut body)?;
        let size = body.length()?;
        let alignment = body.length()?;
        let field_count = body.length()?;
        if field_count > body.remaining() as u64 {
            return Err(Error::UnexpectedEof);
        }
        let mut fields = Vec::new();
        for _ in 0..field_count {
            let field = self.key(&mut body)?;
            let ty = Type::decode(&mut ResolvingTypes {
                reader: &mut body,
                resolver: self,
                before: reference,
                depth: depth + 1,
            })?;
            fields.push(LayoutField::new(field, ty, body.length()?));
        }
        ended(&body)?;
        let layout = Arc::new(Layout::new(name, size, alignment, fields)?);
        self.layouts.insert(reference, layout.clone());
        Ok(layout)
    }

    /// The keys of a reference the document's check has resolved.
    fn known_keys(&self, reference: u64) -> Result<&Arc<[&'a str]>> {
        self.keys
            .get(&reference)
            .ok_or(Error::InvalidReference(reference))
    }

    /// The layout of a reference the document's check has resolved.
    fn known_layout(&self, reference: u64) -> Result<&Arc<Layout>> {
        self.layouts
            .get(&reference)
            .ok_or(Error::InvalidReference(reference))
    }

    /// Steps over one element, resolving the layouts of its records.
    pub(crate) fn skip(&mut self, reader: &mut Reader<'a>) -> Result<()> {
        skip_element(reader, &mut |reference, before| {
            self.layout(reference, before).map(|layout| layout.size)
        })
    }

    /// Steps over one element of a checked document.
    fn skip_known(&self, reader: &mut Reader<'a>) -> Result<()> {
        skip_element(reader, &mut |reference, _| {
            self.known_layout(reference).map(|layout| layout.size)
        })
    }
}

/// Checks that the bytes of a fixed-size type are values of it: that its
/// booleans are 0 or 1.
fn check_fixed(bytes: &[u8], ty: &Type) -> Result<()> {
    match ty {
        Type::Boolean => match bytes[0] {
            0 | 1 => Ok(()),
            other => Err(Error::InvalidBoolean(other)),
        },
        Type::Record(layout) if !layout.any_bytes_are_values() => layout
            .fields
            .iter()
            .try_for_each(|field| check_fixed(&bytes[field.offset as usize..], &field.ty)),
        Type::InlineArray(inner, count) if !inner.any_bytes_are_values() => {
            let size = inner.fixed_size().ok_or(Error::TypeMismatch)? as usize;
            (0..*count as usize).try_for_each(|index| check_fixed(&bytes[index * size..], inner))
        }
        _ => Ok(()),
    }
}

/// The walk that checks a whole document.
struct Walk<'r, 'a> {
    resolver: &'r mut Resolver<'a>,
    limits: &'r DecodeLimits,
}

impl<'a> Walk<'_, 'a> {
    fn key(&self, reader: &mut Reader<'a>) -> Result<&'a str> {
        let mut ahead = *reader;
        let key = ahead.length()?;
        if key & reader.mode().flag() == 0 {
            ensure_limit("string bytes", key, self.limits.max_string_bytes)?;
        }
        self.resolver.key(reader)
    }

    fn element_type(&self, reader: &mut Reader<'a>) -> Result<Type> {
        Type::decode(&mut KnownTypes {
            reader,
            resolver: self.resolver,
        })
    }

    /// The keys an instance at `offset` refers to: those of a definition the
    /// walk has passed, or of a shared template.
    fn template(&mut self, reference: u64, offset: u64) -> Result<Arc<[&'a str]>> {
        if reference & self.resolver.mode.flag() != 0 {
            self.resolver.keys(reference, offset)
        } else {
            self.resolver.known_keys(reference).cloned()
        }
    }

    fn element(&mut self, reader: &mut Reader<'a>, depth: usize) -> Result<()> {
        let code = reader.tag()?;
        let offset = reader.offset() - 1;
        match code {
            tag::LAYOUT => {
                // Reads the definition where it lies, which checks it.
                self.resolver.layout(offset, offset + 1)?;
                reader.sized()?;
                self.element(reader, depth)
            }
            tag::NULL | tag::FALSE | tag::TRUE => Ok(()),
            tag::STRING => read_string(reader, self.limits).map(drop),
            tag::BYTES => read_bytes(reader, self.limits).map(drop),
            tag::NAME => {
                let id = u16::from_le_bytes(reader.array()?);
                shared_name(self.resolver.shared(), u64::from(id)).map(drop)
            }
            tag::SOME => self.element(reader, enter(depth, self.limits)?),
            tag::VARIANT => {
                self.key(reader)?;
                self.element(reader, enter(depth, self.limits)?)
            }
            tag::OBJECT => self.object(reader, depth),
            tag::STRUCTURE => {
                self.object(reader, depth)?;
                // Later instances refer to the structure's keys.
                self.resolver.keys(offset, offset + 1).map(drop)
            }
            tag::INSTANCE => {
                let depth = enter(depth, self.limits)?;
                let reference = reader.length()?;
                self.resolver.note_last(reader, reference);
                let keys = self.template(reference, offset)?;
                let mut body = reader.sized()?;
                for _ in 0..keys.len() {
                    self.element(&mut body, depth)?;
                }
                ended(&body)
            }
            tag::PARTIAL_INSTANCE => {
                let depth = enter(depth, self.limits)?;
                let reference = reader.length()?;
                self.resolver.note_last(reader, reference);
                let keys = self.template(reference, offset)?;
                let mut body = reader.sized()?;
                let mut seen = SeenKeys::new();
                let mut values = 0_usize;
                let mut tail = false;
                while !body.is_empty() {
                    if body.peek_tag() == Some(tag::TAIL) {
                        body.tag()?;
                        tail = true;
                        break;
                    }
                    let key = keys.get(values).ok_or(Error::InvalidReference(reference))?;
                    seen.insert(key);
                    values += 1;
                    self.element(&mut body, depth)?;
                }
                while tail && !body.is_empty() {
                    let key = self.key(&mut body)?;
                    if !seen.insert(key) {
                        return Err(Error::DuplicateKey(key.to_owned()));
                    }
                    self.element(&mut body, depth)?;
                }
                // A later instance may refer to these keys.
                self.resolver.keys(offset, offset + 1).map(drop)
            }
            tag::LIST => self.list(reader, depth),
            tag::TYPED_LIST => {
                let element_type = self.element_type(reader)?;
                self.typed_list(reader, &element_type, depth)
            }
            tag::ARRAY => {
                let element_type = self.element_type(reader)?;
                self.array(reader, &element_type)
            }
            tag::RECORD => {
                let reference = reader.length()?;
                self.resolver.note_last(reader, reference);
                let layout = self.resolver.known_layout(reference)?.clone();
                let bytes = reader.take_long(layout.size)?;
                check_fixed(bytes, &Type::Record(layout))
            }
            code if code >= tag::EXTENSION_FIRST => read_bytes(reader, self.limits).map(drop),
            code => match tag::scalar_size(code) {
                Some(size) => reader.take(size).map(drop),
                None => Err(Error::InvalidTypeId(code)),
            },
        }
    }

    fn object(&mut self, reader: &mut Reader<'a>, depth: usize) -> Result<()> {
        let depth = enter(depth, self.limits)?;
        let mut body = reader.sized()?;
        let count = read_count(&mut body, self.limits)?;
        let mut keys = SeenKeys::new();
        for _ in 0..count {
            let key = self.key(&mut body)?;
            if !keys.insert(key) {
                return Err(Error::DuplicateKey(key.to_owned()));
            }
            self.element(&mut body, depth)?;
        }
        ended(&body)
    }

    fn list(&mut self, reader: &mut Reader<'a>, depth: usize) -> Result<()> {
        let depth = enter(depth, self.limits)?;
        let mut body = reader.sized()?;
        let count = read_count(&mut body, self.limits)?;
        for _ in 0..count {
            self.element(&mut body, depth)?;
        }
        ended(&body)
    }

    fn typed_list(&mut self, reader: &mut Reader<'a>, ty: &Type, depth: usize) -> Result<()> {
        let depth = enter(depth, self.limits)?;
        let mut body = reader.sized()?;
        let count = body.length()?;
        ensure_limit("container items", count, self.limits.max_container_items)?;
        if let Some(size) = ty.fixed_size() {
            // Values of one size are checked as a block.
            let bytes = body.take_long(count.checked_mul(size).ok_or(Error::SizeOverflow)?)?;
            ensure_limit(
                "bytes value bytes",
                bytes.len() as u64,
                self.limits.max_bytes_value_bytes,
            )?;
            self.check_block(bytes, ty, size)?;
        } else {
            if count > body.remaining() as u64 {
                return Err(Error::UnexpectedEof);
            }
            for _ in 0..count {
                self.value(&mut body, ty, depth)?;
            }
        }
        ended(&body)
    }

    fn check_block(&self, bytes: &[u8], ty: &Type, size: u64) -> Result<()> {
        if ty.any_bytes_are_values() || size == 0 {
            return Ok(());
        }
        bytes
            .chunks_exact(size as usize)
            .try_for_each(|value| check_fixed(value, ty))
    }

    fn array(&mut self, reader: &mut Reader<'a>, ty: &Type) -> Result<()> {
        let array = read_array(reader, ty.clone())?;
        ensure_limit(
            "bytes value bytes",
            array.data.len() as u64,
            self.limits.max_bytes_value_bytes,
        )?;
        self.check_block(array.data, ty, array.element_size)
    }

    fn value(&mut self, reader: &mut Reader<'a>, ty: &Type, depth: usize) -> Result<()> {
        match ty {
            Type::String => read_string(reader, self.limits).map(drop),
            Type::Bytes => read_bytes(reader, self.limits).map(drop),
            Type::Name => {
                let id = u16::from_le_bytes(reader.array()?);
                shared_name(self.resolver.shared(), u64::from(id)).map(drop)
            }
            Type::Optional(inner) => {
                if read_presence(reader)? {
                    self.value(reader, inner, enter(depth, self.limits)?)
                } else {
                    Ok(())
                }
            }
            Type::Object => self.object(reader, depth),
            Type::List => self.list(reader, depth),
            Type::TypedList(inner) => self.typed_list(reader, inner, depth),
            Type::Array(inner) => self.array(reader, inner),
            Type::Any => self.element(reader, depth),
            fixed => {
                let size = fixed.fixed_size().ok_or(Error::TypeMismatch)?;
                check_fixed(reader.take_long(size)?, fixed)
            }
        }
    }
}

/// A checked document, read in place.
#[derive(Debug)]
pub struct DocumentView<'a> {
    header: DocumentHeader,
    resolver: Resolver<'a>,
    /// The reader at the document's element.
    root: Reader<'a>,
}

impl<'a> DocumentView<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        Self::parse_with_options(bytes, DecodeOptions::default())
    }

    /// Reads a document and checks all of it.
    pub fn parse_with_options(bytes: &'a [u8], options: DecodeOptions) -> Result<Self> {
        Self::parse_noting(bytes, options, false).map(|(view, _)| view)
    }

    /// Reads and checks a document. With `references`, returns where its
    /// references by offset lie and what each names.
    pub(crate) fn parse_noting(
        bytes: &'a [u8],
        options: DecodeOptions,
        references: bool,
    ) -> Result<(Self, Vec<(u64, u64)>)> {
        let (header, shared) = open_document(bytes, &options)?;
        let mut resolver = Resolver::new(bytes, header.length_mode, shared);
        if references {
            resolver.record_references();
        }
        let root = Reader::at(
            &bytes[header.head_len..],
            header.length_mode,
            header.head_len,
        );
        let mut reader = root;
        Walk {
            resolver: &mut resolver,
            limits: &options.limits,
        }
        .element(&mut reader, 0)?;
        // Padding may follow the element.
        if reader.peek_tag().is_some() {
            return Err(Error::TrailingBytes);
        }
        let references = resolver.take_references();
        Ok((
            Self {
                header,
                resolver,
                root,
            },
            references,
        ))
    }

    /// What the document's references name.
    pub(crate) fn resolver(&self) -> &Resolver<'a> {
        &self.resolver
    }

    /// The reader at the document's element.
    pub(crate) fn root_reader(&self) -> Reader<'a> {
        self.root
    }

    pub const fn header(&self) -> &DocumentHeader {
        &self.header
    }

    /// The application's version of the content.
    pub const fn version_id(&self) -> u16 {
        self.header.content_version
    }

    pub const fn length_mode(&self) -> LengthMode {
        self.header.length_mode
    }

    /// The shared set the document is written with.
    pub fn shared_definitions(&self) -> Option<&'static SharedDefinitions> {
        self.resolver.shared().map(Shared::set)
    }

    /// The document's element.
    pub fn root(&self) -> Result<ElementView<'_>> {
        read_element_view(&mut { self.root }, &self.resolver)
    }

    /// The document's element as a slice of fixed-layout records, when it is
    /// an array of `T`'s layout that lies at an address of `T`'s alignment.
    pub fn fixed_layout_records<T: FixedLayoutRecord>(&self) -> Result<&'a [T]> {
        let mut reader = self.root;
        loop {
            match reader.tag()? {
                tag::LAYOUT => {
                    reader.sized()?;
                }
                tag::ARRAY => break,
                _ => return Err(Error::TypeMismatch),
            }
        }
        let element_type = Type::decode(&mut KnownTypes {
            reader: &mut reader,
            resolver: &self.resolver,
        })?;
        let Type::Record(layout) = &element_type else {
            return Err(Error::TypeMismatch);
        };
        if **layout != *T::layout() {
            return Err(Error::TypeMismatch);
        }
        let array = read_array(&mut reader, element_type)?;
        fixed_layout_records_from_bytes(array.data)
    }
}

/// One element of a document, or one value of a typed list or of a record.
#[derive(Debug, Clone)]
pub enum ElementView<'a> {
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
    Id([u8; 16]),
    Timestamp(i64),
    /// A string or a name.
    String(&'a str),
    Bytes(&'a [u8]),
    Some(SomeView<'a>),
    /// An object, a structure, an instance or a variant.
    Object(ObjectView<'a>),
    /// A list or a typed list.
    List(ListView<'a>),
    Array(ArrayView<'a>),
    Record(RecordView<'a>),
    Extension(ExtensionView<'a>),
}

/// A present optional value.
#[derive(Debug, Clone)]
pub struct SomeView<'a> {
    content: Reader<'a>,
    /// The type of the value, when a type gives it no tag.
    ty: Option<Type>,
    resolver: &'a Resolver<'a>,
}

impl<'a> SomeView<'a> {
    /// The value that is present.
    pub fn get(&self) -> Result<ElementView<'a>> {
        let mut reader = self.content;
        match &self.ty {
            Some(ty) => read_value_view(&mut reader, ty, self.resolver),
            None => read_element_view(&mut reader, self.resolver),
        }
    }
}

/// How an object's pairs are written.
#[derive(Debug, Clone)]
enum Pairs<'a> {
    /// `count` pairs, each with its key.
    Keyed(u64),
    /// Elements for the first of these keys, then pairs after a tail marker.
    Instance(Arc<[&'a str]>),
}

#[derive(Debug, Clone)]
pub struct ObjectView<'a> {
    content: Reader<'a>,
    pairs: Pairs<'a>,
    count: u64,
    resolver: &'a Resolver<'a>,
}

impl<'a> ObjectView<'a> {
    pub const fn len(&self) -> u64 {
        self.count
    }

    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The number of bytes the object's content takes.
    pub const fn encoded_len(&self) -> usize {
        self.content.remaining()
    }

    /// The object's pairs in order.
    pub fn fields(&self) -> ObjectFields<'a> {
        ObjectFields {
            reader: self.content,
            state: match &self.pairs {
                Pairs::Keyed(count) => FieldsState::Keyed(*count),
                Pairs::Instance(keys) => FieldsState::Instance(keys.clone(), 0),
            },
            resolver: self.resolver,
        }
    }

    /// The value of `key`, stepping over the values before it.
    pub fn get(&self, key: &str) -> Result<Option<ElementView<'a>>> {
        let mut fields = self.fields();
        while let Some(next) = fields.next_key() {
            if next? == key {
                return read_element_view(&mut fields.reader, self.resolver).map(Some);
            }
            self.resolver.skip_known(&mut fields.reader)?;
        }
        Ok(None)
    }
}

enum FieldsState<'a> {
    Keyed(u64),
    /// The keys of the instance and how many of them have had their element.
    Instance(Arc<[&'a str]>, usize),
    /// The pairs after an instance's tail marker.
    Tail,
    Done,
}

pub struct ObjectFields<'a> {
    reader: Reader<'a>,
    state: FieldsState<'a>,
    resolver: &'a Resolver<'a>,
}

impl<'a> ObjectFields<'a> {
    /// The key of the next pair, whose element the reader is then at.
    fn next_key(&mut self) -> Option<Result<&'a str>> {
        let key = match &mut self.state {
            FieldsState::Keyed(0) | FieldsState::Done => return None,
            FieldsState::Keyed(remaining) => {
                *remaining -= 1;
                self.resolver.key(&mut self.reader)
            }
            FieldsState::Instance(keys, index) => {
                if self.reader.is_empty() {
                    return None;
                }
                if self.reader.peek_tag() == Some(tag::TAIL) {
                    self.state = FieldsState::Tail;
                    return match self.reader.tag() {
                        Ok(_) => self.next_key(),
                        Err(error) => Some(Err(error)),
                    };
                }
                let key = keys.get(*index).copied();
                *index += 1;
                key.ok_or(Error::ContainerSizeMismatch)
            }
            FieldsState::Tail => {
                if self.reader.is_empty() {
                    return None;
                }
                self.resolver.key(&mut self.reader)
            }
        };
        if key.is_err() {
            self.state = FieldsState::Done;
        }
        Some(key)
    }
}

impl<'a> Iterator for ObjectFields<'a> {
    type Item = Result<(&'a str, ElementView<'a>)>;

    fn next(&mut self) -> Option<Self::Item> {
        let key = match self.next_key()? {
            Ok(key) => key,
            Err(error) => return Some(Err(error)),
        };
        let value = read_element_view(&mut self.reader, self.resolver);
        if value.is_err() {
            self.state = FieldsState::Done;
        }
        Some(value.map(|value| (key, value)))
    }
}

/// A list of elements, or a typed list of values of one type.
#[derive(Debug, Clone)]
pub struct ListView<'a> {
    content: Reader<'a>,
    count: u64,
    ty: Option<Type>,
    resolver: &'a Resolver<'a>,
}

impl<'a> ListView<'a> {
    pub const fn len(&self) -> u64 {
        self.count
    }

    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The type of the values of a typed list; `None` for a list of elements.
    pub const fn element_type(&self) -> Option<&Type> {
        self.ty.as_ref()
    }

    /// The bytes of the list's values, which for a typed list of fixed-size
    /// values are the values one after another.
    pub fn encoded_values(&self) -> &'a [u8] {
        self.content.rest()
    }

    pub fn values(&self) -> ListValues<'a> {
        ListValues {
            reader: self.content,
            remaining: self.count,
            ty: self.ty.clone(),
            resolver: self.resolver,
        }
    }
}

pub struct ListValues<'a> {
    reader: Reader<'a>,
    remaining: u64,
    ty: Option<Type>,
    resolver: &'a Resolver<'a>,
}

impl<'a> ListValues<'a> {
    /// Steps over the next `count` values.
    pub fn skip_values(&mut self, count: u64) -> Result<()> {
        let resolver = self.resolver;
        let mut record_size =
            |reference: u64, _: u64| resolver.known_layout(reference).map(|layout| layout.size);
        for _ in 0..count.min(self.remaining) {
            self.remaining -= 1;
            match &self.ty {
                Some(ty) => skip_value(&mut self.reader, ty, &mut record_size)?,
                None => skip_element(&mut self.reader, &mut record_size)?,
            }
        }
        Ok(())
    }
}

impl<'a> Iterator for ListValues<'a> {
    type Item = Result<ElementView<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        let value = match &self.ty {
            Some(ty) => read_value_view(&mut self.reader, ty, self.resolver),
            None => read_element_view(&mut self.reader, self.resolver),
        };
        if value.is_err() {
            self.remaining = 0;
        }
        Some(value)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = usize::try_from(self.remaining).unwrap_or(usize::MAX);
        (remaining, Some(remaining))
    }
}

/// A rectangular block of fixed-size values in row-major order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrayView<'a> {
    pub element_type: Type,
    pub element_size: u64,
    pub dimensions: Vec<u64>,
    pub data: &'a [u8],
}

impl<'a> ArrayView<'a> {
    /// The number of values: the product of the dimensions.
    pub fn len(&self) -> u64 {
        self.data.len() as u64 / self.element_size.max(1)
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// The value at `index`, in row-major order.
    pub fn value(&self, index: u64) -> Result<ElementView<'a>> {
        let start = index
            .checked_mul(self.element_size)
            .and_then(|start| usize::try_from(start).ok())
            .ok_or(Error::SizeOverflow)?;
        read_fixed_view(
            self.data.get(start..).ok_or(Error::UnexpectedEof)?,
            &self.element_type,
        )
    }
}

/// A structure of a layout: its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordView<'a> {
    layout: Arc<Layout>,
    data: &'a [u8],
}

impl<'a> RecordView<'a> {
    pub fn layout(&self) -> &Arc<Layout> {
        &self.layout
    }

    /// The bytes of the structure.
    pub const fn data(&self) -> &'a [u8] {
        self.data
    }

    fn value(&self, field: &LayoutField) -> Result<ElementView<'a>> {
        read_fixed_view(
            self.data
                .get(field.offset as usize..)
                .ok_or(Error::UnexpectedEof)?,
            &field.ty,
        )
    }

    /// The value of the field with this name.
    pub fn field(&self, name: &str) -> Result<Option<ElementView<'a>>> {
        self.layout
            .field(name)
            .map(|field| self.value(field))
            .transpose()
    }

    /// The values of the structure's fields, in the order of its layout.
    pub fn fields(&self) -> RecordFields<'a> {
        RecordFields {
            record: self.clone(),
            index: 0,
        }
    }
}

pub struct RecordFields<'a> {
    record: RecordView<'a>,
    index: usize,
}

impl<'a> Iterator for RecordFields<'a> {
    type Item = Result<ElementView<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        let field = self.record.layout.fields.get(self.index)?;
        self.index += 1;
        Some(self.record.value(field))
    }
}

/// An element of a kind this reader does not know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtensionView<'a> {
    pub tag: u8,
    pub data: &'a [u8],
}

fn keyed_object<'a>(reader: &mut Reader<'a>, resolver: &'a Resolver<'a>) -> Result<ObjectView<'a>> {
    let mut content = reader.sized()?;
    let count = content.length()?;
    Ok(ObjectView {
        content,
        pairs: Pairs::Keyed(count),
        count,
        resolver,
    })
}

fn list_view<'a>(
    reader: &mut Reader<'a>,
    ty: Option<Type>,
    resolver: &'a Resolver<'a>,
) -> Result<ListView<'a>> {
    let mut content = reader.sized()?;
    let count = content.length()?;
    Ok(ListView {
        content,
        count,
        ty,
        resolver,
    })
}

/// The bytes of a number of `N` bytes.
fn number<const N: usize>(bytes: &[u8]) -> Result<[u8; N]> {
    bytes.try_into().map_err(|_| Error::TypeMismatch)
}

/// The view of the value of a fixed-size type that `bytes` begin with. Such
/// a value refers to nothing else of its document.
fn read_fixed_view<'a>(bytes: &'a [u8], ty: &Type) -> Result<ElementView<'a>> {
    let size = usize::try_from(ty.fixed_size().ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::LengthTooLarge)?;
    let bytes = bytes.get(..size).ok_or(Error::UnexpectedEof)?;
    Ok(match ty {
        Type::Boolean => match bytes[0] {
            0 => ElementView::Boolean(false),
            1 => ElementView::Boolean(true),
            other => return Err(Error::InvalidBoolean(other)),
        },
        Type::Uint8 => ElementView::Uint8(bytes[0]),
        Type::Int8 => ElementView::Int8(bytes[0] as i8),
        Type::Uint16 => ElementView::Uint16(u16::from_le_bytes(number(bytes)?)),
        Type::Int16 => ElementView::Int16(i16::from_le_bytes(number(bytes)?)),
        Type::Uint32 => ElementView::Uint32(u32::from_le_bytes(number(bytes)?)),
        Type::Int32 => ElementView::Int32(i32::from_le_bytes(number(bytes)?)),
        Type::Uint64 => ElementView::Uint64(u64::from_le_bytes(number(bytes)?)),
        Type::Int64 => ElementView::Int64(i64::from_le_bytes(number(bytes)?)),
        Type::Float32 => ElementView::Float(f32::from_le_bytes(number(bytes)?)),
        Type::Float64 => ElementView::Double(f64::from_le_bytes(number(bytes)?)),
        Type::Id => ElementView::Id(number(bytes)?),
        Type::Timestamp => ElementView::Timestamp(i64::from_le_bytes(number(bytes)?)),
        Type::FixedBytes(_) => ElementView::Bytes(bytes),
        Type::Record(layout) => ElementView::Record(RecordView {
            layout: layout.clone(),
            data: bytes,
        }),
        // The values of an inline array are an array of one dimension.
        Type::InlineArray(inner, count) => ElementView::Array(ArrayView {
            element_type: (**inner).clone(),
            element_size: inner.fixed_size().ok_or(Error::TypeMismatch)?,
            dimensions: vec![*count],
            data: bytes,
        }),
        _ => return Err(Error::TypeMismatch),
    })
}

/// The bytes a reader has stepped over since it was at `start`.
fn span<'a>(mut start: Reader<'a>, end: &Reader<'a>) -> Result<Reader<'a>> {
    let length = end.offset() - start.offset();
    start.sub(length)
}

/// The view of the element at the reader, which steps past it.
pub(crate) fn read_element_view<'a>(
    reader: &mut Reader<'a>,
    resolver: &'a Resolver<'a>,
) -> Result<ElementView<'a>> {
    let code = loop {
        match reader.tag()? {
            // A definition is not the element; the element follows it.
            tag::LAYOUT => {
                reader.sized()?;
            }
            code => break code,
        }
    };
    Ok(match code {
        tag::NULL => ElementView::Null,
        tag::FALSE => ElementView::Boolean(false),
        tag::TRUE => ElementView::Boolean(true),
        tag::UINT8 => ElementView::Uint8(reader.u8()?),
        tag::INT8 => ElementView::Int8(reader.u8()? as i8),
        tag::UINT16 => ElementView::Uint16(u16::from_le_bytes(reader.array()?)),
        tag::INT16 => ElementView::Int16(i16::from_le_bytes(reader.array()?)),
        tag::UINT32 => ElementView::Uint32(u32::from_le_bytes(reader.array()?)),
        tag::INT32 => ElementView::Int32(i32::from_le_bytes(reader.array()?)),
        tag::UINT64 => ElementView::Uint64(u64::from_le_bytes(reader.array()?)),
        tag::INT64 => ElementView::Int64(i64::from_le_bytes(reader.array()?)),
        tag::FLOAT32 => ElementView::Float(f32::from_le_bytes(reader.array()?)),
        tag::FLOAT64 => ElementView::Double(f64::from_le_bytes(reader.array()?)),
        tag::ID => ElementView::Id(reader.array()?),
        tag::TIMESTAMP => ElementView::Timestamp(i64::from_le_bytes(reader.array()?)),
        tag::STRING => {
            let length = reader.length()?;
            ElementView::String(reader.str(length)?)
        }
        tag::BYTES => {
            let length = reader.length()?;
            ElementView::Bytes(reader.take_long(length)?)
        }
        tag::NAME => {
            let id = u16::from_le_bytes(reader.array()?);
            ElementView::String(shared_name(resolver.shared(), u64::from(id))?)
        }
        tag::SOME => {
            let start = *reader;
            resolver.skip_known(reader)?;
            ElementView::Some(SomeView {
                content: span(start, reader)?,
                ty: None,
                resolver,
            })
        }
        tag::VARIANT => {
            // An object of one pair: its key, then its element.
            let start = *reader;
            resolver.key(reader)?;
            resolver.skip_known(reader)?;
            ElementView::Object(ObjectView {
                content: span(start, reader)?,
                pairs: Pairs::Keyed(1),
                count: 1,
                resolver,
            })
        }
        tag::OBJECT | tag::STRUCTURE => ElementView::Object(keyed_object(reader, resolver)?),
        tag::INSTANCE | tag::PARTIAL_INSTANCE => {
            let reference = reader.length()?;
            let keys = resolver.known_keys(reference)?.clone();
            let content = reader.sized()?;
            let count = if code == tag::INSTANCE {
                keys.len() as u64
            } else {
                // The elements it has, then the pairs of its tail.
                let mut fields = ObjectFields {
                    reader: content,
                    state: FieldsState::Instance(keys.clone(), 0),
                    resolver,
                };
                let mut count = 0;
                while let Some(key) = fields.next_key() {
                    key?;
                    resolver.skip_known(&mut fields.reader)?;
                    count += 1;
                }
                count
            };
            ElementView::Object(ObjectView {
                content,
                pairs: Pairs::Instance(keys),
                count,
                resolver,
            })
        }
        tag::LIST => ElementView::List(list_view(reader, None, resolver)?),
        tag::TYPED_LIST => {
            let ty = Type::decode(&mut KnownTypes { reader, resolver })?;
            ElementView::List(list_view(reader, Some(ty), resolver)?)
        }
        tag::ARRAY => {
            let ty = Type::decode(&mut KnownTypes { reader, resolver })?;
            ElementView::Array(read_array(reader, ty)?)
        }
        tag::RECORD => {
            let reference = reader.length()?;
            let layout = resolver.known_layout(reference)?.clone();
            ElementView::Record(RecordView {
                data: reader.take_long(layout.size)?,
                layout,
            })
        }
        code if code >= tag::EXTENSION_FIRST => {
            let length = reader.length()?;
            ElementView::Extension(ExtensionView {
                tag: code,
                data: reader.take_long(length)?,
            })
        }
        code => return Err(Error::InvalidTypeId(code)),
    })
}

/// The view of the value of `ty` at the reader, which steps past it.
fn read_value_view<'a>(
    reader: &mut Reader<'a>,
    ty: &Type,
    resolver: &'a Resolver<'a>,
) -> Result<ElementView<'a>> {
    Ok(match ty {
        Type::String => {
            let length = reader.length()?;
            ElementView::String(reader.str(length)?)
        }
        Type::Bytes => {
            let length = reader.length()?;
            ElementView::Bytes(reader.take_long(length)?)
        }
        Type::Name => {
            let id = u16::from_le_bytes(reader.array()?);
            ElementView::String(shared_name(resolver.shared(), u64::from(id))?)
        }
        Type::Optional(inner) => {
            if !read_presence(reader)? {
                return Ok(ElementView::Null);
            }
            let start = *reader;
            skip_value(reader, inner, &mut |reference, _| {
                resolver.known_layout(reference).map(|layout| layout.size)
            })?;
            ElementView::Some(SomeView {
                content: span(start, reader)?,
                ty: Some((**inner).clone()),
                resolver,
            })
        }
        Type::Object => ElementView::Object(keyed_object(reader, resolver)?),
        Type::List => ElementView::List(list_view(reader, None, resolver)?),
        Type::TypedList(inner) => {
            ElementView::List(list_view(reader, Some((**inner).clone()), resolver)?)
        }
        Type::Array(inner) => ElementView::Array(read_array(reader, (**inner).clone())?),
        Type::Any => read_element_view(reader, resolver)?,
        fixed => {
            let size = fixed.fixed_size().ok_or(Error::TypeMismatch)?;
            read_fixed_view(reader.take_long(size)?, fixed)?
        }
    })
}
