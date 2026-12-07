//! WebAssembly Component Model type system, AST definitions, and typed errors.

use std::collections::BTreeMap;
use std::fmt;

use wtime_types::{
    FuncType as CoreFuncType, GlobalType, MemoryType, TableType, TagType, ValType as CoreValType,
};

/// High-level category of a [`ComponentError`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ComponentErrorKind {
    /// Malformed, truncated, or structurally invalid component binary encoding.
    Decode,
    /// Static validation failure (invalid index, type mismatch, duplicate name, or illegal option).
    Validation,
    /// DoS or configured safety limit exceeded (nesting depth, section count, string/list length).
    LimitExceeded,
    /// Link-time resolution failure (missing import, incompatible type, or duplicate definition).
    Link,
    /// Canonical ABI runtime trap (invalid UTF-8, invalid char, out-of-range discriminant, OOB, alignment).
    CanonicalAbi,
    /// Resource table violation (invalid handle, wrong resource type, dropping lent handle).
    Resource,
    /// WIT text lexing, parsing, or resolution error.
    WitParse,
    /// Underlying core WebAssembly runtime or trap error from `wtime-runtime`.
    Runtime,
}

/// Structured error returned by component decoding, validation, linking, WIT parsing, and execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComponentError {
    /// Category of the error.
    pub kind: ComponentErrorKind,
    /// Human-readable diagnostic message.
    pub message: String,
    /// Optional byte offset in a binary or character offset in WIT source text.
    pub offset: Option<usize>,
    /// Optional underlying [`wtime_runtime::Error`] when `kind == ComponentErrorKind::Runtime`.
    pub runtime_error: Option<wtime_runtime::Error>,
}

impl ComponentError {
    /// Creates a new error with the given category and message.
    pub fn new(kind: ComponentErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            offset: None,
            runtime_error: None,
        }
    }

    /// Creates a binary decoding error.
    pub fn decode(message: impl Into<String>) -> Self {
        Self::new(ComponentErrorKind::Decode, message)
    }

    /// Creates a validation error.
    pub fn validation(message: impl Into<String>) -> Self {
        Self::new(ComponentErrorKind::Validation, message)
    }

    /// Creates a DoS / resource limit error.
    pub fn limit(message: impl Into<String>) -> Self {
        Self::new(ComponentErrorKind::LimitExceeded, message)
    }

    /// Creates a linking error.
    pub fn link(message: impl Into<String>) -> Self {
        Self::new(ComponentErrorKind::Link, message)
    }

    /// Creates a Canonical ABI trap error.
    pub fn canon(message: impl Into<String>) -> Self {
        Self::new(ComponentErrorKind::CanonicalAbi, message)
    }

    /// Creates a resource handle lifecycle error.
    pub fn resource(message: impl Into<String>) -> Self {
        Self::new(ComponentErrorKind::Resource, message)
    }

    /// Creates a WIT parser error.
    pub fn wit(message: impl Into<String>) -> Self {
        Self::new(ComponentErrorKind::WitParse, message)
    }

    /// Attaches a source byte offset to this error.
    pub fn at(mut self, offset: usize) -> Self {
        self.offset = Some(offset);
        self
    }

    /// Converts this error into a [`wtime_runtime::Error`] suitable for propagating across core host calls.
    pub fn into_runtime_error(self) -> wtime_runtime::Error {
        if let Some(rt) = self.runtime_error {
            return rt;
        }
        match self.kind {
            ComponentErrorKind::CanonicalAbi | ComponentErrorKind::Resource => {
                wtime_runtime::Error::trap(wtime_runtime::TrapCode::Other, self.message)
            }
            ComponentErrorKind::LimitExceeded => {
                wtime_runtime::Error::new(wtime_runtime::ErrorKind::ResourceLimit, self.message)
            }
            ComponentErrorKind::Link => {
                wtime_runtime::Error::new(wtime_runtime::ErrorKind::Link, self.message)
            }
            ComponentErrorKind::Decode => {
                wtime_runtime::Error::new(wtime_runtime::ErrorKind::Decode, self.message)
            }
            ComponentErrorKind::Validation => {
                wtime_runtime::Error::new(wtime_runtime::ErrorKind::Validation, self.message)
            }
            ComponentErrorKind::WitParse | ComponentErrorKind::Runtime => {
                wtime_runtime::Error::new(wtime_runtime::ErrorKind::Host, self.message)
            }
        }
    }
}

impl From<wtime_runtime::Error> for ComponentError {
    fn from(err: wtime_runtime::Error) -> Self {
        Self {
            kind: ComponentErrorKind::Runtime,
            message: err.message.clone(),
            offset: err.offset,
            runtime_error: Some(err),
        }
    }
}

impl fmt::Display for ComponentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)?;
        if let Some(offset) = self.offset {
            write!(f, " at offset {offset}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ComponentError {}

/// Convenience `Result` alias using [`ComponentError`].
pub type ComponentResult<T> = std::result::Result<T, ComponentError>;

/// Safety and anti-DoS caps enforced during component decoding, validation, and Canonical ABI execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComponentLimits {
    /// Maximum nested component depth (default: `16`).
    pub max_nesting_depth: usize,
    /// Maximum total sections per component (default: `4096`).
    pub max_sections: usize,
    /// Maximum items in any single vector/section (default: `100_000`).
    pub max_items_per_section: usize,
    /// Maximum byte length of an identifier or string in binary or Canonical ABI (default: `16 MiB`).
    pub max_string_bytes: usize,
    /// Maximum element count of a Canonical ABI `list<T>` (default: `1_000_000`).
    pub max_list_elements: usize,
    /// Maximum total byte length of a single component binary (default: `64 MiB`).
    pub max_component_bytes: usize,
    /// Maximum structural nesting depth of component value types (default: `64`).
    pub max_type_depth: usize,
    /// Maximum live handles in a [`crate::ResourceTable`] (default: `65_536`).
    pub max_resource_handles: usize,
}

impl Default for ComponentLimits {
    fn default() -> Self {
        Self {
            max_nesting_depth: 16,
            max_sections: 4_096,
            max_items_per_section: 100_000,
            max_string_bytes: 16 * 1024 * 1024,
            max_list_elements: 1_000_000,
            max_component_bytes: 64 * 1024 * 1024,
            max_type_depth: 64,
            max_resource_handles: 65_536,
        }
    }
}

/// Unique nominal identifier for a Component Model resource type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ResourceTypeId(pub u32);

/// Primitive value types in the Component Model type system.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PrimitiveType {
    /// Boolean (`bool`, opcode `0x7f`).
    Bool,
    /// Signed 8-bit integer (`s8`, opcode `0x7e`).
    S8,
    /// Unsigned 8-bit integer (`u8`, opcode `0x7d`).
    U8,
    /// Signed 16-bit integer (`s16`, opcode `0x7c`).
    S16,
    /// Unsigned 16-bit integer (`u16`, opcode `0x7b`).
    U16,
    /// Signed 32-bit integer (`s32`, opcode `0x7a`).
    S32,
    /// Unsigned 32-bit integer (`u32`, opcode `0x79`).
    U32,
    /// Signed 64-bit integer (`s64`, opcode `0x78`).
    S64,
    /// Unsigned 64-bit integer (`u64`, opcode `0x77`).
    U64,
    /// 32-bit IEEE 754 float (`f32`, opcode `0x76`).
    F32,
    /// 64-bit IEEE 754 float (`f64`, opcode `0x75`).
    F64,
    /// Unicode scalar value (`char`, opcode `0x74`).
    Char,
    /// Unicode string (`string`, opcode `0x73`).
    String,
    /// Component Model Async opaque error context handle (`error-context`, opcode `0x64`).
    ErrorContext,
}

impl PrimitiveType {
    /// Decodes a primitive value type opcode (`0x73..=0x7f` and `0x64` for `error-context`).
    pub const fn from_opcode(byte: u8) -> Option<Self> {
        match byte {
            0x7f => Some(Self::Bool),
            0x7e => Some(Self::S8),
            0x7d => Some(Self::U8),
            0x7c => Some(Self::S16),
            0x7b => Some(Self::U16),
            0x7a => Some(Self::S32),
            0x79 => Some(Self::U32),
            0x78 => Some(Self::S64),
            0x77 => Some(Self::U64),
            0x76 => Some(Self::F32),
            0x75 => Some(Self::F64),
            0x74 => Some(Self::Char),
            0x73 => Some(Self::String),
            0x64 => Some(Self::ErrorContext),
            _ => None,
        }
    }

    /// Returns the Component Model binary opcode byte for this primitive type.
    pub const fn opcode(self) -> u8 {
        match self {
            Self::Bool => 0x7f,
            Self::S8 => 0x7e,
            Self::U8 => 0x7d,
            Self::S16 => 0x7c,
            Self::U16 => 0x7b,
            Self::S32 => 0x7a,
            Self::U32 => 0x79,
            Self::S64 => 0x78,
            Self::U64 => 0x77,
            Self::F32 => 0x76,
            Self::F64 => 0x75,
            Self::Char => 0x74,
            Self::String => 0x73,
            Self::ErrorContext => 0x64,
        }
    }
}

/// Raw Component Model value type reference used inside decoded binaries (before type resolution).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RawValType {
    /// Built-in primitive value type.
    Primitive(PrimitiveType),
    /// Index into the component's type index space.
    TypeIdx(u32),
}

/// A single case of a decoded `variant` type (before type resolution).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawVariantCase {
    /// Case label.
    pub name: String,
    /// Optional payload type.
    pub ty: Option<RawValType>,
    /// Optional refinement index from older component proposals.
    pub refines: Option<u32>,
}

/// A defined value type decoded from Section 7 (before type resolution).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RawDefinedType {
    /// Primitive type alias.
    Primitive(PrimitiveType),
    /// Record type (`0x72`) with named fields.
    Record(Vec<(String, RawValType)>),
    /// Variant type (`0x71`) with named cases and optional payloads.
    Variant(Vec<RawVariantCase>),
    /// List type (`0x70`).
    List(RawValType),
    /// Tuple type (`0x6f`).
    Tuple(Vec<RawValType>),
    /// Bitflags type (`0x6e`).
    Flags(Vec<String>),
    /// Enumeration type (`0x6d`).
    Enum(Vec<String>),
    /// Option type (`0x6b`).
    Option(RawValType),
    /// Result type (`0x6a`) with optional `ok` and `err` types.
    Result {
        /// Optional success payload type.
        ok: Option<RawValType>,
        /// Optional error payload type.
        err: Option<RawValType>,
    },
    /// Owned resource handle type (`0x69`) pointing at a resource `typeidx`.
    Own(u32),
    /// Borrowed resource handle type (`0x68`) pointing at a resource `typeidx`.
    Borrow(u32),
    /// Component Model Async `future` / `future<T>` type (`0x65`).
    Future(Option<RawValType>),
    /// Component Model Async `stream` / `stream<T>` type (`0x66`).
    Stream(Option<RawValType>),
    /// Component Model Async `error-context` type (`0x64`).
    ErrorContext,
}

/// Decoded component function type (`0x40` sync or `0x43` async) before type resolution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawFuncType {
    /// Named parameters in declaration order.
    pub params: Vec<(String, RawValType)>,
    /// Result shape (either anonymous single result or zero/named results).
    pub result: Option<RawValType>,
    /// Named multi-results when encoded via `0x01 vec(...)` with non-zero length.
    pub named_results: Vec<(String, RawValType)>,
    /// `true` for Component Model Async `async func` (`0x43`), `false` for sync `func` (`0x40`).
    pub is_async: bool,
}

/// Extern name discriminator and UTF-8 string (Section 5, 7, 10, 11).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ExternName {
    /// `false` for kebab-name (`0x00`), `true` for interface name (`0x01`, e.g. `wasi:io/streams@0.2.0`).
    pub is_interface: bool,
    /// UTF-8 external name string.
    pub name: String,
}

impl ExternName {
    /// Creates a plain kebab-case extern name (`0x00`).
    pub fn plain(name: impl Into<String>) -> Self {
        Self {
            is_interface: false,
            name: name.into(),
        }
    }

    /// Creates an interface extern name (`0x01`).
    pub fn interface(name: impl Into<String>) -> Self {
        Self {
            is_interface: true,
            name: name.into(),
        }
    }
}

/// Type bound used in `externdesc::Type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TypeBound {
    /// Equality bound to an existing type index (`0x00 idx`).
    Eq(u32),
    /// Subtype of abstract `resource` (`0x01`).
    SubResource,
}

/// External entity descriptor used in imports, exports, and component/instance types.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExternDesc {
    /// Core module (`0x00 0x11 core_typeidx`).
    CoreModule(u32),
    /// Component function (`0x01 typeidx`).
    Func(u32),
    /// Component value (`0x02 valtype`).
    Value(RawValType),
    /// Component type (`0x03 typebound`).
    Type(TypeBound),
    /// Nested component (`0x04 typeidx`).
    Component(u32),
    /// Component instance (`0x05 typeidx`).
    Instance(u32),
}

/// Core entity sort (`core:sort`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CoreSort {
    /// Core function (`0x00`).
    Func,
    /// Core table (`0x01`).
    Table,
    /// Core linear memory (`0x02`).
    Memory,
    /// Core global (`0x03`).
    Global,
    /// Core type (`0x10`).
    Type,
    /// Core module (`0x11`).
    Module,
    /// Core instance (`0x12`).
    Instance,
}

/// Component entity sort (`sort`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Sort {
    /// Core entity sort (`0x00 core:sort`).
    Core(CoreSort),
    /// Component function (`0x01`).
    Func,
    /// Component value (`0x02`).
    Value,
    /// Component type (`0x03`).
    Type,
    /// Nested component (`0x04`).
    Component,
    /// Component instance (`0x05`).
    Instance,
}

/// Core import/export descriptor inside a core module type (`0x50`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreExternDesc {
    /// Core function referencing a local core type index (`0x00`).
    Func(u32),
    /// Core table (`0x01`).
    Table(TableType),
    /// Core linear memory (`0x02`).
    Memory(MemoryType),
    /// Core global (`0x03`).
    Global(GlobalType),
    /// Core tag (`0x04`).
    Tag(TagType),
}

/// Declaration inside a core module type (`0x50`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreModuleDecl {
    /// Core import declaration (`0x00`).
    Import {
        /// Imported core module name.
        module: String,
        /// Imported core field name.
        name: String,
        /// Core import descriptor.
        desc: CoreExternDesc,
    },
    /// Core type declaration (`0x01`).
    Type(CoreType),
    /// Outer alias declaration (`0x02`).
    OuterAlias {
        /// Core sort being aliased.
        sort: CoreSort,
        /// Outer scope depth.
        count: u32,
        /// Index in outer scope.
        index: u32,
    },
    /// Core export declaration (`0x03`).
    Export {
        /// Exported core field name.
        name: String,
        /// Core export descriptor.
        desc: CoreExternDesc,
    },
}

/// Entry in Section 3 (Core Type section).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreType {
    /// Core function signature (`0x60`).
    Func(CoreFuncType),
    /// Core module type (`0x50`).
    Module(Vec<CoreModuleDecl>),
}

/// Alias definition in Section 6 (or inside component/instance type declarations).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Alias {
    /// Export of a component instance (`0x00`).
    InstanceExport {
        /// Target component sort.
        sort: Sort,
        /// Component instance index.
        instance: u32,
        /// Exported item name.
        name: String,
    },
    /// Export of a core instance (`0x01`).
    CoreInstanceExport {
        /// Target core sort.
        sort: CoreSort,
        /// Core instance index.
        instance: u32,
        /// Exported item name.
        name: String,
    },
    /// Reference to an entity in an enclosing scope (`0x02`).
    Outer {
        /// Entity sort.
        sort: Sort,
        /// Outer scope count (`0` = current scope, `1` = immediate enclosing scope).
        count: u32,
        /// Index within the target scope.
        index: u32,
    },
}

/// Declaration inside a component type (`0x41`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComponentTypeDecl {
    /// Core type (`0x00`).
    CoreType(CoreType),
    /// Component type (`0x01`).
    Type(RawComponentType),
    /// Alias (`0x02`).
    Alias(Alias),
    /// Import (`0x03`).
    Import {
        /// Import name.
        name: ExternName,
        /// Import descriptor.
        desc: ExternDesc,
    },
    /// Export (`0x04`).
    Export {
        /// Export name.
        name: ExternName,
        /// Export descriptor.
        desc: ExternDesc,
    },
}

/// Declaration inside an instance type (`0x42`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstanceTypeDecl {
    /// Core type (`0x00`).
    CoreType(CoreType),
    /// Component type (`0x01`).
    Type(RawComponentType),
    /// Alias (`0x02`).
    Alias(Alias),
    /// Export (`0x04`).
    Export {
        /// Export name.
        name: ExternName,
        /// Export descriptor.
        desc: ExternDesc,
    },
}

/// Raw entry in Section 7 (Component Type section) before instantiation/resolution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RawComponentType {
    /// Defined value type (primitive, record, variant, list, tuple, flags, enum, option, result, own, borrow).
    Defined(RawDefinedType),
    /// Component function type (`0x40`).
    Func(RawFuncType),
    /// Component type (`0x41`).
    Component(Vec<ComponentTypeDecl>),
    /// Instance type (`0x42`).
    Instance(Vec<InstanceTypeDecl>),
    /// Concrete resource type (`0x3f`) with core representation (`i32`) and optional destructor core func index.
    Resource {
        /// Core representation type (must be [`CoreValType::I32`]).
        rep: CoreValType,
        /// Optional core destructor function index (`(i32) -> ()`).
        dtor: Option<u32>,
    },
}

/// String encoding option for Canonical ABI lifting and lowering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum StringEncoding {
    /// Standard UTF-8 (`0x00`).
    #[default]
    Utf8,
    /// Little-endian UTF-16 code units (`0x01`).
    Utf16,
    /// Compact Latin-1 or tagged UTF-16 (`0x02`).
    Latin1Utf16,
}

/// Canonical ABI option parsed from Section 8.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CanonOpt {
    /// UTF-8 string encoding (`0x00`).
    Utf8,
    /// UTF-16 string encoding (`0x01`).
    Utf16,
    /// Latin-1 + UTF-16 string encoding (`0x02`).
    Latin1Utf16,
    /// Core linear memory index (`0x03`).
    Memory(u32),
    /// Core `cabi_realloc` function index (`0x04`).
    Realloc(u32),
    /// Core `post-return` cleanup function index (`0x05`, valid on sync `canon lift` only).
    PostReturn(u32),
    /// Component Model Async `async` canonical option (`0x06`).
    Async,
    /// Component Model Async `callback` core function index (`0x07`, valid on async `canon lift` only).
    Callback(u32),
}

/// Validated canonical options bundle for `canon lift`, `canon lower`, or async canonical built-ins.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CanonOptions {
    /// Selected string encoding (defaults to UTF-8).
    pub encoding: StringEncoding,
    /// Optional core linear memory index.
    pub memory: Option<u32>,
    /// Optional core `cabi_realloc` function index.
    pub realloc: Option<u32>,
    /// Optional core `post-return` function index (only valid on sync `canon lift`).
    pub post_return: Option<u32>,
    /// `true` when the `async` canonical option (`0x06`) is present.
    pub is_async: bool,
    /// Optional core `callback` function index (`0x07`, requires `is_async == true` on `canon lift`).
    pub callback: Option<u32>,
}

/// Entry in Section 8 (Canonical section).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CanonFunc {
    /// `canon lift` (`0x00 0x00`): lifts a core function into a component function.
    Lift {
        /// Core function index to wrap.
        core_func: u32,
        /// Raw canonical options.
        options: Vec<CanonOpt>,
        /// Component function type index.
        func_type: u32,
    },
    /// `canon lower` (`0x01 0x00`): lowers a component function into a core function.
    Lower {
        /// Component function index to wrap.
        func: u32,
        /// Raw canonical options.
        options: Vec<CanonOpt>,
    },
    /// `canon resource.new` (`0x02`): allocates a new `own<R>` handle from core `rep: i32`.
    ResourceNew {
        /// Component type index referring to a locally-defined resource.
        resource_type: u32,
    },
    /// `canon resource.drop` (`0x03`): drops an `own<R>` or `borrow<R>` handle.
    ResourceDrop {
        /// Component type index referring to a resource.
        resource_type: u32,
    },
    /// `canon resource.rep` (`0x04`): extracts the core `rep: i32` from a handle of a locally-defined resource.
    ResourceRep {
        /// Component type index referring to a locally-defined resource.
        resource_type: u32,
    },
    /// `canon task.cancel` (`0x05`): acknowledges cancellation of the active async task (`() -> ()`).
    TaskCancel,
    /// `canon subtask.cancel` (`0x06 <async>`): requests cancellation of a subtask (`(param i32) (result i32)`).
    SubtaskCancel {
        /// `true` if cancellation may complete asynchronously.
        is_async: bool,
    },
    /// `canon task.return` (`0x09 <resultlist> <canonopt*>`): returns results from an async lifted task.
    TaskReturn {
        /// Optional anonymous single return value type (`0x00 <valtype>`).
        result: Option<RawValType>,
        /// Named multi-results when encoded via `0x01 vec(...)`.
        named_results: Vec<(String, RawValType)>,
        /// Raw canonical options (string encoding and optional linear memory).
        options: Vec<CanonOpt>,
    },
    /// `canon context.get` (`0x0a <valtype> <slot>`): reads task-local storage slot (`() -> (valtype)`).
    ContextGet {
        /// Core value type of the task-local slot (`i32`).
        ty: CoreValType,
        /// Task-local slot index (`0` or `1`).
        slot: u32,
    },
    /// `canon context.set` (`0x0b <valtype> <slot>`): writes task-local storage slot (`(param valtype)`).
    ContextSet {
        /// Core value type of the task-local slot (`i32`).
        ty: CoreValType,
        /// Task-local slot index (`0` or `1`).
        slot: u32,
    },
    /// `canon thread.yield` (`0x0c 0x00`): yields control cooperatively (`() -> (i32)`).
    ThreadYield,
    /// `canon subtask.drop` (`0x0d`): drops a completed or cancelled subtask handle (`(param i32)`).
    SubtaskDrop,
    /// `canon stream.new` (`0x0e <typeidx>`): creates a `(readable, writable)` stream pair (`(result i64)`).
    StreamNew {
        /// Component type index referring to a `stream` defined type.
        ty: u32,
    },
    /// `canon stream.read` (`0x0f <typeidx> <canonopt*>`): reads items from a stream (`(param i32 i32 i32) (result i32)`).
    StreamRead {
        /// Component type index referring to a `stream` defined type.
        ty: u32,
        /// Raw canonical options.
        options: Vec<CanonOpt>,
    },
    /// `canon stream.write` (`0x10 <typeidx> <canonopt*>`): writes items to a stream (`(param i32 i32 i32) (result i32)`).
    StreamWrite {
        /// Component type index referring to a `stream` defined type.
        ty: u32,
        /// Raw canonical options.
        options: Vec<CanonOpt>,
    },
    /// `canon stream.cancel-read` (`0x11 <typeidx> <async>`): cancels a pending stream read (`(param i32) (result i32)`).
    StreamCancelRead {
        /// Component type index referring to a `stream` defined type.
        ty: u32,
        /// `true` if cancellation may complete asynchronously.
        is_async: bool,
    },
    /// `canon stream.cancel-write` (`0x12 <typeidx> <async>`): cancels a pending stream write (`(param i32) (result i32)`).
    StreamCancelWrite {
        /// Component type index referring to a `stream` defined type.
        ty: u32,
        /// `true` if cancellation may complete asynchronously.
        is_async: bool,
    },
    /// `canon stream.drop-readable` (`0x13 <typeidx>`): drops the readable end of a stream (`(param i32)`).
    StreamDropReadable {
        /// Component type index referring to a `stream` defined type.
        ty: u32,
    },
    /// `canon stream.drop-writable` (`0x14 <typeidx>`): drops the writable end of a stream (`(param i32)`).
    StreamDropWritable {
        /// Component type index referring to a `stream` defined type.
        ty: u32,
    },
    /// `canon future.new` (`0x15 <typeidx>`): creates a `(readable, writable)` future pair (`(result i64)`).
    FutureNew {
        /// Component type index referring to a `future` defined type.
        ty: u32,
    },
    /// `canon future.read` (`0x16 <typeidx> <canonopt*>`): reads a value from a future (`(param i32 i32) (result i32)`).
    FutureRead {
        /// Component type index referring to a `future` defined type.
        ty: u32,
        /// Raw canonical options.
        options: Vec<CanonOpt>,
    },
    /// `canon future.write` (`0x17 <typeidx> <canonopt*>`): writes a value to a future (`(param i32 i32) (result i32)`).
    FutureWrite {
        /// Component type index referring to a `future` defined type.
        ty: u32,
        /// Raw canonical options.
        options: Vec<CanonOpt>,
    },
    /// `canon future.cancel-read` (`0x18 <typeidx> <async>`): cancels a pending future read (`(param i32) (result i32)`).
    FutureCancelRead {
        /// Component type index referring to a `future` defined type.
        ty: u32,
        /// `true` if cancellation may complete asynchronously.
        is_async: bool,
    },
    /// `canon future.cancel-write` (`0x19 <typeidx> <async>`): cancels a pending future write (`(param i32) (result i32)`).
    FutureCancelWrite {
        /// Component type index referring to a `future` defined type.
        ty: u32,
        /// `true` if cancellation may complete asynchronously.
        is_async: bool,
    },
    /// `canon future.drop-readable` (`0x1a <typeidx>`): drops the readable end of a future (`(param i32)`).
    FutureDropReadable {
        /// Component type index referring to a `future` defined type.
        ty: u32,
    },
    /// `canon future.drop-writable` (`0x1b <typeidx>`): drops the writable end of a future (`(param i32)`).
    FutureDropWritable {
        /// Component type index referring to a `future` defined type.
        ty: u32,
    },
    /// `canon error-context.new` (`0x1c <canonopt*>`): allocates a new error context (`(param i32 i32) (result i32)`).
    ErrorContextNew {
        /// Raw canonical options (string encoding and linear memory).
        options: Vec<CanonOpt>,
    },
    /// `canon error-context.debug-message` (`0x1d <canonopt*>`): lifts error context debug string (`(param i32 i32)`).
    ErrorContextDebugMessage {
        /// Raw canonical options (string encoding, linear memory, and realloc).
        options: Vec<CanonOpt>,
    },
    /// `canon error-context.drop` (`0x1e`): drops an error context handle (`(param i32)`).
    ErrorContextDrop,
    /// `canon waitable-set.new` (`0x1f`): allocates a new waitable set (`(result i32)`).
    WaitableSetNew,
    /// `canon waitable-set.wait` (`0x20 0x00 <memidx>`): blocks for an event (`(param i32 i32) (result i32)`).
    WaitableSetWait {
        /// Core linear memory index for writing the 8-byte event payload.
        memory: u32,
    },
    /// `canon waitable-set.poll` (`0x21 0x00 <memidx>`): non-blocking event poll (`(param i32 i32) (result i32)`).
    WaitableSetPoll {
        /// Core linear memory index for writing the 8-byte event payload.
        memory: u32,
    },
    /// `canon waitable-set.drop` (`0x22`): drops an empty waitable set (`(param i32)`).
    WaitableSetDrop,
    /// `canon waitable.join` (`0x23`): joins or detaches a waitable handle in a waitable set (`(param i32 i32)`).
    WaitableJoin,
    /// `canon backpressure.inc` (`0x24`): increments component instance backpressure counter (`() -> ()`).
    BackpressureInc,
    /// `canon backpressure.dec` (`0x25`): decrements component instance backpressure counter (`() -> ()`).
    BackpressureDec,
}

/// Entry in Section 2 (Core Instance section).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreInstanceExpr {
    /// Instantiate a core module with named core instance arguments (`0x00`).
    Instantiate {
        /// Core module index.
        module: u32,
        /// `(import_module_name, core_instance_idx)` arguments.
        args: Vec<(String, u32)>,
    },
    /// Synthesize a core instance bag from inline core exports (`0x01`).
    FromExports(Vec<(String, CoreSort, u32)>),
}

/// Entry in Section 5 (Component Instance section).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstanceExpr {
    /// Instantiate a nested component with named component arguments (`0x00`).
    Instantiate {
        /// Nested component index.
        component: u32,
        /// `(import_name, sort, index)` arguments.
        args: Vec<(String, Sort, u32)>,
    },
    /// Synthesize a component instance from inline exports (`0x01`).
    FromExports(Vec<(ExternName, Sort, u32)>),
}

/// Entry in Section 9 (Start section).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartSection {
    /// Component function index to invoke during instantiation.
    pub func: u32,
    /// Value indices passed as arguments.
    pub args: Vec<u32>,
    /// Number of value results introduced into the value index space.
    pub results: u32,
}

/// Entry in Section 10 (Import section).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Import {
    /// External import name.
    pub name: ExternName,
    /// External entity descriptor.
    pub desc: ExternDesc,
}

/// Entry in Section 11 (Export section).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Export {
    /// External export name.
    pub name: ExternName,
    /// Sort of the exported item.
    pub sort: Sort,
    /// Index of the exported item in the corresponding index space.
    pub index: u32,
    /// Optional ascribed external descriptor.
    pub desc: Option<ExternDesc>,
}

// -----------------------------------------------------------------------------
// Resolved Component Model Type System (shared by Canonical ABI, Linker, and WIT)
// -----------------------------------------------------------------------------

/// Resolved Component Model value type used by the Canonical ABI, Linker, and WIT AST.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ValType {
    /// Boolean (`bool`).
    Bool,
    /// Signed 8-bit integer (`s8`).
    S8,
    /// Unsigned 8-bit integer (`u8`).
    U8,
    /// Signed 16-bit integer (`s16`).
    S16,
    /// Unsigned 16-bit integer (`u16`).
    U16,
    /// Signed 32-bit integer (`s32`).
    S32,
    /// Unsigned 32-bit integer (`u32`).
    U32,
    /// Signed 64-bit integer (`s64`).
    S64,
    /// Unsigned 64-bit integer (`u64`).
    U64,
    /// 32-bit IEEE 754 float (`f32`).
    F32,
    /// 64-bit IEEE 754 float (`f64`).
    F64,
    /// Unicode scalar value (`char`).
    Char,
    /// Unicode string (`string`).
    String,
    /// Record with ordered named fields.
    Record(Vec<(String, ValType)>),
    /// Tagged union variant with ordered named cases and optional payloads.
    Variant(Vec<VariantCase>),
    /// Homogeneous dynamic-length list (`list<T>`).
    List(Box<ValType>),
    /// Fixed-length heterogeneous tuple (`tuple<...>`).
    Tuple(Vec<ValType>),
    /// Bitflags with ordered flag names.
    Flags(Vec<String>),
    /// Fieldless enumeration with ordered case names.
    Enum(Vec<String>),
    /// Optional value (`option<T>`).
    Option(Box<ValType>),
    /// Success-or-error value (`result<O, E>`).
    Result {
        /// Optional success payload type.
        ok: Option<Box<ValType>>,
        /// Optional error payload type.
        err: Option<Box<ValType>>,
    },
    /// Owned handle to a nominal resource (`own<R>`).
    Own(ResourceTypeId),
    /// Borrowed handle to a nominal resource (`borrow<R>`).
    Borrow(ResourceTypeId),
    /// Component Model Async single-shot future handle (`future` / `future<T>`).
    Future(Option<Box<ValType>>),
    /// Component Model Async typed stream handle (`stream` / `stream<T>`).
    Stream(Option<Box<ValType>>),
    /// Component Model Async opaque error context handle (`error-context`).
    ErrorContext,
}

impl ValType {
    /// Converts a [`PrimitiveType`] into a resolved [`ValType`].
    pub const fn from_primitive(p: PrimitiveType) -> Self {
        match p {
            PrimitiveType::Bool => Self::Bool,
            PrimitiveType::S8 => Self::S8,
            PrimitiveType::U8 => Self::U8,
            PrimitiveType::S16 => Self::S16,
            PrimitiveType::U16 => Self::U16,
            PrimitiveType::S32 => Self::S32,
            PrimitiveType::U32 => Self::U32,
            PrimitiveType::S64 => Self::S64,
            PrimitiveType::U64 => Self::U64,
            PrimitiveType::F32 => Self::F32,
            PrimitiveType::F64 => Self::F64,
            PrimitiveType::Char => Self::Char,
            PrimitiveType::String => Self::String,
            PrimitiveType::ErrorContext => Self::ErrorContext,
        }
    }

    /// Convenience constructor for `list<T>`.
    pub fn list(elem: ValType) -> Self {
        Self::List(Box::new(elem))
    }

    /// Convenience constructor for `option<T>`.
    pub fn option(inner: ValType) -> Self {
        Self::Option(Box::new(inner))
    }

    /// Convenience constructor for `result<ok, err>`.
    pub fn result(ok: Option<ValType>, err: Option<ValType>) -> Self {
        Self::Result {
            ok: ok.map(Box::new),
            err: err.map(Box::new),
        }
    }

    /// Convenience constructor for `future` (`None`) or `future<T>` (`Some(T)`).
    pub fn future(inner: Option<ValType>) -> Self {
        Self::Future(inner.map(Box::new))
    }

    /// Convenience constructor for `stream` (`None`) or `stream<T>` (`Some(T)`).
    pub fn stream(inner: Option<ValType>) -> Self {
        Self::Stream(inner.map(Box::new))
    }

    /// Returns `true` if this value type transitively contains any `borrow<R>` handle.
    pub fn contains_borrow(&self) -> bool {
        match self {
            Self::Borrow(_) => true,
            Self::Record(fields) => fields.iter().any(|(_, ty)| ty.contains_borrow()),
            Self::Variant(cases) => cases
                .iter()
                .any(|c| c.ty.as_ref().is_some_and(Self::contains_borrow)),
            Self::List(elem) | Self::Option(elem) => elem.contains_borrow(),
            Self::Tuple(elems) => elems.iter().any(Self::contains_borrow),
            Self::Result { ok, err } => {
                ok.as_deref().is_some_and(Self::contains_borrow)
                    || err.as_deref().is_some_and(Self::contains_borrow)
            }
            Self::Future(inner) | Self::Stream(inner) => {
                inner.as_deref().is_some_and(Self::contains_borrow)
            }
            Self::Bool
            | Self::S8
            | Self::U8
            | Self::S16
            | Self::U16
            | Self::S32
            | Self::U32
            | Self::S64
            | Self::U64
            | Self::F32
            | Self::F64
            | Self::Char
            | Self::String
            | Self::Flags(_)
            | Self::Enum(_)
            | Self::Own(_)
            | Self::ErrorContext => false,
        }
    }

    /// Returns `true` if this value type transitively contains a linear-memory pointer
    /// (`string` or `list<T>`), requiring `memory`/`realloc` during Canonical ABI lifting/lowering.
    pub fn contains_ptr(&self) -> bool {
        match self {
            Self::String | Self::List(_) => true,
            Self::Record(fields) => fields.iter().any(|(_, ty)| ty.contains_ptr()),
            Self::Variant(cases) => cases
                .iter()
                .any(|c| c.ty.as_ref().is_some_and(Self::contains_ptr)),
            Self::Tuple(elems) => elems.iter().any(Self::contains_ptr),
            Self::Option(inner) => inner.contains_ptr(),
            Self::Result { ok, err } => {
                ok.as_deref().is_some_and(Self::contains_ptr)
                    || err.as_deref().is_some_and(Self::contains_ptr)
            }
            Self::Bool
            | Self::S8
            | Self::U8
            | Self::S16
            | Self::U16
            | Self::S32
            | Self::U32
            | Self::S64
            | Self::U64
            | Self::F32
            | Self::F64
            | Self::Char
            | Self::Flags(_)
            | Self::Enum(_)
            | Self::Own(_)
            | Self::Borrow(_)
            | Self::Future(_)
            | Self::Stream(_)
            | Self::ErrorContext => false,
        }
    }
}

/// A single case of a resolved [`ValType::Variant`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct VariantCase {
    /// Case label.
    pub name: String,
    /// Optional payload type.
    pub ty: Option<ValType>,
}

/// Resolved Component Model function signature.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ComponentFuncType {
    /// Ordered `(name, type)` parameters.
    pub params: Vec<(String, ValType)>,
    /// Optional return type (`None` for void functions).
    pub result: Option<ValType>,
    /// `true` for Component Model Async `async func`, `false` for synchronous `func`.
    pub is_async: bool,
}

impl ComponentFuncType {
    /// Creates a synchronous resolved function signature from parameters and an optional return type.
    pub fn new(params: Vec<(String, ValType)>, result: Option<ValType>) -> Self {
        Self {
            params,
            result,
            is_async: false,
        }
    }

    /// Creates an asynchronous resolved function signature (`async func`) from parameters and an
    /// optional return type.
    pub fn new_async(params: Vec<(String, ValType)>, result: Option<ValType>) -> Self {
        Self {
            params,
            result,
            is_async: true,
        }
    }

    /// Sets whether this function signature is asynchronous (`async func`).
    pub fn with_async(mut self, is_async: bool) -> Self {
        self.is_async = is_async;
        self
    }
}

/// Resolved Component Model instance type (interface signature).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InstanceType {
    /// Named exported types (including resource types).
    pub types: BTreeMap<String, ComponentType>,
    /// Named exported functions.
    pub funcs: BTreeMap<String, ComponentFuncType>,
    /// Named nested exported instances.
    pub instances: BTreeMap<String, InstanceType>,
}

/// Resolved top-level Component Model type (shared across binary resolution and WIT parsing).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComponentType {
    /// Value type (`record`, `variant`, `list`, `string`, primitives, `own`, `borrow`, etc.).
    Val(ValType),
    /// Function type.
    Func(ComponentFuncType),
    /// Instance / interface type.
    Instance(InstanceType),
    /// Nominal resource type.
    Resource(ResourceTypeId),
    /// Component (world) type with named imports and exports.
    Component {
        /// Named imports.
        imports: BTreeMap<String, ComponentType>,
        /// Named exports.
        exports: BTreeMap<String, ComponentType>,
    },
}
