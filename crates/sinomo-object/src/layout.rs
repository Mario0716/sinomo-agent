//! Layouts: the memory of a structure, described so that structures are
//! written and read as their bytes.

use std::sync::Arc;

use super::types::Type;
use super::{Error, Result};

/// The memory of a structure: its size, its alignment, and where each field
/// lies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub name: String,
    /// The size of one structure, its padding included.
    pub size: u64,
    /// The alignment a structure needs to be read in place; a power of two.
    pub alignment: u64,
    /// The fields in order of increasing offset.
    pub fields: Vec<LayoutField>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutField {
    pub name: String,
    pub ty: Type,
    /// Where the field begins, from the start of the structure.
    pub offset: u64,
}

impl LayoutField {
    pub fn new(name: impl Into<String>, ty: Type, offset: u64) -> Self {
        Self {
            name: name.into(),
            ty,
            offset,
        }
    }
}

impl Layout {
    /// A layout that is checked: see [`Layout::validate`].
    pub fn new(
        name: impl Into<String>,
        size: u64,
        alignment: u64,
        fields: Vec<LayoutField>,
    ) -> Result<Self> {
        let layout = Self {
            name: name.into(),
            size,
            alignment,
            fields,
        };
        layout.validate()?;
        Ok(layout)
    }

    /// Checks that the alignment is a power of two and that the fields have
    /// fixed sizes, lie inside the layout in increasing order and do not
    /// overlap.
    pub fn validate(&self) -> Result<()> {
        if !self.alignment.is_power_of_two() {
            return Err(Error::InvalidLayout("the alignment is not a power of two"));
        }
        let mut end = 0_u64;
        for (index, field) in self.fields.iter().enumerate() {
            let size = field
                .ty
                .fixed_size()
                .ok_or(Error::InvalidLayout("a field has no fixed size"))?;
            if field.offset < end {
                return Err(Error::InvalidLayout("fields overlap or are out of order"));
            }
            end = field.offset.checked_add(size).ok_or(Error::SizeOverflow)?;
            if end > self.size {
                return Err(Error::InvalidLayout("a field lies outside the layout"));
            }
            if self.fields[..index]
                .iter()
                .any(|earlier| earlier.name == field.name)
            {
                return Err(Error::DuplicateKey(field.name.clone()));
            }
        }
        Ok(())
    }

    pub fn field(&self, name: &str) -> Option<&LayoutField> {
        self.fields.iter().find(|field| field.name == name)
    }

    /// Whether every sequence of bytes of the layout's size is a structure of
    /// it, so that a block of structures needs no check beyond its length.
    pub(crate) fn any_bytes_are_values(&self) -> bool {
        self.fields
            .iter()
            .all(|field| field.ty.any_bytes_are_values())
    }
}

/// A value whose memory is its encoding: a number, an array of such values,
/// or a structure with a layout.
///
/// # Safety
///
/// The type returned by `layout_type` must describe the memory of `Self`
/// exactly: its size is `size_of::<Self>()`, and every sequence of initialized
/// bytes that the format accepts for it is a valid `Self`.
pub unsafe trait LayoutValue: Copy + Sized + 'static {
    fn layout_type() -> Type;
}

macro_rules! layout_numbers {
    ($($number:ty => $ty:ident,)*) => {
        $(
            // SAFETY: every bit pattern is a value of the number.
            unsafe impl LayoutValue for $number {
                fn layout_type() -> Type {
                    Type::$ty
                }
            }
        )*
    };
}

layout_numbers! {
    u8 => Uint8,
    i8 => Int8,
    u16 => Uint16,
    i16 => Int16,
    u32 => Uint32,
    i32 => Int32,
    u64 => Uint64,
    i64 => Int64,
    f32 => Float32,
    f64 => Float64,
}

// SAFETY: an array is its elements one after another, without padding.
unsafe impl<T: LayoutValue, const N: usize> LayoutValue for [T; N] {
    fn layout_type() -> Type {
        Type::InlineArray(Box::new(T::layout_type()), N as u64)
    }
}

/// A structure whose memory is its encoding, so that a slice of them is
/// written and read as an array without copying.
///
/// Implement it with [`fixed_layout_record!`](crate::fixed_layout_record),
/// which takes the fields' offsets from the compiler.
///
/// # Safety
///
/// Implementors must have a stable byte layout, normally `#[repr(C)]`, and
/// must not contain pointers, references, heap-owned fields, or any other
/// value whose in-memory representation is not its encoding. The layout must
/// name every field with its type and offset, and every byte of the structure,
/// padding included, must be initialized and deterministic when it is written.
/// Numeric fields are stored little endian.
pub unsafe trait FixedLayoutRecord: Copy + Sized + 'static {
    fn layout() -> Arc<Layout>;
}

/// Implements [`FixedLayoutRecord`] and [`LayoutValue`] for a `#[repr(C)]`
/// structure from its fields, whose offsets the compiler gives.
///
/// ```ignore
/// #[repr(C)]
/// #[derive(Clone, Copy)]
/// struct Extent {
///     offset: u64,
///     length: u32,
///     flags: [u16; 2],
/// }
/// fixed_layout_record!(unsafe impl for Extent as "extent" {
///     offset: u64,
///     length: u32,
///     flags: [u16; 2],
/// });
/// ```
///
/// # Safety
///
/// The `unsafe` in the invocation is the caller's promise that the structure
/// meets the requirements of [`FixedLayoutRecord`] and that every field is
/// listed with its own type.
#[macro_export]
macro_rules! fixed_layout_record {
    (unsafe impl for $ty:ty as $name:literal { $($field:ident : $field_ty:ty),* $(,)? }) => {
        unsafe impl $crate::FixedLayoutRecord for $ty {
            fn layout() -> ::std::sync::Arc<$crate::Layout> {
                static LAYOUT: ::std::sync::OnceLock<::std::sync::Arc<$crate::Layout>> =
                    ::std::sync::OnceLock::new();
                LAYOUT
                    .get_or_init(|| {
                        ::std::sync::Arc::new($crate::Layout {
                            name: ::std::string::String::from($name),
                            size: ::std::mem::size_of::<$ty>() as u64,
                            alignment: ::std::mem::align_of::<$ty>() as u64,
                            fields: ::std::vec![$($crate::LayoutField {
                                name: ::std::string::String::from(stringify!($field)),
                                ty: <$field_ty as $crate::LayoutValue>::layout_type(),
                                offset: ::std::mem::offset_of!($ty, $field) as u64,
                            }),*],
                        })
                    })
                    .clone()
            }
        }

        unsafe impl $crate::LayoutValue for $ty {
            fn layout_type() -> $crate::Type {
                $crate::Type::Record(<$ty as $crate::FixedLayoutRecord>::layout())
            }
        }
    };
}

fn ensure_fixed_layout_supported<T>() -> Result<()> {
    if cfg!(target_endian = "big") {
        return Err(Error::UnsupportedFixedLayoutEndian);
    }
    if std::mem::size_of::<T>() == 0 {
        return Err(Error::ZeroArrayElementSize);
    }
    Ok(())
}

/// The memory of `records`.
pub fn fixed_layout_record_bytes<T: FixedLayoutRecord>(records: &[T]) -> Result<&[u8]> {
    ensure_fixed_layout_supported::<T>()?;
    let byte_len = std::mem::size_of_val(records);
    // SAFETY: `FixedLayoutRecord` promises that every byte of `T` is
    // initialized and is the structure's encoding.
    Ok(unsafe { std::slice::from_raw_parts(records.as_ptr().cast::<u8>(), byte_len) })
}

/// The structures `bytes` are, when the bytes lie at an address of `T`'s
/// alignment. The caller has checked that the bytes are values of `T`'s
/// layout.
pub fn fixed_layout_records_from_bytes<T: FixedLayoutRecord>(bytes: &[u8]) -> Result<&[T]> {
    ensure_fixed_layout_supported::<T>()?;
    let record_size = std::mem::size_of::<T>();
    if !bytes.len().is_multiple_of(record_size) {
        return Err(Error::ArrayByteLengthMismatch);
    }
    let alignment = std::mem::align_of::<T>();
    if alignment > 1 && !(bytes.as_ptr() as usize).is_multiple_of(alignment) {
        return Err(Error::UnalignedFixedLayoutPayload { alignment });
    }
    // SAFETY: the length is a multiple of the structure's size, the address
    // has its alignment, and `FixedLayoutRecord` promises that initialized
    // bytes of that size which its layout accepts are a valid `T`.
    Ok(
        unsafe {
            std::slice::from_raw_parts(bytes.as_ptr().cast::<T>(), bytes.len() / record_size)
        },
    )
}
