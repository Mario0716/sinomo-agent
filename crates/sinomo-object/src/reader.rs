//! A cursor over the bytes of a document.

use super::{Error, LengthMode, Result};

#[derive(Debug, Clone, Copy)]
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
    mode: LengthMode,
    /// Where `bytes` begin, from the document's start.
    base: usize,
}

impl<'a> Reader<'a> {
    /// A reader over bytes that begin `base` bytes into their document.
    pub(crate) const fn at(bytes: &'a [u8], mode: LengthMode, base: usize) -> Self {
        Self {
            bytes,
            pos: 0,
            mode,
            base,
        }
    }

    /// Where the next byte lies, from the document's start.
    pub(crate) const fn offset(&self) -> u64 {
        (self.base + self.pos) as u64
    }

    pub(crate) const fn mode(&self) -> LengthMode {
        self.mode
    }

    pub(crate) const fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }

    pub(crate) const fn is_empty(&self) -> bool {
        self.pos == self.bytes.len()
    }

    /// The bytes not yet read.
    pub(crate) fn rest(&self) -> &'a [u8] {
        &self.bytes[self.pos..]
    }

    #[inline]
    pub(crate) fn u8(&mut self) -> Result<u8> {
        let byte = *self.bytes.get(self.pos).ok_or(Error::UnexpectedEof)?;
        self.pos += 1;
        Ok(byte)
    }

    /// The next tag: the first byte that is not padding. Returns `None` at
    /// the end of the bytes.
    #[inline]
    pub(crate) fn peek_tag(&mut self) -> Option<u8> {
        while let Some(byte) = self.bytes.get(self.pos) {
            if *byte != 0 {
                return Some(*byte);
            }
            self.pos += 1;
        }
        None
    }

    /// Reads the next tag, past any padding before it.
    #[inline]
    pub(crate) fn tag(&mut self) -> Result<u8> {
        let tag = self.peek_tag().ok_or(Error::UnexpectedEof)?;
        self.pos += 1;
        Ok(tag)
    }

    #[inline]
    pub(crate) fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(len).ok_or(Error::SizeOverflow)?;
        let slice = self.bytes.get(self.pos..end).ok_or(Error::UnexpectedEof)?;
        self.pos = end;
        Ok(slice)
    }

    #[inline]
    pub(crate) fn take_long(&mut self, len: u64) -> Result<&'a [u8]> {
        self.take(usize::try_from(len).map_err(|_| Error::UnexpectedEof)?)
    }

    #[inline]
    pub(crate) fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let slice = self.take(N)?;
        Ok(slice.try_into().expect("take returns the requested length"))
    }

    #[inline]
    pub(crate) fn length(&mut self) -> Result<u64> {
        let mode = self.mode;
        Ok(mode.read(self.take(mode.width())?))
    }

    /// A reader over the next `len` bytes, which this reader steps past.
    #[inline]
    pub(crate) fn sub(&mut self, len: u64) -> Result<Reader<'a>> {
        let base = self.base + self.pos;
        Ok(Reader::at(self.take_long(len)?, self.mode, base))
    }

    /// A reader over the container whose size comes next.
    #[inline]
    pub(crate) fn sized(&mut self) -> Result<Reader<'a>> {
        let size = self.length()?;
        self.sub(size)
    }

    pub(crate) fn str(&mut self, len: u64) -> Result<&'a str> {
        std::str::from_utf8(self.take_long(len)?).map_err(|_| Error::InvalidUtf8)
    }
}
