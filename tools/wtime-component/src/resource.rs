//! Spec-accurate Component Model Resource Handle Table (`own<R>` / `borrow<R>`).
//!
//! Enforces nominal resource type identity, non-zero handle allocation, dynamic
//! borrow reference counting (`num_lends`), trapping on dropping or moving a lent
//! handle while `num_lends > 0`, automatic borrow cleanup at call exit, and both
//! host and guest core WebAssembly resource destructors.

use std::any::Any;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};

use wtime_runtime::{Func, RunOutcome, Store, Value};

use crate::async_abi::AsyncStateTable;

use crate::types::{ComponentError, ComponentLimits, ComponentResult, ResourceTypeId};
use crate::value::ResourceHandle;

static NEXT_RESOURCE_TYPE_ID: AtomicU32 = AtomicU32::new(1);

/// Allocates a process-wide fresh nominal [`ResourceTypeId`].
pub fn fresh_resource_type_id() -> ResourceTypeId {
    ResourceTypeId(NEXT_RESOURCE_TYPE_ID.fetch_add(1, Ordering::Relaxed))
}

/// Host destructor callback signature receiving `(rep, host_payload)`.
pub type HostDestructor = Arc<dyn Fn(u32, Option<Box<dyn Any + Send + Sync>>) + Send + Sync>;

/// Destructor associated with a registered resource type.
#[derive(Clone, Default)]
pub enum ResourceDestructor {
    /// No destructor; dropping frees the table entry (and drops any host payload).
    #[default]
    None,
    /// Guest core WebAssembly destructor (`(i32) -> ()`) invoked with `rep`.
    Guest(Func),
    /// Host callback invoked with `(rep, host_payload)` when an owned handle is dropped.
    Host(HostDestructor),
}

/// Deferred guest core WebAssembly destructor returned by [`ResourceTable::drop_handle`].
///
/// Returning this instead of invoking the destructor while holding the [`ResourceTable`]
/// mutex prevents deadlocks if the guest destructor reentrantly touches resources.
#[derive(Clone, Copy, Debug)]
pub struct PendingGuestDtor {
    /// Core WebAssembly destructor function (`(i32) -> ()`).
    pub func: Func,
    /// Resource representation passed as `i32` argument.
    pub rep: u32,
}

impl PendingGuestDtor {
    /// Invokes the guest destructor inside `store`.
    pub fn invoke(self, store: &mut Store) -> ComponentResult<()> {
        match store.invoke(self.func, &[Value::I32(self.rep as i32)])? {
            RunOutcome::Returned(_) => Ok(()),
            RunOutcome::Exception(exn) => Err(ComponentError::resource(format!(
                "resource destructor threw uncaught exception: {exn:?}"
            ))),
            RunOutcome::Suspended { tag, .. } => Err(ComponentError::resource(format!(
                "resource destructor suspended on unhandled tag {tag:?}"
            ))),
        }
    }
}

/// Deferred host destructor callback and owned payload returned by [`ResourceTable::drop_handle`].
///
/// Returning this instead of executing the callback while holding the [`ResourceTable`] mutex
/// prevents deadlocks when a host destructor reentrantly inspects, allocates, or drops handles
/// on the same [`ResourceTable`].
pub struct PendingHostDtor {
    /// Host destructor callback to invoke outside the [`ResourceTable`] lock.
    pub callback: HostDestructor,
    /// Resource representation passed to `callback`.
    pub rep: u32,
    /// Optional owned host payload moved out of the removed handle entry.
    pub host_payload: Option<Box<dyn Any + Send + Sync>>,
}

impl std::fmt::Debug for PendingHostDtor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingHostDtor")
            .field("rep", &self.rep)
            .field("has_payload", &self.host_payload.is_some())
            .finish()
    }
}

impl PendingHostDtor {
    /// Invokes the deferred host destructor callback outside any [`ResourceTable`] lock.
    pub fn invoke(self) {
        (self.callback)(self.rep, self.host_payload);
    }
}

/// Deferred resource destructor returned by [`ResourceTable::drop_handle`].
///
/// Callers MUST invoke this value **after** releasing any lock on [`ResourceTable`] so that
/// reentrant guest destructors, host destructor callbacks, or host payload `Drop`
/// implementations cannot deadlock on the table mutex.
pub enum PendingDtor {
    /// Deferred guest core WebAssembly destructor (`(i32) -> ()`).
    Guest(PendingGuestDtor),
    /// Deferred host destructor callback and payload.
    Host(PendingHostDtor),
    /// Owned host payload with no explicit callback, deferred so its Rust `Drop`
    /// implementation also executes outside the [`ResourceTable`] lock.
    Payload(Box<dyn Any + Send + Sync>),
}

impl std::fmt::Debug for PendingDtor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Guest(g) => f.debug_tuple("Guest").field(g).finish(),
            Self::Host(h) => f.debug_tuple("Host").field(h).finish(),
            Self::Payload(_) => f.debug_tuple("Payload").field(&"<opaque>").finish(),
        }
    }
}

impl PendingDtor {
    /// Invokes this deferred destructor (guest or host) outside any [`ResourceTable`] lock.
    pub fn invoke(self, store: &mut Store) -> ComponentResult<()> {
        match self {
            Self::Guest(g) => g.invoke(store),
            Self::Host(h) => {
                h.invoke();
                Ok(())
            }
            Self::Payload(payload) => {
                drop(payload);
                Ok(())
            }
        }
    }

    /// Invokes a deferred host destructor or drops a host payload without requiring a [`Store`].
    ///
    /// Returns `Some(PendingGuestDtor)` if this value is a guest core WebAssembly destructor
    /// that must be invoked with a [`Store`].
    pub fn invoke_host_or_into_guest(self) -> Option<PendingGuestDtor> {
        match self {
            Self::Guest(g) => Some(g),
            Self::Host(h) => {
                h.invoke();
                None
            }
            Self::Payload(payload) => {
                drop(payload);
                None
            }
        }
    }
}

#[derive(Clone)]
struct ResourceTypeMeta {
    name: Option<String>,
    locally_defined: bool,
    dtor: ResourceDestructor,
}

struct HandleEntry {
    type_id: ResourceTypeId,
    rep: u32,
    owned: bool,
    num_lends: u32,
    lender_handle: Option<u32>,
    host_payload: Option<Box<dyn Any + Send + Sync>>,
}

/// Per-component-instance handle table managing `own<R>` and `borrow<R>` lifecycles.
pub struct ResourceTable {
    types: Arc<BTreeMap<ResourceTypeId, ResourceTypeMeta>>,
    handles: BTreeMap<u32, HandleEntry>,
    next_handle: u32,
    max_handles: usize,
    async_state: Option<Weak<Mutex<AsyncStateTable>>>,
}

impl Default for ResourceTable {
    fn default() -> Self {
        Self::new(ComponentLimits::default().max_resource_handles)
    }
}

impl ResourceTable {
    /// Creates an empty [`ResourceTable`] capped at `max_handles` simultaneous live entries.
    pub fn new(max_handles: usize) -> Self {
        Self {
            types: Arc::new(BTreeMap::new()),
            handles: BTreeMap::new(),
            next_handle: 1,
            max_handles,
            async_state: None,
        }
    }

    /// Creates a fresh empty [`ResourceTable`] sharing this table's registered resource types via
    /// copy-on-write [`Arc`] (O(1), zero heap allocations for pre-registered host resources).
    pub fn clone_types_only(&self, max_handles: usize) -> Self {
        Self {
            types: Arc::clone(&self.types),
            handles: BTreeMap::new(),
            next_handle: 1,
            max_handles,
            async_state: None,
        }
    }

    /// Associates this component instance's [`AsyncStateTable`] with this resource table via a
    /// weak reference so host callbacks can access async streams and futures in O(1) without a
    /// process-wide registry lock.
    pub fn set_async_state(&mut self, state: Weak<Mutex<AsyncStateTable>>) {
        self.async_state = Some(state);
    }

    /// Returns the associated [`AsyncStateTable`] if one has been attached and is still live.
    pub fn async_state(&self) -> Option<Arc<Mutex<AsyncStateTable>>> {
        self.async_state.as_ref().and_then(Weak::upgrade)
    }

    /// Registers a nominal resource type and its optional destructor.
    pub fn register_type(
        &mut self,
        id: ResourceTypeId,
        name: Option<String>,
        locally_defined: bool,
        dtor: ResourceDestructor,
    ) {
        Arc::make_mut(&mut self.types).insert(
            id,
            ResourceTypeMeta {
                name,
                locally_defined,
                dtor,
            },
        );
    }

    /// Returns whether `id` has already been registered in this table.
    pub fn has_type(&self, id: ResourceTypeId) -> bool {
        self.types.contains_key(&id)
    }

    /// Returns whether `id` is locally defined by the owning component (affecting `borrow<R>` lowering).
    pub fn is_locally_defined(&self, id: ResourceTypeId) -> bool {
        self.types.get(&id).is_some_and(|m| m.locally_defined)
    }

    /// Returns the optional debug name registered for resource type `id`.
    pub fn type_name(&self, id: ResourceTypeId) -> Option<&str> {
        self.types.get(&id).and_then(|m| m.name.as_deref())
    }

    /// Returns the total number of live handles (`own` and `borrow`) in this table.
    pub fn live_count(&self) -> usize {
        self.handles.len()
    }

    fn alloc_id(&mut self) -> ComponentResult<u32> {
        self.alloc_id_inner(None, false)
    }

    fn alloc_id_inner(
        &mut self,
        excluded: Option<u32>,
        replacing_existing: bool,
    ) -> ComponentResult<u32> {
        let effective_len = if replacing_existing {
            self.handles.len().saturating_sub(1)
        } else {
            self.handles.len()
        };
        if effective_len >= self.max_handles {
            return Err(ComponentError::limit(format!(
                "resource handle table limit {} exceeded",
                self.max_handles
            )));
        }
        let start = self.next_handle.max(1);
        let mut candidate = start;
        loop {
            if candidate != 0
                && excluded != Some(candidate)
                && !self.handles.contains_key(&candidate)
            {
                self.next_handle = candidate.wrapping_add(1).max(1);
                return Ok(candidate);
            }
            candidate = candidate.wrapping_add(1).max(1);
            if candidate == start {
                return Err(ComponentError::limit("exhausted resource handle IDs"));
            }
        }
    }

    /// Allocates a new owned handle (`canon resource.new`) for `type_id` wrapping guest `rep`.
    pub fn new_own(&mut self, type_id: ResourceTypeId, rep: u32) -> ComponentResult<u32> {
        let id = self.alloc_id()?;
        self.handles.insert(
            id,
            HandleEntry {
                type_id,
                rep,
                owned: true,
                num_lends: 0,
                lender_handle: None,
                host_payload: None,
            },
        );
        Ok(id)
    }

    /// Allocates a new host-owned resource handle carrying an arbitrary Rust payload `T`.
    pub fn new_host_own<T: Any + Send + Sync + 'static>(
        &mut self,
        type_id: ResourceTypeId,
        payload: T,
    ) -> ComponentResult<ResourceHandle> {
        let id = self.alloc_id()?;
        self.handles.insert(
            id,
            HandleEntry {
                type_id,
                rep: id,
                owned: true,
                num_lends: 0,
                lender_handle: None,
                host_payload: Some(Box::new(payload)),
            },
        );
        Ok(ResourceHandle::own(type_id, id, id))
    }

    /// Returns the underlying `rep` of a live handle (`canon resource.rep`), verifying `type_id`.
    pub fn rep(&self, type_id: ResourceTypeId, handle: u32) -> ComponentResult<u32> {
        let entry = self.get_checked(type_id, handle)?;
        Ok(entry.rep)
    }

    /// Returns the active borrow count (`num_lends`) on an owned handle.
    pub fn num_lends(&self, handle: u32) -> ComponentResult<u32> {
        let entry = self
            .handles
            .get(&handle)
            .ok_or_else(|| ComponentError::resource(format!("unknown resource handle {handle}")))?;
        Ok(entry.num_lends)
    }

    /// Returns `true` if `handle` is currently live in this table.
    pub fn contains(&self, handle: u32) -> bool {
        self.handles.contains_key(&handle)
    }

    /// Resolves `handle` (following any borrow link to its owning entry) and borrows its host payload `&T`.
    pub fn get_payload<T: Any + Send + Sync + 'static>(
        &self,
        type_id: ResourceTypeId,
        handle: u32,
    ) -> ComponentResult<&T> {
        let owner_id = self.resolve_owner_id(type_id, handle)?;
        let entry = self.handles.get(&owner_id).ok_or_else(|| {
            ComponentError::resource(format!("owning resource handle {owner_id} missing"))
        })?;
        let payload = entry.host_payload.as_deref().ok_or_else(|| {
            ComponentError::resource(format!("resource handle {handle} has no host payload"))
        })?;
        payload.downcast_ref::<T>().ok_or_else(|| {
            ComponentError::resource(format!(
                "resource handle {handle} host payload type mismatch"
            ))
        })
    }

    /// Resolves `handle` (following any borrow link to its owning entry) and mutably borrows its host payload `&mut T`.
    pub fn get_payload_mut<T: Any + Send + Sync + 'static>(
        &mut self,
        type_id: ResourceTypeId,
        handle: u32,
    ) -> ComponentResult<&mut T> {
        let owner_id = self.resolve_owner_id(type_id, handle)?;
        let entry = self.handles.get_mut(&owner_id).ok_or_else(|| {
            ComponentError::resource(format!("owning resource handle {owner_id} missing"))
        })?;
        let payload = entry.host_payload.as_deref_mut().ok_or_else(|| {
            ComponentError::resource(format!("resource handle {handle} has no host payload"))
        })?;
        payload.downcast_mut::<T>().ok_or_else(|| {
            ComponentError::resource(format!(
                "resource handle {handle} host payload type mismatch"
            ))
        })
    }

    /// Transfers ownership of `handle` (`own<R>`) to a fresh handle slot, invalidating `handle`.
    ///
    /// Moving ownership replaces one live handle with one live handle (zero net growth), so it
    /// remains capacity-neutral even when [`Self::live_count`] equals `max_handles`.
    ///
    /// Traps if `handle` is invalid, has the wrong `type_id`, is a borrow rather than owned,
    /// or currently has active borrows (`num_lends > 0`).
    pub fn transfer_own(
        &mut self,
        type_id: ResourceTypeId,
        handle: u32,
    ) -> ComponentResult<ResourceHandle> {
        {
            let entry = self.get_checked(type_id, handle)?;
            if !entry.owned {
                return Err(ComponentError::resource(format!(
                    "cannot transfer ownership of borrowed resource handle {handle}"
                )));
            }
            if entry.num_lends > 0 {
                return Err(ComponentError::resource(format!(
                    "cannot transfer resource handle {handle} while it has {} active borrow(s)",
                    entry.num_lends
                )));
            }
        }
        let new_id = self.alloc_id_inner(Some(handle), true)?;
        let entry = self.handles.remove(&handle).expect("checked above");
        let rep = entry.rep;
        self.handles.insert(new_id, entry);
        Ok(ResourceHandle::own(type_id, rep, new_id))
    }

    /// Reverts a previous [`Self::transfer_own`] (`old_handle -> new_handle`), restoring the entry
    /// back to `old_handle` if `new_handle` is still live and `old_handle` is unoccupied.
    ///
    /// Returns `true` if the entry was restored, or `false` if the table state no longer matches
    /// the recorded transfer.
    pub fn rollback_transfer_own(
        &mut self,
        type_id: ResourceTypeId,
        old_handle: u32,
        new_handle: u32,
    ) -> bool {
        if old_handle == 0 || self.handles.contains_key(&old_handle) {
            return false;
        }
        let matches = self
            .handles
            .get(&new_handle)
            .is_some_and(|e| e.type_id == type_id && e.owned && e.num_lends == 0);
        if !matches {
            return false;
        }
        if let Some(entry) = self.handles.remove(&new_handle) {
            self.handles.insert(old_handle, entry);
            return true;
        }
        false
    }

    /// Lends `handle` directly for the duration of a call without creating a new table slot.
    ///
    /// Increments the owning handle's `num_lends` and returns `(owner_handle_id, ResourceHandle)`.
    /// The caller MUST invoke [`Self::end_lend`] with `owner_handle_id` when the borrow ends.
    pub fn lend(
        &mut self,
        type_id: ResourceTypeId,
        handle: u32,
    ) -> ComponentResult<(u32, ResourceHandle)> {
        let owner_id = self.resolve_owner_id(type_id, handle)?;
        let rep = {
            let owner = self.handles.get_mut(&owner_id).ok_or_else(|| {
                ComponentError::resource(format!("owning handle {owner_id} missing"))
            })?;
            owner.num_lends = owner
                .num_lends
                .checked_add(1)
                .ok_or_else(|| ComponentError::resource("resource borrow counter overflow"))?;
            owner.rep
        };
        Ok((owner_id, ResourceHandle::borrow(type_id, rep, owner_id)))
    }

    /// Ends a direct lend previously started by [`Self::lend`], decrementing `num_lends`.
    pub fn end_lend(&mut self, owner_handle: u32) {
        if let Some(entry) = self.handles.get_mut(&owner_handle) {
            entry.num_lends = entry.num_lends.saturating_sub(1);
        }
    }

    /// Creates a new table-resident `borrow<R>` handle lent from `source_handle`.
    ///
    /// Increments the underlying owner's `num_lends` and returns the new borrow [`ResourceHandle`].
    pub fn create_borrow(
        &mut self,
        type_id: ResourceTypeId,
        source_handle: u32,
    ) -> ComponentResult<ResourceHandle> {
        let owner_id = self.resolve_owner_id(type_id, source_handle)?;
        let borrow_id = self.alloc_id()?;
        let rep = {
            let owner = self.handles.get_mut(&owner_id).ok_or_else(|| {
                ComponentError::resource(format!("owning handle {owner_id} missing"))
            })?;
            owner.num_lends = owner
                .num_lends
                .checked_add(1)
                .ok_or_else(|| ComponentError::resource("resource borrow counter overflow"))?;
            owner.rep
        };
        self.handles.insert(
            borrow_id,
            HandleEntry {
                type_id,
                rep,
                owned: false,
                num_lends: 0,
                lender_handle: Some(owner_id),
                host_payload: None,
            },
        );
        Ok(ResourceHandle::borrow(type_id, rep, borrow_id))
    }

    /// Drops `handle` (`canon resource.drop`), enforcing `num_lends == 0` for owned handles.
    ///
    /// - For a `borrow` handle: removes the handle and decrements its lender's `num_lends`.
    /// - For an `own` handle with `num_lends > 0`: returns a [`ComponentError`] trap without
    ///   removing the handle.
    /// - For an `own` handle with `num_lends == 0`: removes the handle and returns any
    ///   [`PendingDtor`] (host callback, guest destructor, or owned host payload) so the caller
    ///   can invoke/drop it **after** releasing the [`ResourceTable`] mutex.
    pub fn drop_handle(
        &mut self,
        type_id: ResourceTypeId,
        handle: u32,
    ) -> ComponentResult<Option<PendingDtor>> {
        let (owned, num_lends, lender) = {
            let entry = self.get_checked(type_id, handle)?;
            (entry.owned, entry.num_lends, entry.lender_handle)
        };
        if owned && num_lends > 0 {
            return Err(ComponentError::resource(format!(
                "cannot drop resource handle {handle}: still lent to {num_lends} active borrow(s)"
            )));
        }
        let entry = self.handles.remove(&handle).expect("checked above");
        if !owned {
            if let Some(owner_id) = lender {
                self.end_lend(owner_id);
            }
            return Ok(entry.host_payload.map(PendingDtor::Payload));
        }
        let dtor = self.types.get(&type_id).map(|m| m.dtor.clone());
        match dtor {
            Some(ResourceDestructor::Host(callback)) => {
                Ok(Some(PendingDtor::Host(PendingHostDtor {
                    callback,
                    rep: entry.rep,
                    host_payload: entry.host_payload,
                })))
            }
            Some(ResourceDestructor::Guest(func)) => {
                Ok(Some(PendingDtor::Guest(PendingGuestDtor {
                    func,
                    rep: entry.rep,
                })))
            }
            Some(ResourceDestructor::None) | None => {
                Ok(entry.host_payload.map(PendingDtor::Payload))
            }
        }
    }

    fn get_checked(&self, type_id: ResourceTypeId, handle: u32) -> ComponentResult<&HandleEntry> {
        let entry = self.handles.get(&handle).ok_or_else(|| {
            ComponentError::resource(format!("invalid or dropped resource handle {handle}"))
        })?;
        if entry.type_id != type_id {
            return Err(ComponentError::resource(format!(
                "resource handle {handle} has type {:?}, expected {:?}",
                entry.type_id, type_id
            )));
        }
        Ok(entry)
    }

    fn resolve_owner_id(&self, type_id: ResourceTypeId, handle: u32) -> ComponentResult<u32> {
        let entry = self.get_checked(type_id, handle)?;
        if entry.owned {
            Ok(handle)
        } else {
            entry.lender_handle.ok_or_else(|| {
                ComponentError::resource(format!("borrow handle {handle} has no lender"))
            })
        }
    }
}

/// Tracks all borrows lent during a single component function call so they are automatically
/// released when the call exits (including on error or trap).
#[derive(Default)]
pub struct CallBorrowScope {
    direct_lends: Vec<u32>,
    borrow_handles: Vec<(ResourceTypeId, u32)>,
}

impl CallBorrowScope {
    /// Creates an empty call borrow scope.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a direct lend (`owner_handle`) to be released when this scope exits.
    pub fn record_direct_lend(&mut self, owner_handle: u32) {
        self.direct_lends.push(owner_handle);
    }

    /// Records a table-allocated borrow handle to be auto-dropped if still live at call exit.
    pub fn record_borrow_handle(&mut self, type_id: ResourceTypeId, borrow_handle: u32) {
        self.borrow_handles.push((type_id, borrow_handle));
    }

    /// Returns `true` if no direct lends or borrow handles are tracked in this scope.
    pub fn is_empty(&self) -> bool {
        self.direct_lends.is_empty() && self.borrow_handles.is_empty()
    }

    /// Releases all tracked borrows against `table` and returns any deferred [`PendingDtor`]s
    /// to be invoked outside the [`ResourceTable`] lock.
    pub fn release_all(&mut self, table: &mut ResourceTable) -> Vec<PendingDtor> {
        let mut pending = Vec::new();
        for (type_id, bh) in self.borrow_handles.drain(..).rev() {
            if table.contains(bh)
                && let Ok(Some(dtor)) = table.drop_handle(type_id, bh)
            {
                pending.push(dtor);
            }
        }
        for owner in self.direct_lends.drain(..).rev() {
            table.end_lend(owner);
        }
        pending
    }
}

/// RAII guard that automatically releases a [`CallBorrowScope`] on a shared [`ResourceTable`]
/// when dropped at call exit.
pub struct ActiveCallScope {
    resources: Arc<Mutex<ResourceTable>>,
    scope: CallBorrowScope,
}

impl ActiveCallScope {
    /// Creates an active RAII borrow guard bound to `resources`.
    pub fn new(resources: Arc<Mutex<ResourceTable>>) -> Self {
        Self {
            resources,
            scope: CallBorrowScope::new(),
        }
    }

    /// Mutable access to the inner [`CallBorrowScope`] while lowering or lifting arguments.
    pub fn scope_mut(&mut self) -> &mut CallBorrowScope {
        &mut self.scope
    }

    /// Explicitly releases all tracked borrows immediately, running any deferred host
    /// destructors after releasing the [`ResourceTable`] lock.
    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if self.scope.is_empty() {
            return;
        }
        let pending = if let Ok(mut guard) = self.resources.lock() {
            self.scope.release_all(&mut guard)
        } else {
            Vec::new()
        };
        for dtor in pending {
            let _ = dtor.invoke_host_or_into_guest();
        }
    }
}

impl Drop for ActiveCallScope {
    fn drop(&mut self) {
        self.release_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ComponentErrorKind;

    #[test]
    fn transfer_own_is_capacity_neutral_at_max_handles() {
        let ty = fresh_resource_type_id();
        let mut table = ResourceTable::new(1);
        table.register_type(ty, Some("fd".into()), false, ResourceDestructor::None);

        let h1 = table.new_host_own(ty, "payload-1".to_owned()).unwrap();
        assert_eq!(table.live_count(), 1);

        // Table is at exact capacity: allocating a new handle must fail with Limit.
        let overflow = table.new_own(ty, 99).unwrap_err();
        assert_eq!(overflow.kind, ComponentErrorKind::LimitExceeded);

        // Transferring ownership of the sole handle is capacity-neutral and must succeed.
        let h2 = table.transfer_own(ty, h1.table_id).unwrap();
        assert_ne!(h2.table_id, h1.table_id);
        assert_eq!(h2.rep, h1.rep);
        assert_eq!(table.live_count(), 1);
        assert!(!table.contains(h1.table_id));
        assert!(table.contains(h2.table_id));
        assert_eq!(
            table.get_payload::<String>(ty, h2.table_id).unwrap(),
            "payload-1"
        );

        // A second consecutive transfer at capacity also succeeds, and drop frees the slot.
        let h3 = table.transfer_own(ty, h2.table_id).unwrap();
        assert_ne!(h3.table_id, h2.table_id);
        assert_eq!(table.live_count(), 1);
        let pending = table.drop_handle(ty, h3.table_id).unwrap();
        assert!(pending.is_some());
        assert_eq!(table.live_count(), 0);
    }

    #[test]
    fn rollback_transfer_own_restores_original_handle() {
        let ty = fresh_resource_type_id();
        let mut table = ResourceTable::new(1);
        table.register_type(ty, Some("res".into()), true, ResourceDestructor::None);

        let h1 = table.new_host_own(ty, 42u32).unwrap();
        let h2 = table.transfer_own(ty, h1.table_id).unwrap();
        assert!(!table.contains(h1.table_id));
        assert!(table.contains(h2.table_id));

        assert!(table.rollback_transfer_own(ty, h1.table_id, h2.table_id));
        assert!(table.contains(h1.table_id));
        assert!(!table.contains(h2.table_id));
        assert_eq!(table.live_count(), 1);
        assert_eq!(*table.get_payload::<u32>(ty, h1.table_id).unwrap(), 42);
    }
}
