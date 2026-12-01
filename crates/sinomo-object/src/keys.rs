//! Telling a repeated key of an object, while writing and while reading.
//!
//! An object's keys are distinct. Most objects have a handful of keys, which a
//! scan compares faster than a hash table would; an object that outgrows the
//! scan gets an index.

use std::collections::HashSet;

use super::{Error, Result};

/// How many keys of one object are compared by scanning.
const SCANNED: usize = 16;

/// A key of an object being written: a listed name, or text written in place.
/// A string equal to a listed name is always written as the name, so the two
/// kinds never name the same key.
#[derive(Clone, Copy)]
pub(crate) enum KeyRef<'k> {
    Name(u32),
    Text(&'k str),
}

#[derive(Clone, Copy)]
struct Entry {
    /// Where the key's text begins in the arena, or the id of a name.
    start: u32,
    /// The length of the key's text, or `NAME`.
    len: u32,
}

const NAME: u32 = u32::MAX;

/// Where an object's keys begin in the log.
#[derive(Clone, Copy, Default)]
pub(crate) struct KeyMark {
    entries: u32,
    arena: u32,
}

/// An index over the keys of one object that outgrew the scan.
struct Index {
    /// The object's first entry.
    base: u32,
    /// Entry positions plus one, 0 for an empty slot; a power of two long.
    slots: Vec<u32>,
}

/// The keys of the objects being written, innermost last.
///
/// Objects nest, so their keys form a stack: an object's keys are released
/// when it ends. The text of the keys is copied into one arena, which costs no
/// allocation per key.
#[derive(Default)]
pub(crate) struct KeyLog {
    arena: Vec<u8>,
    entries: Vec<Entry>,
    indexes: Vec<Index>,
}

impl KeyLog {
    /// Forgets every key and keeps the allocations.
    pub(crate) fn clear(&mut self) {
        self.arena.clear();
        self.entries.clear();
        self.indexes.clear();
    }
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash = (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^ (hash >> 32)
}

fn hash_name(id: u32) -> u64 {
    let hash = (u64::from(id) + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    hash ^ (hash >> 32)
}

fn entry_text(arena: &[u8], entry: Entry) -> &[u8] {
    &arena[entry.start as usize..entry.start as usize + entry.len as usize]
}

fn entry_hash(arena: &[u8], entry: Entry) -> u64 {
    if entry.len == NAME {
        hash_name(entry.start)
    } else {
        hash_bytes(entry_text(arena, entry))
    }
}

fn entry_is(arena: &[u8], entry: Entry, key: KeyRef<'_>) -> bool {
    match key {
        KeyRef::Name(id) => entry.len == NAME && entry.start == id,
        KeyRef::Text(text) => {
            entry.len as usize == text.len()
                && entry.len != NAME
                && entry_text(arena, entry) == text.as_bytes()
        }
    }
}

impl Index {
    fn place(&mut self, hash: u64, position: u32) {
        let mask = self.slots.len() - 1;
        let mut slot = hash as usize & mask;
        while self.slots[slot] != 0 {
            slot = (slot + 1) & mask;
        }
        self.slots[slot] = position + 1;
    }

    fn rebuild(&mut self, arena: &[u8], entries: &[Entry], slots: usize) {
        self.slots.clear();
        self.slots.resize(slots, 0);
        for (position, entry) in entries.iter().enumerate().skip(self.base as usize) {
            self.place(entry_hash(arena, *entry), position as u32);
        }
    }
}

impl KeyLog {
    /// Begins the keys of an object.
    pub(crate) fn mark(&self) -> Result<KeyMark> {
        Ok(KeyMark {
            entries: u32::try_from(self.entries.len()).map_err(|_| Error::LengthTooLarge)?,
            arena: u32::try_from(self.arena.len()).map_err(|_| Error::LengthTooLarge)?,
        })
    }

    /// Forgets the keys of the object that began at `mark`.
    pub(crate) fn release(&mut self, mark: KeyMark) {
        self.entries.truncate(mark.entries as usize);
        self.arena.truncate(mark.arena as usize);
        if self
            .indexes
            .last()
            .is_some_and(|index| index.base == mark.entries)
        {
            self.indexes.pop();
        }
    }

    /// Adds a key of the object that began at `mark`, the innermost one.
    /// Returns whether the object did not hold it yet.
    pub(crate) fn insert(&mut self, mark: KeyMark, key: KeyRef<'_>) -> Result<bool> {
        let base = mark.entries as usize;
        let held = self.entries.len() - base;
        let indexed = held >= SCANNED;
        let mut hash = 0;
        if indexed {
            hash = match key {
                KeyRef::Name(id) => hash_name(id),
                KeyRef::Text(text) => hash_bytes(text.as_bytes()),
            };
            if self
                .indexes
                .last()
                .is_none_or(|index| index.base != mark.entries)
            {
                let mut index = Index {
                    base: mark.entries,
                    slots: Vec::new(),
                };
                index.rebuild(&self.arena, &self.entries, 4 * SCANNED);
                self.indexes.push(index);
            }
            let index = self.indexes.last_mut().expect("the object has an index");
            if (held + 1) * 2 > index.slots.len() {
                let slots = index.slots.len() * 2;
                index.rebuild(&self.arena, &self.entries, slots);
            }
            let mask = index.slots.len() - 1;
            let mut slot = hash as usize & mask;
            while index.slots[slot] != 0 {
                let entry = self.entries[index.slots[slot] as usize - 1];
                if entry_is(&self.arena, entry, key) {
                    return Ok(false);
                }
                slot = (slot + 1) & mask;
            }
        } else if self.entries[base..]
            .iter()
            .any(|entry| entry_is(&self.arena, *entry, key))
        {
            return Ok(false);
        }

        let position = u32::try_from(self.entries.len()).map_err(|_| Error::LengthTooLarge)?;
        let entry = match key {
            KeyRef::Name(id) => Entry {
                start: id,
                len: NAME,
            },
            KeyRef::Text(text) => {
                let start = u32::try_from(self.arena.len()).map_err(|_| Error::LengthTooLarge)?;
                let len = u32::try_from(text.len())
                    .ok()
                    .filter(|len| *len != NAME)
                    .ok_or(Error::LengthTooLarge)?;
                self.arena.extend_from_slice(text.as_bytes());
                Entry { start, len }
            }
        };
        self.entries.push(entry);
        if indexed {
            self.indexes
                .last_mut()
                .expect("the object has an index")
                .place(hash, position);
        }
        Ok(true)
    }
}

/// The keys of one object being read. The keys are borrowed from the document
/// or from its definitions, so the set copies nothing.
pub(crate) struct SeenKeys<'a> {
    scanned: [&'a str; SCANNED],
    len: usize,
    more: Option<HashSet<&'a str>>,
}

impl<'a> SeenKeys<'a> {
    pub(crate) fn new() -> Self {
        Self {
            scanned: [""; SCANNED],
            len: 0,
            more: None,
        }
    }

    /// Whether the object holds the key.
    #[cfg(feature = "serde")]
    pub(crate) fn contains(&self, key: &str) -> bool {
        match &self.more {
            Some(more) => more.contains(key),
            None => self.scanned[..self.len].contains(&key),
        }
    }

    /// Adds a key; returns whether the object did not hold it yet.
    #[inline]
    pub(crate) fn insert(&mut self, key: &'a str) -> bool {
        if let Some(more) = &mut self.more {
            return more.insert(key);
        }
        if self.scanned[..self.len].contains(&key) {
            return false;
        }
        if self.len < SCANNED {
            self.scanned[self.len] = key;
            self.len += 1;
            return true;
        }
        let mut more: HashSet<&'a str> = self.scanned.iter().copied().collect();
        more.insert(key);
        self.more = Some(more);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeated_key_is_told_in_a_small_and_in_a_large_object() {
        for keys in [3_usize, SCANNED, SCANNED + 1, 1000] {
            let mut log = KeyLog::default();
            let mark = log.mark().expect("mark");
            for key in 0..keys {
                let text = format!("key-{key}");
                assert!(log.insert(mark, KeyRef::Text(&text)).expect("insert"));
                assert!(log.insert(mark, KeyRef::Name(key as u32)).expect("insert"));
            }
            for key in 0..keys {
                let text = format!("key-{key}");
                assert!(!log.insert(mark, KeyRef::Text(&text)).expect("insert"));
                assert!(!log.insert(mark, KeyRef::Name(key as u32)).expect("insert"));
            }
        }
    }

    #[test]
    fn an_inner_object_has_its_own_keys_and_releases_them() {
        let mut log = KeyLog::default();
        let outer = log.mark().expect("mark");
        for key in 0..40_u32 {
            assert!(log.insert(outer, KeyRef::Name(key)).expect("insert"));
        }
        let inner = log.mark().expect("mark");
        for key in 0..40_u32 {
            assert!(log.insert(inner, KeyRef::Name(key)).expect("insert"));
        }
        assert!(!log.insert(inner, KeyRef::Name(7)).expect("insert"));
        log.release(inner);
        assert!(!log.insert(outer, KeyRef::Name(7)).expect("insert"));
        assert!(log.insert(outer, KeyRef::Name(40)).expect("insert"));
        let next = log.mark().expect("mark");
        assert!(log.insert(next, KeyRef::Text("a")).expect("insert"));
        assert!(!log.insert(next, KeyRef::Text("a")).expect("insert"));
    }

    #[test]
    fn keys_being_read_are_distinct() {
        let names: Vec<String> = (0..100).map(|key| format!("k{key}")).collect();
        let mut seen = SeenKeys::new();
        for name in &names {
            assert!(seen.insert(name));
        }
        for name in &names {
            assert!(!seen.insert(name));
        }
    }
}
