//! Native AOT compiled [`NativeComponent`], instantiation engine, and [`NativeComponentInstance`].
//!
//! Reuses [`wtime_component::Component`] for binary decoding and static validation, compiles every
//! embedded core WebAssembly module (including inside nested components) natively via
//! [`wtime_aot_host::Module::new`], and instantiates components directly onto a
//! [`wtime_aot_host::Store`].

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use wtime_aot_host::{
    AsContext, AsContextMut, Engine, Error, Extern, Func, Global, Memory, Module, Result, Store,
    StoreContext, StoreContextMut, Table, Val,
};
use wtime_component::{
    ActiveCallScope, Alias, AsyncStateTable, CanonFunc, Component, ComponentError,
    ComponentFuncType, ComponentLimits, ComponentType, ComponentVal, CoreInstanceExpr, CoreSort,
    CoreType, DecodedComponent, DecodedSection, ExternDesc, InstanceExpr, InstanceTypeDecl,
    RawComponentType, RawDefinedType, RawFuncType, RawValType, ResourceHandle, ResourceTable,
    ResourceTypeId, Sort, TypeBound, ValType, VariantCase, fresh_resource_type_id,
    validate_canon_options,
};
use wtime_types::{FuncType as CoreFuncType, ValType as CoreValType};

use crate::async_canon::{
    CrossComponentLowerer, PendingNativeAsyncIo, WaitableWaitLowerer, eval_async_builtin,
    eval_async_lower, invoke_async_lifted_async, invoke_async_lifted_with_native_resources,
    validate_async_callback_func, validate_async_lifted_core_func,
};
use crate::async_rt::{ComponentCallAsync, NativeAsyncHostCallContext, invoke_lifted_async};
use crate::canon::{
    MAX_FLAT_PARAMS, NativeCanonOptions, canonicalize_f32, canonicalize_f64,
    core_func_type_for_lower, core_func_type_to_aot, ensure_may_leave, ensure_memory32, expect_f32,
    expect_f64, expect_i32, invoke_lifted_with_native_resources, lift_lowered_args_journaled,
    lower_lowered_result_with_native_resources, validate_lifted_core_func,
    validate_post_return_func, validate_realloc_func, validate_resource_dtor_func,
};
use crate::linker::{
    NativeComponentLinker, NativeHostCallContext, NativeHostFunc, NativeHostInstance,
    NativeHostResource, func_types_compatible, lookup_semver_compatible,
    lookup_semver_compatible_by, val_types_compatible,
};
use crate::resource::{
    NativeResourceDestructor, NativeResources, NativeResourcesTemplate, component_err,
    trap_uncaught_wasm_exception,
};
use crate::typed::{ComponentLift, ComponentLower, TypedComponentFunc};

static NEXT_COMPONENT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

fn fresh_component_instance_id() -> u64 {
    NEXT_COMPONENT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed)
}

/// Zero-copy shared reference to a [`DecodedComponent`] node inside a single shared root
/// [`Arc<DecodedComponent>`] tree, addressed by section indices of enclosing
/// [`DecodedSection::Component`] sections from the root.
///
/// Cloning is O(1) and never copies embedded core Wasm byte vectors, custom sections, or nested
/// component subtrees, preventing quadratic/exponential memory amplification on deeply nested
/// components.
#[derive(Clone)]
pub(crate) struct DecodedNodeRef {
    root: Arc<DecodedComponent>,
    path: Arc<[usize]>,
}

impl DecodedNodeRef {
    pub(crate) fn root(decoded: Arc<DecodedComponent>) -> Self {
        Self {
            root: decoded,
            path: Arc::from([]),
        }
    }

    fn child(&self, section_index: usize) -> Self {
        let mut path = Vec::with_capacity(self.path.len() + 1);
        path.extend_from_slice(&self.path);
        path.push(section_index);
        Self {
            root: Arc::clone(&self.root),
            path: Arc::from(path),
        }
    }

    pub(crate) fn get(&self) -> &DecodedComponent {
        let mut cur: &DecodedComponent = &self.root;
        for &sec_idx in self.path.iter() {
            match &cur.sections[sec_idx] {
                DecodedSection::Component(nested) => cur = nested,
                _ => {
                    unreachable!("DecodedNodeRef path always points to DecodedSection::Component")
                }
            }
        }
        cur
    }
}

/// Pre-compiled representation of a component tree (shared decoded AST reference + natively
/// compiled core modules).
#[derive(Clone)]
pub(crate) struct CompiledComponent {
    pub(crate) decoded: DecodedNodeRef,
    pub(crate) core_modules: Arc<[Module]>,
    pub(crate) nested_components: Arc<[CompiledComponent]>,
}

fn compile_decoded_tree(engine: &Engine, decoded: DecodedNodeRef) -> Result<CompiledComponent> {
    let mut core_modules = Vec::new();
    let mut nested_components = Vec::new();
    for (sec_idx, section) in decoded.get().sections.iter().enumerate() {
        match section {
            DecodedSection::CoreModule(bytes) => {
                core_modules.push(Module::new(engine, bytes)?);
            }
            DecodedSection::Component(_) => {
                nested_components.push(compile_decoded_tree(engine, decoded.child(sec_idx))?);
            }
            _ => {}
        }
    }
    Ok(CompiledComponent {
        decoded,
        core_modules: Arc::from(core_modules),
        nested_components: Arc::from(nested_components),
    })
}

pub(crate) fn collect_compiled_modules_dfs<'a>(
    compiled: &'a CompiledComponent,
    out: &mut Vec<([u8; 32], &'a Module)>,
) -> Result<()> {
    let mut mod_idx = 0usize;
    let mut nested_idx = 0usize;
    for section in &compiled.decoded.get().sections {
        match section {
            DecodedSection::CoreModule(bytes) => {
                let module = compiled.core_modules.get(mod_idx).ok_or_else(|| {
                    Error::msg(
                        "internal error: compiled core module count mismatch during serialization",
                    )
                })?;
                let digest = wtime_aot_host::bundle::sha256_digest(bytes);
                out.push((digest, module));
                mod_idx += 1;
            }
            DecodedSection::Component(_) => {
                let nested = compiled.nested_components.get(nested_idx).ok_or_else(|| {
                    Error::msg(
                        "internal error: nested component count mismatch during serialization",
                    )
                })?;
                collect_compiled_modules_dfs(nested, out)?;
                nested_idx += 1;
            }
            _ => {}
        }
    }
    if mod_idx != compiled.core_modules.len() || nested_idx != compiled.nested_components.len() {
        return Err(Error::msg(
            "internal error: trailing compiled artifacts during component serialization",
        ));
    }
    Ok(())
}

pub(crate) fn reconstruct_compiled_tree_dfs(
    decoded: DecodedNodeRef,
    modules: &mut std::vec::IntoIter<([u8; 32], Module)>,
) -> Result<CompiledComponent> {
    let mut core_modules = Vec::new();
    let mut nested_components = Vec::new();
    for (sec_idx, section) in decoded.get().sections.iter().enumerate() {
        match section {
            DecodedSection::CoreModule(bytes) => {
                let (recorded_sha, module) = modules.next().ok_or_else(|| {
                    Error::msg(
                        "precompiled component bundle has fewer core modules than component binary",
                    )
                })?;
                let expected_sha = wtime_aot_host::bundle::sha256_digest(bytes);
                if recorded_sha != expected_sha || module.source_wasm_sha256() != Some(expected_sha)
                {
                    return Err(Error::msg(
                        "precompiled component bundle core module SHA-256 mismatch against embedded Wasm binary",
                    ));
                }
                core_modules.push(module);
            }
            DecodedSection::Component(_) => {
                nested_components.push(reconstruct_compiled_tree_dfs(
                    decoded.child(sec_idx),
                    modules,
                )?);
            }
            _ => {}
        }
    }
    Ok(CompiledComponent {
        decoded,
        core_modules: Arc::from(core_modules),
        nested_components: Arc::from(nested_components),
    })
}

/// A decoded, validated, and natively AOT-compiled WebAssembly Component ready for instantiation.
///
/// Embedded core WebAssembly modules are compiled once via [`wtime_aot_host::Module::new`], so a
/// single [`NativeComponent`] can be instantiated repeatedly across multiple stores with zero
/// recompilation.
#[derive(Clone)]
pub struct NativeComponent {
    engine: Engine,
    raw_bytes: Arc<[u8]>,
    component: Component,
    compiled: Arc<CompiledComponent>,
}

impl std::fmt::Debug for NativeComponent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeComponent")
            .field("limits", &self.component.limits())
            .field("core_modules", &self.compiled.core_modules.len())
            .field("nested_components", &self.compiled.nested_components.len())
            .finish()
    }
}

impl NativeComponent {
    /// Decodes, validates, and natively compiles a Component Model binary using default
    /// [`ComponentLimits`].
    pub fn from_binary(engine: &Engine, bytes: &[u8]) -> Result<Self> {
        Self::from_binary_with_limits(engine, bytes, ComponentLimits::default())
    }

    /// Convenience alias for [`Self::from_binary`].
    pub fn from_bytes(engine: &Engine, bytes: &[u8]) -> Result<Self> {
        Self::from_binary(engine, bytes)
    }

    /// Decodes, validates, and natively compiles a Component Model binary using explicit
    /// [`ComponentLimits`].
    pub fn from_binary_with_limits(
        engine: &Engine,
        bytes: &[u8],
        limits: ComponentLimits,
    ) -> Result<Self> {
        let component = Component::from_binary_with_limits(bytes, limits).map_err(component_err)?;
        let compiled = Arc::new(compile_decoded_tree(
            engine,
            DecodedNodeRef::root(component.decoded_arc()),
        )?);
        Ok(Self {
            engine: engine.clone(),
            raw_bytes: Arc::from(bytes),
            component,
            compiled,
        })
    }

    pub(crate) fn from_precompiled_parts(
        engine: Engine,
        raw_bytes: Arc<[u8]>,
        component: Component,
        compiled: Arc<CompiledComponent>,
    ) -> Self {
        Self {
            engine,
            raw_bytes,
            component,
            compiled,
        }
    }

    pub(crate) fn raw_bytes(&self) -> &[u8] {
        &self.raw_bytes
    }

    pub(crate) fn compiled(&self) -> &CompiledComponent {
        &self.compiled
    }

    /// Returns the [`Engine`] that compiled this component's native core modules.
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// Returns the underlying validated [`wtime_component::Component`].
    pub fn component(&self) -> &Component {
        &self.component
    }

    /// Returns the underlying [`DecodedComponent`] AST.
    pub fn decoded(&self) -> &DecodedComponent {
        self.component.decoded()
    }

    /// Returns the [`ComponentLimits`] validated for this component.
    pub fn limits(&self) -> ComponentLimits {
        self.component.limits()
    }
}

/// A live callable native Component Model function (either host-implemented or `canon lift`-ed
/// from native AOT guest Wasm).
pub enum NativeComponentFunc<T> {
    /// Host function registered on a [`NativeComponentLinker`].
    Host(Arc<NativeHostFunc<T>>),
    /// Guest core WebAssembly function wrapped via `canon lift`.
    Lifted {
        /// Underlying native AOT guest core WebAssembly function.
        core_func: Func,
        /// Component function signature.
        ty: Arc<ComponentFuncType>,
        /// Shared `Arc<ValType>` for the function result (enables zero-clone `TaskFrameGuard`
        /// and pointer-equality fast paths in `canon task.return`).
        result_arc: Option<Arc<ValType>>,
        /// Resolved canonical options (memory, realloc, post-return, string encoding).
        opts: Box<NativeCanonOptions>,
        /// Shared component resource table and native destructors.
        resources: NativeResources<T>,
        /// `true` when lifted with the Component Model Async `async` option.
        is_async: bool,
        /// Optional Component Model Async stackless callback core function.
        callback: Option<Func>,
        /// Shared Component Model Async handle/waitable table for this instance.
        async_state: Arc<Mutex<AsyncStateTable>>,
        /// Shared pending async read/write side-effect registry for this instance.
        pending_io: PendingNativeAsyncIo,
    },
}

impl<T> Clone for NativeComponentFunc<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Host(h) => Self::Host(Arc::clone(h)),
            Self::Lifted {
                core_func,
                ty,
                result_arc,
                opts,
                resources,
                is_async,
                callback,
                async_state,
                pending_io,
            } => Self::Lifted {
                core_func: *core_func,
                ty: Arc::clone(ty),
                result_arc: result_arc.as_ref().map(Arc::clone),
                opts: opts.clone(),
                resources: resources.clone(),
                is_async: *is_async,
                callback: *callback,
                async_state: Arc::clone(async_state),
                pending_io: pending_io.clone(),
            },
        }
    }
}

impl<T> NativeComponentFunc<T> {
    /// Returns this function's resolved [`ComponentFuncType`].
    pub fn ty(&self) -> &ComponentFuncType {
        match self {
            Self::Host(h) => &h.ty,
            Self::Lifted { ty, .. } => ty,
        }
    }

    /// Returns `true` if this function was lifted with the Component Model Async `async` option
    /// (or is an async host function).
    pub(crate) fn is_async_lift(&self) -> bool {
        match self {
            Self::Lifted { is_async, .. } => *is_async,
            Self::Host(h) => h.ty.is_async,
        }
    }

    /// Returns the Component Model Async instance ID associated with a lifted guest function.
    pub(crate) fn async_instance_id(&self) -> Option<u64> {
        match self {
            Self::Lifted { opts, .. } => Some(opts.async_instance_id),
            Self::Host(_) => None,
        }
    }

    /// Invokes this component function with `args` inside `store`.
    pub fn call(
        &self,
        store: impl AsContextMut<Data = T>,
        resources: &NativeResources<T>,
        args: &[ComponentVal],
    ) -> Result<Option<ComponentVal>> {
        self.call_checked(store, resources, args)
            .map_err(|(err, _)| err)
    }

    /// Invokes this component function asynchronously on a managed, guard-page-protected guest
    /// fiber (`wtime_aot_host::TypedFunc::call_async`).
    ///
    /// Returns a `!Send` [`ComponentCallAsync`] future that cooperatively yields `Poll::Pending`
    /// whenever the guest suspends in an async host import (such as async `wasi:io/poll`,
    /// `wasi:sockets`, or `wasi:http/outgoing-handler`) or reaches
    /// `Store::fuel_async_yield_interval`.
    pub fn call_async<'a>(
        &self,
        store: &'a mut Store<T>,
        resources: &NativeResources<T>,
        args: &[ComponentVal],
    ) -> ComponentCallAsync<'a, Option<ComponentVal>>
    where
        T: Send + 'static,
    {
        match self {
            Self::Host(h) => {
                let h = Arc::clone(h);
                let res = resources.clone();
                let owned_args = args.to_vec();
                ComponentCallAsync::new(async move {
                    if let Some(ref async_cb) = h.async_callback {
                        let async_ctx = NativeAsyncHostCallContext::from_store(
                            store.as_context_mut(),
                            Arc::clone(res.table()),
                        );
                        let (_returned_ctx, out) = async_cb(async_ctx, owned_args).await?;
                        Ok(out)
                    } else {
                        let mut ctx =
                            NativeHostCallContext::new(store.as_context_mut(), res.table());
                        (h.callback)(&mut ctx, &owned_args)
                    }
                })
            }
            Self::Lifted {
                core_func,
                ty,
                opts,
                resources: res,
                is_async: false,
                ..
            } => invoke_lifted_async(
                store,
                *core_func,
                Arc::clone(ty),
                (**opts).clone(),
                res.clone(),
                args.to_vec(),
            ),
            Self::Lifted {
                core_func,
                ty,
                result_arc,
                opts,
                resources: res,
                is_async: true,
                callback,
                async_state,
                pending_io,
            } => invoke_async_lifted_async(
                store,
                *core_func,
                *callback,
                Arc::clone(ty),
                result_arc.as_ref().map(Arc::clone),
                (**opts).clone(),
                res.clone(),
                Arc::clone(async_state),
                pending_io.clone(),
                args.to_vec(),
            ),
        }
    }

    pub(crate) fn call_checked(
        &self,
        mut store: impl AsContextMut<Data = T>,
        resources: &NativeResources<T>,
        args: &[ComponentVal],
    ) -> std::result::Result<Option<ComponentVal>, (Error, bool)> {
        match self {
            Self::Host(h) => {
                let mut ctx = NativeHostCallContext::new(store.as_context_mut(), resources.table());
                (h.callback)(&mut ctx, args).map_err(|err| (err, false))
            }
            Self::Lifted {
                core_func,
                ty,
                opts,
                resources: res,
                is_async: false,
                ..
            } => invoke_lifted_with_native_resources(store, *core_func, ty, opts, res, args),
            Self::Lifted {
                core_func,
                ty,
                opts,
                resources: res,
                is_async: true,
                callback,
                async_state,
                pending_io,
                ..
            } => invoke_async_lifted_with_native_resources(
                store,
                *core_func,
                *callback,
                ty,
                opts,
                res,
                async_state,
                pending_io,
                args,
            ),
        }
    }
}

/// Resolved type entry tracked inside an instantiating component scope.
#[derive(Clone)]
enum ResolvedType {
    Val(Arc<ValType>, Option<Arc<ValType>>),
    Func(Arc<ComponentFuncType>, Option<Arc<ValType>>),
    Resource(ResourceTypeId),
    Instance(Vec<InstanceTypeDecl>),
    Component,
}

/// Any exported item of an instantiated native component or host interface.
pub enum NativeComponentExport<T> {
    /// Exported component function.
    Func(NativeComponentFunc<T>),
    /// Exported nested component instance / interface.
    Instance(NativeComponentInstanceBag<T>),
    /// Exported value.
    Value(ComponentVal),
    /// Exported resource type identity.
    ResourceType(ResourceTypeId),
    /// Exported value or function type.
    Type(ComponentType),
    /// Exported nested component definition.
    Component(DecodedComponent),
    /// Exported native AOT core WebAssembly module.
    CoreModule(Module),
}

impl<T> Clone for NativeComponentExport<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Func(f) => Self::Func(f.clone()),
            Self::Instance(i) => Self::Instance(i.clone()),
            Self::Value(v) => Self::Value(v.clone()),
            Self::ResourceType(id) => Self::ResourceType(*id),
            Self::Type(t) => Self::Type(t.clone()),
            Self::Component(c) => Self::Component(c.clone()),
            Self::CoreModule(m) => Self::CoreModule(m.clone()),
        }
    }
}

/// Bag of named exports produced by an instantiated native component or inline instance expression.
pub struct NativeComponentInstanceBag<T> {
    pub(crate) exports: Arc<BTreeMap<String, NativeComponentExport<T>>>,
}

impl<T> Default for NativeComponentInstanceBag<T> {
    fn default() -> Self {
        Self {
            exports: Arc::new(BTreeMap::new()),
        }
    }
}

impl<T> Clone for NativeComponentInstanceBag<T> {
    fn clone(&self) -> Self {
        Self {
            exports: Arc::clone(&self.exports),
        }
    }
}

fn export_matches_sort<T>(exp: &NativeComponentExport<T>, sort: Sort) -> bool {
    match sort {
        Sort::Func => matches!(exp, NativeComponentExport::Func(_)),
        Sort::Instance => matches!(exp, NativeComponentExport::Instance(_)),
        Sort::Value => matches!(exp, NativeComponentExport::Value(_)),
        Sort::Type => matches!(
            exp,
            NativeComponentExport::ResourceType(_) | NativeComponentExport::Type(_)
        ),
        Sort::Component => matches!(exp, NativeComponentExport::Component(_)),
        Sort::Core(CoreSort::Module) => matches!(exp, NativeComponentExport::CoreModule(_)),
        Sort::Core(_) => false,
    }
}

impl<T> NativeComponentInstanceBag<T> {
    /// Looks up a named export inside this instance bag, falling back to the highest
    /// SemVer-compatible versioned export when no exact match exists.
    pub fn get(&self, name: &str) -> Option<&NativeComponentExport<T>> {
        lookup_semver_compatible(&self.exports, name).map(|(_, v)| v)
    }

    pub(crate) fn get_for_sort(&self, sort: Sort, name: &str) -> Option<&NativeComponentExport<T>> {
        lookup_semver_compatible_by(&self.exports, name, |v| export_matches_sort(v, sort))
            .map(|(_, v)| v)
    }

    /// Looks up an exported component function by name, using SemVer-compatible lookup for
    /// versioned names.
    pub fn get_func(&self, name: &str) -> Option<&NativeComponentFunc<T>> {
        lookup_semver_compatible_by(&self.exports, name, |v| {
            matches!(v, NativeComponentExport::Func(_))
        })
        .and_then(|(_, v)| match v {
            NativeComponentExport::Func(f) => Some(f),
            _ => None,
        })
    }

    /// Looks up an exported nested instance by name, using SemVer-compatible lookup for versioned
    /// interface names (e.g., `wasi:cli/run@0.2.0` matches `wasi:cli/run@0.2.12`).
    pub fn get_instance(&self, name: &str) -> Option<&NativeComponentInstanceBag<T>> {
        lookup_semver_compatible_by(&self.exports, name, |v| {
            matches!(v, NativeComponentExport::Instance(_))
        })
        .and_then(|(_, v)| match v {
            NativeComponentExport::Instance(i) => Some(i),
            _ => None,
        })
    }

    /// Looks up an exported nominal resource type ID by name.
    pub fn get_resource_type(&self, name: &str) -> Option<ResourceTypeId> {
        lookup_semver_compatible_by(&self.exports, name, |v| {
            matches!(
                v,
                NativeComponentExport::ResourceType(_)
                    | NativeComponentExport::Type(ComponentType::Resource(_))
            )
        })
        .and_then(|(_, v)| match v {
            NativeComponentExport::ResourceType(id) => Some(*id),
            NativeComponentExport::Type(ComponentType::Resource(id)) => Some(*id),
            _ => None,
        })
    }

    /// Lists all export names in lexicographical order.
    pub fn export_names(&self) -> Vec<&str> {
        self.exports.keys().map(String::as_str).collect()
    }

    /// Iterates over all `(name, export)` pairs in lexicographical order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &NativeComponentExport<T>)> {
        self.exports.iter().map(|(k, v)| (k.as_str(), v))
    }
}

/// Shared execution context (resource table, Component Model Async handle/waitable table, and
/// pending async I/O registry) enabling multiple independently instantiated
/// [`NativeComponentInstance`]s on the same [`wtime_aot_host::Store`] to share `own<R>` /
/// `borrow<R>` resource handles, streams, futures, and cooperative async waitable sets.
pub struct NativeComponentContext<T> {
    pub(crate) resources: NativeResources<T>,
    pub(crate) async_state: Arc<Mutex<AsyncStateTable>>,
    pub(crate) pending_io: PendingNativeAsyncIo,
}

impl<T> Clone for NativeComponentContext<T> {
    fn clone(&self) -> Self {
        Self {
            resources: self.resources.clone(),
            async_state: Arc::clone(&self.async_state),
            pending_io: self.pending_io.clone(),
        }
    }
}

impl<T> NativeComponentContext<T> {
    /// Creates a new shared [`NativeComponentContext`] enforcing `limits`.
    pub fn new(limits: ComponentLimits) -> Self {
        let resources = NativeResources::new(limits.max_resource_handles);
        let async_state = Arc::new(Mutex::new(AsyncStateTable::new(
            limits.max_resource_handles,
            limits.max_list_elements.min(65_536),
        )));
        crate::canon::register_resource_async_state(resources.table(), &async_state);
        let pending_io = PendingNativeAsyncIo::new();
        Self {
            resources,
            async_state,
            pending_io,
        }
    }

    /// Returns the shared [`ResourceTable`] backing all components instantiated in this context.
    pub fn resources(&self) -> &Arc<Mutex<ResourceTable>> {
        self.resources.table()
    }

    /// Returns the native resource registry shared across this context.
    pub fn native_resources(&self) -> &NativeResources<T> {
        &self.resources
    }

    /// Returns the shared [`AsyncStateTable`] backing Component Model Async operations in this
    /// context.
    pub fn async_state(&self) -> &Arc<Mutex<AsyncStateTable>> {
        &self.async_state
    }
}

/// An instantiated native AOT WebAssembly Component bound to a [`wtime_aot_host::Store`] and
/// [`ResourceTable`].
pub struct NativeComponentInstance<T> {
    exports: NativeComponentInstanceBag<T>,
    resources: NativeResources<T>,
    async_state: Arc<Mutex<AsyncStateTable>>,
    pending_io: PendingNativeAsyncIo,
}

impl<T> Clone for NativeComponentInstance<T> {
    fn clone(&self) -> Self {
        Self {
            exports: self.exports.clone(),
            resources: self.resources.clone(),
            async_state: Arc::clone(&self.async_state),
            pending_io: self.pending_io.clone(),
        }
    }
}

impl<T> std::fmt::Debug for NativeComponentInstance<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeComponentInstance")
            .field("exports", &self.exports.export_names())
            .finish()
    }
}

impl<T> NativeComponentInstance<T> {
    /// Returns the shared [`ResourceTable`] backing all resources in this component instance.
    pub fn resources(&self) -> &Arc<Mutex<ResourceTable>> {
        self.resources.table()
    }

    /// Returns the native resource registry (pairing [`ResourceTable`] with native destructors).
    pub fn native_resources(&self) -> &NativeResources<T> {
        &self.resources
    }

    /// Returns the shared [`AsyncStateTable`] backing Component Model Async (`0.3` preview)
    /// futures, streams, waitable sets, subtasks, and error contexts in this instance.
    pub fn async_state(&self) -> &Arc<Mutex<AsyncStateTable>> {
        &self.async_state
    }

    /// Returns a cloneable [`NativeComponentContext`] sharing this instance's resource table,
    /// async state table, and pending async I/O registry so peer components instantiated via
    /// [`NativeComponentLinker::instantiate_with_context`] share resource and async handle spaces.
    pub fn context(&self) -> NativeComponentContext<T> {
        NativeComponentContext {
            resources: self.resources.clone(),
            async_state: Arc::clone(&self.async_state),
            pending_io: self.pending_io.clone(),
        }
    }

    /// Returns the top-level export bag of this component instance.
    pub fn exports(&self) -> &NativeComponentInstanceBag<T> {
        &self.exports
    }

    /// Clones a top-level export by name (using SemVer-compatible lookup for versioned names).
    pub fn export(&self, name: &str) -> Result<NativeComponentExport<T>> {
        self.exports
            .get(name)
            .cloned()
            .ok_or_else(|| component_err(ComponentError::link(format!("unknown export '{name}'"))))
    }

    /// Clones a top-level exported interface/instance bag by name (using SemVer-compatible lookup).
    pub fn export_instance(&self, name: &str) -> Result<NativeComponentInstanceBag<T>> {
        self.get_instance(name).cloned()
    }

    /// Looks up a top-level exported component function by name.
    pub fn get_func(&self, name: &str) -> Result<&NativeComponentFunc<T>> {
        self.exports.get_func(name).ok_or_else(|| {
            component_err(ComponentError::link(format!(
                "unknown exported function '{name}'"
            )))
        })
    }

    /// Looks up a top-level exported interface/instance by name.
    pub fn get_instance(&self, name: &str) -> Result<&NativeComponentInstanceBag<T>> {
        self.exports.get_instance(name).ok_or_else(|| {
            component_err(ComponentError::link(format!(
                "unknown exported instance '{name}'"
            )))
        })
    }

    /// Looks up a top-level exported resource type by name.
    pub fn get_resource_type(&self, name: &str) -> Result<ResourceTypeId> {
        self.exports.get_resource_type(name).ok_or_else(|| {
            component_err(ComponentError::link(format!(
                "unknown exported resource type '{name}'"
            )))
        })
    }

    /// Validates and resolves a statically typed top-level exported component function handle
    /// ([`TypedComponentFunc<P, R>`]).
    ///
    /// Component signature checking and underlying [`wtime_aot_host::TypedFunc`] resolution happen
    /// once here; subsequent [`TypedComponentFunc::call`] invocations on flat scalar/unit
    /// signatures perform zero heap allocations.
    pub fn get_typed_func<P: ComponentLower, R: ComponentLift>(
        &self,
        store: impl AsContext,
        name: &str,
    ) -> Result<TypedComponentFunc<P, R>> {
        let func = self.get_func(name)?;
        TypedComponentFunc::from_component_func(store, func)
    }

    /// Looks up a component function exported inside a named interface instance (e.g.
    /// `wasi:cli/run@0.2.0`, `"run"`), using Component Model SemVer-compatible interface lookup.
    pub fn get_interface_func(
        &self,
        interface: &str,
        func_name: &str,
    ) -> Result<&NativeComponentFunc<T>> {
        let iface = self.get_instance(interface)?;
        iface.get_func(func_name).ok_or_else(|| {
            component_err(ComponentError::link(format!(
                "unknown function '{func_name}' on exported interface '{interface}'"
            )))
        })
    }

    /// Validates and resolves a statically typed function handle exported inside a named interface
    /// instance (e.g. `demo:math/ops@0.1.0`, `"add"`), using Component Model SemVer-compatible
    /// interface lookup.
    pub fn get_interface_typed_func<P: ComponentLower, R: ComponentLift>(
        &self,
        store: impl AsContext,
        interface: &str,
        func_name: &str,
    ) -> Result<TypedComponentFunc<P, R>> {
        let func = self.get_interface_func(interface, func_name)?;
        TypedComponentFunc::from_component_func(store, func)
    }

    /// Invokes a top-level exported component function by name.
    pub fn call(
        &self,
        store: impl AsContextMut<Data = T>,
        name: &str,
        args: &[ComponentVal],
    ) -> Result<Option<ComponentVal>> {
        let func = self.get_func(name)?.clone();
        func.call(store, &self.resources, args)
    }

    /// Invokes a top-level exported component function asynchronously on a managed guest fiber.
    pub fn call_async<'a>(
        &self,
        store: &'a mut Store<T>,
        name: &str,
        args: &[ComponentVal],
    ) -> ComponentCallAsync<'a, Option<ComponentVal>>
    where
        T: Send + 'static,
    {
        match self.get_func(name) {
            Ok(func) => func.call_async(store, &self.resources, args),
            Err(err) => ComponentCallAsync::new(async move { Err(err) }),
        }
    }

    /// Invokes a function exported inside a named interface instance (e.g. `wasi:cli/run@0.2.0`,
    /// `"run"`), using Component Model SemVer-compatible interface lookup.
    pub fn call_interface(
        &self,
        store: impl AsContextMut<Data = T>,
        interface: &str,
        func_name: &str,
        args: &[ComponentVal],
    ) -> Result<Option<ComponentVal>> {
        let func = self.get_interface_func(interface, func_name)?.clone();
        func.call(store, &self.resources, args)
    }

    /// Invokes a function exported inside a named interface instance asynchronously on a managed
    /// guest fiber, using Component Model SemVer-compatible interface lookup.
    pub fn call_interface_async<'a>(
        &self,
        store: &'a mut Store<T>,
        interface: &str,
        func_name: &str,
        args: &[ComponentVal],
    ) -> ComponentCallAsync<'a, Option<ComponentVal>>
    where
        T: Send + 'static,
    {
        match self.get_interface_func(interface, func_name).cloned() {
            Ok(f) => f.call_async(store, &self.resources, args),
            Err(err) => ComponentCallAsync::new(async move { Err(err) }),
        }
    }

    /// Drops a resource handle owned by the host, invoking any guest or host destructor after
    /// releasing the [`ResourceTable`] mutex.
    pub fn drop_resource(
        &self,
        store: impl AsContextMut<Data = T>,
        handle: ResourceHandle,
    ) -> Result<()> {
        self.resources
            .drop_handle(store, handle.type_id, handle.table_id)
    }
}

// -----------------------------------------------------------------------------
// Instantiation Engine
// -----------------------------------------------------------------------------

#[derive(Clone, Default)]
struct CoreInstanceBag {
    exports: BTreeMap<String, Extern>,
}

struct EvalScope<T> {
    core_modules: Vec<Module>,
    core_instances: Vec<CoreInstanceBag>,
    core_funcs: Vec<Func>,
    core_memories: Vec<Memory>,
    core_tables: Vec<Table>,
    core_globals: Vec<Global>,
    core_types: Vec<CoreType>,

    components: Vec<CompiledComponent>,
    instances: Vec<NativeComponentInstanceBag<T>>,
    types: Vec<ResolvedType>,
    funcs: Vec<NativeComponentFunc<T>>,
    values: Vec<ComponentVal>,
}

impl<T> Default for EvalScope<T> {
    fn default() -> Self {
        Self {
            core_modules: Vec::new(),
            core_instances: Vec::new(),
            core_funcs: Vec::new(),
            core_memories: Vec::new(),
            core_tables: Vec::new(),
            core_globals: Vec::new(),
            core_types: Vec::new(),
            components: Vec::new(),
            instances: Vec::new(),
            types: Vec::new(),
            funcs: Vec::new(),
            values: Vec::new(),
        }
    }
}

impl<T> Clone for EvalScope<T> {
    fn clone(&self) -> Self {
        Self {
            core_modules: self.core_modules.clone(),
            core_instances: self.core_instances.clone(),
            core_funcs: self.core_funcs.clone(),
            core_memories: self.core_memories.clone(),
            core_tables: self.core_tables.clone(),
            core_globals: self.core_globals.clone(),
            core_types: self.core_types.clone(),
            components: self.components.clone(),
            instances: self.instances.clone(),
            types: self.types.clone(),
            funcs: self.funcs.clone(),
            values: self.values.clone(),
        }
    }
}

enum ImportBinding<T> {
    Func(NativeComponentFunc<T>),
    Instance(NativeComponentInstanceBag<T>),
    Resource(ResourceTypeId),
    Type(ResolvedType),
    Value(ComponentVal),
    Component(CompiledComponent),
    CoreModule(Module),
}

impl<T> Clone for ImportBinding<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Func(f) => Self::Func(f.clone()),
            Self::Instance(i) => Self::Instance(i.clone()),
            Self::Resource(id) => Self::Resource(*id),
            Self::Type(t) => Self::Type(t.clone()),
            Self::Value(v) => Self::Value(v.clone()),
            Self::Component(c) => Self::Component(c.clone()),
            Self::CoreModule(m) => Self::CoreModule(m.clone()),
        }
    }
}

struct PreRootPlan<T> {
    types: Vec<Option<ResolvedType>>,
    imports: Vec<ImportBinding<T>>,
}

struct PreState<T> {
    engine: Engine,
    component: NativeComponent,
    limits: ComponentLimits,
    bindings: BTreeMap<String, ImportBinding<T>>,
    root_plan: PreRootPlan<T>,
    resources_template: NativeResourcesTemplate<T>,
    waitable_wait_lowerer: Option<WaitableWaitLowerer<T>>,
    cross_lowerer: Option<CrossComponentLowerer<T>>,
}

/// Pre-validated, cheaply cloneable instantiation template for a [`NativeComponent`].
///
/// Created once via [`NativeComponentLinker::instantiate_pre`], which validates [`Engine`]
/// compatibility and all component imports (including Component Model SemVer-compatible interface
/// resolution and structural/nominal type matching) upfront. The compiled component and snapshotted
/// linker bindings live behind an [`Arc`], so [`Clone::clone`] is O(1) and [`Self::instantiate`]
/// can safely instantiate fresh component instances concurrently across independent [`Store`]s.
pub struct NativeComponentInstancePre<T> {
    inner: Arc<PreState<T>>,
}

impl<T> Clone for NativeComponentInstancePre<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T> std::fmt::Debug for NativeComponentInstancePre<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeComponentInstancePre")
            .field("component", &self.inner.component)
            .field("limits", &self.inner.limits)
            .field("bindings", &self.inner.bindings.len())
            .finish()
    }
}

impl<T: 'static> NativeComponentInstancePre<T> {
    /// Returns the [`Engine`] bound to this pre-instantiated component template.
    pub fn engine(&self) -> &Engine {
        &self.inner.engine
    }

    /// Returns the underlying compiled [`NativeComponent`].
    pub fn component(&self) -> &NativeComponent {
        &self.inner.component
    }

    /// Returns the effective [`ComponentLimits`] enforced when instantiating this template.
    pub fn limits(&self) -> ComponentLimits {
        self.inner.limits
    }

    /// Instantiates this pre-validated component into `store`, creating fresh per-instance core
    /// module instances, resource tables, and async state tables while reusing the snapshotted
    /// host bindings.
    pub fn instantiate(
        &self,
        store: impl AsContextMut<Data = T>,
    ) -> Result<NativeComponentInstance<T>> {
        instantiate_from_snapshot(
            &self.inner.engine,
            self.inner.waitable_wait_lowerer.as_ref(),
            self.inner.cross_lowerer.as_ref(),
            self.inner.limits,
            None,
            Some(&self.inner.resources_template),
            None,
            &self.inner.bindings,
            Some(&self.inner.root_plan),
            store,
            &self.inner.component,
            false,
        )
    }

    /// Instantiates this pre-validated component into `store`, sharing `context`'s resource table,
    /// async state table, and pending async I/O registry with peer components in the same context.
    pub fn instantiate_with_context(
        &self,
        store: impl AsContextMut<Data = T>,
        context: &NativeComponentContext<T>,
    ) -> Result<NativeComponentInstance<T>> {
        instantiate_from_snapshot(
            &self.inner.engine,
            self.inner.waitable_wait_lowerer.as_ref(),
            self.inner.cross_lowerer.as_ref(),
            self.inner.limits,
            None,
            Some(&self.inner.resources_template),
            Some(context),
            &self.inner.bindings,
            Some(&self.inner.root_plan),
            store,
            &self.inner.component,
            false,
        )
    }
}

fn export_contains_store_bound_guest<T>(exp: &NativeComponentExport<T>) -> bool {
    match exp {
        NativeComponentExport::Func(NativeComponentFunc::Lifted { .. }) => true,
        NativeComponentExport::Instance(bag) => {
            bag.exports.values().any(export_contains_store_bound_guest)
        }
        _ => false,
    }
}

fn export_to_import_binding<T>(
    engine: &Engine,
    exp: &NativeComponentExport<T>,
) -> Result<ImportBinding<T>> {
    match exp {
        NativeComponentExport::Func(f) => Ok(ImportBinding::Func(f.clone())),
        NativeComponentExport::Instance(bag) => Ok(ImportBinding::Instance(bag.clone())),
        NativeComponentExport::Value(v) => Ok(ImportBinding::Value(v.clone())),
        NativeComponentExport::ResourceType(id) => Ok(ImportBinding::Resource(*id)),
        NativeComponentExport::Type(ct) => {
            let rt = component_type_to_resolved(ct).unwrap_or(ResolvedType::Instance(Vec::new()));
            Ok(ImportBinding::Type(rt))
        }
        NativeComponentExport::Component(decoded) => {
            let compiled =
                compile_decoded_tree(engine, DecodedNodeRef::root(Arc::new(decoded.clone())))?;
            Ok(ImportBinding::Component(compiled))
        }
        NativeComponentExport::CoreModule(m) => Ok(ImportBinding::CoreModule(m.clone())),
    }
}

fn build_linker_bindings<T>(
    linker: &NativeComponentLinker<T>,
) -> Result<BTreeMap<String, ImportBinding<T>>> {
    let mut bindings = BTreeMap::new();
    for (name, hf) in &linker.funcs {
        bindings.insert(
            name.clone(),
            ImportBinding::Func(NativeComponentFunc::Host(Arc::new(hf.clone()))),
        );
    }
    for (name, hi) in &linker.instances {
        bindings.insert(
            name.clone(),
            ImportBinding::Instance(host_instance_to_bag(hi)),
        );
    }
    for (name, hr) in &linker.resources {
        bindings.insert(name.clone(), ImportBinding::Resource(hr.type_id));
    }
    for (name, ty) in &linker.types {
        if let Some(rt) = component_type_to_resolved(ty) {
            bindings.insert(name.clone(), ImportBinding::Type(rt));
        }
    }
    for (name, m) in &linker.core_modules {
        bindings.insert(name.clone(), ImportBinding::CoreModule(m.clone()));
    }
    for (name, exp) in &linker.component_exports {
        bindings.insert(name.clone(), export_to_import_binding(&linker.engine, exp)?);
    }
    Ok(bindings)
}

fn effective_limits(
    linker_limits: ComponentLimits,
    comp_limits: ComponentLimits,
) -> ComponentLimits {
    let mut limits = linker_limits;
    limits.max_resource_handles = limits
        .max_resource_handles
        .min(comp_limits.max_resource_handles);
    limits.max_list_elements = limits.max_list_elements.min(comp_limits.max_list_elements);
    limits.max_string_bytes = limits.max_string_bytes.min(comp_limits.max_string_bytes);
    limits
}

fn binding_matches_extern_desc<T>(binding: &ImportBinding<T>, desc: ExternDesc) -> bool {
    matches!(
        (desc, binding),
        (ExternDesc::Func(_), ImportBinding::Func(_))
            | (ExternDesc::Instance(_), ImportBinding::Instance(_))
            | (
                ExternDesc::Type(TypeBound::SubResource),
                ImportBinding::Resource(_)
            )
            | (
                ExternDesc::Type(TypeBound::Eq(_)),
                ImportBinding::Resource(_) | ImportBinding::Type(_),
            )
            | (ExternDesc::Value(_), ImportBinding::Value(_))
            | (ExternDesc::Component(_), ImportBinding::Component(_))
            | (ExternDesc::CoreModule(_), ImportBinding::CoreModule(_))
    )
}

fn lookup_root_import<'a, T>(
    imports: &'a BTreeMap<String, ImportBinding<T>>,
    name: &str,
    desc: ExternDesc,
) -> Option<&'a ImportBinding<T>> {
    lookup_semver_compatible_by(imports, name, |b| binding_matches_extern_desc(b, desc))
        .map(|(_, b)| b)
        .or_else(|| imports.get(name))
}

#[derive(Clone)]
enum PreType {
    Known(ResolvedType),
    Opaque,
}

#[derive(Clone)]
enum PreInstance {
    Known(BTreeMap<String, PreExport>),
    Opaque,
}

#[derive(Clone)]
enum PreExport {
    Func,
    Instance(PreInstance),
    Value,
    Type(PreType),
    Component,
    CoreModule(Option<Engine>),
}

#[derive(Clone, Default)]
struct PreScope {
    core_modules: usize,
    core_types: usize,
    components: usize,
    instances: Vec<PreInstance>,
    types: Vec<PreType>,
    funcs: usize,
    values: usize,
}

fn pre_instance_from_bag<T>(bag: &NativeComponentInstanceBag<T>) -> PreInstance {
    let mut exports = BTreeMap::new();
    for (name, exp) in bag.exports.as_ref() {
        let pre_exp = match exp {
            NativeComponentExport::Func(_) => PreExport::Func,
            NativeComponentExport::Instance(sub) => PreExport::Instance(pre_instance_from_bag(sub)),
            NativeComponentExport::Value(_) => PreExport::Value,
            NativeComponentExport::ResourceType(id) => {
                PreExport::Type(PreType::Known(ResolvedType::Resource(*id)))
            }
            NativeComponentExport::Type(ct) => {
                let rt =
                    component_type_to_resolved(ct).unwrap_or(ResolvedType::Instance(Vec::new()));
                PreExport::Type(PreType::Known(rt))
            }
            NativeComponentExport::Component(_) => PreExport::Component,
            NativeComponentExport::CoreModule(m) => PreExport::CoreModule(Some(m.engine().clone())),
        };
        exports.insert(name.clone(), pre_exp);
    }
    PreInstance::Known(exports)
}

fn pre_export_matches_sort(exp: &PreExport, sort: Sort) -> bool {
    match sort {
        Sort::Func => matches!(exp, PreExport::Func),
        Sort::Instance => matches!(exp, PreExport::Instance(_)),
        Sort::Value => matches!(exp, PreExport::Value),
        Sort::Type => matches!(exp, PreExport::Type(_)),
        Sort::Component => matches!(exp, PreExport::Component),
        Sort::Core(CoreSort::Module) => matches!(exp, PreExport::CoreModule(_)),
        Sort::Core(_) => false,
    }
}

fn pre_export_from_sort(scope: &PreScope, sort: Sort, idx: u32) -> Result<PreExport> {
    let i = idx as usize;
    match sort {
        Sort::Func => {
            if i < scope.funcs {
                Ok(PreExport::Func)
            } else {
                Err(component_err(ComponentError::link(format!(
                    "func {idx} out of bounds"
                ))))
            }
        }
        Sort::Instance => Ok(PreExport::Instance(
            scope
                .instances
                .get(i)
                .ok_or_else(|| {
                    component_err(ComponentError::link(format!(
                        "instance {idx} out of bounds"
                    )))
                })?
                .clone(),
        )),
        Sort::Value => {
            if i < scope.values {
                Ok(PreExport::Value)
            } else {
                Err(component_err(ComponentError::link(format!(
                    "value {idx} out of bounds"
                ))))
            }
        }
        Sort::Type => Ok(PreExport::Type(
            scope
                .types
                .get(i)
                .ok_or_else(|| {
                    component_err(ComponentError::link(format!("type {idx} out of bounds")))
                })?
                .clone(),
        )),
        Sort::Component => {
            if i < scope.components {
                Ok(PreExport::Component)
            } else {
                Err(component_err(ComponentError::link(format!(
                    "component {idx} out of bounds"
                ))))
            }
        }
        Sort::Core(CoreSort::Module) => {
            if i < scope.core_modules {
                Ok(PreExport::CoreModule(None))
            } else {
                Err(component_err(ComponentError::link(format!(
                    "core module {idx} out of bounds"
                ))))
            }
        }
        Sort::Core(other) => Err(component_err(ComponentError::link(format!(
            "unsupported component export sort Core({other:?})"
        )))),
    }
}

fn resolve_pre_valtype_arc(vt: RawValType, scope: &PreScope) -> Result<Option<Arc<ValType>>> {
    match vt {
        RawValType::Primitive(p) => Ok(Some(Arc::new(ValType::from_primitive(p)))),
        RawValType::TypeIdx(idx) => match scope.types.get(idx as usize) {
            Some(PreType::Known(ResolvedType::Val(v, _))) => Ok(Some(Arc::clone(v))),
            Some(PreType::Opaque) => Ok(None),
            _ => Err(component_err(ComponentError::validation(format!(
                "type index {idx} is not a defined value type"
            )))),
        },
    }
}

fn resolve_pre_valtype(vt: RawValType, scope: &PreScope) -> Result<Option<ValType>> {
    match vt {
        RawValType::Primitive(p) => Ok(Some(ValType::from_primitive(p))),
        RawValType::TypeIdx(idx) => match scope.types.get(idx as usize) {
            Some(PreType::Known(ResolvedType::Val(v, _))) => Ok(Some((**v).clone())),
            Some(PreType::Opaque) => Ok(None),
            _ => Err(component_err(ComponentError::validation(format!(
                "type index {idx} is not a defined value type"
            )))),
        },
    }
}

fn resolve_pre_raw_func_type(
    rf: &RawFuncType,
    scope: &PreScope,
) -> Result<Option<(ComponentFuncType, Option<Arc<ValType>>)>> {
    let mut params = Vec::with_capacity(rf.params.len());
    for (name, vt) in &rf.params {
        let Some(resolved) = resolve_pre_valtype(*vt, scope)? else {
            return Ok(None);
        };
        params.push((name.clone(), resolved));
    }
    let (result, result_arc) = if let Some(vt) = rf.result {
        let Some(resolved) = resolve_pre_valtype_arc(vt, scope)? else {
            return Ok(None);
        };
        (Some((*resolved).clone()), Some(resolved))
    } else if rf.named_results.is_empty() {
        (None, None)
    } else if rf.named_results.len() == 1 {
        let Some(resolved) = resolve_pre_valtype_arc(rf.named_results[0].1, scope)? else {
            return Ok(None);
        };
        (Some((*resolved).clone()), Some(resolved))
    } else {
        let mut fields = Vec::with_capacity(rf.named_results.len());
        for (name, vt) in &rf.named_results {
            let Some(resolved) = resolve_pre_valtype(*vt, scope)? else {
                return Ok(None);
            };
            fields.push((name.clone(), resolved));
        }
        let rec = ValType::Record(fields);
        (Some(rec.clone()), Some(Arc::new(rec)))
    };
    Ok(Some((
        ComponentFuncType::new(params, result).with_async(rf.is_async),
        result_arc,
    )))
}

fn resolve_pre_raw_type(raw: &RawComponentType, scope: &PreScope) -> Result<PreType> {
    match raw {
        RawComponentType::Defined(def) => {
            let vt = match def {
                RawDefinedType::Primitive(p) => ValType::from_primitive(*p),
                RawDefinedType::Record(fields) => {
                    let mut out = Vec::with_capacity(fields.len());
                    for (name, fty) in fields {
                        let Some(resolved) = resolve_pre_valtype(*fty, scope)? else {
                            return Ok(PreType::Opaque);
                        };
                        out.push((name.clone(), resolved));
                    }
                    ValType::Record(out)
                }
                RawDefinedType::Variant(cases) => {
                    let mut out = Vec::with_capacity(cases.len());
                    for c in cases {
                        let ty = match c.ty {
                            Some(t) => {
                                let Some(resolved) = resolve_pre_valtype(t, scope)? else {
                                    return Ok(PreType::Opaque);
                                };
                                Some(resolved)
                            }
                            None => None,
                        };
                        out.push(VariantCase {
                            name: c.name.clone(),
                            ty,
                        });
                    }
                    ValType::Variant(out)
                }
                RawDefinedType::List(elem) => {
                    let Some(resolved) = resolve_pre_valtype(*elem, scope)? else {
                        return Ok(PreType::Opaque);
                    };
                    ValType::list(resolved)
                }
                RawDefinedType::Tuple(elems) => {
                    let mut out = Vec::with_capacity(elems.len());
                    for e in elems {
                        let Some(resolved) = resolve_pre_valtype(*e, scope)? else {
                            return Ok(PreType::Opaque);
                        };
                        out.push(resolved);
                    }
                    ValType::Tuple(out)
                }
                RawDefinedType::Flags(labels) => ValType::Flags(labels.clone()),
                RawDefinedType::Enum(cases) => ValType::Enum(cases.clone()),
                RawDefinedType::Option(inner) => {
                    let Some(resolved) = resolve_pre_valtype(*inner, scope)? else {
                        return Ok(PreType::Opaque);
                    };
                    ValType::option(resolved)
                }
                RawDefinedType::Result { ok, err } => {
                    let ok_ty = match ok {
                        Some(t) => {
                            let Some(resolved) = resolve_pre_valtype(*t, scope)? else {
                                return Ok(PreType::Opaque);
                            };
                            Some(resolved)
                        }
                        None => None,
                    };
                    let err_ty = match err {
                        Some(t) => {
                            let Some(resolved) = resolve_pre_valtype(*t, scope)? else {
                                return Ok(PreType::Opaque);
                            };
                            Some(resolved)
                        }
                        None => None,
                    };
                    ValType::result(ok_ty, err_ty)
                }
                RawDefinedType::Own(idx) => match scope.types.get(*idx as usize) {
                    Some(PreType::Known(ResolvedType::Resource(id))) => ValType::Own(*id),
                    Some(PreType::Opaque) => return Ok(PreType::Opaque),
                    _ => {
                        return Err(component_err(ComponentError::validation(format!(
                            "type index {idx} is not a resource type"
                        ))));
                    }
                },
                RawDefinedType::Borrow(idx) => match scope.types.get(*idx as usize) {
                    Some(PreType::Known(ResolvedType::Resource(id))) => ValType::Borrow(*id),
                    Some(PreType::Opaque) => return Ok(PreType::Opaque),
                    _ => {
                        return Err(component_err(ComponentError::validation(format!(
                            "type index {idx} is not a resource type"
                        ))));
                    }
                },
                RawDefinedType::Future(inner) => {
                    let inner_arc = match inner {
                        Some(t) => {
                            let Some(resolved) = resolve_pre_valtype_arc(*t, scope)? else {
                                return Ok(PreType::Opaque);
                            };
                            Some(resolved)
                        }
                        None => None,
                    };
                    let outer = ValType::future(inner_arc.as_deref().cloned());
                    return Ok(PreType::Known(ResolvedType::Val(
                        Arc::new(outer),
                        inner_arc,
                    )));
                }
                RawDefinedType::Stream(inner) => {
                    let inner_arc = match inner {
                        Some(t) => {
                            let Some(resolved) = resolve_pre_valtype_arc(*t, scope)? else {
                                return Ok(PreType::Opaque);
                            };
                            Some(resolved)
                        }
                        None => None,
                    };
                    let outer = ValType::stream(inner_arc.as_deref().cloned());
                    return Ok(PreType::Known(ResolvedType::Val(
                        Arc::new(outer),
                        inner_arc,
                    )));
                }
                RawDefinedType::ErrorContext => ValType::ErrorContext,
            };
            Ok(PreType::Known(ResolvedType::Val(Arc::new(vt), None)))
        }
        RawComponentType::Func(rf) => match resolve_pre_raw_func_type(rf, scope)? {
            Some((ft, res_arc)) => Ok(PreType::Known(ResolvedType::Func(Arc::new(ft), res_arc))),
            None => Ok(PreType::Opaque),
        },
        RawComponentType::Resource { .. } => Ok(PreType::Known(ResolvedType::Resource(
            fresh_resource_type_id(),
        ))),
        RawComponentType::Instance(decls) => {
            Ok(PreType::Known(ResolvedType::Instance(decls.clone())))
        }
        RawComponentType::Component(_) => Ok(PreType::Known(ResolvedType::Component)),
    }
}

fn validate_pre_imported_instance<T>(
    engine: &Engine,
    enclosing: &PreScope,
    outer: &[PreScope],
    instance_name: &str,
    decls: &[InstanceTypeDecl],
    bag: &NativeComponentInstanceBag<T>,
) -> Result<()> {
    let mut local = PreScope::default();
    let mut local_bags: Vec<NativeComponentInstanceBag<T>> = Vec::new();
    let mut nested_outer: Vec<&PreScope> = outer.iter().collect();
    nested_outer.push(enclosing);

    for decl in decls {
        match decl {
            InstanceTypeDecl::CoreType(_) => local.core_types += 1,
            InstanceTypeDecl::Type(raw) => {
                let rt = resolve_pre_raw_type(raw, &local)?;
                local.types.push(rt);
            }
            InstanceTypeDecl::Alias(alias) => match alias {
                Alias::Outer {
                    sort: Sort::Type,
                    count,
                    index,
                } => {
                    let target = if *count == 0 {
                        &local
                    } else {
                        let back = *count as usize;
                        if back > nested_outer.len() {
                            return Err(component_err(ComponentError::link(format!(
                                "instance '{instance_name}' outer alias count {count} out of bounds"
                            ))));
                        }
                        nested_outer[nested_outer.len() - back]
                    };
                    let t = target
                        .types
                        .get(*index as usize)
                        .ok_or_else(|| {
                            component_err(ComponentError::link(format!(
                                "instance '{instance_name}' outer alias type {index} out of bounds"
                            )))
                        })?
                        .clone();
                    local.types.push(t);
                }
                Alias::InstanceExport {
                    sort: Sort::Type,
                    instance,
                    name,
                } => {
                    let Some(inst) = local_bags.get(*instance as usize) else {
                        return Err(component_err(ComponentError::link(format!(
                            "instance '{instance_name}' alias instance {instance} out of bounds"
                        ))));
                    };
                    let exp = inst.get_for_sort(Sort::Type, name).ok_or_else(|| {
                        if inst.get(name).is_some() {
                            component_err(ComponentError::link(format!(
                                "instance '{instance_name}' export '{name}' is not a type"
                            )))
                        } else {
                            component_err(ComponentError::link(format!(
                                "instance '{instance_name}' missing aliased type '{name}'"
                            )))
                        }
                    })?;
                    let rt = match exp {
                        NativeComponentExport::ResourceType(id) => ResolvedType::Resource(*id),
                        NativeComponentExport::Type(ct) => component_type_to_resolved(ct)
                            .unwrap_or(ResolvedType::Instance(Vec::new())),
                        _ => {
                            return Err(component_err(ComponentError::link(format!(
                                "instance '{instance_name}' export '{name}' is not a type"
                            ))));
                        }
                    };
                    local.types.push(PreType::Known(rt));
                }
                _ => {}
            },
            InstanceTypeDecl::Export { name, desc } => {
                let exp_name = &name.name;
                match desc {
                    ExternDesc::Type(TypeBound::SubResource) => {
                        let exp = bag.get_for_sort(Sort::Type, exp_name).ok_or_else(|| {
                            component_err(ComponentError::link(format!(
                                "imported instance '{instance_name}' missing resource export '{exp_name}'"
                            )))
                        })?;
                        let id = match exp {
                            NativeComponentExport::ResourceType(id)
                            | NativeComponentExport::Type(ComponentType::Resource(id)) => *id,
                            _ => {
                                return Err(component_err(ComponentError::link(format!(
                                    "imported instance '{instance_name}' export '{exp_name}' is not a resource"
                                ))));
                            }
                        };
                        local.types.push(PreType::Known(ResolvedType::Resource(id)));
                    }
                    ExternDesc::Type(TypeBound::Eq(idx)) => {
                        let expected =
                            local.types.get(*idx as usize).cloned().ok_or_else(|| {
                                component_err(ComponentError::link(format!(
                                    "instance '{instance_name}' type index {idx} out of bounds"
                                )))
                            })?;
                        let actual_exp = bag.get_for_sort(Sort::Type, exp_name).ok_or_else(|| {
                            if bag.get(exp_name).is_some() {
                                component_err(ComponentError::link(format!(
                                    "imported instance '{instance_name}' export '{exp_name}' is not a type"
                                )))
                            } else {
                                component_err(ComponentError::link(format!(
                                    "imported instance '{instance_name}' missing type export '{exp_name}'"
                                )))
                            }
                        })?;
                        let actual = match actual_exp {
                            NativeComponentExport::ResourceType(id) => ResolvedType::Resource(*id),
                            NativeComponentExport::Type(ct) => component_type_to_resolved(ct)
                                .ok_or_else(|| {
                                    component_err(ComponentError::link(format!(
                                        "imported instance '{instance_name}' export '{exp_name}' has unsupported type"
                                    )))
                                })?,
                            _ => {
                                return Err(component_err(ComponentError::link(format!(
                                    "imported instance '{instance_name}' export '{exp_name}' is not a type"
                                ))));
                            }
                        };
                        if let PreType::Known(expected_rt) = expected
                            && !resolved_types_equal(&actual, &expected_rt)
                        {
                            return Err(component_err(ComponentError::link(format!(
                                "imported instance '{instance_name}' type export '{exp_name}' equality mismatch"
                            ))));
                        }
                        local.types.push(PreType::Known(actual));
                    }
                    ExternDesc::Func(ft_idx) => {
                        let actual_fn = bag.get_func(exp_name).ok_or_else(|| {
                            component_err(ComponentError::link(format!(
                                "imported instance '{instance_name}' missing function export '{exp_name}'"
                            )))
                        })?;
                        if let Some(PreType::Known(ResolvedType::Func(expected_ft, _))) =
                            local.types.get(*ft_idx as usize)
                            && !func_types_compatible(actual_fn.ty(), expected_ft)
                        {
                            return Err(component_err(ComponentError::link(format!(
                                "imported instance '{instance_name}' function '{exp_name}' signature mismatch: host provides {:?}, component expects {:?}",
                                actual_fn.ty(),
                                expected_ft
                            ))));
                        }
                    }
                    ExternDesc::Instance(sub_idx) => {
                        let sub_bag = bag.get_instance(exp_name).ok_or_else(|| {
                            component_err(ComponentError::link(format!(
                                "imported instance '{instance_name}' missing instance export '{exp_name}'"
                            )))
                        })?;
                        if let Some(PreType::Known(ResolvedType::Instance(sub_decls))) =
                            local.types.get(*sub_idx as usize).cloned()
                        {
                            let mut sub_outer: Vec<PreScope> = outer.to_vec();
                            sub_outer.push(enclosing.clone());
                            validate_pre_imported_instance(
                                engine, &local, &sub_outer, exp_name, &sub_decls, sub_bag,
                            )?;
                        }
                        local_bags.push(sub_bag.clone());
                        local.instances.push(pre_instance_from_bag(sub_bag));
                    }
                    ExternDesc::Value(_) => {
                        if bag.get_for_sort(Sort::Value, exp_name).is_none() {
                            return Err(component_err(ComponentError::link(format!(
                                "imported instance '{instance_name}' missing value export '{exp_name}'"
                            ))));
                        }
                    }
                    ExternDesc::Component(_) => {
                        if bag.get_for_sort(Sort::Component, exp_name).is_none() {
                            return Err(component_err(ComponentError::link(format!(
                                "imported instance '{instance_name}' missing component export '{exp_name}'"
                            ))));
                        }
                    }
                    ExternDesc::CoreModule(_) => {
                        let Some(NativeComponentExport::CoreModule(m)) =
                            bag.get_for_sort(Sort::Core(CoreSort::Module), exp_name)
                        else {
                            return Err(component_err(ComponentError::link(format!(
                                "imported instance '{instance_name}' missing core module export '{exp_name}'"
                            ))));
                        };
                        if !Engine::same(engine, m.engine()) {
                            return Err(component_err(ComponentError::link(format!(
                                "imported instance '{instance_name}' core module export '{exp_name}' was compiled with a different Engine than NativeComponentLinker"
                            ))));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn apply_pre_import<T>(
    engine: &Engine,
    scope: &mut PreScope,
    name: &str,
    desc: ExternDesc,
    binding: &ImportBinding<T>,
) -> Result<()> {
    match (desc, binding) {
        (ExternDesc::Func(ty_idx), ImportBinding::Func(func)) => {
            match scope.types.get(ty_idx as usize) {
                Some(PreType::Known(ResolvedType::Func(expected, _))) => {
                    if !func_types_compatible(func.ty(), expected) {
                        return Err(component_err(ComponentError::link(format!(
                            "function import '{name}' type mismatch: host provides {:?}, component expects {:?}",
                            func.ty(),
                            expected
                        ))));
                    }
                }
                Some(PreType::Opaque) => {}
                _ => {
                    return Err(component_err(ComponentError::link(format!(
                        "import '{name}' type {ty_idx} is not a function type"
                    ))));
                }
            }
            scope.funcs += 1;
            Ok(())
        }
        (ExternDesc::Instance(ty_idx), ImportBinding::Instance(bag)) => {
            if let Some(PreType::Known(ResolvedType::Instance(decls))) =
                scope.types.get(ty_idx as usize).cloned()
            {
                validate_pre_imported_instance(engine, scope, &[], name, &decls, bag)?;
            }
            scope.instances.push(pre_instance_from_bag(bag));
            Ok(())
        }
        (ExternDesc::Type(TypeBound::SubResource), ImportBinding::Resource(id)) => {
            scope
                .types
                .push(PreType::Known(ResolvedType::Resource(*id)));
            Ok(())
        }
        (ExternDesc::Type(TypeBound::Eq(idx)), ImportBinding::Resource(id)) => {
            match scope.types.get(idx as usize) {
                Some(PreType::Known(ResolvedType::Resource(expected_id))) => {
                    if expected_id != id {
                        return Err(component_err(ComponentError::link(format!(
                            "resource type import '{name}' nominal mismatch"
                        ))));
                    }
                }
                Some(PreType::Opaque) => {}
                Some(PreType::Known(_)) => {
                    return Err(component_err(ComponentError::link(format!(
                        "type import '{name}' kind mismatch: expected non-resource type, got resource"
                    ))));
                }
                None => {
                    return Err(component_err(ComponentError::link(format!(
                        "type import '{name}' eq index {idx} out of bounds"
                    ))));
                }
            }
            scope
                .types
                .push(PreType::Known(ResolvedType::Resource(*id)));
            Ok(())
        }
        (ExternDesc::Type(TypeBound::Eq(idx)), ImportBinding::Type(rt)) => {
            match scope.types.get(idx as usize) {
                Some(PreType::Known(expected)) => {
                    if !resolved_types_equal(rt, expected) {
                        return Err(component_err(ComponentError::link(format!(
                            "type import '{name}' equality mismatch"
                        ))));
                    }
                }
                Some(PreType::Opaque) => {}
                None => {
                    return Err(component_err(ComponentError::link(format!(
                        "type import '{name}' eq index {idx} out of bounds"
                    ))));
                }
            }
            scope.types.push(PreType::Known(rt.clone()));
            Ok(())
        }
        (ExternDesc::Value(_), ImportBinding::Value(_)) => {
            scope.values += 1;
            Ok(())
        }
        (ExternDesc::Component(_), ImportBinding::Component(_)) => {
            scope.components += 1;
            Ok(())
        }
        (ExternDesc::CoreModule(_), ImportBinding::CoreModule(m)) => {
            if !Engine::same(engine, m.engine()) {
                return Err(component_err(ComponentError::link(format!(
                    "core module import '{name}' was compiled with a different Engine than NativeComponentLinker"
                ))));
            }
            scope.core_modules += 1;
            Ok(())
        }
        _ => Err(component_err(ComponentError::link(format!(
            "import '{name}' kind mismatch for descriptor {desc:?}"
        )))),
    }
}

fn eval_pre_alias(engine: &Engine, alias: &Alias, scope: &mut PreScope) -> Result<()> {
    match alias {
        Alias::CoreInstanceExport { .. } => Ok(()),
        Alias::InstanceExport {
            sort,
            instance,
            name,
        } => {
            let inst = scope
                .instances
                .get(*instance as usize)
                .ok_or_else(|| {
                    component_err(ComponentError::link(format!(
                        "component instance {instance} out of bounds"
                    )))
                })?
                .clone();
            match inst {
                PreInstance::Opaque => {
                    match sort {
                        Sort::Func => scope.funcs += 1,
                        Sort::Instance => scope.instances.push(PreInstance::Opaque),
                        Sort::Value => scope.values += 1,
                        Sort::Type => scope.types.push(PreType::Opaque),
                        Sort::Component => scope.components += 1,
                        Sort::Core(CoreSort::Module) => scope.core_modules += 1,
                        Sort::Core(_) => {
                            return Err(component_err(ComponentError::link(format!(
                                "instance export '{name}' sort mismatch (expected {sort:?})"
                            ))));
                        }
                    }
                    Ok(())
                }
                PreInstance::Known(exports) => {
                    let exp = match lookup_semver_compatible_by(&exports, name, |v| {
                        pre_export_matches_sort(v, *sort)
                    }) {
                        Some((_, exp)) => exp,
                        None => {
                            if lookup_semver_compatible(&exports, name).is_some() {
                                return Err(component_err(ComponentError::link(format!(
                                    "instance export '{name}' sort mismatch (expected {sort:?})"
                                ))));
                            }
                            return Err(component_err(ComponentError::link(format!(
                                "component instance {instance} has no export '{name}'"
                            ))));
                        }
                    };
                    match (sort, exp) {
                        (Sort::Func, PreExport::Func) => scope.funcs += 1,
                        (Sort::Instance, PreExport::Instance(i)) => scope.instances.push(i.clone()),
                        (Sort::Value, PreExport::Value) => scope.values += 1,
                        (Sort::Type, PreExport::Type(t)) => scope.types.push(t.clone()),
                        (Sort::Component, PreExport::Component) => scope.components += 1,
                        (Sort::Core(CoreSort::Module), PreExport::CoreModule(mod_eng)) => {
                            if let Some(m_eng) = mod_eng
                                && !Engine::same(engine, m_eng)
                            {
                                return Err(component_err(ComponentError::link(format!(
                                    "aliased core module '{name}' was compiled with a different Engine than NativeComponentLinker"
                                ))));
                            }
                            scope.core_modules += 1;
                        }
                        _ => {
                            return Err(component_err(ComponentError::link(format!(
                                "instance export '{name}' sort mismatch (expected {sort:?})"
                            ))));
                        }
                    }
                    Ok(())
                }
            }
        }
        Alias::Outer { sort, count, index } => {
            if *count > 0 {
                return Err(component_err(ComponentError::link(format!(
                    "outer alias count {count} exceeds enclosing depth 0"
                ))));
            }
            let idx = *index as usize;
            match sort {
                Sort::Type => {
                    let t = scope
                        .types
                        .get(idx)
                        .ok_or_else(|| {
                            component_err(ComponentError::link(format!(
                                "outer alias type {index} out of bounds"
                            )))
                        })?
                        .clone();
                    scope.types.push(t);
                }
                Sort::Component => {
                    if idx >= scope.components {
                        return Err(component_err(ComponentError::link(format!(
                            "outer alias component {index} out of bounds"
                        ))));
                    }
                    scope.components += 1;
                }
                Sort::Core(CoreSort::Module) => {
                    if idx >= scope.core_modules {
                        return Err(component_err(ComponentError::link(format!(
                            "outer alias core module {index} out of bounds"
                        ))));
                    }
                    scope.core_modules += 1;
                }
                Sort::Core(CoreSort::Type) => {
                    if idx >= scope.core_types {
                        return Err(component_err(ComponentError::link(format!(
                            "outer alias core type {index} out of bounds"
                        ))));
                    }
                    scope.core_types += 1;
                }
                _ => {
                    return Err(component_err(ComponentError::link(format!(
                        "unsupported outer alias sort {sort:?}"
                    ))));
                }
            }
            Ok(())
        }
    }
}

/// Dry-run static validation of a component's top-level imports against snapshotted linker
/// bindings, preserving type/alias/resource/instance index spaces (including opaque placeholders
/// for exports of instantiated nested components) without touching a [`Store`].
fn pre_validate_component_imports<T>(
    engine: &Engine,
    compiled: &CompiledComponent,
    imports: &BTreeMap<String, ImportBinding<T>>,
) -> Result<PreRootPlan<T>> {
    let mut scope = PreScope::default();
    let mut next_core_mod = 0usize;
    let mut next_nested_comp = 0usize;
    let mut has_dynamic_types = false;
    let mut pre_types: Vec<Option<ResolvedType>> = Vec::new();
    let mut pre_imports: Vec<ImportBinding<T>> = Vec::new();

    for section in &compiled.decoded.get().sections {
        match section {
            DecodedSection::Custom(_) | DecodedSection::CoreInstances(_) => {}
            DecodedSection::Canonicals(canons) => {
                for canon in canons {
                    if matches!(canon, CanonFunc::Lift { .. }) {
                        scope.funcs += 1;
                    }
                }
            }
            DecodedSection::Start(start) => {
                if start.results > 0 {
                    scope.values += 1;
                }
            }
            DecodedSection::CoreModule(_) => {
                if compiled.core_modules.get(next_core_mod).is_none() {
                    return Err(component_err(ComponentError::link(
                        "precompiled core module missing",
                    )));
                }
                next_core_mod += 1;
                scope.core_modules += 1;
            }
            DecodedSection::CoreTypes(cts) => {
                scope.core_types += cts.len();
            }
            DecodedSection::Component(_) => {
                if compiled.nested_components.get(next_nested_comp).is_none() {
                    return Err(component_err(ComponentError::link(
                        "precompiled nested component missing",
                    )));
                }
                next_nested_comp += 1;
                scope.components += 1;
            }
            DecodedSection::Types(raw_types) => {
                for raw in raw_types {
                    if matches!(raw, RawComponentType::Resource { .. }) {
                        has_dynamic_types = true;
                    }
                    let resolved = resolve_pre_raw_type(raw, &scope)?;
                    let cached = if has_dynamic_types {
                        None
                    } else {
                        match &resolved {
                            PreType::Known(
                                rt @ (ResolvedType::Val(_, _) | ResolvedType::Func(_, _)),
                            ) => Some(rt.clone()),
                            PreType::Known(ResolvedType::Instance(_)) => {
                                Some(ResolvedType::Instance(Vec::new()))
                            }
                            PreType::Known(ResolvedType::Component) => {
                                Some(ResolvedType::Component)
                            }
                            _ => None,
                        }
                    };
                    pre_types.push(cached);
                    scope.types.push(resolved);
                }
            }
            DecodedSection::Instances(exprs) => {
                for expr in exprs {
                    match expr {
                        InstanceExpr::Instantiate { component, args } => {
                            has_dynamic_types = true;
                            if (*component as usize) >= scope.components {
                                return Err(component_err(ComponentError::link(format!(
                                    "component index {component} out of bounds"
                                ))));
                            }
                            for (_name, sort, idx) in args {
                                let _ = pre_export_from_sort(&scope, *sort, *idx)?;
                            }
                            scope.instances.push(PreInstance::Opaque);
                        }
                        InstanceExpr::FromExports(items) => {
                            let mut exports = BTreeMap::new();
                            for (name, sort, idx) in items {
                                let exp = pre_export_from_sort(&scope, *sort, *idx)?;
                                exports.insert(name.name.clone(), exp);
                            }
                            scope.instances.push(PreInstance::Known(exports));
                        }
                    }
                }
            }
            DecodedSection::Aliases(aliases) => {
                for alias in aliases {
                    eval_pre_alias(engine, alias, &mut scope)?;
                }
            }
            DecodedSection::Imports(imp_list) => {
                for imp in imp_list {
                    let binding = lookup_root_import(imports, &imp.name.name, imp.desc)
                        .ok_or_else(|| {
                            component_err(ComponentError::link(format!(
                                "missing component import '{}'",
                                imp.name.name
                            )))
                        })?;
                    apply_pre_import(engine, &mut scope, &imp.name.name, imp.desc, binding)?;
                    pre_imports.push(binding.clone());
                }
            }
            DecodedSection::Exports(exp_list) => {
                for exp in exp_list {
                    let item = pre_export_from_sort(&scope, exp.sort, exp.index)?;
                    match item {
                        PreExport::Func => scope.funcs += 1,
                        PreExport::Instance(i) => scope.instances.push(i),
                        PreExport::Value => scope.values += 1,
                        PreExport::Type(t) => scope.types.push(t),
                        PreExport::Component => scope.components += 1,
                        PreExport::CoreModule(_) => scope.core_modules += 1,
                    }
                }
            }
        }
    }
    Ok(PreRootPlan {
        types: pre_types,
        imports: pre_imports,
    })
}

pub(crate) fn instantiate_pre_with_linker<T: 'static>(
    linker: &NativeComponentLinker<T>,
    component: &NativeComponent,
) -> Result<NativeComponentInstancePre<T>> {
    if !Engine::same(linker.engine(), component.engine()) {
        return Err(component_err(ComponentError::link(
            "NativeComponent was compiled with a different Engine than NativeComponentLinker",
        )));
    }

    let limits = effective_limits(linker.limits, component.limits());
    let resources = linker.collect_all_resources();
    for hr in &resources {
        if matches!(hr.dtor, NativeResourceDestructor::Guest(_)) {
            return Err(component_err(ComponentError::link(format!(
                "linker resource '{}' carries a Store-bound guest destructor and cannot be captured in a cross-Store NativeComponentInstancePre",
                hr.name
            ))));
        }
    }
    for (name, exp) in &linker.component_exports {
        if export_contains_store_bound_guest(exp) {
            return Err(component_err(ComponentError::link(format!(
                "linker export '{name}' references a Store-bound guest component instance and cannot be captured in a cross-Store NativeComponentInstancePre; use NativeComponentComposer for static composition or instantiate_with_context on the same Store"
            ))));
        }
    }
    let bindings = build_linker_bindings(linker)?;

    let root_plan =
        pre_validate_component_imports(linker.engine(), &component.compiled, &bindings)?;
    let resources_template =
        NativeResourcesTemplate::from_host_resources(&resources, limits.max_resource_handles);

    Ok(NativeComponentInstancePre {
        inner: Arc::new(PreState {
            engine: linker.engine().clone(),
            component: component.clone(),
            limits,
            bindings,
            root_plan,
            resources_template,
            waitable_wait_lowerer: linker.waitable_wait_lowerer.as_ref().map(Arc::clone),
            cross_lowerer: linker.cross_lowerer.clone(),
        }),
    })
}

pub(crate) fn instantiate_with_linker<T: 'static>(
    linker: &NativeComponentLinker<T>,
    store: impl AsContextMut<Data = T>,
    component: &NativeComponent,
) -> Result<NativeComponentInstance<T>> {
    if !Engine::same(linker.engine(), component.engine()) {
        return Err(component_err(ComponentError::link(
            "NativeComponent was compiled with a different Engine than NativeComponentLinker",
        )));
    }
    let limits = effective_limits(linker.limits, component.limits());
    let resources = linker.collect_all_resources();
    let bindings = build_linker_bindings(linker)?;
    instantiate_from_snapshot(
        linker.engine(),
        linker.waitable_wait_lowerer.as_ref(),
        linker.cross_lowerer.as_ref(),
        limits,
        Some(&resources),
        None,
        None,
        &bindings,
        None,
        store,
        component,
        true,
    )
}

pub(crate) fn instantiate_with_linker_and_context<T: 'static>(
    linker: &NativeComponentLinker<T>,
    store: impl AsContextMut<Data = T>,
    component: &NativeComponent,
    context: &NativeComponentContext<T>,
) -> Result<NativeComponentInstance<T>> {
    if !Engine::same(linker.engine(), component.engine()) {
        return Err(component_err(ComponentError::link(
            "NativeComponent was compiled with a different Engine than NativeComponentLinker",
        )));
    }
    let limits = effective_limits(linker.limits, component.limits());
    let resources = linker.collect_all_resources();
    let bindings = build_linker_bindings(linker)?;
    instantiate_from_snapshot(
        linker.engine(),
        linker.waitable_wait_lowerer.as_ref(),
        linker.cross_lowerer.as_ref(),
        limits,
        Some(&resources),
        None,
        Some(context),
        &bindings,
        None,
        store,
        component,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn instantiate_from_snapshot<T: 'static>(
    engine: &Engine,
    waitable_wait_lowerer: Option<&WaitableWaitLowerer<T>>,
    cross_lowerer: Option<&CrossComponentLowerer<T>>,
    limits: ComponentLimits,
    host_resources: Option<&[NativeHostResource<T>]>,
    resources_template: Option<&NativeResourcesTemplate<T>>,
    shared_context: Option<&NativeComponentContext<T>>,
    bindings: &BTreeMap<String, ImportBinding<T>>,
    root_plan: Option<&PreRootPlan<T>>,
    mut store: impl AsContextMut<Data = T>,
    component: &NativeComponent,
    validate_root_imports: bool,
) -> Result<NativeComponentInstance<T>> {
    if !Engine::same(engine, store.as_context().engine()) {
        return Err(component_err(ComponentError::link(
            "Store belongs to a different Engine than NativeComponentLinker",
        )));
    }

    let (resources, async_state, pending_io, is_root_async) = if let Some(shared) = shared_context {
        if let Some(tmpl) = resources_template {
            tmpl.merge_into(&shared.resources)?;
        } else if let Some(hrs) = host_resources {
            for hr in hrs {
                shared.resources.register_type_if_absent(
                    hr.type_id,
                    Some(hr.name.clone()),
                    false,
                    hr.dtor.clone(),
                )?;
            }
        }
        (
            shared.resources.clone(),
            Arc::clone(&shared.async_state),
            shared.pending_io.clone(),
            false,
        )
    } else {
        let resources = if let Some(tmpl) = resources_template {
            tmpl.instantiate(limits.max_resource_handles)
        } else {
            let resources = NativeResources::new(limits.max_resource_handles);
            if let Some(hrs) = host_resources {
                for hr in hrs {
                    resources.register_type(
                        hr.type_id,
                        Some(hr.name.clone()),
                        false,
                        hr.dtor.clone(),
                    )?;
                }
            }
            resources
        };
        let async_state = Arc::new(Mutex::new(AsyncStateTable::new(
            limits.max_resource_handles,
            limits.max_list_elements.min(65_536),
        )));
        crate::canon::register_resource_async_state(resources.table(), &async_state);
        let pending_io = PendingNativeAsyncIo::new();
        (resources, async_state, pending_io, true)
    };

    let mut ctx = store.as_context_mut();
    let mut outer = Vec::new();
    let exports = eval_component(
        engine,
        waitable_wait_lowerer,
        cross_lowerer,
        &mut ctx,
        &component.compiled,
        bindings,
        root_plan,
        &resources,
        &async_state,
        &pending_io,
        is_root_async,
        validate_root_imports,
        &mut outer,
        limits,
    )?;

    Ok(NativeComponentInstance {
        exports,
        resources,
        async_state,
        pending_io,
    })
}

fn host_instance_to_bag<T>(hi: &NativeHostInstance<T>) -> NativeComponentInstanceBag<T> {
    let mut exports = BTreeMap::new();
    for (name, hf) in &hi.funcs {
        exports.insert(
            name.clone(),
            NativeComponentExport::Func(NativeComponentFunc::Host(Arc::new(hf.clone()))),
        );
    }
    for (name, hr) in &hi.resources {
        exports.insert(
            name.clone(),
            NativeComponentExport::ResourceType(hr.type_id),
        );
    }
    for (name, ty) in &hi.types {
        exports.insert(name.clone(), NativeComponentExport::Type(ty.clone()));
    }
    for (name, sub) in &hi.instances {
        exports.insert(
            name.clone(),
            NativeComponentExport::Instance(host_instance_to_bag(sub)),
        );
    }
    NativeComponentInstanceBag {
        exports: Arc::new(exports),
    }
}

fn component_type_to_resolved(ty: &ComponentType) -> Option<ResolvedType> {
    match ty {
        ComponentType::Val(vt) => {
            let elem = match vt {
                ValType::Future(e) | ValType::Stream(e) => e.as_deref().cloned().map(Arc::new),
                _ => None,
            };
            Some(ResolvedType::Val(Arc::new(vt.clone()), elem))
        }
        ComponentType::Func(ft) => {
            let res_arc = ft.result.clone().map(Arc::new);
            Some(ResolvedType::Func(Arc::new(ft.clone()), res_arc))
        }
        ComponentType::Resource(id) => Some(ResolvedType::Resource(*id)),
        ComponentType::Instance(_) | ComponentType::Component { .. } => None,
    }
}

fn resolved_type_to_export<T>(rt: &ResolvedType) -> NativeComponentExport<T> {
    match rt {
        ResolvedType::Val(vt, _) => NativeComponentExport::Type(ComponentType::Val((**vt).clone())),
        ResolvedType::Func(ft, _) => {
            NativeComponentExport::Type(ComponentType::Func((**ft).clone()))
        }
        ResolvedType::Resource(id) => NativeComponentExport::ResourceType(*id),
        ResolvedType::Instance(_) => {
            NativeComponentExport::Type(ComponentType::Instance(Default::default()))
        }
        ResolvedType::Component => NativeComponentExport::Type(ComponentType::Component {
            imports: BTreeMap::new(),
            exports: BTreeMap::new(),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_component<T: 'static>(
    engine: &Engine,
    waitable_wait_lowerer: Option<&WaitableWaitLowerer<T>>,
    cross_lowerer: Option<&CrossComponentLowerer<T>>,
    store: &mut StoreContextMut<'_, T>,
    compiled: &CompiledComponent,
    imports: &BTreeMap<String, ImportBinding<T>>,
    root_plan: Option<&PreRootPlan<T>>,
    resources: &NativeResources<T>,
    async_state: &Arc<Mutex<AsyncStateTable>>,
    pending_io: &PendingNativeAsyncIo,
    is_root: bool,
    validate_imports: bool,
    outer: &mut Vec<EvalScope<T>>,
    limits: ComponentLimits,
) -> Result<NativeComponentInstanceBag<T>> {
    let instance_id = fresh_component_instance_id();
    let async_instance_id = {
        let mut guard = async_state
            .lock()
            .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?;
        let id = guard.new_instance();
        if is_root {
            guard.set_root_instance(id);
        }
        id
    };
    let may_leave = Arc::new(AtomicBool::new(true));
    let mut scope = EvalScope::<T>::default();
    let mut component_exports = BTreeMap::new();
    let mut next_core_mod = 0usize;
    let mut next_nested_comp = 0usize;
    let mut next_pre_type = 0usize;
    let mut next_pre_import = 0usize;

    for section in &compiled.decoded.get().sections {
        match section {
            DecodedSection::Custom(_) => {}
            DecodedSection::CoreModule(_) => {
                let module = compiled
                    .core_modules
                    .get(next_core_mod)
                    .ok_or_else(|| {
                        component_err(ComponentError::link("precompiled core module missing"))
                    })?
                    .clone();
                next_core_mod += 1;
                scope.core_modules.push(module);
            }
            DecodedSection::CoreInstances(exprs) => {
                for expr in exprs {
                    let bag = match expr {
                        CoreInstanceExpr::Instantiate { module, args } => {
                            let core_mod = scope
                                .core_modules
                                .get(*module as usize)
                                .ok_or_else(|| {
                                    component_err(ComponentError::link(format!(
                                        "core module index {module} out of bounds"
                                    )))
                                })?
                                .clone();
                            // Validate all core instance argument indices upfront and resolve
                            // positional core imports directly into `Instance::new` without
                            // allocating a throwaway `CoreLinker` / `HashMap` per instantiation.
                            for (_, inst_idx) in args {
                                if (*inst_idx as usize) >= scope.core_instances.len() {
                                    return Err(component_err(ComponentError::link(format!(
                                        "core instance index {inst_idx} out of bounds"
                                    ))));
                                }
                            }
                            let mut resolved_externs = Vec::with_capacity(core_mod.imports().len());
                            for imp in core_mod.imports() {
                                let mut found = None;
                                for (mod_name, inst_idx) in args.iter().rev() {
                                    if mod_name == imp.module()
                                        && let Some(ext) = scope.core_instances[*inst_idx as usize]
                                            .exports
                                            .get(imp.name())
                                    {
                                        found = Some(ext.clone());
                                        break;
                                    }
                                }
                                let ext = found.ok_or_else(|| {
                                    component_err(ComponentError::link(format!(
                                        "missing core import `{}::{}`",
                                        imp.module(),
                                        imp.name()
                                    )))
                                })?;
                                resolved_externs.push(ext);
                            }
                            let inst = wtime_aot_host::Instance::new(
                                &mut *store,
                                &core_mod,
                                &resolved_externs,
                            )?;
                            let mut exports = BTreeMap::new();
                            for exp in core_mod.exports() {
                                let name = exp.name().to_owned();
                                if let Some(ext) = inst.get_export(&mut *store, &name) {
                                    exports.insert(name, ext);
                                }
                            }
                            CoreInstanceBag { exports }
                        }
                        CoreInstanceExpr::FromExports(items) => {
                            let mut exports = BTreeMap::new();
                            for (name, sort, idx) in items {
                                let i = *idx as usize;
                                let ext = match sort {
                                    CoreSort::Func => {
                                        let f =
                                            scope.core_funcs.get(i).copied().ok_or_else(|| {
                                                component_err(ComponentError::link(format!(
                                                    "core func index {idx} out of bounds"
                                                )))
                                            })?;
                                        Extern::Func(f)
                                    }
                                    CoreSort::Table => {
                                        let t =
                                            scope.core_tables.get(i).copied().ok_or_else(|| {
                                                component_err(ComponentError::link(format!(
                                                    "core table index {idx} out of bounds"
                                                )))
                                            })?;
                                        Extern::Table(t)
                                    }
                                    CoreSort::Memory => {
                                        let m = scope.core_memories.get(i).copied().ok_or_else(
                                            || {
                                                component_err(ComponentError::link(format!(
                                                    "core memory index {idx} out of bounds"
                                                )))
                                            },
                                        )?;
                                        Extern::Memory(m)
                                    }
                                    CoreSort::Global => {
                                        let g = scope.core_globals.get(i).copied().ok_or_else(
                                            || {
                                                component_err(ComponentError::link(format!(
                                                    "core global index {idx} out of bounds"
                                                )))
                                            },
                                        )?;
                                        Extern::Global(g)
                                    }
                                    other => {
                                        return Err(component_err(ComponentError::link(format!(
                                            "unsupported inline core export sort {other:?}"
                                        ))));
                                    }
                                };
                                exports.insert(name.clone(), ext);
                            }
                            CoreInstanceBag { exports }
                        }
                    };
                    scope.core_instances.push(bag);
                }
            }
            DecodedSection::CoreTypes(cts) => {
                scope.core_types.extend(cts.iter().cloned());
            }
            DecodedSection::Component(_) => {
                let nested = compiled
                    .nested_components
                    .get(next_nested_comp)
                    .ok_or_else(|| {
                        component_err(ComponentError::link("precompiled nested component missing"))
                    })?
                    .clone();
                next_nested_comp += 1;
                scope.components.push(nested);
            }
            DecodedSection::Instances(exprs) => {
                for expr in exprs {
                    let bag = match expr {
                        InstanceExpr::Instantiate { component, args } => {
                            let nested = scope
                                .components
                                .get(*component as usize)
                                .ok_or_else(|| {
                                    component_err(ComponentError::link(format!(
                                        "component index {component} out of bounds"
                                    )))
                                })?
                                .clone();
                            let mut nested_imports = BTreeMap::new();
                            for (name, sort, idx) in args {
                                let binding = binding_from_sort(&scope, *sort, *idx)?;
                                nested_imports.insert(name.clone(), binding);
                            }
                            outer.push(scope.clone());
                            let res = eval_component(
                                engine,
                                waitable_wait_lowerer,
                                cross_lowerer,
                                store,
                                &nested,
                                &nested_imports,
                                None,
                                resources,
                                async_state,
                                pending_io,
                                false,
                                true,
                                outer,
                                limits,
                            );
                            outer.pop();
                            res?
                        }
                        InstanceExpr::FromExports(items) => {
                            let mut exports = BTreeMap::new();
                            for (name, sort, idx) in items {
                                let exp = export_from_sort(&scope, *sort, *idx)?;
                                exports.insert(name.name.clone(), exp);
                            }
                            NativeComponentInstanceBag {
                                exports: Arc::new(exports),
                            }
                        }
                    };
                    scope.instances.push(bag);
                }
            }
            DecodedSection::Aliases(aliases) => {
                for alias in aliases {
                    eval_alias(engine, alias, &mut scope, outer)?;
                }
            }
            DecodedSection::Types(raw_types) => {
                for raw in raw_types {
                    if let Some(plan) = root_plan
                        && let Some(Some(cached)) = plan.types.get(next_pre_type)
                    {
                        next_pre_type += 1;
                        scope.types.push(cached.clone());
                        continue;
                    }
                    next_pre_type += 1;
                    let resolved = resolve_raw_type(
                        raw,
                        &scope,
                        resources,
                        Some(instance_id),
                        Some((engine, store.as_context())),
                    )?;
                    scope.types.push(resolved);
                }
            }
            DecodedSection::Canonicals(canons) => {
                for canon in canons {
                    eval_canon(
                        engine,
                        instance_id,
                        async_instance_id,
                        &may_leave,
                        canon,
                        &mut scope,
                        store,
                        resources,
                        async_state,
                        pending_io,
                        waitable_wait_lowerer,
                        cross_lowerer,
                        limits,
                    )?;
                }
            }
            DecodedSection::Start(start) => {
                let func = scope
                    .funcs
                    .get(start.func as usize)
                    .ok_or_else(|| {
                        component_err(ComponentError::link(format!(
                            "start func index {} out of bounds",
                            start.func
                        )))
                    })?
                    .clone();
                let mut call_args = Vec::with_capacity(start.args.len());
                for &vidx in &start.args {
                    let v = scope
                        .values
                        .get(vidx as usize)
                        .ok_or_else(|| {
                            component_err(ComponentError::link(format!(
                                "start arg value {vidx} out of bounds"
                            )))
                        })?
                        .clone();
                    call_args.push(v);
                }
                let result = func.call(&mut *store, resources, &call_args)?;
                if start.results > 0 {
                    let val = result.ok_or_else(|| {
                        component_err(ComponentError::link(
                            "start function expected result value but got none",
                        ))
                    })?;
                    scope.values.push(val);
                }
            }
            DecodedSection::Imports(imp_list) => {
                for imp in imp_list {
                    let binding = if let Some(plan) = root_plan
                        && let Some(cached) = plan.imports.get(next_pre_import)
                    {
                        next_pre_import += 1;
                        cached
                    } else {
                        next_pre_import += 1;
                        if is_root {
                            lookup_root_import(imports, &imp.name.name, imp.desc)
                        } else {
                            imports.get(&imp.name.name)
                        }
                        .ok_or_else(|| {
                            component_err(ComponentError::link(format!(
                                "missing component import '{}'",
                                imp.name.name
                            )))
                        })?
                    };
                    apply_import(
                        engine,
                        &mut scope,
                        outer,
                        &imp.name.name,
                        imp.desc,
                        binding,
                        validate_imports,
                    )?;
                }
            }
            DecodedSection::Exports(exp_list) => {
                for exp in exp_list {
                    let item = export_from_sort(&scope, exp.sort, exp.index)?;
                    component_exports.insert(exp.name.name.clone(), item.clone());
                    match item {
                        NativeComponentExport::Func(f) => scope.funcs.push(f),
                        NativeComponentExport::Instance(i) => scope.instances.push(i),
                        NativeComponentExport::Value(v) => scope.values.push(v),
                        NativeComponentExport::ResourceType(id) => {
                            scope.types.push(ResolvedType::Resource(id));
                        }
                        NativeComponentExport::Type(ct) => {
                            let rt = component_type_to_resolved(&ct)
                                .unwrap_or(ResolvedType::Instance(Vec::new()));
                            scope.types.push(rt);
                        }
                        NativeComponentExport::Component(c) => {
                            let comp =
                                compile_decoded_tree(engine, DecodedNodeRef::root(Arc::new(c)))?;
                            scope.components.push(comp);
                        }
                        NativeComponentExport::CoreModule(m) => scope.core_modules.push(m),
                    }
                }
            }
        }
    }

    Ok(NativeComponentInstanceBag {
        exports: Arc::new(component_exports),
    })
}

fn binding_from_sort<T>(scope: &EvalScope<T>, sort: Sort, idx: u32) -> Result<ImportBinding<T>> {
    let i = idx as usize;
    match sort {
        Sort::Func => Ok(ImportBinding::Func(
            scope
                .funcs
                .get(i)
                .ok_or_else(|| {
                    component_err(ComponentError::link(format!("func {idx} out of bounds")))
                })?
                .clone(),
        )),
        Sort::Instance => Ok(ImportBinding::Instance(
            scope
                .instances
                .get(i)
                .ok_or_else(|| {
                    component_err(ComponentError::link(format!(
                        "instance {idx} out of bounds"
                    )))
                })?
                .clone(),
        )),
        Sort::Value => Ok(ImportBinding::Value(
            scope
                .values
                .get(i)
                .ok_or_else(|| {
                    component_err(ComponentError::link(format!("value {idx} out of bounds")))
                })?
                .clone(),
        )),
        Sort::Type => match scope.types.get(i) {
            Some(ResolvedType::Resource(id)) => Ok(ImportBinding::Resource(*id)),
            Some(other) => Ok(ImportBinding::Type(other.clone())),
            None => Err(component_err(ComponentError::link(format!(
                "type {idx} out of bounds"
            )))),
        },
        Sort::Component => Ok(ImportBinding::Component(
            scope
                .components
                .get(i)
                .ok_or_else(|| {
                    component_err(ComponentError::link(format!(
                        "component {idx} out of bounds"
                    )))
                })?
                .clone(),
        )),
        Sort::Core(CoreSort::Module) => Ok(ImportBinding::CoreModule(
            scope
                .core_modules
                .get(i)
                .ok_or_else(|| {
                    component_err(ComponentError::link(format!(
                        "core module {idx} out of bounds"
                    )))
                })?
                .clone(),
        )),
        Sort::Core(other) => Err(component_err(ComponentError::link(format!(
            "unsupported component argument sort Core({other:?})"
        )))),
    }
}

fn export_from_sort<T>(
    scope: &EvalScope<T>,
    sort: Sort,
    idx: u32,
) -> Result<NativeComponentExport<T>> {
    let i = idx as usize;
    match sort {
        Sort::Func => Ok(NativeComponentExport::Func(
            scope
                .funcs
                .get(i)
                .ok_or_else(|| {
                    component_err(ComponentError::link(format!("func {idx} out of bounds")))
                })?
                .clone(),
        )),
        Sort::Instance => Ok(NativeComponentExport::Instance(
            scope
                .instances
                .get(i)
                .ok_or_else(|| {
                    component_err(ComponentError::link(format!(
                        "instance {idx} out of bounds"
                    )))
                })?
                .clone(),
        )),
        Sort::Value => Ok(NativeComponentExport::Value(
            scope
                .values
                .get(i)
                .ok_or_else(|| {
                    component_err(ComponentError::link(format!("value {idx} out of bounds")))
                })?
                .clone(),
        )),
        Sort::Type => {
            let rt = scope.types.get(i).ok_or_else(|| {
                component_err(ComponentError::link(format!("type {idx} out of bounds")))
            })?;
            Ok(resolved_type_to_export(rt))
        }
        Sort::Component => Ok(NativeComponentExport::Component(
            scope
                .components
                .get(i)
                .ok_or_else(|| {
                    component_err(ComponentError::link(format!(
                        "component {idx} out of bounds"
                    )))
                })?
                .decoded
                .get()
                .clone(),
        )),
        Sort::Core(CoreSort::Module) => Ok(NativeComponentExport::CoreModule(
            scope
                .core_modules
                .get(i)
                .ok_or_else(|| {
                    component_err(ComponentError::link(format!(
                        "core module {idx} out of bounds"
                    )))
                })?
                .clone(),
        )),
        Sort::Core(other) => Err(component_err(ComponentError::link(format!(
            "unsupported component export sort Core({other:?})"
        )))),
    }
}

fn apply_import<T>(
    engine: &Engine,
    scope: &mut EvalScope<T>,
    outer: &[EvalScope<T>],
    name: &str,
    desc: ExternDesc,
    binding: &ImportBinding<T>,
    validate_imports: bool,
) -> Result<()> {
    match (desc, binding) {
        (ExternDesc::Func(ty_idx), ImportBinding::Func(func)) => {
            if validate_imports {
                let expected = match scope.types.get(ty_idx as usize) {
                    Some(ResolvedType::Func(ft, _)) => ft,
                    _ => {
                        return Err(component_err(ComponentError::link(format!(
                            "import '{name}' type {ty_idx} is not a function type"
                        ))));
                    }
                };
                if !func_types_compatible(func.ty(), expected) {
                    return Err(component_err(ComponentError::link(format!(
                        "function import '{name}' type mismatch: host provides {:?}, component expects {:?}",
                        func.ty(),
                        expected
                    ))));
                }
            }
            scope.funcs.push(func.clone());
            Ok(())
        }
        (ExternDesc::Instance(ty_idx), ImportBinding::Instance(bag)) => {
            if validate_imports
                && let Some(ResolvedType::Instance(decls)) =
                    scope.types.get(ty_idx as usize).cloned()
            {
                validate_imported_instance(engine, scope, outer, name, &decls, bag)?;
            }
            scope.instances.push(bag.clone());
            Ok(())
        }
        (ExternDesc::Type(TypeBound::SubResource), ImportBinding::Resource(id)) => {
            scope.types.push(ResolvedType::Resource(*id));
            Ok(())
        }
        (ExternDesc::Type(TypeBound::Eq(idx)), ImportBinding::Resource(id)) => {
            let expected = scope.types.get(idx as usize).ok_or_else(|| {
                component_err(ComponentError::link(format!(
                    "type import '{name}' eq index {idx} out of bounds"
                )))
            })?;
            let ResolvedType::Resource(expected_id) = expected else {
                return Err(component_err(ComponentError::link(format!(
                    "type import '{name}' kind mismatch: expected non-resource type, got resource"
                ))));
            };
            if expected_id != id {
                return Err(component_err(ComponentError::link(format!(
                    "resource type import '{name}' nominal mismatch"
                ))));
            }
            scope.types.push(ResolvedType::Resource(*id));
            Ok(())
        }
        (ExternDesc::Type(TypeBound::Eq(idx)), ImportBinding::Type(rt)) => {
            let expected = scope.types.get(idx as usize).ok_or_else(|| {
                component_err(ComponentError::link(format!(
                    "type import '{name}' eq index {idx} out of bounds"
                )))
            })?;
            if !resolved_types_equal(rt, expected) {
                return Err(component_err(ComponentError::link(format!(
                    "type import '{name}' equality mismatch"
                ))));
            }
            scope.types.push(rt.clone());
            Ok(())
        }
        (ExternDesc::Value(_), ImportBinding::Value(v)) => {
            scope.values.push(v.clone());
            Ok(())
        }
        (ExternDesc::Component(_), ImportBinding::Component(c)) => {
            scope.components.push(c.clone());
            Ok(())
        }
        (ExternDesc::CoreModule(_), ImportBinding::CoreModule(m)) => {
            if !Engine::same(engine, m.engine()) {
                return Err(component_err(ComponentError::link(format!(
                    "core module import '{name}' was compiled with a different Engine than NativeComponentLinker"
                ))));
            }
            scope.core_modules.push(m.clone());
            Ok(())
        }
        _ => Err(component_err(ComponentError::link(format!(
            "import '{name}' kind mismatch for descriptor {desc:?}"
        )))),
    }
}

fn validate_imported_instance<T>(
    engine: &Engine,
    enclosing: &EvalScope<T>,
    outer: &[EvalScope<T>],
    instance_name: &str,
    decls: &[InstanceTypeDecl],
    bag: &NativeComponentInstanceBag<T>,
) -> Result<()> {
    let mut local = EvalScope::<T>::default();
    let mut nested_outer: Vec<&EvalScope<T>> = outer.iter().collect();
    nested_outer.push(enclosing);

    for decl in decls {
        match decl {
            InstanceTypeDecl::CoreType(ct) => local.core_types.push(ct.clone()),
            InstanceTypeDecl::Type(raw) => {
                let dummy =
                    NativeResources::<T>::new(ComponentLimits::default().max_resource_handles);
                let rt = resolve_raw_type(raw, &local, &dummy, None, None)?;
                local.types.push(rt);
            }
            InstanceTypeDecl::Alias(alias) => match alias {
                Alias::Outer {
                    sort: Sort::Type,
                    count,
                    index,
                } => {
                    let target = if *count == 0 {
                        &local
                    } else {
                        let back = *count as usize;
                        if back > nested_outer.len() {
                            return Err(component_err(ComponentError::link(format!(
                                "instance '{instance_name}' outer alias count {count} out of bounds"
                            ))));
                        }
                        nested_outer[nested_outer.len() - back]
                    };
                    let t = target
                        .types
                        .get(*index as usize)
                        .ok_or_else(|| {
                            component_err(ComponentError::link(format!(
                                "instance '{instance_name}' outer alias type {index} out of bounds"
                            )))
                        })?
                        .clone();
                    local.types.push(t);
                }
                Alias::InstanceExport {
                    sort: Sort::Type,
                    instance,
                    name,
                } => {
                    let Some(inst) = local.instances.get(*instance as usize) else {
                        return Err(component_err(ComponentError::link(format!(
                            "instance '{instance_name}' alias instance {instance} out of bounds"
                        ))));
                    };
                    let exp = inst.get_for_sort(Sort::Type, name).ok_or_else(|| {
                        if inst.get(name).is_some() {
                            component_err(ComponentError::link(format!(
                                "instance '{instance_name}' export '{name}' is not a type"
                            )))
                        } else {
                            component_err(ComponentError::link(format!(
                                "instance '{instance_name}' missing aliased type '{name}'"
                            )))
                        }
                    })?;
                    let rt = match exp {
                        NativeComponentExport::ResourceType(id) => ResolvedType::Resource(*id),
                        NativeComponentExport::Type(ct) => component_type_to_resolved(ct)
                            .unwrap_or(ResolvedType::Instance(Vec::new())),
                        _ => {
                            return Err(component_err(ComponentError::link(format!(
                                "instance '{instance_name}' export '{name}' is not a type"
                            ))));
                        }
                    };
                    local.types.push(rt);
                }
                _ => {}
            },
            InstanceTypeDecl::Export { name, desc } => {
                let exp_name = &name.name;
                match desc {
                    ExternDesc::Type(TypeBound::SubResource) => {
                        let exp = bag.get_for_sort(Sort::Type, exp_name).ok_or_else(|| {
                            component_err(ComponentError::link(format!(
                                "imported instance '{instance_name}' missing resource export '{exp_name}'"
                            )))
                        })?;
                        let id = match exp {
                            NativeComponentExport::ResourceType(id)
                            | NativeComponentExport::Type(ComponentType::Resource(id)) => *id,
                            _ => {
                                return Err(component_err(ComponentError::link(format!(
                                    "imported instance '{instance_name}' export '{exp_name}' is not a resource"
                                ))));
                            }
                        };
                        local.types.push(ResolvedType::Resource(id));
                    }
                    ExternDesc::Type(TypeBound::Eq(idx)) => {
                        let expected =
                            local.types.get(*idx as usize).cloned().ok_or_else(|| {
                                component_err(ComponentError::link(format!(
                                    "instance '{instance_name}' type index {idx} out of bounds"
                                )))
                            })?;
                        let actual_exp = bag.get_for_sort(Sort::Type, exp_name).ok_or_else(|| {
                            if bag.get(exp_name).is_some() {
                                component_err(ComponentError::link(format!(
                                    "imported instance '{instance_name}' export '{exp_name}' is not a type"
                                )))
                            } else {
                                component_err(ComponentError::link(format!(
                                    "imported instance '{instance_name}' missing type export '{exp_name}'"
                                )))
                            }
                        })?;
                        let actual = match actual_exp {
                            NativeComponentExport::ResourceType(id) => ResolvedType::Resource(*id),
                            NativeComponentExport::Type(ct) => component_type_to_resolved(ct)
                                .ok_or_else(|| {
                                    component_err(ComponentError::link(format!(
                                        "imported instance '{instance_name}' export '{exp_name}' has unsupported type"
                                    )))
                                })?,
                            _ => {
                                return Err(component_err(ComponentError::link(format!(
                                    "imported instance '{instance_name}' export '{exp_name}' is not a type"
                                ))));
                            }
                        };
                        if !resolved_types_equal(&actual, &expected) {
                            return Err(component_err(ComponentError::link(format!(
                                "imported instance '{instance_name}' type export '{exp_name}' equality mismatch"
                            ))));
                        }
                        local.types.push(actual);
                    }
                    ExternDesc::Func(ft_idx) => {
                        let actual_fn = bag.get_func(exp_name).ok_or_else(|| {
                            component_err(ComponentError::link(format!(
                                "imported instance '{instance_name}' missing function export '{exp_name}'"
                            )))
                        })?;
                        if let Some(ResolvedType::Func(expected_ft, _)) =
                            local.types.get(*ft_idx as usize)
                            && !func_types_compatible(actual_fn.ty(), expected_ft)
                        {
                            return Err(component_err(ComponentError::link(format!(
                                "imported instance '{instance_name}' function '{exp_name}' signature mismatch: host provides {:?}, component expects {:?}",
                                actual_fn.ty(),
                                expected_ft
                            ))));
                        }
                    }
                    ExternDesc::Instance(sub_idx) => {
                        let sub_bag = bag.get_instance(exp_name).ok_or_else(|| {
                            component_err(ComponentError::link(format!(
                                "imported instance '{instance_name}' missing instance export '{exp_name}'"
                            )))
                        })?;
                        if let Some(ResolvedType::Instance(sub_decls)) =
                            local.types.get(*sub_idx as usize).cloned()
                        {
                            let mut sub_outer: Vec<EvalScope<T>> = outer.to_vec();
                            sub_outer.push(enclosing.clone());
                            validate_imported_instance(
                                engine, &local, &sub_outer, exp_name, &sub_decls, sub_bag,
                            )?;
                        }
                        local.instances.push(sub_bag.clone());
                    }
                    ExternDesc::Value(_) => {
                        if bag.get_for_sort(Sort::Value, exp_name).is_none() {
                            return Err(component_err(ComponentError::link(format!(
                                "imported instance '{instance_name}' missing value export '{exp_name}'"
                            ))));
                        }
                    }
                    ExternDesc::Component(_) => {
                        if bag.get_for_sort(Sort::Component, exp_name).is_none() {
                            return Err(component_err(ComponentError::link(format!(
                                "imported instance '{instance_name}' missing component export '{exp_name}'"
                            ))));
                        }
                    }
                    ExternDesc::CoreModule(_) => {
                        let Some(NativeComponentExport::CoreModule(m)) =
                            bag.get_for_sort(Sort::Core(CoreSort::Module), exp_name)
                        else {
                            return Err(component_err(ComponentError::link(format!(
                                "imported instance '{instance_name}' missing core module export '{exp_name}'"
                            ))));
                        };
                        if !Engine::same(engine, m.engine()) {
                            return Err(component_err(ComponentError::link(format!(
                                "imported instance '{instance_name}' core module export '{exp_name}' was compiled with a different Engine than NativeComponentLinker"
                            ))));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn eval_alias<T>(
    engine: &Engine,
    alias: &Alias,
    scope: &mut EvalScope<T>,
    outer: &[EvalScope<T>],
) -> Result<()> {
    match alias {
        Alias::CoreInstanceExport {
            sort,
            instance,
            name,
        } => {
            let bag = scope
                .core_instances
                .get(*instance as usize)
                .ok_or_else(|| {
                    component_err(ComponentError::link(format!(
                        "core instance {instance} out of bounds"
                    )))
                })?;
            let ext = bag.exports.get(name).cloned().ok_or_else(|| {
                component_err(ComponentError::link(format!(
                    "core instance {instance} has no export '{name}'"
                )))
            })?;
            match (sort, ext) {
                (CoreSort::Func, Extern::Func(f)) => scope.core_funcs.push(f),
                (CoreSort::Memory, Extern::Memory(m)) => scope.core_memories.push(m),
                (CoreSort::Table, Extern::Table(t)) => scope.core_tables.push(t),
                (CoreSort::Global, Extern::Global(g)) => scope.core_globals.push(g),
                (_, other) => {
                    return Err(component_err(ComponentError::link(format!(
                        "core instance export '{name}' sort mismatch (expected {sort:?}, got {other:?})"
                    ))));
                }
            }
            Ok(())
        }
        Alias::InstanceExport {
            sort,
            instance,
            name,
        } => {
            let bag = scope.instances.get(*instance as usize).ok_or_else(|| {
                component_err(ComponentError::link(format!(
                    "component instance {instance} out of bounds"
                )))
            })?;
            let exp = match bag.get_for_sort(*sort, name) {
                Some(exp) => exp,
                None => {
                    if bag.get(name).is_some() {
                        return Err(component_err(ComponentError::link(format!(
                            "instance export '{name}' sort mismatch (expected {sort:?})"
                        ))));
                    }
                    return Err(component_err(ComponentError::link(format!(
                        "component instance {instance} has no export '{name}'"
                    ))));
                }
            };
            match (sort, exp) {
                (Sort::Func, NativeComponentExport::Func(f)) => scope.funcs.push(f.clone()),
                (Sort::Instance, NativeComponentExport::Instance(i)) => {
                    scope.instances.push(i.clone());
                }
                (Sort::Value, NativeComponentExport::Value(v)) => scope.values.push(v.clone()),
                (Sort::Type, NativeComponentExport::ResourceType(id)) => {
                    scope.types.push(ResolvedType::Resource(*id));
                }
                (Sort::Type, NativeComponentExport::Type(ct)) => {
                    let rt = component_type_to_resolved(ct)
                        .unwrap_or(ResolvedType::Instance(Vec::new()));
                    scope.types.push(rt);
                }
                (Sort::Component, NativeComponentExport::Component(c)) => {
                    let comp =
                        compile_decoded_tree(engine, DecodedNodeRef::root(Arc::new(c.clone())))?;
                    scope.components.push(comp);
                }
                (Sort::Core(CoreSort::Module), NativeComponentExport::CoreModule(m)) => {
                    scope.core_modules.push(m.clone());
                }
                _ => {
                    return Err(component_err(ComponentError::link(format!(
                        "instance export '{name}' sort mismatch (expected {sort:?})"
                    ))));
                }
            }
            Ok(())
        }
        Alias::Outer { sort, count, index } => {
            let target = if *count == 0 {
                scope as &EvalScope<T>
            } else {
                let back = *count as usize;
                if back > outer.len() {
                    return Err(component_err(ComponentError::link(format!(
                        "outer alias count {count} exceeds enclosing depth {}",
                        outer.len()
                    ))));
                }
                &outer[outer.len() - back]
            };
            let idx = *index as usize;
            match sort {
                Sort::Type => {
                    let t = target
                        .types
                        .get(idx)
                        .ok_or_else(|| {
                            component_err(ComponentError::link(format!(
                                "outer alias type {index} out of bounds"
                            )))
                        })?
                        .clone();
                    scope.types.push(t);
                }
                Sort::Component => {
                    let c = target
                        .components
                        .get(idx)
                        .ok_or_else(|| {
                            component_err(ComponentError::link(format!(
                                "outer alias component {index} out of bounds"
                            )))
                        })?
                        .clone();
                    scope.components.push(c);
                }
                Sort::Core(CoreSort::Module) => {
                    let m = target
                        .core_modules
                        .get(idx)
                        .ok_or_else(|| {
                            component_err(ComponentError::link(format!(
                                "outer alias core module {index} out of bounds"
                            )))
                        })?
                        .clone();
                    scope.core_modules.push(m);
                }
                Sort::Core(CoreSort::Type) => {
                    let ct = target
                        .core_types
                        .get(idx)
                        .ok_or_else(|| {
                            component_err(ComponentError::link(format!(
                                "outer alias core type {index} out of bounds"
                            )))
                        })?
                        .clone();
                    scope.core_types.push(ct);
                }
                _ => {
                    return Err(component_err(ComponentError::link(format!(
                        "unsupported outer alias sort {sort:?}"
                    ))));
                }
            }
            Ok(())
        }
    }
}

fn resolve_valtype_arc<T>(vt: RawValType, scope: &EvalScope<T>) -> Result<Arc<ValType>> {
    match vt {
        RawValType::Primitive(p) => Ok(Arc::new(ValType::from_primitive(p))),
        RawValType::TypeIdx(idx) => match scope.types.get(idx as usize) {
            Some(ResolvedType::Val(v, _)) => Ok(Arc::clone(v)),
            _ => Err(component_err(ComponentError::validation(format!(
                "type index {idx} is not a defined value type"
            )))),
        },
    }
}

fn resolve_valtype<T>(vt: RawValType, scope: &EvalScope<T>) -> Result<ValType> {
    match vt {
        RawValType::Primitive(p) => Ok(ValType::from_primitive(p)),
        RawValType::TypeIdx(idx) => match scope.types.get(idx as usize) {
            Some(ResolvedType::Val(v, _)) => Ok((**v).clone()),
            _ => Err(component_err(ComponentError::validation(format!(
                "type index {idx} is not a defined value type"
            )))),
        },
    }
}

fn resolve_raw_func_type<T>(
    rf: &RawFuncType,
    scope: &EvalScope<T>,
) -> Result<(ComponentFuncType, Option<Arc<ValType>>)> {
    let mut params = Vec::with_capacity(rf.params.len());
    for (name, vt) in &rf.params {
        params.push((name.clone(), resolve_valtype(*vt, scope)?));
    }
    let (result, result_arc) = if let Some(vt) = rf.result {
        let resolved = resolve_valtype_arc(vt, scope)?;
        (Some((*resolved).clone()), Some(resolved))
    } else if rf.named_results.is_empty() {
        (None, None)
    } else if rf.named_results.len() == 1 {
        let resolved = resolve_valtype_arc(rf.named_results[0].1, scope)?;
        (Some((*resolved).clone()), Some(resolved))
    } else {
        let mut fields = Vec::with_capacity(rf.named_results.len());
        for (name, vt) in &rf.named_results {
            fields.push((name.clone(), resolve_valtype(*vt, scope)?));
        }
        let rec = ValType::Record(fields);
        (Some(rec.clone()), Some(Arc::new(rec)))
    };
    Ok((
        ComponentFuncType::new(params, result).with_async(rf.is_async),
        result_arc,
    ))
}

fn resolved_types_equal(actual: &ResolvedType, expected: &ResolvedType) -> bool {
    match (actual, expected) {
        (ResolvedType::Val(a, _), ResolvedType::Val(b, _)) => {
            Arc::ptr_eq(a, b) || val_types_compatible(a, b)
        }
        (ResolvedType::Func(a, _), ResolvedType::Func(b, _)) => {
            Arc::ptr_eq(a, b) || func_types_compatible(a, b)
        }
        (ResolvedType::Resource(a), ResolvedType::Resource(b)) => a == b,
        (ResolvedType::Instance(a), ResolvedType::Instance(b)) => a == b,
        (ResolvedType::Component, ResolvedType::Component) => true,
        _ => false,
    }
}

fn resolve_raw_type<T>(
    raw: &RawComponentType,
    scope: &EvalScope<T>,
    resources: &NativeResources<T>,
    defining_instance_id: Option<u64>,
    store_check: Option<(&Engine, StoreContext<'_, T>)>,
) -> Result<ResolvedType> {
    match raw {
        RawComponentType::Defined(def) => {
            let vt = match def {
                RawDefinedType::Primitive(p) => ValType::from_primitive(*p),
                RawDefinedType::Record(fields) => {
                    let mut out = Vec::with_capacity(fields.len());
                    for (name, fty) in fields {
                        out.push((name.clone(), resolve_valtype(*fty, scope)?));
                    }
                    ValType::Record(out)
                }
                RawDefinedType::Variant(cases) => {
                    let mut out = Vec::with_capacity(cases.len());
                    for c in cases {
                        let ty = match c.ty {
                            Some(t) => Some(resolve_valtype(t, scope)?),
                            None => None,
                        };
                        out.push(VariantCase {
                            name: c.name.clone(),
                            ty,
                        });
                    }
                    ValType::Variant(out)
                }
                RawDefinedType::List(elem) => ValType::list(resolve_valtype(*elem, scope)?),
                RawDefinedType::Tuple(elems) => {
                    let mut out = Vec::with_capacity(elems.len());
                    for e in elems {
                        out.push(resolve_valtype(*e, scope)?);
                    }
                    ValType::Tuple(out)
                }
                RawDefinedType::Flags(labels) => ValType::Flags(labels.clone()),
                RawDefinedType::Enum(cases) => ValType::Enum(cases.clone()),
                RawDefinedType::Option(inner) => ValType::option(resolve_valtype(*inner, scope)?),
                RawDefinedType::Result { ok, err } => {
                    let ok_ty = match ok {
                        Some(t) => Some(resolve_valtype(*t, scope)?),
                        None => None,
                    };
                    let err_ty = match err {
                        Some(t) => Some(resolve_valtype(*t, scope)?),
                        None => None,
                    };
                    ValType::result(ok_ty, err_ty)
                }
                RawDefinedType::Own(idx) => {
                    let res_id = expect_resource_type(scope, *idx)?;
                    ValType::Own(res_id)
                }
                RawDefinedType::Borrow(idx) => {
                    let res_id = expect_resource_type(scope, *idx)?;
                    ValType::Borrow(res_id)
                }
                RawDefinedType::Future(inner) => {
                    let inner_arc = match inner {
                        Some(t) => Some(resolve_valtype_arc(*t, scope)?),
                        None => None,
                    };
                    let outer = ValType::future(inner_arc.as_deref().cloned());
                    return Ok(ResolvedType::Val(Arc::new(outer), inner_arc));
                }
                RawDefinedType::Stream(inner) => {
                    let inner_arc = match inner {
                        Some(t) => Some(resolve_valtype_arc(*t, scope)?),
                        None => None,
                    };
                    let outer = ValType::stream(inner_arc.as_deref().cloned());
                    return Ok(ResolvedType::Val(Arc::new(outer), inner_arc));
                }
                RawDefinedType::ErrorContext => ValType::ErrorContext,
            };
            Ok(ResolvedType::Val(Arc::new(vt), None))
        }
        RawComponentType::Func(rf) => {
            let (ft, res_arc) = resolve_raw_func_type(rf, scope)?;
            Ok(ResolvedType::Func(Arc::new(ft), res_arc))
        }
        RawComponentType::Resource { rep: _, dtor } => {
            let id = fresh_resource_type_id();
            let destructor = match dtor {
                Some(fidx) => {
                    let f = scope
                        .core_funcs
                        .get(*fidx as usize)
                        .copied()
                        .ok_or_else(|| {
                            component_err(ComponentError::validation(format!(
                                "resource destructor func index {fidx} out of bounds"
                            )))
                        })?;
                    if let Some((engine, store_ctx)) = store_check {
                        validate_resource_dtor_func(engine, store_ctx, f)?;
                    }
                    NativeResourceDestructor::Guest(f)
                }
                None => NativeResourceDestructor::None,
            };
            resources.register_type_with_owner(id, None, true, defining_instance_id, destructor)?;
            Ok(ResolvedType::Resource(id))
        }
        RawComponentType::Instance(decls) => Ok(ResolvedType::Instance(decls.clone())),
        RawComponentType::Component(_) => Ok(ResolvedType::Component),
    }
}

fn expect_resource_type<T>(scope: &EvalScope<T>, idx: u32) -> Result<ResourceTypeId> {
    match scope.types.get(idx as usize) {
        Some(ResolvedType::Resource(id)) => Ok(*id),
        _ => Err(component_err(ComponentError::validation(format!(
            "type index {idx} is not a resource type"
        )))),
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_canon<T: 'static>(
    engine: &Engine,
    instance_id: u64,
    async_instance_id: u64,
    may_leave: &Arc<AtomicBool>,
    canon: &CanonFunc,
    scope: &mut EvalScope<T>,
    store: &mut StoreContextMut<'_, T>,
    resources: &NativeResources<T>,
    async_state: &Arc<Mutex<AsyncStateTable>>,
    pending_io: &PendingNativeAsyncIo,
    waitable_wait_lowerer: Option<&WaitableWaitLowerer<T>>,
    cross_lowerer: Option<&CrossComponentLowerer<T>>,
    limits: ComponentLimits,
) -> Result<()> {
    match canon {
        CanonFunc::Lift {
            core_func,
            options,
            func_type,
        } => {
            let validated = validate_canon_options(
                options,
                true,
                scope.core_memories.len(),
                scope.core_funcs.len(),
            )
            .map_err(component_err)?;
            let (ty, result_arc) = match scope.types.get(*func_type as usize) {
                Some(ResolvedType::Func(ft, res_arc)) => {
                    (Arc::clone(ft), res_arc.as_ref().map(Arc::clone))
                }
                _ => {
                    return Err(component_err(ComponentError::validation(format!(
                        "canon lift type {func_type} is not a function type"
                    ))));
                }
            };
            if validated.is_async && !ty.is_async {
                return Err(component_err(ComponentError::validation(
                    "canon lift with `async` option requires an async component function type",
                )));
            }
            let memory = match validated.memory {
                Some(m) => {
                    let mem = scope.core_memories[m as usize];
                    ensure_memory32(&*store, mem)
                        .map_err(|e| component_err(ComponentError::validation(e.to_string())))?;
                    Some(mem)
                }
                None => None,
            };
            let realloc = match validated.realloc {
                Some(f) => {
                    let rf = scope.core_funcs[f as usize];
                    validate_realloc_func(engine, &*store, rf)?;
                    Some(rf)
                }
                None => None,
            };
            let post_return = match validated.post_return {
                Some(f) => {
                    let pr = scope.core_funcs[f as usize];
                    validate_post_return_func(engine, &*store, pr, &ty)?;
                    Some(pr)
                }
                None => None,
            };
            let cf = scope
                .core_funcs
                .get(*core_func as usize)
                .copied()
                .ok_or_else(|| {
                    component_err(ComponentError::validation(format!(
                        "canon lift core func {core_func} out of bounds"
                    )))
                })?;
            let callback = match validated.callback {
                Some(f) => {
                    let cb = scope.core_funcs[f as usize];
                    validate_async_callback_func(engine, &*store, cb)?;
                    Some(cb)
                }
                None => None,
            };
            if validated.is_async {
                validate_async_lifted_core_func(engine, &*store, cf, &ty, callback.is_some())?;
            } else {
                validate_lifted_core_func(engine, &*store, cf, &ty)?;
            }
            let runtime_opts = NativeCanonOptions {
                encoding: validated.encoding,
                memory,
                realloc,
                post_return,
                limits,
                target_instance_id: Some(instance_id),
                resource_owners: Some(Arc::clone(resources.defining_instances())),
                may_leave: Some(Arc::clone(may_leave)),
                async_state: Some(Arc::clone(async_state)),
                async_instance_id,
            };
            let func = NativeComponentFunc::Lifted {
                core_func: cf,
                ty,
                result_arc,
                opts: Box::new(runtime_opts),
                resources: resources.clone(),
                is_async: validated.is_async,
                callback,
                async_state: Arc::clone(async_state),
                pending_io: pending_io.clone(),
            };
            scope.funcs.push(func);
        }
        CanonFunc::Lower { func, options } => {
            let validated = validate_canon_options(
                options,
                false,
                scope.core_memories.len(),
                scope.core_funcs.len(),
            )
            .map_err(component_err)?;
            let target = scope
                .funcs
                .get(*func as usize)
                .ok_or_else(|| {
                    component_err(ComponentError::validation(format!(
                        "canon lower func {func} out of bounds"
                    )))
                })?
                .clone();
            if validated.is_async && !target.ty().is_async {
                return Err(component_err(ComponentError::validation(
                    "canon lower with `async` option requires an async component function type",
                )));
            }
            let memory = match validated.memory {
                Some(m) => {
                    let mem = scope.core_memories[m as usize];
                    ensure_memory32(&*store, mem)
                        .map_err(|e| component_err(ComponentError::validation(e.to_string())))?;
                    Some(mem)
                }
                None => None,
            };
            let realloc = match validated.realloc {
                Some(f) => {
                    let rf = scope.core_funcs[f as usize];
                    validate_realloc_func(engine, &*store, rf)?;
                    Some(rf)
                }
                None => None,
            };
            let runtime_opts = NativeCanonOptions {
                encoding: validated.encoding,
                memory,
                realloc,
                post_return: None,
                limits,
                target_instance_id: Some(instance_id),
                resource_owners: Some(Arc::clone(resources.defining_instances())),
                may_leave: Some(Arc::clone(may_leave)),
                async_state: Some(Arc::clone(async_state)),
                async_instance_id,
            };

            if validated.is_async {
                if let NativeComponentFunc::Host(ref hf) = target
                    && let Some(ref cm_async_lower) = hf.cm_async_lower
                {
                    let core_fn = cm_async_lower(
                        engine,
                        store,
                        hf.ty.clone(),
                        runtime_opts,
                        resources.clone(),
                    )?;
                    scope.core_funcs.push(core_fn);
                    return Ok(());
                }
                let func_ty = target.ty().clone();
                if matches!(target, NativeComponentFunc::Lifted { .. })
                    && let Some(cl) = cross_lowerer
                {
                    let core_fn = cl.lower_func(
                        engine,
                        store,
                        target,
                        func_ty,
                        runtime_opts,
                        resources,
                        true,
                    )?;
                    scope.core_funcs.push(core_fn);
                    return Ok(());
                }
                let core_fn =
                    eval_async_lower(engine, store, target, func_ty, runtime_opts, resources)?;
                scope.core_funcs.push(core_fn);
                return Ok(());
            }

            // Fast path 1: Async host function registered via `func_async` -> lower directly
            // through `wtime_aot_host::Linker::func_wrap_async` so guest fibers can suspend.
            if let NativeComponentFunc::Host(ref hf) = target
                && let Some(ref async_lower) = hf.async_lower
            {
                let core_fn = async_lower(
                    engine,
                    store,
                    hf.ty.clone(),
                    runtime_opts,
                    resources.clone(),
                )?;
                scope.core_funcs.push(core_fn);
                return Ok(());
            }

            // Fast path 1b: Synchronous host function -> reuse cached `lower_core_sig` and shared
            // `Arc<NativeHostFunc<T>>` with zero `ComponentFuncType` cloning.
            if let NativeComponentFunc::Host(hf) = target {
                let core_sig = core_func_type_to_aot(engine, &hf.lower_core_sig)?;
                let res_handle = resources.clone();
                let core_fn = Func::try_new(
                    &mut *store,
                    core_sig,
                    move |mut caller, core_args, core_results| {
                        ensure_may_leave(runtime_opts.may_leave.as_ref())?;
                        let mut borrow_guard = ActiveCallScope::new(Arc::clone(res_handle.table()));
                        let (lifted_args, retptr, lift_transfers) = lift_lowered_args_journaled(
                            &caller,
                            &hf.ty,
                            &runtime_opts,
                            res_handle.table(),
                            borrow_guard.scope_mut(),
                            core_args,
                        )?;
                        let result = {
                            let mut ctx = NativeHostCallContext::new(
                                caller.as_context_mut(),
                                res_handle.table(),
                            );
                            (hf.callback)(&mut ctx, &lifted_args)
                        };
                        let result = match result {
                            Ok(val) => val,
                            Err(err) => {
                                borrow_guard.release();
                                let _ = lift_transfers;
                                return Err(err);
                            }
                        };
                        borrow_guard.release();
                        let lowered = lower_lowered_result_with_native_resources(
                            &mut caller,
                            &hf.ty,
                            &runtime_opts,
                            &res_handle,
                            retptr,
                            result,
                        )?;
                        if lowered.len() != core_results.len() {
                            return Err(component_err(ComponentError::canon(format!(
                                "canon lower result count mismatch: expected {}, got {}",
                                core_results.len(),
                                lowered.len()
                            ))));
                        }
                        core_results.copy_from_slice(&lowered);
                        Ok(())
                    },
                )?;
                scope.core_funcs.push(core_fn);
                return Ok(());
            }

            let func_ty = target.ty().clone();

            // Fast path 2: Zero-allocation core-to-core flat scalar adapter for composed components
            // where component A's `canon lower` calls component B's `canon lift` and all
            // params/results are flat scalar primitives with no `post-return`.
            //
            // Always interposes a tiny stack-only boundary trampoline so:
            // - Component A's `may_leave` flag is checked on every call (blocking calls from
            //   `cabi_realloc` / `post-return`).
            // - Any uncaught core WebAssembly exception escaping component B is converted into a
            //   non-catchable component trap rather than propagating into component A's `try_table`.
            if let NativeComponentFunc::Lifted {
                core_func: callee_core,
                opts: ref callee_opts,
                is_async: false,
                ..
            } = target
                && callee_opts.post_return.is_none()
            {
                match classify_flat_scalar_bypass(&func_ty) {
                    FlatScalarBypass::DirectIdentical => {
                        let core_sig =
                            core_func_type_to_aot(engine, &core_func_type_for_lower(&func_ty))?;
                        let may_leave_flag = Arc::clone(may_leave);
                        let core_fn = if let Some(cl) = cross_lowerer {
                            cl.lower_direct_scalar(
                                engine,
                                store,
                                core_sig,
                                callee_core,
                                may_leave_flag,
                            )?
                        } else {
                            Func::try_new(
                                &mut *store,
                                core_sig,
                                move |mut caller, core_args, core_results| {
                                    ensure_may_leave(Some(&may_leave_flag))?;
                                    callee_core
                                        .call(&mut caller, core_args, core_results)
                                        .map_err(trap_uncaught_wasm_exception)
                                },
                            )?
                        };
                        scope.core_funcs.push(core_fn);
                        return Ok(());
                    }
                    FlatScalarBypass::UnboxedNormalized if cross_lowerer.is_none() => {
                        // Sub-word / `bool` / float primitives: lightweight stack-only unboxed
                        // scalar trampoline (zero `Vec<ComponentVal>` allocation).
                        let core_sig =
                            core_func_type_to_aot(engine, &core_func_type_for_lower(&func_ty))?;
                        let param_kinds: Vec<ScalarNormKind> = func_ty
                            .params
                            .iter()
                            .map(|(_, vt)| scalar_norm_kind(vt))
                            .collect();
                        let result_kind = func_ty.result.as_ref().map(scalar_norm_kind);
                        let may_leave_flag = Arc::clone(may_leave);
                        let core_fn = Func::try_new(
                            &mut *store,
                            core_sig,
                            move |mut caller, core_args, core_results| {
                                ensure_may_leave(Some(&may_leave_flag))?;
                                let n = param_kinds.len();
                                let mut buf = [Val::I32(0); MAX_FLAT_PARAMS];
                                for i in 0..n {
                                    buf[i] = normalize_scalar_val(param_kinds[i], core_args[i])?;
                                }
                                callee_core
                                    .call(&mut caller, &buf[..n], core_results)
                                    .map_err(trap_uncaught_wasm_exception)?;
                                if let Some(rk) = result_kind
                                    && let Some(slot) = core_results.first_mut()
                                {
                                    *slot = normalize_scalar_val(rk, *slot)?;
                                }
                                Ok(())
                            },
                        )?;
                        scope.core_funcs.push(core_fn);
                        return Ok(());
                    }
                    FlatScalarBypass::UnboxedNormalized | FlatScalarBypass::None => {}
                }
            }

            if let Some(cl) = cross_lowerer {
                let core_fn = cl.lower_func(
                    engine,
                    store,
                    target,
                    func_ty,
                    runtime_opts,
                    resources,
                    false,
                )?;
                scope.core_funcs.push(core_fn);
                return Ok(());
            }

            let core_sig = core_func_type_to_aot(engine, &core_func_type_for_lower(&func_ty))?;
            let res_handle = resources.clone();
            let core_fn = Func::try_new(
                &mut *store,
                core_sig,
                move |mut caller, core_args, core_results| {
                    ensure_may_leave(runtime_opts.may_leave.as_ref())?;
                    let mut borrow_guard = ActiveCallScope::new(Arc::clone(res_handle.table()));
                    let (lifted_args, retptr, mut lift_transfers) = lift_lowered_args_journaled(
                        &caller,
                        &func_ty,
                        &runtime_opts,
                        res_handle.table(),
                        borrow_guard.scope_mut(),
                        core_args,
                    )?;
                    let result = match target.call_checked(&mut caller, &res_handle, &lifted_args) {
                        Ok(val) => val,
                        Err((err, pre_call_failed)) => {
                            borrow_guard.release();
                            if pre_call_failed {
                                lift_transfers.rollback(res_handle.table());
                            }
                            return Err(err);
                        }
                    };
                    borrow_guard.release();
                    let lowered = lower_lowered_result_with_native_resources(
                        &mut caller,
                        &func_ty,
                        &runtime_opts,
                        &res_handle,
                        retptr,
                        result,
                    )?;
                    if lowered.len() != core_results.len() {
                        return Err(component_err(ComponentError::canon(format!(
                            "canon lower result count mismatch: expected {}, got {}",
                            core_results.len(),
                            lowered.len()
                        ))));
                    }
                    core_results.copy_from_slice(&lowered);
                    Ok(())
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::ResourceNew { resource_type } => {
            let res_id = expect_resource_type(scope, *resource_type)?;
            let table = Arc::clone(resources.table());
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(vec![CoreValType::I32], vec![CoreValType::I32]),
            )?;
            let core_fn = Func::try_new(&mut *store, sig, move |_caller, args, results| {
                let Some(Val::I32(rep)) = args.first() else {
                    return Err(component_err(ComponentError::resource(
                        "canon resource.new expected i32 rep",
                    )));
                };
                let handle = table
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("resource table lock poisoned"))
                    })?
                    .new_own(res_id, *rep as u32)
                    .map_err(component_err)?;
                results[0] = Val::I32(handle as i32);
                Ok(())
            })?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::ResourceRep { resource_type } => {
            let res_id = expect_resource_type(scope, *resource_type)?;
            let table = Arc::clone(resources.table());
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(vec![CoreValType::I32], vec![CoreValType::I32]),
            )?;
            let core_fn = Func::try_new(&mut *store, sig, move |_caller, args, results| {
                let Some(Val::I32(handle)) = args.first() else {
                    return Err(component_err(ComponentError::resource(
                        "canon resource.rep expected i32 handle",
                    )));
                };
                let rep = table
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("resource table lock poisoned"))
                    })?
                    .rep(res_id, *handle as u32)
                    .map_err(component_err)?;
                results[0] = Val::I32(rep as i32);
                Ok(())
            })?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::ResourceDrop { resource_type } => {
            let res_id = expect_resource_type(scope, *resource_type)?;
            let res_handle = resources.clone();
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![CoreValType::I32], vec![]))?;
            let core_fn = Func::try_new(&mut *store, sig, move |mut caller, args, _results| {
                let Some(Val::I32(handle)) = args.first() else {
                    return Err(component_err(ComponentError::resource(
                        "canon resource.drop expected i32 handle",
                    )));
                };
                res_handle.drop_handle(&mut caller, res_id, *handle as u32)
            })?;
            scope.core_funcs.push(core_fn);
        }
        other => {
            let resolve_vt = |vt: RawValType| resolve_valtype_arc(vt, scope);
            let expect_stream = |ty_idx: u32| match scope.types.get(ty_idx as usize) {
                Some(ResolvedType::Val(v, elem)) => match v.as_ref() {
                    ValType::Stream(_) => Ok(elem.as_ref().map(Arc::clone)),
                    _ => Err(component_err(ComponentError::validation(format!(
                        "type index {ty_idx} is not a stream type"
                    )))),
                },
                _ => Err(component_err(ComponentError::validation(format!(
                    "type index {ty_idx} is not a stream type"
                )))),
            };
            let expect_future = |ty_idx: u32| match scope.types.get(ty_idx as usize) {
                Some(ResolvedType::Val(v, elem)) => match v.as_ref() {
                    ValType::Future(_) => Ok(elem.as_ref().map(Arc::clone)),
                    _ => Err(component_err(ComponentError::validation(format!(
                        "type index {ty_idx} is not a future type"
                    )))),
                },
                _ => Err(component_err(ComponentError::validation(format!(
                    "type index {ty_idx} is not a future type"
                )))),
            };
            let core_fn = eval_async_builtin(
                engine,
                instance_id,
                async_instance_id,
                may_leave,
                other,
                &scope.core_memories,
                &scope.core_funcs,
                &resolve_vt,
                &expect_stream,
                &expect_future,
                store,
                resources,
                async_state,
                pending_io,
                waitable_wait_lowerer,
                limits,
            )?;
            scope.core_funcs.push(core_fn);
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlatScalarBypass {
    None,
    DirectIdentical,
    UnboxedNormalized,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScalarNormKind {
    Identity,
    Bool,
    S8,
    U8,
    S16,
    U16,
    F32,
    F64,
}

fn scalar_norm_kind(ty: &ValType) -> ScalarNormKind {
    match ty {
        ValType::Bool => ScalarNormKind::Bool,
        ValType::S8 => ScalarNormKind::S8,
        ValType::U8 => ScalarNormKind::U8,
        ValType::S16 => ScalarNormKind::S16,
        ValType::U16 => ScalarNormKind::U16,
        ValType::F32 => ScalarNormKind::F32,
        ValType::F64 => ScalarNormKind::F64,
        _ => ScalarNormKind::Identity,
    }
}

fn classify_flat_scalar_val(ty: &ValType) -> FlatScalarBypass {
    match ty {
        ValType::S32 | ValType::U32 | ValType::S64 | ValType::U64 => {
            FlatScalarBypass::DirectIdentical
        }
        ValType::Bool
        | ValType::S8
        | ValType::U8
        | ValType::S16
        | ValType::U16
        | ValType::F32
        | ValType::F64 => FlatScalarBypass::UnboxedNormalized,
        _ => FlatScalarBypass::None,
    }
}

fn classify_flat_scalar_bypass(func_ty: &ComponentFuncType) -> FlatScalarBypass {
    if func_ty.params.len() > MAX_FLAT_PARAMS {
        return FlatScalarBypass::None;
    }
    let mut mode = FlatScalarBypass::DirectIdentical;
    for (_, vt) in &func_ty.params {
        match classify_flat_scalar_val(vt) {
            FlatScalarBypass::None => return FlatScalarBypass::None,
            FlatScalarBypass::UnboxedNormalized => mode = FlatScalarBypass::UnboxedNormalized,
            FlatScalarBypass::DirectIdentical => {}
        }
    }
    if let Some(ref res_ty) = func_ty.result {
        match classify_flat_scalar_val(res_ty) {
            FlatScalarBypass::None => return FlatScalarBypass::None,
            FlatScalarBypass::UnboxedNormalized => mode = FlatScalarBypass::UnboxedNormalized,
            FlatScalarBypass::DirectIdentical => {}
        }
    }
    mode
}

#[inline]
fn normalize_scalar_val(kind: ScalarNormKind, val: Val) -> Result<Val> {
    match kind {
        ScalarNormKind::Identity => Ok(val),
        ScalarNormKind::Bool => Ok(Val::I32(i32::from(expect_i32(val)? != 0))),
        ScalarNormKind::S8 => Ok(Val::I32(i32::from(expect_i32(val)? as i8))),
        ScalarNormKind::U8 => Ok(Val::I32(i32::from(expect_i32(val)? as u8))),
        ScalarNormKind::S16 => Ok(Val::I32(i32::from(expect_i32(val)? as i16))),
        ScalarNormKind::U16 => Ok(Val::I32(i32::from(expect_i32(val)? as u16))),
        ScalarNormKind::F32 => Ok(Val::F32(canonicalize_f32(expect_f32(val)?).to_bits())),
        ScalarNormKind::F64 => Ok(Val::F64(canonicalize_f64(expect_f64(val)?).to_bits())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wtime_component::COMPONENT_HEADER;

    fn push_leb_u32(out: &mut Vec<u8>, mut v: u32) {
        loop {
            let byte = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
    }

    fn wrap_nested_component(inner: &[u8]) -> Vec<u8> {
        let mut out = COMPONENT_HEADER.to_vec();
        out.push(4); // section 4: nested component
        push_leb_u32(&mut out, inner.len() as u32);
        out.extend_from_slice(inner);
        out
    }

    #[test]
    fn deeply_nested_component_shares_single_decoded_ast_without_cloning() {
        // Build a 16-level nested component with a 256 KiB custom payload at the deepest leaf.
        let mut bytes = COMPONENT_HEADER.to_vec();
        let mut custom = Vec::with_capacity(2 + 256 * 1024);
        custom.push(1);
        custom.push(b'p');
        custom.resize(2 + 256 * 1024, 0xAB);
        bytes.push(0); // custom section
        push_leb_u32(&mut bytes, custom.len() as u32);
        bytes.extend_from_slice(&custom);

        const DEPTH: usize = 16;
        for _ in 0..DEPTH {
            bytes = wrap_nested_component(&bytes);
        }

        let engine = Engine::default();
        let native = NativeComponent::from_binary(&engine, &bytes).unwrap();
        let expected_root_arc = native.component().decoded_arc();

        // Walk both the single shared `DecodedComponent` tree and `CompiledComponent` tree in
        // lockstep and prove every single level points to the exact same heap node (zero clones).
        let mut cur_decoded = native.decoded();
        let mut cur_compiled = native.compiled();
        assert!(Arc::ptr_eq(&cur_compiled.decoded.root, &expected_root_arc));
        assert!(std::ptr::eq(cur_compiled.decoded.get(), cur_decoded));

        for _ in 0..DEPTH {
            let DecodedSection::Component(next_decoded) = &cur_decoded.sections[0] else {
                panic!("expected nested component section");
            };
            let next_compiled = &cur_compiled.nested_components[0];
            assert!(Arc::ptr_eq(&next_compiled.decoded.root, &expected_root_arc));
            assert!(
                std::ptr::eq(next_compiled.decoded.get(), next_decoded.as_ref()),
                "nested CompiledComponent node must share the exact DecodedComponent allocation"
            );
            cur_decoded = next_decoded;
            cur_compiled = next_compiled;
        }

        // Also verify `reconstruct_compiled_tree_dfs` shares the exact same AST with zero clones.
        let mut empty_mods = Vec::new().into_iter();
        let reconstructed = reconstruct_compiled_tree_dfs(
            DecodedNodeRef::root(Arc::clone(&expected_root_arc)),
            &mut empty_mods,
        )
        .unwrap();
        let mut cur_decoded = native.decoded();
        let mut cur_recon = &reconstructed;
        for _ in 0..DEPTH {
            let DecodedSection::Component(next_decoded) = &cur_decoded.sections[0] else {
                panic!("expected nested component section");
            };
            cur_recon = &cur_recon.nested_components[0];
            assert!(Arc::ptr_eq(&cur_recon.decoded.root, &expected_root_arc));
            assert!(std::ptr::eq(cur_recon.decoded.get(), next_decoded.as_ref()));
            cur_decoded = next_decoded;
        }
    }
}
