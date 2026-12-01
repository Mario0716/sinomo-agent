//! The encoder every writer goes through.
//!
//! A document is written in one pass. A container's size, and its count when
//! it has one, precede its content and are known only after it: the encoder
//! leaves room for them and fills them in when the container ends. Every
//! length has the width of the document's length mode, so nothing written
//! ever moves.
//!
//! A list is held back while its elements are like scalars: they are a typed
//! list, whose head differs from a list's. The encoder writes such a list
//! whole when it ends, and writes it as a list from the first element that
//! does not fit.
//!
//! The first structure of a kind is written with its keys. The encoder
//! remembers where, and writes the next structure of the kind as an instance
//! that refers to it.

use std::ops::Range;
use std::sync::Arc;

use super::definitions::SharedDefinitions;
use super::keys::{KeyLog, KeyMark, KeyRef};
use super::layout::Layout;
use super::types::{Type, tag};
use super::{Error, FLAG_ALIGNED, FLAG_SHARED, FORMAT_VERSION, LengthMode, MAGIC, Result};

#[cfg(feature = "serde")]
mod structure;
#[cfg(feature = "serde")]
pub(crate) use structure::Structure;

/// The sink of an encoder: bytes are appended, and bytes already written are
/// replaced in place.
///
/// A contiguous `Vec<u8>` does both by indexing. A transport can implement the
/// trait over fixed-size chunks and patch the same logical offsets without
/// joining the payload into one allocation.
pub trait SobjOutput {
    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn append(&mut self, bytes: &[u8], context: &'static str) -> Result<()>;

    fn patch(&mut self, offset: usize, bytes: &[u8]) -> Result<()>;

    fn truncate(&mut self, len: usize);

    /// The sink itself when it is one buffer. The encoder then writes into
    /// the buffer without a call through the sink's table.
    fn as_vec(&mut self) -> Option<&mut Vec<u8>> {
        None
    }
}

impl SobjOutput for Vec<u8> {
    fn len(&self) -> usize {
        Vec::len(self)
    }

    fn append(&mut self, bytes: &[u8], context: &'static str) -> Result<()> {
        self.try_reserve(bytes.len())
            .map_err(|_| Error::ResourceExhausted {
                context,
                requested_bytes: bytes.len(),
            })?;
        self.extend_from_slice(bytes);
        Ok(())
    }

    fn patch(&mut self, offset: usize, bytes: &[u8]) -> Result<()> {
        let end = offset.checked_add(bytes.len()).ok_or(Error::SizeOverflow)?;
        self.get_mut(offset..end)
            .ok_or(Error::UnexpectedEof)?
            .copy_from_slice(bytes);
        Ok(())
    }

    fn truncate(&mut self, len: usize) {
        Vec::truncate(self, len);
    }

    fn as_vec(&mut self) -> Option<&mut Vec<u8>> {
        Some(self)
    }
}

/// Where an encoder writes: one buffer, which it reaches without a call
/// through the sink's table, or any other sink.
enum Target<'o> {
    Buffer(&'o mut Vec<u8>),
    Sink(&'o mut dyn SobjOutput),
}

impl Target<'_> {
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Buffer(buffer) => buffer.len(),
            Self::Sink(sink) => sink.len(),
        }
    }

    #[inline]
    fn append(&mut self, bytes: &[u8]) -> Result<()> {
        match self {
            Self::Buffer(buffer) => {
                if buffer.capacity() - buffer.len() < bytes.len() {
                    reserve(buffer, bytes.len())?;
                }
                buffer.extend_from_slice(bytes);
                Ok(())
            }
            Self::Sink(sink) => sink.append(bytes, "object document"),
        }
    }

    #[inline]
    fn patch(&mut self, offset: usize, bytes: &[u8]) -> Result<()> {
        match self {
            Self::Buffer(buffer) => {
                buffer[offset..offset + bytes.len()].copy_from_slice(bytes);
                Ok(())
            }
            Self::Sink(sink) => sink.patch(offset, bytes),
        }
    }

    fn truncate(&mut self, len: usize) {
        match self {
            Self::Buffer(buffer) => buffer.truncate(len),
            Self::Sink(sink) => sink.truncate(len),
        }
    }
}

#[cold]
fn reserve(buffer: &mut Vec<u8>, bytes: usize) -> Result<()> {
    buffer
        .try_reserve(bytes)
        .map_err(|_| Error::ResourceExhausted {
            context: "object document",
            requested_bytes: bytes,
        })
}

/// How a document is written.
#[derive(Clone, Copy)]
pub(crate) struct EncodeOptions {
    pub(crate) content_version: u16,
    pub(crate) mode: LengthMode,
    /// Whether values are placed at aligned offsets.
    pub(crate) aligned: bool,
    pub(crate) shared: Option<&'static SharedDefinitions>,
}

/// Where the document's length lies, from the document's start.
const DOCUMENT_LENGTH_OFFSET: usize = 10;

/// What the elements of a held-back list have in common.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Like {
    /// No element yet.
    Unknown,
    /// Every element is this scalar, a value of `width` bytes.
    Scalar { tag: u8, width: u8 },
    /// Every element is `false` or `true`.
    Boolean,
}

/// The innermost open list, while its elements are like scalars. Their values
/// are in the encoder's scratch buffer, without tags.
struct HeldList {
    like: Like,
    count: u64,
}

#[derive(Clone, Copy)]
enum RegionKind {
    /// The caller counts the region's items, or it has no count.
    Plain,
    /// A list of elements, which the encoder counts as they begin.
    List,
    /// An object, whose keys the encoder counts and keeps apart.
    Object(KeyMark),
}

/// A region whose size, and count when it has one, are filled in at its end.
struct Region {
    /// Where the region's size lies; its count follows the size.
    slot: usize,
    counted: bool,
    kind: RegionKind,
    items: u64,
}

/// What an encoder allocates. A thread keeps the buffers of its last encoder
/// for its next one, so that a small document costs no allocation of them.
#[derive(Default)]
struct Buffers {
    regions: Vec<Region>,
    /// The values of the held-back list.
    scratch: Vec<u8>,
    keys: KeyLog,
    /// What the structures of the document share.
    #[cfg(feature = "serde")]
    structures: structure::Templates,
    /// The layouts the document has defined, by their address.
    layouts: Vec<(usize, u64)>,
}

/// Buffers that grew beyond this are released instead of kept.
const KEPT_BYTES: usize = 1 << 20;

thread_local! {
    static BUFFERS: std::cell::Cell<Option<Box<Buffers>>> = const { std::cell::Cell::new(None) };
}

impl Buffers {
    fn take() -> Box<Self> {
        BUFFERS.take().unwrap_or_default()
    }

    fn keep(mut self: Box<Self>) {
        let bytes =
            self.scratch.capacity() + self.regions.capacity() * std::mem::size_of::<Region>();
        if bytes > KEPT_BYTES {
            return;
        }
        self.regions.clear();
        self.scratch.clear();
        self.keys.clear();
        #[cfg(feature = "serde")]
        self.structures.clear();
        self.layouts.clear();
        BUFFERS.set(Some(self));
    }
}

/// A few bytes gathered on the stack, so that a tag, a length and a short
/// value reach the sink in one piece.
struct Head {
    bytes: [u8; Head::CAPACITY],
    len: usize,
}

impl Head {
    const CAPACITY: usize = 56;

    #[inline]
    fn new() -> Self {
        Self {
            bytes: [0; Self::CAPACITY],
            len: 0,
        }
    }

    #[inline]
    fn fits(&self, more: usize) -> bool {
        more <= Self::CAPACITY - self.len
    }

    #[inline]
    fn byte(&mut self, byte: u8) {
        self.bytes[self.len] = byte;
        self.len += 1;
    }

    #[inline]
    fn bytes(&mut self, bytes: &[u8]) {
        self.bytes[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
    }

    #[inline]
    fn length(&mut self, mode: LengthMode, value: u64) -> Result<()> {
        let bytes = mode.bytes(value)?;
        self.bytes(&bytes[..mode.width()]);
        Ok(())
    }

    #[inline]
    fn written(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

pub(crate) struct Encoder<'o> {
    out: Target<'o>,
    start: usize,
    mode: LengthMode,
    aligned: bool,
    shared: Option<&'static SharedDefinitions>,
    /// Elements that follow a `some` or a `variant` and belong to the element
    /// it began.
    wrapped: u32,
    held: Option<HeldList>,
    buffers: Option<Box<Buffers>>,
}

impl Drop for Encoder<'_> {
    fn drop(&mut self) {
        if let Some(buffers) = self.buffers.take() {
            buffers.keep();
        }
    }
}

impl<'o> Encoder<'o> {
    /// Begins a document: its magic, its metadata and its reference to the
    /// shared set it is written with.
    pub(crate) fn begin(out: &'o mut dyn SobjOutput, options: EncodeOptions) -> Result<Self> {
        let start = out.len();
        let out = if out.as_vec().is_some() {
            Target::Buffer(out.as_vec().expect("the sink is one buffer"))
        } else {
            Target::Sink(out)
        };
        let mut encoder = Self {
            out,
            start,
            mode: options.mode,
            aligned: options.aligned,
            shared: options.shared,
            wrapped: 0,
            held: None,
            buffers: Some(Buffers::take()),
        };
        let mut head = Head::new();
        head.bytes(MAGIC);
        head.bytes(&FORMAT_VERSION.to_le_bytes());
        head.byte(options.mode.code());
        head.byte(
            if options.aligned { FLAG_ALIGNED } else { 0 }
                | if options.shared.is_some() {
                    FLAG_SHARED
                } else {
                    0
                },
        );
        head.bytes(&options.content_version.to_le_bytes());
        debug_assert_eq!(head.len, DOCUMENT_LENGTH_OFFSET);
        head.length(options.mode, 0)?;
        if let Some(shared) = options.shared {
            head.bytes(&shared.reference());
        }
        encoder.raw(head.written())?;
        Ok(encoder)
    }

    /// Ends the document. Returns where it lies in the sink.
    pub(crate) fn finish(mut self) -> Result<Range<usize>> {
        debug_assert!(self.held.is_none());
        debug_assert!(self.buffers().regions.is_empty());
        let end = self.out.len();
        let length = self.mode.bytes((end - self.start) as u64)?;
        self.out.patch(
            self.start + DOCUMENT_LENGTH_OFFSET,
            &length[..self.mode.width()],
        )?;
        Ok(self.start..end)
    }

    /// Discards everything written since [`Encoder::begin`].
    pub(crate) fn abandon(mut self) {
        self.out.truncate(self.start);
    }

    pub(crate) const fn mode(&self) -> LengthMode {
        self.mode
    }

    #[inline]
    fn buffers(&mut self) -> &mut Buffers {
        self.buffers
            .as_deref_mut()
            .expect("the encoder holds its buffers")
    }

    /// Where the next byte lies, from the document's start.
    #[inline]
    fn offset(&self) -> usize {
        self.out.len() - self.start
    }

    #[inline]
    pub(crate) fn raw(&mut self, bytes: &[u8]) -> Result<()> {
        self.out.append(bytes)
    }

    /// Writes a length.
    #[inline]
    pub(crate) fn length(&mut self, value: u64) -> Result<()> {
        let bytes = self.mode.bytes(value)?;
        self.raw(&bytes[..self.mode.width()])
    }

    /// In an aligned document, writes the padding after which a value that
    /// follows `head` more bytes lies at a multiple of `alignment`.
    #[inline]
    fn pad(&mut self, head: usize, alignment: u64) -> Result<()> {
        if !self.aligned || alignment <= 1 {
            return Ok(());
        }
        self.write_padding(head, alignment)
    }

    fn write_padding(&mut self, head: usize, alignment: u64) -> Result<()> {
        let alignment = usize::try_from(alignment).map_err(|_| Error::LengthTooLarge)?;
        let mut padding = (self.offset() + head).wrapping_neg() & (alignment - 1);
        const ZEROS: [u8; 64] = [0; 64];
        while padding != 0 {
            let chunk = padding.min(ZEROS.len());
            self.raw(&ZEROS[..chunk])?;
            padding -= chunk;
        }
        Ok(())
    }

    /// Writes `prefix` and opens a region after it: room for its size, and
    /// for its count when it has one.
    fn open(&mut self, prefix: &[u8], counted: bool, kind: RegionKind) -> Result<()> {
        let width = self.mode.width();
        let slot = self.out.len() + prefix.len();
        let mut head = Head::new();
        head.bytes(prefix);
        head.len += if counted { 2 * width } else { width };
        self.out.append(head.written())?;
        self.buffers().regions.push(Region {
            slot,
            counted,
            kind,
            items: 0,
        });
        Ok(())
    }

    /// Closes the innermost region. `count` overrides the items the encoder
    /// counted, for a region whose items it did not see begin.
    fn close(&mut self, count: Option<u64>) -> Result<()> {
        let end = self.out.len();
        let mode = self.mode;
        let width = mode.width();
        let buffers = self.buffers();
        let region = buffers.regions.pop().expect("a region is open");
        if let RegionKind::Object(mark) = region.kind {
            buffers.keys.release(mark);
        }
        let mut fields = [0_u8; 16];
        let size = (end - region.slot - width) as u64;
        fields[..width].copy_from_slice(&mode.bytes(size)?[..width]);
        let mut length = width;
        if region.counted {
            let count = count.unwrap_or(region.items);
            fields[width..2 * width].copy_from_slice(&mode.bytes(count)?[..width]);
            length += width;
        }
        self.out.patch(region.slot, &fields[..length])
    }

    /// Records that an element other than a like scalar begins.
    #[inline]
    fn element(&mut self) -> Result<()> {
        if self.held.is_some() {
            self.release_held()?;
        }
        if self.wrapped != 0 {
            self.wrapped -= 1;
            return Ok(());
        }
        if let Some(region) = self.buffers().regions.last_mut()
            && matches!(region.kind, RegionKind::List)
        {
            region.items += 1;
        }
        Ok(())
    }

    /// Writes the held-back list as a list: its elements no longer are like
    /// scalars.
    #[cold]
    fn release_held(&mut self) -> Result<()> {
        let held = self.held.take().expect("a list is held back");
        self.open(&[tag::LIST], true, RegionKind::List)?;
        let mut scratch = std::mem::take(&mut self.buffers().scratch);
        let written = match held.like {
            Like::Unknown => Ok(()),
            Like::Boolean => {
                for value in &mut scratch {
                    *value = if *value == 0 { tag::FALSE } else { tag::TRUE };
                }
                self.raw(&scratch)
            }
            Like::Scalar { tag, width } => {
                let alignment = tag::scalar_alignment(tag) as u64;
                let width = usize::from(width);
                let mut element = [0_u8; 17];
                element[0] = tag;
                scratch.chunks_exact(width).try_for_each(|value| {
                    self.pad(1, alignment)?;
                    element[1..=width].copy_from_slice(value);
                    self.raw(&element[..=width])
                })
            }
        };
        scratch.clear();
        let buffers = self.buffers();
        buffers.scratch = scratch;
        buffers.regions.last_mut().expect("the list is open").items = held.count;
        written
    }

    /// Adds a scalar to the held-back list when it is like the others.
    /// Returns whether it was added.
    #[inline]
    fn hold(&mut self, like: Like, value: &[u8]) -> bool {
        let Some(held) = &mut self.held else {
            return false;
        };
        if held.like == Like::Unknown {
            held.like = like;
        } else if held.like != like {
            return false;
        }
        held.count += 1;
        self.buffers
            .as_deref_mut()
            .expect("the encoder holds its buffers")
            .scratch
            .extend_from_slice(value);
        true
    }

    pub(crate) fn null(&mut self) -> Result<()> {
        self.element()?;
        self.raw(&[tag::NULL])
    }

    pub(crate) fn boolean(&mut self, value: bool) -> Result<()> {
        if self.hold(Like::Boolean, &[u8::from(value)]) {
            return Ok(());
        }
        self.element()?;
        self.raw(&[if value { tag::TRUE } else { tag::FALSE }])
    }

    /// A number, id or timestamp: its tag and its bytes.
    #[inline]
    pub(crate) fn scalar(&mut self, tag: u8, value: &[u8]) -> Result<()> {
        debug_assert_eq!(tag::scalar_size(tag), Some(value.len()));
        let like = Like::Scalar {
            tag,
            width: value.len() as u8,
        };
        if self.hold(like, value) {
            return Ok(());
        }
        self.element()?;
        self.pad(1, tag::scalar_alignment(tag) as u64)?;
        let mut bytes = [0_u8; 17];
        bytes[0] = tag;
        bytes[1..=value.len()].copy_from_slice(value);
        self.raw(&bytes[..=value.len()])
    }

    /// Writes a tag, a length and that many bytes: in one piece when they
    /// are few, so that a sink is called once.
    #[inline]
    fn lengthed(&mut self, tag: u8, bytes: &[u8]) -> Result<()> {
        let mut head = Head::new();
        head.byte(tag);
        head.length(self.mode, bytes.len() as u64)?;
        if head.fits(bytes.len()) {
            head.bytes(bytes);
            return self.raw(head.written());
        }
        self.raw(head.written())?;
        self.raw(bytes)
    }

    /// The id of a string the document's shared set lists.
    #[inline]
    fn shared_name(&self, text: &str) -> Option<u32> {
        self.shared?.name_id(text)
    }

    /// The id of a shared name as a value of the name type holds it.
    pub(crate) fn shared_name_id(&self, text: &str) -> Option<u16> {
        self.shared_name(text).map(|id| id as u16)
    }

    /// A string, written as a name when the shared set lists it.
    pub(crate) fn string(&mut self, value: &str) -> Result<()> {
        self.element()?;
        if let Some(id) = self.shared_name(value) {
            let id = (id as u16).to_le_bytes();
            return self.raw(&[tag::NAME, id[0], id[1]]);
        }
        self.lengthed(tag::STRING, value.as_bytes())
    }

    pub(crate) fn bytes(&mut self, value: &[u8]) -> Result<()> {
        self.element()?;
        self.lengthed(tag::BYTES, value)
    }

    /// The `some` tag; the element it wraps follows.
    pub(crate) fn some(&mut self) -> Result<()> {
        self.element()?;
        self.wrapped += 1;
        self.raw(&[tag::SOME])
    }

    /// An extension element: its tag and its bytes.
    pub(crate) fn extension(&mut self, tag: u8, value: &[u8]) -> Result<()> {
        if tag < tag::EXTENSION_FIRST {
            return Err(Error::InvalidTypeId(tag));
        }
        self.element()?;
        self.lengthed(tag, value)
    }

    /// Writes a key after `tag`: the id of a shared name, or its text.
    #[inline]
    fn write_key(&mut self, tag: Option<u8>, key: &str) -> Result<()> {
        let flag = self.mode.flag();
        let mut head = Head::new();
        if let Some(tag) = tag {
            head.byte(tag);
        }
        if let Some(id) = self.shared_name(key) {
            head.length(self.mode, flag | u64::from(id))?;
            return self.raw(head.written());
        }
        let length = key.len() as u64;
        if length >= flag {
            return Err(Error::LengthOverflow(length));
        }
        head.length(self.mode, length)?;
        if head.fits(key.len()) {
            head.bytes(key.as_bytes());
            return self.raw(head.written());
        }
        self.raw(head.written())?;
        self.raw(key.as_bytes())
    }

    /// Adds `key` to the keys of the object that began at `mark`, and
    /// refuses a key the object already has.
    #[inline]
    fn distinct_key(&mut self, mark: KeyMark, key: &str) -> Result<()> {
        let key_ref = match self.shared_name(key) {
            Some(id) => KeyRef::Name(id),
            None => KeyRef::Text(key),
        };
        if self.buffers().keys.insert(mark, key_ref)? {
            Ok(())
        } else {
            Err(Error::DuplicateKey(key.to_owned()))
        }
    }

    /// Begins an object.
    pub(crate) fn begin_object(&mut self) -> Result<()> {
        self.element()?;
        let mark = self.buffers().keys.mark()?;
        self.open(&[tag::OBJECT], true, RegionKind::Object(mark))
    }

    /// Begins the value of an object where a type gives it no tag.
    pub(crate) fn begin_object_value(&mut self) -> Result<()> {
        let mark = self.buffers().keys.mark()?;
        self.open(&[], true, RegionKind::Object(mark))
    }

    /// The key of the next pair of the innermost object.
    #[inline]
    pub(crate) fn key(&mut self, key: &str) -> Result<()> {
        let region = self
            .buffers()
            .regions
            .last_mut()
            .expect("an object is open");
        let RegionKind::Object(mark) = region.kind else {
            unreachable!("a key is written into an object");
        };
        region.items += 1;
        self.distinct_key(mark, key)?;
        self.write_key(None, key)
    }

    pub(crate) fn end_object(&mut self) -> Result<()> {
        debug_assert!(self.held.is_none());
        self.close(None)
    }

    /// Begins a list. It is held back until an element shows what it is.
    pub(crate) fn begin_list(&mut self) -> Result<()> {
        self.element()?;
        debug_assert!(self.buffers().scratch.is_empty());
        self.held = Some(HeldList {
            like: Like::Unknown,
            count: 0,
        });
        Ok(())
    }

    pub(crate) fn end_list(&mut self) -> Result<()> {
        let Some(held) = self.held.take() else {
            return self.close(None);
        };
        let mode = self.mode;
        let width = mode.width();
        let (code, alignment) = match held.like {
            // An empty list: its size covers its count.
            Like::Unknown => {
                let mut head = Head::new();
                head.byte(tag::LIST);
                head.length(mode, width as u64)?;
                head.length(mode, 0)?;
                return self.raw(head.written());
            }
            Like::Boolean => (tag::BOOLEAN, 1),
            Like::Scalar { tag, .. } => (tag, tag::scalar_alignment(tag) as u64),
        };
        self.pad(2 + 2 * width, alignment)?;
        let buffers = self
            .buffers
            .as_deref_mut()
            .expect("the encoder holds its buffers");
        let mut head = Head::new();
        head.bytes(&[tag::TYPED_LIST, code]);
        let written = head
            .length(mode, (width + buffers.scratch.len()) as u64)
            .and_then(|()| head.length(mode, held.count))
            .and_then(|()| {
                if head.fits(buffers.scratch.len()) {
                    head.bytes(&buffers.scratch);
                    self.out.append(head.written())
                } else {
                    self.out.append(head.written())?;
                    self.out.append(&buffers.scratch)
                }
            });
        buffers.scratch.clear();
        written
    }

    /// Begins the value of a list where a type gives it no tag. Without its
    /// tag such a list stays a list whatever its elements are.
    pub(crate) fn begin_list_value(&mut self) -> Result<()> {
        self.open(&[], true, RegionKind::List)
    }

    /// The reference of a layout, which is defined here when the document
    /// has not defined it yet. A definition stands before an element's tag,
    /// so this is called before the element that needs the layout begins.
    pub(crate) fn layout_reference(&mut self, layout: &Arc<Layout>) -> Result<u64> {
        let address = Arc::as_ptr(layout) as usize;
        if let Some((_, reference)) = self
            .buffers()
            .layouts
            .iter()
            .find(|(defined, _)| *defined == address)
        {
            return Ok(*reference);
        }
        layout.validate()?;
        // A layout refers only to layouts defined before it.
        for field in &layout.fields {
            self.define_layouts(&field.ty)?;
        }
        let reference = self.offset() as u64;
        if reference >= self.mode.flag() {
            return Err(Error::LengthOverflow(reference));
        }
        self.open(&[tag::LAYOUT], false, RegionKind::Plain)?;
        self.write_key(None, &layout.name)?;
        self.length(layout.size)?;
        self.length(layout.alignment)?;
        self.length(layout.fields.len() as u64)?;
        let mut encoded = Vec::new();
        for field in &layout.fields {
            self.write_key(None, &field.name)?;
            encoded.clear();
            self.encode_type(&field.ty, &mut encoded)?;
            self.raw(&encoded)?;
            self.length(field.offset)?;
        }
        self.close(None)?;
        self.buffers().layouts.push((address, reference));
        Ok(reference)
    }

    /// Defines every layout `ty` names that the document has not defined.
    pub(crate) fn define_layouts(&mut self, ty: &Type) -> Result<()> {
        match ty {
            Type::Record(layout) => self.layout_reference(layout).map(drop),
            Type::Optional(inner)
            | Type::TypedList(inner)
            | Type::Array(inner)
            | Type::InlineArray(inner, _) => self.define_layouts(inner),
            _ => Ok(()),
        }
    }

    /// Appends the encoding of a type whose layouts the document has defined.
    pub(crate) fn encode_type(&mut self, ty: &Type, out: &mut Vec<u8>) -> Result<()> {
        let mode = self.mode;
        let layouts = &self.buffers().layouts;
        ty.encode(out, mode, &mut |layout| {
            let address = Arc::as_ptr(layout) as usize;
            layouts
                .iter()
                .find(|(defined, _)| *defined == address)
                .map(|(_, reference)| *reference)
                .ok_or(Error::InvalidLayout(
                    "a type names a layout that is not defined",
                ))
        })
    }

    /// Begins an element the caller writes itself: a typed list, an array or
    /// a record. `head` is its tag and what follows the tag; the element's
    /// values, which need `alignment`, begin `more` bytes after the head.
    pub(crate) fn begin_typed(&mut self, head: &[u8], more: usize, alignment: u64) -> Result<()> {
        self.element()?;
        self.pad(head.len() + more, alignment)?;
        self.raw(head)
    }

    /// Begins a region whose items the caller counts, with a count when
    /// `counted`.
    pub(crate) fn begin_region(&mut self, counted: bool) -> Result<()> {
        self.open(&[], counted, RegionKind::Plain)
    }

    pub(crate) fn end_region(&mut self, count: Option<u64>) -> Result<()> {
        debug_assert!(self.held.is_none());
        self.close(count)
    }
}
