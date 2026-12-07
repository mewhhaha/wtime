//! Native AOT Component Model resource destructor and handle-table integration.
//!
//! Reuses [`wtime_component::ResourceTable`] directly for all `own<R>` / `borrow<R>` handle
//! allocation, `num_lends` borrow tracking, capacity enforcement, and host payload storage while
//! adding native [`wtime_aot_host::Func`] guest destructors and store-aware host destructors that
//! execute strictly **outside** the [`ResourceTable`] mutex.

use std::any::Any;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};

use wtime_aot_host::{AsContextMut, Error, Func, Result, StoreContextMut, Trap, Val};
use wtime_component::{
    ComponentError, ComponentErrorKind, ComponentVal, HostDestructor, PendingDtor, PendingHostDtor,
    ResourceDestructor, ResourceHandle, ResourceTable, ResourceTypeId,
};

/// Converts a [`ComponentError`] into a [`wtime_aot_host::Error`] while preserving downcastability
/// via `Error::downcast_ref::<ComponentError>()`.
#[inline]
pub fn component_err(err: ComponentError) -> Error {
    Error::new(err)
}

/// Extracts the [`ComponentErrorKind`] if `err` originated from a [`ComponentError`].
#[inline]
pub fn component_error_kind(err: &Error) -> Option<ComponentErrorKind> {
    err.downcast_ref::<ComponentError>().map(|e| e.kind)
}

/// Returns `true` if `err` carries an uncaught core WebAssembly exception (`ThrownExnSignal`)
/// escaping from `wtime-aot-host`.
#[inline]
pub(crate) fn is_uncaught_wasm_exception(err: &Error) -> bool {
    !err.is::<Trap>()
        && !err.is::<ComponentError>()
        && err
            .root_cause()
            .to_string()
            .starts_with("uncaught wasm exception")
}

/// Translates any uncaught core WebAssembly exception escaping a component boundary into a
/// non-catchable component trap so caller `try_table` handlers in another component cannot catch
/// exceptions across a `canon lift` boundary.
#[inline]
pub(crate) fn trap_uncaught_wasm_exception(err: Error) -> Error {
    if is_uncaught_wasm_exception(&err) {
        component_err(ComponentError::canon(
            "uncaught core WebAssembly exception at component boundary",
        ))
    } else {
        err
    }
}

/// Store-aware host destructor callback receiving `(&mut store, rep, host_payload)` strictly
/// outside any [`ResourceTable`] lock.
pub type StoreHostDestructor<T> = Arc<
    dyn Fn(&mut StoreContextMut<'_, T>, u32, Option<Box<dyn Any + Send + Sync>>) -> Result<()>
        + Send
        + Sync,
>;

/// Destructor associated with a native component resource type.
#[derive(Default)]
pub enum NativeResourceDestructor<T> {
    /// No destructor; dropping frees the table entry and drops any owned payload outside the lock.
    #[default]
    None,
    /// Guest core WebAssembly destructor (`(i32) -> ()`) compiled by `wtime-aot-host`.
    Guest(Func),
    /// Pure host destructor callback invoked with `(rep, host_payload)` outside the table lock.
    Host(HostDestructor),
    /// Store-aware host destructor callback invoked with `(&mut store, rep, host_payload)` outside
    /// the table lock.
    HostWithStore(StoreHostDestructor<T>),
}

impl<T> Clone for NativeResourceDestructor<T> {
    fn clone(&self) -> Self {
        match self {
            Self::None => Self::None,
            Self::Guest(f) => Self::Guest(*f),
            Self::Host(cb) => Self::Host(Arc::clone(cb)),
            Self::HostWithStore(cb) => Self::HostWithStore(Arc::clone(cb)),
        }
    }
}

impl<T> NativeResourceDestructor<T> {
    /// Creates a pure host destructor from a closure invoked outside the [`ResourceTable`] lock.
    pub fn host(
        f: impl Fn(u32, Option<Box<dyn Any + Send + Sync>>) + Send + Sync + 'static,
    ) -> Self {
        Self::Host(Arc::new(f))
    }

    /// Creates a store-aware host destructor from a closure invoked outside the [`ResourceTable`]
    /// lock.
    pub fn host_with_store(
        f: impl Fn(&mut StoreContextMut<'_, T>, u32, Option<Box<dyn Any + Send + Sync>>) -> Result<()>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self::HostWithStore(Arc::new(f))
    }
}

enum ExtraDtor<T> {
    Guest(Func),
    HostWithStore(StoreHostDestructor<T>),
}

impl<T> Clone for ExtraDtor<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Guest(f) => Self::Guest(*f),
            Self::HostWithStore(cb) => Self::HostWithStore(Arc::clone(cb)),
        }
    }
}

/// Sentinel no-op host destructor registered inside [`ResourceTable`] for resource types whose
/// actual destructor is a native AOT [`Func`] or [`StoreHostDestructor`].
///
/// Using this sentinel lets [`ResourceTable::drop_handle`] handle all borrow/ownership/refcount
/// semantics and yield `Some(PendingDtor::Host(..))` **only** when an owned handle with
/// `num_lends == 0` is actually removed, carrying both `rep` and `host_payload` cleanly out of the
/// table lock.
fn sentinel_host_dtor() -> HostDestructor {
    static SENTINEL: OnceLock<HostDestructor> = OnceLock::new();
    Arc::clone(SENTINEL.get_or_init(|| Arc::new(|_, _| {})))
}

/// Deferred native destructor returned after removing a handle from [`NativeResources`].
///
/// Callers MUST invoke this value only after releasing all resource locks so reentrant guest
/// destructors, host destructor callbacks, and payload `Drop` implementations cannot deadlock.
pub enum NativePendingDtor<T> {
    /// Deferred native AOT guest destructor (`(i32) -> ()`).
    Guest {
        /// Core WebAssembly destructor function.
        func: Func,
        /// Resource representation passed as the single `i32` argument.
        rep: u32,
        /// Optional host payload dropped outside the table lock.
        host_payload: Option<Box<dyn Any + Send + Sync>>,
    },
    /// Deferred pure host destructor callback and owned payload.
    Host(PendingHostDtor),
    /// Deferred store-aware host destructor callback and owned payload.
    HostWithStore {
        /// Store-aware host callback.
        callback: StoreHostDestructor<T>,
        /// Resource representation passed to `callback`.
        rep: u32,
        /// Optional owned host payload moved out of the removed handle entry.
        host_payload: Option<Box<dyn Any + Send + Sync>>,
    },
    /// Owned host payload with no explicit callback, deferred so its `Drop` runs lock-free.
    Payload(Box<dyn Any + Send + Sync>),
}

impl<T> NativePendingDtor<T> {
    /// Invokes this deferred destructor outside any [`ResourceTable`] lock.
    pub fn invoke(self, mut store: impl AsContextMut<Data = T>) -> Result<()> {
        match self {
            Self::Guest {
                func,
                rep,
                host_payload,
            } => {
                drop(host_payload);
                func.call(store, &[Val::I32(rep as i32)], &mut [])
                    .map_err(trap_uncaught_wasm_exception)
            }
            Self::Host(h) => {
                h.invoke();
                Ok(())
            }
            Self::HostWithStore {
                callback,
                rep,
                host_payload,
            } => {
                let mut ctx = store.as_context_mut();
                callback(&mut ctx, rep, host_payload)
            }
            Self::Payload(payload) => {
                drop(payload);
                Ok(())
            }
        }
    }
}

/// Pre-registered host resource type template captured once in
/// [`crate::NativeComponentInstancePre`] so per-request instantiation creates a fresh
/// [`NativeResources`] with O(1) copy-on-write type sharing and zero mutex acquisitions.
pub(crate) struct NativeResourcesTemplate<T> {
    table: ResourceTable,
    extra_dtors: BTreeMap<ResourceTypeId, ExtraDtor<T>>,
    host_resources: Vec<crate::linker::NativeHostResource<T>>,
}

impl<T> NativeResourcesTemplate<T> {
    pub(crate) fn from_host_resources(
        host_resources: &[crate::linker::NativeHostResource<T>],
        max_handles: usize,
    ) -> Self {
        let mut table = ResourceTable::new(max_handles);
        let mut extra_dtors = BTreeMap::new();
        for hr in host_resources {
            let (table_dtor, extra) = match &hr.dtor {
                NativeResourceDestructor::None => (ResourceDestructor::None, None),
                NativeResourceDestructor::Host(cb) => (ResourceDestructor::Host(cb.clone()), None),
                NativeResourceDestructor::Guest(func) => (
                    ResourceDestructor::Host(sentinel_host_dtor()),
                    Some(ExtraDtor::Guest(*func)),
                ),
                NativeResourceDestructor::HostWithStore(cb) => (
                    ResourceDestructor::Host(sentinel_host_dtor()),
                    Some(ExtraDtor::HostWithStore(Arc::clone(cb))),
                ),
            };
            table.register_type(hr.type_id, Some(hr.name.clone()), false, table_dtor);
            if let Some(ex) = extra {
                extra_dtors.insert(hr.type_id, ex);
            }
        }
        Self {
            table,
            extra_dtors,
            host_resources: host_resources.to_vec(),
        }
    }

    pub(crate) fn instantiate(&self, max_handles: usize) -> NativeResources<T> {
        NativeResources {
            table: Arc::new(Mutex::new(self.table.clone_types_only(max_handles))),
            extra_dtors: Arc::new(Mutex::new(self.extra_dtors.clone())),
            defining_instances: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    pub(crate) fn merge_into(&self, target: &NativeResources<T>) -> Result<()> {
        for hr in &self.host_resources {
            target.register_type_if_absent(
                hr.type_id,
                Some(hr.name.clone()),
                false,
                hr.dtor.clone(),
            )?;
        }
        Ok(())
    }
}

/// Shared per-component-instance resource table pairing [`wtime_component::ResourceTable`] with
/// native AOT guest and store-aware host destructors.
///
/// Lock discipline: `table`, `extra_dtors`, and `defining_instances` are NEVER locked
/// simultaneously, guaranteeing deadlock-free reentrant destruction.
pub struct NativeResources<T> {
    table: Arc<Mutex<ResourceTable>>,
    extra_dtors: Arc<Mutex<BTreeMap<ResourceTypeId, ExtraDtor<T>>>>,
    defining_instances: Arc<Mutex<BTreeMap<ResourceTypeId, u64>>>,
}

impl<T> Clone for NativeResources<T> {
    fn clone(&self) -> Self {
        Self {
            table: Arc::clone(&self.table),
            extra_dtors: Arc::clone(&self.extra_dtors),
            defining_instances: Arc::clone(&self.defining_instances),
        }
    }
}

impl<T> NativeResources<T> {
    /// Creates a new [`NativeResources`] wrapping a [`ResourceTable`] capped at `max_handles`.
    pub fn new(max_handles: usize) -> Self {
        Self {
            table: Arc::new(Mutex::new(ResourceTable::new(max_handles))),
            extra_dtors: Arc::new(Mutex::new(BTreeMap::new())),
            defining_instances: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Returns the underlying shared [`wtime_component::ResourceTable`].
    pub fn table(&self) -> &Arc<Mutex<ResourceTable>> {
        &self.table
    }

    /// Returns the shared map recording the defining component instance ID for each locally
    /// defined guest resource type.
    pub fn defining_instances(&self) -> &Arc<Mutex<BTreeMap<ResourceTypeId, u64>>> {
        &self.defining_instances
    }

    /// Registers a nominal resource type and its native destructor without changing existing
    /// registrations if `id` is already present in the shared resource table.
    pub fn register_type_if_absent(
        &self,
        id: ResourceTypeId,
        name: Option<String>,
        locally_defined: bool,
        dtor: NativeResourceDestructor<T>,
    ) -> Result<()> {
        let exists = self
            .table
            .lock()
            .map_err(|_| component_err(ComponentError::resource("resource table lock poisoned")))?
            .has_type(id);
        if exists {
            return Ok(());
        }
        self.register_type(id, name, locally_defined, dtor)
    }

    /// Registers a nominal resource type and its native destructor.
    pub fn register_type(
        &self,
        id: ResourceTypeId,
        name: Option<String>,
        locally_defined: bool,
        dtor: NativeResourceDestructor<T>,
    ) -> Result<()> {
        self.register_type_with_owner(id, name, locally_defined, None, dtor)
    }

    /// Registers a nominal resource type, its optional defining component instance ID, and its
    /// native destructor.
    pub fn register_type_with_owner(
        &self,
        id: ResourceTypeId,
        name: Option<String>,
        locally_defined: bool,
        defining_instance_id: Option<u64>,
        dtor: NativeResourceDestructor<T>,
    ) -> Result<()> {
        let (table_dtor, extra) = match dtor {
            NativeResourceDestructor::None => (ResourceDestructor::None, None),
            NativeResourceDestructor::Host(cb) => (ResourceDestructor::Host(cb), None),
            NativeResourceDestructor::Guest(func) => (
                ResourceDestructor::Host(sentinel_host_dtor()),
                Some(ExtraDtor::Guest(func)),
            ),
            NativeResourceDestructor::HostWithStore(cb) => (
                ResourceDestructor::Host(sentinel_host_dtor()),
                Some(ExtraDtor::HostWithStore(cb)),
            ),
        };

        // Never hold more than one lock at once.
        {
            let mut owners = self.defining_instances.lock().map_err(|_| {
                component_err(ComponentError::resource("resource owner map poisoned"))
            })?;
            if let Some(inst_id) = defining_instance_id {
                owners.insert(id, inst_id);
            } else {
                owners.remove(&id);
            }
        }
        {
            let mut extras = self
                .extra_dtors
                .lock()
                .map_err(|_| component_err(ComponentError::resource("destructor map poisoned")))?;
            if let Some(ex) = extra {
                extras.insert(id, ex);
            } else {
                extras.remove(&id);
            }
        }
        {
            let mut guard = self
                .table
                .lock()
                .map_err(|_| component_err(ComponentError::resource("resource table poisoned")))?;
            guard.register_type(id, name, locally_defined, table_dtor);
        }
        Ok(())
    }

    /// Removes `handle` from the [`ResourceTable`] (enforcing `num_lends == 0` for owned handles)
    /// and returns any deferred [`NativePendingDtor`] to execute outside all locks.
    pub fn take_drop_dtor(
        &self,
        type_id: ResourceTypeId,
        handle: u32,
    ) -> Result<Option<NativePendingDtor<T>>> {
        let pending = {
            let mut guard = self
                .table
                .lock()
                .map_err(|_| component_err(ComponentError::resource("resource table poisoned")))?;
            guard.drop_handle(type_id, handle).map_err(component_err)?
        };
        let Some(pending) = pending else {
            return Ok(None);
        };
        match pending {
            PendingDtor::Payload(p) => Ok(Some(NativePendingDtor::Payload(p))),
            PendingDtor::Host(h) => {
                let extra = {
                    let extras = self.extra_dtors.lock().map_err(|_| {
                        component_err(ComponentError::resource("destructor map poisoned"))
                    })?;
                    extras.get(&type_id).cloned()
                };
                match extra {
                    Some(ExtraDtor::Guest(func)) => Ok(Some(NativePendingDtor::Guest {
                        func,
                        rep: h.rep,
                        host_payload: h.host_payload,
                    })),
                    Some(ExtraDtor::HostWithStore(callback)) => {
                        Ok(Some(NativePendingDtor::HostWithStore {
                            callback,
                            rep: h.rep,
                            host_payload: h.host_payload,
                        }))
                    }
                    None => Ok(Some(NativePendingDtor::Host(h))),
                }
            }
            PendingDtor::Guest(_) => Ok(None),
        }
    }

    /// Drops `handle` and invokes any guest or host destructor outside all locks.
    pub fn drop_handle(
        &self,
        store: impl AsContextMut<Data = T>,
        type_id: ResourceTypeId,
        handle: u32,
    ) -> Result<()> {
        if let Some(dtor) = self.take_drop_dtor(type_id, handle)? {
            dtor.invoke(store)?;
        }
        Ok(())
    }

    /// Best-effort drops every `ComponentVal::Own(h)` handle embedded anywhere inside `val`,
    /// executing all host/store-aware/guest destructors outside locks so failed return lowering
    /// never leaks OS file descriptors or table entries.
    pub(crate) fn drop_owned_handles_in_val(
        &self,
        mut store: impl AsContextMut<Data = T>,
        val: &ComponentVal,
    ) {
        let mut owned = Vec::new();
        collect_owned_handles(val, &mut owned);
        let mut ctx = store.as_context_mut();
        for h in owned {
            let _ = self.drop_handle(&mut ctx, h.type_id, h.table_id);
        }
    }
}

/// Recursively collects all `ComponentVal::Own(handle)` entries contained in `val`.
pub(crate) fn collect_owned_handles(val: &ComponentVal, out: &mut Vec<ResourceHandle>) {
    match val {
        ComponentVal::Own(h) => out.push(*h),
        ComponentVal::List(items) | ComponentVal::Tuple(items) => {
            for item in items {
                collect_owned_handles(item, out);
            }
        }
        ComponentVal::Record(fields) => {
            for (_, v) in fields {
                collect_owned_handles(v, out);
            }
        }
        ComponentVal::Variant {
            payload: Some(v), ..
        }
        | ComponentVal::Option(Some(v))
        | ComponentVal::Result(Ok(Some(v)) | Err(Some(v))) => {
            collect_owned_handles(v, out);
        }
        _ => {}
    }
}
