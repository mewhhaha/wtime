#![forbid(unsafe_code)]
#![warn(missing_docs)]
//! Native AOT WebAssembly Component Model and WASI Preview 2 (`0.2.0`) host runtime built directly
//! on [`wtime_aot_host`] and [`wtime_wasi_host`].
//!
//! `wtime-component-host` compiles embedded core WebAssembly modules natively via
//! [`wtime_aot_host::Module::new`] (inheriting x86-64 and AArch64 native AOT code generation,
//! optional Spectre v1 bounds clamping, fuel metering, epoch preemption, pooling, and incremental
//! caching) while keeping this crate 100% `#![forbid(unsafe_code)]` with zero external
//! dependencies beyond the local workspace crates.
//!
//! # Key Capabilities
//!
//! - **Zero duplicated binary decoder/validator**: reuses [`wtime_component`] directly for
//!   Component Model binary decoding, static validation, WIT parsing ([`wit`]), [`ComponentVal`],
//!   [`ComponentType`], [`ComponentLimits`], and [`ResourceTable`].
//! - **Native Canonical ABI engine** ([`canon`]): spec-accurate bidirectional lifting & lowering
//!   directly over [`wtime_aot_host::Memory`] and [`wtime_aot_host::Func`], including `cabi_realloc`,
//!   `post-return`, `MAX_FLAT_PARAMS = 16`, `MAX_FLAT_RESULTS = 1`, UTF-8/UTF-16/Latin-1+UTF-16
//!   strings, lists, records, tuples, variants, enums, options, results, flags, `own<R>`/`borrow<R>`
//!   with `num_lends`, `memory64` rejection, and checked non-wrapping 32-bit pointer arithmetic.
//! - **Lock-free deferred resource destructors** ([`resource`]): guest AOT destructors, pure host
//!   destructors, store-aware host destructors, and owned host payload drops all execute strictly
//!   outside the [`ResourceTable`] mutex.
//! - **Native WASI Preview 2 (`0.2.0`)** ([`wasi_p2`]): wires all 13 core WASI `0.2.0` interfaces
//!   backed by [`wtime_wasi_host::WasiHostCtx`] with OS handle-relative `openat2`/`RESOLVE_BENEATH`
//!   filesystem confinement, real `poll(2)`/`FIONREAD`, atomic `O_APPEND`, RAII fd guards on
//!   capacity errors, and bounded 4 KiB cookie-paginated directory streaming.
//! - **Unified binary format detection** ([`detect_binary_kind`]): drives the `wtime-run` CLI to
//!   execute both Core WASI Preview 1 and Component WASI Preview 2 binaries natively.
//!
//! # Example
//!
//! ```
//! use wtime_component_host::{
//!     BinaryKind, COMPONENT_HEADER, CORE_WASM_HEADER, ComponentVal, detect_binary_kind, wit,
//! };
//!
//! assert_eq!(detect_binary_kind(&CORE_WASM_HEADER), Some(BinaryKind::CoreModule));
//! assert_eq!(detect_binary_kind(&COMPONENT_HEADER), Some(BinaryKind::Component));
//!
//! let doc = wit::parse_wit(r#"
//!     package demo:greeter@0.1.0;
//!     interface greet {
//!         hello: func(name: string) -> string;
//!     }
//! "#)?;
//! let iface = doc.interface("greet").expect("greet interface");
//! assert!(iface.funcs.contains_key("hello"));
//! assert_eq!(ComponentVal::String("hi".into()), ComponentVal::String("hi".into()));
//! # Ok::<(), wtime_component_host::ComponentError>(())
//! ```

pub mod async_canon;
pub mod async_rt;
pub mod canon;
pub mod compose;
pub mod http2;
pub mod instance;
pub mod linker;
pub mod precompile;
pub mod resource;
pub mod typed;
pub mod wasi_http;
pub mod wasi_net;
pub mod wasi_p2;
pub mod wasi_p3;

/// Standard 8-byte Core WebAssembly module binary header (`\0asm`, version `1`).
pub const CORE_WASM_HEADER: [u8; 8] = [0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];

/// Binary format detected from a WebAssembly binary's 8-byte magic/version/layer header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BinaryKind {
    /// Core WebAssembly module (`\0asm\x01\x00\x00\x00`).
    CoreModule,
    /// WebAssembly Component Model binary (`\0asm\x0d\x00\x01\x00`).
    Component,
}

/// Inspects the leading 8 bytes of `bytes` to classify whether it is a Core WebAssembly module or
/// a WebAssembly Component Model binary.
///
/// Returns `None` if `bytes` is shorter than 8 bytes or does not match either standard header.
pub fn detect_binary_kind(bytes: &[u8]) -> Option<BinaryKind> {
    if bytes.len() < 8 {
        return None;
    }
    let header = &bytes[..8];
    if header == CORE_WASM_HEADER {
        Some(BinaryKind::CoreModule)
    } else if header == COMPONENT_HEADER {
        Some(BinaryKind::Component)
    } else {
        None
    }
}

pub use async_rt::{
    AsyncComponentRuntime, ComponentCallAsync, NativeAsyncHostCallContext, NativeAsyncHostCallback,
    block_on, run_concurrent,
};
pub use canon::{
    MAX_FLAT_ASYNC_PARAMS, MAX_FLAT_PARAMS, MAX_FLAT_RESULTS, NativeCanonOptions, alignment,
    byte_size, core_func_type_for_lift, core_func_type_for_lower, core_func_type_for_post_return,
    core_func_type_to_aot, ensure_memory32, flat_types,
};
pub use compose::NativeComponentComposer;
pub use http2::{
    H2BodyChunk, H2BodySender, H2BodyStream, H2ClientConn, H2ClientPool, H2Config, H2Error,
    H2ErrorCode, H2ErrorScope, H2Header, H2PoolKey, H2RequestHead, H2ResponseFuture,
    H2ResponseHead, H2ResponseSender, H2ServerConn, H2ShutdownHandle, H2Transport, HTTP2_PREFACE,
    HpackDecoder, HpackEncoder, alpn_protocols_with_h2, is_h2c_preface, is_h2c_preface_prefix,
};
pub use instance::{
    NativeComponent, NativeComponentContext, NativeComponentExport, NativeComponentFunc,
    NativeComponentInstance, NativeComponentInstanceBag, NativeComponentInstancePre,
};
pub use linker::{
    NativeComponentLinker, NativeHostCallContext, NativeHostCallback, NativeHostFunc,
    NativeHostInstance, NativeHostResource,
};
pub use resource::{
    NativePendingDtor, NativeResourceDestructor, NativeResources, StoreHostDestructor,
    component_err, component_error_kind,
};
pub use typed::{ComponentLift, ComponentLower, FlatTypeBuf, FlatValBuf, TypedComponentFunc};
pub use wasi_http::{
    HttpRequest, HttpRequestMetrics, HttpRequestMetricsCallback, HttpResponse, HttpServerConfig,
    TlsServerConfig, WASI_HTTP_INCOMING_HANDLER, WASI_HTTP_OUTGOING_HANDLER, WASI_HTTP_TYPES,
    encode_http_chunked, is_valid_http_header_name, is_valid_http_header_value,
    run_wasi_http_incoming_handler, run_wasi_http_incoming_handler_async, serve_wasi_http,
    serve_wasi_http_fallible,
};
pub use wasi_net::{
    WASI_SOCKETS_INSTANCE_NETWORK, WASI_SOCKETS_IP_NAME_LOOKUP, WASI_SOCKETS_NETWORK,
    WASI_SOCKETS_TCP, WASI_SOCKETS_TCP_CREATE_SOCKET, WASI_SOCKETS_UDP,
    WASI_SOCKETS_UDP_CREATE_SOCKET, WasiNetPolicy, WasiP2Config,
};
pub use wasi_p2::{
    WASI_CLI_ENVIRONMENT, WASI_CLI_EXIT, WASI_CLI_RUN, WASI_CLI_STDERR, WASI_CLI_STDIN,
    WASI_CLI_STDOUT, WASI_CLI_TERMINAL_INPUT, WASI_CLI_TERMINAL_OUTPUT, WASI_CLI_TERMINAL_STDERR,
    WASI_CLI_TERMINAL_STDIN, WASI_CLI_TERMINAL_STDOUT, WASI_CLOCKS_MONOTONIC, WASI_CLOCKS_WALL,
    WASI_FILESYSTEM_PREOPENS, WASI_FILESYSTEM_TYPES, WASI_IO_ERROR, WASI_IO_POLL, WASI_IO_STREAMS,
    WASI_RANDOM, WASI_RANDOM_INSECURE, WASI_RANDOM_INSECURE_SEED, add_wasi_p2_async_to_linker,
    add_wasi_p2_to_linker, add_wasi_p2_with_config_async_to_linker,
    add_wasi_p2_with_config_to_linker, run_wasi_p2_command, run_wasi_p2_command_async,
};
pub use wasi_p3::{
    WASI_P3_CLI_ENVIRONMENT, WASI_P3_CLI_EXIT, WASI_P3_CLI_RUN, WASI_P3_CLI_STDERR,
    WASI_P3_CLI_STDIN, WASI_P3_CLI_STDOUT, WASI_P3_CLI_TERMINAL_INPUT, WASI_P3_CLI_TERMINAL_OUTPUT,
    WASI_P3_CLI_TERMINAL_STDERR, WASI_P3_CLI_TERMINAL_STDIN, WASI_P3_CLI_TERMINAL_STDOUT,
    WASI_P3_CLI_TYPES, WASI_P3_CLOCKS_MONOTONIC, WASI_P3_CLOCKS_SYSTEM, WASI_P3_CLOCKS_TYPES,
    WASI_P3_FILESYSTEM_PREOPENS, WASI_P3_FILESYSTEM_TYPES, WASI_P3_HTTP_CLIENT,
    WASI_P3_HTTP_HANDLER, WASI_P3_HTTP_TYPES, WASI_P3_RANDOM, WASI_P3_RANDOM_INSECURE,
    WASI_P3_RANDOM_INSECURE_SEED, WASI_P3_SOCKETS_IP_NAME_LOOKUP, WASI_P3_SOCKETS_TYPES,
    WasiP3Types, add_wasi_p3_to_linker, add_wasi_p3_with_config_to_linker, attach_wasi_p3_instance,
    run_wasi_p3_command_async, run_wasi_p3_http_handler_async,
    run_wasi_p3_http_handler_with_config_async, serve_wasi_p3_http, serve_wasi_p3_http_fallible,
};
pub use wtime_aot_host::{
    Error, PRECOMPILED_COMPONENT_MAGIC, PrecompiledBundle, PrecompiledKind, Result, Store,
    StoreContext, StoreContextMut, TypedFunc, detect_precompiled_kind,
};
pub use wtime_component::{
    ActiveCallScope, AsyncEventCode, AsyncResultCode, AsyncStateTable, COMPONENT_HEADER,
    CallBorrowScope, Component, ComponentComposer, ComponentError, ComponentErrorKind,
    ComponentFuncType, ComponentLimits, ComponentResult, ComponentType, ComponentVal,
    ComposedComponentPlan, DecodedComponent, DecodedSection, FutureWritePlan,
    HOST_ASYNC_INSTANCE_ID, HostDestructor, PendingDtor, PendingHostDtor, ResourceHandle,
    ResourceTable, ResourceTypeId, Sort, StreamWritePlan, StringEncoding, SubtaskState, ValType,
    VariantCase, WaitableEvent, WasiP2Types, compose_plug, encode_component,
    fresh_resource_type_id, pack_handle_pair, unpack_handle_pair, wit,
};
pub use wtime_wasi_host::{
    DirPerms, FilePerms, ShutdownSignal, WasiExit, WasiHostCtx, WasiHostCtxBuilder,
};
