//! Component Model Async (WASI `0.3` preview) deterministic handle table, waitable sets,
//! futures, streams, subtasks, error contexts, per-instance handle namespaces, per-task return
//! stacks, and Canonical ABI result-code packing helpers.
//!
//! Designed with `#![forbid(unsafe_code)]`, zero external dependencies, and strict handle and
//! buffer limits so it can be shared directly by both the interpreter component runtime
//! (`wtime-component`) and native AOT component runtimes (`wtime-component-host`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::task::Waker;

use crate::types::{ComponentError, ComponentResult, ValType};
use crate::value::ComponentVal;

/// Default maximum total live handles across futures, streams, waitable sets, subtasks, and
/// error contexts in an [`AsyncStateTable`].
pub const DEFAULT_MAX_ASYNC_HANDLES: usize = 65_536;

/// Default maximum total buffered items across all futures and streams in an [`AsyncStateTable`].
pub const DEFAULT_MAX_ASYNC_BUFFERED_ITEMS: usize = 65_536;

/// Default maximum UTF-8 byte length of an `error-context` debug message (`64 KiB`).
pub const DEFAULT_MAX_ERROR_CONTEXT_BYTES: usize = 64 * 1024;

/// Reserved instance ID representing host-owned async handles (`0`).
pub const HOST_ASYNC_INSTANCE_ID: u64 = 0;

/// Maximum nested active async task frames per component instance.
const MAX_TASK_STACK_DEPTH: usize = 256;

/// Event discriminant returned by `waitable-set.wait` and `waitable-set.poll` per Component Model
/// Async.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum AsyncEventCode {
    /// No event ready (`0`, returned by `waitable-set.poll`).
    None = 0,
    /// Subtask state transition (`1`).
    Subtask = 1,
    /// Stream read completion, cancellation, or peer drop (`2`).
    StreamRead = 2,
    /// Stream write completion, cancellation, or peer drop (`3`).
    StreamWrite = 3,
    /// Future read completion, cancellation, or peer drop (`4`).
    FutureRead = 4,
    /// Future write completion, cancellation, or peer drop (`5`).
    FutureWrite = 5,
    /// Active task cancellation notification (`6`).
    TaskCancelled = 6,
}

impl AsyncEventCode {
    /// Decodes a raw `u32` event code into an [`AsyncEventCode`].
    pub const fn from_u32(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::None),
            1 => Some(Self::Subtask),
            2 => Some(Self::StreamRead),
            3 => Some(Self::StreamWrite),
            4 => Some(Self::FutureRead),
            5 => Some(Self::FutureWrite),
            6 => Some(Self::TaskCancelled),
            _ => None,
        }
    }

    /// Returns the numeric Component Model Async discriminant for this event code.
    pub const fn as_u32(self) -> u32 {
        self as u32
    }
}

/// Packing and unpacking helpers for Component Model Async stream/future return codes.
///
/// Per the Component Model Async specification:
/// - `BLOCKED` is `0xffff_ffff` (operation did not immediately complete and is now pending).
/// - Non-blocked codes pack `(count << 4) | status`, where `status` is one of `COMPLETED` (`0`),
///   `DROPPED` (`1`), or `CANCELLED` (`2`), and `count` fits in 28 bits (`0..=0x0fff_ffff`).
pub struct AsyncResultCode;

impl AsyncResultCode {
    /// Operation could not complete immediately and is pending (`0xffff_ffff`).
    pub const BLOCKED: u32 = 0xffff_ffff;
    /// Operation completed (`0`).
    pub const COMPLETED: u32 = 0;
    /// Peer handle was dropped before completion / EOF reached (`1`).
    pub const DROPPED: u32 = 1;
    /// Operation was explicitly cancelled (`2`).
    pub const CANCELLED: u32 = 2;
    /// Maximum 28-bit item count representable in a packed result code (`2^28 - 1`).
    pub const MAX_COUNT: u32 = 0x0fff_ffff;

    /// Packs `(count << 4) | status`, returning a Canonical ABI error if `count > MAX_COUNT` or
    /// `status > 0xf`.
    pub fn pack(count: u32, status: u32) -> ComponentResult<u32> {
        if status > 0x0f {
            return Err(ComponentError::canon(format!(
                "async result status 0x{status:x} exceeds 4-bit field"
            )));
        }
        if count > Self::MAX_COUNT {
            return Err(ComponentError::canon(format!(
                "async result count {count} exceeds 28-bit maximum {}",
                Self::MAX_COUNT
            )));
        }
        let packed = (count << 4) | status;
        if packed == Self::BLOCKED {
            return Err(ComponentError::canon(
                "packed async result code collides with BLOCKED sentinel",
            ));
        }
        Ok(packed)
    }

    /// Packs a `COMPLETED` result code with item count `count`.
    pub fn completed(count: u32) -> ComponentResult<u32> {
        Self::pack(count, Self::COMPLETED)
    }

    /// Packs a `DROPPED` result code with item count `count`.
    pub fn dropped(count: u32) -> ComponentResult<u32> {
        Self::pack(count, Self::DROPPED)
    }

    /// Packs a `CANCELLED` result code with item count `count`.
    pub fn cancelled(count: u32) -> ComponentResult<u32> {
        Self::pack(count, Self::CANCELLED)
    }

    /// Returns `true` if `code` is [`Self::BLOCKED`].
    #[inline]
    pub const fn is_blocked(code: u32) -> bool {
        code == Self::BLOCKED
    }

    /// Extracts the low 4-bit status code (`COMPLETED`, `DROPPED`, or `CANCELLED`).
    #[inline]
    pub const fn status(code: u32) -> u32 {
        code & 0x0f
    }

    /// Extracts the upper 28-bit transferred item count.
    #[inline]
    pub const fn count(code: u32) -> u32 {
        code >> 4
    }
}

/// Lifecycle state of a Component Model Async subtask (`subtask.*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum SubtaskState {
    /// Subtask has been created but callee has not yet begun executing (`0`).
    Starting = 0,
    /// Subtask callee has started executing (`1`).
    Started = 1,
    /// Subtask has returned its result (`2`).
    Returned = 2,
    /// Subtask was cancelled before starting (`3`).
    StartCancelled = 3,
    /// Subtask was cancelled after starting (`4`).
    ReturnCancelled = 4,
}

impl SubtaskState {
    /// Decodes a raw `u32` into a [`SubtaskState`].
    pub const fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::Starting),
            1 => Some(Self::Started),
            2 => Some(Self::Returned),
            3 => Some(Self::StartCancelled),
            4 => Some(Self::ReturnCancelled),
            _ => None,
        }
    }

    /// Returns `true` if the subtask has reached a terminal state and may be dropped.
    pub const fn is_resolved(self) -> bool {
        matches!(
            self,
            Self::Returned | Self::StartCancelled | Self::ReturnCancelled
        )
    }
}

/// Event dequeued from a waitable set via `waitable-set.poll` or `waitable-set.wait`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WaitableEvent {
    /// Event category discriminant (`0..=6`).
    pub code: AsyncEventCode,
    /// Waitable handle that produced this event (or `0` for `None`/`TaskCancelled`).
    pub waitable: u32,
    /// Packed event payload (stream/future result code or [`SubtaskState`]).
    pub payload: u32,
}

/// Pre-lift capacity plan computed before lifting elements from guest memory in `stream.write`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamWritePlan {
    /// Readable peer has already been dropped; do not lift any items (`AsyncResultCode::DROPPED`).
    Dropped,
    /// Up to `count` items can be accepted immediately without blocking.
    Immediate(usize),
    /// Channel capacity is currently full; lift `count` (`>= 1`) item(s) to stage as a pending write.
    Block(usize),
}

/// Pre-lift state check computed before lifting a payload from guest memory in `future.write`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FutureWritePlan {
    /// Readable peer has already been dropped; do not lift the value (`AsyncResultCode::DROPPED`).
    Dropped,
    /// Future is ready to accept a value.
    Ready,
}

/// Rollback journal recording async handle transfers (`future`, `stream`, `error-context`)
/// performed during multi-argument lifting/lowering or batched `stream.write`.
#[derive(Clone, Debug, Default)]
pub struct AsyncTransferJournal {
    entries: Vec<AsyncTransferEntry>,
}

#[derive(Clone, Copy, Debug)]
enum AsyncTransferEntry {
    Future {
        from_inst: u64,
        to_inst: u64,
        old_handle: u32,
        new_handle: u32,
    },
    Stream {
        from_inst: u64,
        to_inst: u64,
        old_handle: u32,
        new_handle: u32,
    },
    ErrorContext {
        to_inst: u64,
        new_handle: u32,
    },
}

impl AsyncTransferJournal {
    /// Creates an empty rollback journal.
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Returns `true` if no transfers have been recorded.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Records a moved `future` readable handle so it can be restored on failure.
    pub fn record_future(
        &mut self,
        from_inst: u64,
        to_inst: u64,
        old_handle: u32,
        new_handle: u32,
    ) {
        self.entries.push(AsyncTransferEntry::Future {
            from_inst,
            to_inst,
            old_handle,
            new_handle,
        });
    }

    /// Records a moved `stream` readable handle so it can be restored on failure.
    pub fn record_stream(
        &mut self,
        from_inst: u64,
        to_inst: u64,
        old_handle: u32,
        new_handle: u32,
    ) {
        self.entries.push(AsyncTransferEntry::Stream {
            from_inst,
            to_inst,
            old_handle,
            new_handle,
        });
    }

    /// Records a cloned `error-context` handle in `to_inst` so it can be dropped on failure.
    pub fn record_error_context(&mut self, to_inst: u64, new_handle: u32) {
        self.entries.push(AsyncTransferEntry::ErrorContext {
            to_inst,
            new_handle,
        });
    }

    /// Appends all entries from `other` into this journal.
    pub fn extend_from(&mut self, mut other: Self) {
        self.entries.append(&mut other.entries);
    }

    /// Commits all recorded transfers, clearing the journal without rolling back.
    pub fn commit(&mut self) {
        self.entries.clear();
    }

    /// Rolls back all recorded async handle transfers in reverse order.
    pub fn rollback(&mut self, table: &mut AsyncStateTable) {
        while let Some(entry) = self.entries.pop() {
            match entry {
                AsyncTransferEntry::Future {
                    from_inst,
                    to_inst,
                    old_handle,
                    new_handle,
                } => table.rollback_future_transfer(from_inst, to_inst, old_handle, new_handle),
                AsyncTransferEntry::Stream {
                    from_inst,
                    to_inst,
                    old_handle,
                    new_handle,
                } => table.rollback_stream_transfer(from_inst, to_inst, old_handle, new_handle),
                AsyncTransferEntry::ErrorContext {
                    to_inst,
                    new_handle,
                } => table.rollback_error_context_clone(to_inst, new_handle),
            }
        }
    }
}

/// Packs `(readable, writable)` handles into the `i64`/`u64` return value of `stream.new` /
/// `future.new` (`readable` in low 32 bits, `writable` in high 32 bits).
#[inline]
pub const fn pack_handle_pair(readable: u32, writable: u32) -> u64 {
    ((writable as u64) << 32) | (readable as u64)
}

/// Unpacks `(readable, writable)` handles from the packed `u64` returned by `stream.new` /
/// `future.new`.
#[inline]
pub const fn unpack_handle_pair(packed: u64) -> (u32, u32) {
    (packed as u32, (packed >> 32) as u32)
}

// -----------------------------------------------------------------------------
// Internal Handle & State Machine Structures
// -----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HandleEntry {
    FutureReadable { channel_id: u32 },
    FutureWritable { channel_id: u32 },
    StreamReadable { channel_id: u32 },
    StreamWritable { channel_id: u32 },
    WaitableSet,
    Subtask,
    ErrorContext { id: u32 },
}

#[derive(Clone, Debug, Default)]
struct WaitableMeta {
    joined_set: Option<u32>,
    pending_event: Option<WaitableEvent>,
}

#[derive(Clone, Debug)]
enum FutureState {
    Empty,
    ValueReady(Option<ComponentVal>),
    PendingWrite(Option<ComponentVal>),
    PendingRead,
    DeliveredToReader(Option<ComponentVal>),
    Completed,
    WritableDropped,
}

type StreamDropItemsCallback = Arc<dyn Fn(Vec<ComponentVal>) + Send + Sync>;

#[derive(Clone)]
struct StreamDropItemsHook(StreamDropItemsCallback);

impl std::fmt::Debug for StreamDropItemsHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StreamDropItemsHook(..)")
    }
}

#[derive(Clone, Debug)]
struct FutureChannel {
    elem_ty: Option<Arc<ValType>>,
    readable: Option<(u64, u32)>,
    writable: Option<(u64, u32)>,
    state: FutureState,
    reserved_slot: bool,
}

/// Return value of [`AsyncStateTable::stream_drop_readable_with_items_in`]:
/// `(blocked_writer_handle, undelivered_buffered_items)`.
pub type StreamDropReadableOutcome = (Option<(u64, u32)>, Vec<ComponentVal>);

#[derive(Clone, Debug)]
enum StreamStorage {
    Values {
        buffer: VecDeque<ComponentVal>,
        delivered_read: Vec<ComponentVal>,
        pending_write: Option<Vec<ComponentVal>>,
    },
    Bytes {
        buffer: VecDeque<u8>,
        delivered_read: Vec<u8>,
        pending_write: Option<Vec<u8>>,
    },
}

impl StreamStorage {
    fn for_elem_ty(elem_ty: Option<&ValType>) -> Self {
        if matches!(elem_ty, Some(ValType::U8)) {
            Self::Bytes {
                buffer: VecDeque::new(),
                delivered_read: Vec::new(),
                pending_write: None,
            }
        } else {
            Self::Values {
                buffer: VecDeque::new(),
                delivered_read: Vec::new(),
                pending_write: None,
            }
        }
    }

    fn buffer_len(&self) -> usize {
        match self {
            Self::Values { buffer, .. } => buffer.len(),
            Self::Bytes { buffer, .. } => buffer.len(),
        }
    }

    fn buffer_is_empty(&self) -> bool {
        self.buffer_len() == 0
    }

    fn delivered_len(&self) -> usize {
        match self {
            Self::Values { delivered_read, .. } => delivered_read.len(),
            Self::Bytes { delivered_read, .. } => delivered_read.len(),
        }
    }

    fn has_pending_write(&self) -> bool {
        match self {
            Self::Values { pending_write, .. } => pending_write.is_some(),
            Self::Bytes { pending_write, .. } => pending_write.is_some(),
        }
    }
}

#[derive(Clone, Debug)]
struct StreamChannel {
    elem_ty: Option<Arc<ValType>>,
    readable: Option<(u64, u32)>,
    writable: Option<(u64, u32)>,
    capacity: usize,
    storage: StreamStorage,
    pending_read_max: Option<usize>,
    on_readable_drop: Option<StreamDropItemsHook>,
}

#[derive(Clone, Debug, Default)]
struct WaitableSetEntry {
    members: BTreeSet<u32>,
    events: VecDeque<WaitableEvent>,
    wakers: Vec<(u64, Waker)>,
}

#[derive(Clone, Debug)]
struct SubtaskEntry {
    state: SubtaskState,
    result: Option<ComponentVal>,
}

#[derive(Clone, Debug)]
struct ErrorContextEntry {
    msg: String,
    refcount: usize,
}

#[derive(Clone, Debug)]
struct AsyncTaskFrame {
    expected_result: Option<Arc<ValType>>,
    resolved: bool,
    cancelled: bool,
    returned: Option<Option<ComponentVal>>,
    context_slots: [u32; 2],
}

const FAST_HANDLE_SLAB_CAP: usize = 128;

/// Dense 2-tier `u32 -> V` table: O(1) flat `Vec<Option<V>>` indexing for low handle/channel IDs
/// (`< 128`, covering virtually all per-request WASI P3 workloads with zero BTree node allocations)
/// with bounded `BTreeMap<u32, V>` overflow for long-lived high-churn stores.
#[derive(Clone, Debug)]
struct FastHandleMap<V> {
    slab: Vec<Option<V>>,
    overflow: BTreeMap<u32, V>,
    len: usize,
}

impl<V> Default for FastHandleMap<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V> FastHandleMap<V> {
    #[inline]
    fn new() -> Self {
        Self {
            slab: Vec::new(),
            overflow: BTreeMap::new(),
            len: 0,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn get(&self, key: &u32) -> Option<&V> {
        let k = *key as usize;
        if k < FAST_HANDLE_SLAB_CAP {
            self.slab.get(k).and_then(Option::as_ref)
        } else {
            self.overflow.get(key)
        }
    }

    #[inline]
    fn get_mut(&mut self, key: &u32) -> Option<&mut V> {
        let k = *key as usize;
        if k < FAST_HANDLE_SLAB_CAP {
            self.slab.get_mut(k).and_then(Option::as_mut)
        } else {
            self.overflow.get_mut(key)
        }
    }

    #[inline]
    fn contains_key(&self, key: &u32) -> bool {
        self.get(key).is_some()
    }

    #[inline]
    fn insert(&mut self, key: u32, val: V) -> Option<V> {
        let k = key as usize;
        if k < FAST_HANDLE_SLAB_CAP {
            if k >= self.slab.len() {
                self.slab.resize_with(k + 1, || None);
            }
            let prev = self.slab[k].replace(val);
            if prev.is_none() {
                self.len += 1;
            }
            prev
        } else {
            let prev = self.overflow.insert(key, val);
            if prev.is_none() {
                self.len += 1;
            }
            prev
        }
    }

    #[inline]
    fn remove(&mut self, key: &u32) -> Option<V> {
        let k = *key as usize;
        let removed = if k < FAST_HANDLE_SLAB_CAP {
            self.slab.get_mut(k).and_then(Option::take)
        } else {
            self.overflow.remove(key)
        };
        if removed.is_some() {
            self.len -= 1;
        }
        removed
    }
}

#[derive(Clone, Debug)]
struct InstanceAsyncState {
    next_handle: u32,
    handles: FastHandleMap<HandleEntry>,
    waitables: FastHandleMap<WaitableMeta>,
    waitable_sets: FastHandleMap<WaitableSetEntry>,
    subtasks: FastHandleMap<SubtaskEntry>,
    backpressure_count: u32,
    task_stack: Vec<AsyncTaskFrame>,
    sync_context_slots: [u32; 2],
}

impl Default for InstanceAsyncState {
    fn default() -> Self {
        Self {
            next_handle: 1,
            handles: FastHandleMap::new(),
            waitables: FastHandleMap::new(),
            waitable_sets: FastHandleMap::new(),
            subtasks: FastHandleMap::new(),
            backpressure_count: 0,
            task_stack: Vec::new(),
            sync_context_slots: [0; 2],
        }
    }
}

/// Deterministic, bounded state table backing Component Model Async (`0.3` preview) handles:
/// futures, streams, waitable sets, subtasks, error contexts, backpressure, per-instance handle
/// namespaces, and per-task return stacks.
#[derive(Clone, Debug)]
pub struct AsyncStateTable {
    max_handles: usize,
    max_buffered_items: usize,
    max_debug_message_bytes: usize,
    next_instance_id: u64,
    root_instance_id: u64,
    next_channel: u32,
    next_error_context: u32,
    next_waker_id: u64,
    live_handles: usize,
    buffered_items: usize,

    instances: BTreeMap<u64, InstanceAsyncState>,
    futures: FastHandleMap<FutureChannel>,
    streams: FastHandleMap<StreamChannel>,
    error_contexts: FastHandleMap<ErrorContextEntry>,
    buffer_wakers: Vec<(u64, Waker)>,

    legacy_task_return: Option<Option<ComponentVal>>,
}

impl Default for AsyncStateTable {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_ASYNC_HANDLES, DEFAULT_MAX_ASYNC_BUFFERED_ITEMS)
    }
}

impl AsyncStateTable {
    /// Creates an empty [`AsyncStateTable`] enforcing `max_handles` and `max_buffered_items`.
    pub fn new(max_handles: usize, max_buffered_items: usize) -> Self {
        let mut instances = BTreeMap::new();
        instances.insert(HOST_ASYNC_INSTANCE_ID, InstanceAsyncState::default());
        Self {
            max_handles,
            max_buffered_items,
            max_debug_message_bytes: DEFAULT_MAX_ERROR_CONTEXT_BYTES,
            next_instance_id: 1,
            root_instance_id: HOST_ASYNC_INSTANCE_ID,
            next_channel: 1,
            next_error_context: 1,
            next_waker_id: 1,
            live_handles: 0,
            buffered_items: 0,
            instances,
            futures: FastHandleMap::new(),
            streams: FastHandleMap::new(),
            error_contexts: FastHandleMap::new(),
            buffer_wakers: Vec::new(),
            legacy_task_return: None,
        }
    }

    /// Overrides the maximum byte length allowed for `error-context.new` debug messages.
    pub fn with_max_debug_message_bytes(mut self, max_bytes: usize) -> Self {
        self.max_debug_message_bytes = max_bytes;
        self
    }

    /// Allocates a fresh isolated per-instance async handle namespace ID.
    pub fn new_instance(&mut self) -> u64 {
        let id = self.next_instance_id;
        self.next_instance_id = self.next_instance_id.saturating_add(1);
        self.instances.insert(id, InstanceAsyncState::default());
        id
    }

    /// Sets the root component instance ID queried by convenience helpers such as
    /// [`Self::backpressure`].
    pub fn set_root_instance(&mut self, instance_id: u64) {
        self.instances.entry(instance_id).or_default();
        self.root_instance_id = instance_id;
    }

    /// Returns the root component instance ID.
    pub const fn root_instance_id(&self) -> u64 {
        self.root_instance_id
    }

    /// Returns the total number of currently live handles across all instances in this table.
    pub const fn live_handles(&self) -> usize {
        self.live_handles
    }

    /// Returns the total number of currently live handles belonging to `instance_id`.
    pub fn live_handles_in(&self, instance_id: u64) -> usize {
        self.instances
            .get(&instance_id)
            .map_or(0, |inst| inst.handles.len())
    }

    /// Returns the total number of currently buffered items across all futures and streams.
    pub const fn buffered_items(&self) -> usize {
        self.buffered_items
    }

    /// Returns the configured maximum number of live handles.
    pub const fn max_handles(&self) -> usize {
        self.max_handles
    }

    /// Returns the configured maximum number of buffered items.
    pub const fn max_buffered_items(&self) -> usize {
        self.max_buffered_items
    }

    // -------------------------------------------------------------------------
    // Backpressure (`backpressure.inc` / `backpressure.dec`)
    // -------------------------------------------------------------------------

    /// Increments the backpressure counter of `instance_id` (`backpressure.inc`).
    pub fn backpressure_inc_in(&mut self, instance_id: u64) -> ComponentResult<()> {
        let inst = self.instance_mut(instance_id)?;
        inst.backpressure_count = inst
            .backpressure_count
            .checked_add(1)
            .ok_or_else(|| ComponentError::canon("backpressure counter overflow"))?;
        Ok(())
    }

    /// Decrements the backpressure counter of `instance_id` (`backpressure.dec`), trapping on
    /// underflow.
    pub fn backpressure_dec_in(&mut self, instance_id: u64) -> ComponentResult<()> {
        let inst = self.instance_mut(instance_id)?;
        inst.backpressure_count = inst
            .backpressure_count
            .checked_sub(1)
            .ok_or_else(|| ComponentError::canon("backpressure counter underflow"))?;
        Ok(())
    }

    /// Returns the backpressure counter for `instance_id`.
    pub fn backpressure_count_in(&self, instance_id: u64) -> u32 {
        self.instances
            .get(&instance_id)
            .map_or(0, |inst| inst.backpressure_count)
    }

    /// Increments the root instance's backpressure counter.
    pub fn backpressure_inc(&mut self) -> ComponentResult<()> {
        self.backpressure_inc_in(self.root_instance_id)
    }

    /// Decrements the root instance's backpressure counter.
    pub fn backpressure_dec(&mut self) -> ComponentResult<()> {
        self.backpressure_dec_in(self.root_instance_id)
    }

    /// Returns the root instance's backpressure counter.
    pub fn backpressure_count(&self) -> u32 {
        self.backpressure_count_in(self.root_instance_id)
    }

    /// Sets the root instance's backpressure counter to `1` (`true`) or `0` (`false`).
    pub fn set_backpressure(&mut self, enabled: bool) {
        let root = self.root_instance_id;
        if let Some(inst) = self.instances.get_mut(&root) {
            inst.backpressure_count = u32::from(enabled);
        }
    }

    /// Returns `true` if the root instance's backpressure counter is non-zero.
    pub fn backpressure(&self) -> bool {
        self.backpressure_count() > 0
    }

    // -------------------------------------------------------------------------
    // Per-Task Return Stack & Task-Local Context (`task.return`, `task.cancel`, `context.*`)
    // -------------------------------------------------------------------------

    /// Pushes a new active async task invocation frame onto `instance_id`'s task stack.
    pub fn push_task_frame_in(
        &mut self,
        instance_id: u64,
        expected_result: Option<ValType>,
    ) -> ComponentResult<usize> {
        self.push_task_frame_arc_in(instance_id, expected_result.map(Arc::new))
    }

    /// Pushes a new active async task frame with a shared [`Arc<ValType>`] expected result,
    /// avoiding deep type clones and enabling pointer-equality fast paths in [`Self::task_return_in`].
    pub fn push_task_frame_arc_in(
        &mut self,
        instance_id: u64,
        expected_result: Option<Arc<ValType>>,
    ) -> ComponentResult<usize> {
        let inst = self.instance_mut(instance_id)?;
        if inst.task_stack.len() >= MAX_TASK_STACK_DEPTH {
            return Err(ComponentError::limit(format!(
                "async task nesting depth limit {MAX_TASK_STACK_DEPTH} exceeded"
            )));
        }
        inst.task_stack.push(AsyncTaskFrame {
            expected_result,
            resolved: false,
            cancelled: false,
            returned: None,
            context_slots: [0; 2],
        });
        Ok(inst.task_stack.len())
    }

    /// Delivers `value` for the active async task frame in `instance_id` (`canon task.return`).
    ///
    /// Rejects calling `task.return` outside an active async task, calling it more than once for
    /// the same task, or supplying a declared result type / runtime value incompatible with the
    /// active task's expected signature.
    pub fn task_return_in(
        &mut self,
        instance_id: u64,
        declared_result: Option<&ValType>,
        value: Option<ComponentVal>,
    ) -> ComponentResult<()> {
        let inst = self.instance_mut(instance_id)?;
        let frame = inst.task_stack.last_mut().ok_or_else(|| {
            ComponentError::canon("canon task.return called with no active async task")
        })?;
        if frame.resolved {
            return Err(ComponentError::canon(
                "canon task.return called more than once for the active async task",
            ));
        }
        if !opt_val_types_compatible(declared_result, frame.expected_result.as_deref()) {
            return Err(ComponentError::canon(format!(
                "canon task.return result type {:?} does not match active async task signature {:?}",
                declared_result, frame.expected_result
            )));
        }
        validate_opt_val_against_type(value.as_ref(), frame.expected_result.as_deref())?;
        frame.resolved = true;
        frame.returned = Some(value);
        Ok(())
    }

    /// Marks the active async task frame in `instance_id` as cancelled (`canon task.cancel`).
    pub fn task_cancel_in(&mut self, instance_id: u64) -> ComponentResult<()> {
        let inst = self.instance_mut(instance_id)?;
        let frame = inst.task_stack.last_mut().ok_or_else(|| {
            ComponentError::canon("canon task.cancel called with no active async task")
        })?;
        if frame.resolved {
            return Err(ComponentError::canon(
                "canon task.cancel called after task already returned or cancelled",
            ));
        }
        frame.resolved = true;
        frame.cancelled = true;
        Ok(())
    }

    /// Pops and validates the active async task frame on normal exit from an async lifted function.
    ///
    /// Rejects returning without calling `task.return` (even for void async lifts) and propagates
    /// cancellation if `task.cancel` was invoked.
    pub fn pop_task_frame_in(&mut self, instance_id: u64) -> ComponentResult<Option<ComponentVal>> {
        let inst = self.instance_mut(instance_id)?;
        let frame = inst.task_stack.pop().ok_or_else(|| {
            ComponentError::canon("async task stack underflow on task completion")
        })?;
        if !frame.resolved {
            return Err(ComponentError::canon(
                "async lifted function exited without calling task.return or task.cancel",
            ));
        }
        if frame.cancelled {
            return Err(ComponentError::canon(
                "async lifted task was cancelled via task.cancel",
            ));
        }
        Ok(frame.returned.unwrap_or(None))
    }

    /// Unconditionally discards the top async task frame for `instance_id` during error unwind.
    pub fn discard_task_frame_in(&mut self, instance_id: u64) {
        if let Some(inst) = self.instances.get_mut(&instance_id) {
            let _ = inst.task_stack.pop();
        }
    }

    /// Returns the current number of active async task frames in `instance_id`.
    pub fn active_task_depth_in(&self, instance_id: u64) -> usize {
        self.instances
            .get(&instance_id)
            .map_or(0, |inst| inst.task_stack.len())
    }

    /// Peeks the value already delivered via `canon task.return` for the outermost active async
    /// task frame (`task_stack[0]`) in `instance_id`, if it has returned and was not cancelled.
    pub fn peek_root_task_returned_in(&self, instance_id: u64) -> Option<Option<&ComponentVal>> {
        let inst = self.instances.get(&instance_id)?;
        let frame = inst.task_stack.first()?;
        if frame.resolved && !frame.cancelled {
            frame.returned.as_ref().map(|opt| opt.as_ref())
        } else {
            None
        }
    }

    /// Reads task-local storage slot `slot` (`0` or `1`) in `instance_id` (`canon context.get`).
    pub fn context_get_in(&self, instance_id: u64, slot: u32) -> ComponentResult<u32> {
        let idx = usize::try_from(slot)
            .ok()
            .filter(|&i| i < 2)
            .ok_or_else(|| {
                ComponentError::canon(format!("invalid context.get slot index {slot}"))
            })?;
        let inst = self.instance(instance_id)?;
        if let Some(frame) = inst.task_stack.last() {
            Ok(frame.context_slots[idx])
        } else {
            Ok(inst.sync_context_slots[idx])
        }
    }

    /// Writes task-local storage slot `slot` (`0` or `1`) in `instance_id` (`canon context.set`).
    pub fn context_set_in(
        &mut self,
        instance_id: u64,
        slot: u32,
        value: u32,
    ) -> ComponentResult<()> {
        let idx = usize::try_from(slot)
            .ok()
            .filter(|&i| i < 2)
            .ok_or_else(|| {
                ComponentError::canon(format!("invalid context.set slot index {slot}"))
            })?;
        let inst = self.instance_mut(instance_id)?;
        if let Some(frame) = inst.task_stack.last_mut() {
            frame.context_slots[idx] = value;
        } else {
            inst.sync_context_slots[idx] = value;
        }
        Ok(())
    }

    /// Records a standalone task return value (convenience helper for unit tests).
    pub fn set_task_return(&mut self, value: Option<ComponentVal>) {
        self.legacy_task_return = Some(value);
    }

    /// Takes a standalone task return value recorded by [`Self::set_task_return`].
    pub fn take_task_return(&mut self) -> Option<Option<ComponentVal>> {
        self.legacy_task_return.take()
    }

    // -------------------------------------------------------------------------
    // Internal Handle & Event Delivery Helpers
    // -------------------------------------------------------------------------

    fn instance(&self, instance_id: u64) -> ComponentResult<&InstanceAsyncState> {
        self.instances.get(&instance_id).ok_or_else(|| {
            ComponentError::resource(format!("unknown async instance id {instance_id}"))
        })
    }

    fn instance_mut(&mut self, instance_id: u64) -> ComponentResult<&mut InstanceAsyncState> {
        self.instances.get_mut(&instance_id).ok_or_else(|| {
            ComponentError::resource(format!("unknown async instance id {instance_id}"))
        })
    }

    fn ensure_handle_capacity(&self, needed: usize) -> ComponentResult<()> {
        if self.live_handles.saturating_add(needed) > self.max_handles {
            return Err(ComponentError::limit(format!(
                "async handle limit {} exceeded (live {}, requesting {needed})",
                self.max_handles, self.live_handles
            )));
        }
        Ok(())
    }

    fn alloc_handle_in(
        &mut self,
        instance_id: u64,
        entry: HandleEntry,
        is_waitable: bool,
    ) -> ComponentResult<u32> {
        self.ensure_handle_capacity(1)?;
        let inst = self.instance_mut(instance_id)?;
        let handle = inst.next_handle;
        inst.next_handle = inst
            .next_handle
            .checked_add(1)
            .ok_or_else(|| ComponentError::limit("async handle ID space exhausted"))?;
        inst.handles.insert(handle, entry);
        if is_waitable {
            inst.waitables.insert(handle, WaitableMeta::default());
        }
        self.live_handles += 1;
        Ok(handle)
    }

    fn insert_exact_handle_in(
        &mut self,
        instance_id: u64,
        handle: u32,
        entry: HandleEntry,
        waitable_meta: Option<WaitableMeta>,
    ) {
        let inst = self.instances.entry(instance_id).or_default();
        if inst.handles.insert(handle, entry).is_none() {
            self.live_handles += 1;
        }
        if let Some(meta) = waitable_meta {
            inst.waitables.insert(handle, meta);
        }
    }

    fn remove_handle_in(&mut self, instance_id: u64, handle: u32) -> Option<HandleEntry> {
        let inst = self.instances.get_mut(&instance_id)?;
        let removed = inst.handles.remove(&handle);
        if removed.is_some() {
            self.live_handles = self.live_handles.saturating_sub(1);
        }
        removed
    }

    fn alloc_channel_id(&mut self) -> ComponentResult<u32> {
        let id = self.next_channel;
        self.next_channel = self
            .next_channel
            .checked_add(1)
            .ok_or_else(|| ComponentError::limit("async channel ID space exhausted"))?;
        Ok(id)
    }

    fn alloc_error_context_id(&mut self) -> ComponentResult<u32> {
        let id = self.next_error_context;
        self.next_error_context = self
            .next_error_context
            .checked_add(1)
            .ok_or_else(|| ComponentError::limit("error-context ID space exhausted"))?;
        Ok(id)
    }

    fn add_buffered(&mut self, count: usize) -> ComponentResult<()> {
        let next = self
            .buffered_items
            .checked_add(count)
            .ok_or_else(|| ComponentError::limit("async buffered item count overflow"))?;
        if next > self.max_buffered_items {
            return Err(ComponentError::limit(format!(
                "async buffered item limit {} exceeded (current {}, adding {count})",
                self.max_buffered_items, self.buffered_items
            )));
        }
        self.buffered_items = next;
        Ok(())
    }

    fn sub_buffered(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        self.buffered_items = self.buffered_items.saturating_sub(count);
        let wakers = std::mem::take(&mut self.buffer_wakers);
        for (_, waker) in wakers {
            waker.wake();
        }
    }

    /// Registers a one-shot [`Waker`] notified the next time buffered capacity is freed in this
    /// table, returning a token that may be passed to [`Self::unregister_buffer_waker`].
    pub fn register_buffer_waker(&mut self, waker: Waker) -> u64 {
        let token = self.next_waker_id;
        self.next_waker_id = self.next_waker_id.saturating_add(1);
        self.buffer_wakers.push((token, waker));
        token
    }

    /// Unregisters a previously registered buffer-capacity waker token.
    pub fn unregister_buffer_waker(&mut self, token: u64) {
        self.buffer_wakers.retain(|(id, _)| *id != token);
    }

    fn notify_waitable(&mut self, target: (u64, u32), event: WaitableEvent) {
        let (instance_id, waitable) = target;
        let mut wakers_to_wake = Vec::new();
        if let Some(inst) = self.instances.get_mut(&instance_id) {
            let joined = inst.waitables.get(&waitable).and_then(|m| m.joined_set);
            if let Some(set_id) = joined {
                if let Some(set) = inst.waitable_sets.get_mut(&set_id) {
                    set.events.push_back(event);
                    wakers_to_wake = set.wakers.iter().map(|(_, w)| w.clone()).collect();
                }
            } else if let Some(meta) = inst.waitables.get_mut(&waitable) {
                meta.pending_event = Some(event);
            }
        }
        for waker in wakers_to_wake {
            waker.wake();
        }
    }

    fn detach_and_remove_waitable_in(&mut self, instance_id: u64, waitable: u32) {
        let mut wakers_to_wake = Vec::new();
        if let Some(inst) = self.instances.get_mut(&instance_id) {
            if let Some(meta) = inst.waitables.remove(&waitable)
                && let Some(set_id) = meta.joined_set
                && let Some(set) = inst.waitable_sets.get_mut(&set_id)
            {
                set.members.remove(&waitable);
                set.events.retain(|ev| ev.waitable != waitable);
                wakers_to_wake = set.wakers.iter().map(|(_, w)| w.clone()).collect();
            }
            if inst.handles.remove(&waitable).is_some() {
                self.live_handles = self.live_handles.saturating_sub(1);
            }
        }
        for waker in wakers_to_wake {
            waker.wake();
        }
    }

    // -------------------------------------------------------------------------
    // Cross-Instance Handle Ownership Transfer & Rollback
    // -------------------------------------------------------------------------

    /// Moves a readable `future` handle from `from_inst` into a newly allocated handle in
    /// `to_inst`, validating kind, payload type, and non-pending/unjoined state.
    pub fn transfer_future_readable(
        &mut self,
        from_inst: u64,
        to_inst: u64,
        handle: u32,
        expected_elem_ty: Option<&ValType>,
    ) -> ComponentResult<u32> {
        let channel_id = match self.instance(from_inst)?.handles.get(&handle).copied() {
            Some(HandleEntry::FutureReadable { channel_id }) => channel_id,
            _ => {
                return Err(ComponentError::resource(format!(
                    "invalid future readable handle {handle}"
                )));
            }
        };
        {
            let ch = self
                .futures
                .get(&channel_id)
                .ok_or_else(|| ComponentError::resource("future channel missing"))?;
            check_expected_elem_ty(ch.elem_ty.as_deref(), expected_elem_ty, "future transfer")?;
            if matches!(ch.state, FutureState::PendingRead) {
                return Err(ComponentError::resource(
                    "cannot transfer future readable handle while a read is pending",
                ));
            }
        }
        if self
            .instance(from_inst)?
            .waitables
            .get(&handle)
            .and_then(|m| m.joined_set)
            .is_some()
        {
            return Err(ComponentError::resource(
                "cannot transfer future readable handle while joined to a waitable set",
            ));
        }

        // Reserve handle in destination (note total live_handles stays constant after move,
        // so allocate before removing only if under limit; temporarily check capacity for 0 net).
        let new_handle = {
            let inst = self.instance_mut(to_inst)?;
            let h = inst.next_handle;
            inst.next_handle = inst
                .next_handle
                .checked_add(1)
                .ok_or_else(|| ComponentError::limit("async handle ID space exhausted"))?;
            h
        };

        let mut carried_event = self
            .instance_mut(from_inst)?
            .waitables
            .remove(&handle)
            .and_then(|m| m.pending_event);
        if let Some(ev) = &mut carried_event {
            ev.waitable = new_handle;
        }
        let _ = self.instance_mut(from_inst)?.handles.remove(&handle);

        let dst = self.instance_mut(to_inst)?;
        dst.handles
            .insert(new_handle, HandleEntry::FutureReadable { channel_id });
        dst.waitables.insert(
            new_handle,
            WaitableMeta {
                joined_set: None,
                pending_event: carried_event,
            },
        );
        if let Some(ch) = self.futures.get_mut(&channel_id) {
            ch.readable = Some((to_inst, new_handle));
        }
        Ok(new_handle)
    }

    /// Rolls back a prior [`Self::transfer_future_readable`] call.
    pub fn rollback_future_transfer(
        &mut self,
        from_inst: u64,
        to_inst: u64,
        old_handle: u32,
        new_handle: u32,
    ) {
        let Some(HandleEntry::FutureReadable { channel_id }) =
            self.remove_handle_in(to_inst, new_handle)
        else {
            return;
        };
        let mut carried_event = self
            .instances
            .get_mut(&to_inst)
            .and_then(|inst| inst.waitables.remove(&new_handle))
            .and_then(|m| m.pending_event);
        if let Some(ev) = &mut carried_event {
            ev.waitable = old_handle;
        }
        self.insert_exact_handle_in(
            from_inst,
            old_handle,
            HandleEntry::FutureReadable { channel_id },
            Some(WaitableMeta {
                joined_set: None,
                pending_event: carried_event,
            }),
        );
        if let Some(ch) = self.futures.get_mut(&channel_id) {
            ch.readable = Some((from_inst, old_handle));
        }
    }

    /// Moves a readable `stream` handle from `from_inst` into a newly allocated handle in
    /// `to_inst`, validating kind, payload type, and non-pending/unjoined state.
    pub fn transfer_stream_readable(
        &mut self,
        from_inst: u64,
        to_inst: u64,
        handle: u32,
        expected_elem_ty: Option<&ValType>,
    ) -> ComponentResult<u32> {
        let channel_id = match self.instance(from_inst)?.handles.get(&handle).copied() {
            Some(HandleEntry::StreamReadable { channel_id }) => channel_id,
            _ => {
                return Err(ComponentError::resource(format!(
                    "invalid stream readable handle {handle}"
                )));
            }
        };
        {
            let ch = self
                .streams
                .get(&channel_id)
                .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
            check_expected_elem_ty(ch.elem_ty.as_deref(), expected_elem_ty, "stream transfer")?;
            if ch.pending_read_max.is_some() {
                return Err(ComponentError::resource(
                    "cannot transfer stream readable handle while a read is pending",
                ));
            }
        }
        if self
            .instance(from_inst)?
            .waitables
            .get(&handle)
            .and_then(|m| m.joined_set)
            .is_some()
        {
            return Err(ComponentError::resource(
                "cannot transfer stream readable handle while joined to a waitable set",
            ));
        }

        let new_handle = {
            let inst = self.instance_mut(to_inst)?;
            let h = inst.next_handle;
            inst.next_handle = inst
                .next_handle
                .checked_add(1)
                .ok_or_else(|| ComponentError::limit("async handle ID space exhausted"))?;
            h
        };

        let mut carried_event = self
            .instance_mut(from_inst)?
            .waitables
            .remove(&handle)
            .and_then(|m| m.pending_event);
        if let Some(ev) = &mut carried_event {
            ev.waitable = new_handle;
        }
        let _ = self.instance_mut(from_inst)?.handles.remove(&handle);

        let dst = self.instance_mut(to_inst)?;
        dst.handles
            .insert(new_handle, HandleEntry::StreamReadable { channel_id });
        dst.waitables.insert(
            new_handle,
            WaitableMeta {
                joined_set: None,
                pending_event: carried_event,
            },
        );
        if let Some(ch) = self.streams.get_mut(&channel_id) {
            ch.readable = Some((to_inst, new_handle));
        }
        Ok(new_handle)
    }

    /// Rolls back a prior [`Self::transfer_stream_readable`] call.
    pub fn rollback_stream_transfer(
        &mut self,
        from_inst: u64,
        to_inst: u64,
        old_handle: u32,
        new_handle: u32,
    ) {
        let Some(HandleEntry::StreamReadable { channel_id }) =
            self.remove_handle_in(to_inst, new_handle)
        else {
            return;
        };
        let mut carried_event = self
            .instances
            .get_mut(&to_inst)
            .and_then(|inst| inst.waitables.remove(&new_handle))
            .and_then(|m| m.pending_event);
        if let Some(ev) = &mut carried_event {
            ev.waitable = old_handle;
        }
        self.insert_exact_handle_in(
            from_inst,
            old_handle,
            HandleEntry::StreamReadable { channel_id },
            Some(WaitableMeta {
                joined_set: None,
                pending_event: carried_event,
            }),
        );
        if let Some(ch) = self.streams.get_mut(&channel_id) {
            ch.readable = Some((from_inst, old_handle));
        }
    }

    /// Clones a reference to an `error-context` handle from `from_inst` into a newly allocated
    /// handle in `to_inst`.
    pub fn clone_error_context(
        &mut self,
        from_inst: u64,
        to_inst: u64,
        handle: u32,
    ) -> ComponentResult<u32> {
        let id = match self.instance(from_inst)?.handles.get(&handle).copied() {
            Some(HandleEntry::ErrorContext { id }) => id,
            _ => {
                return Err(ComponentError::resource(format!(
                    "invalid error-context handle {handle}"
                )));
            }
        };
        if !self.error_contexts.contains_key(&id) {
            return Err(ComponentError::resource(format!(
                "invalid error-context handle {handle}"
            )));
        }
        let new_handle = self.alloc_handle_in(to_inst, HandleEntry::ErrorContext { id }, false)?;
        if let Some(entry) = self.error_contexts.get_mut(&id) {
            entry.refcount += 1;
        }
        Ok(new_handle)
    }

    /// Rolls back a prior [`Self::clone_error_context`] call.
    pub fn rollback_error_context_clone(&mut self, to_inst: u64, new_handle: u32) {
        let _ = self.error_context_drop_in(to_inst, new_handle);
    }

    // -------------------------------------------------------------------------
    // Futures (`future.*`)
    // -------------------------------------------------------------------------

    /// Allocates a new future `(readable, writable)` handle pair in `instance_id`.
    pub fn future_new_in(
        &mut self,
        instance_id: u64,
        elem_ty: Option<ValType>,
    ) -> ComponentResult<(u32, u32)> {
        self.future_new_arc_in(instance_id, elem_ty.map(Arc::new))
    }

    /// Allocates a new future `(readable, writable)` handle pair in `instance_id` using a shared
    /// [`Arc<ValType>`] payload type to avoid deep type clones.
    pub fn future_new_arc_in(
        &mut self,
        instance_id: u64,
        elem_ty: Option<Arc<ValType>>,
    ) -> ComponentResult<(u32, u32)> {
        self.ensure_handle_capacity(2)?;
        let channel_id = self.alloc_channel_id()?;
        let readable = self.alloc_handle_in(
            instance_id,
            HandleEntry::FutureReadable { channel_id },
            true,
        )?;
        let writable = self.alloc_handle_in(
            instance_id,
            HandleEntry::FutureWritable { channel_id },
            true,
        )?;
        self.futures.insert(
            channel_id,
            FutureChannel {
                elem_ty,
                readable: Some((instance_id, readable)),
                writable: Some((instance_id, writable)),
                state: FutureState::Empty,
                reserved_slot: false,
            },
        );
        Ok((readable, writable))
    }

    /// Allocates a new future `(readable, writable)` handle pair in `instance_id` while
    /// pre-reserving 1 buffered-item slot so a subsequent `future.write` on this channel cannot
    /// fail due to `max_buffered_items` saturation.
    pub fn future_new_reserved_in(
        &mut self,
        instance_id: u64,
        elem_ty: Option<ValType>,
    ) -> ComponentResult<(u32, u32)> {
        self.future_new_reserved_arc_in(instance_id, elem_ty.map(Arc::new))
    }

    /// Allocates a new reserved future `(readable, writable)` handle pair in `instance_id` using a
    /// shared [`Arc<ValType>`] payload type.
    pub fn future_new_reserved_arc_in(
        &mut self,
        instance_id: u64,
        elem_ty: Option<Arc<ValType>>,
    ) -> ComponentResult<(u32, u32)> {
        self.ensure_handle_capacity(2)?;
        let _ = self.instance(instance_id)?;
        self.add_buffered(1)?;
        let channel_id = match self.alloc_channel_id() {
            Ok(id) => id,
            Err(e) => {
                self.sub_buffered(1);
                return Err(e);
            }
        };
        let readable = match self.alloc_handle_in(
            instance_id,
            HandleEntry::FutureReadable { channel_id },
            true,
        ) {
            Ok(h) => h,
            Err(e) => {
                self.sub_buffered(1);
                return Err(e);
            }
        };
        let writable = match self.alloc_handle_in(
            instance_id,
            HandleEntry::FutureWritable { channel_id },
            true,
        ) {
            Ok(h) => h,
            Err(e) => {
                self.detach_and_remove_waitable_in(instance_id, readable);
                self.sub_buffered(1);
                return Err(e);
            }
        };
        self.futures.insert(
            channel_id,
            FutureChannel {
                elem_ty,
                readable: Some((instance_id, readable)),
                writable: Some((instance_id, writable)),
                state: FutureState::Empty,
                reserved_slot: true,
            },
        );
        Ok((readable, writable))
    }

    /// Allocates a new future `(readable, writable)` handle pair in the host namespace with a
    /// pre-reserved buffered slot.
    pub fn future_new_reserved(&mut self, elem_ty: Option<ValType>) -> ComponentResult<(u32, u32)> {
        self.future_new_reserved_in(HOST_ASYNC_INSTANCE_ID, elem_ty)
    }

    /// Returns `true` if the readable end of the future channel referenced by `handle` in
    /// `instance_id` is still open.
    pub fn future_has_readable_in(&self, instance_id: u64, handle: u32) -> ComponentResult<bool> {
        let channel_id = match self.instance(instance_id)?.handles.get(&handle) {
            Some(
                HandleEntry::FutureReadable { channel_id }
                | HandleEntry::FutureWritable { channel_id },
            ) => *channel_id,
            _ => {
                return Err(ComponentError::resource(format!(
                    "invalid future handle {handle}"
                )));
            }
        };
        let ch = self
            .futures
            .get(&channel_id)
            .ok_or_else(|| ComponentError::resource("future channel missing"))?;
        Ok(ch.readable.is_some())
    }

    /// Returns `true` if the readable end of the future channel referenced by `handle` in the
    /// host namespace is still open.
    pub fn future_has_readable(&self, handle: u32) -> ComponentResult<bool> {
        self.future_has_readable_in(HOST_ASYNC_INSTANCE_ID, handle)
    }

    /// Returns `true` if the writable end of the future channel referenced by `handle` in the
    /// host namespace is still open and owned by the host (`HOST_ASYNC_INSTANCE_ID`), meaning a
    /// host producer can still resolve it even after the guest fiber has exited.
    pub fn future_writable_is_host(&self, handle: u32) -> ComponentResult<bool> {
        let channel_id = match self.instance(HOST_ASYNC_INSTANCE_ID)?.handles.get(&handle) {
            Some(
                HandleEntry::FutureReadable { channel_id }
                | HandleEntry::FutureWritable { channel_id },
            ) => *channel_id,
            _ => {
                return Err(ComponentError::resource(format!(
                    "invalid future handle {handle}"
                )));
            }
        };
        let ch = self
            .futures
            .get(&channel_id)
            .ok_or_else(|| ComponentError::resource("future channel missing"))?;
        Ok(ch
            .writable
            .is_some_and(|(owner_inst, _)| owner_inst == HOST_ASYNC_INSTANCE_ID))
    }

    /// Allocates a new future `(readable, writable)` handle pair in the host namespace.
    pub fn future_new(&mut self, elem_ty: Option<ValType>) -> ComponentResult<(u32, u32)> {
        self.future_new_in(HOST_ASYNC_INSTANCE_ID, elem_ty)
    }

    /// Returns the element [`ValType`] of a future handle (readable or writable) in `instance_id`.
    pub fn future_elem_type_in(
        &self,
        instance_id: u64,
        handle: u32,
    ) -> ComponentResult<Option<&ValType>> {
        let channel_id = match self.instance(instance_id)?.handles.get(&handle) {
            Some(
                HandleEntry::FutureReadable { channel_id }
                | HandleEntry::FutureWritable { channel_id },
            ) => *channel_id,
            _ => {
                return Err(ComponentError::resource(format!(
                    "invalid future handle {handle}"
                )));
            }
        };
        let ch = self
            .futures
            .get(&channel_id)
            .ok_or_else(|| ComponentError::resource("future channel missing"))?;
        Ok(ch.elem_ty.as_deref())
    }

    /// Returns the element [`ValType`] of a future handle (readable or writable) in the host namespace.
    pub fn future_elem_type(&self, handle: u32) -> ComponentResult<Option<&ValType>> {
        self.future_elem_type_in(HOST_ASYNC_INSTANCE_ID, handle)
    }

    /// Pre-validates `future.write` handle, expected element type, and state BEFORE lifting guest
    /// memory payloads.
    pub fn future_write_plan_in(
        &self,
        instance_id: u64,
        writable: u32,
        expected_elem_ty: Option<Option<&ValType>>,
    ) -> ComponentResult<FutureWritePlan> {
        let Some(HandleEntry::FutureWritable { channel_id }) =
            self.instance(instance_id)?.handles.get(&writable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid future writable handle {writable}"
            )));
        };
        let ch = self
            .futures
            .get(&channel_id)
            .ok_or_else(|| ComponentError::resource("future channel missing"))?;
        if let Some(expected) = expected_elem_ty {
            check_expected_elem_ty(ch.elem_ty.as_deref(), expected, "canon future.write")?;
        }
        if ch.readable.is_none() {
            return Ok(FutureWritePlan::Dropped);
        }
        match ch.state {
            FutureState::Empty | FutureState::PendingRead => Ok(FutureWritePlan::Ready),
            FutureState::ValueReady(_)
            | FutureState::PendingWrite(_)
            | FutureState::DeliveredToReader(_)
            | FutureState::Completed => Err(ComponentError::resource(
                "future writable end has already been written",
            )),
            FutureState::WritableDropped => Err(ComponentError::resource(
                "future writable end has already been dropped",
            )),
        }
    }

    /// Writes `value` to a future's writable end in `instance_id` with optional payload type check.
    pub fn future_write_in(
        &mut self,
        instance_id: u64,
        writable: u32,
        expected_elem_ty: Option<Option<&ValType>>,
        value: Option<ComponentVal>,
    ) -> ComponentResult<u32> {
        self.future_write_impl(instance_id, writable, expected_elem_ty, value, false)
    }

    /// Writes `value` to a future's writable end in the host namespace using single-shot buffered
    /// delivery (or immediate rendezvous if a reader is already waiting).
    pub fn future_write(
        &mut self,
        writable: u32,
        value: Option<ComponentVal>,
    ) -> ComponentResult<u32> {
        self.future_write_impl(HOST_ASYNC_INSTANCE_ID, writable, None, value, false)
    }

    /// Writes `value` to a future's writable end in strict rendezvous mode in the host namespace.
    pub fn future_write_rendezvous(
        &mut self,
        writable: u32,
        value: Option<ComponentVal>,
    ) -> ComponentResult<u32> {
        self.future_write_impl(HOST_ASYNC_INSTANCE_ID, writable, None, value, true)
    }

    fn future_write_impl(
        &mut self,
        instance_id: u64,
        writable: u32,
        expected_elem_ty: Option<Option<&ValType>>,
        value: Option<ComponentVal>,
        rendezvous: bool,
    ) -> ComponentResult<u32> {
        let Some(HandleEntry::FutureWritable { channel_id }) =
            self.instance(instance_id)?.handles.get(&writable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid future writable handle {writable}"
            )));
        };

        let (readable_opt, is_pending_read, is_empty, was_reserved) = {
            let ch = self
                .futures
                .get_mut(&channel_id)
                .ok_or_else(|| ComponentError::resource("future channel missing"))?;
            if let Some(expected) = expected_elem_ty {
                check_expected_elem_ty(ch.elem_ty.as_deref(), expected, "canon future.write")?;
            }
            validate_opt_val_against_type(value.as_ref(), ch.elem_ty.as_deref())?;
            if ch.readable.is_none() {
                let release_reserved = std::mem::take(&mut ch.reserved_slot);
                if release_reserved {
                    self.sub_buffered(1);
                }
                return Ok(AsyncResultCode::DROPPED);
            }
            match ch.state {
                FutureState::Empty => (ch.readable, false, true, ch.reserved_slot),
                FutureState::PendingRead => (ch.readable, true, false, ch.reserved_slot),
                FutureState::ValueReady(_)
                | FutureState::PendingWrite(_)
                | FutureState::DeliveredToReader(_)
                | FutureState::Completed => {
                    return Err(ComponentError::resource(
                        "future writable end has already been written",
                    ));
                }
                FutureState::WritableDropped => {
                    return Err(ComponentError::resource(
                        "future writable end has already been dropped",
                    ));
                }
            }
        };

        if was_reserved {
            if let Some(ch) = self.futures.get_mut(&channel_id) {
                ch.reserved_slot = false;
            }
        } else {
            self.add_buffered(1)?;
        }
        if is_pending_read {
            if let Some(ch) = self.futures.get_mut(&channel_id) {
                ch.state = FutureState::DeliveredToReader(value);
            }
            if let Some((r_inst, r_handle)) = readable_opt {
                self.notify_waitable(
                    (r_inst, r_handle),
                    WaitableEvent {
                        code: AsyncEventCode::FutureRead,
                        waitable: r_handle,
                        payload: AsyncResultCode::COMPLETED,
                    },
                );
            }
            Ok(AsyncResultCode::COMPLETED)
        } else {
            debug_assert!(is_empty);
            if let Some(ch) = self.futures.get_mut(&channel_id) {
                ch.state = if rendezvous {
                    FutureState::PendingWrite(value)
                } else {
                    FutureState::ValueReady(value)
                };
            }
            if rendezvous {
                Ok(AsyncResultCode::BLOCKED)
            } else {
                Ok(AsyncResultCode::COMPLETED)
            }
        }
    }

    /// Reads from a future's readable end in `instance_id` with optional payload type check.
    pub fn future_read_in(
        &mut self,
        instance_id: u64,
        readable: u32,
        expected_elem_ty: Option<Option<&ValType>>,
    ) -> ComponentResult<(u32, Option<ComponentVal>)> {
        let Some(HandleEntry::FutureReadable { channel_id }) =
            self.instance(instance_id)?.handles.get(&readable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid future readable handle {readable}"
            )));
        };

        enum Action {
            TakeReady(Option<ComponentVal>),
            TakePendingWrite {
                val: Option<ComponentVal>,
                writable: Option<(u64, u32)>,
            },
            Dropped,
            Block,
        }

        let action = {
            let ch = self
                .futures
                .get_mut(&channel_id)
                .ok_or_else(|| ComponentError::resource("future channel missing"))?;
            if let Some(expected) = expected_elem_ty {
                check_expected_elem_ty(ch.elem_ty.as_deref(), expected, "canon future.read")?;
            }
            match std::mem::replace(&mut ch.state, FutureState::Empty) {
                FutureState::ValueReady(v) => {
                    ch.state = FutureState::Completed;
                    Action::TakeReady(v)
                }
                FutureState::PendingWrite(v) => {
                    ch.state = FutureState::Completed;
                    Action::TakePendingWrite {
                        val: v,
                        writable: ch.writable,
                    }
                }
                FutureState::WritableDropped => {
                    ch.state = FutureState::WritableDropped;
                    Action::Dropped
                }
                FutureState::Empty => {
                    ch.state = FutureState::PendingRead;
                    Action::Block
                }
                other => {
                    ch.state = other;
                    return Err(ComponentError::resource(
                        "future readable end cannot be read in its current state",
                    ));
                }
            }
        };

        match action {
            Action::TakeReady(v) => {
                self.sub_buffered(1);
                Ok((AsyncResultCode::COMPLETED, v))
            }
            Action::TakePendingWrite { val, writable } => {
                self.sub_buffered(1);
                if let Some((w_inst, w_handle)) = writable {
                    self.notify_waitable(
                        (w_inst, w_handle),
                        WaitableEvent {
                            code: AsyncEventCode::FutureWrite,
                            waitable: w_handle,
                            payload: AsyncResultCode::COMPLETED,
                        },
                    );
                }
                Ok((AsyncResultCode::COMPLETED, val))
            }
            Action::Dropped => Ok((AsyncResultCode::DROPPED, None)),
            Action::Block => Ok((AsyncResultCode::BLOCKED, None)),
        }
    }

    /// Reads from a future's readable end in the host namespace.
    pub fn future_read(&mut self, readable: u32) -> ComponentResult<(u32, Option<ComponentVal>)> {
        self.future_read_in(HOST_ASYNC_INSTANCE_ID, readable, None)
    }

    /// Retrieves the value delivered to a previously blocked `future_read` in `instance_id`.
    pub fn future_take_delivered_in(
        &mut self,
        instance_id: u64,
        readable: u32,
    ) -> ComponentResult<Option<ComponentVal>> {
        let Some(HandleEntry::FutureReadable { channel_id }) =
            self.instance(instance_id)?.handles.get(&readable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid future readable handle {readable}"
            )));
        };
        let ch = self
            .futures
            .get_mut(&channel_id)
            .ok_or_else(|| ComponentError::resource("future channel missing"))?;
        match std::mem::replace(&mut ch.state, FutureState::Completed) {
            FutureState::DeliveredToReader(v) => {
                self.sub_buffered(1);
                Ok(v)
            }
            other => {
                ch.state = other;
                Err(ComponentError::resource(
                    "no delivered future value available for this readable handle",
                ))
            }
        }
    }

    /// Retrieves the value delivered to a previously blocked `future_read` in the host namespace.
    pub fn future_take_delivered(
        &mut self,
        readable: u32,
    ) -> ComponentResult<Option<ComponentVal>> {
        self.future_take_delivered_in(HOST_ASYNC_INSTANCE_ID, readable)
    }

    /// Cancels a pending read on a future's readable end in `instance_id` (`future.cancel-read`).
    pub fn future_cancel_read_in(
        &mut self,
        instance_id: u64,
        readable: u32,
        expected_elem_ty: Option<Option<&ValType>>,
    ) -> ComponentResult<u32> {
        let Some(HandleEntry::FutureReadable { channel_id }) =
            self.instance(instance_id)?.handles.get(&readable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid future readable handle {readable}"
            )));
        };
        let ch = self
            .futures
            .get_mut(&channel_id)
            .ok_or_else(|| ComponentError::resource("future channel missing"))?;
        if let Some(expected) = expected_elem_ty {
            check_expected_elem_ty(ch.elem_ty.as_deref(), expected, "canon future.cancel-read")?;
        }
        match ch.state {
            FutureState::PendingRead => {
                ch.state = FutureState::Empty;
                Ok(AsyncResultCode::CANCELLED)
            }
            FutureState::DeliveredToReader(_) | FutureState::Completed => {
                Ok(AsyncResultCode::COMPLETED)
            }
            FutureState::WritableDropped => Ok(AsyncResultCode::DROPPED),
            _ => Err(ComponentError::resource(
                "future.cancel-read called with no pending read",
            )),
        }
    }

    /// Cancels a pending read on a future's readable end in the host namespace.
    pub fn future_cancel_read(&mut self, readable: u32) -> ComponentResult<u32> {
        self.future_cancel_read_in(HOST_ASYNC_INSTANCE_ID, readable, None)
    }

    /// Cancels a pending write on a future's writable end in `instance_id` (`future.cancel-write`).
    pub fn future_cancel_write_in(
        &mut self,
        instance_id: u64,
        writable: u32,
        expected_elem_ty: Option<Option<&ValType>>,
    ) -> ComponentResult<u32> {
        let Some(HandleEntry::FutureWritable { channel_id }) =
            self.instance(instance_id)?.handles.get(&writable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid future writable handle {writable}"
            )));
        };
        let ch = self
            .futures
            .get_mut(&channel_id)
            .ok_or_else(|| ComponentError::resource("future channel missing"))?;
        if let Some(expected) = expected_elem_ty {
            check_expected_elem_ty(ch.elem_ty.as_deref(), expected, "canon future.cancel-write")?;
        }
        match ch.state {
            FutureState::PendingWrite(_) => {
                ch.state = FutureState::Empty;
                self.sub_buffered(1);
                Ok(AsyncResultCode::CANCELLED)
            }
            FutureState::ValueReady(_)
            | FutureState::DeliveredToReader(_)
            | FutureState::Completed => Ok(AsyncResultCode::COMPLETED),
            _ if ch.readable.is_none() => Ok(AsyncResultCode::DROPPED),
            _ => Err(ComponentError::resource(
                "future.cancel-write called with no pending write",
            )),
        }
    }

    /// Cancels a pending write on a future's writable end in the host namespace.
    pub fn future_cancel_write(&mut self, writable: u32) -> ComponentResult<u32> {
        self.future_cancel_write_in(HOST_ASYNC_INSTANCE_ID, writable, None)
    }

    /// Drops the readable end of a future in `instance_id` (`future.drop-readable`).
    pub fn future_drop_readable_in(
        &mut self,
        instance_id: u64,
        readable: u32,
        expected_elem_ty: Option<Option<&ValType>>,
    ) -> ComponentResult<()> {
        let Some(HandleEntry::FutureReadable { channel_id }) =
            self.instance(instance_id)?.handles.get(&readable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid future readable handle {readable}"
            )));
        };

        let (notify_writer, drop_buffered, remove_channel) = {
            let ch = self
                .futures
                .get_mut(&channel_id)
                .ok_or_else(|| ComponentError::resource("future channel missing"))?;
            if let Some(expected) = expected_elem_ty {
                check_expected_elem_ty(
                    ch.elem_ty.as_deref(),
                    expected,
                    "canon future.drop-readable",
                )?;
            }
            if matches!(ch.state, FutureState::PendingRead) {
                return Err(ComponentError::resource(
                    "cannot drop future readable handle while a read is pending",
                ));
            }
            ch.readable = None;
            let reserved = usize::from(std::mem::take(&mut ch.reserved_slot));
            let (notify, buffered) = match std::mem::replace(&mut ch.state, FutureState::Completed)
            {
                FutureState::PendingWrite(_) => (ch.writable, 1usize + reserved),
                FutureState::ValueReady(_) | FutureState::DeliveredToReader(_) => {
                    (None, 1usize + reserved)
                }
                other => {
                    ch.state = other;
                    (None, reserved)
                }
            };
            (notify, buffered, ch.writable.is_none())
        };

        if drop_buffered > 0 {
            self.sub_buffered(drop_buffered);
        }
        self.detach_and_remove_waitable_in(instance_id, readable);
        if let Some((w_inst, w_handle)) = notify_writer {
            self.notify_waitable(
                (w_inst, w_handle),
                WaitableEvent {
                    code: AsyncEventCode::FutureWrite,
                    waitable: w_handle,
                    payload: AsyncResultCode::DROPPED,
                },
            );
        }
        if remove_channel {
            self.futures.remove(&channel_id);
        }
        Ok(())
    }

    /// Drops the readable end of a future in the host namespace.
    pub fn future_drop_readable(&mut self, readable: u32) -> ComponentResult<()> {
        self.future_drop_readable_in(HOST_ASYNC_INSTANCE_ID, readable, None)
    }

    /// Drops the writable end of a future in `instance_id` (`future.drop-writable`).
    ///
    /// If no value was written yet and a reader is currently pending, immediately notifies the
    /// reader with [`AsyncEventCode::FutureRead`] and payload [`AsyncResultCode::DROPPED`].
    pub fn future_drop_writable_in(
        &mut self,
        instance_id: u64,
        writable: u32,
        expected_elem_ty: Option<Option<&ValType>>,
    ) -> ComponentResult<()> {
        let Some(HandleEntry::FutureWritable { channel_id }) =
            self.instance(instance_id)?.handles.get(&writable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid future writable handle {writable}"
            )));
        };

        let (notify_reader, drop_reserved, remove_channel) = {
            let ch = self
                .futures
                .get_mut(&channel_id)
                .ok_or_else(|| ComponentError::resource("future channel missing"))?;
            if let Some(expected) = expected_elem_ty {
                check_expected_elem_ty(
                    ch.elem_ty.as_deref(),
                    expected,
                    "canon future.drop-writable",
                )?;
            }
            if matches!(ch.state, FutureState::PendingWrite(_)) {
                return Err(ComponentError::resource(
                    "cannot drop future writable handle while a write is pending",
                ));
            }
            ch.writable = None;
            let drop_reserved = usize::from(std::mem::take(&mut ch.reserved_slot));
            let notify = match ch.state {
                FutureState::Empty => {
                    ch.state = FutureState::WritableDropped;
                    None
                }
                FutureState::PendingRead => {
                    ch.state = FutureState::WritableDropped;
                    ch.readable
                }
                FutureState::ValueReady(_)
                | FutureState::DeliveredToReader(_)
                | FutureState::Completed
                | FutureState::WritableDropped => None,
                FutureState::PendingWrite(_) => unreachable!(),
            };
            (notify, drop_reserved, ch.readable.is_none())
        };

        if drop_reserved > 0 {
            self.sub_buffered(drop_reserved);
        }

        self.detach_and_remove_waitable_in(instance_id, writable);
        if let Some((r_inst, r_handle)) = notify_reader {
            self.notify_waitable(
                (r_inst, r_handle),
                WaitableEvent {
                    code: AsyncEventCode::FutureRead,
                    waitable: r_handle,
                    payload: AsyncResultCode::DROPPED,
                },
            );
        }
        if remove_channel {
            self.futures.remove(&channel_id);
        }
        Ok(())
    }

    /// Drops the writable end of a future in the host namespace.
    pub fn future_drop_writable(&mut self, writable: u32) -> ComponentResult<()> {
        self.future_drop_writable_in(HOST_ASYNC_INSTANCE_ID, writable, None)
    }

    // -------------------------------------------------------------------------
    // Streams (`stream.*`)
    // -------------------------------------------------------------------------

    /// Allocates a new stream `(readable, writable)` handle pair in `instance_id`.
    pub fn stream_new_in(
        &mut self,
        instance_id: u64,
        elem_ty: Option<ValType>,
    ) -> ComponentResult<(u32, u32)> {
        self.stream_new_with_capacity_arc_in(
            instance_id,
            elem_ty.map(Arc::new),
            self.max_buffered_items,
        )
    }

    /// Allocates a new stream `(readable, writable)` handle pair in `instance_id` using a shared
    /// [`Arc<ValType>`] element type to avoid deep type clones.
    pub fn stream_new_arc_in(
        &mut self,
        instance_id: u64,
        elem_ty: Option<Arc<ValType>>,
    ) -> ComponentResult<(u32, u32)> {
        self.stream_new_with_capacity_arc_in(instance_id, elem_ty, self.max_buffered_items)
    }

    /// Allocates a new stream `(readable, writable)` handle pair in the host namespace with
    /// default per-stream capacity (`max_buffered_items`).
    pub fn stream_new(&mut self, elem_ty: Option<ValType>) -> ComponentResult<(u32, u32)> {
        self.stream_new_in(HOST_ASYNC_INSTANCE_ID, elem_ty)
    }

    /// Allocates a new stream `(readable, writable)` handle pair in `instance_id` with an explicit
    /// per-stream FIFO capacity cap (clamped to `max_buffered_items`).
    pub fn stream_new_with_capacity_in(
        &mut self,
        instance_id: u64,
        elem_ty: Option<ValType>,
        capacity: usize,
    ) -> ComponentResult<(u32, u32)> {
        self.stream_new_with_capacity_arc_in(instance_id, elem_ty.map(Arc::new), capacity)
    }

    /// Allocates a new stream `(readable, writable)` handle pair in `instance_id` with an explicit
    /// capacity cap using a shared [`Arc<ValType>`] element type.
    pub fn stream_new_with_capacity_arc_in(
        &mut self,
        instance_id: u64,
        elem_ty: Option<Arc<ValType>>,
        capacity: usize,
    ) -> ComponentResult<(u32, u32)> {
        self.ensure_handle_capacity(2)?;
        let channel_id = self.alloc_channel_id()?;
        let readable = self.alloc_handle_in(
            instance_id,
            HandleEntry::StreamReadable { channel_id },
            true,
        )?;
        let writable = self.alloc_handle_in(
            instance_id,
            HandleEntry::StreamWritable { channel_id },
            true,
        )?;
        let storage = StreamStorage::for_elem_ty(elem_ty.as_deref());
        self.streams.insert(
            channel_id,
            StreamChannel {
                elem_ty,
                readable: Some((instance_id, readable)),
                writable: Some((instance_id, writable)),
                capacity: capacity.min(self.max_buffered_items),
                storage,
                pending_read_max: None,
                on_readable_drop: None,
            },
        );
        Ok((readable, writable))
    }

    /// Registers a cleanup/wakeup callback invoked when the readable end of the stream referenced
    /// by `handle` in `instance_id` is dropped, receiving any undelivered buffered items (such as
    /// owned resource handles) so the caller can release them cleanly.
    ///
    /// If the readable end has already been dropped, `hook` is invoked immediately with an empty
    /// item vector so wakeups are never lost.
    pub fn stream_set_on_readable_drop_in(
        &mut self,
        instance_id: u64,
        handle: u32,
        hook: impl Fn(Vec<ComponentVal>) + Send + Sync + 'static,
    ) -> ComponentResult<()> {
        let channel_id = match self.instance(instance_id)?.handles.get(&handle) {
            Some(
                HandleEntry::StreamReadable { channel_id }
                | HandleEntry::StreamWritable { channel_id },
            ) => *channel_id,
            _ => {
                return Err(ComponentError::resource(format!(
                    "invalid stream handle {handle}"
                )));
            }
        };
        let ch = self
            .streams
            .get_mut(&channel_id)
            .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
        if ch.readable.is_none() {
            hook(Vec::new());
        } else {
            ch.on_readable_drop = Some(StreamDropItemsHook(Arc::new(hook)));
        }
        Ok(())
    }

    /// Registers a readable-end drop cleanup/wakeup callback for a host-namespace stream handle.
    pub fn stream_set_on_readable_drop(
        &mut self,
        handle: u32,
        hook: impl Fn(Vec<ComponentVal>) + Send + Sync + 'static,
    ) -> ComponentResult<()> {
        self.stream_set_on_readable_drop_in(HOST_ASYNC_INSTANCE_ID, handle, hook)
    }

    /// Returns `true` if the readable end of the stream referenced by `handle` in `instance_id`
    /// is still open.
    pub fn stream_has_readable_in(&self, instance_id: u64, handle: u32) -> ComponentResult<bool> {
        let channel_id = match self.instance(instance_id)?.handles.get(&handle) {
            Some(
                HandleEntry::StreamReadable { channel_id }
                | HandleEntry::StreamWritable { channel_id },
            ) => *channel_id,
            _ => {
                return Err(ComponentError::resource(format!(
                    "invalid stream handle {handle}"
                )));
            }
        };
        let ch = self
            .streams
            .get(&channel_id)
            .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
        Ok(ch.readable.is_some())
    }

    /// Returns `true` if the readable end of the stream referenced by `handle` in the host
    /// namespace is still open.
    pub fn stream_has_readable(&self, handle: u32) -> ComponentResult<bool> {
        self.stream_has_readable_in(HOST_ASYNC_INSTANCE_ID, handle)
    }

    /// Returns `true` if the writable end of the stream channel referenced by `handle` in the
    /// host namespace is still open and owned by the host (`HOST_ASYNC_INSTANCE_ID`), meaning a
    /// host producer can still push chunks or EOF even after the guest fiber has exited.
    pub fn stream_writable_is_host(&self, handle: u32) -> ComponentResult<bool> {
        let channel_id = match self.instance(HOST_ASYNC_INSTANCE_ID)?.handles.get(&handle) {
            Some(
                HandleEntry::StreamReadable { channel_id }
                | HandleEntry::StreamWritable { channel_id },
            ) => *channel_id,
            _ => {
                return Err(ComponentError::resource(format!(
                    "invalid stream handle {handle}"
                )));
            }
        };
        let ch = self
            .streams
            .get(&channel_id)
            .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
        Ok(ch
            .writable
            .is_some_and(|(owner_inst, _)| owner_inst == HOST_ASYNC_INSTANCE_ID))
    }

    /// Allocates a new stream `(readable, writable)` handle pair in the host namespace with an
    /// explicit per-stream FIFO capacity cap (clamped to `max_buffered_items`).
    pub fn stream_new_with_capacity(
        &mut self,
        elem_ty: Option<ValType>,
        capacity: usize,
    ) -> ComponentResult<(u32, u32)> {
        self.stream_new_with_capacity_in(HOST_ASYNC_INSTANCE_ID, elem_ty, capacity)
    }

    /// Returns the element [`ValType`] of a stream handle (readable or writable) in `instance_id`.
    pub fn stream_elem_type_in(
        &self,
        instance_id: u64,
        handle: u32,
    ) -> ComponentResult<Option<&ValType>> {
        let channel_id = match self.instance(instance_id)?.handles.get(&handle) {
            Some(
                HandleEntry::StreamReadable { channel_id }
                | HandleEntry::StreamWritable { channel_id },
            ) => *channel_id,
            _ => {
                return Err(ComponentError::resource(format!(
                    "invalid stream handle {handle}"
                )));
            }
        };
        let ch = self
            .streams
            .get(&channel_id)
            .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
        Ok(ch.elem_ty.as_deref())
    }

    /// Returns the element [`ValType`] of a stream handle (readable or writable) in the host namespace.
    pub fn stream_elem_type(&self, handle: u32) -> ComponentResult<Option<&ValType>> {
        self.stream_elem_type_in(HOST_ASYNC_INSTANCE_ID, handle)
    }

    /// Computes how many items should be lifted from guest memory for a `stream.write` call BEFORE
    /// lifting any elements (preventing orphaned `own<R>` transfers on partial writes or peer drops).
    pub fn stream_write_plan_in(
        &self,
        instance_id: u64,
        writable: u32,
        expected_elem_ty: Option<Option<&ValType>>,
        requested_count: usize,
    ) -> ComponentResult<StreamWritePlan> {
        let Some(HandleEntry::StreamWritable { channel_id }) =
            self.instance(instance_id)?.handles.get(&writable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid stream writable handle {writable}"
            )));
        };
        let ch = self
            .streams
            .get(&channel_id)
            .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
        if let Some(expected) = expected_elem_ty {
            check_expected_elem_ty(ch.elem_ty.as_deref(), expected, "canon stream.write")?;
        }
        if ch.storage.has_pending_write() {
            return Err(ComponentError::resource(
                "stream writable end already has a pending write",
            ));
        }
        if ch.readable.is_none() {
            return Ok(StreamWritePlan::Dropped);
        }
        if requested_count == 0 {
            return Ok(StreamWritePlan::Immediate(0));
        }

        let global_free = self.max_buffered_items.saturating_sub(self.buffered_items);
        let ch_free = ch.capacity.saturating_sub(ch.storage.buffer_len());
        if let Some(max_read) = ch.pending_read_max {
            let deliver = requested_count.min(max_read).min(global_free);
            if deliver == 0 {
                return Err(ComponentError::limit(format!(
                    "async buffered item limit {} exceeded",
                    self.max_buffered_items
                )));
            }
            let extra_free = ch_free.min(global_free - deliver);
            let extra = (requested_count - deliver).min(extra_free);
            return Ok(StreamWritePlan::Immediate(deliver + extra));
        }

        if global_free == 0 {
            return Err(ComponentError::limit(format!(
                "async buffered item limit {} exceeded",
                self.max_buffered_items
            )));
        }
        if ch_free == 0 {
            // Stage exactly 1 item so any reader draining >= 1 slot commits the entire staged
            // write losslessly without ever stranding transferred `own<R>` handles.
            return Ok(StreamWritePlan::Block(1));
        }

        let accept = requested_count.min(ch_free).min(global_free);
        Ok(StreamWritePlan::Immediate(accept))
    }

    /// Writes `items` into a stream's writable end in `instance_id` (`stream.write`).
    ///
    /// When the channel FIFO capacity is currently full, stages the pending items instead of
    /// dropping them so the next reader drains space, transfers them into the FIFO, and wakes the
    /// writer with a non-zero completed count.
    pub fn stream_write_in(
        &mut self,
        instance_id: u64,
        writable: u32,
        expected_elem_ty: Option<Option<&ValType>>,
        items: Vec<ComponentVal>,
    ) -> ComponentResult<u32> {
        let Some(HandleEntry::StreamWritable { channel_id }) =
            self.instance(instance_id)?.handles.get(&writable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid stream writable handle {writable}"
            )));
        };

        let (readable_opt, pending_read_max, ch_free) = {
            let ch = self
                .streams
                .get(&channel_id)
                .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
            if let Some(expected) = expected_elem_ty {
                check_expected_elem_ty(ch.elem_ty.as_deref(), expected, "canon stream.write")?;
            }
            if ch.storage.has_pending_write() {
                return Err(ComponentError::resource(
                    "stream writable end already has a pending write",
                ));
            }
            if let Some(elem_ty) = &ch.elem_ty {
                for item in &items {
                    if !item.matches_type(elem_ty) {
                        return Err(ComponentError::canon(format!(
                            "stream.write item does not match stream element type {elem_ty:?}"
                        )));
                    }
                }
            }
            if ch.readable.is_none() {
                return Ok(AsyncResultCode::DROPPED);
            }
            if items.is_empty() {
                return AsyncResultCode::completed(0);
            }
            (
                ch.readable,
                ch.pending_read_max,
                ch.capacity.saturating_sub(ch.storage.buffer_len()),
            )
        };

        let global_free = self.max_buffered_items.saturating_sub(self.buffered_items);

        // If a reader is actively blocked waiting for items, deliver directly up to its request.
        if let Some(max_read) = pending_read_max {
            let deliver_count = items.len().min(max_read).min(global_free);
            if deliver_count == 0 {
                return Err(ComponentError::limit(format!(
                    "async buffered item limit {} exceeded",
                    self.max_buffered_items
                )));
            }
            let mut iter = items.into_iter();
            let delivered: Vec<ComponentVal> = iter.by_ref().take(deliver_count).collect();
            let remaining: Vec<ComponentVal> = iter.collect();
            self.add_buffered(deliver_count)?;

            let extra_free = ch_free.min(self.max_buffered_items - self.buffered_items);
            let extra_count = remaining.len().min(extra_free);
            if extra_count > 0 {
                self.add_buffered(extra_count)?;
            }

            if let Some(ch) = self.streams.get_mut(&channel_id) {
                ch.pending_read_max = None;
                match &mut ch.storage {
                    StreamStorage::Values {
                        buffer,
                        delivered_read,
                        ..
                    } => {
                        *delivered_read = delivered;
                        for item in remaining.into_iter().take(extra_count) {
                            buffer.push_back(item);
                        }
                    }
                    StreamStorage::Bytes {
                        buffer,
                        delivered_read,
                        ..
                    } => {
                        *delivered_read = delivered
                            .into_iter()
                            .map(|v| match v {
                                ComponentVal::U8(b) => b,
                                _ => unreachable!("validated u8 stream item"),
                            })
                            .collect();
                        for item in remaining.into_iter().take(extra_count) {
                            if let ComponentVal::U8(b) = item {
                                buffer.push_back(b);
                            }
                        }
                    }
                }
            }

            let total_written = u32::try_from(deliver_count + extra_count)
                .map_err(|_| ComponentError::canon("stream write count overflow"))?;
            let read_count_u32 = u32::try_from(deliver_count)
                .map_err(|_| ComponentError::canon("stream read count overflow"))?;
            if let Some((r_inst, r_handle)) = readable_opt {
                self.notify_waitable(
                    (r_inst, r_handle),
                    WaitableEvent {
                        code: AsyncEventCode::StreamRead,
                        waitable: r_handle,
                        payload: AsyncResultCode::completed(read_count_u32)?,
                    },
                );
            }
            return AsyncResultCode::completed(total_written);
        }

        if global_free == 0 {
            return Err(ComponentError::limit(format!(
                "async buffered item limit {} exceeded",
                self.max_buffered_items
            )));
        }

        // No pending reader and channel buffer is full: retain pending write items until space opens.
        if ch_free == 0 {
            let stage_n = items.len().min(global_free);
            self.add_buffered(stage_n)?;
            if let Some(ch) = self.streams.get_mut(&channel_id) {
                match &mut ch.storage {
                    StreamStorage::Values { pending_write, .. } => {
                        *pending_write = Some(items.into_iter().take(stage_n).collect());
                    }
                    StreamStorage::Bytes { pending_write, .. } => {
                        *pending_write = Some(
                            items
                                .into_iter()
                                .take(stage_n)
                                .map(|v| match v {
                                    ComponentVal::U8(b) => b,
                                    _ => unreachable!("validated u8 stream item"),
                                })
                                .collect(),
                        );
                    }
                }
            }
            return Ok(AsyncResultCode::BLOCKED);
        }

        let accept = items.len().min(ch_free).min(global_free);
        self.add_buffered(accept)?;
        if let Some(ch) = self.streams.get_mut(&channel_id) {
            match &mut ch.storage {
                StreamStorage::Values { buffer, .. } => {
                    for item in items.into_iter().take(accept) {
                        buffer.push_back(item);
                    }
                }
                StreamStorage::Bytes { buffer, .. } => {
                    for item in items.into_iter().take(accept) {
                        if let ComponentVal::U8(b) = item {
                            buffer.push_back(b);
                        }
                    }
                }
            }
        }
        let accept_u32 = u32::try_from(accept)
            .map_err(|_| ComponentError::canon("stream write count overflow"))?;
        AsyncResultCode::completed(accept_u32)
    }

    /// Writes `items` into a stream's writable end in the host namespace.
    pub fn stream_write(
        &mut self,
        writable: u32,
        items: Vec<ComponentVal>,
    ) -> ComponentResult<u32> {
        self.stream_write_in(HOST_ASYNC_INSTANCE_ID, writable, None, items)
    }

    /// Fast-path write of raw bytes into a `stream<u8>` writable end in `instance_id`, bypassing
    /// per-byte [`ComponentVal::U8`] boxing and double-locking.
    pub fn stream_write_bytes_in(
        &mut self,
        instance_id: u64,
        writable: u32,
        bytes: &[u8],
    ) -> ComponentResult<u32> {
        let Some(HandleEntry::StreamWritable { channel_id }) =
            self.instance(instance_id)?.handles.get(&writable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid stream writable handle {writable}"
            )));
        };

        let (readable_opt, pending_read_max, ch_free) = {
            let ch = self
                .streams
                .get(&channel_id)
                .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
            check_expected_elem_ty(
                ch.elem_ty.as_deref(),
                Some(&ValType::U8),
                "canon stream.write",
            )?;
            if ch.storage.has_pending_write() {
                return Err(ComponentError::resource(
                    "stream writable end already has a pending write",
                ));
            }
            if ch.readable.is_none() {
                return Ok(AsyncResultCode::DROPPED);
            }
            if bytes.is_empty() {
                return AsyncResultCode::completed(0);
            }
            (
                ch.readable,
                ch.pending_read_max,
                ch.capacity.saturating_sub(ch.storage.buffer_len()),
            )
        };

        let global_free = self.max_buffered_items.saturating_sub(self.buffered_items);

        if let Some(max_read) = pending_read_max {
            let deliver_count = bytes.len().min(max_read).min(global_free);
            if deliver_count == 0 {
                return Err(ComponentError::limit(format!(
                    "async buffered item limit {} exceeded",
                    self.max_buffered_items
                )));
            }
            self.add_buffered(deliver_count)?;
            let remaining = &bytes[deliver_count..];
            let extra_free = ch_free.min(self.max_buffered_items - self.buffered_items);
            let extra_count = remaining.len().min(extra_free);
            if extra_count > 0 {
                self.add_buffered(extra_count)?;
            }

            if let Some(ch) = self.streams.get_mut(&channel_id) {
                ch.pending_read_max = None;
                match &mut ch.storage {
                    StreamStorage::Bytes {
                        buffer,
                        delivered_read,
                        ..
                    } => {
                        delivered_read.clear();
                        delivered_read.extend_from_slice(&bytes[..deliver_count]);
                        if extra_count > 0 {
                            buffer.extend(&remaining[..extra_count]);
                        }
                    }
                    StreamStorage::Values { .. } => {
                        unreachable!("u8 stream always uses StreamStorage::Bytes")
                    }
                }
            }

            let total_written = u32::try_from(deliver_count + extra_count)
                .map_err(|_| ComponentError::canon("stream write count overflow"))?;
            let read_count_u32 = u32::try_from(deliver_count)
                .map_err(|_| ComponentError::canon("stream read count overflow"))?;
            if let Some((r_inst, r_handle)) = readable_opt {
                self.notify_waitable(
                    (r_inst, r_handle),
                    WaitableEvent {
                        code: AsyncEventCode::StreamRead,
                        waitable: r_handle,
                        payload: AsyncResultCode::completed(read_count_u32)?,
                    },
                );
            }
            return AsyncResultCode::completed(total_written);
        }

        if global_free == 0 {
            return Err(ComponentError::limit(format!(
                "async buffered item limit {} exceeded",
                self.max_buffered_items
            )));
        }

        if ch_free == 0 {
            let stage_n = bytes.len().min(global_free);
            self.add_buffered(stage_n)?;
            if let Some(ch) = self.streams.get_mut(&channel_id) {
                match &mut ch.storage {
                    StreamStorage::Bytes { pending_write, .. } => {
                        *pending_write = Some(bytes[..stage_n].to_vec());
                    }
                    StreamStorage::Values { .. } => {
                        unreachable!("u8 stream always uses StreamStorage::Bytes")
                    }
                }
            }
            return Ok(AsyncResultCode::BLOCKED);
        }

        let accept = bytes.len().min(ch_free).min(global_free);
        self.add_buffered(accept)?;
        if let Some(ch) = self.streams.get_mut(&channel_id) {
            match &mut ch.storage {
                StreamStorage::Bytes { buffer, .. } => {
                    buffer.extend(&bytes[..accept]);
                }
                StreamStorage::Values { .. } => {
                    unreachable!("u8 stream always uses StreamStorage::Bytes")
                }
            }
        }
        let accept_u32 = u32::try_from(accept)
            .map_err(|_| ComponentError::canon("stream write count overflow"))?;
        AsyncResultCode::completed(accept_u32)
    }

    /// Fast-path write of raw bytes into a host-namespace `stream<u8>` writable end.
    pub fn stream_write_bytes(&mut self, writable: u32, bytes: &[u8]) -> ComponentResult<u32> {
        self.stream_write_bytes_in(HOST_ASYNC_INSTANCE_ID, writable, bytes)
    }

    /// Reads up to `max_items` from a stream's readable end in `instance_id` (`stream.read`).
    pub fn stream_read_in(
        &mut self,
        instance_id: u64,
        readable: u32,
        expected_elem_ty: Option<Option<&ValType>>,
        max_items: usize,
    ) -> ComponentResult<(u32, Vec<ComponentVal>)> {
        let Some(HandleEntry::StreamReadable { channel_id }) =
            self.instance(instance_id)?.handles.get(&readable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid stream readable handle {readable}"
            )));
        };

        let is_bytes = matches!(
            self.streams.get(&channel_id).map(|ch| &ch.storage),
            Some(StreamStorage::Bytes { .. })
        );
        if is_bytes {
            if let Some(expected) = expected_elem_ty {
                let ch = self
                    .streams
                    .get(&channel_id)
                    .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
                check_expected_elem_ty(ch.elem_ty.as_deref(), expected, "canon stream.read")?;
            }
            let (code, bytes) = self.stream_read_bytes_in(instance_id, readable, max_items)?;
            let vals = bytes.into_iter().map(ComponentVal::U8).collect();
            return Ok((code, vals));
        }

        let (result_code, out, sub_buffered_n, wake_writer) = {
            let ch = self
                .streams
                .get_mut(&channel_id)
                .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
            if let Some(expected) = expected_elem_ty {
                check_expected_elem_ty(ch.elem_ty.as_deref(), expected, "canon stream.read")?;
            }
            if ch.pending_read_max.is_some() {
                return Err(ComponentError::resource(
                    "stream readable end already has a pending read",
                ));
            }
            let StreamStorage::Values {
                buffer,
                delivered_read,
                pending_write,
            } = &mut ch.storage
            else {
                unreachable!()
            };
            if !delivered_read.is_empty() {
                let take_n = max_items.min(delivered_read.len());
                let drained: Vec<ComponentVal> = delivered_read.drain(..take_n).collect();
                let n_u32 = u32::try_from(drained.len())
                    .map_err(|_| ComponentError::canon("stream read count overflow"))?;
                (
                    AsyncResultCode::completed(n_u32)?,
                    drained,
                    take_n,
                    None::<((u64, u32), u32)>,
                )
            } else if max_items == 0 {
                if buffer.is_empty() && pending_write.is_none() && ch.writable.is_none() {
                    (AsyncResultCode::DROPPED, Vec::new(), 0, None)
                } else {
                    (AsyncResultCode::completed(0)?, Vec::new(), 0, None)
                }
            } else if !buffer.is_empty() {
                let take_n = max_items.min(buffer.len());
                let mut drained = Vec::with_capacity(take_n);
                for _ in 0..take_n {
                    if let Some(item) = buffer.pop_front() {
                        drained.push(item);
                    }
                }
                let mut sub_n = drained.len();
                let wake = if let Some(staged) = pending_write.take() {
                    let free_space = ch.capacity.saturating_sub(buffer.len());
                    let staged_len = staged.len();
                    let move_n = staged_len.min(free_space);
                    if move_n > 0 {
                        for item in staged.into_iter().take(move_n) {
                            buffer.push_back(item);
                        }
                        sub_n += staged_len - move_n;
                        let move_u32 = u32::try_from(move_n)
                            .map_err(|_| ComponentError::canon("stream write count overflow"))?;
                        ch.writable.map(|w| (w, move_u32))
                    } else {
                        *pending_write = Some(staged);
                        None
                    }
                } else {
                    None
                };
                let n_u32 = u32::try_from(drained.len())
                    .map_err(|_| ComponentError::canon("stream read count overflow"))?;
                (AsyncResultCode::completed(n_u32)?, drained, sub_n, wake)
            } else if let Some(staged) = pending_write.take() {
                let staged_len = staged.len();
                let take_n = max_items.min(staged_len);
                let drained: Vec<ComponentVal> = staged.into_iter().take(take_n).collect();
                let n_u32 = u32::try_from(drained.len())
                    .map_err(|_| ComponentError::canon("stream read count overflow"))?;
                let wake = ch.writable.map(|w| (w, n_u32));
                (
                    AsyncResultCode::completed(n_u32)?,
                    drained,
                    staged_len,
                    wake,
                )
            } else if ch.writable.is_none() {
                (AsyncResultCode::DROPPED, Vec::new(), 0, None)
            } else {
                ch.pending_read_max = Some(max_items);
                (AsyncResultCode::BLOCKED, Vec::new(), 0, None)
            }
        };

        if sub_buffered_n > 0 {
            self.sub_buffered(sub_buffered_n);
        }
        if let Some(((w_inst, w_handle), moved_count)) = wake_writer {
            self.notify_waitable(
                (w_inst, w_handle),
                WaitableEvent {
                    code: AsyncEventCode::StreamWrite,
                    waitable: w_handle,
                    payload: AsyncResultCode::completed(moved_count)?,
                },
            );
        }
        Ok((result_code, out))
    }

    /// Reads up to `max_items` from a stream's readable end in the host namespace.
    pub fn stream_read(
        &mut self,
        readable: u32,
        max_items: usize,
    ) -> ComponentResult<(u32, Vec<ComponentVal>)> {
        self.stream_read_in(HOST_ASYNC_INSTANCE_ID, readable, None, max_items)
    }

    /// Fast-path read of up to `max_bytes` raw bytes from a `stream<u8>` readable end in
    /// `instance_id`, bypassing per-byte [`ComponentVal::U8`] boxing.
    pub fn stream_read_bytes_in(
        &mut self,
        instance_id: u64,
        readable: u32,
        max_bytes: usize,
    ) -> ComponentResult<(u32, Vec<u8>)> {
        let Some(HandleEntry::StreamReadable { channel_id }) =
            self.instance(instance_id)?.handles.get(&readable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid stream readable handle {readable}"
            )));
        };

        let (result_code, out, sub_buffered_n, wake_writer) = {
            let ch = self
                .streams
                .get_mut(&channel_id)
                .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
            check_expected_elem_ty(
                ch.elem_ty.as_deref(),
                Some(&ValType::U8),
                "canon stream.read",
            )?;
            if ch.pending_read_max.is_some() {
                return Err(ComponentError::resource(
                    "stream readable end already has a pending read",
                ));
            }
            let StreamStorage::Bytes {
                buffer,
                delivered_read,
                pending_write,
            } = &mut ch.storage
            else {
                unreachable!("u8 stream always uses StreamStorage::Bytes")
            };
            if !delivered_read.is_empty() {
                let take_n = max_bytes.min(delivered_read.len());
                let drained = if take_n == delivered_read.len() {
                    std::mem::take(delivered_read)
                } else {
                    delivered_read.drain(..take_n).collect()
                };
                let n_u32 = u32::try_from(drained.len())
                    .map_err(|_| ComponentError::canon("stream read count overflow"))?;
                (
                    AsyncResultCode::completed(n_u32)?,
                    drained,
                    take_n,
                    None::<((u64, u32), u32)>,
                )
            } else if max_bytes == 0 {
                if buffer.is_empty() && pending_write.is_none() && ch.writable.is_none() {
                    (AsyncResultCode::DROPPED, Vec::new(), 0, None)
                } else {
                    (AsyncResultCode::completed(0)?, Vec::new(), 0, None)
                }
            } else if !buffer.is_empty() {
                let take_n = max_bytes.min(buffer.len());
                let mut drained = Vec::with_capacity(take_n);
                let (s1, s2) = buffer.as_slices();
                let n1 = take_n.min(s1.len());
                drained.extend_from_slice(&s1[..n1]);
                let n2 = take_n - n1;
                if n2 > 0 {
                    drained.extend_from_slice(&s2[..n2]);
                }
                buffer.drain(..take_n);
                let mut sub_n = drained.len();
                let wake = if let Some(staged) = pending_write.take() {
                    let free_space = ch.capacity.saturating_sub(buffer.len());
                    let staged_len = staged.len();
                    let move_n = staged_len.min(free_space);
                    if move_n > 0 {
                        buffer.extend(&staged[..move_n]);
                        sub_n += staged_len - move_n;
                        let move_u32 = u32::try_from(move_n)
                            .map_err(|_| ComponentError::canon("stream write count overflow"))?;
                        ch.writable.map(|w| (w, move_u32))
                    } else {
                        *pending_write = Some(staged);
                        None
                    }
                } else {
                    None
                };
                let n_u32 = u32::try_from(drained.len())
                    .map_err(|_| ComponentError::canon("stream read count overflow"))?;
                (AsyncResultCode::completed(n_u32)?, drained, sub_n, wake)
            } else if let Some(mut staged) = pending_write.take() {
                let staged_len = staged.len();
                let take_n = max_bytes.min(staged_len);
                staged.truncate(take_n);
                let n_u32 = u32::try_from(staged.len())
                    .map_err(|_| ComponentError::canon("stream read count overflow"))?;
                let wake = ch.writable.map(|w| (w, n_u32));
                (AsyncResultCode::completed(n_u32)?, staged, staged_len, wake)
            } else if ch.writable.is_none() {
                (AsyncResultCode::DROPPED, Vec::new(), 0, None)
            } else {
                ch.pending_read_max = Some(max_bytes);
                (AsyncResultCode::BLOCKED, Vec::new(), 0, None)
            }
        };

        if sub_buffered_n > 0 {
            self.sub_buffered(sub_buffered_n);
        }
        if let Some(((w_inst, w_handle), moved_count)) = wake_writer {
            self.notify_waitable(
                (w_inst, w_handle),
                WaitableEvent {
                    code: AsyncEventCode::StreamWrite,
                    waitable: w_handle,
                    payload: AsyncResultCode::completed(moved_count)?,
                },
            );
        }
        Ok((result_code, out))
    }

    /// Fast-path read of up to `max_bytes` raw bytes from a host-namespace `stream<u8>` readable end.
    pub fn stream_read_bytes(
        &mut self,
        readable: u32,
        max_bytes: usize,
    ) -> ComponentResult<(u32, Vec<u8>)> {
        self.stream_read_bytes_in(HOST_ASYNC_INSTANCE_ID, readable, max_bytes)
    }

    /// Retrieves items delivered to a previously blocked `stream_read` in `instance_id`.
    pub fn stream_take_delivered_in(
        &mut self,
        instance_id: u64,
        readable: u32,
    ) -> ComponentResult<Vec<ComponentVal>> {
        let Some(HandleEntry::StreamReadable { channel_id }) =
            self.instance(instance_id)?.handles.get(&readable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid stream readable handle {readable}"
            )));
        };
        let ch = self
            .streams
            .get_mut(&channel_id)
            .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
        let delivered = match &mut ch.storage {
            StreamStorage::Values { delivered_read, .. } => std::mem::take(delivered_read),
            StreamStorage::Bytes { delivered_read, .. } => std::mem::take(delivered_read)
                .into_iter()
                .map(ComponentVal::U8)
                .collect(),
        };
        self.sub_buffered(delivered.len());
        Ok(delivered)
    }

    /// Retrieves items delivered to a previously blocked `stream_read` in the host namespace.
    pub fn stream_take_delivered(&mut self, readable: u32) -> ComponentResult<Vec<ComponentVal>> {
        self.stream_take_delivered_in(HOST_ASYNC_INSTANCE_ID, readable)
    }

    /// Fast-path retrieval of raw bytes delivered to a previously blocked `stream<u8>` read in
    /// `instance_id`.
    pub fn stream_take_delivered_bytes_in(
        &mut self,
        instance_id: u64,
        readable: u32,
    ) -> ComponentResult<Vec<u8>> {
        let Some(HandleEntry::StreamReadable { channel_id }) =
            self.instance(instance_id)?.handles.get(&readable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid stream readable handle {readable}"
            )));
        };
        let ch = self
            .streams
            .get_mut(&channel_id)
            .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
        check_expected_elem_ty(
            ch.elem_ty.as_deref(),
            Some(&ValType::U8),
            "canon stream.read",
        )?;
        let delivered = match &mut ch.storage {
            StreamStorage::Bytes { delivered_read, .. } => std::mem::take(delivered_read),
            StreamStorage::Values { .. } => {
                unreachable!("u8 stream always uses StreamStorage::Bytes")
            }
        };
        self.sub_buffered(delivered.len());
        Ok(delivered)
    }

    /// Fast-path retrieval of raw bytes delivered to a previously blocked host-namespace
    /// `stream<u8>` read.
    pub fn stream_take_delivered_bytes(&mut self, readable: u32) -> ComponentResult<Vec<u8>> {
        self.stream_take_delivered_bytes_in(HOST_ASYNC_INSTANCE_ID, readable)
    }

    /// Cancels a pending read on a stream's readable end in `instance_id` (`stream.cancel-read`).
    pub fn stream_cancel_read_in(
        &mut self,
        instance_id: u64,
        readable: u32,
        expected_elem_ty: Option<Option<&ValType>>,
    ) -> ComponentResult<u32> {
        let Some(HandleEntry::StreamReadable { channel_id }) =
            self.instance(instance_id)?.handles.get(&readable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid stream readable handle {readable}"
            )));
        };
        let ch = self
            .streams
            .get_mut(&channel_id)
            .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
        if let Some(expected) = expected_elem_ty {
            check_expected_elem_ty(ch.elem_ty.as_deref(), expected, "canon stream.cancel-read")?;
        }
        let delivered_len = ch.storage.delivered_len();
        if ch.pending_read_max.take().is_some() {
            Ok(AsyncResultCode::CANCELLED)
        } else if delivered_len > 0 {
            let n = u32::try_from(delivered_len)
                .map_err(|_| ComponentError::canon("stream read count overflow"))?;
            AsyncResultCode::completed(n)
        } else if ch.writable.is_none() && ch.storage.buffer_is_empty() {
            Ok(AsyncResultCode::DROPPED)
        } else {
            Err(ComponentError::resource(
                "stream.cancel-read called with no pending read",
            ))
        }
    }

    /// Cancels a pending read on a stream's readable end in the host namespace.
    pub fn stream_cancel_read(&mut self, readable: u32) -> ComponentResult<u32> {
        self.stream_cancel_read_in(HOST_ASYNC_INSTANCE_ID, readable, None)
    }

    /// Cancels a pending write on a stream's writable end in `instance_id` (`stream.cancel-write`),
    /// returning both the result code and any staged undelivered items that were cancelled.
    pub fn stream_cancel_write_with_items_in(
        &mut self,
        instance_id: u64,
        writable: u32,
        expected_elem_ty: Option<Option<&ValType>>,
    ) -> ComponentResult<(u32, Vec<ComponentVal>)> {
        let Some(HandleEntry::StreamWritable { channel_id }) =
            self.instance(instance_id)?.handles.get(&writable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid stream writable handle {writable}"
            )));
        };
        let (result, cancelled_items) = {
            let ch = self
                .streams
                .get_mut(&channel_id)
                .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
            if let Some(expected) = expected_elem_ty {
                check_expected_elem_ty(
                    ch.elem_ty.as_deref(),
                    expected,
                    "canon stream.cancel-write",
                )?;
            }
            let staged = match &mut ch.storage {
                StreamStorage::Values { pending_write, .. } => pending_write.take(),
                StreamStorage::Bytes { pending_write, .. } => pending_write
                    .take()
                    .map(|v| v.into_iter().map(ComponentVal::U8).collect()),
            };
            if let Some(staged) = staged {
                (AsyncResultCode::CANCELLED, staged)
            } else if ch.readable.is_none() {
                (AsyncResultCode::DROPPED, Vec::new())
            } else {
                return Err(ComponentError::resource(
                    "stream.cancel-write called with no pending write",
                ));
            }
        };
        if !cancelled_items.is_empty() {
            self.sub_buffered(cancelled_items.len());
        }
        Ok((result, cancelled_items))
    }

    /// Cancels a pending write on a stream's writable end in the host namespace, returning any
    /// staged undelivered items.
    pub fn stream_cancel_write_with_items(
        &mut self,
        writable: u32,
    ) -> ComponentResult<(u32, Vec<ComponentVal>)> {
        self.stream_cancel_write_with_items_in(HOST_ASYNC_INSTANCE_ID, writable, None)
    }

    /// Cancels a pending write on a stream's writable end in `instance_id` (`stream.cancel-write`).
    pub fn stream_cancel_write_in(
        &mut self,
        instance_id: u64,
        writable: u32,
        expected_elem_ty: Option<Option<&ValType>>,
    ) -> ComponentResult<u32> {
        self.stream_cancel_write_with_items_in(instance_id, writable, expected_elem_ty)
            .map(|(code, _)| code)
    }

    /// Cancels a pending write on a stream's writable end in the host namespace.
    pub fn stream_cancel_write(&mut self, writable: u32) -> ComponentResult<u32> {
        self.stream_cancel_write_in(HOST_ASYNC_INSTANCE_ID, writable, None)
    }

    fn stream_drop_readable_core(
        &mut self,
        instance_id: u64,
        readable: u32,
        expected_elem_ty: Option<Option<&ValType>>,
        invoke_hook_with_items: bool,
    ) -> ComponentResult<StreamDropReadableOutcome> {
        let Some(HandleEntry::StreamReadable { channel_id }) =
            self.instance(instance_id)?.handles.get(&readable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid stream readable handle {readable}"
            )));
        };

        let (notify_writer, undelivered, dropped_count, drop_hook, remove_channel) = {
            let ch = self
                .streams
                .get_mut(&channel_id)
                .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
            if let Some(expected) = expected_elem_ty {
                check_expected_elem_ty(
                    ch.elem_ty.as_deref(),
                    expected,
                    "canon stream.drop-readable",
                )?;
            }
            if ch.pending_read_max.is_some() {
                return Err(ComponentError::resource(
                    "cannot drop stream readable handle while a read is pending",
                ));
            }
            ch.readable = None;
            let drop_hook = ch.on_readable_drop.take();
            let need_vals = !invoke_hook_with_items || drop_hook.is_some();
            let (notify, undelivered, dropped_count) = match &mut ch.storage {
                StreamStorage::Values {
                    buffer,
                    delivered_read,
                    pending_write,
                } => {
                    let staged_len = pending_write.as_ref().map_or(0, Vec::len);
                    let total = buffer.len() + delivered_read.len() + staged_len;
                    let mut out = if need_vals {
                        Vec::with_capacity(total)
                    } else {
                        Vec::new()
                    };
                    if need_vals {
                        out.extend(buffer.drain(..));
                        out.append(delivered_read);
                    } else {
                        buffer.clear();
                        delivered_read.clear();
                    }
                    let notify = if let Some(staged) = pending_write.take() {
                        if need_vals {
                            out.extend(staged);
                        }
                        ch.writable
                    } else {
                        None
                    };
                    (notify, out, total)
                }
                StreamStorage::Bytes {
                    buffer,
                    delivered_read,
                    pending_write,
                } => {
                    let staged_len = pending_write.as_ref().map_or(0, Vec::len);
                    let total = buffer.len() + delivered_read.len() + staged_len;
                    let mut out = if need_vals {
                        Vec::with_capacity(total)
                    } else {
                        Vec::new()
                    };
                    if need_vals {
                        out.extend(buffer.drain(..).map(ComponentVal::U8));
                        out.extend(delivered_read.drain(..).map(ComponentVal::U8));
                    } else {
                        buffer.clear();
                        delivered_read.clear();
                    }
                    let notify = if let Some(staged) = pending_write.take() {
                        if need_vals {
                            out.extend(staged.into_iter().map(ComponentVal::U8));
                        }
                        ch.writable
                    } else {
                        None
                    };
                    (notify, out, total)
                }
            };
            (
                notify,
                undelivered,
                dropped_count,
                drop_hook,
                ch.writable.is_none(),
            )
        };

        if dropped_count > 0 {
            self.sub_buffered(dropped_count);
        }
        self.detach_and_remove_waitable_in(instance_id, readable);
        if let Some((w_inst, w_handle)) = notify_writer {
            self.notify_waitable(
                (w_inst, w_handle),
                WaitableEvent {
                    code: AsyncEventCode::StreamWrite,
                    waitable: w_handle,
                    payload: AsyncResultCode::DROPPED,
                },
            );
        }
        if remove_channel {
            self.streams.remove(&channel_id);
        }
        let returned_items = if let Some(hook) = drop_hook {
            if invoke_hook_with_items {
                (hook.0)(undelivered);
                Vec::new()
            } else {
                (hook.0)(Vec::new());
                undelivered
            }
        } else {
            undelivered
        };
        Ok((notify_writer, returned_items))
    }

    /// Drops the readable end of a stream in `instance_id` (`stream.drop-readable`), returning
    /// any blocked writer handle AND all undelivered buffered items that were discarded.
    pub fn stream_drop_readable_with_items_in(
        &mut self,
        instance_id: u64,
        readable: u32,
        expected_elem_ty: Option<Option<&ValType>>,
    ) -> ComponentResult<StreamDropReadableOutcome> {
        self.stream_drop_readable_core(instance_id, readable, expected_elem_ty, false)
    }

    /// Drops the readable end of a stream in the host namespace, returning any undelivered
    /// buffered items that were discarded.
    pub fn stream_drop_readable_with_items(
        &mut self,
        readable: u32,
    ) -> ComponentResult<Vec<ComponentVal>> {
        self.stream_drop_readable_with_items_in(HOST_ASYNC_INSTANCE_ID, readable, None)
            .map(|(_, items)| items)
    }

    /// Drops the readable end of a stream in `instance_id` (`stream.drop-readable`).
    ///
    /// Returns `Some((writer_instance_id, writer_handle))` if a blocked writer was notified with
    /// `DROPPED` (allowing the runtime to roll back any staged write journal). Any registered
    /// readable-drop cleanup hook receives all undelivered buffered items before returning.
    pub fn stream_drop_readable_in(
        &mut self,
        instance_id: u64,
        readable: u32,
        expected_elem_ty: Option<Option<&ValType>>,
    ) -> ComponentResult<Option<(u64, u32)>> {
        self.stream_drop_readable_core(instance_id, readable, expected_elem_ty, true)
            .map(|(notify, _)| notify)
    }

    /// Drops the readable end of a stream in the host namespace.
    pub fn stream_drop_readable(&mut self, readable: u32) -> ComponentResult<()> {
        let _ = self.stream_drop_readable_in(HOST_ASYNC_INSTANCE_ID, readable, None)?;
        Ok(())
    }

    /// Drops the writable end of a stream in `instance_id` (`stream.drop-writable`).
    pub fn stream_drop_writable_in(
        &mut self,
        instance_id: u64,
        writable: u32,
        expected_elem_ty: Option<Option<&ValType>>,
    ) -> ComponentResult<()> {
        let Some(HandleEntry::StreamWritable { channel_id }) =
            self.instance(instance_id)?.handles.get(&writable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid stream writable handle {writable}"
            )));
        };

        let (notify_reader, remove_channel) = {
            let ch = self
                .streams
                .get_mut(&channel_id)
                .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
            if let Some(expected) = expected_elem_ty {
                check_expected_elem_ty(
                    ch.elem_ty.as_deref(),
                    expected,
                    "canon stream.drop-writable",
                )?;
            }
            if ch.storage.has_pending_write() {
                return Err(ComponentError::resource(
                    "cannot drop stream writable handle while a write is pending",
                ));
            }
            ch.writable = None;
            let notify = if ch.pending_read_max.is_some() && ch.storage.buffer_is_empty() {
                ch.pending_read_max = None;
                ch.readable
            } else {
                None
            };
            (notify, ch.readable.is_none())
        };

        self.detach_and_remove_waitable_in(instance_id, writable);
        if let Some((r_inst, r_handle)) = notify_reader {
            self.notify_waitable(
                (r_inst, r_handle),
                WaitableEvent {
                    code: AsyncEventCode::StreamRead,
                    waitable: r_handle,
                    payload: AsyncResultCode::DROPPED,
                },
            );
        }
        if remove_channel {
            self.streams.remove(&channel_id);
        }
        Ok(())
    }

    /// Drops the writable end of a stream in the host namespace.
    pub fn stream_drop_writable(&mut self, writable: u32) -> ComponentResult<()> {
        self.stream_drop_writable_in(HOST_ASYNC_INSTANCE_ID, writable, None)
    }

    // -------------------------------------------------------------------------
    // Waitable Sets (`waitable-set.*`, `waitable.join`)
    // -------------------------------------------------------------------------

    /// Allocates a new empty waitable set in `instance_id` (`waitable-set.new`).
    pub fn waitable_set_new_in(&mut self, instance_id: u64) -> ComponentResult<u32> {
        let handle = self.alloc_handle_in(instance_id, HandleEntry::WaitableSet, false)?;
        self.instance_mut(instance_id)?
            .waitable_sets
            .insert(handle, WaitableSetEntry::default());
        Ok(handle)
    }

    /// Allocates a new empty waitable set in the host namespace (`waitable-set.new`).
    pub fn waitable_set_new(&mut self) -> ComponentResult<u32> {
        self.waitable_set_new_in(HOST_ASYNC_INSTANCE_ID)
    }

    /// Joins `waitable` to waitable set `set` in `instance_id`, or detaches it when `set == 0`
    /// (`waitable.join`).
    pub fn waitable_join_in(
        &mut self,
        instance_id: u64,
        waitable: u32,
        set: u32,
    ) -> ComponentResult<()> {
        let mut wakers_to_wake = Vec::new();
        {
            let inst = self.instance_mut(instance_id)?;
            if !inst.waitables.contains_key(&waitable) {
                return Err(ComponentError::resource(format!(
                    "handle {waitable} is not a valid waitable"
                )));
            }
            if set != 0 && !inst.waitable_sets.contains_key(&set) {
                return Err(ComponentError::resource(format!(
                    "invalid waitable-set handle {set}"
                )));
            }

            let prev_set = inst.waitables.get(&waitable).and_then(|m| m.joined_set);
            let mut carried_event = None;
            if let Some(old_set_id) = prev_set
                && let Some(old_set) = inst.waitable_sets.get_mut(&old_set_id)
            {
                old_set.members.remove(&waitable);
                let mut remaining = VecDeque::with_capacity(old_set.events.len());
                while let Some(ev) = old_set.events.pop_front() {
                    if ev.waitable == waitable {
                        carried_event = Some(ev);
                    } else {
                        remaining.push_back(ev);
                    }
                }
                old_set.events = remaining;
                wakers_to_wake.extend(old_set.wakers.iter().map(|(_, w)| w.clone()));
            }

            if let Some(meta) = inst.waitables.get_mut(&waitable) {
                if let Some(ev) = carried_event {
                    meta.pending_event = Some(ev);
                }
                if set == 0 {
                    meta.joined_set = None;
                } else {
                    meta.joined_set = Some(set);
                    let pending = meta.pending_event.take();
                    if let Some(target_set) = inst.waitable_sets.get_mut(&set) {
                        target_set.members.insert(waitable);
                        if let Some(ev) = pending {
                            target_set.events.push_back(ev);
                            wakers_to_wake.extend(target_set.wakers.iter().map(|(_, w)| w.clone()));
                        }
                    }
                }
            }
        }
        for waker in wakers_to_wake {
            waker.wake();
        }
        Ok(())
    }

    /// Joins `waitable` to waitable set `set` in the host namespace (`waitable.join`).
    pub fn waitable_join(&mut self, waitable: u32, set: u32) -> ComponentResult<()> {
        self.waitable_join_in(HOST_ASYNC_INSTANCE_ID, waitable, set)
    }

    /// Polls `set` in `instance_id` for the next ready [`WaitableEvent`] without blocking.
    pub fn waitable_set_poll_in(
        &mut self,
        instance_id: u64,
        set: u32,
    ) -> ComponentResult<Option<WaitableEvent>> {
        let inst = self.instance_mut(instance_id)?;
        let entry = inst.waitable_sets.get_mut(&set).ok_or_else(|| {
            ComponentError::resource(format!("invalid waitable-set handle {set}"))
        })?;
        Ok(entry.events.pop_front())
    }

    /// Polls `set` in the host namespace for the next ready [`WaitableEvent`] without blocking.
    pub fn waitable_set_poll(&mut self, set: u32) -> ComponentResult<Option<WaitableEvent>> {
        self.waitable_set_poll_in(HOST_ASYNC_INSTANCE_ID, set)
    }

    /// Returns `true` if waitable set `set` in `instance_id` has a queued event OR at least one
    /// joined waitable with an active pending operation / open peer that can produce a future event.
    pub fn waitable_set_can_make_progress_in(
        &self,
        instance_id: u64,
        set: u32,
    ) -> ComponentResult<bool> {
        let inst = self.instance(instance_id)?;
        let entry = inst.waitable_sets.get(&set).ok_or_else(|| {
            ComponentError::resource(format!("invalid waitable-set handle {set}"))
        })?;
        if !entry.events.is_empty() {
            return Ok(true);
        }
        for &member in &entry.members {
            let Some(kind) = inst.handles.get(&member) else {
                continue;
            };
            match *kind {
                HandleEntry::Subtask => {
                    if inst
                        .subtasks
                        .get(&member)
                        .is_some_and(|st| !st.state.is_resolved())
                    {
                        return Ok(true);
                    }
                }
                HandleEntry::FutureReadable { channel_id } => {
                    if let Some(ch) = self.futures.get(&channel_id)
                        && matches!(
                            ch.state,
                            FutureState::PendingRead | FutureState::DeliveredToReader(_)
                        )
                    {
                        return Ok(true);
                    }
                }
                HandleEntry::FutureWritable { channel_id } => {
                    if let Some(ch) = self.futures.get(&channel_id)
                        && matches!(ch.state, FutureState::PendingWrite(_))
                    {
                        return Ok(true);
                    }
                }
                HandleEntry::StreamReadable { channel_id } => {
                    if let Some(ch) = self.streams.get(&channel_id)
                        && (ch.pending_read_max.is_some() || ch.storage.delivered_len() > 0)
                    {
                        return Ok(true);
                    }
                }
                HandleEntry::StreamWritable { channel_id } => {
                    if let Some(ch) = self.streams.get(&channel_id)
                        && ch.storage.has_pending_write()
                    {
                        return Ok(true);
                    }
                }
                HandleEntry::WaitableSet | HandleEntry::ErrorContext { .. } => {}
            }
        }
        Ok(false)
    }

    /// Registers a [`Waker`] to be notified when waitable set `set` in `instance_id` receives an
    /// event or changes membership, returning a registration token for [`Self::unregister_waitable_set_waker_in`].
    pub fn register_waitable_set_waker_in(
        &mut self,
        instance_id: u64,
        set: u32,
        waker: Waker,
    ) -> ComponentResult<u64> {
        let token = self.next_waker_id;
        self.next_waker_id = self.next_waker_id.saturating_add(1);
        let inst = self.instance_mut(instance_id)?;
        let entry = inst.waitable_sets.get_mut(&set).ok_or_else(|| {
            ComponentError::resource(format!("invalid waitable-set handle {set}"))
        })?;
        entry.wakers.push((token, waker));
        Ok(token)
    }

    /// Unregisters a previously registered waker token from waitable set `set` in `instance_id`.
    pub fn unregister_waitable_set_waker_in(&mut self, instance_id: u64, set: u32, token: u64) {
        if let Some(inst) = self.instances.get_mut(&instance_id)
            && let Some(entry) = inst.waitable_sets.get_mut(&set)
        {
            entry.wakers.retain(|(id, _)| *id != token);
        }
    }

    /// Drops `set` in `instance_id` (`waitable-set.drop`), rejecting if waitables are still joined.
    pub fn waitable_set_drop_in(&mut self, instance_id: u64, set: u32) -> ComponentResult<()> {
        let wakers_to_wake = {
            let inst = self.instance_mut(instance_id)?;
            let entry = inst.waitable_sets.get(&set).ok_or_else(|| {
                ComponentError::resource(format!("invalid waitable-set handle {set}"))
            })?;
            if !entry.members.is_empty() {
                return Err(ComponentError::resource(format!(
                    "cannot drop waitable-set {set} with {} live joined waitable(s)",
                    entry.members.len()
                )));
            }
            let removed = inst.waitable_sets.remove(&set);
            if inst.handles.remove(&set).is_some() {
                self.live_handles = self.live_handles.saturating_sub(1);
            }
            removed.map_or_else(Vec::new, |e| e.wakers)
        };
        for (_, waker) in wakers_to_wake {
            waker.wake();
        }
        Ok(())
    }

    /// Drops `set` in the host namespace (`waitable-set.drop`).
    pub fn waitable_set_drop(&mut self, set: u32) -> ComponentResult<()> {
        self.waitable_set_drop_in(HOST_ASYNC_INSTANCE_ID, set)
    }

    // -------------------------------------------------------------------------
    // Subtasks (`subtask.*`)
    // -------------------------------------------------------------------------

    /// Allocates a new subtask handle in `instance_id` in [`SubtaskState::Starting`].
    pub fn subtask_new_in(&mut self, instance_id: u64) -> ComponentResult<u32> {
        let handle = self.alloc_handle_in(instance_id, HandleEntry::Subtask, true)?;
        self.instance_mut(instance_id)?.subtasks.insert(
            handle,
            SubtaskEntry {
                state: SubtaskState::Starting,
                result: None,
            },
        );
        Ok(handle)
    }

    /// Allocates a new subtask handle in the host namespace in [`SubtaskState::Starting`].
    pub fn subtask_new(&mut self) -> ComponentResult<u32> {
        self.subtask_new_in(HOST_ASYNC_INSTANCE_ID)
    }

    /// Transitions `subtask` in `instance_id` from [`SubtaskState::Starting`] to
    /// [`SubtaskState::Started`], notifying any joined waitable set.
    pub fn subtask_start_in(&mut self, instance_id: u64, subtask: u32) -> ComponentResult<()> {
        let inst = self.instance_mut(instance_id)?;
        let entry = inst
            .subtasks
            .get_mut(&subtask)
            .ok_or_else(|| ComponentError::resource(format!("invalid subtask handle {subtask}")))?;
        if entry.state != SubtaskState::Starting {
            return Err(ComponentError::resource(format!(
                "cannot start subtask {subtask} in state {:?}",
                entry.state
            )));
        }
        entry.state = SubtaskState::Started;
        self.notify_waitable(
            (instance_id, subtask),
            WaitableEvent {
                code: AsyncEventCode::Subtask,
                waitable: subtask,
                payload: SubtaskState::Started as u32,
            },
        );
        Ok(())
    }

    /// Transitions `subtask` in the host namespace to [`SubtaskState::Started`].
    pub fn subtask_start(&mut self, subtask: u32) -> ComponentResult<()> {
        self.subtask_start_in(HOST_ASYNC_INSTANCE_ID, subtask)
    }

    /// Transitions `subtask` in `instance_id` to [`SubtaskState::Returned`], storing its optional
    /// result and notifying any joined waitable set.
    pub fn subtask_complete_in(
        &mut self,
        instance_id: u64,
        subtask: u32,
        result: Option<ComponentVal>,
    ) -> ComponentResult<()> {
        let inst = self.instance_mut(instance_id)?;
        let entry = inst
            .subtasks
            .get_mut(&subtask)
            .ok_or_else(|| ComponentError::resource(format!("invalid subtask handle {subtask}")))?;
        if entry.state.is_resolved() {
            return Err(ComponentError::resource(format!(
                "cannot complete subtask {subtask} already in terminal state {:?}",
                entry.state
            )));
        }
        entry.state = SubtaskState::Returned;
        entry.result = result;
        self.notify_waitable(
            (instance_id, subtask),
            WaitableEvent {
                code: AsyncEventCode::Subtask,
                waitable: subtask,
                payload: SubtaskState::Returned as u32,
            },
        );
        Ok(())
    }

    /// Transitions `subtask` in the host namespace to [`SubtaskState::Returned`].
    pub fn subtask_complete(
        &mut self,
        subtask: u32,
        result: Option<ComponentVal>,
    ) -> ComponentResult<()> {
        self.subtask_complete_in(HOST_ASYNC_INSTANCE_ID, subtask, result)
    }

    /// Returns the current [`SubtaskState`] of `subtask` in `instance_id`.
    pub fn subtask_state_in(
        &self,
        instance_id: u64,
        subtask: u32,
    ) -> ComponentResult<SubtaskState> {
        self.instance(instance_id)?
            .subtasks
            .get(&subtask)
            .map(|e| e.state)
            .ok_or_else(|| ComponentError::resource(format!("invalid subtask handle {subtask}")))
    }

    /// Returns the current [`SubtaskState`] of `subtask` in the host namespace.
    pub fn subtask_state(&self, subtask: u32) -> ComponentResult<SubtaskState> {
        self.subtask_state_in(HOST_ASYNC_INSTANCE_ID, subtask)
    }

    /// Takes the stored result of a completed subtask in `instance_id`.
    pub fn subtask_take_result_in(
        &mut self,
        instance_id: u64,
        subtask: u32,
    ) -> ComponentResult<Option<ComponentVal>> {
        let inst = self.instance_mut(instance_id)?;
        let entry = inst
            .subtasks
            .get_mut(&subtask)
            .ok_or_else(|| ComponentError::resource(format!("invalid subtask handle {subtask}")))?;
        Ok(entry.result.take())
    }

    /// Takes the stored result of a completed subtask in the host namespace.
    pub fn subtask_take_result(&mut self, subtask: u32) -> ComponentResult<Option<ComponentVal>> {
        self.subtask_take_result_in(HOST_ASYNC_INSTANCE_ID, subtask)
    }

    /// Cancels `subtask` in `instance_id` (`subtask.cancel`), returning the resulting
    /// [`SubtaskState`] code.
    pub fn subtask_cancel_in(&mut self, instance_id: u64, subtask: u32) -> ComponentResult<u32> {
        let new_state = {
            let inst = self.instance_mut(instance_id)?;
            let entry = inst.subtasks.get_mut(&subtask).ok_or_else(|| {
                ComponentError::resource(format!("invalid subtask handle {subtask}"))
            })?;
            match entry.state {
                SubtaskState::Starting => {
                    entry.state = SubtaskState::StartCancelled;
                    Some(SubtaskState::StartCancelled)
                }
                SubtaskState::Started => {
                    entry.state = SubtaskState::ReturnCancelled;
                    Some(SubtaskState::ReturnCancelled)
                }
                SubtaskState::Returned => return Ok(SubtaskState::Returned as u32),
                SubtaskState::StartCancelled | SubtaskState::ReturnCancelled => {
                    return Err(ComponentError::resource(format!(
                        "subtask {subtask} was already cancelled"
                    )));
                }
            }
        };
        let st = new_state.unwrap();
        self.notify_waitable(
            (instance_id, subtask),
            WaitableEvent {
                code: AsyncEventCode::Subtask,
                waitable: subtask,
                payload: st as u32,
            },
        );
        Ok(st as u32)
    }

    /// Cancels `subtask` in the host namespace (`subtask.cancel`).
    pub fn subtask_cancel(&mut self, subtask: u32) -> ComponentResult<u32> {
        self.subtask_cancel_in(HOST_ASYNC_INSTANCE_ID, subtask)
    }

    /// Drops a resolved subtask handle in `instance_id` (`subtask.drop`).
    pub fn subtask_drop_in(&mut self, instance_id: u64, subtask: u32) -> ComponentResult<()> {
        {
            let inst = self.instance(instance_id)?;
            let entry = inst.subtasks.get(&subtask).ok_or_else(|| {
                ComponentError::resource(format!("invalid subtask handle {subtask}"))
            })?;
            if !entry.state.is_resolved() {
                return Err(ComponentError::resource(format!(
                    "cannot drop unresolved subtask {subtask} in state {:?}",
                    entry.state
                )));
            }
        }
        self.instance_mut(instance_id)?.subtasks.remove(&subtask);
        self.detach_and_remove_waitable_in(instance_id, subtask);
        Ok(())
    }

    /// Drops a resolved subtask handle in the host namespace (`subtask.drop`).
    pub fn subtask_drop(&mut self, subtask: u32) -> ComponentResult<()> {
        self.subtask_drop_in(HOST_ASYNC_INSTANCE_ID, subtask)
    }

    // -------------------------------------------------------------------------
    // Error Contexts (`error-context.*`)
    // -------------------------------------------------------------------------

    /// Allocates a new `error-context` handle in `instance_id` storing `debug_message`.
    pub fn error_context_new_in(
        &mut self,
        instance_id: u64,
        debug_message: impl Into<String>,
    ) -> ComponentResult<u32> {
        let msg = debug_message.into();
        if msg.len() > self.max_debug_message_bytes {
            return Err(ComponentError::limit(format!(
                "error-context debug message length {} exceeds limit {}",
                msg.len(),
                self.max_debug_message_bytes
            )));
        }
        let id = self.alloc_error_context_id()?;
        let handle = self.alloc_handle_in(instance_id, HandleEntry::ErrorContext { id }, false)?;
        self.error_contexts
            .insert(id, ErrorContextEntry { msg, refcount: 1 });
        Ok(handle)
    }

    /// Allocates a new `error-context` handle in the host namespace storing `debug_message`.
    pub fn error_context_new(&mut self, debug_message: impl Into<String>) -> ComponentResult<u32> {
        self.error_context_new_in(HOST_ASYNC_INSTANCE_ID, debug_message)
    }

    /// Returns the debug message associated with `handle` in `instance_id`.
    pub fn error_context_debug_message_in(
        &self,
        instance_id: u64,
        handle: u32,
    ) -> ComponentResult<&str> {
        let Some(HandleEntry::ErrorContext { id }) =
            self.instance(instance_id)?.handles.get(&handle).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid error-context handle {handle}"
            )));
        };
        self.error_contexts
            .get(&id)
            .map(|e| e.msg.as_str())
            .ok_or_else(|| {
                ComponentError::resource(format!("invalid error-context handle {handle}"))
            })
    }

    /// Returns the debug message associated with `handle` in the host namespace.
    pub fn error_context_debug_message(&self, handle: u32) -> ComponentResult<&str> {
        self.error_context_debug_message_in(HOST_ASYNC_INSTANCE_ID, handle)
    }

    /// Drops an `error-context` handle in `instance_id` (`error-context.drop`).
    pub fn error_context_drop_in(&mut self, instance_id: u64, handle: u32) -> ComponentResult<()> {
        let Some(HandleEntry::ErrorContext { id }) =
            self.instance(instance_id)?.handles.get(&handle).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid error-context handle {handle}"
            )));
        };
        let _ = self.remove_handle_in(instance_id, handle);
        if let Some(entry) = self.error_contexts.get_mut(&id) {
            entry.refcount = entry.refcount.saturating_sub(1);
            if entry.refcount == 0 {
                self.error_contexts.remove(&id);
            }
        }
        Ok(())
    }

    /// Drops an `error-context` handle in the host namespace (`error-context.drop`).
    pub fn error_context_drop(&mut self, handle: u32) -> ComponentResult<()> {
        self.error_context_drop_in(HOST_ASYNC_INSTANCE_ID, handle)
    }
}

fn opt_val_types_compatible(a: Option<&ValType>, b: Option<&ValType>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(ta), Some(tb)) => std::ptr::eq(ta, tb) || crate::linker::val_types_compatible(ta, tb),
        _ => false,
    }
}

fn check_expected_elem_ty(
    actual: Option<&ValType>,
    expected: Option<&ValType>,
    op: &str,
) -> ComponentResult<()> {
    if !opt_val_types_compatible(actual, expected) {
        return Err(ComponentError::resource(format!(
            "{op}: payload type mismatch (expected {expected:?}, handle has {actual:?})"
        )));
    }
    Ok(())
}

fn validate_opt_val_against_type(
    val: Option<&ComponentVal>,
    ty: Option<&ValType>,
) -> ComponentResult<()> {
    match (val, ty) {
        (None, None) => Ok(()),
        (Some(v), Some(t)) if v.matches_type(t) => Ok(()),
        (Some(_), None) => Err(ComponentError::canon(
            "unit future/task does not accept a payload value",
        )),
        (None, Some(t)) => Err(ComponentError::canon(format!(
            "typed future/task requires a payload value of type {t:?}"
        ))),
        (Some(_), Some(t)) => Err(ComponentError::canon(format!(
            "value does not match expected type {t:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Wake, Waker};

    use super::*;
    use crate::resource::fresh_resource_type_id;
    use crate::value::ResourceHandle;

    struct CountWaker(AtomicUsize);

    impl Wake for CountWaker {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn stream_drop_readable_invokes_cleanup_hook_with_undelivered_own_items() {
        let mut tbl = AsyncStateTable::new(32, 8);
        let ty = fresh_resource_type_id();
        let (sr, sw) = tbl.stream_new(Some(ValType::Own(ty))).unwrap();

        let captured: Arc<Mutex<Vec<ComponentVal>>> = Arc::new(Mutex::new(Vec::new()));
        let cap_clone = Arc::clone(&captured);
        tbl.stream_set_on_readable_drop(sw, move |items| {
            cap_clone.lock().unwrap().extend(items);
        })
        .unwrap();

        let h1 = ResourceHandle::own(ty, 10, 10);
        let h2 = ResourceHandle::own(ty, 20, 20);
        let code = tbl
            .stream_write(sw, vec![ComponentVal::Own(h1), ComponentVal::Own(h2)])
            .unwrap();
        assert_eq!(AsyncResultCode::count(code), 2);
        assert_eq!(tbl.buffered_items(), 2);

        tbl.stream_drop_readable(sr).unwrap();
        assert_eq!(tbl.buffered_items(), 0);
        assert!(!tbl.stream_has_readable(sw).unwrap());

        let dropped = captured.lock().unwrap().clone();
        assert_eq!(dropped, vec![ComponentVal::Own(h1), ComponentVal::Own(h2)]);
        tbl.stream_drop_writable(sw).unwrap();
        assert_eq!(tbl.live_handles(), 0);
    }

    #[test]
    fn future_new_reserved_succeeds_under_full_buffer_pressure_and_releases_on_drop() {
        let mut tbl = AsyncStateTable::new(32, 4);
        let (sr, sw) = tbl.stream_new(Some(ValType::U8)).unwrap();
        let (fr, fw) = tbl.future_new_reserved(Some(ValType::U32)).unwrap();
        assert_eq!(tbl.buffered_items(), 1);

        // Fill the remaining 3 slots of the 4-slot table.
        let code = tbl
            .stream_write(
                sw,
                vec![
                    ComponentVal::U8(1),
                    ComponentVal::U8(2),
                    ComponentVal::U8(3),
                ],
            )
            .unwrap();
        assert_eq!(AsyncResultCode::count(code), 3);
        assert_eq!(tbl.buffered_items(), 4);

        // Reserved future write must succeed even while buffered_items == max_buffered_items.
        let fcode = tbl.future_write(fw, Some(ComponentVal::U32(99))).unwrap();
        assert_eq!(fcode, AsyncResultCode::COMPLETED);
        assert_eq!(tbl.buffered_items(), 4);

        // Dropping a reserved future without writing releases its reserved slot.
        let (code_r, items) = tbl.stream_read(sr, 3).unwrap();
        assert_eq!(AsyncResultCode::count(code_r), 3);
        assert_eq!(items.len(), 3);
        assert_eq!(tbl.buffered_items(), 1);

        let (fr2, fw2) = tbl.future_new_reserved(Some(ValType::U32)).unwrap();
        assert_eq!(tbl.buffered_items(), 2);
        tbl.future_drop_writable(fw2).unwrap();
        assert_eq!(tbl.buffered_items(), 1);
        tbl.future_drop_readable(fr2).unwrap();

        let (r_code, val) = tbl.future_read(fr).unwrap();
        assert_eq!(r_code, AsyncResultCode::COMPLETED);
        assert_eq!(val, Some(ComponentVal::U32(99)));
        assert_eq!(tbl.buffered_items(), 0);

        tbl.future_drop_readable(fr).unwrap();
        tbl.future_drop_writable(fw).unwrap();
        tbl.stream_drop_readable(sr).unwrap();
        tbl.stream_drop_writable(sw).unwrap();
        assert_eq!(tbl.live_handles(), 0);
    }

    #[test]
    fn buffer_waker_fires_when_buffered_space_frees() {
        let mut tbl = AsyncStateTable::new(32, 2);
        let (sr, sw) = tbl.stream_new(Some(ValType::U8)).unwrap();
        tbl.stream_write(sw, vec![ComponentVal::U8(7), ComponentVal::U8(8)])
            .unwrap();

        let wakes = Arc::new(CountWaker(AtomicUsize::new(0)));
        let tok = tbl.register_buffer_waker(Waker::from(Arc::clone(&wakes)));
        tbl.unregister_buffer_waker(tok);
        let _tok2 = tbl.register_buffer_waker(Waker::from(Arc::clone(&wakes)));

        let _ = tbl.stream_read(sr, 1).unwrap();
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn stream_u8_byte_storage_parity_backpressure_cancel_and_drop_hook() {
        let mut tbl = AsyncStateTable::new(32, 64);
        let (sr, sw) = tbl.stream_new_with_capacity(Some(ValType::U8), 6).unwrap();

        // 1) Mixed byte-slice write + generic ComponentVal read and vice versa.
        let code = tbl.stream_write_bytes(sw, b"abcd").unwrap();
        assert_eq!(AsyncResultCode::status(code), AsyncResultCode::COMPLETED);
        assert_eq!(AsyncResultCode::count(code), 4);
        assert_eq!(tbl.buffered_items(), 4);

        let (rc, vals) = tbl.stream_read(sr, 2).unwrap();
        assert_eq!(AsyncResultCode::count(rc), 2);
        assert_eq!(vals, vec![ComponentVal::U8(b'a'), ComponentVal::U8(b'b')]);
        assert_eq!(tbl.buffered_items(), 2);

        // 2) Capacity backpressure: 2 bytes buffered, capacity 6 -> 4 slots free, writing 6 fits 4.
        let code2 = tbl.stream_write_bytes(sw, b"efghij").unwrap();
        assert_eq!(AsyncResultCode::count(code2), 4);
        assert_eq!(tbl.buffered_items(), 6);

        // Next write blocks when full; stream_cancel_write rolls back cleanly.
        let blocked_w = tbl.stream_write_bytes(sw, b"kl").unwrap();
        assert!(AsyncResultCode::is_blocked(blocked_w));
        let cancel_w = tbl.stream_cancel_write(sw).unwrap();
        assert_eq!(
            AsyncResultCode::status(cancel_w),
            AsyncResultCode::CANCELLED
        );
        assert_eq!(AsyncResultCode::count(cancel_w), 0);

        // 3) Read remaining 6 bytes via zero-boxing byte read.
        let (rc2, bytes) = tbl.stream_read_bytes(sr, 16).unwrap();
        assert_eq!(AsyncResultCode::count(rc2), 6);
        assert_eq!(bytes, b"cdefgh");
        assert_eq!(tbl.buffered_items(), 0);

        // 4) Blocked read woken by byte write delivers via stream_take_delivered_bytes.
        let ws = tbl.waitable_set_new().unwrap();
        tbl.waitable_join(sr, ws).unwrap();
        let (br, empty) = tbl.stream_read_bytes(sr, 4).unwrap();
        assert!(AsyncResultCode::is_blocked(br));
        assert!(empty.is_empty());

        let wc = tbl.stream_write_bytes(sw, b"xyz").unwrap();
        assert_eq!(AsyncResultCode::count(wc), 3);
        let ev = tbl.waitable_set_poll(ws).unwrap().expect("read ready");
        assert_eq!(ev.code, AsyncEventCode::StreamRead);
        assert_eq!(AsyncResultCode::count(ev.payload), 3);
        assert_eq!(tbl.stream_take_delivered_bytes(sr).unwrap(), b"xyz");
        tbl.waitable_join(sr, 0).unwrap();
        tbl.waitable_set_drop(ws).unwrap();

        // 5) on_readable_drop receives undelivered buffered bytes when readable drops.
        let captured = Arc::new(Mutex::new(Vec::new()));
        let cap_clone = Arc::clone(&captured);
        tbl.stream_set_on_readable_drop(sw, move |items| {
            cap_clone.lock().unwrap().extend(items);
        })
        .unwrap();
        tbl.stream_write_bytes(sw, b"pq").unwrap();
        tbl.stream_drop_readable(sr).unwrap();
        assert_eq!(tbl.buffered_items(), 0);
        assert_eq!(
            *captured.lock().unwrap(),
            vec![ComponentVal::U8(b'p'), ComponentVal::U8(b'q')]
        );
        tbl.stream_drop_writable(sw).unwrap();
        assert_eq!(tbl.live_handles(), 0);
    }
}
