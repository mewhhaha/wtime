#![forbid(unsafe_code)]
#![warn(missing_docs)]
//! Standalone `#![forbid(unsafe_code)]`, zero-external-dependency WebAssembly Component Model
//! and WASI Preview 2 (`0.2.0`) implementation targeting [`wtime_runtime`].
//!
//! `wtime-component` provides:
//! - **Binary decoding & static validation** ([`binary`]): decodes standard Component Model
//!   binaries (`\0asm`, version `0x0d 0x00`, layer `0x01 0x00`), sections `0`–`11`, with bounded
//!   anti-DoS limits ([`ComponentLimits`]).
//! - **Canonical ABI engine** ([`canon`]): spec-accurate sizes, alignments, flattening
//!   (`MAX_FLAT_PARAMS = 16`, `MAX_FLAT_RESULTS = 1`), bidirectional lifting & lowering
//!   (including UTF-8/UTF-16/Latin-1+UTF-16 strings, lists, records, tuples, variants, enums,
//!   options, results, flags, spilled params/results, `cabi_realloc`, and `post-return`).
//! - **Resource handle table** ([`resource`]): `own<R>` / `borrow<R>` handle allocation,
//!   dynamic `num_lends` tracking, trapping on dropping lent handles, automatic borrow cleanup
//!   at call exit, and host/guest destructors.
//! - **Component linker & instantiation** ([`linker`], [`instance`]): instantiates components
//!   onto [`wtime_runtime::Store`] with `canon lift`, `canon lower`, and `canon resource.*`.
//! - **WIT text parser** ([`wit`]): recursive-descent parser mapping WIT packages, interfaces,
//!   worlds, records, variants, enums, flags, and resources into the shared [`ComponentType`] AST.
//! - **WASI Preview 2** ([`wasi_p2`]): core WASI `0.2.0` interfaces backed by [`wtime_wasi::WasiCtx`].
//!
//! # Example
//!
//! ```
//! use wtime_component::wit::parse_wit;
//! use wtime_component::{ComponentVal, ValType, canon};
//!
//! let doc = parse_wit(r#"
//!     package demo:math@0.1.0;
//!     interface calc {
//!         record pair { a: u32, b: u32 }
//!         add: func(p: pair) -> u32;
//!     }
//! "#)?;
//! let calc = doc.interface("calc").expect("calc interface");
//! let add_ty = calc.funcs.get("add").expect("add func");
//! assert_eq!(canon::byte_size(&add_ty.params[0].1)?, 8);
//! assert_eq!(ComponentVal::U32(42), ComponentVal::U32(42));
//! # Ok::<(), wtime_component::ComponentError>(())
//! ```

pub mod async_abi;
pub mod binary;
pub mod canon;
pub mod compose;
pub mod encode;
pub mod instance;
pub mod linker;
pub mod resource;
pub mod types;
pub mod value;
pub mod wasi_p2;
pub mod wit;

pub use async_abi::{
    AsyncEventCode, AsyncResultCode, AsyncStateTable, AsyncTransferJournal,
    DEFAULT_MAX_ASYNC_BUFFERED_ITEMS, DEFAULT_MAX_ASYNC_HANDLES, DEFAULT_MAX_ERROR_CONTEXT_BYTES,
    FutureWritePlan, HOST_ASYNC_INSTANCE_ID, StreamWritePlan, SubtaskState, WaitableEvent,
    pack_handle_pair, unpack_handle_pair,
};
pub use binary::{
    COMPONENT_HEADER, CustomSection, DecodedComponent, DecodedSection, decode_and_validate,
    decode_component, validate_async_builtin_options, validate_canon_options, validate_component,
};
pub use canon::{
    CanonRuntimeOptions, MAX_FLAT_ASYNC_PARAMS, MAX_FLAT_PARAMS, MAX_FLAT_RESULTS, TransferJournal,
    alignment, byte_size, core_func_type_for_async_lift, core_func_type_for_async_lower,
    core_func_type_for_lift, core_func_type_for_lower, core_func_type_for_post_return,
    core_func_type_for_task_return, flat_types,
};
pub use compose::{ComponentComposer, ComposedComponentPlan, compose_plug};
pub use encode::encode_component;
pub use instance::{
    Component, ComponentExport, ComponentFunc, ComponentInstance, ComponentInstanceBag,
};
pub use linker::{ComponentLinker, HostCallContext, HostCallback, HostFunc, HostInstance};
pub use resource::{
    ActiveCallScope, CallBorrowScope, HostDestructor, PendingDtor, PendingGuestDtor,
    PendingHostDtor, ResourceDestructor, ResourceTable, fresh_resource_type_id,
};
pub use types::{
    Alias, CanonFunc, CanonOpt, CanonOptions, ComponentError, ComponentErrorKind,
    ComponentFuncType, ComponentLimits, ComponentResult, ComponentType, ComponentTypeDecl,
    CoreExternDesc, CoreInstanceExpr, CoreModuleDecl, CoreSort, CoreType, Export, ExternDesc,
    ExternName, Import, InstanceExpr, InstanceType, InstanceTypeDecl, PrimitiveType,
    RawComponentType, RawDefinedType, RawFuncType, RawValType, RawVariantCase, ResourceTypeId,
    Sort, StartSection, StringEncoding, TypeBound, ValType, VariantCase,
};
pub use value::{ComponentVal, ResourceHandle};
pub use wasi_p2::{WasiP2Types, add_wasi_p2_to_linker};
pub use wit::{WitDocument, WitPackageName, parse_wit, parse_wit_with_context};
