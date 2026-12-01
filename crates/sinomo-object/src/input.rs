//! Where the serde reader takes a document's bytes from.
//!
//! A document held in one slice lends its strings and bytes to the value
//! being read, and what it refers to is read where it lies. A document that
//! arrives in chunks is never joined: the reader keeps only the chunk it is
//! in, copies each string and bytes value straight into the value's own
//! allocation, and keeps the keys of the structures it has passed.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use super::definitions::{SHARED_REFERENCE_BYTES, Shared, shared_name, shared_template};
use super::layout::Layout;
use super::reader::Reader;
use super::types::{Type, TypeSource, tag};
use super::view::{Resolver, document_header, enter, open_document};
use super::{DecodeLimits, DecodeOptions, Error, LengthMode, Result, ensure_limit};

/// A string of a document: lent by the document, or copied out of it.
#[derive(Clone)]
pub(crate) enum Text<'de> {
    Borrowed(&'de str),
    Owned(String),
}

impl Text<'_> {
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Borrowed(text) => text,
            Self::Owned(text) => text,
        }
    }
}

/// The bytes of a value: lent by the document, or copied out of it.
pub(crate) enum Blob<'de> {
    Borrowed(&'de [u8]),
    Owned(Vec<u8>),
}

impl Blob<'_> {
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Borrowed(bytes) => bytes,
            Self::Owned(bytes) => bytes,
        }
    }
}

/// The hash of a reference: references are offsets and small ids, which one
/// multiplication spreads.
#[derive(Default)]
pub(crate) struct ReferenceHasher(u64);

impl std::hash::Hasher for ReferenceHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u64(u64::from(*byte));
        }
    }

    fn write_u64(&mut self, value: u64) {
        let hash = (self.0 ^ value).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 = hash ^ (hash >> 32);
    }
}

/// A map from references to what they name.
pub(crate) type ByReference<T> = HashMap<u64, T, std::hash::BuildHasherDefault<ReferenceHasher>>;

/// The keys a reference names, and whether the last type that read an
/// instance of them takes its fields in their order.
pub(crate) struct Template<'de> {
    pub(crate) keys: Vec<Text<'de>>,
    /// The address of the field list the keys were last compared with.
    fields: Cell<usize>,
    in_order: Cell<bool>,
}

impl<'de> Template<'de> {
    fn new(keys: Vec<Text<'de>>) -> Rc<Self> {
        Rc::new(Self {
            keys,
            fields: Cell::new(0),
            in_order: Cell::new(false),
        })
    }

    /// Whether the keys are exactly `fields`, in order. A type's field list
    /// is one static, so the comparison is made once for each type.
    #[inline]
    pub(crate) fn is(&self, fields: &'static [&'static str]) -> bool {
        let address = fields.as_ptr() as usize;
        if self.fields.get() != address {
            self.fields.set(address);
            self.in_order.set(
                self.keys.len() == fields.len()
                    && self
                        .keys
                        .iter()
                        .zip(fields)
                        .all(|(key, field)| key.as_str() == *field),
            );
        }
        self.in_order.get()
    }
}

pub(crate) trait Input<'de> {
    fn limits(&self) -> &DecodeLimits;

    fn mode(&self) -> LengthMode;

    fn shared(&self) -> Option<&Shared>;

    /// Where the next byte lies, from the document's start.
    fn offset(&self) -> u64;

    fn u8(&mut self) -> Result<u8>;

    /// The next byte, which stays unread.
    fn peek_u8(&mut self) -> Result<u8>;

    fn fixed<const N: usize>(&mut self) -> Result<[u8; N]>;

    fn length(&mut self) -> Result<u64>;

    fn text(&mut self, length: u64) -> Result<Text<'de>>;

    fn blob(&mut self, length: u64) -> Result<Blob<'de>>;

    fn skip(&mut self, length: u64) -> Result<()>;

    /// How many bytes are left of the innermost container.
    fn remaining(&self) -> u64;

    /// Begins a container of `size` bytes. Returns the end of the container
    /// around it, which [`Input::leave`] restores.
    fn enter(&mut self, size: u64) -> Result<u64>;

    /// Ends the innermost container, whose content must have ended.
    fn leave(&mut self, outer: u64) -> Result<()>;

    /// The keys a reference names, for the element that begins at `before`.
    fn template(&mut self, reference: u64, before: u64) -> Result<Rc<Template<'de>>>;

    /// The size of the layout a reference names.
    fn record_size(&mut self, reference: u64, before: u64) -> Result<u64>;

    /// Passes a layout's definition, whose tag at `offset` is read.
    fn layout_definition(&mut self, offset: u64) -> Result<()>;

    /// Whether the input keeps the keys of the structures it passes, which
    /// one that cannot go back must.
    fn keeps_keys(&self) -> bool;

    /// Keeps the keys of the structure or partial instance at `offset`.
    fn keep_keys(&mut self, offset: u64, keys: Vec<Text<'de>>);

    /// Steps over one element.
    fn skip_element(&mut self) -> Result<()>;

    /// Reads past padding and definitions to the next tag, which stays
    /// unread.
    #[inline]
    fn peek_tag(&mut self) -> Result<u8> {
        loop {
            match self.peek_u8()? {
                tag::PADDING => {
                    self.u8()?;
                }
                tag::LAYOUT => {
                    let offset = self.offset();
                    self.u8()?;
                    self.layout_definition(offset)?;
                }
                code => return Ok(code),
            }
        }
    }

    /// Reads the next tag.
    #[inline]
    fn tag(&mut self) -> Result<u8> {
        let tag = self.peek_tag()?;
        self.u8()?;
        Ok(tag)
    }

    fn name(&mut self) -> Result<Text<'de>> {
        let id = u16::from_le_bytes(self.fixed()?);
        shared_name(self.shared(), u64::from(id)).map(Text::Borrowed)
    }

    /// Reads a string's length and the string.
    fn string(&mut self) -> Result<Text<'de>> {
        let length = self.length()?;
        ensure_limit("string bytes", length, self.limits().max_string_bytes)?;
        self.text(length)
    }

    /// Reads a bytes value's length and the bytes.
    fn bytes(&mut self) -> Result<Blob<'de>> {
        let length = self.length()?;
        ensure_limit(
            "bytes value bytes",
            length,
            self.limits().max_bytes_value_bytes,
        )?;
        self.blob(length)
    }

    /// Reads a key: the id of a shared name, or a string in place.
    #[inline]
    fn key(&mut self) -> Result<Text<'de>> {
        let key = self.length()?;
        let flag = self.mode().flag();
        if key & flag != 0 {
            return shared_name(self.shared(), key & !flag).map(Text::Borrowed);
        }
        ensure_limit("string bytes", key, self.limits().max_string_bytes)?;
        self.text(key)
    }

    /// Begins a container: reads its size and enters it.
    #[inline]
    fn enter_sized(&mut self) -> Result<u64> {
        let size = self.length()?;
        self.enter(size)
    }

    /// Reads a count and checks it against what the container can hold: every
    /// item takes at least one byte.
    #[inline]
    fn count(&mut self) -> Result<u64> {
        let count = self.length()?;
        ensure_limit("container items", count, self.limits().max_container_items)?;
        if count > self.remaining() {
            return Err(Error::UnexpectedEof);
        }
        Ok(count)
    }
}

/// Reads the encoding of a type from an input. A layout the type names is
/// known by its size alone, which is what stepping over its records takes.
struct TypeBytes<'i, I: ?Sized>(&'i mut I);

impl<'de, I: Input<'de> + ?Sized> TypeSource for TypeBytes<'_, I> {
    fn u8(&mut self) -> Result<u8> {
        self.0.u8()
    }

    fn length(&mut self) -> Result<u64> {
        self.0.length()
    }

    fn layout(&mut self, reference: u64) -> Result<Arc<Layout>> {
        let before = self.0.offset();
        Ok(Arc::new(Layout {
            name: String::new(),
            size: self.0.record_size(reference, before)?,
            alignment: 1,
            fields: Vec::new(),
        }))
    }
}

pub(crate) fn read_type<'de, I: Input<'de> + ?Sized>(input: &mut I) -> Result<Type> {
    Type::decode(&mut TypeBytes(input))
}

/// A document held in one slice.
pub(crate) struct SliceInput<'de> {
    document: &'de [u8],
    pos: usize,
    /// Where the innermost container ends.
    end: usize,
    limits: DecodeLimits,
    resolver: Resolver<'de>,
    templates: ByReference<Rc<Template<'de>>>,
}

impl<'de> SliceInput<'de> {
    /// Opens a document. Returns the input at the document's element.
    pub(crate) fn open(bytes: &'de [u8], options: &DecodeOptions) -> Result<Self> {
        let (header, shared) = open_document(bytes, options)?;
        Ok(Self {
            document: bytes,
            pos: header.head_len,
            end: bytes.len(),
            limits: options.limits,
            resolver: Resolver::new(bytes, header.length_mode, shared),
            templates: ByReference::default(),
        })
    }

    /// Checks that nothing but padding follows the document's element.
    pub(crate) fn finish(&self) -> Result<()> {
        if self.document[self.pos..].iter().all(|byte| *byte == 0) {
            Ok(())
        } else {
            Err(Error::TrailingBytes)
        }
    }

    #[inline]
    fn take(&mut self, length: usize) -> Result<&'de [u8]> {
        if length > self.end - self.pos {
            return Err(Error::UnexpectedEof);
        }
        let slice = &self.document[self.pos..self.pos + length];
        self.pos += length;
        Ok(slice)
    }

    #[inline]
    fn take_long(&mut self, length: u64) -> Result<&'de [u8]> {
        self.take(usize::try_from(length).map_err(|_| Error::UnexpectedEof)?)
    }
}

impl<'de> Input<'de> for SliceInput<'de> {
    #[inline]
    fn limits(&self) -> &DecodeLimits {
        &self.limits
    }

    #[inline]
    fn mode(&self) -> LengthMode {
        self.resolver.mode()
    }

    #[inline]
    fn shared(&self) -> Option<&Shared> {
        self.resolver.shared()
    }

    #[inline]
    fn offset(&self) -> u64 {
        self.pos as u64
    }

    #[inline]
    fn u8(&mut self) -> Result<u8> {
        if self.pos >= self.end {
            return Err(Error::UnexpectedEof);
        }
        let byte = self.document[self.pos];
        self.pos += 1;
        Ok(byte)
    }

    #[inline]
    fn peek_u8(&mut self) -> Result<u8> {
        if self.pos >= self.end {
            return Err(Error::UnexpectedEof);
        }
        Ok(self.document[self.pos])
    }

    #[inline]
    fn fixed<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self
            .take(N)?
            .try_into()
            .expect("take returns the requested length"))
    }

    #[inline]
    fn length(&mut self) -> Result<u64> {
        let mode = self.resolver.mode();
        Ok(mode.read(self.take(mode.width())?))
    }

    #[inline]
    fn text(&mut self, length: u64) -> Result<Text<'de>> {
        std::str::from_utf8(self.take_long(length)?)
            .map(Text::Borrowed)
            .map_err(|_| Error::InvalidUtf8)
    }

    #[inline]
    fn blob(&mut self, length: u64) -> Result<Blob<'de>> {
        self.take_long(length).map(Blob::Borrowed)
    }

    #[inline]
    fn skip(&mut self, length: u64) -> Result<()> {
        self.take_long(length).map(drop)
    }

    #[inline]
    fn remaining(&self) -> u64 {
        (self.end - self.pos) as u64
    }

    #[inline]
    fn enter(&mut self, size: u64) -> Result<u64> {
        let size = usize::try_from(size).map_err(|_| Error::UnexpectedEof)?;
        if size > self.end - self.pos {
            return Err(Error::UnexpectedEof);
        }
        let outer = self.end;
        self.end = self.pos + size;
        Ok(outer as u64)
    }

    #[inline]
    fn leave(&mut self, outer: u64) -> Result<()> {
        if self.pos != self.end {
            return Err(Error::ContainerSizeMismatch);
        }
        self.end = outer as usize;
        Ok(())
    }

    fn template(&mut self, reference: u64, before: u64) -> Result<Rc<Template<'de>>> {
        if let Some(template) = self.templates.get(&reference) {
            return Ok(template.clone());
        }
        let keys = self.resolver.keys(reference, before)?;
        let template = Template::new(keys.iter().map(|key| Text::Borrowed(key)).collect());
        self.templates.insert(reference, template.clone());
        Ok(template)
    }

    fn record_size(&mut self, reference: u64, before: u64) -> Result<u64> {
        self.resolver
            .layout(reference, before)
            .map(|layout| layout.size)
    }

    fn layout_definition(&mut self, _offset: u64) -> Result<()> {
        // A definition is read where it lies when something refers to it.
        let size = self.length()?;
        self.skip(size)
    }

    #[inline]
    fn keeps_keys(&self) -> bool {
        false
    }

    fn keep_keys(&mut self, _offset: u64, _keys: Vec<Text<'de>>) {}

    fn skip_element(&mut self) -> Result<()> {
        let mut reader = Reader::at(
            &self.document[self.pos..self.end],
            self.resolver.mode(),
            self.pos,
        );
        self.resolver.skip(&mut reader)?;
        self.pos = reader.offset() as usize;
        Ok(())
    }
}

/// Lends the current chunk until the next consumption or lookup. The source
/// owns that chunk; the reader never copies or boxes it.
pub(crate) trait ChunkSource {
    fn available(&mut self) -> Result<&[u8]>;
    fn consume(&mut self, bytes: usize);
}

pub(crate) struct ChunkCursor<I, B> {
    chunks: I,
    current: Option<B>,
    current_offset: usize,
}

impl<I, B> ChunkCursor<I, B> {
    pub(crate) fn new(chunks: I) -> Self {
        Self {
            chunks,
            current: None,
            current_offset: 0,
        }
    }
}

impl<I, B> ChunkSource for ChunkCursor<I, B>
where
    I: Iterator<Item = Result<B>>,
    B: AsRef<[u8]>,
{
    fn available(&mut self) -> Result<&[u8]> {
        while !self
            .current
            .as_ref()
            .is_some_and(|chunk| self.current_offset < chunk.as_ref().len())
        {
            // Release the previous chunk before requesting its successor, so
            // even a blocking producer retains only one chunk in this cursor.
            self.current = None;
            self.current_offset = 0;
            let Some(chunk) = self.chunks.next().transpose()? else {
                return Ok(&[]);
            };
            if !chunk.as_ref().is_empty() {
                self.current = Some(chunk);
            }
        }
        Ok(&self.current.as_ref().expect("available chunk").as_ref()[self.current_offset..])
    }

    fn consume(&mut self, bytes: usize) {
        debug_assert!(
            self.current
                .as_ref()
                .is_some_and(|chunk| bytes <= chunk.as_ref().len() - self.current_offset)
        );
        self.current_offset += bytes;
    }
}

/// A document that arrives in chunks.
pub(crate) struct ChunkInput<'s> {
    source: &'s mut dyn ChunkSource,
    /// How many bytes of the document are read.
    position: u64,
    /// Where the innermost container ends.
    end: u64,
    mode: LengthMode,
    limits: DecodeLimits,
    shared: Option<Shared>,
    /// The keys of the structures the reader has passed, and of the shared
    /// templates it has met.
    templates: ByReference<Rc<Template<'static>>>,
    /// The sizes of the layouts the reader has passed.
    layouts: ByReference<u64>,
}

impl<'s> ChunkInput<'s> {
    /// Opens a document of `document_bytes` bytes. Returns the input at the
    /// document's element.
    pub(crate) fn open(
        source: &'s mut dyn ChunkSource,
        document_bytes: u64,
        options: &DecodeOptions,
    ) -> Result<Self> {
        ensure_limit(
            "document bytes",
            document_bytes,
            options.limits.max_document_bytes,
        )?;
        let mut input = Self {
            source,
            position: 0,
            end: document_bytes,
            mode: LengthMode::U64,
            limits: options.limits,
            shared: None,
            templates: ByReference::default(),
            layouts: ByReference::default(),
        };
        // The longest head: the metadata with a length of eight bytes.
        let mut head = [0_u8; 18];
        input.fill(&mut head[..10])?;
        let width = LengthMode::from_code(head[6]).map_or(0, LengthMode::width);
        input.fill(&mut head[10..10 + width])?;
        let header = document_header(&head[..10 + width])?;
        if header.document_length != document_bytes {
            return Err(Error::DocumentLengthMismatch {
                expected: header.document_length,
                actual: document_bytes,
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
        input.mode = header.length_mode;
        if header.shared {
            let reference = input.fixed::<SHARED_REFERENCE_BYTES>()?;
            input.shared = Some(Shared::read(reference, options)?);
        }
        Ok(input)
    }

    /// Checks that nothing but padding follows the document's element, and
    /// that the chunks end with the document.
    pub(crate) fn finish(&mut self) -> Result<()> {
        while self.position != self.end {
            if self.fixed::<1>()?[0] != 0 {
                return Err(Error::TrailingBytes);
            }
        }
        if !self.source.available()?.is_empty() {
            return Err(Error::TrailingBytes);
        }
        Ok(())
    }

    fn fill(&mut self, output: &mut [u8]) -> Result<()> {
        if output.len() as u64 > self.end - self.position {
            return Err(Error::UnexpectedEof);
        }
        let mut filled = 0;
        while filled < output.len() {
            let available = self.source.available()?;
            if available.is_empty() {
                return Err(Error::UnexpectedEof);
            }
            let copied = available.len().min(output.len() - filled);
            output[filled..filled + copied].copy_from_slice(&available[..copied]);
            self.source.consume(copied);
            self.position += copied as u64;
            filled += copied;
        }
        Ok(())
    }

    /// Copies the next `length` bytes into their own allocation.
    fn owned(&mut self, length: u64, context: &'static str) -> Result<Vec<u8>> {
        if length > self.end - self.position {
            return Err(Error::UnexpectedEof);
        }
        let length = usize::try_from(length).map_err(|_| Error::LengthTooLarge)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(length)
            .map_err(|_| Error::ResourceExhausted {
                context,
                requested_bytes: length,
            })?;
        while bytes.len() < length {
            let available = self.source.available()?;
            if available.is_empty() {
                return Err(Error::UnexpectedEof);
            }
            let copied = available.len().min(length - bytes.len());
            bytes.extend_from_slice(&available[..copied]);
            self.source.consume(copied);
            self.position += copied as u64;
        }
        Ok(bytes)
    }
}

impl<'de> Input<'de> for ChunkInput<'_> {
    fn limits(&self) -> &DecodeLimits {
        &self.limits
    }

    fn mode(&self) -> LengthMode {
        self.mode
    }

    fn shared(&self) -> Option<&Shared> {
        self.shared.as_ref()
    }

    fn offset(&self) -> u64 {
        self.position
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.fixed::<1>()?[0])
    }

    fn peek_u8(&mut self) -> Result<u8> {
        if self.position >= self.end {
            return Err(Error::UnexpectedEof);
        }
        self.source
            .available()?
            .first()
            .copied()
            .ok_or(Error::UnexpectedEof)
    }

    fn fixed<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        self.fill(&mut bytes)?;
        Ok(bytes)
    }

    fn length(&mut self) -> Result<u64> {
        let mode = self.mode;
        let mut bytes = [0_u8; 8];
        self.fill(&mut bytes[..mode.width()])?;
        Ok(mode.read(&bytes))
    }

    fn text(&mut self, length: u64) -> Result<Text<'de>> {
        String::from_utf8(self.owned(length, "string")?)
            .map(Text::Owned)
            .map_err(|_| Error::InvalidUtf8)
    }

    fn blob(&mut self, length: u64) -> Result<Blob<'de>> {
        self.owned(length, "bytes value").map(Blob::Owned)
    }

    fn skip(&mut self, length: u64) -> Result<()> {
        if length > self.end - self.position {
            return Err(Error::UnexpectedEof);
        }
        let mut left = length;
        while left != 0 {
            let available = self.source.available()?;
            if available.is_empty() {
                return Err(Error::UnexpectedEof);
            }
            let skipped = (available.len() as u64).min(left);
            self.source.consume(skipped as usize);
            self.position += skipped;
            left -= skipped;
        }
        Ok(())
    }

    fn remaining(&self) -> u64 {
        self.end - self.position
    }

    fn enter(&mut self, size: u64) -> Result<u64> {
        if size > self.end - self.position {
            return Err(Error::UnexpectedEof);
        }
        let outer = self.end;
        self.end = self.position + size;
        Ok(outer)
    }

    fn leave(&mut self, outer: u64) -> Result<()> {
        if self.position != self.end {
            return Err(Error::ContainerSizeMismatch);
        }
        self.end = outer;
        Ok(())
    }

    fn template(&mut self, reference: u64, before: u64) -> Result<Rc<Template<'de>>> {
        if let Some(template) = self.templates.get(&reference) {
            return Ok(template.clone());
        }
        let flag = self.mode.flag();
        // A structure the reader has passed is kept; any other offset names
        // nothing the reader has seen.
        if reference & flag == 0 {
            let _ = before;
            return Err(Error::InvalidReference(reference));
        }
        let shared = shared_template(self.shared.as_ref(), reference & !flag)?;
        let template = Template::new(shared.keys.iter().map(|key| Text::Borrowed(key)).collect());
        self.templates.insert(reference, template.clone());
        Ok(template)
    }

    fn record_size(&mut self, reference: u64, _before: u64) -> Result<u64> {
        self.layouts
            .get(&reference)
            .copied()
            .ok_or(Error::InvalidReference(reference))
    }

    fn layout_definition(&mut self, offset: u64) -> Result<()> {
        let outer = Input::enter_sized(self)?;
        let name = Input::length(self)?;
        if name & self.mode.flag() == 0 {
            Input::skip(self, name)?;
        }
        let size = Input::length(self)?;
        self.layouts.insert(offset, size);
        Input::skip(self, self.end - self.position)?;
        Input::leave(self, outer)
    }

    fn keeps_keys(&self) -> bool {
        true
    }

    fn keep_keys(&mut self, offset: u64, keys: Vec<Text<'de>>) {
        // The keys outlive the borrow the reader has them by: a key that is
        // lent here is a shared name, which is copied like any other.
        let keys = keys
            .into_iter()
            .map(|key| match key {
                Text::Borrowed(key) => Text::Owned(key.to_owned()),
                Text::Owned(key) => Text::Owned(key),
            })
            .collect();
        self.templates.insert(offset, Template::new(keys));
    }

    fn skip_element(&mut self) -> Result<()> {
        walk_element(self, 0)
    }
}

/// Steps over one element of an input that keeps what it passes: the keys of
/// the structures inside the element are kept, since what follows may refer
/// to them.
fn walk_element<'de, I: Input<'de> + ?Sized>(input: &mut I, depth: usize) -> Result<()> {
    let code = input.tag()?;
    let offset = input.offset() - 1;
    // What nests is one level deeper than what holds it.
    let depth = match code {
        tag::SOME
        | tag::VARIANT
        | tag::OBJECT
        | tag::STRUCTURE
        | tag::INSTANCE
        | tag::PARTIAL_INSTANCE
        | tag::LIST
        | tag::TYPED_LIST => enter(depth, input.limits())?,
        _ => depth,
    };
    match code {
        tag::NULL | tag::FALSE | tag::TRUE => Ok(()),
        tag::SOME => walk_element(input, depth),
        tag::VARIANT => {
            skip_key(input)?;
            walk_element(input, depth)
        }
        tag::STRING | tag::BYTES => skip_sized(input),
        tag::NAME => input.skip(2),
        tag::OBJECT => walk_object(input, depth, None),
        tag::STRUCTURE => {
            let mut keys = Vec::new();
            walk_object(input, depth, Some(&mut keys))?;
            input.keep_keys(offset, keys);
            Ok(())
        }
        tag::INSTANCE => {
            input.length()?;
            let outer = input.enter_sized()?;
            while input.remaining() != 0 {
                walk_element(input, depth)?;
            }
            input.leave(outer)
        }
        tag::PARTIAL_INSTANCE => {
            let reference = input.length()?;
            let template = input.template(reference, offset)?;
            let outer = input.enter_sized()?;
            let mut keys = Vec::new();
            let mut tail = false;
            while input.remaining() != 0 {
                if !tail && input.peek_tag()? == tag::TAIL {
                    input.tag()?;
                    tail = true;
                    continue;
                }
                keys.push(if tail {
                    input.key()?
                } else {
                    template
                        .keys
                        .get(keys.len())
                        .cloned()
                        .ok_or(Error::InvalidReference(reference))?
                });
                walk_element(input, depth)?;
            }
            input.leave(outer)?;
            input.keep_keys(offset, keys);
            Ok(())
        }
        tag::LIST => {
            let outer = input.enter_sized()?;
            for _ in 0..input.count()? {
                walk_element(input, depth)?;
            }
            input.leave(outer)
        }
        tag::TYPED_LIST => {
            let ty = read_type(input)?;
            walk_typed_list(input, &ty, depth)
        }
        tag::ARRAY => {
            Type::skip(&mut TypeBytes(input))?;
            let element_size = input.length()?;
            let mut items = 1_u64;
            for _ in 0..input.u8()? {
                items = items
                    .checked_mul(input.length()?)
                    .ok_or(Error::SizeOverflow)?;
            }
            input.skip(items.checked_mul(element_size).ok_or(Error::SizeOverflow)?)
        }
        tag::RECORD => {
            let reference = input.length()?;
            let size = input.record_size(reference, offset)?;
            input.skip(size)
        }
        code if code >= tag::EXTENSION_FIRST => skip_sized(input),
        code => match tag::scalar_size(code) {
            Some(size) => input.skip(size as u64),
            None => Err(Error::InvalidTypeId(code)),
        },
    }
}

fn skip_sized<'de, I: Input<'de> + ?Sized>(input: &mut I) -> Result<()> {
    let size = input.length()?;
    input.skip(size)
}

fn skip_key<'de, I: Input<'de> + ?Sized>(input: &mut I) -> Result<()> {
    let key = input.length()?;
    if key & input.mode().flag() == 0 {
        input.skip(key)?;
    }
    Ok(())
}

/// Steps over the pairs of an object, keeping its keys when asked to.
fn walk_object<'de, I: Input<'de> + ?Sized>(
    input: &mut I,
    depth: usize,
    mut keys: Option<&mut Vec<Text<'de>>>,
) -> Result<()> {
    let outer = input.enter_sized()?;
    for _ in 0..input.count()? {
        match &mut keys {
            Some(keys) => keys.push(input.key()?),
            None => skip_key(input)?,
        }
        walk_element(input, depth)?;
    }
    input.leave(outer)
}

fn walk_typed_list<'de, I: Input<'de> + ?Sized>(
    input: &mut I,
    ty: &Type,
    depth: usize,
) -> Result<()> {
    // Values that hold no elements hold no keys: step over them at once.
    if !holds_elements(ty) {
        return skip_sized(input);
    }
    let outer = input.enter_sized()?;
    for _ in 0..input.count()? {
        walk_value(input, ty, depth)?;
    }
    input.leave(outer)
}

fn holds_elements(ty: &Type) -> bool {
    match ty {
        Type::Object | Type::List | Type::Any => true,
        Type::Optional(inner) | Type::TypedList(inner) => holds_elements(inner),
        _ => false,
    }
}

fn walk_value<'de, I: Input<'de> + ?Sized>(input: &mut I, ty: &Type, depth: usize) -> Result<()> {
    match ty {
        Type::Optional(inner) => match input.u8()? {
            0 => Ok(()),
            1 => walk_value(input, inner, enter(depth, input.limits())?),
            other => Err(Error::InvalidBoolean(other)),
        },
        Type::Object => walk_object(input, enter(depth, input.limits())?, None),
        Type::List => {
            let depth = enter(depth, input.limits())?;
            let outer = input.enter_sized()?;
            for _ in 0..input.count()? {
                walk_element(input, depth)?;
            }
            input.leave(outer)
        }
        Type::TypedList(inner) => walk_typed_list(input, inner, enter(depth, input.limits())?),
        Type::Any => walk_element(input, depth),
        // The remaining types of a list that holds elements have none.
        Type::String | Type::Bytes => skip_sized(input),
        Type::Name => input.skip(2),
        other => input.skip(other.fixed_size().ok_or(Error::TypeMismatch)?),
    }
}
