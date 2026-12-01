use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::de::{DeserializeOwned, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::serde_ext::{
    ID_NEWTYPE, TIMESTAMP_NEWTYPE, append_bytes, append_bytes_to_output,
    append_bytes_with_definitions, from_borrowed_bytes, from_borrowed_bytes_with_options,
    from_bytes, from_bytes_with_options, from_chunk_iter_with_options, from_value, to_bytes,
    to_bytes_with_definitions, to_value,
};
use super::text::{document_view_to_text, value_to_text};
use super::*;

/// A sink that holds its bytes but is not one buffer to the encoder, as a
/// transport that keeps them in pieces is not.
#[derive(Default)]
struct Pieces {
    bytes: Vec<u8>,
    patches: usize,
}

impl SobjOutput for Pieces {
    fn len(&self) -> usize {
        self.bytes.len()
    }

    fn append(&mut self, bytes: &[u8], _context: &'static str) -> Result<()> {
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    fn patch(&mut self, offset: usize, bytes: &[u8]) -> Result<()> {
        self.patches += 1;
        self.bytes[offset..offset + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }

    fn truncate(&mut self, len: usize) {
        self.bytes.truncate(len);
    }
}

fn chunked<T: DeserializeOwned>(bytes: &[u8], chunk: usize, options: DecodeOptions) -> Result<T> {
    from_chunk_iter_with_options(bytes.chunks(chunk).map(Ok), bytes.len(), options)
}

fn round_trip_in<T>(value: &T, mode: LengthMode) -> Vec<u8>
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let bytes = to_bytes(value, 3, mode).expect("encode");
    assert_eq!(&from_bytes::<T>(&bytes).expect("decode"), value, "{mode:?}");
    // The whole document checks.
    let view = DocumentView::parse(&bytes).expect("the document is valid");
    assert_eq!(view.version_id(), 3);
    assert_eq!(view.length_mode(), mode);
    // Its tree holds the same value.
    let document = Document::from_bytes(&bytes).expect("tree");
    assert_eq!(&from_value::<T>(&document.root).expect("from tree"), value);
    // Chunks of one byte, and of a few, read as the slice does.
    for chunk in [1, 7] {
        let read: T = chunked(&bytes, chunk, DecodeOptions::default()).expect("decode chunks");
        assert_eq!(&read, value);
    }
    // Every sink gets the same bytes.
    let mut pieces = Pieces::default();
    let range = append_bytes_to_output(&mut pieces, value, 3, mode).expect("encode in pieces");
    assert_eq!(range, 0..bytes.len());
    assert_eq!(pieces.bytes, bytes);
    bytes
}

/// Reads a value back in every length mode. Returns its document with
/// lengths of two bytes.
fn round_trip<T>(value: &T) -> Vec<u8>
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    round_trip_in(value, LengthMode::U64);
    round_trip_in(value, LengthMode::U32);
    round_trip_in(value, LengthMode::U16)
}

/// The element of a document with lengths of two bytes and no shared set.
fn element(bytes: &[u8]) -> &[u8] {
    &bytes[12..]
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Pair {
    a: u8,
    b: String,
}

fn pair(a: u8, b: &str) -> Pair {
    Pair { a, b: b.to_owned() }
}

#[test]
fn a_struct_is_a_structure_whose_bytes_are_these() {
    let bytes = round_trip(&pair(1, "x"));
    assert_eq!(
        bytes,
        [
            b'S', b'O', b'B', b'J', // magic
            0x02, 0x00, // format version 2
            0x02, // lengths of two bytes
            0x00, // not aligned, no shared set
            0x03, 0x00, // content version 3
            0x1D, 0x00, // the document is 29 bytes
            0x25, 0x0E, 0x00, 0x02, 0x00, // structure, 14 bytes, 2 pairs
            0x01, 0x00, b'a', 0x04, 0x01, // "a": uint8 1
            0x01, 0x00, b'b', 0x10, 0x01, 0x00, b'x', // "b": string "x"
        ]
    );
    assert_eq!(
        document_header(&bytes[..12]).expect("head"),
        DocumentHeader {
            format_version: 2,
            length_mode: LengthMode::U16,
            aligned: false,
            shared: false,
            content_version: 3,
            document_length: 29,
            head_len: 12,
        }
    );
    // The same value with wider lengths.
    let wide = to_bytes(&pair(1, "x"), 3, LengthMode::U32).expect("encode");
    assert_eq!(wide[6], 4);
    assert_eq!(wide[10..14], [41, 0, 0, 0]);
    assert_eq!(wide.len(), 41);
}

#[test]
fn later_structures_refer_to_the_first_and_carry_no_keys() {
    let bytes = round_trip(&vec![pair(1, "x"), pair(2, "y"), pair(3, "z")]);
    assert_eq!(
        element(&bytes),
        [
            0x21, 0x29, 0x00, 0x03, 0x00, // list, 41 bytes, 3 elements
            // At offset 17, the first of its kind, with its keys.
            0x25, 0x0E, 0x00, 0x02, 0x00, //
            0x01, 0x00, b'a', 0x04, 0x01, //
            0x01, 0x00, b'b', 0x10, 0x01, 0x00, b'x', //
            // An instance of the structure at offset 17: 6 bytes of elements.
            0x26, 0x11, 0x00, 0x06, 0x00, 0x04, 0x02, 0x10, 0x01, 0x00, b'y', //
            0x26, 0x11, 0x00, 0x06, 0x00, 0x04, 0x03, 0x10, 0x01, 0x00, b'z',
        ]
    );
    // A reader presents all three as objects with the same keys.
    let view = DocumentView::parse(&bytes).expect("view");
    let ElementView::List(list) = view.root().expect("root") else {
        panic!("the root is a list");
    };
    for (index, item) in list.values().enumerate() {
        let ElementView::Object(object) = item.expect("item") else {
            panic!("an item is an object");
        };
        assert_eq!(object.len(), 2);
        let keys: Vec<&str> = object
            .fields()
            .map(|field| field.expect("field").0)
            .collect();
        assert_eq!(keys, ["a", "b"]);
        let ElementView::Uint8(a) = object.get("a").expect("get").expect("a") else {
            panic!("a is a uint8");
        };
        assert_eq!(usize::from(a), index + 1);
    }
    // A type with other fields reads the instances by their keys.
    #[derive(Debug, PartialEq, Deserialize)]
    struct Reordered {
        b: String,
        #[serde(default)]
        c: Option<u8>,
        a: u8,
    }
    let reordered: Vec<Reordered> = from_bytes(&bytes).expect("decode");
    assert_eq!(reordered[2].a, 3);
    assert_eq!(reordered[2].b, "z");
    assert_eq!(reordered[2].c, None);
    let reordered: Vec<Reordered> =
        chunked(&bytes, 3, DecodeOptions::default()).expect("decode chunks");
    assert_eq!(reordered[1].b, "y");
    #[derive(Debug, PartialEq, Deserialize)]
    struct Narrow {
        b: String,
    }
    let narrow: Vec<Narrow> = from_bytes(&bytes).expect("decode");
    assert_eq!(narrow[1].b, "y");
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Sparse {
    id: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size: Option<u8>,
}

#[test]
fn a_structure_with_other_fields_keeps_the_keys_it_shares() {
    let sparse = |id, note: Option<&str>, size| Sparse {
        id,
        note: note.map(str::to_owned),
        size,
    };
    let values = vec![
        sparse(1, Some("n"), None),
        sparse(2, None, Some(5)),
        sparse(3, None, Some(6)),
        sparse(4, Some("m"), None),
        sparse(5, None, None),
        sparse(6, Some("k"), Some(7)),
        sparse(7, None, None),
    ];
    let bytes = round_trip(&values);
    let tags: Vec<u8> = {
        let view = DocumentView::parse(&bytes).expect("view");
        let ElementView::List(list) = view.root().expect("root") else {
            panic!("the root is a list");
        };
        // The tag of each element: its first byte.
        let mut offset = 17;
        list.values()
            .map(|item| {
                let ElementView::Object(object) = item.expect("item") else {
                    panic!("an item is an object");
                };
                let tag = bytes[offset];
                // tag, then a reference for an instance, then size and content
                let reference = if tag == tag::STRUCTURE { 0 } else { 2 };
                let count = if tag == tag::STRUCTURE { 2 } else { 0 };
                offset += 1 + reference + 2 + count + object.encoded_len();
                tag
            })
            .collect()
    };
    assert_eq!(
        tags,
        [
            tag::STRUCTURE,        // id, note: the first of two fields
            tag::PARTIAL_INSTANCE, // id from it, then size of its own
            tag::INSTANCE,         // id, size: the keys of the partial instance
            tag::INSTANCE,         // id, note
            tag::STRUCTURE,        // id: the first of one field
            tag::STRUCTURE,        // id, note, size: the first of three
            tag::INSTANCE,         // id
        ]
    );
}

#[test]
fn like_scalars_are_a_typed_list_and_other_lists_keep_their_tags() {
    assert_eq!(
        element(&round_trip(&vec![1_u16, 2, 3])),
        [0x22, 0x06, 0x08, 0x00, 0x03, 0x00, 1, 0, 2, 0, 3, 0]
    );
    assert_eq!(
        element(&round_trip(&vec![true, false, true])),
        [0x22, 0x02, 0x05, 0x00, 0x03, 0x00, 1, 0, 1]
    );
    // The empty list is a list.
    assert_eq!(
        element(&round_trip(&Vec::<u16>::new())),
        [0x21, 0x02, 0x00, 0x00, 0x00]
    );
    // Elements of different kinds keep their tags.
    assert_eq!(
        element(&round_trip(&(1_u8, "a".to_owned()))),
        [
            0x21, 0x08, 0x00, 0x02, 0x00, 0x04, 1, 0x10, 0x01, 0x00, b'a'
        ]
    );
    // Like scalars followed by another kind are a list from the start.
    assert_eq!(
        element(&round_trip(&(1_u8, 2_u8, true))),
        [0x21, 0x07, 0x00, 0x03, 0x00, 0x04, 1, 0x04, 2, 0x03]
    );
    // A list of lists of like scalars is a list of typed lists.
    assert_eq!(
        element(&round_trip(&vec![vec![1_u8], vec![2, 3]])),
        [
            0x21, 0x11, 0x00, 0x02, 0x00, // list, 17 bytes, 2 elements
            0x22, 0x04, 0x03, 0x00, 0x01, 0x00, 1, // typed list of one uint8
            0x22, 0x04, 0x04, 0x00, 0x02, 0x00, 2, 3, // typed list of two
        ]
    );
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum Shape3 {
    Empty,
    One(u32),
    Two(u8, String),
    Named { x: i64, y: Option<f64> },
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Tagged {
    Create { path: String, mode: u32 },
    Remove { path: String, force: bool },
    Sync,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
enum Untagged {
    Number(u64),
    Text(String),
    Pair { left: u8, right: u8 },
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Inner {
    count: u64,
    label: Option<String>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Outer {
    name: String,
    #[serde(flatten)]
    inner: Inner,
    #[serde(flatten)]
    rest: BTreeMap<String, i32>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Everything {
    unit: (),
    boolean: bool,
    u8: u8,
    i8: i8,
    u16: u16,
    i16: i16,
    u32: u32,
    i32: i32,
    u64: u64,
    i64: i64,
    f32: f32,
    f64: f64,
    character: char,
    text: String,
    absent: Option<u8>,
    present: Option<u8>,
    nested_absent: Option<Option<u8>>,
    nested_present_absent: Option<Option<u8>>,
    nested_present: Option<Option<u8>>,
    numbers: Vec<i32>,
    words: Vec<String>,
    tuple: (u8, i64, String),
    array: [u8; 4],
    map: BTreeMap<String, Vec<u8>>,
    variants: Vec<Shape3>,
    tagged: Vec<Tagged>,
    untagged: Vec<Untagged>,
    flattened: Outer,
    inners: Vec<Inner>,
}

fn everything() -> Everything {
    Everything {
        unit: (),
        boolean: true,
        u8: u8::MAX,
        i8: i8::MIN,
        u16: u16::MAX,
        i16: i16::MIN,
        u32: u32::MAX,
        i32: i32::MIN,
        u64: u64::MAX,
        i64: i64::MIN,
        f32: 1.5,
        f64: -2.25,
        character: 'é',
        text: "text".to_owned(),
        absent: None,
        present: Some(7),
        nested_absent: None,
        nested_present_absent: Some(None),
        nested_present: Some(Some(9)),
        numbers: vec![-1, 0, 1],
        words: vec!["a".to_owned(), String::new()],
        tuple: (1, -2, "three".to_owned()),
        array: [1, 2, 3, 4],
        map: BTreeMap::from([
            ("empty".to_owned(), Vec::new()),
            ("some".to_owned(), vec![1, 2]),
        ]),
        variants: vec![
            Shape3::Empty,
            Shape3::One(1),
            Shape3::Two(2, "two".to_owned()),
            Shape3::Named {
                x: -3,
                y: Some(0.5),
            },
            Shape3::Named { x: 4, y: None },
        ],
        tagged: vec![
            Tagged::Create {
                path: "/a".to_owned(),
                mode: 0o644,
            },
            Tagged::Remove {
                path: "/b".to_owned(),
                force: true,
            },
            Tagged::Sync,
            Tagged::Remove {
                path: "/c".to_owned(),
                force: false,
            },
            Tagged::Create {
                path: "/d".to_owned(),
                mode: 0o600,
            },
        ],
        untagged: vec![
            Untagged::Number(5),
            Untagged::Text("five".to_owned()),
            Untagged::Pair { left: 1, right: 2 },
        ],
        flattened: Outer {
            name: "outer".to_owned(),
            inner: Inner {
                count: 3,
                label: Some("label".to_owned()),
            },
            rest: BTreeMap::from([("extra".to_owned(), -1)]),
        },
        inners: vec![
            Inner {
                count: 1,
                label: None,
            },
            Inner {
                count: 2,
                label: Some("two".to_owned()),
            },
        ],
    }
}

#[test]
fn values_of_every_kind_read_back() {
    round_trip(&everything());
    round_trip(&vec![everything(), everything()]);
}

#[test]
fn a_variant_with_content_is_its_name_and_its_content() {
    assert_eq!(
        element(&round_trip(&Shape3::Empty)),
        [0x10, 0x05, 0x00, b'E', b'm', b'p', b't', b'y']
    );
    assert_eq!(
        element(&round_trip(&Shape3::One(7))),
        [0x14, 0x03, 0x00, b'O', b'n', b'e', 0x08, 7, 0, 0, 0]
    );
    // A reader that takes any value sees an object of one pair.
    let bytes = to_bytes(&Shape3::One(7), 0, LengthMode::U16).expect("encode");
    assert_eq!(
        from_bytes::<BTreeMap<String, u32>>(&bytes).expect("decode"),
        BTreeMap::from([("One".to_owned(), 7)])
    );
    // An object of one pair reads as the variant too.
    let object = Document::dynamic(
        0,
        LengthMode::U16,
        Value::Object(Object::new(vec![Field::new("One", Value::Uint32(7))])),
    )
    .to_bytes()
    .expect("encode");
    assert_eq!(
        from_bytes::<Shape3>(&object).expect("decode"),
        Shape3::One(7)
    );
}

#[test]
fn an_absent_value_and_a_present_absent_value_differ() {
    assert_eq!(element(&round_trip(&None::<Option<u8>>)), [0x01]);
    assert_eq!(element(&round_trip(&Some(None::<u8>))), [0x13, 0x01]);
    assert_eq!(
        element(&round_trip(&Some(Some(1_u8)))),
        [0x13, 0x13, 0x04, 1]
    );
    // A value that is not optional reads as one that is present.
    let bytes = to_bytes(&5_u8, 0, LengthMode::U32).expect("encode");
    assert_eq!(from_bytes::<Option<u8>>(&bytes).expect("decode"), Some(5));
}

#[test]
fn a_sink_in_pieces_is_patched_and_gets_the_same_bytes() {
    let value = vec![pair(1, "x"), pair(2, "y")];
    let bytes = to_bytes(&value, 1, LengthMode::U32).expect("encode");
    let mut pieces = Pieces {
        bytes: vec![0xEE; 5],
        patches: 0,
    };
    let range = append_bytes_to_output(&mut pieces, &value, 1, LengthMode::U32).expect("encode");
    assert_eq!(range, 5..5 + bytes.len());
    assert_eq!(pieces.bytes[5..], bytes);
    // The list, the structure, the instance's reference and size, and the
    // document's length.
    assert_eq!(pieces.patches, 5);
    let mut out = vec![0xEE; 5];
    assert_eq!(
        append_bytes(&mut out, &value, 1, LengthMode::U32).expect("encode"),
        5..5 + bytes.len()
    );
    assert_eq!(out[5..], bytes);
}

fn names() -> &'static SharedDefinitions {
    static NAMES: OnceLock<SharedDefinitions> = OnceLock::new();
    NAMES.get_or_init(|| SharedDefinitions::new(5, &["kind", "path", "create"]).expect("names"))
}

fn fewer_names() -> &'static SharedDefinitions {
    static NAMES: OnceLock<SharedDefinitions> = OnceLock::new();
    NAMES.get_or_init(|| SharedDefinitions::new(5, &["kind", "path"]).expect("names"))
}

fn other_names() -> &'static SharedDefinitions {
    static NAMES: OnceLock<SharedDefinitions> = OnceLock::new();
    NAMES.get_or_init(|| SharedDefinitions::new(5, &["path", "kind", "create"]).expect("names"))
}

fn templates() -> &'static SharedDefinitions {
    static TEMPLATES: OnceLock<SharedDefinitions> = OnceLock::new();
    TEMPLATES.get_or_init(|| {
        SharedDefinitions::with_templates(
            5,
            &["kind", "path", "create"],
            vec![SharedTemplate::new("Operation", &["kind", "path", "note"])],
        )
        .expect("templates")
    })
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Operation {
    kind: String,
    path: String,
    note: String,
}

fn operation() -> Operation {
    Operation {
        kind: "create".to_owned(),
        path: "/a".to_owned(),
        note: "path".to_owned(),
    }
}

#[test]
fn shared_names_are_written_as_their_ids() {
    let value = operation();
    let bytes = to_bytes_with_definitions(&value, 2, LengthMode::U16, names()).expect("encode");
    assert_eq!(
        bytes,
        [
            b'S', b'O', b'B', b'J', 0x02, 0x00, 0x02, //
            0x02, // written with a shared set
            0x02, 0x00, // content version 2
            0x30, 0x00, // the document is 48 bytes
            0x05, 0x00, 0x03, 0x00, 0x00, 0x00, // set 5: 3 names, no templates
            0x4D, 0x4F, 0x55, 0x6D, // fingerprint
            0x25, 0x17, 0x00, 0x03, 0x00, // structure, 23 bytes, 3 pairs
            0x00, 0x80, 0x12, 0x02, 0x00, // kind: the name "create"
            0x01, 0x80, 0x10, 0x02, 0x00, b'/', b'a', // path: "/a"
            0x04, 0x00, b'n', b'o', b't', b'e', 0x12, 0x01, 0x00, // "note": the name "path"
        ]
    );
    let options = DecodeOptions::default().with_definitions(names());
    assert_eq!(
        from_bytes_with_options::<Operation>(&bytes, options).expect("decode"),
        value
    );
    // A value that keeps strings of the document keeps shared names too.
    #[derive(Debug, PartialEq, Deserialize)]
    struct Borrowed<'a> {
        kind: &'a str,
        path: &'a str,
        note: &'a str,
    }
    let borrowed: Borrowed<'_> = from_borrowed_bytes_with_options(&bytes, options).expect("decode");
    assert_eq!(borrowed.kind, "create");
    assert_eq!(borrowed.path, "/a");
    assert_eq!(borrowed.note, "path");
    assert_eq!(
        chunked::<Operation>(&bytes, 3, options).expect("decode chunks"),
        value
    );
    let view = DocumentView::parse_with_options(&bytes, options).expect("view");
    let ElementView::Object(object) = view.root().expect("root") else {
        panic!("the root is an object");
    };
    let keys: Vec<&str> = object
        .fields()
        .map(|field| field.expect("field").0)
        .collect();
    assert_eq!(keys, ["kind", "path", "note"]);

    // Without the set the document is not read.
    assert_eq!(
        from_bytes::<Operation>(&bytes),
        Err(Error::UnknownDefinitions { shared_id: 5 })
    );
    // With a set of the same id and other names it is refused.
    assert_eq!(
        from_bytes_with_options::<Operation>(
            &bytes,
            DecodeOptions::default().with_definitions(other_names())
        ),
        Err(Error::DefinitionsMismatch)
    );
    // A reader that knows fewer names than the writer cannot read it.
    assert_eq!(
        from_bytes_with_options::<Operation>(
            &bytes,
            DecodeOptions::default().with_definitions(fewer_names())
        ),
        Err(Error::DefinitionsMismatch)
    );
    // A reader whose set has grown reads what an earlier writer wrote.
    let earlier =
        to_bytes_with_definitions(&value, 2, LengthMode::U16, fewer_names()).expect("encode");
    assert_eq!(
        from_bytes_with_options::<Operation>(&earlier, options).expect("decode"),
        value
    );
    for grown in [names(), templates()] {
        assert_eq!(
            from_bytes_with_options::<Operation>(
                &earlier,
                DecodeOptions::default().with_definitions(grown)
            )
            .expect("decode"),
            value
        );
    }

    let mut pieces = Pieces::default();
    append_bytes_with_definitions(&mut pieces, &value, 2, LengthMode::U16, names())
        .expect("encode in pieces");
    assert_eq!(pieces.bytes, bytes);
}

#[test]
fn a_structure_of_a_shared_template_carries_no_keys() {
    let value = operation();
    let bytes = to_bytes_with_definitions(&value, 2, LengthMode::U16, templates()).expect("encode");
    assert_eq!(
        bytes[12..],
        [
            0x05, 0x00, 0x03, 0x00, 0x01, 0x00, // set 5: 3 names, 1 template
            0x4F, 0x8B, 0x2D, 0x1F, // fingerprint
            0x26, 0x00, 0x80, 0x0B, 0x00, // an instance of template 0, 11 bytes
            0x12, 0x02, 0x00, // the name "create"
            0x10, 0x02, 0x00, b'/', b'a', // "/a"
            0x12, 0x01, 0x00, // the name "path"
        ]
    );
    let options = DecodeOptions::default().with_definitions(templates());
    assert_eq!(
        from_bytes_with_options::<Operation>(&bytes, options).expect("decode"),
        value
    );
    assert_eq!(
        chunked::<Operation>(&bytes, 1, options).expect("decode chunks"),
        value
    );
    let document = Document::from_bytes_with_options(&bytes, options).expect("tree");
    assert_eq!(
        document.root,
        Value::Object(Object::new(vec![
            Field::new("kind", Value::String("create".to_owned())),
            Field::new("path", Value::String("/a".to_owned())),
            Field::new("note", Value::String("path".to_owned())),
        ]))
    );
    // A structure of the kind with other fields takes what it shares with
    // the template and writes the rest.
    #[derive(Serialize)]
    #[serde(rename = "Operation")]
    struct Changed {
        kind: String,
        path: String,
        size: u8,
    }
    #[derive(Debug, PartialEq, Deserialize)]
    struct Read {
        kind: String,
        path: String,
        size: u8,
    }
    let changed = to_bytes_with_definitions(
        &Changed {
            kind: "create".to_owned(),
            path: "/a".to_owned(),
            size: 9,
        },
        2,
        LengthMode::U16,
        templates(),
    )
    .expect("encode");
    assert_eq!(changed[22], tag::PARTIAL_INSTANCE);
    for read in [
        from_bytes_with_options::<Read>(&changed, options),
        chunked::<Read>(&changed, 2, options),
    ] {
        assert_eq!(
            read.expect("decode"),
            Read {
                kind: "create".to_owned(),
                path: "/a".to_owned(),
                size: 9,
            }
        );
    }
    DocumentView::parse_with_options(&changed, options).expect("view");
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

fixed_layout_record!(unsafe impl for Point as "point" {
    x: i32,
    y: i32,
});

/// A structure of structures and arrays, with the padding the compiler would
/// leave written out so that every byte of it is initialized.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
struct Segment {
    id: u8,
    padding: [u8; 3],
    from: Point,
    to: Point,
    weights: [f32; 3],
    corners: [Point; 2],
    label: [u8; 5],
    tail: [u8; 3],
    length: u64,
}

fixed_layout_record!(unsafe impl for Segment as "segment" {
    id: u8,
    from: Point,
    to: Point,
    weights: [f32; 3],
    corners: [Point; 2],
    label: [u8; 5],
    length: u64,
});

fn segment(id: u8) -> Segment {
    let base = i32::from(id);
    Segment {
        id,
        padding: [0; 3],
        from: Point { x: base, y: -base },
        to: Point {
            x: base * 10,
            y: base * -10,
        },
        weights: [0.5, 1.5, f32::from(id)],
        corners: [Point { x: 1, y: 2 }, Point { x: 3, y: base }],
        label: *b"label",
        tail: [0; 3],
        length: u64::from(id) << 40,
    }
}

/// A buffer that holds `document` at an address of eight-byte alignment plus
/// `shift`.
fn placed(document: &[u8], shift: usize) -> (Vec<u64>, std::ops::Range<usize>) {
    let mut words = vec![0_u64; document.len() / 8 + 2];
    // SAFETY: the words are initialized and any byte is a valid `u8`.
    let buffer: &mut [u8] =
        unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), words.len() * 8) };
    buffer[shift..shift + document.len()].copy_from_slice(document);
    (words, shift..shift + document.len())
}

fn bytes_of(words: &[u64]) -> &[u8] {
    // SAFETY: the words are initialized and any byte is a valid `u8`.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), words.len() * 8) }
}

#[test]
fn structures_are_written_and_read_as_their_memory() {
    let layout = Segment::layout();
    assert_eq!(layout.size, 64);
    assert_eq!(layout.alignment, 8);
    let offsets: Vec<(&str, u64)> = layout
        .fields
        .iter()
        .map(|field| (field.name.as_str(), field.offset))
        .collect();
    assert_eq!(
        offsets,
        [
            ("id", 0),
            ("from", 4),
            ("to", 12),
            ("weights", 20),
            ("corners", 32),
            ("label", 48),
            ("length", 56),
        ]
    );
    assert_eq!(layout.fields[1].ty, Type::Record(Point::layout()));
    assert_eq!(
        layout.fields[4].ty,
        Type::InlineArray(Box::new(Type::Record(Point::layout())), 2)
    );

    let records: Vec<Segment> = (1..=5).map(segment).collect();
    for mode in [LengthMode::U16, LengthMode::U32, LengthMode::U64] {
        let parts = fixed_layout_records_document_parts(6, mode, &records, true).expect("parts");
        // The records begin at an aligned offset, and are not copied.
        assert_eq!(parts.prefix.len() % 8, 0);
        assert_eq!(parts.payload.len(), 5 * 64);
        assert_eq!(parts.payload.as_ptr(), records.as_ptr().cast::<u8>());
        let document = parts.to_vec().expect("document");

        let (words, range) = placed(&document, 0);
        let view = DocumentView::parse(&bytes_of(&words)[range]).expect("view");
        assert!(view.header().aligned);
        assert_eq!(view.version_id(), 6);
        assert_eq!(
            view.fixed_layout_records::<Segment>().expect("records"),
            records
        );
        // A reader without the type walks the same memory by the layout the
        // document carries.
        let ElementView::Array(array) = view.root().expect("root") else {
            panic!("the root is an array");
        };
        assert_eq!(array.element_type, Type::Record(layout.clone()));
        assert_eq!(array.dimensions, [5]);
        let tree = Document::from_bytes(&document).expect("tree");
        let Value::Array(owned) = &tree.root else {
            panic!("the root is an array");
        };
        let second = Document::dynamic(
            0,
            mode,
            Value::record(layout.clone(), owned.data[64..128].to_vec()),
        )
        .to_bytes()
        .expect("record");
        let record_view = DocumentView::parse(&second).expect("view");
        let ElementView::Record(record) = record_view.root().expect("root") else {
            panic!("the root is a record");
        };
        let ElementView::Uint8(id) = record.field("id").expect("field").expect("id") else {
            panic!("id is a uint8");
        };
        assert_eq!(id, 2);
        let ElementView::Record(to) = record.field("to").expect("field").expect("to") else {
            panic!("to is a record");
        };
        let ElementView::Int32(y) = to.field("y").expect("field").expect("y") else {
            panic!("y is an int32");
        };
        assert_eq!(y, -20);
        let ElementView::Array(corners) = record.field("corners").expect("field").expect("corners")
        else {
            panic!("corners is an array");
        };
        assert_eq!(corners.dimensions, [2]);
        assert_eq!(corners.element_size, 8);
        assert_eq!(corners.data[12..16], 2_i32.to_le_bytes());
        let ElementView::Uint64(length) = record.field("length").expect("field").expect("length")
        else {
            panic!("length is a uint64");
        };
        assert_eq!(length, 2 << 40);
        assert_eq!(record.fields().count(), 7);
        // The tree writes the document it read.
        assert_eq!(tree.to_bytes().expect("bytes"), document);

        // One byte further the records are not aligned, and are refused as a
        // typed slice.
        let (words, range) = placed(&document, 1);
        let view = DocumentView::parse(&bytes_of(&words)[range]).expect("view");
        assert_eq!(
            view.fixed_layout_records::<Segment>().map(drop),
            Err(Error::UnalignedFixedLayoutPayload { alignment: 8 })
        );
        // Another structure is not what the document holds.
        assert_eq!(
            DocumentView::parse(&document)
                .expect("view")
                .fixed_layout_records::<Point>()
                .map(drop),
            Err(Error::TypeMismatch)
        );
        // Serde reads objects and lists; an array is read through a view.
        assert!(matches!(
            from_bytes::<Vec<u8>>(&document),
            Err(Error::Serde(_))
        ));
        // A reader that takes none of it steps over it, in chunks too.
        from_bytes::<serde::de::IgnoredAny>(&document).expect("skip");
        chunked::<serde::de::IgnoredAny>(&document, 5, DecodeOptions::default()).expect("skip");
    }

    // Without alignment the head is as short as it can be.
    let packed =
        fixed_layout_records_document_parts(6, LengthMode::U32, &records, false).expect("parts");
    let aligned =
        fixed_layout_records_document_parts(6, LengthMode::U32, &records, true).expect("parts");
    assert!(packed.prefix.len() <= aligned.prefix.len());
    assert!(
        !DocumentView::parse(&packed.to_vec().expect("document"))
            .expect("view")
            .header()
            .aligned
    );
}

#[test]
fn an_aligned_document_places_its_values_at_aligned_offsets() {
    let layout = Point::layout();
    let root = Value::Object(Object::new(vec![
        Field::new("a", Value::Uint8(1)),
        Field::new("b", Value::Uint64(0x1122_3344_5566_7788)),
        Field::new("c", Value::Uint16(0xAABB)),
        Field::new("d", Value::Double(1.0)),
        Field::new(
            "e",
            Value::List(vec![Value::Uint32(0xC0FF_EE01), Value::Uint32(0xC0FF_EE02)]),
        ),
        Field::new(
            "f",
            Value::List(vec![Value::Uint32(0xDEAD_BEEF), Value::Null]),
        ),
        Field::new(
            "g",
            Value::record(
                layout.clone(),
                [7_i32.to_le_bytes(), 9_i32.to_le_bytes()].concat(),
            ),
        ),
        Field::new("h", Value::some(Value::Timestamp(0x0102_0304_0506_0708))),
        Field::new(
            "i",
            Value::array(
                Type::Uint16,
                vec![3],
                vec![0x11, 0xA1, 0x12, 0xA2, 0x13, 0xA3],
            ),
        ),
    ]));
    for mode in [LengthMode::U16, LengthMode::U32, LengthMode::U64] {
        let document = Document::dynamic(0, mode, root.clone()).aligned();
        let bytes = document.to_bytes().expect("encode");
        let read = Document::from_bytes(&bytes).expect("decode");
        assert!(read.aligned);
        let Value::Object(object) = &read.root else {
            panic!("the root is an object");
        };
        // A list of like scalars reads back as a typed list; the rest as it
        // was written.
        assert_eq!(object.get("b"), Some(&Value::Uint64(0x1122_3344_5566_7788)));
        assert_eq!(object.get("f"), read_field(&root, "f"));
        assert_eq!(object.get("g"), read_field(&root, "g"));
        assert_eq!(object.get("h"), read_field(&root, "h"));
        assert_eq!(object.get("i"), read_field(&root, "i"));
        let at = |pattern: &[u8]| {
            bytes
                .windows(pattern.len())
                .position(|window| window == pattern)
                .expect("the value is in the document")
        };
        assert_eq!(at(&0x1122_3344_5566_7788_u64.to_le_bytes()) % 8, 0);
        assert_eq!(at(&0xAABB_u16.to_le_bytes()) % 2, 0);
        assert_eq!(at(&1.0_f64.to_le_bytes()) % 8, 0);
        assert_eq!(at(&0xC0FF_EE01_u32.to_le_bytes()) % 4, 0);
        assert_eq!(at(&0xDEAD_BEEF_u32.to_le_bytes()) % 4, 0);
        assert_eq!(at(&[7, 0, 0, 0, 9, 0, 0, 0]) % 4, 0);
        assert_eq!(at(&0x0102_0304_0506_0708_i64.to_le_bytes()) % 8, 0);
        assert_eq!(at(&[0x11, 0xA1, 0x12, 0xA2, 0x13, 0xA3]) % 2, 0);
        // The same document without alignment has no padding and is shorter.
        let packed = Document::dynamic(0, mode, root.clone())
            .to_bytes()
            .expect("encode");
        assert!(packed.len() < bytes.len());
        assert_eq!(
            Document::from_bytes(&packed).expect("decode").root,
            read.root
        );
        // Serde reads past the padding, from a slice and from chunks.
        #[derive(Debug, PartialEq, Deserialize)]
        struct Some2 {
            b: u64,
            c: u16,
            e: Vec<u32>,
        }
        let expected = Some2 {
            b: 0x1122_3344_5566_7788,
            c: 0xAABB,
            e: vec![0xC0FF_EE01, 0xC0FF_EE02],
        };
        assert_eq!(from_bytes::<Some2>(&bytes).expect("decode"), expected);
        assert_eq!(
            chunked::<Some2>(&bytes, 3, DecodeOptions::default()).expect("decode chunks"),
            expected
        );
    }
}

fn read_field<'a>(root: &'a Value, key: &str) -> Option<&'a Value> {
    let Value::Object(object) = root else {
        panic!("the root is an object");
    };
    object.get(key)
}

/// An id as a type outside this crate serializes itself.
#[derive(Debug, PartialEq, Clone)]
struct Key(String);

impl Serialize for Key {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_newtype_struct(ID_NEWTYPE, &self.0)
    }
}

impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self)
    }
}

/// A timestamp as a type outside this crate serializes itself.
#[derive(Debug, PartialEq, Clone, Copy)]
struct Instant(i64);

impl Serialize for Instant {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        struct Stored(i64);
        impl Serialize for Stored {
            fn serialize<S: Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                if serializer.is_human_readable() {
                    serializer.serialize_str(&timestamp_to_text(self.0))
                } else {
                    serializer.serialize_i64(self.0)
                }
            }
        }
        serializer.serialize_newtype_struct(TIMESTAMP_NEWTYPE, &Stored(self.0))
    }
}

impl<'de> Deserialize<'de> for Instant {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct InstantVisitor;
        impl<'de> Visitor<'de> for InstantVisitor {
            type Value = Instant;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a timestamp")
            }

            fn visit_i64<E>(self, value: i64) -> std::result::Result<Instant, E> {
                Ok(Instant(value))
            }

            fn visit_str<E: serde::de::Error>(
                self,
                value: &str,
            ) -> std::result::Result<Instant, E> {
                // The test knows one instant by its text.
                if value == timestamp_to_text(1_785_542_400_123_000_000) {
                    Ok(Instant(1_785_542_400_123_000_000))
                } else {
                    Err(E::custom(format!("unknown instant {value}")))
                }
            }

            fn visit_newtype_struct<D: Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> std::result::Result<Instant, D::Error> {
                deserializer.deserialize_any(self)
            }
        }
        deserializer.deserialize_newtype_struct(TIMESTAMP_NEWTYPE, InstantVisitor)
    }
}

#[test]
fn an_id_is_sixteen_bytes_and_a_timestamp_eight() {
    let id: [u8; 16] = std::array::from_fn(|index| index as u8 + 1);
    let key = Key(id_to_text(&id));
    let mut expected = vec![0x0E];
    expected.extend_from_slice(&id);
    assert_eq!(element(&round_trip(&key)), expected);
    // Text that is not an id stays text.
    assert_eq!(
        element(&round_trip(&Key("not-an-id".to_owned())))[0],
        tag::STRING
    );
    // A list of ids is a typed list of ids.
    assert_eq!(
        element(&round_trip(&vec![key.clone(), key.clone()]))[..6],
        [0x22, 0x0E, 0x22, 0x00, 0x02, 0x00]
    );
    // An id is the key of a map as its text.
    round_trip(&BTreeMap::from([(key.0.clone(), 1_u8)]));

    let instant = Instant(1_785_542_400_123_000_000);
    let mut expected = vec![0x0F];
    expected.extend_from_slice(&instant.0.to_le_bytes());
    assert_eq!(element(&round_trip(&instant)), expected);
    round_trip(&vec![instant, Instant(-1)]);

    // Where a value does not ask for them by their own kind, an id and a
    // timestamp read as their text. A value read through a buffer is such a
    // place: the flattened struct below takes its fields from one.
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Stamped {
        key: Key,
        at: Instant,
    }
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Wrapper {
        version: u8,
        #[serde(flatten)]
        stamped: Stamped,
    }
    let wrapper = Wrapper {
        version: 1,
        stamped: Stamped {
            key: key.clone(),
            at: instant,
        },
    };
    let bytes = round_trip(&wrapper);
    assert_eq!(
        to_value(&wrapper).expect("tree"),
        Value::Object(Object::new(vec![
            Field::new("version", Value::Uint8(1)),
            Field::new("key", Value::Id(id)),
            Field::new("at", Value::Timestamp(instant.0)),
        ]))
    );
    #[derive(Debug, PartialEq, Deserialize)]
    struct AsText {
        key: String,
        at: String,
    }
    let text: AsText = from_bytes(&bytes).expect("decode");
    assert_eq!(text.key, key.0);
    assert_eq!(text.at, "2026-08-01T00:00:00.123000000Z");
}

#[test]
fn a_map_keyed_by_numbers_or_variants_reads_back() {
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
    enum Color {
        Red,
        Blue,
    }
    round_trip(&BTreeMap::from([
        (1_u64, "one".to_owned()),
        (20, "twenty".to_owned()),
    ]));
    round_trip(&BTreeMap::from([(-1_i32, true), (5, false)]));
    round_trip(&BTreeMap::from([(Color::Red, 1_u8), (Color::Blue, 2)]));
    round_trip(&BTreeMap::from([('a', 1_u8)]));
}

struct RepeatedKeys(usize);

impl Serialize for RepeatedKeys {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        for key in 0..self.0 {
            map.serialize_entry(&format!("key-{key}"), &1_u8)?;
        }
        map.serialize_entry("key-0", &2_u8)?;
        map.end()
    }
}

struct RepeatedFields;

impl Serialize for RepeatedFields {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut fields = serializer.serialize_struct("RepeatedFields", 2)?;
        fields.serialize_field("same", &1_u8)?;
        fields.serialize_field("same", &2_u8)?;
        fields.end()
    }
}

#[test]
fn a_repeated_key_is_refused_by_the_writer_and_by_every_reader() {
    for keys in [1, 40] {
        assert_eq!(
            to_bytes(&RepeatedKeys(keys), 0, LengthMode::U32),
            Err(Error::DuplicateKey("key-0".to_owned()))
        );
        let mut out = vec![1, 2, 3];
        assert!(append_bytes(&mut out, &RepeatedKeys(keys), 0, LengthMode::U32).is_err());
        // What a failed document wrote is taken back.
        assert_eq!(out, [1, 2, 3]);
    }
    assert_eq!(
        to_bytes(&RepeatedFields, 0, LengthMode::U32),
        Err(Error::DuplicateKey("same".to_owned()))
    );
    let tree = Document::dynamic(
        0,
        LengthMode::U32,
        Value::Object(Object::new(vec![
            Field::new("same", Value::Null),
            Field::new("same", Value::Null),
        ])),
    );
    assert_eq!(tree.to_bytes(), Err(Error::DuplicateKey("same".to_owned())));

    let map = BTreeMap::from([("keya".to_owned(), 1_u8), ("keyb".to_owned(), 2)]);
    let mut bytes = to_bytes(&map, 0, LengthMode::U16).expect("encode");
    let second = bytes
        .windows(4)
        .position(|window| window == b"keyb")
        .expect("key");
    bytes[second..second + 4].copy_from_slice(b"keya");
    let repeated = Err(Error::DuplicateKey("keya".to_owned()));
    assert_eq!(from_bytes::<BTreeMap<String, u8>>(&bytes), repeated);
    assert_eq!(
        chunked::<BTreeMap<String, u8>>(&bytes, 1, DecodeOptions::default()),
        repeated
    );
    assert_eq!(
        DocumentView::parse(&bytes).map(drop),
        Err(Error::DuplicateKey("keya".to_owned()))
    );
}

#[test]
fn a_struct_a_map_and_a_list_are_read_from_containers_only() {
    let number = to_bytes(&7u32, 0, LengthMode::U16).expect("bytes");
    let text = to_bytes(&"seven", 0, LengthMode::U16).expect("bytes");
    for (bytes, found) in [(&number, "a number"), (&text, "a string")] {
        let refusal =
            |expected: &str| Error::Serde(format!("invalid type: {found}, expected {expected}"));
        assert_eq!(from_bytes::<Pair>(bytes), Err(refusal("struct Pair")));
        assert_eq!(
            chunked::<Pair>(bytes, 1, DecodeOptions::default()),
            Err(refusal("struct Pair"))
        );
        assert_eq!(
            from_bytes::<BTreeMap<String, u8>>(bytes),
            Err(refusal("a map"))
        );
        assert_eq!(from_bytes::<Vec<u16>>(bytes), Err(refusal("a sequence")));
    }
    // A struct is still read from a list of its fields in order.
    let fields = to_bytes(&(3u8, "three"), 0, LengthMode::U16).expect("bytes");
    assert_eq!(from_bytes::<Pair>(&fields), Ok(pair(3, "three")));
    assert_eq!(
        chunked::<Pair>(&fields, 1, DecodeOptions::default()),
        Ok(pair(3, "three"))
    );
}

#[test]
fn limits_bound_what_a_document_makes_a_reader_do() {
    let limits = |change: fn(&mut DecodeLimits)| {
        let mut limits = DecodeLimits::standard();
        change(&mut limits);
        DecodeOptions::new(limits)
    };
    let exceeded = |limit: &'static str, result: Result<()>| {
        assert!(
            matches!(&result, Err(Error::DecodeLimitExceeded { limit: actual, .. }) if *actual == limit),
            "{limit}: {result:?}"
        );
    };

    let nested = to_bytes(&vec![vec![vec![1_u8]]], 0, LengthMode::U32).expect("encode");
    let two = limits(|limits| limits.max_nesting_depth = 2);
    exceeded(
        "nesting depth",
        from_bytes_with_options::<Vec<Vec<Vec<u8>>>>(&nested, two).map(drop),
    );
    exceeded(
        "nesting depth",
        chunked::<Vec<Vec<Vec<u8>>>>(&nested, 2, two).map(drop),
    );
    exceeded(
        "nesting depth",
        DocumentView::parse_with_options(&nested, two).map(drop),
    );
    from_bytes_with_options::<Vec<Vec<Vec<u8>>>>(
        &nested,
        limits(|limits| limits.max_nesting_depth = 3),
    )
    .expect("three levels fit");
    // Optional values and structures nest too.
    let optional = to_bytes(&Some(Some(Some(1_u8))), 0, LengthMode::U32).expect("encode");
    exceeded(
        "nesting depth",
        from_bytes_with_options::<Option<Option<Option<u8>>>>(&optional, two).map(drop),
    );
    let structures =
        to_bytes(&vec![vec![pair(1, "x"), pair(2, "y")]], 0, LengthMode::U32).expect("encode");
    exceeded(
        "nesting depth",
        from_bytes_with_options::<Vec<Vec<Pair>>>(&structures, two).map(drop),
    );
    exceeded(
        "nesting depth",
        chunked::<serde::de::IgnoredAny>(&structures, 2, two).map(drop),
    );

    let words =
        to_bytes(&vec!["a".to_owned(), "bcd".to_owned()], 0, LengthMode::U32).expect("encode");
    let short = limits(|limits| limits.max_string_bytes = 2);
    exceeded(
        "string bytes",
        from_bytes_with_options::<Vec<String>>(&words, short).map(drop),
    );
    exceeded(
        "string bytes",
        DocumentView::parse_with_options(&words, short).map(drop),
    );
    let few = limits(|limits| limits.max_container_items = 1);
    exceeded(
        "container items",
        from_bytes_with_options::<Vec<String>>(&words, few).map(drop),
    );
    exceeded(
        "container items",
        DocumentView::parse_with_options(&words, few).map(drop),
    );
    let small = limits(|limits| limits.max_document_bytes = 4);
    exceeded(
        "document bytes",
        from_bytes_with_options::<serde::de::IgnoredAny>(&words, small).map(drop),
    );
    exceeded(
        "document bytes",
        chunked::<serde::de::IgnoredAny>(&words, 2, small).map(drop),
    );
    exceeded(
        "document bytes",
        DocumentView::parse_with_options(&words, small).map(drop),
    );
    let key = to_bytes(
        &BTreeMap::from([("long-key".to_owned(), 1_u8)]),
        0,
        LengthMode::U32,
    )
    .expect("encode");
    let four = limits(|limits| limits.max_string_bytes = 4);
    exceeded(
        "string bytes",
        from_bytes_with_options::<BTreeMap<String, u8>>(&key, four).map(drop),
    );
    exceeded(
        "string bytes",
        DocumentView::parse_with_options(&key, four).map(drop),
    );
    // A length that does not fit the document's mode cannot be written.
    assert!(matches!(
        to_bytes(&vec![0_u8; 70_000], 0, LengthMode::U16),
        Err(Error::LengthOverflow(_))
    ));
    assert!(matches!(
        to_bytes(&"k".repeat(40_000), 0, LengthMode::U16).map(|bytes| bytes.len()),
        Ok(40_015)
    ));
    assert!(matches!(
        to_bytes(
            &BTreeMap::from([("k".repeat(40_000), 1_u8)]),
            0,
            LengthMode::U16
        ),
        Err(Error::LengthOverflow(_))
    ));
}

impl Error {
    /// Errors do not derive `Clone`; the tests compare one error with what
    /// several readers return.
    fn copy_for_test(&self) -> Self {
        match self {
            Self::InvalidMagic => Self::InvalidMagic,
            Self::UnsupportedFormatVersion(version) => Self::UnsupportedFormatVersion(*version),
            Self::InvalidLengthMode(mode) => Self::InvalidLengthMode(*mode),
            Self::InvalidFlags(flags) => Self::InvalidFlags(*flags),
            Self::DocumentLengthMismatch { expected, actual } => Self::DocumentLengthMismatch {
                expected: *expected,
                actual: *actual,
            },
            Self::TrailingBytes => Self::TrailingBytes,
            Self::ContainerSizeMismatch => Self::ContainerSizeMismatch,
            Self::InvalidTypeId(tag) => Self::InvalidTypeId(*tag),
            Self::InvalidUtf8 => Self::InvalidUtf8,
            Self::UnknownName(id) => Self::UnknownName(*id),
            Self::InvalidReference(reference) => Self::InvalidReference(*reference),
            other => panic!("the tests do not copy {other:?}"),
        }
    }
}

#[test]
fn malformed_documents_are_refused() {
    let bytes = to_bytes(&pair(1, "x"), 3, LengthMode::U16).expect("encode");
    let every_reader = |bytes: &[u8]| {
        (
            from_bytes::<Pair>(bytes).map(drop),
            chunked::<Pair>(bytes, 1, DecodeOptions::default()).map(drop),
            DocumentView::parse(bytes).map(drop),
        )
    };
    let all = |error: Error, bytes: &[u8]| {
        let (slice, chunks, view) = every_reader(bytes);
        assert_eq!(slice, Err(error.copy_for_test()), "slice");
        assert_eq!(chunks, Err(error.copy_for_test()), "chunks");
        assert_eq!(view, Err(error), "view");
    };
    let with = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut changed = bytes.clone();
        change(&mut changed);
        changed
    };

    all(Error::InvalidMagic, &with(&|bytes| bytes[0] = b'X'));
    all(
        Error::UnsupportedFormatVersion(1),
        &with(&|bytes| bytes[4] = 1),
    );
    all(Error::InvalidLengthMode(3), &with(&|bytes| bytes[6] = 3));
    all(Error::InvalidFlags(4), &with(&|bytes| bytes[7] = 4));

    // Every truncation is refused, by every reader, without a panic.
    for length in 0..bytes.len() {
        let (slice, chunks, view) = every_reader(&bytes[..length]);
        assert!(
            slice.is_err() && chunks.is_err() && view.is_err(),
            "{length}"
        );
    }
    // A document that is longer than its length says.
    all(
        Error::DocumentLengthMismatch {
            expected: bytes.len() as u64,
            actual: bytes.len() as u64 + 1,
        },
        &with(&|bytes| bytes.push(0)),
    );
    // Padding may follow the element; anything else may not.
    let padded = with(&|bytes| {
        bytes.extend_from_slice(&[0, 0]);
        bytes[10] += 2;
    });
    let (slice, chunks, view) = every_reader(&padded);
    assert_eq!((slice, chunks, view), (Ok(()), Ok(()), Ok(())));
    all(
        Error::TrailingBytes,
        &with(&|bytes| {
            bytes.push(0x01);
            bytes[10] += 1;
        }),
    );
    // A structure whose content does not end at its size.
    all(
        Error::ContainerSizeMismatch,
        &with(&|bytes| {
            bytes.push(0x01);
            bytes[10] += 1;
            bytes[13] += 1;
        }),
    );
    // A tag that is no element.
    all(Error::InvalidTypeId(0x7F), &with(&|bytes| bytes[20] = 0x7F));
    // A string that is not UTF-8.
    all(Error::InvalidUtf8, &with(&|bytes| bytes[28] = 0xFF));
    // A name of a document without a shared set.
    all(
        Error::UnknownName(1),
        &with(&|bytes| {
            bytes[25] = 0x12;
            bytes.truncate(28);
            bytes[10] -= 1;
            bytes[13] -= 1;
        }),
    );
    // An instance that refers to what is no structure before it.
    let list = to_bytes(&vec![pair(1, "x"), pair(2, "y")], 3, LengthMode::U16).expect("encode");
    let instance = list
        .iter()
        .position(|byte| *byte == tag::INSTANCE)
        .expect("instance");
    for reference in [instance as u8, instance as u8 + 3, 18, 0] {
        let mut wrong = list.clone();
        wrong[instance + 1] = reference;
        let readers = (
            from_bytes::<Vec<Pair>>(&wrong).map(drop),
            chunked::<Vec<Pair>>(&wrong, 1, DecodeOptions::default()).map(drop),
            DocumentView::parse(&wrong).map(drop),
        );
        let refused = Err(Error::InvalidReference(u64::from(reference)));
        assert_eq!(
            readers,
            (refused.clone_for_test(), refused.clone_for_test(), refused)
        );
    }

    let version = to_bytes(&1_u8, 9, LengthMode::U32).expect("encode");
    let expected = DecodeOptions::default().with_expected_version_id(8);
    let unexpected = Err(Error::UnexpectedVersionId {
        expected: 8,
        actual: 9,
    });
    assert_eq!(
        from_bytes_with_options::<u8>(&version, expected),
        unexpected
    );
    assert_eq!(chunked::<u8>(&version, 3, expected), unexpected);
    // A boolean of a typed list is 0 or 1.
    let mut flags = to_bytes(&vec![true, false], 0, LengthMode::U16).expect("encode");
    *flags.last_mut().expect("last") = 2;
    assert_eq!(
        from_bytes::<Vec<bool>>(&flags),
        Err(Error::InvalidBoolean(2))
    );
    assert_eq!(
        DocumentView::parse(&flags).map(drop),
        Err(Error::InvalidBoolean(2))
    );
    // A count that the container cannot hold.
    let mut count = to_bytes(&vec![1_u8, 2], 0, LengthMode::U16).expect("encode");
    count[16] = 0x0F;
    assert_eq!(from_bytes::<Vec<u8>>(&count), Err(Error::UnexpectedEof));
    assert_eq!(
        DocumentView::parse(&count).map(drop),
        Err(Error::UnexpectedEof)
    );
    // A value that takes fewer elements than the list has.
    let three = to_bytes(&(1_u8, 2_u8, 3_u8), 0, LengthMode::U16).expect("encode");
    assert!(matches!(
        from_bytes::<(u8, u8)>(&three),
        Err(Error::Serde(_))
    ));
}

trait CloneForTest {
    fn clone_for_test(&self) -> Self;
}

impl CloneForTest for Result<()> {
    fn clone_for_test(&self) -> Self {
        match self {
            Ok(()) => Ok(()),
            Err(error) => Err(error.copy_for_test()),
        }
    }
}

#[test]
fn a_reader_steps_over_what_it_does_not_take() {
    #[derive(Serialize)]
    struct Wide {
        first: u8,
        skipped: BTreeMap<String, Vec<String>>,
        pairs: Vec<Pair>,
        blob: Vec<u64>,
        optional: Option<Option<String>>,
        more: Vec<Pair>,
        last: String,
    }
    #[derive(Debug, PartialEq, Deserialize)]
    struct Narrow {
        first: u8,
        more: Vec<Pair>,
        last: String,
    }
    let wide = Wide {
        first: 1,
        skipped: BTreeMap::from([("k".to_owned(), vec!["v".to_owned(); 3])]),
        pairs: vec![pair(1, "p"), pair(2, "q")],
        blob: vec![7; 100],
        optional: Some(Some("x".to_owned())),
        more: vec![pair(3, "r")],
        last: "end".to_owned(),
    };
    let narrow = Narrow {
        first: 1,
        more: vec![pair(3, "r")],
        last: "end".to_owned(),
    };
    let bytes = to_bytes(&wide, 0, LengthMode::U32).expect("encode");
    // The pair that is read refers to the keys of one that is stepped over.
    assert_eq!(from_bytes::<Narrow>(&bytes).expect("decode"), narrow);
    for chunk in [1, 5, 64] {
        assert_eq!(
            chunked::<Narrow>(&bytes, chunk, DecodeOptions::default()).expect("decode chunks"),
            narrow
        );
    }
    // What is stepped over is not examined: a string of it that is not UTF-8
    // does not stop the reader that takes none of it, and stops the one that
    // checks the whole document.
    let mut spoiled = bytes.clone();
    let value = spoiled
        .windows(5)
        .position(|window| window == [1, 0, 0, 0, b'v'])
        .expect("v");
    spoiled[value + 4] = 0xFF;
    assert_eq!(from_bytes::<Narrow>(&spoiled).expect("decode"), narrow);
    assert_eq!(
        DocumentView::parse(&spoiled).map(drop),
        Err(Error::InvalidUtf8)
    );

    let view = DocumentView::parse(&bytes).expect("view");
    let ElementView::Object(object) = view.root().expect("root") else {
        panic!("the root is an object");
    };
    assert_eq!(object.len(), 7);
    let ElementView::String(last) = object.get("last").expect("get").expect("last") else {
        panic!("last is a string");
    };
    assert_eq!(last, "end");
    let ElementView::List(blob) = object.get("blob").expect("get").expect("blob") else {
        panic!("blob is a list");
    };
    assert_eq!(blob.element_type(), Some(&Type::Uint64));
    assert_eq!(blob.len(), 100);
    assert_eq!(blob.encoded_values().len(), 800);
    let mut values = blob.values();
    values.skip_values(98).expect("skip");
    assert_eq!(values.count(), 2);
    assert!(object.get("absent").expect("get").is_none());
}

/// Bytes as a type that asks a serializer for bytes.
#[derive(Debug, PartialEq)]
struct Blob(Vec<u8>);

impl Serialize for Blob {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&self.0)
    }
}

impl<'de> Deserialize<'de> for Blob {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct BlobVisitor;
        impl<'de> Visitor<'de> for BlobVisitor {
            type Value = Blob;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("bytes")
            }

            fn visit_bytes<E>(self, value: &[u8]) -> std::result::Result<Blob, E> {
                Ok(Blob(value.to_vec()))
            }

            fn visit_byte_buf<E>(self, value: Vec<u8>) -> std::result::Result<Blob, E> {
                Ok(Blob(value))
            }
        }
        deserializer.deserialize_byte_buf(BlobVisitor)
    }
}

#[test]
fn bytes_and_a_list_of_bytes_read_as_each_other() {
    let blob = Blob(vec![1, 2, 3]);
    assert_eq!(element(&round_trip(&blob)), [0x11, 0x03, 0x00, 1, 2, 3]);
    let list = vec![1_u8, 2, 3];
    let as_bytes = to_bytes(&blob, 0, LengthMode::U16).expect("encode");
    let as_list = to_bytes(&list, 0, LengthMode::U16).expect("encode");
    assert_eq!(from_bytes::<Vec<u8>>(&as_bytes).expect("decode"), list);
    assert_eq!(from_bytes::<Blob>(&as_list).expect("decode"), blob);
    assert_eq!(from_bytes::<[u8; 3]>(&as_bytes).expect("decode"), [1, 2, 3]);
    for bytes in [&as_bytes, &as_list] {
        assert_eq!(
            chunked::<Blob>(bytes, 2, DecodeOptions::default()).expect("decode chunks"),
            blob
        );
    }
    // A value keeps the document's bytes and strings when it may.
    let borrowed: &[u8] = from_borrowed_bytes(&as_bytes).expect("decode");
    assert_eq!(borrowed, [1, 2, 3]);
    let text = to_bytes("borrowed", 0, LengthMode::U32).expect("encode");
    let borrowed: &str = from_borrowed_bytes(&text).expect("decode");
    assert_eq!(borrowed, "borrowed");

    let parts = bytes_document_parts(0, LengthMode::U16, &[1, 2, 3]).expect("parts");
    assert_eq!(parts.document_len().expect("length"), as_bytes.len());
    assert_eq!(parts.to_vec().expect("document"), as_bytes);
}

#[test]
fn large_values_read_back() {
    for elements in [255_usize, 256, 65_535, 70_000] {
        let list = vec![5_u8; elements];
        let bytes = round_trip_in(&list, LengthMode::U32);
        assert_eq!(bytes.len(), 14 + 2 + 8 + elements);
    }
    // Objects of many pairs, and of long strings.
    let map: BTreeMap<String, String> = (0..3000)
        .map(|index| (format!("key-{index:05}"), "v".repeat(index % 70)))
        .collect();
    round_trip_in(&map, LengthMode::U32);
    let nested: Vec<BTreeMap<String, Vec<Option<String>>>> = (0..40)
        .map(|outer| {
            (0..outer)
                .map(|inner| {
                    (
                        format!("{outer}-{inner}"),
                        vec![None, Some("x".repeat(inner * 7))],
                    )
                })
                .collect()
        })
        .collect();
    round_trip_in(&nested, LengthMode::U32);
    // Many structures of a kind, each an instance of the first.
    let pairs: Vec<Pair> = (0..5000).map(|index| pair(index as u8, "p")).collect();
    let bytes = round_trip_in(&pairs, LengthMode::U32);
    // The head, the list, the first with its keys, and 17 bytes for each of
    // the rest.
    assert_eq!(bytes.len(), 14 + 9 + 27 + 4999 * 17);
}

#[test]
fn a_tree_reads_and_writes_through_serde() {
    let value = everything();
    let tree = to_value(&value).expect("tree");
    assert_eq!(from_value::<Everything>(&tree).expect("value"), value);
    let Value::Object(object) = &tree else {
        panic!("a struct is an object");
    };
    assert_eq!(object.get("u16"), Some(&Value::Uint16(u16::MAX)));
    assert_eq!(object.get("absent"), Some(&Value::Null));
    assert_eq!(
        object.get("nested_present_absent"),
        Some(&Value::some(Value::Null))
    );
    // A list of like scalars reads back as a typed list.
    assert_eq!(
        object.get("numbers"),
        Some(&Value::typed_list(
            Type::Int32,
            vec![Value::Int32(-1), Value::Int32(0), Value::Int32(1)]
        ))
    );
    // A list a tree holds as elements is written as a typed list all the same.
    let listed = Document::dynamic(
        0,
        LengthMode::U16,
        Value::List(vec![Value::Uint8(1), Value::Uint8(2)]),
    );
    assert_eq!(
        listed.to_bytes().expect("bytes"),
        to_bytes(&vec![1_u8, 2], 0, LengthMode::U16).expect("bytes")
    );
    // Typed lists of other types, optional values among them, read back.
    let typed = Document::dynamic(
        1,
        LengthMode::U32,
        Value::Object(Object::new(vec![
            Field::new(
                "words",
                Value::typed_list(
                    Type::String,
                    vec![
                        Value::String("a".to_owned()),
                        Value::String("bc".to_owned()),
                    ],
                ),
            ),
            Field::new(
                "maybe",
                Value::typed_list(
                    Type::Optional(Box::new(Type::Uint16)),
                    vec![Value::Null, Value::some(Value::Uint16(5))],
                ),
            ),
            Field::new(
                "any",
                Value::typed_list(
                    Type::Any,
                    vec![Value::Uint8(1), Value::String("x".to_owned())],
                ),
            ),
            Field::new(
                "unknown",
                Value::Extension {
                    tag: 0x90,
                    data: vec![9, 9],
                },
            ),
        ])),
    );
    let bytes = typed.to_bytes().expect("bytes");
    assert_eq!(Document::from_bytes(&bytes).expect("tree"), typed);
    #[derive(Debug, PartialEq, Deserialize)]
    struct Typed {
        words: Vec<String>,
        maybe: Vec<Option<u16>>,
    }
    let expected = Typed {
        words: vec!["a".to_owned(), "bc".to_owned()],
        maybe: vec![None, Some(5)],
    };
    assert_eq!(from_bytes::<Typed>(&bytes).expect("decode"), expected);
    assert_eq!(
        chunked::<Typed>(&bytes, 3, DecodeOptions::default()).expect("decode chunks"),
        expected
    );
}

#[test]
fn views_cross_threads() {
    fn shared<T: Send + Sync>() {}
    shared::<DocumentView<'static>>();
    shared::<ElementView<'static>>();
    shared::<Document>();
}

#[test]
fn the_rendering_shows_a_document() {
    let value = Value::Object(Object::new(vec![
        Field::new("name", Value::String("a \"b\"".to_owned())),
        Field::new("id", Value::Id([0; 16])),
        Field::new("at", Value::Timestamp(0)),
        Field::new(
            "list",
            Value::List(vec![Value::Null, Value::some(Value::Boolean(true))]),
        ),
        Field::new("data", Value::Bytes(vec![0xAB, 0x01])),
        Field::new("empty", Value::List(Vec::new())),
    ]));
    let expected = concat!(
        "{\n",
        "  \"name\": \"a \\\"b\\\"\",\n",
        "  \"id\": id(00000000000000000000000000),\n",
        "  \"at\": timestamp(1970-01-01T00:00:00Z),\n",
        "  \"list\": [\n",
        "    null,\n",
        "    some(true),\n",
        "  ],\n",
        "  \"data\": bytes(ab01),\n",
        "  \"empty\": [],\n",
        "}"
    );
    assert_eq!(value_to_text(&value), expected);
    let bytes = Document::dynamic(2, LengthMode::U32, value)
        .to_bytes()
        .expect("bytes");
    let view = DocumentView::parse(&bytes).expect("view");
    assert_eq!(
        document_view_to_text(&view).expect("text"),
        format!("sobj version 2, content version 2\n{expected}\n")
    );
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Holder {
    title: String,
    pairs: Vec<Pair>,
    numbers: Vec<u32>,
    flag: bool,
    mixed: (u8, String),
}

fn holder() -> Holder {
    Holder {
        title: "t".to_owned(),
        pairs: vec![pair(1, "x"), pair(2, "y"), pair(3, "z")],
        numbers: vec![1, 2, 3],
        flag: true,
        mixed: (7, "m".to_owned()),
    }
}

#[test]
fn a_scalar_or_a_key_changes_and_every_other_byte_stays() {
    let options = DecodeOptions::default();
    for mode in [LengthMode::U16, LengthMode::U32, LengthMode::U64] {
        let bytes = to_bytes(&holder(), 1, mode).expect("encode");
        let read = |bytes: &[u8]| from_bytes::<Holder>(bytes).expect("decode");
        let differing = |changed: &[u8]| {
            assert_eq!(changed.len(), bytes.len());
            changed.iter().zip(&bytes).filter(|(a, b)| a != b).count()
        };

        // A value of the same size changes its own bytes and no others.
        let changed = replace_scalar(&bytes, &[2, 1], &Value::Uint32(99), options).expect("edit");
        assert_eq!(differing(&changed), 1);
        assert_eq!(read(&changed).numbers, [1, 99, 3]);
        let changed = replace_scalar(&bytes, &[3], &Value::Boolean(false), options).expect("edit");
        assert_eq!(differing(&changed), 1);
        assert!(!read(&changed).flag);
        let changed = replace_scalar(&bytes, &[4, 0], &Value::Uint8(8), options).expect("edit");
        assert_eq!(differing(&changed), 1);
        assert_eq!(read(&changed).mixed.0, 8);
        // The second pair is an instance; its first value is changed in it.
        let changed = replace_scalar(&bytes, &[1, 1, 0], &Value::Uint8(20), options).expect("edit");
        assert_eq!(differing(&changed), 1);
        assert_eq!(read(&changed).pairs[1], pair(20, "y"));

        // A value of another length moves what follows it: the instances
        // still find the structure they refer to.
        let longer = replace_scalar(
            &bytes,
            &[0],
            &Value::String("a longer title λ".to_owned()),
            options,
        )
        .expect("edit");
        assert_eq!(longer.len(), bytes.len() + "a longer title λ".len() - 1);
        let expected = Holder {
            title: "a longer title λ".to_owned(),
            ..holder()
        };
        assert_eq!(read(&longer), expected);
        assert_eq!(
            chunked::<Holder>(&longer, 3, options).expect("decode chunks"),
            expected
        );
        // Changing it back gives the document it was.
        assert_eq!(
            replace_scalar(&longer, &[0], &Value::String("t".to_owned()), options).expect("edit"),
            bytes
        );
        // A string inside an instance, between the structure and the
        // instance after it.
        let inside = replace_scalar(
            &bytes,
            &[1, 1, 1],
            &Value::String("why".to_owned()),
            options,
        )
        .expect("edit");
        assert_eq!(
            read(&inside).pairs,
            [pair(1, "x"), pair(2, "why"), pair(3, "z")]
        );
        assert_eq!(
            replace_scalar(&inside, &[1, 1, 1], &Value::String("y".to_owned()), options)
                .expect("edit"),
            bytes
        );

        // A key of a structure is renamed for its instances too.
        let renamed = rename_key(&bytes, &[1, 0], 1, "bee", options).expect("rename");
        #[derive(Debug, PartialEq, Deserialize)]
        struct Renamed {
            a: u8,
            bee: String,
        }
        #[derive(Debug, PartialEq, Deserialize)]
        struct RenamedHolder {
            pairs: Vec<Renamed>,
        }
        let pairs = from_bytes::<RenamedHolder>(&renamed).expect("decode").pairs;
        assert_eq!(pairs.len(), 3);
        assert_eq!(pairs[2].bee, "z");
        assert_eq!(
            rename_key(&renamed, &[1, 0], 1, "b", options).expect("rename"),
            bytes
        );
        let root = rename_key(&bytes, &[], 0, "heading", options).expect("rename");
        #[derive(Debug, PartialEq, Deserialize)]
        struct Headed {
            heading: String,
            numbers: Vec<u32>,
        }
        assert_eq!(
            from_bytes::<Headed>(&root).expect("decode"),
            Headed {
                heading: "t".to_owned(),
                numbers: vec![1, 2, 3],
            }
        );

        // What cannot be changed in place is refused, and so is a change
        // that makes the document invalid.
        assert_eq!(
            rename_key(&bytes, &[], 0, "flag", options),
            Err(Error::DuplicateKey("flag".to_owned()))
        );
        assert!(matches!(
            rename_key(&bytes, &[1, 1], 0, "other", options),
            Err(Error::Text(_))
        ));
        assert_eq!(
            replace_scalar(&bytes, &[2, 1], &Value::Uint64(99), options),
            Err(Error::TypeMismatch)
        );
        assert!(matches!(
            replace_scalar(&bytes, &[1], &Value::Uint8(1), options),
            Err(Error::Text(_))
        ));
        assert!(matches!(
            replace_scalar(&bytes, &[9], &Value::Uint8(1), options),
            Err(Error::Text(_))
        ));
        assert!(matches!(
            replace_scalar(&bytes, &[2, 3], &Value::Uint32(1), options),
            Err(Error::Text(_))
        ));

        // The children of a value are what a path counts.
        let view = DocumentView::parse(&bytes).expect("view");
        let root = view.root().expect("root");
        assert_eq!(root.child_count(), Some(5));
        let names: Vec<String> = root
            .children(1, 3)
            .expect("children")
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, ["pairs", "numbers", "flag"]);
        let (_, pairs) = root.children(1, 1).expect("children").remove(0);
        assert_eq!(pairs.child_count(), Some(3));
        let (name, third) = pairs.children(2, 9).expect("children").remove(0);
        assert_eq!(name, "[2]");
        let fields = third.children(0, 9).expect("children");
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[1].0, "b");
        assert!(matches!(fields[1].1, ElementView::String("z")));
        assert_eq!(fields[1].1.child_count(), None);
    }

    // Records and arrays: a field of a structure in an array.
    let records: Vec<Segment> = (1..=3).map(segment).collect();
    let parts =
        fixed_layout_records_document_parts(1, LengthMode::U32, &records, true).expect("parts");
    let document = parts.to_vec().expect("document");
    // The second structure's `to.y`, and the first of its weights.
    let changed = replace_scalar(&document, &[1, 2, 1], &Value::Int32(77), options).expect("edit");
    let weighted = replace_scalar(&changed, &[1, 3, 0], &Value::Float(9.5), options).expect("edit");
    let (words, range) = placed(&weighted, 0);
    let view = DocumentView::parse(&bytes_of(&words)[range]).expect("view");
    let read = view.fixed_layout_records::<Segment>().expect("records");
    assert_eq!(read[1].to.y, 77);
    assert_eq!(read[1].weights[0], 9.5);
    assert_eq!(read[0], records[0]);
    assert_eq!(read[2], records[2]);
    let root = view.root().expect("root");
    assert_eq!(root.child_count(), Some(3));
    let (_, second) = root.children(1, 1).expect("children").remove(0);
    let names: Vec<String> = second
        .children(0, 99)
        .expect("children")
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(
        names,
        ["id", "from", "to", "weights", "corners", "label", "length"]
    );

    // A value of another length would move the values of an aligned
    // document, and is refused there.
    let aligned = Document::dynamic(
        0,
        LengthMode::U32,
        Value::Object(Object::new(vec![
            Field::new("name", Value::String("n".to_owned())),
            Field::new("count", Value::Uint64(5)),
        ])),
    )
    .aligned()
    .to_bytes()
    .expect("encode");
    assert!(matches!(
        replace_scalar(&aligned, &[0], &Value::String("longer".to_owned()), options),
        Err(Error::Text(_))
    ));
    let same =
        replace_scalar(&aligned, &[0], &Value::String("m".to_owned()), options).expect("edit");
    assert_eq!(same.len(), aligned.len());
    let counted = replace_scalar(&same, &[1], &Value::Uint64(6), options).expect("edit");
    let Value::Object(object) = Document::from_bytes(&counted).expect("decode").root else {
        panic!("the root is an object");
    };
    assert_eq!(object.get("name"), Some(&Value::String("m".to_owned())));
    assert_eq!(object.get("count"), Some(&Value::Uint64(6)));
}
