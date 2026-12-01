//! Structures: objects of a kind, which share their keys.
//!
//! The first structure of a kind is written with its keys. The encoder
//! remembers where, and writes the next structure of the kind as an instance
//! that refers to it.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use super::super::keys::KeyMark;
use super::super::types::tag;
use super::super::{Error, Result};
use super::{Encoder, RegionKind};

const NONE: u32 = u32::MAX;

/// The keys of a structure the document defines or its shared set lists.
struct Template {
    /// What an instance refers to the template by.
    reference: u64,
    /// Where the template's keys begin in the encoder's key store.
    keys: u32,
    count: u32,
    /// The next template of the same kind.
    next: u32,
}

/// A kind of structure: the name its type gives it and how many fields it
/// has. The name is told apart by its address, which is one per type.
type Kind = (usize, u32);

#[derive(Default)]
struct KindHasher(u64);

impl Hasher for KindHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = (self.0 ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn write_usize(&mut self, value: usize) {
        self.0 = (self.0 ^ value as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    fn write_u32(&mut self, value: u32) {
        self.0 = (self.0 ^ u64::from(value)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 ^= self.0 >> 32;
    }
}

/// The templates of a document: the keys of the structures it has defined
/// and of those its shared set lists.
#[derive(Default)]
pub(super) struct Templates {
    templates: Vec<Template>,
    /// The keys of every template, one template after another.
    keys: Vec<&'static str>,
    /// The first and the last template of each kind.
    kinds: HashMap<Kind, (u32, u32), BuildHasherDefault<KindHasher>>,
    /// Key lists that structures being written borrow and give back.
    key_lists: Vec<Vec<&'static str>>,
}

impl Templates {
    pub(super) fn clear(&mut self) {
        self.templates.clear();
        self.keys.clear();
        self.kinds.clear();
    }

    /// Adds a template whose keys are the last of the key store, from
    /// `keys` on.
    fn add(&mut self, kind: Kind, reference: u64, keys: u32) -> u32 {
        let index = self.templates.len() as u32;
        self.templates.push(Template {
            reference,
            keys,
            count: self.keys.len() as u32 - keys,
            next: NONE,
        });
        match self.kinds.get_mut(&kind) {
            Some((_, last)) => {
                self.templates[*last as usize].next = index;
                *last = index;
            }
            None => {
                self.kinds.insert(kind, (index, index));
            }
        }
        index
    }
}

/// A structure being written.
pub(crate) struct Structure {
    /// Where the structure's tag lies.
    head: usize,
    kind: Kind,
    state: StructureState,
    /// The keys the structure wrote itself: all of them when it defines its
    /// keys, those of its tail when it left its template.
    keys: Vec<&'static str>,
}

#[derive(Clone, Copy)]
enum StructureState {
    /// The first structure of its kind: an object with its keys.
    Defining,
    /// An instance: its fields so far are the template's first keys.
    Matching { template: u32, matched: u32 },
    /// A partial instance that has left its template after `matched` keys.
    Tail {
        template: u32,
        matched: u32,
        mark: KeyMark,
    },
}

/// Whether two keys are one. Keys of one type are the same string in memory.
#[inline]
fn same_key(left: &'static str, right: &'static str) -> bool {
    std::ptr::eq(left, right) || left == right
}

impl Encoder<'_> {
    /// The first template of a kind the document knows: one it defined, or
    /// those its shared set lists, which become known here.
    fn first_template(&mut self, name: &'static str, kind: Kind) -> u32 {
        if let Some((first, _)) = self.buffers().structures.kinds.get(&kind) {
            return *first;
        }
        let Some(shared) = self.shared else {
            return NONE;
        };
        let flag = self.mode.flag();
        let mut first = NONE;
        for id in shared.templates_of(name, kind.1 as usize) {
            let keys = &shared.templates()[usize::from(*id)].keys;
            let buffers = self.buffers();
            let start = buffers.structures.keys.len() as u32;
            buffers.structures.keys.extend_from_slice(keys);
            let index = buffers.structures.add(kind, flag | u64::from(*id), start);
            if first == NONE {
                first = index;
            }
        }
        first
    }

    /// Begins a structure: an object of a kind, told by the name its type
    /// gives it and by how many fields it has. The first of a kind is written
    /// with its keys; later ones refer to it.
    pub(crate) fn begin_structure(
        &mut self,
        name: &'static str,
        fields: usize,
    ) -> Result<Structure> {
        self.element()?;
        let kind = (
            name.as_ptr() as usize,
            u32::try_from(fields).map_err(|_| Error::LengthTooLarge)?,
        );
        let template = self.first_template(name, kind);
        let head = self.out.len();
        let keys = self
            .buffers()
            .structures
            .key_lists
            .pop()
            .unwrap_or_default();
        let state = if template == NONE {
            let mark = self.buffers().keys.mark()?;
            self.open(&[tag::STRUCTURE], true, RegionKind::Object(mark))?;
            StructureState::Defining
        } else {
            // The tag, then room for the reference, which the end fills in.
            let mut prefix = [0_u8; 9];
            prefix[0] = tag::INSTANCE;
            self.open(&prefix[..=self.mode.width()], false, RegionKind::Plain)?;
            StructureState::Matching {
                template,
                matched: 0,
            }
        };
        Ok(Structure {
            head,
            kind,
            state,
            keys,
        })
    }

    /// The key of the structure's next field, whose element follows.
    #[inline]
    pub(crate) fn structure_key(
        &mut self,
        structure: &mut Structure,
        key: &'static str,
    ) -> Result<()> {
        match structure.state {
            StructureState::Defining => {
                structure.keys.push(key);
                self.key(key)
            }
            StructureState::Matching { template, matched } => {
                let buffers = self.buffers();
                let current = &buffers.structures.templates[template as usize];
                let keys = &buffers.structures.keys;
                if matched < current.count && same_key(keys[(current.keys + matched) as usize], key)
                {
                    structure.state = StructureState::Matching {
                        template,
                        matched: matched + 1,
                    };
                    return Ok(());
                }
                self.leave_template(structure, template, matched, key)
            }
            StructureState::Tail { mark, .. } => {
                structure.keys.push(key);
                self.distinct_key(mark, key)?;
                self.write_key(None, key)
            }
        }
    }

    /// A field that is not the template's next key: the structure goes on as
    /// an instance of another template of its kind that has its keys so far
    /// and this one, or writes the rest of its keys itself.
    #[cold]
    fn leave_template(
        &mut self,
        structure: &mut Structure,
        template: u32,
        matched: u32,
        key: &'static str,
    ) -> Result<()> {
        let buffers = self.buffers();
        let keys = &buffers.structures.keys;
        let current = &buffers.structures.templates[template as usize];
        let so_far = current.keys as usize..(current.keys + matched) as usize;
        let mut other = buffers
            .structures
            .kinds
            .get(&structure.kind)
            .map_or(NONE, |kind| kind.0);
        while other != NONE {
            let candidate = &buffers.structures.templates[other as usize];
            if other != template
                && matched < candidate.count
                && same_key(keys[(candidate.keys + matched) as usize], key)
                && keys[so_far.clone()]
                    .iter()
                    .zip(&keys[candidate.keys as usize..])
                    .all(|(left, right)| same_key(left, right))
            {
                structure.state = StructureState::Matching {
                    template: other,
                    matched: matched + 1,
                };
                return Ok(());
            }
            other = candidate.next;
        }
        self.raw(&[tag::TAIL])?;
        let mark = self.buffers().keys.mark()?;
        for index in so_far {
            let prefix = self.buffers().structures.keys[index];
            self.distinct_key(mark, prefix)?;
        }
        structure.state = StructureState::Tail {
            template,
            matched,
            mark,
        };
        structure.keys.push(key);
        self.distinct_key(mark, key)?;
        self.write_key(None, key)
    }

    pub(crate) fn end_structure(&mut self, mut structure: Structure) -> Result<()> {
        debug_assert!(self.held.is_none());
        let mode = self.mode;
        let offset = (structure.head - self.start) as u64;
        let referable = offset < mode.flag();
        match structure.state {
            StructureState::Defining => {
                self.close(None)?;
                if referable {
                    let buffers = self.buffers();
                    let start = buffers.structures.keys.len() as u32;
                    buffers.structures.keys.extend_from_slice(&structure.keys);
                    buffers.structures.add(structure.kind, offset, start);
                }
            }
            StructureState::Matching { template, matched } => {
                let template = &self.buffers().structures.templates[template as usize];
                let (reference, complete) = (template.reference, matched == template.count);
                self.close(None)?;
                self.end_instance(structure.head, reference, complete)?;
            }
            StructureState::Tail {
                template,
                matched,
                mark,
            } => {
                let buffers = self.buffers();
                buffers.keys.release(mark);
                let template = &buffers.structures.templates[template as usize];
                let (reference, prefix) = (template.reference, template.keys as usize);
                self.close(None)?;
                self.end_instance(structure.head, reference, false)?;
                if referable {
                    let buffers = self.buffers();
                    let start = buffers.structures.keys.len() as u32;
                    buffers
                        .structures
                        .keys
                        .extend_from_within(prefix..prefix + matched as usize);
                    buffers.structures.keys.extend_from_slice(&structure.keys);
                    buffers.structures.add(structure.kind, offset, start);
                }
            }
        }
        structure.keys.clear();
        self.buffers().structures.key_lists.push(structure.keys);
        Ok(())
    }

    /// Fills in an instance's reference, and its tag when it does not have
    /// one element for each of the template's keys.
    fn end_instance(&mut self, head: usize, reference: u64, complete: bool) -> Result<()> {
        let width = self.mode.width();
        let mut bytes = [0_u8; 9];
        bytes[0] = if complete {
            tag::INSTANCE
        } else {
            tag::PARTIAL_INSTANCE
        };
        bytes[1..=width].copy_from_slice(&self.mode.bytes(reference)?[..width]);
        self.out.patch(head, &bytes[..=width])
    }

    /// The tag and the key of a variant; its content follows as one element.
    pub(crate) fn variant(&mut self, key: &str) -> Result<()> {
        self.element()?;
        self.wrapped += 1;
        self.write_key(Some(tag::VARIANT), key)
    }
}
