#![forbid(unsafe_code)]
#![warn(missing_docs)]
//! Portable, explicitly framed WebAssembly execution.
//!
//! # Example
//!
//! ```
//! use wtime_runtime::{Config, Engine, External, Linker, RunOutcome, Store, Value};
//!
//! // (module (func (export "add") (param i32 i32) (result i32)
//! //   local.get 0 local.get 1 i32.add))
//! let wasm = [
//!     0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // magic & version
//!     0x01, 0x07, 0x01, 0x60, 0x02, 0x7f, 0x7f, 0x01, 0x7f, // type (i32, i32) -> i32
//!     0x03, 0x02, 0x01, 0x00, // func 0 -> type 0
//!     0x07, 0x07, 0x01, 0x03, b'a', b'd', b'd', 0x00, 0x00, // export "add" -> func 0
//!     0x0a, 0x09, 0x01, 0x07, 0x00, 0x20, 0x00, 0x20, 0x01, 0x6a, 0x0b, // code
//! ];
//!
//! let engine = Engine::new(Config::default())?;
//! let module = engine.compile(&wasm)?;
//! let mut store = Store::new(&engine);
//! let instance = Linker::new(&engine).instantiate(&mut store, &module)?;
//! let External::Func(add) = instance.export(&store, "add")? else {
//!     unreachable!();
//! };
//! let outcome = store.invoke(add, &[Value::I32(20), Value::I32(22)])?;
//! assert_eq!(outcome, RunOutcome::Returned(vec![Value::I32(42)]));
//! # Ok::<(), wtime_runtime::Error>(())
//! ```
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
pub use wtime_types::*;
pub use wtime_validate::{BranchHint, BranchHints, BranchLikelihood, ExternalKind};
use wtime_validate::{Immediate, ImportKind, Instruction, SegmentMode, ValidatedModule};
#[cfg(feature = "performance-counters")]
mod perf;
#[cfg(feature = "performance-counters")]
pub use perf::CounterSnapshot;
#[cfg(all(feature = "register-executor", feature = "execution-reference"))]
mod register_activation_diagnostics;
#[cfg(all(feature = "register-executor", feature = "execution-reference"))]
mod register_cache_diagnostics;
#[cfg(all(feature = "register-executor", feature = "execution-reference"))]
pub use register_activation_diagnostics::RegisterActivationSnapshot;
#[cfg(all(feature = "register-executor", feature = "execution-reference"))]
pub use register_cache_diagnostics::{
    RegisterCacheEntrySnapshot, RegisterCacheEntryState, RegisterCacheLifecycle,
    RegisterCacheSnapshot,
};
mod continuation;
mod exceptions;
mod gc;
mod gc_exec;
mod linear;
mod numeric;
mod shared_memory;
mod simd;
mod typed;
mod wide;
pub use exceptions::{ExceptionRef, Tag};
pub use typed::{TypedCaller, TypedFunc, TypedStore, WasmParams, WasmResults, WasmTy};
mod arena;
mod backtrace;
mod canonical;
pub use canonical::CanonicalTypeId;
pub use gc::{CollectionStats, GcRef, RootToken};
static IDS: AtomicU64 = AtomicU64::new(1);
fn err(k: ErrorKind, s: impl Into<String>) -> Error {
    Error::new(k, s)
}
fn trap(s: impl Into<String>) -> Error {
    let message = s.into();
    let code = if message == "unreachable" {
        TrapCode::Unreachable
    } else if message.contains("divide by zero") {
        TrapCode::IntegerDivisionByZero
    } else if message.contains("integer overflow") {
        TrapCode::IntegerOverflow
    } else if message.contains("integer conversion") {
        TrapCode::InvalidConversionToInteger
    } else if message.contains("indirect call type") || message.contains("call_ref type") {
        TrapCode::IndirectCallTypeMismatch
    } else if message.contains("null") {
        TrapCode::NullReference
    } else if message.contains("unaligned") {
        TrapCode::UnalignedAtomic
    } else if message.contains("table out of bounds") {
        TrapCode::TableOutOfBounds
    } else if message.contains("out of bounds") || message.contains("address overflow") {
        TrapCode::MemoryOutOfBounds
    } else {
        TrapCode::Other
    };
    Error::trap(code, message)
}
/// Configuration controlling WebAssembly proposals and resource limits for an [`Engine`].
#[derive(Clone, Debug, Default)]
pub struct Config {
    /// Enabled WebAssembly language proposals.
    pub features: FeatureSet,
    /// Host resource, memory, work, and fuel budgets.
    pub limits: ResourceLimits,
}
impl Config {
    /// Returns a conservative configuration for running untrusted multi-tenant workers.
    ///
    /// Combines [`FeatureSet::untrusted_worker`] (disabling `threads` / shared memory) with
    /// [`ResourceLimits::untrusted_worker`] (tight memory, GC, table, call-depth, module-size,
    /// fuel, and single-threaded compilation caps). No ambient host capabilities (clocks,
    /// filesystem, or network) are linked by `wtime-runtime` unless explicitly registered on a
    /// [`Linker`].
    ///
    /// # Isolation boundary
    ///
    /// A [`Store`] enforces WebAssembly architectural isolation within a process; it is not a
    /// CPU microarchitectural side-channel boundary between mutually hostile tenants sharing an
    /// address space. For untrusted multi-tenant worker platforms, run each tenant in a separate
    /// OS-sandboxed process or microVM (see `docs/architecture/security-model.md`).
    pub fn untrusted_worker() -> Self {
        Self {
            features: FeatureSet::untrusted_worker(),
            limits: ResourceLimits::untrusted_worker(),
        }
    }
}
/// Explicit execution request. Unimplemented tiers fail during configuration.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExecutionPolicy {
    /// Default portable interpreter over decoded instructions with adaptive straight-line lowering.
    #[default]
    Decoded,
    /// Reference source-by-source interpreter (requires the `execution-reference` Cargo feature).
    Reference,
    /// Experimental compact bytecode executor (requires the `compact-executor` Cargo feature).
    Compact,
    /// Experimental register-allocated executor (requires the `register-executor` Cargo feature).
    Register,
    /// Reserved placeholder for future experimental execution tiers.
    Experimental,
    /// Reserved placeholder for future native compilation tiers.
    Native,
    /// The selected portable tier; currently decoded.
    Portable,
}
/// Shared compilation context owning feature policy, resource limits, and canonical type identities.
#[derive(Clone)]
pub struct Engine {
    id: u64,
    policy: ExecutionPolicy,
    #[cfg(feature = "register-executor")]
    register_entry_threshold: Option<u64>,
    #[cfg(all(
        feature = "register-executor",
        not(any(
            feature = "execution-reference",
            feature = "performance-counters",
            feature = "opcode-coverage"
        ))
    ))]
    max_local_slots_limit: usize,
    #[cfg(all(
        feature = "register-executor",
        not(any(
            feature = "execution-reference",
            feature = "performance-counters",
            feature = "opcode-coverage"
        ))
    ))]
    max_labels_limit: usize,
    config: Config,
    canonical: Arc<std::sync::Mutex<canonical::CanonicalTypes>>,
}
impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("Engine").field("id", &self.id).finish()
    }
}
impl Engine {
    /// Creates a new engine using the default [`ExecutionPolicy::Decoded`] tier.
    pub fn new(config: Config) -> Result<Self> {
        Self::with_execution_policy(config, ExecutionPolicy::Decoded)
    }
    /// Creates a new engine with an explicit [`ExecutionPolicy`].
    pub fn with_execution_policy(config: Config, policy: ExecutionPolicy) -> Result<Self> {
        let policy = match policy {
            ExecutionPolicy::Portable => ExecutionPolicy::Decoded,
            other => other,
        };
        match policy {
            ExecutionPolicy::Decoded => {}
            #[cfg(feature = "compact-executor")]
            ExecutionPolicy::Compact => {}
            #[cfg(feature = "register-executor")]
            ExecutionPolicy::Register => {}
            #[cfg(feature = "execution-reference")]
            ExecutionPolicy::Reference => {}
            _ => {
                return Err(err(
                    ErrorKind::DisabledFeature,
                    format!("unavailable execution policy: {policy:?}"),
                ));
            }
        }
        config.features.validate()?;
        let id = IDS.fetch_add(1, Ordering::Relaxed);
        let mut canonical = canonical::CanonicalTypes::new(id);
        canonical.set_limit(config.limits.max_canonical_types);
        canonical.set_byte_limit(config.limits.max_canonical_type_bytes);
        #[cfg(all(
            feature = "register-executor",
            not(any(
                feature = "execution-reference",
                feature = "performance-counters",
                feature = "opcode-coverage"
            ))
        ))]
        let (max_local_slots_limit, max_labels_limit) = {
            let lim = &config.limits;
            let by_val = (lim.max_store_memory_bytes / std::mem::size_of::<Value>() as u64)
                .min(usize::MAX as u64) as usize;
            let by_lbl = (lim.max_store_memory_bytes
                / std::mem::size_of::<execution::Label>() as u64)
                .min(usize::MAX as u64) as usize;
            let base = lim.max_total_locals.max(lim.max_locals);
            (base.min(by_val), base.min(by_lbl))
        };
        Ok(Self {
            id,
            policy,
            #[cfg(feature = "register-executor")]
            register_entry_threshold: None,
            #[cfg(all(
                feature = "register-executor",
                not(any(
                    feature = "execution-reference",
                    feature = "performance-counters",
                    feature = "opcode-coverage"
                ))
            ))]
            max_local_slots_limit,
            #[cfg(all(
                feature = "register-executor",
                not(any(
                    feature = "execution-reference",
                    feature = "performance-counters",
                    feature = "opcode-coverage"
                ))
            ))]
            max_labels_limit,
            config,
            canonical: Arc::new(std::sync::Mutex::new(canonical)),
        })
    }
    /// Returns the resolved [`ExecutionPolicy`] active for this engine.
    pub fn execution_policy(&self) -> ExecutionPolicy {
        self.policy
    }
    /// Opt-in Register preparation at function entry. A positive threshold
    /// counts entries across Stores sharing a Module; cold entries use decoded
    /// execution. The ordinary Register constructor prepares eagerly.
    #[cfg(feature = "register-executor")]
    pub fn with_register_entry_threshold(config: Config, threshold: u64) -> Result<Self> {
        if threshold == 0 {
            return Err(err(
                ErrorKind::Host,
                "register entry threshold must be positive",
            ));
        }
        let mut engine = Self::with_execution_policy(config, ExecutionPolicy::Register)?;
        engine.register_entry_threshold = Some(threshold);
        Ok(engine)
    }
    /// Decodes, validates, interns types for, and prepares a WebAssembly binary into an immutable [`Module`].
    pub fn compile(&self, bytes: &[u8]) -> Result<Module> {
        let validated =
            wtime_validate::validate(bytes, &self.config.features, &self.config.limits)?;
        let mut ids = vec![];
        let mut registry = self
            .canonical
            .lock()
            .map_err(|_| err(ErrorKind::Host, "canonical registry poisoned"))?;
        for group in &validated.decoded().type_groups {
            ids.extend(registry.intern_group(group, &ids, self.config.limits.max_type_work)?)
        }
        drop(registry);
        let control = lower_control(&validated)?;
        #[cfg(not(feature = "execution-reference"))]
        let lowered = (0..validated.decoded().code.len())
            .map(|_| std::sync::OnceLock::new())
            .collect();
        #[cfg(not(feature = "execution-reference"))]
        let heat = (0..validated.decoded().code.len())
            .map(|_| std::sync::atomic::AtomicU64::new(0))
            .collect();
        #[cfg(all(
            feature = "register-executor",
            not(any(
                feature = "execution-reference",
                feature = "performance-counters",
                feature = "opcode-coverage"
            ))
        ))]
        let register_fast: Box<[_]> = if self.policy == ExecutionPolicy::Register {
            (0..validated.decoded().code.len())
                .map(|_| std::sync::OnceLock::new())
                .collect()
        } else {
            Vec::new().into_boxed_slice()
        };
        // Each body's declared locals as runs of one type, with the type's
        // zero, packed into a single flat slice so a call zeroes them without
        // inspecting types and module compile avoids per-body heap allocations.
        let mut local_runs_data: Vec<(Value, u32)> = Vec::new();
        let mut local_runs_offsets: Vec<u32> =
            Vec::with_capacity(validated.decoded().code.len() + 1);
        local_runs_offsets.push(0);
        for body in &validated.decoded().code {
            let start = local_runs_data.len();
            for &t in &body.locals {
                let value = Value::zero(t);
                if local_runs_data.len() > start
                    && let Some((zero, n)) = local_runs_data.last_mut()
                    && *zero == value
                    && *n < u32::MAX
                {
                    *n += 1;
                } else {
                    local_runs_data.push((value, 1));
                }
            }
            let end = u32::try_from(local_runs_data.len())
                .map_err(|_| err(ErrorKind::ResourceLimit, "local run table overflow"))?;
            local_runs_offsets.push(end);
        }
        let imported_funcs = validated
            .decoded()
            .imports
            .iter()
            .filter(|i| matches!(i.kind, ImportKind::Func(_) | ImportKind::ExactFunc(_)))
            .count();
        #[cfg(any(feature = "compact-executor", feature = "register-executor"))]
        let plans = {
            #[cfg(test)]
            let need_plans = true;
            #[cfg(not(test))]
            let need_plans = match self.policy {
                #[cfg(feature = "compact-executor")]
                ExecutionPolicy::Compact => true,
                #[cfg(all(
                    feature = "register-executor",
                    any(
                        feature = "execution-reference",
                        feature = "performance-counters",
                        feature = "opcode-coverage"
                    )
                ))]
                ExecutionPolicy::Register => true,
                #[cfg(all(
                    feature = "register-executor",
                    not(any(
                        feature = "execution-reference",
                        feature = "performance-counters",
                        feature = "opcode-coverage"
                    ))
                ))]
                ExecutionPolicy::Register => self.register_entry_threshold.is_some(),
                _ => false,
            };
            if need_plans {
                execution::plan::FunctionPlans::prepare(&validated)
            } else {
                None
            }
        };
        #[cfg(not(any(feature = "compact-executor", feature = "register-executor")))]
        let plans = None;
        let module = Module {
            data: Arc::new(ModuleData {
                engine: self.id,
                plans,
                #[cfg(feature = "compact-executor")]
                compact: None,
                #[cfg(feature = "register-executor")]
                register: None,
                #[cfg(feature = "register-executor")]
                register_cache: None,
                #[cfg(all(
                    feature = "register-executor",
                    not(any(
                        feature = "execution-reference",
                        feature = "performance-counters",
                        feature = "opcode-coverage"
                    ))
                ))]
                register_fast,
                #[cfg(all(
                    feature = "register-executor",
                    not(any(
                        feature = "execution-reference",
                        feature = "performance-counters",
                        feature = "opcode-coverage"
                    ))
                ))]
                register_fast_fuel: self.config.limits.fuel.is_some(),
                control,
                local_runs_data: local_runs_data.into_boxed_slice(),
                local_runs_offsets: local_runs_offsets.into_boxed_slice(),
                imported_funcs,
                #[cfg(not(feature = "execution-reference"))]
                lowered,
                #[cfg(not(feature = "execution-reference"))]
                heat,

                canonical: ids,
                inner: validated,
            }),
        };
        #[cfg(feature = "compact-executor")]
        let module = {
            let mut module = module;
            if self.policy == ExecutionPolicy::Compact {
                let prepared = execution::compact::PreparedModule::prepare(&module);
                // Prepared code retains source bytes, never this ModuleData Arc.
                if let Some(data) = Arc::get_mut(&mut module.data) {
                    data.compact = prepared;
                }
            }
            module
        };
        #[cfg(feature = "register-executor")]
        let module = {
            let mut module = module;
            if self.policy == ExecutionPolicy::Register {
                if let Some(threshold) = self.register_entry_threshold {
                    let cache = execution::register::Cache::with_threshold(&module, threshold);
                    if let Some(data) = Arc::get_mut(&mut module.data) {
                        data.register_cache = cache;
                    }
                } else {
                    #[cfg(any(
                        feature = "execution-reference",
                        feature = "performance-counters",
                        feature = "opcode-coverage"
                    ))]
                    {
                        let prepared = execution::register::PreparedModule::prepare(&module);
                        if let Some(data) = Arc::get_mut(&mut module.data) {
                            data.register = prepared;
                        }
                    }
                }
            }
            module
        };
        Ok(module)
    }
}

/// For each function body and instruction: where a block, loop, if,
/// try_table or try that starts there ends, and where its else, catch or
/// delegate is. Built lazily per body on first use so cold module validation
/// and preparation avoid allocating control maps for unexecuted functions.
#[cfg(all(test, feature = "register-executor"))]
type ControlOverride = (usize, usize, Option<(usize, Option<usize>)>);

#[derive(Debug)]
struct ControlMap {
    bodies: Box<[std::sync::OnceLock<Box<[ControlEntry]>>]>,
    #[cfg(all(test, feature = "register-executor"))]
    overrides: Vec<ControlOverride>,
}
#[derive(Clone, Copy, Debug)]
struct ControlEntry {
    end: u32,
    other: u32,
}
impl ControlEntry {
    const NONE: u32 = u32::MAX;
    const EMPTY: Self = Self {
        end: Self::NONE,
        other: Self::NONE,
    };
}
impl ControlMap {
    /// The end and the else/catch position of the block starting at `pc` of
    /// `body`; `None` when no block starts there.
    #[inline]
    fn get(
        &self,
        validated: &ValidatedModule,
        body: usize,
        pc: usize,
    ) -> Option<(usize, Option<usize>)> {
        #[cfg(all(test, feature = "register-executor"))]
        for &(b, p, val) in self.overrides.iter().rev() {
            if b == body && p == pc {
                return val;
            }
        }
        let slot = self.bodies.get(body)?;
        let entries = match slot.get() {
            Some(entries) => entries,
            None => slot.get_or_init(|| body_control_slice(&validated.decoded().code[body])),
        };
        let entry = entries.get(pc)?;
        (entry.end != ControlEntry::NONE).then(|| {
            (
                entry.end as usize,
                (entry.other != ControlEntry::NONE).then_some(entry.other as usize),
            )
        })
    }
    fn bytes(&self) -> usize {
        self.bodies
            .iter()
            .filter_map(|slot| slot.get())
            .map(|body| std::mem::size_of_val::<[ControlEntry]>(body))
            .sum()
    }
    /// Test support: overwrite one entry, to corrupt metadata on purpose.
    #[cfg(all(test, feature = "register-executor"))]
    fn set(&mut self, body: usize, pc: usize, value: Option<(usize, Option<usize>)>) {
        self.overrides.push((body, pc, value));
    }
}
#[derive(Debug)]
struct ModuleData {
    engine: u64,
    plans: Option<execution::plan::FunctionPlans>,
    #[cfg(feature = "compact-executor")]
    compact: Option<execution::compact::PreparedModule>,
    #[cfg(feature = "register-executor")]
    register: Option<execution::register::PreparedModule>,
    #[cfg(feature = "register-executor")]
    register_cache: Option<Arc<execution::register::Cache>>,
    #[cfg(all(
        feature = "register-executor",
        not(any(
            feature = "execution-reference",
            feature = "performance-counters",
            feature = "opcode-coverage"
        ))
    ))]
    register_fast: Box<[std::sync::OnceLock<Option<Arc<execution::register::fast::FastFunction>>>]>,
    #[cfg(all(
        feature = "register-executor",
        not(any(
            feature = "execution-reference",
            feature = "performance-counters",
            feature = "opcode-coverage"
        ))
    ))]
    register_fast_fuel: bool,
    control: ControlMap,
    /// Flattened declared-local `(zero value, count)` runs across all bodies.
    local_runs_data: Box<[(Value, u32)]>,
    local_runs_offsets: Box<[u32]>,
    /// Precomputed count of imported functions (`Func` or `ExactFunc`).
    #[allow(dead_code)]
    imported_funcs: usize,
    /// Lowered bodies for straight-line runs, built on first use and shared
    /// by every store using the module.
    #[cfg(not(feature = "execution-reference"))]
    lowered: Box<[std::sync::OnceLock<Box<[execution::lowered::Op]>>]>,
    /// Instructions each body has run from their source before it was
    /// lowered (see execution/straight.rs).
    #[cfg(not(feature = "execution-reference"))]
    heat: Box<[std::sync::atomic::AtomicU64]>,

    canonical: Vec<CanonicalTypeId>,
    inner: ValidatedModule,
}
impl ModuleData {
    #[inline]
    fn control_get(&self, body: usize, pc: usize) -> Option<(usize, Option<usize>)> {
        self.control.get(&self.inner, body, pc)
    }
    #[inline]
    fn local_runs(&self, body: usize) -> &[(Value, u32)] {
        let start = self.local_runs_offsets[body] as usize;
        let end = self.local_runs_offsets[body + 1] as usize;
        &self.local_runs_data[start..end]
    }
}
/// An immutable Engine-bound executable payload. Clones retain the same storage.
#[derive(Clone, Debug)]
pub struct Module {
    data: Arc<ModuleData>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Handle {
    store: u64,
    index: usize,
    generation: u64,
}
/// Store-bound handle to a guest or host WebAssembly function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Func(Handle);
/// Store-bound handle to a WebAssembly linear memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Memory(Handle);
/// Store-bound handle to a WebAssembly table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Table(Handle);
/// Store-bound handle to a WebAssembly global variable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Global(Handle);
/// Store-bound handle to an instantiated WebAssembly module.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Instance(Handle);
/// Store-bound, generation-checked handle to a host external reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExternRef(Handle);
/// Runtime representation of a WebAssembly reference value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefValue {
    /// Null reference carrying its static [`HeapType`].
    Null(HeapType),
    /// Non-null function reference.
    Func(Func),
    /// Non-null guest GC heap reference (struct, array, or continuation).
    Gc(GcRef),
    /// Unboxed 31-bit integer reference (`i31ref`).
    I31(i32),
    /// Non-null host external reference (`externref`).
    Extern(ExternRef),
    /// Host `externref` internalized into `anyref` via `any.convert_extern`.
    InternalExtern(ExternRef),
    /// `i31ref` externalized into `externref` via `extern.convert_any`.
    ExternI31(i32),
    /// Guest GC reference externalized into `externref` via `extern.convert_any`.
    ExternGc(GcRef),
    /// Non-null WebAssembly exception reference (`exnref`).
    Exn(ExceptionRef),
}
/// Runtime WebAssembly value exchanged across host boundaries and stored in globals, tables, and frames.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value {
    /// 32-bit integer (`i32`).
    I32(i32),
    /// 64-bit integer (`i64`).
    I64(i64),
    /// Raw IEEE 754 bit pattern of a 32-bit float (`f32`).
    F32(u32),
    /// Raw IEEE 754 bit pattern of a 64-bit float (`f64`).
    F64(u64),
    /// 128-bit SIMD vector (`v128`).
    V128(V128),
    /// Reference value.
    Ref(RefValue),
}
impl Value {
    /// Returns the abstract [`ValType`] describing this runtime value.
    pub fn ty(self) -> ValType {
        match self {
            Self::I32(_) => ValType::I32,
            Self::I64(_) => ValType::I64,
            Self::F32(_) => ValType::F32,
            Self::F64(_) => ValType::F64,
            Self::V128(_) => ValType::V128,
            Self::Ref(RefValue::Null(h)) => ValType::Ref(RefType::new(true, h)),
            Self::Ref(RefValue::Func(_)) => ValType::FUNCREF,
            Self::Ref(RefValue::Gc(_)) => ValType::Ref(RefType::new(false, HeapType::Any)),
            Self::Ref(RefValue::Exn(_)) => ValType::Ref(RefType::new(false, HeapType::Exn)),
            Self::Ref(RefValue::Extern(_) | RefValue::ExternI31(_) | RefValue::ExternGc(_)) => {
                ValType::EXTERNREF
            }
            Self::Ref(RefValue::InternalExtern(_)) => {
                ValType::Ref(RefType::new(false, HeapType::Any))
            }
            Self::Ref(RefValue::I31(_)) => ValType::Ref(RefType::new(false, HeapType::I31)),
        }
    }
    fn zero(t: ValType) -> Self {
        match t {
            ValType::I32 => Self::I32(0),
            ValType::I64 => Self::I64(0),
            ValType::F32 => Self::F32(0),
            ValType::F64 => Self::F64(0),
            ValType::V128 => Self::V128(V128::default()),
            ValType::Ref(r) => Self::Ref(RefValue::Null(r.heap)),
        }
    }
}
/// Store-bound handle to an importable or exported WebAssembly entity.
#[derive(Clone, Copy, Debug)]
pub enum External {
    /// Exception or stack-switching tag.
    Tag(Tag),
    /// Function.
    Func(Func),
    /// Linear memory.
    Memory(Memory),
    /// Table.
    Table(Table),
    /// Global variable.
    Global(Global),
}
/// Terminal outcome of invoking a WebAssembly or host function.
#[derive(Clone, Debug, PartialEq)]
pub enum RunOutcome {
    /// Execution suspended to an unhandled stack-switching tag.
    Suspended {
        /// Tag that triggered suspension.
        tag: Tag,
        /// Payload values passed to the suspension handler.
        payload: Vec<Value>,
        /// One-shot continuation handle capturing the suspended frames.
        continuation: GcRef,
    },
    /// Function completed normally with the returned values.
    Returned(Vec<Value>),
    /// Function terminated with an uncaught WebAssembly exception object.
    Exception(ExceptionRef),
}
type HostCallback = Arc<dyn Fn(&mut Store, &[Value]) -> Result<RunOutcome> + Send + Sync>;
#[derive(Clone)]
struct Function {
    host_type_instance: Option<usize>,
    host_type_module: Option<Module>,
    canonical: CanonicalTypeId,
    /// Shared so that a frame's copy of its function is cheap to make.
    ty: Arc<FuncType>,
    instance: usize,
    body: usize,
    host: Option<HostCallback>,
}
struct Mem {
    ty: MemoryType,
    bytes: linear::LinearBytes,
    shared: Option<shared_memory::SharedMemory>,
}
impl Mem {
    fn len(&self) -> Result<usize> {
        if let Some(m) = &self.shared {
            m.len()
        } else {
            Ok(self.bytes.len())
        }
    }
    fn new(ty: MemoryType, initial: usize) -> Result<Self> {
        let shared = if ty.shared {
            Some(shared_memory::SharedMemory::new(
                initial,
                ty.limits
                    .max
                    .unwrap_or(65536)
                    .checked_mul(1u64 << ty.page_size_log2)
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| err(ErrorKind::ResourceLimit, "shared memory maximum"))?,
            )?)
        } else {
            None
        };
        let bytes = if shared.is_none() {
            linear::LinearBytes::zeroed(initial)
                .ok_or_else(|| err(ErrorKind::ResourceLimit, "memory allocation failed"))?
        } else {
            linear::LinearBytes::default()
        };
        Ok(Self { ty, bytes, shared })
    }
    /// Grows an unshared memory to `bytes`; false when it cannot be allocated.
    fn grow_unshared(&mut self, bytes: usize) -> bool {
        self.bytes.grow_to(bytes)
    }
    fn read(&self, off: u64, n: usize) -> Result<Vec<u8>> {
        if let Some(m) = &self.shared {
            m.read(off, n)
        } else {
            let r = range(off, n, self.bytes.len())?;
            let mut out = Vec::new();
            out.try_reserve_exact(n)
                .map_err(|_| err(ErrorKind::ResourceLimit, "memory allocation failed"))?;
            out.resize(n, 0);
            self.bytes.read(r.start, &mut out);
            Ok(out)
        }
    }
    /// Reads `out.len()` bytes at `off` without allocating.
    #[inline]
    fn read_into(&self, off: u64, out: &mut [u8]) -> Result<()> {
        if let Some(m) = &self.shared {
            m.read_into(off, out)?;
        } else {
            let r = range(off, out.len(), self.bytes.len())?;
            self.bytes.read(r.start, out);
        }
        Ok(())
    }
    fn write(&mut self, off: u64, b: &[u8]) -> Result<()> {
        if let Some(m) = &self.shared {
            m.write(off, b)
        } else {
            let r = range(off, b.len(), self.bytes.len())?;
            self.bytes.write(r.start, b).map_err(allocation_failed)
        }
    }
}
/// Host storage for a linear memory could not be allocated.
fn allocation_failed(_: linear::AllocationFailed) -> Error {
    err(ErrorKind::ResourceLimit, "memory allocation failed")
}
struct Tab {
    instance: Option<usize>,
    ty: TableType,
    values: Vec<Value>,
}
struct Glob {
    instance: Option<usize>,
    ty: GlobalType,
    value: Value,
}
#[derive(Clone)]
struct Inst {
    #[cfg(feature = "compact-executor")]
    memory_bindings: Option<Arc<execution::compact::MemoryBindings>>,
    #[cfg(feature = "compact-executor")]
    call_sites: Option<execution::compact::CallSites>,
    #[cfg(feature = "compact-executor")]
    call_bindings: Option<Arc<execution::compact::CallBindings>>,
    tags: Vec<Tag>,
    module: Module,
    funcs: Vec<Func>,
    mems: Vec<Memory>,
    tabs: Vec<Table>,
    globals: Vec<Global>,
    exports: HashMap<String, External>,
    data: Vec<bool>,
    elems: Vec<Option<Vec<Value>>>,
}
impl Inst {
    fn data_segment(&self, index: usize) -> Option<&[u8]> {
        let active = *self.data.get(index)?;
        if !active {
            return Some(&[]);
        }
        let decoded = self.module.data.inner.decoded();
        let seg = decoded.data.get(index)?;
        Some(&decoded.bytes[seg.bytes.start..seg.bytes.end])
    }
}
/// An affine host root; clones retain the same registration until the last drop.
#[derive(Clone)]
pub struct ValueRootToken(Arc<Value>);
impl ValueRootToken {
    /// Returns the rooted [`Value`] held alive by this token.
    pub fn value(&self) -> Value {
        *self.0
    }
}

/// Isolated WebAssembly execution state owning all instances, memories, tables, globals, GC heap
/// objects, and host resources.
///
/// # Security boundary
///
/// `Store` provides architectural WebAssembly isolation (subject to the host imports linked into
/// it and configured [`ResourceLimits`]). It does not provide an OS address-space or CPU
/// transient-execution (Spectre) boundary between mutually hostile tenants inside the same
/// process; see `docs/architecture/security-model.md` for multi-tenant deployment guidance.
pub struct Store {
    #[cfg(all(feature = "register-executor", feature = "execution-reference"))]
    register_activation: register_activation_diagnostics::Diagnostics,
    #[cfg(all(feature = "register-executor", feature = "execution-reference"))]
    register_dispatches: u64,
    #[cfg(all(feature = "register-executor", feature = "execution-reference"))]
    register_exits: u64,
    #[cfg(all(feature = "register-executor", feature = "execution-reference"))]
    register_fallback_frames: std::cell::Cell<u64>,
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    compact_dispatches: u64,
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    compact_prefix_dispatches: u64,
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    compact_fused_groups: u64,
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    compact_inline_leaf_calls: u64,
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    compact_inline_declines: u64,
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    compact_exits: [u64; 4],
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    compact_last_exit: Option<(usize, u16)>,
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    compact_bound_calls: u64,
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    compact_memory_accesses: u64,
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    compact_indirect_hits: u64,
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    compact_indirect_misses: u64,
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    compact_indirect_evictions: u64,
    #[cfg(feature = "execution-reference")]
    reference_dispatches: u64,
    #[cfg(feature = "execution-reference")]
    materialization_request: Option<(usize, usize, usize, usize)>,
    #[cfg(feature = "execution-reference")]
    execution_snapshot: Option<DiagnosticSnapshot>,
    #[cfg(feature = "execution-reference")]
    materialization_roundtrips: u64,
    #[cfg(feature = "performance-counters")]
    perf: perf::Counters,
    #[cfg(all(
        feature = "register-executor",
        not(any(
            feature = "execution-reference",
            feature = "performance-counters",
            feature = "opcode-coverage"
        ))
    ))]
    fast_reg_bank: Vec<u64>,
    #[cfg(all(
        feature = "register-executor",
        not(any(
            feature = "execution-reference",
            feature = "performance-counters",
            feature = "opcode-coverage"
        ))
    ))]
    fast_ref_bank: Vec<RefValue>,
    #[cfg(all(
        feature = "register-executor",
        not(any(
            feature = "execution-reference",
            feature = "performance-counters",
            feature = "opcode-coverage"
        ))
    ))]
    fast_call_stack: Vec<execution::register::fast::ActiveFrame>,
    current_fuel: Option<u64>,
    resume_fuel: Option<Option<u64>>,
    active_local_slots: usize,
    active_labels: usize,
    cancellation: CancellationToken,
    #[cfg(test)]
    bulk_cancel_after: Option<usize>,
    pending_suspension: Option<(Tag, Vec<Value>, GcRef)>,
    tag_instances: HashMap<usize, usize>,
    tag_modules: HashMap<usize, Module>,
    tag_canonical: HashMap<usize, CanonicalTypeId>,
    continuations: HashMap<GcRef, continuation::ContinuationState>,
    tags: arena::Arena<FuncType>,
    exceptions: arena::Arena<exceptions::Exception>,
    externs: HashMap<u32, ExternRef>,
    extern_objects: arena::Arena<(u32, Option<Arc<dyn std::any::Any + Send + Sync>>)>,
    active_roots: Vec<Vec<Value>>,
    published: Vec<Value>,
    value_roots: std::sync::Mutex<Vec<std::sync::Weak<Value>>>,
    gc: gc::GcArena,
    id: u64,
    engine: Engine,
    funcs: arena::Arena<Function>,
    mems: arena::Arena<Mem>,
    tabs: arena::Arena<Tab>,
    globals: arena::Arena<Glob>,
    instances: arena::Arena<Inst>,
    host_data: Option<Box<dyn std::any::Any + Send + Sync>>,
}
impl Store {
    /// Working-vector capacity sampled at source and callback boundaries.
    /// Excludes compiled code, generic frame locals, and allocator overhead.
    #[cfg(all(feature = "register-executor", feature = "execution-reference"))]
    pub fn register_activation_snapshot(&self) -> RegisterActivationSnapshot {
        self.register_activation.snapshot()
    }
    /// Start a new observation only when no decoded invocation scope is active.
    #[cfg(all(feature = "register-executor", feature = "execution-reference"))]
    pub fn reset_register_activation_snapshot(&mut self) -> Result<()> {
        self.register_activation.reset()
    }
    /// Returns the count of source instructions executed by the Register executor.
    #[cfg(all(feature = "register-executor", feature = "execution-reference"))]
    pub fn register_dispatches(&self) -> u64 {
        self.register_dispatches
    }
    /// Returns the count of Register-tier exits back to decoded execution.
    #[cfg(all(feature = "register-executor", feature = "execution-reference"))]
    pub fn register_exits(&self) -> u64 {
        self.register_exits
    }
    /// Returns the count of call frames that fell back from Register execution to decoded execution.
    #[cfg(all(feature = "register-executor", feature = "execution-reference"))]
    pub fn register_fallback_frames(&self) -> u64 {
        self.register_fallback_frames.get()
    }
    /// Development-only proof of executed compact source events.
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    pub fn compact_dispatches(&self) -> u64 {
        self.compact_dispatches
    }
    /// Development-only count of executed, verified arithmetic expansions.
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    pub fn compact_fused_groups(&self) -> u64 {
        self.compact_fused_groups
    }
    /// Returns the count of leaf calls executed inline by the Compact executor.
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    pub fn compact_inline_leaf_calls(&self) -> u64 {
        self.compact_inline_leaf_calls
    }
    /// Returns the count of leaf-call inline attempts declined by the Compact executor.
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    pub fn compact_inline_declines(&self) -> u64 {
        self.compact_inline_declines
    }
    /// Diagnostic prefix events, GC/EH/continuation/other exits, and last source exit.
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    pub fn compact_prefix_counts(&self) -> (u64, [u64; 4], Option<(usize, u16)>) {
        (
            self.compact_prefix_dispatches,
            self.compact_exits,
            self.compact_last_exit,
        )
    }
    /// Returns the count of direct calls dispatched through Compact pre-bound targets.
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    pub fn compact_bound_calls(&self) -> u64 {
        self.compact_bound_calls
    }
    /// Returns the count of linear memory accesses executed by the Compact executor.
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    pub fn compact_memory_accesses(&self) -> u64 {
        self.compact_memory_accesses
    }
    /// Returns `(hits, misses, evictions)` for the Compact indirect-call inline cache.
    #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
    pub fn compact_indirect_cache_counts(&self) -> (u64, u64, u64) {
        (
            self.compact_indirect_hits,
            self.compact_indirect_misses,
            self.compact_indirect_evictions,
        )
    }
    /// Development-only proof that reference source instructions executed.
    #[cfg(feature = "execution-reference")]
    pub fn reference_dispatches(&self) -> u64 {
        self.reference_dispatches
    }
    /// Returns a snapshot of Store-local diagnostic performance counters.
    #[cfg(feature = "performance-counters")]
    pub fn performance_counters(&self) -> CounterSnapshot {
        self.perf.snapshot()
    }
    /// Resets all Store-local diagnostic performance counters to zero.
    #[cfg(feature = "performance-counters")]
    pub fn reset_performance_counters(&self) {
        self.perf.reset();
    }
    /// Creates a new empty [`Store`] bound to `e`.
    pub fn new(e: &Engine) -> Self {
        {
            let id = IDS.fetch_add(1, Ordering::Relaxed);
            let mut gc = gc::GcArena::new(id);
            gc.set_limits(
                e.config.limits.max_gc_bytes,
                e.config.limits.max_gc_mark_work,
            );
            Self {
                #[cfg(all(feature = "register-executor", feature = "execution-reference"))]
                register_activation: register_activation_diagnostics::Diagnostics::default(),
                #[cfg(all(feature = "register-executor", feature = "execution-reference"))]
                register_dispatches: 0,
                #[cfg(all(feature = "register-executor", feature = "execution-reference"))]
                register_exits: 0,
                #[cfg(all(feature = "register-executor", feature = "execution-reference"))]
                register_fallback_frames: std::cell::Cell::new(0),
                #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
                compact_dispatches: 0,
                #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
                compact_prefix_dispatches: 0,
                #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
                compact_fused_groups: 0,
                #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
                compact_inline_leaf_calls: 0,
                #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
                compact_inline_declines: 0,
                #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
                compact_exits: [0; 4],
                #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
                compact_last_exit: None,
                #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
                compact_bound_calls: 0,
                #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
                compact_memory_accesses: 0,
                #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
                compact_indirect_hits: 0,
                #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
                compact_indirect_misses: 0,
                #[cfg(all(feature = "compact-executor", feature = "execution-reference"))]
                compact_indirect_evictions: 0,
                #[cfg(feature = "execution-reference")]
                reference_dispatches: 0,
                #[cfg(feature = "execution-reference")]
                materialization_request: None,
                #[cfg(feature = "execution-reference")]
                execution_snapshot: None,
                #[cfg(feature = "execution-reference")]
                materialization_roundtrips: 0,
                #[cfg(feature = "performance-counters")]
                perf: perf::Counters::default(),
                #[cfg(all(
                    feature = "register-executor",
                    not(any(
                        feature = "execution-reference",
                        feature = "performance-counters",
                        feature = "opcode-coverage"
                    ))
                ))]
                fast_reg_bank: Vec::new(),
                #[cfg(all(
                    feature = "register-executor",
                    not(any(
                        feature = "execution-reference",
                        feature = "performance-counters",
                        feature = "opcode-coverage"
                    ))
                ))]
                fast_ref_bank: Vec::new(),
                #[cfg(all(
                    feature = "register-executor",
                    not(any(
                        feature = "execution-reference",
                        feature = "performance-counters",
                        feature = "opcode-coverage"
                    ))
                ))]
                fast_call_stack: Vec::new(),
                current_fuel: None,
                resume_fuel: None,
                active_local_slots: 0,
                active_labels: 0,
                cancellation: CancellationToken::default(),
                #[cfg(test)]
                bulk_cancel_after: None,
                pending_suspension: None,
                tag_instances: HashMap::new(),
                tag_modules: HashMap::new(),
                tag_canonical: HashMap::new(),
                continuations: HashMap::new(),
                tags: arena::Arena::new(),
                exceptions: arena::Arena::new(),
                externs: HashMap::new(),
                extern_objects: arena::Arena::new(),
                active_roots: vec![],
                published: vec![],
                value_roots: std::sync::Mutex::new(vec![]),
                gc,
                id,
                engine: e.clone(),
                funcs: arena::Arena::new(),
                mems: arena::Arena::new(),
                tabs: arena::Arena::new(),
                globals: arena::Arena::new(),
                instances: arena::Arena::new(),
                host_data: None,
            }
        }
    }
    fn h(&self, index: usize) -> Handle {
        Handle {
            store: self.id,
            index,
            generation: 0,
        }
    }
    pub(crate) fn check_local_slot_budget(
        &self,
        additional_slots: usize,
        releasing_slots: usize,
    ) -> Result<()> {
        let net = self
            .active_local_slots
            .saturating_sub(releasing_slots)
            .checked_add(additional_slots)
            .ok_or_else(|| err(ErrorKind::ResourceLimit, "active local slots limit"))?;
        let limits = &self.engine.config.limits;
        let max_slots = limits.max_total_locals.max(limits.max_locals);
        let bytes = (net as u64).saturating_mul(std::mem::size_of::<Value>() as u64);
        if net > max_slots || bytes > limits.max_store_memory_bytes {
            return Err(err(ErrorKind::ResourceLimit, "active local slots limit"));
        }
        Ok(())
    }
    #[inline]
    pub(crate) fn acquire_local_slots(&mut self, slots: usize) {
        self.active_local_slots = self.active_local_slots.saturating_add(slots);
    }
    #[inline]
    pub(crate) fn release_local_slots(&mut self, slots: usize) {
        self.active_local_slots = self.active_local_slots.saturating_sub(slots);
    }
    pub(crate) fn check_label_budget(&self, additional_labels: usize) -> Result<()> {
        let net = self
            .active_labels
            .checked_add(additional_labels)
            .ok_or_else(|| err(ErrorKind::ResourceLimit, "active control labels limit"))?;
        let limits = &self.engine.config.limits;
        let max_labels = limits.max_total_locals.max(limits.max_locals);
        let bytes = (net as u64).saturating_mul(std::mem::size_of::<execution::Label>() as u64);
        if net > max_labels || bytes > limits.max_store_memory_bytes {
            return Err(err(ErrorKind::ResourceLimit, "active control labels limit"));
        }
        Ok(())
    }
    #[inline]
    pub(crate) fn push_label(
        &mut self,
        labels: &mut Vec<execution::Label>,
        label: execution::Label,
    ) -> Result<()> {
        self.check_label_budget(1)?;
        labels
            .try_reserve(1)
            .map_err(|_| err(ErrorKind::ResourceLimit, "label stack allocation failed"))?;
        labels.push(label);
        self.active_labels = self.active_labels.saturating_add(1);
        Ok(())
    }
    #[inline]
    pub(crate) fn acquire_labels(&mut self, count: usize) {
        self.active_labels = self.active_labels.saturating_add(count);
    }
    #[inline]
    pub(crate) fn release_labels(&mut self, count: usize) {
        self.active_labels = self.active_labels.saturating_sub(count);
    }
    fn check<T>(&self, h: Handle, arena: &arena::Arena<T>) -> Result<usize> {
        if h.store != self.id || arena.generation(h.index) != Some(h.generation) {
            Err(err(ErrorKind::Host, "foreign or stale handle"))
        } else {
            Ok(h.index)
        }
    }
    /// Reads the current value of a global owned by this store.
    pub fn get_global(&self, g: Global) -> Result<Value> {
        Ok(self.globals[self.check(g.0, &self.globals)?].value)
    }
    /// `get_global` with one arena lookup.
    #[cfg(not(feature = "execution-reference"))]
    #[inline(always)]
    fn global_value(&self, g: Global) -> Result<Value> {
        match self.globals.get_live(g.0.index, g.0.generation) {
            Some(slot) if g.0.store == self.id => Ok(slot.value),
            _ => Err(err(ErrorKind::Host, "foreign or stale handle")),
        }
    }
    /// Writes a new value to a mutable global owned by this store.
    pub fn set_global(&mut self, g: Global, v: Value) -> Result<()> {
        self.validate_value(v)?;
        let i = self.check(g.0, &self.globals)?;
        let matches = if let (Some(ii), ValType::Ref(r)) =
            (self.globals[i].instance, self.globals[i].ty.value)
        {
            self.gc_matches(ii, v, r)?
        } else {
            matches_type(v, self.globals[i].ty.value)
        };
        if !self.globals[i].ty.mutable || !matches {
            return Err(err(ErrorKind::Host, "global type or mutability mismatch"));
        }
        self.globals[i].value = v;
        Ok(())
    }
    /// Copies `len` bytes starting at `offset` from linear memory `m`.
    pub fn read_memory(&self, m: Memory, offset: u64, len: usize) -> Result<Vec<u8>> {
        #[cfg(feature = "performance-counters")]
        self.perf.record(perf::Event::ReadVec, 1);
        let i = self.check(m.0, &self.mems)?;
        self.mems[i].read(offset, len)
    }
}
impl Instance {
    /// Looks up a single exported entity by `name` in `s`.
    pub fn export(self, s: &Store, name: &str) -> Result<External> {
        let i = s.check(self.0, &s.instances)?;
        s.instances[i]
            .exports
            .get(name)
            .copied()
            .ok_or_else(|| err(ErrorKind::Link, "unknown export"))
    }
    /// Returns all exported `(name, handle)` pairs of this instance in `s`.
    pub fn exports(self, s: &Store) -> Result<Vec<(String, External)>> {
        let i = s.check(self.0, &s.instances)?;
        Ok(s.instances[i]
            .exports
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect())
    }
}
/// Import registry used to resolve named module imports and instantiate [`Module`]s.
pub struct Linker {
    engine: u64,
    defs: HashMap<(String, String), External>,
}
mod linker;

fn limits_match(a: Limits, b: Limits) -> bool {
    a.min >= b.min && b.max.is_none_or(|m| a.max.is_some_and(|x| x <= m))
}
fn matches_type(v: Value, t: ValType) -> bool {
    v.ty() == t
        || matches!(
            (v, t),
            (
                Value::Ref(RefValue::Func(_)),
                ValType::Ref(RefType {
                    heap: HeapType::Func,
                    ..
                })
            )
        )
}
fn range(off: u64, n: usize, len: usize) -> Result<std::ops::Range<usize>> {
    let a = usize::try_from(off).map_err(|_| trap("out of bounds"))?;
    let b = a.checked_add(n).ok_or_else(|| trap("out of bounds"))?;
    if b > len {
        return Err(trap("out of bounds"));
    }
    Ok(a..b)
}
#[inline(always)]
fn address(v: Value) -> Result<u64> {
    match v {
        Value::I32(x) => Ok(x as u32 as u64),
        Value::I64(x) => Ok(x as u64),
        _ => Err(trap("expected integer address")),
    }
}
#[inline(always)]
fn pop(s: &mut Vec<Value>) -> Result<Value> {
    s.pop().ok_or_else(|| trap("operand stack underflow"))
}
fn eval_const(s: &mut Store, i: &Inst, ops: &[Instruction]) -> Result<Value> {
    let mut v = vec![];
    for op in ops {
        #[cfg(feature = "opcode-coverage")]
        crate::coverage::record(op.opcode);
        match (&op.opcode, &op.immediate) {
            (0x41, Immediate::I32(x)) => v.push(Value::I32(*x)),
            (0x42, Immediate::I64(x)) => v.push(Value::I64(*x)),
            (0x43, Immediate::F32(x)) => v.push(Value::F32(*x)),
            (0x44, Immediate::F64(x)) => v.push(Value::F64(*x)),
            (0x23, Immediate::Index(x)) => v.push(s.get_global(i.globals[*x as usize])?),
            (0xd0, Immediate::Heap(h)) => v.push(Value::Ref(RefValue::Null(*h))),
            (0xd2, Immediate::Index(x)) => v.push(Value::Ref(RefValue::Func(i.funcs[*x as usize]))),
            (0xfb00..=0xfb26, _) => {
                let ii = s.instances.len();
                s.instances.push(i.clone());
                let result = s.gc_exec(ii, op, &mut v);
                s.instances.pop_unpublished();
                result?;
            }
            (0xb, _) => {}
            (n, _) if n & 0xff00 == 0xfd00 => simd::execute(*n, &op.immediate, &mut v)?,
            _ => numeric::exec(op.opcode, &mut v)?,
        }
    }
    if v.len() != 1 {
        return Err(trap("invalid constant expression result"));
    }
    Ok(v[0])
}
mod execution;
#[cfg(feature = "execution-reference")]
mod reference;
#[cfg(feature = "execution-reference")]
pub use execution::cursor::{
    DiagnosticFrame, DiagnosticSnapshot, DiagnosticValue, ExecutionCursor,
};

impl Store {
    /// Creates a host function with an abstract [`FuncType`] signature that does not require [`Store`] access.
    pub fn create_host_func(
        &mut self,
        ty: FuncType,
        callback: impl Fn(&[Value]) -> Result<Vec<Value>> + Send + Sync + 'static,
    ) -> Result<Func> {
        self.reserve_objects(1)?;
        let f = Func(self.h(self.funcs.len()));
        self.funcs.push(Function {
            host_type_instance: None,
            host_type_module: None,
            canonical: self.canonical_func(&ty)?,
            ty: Arc::new(ty),
            instance: 0,
            body: 0,
            host: Some(Arc::new(move |_, args| {
                callback(args).map(RunOutcome::Returned)
            })),
        });
        Ok(f)
    }
    /// Allocates a host global with the given [`GlobalType`] and initial `value`.
    pub fn create_global(&mut self, ty: GlobalType, value: Value) -> Result<Global> {
        if matches!(
            ty.value,
            ValType::Ref(RefType {
                heap: HeapType::Defined(_) | HeapType::ExactDefined(_),
                ..
            })
        ) {
            return Err(err(
                ErrorKind::Host,
                "host global requires an abstract reference type",
            ));
        }
        self.reserve_objects(1)?;
        self.validate_value(value)?;
        let valid = match ty.value {
            ValType::Ref(r) => self.gc_matches(usize::MAX, value, r)?,
            _ => matches_type(value, ty.value),
        };
        if !valid {
            return Err(err(ErrorKind::Host, "global type mismatch"));
        }
        let g = Global(self.h(self.globals.len()));
        self.globals.push(Glob {
            instance: None,
            ty,
            value,
        });
        Ok(g)
    }
    /// Allocates a host linear memory with the given [`MemoryType`], subject to engine feature and resource limits.
    pub fn create_memory(&mut self, ty: MemoryType) -> Result<Memory> {
        self.reserve_objects(1)?;
        let features = self.engine.config.features;
        if (ty.shared && !features.threads)
            || (ty.index_type == IndexType::I64 && !features.memory64)
            || (ty.page_size_log2 != 16 && !features.custom_page_sizes)
        {
            return Err(err(
                ErrorKind::DisabledFeature,
                "host memory feature disabled",
            ));
        }
        if ty.shared && ty.limits.max.is_none() {
            return Err(err(ErrorKind::Host, "shared memory requires maximum"));
        }
        if !matches!(ty.page_size_log2, 0 | 16)
            || !ty.limits.is_valid()
            || ty.limits.min > self.engine.config.limits.max_memory_pages
        {
            return Err(err(ErrorKind::ResourceLimit, "memory limits"));
        }
        let n = ty
            .limits
            .min
            .checked_mul(1u64.checked_shl(ty.page_size_log2 as u32).unwrap_or(0))
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| err(ErrorKind::ResourceLimit, "memory size"))?;
        self.reserve_memory(n as u64)?;
        if n as u64 > self.engine.config.limits.max_memory_bytes {
            return Err(err(ErrorKind::ResourceLimit, "memory byte limit"));
        }

        let m = Memory(self.h(self.mems.len()));
        self.mems.push(Mem::new(ty, n)?);
        Ok(m)
    }
    /// Reads the element at `index` from `table`.
    pub fn read_table(&self, table: Table, index: u64) -> Result<Value> {
        let i = self.check(table.0, &self.tabs)?;
        self.tabs[i]
            .values
            .get(usize::try_from(index).map_err(|_| trap("table out of bounds"))?)
            .copied()
            .ok_or_else(|| trap("table out of bounds"))
    }
    /// Writes `value` into `table` at `index`, validating handle ownership and element subtyping.
    pub fn write_table(&mut self, table: Table, index: u64, value: Value) -> Result<()> {
        let i = self.check(table.0, &self.tabs)?;
        self.validate_value(value)?;
        let valid = self.gc_matches(
            self.tabs[i].instance.unwrap_or(usize::MAX),
            value,
            self.tabs[i].ty.element,
        )?;
        if !valid {
            return Err(err(ErrorKind::Host, "table value type mismatch"));
        }
        let slot = self.tabs[i]
            .values
            .get_mut(usize::try_from(index).map_err(|_| trap("table out of bounds"))?)
            .ok_or_else(|| trap("table out of bounds"))?;
        *slot = value;
        Ok(())
    }
    /// Allocates a host table initialized to null references of `ty.element`.
    pub fn create_table(&mut self, ty: TableType) -> Result<Table> {
        if matches!(
            ty.element.heap,
            HeapType::Defined(_) | HeapType::ExactDefined(_)
        ) {
            return Err(err(
                ErrorKind::Host,
                "host table requires an abstract reference type",
            ));
        }
        self.reserve_objects(1)?;
        let features = self.engine.config.features;
        if (ty.index_type == IndexType::I64 && !features.memory64)
            || (ty.element.heap != HeapType::Func && !features.reference_types)
            || (matches!(
                ty.element.heap,
                HeapType::Defined(_) | HeapType::ExactDefined(_)
            ) && !features.function_references)
        {
            return Err(err(
                ErrorKind::DisabledFeature,
                "host table feature disabled",
            ));
        }
        if !ty.element.nullable {
            return Err(err(ErrorKind::Host, "table element has no default value"));
        }
        if !ty.limits.is_valid() || ty.limits.min > self.engine.config.limits.max_table_elements {
            return Err(err(ErrorKind::ResourceLimit, "table limits"));
        }
        self.reserve_table(ty.limits.min)?;
        let mut values = Vec::new();
        let n = usize::try_from(ty.limits.min)
            .map_err(|_| err(ErrorKind::ResourceLimit, "table size"))?;
        values
            .try_reserve_exact(n)
            .map_err(|_| err(ErrorKind::ResourceLimit, "table allocation"))?;
        values.resize(n, Value::zero(ValType::Ref(ty.element)));
        let t = Table(self.h(self.tabs.len()));
        self.tabs.push(Tab {
            instance: None,
            ty,
            values,
        });
        Ok(t)
    }
    /// Writes `bytes` into linear memory `m` starting at `offset`.
    pub fn write_memory(&mut self, m: Memory, offset: u64, bytes: &[u8]) -> Result<()> {
        let i = self.check(m.0, &self.mems)?;
        let r = range(offset, bytes.len(), self.mems[i].len()?)?;
        let _ = r;
        self.mems[i].write(offset, bytes)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn module(code: &[u8], params: &[u8], results: &[u8]) -> Vec<u8> {
        fn leb(out: &mut Vec<u8>, mut n: usize) {
            loop {
                let byte = (n & 0x7f) as u8;
                n >>= 7;
                if n == 0 {
                    out.push(byte);
                    break;
                }
                out.push(byte | 0x80);
            }
        }
        fn sec(out: &mut Vec<u8>, id: u8, p: &[u8]) {
            out.push(id);
            leb(out, p.len());
            out.extend(p)
        }
        let mut out = b"\0asm\x01\0\0\0".to_vec();
        let mut t = vec![1, 0x60, params.len() as u8];
        t.extend(params);
        t.push(results.len() as u8);
        t.extend(results);
        sec(&mut out, 1, &t);
        sec(&mut out, 3, &[1, 0]);
        sec(&mut out, 7, &[1, 1, b'f', 0, 0]);
        let mut c = vec![1];
        leb(&mut c, code.len() + 1);
        c.push(0);
        c.extend(code);
        sec(&mut out, 10, &c);
        out
    }
    fn run(bytes: &[u8], args: &[Value]) -> Result<RunOutcome> {
        let e = Engine::new(Config::default())?;
        let m = e.compile(bytes)?;
        let mut s = Store::new(&e);
        let i = Linker::new(&e).instantiate(&mut s, &m)?;
        let External::Func(f) = i.export(&s, "f")? else {
            panic!()
        };
        s.invoke(f, args)
    }
    #[test]
    fn t050_integer_add_wraps() {
        assert_eq!(
            run(
                &module(&[0x20, 0, 0x41, 1, 0x6a, 0xb], &[0x7f], &[0x7f]),
                &[Value::I32(i32::MAX)]
            )
            .unwrap(),
            RunOutcome::Returned(vec![Value::I32(i32::MIN)])
        );
    }
    fn run_with(bytes: &[u8], args: &[Value], limits: ResourceLimits) -> Result<RunOutcome> {
        let e = Engine::new(Config {
            limits,
            ..Config::default()
        })?;
        let m = e.compile(bytes)?;
        let mut s = Store::new(&e);
        let i = Linker::new(&e).instantiate(&mut s, &m)?;
        let External::Func(f) = i.export(&s, "f")? else {
            panic!()
        };
        s.invoke(f, args)
    }
    /// Fused expressions behave exactly as the instructions they cover run one
    /// at a time: the same fuel, the same memory effects before fuel runs out,
    /// the same operand-stack limit and the same traps. The unfused reference
    /// is the same code with a nop after every instruction, which no group of
    /// the lowered Decoded tier contains.
    #[cfg(not(feature = "execution-reference"))]
    #[test]
    fn fused_expressions_match_unfused_instructions() {
        for lowered in [false, true] {
            fused_expressions_match(lowered)
        }
    }
    #[cfg(not(feature = "execution-reference"))]
    fn fused_expressions_match(lowered: bool) {
        let fused = include_bytes!("../tests/fixtures/fused-expressions.wasm").as_slice();
        let plain = include_bytes!("../tests/fixtures/fused-expressions-nops.wasm").as_slice();
        let run =
            |bytes: &[u8], name: &str, args: &[Value], fuel: Option<u64>, height: Option<usize>| {
                let mut config = Config::default();
                config.limits.fuel = fuel;
                if let Some(height) = height {
                    config.limits.max_stack_height = height;
                }
                let e = Engine::new(config).unwrap();
                let m = match e.compile(bytes) {
                    Ok(m) => m,
                    Err(error) => return (Err(error.message), vec![]),
                };
                // Lowered: every body of the fused module, as once warm; otherwise
                // its bodies stay cold and run from their source instructions.
                if lowered && bytes == fused {
                    for body in 0..m.data.lowered.len() {
                        m.data.lowered[body].get_or_init(|| execution::lowered::lower(&m, body));
                    }
                }
                let mut s = Store::new(&e);
                let i = Linker::new(&e).instantiate(&mut s, &m).unwrap();
                let External::Func(f) = i.export(&s, name).unwrap() else {
                    panic!()
                };
                let result = match s.invoke(f, args) {
                    Ok(RunOutcome::Returned(values)) => Ok(values),
                    Ok(other) => panic!("{other:?}"),
                    Err(error) => Err(format!("{:?}: {}", error.kind, error.message)),
                };
                let External::Memory(memory) = i.export(&s, "mem").unwrap() else {
                    panic!()
                };
                (result, s.read_memory(memory, 0, 128).unwrap())
            };
        let args = [Value::I32(5), Value::I64(100)];
        // 44 instructions and the function's end.
        let complete = run(fused, "f", &args, Some(45), None);
        assert_eq!(complete.0, Ok(vec![Value::I64(787)]));
        assert_eq!(complete, run(plain, "f", &args, Some(89), None));
        for fuel in 0..45 {
            let partial = run(fused, "f", &args, Some(fuel), None);
            assert!(
                partial.0.as_ref().unwrap_err().contains("fuel"),
                "fuel {fuel}: {:?}",
                partial.0
            );
            assert_eq!(
                partial,
                run(plain, "f", &args, Some(2 * fuel), None),
                "fuel {fuel}"
            );
            if fuel > 0 {
                assert_eq!(
                    partial,
                    run(plain, "f", &args, Some(2 * fuel - 1), None),
                    "fuel {fuel}"
                );
            }
        }
        for height in 0..16 {
            let limited = run(fused, "deep", &args, None, Some(height));
            assert_eq!(
                limited,
                run(plain, "deep", &args, None, Some(height)),
                "height {height}"
            );
        }
        assert!(
            run(fused, "deep", &args, None, Some(6))
                .0
                .unwrap_err()
                .contains("stack")
        );
        assert_eq!(
            run(fused, "deep", &args, None, Some(16)).0,
            Ok(vec![Value::I64(787)])
        );
        // h's pairs: 31 instructions and the end, each effect stored.
        let complete = run(fused, "h", &[Value::I32(5)], Some(32), None);
        assert_eq!(complete.0, Ok(vec![]));
        assert_eq!((&complete.1[4..16]), [1, 0, 0, 0, 5, 0, 0, 0, 10, 0, 0, 0]);
        assert_eq!(complete, run(plain, "h", &[Value::I32(5)], Some(63), None));
        for fuel in 0..32 {
            let partial = run(fused, "h", &[Value::I32(5)], Some(fuel), None);
            assert!(
                partial.0.as_ref().unwrap_err().contains("fuel"),
                "h fuel {fuel}: {:?}",
                partial.0
            );
            assert_eq!(
                partial,
                run(plain, "h", &[Value::I32(5)], Some(2 * fuel), None),
                "h fuel {fuel}"
            );
        }
        // g's conditionals: 61 instructions run, the last a br_if out of the
        // function; skipped ends of false ifs are charged as they run.
        let complete = run(fused, "g", &args, Some(61), None);
        assert_eq!(complete.0, Ok(vec![Value::I64(30)]));
        assert_eq!(complete.0, run(plain, "g", &args, None, None).0);
        for fuel in 0..61 {
            let partial = run(fused, "g", &args, Some(fuel), None).0;
            assert!(
                partial.as_ref().unwrap_err().contains("fuel"),
                "g fuel {fuel}: {partial:?}"
            );
        }
        for height in 0..16 {
            let limited = run(fused, "deepg", &args, None, Some(height));
            assert_eq!(
                limited,
                run(plain, "deepg", &args, None, Some(height)),
                "g height {height}"
            );
        }
        assert_eq!(
            run(fused, "deepg", &args, None, Some(16)).0,
            Ok(vec![Value::I64(30)])
        );
        for (name, address) in [
            ("load", 65532),
            ("load", 65536),
            ("store", 65534),
            ("store", -1),
        ] {
            let fused = run(fused, name, &[Value::I32(address)], None, None);
            assert_eq!(
                fused,
                run(plain, name, &[Value::I32(address)], None, None),
                "{name} {address}"
            );
            assert!(
                fused.0.is_err() || name == "load" && address == 65532,
                "{name} {address}"
            );
        }
    }
    /// A body runs from its source instructions until it has run `WARM`
    /// times its length (at least `WARM_MIN` instructions), then is lowered
    /// in the middle of its loop, with the same result.
    #[cfg(not(feature = "execution-reference"))]
    #[test]
    fn cold_bodies_are_lowered_once_warm() {
        let code = [
            0x02, 0x40, 0x03, 0x40, 0x20, 0, 0x45, 0x0d, 1, 0x20, 0, 0x41, 1, 0x6b, 0x21, 0, 0x0c,
            0, 0x0b, 0x0b, 0x20, 0, 0x0b,
        ];
        let bytes = module(&code, &[0x7f], &[0x7f]);
        let e = Engine::new(Config::default()).unwrap();
        let m = e.compile(&bytes).unwrap();
        let mut s = Store::new(&e);
        let i = Linker::new(&e).instantiate(&mut s, &m).unwrap();
        let External::Func(f) = i.export(&s, "f").unwrap() else {
            panic!()
        };
        // 8 * 5 + 7 instructions: still cold.
        assert_eq!(
            s.invoke(f, &[Value::I32(5)]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(0)])
        );
        assert!(m.data.lowered[0].get().is_none());
        assert!(m.data.heat[0].load(std::sync::atomic::Ordering::Relaxed) > 0);
        // A long loop warms it within the call.
        assert_eq!(
            s.invoke(f, &[Value::I32(100)]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(0)])
        );
        assert!(m.data.lowered[0].get().is_some());
        assert_eq!(
            s.invoke(f, &[Value::I32(3)]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(0)])
        );
    }
    /// A 32-bit memory without a declared maximum cannot grow past 2^32
    /// bytes, even when the page limit would allow it.
    #[test]
    fn memory32_growth_stops_at_the_address_space() {
        let bytes = [
            0x00, 0x61, 0x73, 0x6d, 1, 0, 0, 0, // header
            1, 5, 1, 0x60, 0, 1, 0x7f, // type () -> i32
            3, 2, 1, 0, // function
            5, 3, 1, 0, 1, // memory 1 page, no maximum
            7, 5, 1, 1, b'f', 0, 0, // export "f"
            10, 10, 1, 8, 0, 0x41, 0x80, 0x80, 0x04, 0x40, 0, 0x0b, // memory.grow 65536
        ];
        let mut config = Config::default();
        config.limits.max_memory_pages = 1 << 20;
        config.limits.max_memory_bytes = u64::MAX;
        let e = Engine::new(config).unwrap();
        let m = e.compile(&bytes).unwrap();
        let mut s = Store::new(&e);
        let i = Linker::new(&e).instantiate(&mut s, &m).unwrap();
        let External::Func(f) = i.export(&s, "f").unwrap() else {
            panic!()
        };
        assert_eq!(
            s.invoke(f, &[]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(-1)])
        );
    }
    /// A long cold body executes straight-line from source instructions, warms,
    /// and lowers once it crosses the heat threshold.
    #[cfg(not(feature = "execution-reference"))]
    #[test]
    fn long_cold_bodies_run_and_warm() {
        let n = (1 << 16) + 100;
        let mut code = vec![0x01; n];
        code.extend([
            0x02, 0x40, 0x03, 0x40, 0x20, 0, 0x45, 0x0d, 1, 0x20, 0, 0x41, 1, 0x6b, 0x21, 0, 0x0c,
            0, 0x0b, 0x0b, 0x20, 0, 0x0b,
        ]);
        let bytes = module(&code, &[0x7f], &[0x7f]);
        let e = Engine::new(Config::default()).unwrap();
        let m = e.compile(&bytes).unwrap();
        let mut s = Store::new(&e);
        let i = Linker::new(&e).instantiate(&mut s, &m).unwrap();
        let External::Func(f) = i.export(&s, "f").unwrap() else {
            panic!()
        };
        assert_eq!(
            s.invoke(f, &[Value::I32(3)]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(0)])
        );
        assert!(m.data.lowered[0].get().is_none());
        // Enough iterations past the static ops to reach four times its length.
        let iterations = (4 * code.len() / 8 + 1) as i32;
        assert_eq!(
            s.invoke(f, &[Value::I32(iterations)]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(0)])
        );
        assert_eq!(
            s.invoke(f, &[Value::I32(5)]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(0)])
        );
        assert!(m.data.lowered[0].get().is_some());
        // Every instruction is counted once, cold or lowered, before or past
        // the static ops: n nops, 8 per iteration and 7 more.
        #[cfg(feature = "performance-counters")]
        {
            let m = e.compile(&bytes).unwrap();
            let mut fresh = Store::new(&e);
            let i = Linker::new(&e).instantiate(&mut fresh, &m).unwrap();
            let External::Func(f) = i.export(&fresh, "f").unwrap() else {
                panic!()
            };
            fresh.invoke(f, &[Value::I32(5)]).unwrap();
            assert_eq!(
                fresh.performance_counters().source_dispatches,
                (n + 8 * 5 + 7) as u64
            );
            fresh.invoke(f, &[Value::I32(iterations)]).unwrap();
            fresh.invoke(f, &[Value::I32(5)]).unwrap();
            assert!(m.data.lowered[0].get().is_some());
            let total = (n + 8 * 5 + 7) as u64 * 2 + (n + 8 * iterations as usize + 7) as u64;
            assert_eq!(fresh.performance_counters().source_dispatches, total);
        }
        let limits = ResourceLimits {
            fuel: Some(n as u64 + 8 * 5 + 7),
            ..ResourceLimits::default()
        };
        assert!(run_with(&bytes, &[Value::I32(5)], limits).is_ok());
        let limits = ResourceLimits {
            fuel: Some(n as u64 + 8 * 5 + 6),
            ..ResourceLimits::default()
        };
        assert!(run_with(&bytes, &[Value::I32(5)], limits).is_err());
    }
    #[cfg(not(any(feature = "compact-executor", feature = "register-executor")))]
    #[test]
    fn default_compile_skips_eager_function_plans() {
        let bytes = module(&[0x41, 1, 0x0b], &[], &[0x7f]);
        let engine = Engine::new(Config::default()).unwrap();
        let compiled = engine.compile(&bytes).unwrap();
        assert!(compiled.data.plans.is_none());
    }
    /// Counting loop: block, loop, then per iteration local.get, i32.eqz,
    /// br_if 1, local.get, i32.const 1, i32.sub, local.set, br 0; the exit
    /// takes local.get, i32.eqz, br_if 1, then local.get and the function end.
    /// Every executed instruction costs one unit of fuel, whichever path of
    /// the interpreter runs it.
    #[test]
    fn straight_line_runs_charge_fuel_per_instruction() {
        let code = [
            0x02, 0x40, 0x03, 0x40, 0x20, 0, 0x45, 0x0d, 1, 0x20, 0, 0x41, 1, 0x6b, 0x21, 0, 0x0c,
            0, 0x0b, 0x0b, 0x20, 0, 0x0b,
        ];
        let bytes = module(&code, &[0x7f], &[0x7f]);
        // From n = 8 the body warms up and is lowered within the call.
        for n in [0u64, 1, 5, 8, 9, 20, 200] {
            let needed = 8 * n + 7;
            for fuel in needed.saturating_sub(3)..=needed + 2 {
                let limits = ResourceLimits {
                    fuel: Some(fuel),
                    ..ResourceLimits::default()
                };
                let outcome = run_with(&bytes, &[Value::I32(n as i32)], limits);
                if fuel >= needed {
                    assert_eq!(
                        outcome.unwrap(),
                        RunOutcome::Returned(vec![Value::I32(0)]),
                        "n={n} fuel={fuel}"
                    );
                } else {
                    let error = outcome.unwrap_err();
                    assert_eq!(error.kind, ErrorKind::ResourceLimit, "n={n} fuel={fuel}");
                    assert!(error.message.contains("fuel"), "n={n} fuel={fuel}: {error}");
                }
            }
        }
    }
    #[test]
    fn t045_branch_preserves_results() {
        assert_eq!(
            run(
                &module(&[2, 0x7f, 0x41, 7, 0xc, 0, 0x41, 9, 0xb, 0xb], &[], &[0x7f]),
                &[]
            )
            .unwrap(),
            RunOutcome::Returned(vec![Value::I32(7)])
        );
    }
    #[test]
    fn t050_division_traps() {
        assert_eq!(
            run(&module(&[0x41, 1, 0x41, 0, 0x6d, 0xb], &[], &[0x7f]), &[])
                .unwrap_err()
                .kind,
            ErrorKind::Trap
        );
    }
    #[test]
    fn t007_foreign_handles_rejected() {
        let e = Engine::new(Config::default()).unwrap();
        let mut a = Store::new(&e);
        let b = Store::new(&e);
        let g = a
            .create_global(
                GlobalType {
                    value: ValType::I32,
                    mutable: false,
                },
                Value::I32(3),
            )
            .unwrap();
        assert_eq!(b.get_global(g).unwrap_err().kind, ErrorKind::Host);
    }
    #[test]
    fn t054_calls_use_explicit_frames() {
        let mut cfg = Config::default();
        cfg.limits.max_call_depth = 32;
        let e = Engine::new(cfg).unwrap();
        let m = e.compile(&module(&[0x10, 0, 0xb], &[], &[])).unwrap();
        let mut s = Store::new(&e);
        let i = Linker::new(&e).instantiate(&mut s, &m).unwrap();
        let External::Func(f) = i.export(&s, "f").unwrap() else {
            panic!()
        };
        assert_eq!(s.invoke(f, &[]).unwrap_err().kind, ErrorKind::ResourceLimit);
    }
    #[test]
    fn t052_float_signed_zero_min() {
        let mut s = vec![Value::F32(0), Value::F32(0x80000000)];
        numeric::exec(0x96, &mut s).unwrap();
        assert_eq!(s, vec![Value::F32(0x80000000)]);
    }
    #[test]
    fn t043_memory_ranges_checked() {
        let e = Engine::new(Config::default()).unwrap();
        let mut s = Store::new(&e);
        let m = s
            .create_memory(MemoryType {
                limits: Limits::new(1, Some(1)),
                ..Default::default()
            })
            .unwrap();
        s.write_memory(m, 65535, &[42]).unwrap();
        assert_eq!(s.read_memory(m, 65535, 1).unwrap(), [42]);
        assert!(s.read_memory(m, u64::MAX, 2).is_err());
    }
}

impl Store {
    /// Registers an explicit host root keeping any reference inside `value` alive across GC cycles.
    pub fn root_value(&self, value: Value) -> Result<ValueRootToken> {
        self.validate_value(value)?;
        let mut roots = self
            .value_roots
            .lock()
            .map_err(|_| err(ErrorKind::Host, "host roots poisoned"))?;
        roots.retain(|r| r.strong_count() != 0);
        if roots.len() >= self.engine.config.limits.max_gc_mark_work {
            return Err(err(ErrorKind::ResourceLimit, "host root limit"));
        }
        roots
            .try_reserve(1)
            .map_err(|_| err(ErrorKind::ResourceLimit, "host root allocation"))?;
        let root = Arc::new(value);
        roots.push(Arc::downgrade(&root));
        Ok(ValueRootToken(root))
    }
    /// Returns the total bytes currently charged to live guest GC objects in this store.
    pub fn gc_payload_bytes(&self) -> usize {
        self.gc.bytes()
    }
    /// Registers an explicit host [`RootToken`] keeping `r` alive across GC cycles.
    pub fn root(&self, r: GcRef) -> Result<RootToken> {
        self.gc.root(r)
    }
    /// Runs a tracing garbage-collection cycle reclaiming unreachable GC objects, exceptions, continuations, and owned external references.
    pub fn collect(&mut self) -> Result<CollectionStats> {
        let mut values = Vec::new();
        let cap = self.engine.config.limits.max_gc_mark_work;
        let mut add = |value: Value| -> Result<()> {
            if !matches!(value, Value::Ref(_)) {
                return Ok(());
            }
            if values.len() >= cap {
                return Err(err(ErrorKind::ResourceLimit, "GC root provider work limit"));
            }
            values
                .try_reserve(1)
                .map_err(|_| err(ErrorKind::ResourceLimit, "GC roots allocation"))?;
            values.push(value);
            Ok(())
        };
        for value in self
            .active_roots
            .iter()
            .flatten()
            .chain(self.published.iter())
        {
            add(*value)?;
        }
        {
            let mut registry = self
                .value_roots
                .lock()
                .map_err(|_| err(ErrorKind::Host, "host roots poisoned"))?;
            registry.retain(|r| r.strong_count() != 0);
            for root in registry.iter().filter_map(|r| r.upgrade()) {
                add(*root)?;
            }
        }
        for global in &self.globals {
            add(global.value)?;
        }
        for table in &self.tabs {
            for value in &table.values {
                add(*value)?;
            }
        }
        for instance in &self.instances {
            for segment in instance.elems.iter().flatten() {
                for value in segment {
                    add(*value)?;
                }
            }
        }
        let roots = self.trace_exceptions(&values)?;
        let stats = self.gc.collect(roots)?;
        self.continuations.retain(|r, _| self.gc.get(*r).is_ok());
        let mut external = std::collections::HashSet::new();
        for value in values
            .iter()
            .chain(self.gc.live_values())
            .chain(self.exceptions.iter().flat_map(|e| &e.payload))
        {
            if let Value::Ref(RefValue::Extern(r) | RefValue::InternalExtern(r)) = value {
                external.insert(*r);
            }
        }
        let unreachable: Vec<_> = self
            .externs
            .iter()
            .filter(|(_, r)| !external.contains(r))
            .map(|(identity, r)| (*identity, *r))
            .collect();
        for (identity, r) in unreachable {
            self.externs.remove(&identity);
            self.extern_objects.remove(r.0.index, r.0.generation);
        }

        Ok(stats)
    }
}

/// Host-callback context granting mutable access to the active [`Store`] during a host function call.
pub struct Caller<'a> {
    store: &'a mut Store,
}
impl Caller<'_> {
    /// Returns mutable access to the active [`Store`].
    pub fn store(&mut self) -> &mut Store {
        self.store
    }
    /// Reentrantly invokes another WebAssembly or host function inside the active store.
    pub fn invoke(&mut self, f: Func, args: &[Value]) -> Result<RunOutcome> {
        self.store.invoke(f, args)
    }
    /// Triggers a garbage-collection cycle while keeping the active call's arguments rooted.
    pub fn collect(&mut self) -> Result<CollectionStats> {
        self.store.collect()
    }
}
impl Store {
    /// Creates a host function that receives a [`Caller`] handle and returns normal result values.
    pub fn create_host_func_with_caller(
        &mut self,
        ty: FuncType,
        callback: impl Fn(&mut Caller<'_>, &[Value]) -> Result<Vec<Value>> + Send + Sync + 'static,
    ) -> Result<Func> {
        self.reserve_objects(1)?;
        let f = Func(self.h(self.funcs.len()));
        self.funcs.push(Function {
            host_type_instance: None,
            host_type_module: None,
            canonical: self.canonical_func(&ty)?,
            ty: Arc::new(ty),
            instance: 0,
            body: 0,
            host: Some(Arc::new(move |store, args| {
                callback(&mut Caller { store }, args).map(RunOutcome::Returned)
            })),
        });
        Ok(f)
    }
}

impl Store {
    /// Own a host resource until its external reference becomes unreachable.
    pub fn create_owned_extern_ref(
        &mut self,
        identity: u32,
        resource: impl std::any::Any + Send + Sync + 'static,
    ) -> Result<Value> {
        if self
            .externs
            .get(&identity)
            .is_some_and(|r| self.extern_objects[r.0.index].1.is_some())
        {
            return Err(err(
                ErrorKind::Host,
                "external identity already owns a resource",
            ));
        }
        let value = self.create_extern_ref(identity)?;
        let Value::Ref(RefValue::Extern(r)) = value else {
            unreachable!()
        };
        self.extern_objects[r.0.index].1 = Some(Arc::new(resource));
        Ok(value)
    }
    /// Creates or reuses a published `externref` [`Value`] associated with `identity`.
    pub fn create_extern_ref(&mut self, identity: u32) -> Result<Value> {
        let handle = if let Some(r) = self.externs.get(&identity) {
            *r
        } else {
            self.reserve_objects(1)?;
            let (index, generation) = self.extern_objects.insert((identity, None));
            let r = ExternRef(Handle {
                store: self.id,
                index,
                generation,
            });
            self.externs.insert(identity, r);
            r
        };
        let value = Value::Ref(RefValue::Extern(handle));
        self.publish_values(&[value]);
        Ok(value)
    }
}

impl Store {
    fn canonical_func(&self, ty: &FuncType) -> Result<CanonicalTypeId> {
        if ty.params.iter().chain(&ty.results).any(|t| {
            matches!(
                t,
                ValType::Ref(RefType {
                    heap: HeapType::Defined(_) | HeapType::ExactDefined(_),
                    ..
                })
            )
        }) {
            return Err(err(
                ErrorKind::Host,
                "concrete host reference types require create_typed_host_func with an Instance",
            ));
        }
        let group = TypeGroup {
            explicit: false,
            types: vec![SubType::final_type(CompositeType::Func(ty.clone()))],
        };
        let mut registry = self
            .engine
            .canonical
            .lock()
            .map_err(|_| err(ErrorKind::Host, "canonical registry poisoned"))?;
        Ok(registry.intern_group(&group, &[], self.engine.config.limits.max_type_work)?[0])
    }
}

impl Store {
    /// Creates a host function that receives a [`Caller`] handle and may return any [`RunOutcome`] (return, exception, or suspension).
    pub fn create_host_func_with_outcome(
        &mut self,
        ty: FuncType,
        callback: impl Fn(&mut Caller<'_>, &[Value]) -> Result<RunOutcome> + Send + Sync + 'static,
    ) -> Result<Func> {
        self.reserve_objects(1)?;
        let f = Func(self.h(self.funcs.len()));
        self.funcs.push(Function {
            host_type_instance: None,
            host_type_module: None,
            canonical: self.canonical_func(&ty)?,
            ty: Arc::new(ty),
            instance: 0,
            body: 0,
            host: Some(Arc::new(move |store, args| {
                callback(&mut Caller { store }, args)
            })),
        });
        Ok(f)
    }
}

fn lower_control(module: &ValidatedModule) -> Result<ControlMap> {
    let code = &module.decoded().code;
    for body in code {
        if body.instructions.len() >= ControlEntry::NONE as usize {
            return Err(err(
                ErrorKind::ResourceLimit,
                "function body too large for control map",
            ));
        }
    }
    let bodies = (0..code.len())
        .map(|_| std::sync::OnceLock::new())
        .collect();
    Ok(ControlMap {
        bodies,
        #[cfg(all(test, feature = "register-executor"))]
        overrides: Vec::new(),
    })
}

/// Computes the control entries of one validated body on demand.
fn body_control_slice(body: &wtime_validate::FunctionBody) -> Box<[ControlEntry]> {
    let mut map = vec![ControlEntry::EMPTY; body.instructions.len()];
    let mut open: Vec<(usize, Option<usize>)> = Vec::new();
    for (pc, i) in body.instructions.iter().enumerate() {
        match i.opcode {
            2..=4 | 6 | 0x1f => open.push((pc, None)),
            5 | 7 | 0x19 => {
                if let Some(top) = open.last_mut() {
                    top.1 = Some(pc)
                }
            }
            0xb => {
                if let Some((start, other)) = open.pop() {
                    map[start] = ControlEntry {
                        end: pc as u32,
                        other: other.map_or(ControlEntry::NONE, |other| other as u32),
                    }
                }
            }
            _ => {}
        }
    }
    map.into_boxed_slice()
}

impl Store {
    fn validate_value(&self, value: Value) -> Result<()> {
        match value {
            Value::Ref(RefValue::Func(f)) => {
                self.check(f.0, &self.funcs)?;
            }
            Value::Ref(RefValue::Gc(r) | RefValue::ExternGc(r)) => {
                self.gc.get(r)?;
            }
            Value::Ref(RefValue::Exn(r)) => {
                self.check(r.0, &self.exceptions)?;
            }
            Value::Ref(RefValue::Extern(r) | RefValue::InternalExtern(r)) => {
                self.check(r.0, &self.extern_objects)?;
            }
            _ => {}
        }
        Ok(())
    }
}
/// A shared memory capability that can be imported into another Store.
#[derive(Clone)]
pub struct ShareableMemory {
    engine: u64,
    ty: MemoryType,
    backend: shared_memory::SharedMemory,
}
impl Store {
    /// Extracts a thread-safe [`ShareableMemory`] handle from a shared linear memory in this store.
    pub fn share_memory(&self, memory: Memory) -> Result<ShareableMemory> {
        let i = self.check(memory.0, &self.mems)?;
        let m = &self.mems[i];
        if !m.ty.shared {
            return Err(err(ErrorKind::Host, "memory is not shared"));
        }
        let backend = m
            .shared
            .clone()
            .ok_or_else(|| err(ErrorKind::Host, "memory is not shared"))?;
        Ok(ShareableMemory {
            engine: self.engine.id,
            ty: m.ty,
            backend,
        })
    }
    /// Imports a [`ShareableMemory`] created under the same [`Engine`] into this store, returning a store-local [`Memory`] handle.
    pub fn import_shared_memory(&mut self, memory: &ShareableMemory) -> Result<Memory> {
        self.reserve_objects(1)?;
        if self.engine.id != memory.engine {
            return Err(err(ErrorKind::Host, "shared memory engine mismatch"));
        }
        if memory.backend.len()? as u64 > self.engine.config.limits.max_memory_bytes {
            return Err(err(ErrorKind::ResourceLimit, "memory byte limit"));
        }
        if !self.mems.iter().any(|m| {
            m.shared
                .as_ref()
                .is_some_and(|s| s.same_backing(&memory.backend))
        }) {
            self.reserve_memory(memory.backend.len()? as u64)?;
        }
        let h = Memory(self.h(self.mems.len()));
        let mut ty = memory.ty;
        ty.limits.min = (memory.backend.len()? as u64) >> ty.page_size_log2;
        self.mems.push(Mem {
            ty,
            bytes: linear::LinearBytes::default(),
            shared: Some(memory.backend.clone()),
        });
        Ok(h)
    }
}
#[cfg(test)]
mod shared_store_tests {
    use super::*;
    #[test]
    fn t134_two_host_threads_share_memory_without_foreign_handles() {
        let engine = Engine::new(Config::default()).unwrap();
        let mut first = Store::new(&engine);
        let m = first
            .create_memory(MemoryType {
                limits: Limits::new(1, Some(1)),
                shared: true,
                ..Default::default()
            })
            .unwrap();
        let token = first.share_memory(m).unwrap();
        let other_engine = engine.clone();
        std::thread::spawn(move || {
            let mut other = Store::new(&other_engine);
            let imported = other.import_shared_memory(&token).unwrap();
            other.write_memory(imported, 7, &[42]).unwrap();
            assert!(other.read_memory(m, 0, 1).is_err());
        })
        .join()
        .unwrap();
        assert_eq!(first.read_memory(m, 7, 1).unwrap(), [42]);
    }
    #[test]
    fn t005_feature_dependencies_checked_at_engine_boundary() {
        let mut cfg = Config::default();
        cfg.features.simd = false;
        cfg.features.relaxed_simd = true;
        assert_eq!(
            Engine::new(cfg).unwrap_err().kind,
            ErrorKind::DisabledFeature
        );
    }
    #[test]
    fn t052_signaling_nan_is_quieted_by_rounding() {
        for (op, initial, mask) in [
            (0x8d, Value::F32(0x7f800001), 0x00400000u64),
            (0x9d, Value::F64(0x7ff0000000000001), 0x0008000000000000),
        ] {
            let mut stack = vec![initial];
            numeric::exec(op, &mut stack).unwrap();
            let bits = match stack[0] {
                Value::F32(x) => x as u64,
                Value::F64(x) => x,
                _ => panic!(),
            };
            assert_ne!(bits & mask, 0);
        }
    }
}
#[cfg(test)]
mod host_tests {
    use super::*;
    #[test]
    fn t113_reentrant_host_collection_roots_arguments() {
        let engine = Engine::new(Config::default()).unwrap();
        let mut store = Store::new(&engine);
        let r = store
            .gc
            .allocate(
                gc::Object {
                    ty: canonical::CanonicalTypeId::test(engine.id, 0),
                    kind: gc::ObjectKind::Struct,
                    fields: vec![],
                    descriptor: None,
                },
                10,
            )
            .unwrap();
        let callback = store
            .create_host_func_with_caller(
                FuncType::new(
                    vec![ValType::Ref(RefType::new(false, HeapType::Any))],
                    vec![],
                ),
                |caller, args| {
                    caller.collect()?;
                    let Value::Ref(RefValue::Gc(r)) = args[0] else {
                        panic!()
                    };
                    caller.store().gc.get(r)?;
                    Ok(vec![])
                },
            )
            .unwrap();
        assert_eq!(
            store
                .invoke(callback, &[Value::Ref(RefValue::Gc(r))])
                .unwrap(),
            RunOutcome::Returned(vec![])
        );
    }
}
/// Runtime type descriptor for an [`External`] entity handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExternalType {
    /// Function signature.
    Func(FuncType),
    /// Linear memory descriptor (with `limits.min` reflecting current live size).
    Memory(MemoryType),
    /// Table descriptor (with `limits.min` reflecting current live length).
    Table(TableType),
    /// Global variable descriptor.
    Global(GlobalType),
    /// Tag signature.
    Tag(FuncType),
}
impl Store {
    /// Inspects the current [`ExternalType`] of an [`External`] handle owned by this store.
    pub fn external_type(&self, item: External) -> Result<ExternalType> {
        Ok(match item {
            External::Func(f) => ExternalType::Func(
                self.funcs[self.check(f.0, &self.funcs)?]
                    .ty
                    .as_ref()
                    .clone(),
            ),
            External::Memory(m) => {
                let m = &self.mems[self.check(m.0, &self.mems)?];
                let mut ty = m.ty;
                ty.limits.min = (m.len()? as u64) >> ty.page_size_log2;
                ExternalType::Memory(ty)
            }
            External::Table(t) => {
                let t = &self.tabs[self.check(t.0, &self.tabs)?];
                let mut ty = t.ty;
                ty.limits.min = t.values.len() as u64;
                ExternalType::Table(ty)
            }
            External::Global(g) => {
                ExternalType::Global(self.globals[self.check(g.0, &self.globals)?].ty)
            }
            External::Tag(t) => ExternalType::Tag(self.tags[self.check(t.0, &self.tags)?].clone()),
        })
    }
}
#[cfg(test)]
mod rollback_tests {
    use super::*;
    #[test]
    fn t043_start_trap_retires_private_allocations_preserving_import_writes() {
        let bytes = [
            0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 0x60, 0, 0, 2, 10, 1, 1, b'm', 3, b'm', b'e',
            b'm', 2, 0, 1, 3, 2, 1, 0, 8, 1, 0, 10, 12, 1, 10, 0, 0x41, 0, 0x41, 42, 0x3a, 0, 0, 0,
            0x0b,
        ];
        let e = Engine::new(Config::default()).unwrap();
        let module = e.compile(&bytes).unwrap();
        let mut s = Store::new(&e);
        let memory = s
            .create_memory(MemoryType {
                limits: Limits::new(1, None),
                ..Default::default()
            })
            .unwrap();
        let mut linker = Linker::new(&e);
        linker.define("m", "mem", External::Memory(memory)).unwrap();
        for _ in 0..5 {
            assert!(linker.instantiate(&mut s, &module).is_err());
            assert_eq!(s.funcs.live_len(), 0);
            assert_eq!(s.instances.live_len(), 0);
            assert_eq!(s.mems.live_len(), 1);
            assert_eq!(s.read_memory(memory, 0, 1).unwrap(), [42]);
        }
    }
}

impl Module {
    /// Observe bounded lazy-cache state without running guest code or pinning artifacts.
    /// Returns None for eager/default modules, unavailable bookkeeping or wrong owners.
    #[cfg(all(feature = "register-executor", feature = "execution-reference"))]
    pub fn register_cache_snapshot(&self) -> Option<RegisterCacheSnapshot> {
        self.data.register_cache.as_ref()?.snapshot(self)
    }

    /// Inspects optional `metadata.code.branch_hint` custom sections in this module.
    pub fn branch_hints(&self) -> wtime_validate::BranchHints {
        wtime_validate::inspect_branch_hints(self.data.inner.decoded())
    }

    /// The module's declared exports in declaration order: export name, kind,
    /// and index within its index space.
    ///
    /// This inspects validated module metadata without instantiating the module
    /// or executing any `start` function.
    pub fn exports(&self) -> Vec<(&str, ExternalKind, u32)> {
        self.data
            .inner
            .decoded()
            .exports
            .iter()
            .map(|export| (export.name.as_str(), export.kind, export.index))
            .collect()
    }

    /// The module's function imports in declaration order: import module,
    /// name, type index (for `Store::create_module_host_func`) and signature.
    /// Imports of other kinds are omitted.
    pub fn function_imports(&self) -> Vec<(&str, &str, TypeIdx, &FuncType)> {
        let decoded = self.data.inner.decoded();
        let mut types = decoded.type_groups.iter().flat_map(|group| &group.types);
        let types: Vec<&CompositeType> = types.by_ref().map(|t| &t.composite).collect();
        decoded
            .imports
            .iter()
            .filter_map(|import| {
                let (ImportKind::Func(index) | ImportKind::ExactFunc(index)) = import.kind else {
                    return None;
                };
                let CompositeType::Func(ty) = types.get(index.as_usize())? else {
                    return None;
                };
                Some((import.module.as_str(), import.name.as_str(), index, ty))
            })
            .collect()
    }
}
impl Instance {
    /// Returns the function handle at `index` in this instance's function index space.
    pub fn function(self, store: &Store, index: u32) -> Result<Func> {
        let i = store.check(self.0, &store.instances)?;
        store.instances[i]
            .funcs
            .get(index as usize)
            .copied()
            .ok_or_else(|| err(ErrorKind::Host, "function index out of bounds"))
    }
}

impl Store {
    fn publish_values(&mut self, values: &[Value]) {
        self.published.extend(
            values
                .iter()
                .copied()
                .filter(|v| matches!(v,Value::Ref(r) if !matches!(r,RefValue::Null(_)))),
        )
    }
    /// Release one Store-owned registration for each returned reference. RootToken registrations remain live.
    pub fn release_published(&mut self, values: &[Value]) {
        for value in values {
            if let Some(i) = self.published.iter().position(|v| v == value) {
                self.published.swap_remove(i);
            }
        }
    }
}
#[cfg(test)]
mod publication_tests {
    use super::*;
    #[test]
    fn t007_scalar_results_do_not_accumulate_roots() {
        let e = Engine::new(Config::default()).unwrap();
        let mut s = Store::new(&e);
        let f = s
            .create_host_func(FuncType::new(vec![], vec![ValType::I32]), |_| {
                Ok(vec![Value::I32(7)])
            })
            .unwrap();
        for _ in 0..1000 {
            s.invoke(f, &[]).unwrap();
        }
        assert!(s.published.is_empty());
    }
    #[test]
    fn t113_releasing_published_result_permits_collection() {
        let e = Engine::new(Config::default()).unwrap();
        let mut s = Store::new(&e);
        let r =
            s.gc.allocate(
                gc::Object {
                    ty: canonical::CanonicalTypeId::test(e.id, 0),
                    kind: gc::ObjectKind::Struct,
                    fields: vec![],
                    descriptor: None,
                },
                10,
            )
            .unwrap();
        let v = Value::Ref(RefValue::Gc(r));
        let f = s
            .create_host_func(FuncType::new(vec![], vec![v.ty()]), move |_| Ok(vec![v]))
            .unwrap();
        let RunOutcome::Returned(values) = s.invoke(f, &[]).unwrap() else {
            panic!()
        };
        assert_eq!(s.collect().unwrap().live, 1);
        s.release_published(&values);
        assert_eq!(s.collect().unwrap().live, 0);
    }
}
#[cfg(test)]
mod initialization_tests {
    use super::*;
    #[test]
    fn t043_earlier_data_writes_survive_later_segment_trap() {
        let mut bytes = b"\0asm\x01\0\0\0".to_vec();
        let import = [1, 1, b'm', 3, b'm', b'e', b'm', 2, 0, 1];
        bytes.extend([2, import.len() as u8]);
        bytes.extend(import);
        let data = [
            2, 0, 0x41, 0, 0xb, 3, b'a', b'b', b'c', 0, 0x41, 0x80, 0x80, 4, 0xb, 1, b'z',
        ];
        bytes.extend([11, data.len() as u8]);
        bytes.extend(data);
        let e = Engine::new(Config::default()).unwrap();
        let module = e.compile(&bytes).unwrap();
        let mut s = Store::new(&e);
        let memory = s
            .create_memory(MemoryType {
                limits: Limits::new(1, None),
                ..Default::default()
            })
            .unwrap();
        let mut linker = Linker::new(&e);
        linker.define("m", "mem", External::Memory(memory)).unwrap();
        assert!(linker.instantiate(&mut s, &module).is_err());
        assert_eq!(s.read_memory(memory, 0, 3).unwrap(), b"abc");
    }
}

fn table_range(off: u64, n: usize, len: usize) -> Result<std::ops::Range<usize>> {
    range(off, n, len).map_err(|_| Error::trap(TrapCode::TableOutOfBounds, "table out of bounds"))
}

/// Thread-safe, explicit cancellation for a Store's current execution.
#[derive(Clone, Default)]
pub struct CancellationToken(Arc<AtomicBool>);
impl CancellationToken {
    /// Requests cancellation of any ongoing or future execution on the associated [`Store`].
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release)
    }
    /// Clears a prior cancellation request so the associated [`Store`] may run again.
    pub fn reset(&self) {
        self.0.store(false, Ordering::Release)
    }
    /// Returns `true` if cancellation is currently requested.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}
impl Store {
    /// Returns a cloneable [`CancellationToken`] that can interrupt execution in this store from another thread.
    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancellation.clone()
    }
}
#[cfg(test)]
mod cancellation_tests {
    use super::*;
    #[test]
    fn t045_cancelled_execution_releases_frames_and_store_can_resume() {
        let e = Engine::new(Config::default()).unwrap();
        let bytes = [
            0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 0x60, 0, 0, 3, 2, 1, 0, 7, 5, 1, 1, b'f', 0, 0,
            10, 9, 1, 7, 0, 3, 0x40, 0xc, 0, 0xb, 0xb,
        ];
        let m = e.compile(&bytes).unwrap();
        let mut s = Store::new(&e);
        let i = Linker::new(&e).instantiate(&mut s, &m).unwrap();
        let External::Func(f) = i.export(&s, "f").unwrap() else {
            panic!()
        };
        let cancel = s.cancellation_token();
        let thread = std::thread::spawn(move || {
            let error = s.invoke(f, &[]).unwrap_err();
            assert_eq!(error.kind, ErrorKind::ResourceLimit);
            assert!(s.active_roots.is_empty());
            s
        });
        cancel.cancel();
        let mut s = thread.join().unwrap();
        cancel.reset();
        let host = s
            .create_host_func(FuncType::default(), |_| Ok(vec![]))
            .unwrap();
        assert_eq!(s.invoke(host, &[]).unwrap(), RunOutcome::Returned(vec![]));
    }
}

#[cfg(feature = "opcode-coverage")]
mod coverage;
#[cfg(feature = "opcode-coverage")]
pub use coverage::{clear_opcode_coverage, opcode_coverage};

impl Module {
    /// Development-only accepted/declined bodies, attempted work and retained
    /// artifact budget bytes (capacity-based, including metadata headers).
    /// None means no artifact was published; discarded work is unavailable.
    #[cfg(all(feature = "compact-executor", feature = "performance-counters"))]
    pub fn compact_preparation_counts(&self) -> Option<(usize, usize, usize, usize)> {
        self.data.compact.as_ref().map(|prepared| prepared.counts())
    }
    /// Bytes used by precomputed control destinations, excluding shared validated code.
    pub fn lowered_control_bytes(&self) -> usize {
        self.data.control.bytes()
    }
    /// Retained optional function hints, shared once across Module clones.
    pub fn function_plan_bytes(&self) -> usize {
        self.data.inner.function_bounds_bytes()
            + self.data.plans.as_ref().map_or(0, |p| p.retained_bytes)
    }
    /// Returns the original WebAssembly binary length in bytes.
    pub fn source_bytes(&self) -> usize {
        self.data.inner.decoded().bytes.len()
    }
}

impl Store {
    fn memory_usage(&self) -> Result<u64> {
        let mut total = 0u64;
        let mut seen: Vec<&shared_memory::SharedMemory> = vec![];
        for memory in &self.mems {
            if let Some(shared) = &memory.shared {
                if seen.iter().any(|old| old.same_backing(shared)) {
                    continue;
                }
                seen.push(shared)
            }
            total = total
                .checked_add(memory.len()? as u64)
                .ok_or_else(|| err(ErrorKind::ResourceLimit, "Store memory accounting overflow"))?;
        }
        Ok(total)
    }
    fn table_usage(&self) -> u64 {
        self.tabs.iter().map(|t| t.values.len() as u64).sum()
    }
    fn reserve_objects(&self, count: usize) -> Result<()> {
        let current = self.funcs.live_len()
            + self.mems.live_len()
            + self.tabs.live_len()
            + self.globals.live_len()
            + self.instances.live_len()
            + self.tags.live_len()
            + self.exceptions.live_len()
            + self.externs.len()
            + self.gc.live();
        if current
            .checked_add(count)
            .is_none_or(|n| n > self.engine.config.limits.max_store_objects)
        {
            return Err(err(ErrorKind::ResourceLimit, "Store object budget"));
        }
        Ok(())
    }
    fn reserve_memory(&self, bytes: u64) -> Result<()> {
        if self
            .memory_usage()?
            .checked_add(bytes)
            .is_none_or(|n| n > self.engine.config.limits.max_store_memory_bytes)
        {
            return Err(err(ErrorKind::ResourceLimit, "Store memory byte budget"));
        }
        Ok(())
    }
    fn reserve_table(&self, elements: u64) -> Result<()> {
        if self
            .table_usage()
            .checked_add(elements)
            .is_none_or(|n| n > self.engine.config.limits.max_store_table_elements)
        {
            return Err(err(ErrorKind::ResourceLimit, "Store table budget"));
        }
        Ok(())
    }
}
#[cfg(test)]
mod aggregate_budget_tests {
    use super::*;
    #[test]
    fn t036_live_object_budget_releases_with_retired_slot() {
        let mut cfg = Config::default();
        cfg.limits.max_store_objects = 2;
        let e = Engine::new(cfg).unwrap();
        let mut s = Store::new(&e);
        let ty = GlobalType {
            value: ValType::I32,
            mutable: false,
        };
        let a = s.create_global(ty, Value::I32(1)).unwrap();
        s.create_global(ty, Value::I32(2)).unwrap();
        assert_eq!(
            s.create_global(ty, Value::I32(3)).unwrap_err().kind,
            ErrorKind::ResourceLimit
        );
        s.globals.remove(a.0.index, a.0.generation).unwrap();
        assert!(s.get_global(a).is_err());
        assert!(s.create_global(ty, Value::I32(4)).is_ok());
    }
    #[test]
    fn t037_aggregate_memory_counts_shared_backing_once() {
        let mut cfg = Config::default();
        cfg.limits.max_store_memory_bytes = 2 * 65536;
        let e = Engine::new(cfg).unwrap();
        let mut s = Store::new(&e);
        let ty = MemoryType {
            limits: Limits::new(1, Some(1)),
            shared: true,
            ..Default::default()
        };
        let m = s.create_memory(ty).unwrap();
        let shared = s.share_memory(m).unwrap();
        s.import_shared_memory(&shared).unwrap();
        assert_eq!(s.memory_usage().unwrap(), 65536);
        s.create_memory(ty).unwrap();
        assert_eq!(
            s.create_memory(ty).unwrap_err().kind,
            ErrorKind::ResourceLimit
        );
        assert_eq!(s.memory_usage().unwrap(), 2 * 65536);
    }
    #[test]
    fn t038_aggregate_table_budget_and_nondefault_type() {
        let mut cfg = Config::default();
        cfg.limits.max_store_table_elements = 3;
        let e = Engine::new(cfg).unwrap();
        let mut s = Store::new(&e);
        let mut ty = TableType {
            limits: Limits::new(2, Some(4)),
            index_type: IndexType::I64,
            element: RefType::FUNCREF,
        };
        s.create_table(ty).unwrap();
        assert_eq!(
            s.create_table(ty).unwrap_err().kind,
            ErrorKind::ResourceLimit
        );
        ty.limits.min = 1;
        assert!(s.create_table(ty).is_ok());
        ty.element.nullable = false;
        assert_eq!(s.create_table(ty).unwrap_err().kind, ErrorKind::Host);
    }
}
#[cfg(test)]
mod embedding_tests {
    use super::*;
    #[test]
    fn t035_immutable_modules_recompile_and_share_across_threads() {
        let e = Engine::new(Config::default()).unwrap();
        let a = e.compile(b"\0asm\x01\0\0\0").unwrap();
        let b = e.compile(b"\0asm\x01\0\0\0").unwrap();
        assert_eq!(a.source_bytes(), b.source_bytes());
        let threads = (0..2)
            .map(|_| {
                let e = e.clone();
                let m = a.clone();
                std::thread::spawn(move || {
                    let mut s = Store::new(&e);
                    let i = Linker::new(&e).instantiate(&mut s, &m).unwrap();
                    assert!(i.exports(&s).unwrap().is_empty());
                })
            })
            .collect::<Vec<_>>();
        for thread in threads {
            thread.join().unwrap();
        }
        let other = Engine::new(Config::default()).unwrap();
        assert_eq!(
            Linker::new(&other)
                .instantiate(&mut Store::new(&other), &a)
                .unwrap_err()
                .kind,
            ErrorKind::Link
        );
    }
    #[test]
    fn t040_wrong_host_result_shape_is_host_failure() {
        let e = Engine::new(Config::default()).unwrap();
        let mut s = Store::new(&e);
        let f = s
            .create_host_func(FuncType::default(), |_| Ok(vec![Value::I32(1)]))
            .unwrap();
        assert_eq!(s.invoke(f, &[]).unwrap_err().kind, ErrorKind::Host);
    }
    #[test]
    fn t040_nested_host_to_guest_preserves_ordered_results() {
        let e = Engine::new(Config::default()).unwrap();
        let bytes = [
            0, 97, 115, 109, 1, 0, 0, 0, 1, 6, 1, 0x60, 0, 2, 0x7f, 0x7e, 3, 2, 1, 0, 7, 5, 1, 1,
            b'f', 0, 0, 10, 8, 1, 6, 0, 0x41, 7, 0x42, 9, 0xb,
        ];
        let m = e.compile(&bytes).unwrap();
        let mut s = Store::new(&e);
        let i = Linker::new(&e).instantiate(&mut s, &m).unwrap();
        let External::Func(guest) = i.export(&s, "f").unwrap() else {
            panic!()
        };
        let f = s
            .create_host_func_with_caller(
                FuncType::new(vec![], vec![ValType::I32, ValType::I64]),
                move |caller, _| {
                    let RunOutcome::Returned(values) = caller.invoke(guest, &[])? else {
                        return Err(err(ErrorKind::Host, "unexpected outcome"));
                    };
                    Ok(values)
                },
            )
            .unwrap();
        assert_eq!(
            s.invoke(f, &[]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(7), Value::I64(9)])
        );
    }
}

impl Store {
    /// Bind a host function to a validated type in an existing instance.
    pub fn create_typed_host_func(
        &mut self,
        instance: Instance,
        ty: TypeIdx,
        callback: impl Fn(&mut Caller<'_>, &[Value]) -> Result<RunOutcome> + Send + Sync + 'static,
    ) -> Result<Func> {
        self.reserve_objects(1)?;
        let ii = self.check(instance.0, &self.instances)?;
        let module = &self.instances[ii].module;
        let source = module
            .data
            .inner
            .decoded()
            .type_groups
            .iter()
            .flat_map(|g| &g.types)
            .nth(ty.as_usize())
            .ok_or_else(|| err(ErrorKind::Host, "host function type index"))?;
        let CompositeType::Func(signature) = &source.composite else {
            return Err(err(ErrorKind::Host, "host function requires function type"));
        };
        let function = Function {
            host_type_instance: Some(ii),
            host_type_module: None,
            canonical: module.data.canonical[ty.as_usize()],
            ty: Arc::new(signature.clone()),
            instance: ii,
            body: 0,
            host: Some(Arc::new(move |store, args| {
                callback(&mut Caller { store }, args)
            })),
        };
        let f = Func(self.h(self.funcs.len()));
        self.funcs.push(function);
        Ok(f)
    }
    /// Create an importable host function using a validated module type context.
    pub fn create_module_host_func(
        &mut self,
        module: &Module,
        ty: TypeIdx,
        callback: impl Fn(&mut Caller<'_>, &[Value]) -> Result<RunOutcome> + Send + Sync + 'static,
    ) -> Result<Func> {
        if module.data.engine != self.engine.id {
            return Err(err(ErrorKind::Host, "module belongs to another engine"));
        }
        self.reserve_objects(1)?;
        let source = module
            .data
            .inner
            .decoded()
            .type_groups
            .iter()
            .flat_map(|g| &g.types)
            .nth(ty.as_usize())
            .ok_or_else(|| err(ErrorKind::Host, "host function type index"))?;
        let CompositeType::Func(signature) = &source.composite else {
            return Err(err(ErrorKind::Host, "host function requires function type"));
        };
        let function = Function {
            host_type_instance: None,
            host_type_module: Some(module.clone()),
            canonical: module.data.canonical[ty.as_usize()],
            ty: Arc::new(signature.clone()),
            instance: 0,
            body: 0,
            host: Some(Arc::new(move |store, args| {
                callback(&mut Caller { store }, args)
            })),
        };
        let f = Func(self.h(self.funcs.len()));
        self.funcs.push(function);
        Ok(f)
    }
    fn check_function_values(
        &self,
        function: &Function,
        values: &[Value],
        types: &[ValType],
    ) -> Result<()> {
        if values.len() != types.len() {
            return Err(err(ErrorKind::Host, "function value count mismatch"));
        }
        for (value, ty) in values.iter().zip(types) {
            self.validate_value(*value)?;
            let valid = match ty {
                ValType::Ref(reference) => {
                    if let Some(module) = &function.host_type_module {
                        self.gc_matches_module(module, *value, *reference)?
                    } else if let Some(ii) = function.host_type_instance {
                        self.gc_matches(ii, *value, *reference)?
                    } else {
                        self.gc_matches(usize::MAX, *value, *reference)?
                    }
                }
                _ => matches_type(*value, *ty),
            };
            if !valid {
                return Err(err(ErrorKind::Host, "function value type mismatch"));
            }
        }
        Ok(())
    }
}
#[cfg(test)]
mod typed_host_tests {
    use super::*;
    #[test]
    fn t040_concrete_host_refs_require_validated_instance_type() {
        let e = Engine::new(Config::default()).unwrap();
        let bytes = [
            0, 97, 115, 109, 1, 0, 0, 0, 1, 8, 2, 0x5f, 0, 0x60, 1, 0x63, 0, 0,
        ];
        let m = e.compile(&bytes).unwrap();
        let mut s = Store::new(&e);
        let i = Linker::new(&e).instantiate(&mut s, &m).unwrap();
        let signature = FuncType::new(
            vec![ValType::Ref(RefType::new(
                true,
                HeapType::Defined(TypeIdx(0)),
            ))],
            vec![],
        );
        assert_eq!(
            s.create_host_func(signature, |_| Ok(vec![]))
                .unwrap_err()
                .kind,
            ErrorKind::Host
        );
        let f = s
            .create_typed_host_func(i, TypeIdx(1), |_, _| Ok(RunOutcome::Returned(vec![])))
            .unwrap();
        let r =
            s.gc.allocate(
                gc::Object {
                    ty: m.data.canonical[0],
                    kind: gc::ObjectKind::Struct,
                    fields: vec![],
                    descriptor: None,
                },
                10,
            )
            .unwrap();
        assert_eq!(
            s.invoke(f, &[Value::Ref(RefValue::Gc(r))]).unwrap(),
            RunOutcome::Returned(vec![])
        );
        assert_eq!(
            s.invoke(f, &[Value::I32(0)]).unwrap_err().kind,
            ErrorKind::Host
        );
    }
}
#[cfg(test)]
mod owned_resource_tests {
    use super::*;
    #[test]
    fn t113_owned_external_drop_is_reachable_and_generational() {
        struct Resource(Arc<std::sync::atomic::AtomicUsize>);
        impl Drop for Resource {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let e = Engine::new(Config::default()).unwrap();
        let mut s = Store::new(&e);
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let old = s
            .create_owned_extern_ref(9, Resource(count.clone()))
            .unwrap();
        s.collect().unwrap();
        assert_eq!(count.load(Ordering::Relaxed), 0);
        let token = s.root_value(old).unwrap();
        let clone = token.clone();
        s.release_published(&[old]);
        s.collect().unwrap();
        assert_eq!(count.load(Ordering::Relaxed), 0);
        drop(token);
        s.collect().unwrap();
        assert_eq!(count.load(Ordering::Relaxed), 0);
        drop(clone);
        s.collect().unwrap();
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert!(s.validate_value(old).is_err());
        let new = s.create_extern_ref(9).unwrap();
        assert_ne!(old, new);
        assert!(s.validate_value(new).is_ok());
    }
    #[test]
    fn t162_host_memory_cannot_bypass_feature_profile() {
        let e = Engine::new(Config {
            features: FeatureSet::mvp(),
            ..Config::default()
        })
        .unwrap();
        let mut s = Store::new(&e);
        for ty in [
            MemoryType {
                shared: true,
                limits: Limits::new(0, Some(1)),
                ..Default::default()
            },
            MemoryType {
                index_type: IndexType::I64,
                ..Default::default()
            },
            MemoryType {
                page_size_log2: 0,
                ..Default::default()
            },
        ] {
            assert_eq!(
                s.create_memory(ty).unwrap_err().kind,
                ErrorKind::DisabledFeature
            );
        }
        assert_eq!(s.mems.live_len(), 0);
    }
    #[test]
    fn t040_module_bound_host_can_be_instantiated_as_typed_import() {
        let e = Engine::new(Config::default()).unwrap();
        let bytes = [
            0, 97, 115, 109, 1, 0, 0, 0, 1, 8, 2, 0x5f, 0, 0x60, 1, 0x63, 0, 0, 2, 7, 1, 1, b'h',
            1, b'f', 0, 1,
        ];
        let module = e.compile(&bytes).unwrap();
        let mut s = Store::new(&e);
        let host = s
            .create_module_host_func(&module, TypeIdx(1), |_, _| Ok(RunOutcome::Returned(vec![])))
            .unwrap();
        let mut linker = Linker::new(&e);
        linker.define("h", "f", External::Func(host)).unwrap();
        let i = linker.instantiate(&mut s, &module).unwrap();
        assert_eq!(i.function(&s, 0).unwrap(), host);
        assert_eq!(
            s.invoke(host, &[Value::Ref(RefValue::Null(HeapType::None))])
                .unwrap(),
            RunOutcome::Returned(vec![])
        );
    }
}

#[cfg(test)]
mod lowering_and_bulk_acceptance {
    use super::*;
    #[test]
    fn t044_retained_lowering_bytes_share_validated_body() {
        // (module (func (export "f") (loop (br 0))))
        let bytes = [
            0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0, 3, 2, 1, 0, 7, 5, 1, 1, b'f', 0, 0, 10,
            9, 1, 7, 0, 3, 64, 12, 0, 11, 11,
        ];
        let e = Engine::new(Config::default()).unwrap();
        let m = e.compile(&bytes).unwrap();
        let clone = m.clone();
        assert!(Arc::ptr_eq(&m.data, &clone.data));
        assert!(std::ptr::eq(
            m.data.inner.decoded().code[0].instructions.as_ptr(),
            clone.data.inner.decoded().code[0].instructions.as_ptr()
        ));
        assert_eq!(m.lowered_control_bytes(), 0);
        assert!(m.data.control_get(0, 0).is_some());
        let expected =
            m.data.control.bodies[0].get().unwrap().len() * std::mem::size_of::<ControlEntry>();
        assert_eq!(m.lowered_control_bytes(), expected);
        assert_eq!(clone.lowered_control_bytes(), expected);
        assert!(expected > 0);
        assert_eq!(m.source_bytes(), bytes.len());
    }
    #[test]
    fn t046_cancel_during_bulk_after_committed_first_chunk() {
        // (module (memory (export "m") 2) (func (export "f") i32.const 0 i32.const 42 i32.const 131072 memory.fill))
        let bytes = [
            0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0, 3, 2, 1, 0, 5, 3, 1, 0, 2, 7, 9, 2, 1,
            b'm', 2, 0, 1, b'f', 0, 0, 10, 15, 1, 13, 0, 65, 0, 65, 42, 65, 128, 128, 8, 252, 11,
            0, 11,
        ];
        let e = Engine::new(Config::default()).unwrap();
        let module = e.compile(&bytes).unwrap();
        let mut store = Store::new(&e);
        let i = Linker::new(&e).instantiate(&mut store, &module).unwrap();
        let External::Func(f) = i.export(&store, "f").unwrap() else {
            panic!()
        };
        let External::Memory(m) = i.export(&store, "m").unwrap() else {
            panic!()
        };
        store.bulk_cancel_after = Some(65536);
        let error = store.invoke(f, &[]).unwrap_err();
        assert_eq!(error.kind, ErrorKind::ResourceLimit);
        assert!(error.message.contains("cancel"));
        assert_eq!(store.read_memory(m, 65535, 2).unwrap(), vec![42, 0]);
        assert!(store.active_roots.is_empty());
        store.cancellation_token().reset();
        store.invoke(f, &[]).unwrap();
        assert_eq!(store.read_memory(m, 131071, 1).unwrap(), vec![42]);
    }
}

#[cfg(test)]
mod performance_module_ownership {
    use super::*;

    fn synthetic_large_wasm(func_count: usize) -> Vec<u8> {
        fn leb(out: &mut Vec<u8>, mut n: usize) {
            loop {
                let b = (n & 0x7f) as u8;
                n >>= 7;
                if n == 0 {
                    out.push(b);
                    break;
                }
                out.push(b | 0x80);
            }
        }
        fn section(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
            out.push(id);
            leb(out, payload.len());
            out.extend_from_slice(payload);
        }

        let mut wasm = b"\0asm\x01\0\0\0".to_vec();
        // Type 0: (i32, i32) -> (i32)
        section(&mut wasm, 1, &[1, 0x60, 2, 0x7f, 0x7f, 1, 0x7f]);
        // Function section: `func_count` functions of type 0
        let mut funcs = Vec::with_capacity(func_count + 4);
        leb(&mut funcs, func_count);
        funcs.resize(funcs.len() + func_count, 0);
        section(&mut wasm, 3, &funcs);
        // Export function 0 as "run"
        section(&mut wasm, 7, &[1, 3, b'r', b'u', b'n', 0, 0]);
        // Code section: each body performs 16 mul/xor operations
        let mut body = vec![0]; // 0 local groups
        body.extend_from_slice(&[0x20, 0]); // local.get 0
        for _ in 0..16 {
            body.extend_from_slice(&[0x20, 1, 0x6c, 0x20, 0, 0x73]); // local.get 1; i32.mul; local.get 0; i32.xor
        }
        body.push(0x0b); // end
        let mut code = Vec::new();
        leb(&mut code, func_count);
        for _ in 0..func_count {
            leb(&mut code, body.len());
            code.extend_from_slice(&body);
        }
        section(&mut wasm, 10, &code);
        wasm
    }

    #[test]
    fn p017_large_clone_shares_all_payload_storage() {
        let e = Engine::new(Config::default()).unwrap();
        let wasm = synthetic_large_wasm(1_000);
        let m = e.compile(&wasm).unwrap();
        let clone = m.clone();
        assert!(Arc::ptr_eq(&m.data, &clone.data));
        assert!(std::ptr::eq(
            m.data.control.bodies.as_ptr(),
            clone.data.control.bodies.as_ptr()
        ));
        assert!(std::ptr::eq(
            m.data.canonical.as_ptr(),
            clone.data.canonical.as_ptr()
        ));
        assert!(std::ptr::eq(
            m.data.inner.decoded().code.as_ptr(),
            clone.data.inner.decoded().code.as_ptr()
        ));
        assert_eq!(Arc::strong_count(&m.data), 2);
        assert_eq!(m.lowered_control_bytes(), clone.lowered_control_bytes());
    }
    #[test]
    fn p017_defined_host_type_context_survives_module_drop() {
        let e = Engine::new(Config::default()).unwrap();
        let m = e
            .compile(&[
                0, 97, 115, 109, 1, 0, 0, 0, 1, 8, 2, 0x5f, 0, 0x60, 1, 0x63, 0, 0,
            ])
            .unwrap();
        let mut s = Store::new(&e);
        let f = s
            .create_module_host_func(&m, TypeIdx(1), |_, _| Ok(RunOutcome::Returned(vec![])))
            .unwrap();
        let r =
            s.gc.allocate(
                gc::Object {
                    ty: m.data.canonical[0],
                    kind: gc::ObjectKind::Struct,
                    fields: vec![],
                    descriptor: None,
                },
                10,
            )
            .unwrap();
        let retained = Arc::downgrade(&m.data);
        drop(m);
        assert!(retained.upgrade().is_some());
        assert_eq!(
            s.invoke(f, &[Value::Ref(RefValue::Gc(r))]).unwrap(),
            RunOutcome::Returned(vec![])
        );
        drop(s);
        assert!(retained.upgrade().is_none());
    }

    #[test]
    fn active_local_slot_budget_bounds_recursive_frames_and_allows_tail_calls() {
        fn leb(out: &mut Vec<u8>, mut n: u32) {
            loop {
                let b = (n & 0x7f) as u8;
                n >>= 7;
                if n == 0 {
                    out.push(b);
                    break;
                }
                out.push(b | 0x80);
            }
        }
        fn sec(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
            out.push(id);
            leb(out, payload.len() as u32);
            out.extend_from_slice(payload);
        }
        // Recursive 50,000-local module (37 bytes): must hit active_local_slots budget cleanly.
        let mut rec_wasm = b"\0asm\x01\0\0\0".to_vec();
        sec(&mut rec_wasm, 1, &[1, 0x60, 0, 0]);
        sec(&mut rec_wasm, 3, &[1, 0]);
        sec(&mut rec_wasm, 7, &[1, 3, b'r', b'e', b'c', 0, 0]);
        let mut body = vec![1];
        leb(&mut body, 50_000);
        body.push(0x7e); // i64
        body.extend_from_slice(&[0x10, 0x00, 0x0b]); // call 0; end
        let mut code = vec![1];
        leb(&mut code, body.len() as u32);
        code.extend_from_slice(&body);
        sec(&mut rec_wasm, 10, &code);

        #[allow(unused_mut)]
        let mut policies = vec![ExecutionPolicy::Decoded];
        #[cfg(feature = "compact-executor")]
        policies.push(ExecutionPolicy::Compact);
        #[cfg(feature = "register-executor")]
        policies.push(ExecutionPolicy::Register);
        #[cfg(feature = "execution-reference")]
        policies.push(ExecutionPolicy::Reference);

        for policy in policies {
            let engine = Engine::with_execution_policy(Config::default(), policy).unwrap();
            let module = engine.compile(&rec_wasm).unwrap();
            let mut store = Store::new(&engine);
            let inst = Linker::new(&engine)
                .instantiate(&mut store, &module)
                .unwrap();
            let External::Func(f) = inst.export(&store, "rec").unwrap() else {
                unreachable!();
            };
            let err = store.invoke(f, &[]).unwrap_err();
            assert_eq!(err.kind, ErrorKind::ResourceLimit);
            assert_eq!(store.active_local_slots, 0);
            assert_eq!(store.active_labels, 0);
        }

        // Tail-recursive 50,000-local countdown for 30 iterations (> max_total_locals if leaked)
        // must succeed because each tail call releases the caller's locals.
        let mut tail_wasm = b"\0asm\x01\0\0\0".to_vec();
        sec(&mut tail_wasm, 1, &[1, 0x60, 1, 0x7f, 1, 0x7f]);
        sec(&mut tail_wasm, 3, &[1, 0]);
        sec(&mut tail_wasm, 7, &[1, 4, b't', b'a', b'i', b'l', 0, 0]);
        let mut tbody = vec![1];
        leb(&mut tbody, 49_999);
        tbody.push(0x7e);
        // if local.get 0 == 0 { return 42 } else { return_call 0 (local.get 0 - 1) }
        tbody.extend_from_slice(&[
            0x20, 0x00, 0x45, 0x04, 0x7f, 0x41, 42, 0x05, 0x20, 0x00, 0x41, 1, 0x6b, 0x12, 0x00,
            0x0b, 0x0b,
        ]);
        let mut tcode = vec![1];
        leb(&mut tcode, tbody.len() as u32);
        tcode.extend_from_slice(&tbody);
        sec(&mut tail_wasm, 10, &tcode);

        let engine = Engine::new(Config::default()).unwrap();
        let module = engine.compile(&tail_wasm).unwrap();
        let mut store = Store::new(&engine);
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();
        let External::Func(f) = inst.export(&store, "tail").unwrap() else {
            unreachable!();
        };
        assert_eq!(
            store.invoke(f, &[Value::I32(30)]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(42)])
        );
        assert_eq!(store.active_local_slots, 0);
        assert_eq!(store.active_labels, 0);
    }

    #[cfg(not(any(
        feature = "performance-counters",
        all(feature = "register-executor", feature = "execution-reference")
    )))]
    #[test]
    fn default_feature_store_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Store>();
    }

    #[test]
    fn branch_handler_releases_local_slots_and_labels() {
        fn leb(out: &mut Vec<u8>, mut n: u32) {
            loop {
                let b = (n & 0x7f) as u8;
                n >>= 7;
                if n == 0 {
                    out.push(b);
                    break;
                }
                out.push(b | 0x80);
            }
        }
        fn sec(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
            out.push(id);
            leb(out, payload.len() as u32);
            out.extend_from_slice(payload);
        }
        // f0 has 50,000 locals, increments global 0, pushes a nested block and exits function via `br_on_null 1`.
        // f1 calls f0 25 times in a loop (25 * 50,000 = 1,250,000 > max_total_locals = 1,000,000).
        // Must succeed and return 25 with 0 leaked slots/labels.
        let mut wasm = b"\0asm\x01\0\0\0".to_vec();
        sec(&mut wasm, 1, &[2, 0x60, 0, 0, 0x60, 0, 1, 0x7f]);
        sec(&mut wasm, 3, &[2, 0, 1]);
        sec(&mut wasm, 6, &[1, 0x7f, 1, 0x41, 0, 0x0b]);
        sec(&mut wasm, 7, &[1, 3, b'r', b'u', b'n', 0, 1]);
        let mut b0 = vec![1];
        leb(&mut b0, 50_000);
        b0.push(0x7e);
        // global.set 0 (i32.add (global.get 0) 1); block (ref.null func; br_on_null 1; drop) end; end
        b0.extend_from_slice(&[
            0x23, 0, 0x41, 1, 0x6a, 0x24, 0, 0x02, 0x40, 0xd0, 0x70, 0xd5, 0x01, 0x1a, 0x0b, 0x0b,
        ]);
        let b1 = vec![
            1, 1, 0x7f, // 1 i32 local
            0x41, 25, 0x21, 0, // local.set 0 = 25
            0x03, 0x40, // loop
            0x10, 0x00, // call 0
            0x20, 0, 0x41, 1, 0x6b, 0x22, 0, 0x0d, 0,    // local.tee 0 (l0 - 1); br_if 0
            0x0b, // end loop
            0x23, 0,    // global.get 0
            0x0b, // end func
        ];
        let mut code = vec![2];
        leb(&mut code, b0.len() as u32);
        code.extend_from_slice(&b0);
        leb(&mut code, b1.len() as u32);
        code.extend_from_slice(&b1);
        sec(&mut wasm, 10, &code);

        let engine = Engine::new(Config::default()).unwrap();
        let module = engine.compile(&wasm).unwrap();
        let mut store = Store::new(&engine);
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();
        let External::Func(run) = inst.export(&store, "run").unwrap() else {
            unreachable!();
        };
        assert_eq!(
            store.invoke(run, &[]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(25)])
        );
        assert_eq!(store.active_local_slots, 0);
        assert_eq!(store.active_labels, 0);
    }

    #[test]
    fn active_label_budget_and_try_table_catch_sharing() {
        fn leb(out: &mut Vec<u8>, mut n: u32) {
            loop {
                let b = (n & 0x7f) as u8;
                n >>= 7;
                if n == 0 {
                    out.push(b);
                    break;
                }
                out.push(b | 0x80);
            }
        }
        fn sec(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
            out.push(id);
            leb(out, payload.len() as u32);
            out.extend_from_slice(payload);
        }
        // 1. 5,000 nested blocks around `call 0`: must hit active_labels budget cleanly.
        let depth = 5_000usize;
        let mut block_wasm = b"\0asm\x01\0\0\0".to_vec();
        sec(&mut block_wasm, 1, &[1, 0x60, 0, 0]);
        sec(&mut block_wasm, 3, &[1, 0]);
        sec(&mut block_wasm, 7, &[1, 3, b'r', b'u', b'n', 0, 0]);
        let mut body = vec![0];
        for _ in 0..depth {
            body.extend_from_slice(&[0x02, 0x40]);
        }
        body.extend_from_slice(&[0x10, 0x00]);
        body.extend(std::iter::repeat_n(0x0b, depth));
        body.push(0x0b);
        let mut code = vec![1];
        leb(&mut code, body.len() as u32);
        code.extend_from_slice(&body);
        sec(&mut block_wasm, 10, &code);

        #[allow(unused_mut)]
        let mut policies = vec![ExecutionPolicy::Decoded];
        #[cfg(feature = "compact-executor")]
        policies.push(ExecutionPolicy::Compact);
        #[cfg(feature = "register-executor")]
        policies.push(ExecutionPolicy::Register);
        #[cfg(feature = "execution-reference")]
        policies.push(ExecutionPolicy::Reference);
        for policy in policies {
            let mut cfg = Config::default();
            cfg.limits.max_call_depth = 64;
            cfg.limits.max_total_locals = 64_000;
            let engine = Engine::with_execution_policy(cfg, policy).unwrap();
            let module = engine.compile(&block_wasm).unwrap();
            let mut store = Store::new(&engine);
            let inst = Linker::new(&engine)
                .instantiate(&mut store, &module)
                .unwrap();
            let External::Func(f) = inst.export(&store, "run").unwrap() else {
                unreachable!();
            };
            let err = store.invoke(f, &[]).unwrap_err();
            assert_eq!(err.kind, ErrorKind::ResourceLimit);
            assert_eq!(store.active_labels, 0);
        }

        // 2. 100 nested `try_table` blocks each with 2,000 `catch_all 0` clauses around `call 0`:
        // catches are shared zero-copy from the module and active labels stay bounded.
        let mut try_wasm = b"\0asm\x01\0\0\0".to_vec();
        sec(&mut try_wasm, 1, &[1, 0x60, 0, 0]);
        sec(&mut try_wasm, 3, &[1, 0]);
        sec(&mut try_wasm, 7, &[1, 3, b'r', b'u', b'n', 0, 0]);
        let mut tbody = vec![0];
        for _ in 0..100 {
            tbody.extend_from_slice(&[0x1f, 0x40]);
            leb(&mut tbody, 2_000);
            for _ in 0..2_000 {
                tbody.extend_from_slice(&[0x02, 0x00]);
            }
        }
        tbody.extend_from_slice(&[0x10, 0x00]);
        tbody.extend(std::iter::repeat_n(0x0b, 100));
        tbody.push(0x0b);
        let mut tcode = vec![1];
        leb(&mut tcode, tbody.len() as u32);
        tcode.extend_from_slice(&tbody);
        sec(&mut try_wasm, 10, &tcode);

        let engine = Engine::new(Config::default()).unwrap();
        let module = engine.compile(&try_wasm).unwrap();
        let mut store = Store::new(&engine);
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();
        let External::Func(f) = inst.export(&store, "run").unwrap() else {
            unreachable!();
        };
        let err = store.invoke(f, &[]).unwrap_err();
        assert_eq!(err.kind, ErrorKind::ResourceLimit);
        assert_eq!(store.active_labels, 0);
    }

    #[test]
    fn failed_instantiation_pre_escape_reclaims_arena_slots_without_root_scan() {
        fn leb(out: &mut Vec<u8>, mut n: u32) {
            loop {
                let b = (n & 0x7f) as u8;
                n >>= 7;
                if n == 0 {
                    out.push(b);
                    break;
                }
                out.push(b | 0x80);
            }
        }
        fn sec(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
            out.push(id);
            leb(out, payload.len() as u32);
            out.extend_from_slice(payload);
        }
        // Populate store with a 4,096-element table while max_gc_mark_work = 16.
        // Previously, any rollback root scan exhausted max_gc_mark_work and kept
        // failed private allocations alive.
        let mut cfg = Config::default();
        cfg.limits.max_gc_mark_work = 16;
        let engine = Engine::new(cfg).unwrap();
        let mut store = Store::new(&engine);
        let mut existing = b"\0asm\x01\0\0\0".to_vec();
        let mut tpay = vec![1, 0x70, 0x00];
        leb(&mut tpay, 4096);
        sec(&mut existing, 4, &tpay);
        let existing_mod = engine.compile(&existing).unwrap();
        Linker::new(&engine)
            .instantiate(&mut store, &existing_mod)
            .unwrap();
        let before = (
            store.funcs.len(),
            store.mems.len(),
            store.tabs.len(),
            store.globals.len(),
            store.instances.len(),
        );

        // Module with private func, memory, table (1 elem), and an active element segment
        // targeting its OWN private table out of bounds (offset 10 > len 1): nothing can escape.
        let mut failing = b"\0asm\x01\0\0\0".to_vec();
        sec(&mut failing, 1, &[1, 0x60, 0, 0]);
        sec(&mut failing, 3, &[1, 0]);
        sec(&mut failing, 4, &[1, 0x70, 0x00, 1]);
        sec(&mut failing, 5, &[1, 0x00, 1]);
        sec(&mut failing, 6, &[1, 0x7f, 0, 0x41, 7, 0x0b]);
        // Active elem targeting table 0 at offset 10 with 1 func index 0
        sec(&mut failing, 9, &[1, 0x00, 0x41, 10, 0x0b, 1, 0]);
        sec(&mut failing, 10, &[1, 2, 0, 0x0b]);
        let failing_mod = engine.compile(&failing).unwrap();

        for _ in 0..20 {
            let err = Linker::new(&engine)
                .instantiate(&mut store, &failing_mod)
                .unwrap_err();
            assert_eq!(err.kind, ErrorKind::Trap);
            assert_eq!(
                (
                    store.funcs.len(),
                    store.mems.len(),
                    store.tabs.len(),
                    store.globals.len(),
                    store.instances.len(),
                ),
                before,
                "pre-escape rollback must reclaim arena slots with zero tombstones"
            );
        }
    }

    #[test]
    fn failed_instantiation_after_imported_table_escape_keeps_callee_instance_live() {
        fn leb(out: &mut Vec<u8>, mut n: u32) {
            loop {
                let b = (n & 0x7f) as u8;
                n >>= 7;
                if n == 0 {
                    out.push(b);
                    break;
                }
                out.push(b | 0x80);
            }
        }
        fn sec(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
            out.push(id);
            leb(out, payload.len() as u32);
            out.extend_from_slice(payload);
        }

        let engine = Engine::new(Config::default()).unwrap();
        let mut store = Store::new(&engine);

        // Provider exports a 1-element funcref table "t" and a caller "call0" -> i32.
        let mut prov = b"\0asm\x01\0\0\0".to_vec();
        sec(&mut prov, 1, &[1, 0x60, 0, 1, 0x7f]); // t0: () -> i32
        sec(&mut prov, 3, &[1, 0]);
        sec(&mut prov, 4, &[1, 0x70, 0x00, 1]);
        sec(
            &mut prov,
            7,
            &[
                2, 1, b't', 0x01, 0, 5, b'c', b'a', b'l', b'l', b'0', 0x00, 0,
            ],
        );
        // body: i32.const 0; call_indirect type 0 table 0; end
        sec(&mut prov, 10, &[1, 7, 0, 0x41, 0, 0x11, 0, 0, 0x0b]);
        let prov_mod = engine.compile(&prov).unwrap();
        let prov_inst = Linker::new(&engine)
            .instantiate(&mut store, &prov_mod)
            .unwrap();
        let External::Table(tbl) = prov_inst.export(&store, "t").unwrap() else {
            unreachable!();
        };
        let External::Func(call0) = prov_inst.export(&store, "call0").unwrap() else {
            unreachable!();
        };

        // Failing module imports table "m"."t", writes its own defined func (returning 42)
        // into imported table slot 0 via an active elem segment, and then traps in an
        // out-of-bounds active data segment. Per Wasm Core 3.0 §4.5.4, the escaped
        // funcref stays live and callable through the imported table.
        let mut mod2 = b"\0asm\x01\0\0\0".to_vec();
        sec(&mut mod2, 1, &[1, 0x60, 0, 1, 0x7f]);
        sec(&mut mod2, 2, &[1, 1, b'm', 1, b't', 0x01, 0x70, 0x00, 1]);
        sec(&mut mod2, 3, &[1, 0]);
        sec(&mut mod2, 5, &[1, 0x00, 1]); // 1-page memory
        sec(&mut mod2, 9, &[1, 0x00, 0x41, 0, 0x0b, 1, 0]); // active elem: tab 0 @ 0 = [func 0]
        sec(&mut mod2, 10, &[1, 4, 0, 0x41, 42, 0x0b]); // func 0: () -> 42
        // Active data at offset 65536 (out of bounds for 1-page memory) with 1 byte
        let mut dsec = vec![1, 0x00, 0x41];
        // signed LEB128 for 65536 = 0x80, 0x80, 0x04
        dsec.extend_from_slice(&[0x80, 0x80, 0x04, 0x0b, 1, 0xaa]);
        sec(&mut mod2, 11, &dsec);
        let mod2 = engine.compile(&mod2).unwrap();

        let mut linker = Linker::new(&engine);
        linker.define("m", "t", External::Table(tbl)).unwrap();
        let err = linker.instantiate(&mut store, &mod2).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Trap);

        // Calling the escaped funcref must succeed and return 42 without panicking.
        assert_eq!(
            store.invoke(call0, &[]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(42)])
        );
    }

    #[test]
    fn failed_start_escaping_continuation_keeps_instance_live() {
        fn leb(out: &mut Vec<u8>, mut n: u32) {
            loop {
                let b = (n & 0x7f) as u8;
                n >>= 7;
                if n == 0 {
                    out.push(b);
                    break;
                }
                out.push(b | 0x80);
            }
        }
        fn sec(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
            out.push(id);
            leb(out, payload.len() as u32);
            out.extend_from_slice(payload);
        }

        let engine = Engine::new(Config {
            features: FeatureSet::all_phase3_core(),
            ..Config::default()
        })
        .unwrap();
        let mut store = Store::new(&engine);

        // Provider exports:
        // - type 0: func () -> i32
        // - type 1: cont 0
        // - table "t": 2 x (ref null 1)
        // - func "resume_slot" (i32) -> i32: resumes table[slot] with no handlers
        let mut prov = b"\0asm\x01\0\0\0".to_vec();
        // Types: 0 = func () -> i32, 1 = cont 0, 2 = func (i32) -> i32
        sec(
            &mut prov,
            1,
            &[3, 0x60, 0, 1, 0x7f, 0x5d, 0, 0x60, 1, 0x7f, 1, 0x7f],
        );
        sec(&mut prov, 3, &[1, 2]);
        // Table 0: (ref null 1), min 2
        sec(&mut prov, 4, &[1, 0x63, 1, 0x00, 2]);
        sec(
            &mut prov,
            7,
            &[
                2, 1, b't', 0x01, 0, 11, b'r', b'e', b's', b'u', b'm', b'e', b'_', b's', b'l',
                b'o', b't', 0x00, 0,
            ],
        );
        // body: local.get 0; table.get 0; resume 1 0; end
        sec(
            &mut prov,
            10,
            &[1, 9, 0, 0x20, 0, 0x25, 0, 0xe3, 1, 0, 0x0b],
        );
        let prov_mod = engine.compile(&prov).unwrap();
        let prov_inst = Linker::new(&engine)
            .instantiate(&mut store, &prov_mod)
            .unwrap();
        let External::Table(tbl) = prov_inst.export(&store, "t").unwrap() else {
            unreachable!();
        };
        let External::Func(resume_slot) = prov_inst.export(&store, "resume_slot").unwrap() else {
            unreachable!();
        };

        // Failing module imports table "m"."t" of type (ref null 1), defines:
        // - tag 0: () -> ()
        // - f0 (type 0): suspend 0; i32.const 99
        // - f1 (type 0): i32.const 77
        // - f2 (start, type 2):
        //     slot 0 <- Body::Segment captured by suspending f0 inside resume/on tag 0
        //     slot 1 <- Body::Start(f1) via cont.new 1 (ref.func 1)
        //     unreachable (traps start!)
        let mut mod2 = b"\0asm\x01\0\0\0".to_vec();
        // Types:
        //   0 = func () -> i32
        //   1 = cont 0
        //   2 = func () -> ()
        //   3 = func () -> (ref 1)
        sec(
            &mut mod2,
            1,
            &[
                4, 0x60, 0, 1, 0x7f, 0x5d, 0, 0x60, 0, 0, 0x60, 0, 1, 0x64, 1,
            ],
        );
        sec(&mut mod2, 2, &[1, 1, b'm', 1, b't', 0x01, 0x63, 1, 0x00, 2]);
        sec(&mut mod2, 3, &[3, 0, 0, 2]);
        sec(&mut mod2, 13, &[1, 0x00, 2]);
        sec(&mut mod2, 8, &[2]);
        sec(&mut mod2, 9, &[1, 0x03, 0x00, 2, 0, 1]);
        // Body 0 (f0): suspend 0; i32.const 99; end
        let b0 = vec![0, 0xe2, 0, 0x41, 0xe3, 0x00, 0x0b];
        // Body 1 (f1): i32.const 77; end
        let b1 = vec![0, 0x41, 0xcd, 0x00, 0x0b];
        let b2 = vec![
            1, 1, 0x63, 1, // 1 local: (ref null 1)
            0x02, 3, // block (type 3: () -> (ref 1))
            0xd2, 0, // ref.func 0
            0xe0, 1, // cont.new 1
            0xe3, 1, 1, 0x00, 0, 0,    // resume 1 [on tag 0 -> label 0]
            0x1a, // drop (i32)
            0x00, // unreachable
            0x0b, // end block -> (ref 1)
            0x21, 0, // local.set 0
            0x41, 0, 0x20, 0, 0x26, 0, // table.set 0 (slot 0 = suspended segment)
            0x41, 1, 0xd2, 1, 0xe0, 1, 0x26, 0,    // table.set 0 (slot 1 = Body::Start(f1))
            0x00, // unreachable (fail start!)
            0x0b,
        ];
        let mut code = vec![3];
        for b in [&b0, &b1, &b2] {
            leb(&mut code, b.len() as u32);
            code.extend_from_slice(b);
        }
        sec(&mut mod2, 10, &code);
        let mod2 = engine.compile(&mod2).unwrap();

        let mut linker = Linker::new(&engine);
        linker.define("m", "t", External::Table(tbl)).unwrap();
        let err = linker.instantiate(&mut store, &mod2).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Trap);

        // Both escaped continuations (Body::Segment and Body::Start) must resume cleanly!
        assert_eq!(
            store.invoke(resume_slot, &[Value::I32(0)]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(99)])
        );
        assert_eq!(
            store.invoke(resume_slot, &[Value::I32(1)]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(77)])
        );
    }

    #[test]
    fn failed_start_escaping_exnref_keeps_exception_and_tag_live_across_collect() {
        fn leb(out: &mut Vec<u8>, mut n: u32) {
            loop {
                let b = (n & 0x7f) as u8;
                n >>= 7;
                if n == 0 {
                    out.push(b);
                    break;
                }
                out.push(b | 0x80);
            }
        }
        fn sec(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
            out.push(id);
            leb(out, payload.len() as u32);
            out.extend_from_slice(payload);
        }

        let engine = Engine::new(Config::default()).unwrap();
        let mut store = Store::new(&engine);

        // Provider exports a 1-element exnref table "t".
        let mut prov = b"\0asm\x01\0\0\0".to_vec();
        sec(&mut prov, 4, &[1, 0x69, 0x00, 1]); // table 0: exnref, min 1
        sec(&mut prov, 7, &[1, 1, b't', 0x01, 0]);
        let prov_mod = engine.compile(&prov).unwrap();
        let prov_inst = Linker::new(&engine)
            .instantiate(&mut store, &prov_mod)
            .unwrap();
        let External::Table(tbl) = prov_inst.export(&store, "t").unwrap() else {
            unreachable!();
        };

        // Failing module imports table "m"."t" (exnref), defines tag 0 (() -> ()),
        // and its start function throws tag 0, catches exnref via try_table (catch_all_ref 0),
        // stores exnref at table[0], and traps with unreachable.
        let mut mod2 = b"\0asm\x01\0\0\0".to_vec();
        sec(&mut mod2, 1, &[1, 0x60, 0, 0]);
        sec(&mut mod2, 2, &[1, 1, b'm', 1, b't', 0x01, 0x69, 0x00, 1]);
        sec(&mut mod2, 3, &[1, 0]);
        sec(&mut mod2, 13, &[1, 0x00, 0]); // tag 0: type 0
        sec(&mut mod2, 8, &[0]); // start = f0
        // body:
        //   local 0: exnref
        //   block (result exnref)
        //     try_table (catch_all_ref 0)
        //       throw 0
        //     end
        //     unreachable
        //   end
        //   local.set 0; i32.const 0; local.get 0; table.set 0; unreachable
        let body = vec![
            1, 1, 0x69, // 1 local: exnref
            0x02, 0x69, // block (result exnref)
            0x1f, 0x40, 1, 0x03, 0, // try_table () [catch_all_ref 0]
            0x08, 0,    // throw 0
            0x0b, // end try_table
            0x00, // unreachable
            0x0b, // end block -> exnref
            0x21, 0, // local.set 0
            0x41, 0, 0x20, 0, 0x26, 0,    // table.set 0
            0x00, // unreachable (fail start!)
            0x0b,
        ];
        let mut code = vec![1];
        leb(&mut code, body.len() as u32);
        code.extend_from_slice(&body);
        sec(&mut mod2, 10, &code);
        let mod2 = engine.compile(&mod2).unwrap();

        let mut linker = Linker::new(&engine);
        linker.define("m", "t", External::Table(tbl)).unwrap();
        let err = linker.instantiate(&mut store, &mod2).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Trap);

        // Escaped exnref and its module-defined tag must remain live across GC.
        store.collect().unwrap();
        let Value::Ref(RefValue::Exn(ex)) = store.tabs[tbl.0.index].values[0] else {
            panic!("expected live exnref in imported table");
        };
        let tag = store.exception_tag(ex).unwrap();
        assert!(store.exception_payload(ex).unwrap().is_empty());
        assert_eq!(store.tags[tag.0.index].params.len(), 0);
    }

    #[test]
    fn extern_convert_any_gc_object_survives_collect() {
        fn leb(out: &mut Vec<u8>, mut n: u32) {
            loop {
                let b = (n & 0x7f) as u8;
                n >>= 7;
                if n == 0 {
                    out.push(b);
                    break;
                }
                out.push(b | 0x80);
            }
        }
        fn sec(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
            out.push(id);
            leb(out, payload.len() as u32);
            out.extend_from_slice(payload);
        }

        let engine = Engine::new(Config::default()).unwrap();
        let mut store = Store::new(&engine);

        // Module with struct type 0 { (field i32) }, mutable externref global 0,
        // `store_it(x: i32)` -> stores extern.convert_any(struct.new 0 (x)) into global 0,
        // `read_it() -> i32` -> struct.get 0 0 (ref.cast (ref 0) (any.convert_extern (global.get 0))).
        let mut wasm = b"\0asm\x01\0\0\0".to_vec();
        // Types:
        //   0: struct (field (mut=0) i32) -> 0x5f 1 0x7f 0x00
        //   1: func (i32) -> ()
        //   2: func () -> i32
        sec(
            &mut wasm,
            1,
            &[3, 0x5f, 1, 0x7f, 0x00, 0x60, 1, 0x7f, 0, 0x60, 0, 1, 0x7f],
        );
        sec(&mut wasm, 3, &[2, 1, 2]);
        // Global 0: (mut externref) = ref.null extern
        sec(&mut wasm, 6, &[1, 0x6f, 1, 0xd0, 0x6f, 0x0b]);
        sec(
            &mut wasm,
            7,
            &[
                2, 8, b's', b't', b'o', b'r', b'e', b'_', b'i', b't', 0x00, 0, 7, b'r', b'e', b'a',
                b'd', b'_', b'i', b't', 0x00, 1,
            ],
        );
        // Body 0 (store_it): local.get 0; struct.new 0 (0xfb 0x00 0); extern.convert_any (0xfb 0x1b); global.set 0; end
        let b0 = vec![0, 0x20, 0, 0xfb, 0x00, 0, 0xfb, 0x1b, 0x24, 0, 0x0b];
        // Body 1 (read_it): global.get 0; any.convert_extern (0xfb 0x1a); ref.cast 0 (0xfb 0x16 0); struct.get 0 0 (0xfb 0x02 0 0); end
        let b1 = vec![
            0, 0x23, 0, 0xfb, 0x1a, 0xfb, 0x16, 0, 0xfb, 0x02, 0, 0, 0x0b,
        ];
        let mut code = vec![2];
        for b in [&b0, &b1] {
            leb(&mut code, b.len() as u32);
            code.extend_from_slice(b);
        }
        sec(&mut wasm, 10, &code);

        let module = engine.compile(&wasm).unwrap();
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();
        let External::Func(store_it) = inst.export(&store, "store_it").unwrap() else {
            unreachable!();
        };
        let External::Func(read_it) = inst.export(&store, "read_it").unwrap() else {
            unreachable!();
        };

        store.invoke(store_it, &[Value::I32(12345)]).unwrap();
        let stats = store.collect().unwrap();
        assert_eq!(stats.live, 1, "ExternGc object must remain live across GC");
        assert_eq!(stats.reclaimed, 0);
        assert_eq!(
            store.invoke(read_it, &[]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(12345)])
        );
    }

    #[test]
    fn failed_start_escaping_via_passive_elem_gc_struct_keeps_instance_live() {
        fn leb(out: &mut Vec<u8>, mut n: u32) {
            loop {
                let b = (n & 0x7f) as u8;
                n >>= 7;
                if n == 0 {
                    out.push(b);
                    break;
                }
                out.push(b | 0x80);
            }
        }
        fn sec(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
            out.push(id);
            leb(out, payload.len() as u32);
            out.extend_from_slice(payload);
        }

        let engine = Engine::new(Config {
            features: FeatureSet::all_phase3_core(),
            ..Config::default()
        })
        .unwrap();
        let mut store = Store::new(&engine);

        // Provider (pure Wasm, zero host callbacks) holds a mutable GC struct $S
        // ONLY inside passive element segment 0: (struct.new $S (ref.null $cont)).
        // Table 0 is cleared back to null immediately after reading $S, so $S is
        // rooted exclusively in `instances[0].elems[0]`.
        // Types:
        //   0: func () -> i32
        //   1: cont 0
        //   2: struct (field (mut (ref null 1)))
        //   3: func () -> (ref null 2)   (get_s)
        //   4: func () -> i32            (resume_s)
        let mut prov = b"\0asm\x01\0\0\0".to_vec();
        sec(
            &mut prov,
            1,
            &[
                5, 0x60, 0, 1, 0x7f, // t0: () -> i32
                0x5d, 0, // t1: cont 0
                0x5f, 1, 0x63, 1, 0x01, // t2: struct { mut (ref null 1) }
                0x60, 0, 1, 0x63, 2, // t3: () -> (ref null 2)
                0x60, 0, 1, 0x7f, // t4: () -> i32
            ],
        );
        sec(&mut prov, 3, &[2, 3, 4]);
        // Table 0: 1 x (ref null 2)
        sec(&mut prov, 4, &[1, 0x63, 2, 0x00, 1]);
        sec(
            &mut prov,
            7,
            &[
                2, 5, b'g', b'e', b't', b'_', b's', 0x00, 0, 8, b'r', b'e', b's', b'u', b'm', b'e',
                b'_', b's', 0x00, 1,
            ],
        );
        // Passive elem 0 (flags=5, reftype=(ref 2), 1 item):
        //   ref.null 1 (0xd0 1); struct.new 2 (0xfb 0x00 2); end (0x0b)
        sec(
            &mut prov,
            9,
            &[1, 0x05, 0x64, 2, 1, 0xd0, 1, 0xfb, 0x00, 2, 0x0b],
        );
        // Body 0 (get_s):
        //   local 0: (ref null 2)
        //   i32.const 0; i32.const 0; i32.const 1; table.init elem=0 tab=0
        //   i32.const 0; table.get 0; local.set 0
        //   i32.const 0; ref.null 2; table.set 0   ;; clear table slot!
        //   local.get 0; end
        let b0 = vec![
            1, 1, 0x63, 2, 0x41, 0, 0x41, 0, 0x41, 1, 0xfc, 12, 0, 0, 0x41, 0, 0x25, 0, 0x21, 0,
            0x41, 0, 0xd0, 2, 0x26, 0, 0x20, 0, 0x0b,
        ];
        // Body 1 (resume_s):
        //   call 0 (get_s); struct.get 2 0; resume 1 0; end
        let b1 = vec![0, 0x10, 0, 0xfb, 0x02, 2, 0, 0xe3, 1, 0, 0x0b];
        let mut pcode = vec![2];
        for b in [&b0, &b1] {
            leb(&mut pcode, b.len() as u32);
            pcode.extend_from_slice(b);
        }
        sec(&mut prov, 10, &pcode);

        let prov_mod = engine.compile(&prov).unwrap();
        let prov_inst = Linker::new(&engine)
            .instantiate(&mut store, &prov_mod)
            .unwrap();
        let External::Func(get_s) = prov_inst.export(&store, "get_s").unwrap() else {
            unreachable!();
        };
        let External::Func(resume_s) = prov_inst.export(&store, "resume_s").unwrap() else {
            unreachable!();
        };

        // Failing module imports "m"."get_s" : () -> (ref null 2), captures a
        // Body::Segment continuation of its own f1, writes it into S.field0 via
        // struct.set, and traps with unreachable.
        let mut mod2 = b"\0asm\x01\0\0\0".to_vec();
        // Types:
        //   0: func () -> i32
        //   1: cont 0
        //   2: struct { mut (ref null 1) }
        //   3: func () -> (ref null 2)
        //   4: func () -> ()
        //   5: func () -> (ref 1)
        sec(
            &mut mod2,
            1,
            &[
                6, 0x60, 0, 1, 0x7f, 0x5d, 0, 0x5f, 1, 0x63, 1, 0x01, 0x60, 0, 1, 0x63, 2, 0x60, 0,
                0, 0x60, 0, 1, 0x64, 1,
            ],
        );
        // Import f0: "m"."get_s" : type 3
        sec(
            &mut mod2,
            2,
            &[1, 1, b'm', 5, b'g', b'e', b't', b'_', b's', 0x00, 3],
        );
        // Defined funcs: f1 = type 0 (suspends then returns 99), f2 = type 4 (start)
        sec(&mut mod2, 3, &[2, 0, 4]);
        sec(&mut mod2, 13, &[1, 0x00, 4]); // tag 0: () -> ()
        sec(&mut mod2, 8, &[2]); // start = f2
        sec(&mut mod2, 9, &[1, 0x03, 0x00, 1, 1]); // declarative elem declaring f1
        let m_b0 = vec![0, 0xe2, 0, 0x41, 0xe3, 0x00, 0x0b]; // suspend 0; i32.const 99
        let m_b1 = vec![
            1, 1, 0x63, 1, // local 0: (ref null 1)
            0x02, 5, // block (type 5: () -> (ref 1))
            0xd2, 1, // ref.func 1
            0xe0, 1, // cont.new 1
            0xe3, 1, 1, 0x00, 0, 0, // resume 1 [on tag 0 -> label 0]
            0x1a, 0x00, // drop; unreachable
            0x0b, // end block -> (ref 1)
            0x21, 0, // local.set 0
            0x10, 0, // call get_s -> (ref null 2)
            0x20, 0, // local.get 0 -> (ref null 1)
            0xfb, 0x05, 2, 0,    // struct.set 2 0
            0x00, // unreachable (fail start!)
            0x0b,
        ];
        let mut mcode = vec![2];
        for b in [&m_b0, &m_b1] {
            leb(&mut mcode, b.len() as u32);
            mcode.extend_from_slice(b);
        }
        sec(&mut mod2, 10, &mcode);
        let mod2 = engine.compile(&mod2).unwrap();

        let mut linker = Linker::new(&engine);
        linker.define("m", "get_s", External::Func(get_s)).unwrap();
        let err = linker.instantiate(&mut store, &mod2).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Trap);

        // Resuming the continuation escaped solely through instances[0].elems[0]
        // must succeed without panicking and store.collect() must stay healthy.
        store.collect().unwrap();
        assert_eq!(
            store.invoke(resume_s, &[]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(99)])
        );
    }

    #[test]
    fn failed_start_escaping_via_active_roots_gc_struct_keeps_instance_live() {
        fn leb(out: &mut Vec<u8>, mut n: u32) {
            loop {
                let b = (n & 0x7f) as u8;
                n >>= 7;
                if n == 0 {
                    out.push(b);
                    break;
                }
                out.push(b | 0x80);
            }
        }
        fn sec(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
            out.push(id);
            leb(out, payload.len() as u32);
            out.extend_from_slice(payload);
        }

        let engine = Engine::new(Config {
            features: FeatureSet::all_phase3_core(),
            ..Config::default()
        })
        .unwrap();
        let mut store = Store::new(&engine);

        // Failing inner module imports "m"."get_s" : () -> (ref null 2) (host callback
        // returning the outer frame's struct S), stores a Body::Segment continuation
        // of its own function into S.field0, and traps with unreachable.
        let mut mod2_bytes = b"\0asm\x01\0\0\0".to_vec();
        sec(
            &mut mod2_bytes,
            1,
            &[
                6, 0x60, 0, 1, 0x7f, // t0: () -> i32
                0x5d, 0, // t1: cont 0
                0x5f, 1, 0x63, 1, 0x01, // t2: struct { mut (ref null 1) }
                0x60, 0, 1, 0x63, 2, // t3: () -> (ref null 2)
                0x60, 0, 0, // t4: () -> ()
                0x60, 0, 1, 0x64, 1, // t5: () -> (ref 1)
            ],
        );
        sec(
            &mut mod2_bytes,
            2,
            &[1, 1, b'm', 5, b'g', b'e', b't', b'_', b's', 0x00, 3],
        );
        sec(&mut mod2_bytes, 3, &[2, 0, 4]);
        sec(&mut mod2_bytes, 13, &[1, 0x00, 4]);
        sec(&mut mod2_bytes, 8, &[2]);
        sec(&mut mod2_bytes, 9, &[1, 0x03, 0x00, 1, 1]);
        let m_b0 = vec![0, 0xe2, 0, 0x41, 0xd5, 0x00, 0x0b]; // suspend 0; i32.const 85
        let m_b1 = vec![
            1, 1, 0x63, 1, 0x02, 5, 0xd2, 1, 0xe0, 1, 0xe3, 1, 1, 0x00, 0, 0, 0x1a, 0x00, 0x0b,
            0x21, 0, 0x10, 0, 0x20, 0, 0xfb, 0x05, 2, 0, 0x00, 0x0b,
        ];
        let mut mcode = vec![2];
        for b in [&m_b0, &m_b1] {
            leb(&mut mcode, b.len() as u32);
            mcode.extend_from_slice(b);
        }
        sec(&mut mod2_bytes, 10, &mcode);
        let mod2 = engine.compile(&mod2_bytes).unwrap();

        // Outer module allocates struct S into local 0 (rooted ONLY in active_roots
        // while the host import runs!), calls host import `trigger(S)`, then resumes
        // `S.field0` and returns its i32 result (85).
        let mut outer_bytes = b"\0asm\x01\0\0\0".to_vec();
        sec(
            &mut outer_bytes,
            1,
            &[
                5, 0x60, 0, 1, 0x7f, // t0: () -> i32
                0x5d, 0, // t1: cont 0
                0x5f, 1, 0x63, 1, 0x01, // t2: struct { mut (ref null 1) }
                0x60, 1, 0x63, 2, 0, // t3: ((ref null 2)) -> ()
                0x60, 0, 1, 0x7f, // t4: () -> i32
            ],
        );
        sec(
            &mut outer_bytes,
            2,
            &[
                1, 1, b'h', 7, b't', b'r', b'i', b'g', b'g', b'e', b'r', 0x00, 3,
            ],
        );
        sec(&mut outer_bytes, 3, &[1, 4]);
        sec(&mut outer_bytes, 7, &[1, 3, b'r', b'u', b'n', 0x00, 1]);
        // Body (run):
        //   local 0: (ref null 2)
        //   ref.null 1; struct.new 2; local.tee 0; call 0 (trigger)
        //   local.get 0; struct.get 2 0; resume 1 0; end
        let o_b0 = vec![
            1, 1, 0x63, 2, 0xd0, 1, 0xfb, 0x00, 2, 0x22, 0, 0x10, 0, 0x20, 0, 0xfb, 0x02, 2, 0,
            0xe3, 1, 0, 0x0b,
        ];
        let mut ocode = vec![1];
        leb(&mut ocode, o_b0.len() as u32);
        ocode.extend_from_slice(&o_b0);
        sec(&mut outer_bytes, 10, &ocode);
        let outer_mod = engine.compile(&outer_bytes).unwrap();

        let eng_for_cb = engine.clone();
        let mod2_for_cb = mod2.clone();
        let trigger = store
            .create_module_host_func(&outer_mod, TypeIdx(3), move |caller, args| {
                let s_val = args[0];
                let get_s = caller.store().create_module_host_func(
                    &mod2_for_cb,
                    TypeIdx(3),
                    move |_c, _| Ok(RunOutcome::Returned(vec![s_val])),
                )?;
                let mut inner_linker = Linker::new(&eng_for_cb);
                inner_linker.define("m", "get_s", External::Func(get_s))?;
                let err = inner_linker
                    .instantiate(caller.store(), &mod2_for_cb)
                    .unwrap_err();
                assert_eq!(err.kind, ErrorKind::Trap);
                Ok(RunOutcome::Returned(vec![]))
            })
            .unwrap();

        let mut outer_linker = Linker::new(&engine);
        outer_linker
            .define("h", "trigger", External::Func(trigger))
            .unwrap();
        let outer_inst = outer_linker.instantiate(&mut store, &outer_mod).unwrap();
        let External::Func(run) = outer_inst.export(&store, "run").unwrap() else {
            unreachable!();
        };

        assert_eq!(
            store.invoke(run, &[]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(85)])
        );
    }
}
