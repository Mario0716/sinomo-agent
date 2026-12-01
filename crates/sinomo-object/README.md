# sinomo-object

`sinomo-object` implements the Sinomo Object binary format. It is intended for Sinomo networking and non-user-facing data storage where typed values, ordered objects, and efficient access to large payloads are useful.

The format is specified in [`../../docs/sinomo-object-format.md`](../../docs/sinomo-object-format.md).

The crate provides:

- owned construction types such as `Document`, `Value`, `Object`, `TypedList`, `Array` and `Record`;
- one-pass binary encoding into a buffer or into a sink that holds its bytes in pieces (`SobjOutput`);
- `DocumentView`, which checks a document once and hands out borrowed views that step over what a reader does not need;
- structures: the first struct of a kind carries its keys and later ones refer to it, so repeated structs are written and read without their field names;
- `SharedDefinitions`, names and templates agreed outside documents and referred to by id;
- `Layout` and `FixedLayoutRecord`, which describe a structure's memory so that slices of `#[repr(C)]` structures are written and read without conversion;
- alignment: documents whose values lie at aligned offsets, for reading numbers, arrays and records in place;
- `replace_scalar` and `rename_key`, which change one value of a document and leave every other byte as it is;
- caller-selected decode bounds through `DecodeOptions` and `DecodeLimits`;
- a plain-text rendering in `text`;
- optional serde integration behind the `serde` feature, including decoding from non-contiguous chunks with `serde_ext::from_chunk_iter_with_options`.

## Binary Documents

```rust
use sinomo_object::{Document, Field, LengthMode, Object, Value};

let document = Document::dynamic(
    1,
    LengthMode::U32,
    Value::Object(Object::new(vec![
        Field::new("id", Value::Uint64(42)),
        Field::new("name", Value::String("node-a".to_owned())),
    ])),
);

let bytes = document.to_bytes()?;
```

The first argument is the application's version of the content. The format's own version is written by the crate.

## Borrowed Views

`DocumentView` parses from an existing byte slice. Strings, bytes, arrays and records are exposed as borrowed views.

```rust
use sinomo_object::{DocumentView, ElementView};

let view = DocumentView::parse(&bytes)?;

if let ElementView::Object(object) = view.root()? {
    if let Some(ElementView::String(name)) = object.get("name")? {
        assert_eq!(name, "node-a");
    }
}
```

`ObjectView::get` reads the keys before the one it looks for and steps over their values.

## Structures in Memory

A `#[repr(C)]` structure whose fields are numbers, arrays and other such structures has a layout that the compiler's offsets describe:

```rust
use sinomo_object::{
    DocumentView, LengthMode, fixed_layout_record, fixed_layout_records_document_parts,
};

#[repr(C)]
#[derive(Clone, Copy)]
struct Extent {
    offset: u64,
    length: u32,
    flags: [u16; 2],
}

fixed_layout_record!(unsafe impl for Extent as "extent" {
    offset: u64,
    length: u32,
    flags: [u16; 2],
});

let parts = fixed_layout_records_document_parts(1, LengthMode::U32, &extents, true)?;
// `parts.prefix` is the document's head; `parts.payload` is the structures' memory.

let view = DocumentView::parse(&document)?;
let extents: &[Extent] = view.fixed_layout_records()?;
```

The document carries the layout, so a reader without the type walks the same memory by field.

## Serde Feature

Serde support is optional:

```toml
sinomo-object = { path = "../sinomo-object", features = ["serde"] }
```

With the feature enabled, `serde_ext` writes and reads ordinary Rust values straight into and out of a document's bytes.

```rust
use serde::{Deserialize, Serialize};
use sinomo_object::{LengthMode, serde_ext};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Packet {
    id: u64,
    label: String,
    samples: Vec<i32>,
    note: Option<String>,
}

let packet = Packet {
    id: 42,
    label: "sensor-a".to_owned(),
    samples: vec![1, 2, 3],
    note: Some("warm".to_owned()),
};

let bytes = serde_ext::to_bytes(&packet, 1, LengthMode::U32)?;
let decoded: Packet = serde_ext::from_bytes(&bytes)?;

assert_eq!(decoded, packet);
```

A struct is written as a structure, a map as an object, a sequence as a list (a typed list when its elements are like scalars), and an enum variant as its name or as a variant element.

A type that serializes itself as a newtype struct named `serde_ext::ID_NEWTYPE` around its text is written as a 16-byte id, and one named `serde_ext::TIMESTAMP_NEWTYPE` as an 8-byte timestamp. Other formats see the text.

Serde reads objects, structures and lists. Arrays and records are read through views.

## Validation

`DocumentView::parse` checks the whole document: the magic, the format version, the length mode and the document's length, every tag and type, that containers end at their sizes, UTF-8 strings, distinct keys, references, layouts, array sizes, and boolean and presence bytes. The serde reader checks what it reads and steps over the rest by its size.
