//! A text rendering of values, for people who inspect a document.
//!
//! The rendering is one way: it shows what a document holds and is not read
//! back.

use std::fmt::Write;

use super::id_text::{id_to_text, timestamp_to_text};
use super::types::Type;
use super::value::{Document, Value};
use super::view::{DocumentView, ElementView};
use super::{Result, tag};

/// The rendering of a value.
pub fn value_to_text(value: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, value, 0);
    out
}

/// The rendering of a document: its version, then its element.
pub fn document_to_text(document: &Document) -> String {
    let mut out = head(document.version_id);
    write_value(&mut out, &document.root, 0);
    out.push('\n');
    out
}

/// The first line of a rendered document: the format's version and the
/// application's version of the content.
fn head(content_version: u16) -> String {
    format!(
        "sobj version {}, content version {content_version}\n",
        crate::FORMAT_VERSION
    )
}

/// The rendering of a document read in place.
pub fn document_view_to_text(document: &DocumentView<'_>) -> Result<String> {
    let mut out = head(document.version_id());
    write_value(&mut out, &Value::from_view(&document.root()?)?, 0);
    out.push('\n');
    Ok(out)
}

/// The rendering of one element read in place.
pub fn element_view_to_text(element: &ElementView<'_>) -> Result<String> {
    Ok(value_to_text(&Value::from_view(element)?))
}

/// The name of a type, as the rendering of a typed list shows it.
pub fn type_to_text(ty: &Type) -> String {
    match ty {
        Type::Boolean => "boolean".to_owned(),
        Type::Uint8 => "uint8".to_owned(),
        Type::Int8 => "int8".to_owned(),
        Type::Uint16 => "uint16".to_owned(),
        Type::Int16 => "int16".to_owned(),
        Type::Uint32 => "uint32".to_owned(),
        Type::Int32 => "int32".to_owned(),
        Type::Uint64 => "uint64".to_owned(),
        Type::Int64 => "int64".to_owned(),
        Type::Float32 => "float32".to_owned(),
        Type::Float64 => "float64".to_owned(),
        Type::Id => "id".to_owned(),
        Type::Timestamp => "timestamp".to_owned(),
        Type::String => "string".to_owned(),
        Type::Bytes => "bytes".to_owned(),
        Type::Name => "name".to_owned(),
        Type::Optional(inner) => format!("optional<{}>", type_to_text(inner)),
        Type::Object => "object".to_owned(),
        Type::List => "list".to_owned(),
        Type::TypedList(inner) => format!("list<{}>", type_to_text(inner)),
        Type::Array(inner) => format!("array<{}>", type_to_text(inner)),
        Type::Record(layout) => format!("record<{}>", layout.name),
        Type::Any => "any".to_owned(),
        Type::FixedBytes(length) => format!("bytes<{length}>"),
        Type::InlineArray(inner, count) => format!("[{}; {count}]", type_to_text(inner)),
    }
}

fn indent(out: &mut String, depth: usize) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

fn write_string(out: &mut String, value: &str) {
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if control.is_control() => {
                let _ = write!(out, "\\u{{{:x}}}", control as u32);
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

fn write_hex(out: &mut String, bytes: &[u8]) {
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
}

fn write_items<T>(
    out: &mut String,
    items: &[T],
    depth: usize,
    mut item: impl FnMut(&mut String, &T, usize),
) {
    if items.is_empty() {
        out.push(']');
        return;
    }
    out.push('\n');
    for value in items {
        indent(out, depth + 1);
        item(out, value, depth + 1);
        out.push_str(",\n");
    }
    indent(out, depth);
    out.push(']');
}

fn write_value(out: &mut String, value: &Value, depth: usize) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Boolean(value) => {
            let _ = write!(out, "{value}");
        }
        Value::Uint8(value) => {
            let _ = write!(out, "uint8({value})");
        }
        Value::Int8(value) => {
            let _ = write!(out, "int8({value})");
        }
        Value::Uint16(value) => {
            let _ = write!(out, "uint16({value})");
        }
        Value::Int16(value) => {
            let _ = write!(out, "int16({value})");
        }
        Value::Uint32(value) => {
            let _ = write!(out, "uint32({value})");
        }
        Value::Int32(value) => {
            let _ = write!(out, "int32({value})");
        }
        Value::Uint64(value) => {
            let _ = write!(out, "uint64({value})");
        }
        Value::Int64(value) => {
            let _ = write!(out, "int64({value})");
        }
        Value::Float(value) => {
            let _ = write!(out, "float32({value:?})");
        }
        Value::Double(value) => {
            let _ = write!(out, "float64({value:?})");
        }
        Value::Id(value) => {
            let _ = write!(out, "id({})", id_to_text(value));
        }
        Value::Timestamp(value) => {
            let _ = write!(out, "timestamp({})", timestamp_to_text(*value));
        }
        Value::String(value) => write_string(out, value),
        Value::Bytes(value) => {
            out.push_str("bytes(");
            write_hex(out, value);
            out.push(')');
        }
        Value::Some(inner) => {
            out.push_str("some(");
            write_value(out, inner, depth);
            out.push(')');
        }
        Value::Object(object) => {
            if object.fields.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            for field in &object.fields {
                indent(out, depth + 1);
                write_string(out, &field.key);
                out.push_str(": ");
                write_value(out, &field.value, depth + 1);
                out.push_str(",\n");
            }
            indent(out, depth);
            out.push('}');
        }
        Value::List(values) => {
            out.push('[');
            write_items(out, values, depth, write_value);
        }
        Value::TypedList(list) => {
            let _ = write!(out, "list<{}>[", type_to_text(&list.element_type));
            write_items(out, &list.values, depth, write_value);
        }
        Value::Array(array) => {
            let _ = write!(
                out,
                "array<{}>{:?}(",
                type_to_text(&array.element_type),
                array.dimensions
            );
            write_hex(out, &array.data);
            out.push(')');
        }
        Value::Record(record) => {
            let _ = write!(out, "record<{}>(", record.layout.name);
            write_hex(out, &record.data);
            out.push(')');
        }
        Value::Extension { tag, data } => {
            debug_assert!(*tag >= tag::EXTENSION_FIRST);
            let _ = write!(out, "extension<0x{tag:02x}>(");
            write_hex(out, data);
            out.push(')');
        }
    }
}
