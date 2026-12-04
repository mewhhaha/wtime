//! Component Model host linker ([`ComponentLinker`], [`HostInstance`], [`HostCallContext`]).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use wtime_runtime::{Engine, Module, Store};

use crate::instance::{Component, ComponentInstance, instantiate_with_linker};
use crate::resource::{ResourceDestructor, ResourceTable, fresh_resource_type_id};
use crate::types::{
    ComponentError, ComponentFuncType, ComponentLimits, ComponentResult, ComponentType,
    ResourceTypeId, ValType,
};
use crate::value::ComponentVal;

/// Context passed to every host component function registered on a [`ComponentLinker`].
pub struct HostCallContext<'a> {
    store: &'a mut Store,
    resources: &'a Arc<Mutex<ResourceTable>>,
}

impl<'a> HostCallContext<'a> {
    /// Creates a new [`HostCallContext`] from an active [`Store`] and shared [`ResourceTable`].
    pub fn new(store: &'a mut Store, resources: &'a Arc<Mutex<ResourceTable>>) -> Self {
        Self { store, resources }
    }

    /// Returns mutable access to the active core WebAssembly [`Store`].
    pub fn store(&mut self) -> &mut Store {
        self.store
    }

    /// Returns the shared handle to the component's [`ResourceTable`].
    pub fn resources(&self) -> &Arc<Mutex<ResourceTable>> {
        self.resources
    }

    /// Runs `f` with an exclusive lock on the component's [`ResourceTable`].
    pub fn with_resources<R>(
        &self,
        f: impl FnOnce(&mut ResourceTable) -> ComponentResult<R>,
    ) -> ComponentResult<R> {
        let mut guard = self
            .resources
            .lock()
            .map_err(|_| ComponentError::resource("resource table lock poisoned"))?;
        f(&mut guard)
    }
}

/// Type-erased host callback for a Component Model function.
pub type HostCallback = Arc<
    dyn Fn(&mut HostCallContext<'_>, &[ComponentVal]) -> ComponentResult<Option<ComponentVal>>
        + Send
        + Sync,
>;

/// A host-implemented Component Model function with its resolved [`ComponentFuncType`].
#[derive(Clone)]
pub struct HostFunc {
    /// Component function signature.
    pub ty: ComponentFuncType,
    /// Host callback invoked with lifted [`ComponentVal`] arguments.
    pub callback: HostCallback,
}

impl HostFunc {
    /// Creates a new [`HostFunc`] from a signature and closure.
    pub fn new<F>(ty: ComponentFuncType, callback: F) -> Self
    where
        F: Fn(&mut HostCallContext<'_>, &[ComponentVal]) -> ComponentResult<Option<ComponentVal>>
            + Send
            + Sync
            + 'static,
    {
        Self {
            ty,
            callback: Arc::new(callback),
        }
    }
}

/// Host-provided resource type registration (nominal ID + destructor).
#[derive(Clone)]
pub struct HostResource {
    /// Nominal resource type ID.
    pub type_id: ResourceTypeId,
    /// Optional debug name.
    pub name: String,
    /// Destructor called when owned handles of this resource are dropped.
    pub dtor: ResourceDestructor,
}

/// Host-provided component instance (typically a WIT interface such as `wasi:io/streams@0.2.0`).
#[derive(Clone, Default)]
pub struct HostInstance {
    /// Exported host functions by name.
    pub(crate) funcs: BTreeMap<String, HostFunc>,
    /// Exported resource types by name.
    pub(crate) resources: BTreeMap<String, HostResource>,
    /// Exported defined/other component types by name.
    pub(crate) types: BTreeMap<String, ComponentType>,
    /// Exported nested instances by name.
    pub(crate) instances: BTreeMap<String, HostInstance>,
}

impl HostInstance {
    /// Creates an empty [`HostInstance`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a host function export on this instance.
    pub fn func<F>(
        &mut self,
        name: impl Into<String>,
        ty: ComponentFuncType,
        callback: F,
    ) -> ComponentResult<&mut Self>
    where
        F: Fn(&mut HostCallContext<'_>, &[ComponentVal]) -> ComponentResult<Option<ComponentVal>>
            + Send
            + Sync
            + 'static,
    {
        let name = name.into();
        if self.funcs.contains_key(&name) {
            return Err(ComponentError::link(format!(
                "duplicate host instance function '{name}'"
            )));
        }
        self.funcs.insert(name, HostFunc::new(ty, callback));
        Ok(self)
    }

    /// Registers a host resource export using an explicit [`ResourceTypeId`] (enabling cross-interface sharing).
    pub fn resource(
        &mut self,
        name: impl Into<String>,
        type_id: ResourceTypeId,
        dtor: ResourceDestructor,
    ) -> ComponentResult<&mut Self> {
        let name = name.into();
        if self.resources.contains_key(&name) {
            return Err(ComponentError::link(format!(
                "duplicate host instance resource '{name}'"
            )));
        }
        self.resources.insert(
            name.clone(),
            HostResource {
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
        dtor: ResourceDestructor,
    ) -> ComponentResult<ResourceTypeId> {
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
    pub fn instance(&mut self, name: impl Into<String>) -> &mut HostInstance {
        self.instances.entry(name.into()).or_default()
    }

    pub(crate) fn collect_resources(&self, out: &mut Vec<HostResource>) {
        for r in self.resources.values() {
            out.push(r.clone());
        }
        for sub in self.instances.values() {
            sub.collect_resources(out);
        }
    }
}

/// Registry of host functions, interfaces, resources, and core modules used to instantiate [`Component`]s.
#[derive(Clone)]
pub struct ComponentLinker {
    pub(crate) engine: Engine,
    pub(crate) limits: ComponentLimits,
    pub(crate) funcs: BTreeMap<String, HostFunc>,
    pub(crate) instances: BTreeMap<String, HostInstance>,
    pub(crate) resources: BTreeMap<String, HostResource>,
    pub(crate) types: BTreeMap<String, ComponentType>,
    pub(crate) core_modules: BTreeMap<String, Module>,
}

impl ComponentLinker {
    /// Creates an empty [`ComponentLinker`] bound to `engine`.
    pub fn new(engine: &Engine) -> Self {
        Self {
            engine: engine.clone(),
            limits: ComponentLimits::default(),
            funcs: BTreeMap::new(),
            instances: BTreeMap::new(),
            resources: BTreeMap::new(),
            types: BTreeMap::new(),
            core_modules: BTreeMap::new(),
        }
    }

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
    ) -> ComponentResult<&mut Self>
    where
        F: Fn(&mut HostCallContext<'_>, &[ComponentVal]) -> ComponentResult<Option<ComponentVal>>
            + Send
            + Sync
            + 'static,
    {
        let name = name.into();
        if self.funcs.contains_key(&name) {
            return Err(ComponentError::link(format!(
                "duplicate linker function '{name}'"
            )));
        }
        self.funcs.insert(name, HostFunc::new(ty, callback));
        Ok(self)
    }

    /// Returns a mutable reference to a named host interface/instance, creating it if absent.
    pub fn instance(&mut self, name: impl Into<String>) -> &mut HostInstance {
        self.instances.entry(name.into()).or_default()
    }

    /// Registers a top-level host resource type import with an explicit [`ResourceTypeId`].
    pub fn resource(
        &mut self,
        name: impl Into<String>,
        type_id: ResourceTypeId,
        dtor: ResourceDestructor,
    ) -> ComponentResult<&mut Self> {
        let name = name.into();
        if self.resources.contains_key(&name) {
            return Err(ComponentError::link(format!(
                "duplicate linker resource '{name}'"
            )));
        }
        self.resources.insert(
            name.clone(),
            HostResource {
                type_id,
                name,
                dtor,
            },
        );
        Ok(self)
    }

    /// Allocates a fresh [`ResourceTypeId`], registers it as a top-level resource import, and returns it.
    pub fn define_resource(
        &mut self,
        name: impl Into<String>,
        dtor: ResourceDestructor,
    ) -> ComponentResult<ResourceTypeId> {
        let id = fresh_resource_type_id();
        self.resource(name, id, dtor)?;
        Ok(id)
    }

    /// Registers a top-level named component type import.
    pub fn ty(&mut self, name: impl Into<String>, ty: ComponentType) -> &mut Self {
        self.types.insert(name.into(), ty);
        self
    }

    /// Registers a pre-compiled core WebAssembly [`Module`] import.
    pub fn core_module(
        &mut self,
        name: impl Into<String>,
        module: Module,
    ) -> ComponentResult<&mut Self> {
        let name = name.into();
        if self.core_modules.contains_key(&name) {
            return Err(ComponentError::link(format!(
                "duplicate linker core module '{name}'"
            )));
        }
        self.core_modules.insert(name, module);
        Ok(self)
    }

    /// Instantiates a validated [`Component`] into `store`, resolving all imports from this linker.
    pub fn instantiate(
        &self,
        store: &mut Store,
        component: &Component,
    ) -> ComponentResult<ComponentInstance> {
        instantiate_with_linker(self, store, component)
    }

    pub(crate) fn collect_all_resources(&self) -> Vec<HostResource> {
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
        (ValType::Future(a), ValType::Future(b)) | (ValType::Stream(a), ValType::Stream(b)) => {
            opt_val_compatible(a.as_deref(), b.as_deref())
        }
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
