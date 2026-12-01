//! Reading of one source document: its JSON value for the projection, and the
//! type evidence of schema-owned payload leaves. Callers name declared paths;
//! this module never discovers or walks opaque user data.
use super::{MetadataBackendError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sinomo_core::object::{DecodeOptions, DocumentView, ElementView, document_header, id_to_text};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

const MAX_NESTING: usize = 64;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceRawDocument {
    #[serde(with = "serde_bytes")]
    pub(crate) bytes: Vec<u8>,
    pub(crate) row_pointer: String,
}
impl SourceRawDocument {
    pub(crate) fn row(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            row_pointer: String::new(),
        }
    }
    pub(crate) fn context(&self) -> Result<SourceDocumentContext<'_>> {
        SourceDocumentContext::new(&self.bytes, &self.row_pointer)
    }
}
/// Check and open one document. A record names its fields through the
/// metadata record definitions and must declare the current storage format;
/// every other document carries its names.
fn parse(bytes: &[u8]) -> Result<DocumentView<'_>> {
    let header = document_header(bytes).map_err(error)?;
    let options = if header.shared {
        sinomo_dfs::metadata_record_options()
    } else {
        DecodeOptions::default()
    };
    DocumentView::parse_with_options(bytes, options).map_err(error)
}
/// The JSON value of a source document.
///
/// An absent optional is null and a present one is its value. An id is its
/// 26-character text and a timestamp its RFC 3339 text in UTC, as the typed
/// rows write them for a format people read. Bytes are the list of their
/// numbers; [`SourceDocumentContext`] tells them from a list of numbers.
/// Objects, structures and variants are JSON objects, lists and arrays are
/// JSON arrays.
pub(crate) fn decode_original_document(bytes: &[u8]) -> Result<Value> {
    let document = parse(bytes)?;
    json(document.root().map_err(error)?, 0)
}
fn json(element: ElementView<'_>, depth: usize) -> Result<Value> {
    if depth > MAX_NESTING {
        return Err(error("source document nesting exceeds its bound"));
    }
    Ok(match element {
        ElementView::Null => Value::Null,
        ElementView::Boolean(value) => value.into(),
        ElementView::Uint8(value) => value.into(),
        ElementView::Int8(value) => value.into(),
        ElementView::Uint16(value) => value.into(),
        ElementView::Int16(value) => value.into(),
        ElementView::Uint32(value) => value.into(),
        ElementView::Int32(value) => value.into(),
        ElementView::Uint64(value) => value.into(),
        ElementView::Int64(value) => value.into(),
        // The exact number, as the typed rows write it into a JSON value.
        ElementView::Float(value) => value.into(),
        ElementView::Double(value) => value.into(),
        ElementView::Id(id) => id_to_text(&id).into(),
        ElementView::Timestamp(nanoseconds) => {
            OffsetDateTime::from_unix_timestamp_nanos(i128::from(nanoseconds))
                .map_err(error)?
                .format(&Rfc3339)
                .map_err(error)?
                .into()
        }
        ElementView::String(text) => text.into(),
        ElementView::Bytes(bytes) => bytes.iter().copied().map(Value::from).collect(),
        ElementView::Some(present) => json(present.get().map_err(error)?, depth + 1)?,
        ElementView::Object(object) => {
            let mut fields = serde_json::Map::new();
            for field in object.fields() {
                let (key, value) = field.map_err(error)?;
                fields.insert(key.to_owned(), json(value, depth + 1)?);
            }
            Value::Object(fields)
        }
        ElementView::List(list) => Value::Array(
            list.values()
                .map(|value| json(value.map_err(error)?, depth + 1))
                .collect::<Result<_>>()?,
        ),
        ElementView::Array(array) => Value::Array(
            (0..array.len())
                .map(|index| json(array.value(index).map_err(error)?, depth + 1))
                .collect::<Result<_>>()?,
        ),
        ElementView::Record(_) | ElementView::Extension(_) => {
            return Err(error("source document holds a value no source row writes"));
        }
    })
}
pub(crate) enum SourcePayloadWire {
    /// Actual SOBJ Bytes, rather than a numeric JSON list with the same values.
    CanonicalBytes(Vec<u8>),
    /// Original scalar/list/array/object JSON. Its logical value stays untouched.
    Json,
}
pub(crate) struct SourceDocumentContext<'a> {
    document: DocumentView<'a>,
    row_pointer: &'a str,
}
fn error(value: impl std::fmt::Display) -> MetadataBackendError {
    MetadataBackendError::Serde(format!("original source payload type: {value}"))
}
fn present(mut element: ElementView<'_>) -> Result<ElementView<'_>> {
    while let ElementView::Some(value) = element {
        element = value.get().map_err(error)?;
    }
    Ok(element)
}
fn segment(value: &str) -> Result<String> {
    let mut result = String::new();
    let mut characters = value.chars();
    while let Some(character) = characters.next() {
        if character != '~' {
            result.push(character);
            continue;
        }
        result.push(match characters.next() {
            Some('0') => '~',
            Some('1') => '/',
            _ => return Err(error("invalid declared JSON pointer escape")),
        });
    }
    Ok(result)
}
impl<'a> SourceDocumentContext<'a> {
    /// Parse once per bounded record, then resolve every declared leaf from the
    /// same original type view without repeated IO or whole-document parsing.
    pub(crate) fn new(bytes: &'a [u8], row_pointer: &'a str) -> Result<Self> {
        if bytes.len() > 64 * 1024 * 1024 + 32 {
            return Err(error("raw row document exceeds the source record bound"));
        }
        if !row_pointer.is_empty() && !row_pointer.starts_with('/') {
            return Err(error(
                "row pointer is not relative to the original document",
            ));
        }
        Ok(Self {
            document: parse(bytes)?,
            row_pointer,
        })
    }
    pub(crate) fn raw_payload_wire(
        &self,
        relative_json_pointer: &str,
    ) -> Result<SourcePayloadWire> {
        if !relative_json_pointer.is_empty() && !relative_json_pointer.starts_with('/') {
            return Err(error("payload pointer is not relative to its declared row"));
        }
        let pointer = format!("{}{}", self.row_pointer, relative_json_pointer);
        let mut value = self.document.root().map_err(error)?;
        for key in pointer.split('/').skip(1) {
            let key = segment(key)?;
            value = match present(value)? {
                ElementView::Object(object) => object
                    .get(&key)
                    .map_err(error)?
                    .ok_or_else(|| error("declared payload path is absent in original bytes"))?,
                ElementView::List(list) => {
                    let index: usize = key.parse().map_err(error)?;
                    if index.to_string() != key {
                        return Err(error("noncanonical source list index"));
                    }
                    list.values()
                        .nth(index)
                        .ok_or_else(|| error("declared source list index exceeds actual row"))?
                        .map_err(error)?
                }
                _ => {
                    return Err(error(
                        "declared payload path crosses a scalar or opaque leaf",
                    ));
                }
            };
        }
        Ok(match present(value)? {
            ElementView::Bytes(bytes) => {
                if bytes.len() > 64 * 1024 {
                    return Err(error("original module payload exceeds 64 KiB"));
                }
                SourcePayloadWire::CanonicalBytes(bytes.to_vec())
            }
            _ => SourcePayloadWire::Json,
        })
    }
}
#[cfg(test)]
pub(crate) fn raw_payload_wire(
    raw: &SourceRawDocument,
    relative_json_pointer: &str,
) -> Result<SourcePayloadWire> {
    raw.context()?.raw_payload_wire(relative_json_pointer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sinomo_core::object::{LengthMode, serde_ext};
    use std::collections::BTreeMap;

    #[derive(Serialize)]
    struct Metadata<'a> {
        schema_version: u32,
        #[serde(with = "serde_bytes")]
        payload: &'a [u8],
    }
    #[derive(Serialize)]
    struct Row<'a> {
        module_metadata: BTreeMap<&'a str, Metadata<'a>>,
    }
    #[test]
    fn actual_bytes_and_identical_numeric_json_list_keep_distinct_wire_kinds() {
        let encoded = serde_ext::to_bytes(
            &Row {
                module_metadata: BTreeMap::from([(
                    "owner/namespace",
                    Metadata {
                        schema_version: 1,
                        payload: b"null",
                    },
                )]),
            },
            1,
            LengthMode::U32,
        )
        .unwrap();
        let logical = serde_json::json!({"module_metadata":{"owner/namespace":{
            "schema_version":1,"payload":[110,117,108,108]}}});
        let numeric = serde_ext::to_bytes(&logical, 1, LengthMode::U32).unwrap();
        assert_eq!(
            decode_original_document(&encoded).unwrap(),
            decode_original_document(&numeric).unwrap()
        );
        let pointer = "/module_metadata/owner~1namespace/payload";
        assert!(
            matches!(raw_payload_wire(&SourceRawDocument::row(encoded),pointer).unwrap(),
            SourcePayloadWire::CanonicalBytes(bytes) if bytes==b"null")
        );
        assert!(matches!(
            raw_payload_wire(&SourceRawDocument::row(numeric), pointer).unwrap(),
            SourcePayloadWire::Json
        ));
    }
    #[test]
    fn source_envelope_row_pointer_and_declared_leaf_do_not_examine_opaque_children() {
        let value = serde_json::json!({"Table":{"op":{"type":"put-version","version":{
            "module_metadata":{"module":{"schema_version":1,"payload":{
                "metadata":{"payload":[123,125]},"namespace":"opaque user value"}}}}}}});
        let bytes = serde_ext::to_bytes(&value, 1, LengthMode::U32).unwrap();
        let raw = SourceRawDocument {
            bytes: bytes.clone(),
            row_pointer: "/Table/op".into(),
        };
        let context = raw.context().unwrap();
        assert!(matches!(
            context
                .raw_payload_wire("/version/module_metadata/module/payload")
                .unwrap(),
            SourcePayloadWire::Json
        ));
        assert_eq!(raw.bytes, bytes);
        assert!(
            context
                .raw_payload_wire("/version/module_metadata/absent/payload")
                .is_err()
        );
        assert!(
            context
                .raw_payload_wire("/version/module_metadata/module~2/payload")
                .is_err()
        );
    }
    #[derive(Serialize)]
    struct Stamped {
        id: sinomo_core::Id,
        #[serde(with = "sinomo_core::timestamp")]
        at: OffsetDateTime,
        #[serde(with = "sinomo_core::timestamp::option")]
        later: Option<OffsetDateTime>,
        absent: Option<u8>,
    }
    #[test]
    fn ids_and_timestamps_read_as_the_text_json_writes_for_the_same_row() {
        let row = Stamped {
            id: sinomo_core::Id::generate(),
            at: OffsetDateTime::from_unix_timestamp_nanos(1_785_542_400_123_000_000).unwrap(),
            later: Some(OffsetDateTime::UNIX_EPOCH),
            absent: None,
        };
        let bytes = serde_ext::to_bytes(&row, 1, LengthMode::U32).unwrap();
        assert_eq!(
            decode_original_document(&bytes).unwrap(),
            serde_json::to_value(&row).unwrap()
        );
    }
    #[test]
    fn a_record_is_read_with_the_record_definitions_and_another_format_is_refused() {
        let definitions = sinomo_dfs::metadata_record_definitions();
        let row = serde_json::json!({"sequence": 7, "shard_id": "users"});
        let record = serde_ext::to_bytes_with_definitions(
            &row,
            sinomo_dfs::METADATA_TABLE_SNAPSHOT_FORMAT_VERSION,
            LengthMode::U16,
            definitions,
        )
        .unwrap();
        assert_eq!(decode_original_document(&record).unwrap(), row);
        let earlier = serde_ext::to_bytes_with_definitions(
            &row,
            sinomo_dfs::METADATA_TABLE_SNAPSHOT_FORMAT_VERSION - 1,
            LengthMode::U16,
            definitions,
        )
        .unwrap();
        assert!(decode_original_document(&earlier).is_err());
        assert!(decode_original_document(b"SOBJ\x0d\x00\x04\x00").is_err());
    }
}
