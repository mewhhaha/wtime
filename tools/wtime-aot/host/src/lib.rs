//! `wtime-aot-host`: Multi-module Wasm Store, Cheney GC, Weak/Ephemeron, Threads,
//! Exceptions, and Fault-Based Interrupt runtime for native `StoreCdylib` modules on Linux,
//! macOS, and Windows (x86-64 and AArch64).
//! Apple Silicon shares one process-wide `MAP_JIT` arena across loaded modules.
//! Hardened applications need the `com.apple.security.cs.allow-jit` entitlement.

pub mod abi;
pub mod bundle;
mod cache;
pub mod config;
pub(crate) mod cont;
pub mod error;
pub mod fiber;
pub mod gc;
pub mod instance;
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
mod jit_arena;
pub mod memory;
pub mod module;
pub mod mpk;
#[cfg(any(test, windows))]
mod os_windows;
pub mod signal;
pub mod snapshot;
pub mod store;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod tiering;
pub mod types;

pub use bundle::{
    PRECOMPILED_COMPONENT_MAGIC, PrecompiledBundle, PrecompiledKind, detect_precompiled_kind,
};
pub use config::{
    Cache, CacheConfig, CacheStore, Collector, Config, Enabled, Engine, EngineWeak, Inlining,
    InstanceAllocationStrategy, ModuleVersionStrategy, OptLevel, PoolingAllocationConfig,
    PoolingAllocatorMetrics, RegallocAlgorithm, WasmBacktraceDetails, WasmFeatures,
};
pub use cont::{HostSuspension, RunOutcome};
pub use error::{
    Error, FrameInfo, GcHeapOutOfMemory, PoolConcurrencyLimitError, Result, Trap, WasmBacktrace,
};
pub use fiber::CallAsync;
pub use gc::{
    AnyRef, ArrayRef, ArrayRefPre, ContRef, EqRef, ExnRef, ExnRefPre, ExternRef, GcEphemeron,
    GcEphemeronUpdate, GcRefType, I31, OwnedRooted, RawGcEphemerons, RootScope, Rooted, RootedRef,
    StructRef, StructRefPre, Val, ValRaw, WeakAnyRef,
};
pub use instance::{
    Caller, Extern, Func, Global, Instance, InstancePre, IntoFunc, Linker, Memory, Table, Tag,
    TypedFunc, WasmParams, WasmResults, WasmRet, WasmTy,
};
pub use memory::{
    LinearMemoryBudget, PrivateMemoryView, SharedMemory, SharedMemoryView, SharedWaitRegistration,
};
pub use module::Module;
pub use signal::InterruptHandle;
pub use snapshot::{SnapshotRestoreContext, StoreSnapshot};
pub use store::{
    AsContext, AsContextMut, Store, StoreContext, StoreContextMut, StoreLimits, StoreLimitsBuilder,
};
pub use types::{
    ArrayType, ContType, ExnType, ExportType, ExternType, FieldType, FuncType, GlobalType,
    HeapType, ImportType, MemoryType, ModuleExport, Mutability, RefType, StorageType, StructType,
    TableType, TagType, ValType,
};
pub use wtime_aot::pgo::{CiSiteProfile, PgoProfile, module_hash_lo as pgo_module_hash_lo};
pub use wtime_aot::x64::{
    CrossModuleInline, NativeOutlineFunction, NativeOutlinePlan, NativeOutlineSite,
    NativeStartupFunction, NativeStartupFunctionRange, NativeStartupLayout, NativeStartupPlan,
    StoreContextRestore,
};
