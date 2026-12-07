//! Native AOT Component Model host linker ([`NativeComponentLinker`], [`NativeHostInstance`],
//! [`NativeHostCallContext`]).

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use wtime_aot_host::{
    AsContext, AsContextMut, Engine, Module, Result, StoreContext, StoreContextMut,
};
pub use wtime_component::linker::{
    SemVer, lookup_semver_compatible, lookup_semver_compatible_by, semver_interfaces_compatible,
    split_versioned_interface,
};
use wtime_component::{
    ComponentError, ComponentFuncType, ComponentLimits, ComponentResult, ComponentType,
    ComponentVal, ResourceTable, ResourceTypeId, ValType, fresh_resource_type_id,
};
use wtime_types::FuncType as CoreFuncType;

use crate::async_canon::{
    CrossComponentLowerer, WaitableWaitLowerer, make_cm_async_core_lowerer,
    make_cross_component_lowerer, make_waitable_wait_lowerer,
};
use crate::async_rt::{
    AsyncCoreLowerer, NativeAsyncHostCallContext, NativeAsyncHostCallback, make_async_core_lowerer,
};
use crate::canon::core_func_type_for_lower;
use crate::instance::{
    NativeComponent, NativeComponentContext, NativeComponentExport, NativeComponentInstance,
    NativeComponentInstanceBag, NativeComponentInstancePre, instantiate_pre_with_linker,
    instantiate_with_linker, instantiate_with_linker_and_context,
};
use crate::resource::{NativeResourceDestructor, component_err};

/// Context passed to every host component function registered on a [`NativeComponentLinker`].
pub struct NativeHostCallContext<'a, T> {
    store: StoreContextMut<'a, T>,
    resources: &'a Arc<Mutex<ResourceTable>>,
}

impl<'a, T> NativeHostCallContext<'a, T> {
    /// Creates a new [`NativeHostCallContext`] from an active [`StoreContextMut`] and shared
    /// [`ResourceTable`].
    pub fn new(store: StoreContextMut<'a, T>, resources: &'a Arc<Mutex<ResourceTable>>) -> Self {
        Self { store, resources }
    }

    /// Returns shared access to the store's user data `T`.
    pub fn data(&self) -> &T {
        self.store.data()
    }

    /// Returns mutable access to the store's user data `T`.
    pub fn data_mut(&mut self) -> &mut T {
        self.store.data_mut()
    }

    /// Returns shared access to the active [`wtime_aot_host::Store`].
    pub fn store(&self) -> StoreContext<'_, T> {
        self.store.as_context()
    }

    /// Returns mutable access to the active [`wtime_aot_host::Store`].
    pub fn store_mut(&mut self) -> StoreContextMut<'_, T> {
        self.store.as_context_mut()
    }

    /// Returns the shared handle to the component's [`ResourceTable`].
    pub fn resources(&self) -> &Arc<Mutex<ResourceTable>> {
        self.resources
    }

    /// Splits this context into disjoint mutable store access and shared [`ResourceTable`] access.
    pub fn split(&mut self) -> (StoreContextMut<'_, T>, &Arc<Mutex<ResourceTable>>) {
        (self.store.as_context_mut(), self.resources)
    }

    /// Runs `f` with an exclusive lock on the component's [`ResourceTable`].
    pub fn with_resources<R>(
        &self,
        f: impl FnOnce(&mut ResourceTable) -> ComponentResult<R>,
    ) -> Result<R> {
        let mut guard = self
            .resources
            .lock()
            .map_err(|_| component_err(ComponentError::resource("resource table lock poisoned")))?;
        f(&mut guard).map_err(component_err)
    }
}

/// Type-erased host callback for a native Component Model function.
pub type NativeHostCallback<T> = Arc<
    dyn Fn(&mut NativeHostCallContext<'_, T>, &[ComponentVal]) -> Result<Option<ComponentVal>>
        + Send
        + Sync,
>;

/// A host-implemented Component Model function with its resolved [`ComponentFuncType`].
pub struct NativeHostFunc<T> {
    /// Component function signature.
    pub ty: ComponentFuncType,
    /// Precomputed core WebAssembly signature for synchronous `canon lower`.
    pub(crate) lower_core_sig: Arc<CoreFuncType>,
    /// Host callback invoked with lifted [`ComponentVal`] arguments.
    pub callback: NativeHostCallback<T>,
    /// Optional async host callback used when this host function is invoked directly via
    /// `call_async` (for example, when re-exported by a component).
    pub(crate) async_callback: Option<NativeAsyncHostCallback<T>>,
    /// Optional async core lowerer used when this host function is registered via `func_async`.
    pub(crate) async_lower: Option<AsyncCoreLowerer<T>>,
    /// Optional Component Model Async `canon lower (async)` core lowerer used when this async
    /// host function is lowered with `CanonOpt::Async` (`(params..., retptr?) -> i32`).
    pub(crate) cm_async_lower: Option<AsyncCoreLowerer<T>>,
}

impl<T> Clone for NativeHostFunc<T> {
    fn clone(&self) -> Self {
        Self {
            ty: self.ty.clone(),
            lower_core_sig: Arc::clone(&self.lower_core_sig),
            callback: Arc::clone(&self.callback),
            async_callback: self.async_callback.as_ref().map(Arc::clone),
            async_lower: self.async_lower.as_ref().map(Arc::clone),
            cm_async_lower: self.cm_async_lower.as_ref().map(Arc::clone),
        }
    }
}

impl<T> NativeHostFunc<T> {
    /// Creates a new [`NativeHostFunc`] from a signature and closure.
    pub fn new<F>(ty: ComponentFuncType, callback: F) -> Self
    where
        F: Fn(&mut NativeHostCallContext<'_, T>, &[ComponentVal]) -> Result<Option<ComponentVal>>
            + Send
            + Sync
            + 'static,
    {
        let lower_core_sig = Arc::new(core_func_type_for_lower(&ty));
        Self {
            ty,
            lower_core_sig,
            callback: Arc::new(callback),
            async_callback: None,
            async_lower: None,
            cm_async_lower: None,
        }
    }

    /// Creates an asynchronous [`NativeHostFunc`] backed by [`wtime_aot_host::Linker::func_wrap_async`]
    /// so calls from guest components running under `call_async` can cooperatively suspend their
    /// guest fiber.
    pub fn new_async<F>(ty: ComponentFuncType, callback: F) -> Self
    where
        T: Send + 'static,
        F: for<'a> Fn(
                NativeAsyncHostCallContext<'a, T>,
                Vec<ComponentVal>,
            ) -> Pin<
                Box<
                    dyn Future<
                            Output = Result<(
                                NativeAsyncHostCallContext<'a, T>,
                                Option<ComponentVal>,
                            )>,
                        > + Send
                        + 'a,
                >,
            > + Send
            + Sync
            + 'static,
    {
        let lower_core_sig = Arc::new(core_func_type_for_lower(&ty));
        let async_cb: NativeAsyncHostCallback<T> = Arc::new(callback);
        let async_lower = make_async_core_lowerer(Arc::clone(&async_cb));
        let cm_async_lower = make_cm_async_core_lowerer(Arc::clone(&async_cb));
        let sync_stub: NativeHostCallback<T> = Arc::new(|_ctx, _args| {
            Err(component_err(ComponentError::canon(
                "async host component function cannot be invoked synchronously; use call_async",
            )))
        });
        Self {
            ty,
            lower_core_sig,
            callback: sync_stub,
            async_callback: Some(async_cb),
            async_lower: Some(async_lower),
            cm_async_lower: Some(cm_async_lower),
        }
    }
}

/// Host-provided resource type registration (nominal ID + native destructor).
pub struct NativeHostResource<T> {
    /// Nominal resource type ID.
    pub type_id: ResourceTypeId,
    /// Debug / export name.
    pub name: String,
    /// Destructor invoked outside the [`ResourceTable`] lock when owned handles are dropped.
    pub dtor: NativeResourceDestructor<T>,
}

impl<T> Clone for NativeHostResource<T> {
    fn clone(&self) -> Self {
        Self {
            type_id: self.type_id,
            name: self.name.clone(),
            dtor: self.dtor.clone(),
        }
    }
}

/// Host-provided component instance (typically a WIT interface such as `wasi:io/streams@0.2.0`).
pub struct NativeHostInstance<T> {
    pub(crate) funcs: BTreeMap<String, NativeHostFunc<T>>,
    pub(crate) resources: BTreeMap<String, NativeHostResource<T>>,
    pub(crate) types: BTreeMap<String, ComponentType>,
    pub(crate) instances: BTreeMap<String, NativeHostInstance<T>>,
}

impl<T> Default for NativeHostInstance<T> {
    fn default() -> Self {
        Self {
            funcs: BTreeMap::new(),
            resources: BTreeMap::new(),
            types: BTreeMap::new(),
            instances: BTreeMap::new(),
        }
    }
}

impl<T> Clone for NativeHostInstance<T> {
    fn clone(&self) -> Self {
        Self {
            funcs: self.funcs.clone(),
            resources: self.resources.clone(),
            types: self.types.clone(),
            instances: self.instances.clone(),
        }
    }
}

impl<T> NativeHostInstance<T> {
    /// Creates an empty [`NativeHostInstance`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a host function export on this instance.
    pub fn func<F>(
        &mut self,
        name: impl Into<String>,
        ty: ComponentFuncType,
        callback: F,
    ) -> Result<&mut Self>
    where
        F: Fn(&mut NativeHostCallContext<'_, T>, &[ComponentVal]) -> Result<Option<ComponentVal>>
            + Send
            + Sync
            + 'static,
    {
        let name = name.into();
        if self.funcs.contains_key(&name) {
            return Err(component_err(ComponentError::link(format!(
                "duplicate host instance function '{name}'"
            ))));
        }
        self.funcs.insert(name, NativeHostFunc::new(ty, callback));
        Ok(self)
    }

    /// Registers an asynchronous host function export on this instance that yields cooperatively
    /// when invoked on a managed guest fiber via `call_async`.
    pub fn func_async<F>(
        &mut self,
        name: impl Into<String>,
        ty: ComponentFuncType,
        callback: F,
    ) -> Result<&mut Self>
    where
        T: Send + 'static,
        F: for<'a> Fn(
                NativeAsyncHostCallContext<'a, T>,
                Vec<ComponentVal>,
            ) -> Pin<
                Box<
                    dyn Future<
                            Output = Result<(
                                NativeAsyncHostCallContext<'a, T>,
                                Option<ComponentVal>,
                            )>,
                        > + Send
                        + 'a,
                >,
            > + Send
            + Sync
            + 'static,
    {
        let name = name.into();
        if self.funcs.contains_key(&name) {
            return Err(component_err(ComponentError::link(format!(
                "duplicate host instance function '{name}'"
            ))));
        }
        self.funcs
            .insert(name, NativeHostFunc::new_async(ty, callback));
        Ok(self)
    }

    /// Registers a host resource export using an explicit [`ResourceTypeId`].
    pub fn resource(
        &mut self,
        name: impl Into<String>,
        type_id: ResourceTypeId,
        dtor: NativeResourceDestructor<T>,
    ) -> Result<&mut Self> {
        let name = name.into();
        if self.resources.contains_key(&name) {
            return Err(component_err(ComponentError::link(format!(
                "duplicate host instance resource '{name}'"
            ))));
        }
        self.resources.insert(
            name.clone(),
            NativeHostResource {
                type_id,
                name,
                dtor,
            },
        );
        Ok(self)
    }

    /// Allocates a fresh [`ResourceTypeId`], registers it on this instance, and returns the ID.
    pub fn define_resource(
        &mut self,
        name: impl Into<String>,
        dtor: NativeResourceDestructor<T>,
    ) -> Result<ResourceTypeId> {
        let id = fresh_resource_type_id();
        self.resource(name, id, dtor)?;
        Ok(id)
    }

    /// Registers a named component type export on this instance.
    pub fn ty(&mut self, name: impl Into<String>, ty: ComponentType) -> &mut Self {
        self.types.insert(name.into(), ty);
        self
    }

    /// Returns a mutable reference to a nested host instance, creating it if absent.
    pub fn instance(&mut self, name: impl Into<String>) -> &mut NativeHostInstance<T> {
        self.instances.entry(name.into()).or_default()
    }

    pub(crate) fn collect_resources(&self, out: &mut Vec<NativeHostResource<T>>) {
        for r in self.resources.values() {
            out.push(r.clone());
        }
        for sub in self.instances.values() {
            sub.collect_resources(out);
        }
    }
}

/// Registry of host functions, interfaces, resources, and core modules used to instantiate
/// [`NativeComponent`]s on a [`wtime_aot_host::Store`].
pub struct NativeComponentLinker<T> {
    pub(crate) engine: Engine,
    pub(crate) limits: ComponentLimits,
    pub(crate) funcs: BTreeMap<String, NativeHostFunc<T>>,
    pub(crate) instances: BTreeMap<String, NativeHostInstance<T>>,
    pub(crate) resources: BTreeMap<String, NativeHostResource<T>>,
    pub(crate) types: BTreeMap<String, ComponentType>,
    pub(crate) core_modules: BTreeMap<String, Module>,
    pub(crate) component_exports: BTreeMap<String, NativeComponentExport<T>>,
    pub(crate) waitable_wait_lowerer: Option<WaitableWaitLowerer<T>>,
    pub(crate) cross_lowerer: Option<CrossComponentLowerer<T>>,
}

impl<T> Clone for NativeComponentLinker<T> {
    fn clone(&self) -> Self {
        Self {
            engine: self.engine.clone(),
            limits: self.limits,
            funcs: self.funcs.clone(),
            instances: self.instances.clone(),
            resources: self.resources.clone(),
            types: self.types.clone(),
            core_modules: self.core_modules.clone(),
            component_exports: self.component_exports.clone(),
            waitable_wait_lowerer: self.waitable_wait_lowerer.as_ref().map(Arc::clone),
            cross_lowerer: self.cross_lowerer.clone(),
        }
    }
}

impl<T: Send + 'static> NativeComponentLinker<T> {
    /// Creates an empty [`NativeComponentLinker`] bound to `engine`.
    pub fn new(engine: &Engine) -> Self {
        Self {
            engine: engine.clone(),
            limits: ComponentLimits::default(),
            funcs: BTreeMap::new(),
            instances: BTreeMap::new(),
            resources: BTreeMap::new(),
            types: BTreeMap::new(),
            core_modules: BTreeMap::new(),
            component_exports: BTreeMap::new(),
            waitable_wait_lowerer: Some(make_waitable_wait_lowerer()),
            cross_lowerer: Some(make_cross_component_lowerer()),
        }
    }
}

impl<T: 'static> NativeComponentLinker<T> {
    /// Returns the underlying [`Engine`] bound to this linker.
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// Overrides the [`ComponentLimits`] enforced during instantiation and Canonical ABI execution.
    pub fn with_limits(mut self, limits: ComponentLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Registers a top-level host component function import.
    pub fn func<F>(
        &mut self,
        name: impl Into<String>,
        ty: ComponentFuncType,
        callback: F,
    ) -> Result<&mut Self>
    where
        F: Fn(&mut NativeHostCallContext<'_, T>, &[ComponentVal]) -> Result<Option<ComponentVal>>
            + Send
            + Sync
            + 'static,
    {
        let name = name.into();
        if self.funcs.contains_key(&name) {
            return Err(component_err(ComponentError::link(format!(
                "duplicate linker function '{name}'"
            ))));
        }
        self.funcs.insert(name, NativeHostFunc::new(ty, callback));
        Ok(self)
    }

    /// Registers a top-level asynchronous host component function import that yields cooperatively
    /// when invoked on a managed guest fiber via `call_async`.
    pub fn func_async<F>(
        &mut self,
        name: impl Into<String>,
        ty: ComponentFuncType,
        callback: F,
    ) -> Result<&mut Self>
    where
        T: Send + 'static,
        F: for<'a> Fn(
                NativeAsyncHostCallContext<'a, T>,
                Vec<ComponentVal>,
            ) -> Pin<
                Box<
                    dyn Future<
                            Output = Result<(
                                NativeAsyncHostCallContext<'a, T>,
                                Option<ComponentVal>,
                            )>,
                        > + Send
                        + 'a,
                >,
            > + Send
            + Sync
            + 'static,
    {
        let name = name.into();
        if self.funcs.contains_key(&name) {
            return Err(component_err(ComponentError::link(format!(
                "duplicate linker function '{name}'"
            ))));
        }
        self.funcs
            .insert(name, NativeHostFunc::new_async(ty, callback));
        Ok(self)
    }

    /// Returns a mutable reference to a named host interface/instance, creating it if absent.
    pub fn instance(&mut self, name: impl Into<String>) -> &mut NativeHostInstance<T> {
        self.instances.entry(name.into()).or_default()
    }

    /// Registers a top-level host resource type import with an explicit [`ResourceTypeId`].
    pub fn resource(
        &mut self,
        name: impl Into<String>,
        type_id: ResourceTypeId,
        dtor: NativeResourceDestructor<T>,
    ) -> Result<&mut Self> {
        let name = name.into();
        if self.resources.contains_key(&name) {
            return Err(component_err(ComponentError::link(format!(
                "duplicate linker resource '{name}'"
            ))));
        }
        self.resources.insert(
            name.clone(),
            NativeHostResource {
                type_id,
                name,
                dtor,
            },
        );
        Ok(self)
    }

    /// Allocates a fresh [`ResourceTypeId`], registers it as a top-level resource import, and
    /// returns it.
    pub fn define_resource(
        &mut self,
        name: impl Into<String>,
        dtor: NativeResourceDestructor<T>,
    ) -> Result<ResourceTypeId> {
        let id = fresh_resource_type_id();
        self.resource(name, id, dtor)?;
        Ok(id)
    }

    /// Registers a top-level named component type import.
    pub fn ty(&mut self, name: impl Into<String>, ty: ComponentType) -> &mut Self {
        self.types.insert(name.into(), ty);
        self
    }

    /// Registers a pre-compiled native AOT core WebAssembly [`Module`] import.
    pub fn core_module(&mut self, name: impl Into<String>, module: Module) -> Result<&mut Self> {
        if !Engine::same(&self.engine, module.engine()) {
            return Err(component_err(ComponentError::link(
                "core Module was compiled with a different Engine than NativeComponentLinker",
            )));
        }
        let name = name.into();
        if self.core_modules.contains_key(&name) {
            return Err(component_err(ComponentError::link(format!(
                "duplicate linker core module '{name}'"
            ))));
        }
        self.core_modules.insert(name, module);
        Ok(self)
    }

    /// Pre-validates `component` against this linker's current host bindings and returns a
    /// cheaply cloneable [`NativeComponentInstancePre<T>`] template.
    ///
    /// Engine compatibility and all component imports (including SemVer-compatible interface
    /// resolution and structural/nominal type checking) are validated once upfront. Subsequent
    /// calls to [`NativeComponentInstancePre::instantiate`] reuse the snapshotted bindings with
    /// zero re-linking overhead, and later mutations to this linker do not affect the returned
    /// template.
    pub fn instantiate_pre(
        &self,
        component: &NativeComponent,
    ) -> Result<NativeComponentInstancePre<T>> {
        instantiate_pre_with_linker(self, component)
    }

    /// Binds a live component export (function, instance/interface, resource type, value, etc.)
    /// from an already-instantiated [`NativeComponentInstance`] under `import_name` so downstream
    /// components instantiated on the same [`wtime_aot_host::Store`] can import it directly.
    ///
    /// Replacing an existing binding for `import_name` is permitted so middleware chains can be
    /// linked incrementally on a single linker.
    pub fn define_export(
        &mut self,
        import_name: impl Into<String>,
        export: NativeComponentExport<T>,
    ) -> &mut Self {
        self.component_exports.insert(import_name.into(), export);
        self
    }

    /// Binds an exported component instance bag under `import_name`.
    pub fn define_instance_bag(
        &mut self,
        import_name: impl Into<String>,
        bag: NativeComponentInstanceBag<T>,
    ) -> &mut Self {
        self.component_exports
            .insert(import_name.into(), NativeComponentExport::Instance(bag));
        self
    }

    /// Looks up exported item `export_name` on `provider` (using SemVer-compatible matching) and
    /// binds it under `import_name` on this linker.
    pub fn define_export_from(
        &mut self,
        import_name: impl Into<String>,
        provider: &NativeComponentInstance<T>,
        export_name: &str,
    ) -> Result<&mut Self> {
        let export = provider.export(export_name)?;
        self.define_export(import_name, export);
        Ok(self)
    }

    /// Looks up exported interface/instance `export_name` on `provider` (using SemVer-compatible
    /// matching) and binds it under `import_name` on this linker.
    pub fn define_instance_from(
        &mut self,
        import_name: impl Into<String>,
        provider: &NativeComponentInstance<T>,
        export_name: &str,
    ) -> Result<&mut Self> {
        let bag = provider.export_instance(export_name)?;
        self.define_instance_bag(import_name, bag);
        Ok(self)
    }

    /// Binds every top-level export of `provider` onto this linker under its exported name.
    pub fn define_all_exports_from(&mut self, provider: &NativeComponentInstance<T>) -> &mut Self {
        for (name, exp) in provider.exports().iter() {
            self.component_exports.insert(name.to_owned(), exp.clone());
        }
        self
    }

    /// Instantiates a compiled [`NativeComponent`] into `store`, resolving all imports from this
    /// linker.
    pub fn instantiate(
        &self,
        store: impl AsContextMut<Data = T>,
        component: &NativeComponent,
    ) -> Result<NativeComponentInstance<T>> {
        instantiate_with_linker(self, store, component)
    }

    /// Instantiates a compiled [`NativeComponent`] into `store` sharing `context`'s resource table,
    /// async state table, and pending async I/O registry with peer components instantiated in the
    /// same `context`.
    pub fn instantiate_with_context(
        &self,
        store: impl AsContextMut<Data = T>,
        component: &NativeComponent,
        context: &NativeComponentContext<T>,
    ) -> Result<NativeComponentInstance<T>> {
        instantiate_with_linker_and_context(self, store, component, context)
    }

    pub(crate) fn collect_all_resources(&self) -> Vec<NativeHostResource<T>> {
        let mut out = Vec::new();
        for r in self.resources.values() {
            out.push(r.clone());
        }
        for inst in self.instances.values() {
            inst.collect_resources(&mut out);
        }
        out
    }
}

/// Checks structural compatibility between an actual and expected [`ValType`].
pub(crate) fn val_types_compatible(actual: &ValType, expected: &ValType) -> bool {
    match (actual, expected) {
        (ValType::Record(a), ValType::Record(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b.iter())
                    .all(|((na, ta), (nb, tb))| na == nb && val_types_compatible(ta, tb))
        }
        (ValType::Tuple(a), ValType::Tuple(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b.iter())
                    .all(|(ta, tb)| val_types_compatible(ta, tb))
        }
        (ValType::List(a), ValType::List(b)) => val_types_compatible(a, b),
        (ValType::Option(a), ValType::Option(b)) => val_types_compatible(a, b),
        (
            ValType::Result {
                ok: ok_a,
                err: err_a,
            },
            ValType::Result {
                ok: ok_b,
                err: err_b,
            },
        ) => {
            opt_val_compatible(ok_a.as_deref(), ok_b.as_deref())
                && opt_val_compatible(err_a.as_deref(), err_b.as_deref())
        }
        (ValType::Variant(a), ValType::Variant(b)) => {
            a.len() == b.len()
                && a.iter().zip(b.iter()).all(|(ca, cb)| {
                    ca.name == cb.name && opt_val_compatible(ca.ty.as_ref(), cb.ty.as_ref())
                })
        }
        (ValType::Enum(a), ValType::Enum(b)) => a == b,
        (ValType::Flags(a), ValType::Flags(b)) => a == b,
        (ValType::Future(a), ValType::Future(b)) => opt_val_compatible(a.as_deref(), b.as_deref()),
        (ValType::Stream(a), ValType::Stream(b)) => opt_val_compatible(a.as_deref(), b.as_deref()),
        (ValType::ErrorContext, ValType::ErrorContext) => true,
        _ => actual == expected,
    }
}

fn opt_val_compatible(a: Option<&ValType>, b: Option<&ValType>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(ta), Some(tb)) => val_types_compatible(ta, tb),
        _ => false,
    }
}

/// Checks structural compatibility between two [`ComponentFuncType`]s (ignoring parameter names).
pub(crate) fn func_types_compatible(
    actual: &ComponentFuncType,
    expected: &ComponentFuncType,
) -> bool {
    actual.is_async == expected.is_async
        && actual.params.len() == expected.params.len()
        && actual
            .params
            .iter()
            .zip(expected.params.iter())
            .all(|((_, ta), (_, tb))| val_types_compatible(ta, tb))
        && opt_val_compatible(actual.result.as_ref(), expected.result.as_ref())
}
