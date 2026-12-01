//! Shared definitions: names and templates agreed outside documents.
//!
//! A document written with a shared set writes a listed name as its id and a
//! structure of a listed template as an instance of it, without keys.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use super::{DecodeOptions, Error, Result};

/// The most names, and the most templates, a set lists: an id fits the low
/// bits of the narrowest length.
const MAX_SHARED: usize = 1 << 15;

/// The bytes of a document's reference to a shared set.
pub(crate) const SHARED_REFERENCE_BYTES: usize = 10;

/// The name of a kind of structure and its keys in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedTemplate {
    pub name: &'static str,
    pub keys: Vec<&'static str>,
}

impl SharedTemplate {
    pub fn new(name: &'static str, keys: &[&'static str]) -> Self {
        Self {
            name,
            keys: keys.to_vec(),
        }
    }
}

/// FNV-1a, 64 bits: the hash of the name index. The names are fixed when a
/// set is built and every string a writer emits is looked up, so a miss must
/// cost little.
#[derive(Clone, Copy)]
pub(crate) struct NameHasher(u64);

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

/// FNV-1a, 32 bits: the fingerprint of a shared set.
fn fingerprint_update(mut hash: u32, bytes: &[u8]) -> u32 {
    for byte in bytes {
        hash = (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193);
    }
    hash
}

/// Names and templates agreed outside documents and known by an id.
///
/// The order of the names is the encoding: a name's position is its id in
/// every document written with the set, and so is a template's. A set only
/// grows at its end.
pub struct SharedDefinitions {
    id: u16,
    names: Vec<&'static str>,
    index: HashMap<&'static str, u32, BuildHasherDefault<NameHasher>>,
    /// Length of the longest name; longer text is not looked up.
    longest: usize,
    /// The first bytes names begin with; other text is not looked up.
    first_bytes: [bool; 256],
    templates: Vec<SharedTemplate>,
    /// The templates of each kind of structure with each number of keys, in
    /// the order of their ids.
    #[cfg_attr(not(feature = "serde"), allow(dead_code))]
    kinds: HashMap<(&'static str, usize), Vec<u16>, BuildHasherDefault<NameHasher>>,
    fingerprint: u32,
}

impl SharedDefinitions {
    /// A set of names.
    pub fn new(id: u16, names: &[&'static str]) -> Result<Self> {
        Self::with_templates(id, names, Vec::new())
    }

    pub fn with_templates(
        id: u16,
        names: &[&'static str],
        templates: Vec<SharedTemplate>,
    ) -> Result<Self> {
        if names.len() > MAX_SHARED || templates.len() > MAX_SHARED {
            return Err(Error::LengthTooLarge);
        }
        let mut index = HashMap::with_capacity_and_hasher(names.len(), Default::default());
        let mut first_bytes = [false; 256];
        for (position, name) in names.iter().enumerate() {
            if index.insert(*name, position as u32).is_some() {
                return Err(Error::DuplicateName((*name).to_owned()));
            }
            if let Some(first) = name.as_bytes().first() {
                first_bytes[usize::from(*first)] = true;
            }
        }
        let mut kinds: HashMap<_, Vec<u16>, _> = HashMap::default();
        for (position, template) in templates.iter().enumerate() {
            for (index, key) in template.keys.iter().enumerate() {
                if template.keys[..index].contains(key) {
                    return Err(Error::DuplicateKey((*key).to_owned()));
                }
            }
            let same_kind = kinds
                .entry((template.name, template.keys.len()))
                .or_default();
            if same_kind
                .iter()
                .any(|earlier| templates[usize::from(*earlier)].keys == template.keys)
            {
                return Err(Error::DuplicateName(template.name.to_owned()));
            }
            same_kind.push(position as u16);
        }
        let mut set = Self {
            id,
            names: names.to_vec(),
            index,
            longest: names.iter().map(|name| name.len()).max().unwrap_or(0),
            first_bytes,
            templates,
            kinds,
            fingerprint: 0,
        };
        set.fingerprint = set.fingerprint_of(set.names.len(), set.templates.len())?;
        Ok(set)
    }

    pub const fn id(&self) -> u16 {
        self.id
    }

    pub fn names(&self) -> &[&'static str] {
        &self.names
    }

    pub fn templates(&self) -> &[SharedTemplate] {
        &self.templates
    }

    /// The id of `text`, when the set lists it.
    #[inline]
    pub fn name_id(&self, text: &str) -> Option<u32> {
        let first = *text.as_bytes().first()?;
        if !self.first_bytes[usize::from(first)] || text.len() > self.longest {
            return None;
        }
        self.index.get(text).copied()
    }

    /// The ids of the templates of a kind of structure with `keys` keys.
    #[cfg(feature = "serde")]
    pub(crate) fn templates_of(&self, name: &'static str, keys: usize) -> &[u16] {
        if self.templates.is_empty() {
            return &[];
        }
        self.kinds
            .get(&(name, keys))
            .map_or(&[], |templates| templates.as_slice())
    }

    /// The fingerprint of the set's first `names` names and `templates`
    /// templates.
    pub(crate) fn fingerprint_of(&self, names: usize, templates: usize) -> Result<u32> {
        let (Some(names), Some(templates)) =
            (self.names.get(..names), self.templates.get(..templates))
        else {
            return Err(Error::DefinitionsMismatch);
        };
        let mut hash = 0x811c_9dc5_u32;
        for name in names {
            hash = fingerprint_update(hash, name.as_bytes());
            hash = fingerprint_update(hash, &[0xFF]);
        }
        for template in templates {
            for text in std::iter::once(&template.name).chain(&template.keys) {
                hash = fingerprint_update(hash, text.as_bytes());
                hash = fingerprint_update(hash, &[0xFF]);
            }
            hash = fingerprint_update(hash, &[0xFE]);
        }
        Ok(hash)
    }

    /// A document's reference to the whole set.
    pub(crate) fn reference(&self) -> [u8; SHARED_REFERENCE_BYTES] {
        let mut bytes = [0_u8; SHARED_REFERENCE_BYTES];
        bytes[0..2].copy_from_slice(&self.id.to_le_bytes());
        bytes[2..4].copy_from_slice(&(self.names.len() as u16).to_le_bytes());
        bytes[4..6].copy_from_slice(&(self.templates.len() as u16).to_le_bytes());
        bytes[6..10].copy_from_slice(&self.fingerprint.to_le_bytes());
        bytes
    }
}

impl std::fmt::Debug for SharedDefinitions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SharedDefinitions")
            .field("id", &self.id)
            .field("names", &self.names.len())
            .field("templates", &self.templates.len())
            .finish()
    }
}

/// The part of a shared set a document was written with.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Shared {
    set: &'static SharedDefinitions,
    names: usize,
    templates: usize,
}

impl Shared {
    /// Reads a document's reference to a shared set and finds the set among
    /// what the reader holds.
    pub(crate) fn read(
        bytes: [u8; SHARED_REFERENCE_BYTES],
        options: &DecodeOptions,
    ) -> Result<Self> {
        let shared_id = u16::from_le_bytes([bytes[0], bytes[1]]);
        let names = usize::from(u16::from_le_bytes([bytes[2], bytes[3]]));
        let templates = usize::from(u16::from_le_bytes([bytes[4], bytes[5]]));
        let fingerprint = u32::from_le_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]);
        let set = options
            .definitions
            .filter(|set| set.id == shared_id)
            .ok_or(Error::UnknownDefinitions {
                shared_id: u64::from(shared_id),
            })?;
        if set.fingerprint_of(names, templates)? != fingerprint {
            return Err(Error::DefinitionsMismatch);
        }
        Ok(Self {
            set,
            names,
            templates,
        })
    }

    pub(crate) fn set(&self) -> &'static SharedDefinitions {
        self.set
    }

    #[inline]
    pub(crate) fn name(&self, id: u64) -> Result<&'static str> {
        usize::try_from(id)
            .ok()
            .filter(|id| *id < self.names)
            .map(|id| self.set.names[id])
            .ok_or(Error::UnknownName(id))
    }

    #[inline]
    pub(crate) fn template(&self, id: u64) -> Result<&'static SharedTemplate> {
        usize::try_from(id)
            .ok()
            .filter(|id| *id < self.templates)
            .map(|id| &self.set.templates[id])
            .ok_or(Error::UnknownTemplate(id))
    }
}

/// The name a document's shared set gives an id, when the document has one.
#[inline]
pub(crate) fn shared_name(shared: Option<&Shared>, id: u64) -> Result<&'static str> {
    shared.ok_or(Error::UnknownName(id))?.name(id)
}

/// The template a document's shared set gives an id.
#[inline]
pub(crate) fn shared_template(shared: Option<&Shared>, id: u64) -> Result<&'static SharedTemplate> {
    shared.ok_or(Error::UnknownTemplate(id))?.template(id)
}
