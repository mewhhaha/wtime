//! Runtime representation of Component Model values ([`ComponentVal`]) and resource handles.

use crate::types::{ComponentError, ComponentResult, ResourceTypeId, ValType};

/// Runtime handle referencing an owned or borrowed resource instance in a [`crate::ResourceTable`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResourceHandle {
    /// Nominal resource type identity.
    pub type_id: ResourceTypeId,
    /// Underlying representation value (guest `rep` or host resource slot ID).
    pub rep: u32,
    /// Table handle ID when bound inside a [`crate::ResourceTable`] (non-zero when active).
    pub table_id: u32,
    /// `true` if this handle owns the resource (`own<R>`), `false` if borrowed (`borrow<R>`).
    pub owned: bool,
}

impl ResourceHandle {
    /// Creates an owned [`ResourceHandle`].
    pub const fn own(type_id: ResourceTypeId, rep: u32, table_id: u32) -> Self {
        Self {
            type_id,
            rep,
            table_id,
            owned: true,
        }
    }

    /// Creates a borrowed [`ResourceHandle`].
    pub const fn borrow(type_id: ResourceTypeId, rep: u32, table_id: u32) -> Self {
        Self {
            type_id,
            rep,
            table_id,
            owned: false,
        }
    }
}

/// High-level Component Model runtime value lifted from or lowered to core WebAssembly.
#[derive(Clone, Debug, PartialEq)]
pub enum ComponentVal {
    /// Boolean value (`bool`).
    Bool(bool),
    /// Signed 8-bit integer (`s8`).
    S8(i8),
    /// Unsigned 8-bit integer (`u8`).
    U8(u8),
    /// Signed 16-bit integer (`s16`).
    S16(i16),
    /// Unsigned 16-bit integer (`u16`).
    U16(u16),
    /// Signed 32-bit integer (`s32`).
    S32(i32),
    /// Unsigned 32-bit integer (`u32`).
    U32(u32),
    /// Signed 64-bit integer (`s64`).
    S64(i64),
    /// Unsigned 64-bit integer (`u64`).
    U64(u64),
    /// 32-bit IEEE 754 floating-point value (`f32`).
    F32(f32),
    /// 64-bit IEEE 754 floating-point value (`f64`).
    F64(f64),
    /// Unicode scalar value (`char`).
    Char(char),
    /// UTF-8 Unicode string (`string`).
    String(String),
    /// Homogeneous list (`list<T>`).
    List(Vec<ComponentVal>),
    /// Record value containing ordered `(field_name, value)` pairs.
    Record(Vec<(String, ComponentVal)>),
    /// Tuple value containing ordered elements.
    Tuple(Vec<ComponentVal>),
    /// Tagged variant value with case discriminant index, case name, and optional payload.
    Variant {
        /// Zero-based case discriminant index.
        discriminant: u32,
        /// Case name.
        name: String,
        /// Optional payload value.
        payload: Option<Box<ComponentVal>>,
    },
    /// Enumeration value with zero-based discriminant and case name.
    Enum {
        /// Zero-based case discriminant index.
        discriminant: u32,
        /// Case name.
        name: String,
    },
    /// Optional value (`option<T>`).
    Option(Option<Box<ComponentVal>>),
    /// Result value (`result<O, E>`).
    Result(Result<Option<Box<ComponentVal>>, Option<Box<ComponentVal>>>),
    /// Bitflags value stored as little-endian 32-bit words (bit `i` is in word `i / 32`, bit `i % 32`).
    Flags(Vec<u32>),
    /// Owned resource handle (`own<R>`).
    Own(ResourceHandle),
    /// Borrowed resource handle (`borrow<R>`).
    Borrow(ResourceHandle),
    /// Component Model Async future handle (`future` / `future<T>`).
    Future(u32),
    /// Component Model Async stream handle (`stream` / `stream<T>`).
    Stream(u32),
    /// Component Model Async opaque error context handle (`error-context`).
    ErrorContext(u32),
}

impl ComponentVal {
    /// Convenience constructor for a single-word `flags` value (up to 32 flags).
    pub fn flags_u32(bits: u32) -> Self {
        Self::Flags(vec![bits])
    }

    /// Convenience constructor for a `list<u8>` value from raw bytes.
    pub fn bytes(data: &[u8]) -> Self {
        Self::List(data.iter().copied().map(Self::U8).collect())
    }

    /// Extracts raw bytes if this value is a `list<u8>`.
    pub fn as_bytes(&self) -> ComponentResult<Vec<u8>> {
        let Self::List(items) = self else {
            return Err(ComponentError::canon("expected list<u8> value"));
        };
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            match item {
                Self::U8(b) => out.push(*b),
                _ => return Err(ComponentError::canon("expected u8 element in list<u8>")),
            }
        }
        Ok(out)
    }

    /// Convenience constructor for a `variant` value.
    pub fn variant(discriminant: u32, name: impl Into<String>, payload: Option<Self>) -> Self {
        Self::Variant {
            discriminant,
            name: name.into(),
            payload: payload.map(Box::new),
        }
    }

    /// Convenience constructor for an `enum` value.
    pub fn enum_val(discriminant: u32, name: impl Into<String>) -> Self {
        Self::Enum {
            discriminant,
            name: name.into(),
        }
    }

    /// Convenience constructor for `option::some(v)`.
    pub fn some(v: Self) -> Self {
        Self::Option(Some(Box::new(v)))
    }

    /// Convenience constructor for `option::none`.
    pub fn none() -> Self {
        Self::Option(None)
    }

    /// Convenience constructor for `result::ok(v)`.
    pub fn ok(v: Option<Self>) -> Self {
        Self::Result(Ok(v.map(Box::new)))
    }

    /// Convenience constructor for `result::err(e)`.
    pub fn err(e: Option<Self>) -> Self {
        Self::Result(Err(e.map(Box::new)))
    }

    /// Checks whether this runtime value conforms structurally to `ty`.
    pub fn matches_type(&self, ty: &ValType) -> bool {
        match (self, ty) {
            (Self::Bool(_), ValType::Bool)
            | (Self::S8(_), ValType::S8)
            | (Self::U8(_), ValType::U8)
            | (Self::S16(_), ValType::S16)
            | (Self::U16(_), ValType::U16)
            | (Self::S32(_), ValType::S32)
            | (Self::U32(_), ValType::U32)
            | (Self::S64(_), ValType::S64)
            | (Self::U64(_), ValType::U64)
            | (Self::F32(_), ValType::F32)
            | (Self::F64(_), ValType::F64)
            | (Self::Char(_), ValType::Char)
            | (Self::String(_), ValType::String) => true,
            (Self::List(items), ValType::List(elem)) => items.iter().all(|v| v.matches_type(elem)),
            (Self::Record(fields), ValType::Record(expected)) => {
                fields.len() == expected.len()
                    && fields
                        .iter()
                        .zip(expected)
                        .all(|((n1, v), (n2, t))| n1 == n2 && v.matches_type(t))
            }
            (Self::Tuple(elems), ValType::Tuple(expected)) => {
                elems.len() == expected.len()
                    && elems.iter().zip(expected).all(|(v, t)| v.matches_type(t))
            }
            (
                Self::Variant {
                    discriminant,
                    payload,
                    ..
                },
                ValType::Variant(cases),
            ) => cases.get(*discriminant as usize).is_some_and(|c| {
                match (payload.as_deref(), &c.ty) {
                    (None, None) => true,
                    (Some(v), Some(t)) => v.matches_type(t),
                    _ => false,
                }
            }),
            (Self::Enum { discriminant, .. }, ValType::Enum(cases)) => {
                (*discriminant as usize) < cases.len()
            }
            (Self::Option(None), ValType::Option(_)) => true,
            (Self::Option(Some(v)), ValType::Option(inner)) => v.matches_type(inner),
            (Self::Result(Ok(v)), ValType::Result { ok, .. }) => {
                match (v.as_deref(), ok.as_deref()) {
                    (None, None) => true,
                    (Some(val), Some(t)) => val.matches_type(t),
                    _ => false,
                }
            }
            (Self::Result(Err(v)), ValType::Result { err, .. }) => {
                match (v.as_deref(), err.as_deref()) {
                    (None, None) => true,
                    (Some(val), Some(t)) => val.matches_type(t),
                    _ => false,
                }
            }
            (Self::Flags(words), ValType::Flags(labels)) => {
                let needed = if labels.is_empty() {
                    0
                } else {
                    labels.len().div_ceil(32)
                };
                words.len() >= needed || (needed == 1 && words.is_empty())
            }
            (Self::Own(h), ValType::Own(id)) => h.owned && h.type_id == *id,
            (Self::Borrow(h), ValType::Borrow(id)) => h.type_id == *id,
            (Self::Future(_), ValType::Future(_))
            | (Self::Stream(_), ValType::Stream(_))
            | (Self::ErrorContext(_), ValType::ErrorContext) => true,
            _ => false,
        }
    }
}
