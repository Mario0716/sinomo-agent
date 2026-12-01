use std::fmt::Write as _;

use crate::file_manager::{
    FILE_MANAGER_PREVIEW_MAX_BYTES, FILE_MANAGER_PREVIEW_MAX_LINES, FileManagerEntry,
    FileManagerPreview, FileManagerPreviewer, FileManagerRead, format_file_size,
};
use sinomo_runtime::object::text::type_to_text;
use sinomo_runtime::object::{DocumentView, ElementView, id_to_text, timestamp_to_text};

const SOBJ_PREVIEW_MAX_CONTAINER_ITEMS: usize = 32;
const SOBJ_PREVIEW_MAX_STRING_CHARS: usize = 200;
const SOBJ_PREVIEW_MAX_INLINE_BYTES: usize = 32;
const SOBJ_PREVIEW_MAX_DEPTH: usize = 8;

#[derive(Clone, Debug, Default)]
pub(crate) struct SobjFilePreviewer;

impl FileManagerPreviewer for SobjFilePreviewer {
    fn preview_file(
        &self,
        entry: &FileManagerEntry,
        read: &FileManagerRead,
    ) -> Option<FileManagerPreview> {
        if file_manager_entry_is_sobj(entry)
            || read.bytes.starts_with(sinomo_runtime::object::MAGIC)
        {
            Some(sobj_file_preview(entry, read))
        } else {
            None
        }
    }
}

fn file_manager_entry_is_sobj(entry: &FileManagerEntry) -> bool {
    entry
        .name
        .rsplit_once('.')
        .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("sobj"))
}

fn sobj_file_preview(entry: &FileManagerEntry, read: &FileManagerRead) -> FileManagerPreview {
    let title = format!("SOBJ {}", entry.name);
    if read.truncated && read.bytes.starts_with(sinomo_runtime::object::MAGIC) {
        let mut lines = vec![
            "SOBJ document".to_string(),
            "preview requires the complete document".to_string(),
            format!(
                "read limit: {}",
                format_file_size(FILE_MANAGER_PREVIEW_MAX_BYTES)
            ),
        ];
        if let Some(size) = entry.size {
            lines.push(format!("file size: {}", format_file_size(size)));
        }
        return FileManagerPreview::new(title, lines);
    }

    match DocumentView::parse(&read.bytes) {
        Ok(document) => FileManagerPreview::new(title, format_sobj_document_preview(&document)),
        Err(error) => FileManagerPreview::new(
            title,
            vec![
                "invalid SOBJ document".to_string(),
                format!("error: {error}"),
            ],
        ),
    }
}

fn format_sobj_document_preview(document: &DocumentView<'_>) -> Vec<String> {
    let header = document.header();
    let mut lines = SobjPreviewLines::default();
    lines.push("SOBJ document");
    lines.push(format!("format version: {}", header.format_version));
    lines.push(format!("content version: {}", header.content_version));
    lines.push(format!("length mode: {:?}", header.length_mode));
    lines.push(format!("aligned: {}", header.aligned));
    lines.push(format!(
        "document size: {}",
        format_file_size(header.document_length)
    ));
    match document.shared_definitions() {
        Some(shared) => lines.push(format!(
            "shared definitions: #{} ({} names, {} templates)",
            shared.id(),
            shared.names().len(),
            shared.templates().len()
        )),
        None => lines.push("shared definitions: none"),
    }
    lines.push("payload:");
    match document.root() {
        Ok(element) => write_sobj_element_preview(&mut lines, &element, 1, 0),
        Err(error) => lines.push(format!("  error: {error}")),
    }
    lines.finish()
}

fn write_sobj_element_preview(
    lines: &mut SobjPreviewLines,
    element: &ElementView<'_>,
    indent: usize,
    depth: usize,
) {
    if depth >= SOBJ_PREVIEW_MAX_DEPTH {
        lines.push(format!(
            "{}... nested value omitted",
            sobj_preview_indent(indent)
        ));
        return;
    }
    if let Some(value) = format_sobj_inline_element(element) {
        lines.push(format!("{}{}", sobj_preview_indent(indent), value));
        return;
    }

    match element {
        ElementView::Object(object) => {
            if object.is_empty() {
                lines.push(format!("{}{{}}", sobj_preview_indent(indent)));
                return;
            }
            lines.push(format!("{}{{", sobj_preview_indent(indent)));
            for field in object.fields().take(SOBJ_PREVIEW_MAX_CONTAINER_ITEMS) {
                if lines.is_full() {
                    lines.mark_truncated();
                    return;
                }
                let (key, value) = match field {
                    Ok(field) => field,
                    Err(error) => {
                        lines.push(format!("{}error: {error}", sobj_preview_indent(indent + 1)));
                        break;
                    }
                };
                let key = format!("{key:?}");
                if let Some(value) = format_sobj_inline_element(&value) {
                    lines.push(format!(
                        "{}{}: {}",
                        sobj_preview_indent(indent + 1),
                        key,
                        value
                    ));
                } else {
                    lines.push(format!("{}{}:", sobj_preview_indent(indent + 1), key));
                    write_sobj_element_preview(lines, &value, indent + 2, depth + 1);
                }
            }
            if object.len() > SOBJ_PREVIEW_MAX_CONTAINER_ITEMS as u64 {
                lines.push(format!(
                    "{}... {} more fields",
                    sobj_preview_indent(indent + 1),
                    object.len() - SOBJ_PREVIEW_MAX_CONTAINER_ITEMS as u64
                ));
            }
            lines.push(format!("{}}}", sobj_preview_indent(indent)));
        }
        ElementView::List(list) => {
            lines.push(match list.element_type() {
                Some(element_type) => format!(
                    "{}list<{}>[{}]",
                    sobj_preview_indent(indent),
                    type_to_text(element_type),
                    list.len()
                ),
                None => format!("{}list[{}]", sobj_preview_indent(indent), list.len()),
            });
            for (index, value) in list
                .values()
                .take(SOBJ_PREVIEW_MAX_CONTAINER_ITEMS)
                .enumerate()
            {
                if lines.is_full() {
                    lines.mark_truncated();
                    return;
                }
                let value = match value {
                    Ok(value) => value,
                    Err(error) => {
                        lines.push(format!("{}error: {error}", sobj_preview_indent(indent + 1)));
                        break;
                    }
                };
                if let Some(value) = format_sobj_inline_element(&value) {
                    lines.push(format!(
                        "{}[{index}]: {value}",
                        sobj_preview_indent(indent + 1)
                    ));
                } else {
                    lines.push(format!("{}[{index}]:", sobj_preview_indent(indent + 1)));
                    write_sobj_element_preview(lines, &value, indent + 2, depth + 1);
                }
            }
            if list.len() > SOBJ_PREVIEW_MAX_CONTAINER_ITEMS as u64 {
                lines.push(format!(
                    "{}... {} more values",
                    sobj_preview_indent(indent + 1),
                    list.len() - SOBJ_PREVIEW_MAX_CONTAINER_ITEMS as u64
                ));
            }
        }
        ElementView::Some(present) => {
            lines.push(format!("{}some:", sobj_preview_indent(indent)));
            match present.get() {
                Ok(value) => write_sobj_element_preview(lines, &value, indent + 1, depth + 1),
                Err(error) => {
                    lines.push(format!("{}error: {error}", sobj_preview_indent(indent + 1)))
                }
            }
        }
        ElementView::Record(record) => {
            let layout = record.layout().clone();
            lines.push(format!(
                "{}record<{}> {{",
                sobj_preview_indent(indent),
                layout.name
            ));
            for (field, value) in layout
                .fields
                .iter()
                .zip(record.fields())
                .take(SOBJ_PREVIEW_MAX_CONTAINER_ITEMS)
            {
                if lines.is_full() {
                    lines.mark_truncated();
                    return;
                }
                let key = format!("{:?}", field.name);
                match value {
                    Ok(value) => match format_sobj_inline_element(&value) {
                        Some(value) => lines.push(format!(
                            "{}{}: {}",
                            sobj_preview_indent(indent + 1),
                            key,
                            value
                        )),
                        None => {
                            lines.push(format!("{}{}:", sobj_preview_indent(indent + 1), key));
                            write_sobj_element_preview(lines, &value, indent + 2, depth + 1);
                        }
                    },
                    Err(error) => {
                        lines.push(format!("{}error: {error}", sobj_preview_indent(indent + 1)));
                        break;
                    }
                }
            }
            lines.push(format!("{}}}", sobj_preview_indent(indent)));
        }
        _ => lines.push(format!("{}{:?}", sobj_preview_indent(indent), element)),
    }
}

fn format_sobj_inline_element(element: &ElementView<'_>) -> Option<String> {
    match element {
        ElementView::Null => Some("null".to_string()),
        ElementView::Boolean(value) => Some(value.to_string()),
        ElementView::Uint8(value) => Some(value.to_string()),
        ElementView::Int8(value) => Some(value.to_string()),
        ElementView::Uint16(value) => Some(value.to_string()),
        ElementView::Int16(value) => Some(value.to_string()),
        ElementView::Uint32(value) => Some(value.to_string()),
        ElementView::Int32(value) => Some(value.to_string()),
        ElementView::Uint64(value) => Some(value.to_string()),
        ElementView::Int64(value) => Some(value.to_string()),
        ElementView::Float(value) => Some(value.to_string()),
        ElementView::Double(value) => Some(value.to_string()),
        ElementView::Id(value) => Some(format!("id({})", id_to_text(value))),
        ElementView::Timestamp(value) => Some(format!("timestamp({})", timestamp_to_text(*value))),
        ElementView::String(value) => Some(format_sobj_string_preview(value)),
        ElementView::Bytes(value) => Some(format_sobj_bytes_summary(value)),
        ElementView::Array(array) => Some(format!(
            "array<{}> dims={} element_size={} data={}",
            type_to_text(&array.element_type),
            format_sobj_dimensions(&array.dimensions),
            format_file_size(array.element_size),
            format_sobj_bytes_summary(array.data)
        )),
        ElementView::Some(present) => present
            .get()
            .ok()
            .and_then(|value| format_sobj_inline_element(&value))
            .map(|value| format!("some({value})")),
        ElementView::Extension(extension) => Some(format!(
            "extension#{:#04x}({})",
            extension.tag,
            format_file_size(extension.data.len() as u64)
        )),
        ElementView::Object(_) | ElementView::List(_) | ElementView::Record(_) => None,
    }
}

fn format_sobj_string_preview(value: &str) -> String {
    let char_count = value.chars().count();
    let truncated = char_count > SOBJ_PREVIEW_MAX_STRING_CHARS;
    let snippet = value
        .chars()
        .take(SOBJ_PREVIEW_MAX_STRING_CHARS)
        .collect::<String>();
    let suffix = if truncated { " ..." } else { "" };
    format!("string({char_count} chars): {snippet:?}{suffix}")
}

fn format_sobj_bytes_summary(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "bytes(0 B)".to_string();
    }

    let mut hex = String::new();
    for (index, byte) in bytes.iter().take(SOBJ_PREVIEW_MAX_INLINE_BYTES).enumerate() {
        if index > 0 {
            hex.push(' ');
        }
        let _ = write!(&mut hex, "{byte:02x}");
    }
    if bytes.len() > SOBJ_PREVIEW_MAX_INLINE_BYTES {
        hex.push_str(" ...");
    }
    format!("bytes({}): {hex}", format_file_size(bytes.len() as u64))
}

fn format_sobj_dimensions(dimensions: &[u64]) -> String {
    if dimensions.is_empty() {
        "[]".to_string()
    } else {
        dimensions
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join("x")
    }
}

fn sobj_preview_indent(indent: usize) -> String {
    "  ".repeat(indent)
}

#[derive(Default)]
struct SobjPreviewLines {
    lines: Vec<String>,
    truncated: bool,
}

impl SobjPreviewLines {
    fn push(&mut self, line: impl Into<String>) {
        if self.lines.len() < FILE_MANAGER_PREVIEW_MAX_LINES {
            self.lines.push(line.into());
        } else {
            self.truncated = true;
        }
    }

    fn is_full(&self) -> bool {
        self.lines.len() >= FILE_MANAGER_PREVIEW_MAX_LINES
    }

    fn mark_truncated(&mut self) {
        self.truncated = true;
    }

    fn finish(mut self) -> Vec<String> {
        if self.truncated {
            if self.lines.len() >= FILE_MANAGER_PREVIEW_MAX_LINES {
                self.lines.pop();
            }
            self.lines.push(format!(
                "... truncated after {FILE_MANAGER_PREVIEW_MAX_LINES} lines"
            ));
        }
        self.lines
    }
}
