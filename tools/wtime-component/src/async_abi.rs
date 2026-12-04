//! Component Model Async (WASI `0.3` preview) deterministic handle table, waitable sets,
//! futures, streams, subtasks, error contexts, and Canonical ABI result-code packing helpers.
//!
//! Designed with `#![forbid(unsafe_code)]`, zero external dependencies, and strict handle and
//! buffer limits so it can be shared directly by both the interpreter component runtime
//! (`wtime-component`) and native AOT component runtimes (`wtime-component-host`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::types::{ComponentError, ComponentResult, ValType};
use crate::value::ComponentVal;

/// Default maximum total live handles across futures, streams, waitable sets, subtasks, and
/// error contexts in an [`AsyncStateTable`].
pub const DEFAULT_MAX_ASYNC_HANDLES: usize = 65_536;

/// Default maximum total buffered items across all futures and streams in an [`AsyncStateTable`].
pub const DEFAULT_MAX_ASYNC_BUFFERED_ITEMS: usize = 65_536;

/// Default maximum UTF-8 byte length of an `error-context` debug message (`64 KiB`).
pub const DEFAULT_MAX_ERROR_CONTEXT_BYTES: usize = 64 * 1024;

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
    ErrorContext,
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

#[derive(Clone, Debug)]
struct FutureChannel {
    elem_ty: Option<ValType>,
    readable: Option<u32>,
    writable: Option<u32>,
    state: FutureState,
}

#[derive(Clone, Debug)]
struct StreamChannel {
    elem_ty: Option<ValType>,
    readable: Option<u32>,
    writable: Option<u32>,
    capacity: usize,
    buffer: VecDeque<ComponentVal>,
    pending_read_max: Option<usize>,
    delivered_read: Vec<ComponentVal>,
    pending_write_waiting: bool,
}

#[derive(Clone, Debug, Default)]
struct WaitableSetEntry {
    members: BTreeSet<u32>,
    events: VecDeque<WaitableEvent>,
}

#[derive(Clone, Debug)]
struct SubtaskEntry {
    state: SubtaskState,
    result: Option<ComponentVal>,
}

/// Deterministic, bounded state table backing Component Model Async (`0.3` preview) handles:
/// futures, streams, waitable sets, subtasks, error contexts, backpressure, and task returns.
#[derive(Clone, Debug)]
pub struct AsyncStateTable {
    max_handles: usize,
    max_buffered_items: usize,
    max_debug_message_bytes: usize,
    next_handle: u32,
    next_channel: u32,
    buffered_items: usize,

    handles: BTreeMap<u32, HandleEntry>,
    waitables: BTreeMap<u32, WaitableMeta>,
    futures: BTreeMap<u32, FutureChannel>,
    streams: BTreeMap<u32, StreamChannel>,
    waitable_sets: BTreeMap<u32, WaitableSetEntry>,
    subtasks: BTreeMap<u32, SubtaskEntry>,
    error_contexts: BTreeMap<u32, String>,

    task_backpressure: bool,
    last_task_return: Option<Option<ComponentVal>>,
}

impl Default for AsyncStateTable {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_ASYNC_HANDLES, DEFAULT_MAX_ASYNC_BUFFERED_ITEMS)
    }
}

impl AsyncStateTable {
    /// Creates an empty [`AsyncStateTable`] enforcing `max_handles` and `max_buffered_items`.
    pub fn new(max_handles: usize, max_buffered_items: usize) -> Self {
        Self {
            max_handles,
            max_buffered_items,
            max_debug_message_bytes: DEFAULT_MAX_ERROR_CONTEXT_BYTES,
            next_handle: 1,
            next_channel: 1,
            buffered_items: 0,
            handles: BTreeMap::new(),
            waitables: BTreeMap::new(),
            futures: BTreeMap::new(),
            streams: BTreeMap::new(),
            waitable_sets: BTreeMap::new(),
            subtasks: BTreeMap::new(),
            error_contexts: BTreeMap::new(),
            task_backpressure: false,
            last_task_return: None,
        }
    }

    /// Overrides the maximum byte length allowed for `error-context.new` debug messages.
    pub fn with_max_debug_message_bytes(mut self, max_bytes: usize) -> Self {
        self.max_debug_message_bytes = max_bytes;
        self
    }

    /// Returns the total number of currently live handles in this table.
    pub fn live_handles(&self) -> usize {
        self.handles.len()
    }

    /// Returns the total number of currently buffered items across all futures and streams.
    pub fn buffered_items(&self) -> usize {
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

    /// Sets the component instance's `task.backpressure` flag.
    pub fn set_backpressure(&mut self, enabled: bool) {
        self.task_backpressure = enabled;
    }

    /// Returns the current `task.backpressure` flag value.
    pub const fn backpressure(&self) -> bool {
        self.task_backpressure
    }

    /// Records the result delivered by `canon task.return`.
    pub fn set_task_return(&mut self, value: Option<ComponentVal>) {
        self.last_task_return = Some(value);
    }

    /// Takes the result delivered by `canon task.return`, if any.
    pub fn take_task_return(&mut self) -> Option<Option<ComponentVal>> {
        self.last_task_return.take()
    }

    // -------------------------------------------------------------------------
    // Internal Handle & Event Delivery Helpers
    // -------------------------------------------------------------------------

    fn ensure_handle_capacity(&self, needed: usize) -> ComponentResult<()> {
        if self.handles.len().saturating_add(needed) > self.max_handles {
            return Err(ComponentError::limit(format!(
                "async handle limit {} exceeded (live {}, requesting {needed})",
                self.max_handles,
                self.handles.len()
            )));
        }
        Ok(())
    }

    fn alloc_handle(&mut self, entry: HandleEntry, is_waitable: bool) -> ComponentResult<u32> {
        self.ensure_handle_capacity(1)?;
        let handle = self.next_handle;
        self.next_handle = self
            .next_handle
            .checked_add(1)
            .ok_or_else(|| ComponentError::limit("async handle ID space exhausted"))?;
        self.handles.insert(handle, entry);
        if is_waitable {
            self.waitables.insert(handle, WaitableMeta::default());
        }
        Ok(handle)
    }

    fn alloc_channel_id(&mut self) -> ComponentResult<u32> {
        let id = self.next_channel;
        self.next_channel = self
            .next_channel
            .checked_add(1)
            .ok_or_else(|| ComponentError::limit("async channel ID space exhausted"))?;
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
        self.buffered_items = self.buffered_items.saturating_sub(count);
    }

    fn notify_waitable(&mut self, waitable: u32, event: WaitableEvent) {
        let joined = self.waitables.get(&waitable).and_then(|m| m.joined_set);
        if let Some(set_id) = joined {
            if let Some(set) = self.waitable_sets.get_mut(&set_id) {
                set.events.push_back(event);
            }
        } else if let Some(meta) = self.waitables.get_mut(&waitable) {
            meta.pending_event = Some(event);
        }
    }

    fn detach_and_remove_waitable(&mut self, waitable: u32) {
        if let Some(meta) = self.waitables.remove(&waitable)
            && let Some(set_id) = meta.joined_set
            && let Some(set) = self.waitable_sets.get_mut(&set_id)
        {
            set.members.remove(&waitable);
            set.events.retain(|ev| ev.waitable != waitable);
        }
        self.handles.remove(&waitable);
    }

    // -------------------------------------------------------------------------
    // Futures (`future.*`)
    // -------------------------------------------------------------------------

    /// Allocates a new future `(readable, writable)` handle pair for optional element type `elem_ty`.
    pub fn future_new(&mut self, elem_ty: Option<ValType>) -> ComponentResult<(u32, u32)> {
        self.ensure_handle_capacity(2)?;
        let channel_id = self.alloc_channel_id()?;
        let readable = self.alloc_handle(HandleEntry::FutureReadable { channel_id }, true)?;
        let writable = self.alloc_handle(HandleEntry::FutureWritable { channel_id }, true)?;
        self.futures.insert(
            channel_id,
            FutureChannel {
                elem_ty,
                readable: Some(readable),
                writable: Some(writable),
                state: FutureState::Empty,
            },
        );
        Ok((readable, writable))
    }

    /// Returns the element [`ValType`] of a future handle (readable or writable).
    pub fn future_elem_type(&self, handle: u32) -> ComponentResult<Option<&ValType>> {
        let channel_id = match self.handles.get(&handle) {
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
        Ok(ch.elem_ty.as_ref())
    }

    /// Writes `value` to a future's writable end using single-shot buffered delivery (or immediate
    /// rendezvous if a reader is already waiting).
    ///
    /// Returns [`AsyncResultCode::COMPLETED`] on delivery/buffering or [`AsyncResultCode::DROPPED`]
    /// if the readable end has already been dropped.
    pub fn future_write(
        &mut self,
        writable: u32,
        value: Option<ComponentVal>,
    ) -> ComponentResult<u32> {
        self.future_write_impl(writable, value, false)
    }

    /// Writes `value` to a future's writable end in strict rendezvous mode: if no reader is
    /// currently pending, buffers `value` as a pending write and returns [`AsyncResultCode::BLOCKED`]
    /// until the reader reads (emitting [`AsyncEventCode::FutureWrite`]) or the write is cancelled.
    pub fn future_write_rendezvous(
        &mut self,
        writable: u32,
        value: Option<ComponentVal>,
    ) -> ComponentResult<u32> {
        self.future_write_impl(writable, value, true)
    }

    fn future_write_impl(
        &mut self,
        writable: u32,
        value: Option<ComponentVal>,
        rendezvous: bool,
    ) -> ComponentResult<u32> {
        let Some(HandleEntry::FutureWritable { channel_id }) = self.handles.get(&writable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid future writable handle {writable}"
            )));
        };

        // Validate value against channel element type and check current state before mutating.
        let (readable_opt, is_pending_read, is_empty) = {
            let ch = self
                .futures
                .get(&channel_id)
                .ok_or_else(|| ComponentError::resource("future channel missing"))?;
            validate_opt_val_against_type(value.as_ref(), ch.elem_ty.as_ref())?;
            if ch.readable.is_none() {
                return Ok(AsyncResultCode::DROPPED);
            }
            match ch.state {
                FutureState::Empty => (ch.readable, false, true),
                FutureState::PendingRead => (ch.readable, true, false),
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

        self.add_buffered(1)?;
        if is_pending_read {
            if let Some(ch) = self.futures.get_mut(&channel_id) {
                ch.state = FutureState::DeliveredToReader(value);
            }
            if let Some(r) = readable_opt {
                self.notify_waitable(
                    r,
                    WaitableEvent {
                        code: AsyncEventCode::FutureRead,
                        waitable: r,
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

    /// Reads from a future's readable end.
    ///
    /// Returns `(AsyncResultCode::COMPLETED, value)` if a value is ready, `(AsyncResultCode::DROPPED, None)`
    /// if the writable end was dropped before writing, or `(AsyncResultCode::BLOCKED, None)` if no
    /// writer has delivered a value yet.
    pub fn future_read(&mut self, readable: u32) -> ComponentResult<(u32, Option<ComponentVal>)> {
        let Some(HandleEntry::FutureReadable { channel_id }) = self.handles.get(&readable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid future readable handle {readable}"
            )));
        };

        enum Action {
            TakeReady(Option<ComponentVal>),
            TakePendingWrite {
                val: Option<ComponentVal>,
                writable: Option<u32>,
            },
            Dropped,
            Block,
        }

        let action = {
            let ch = self
                .futures
                .get_mut(&channel_id)
                .ok_or_else(|| ComponentError::resource("future channel missing"))?;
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
                if let Some(w) = writable {
                    self.notify_waitable(
                        w,
                        WaitableEvent {
                            code: AsyncEventCode::FutureWrite,
                            waitable: w,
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

    /// Retrieves the value delivered to a previously blocked `future_read` after a
    /// [`AsyncEventCode::FutureRead`] notification arrived.
    pub fn future_take_delivered(
        &mut self,
        readable: u32,
    ) -> ComponentResult<Option<ComponentVal>> {
        let Some(HandleEntry::FutureReadable { channel_id }) = self.handles.get(&readable).copied()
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

    /// Cancels a pending read on a future's readable end (`future.cancel-read`).
    pub fn future_cancel_read(&mut self, readable: u32) -> ComponentResult<u32> {
        let Some(HandleEntry::FutureReadable { channel_id }) = self.handles.get(&readable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid future readable handle {readable}"
            )));
        };
        let ch = self
            .futures
            .get_mut(&channel_id)
            .ok_or_else(|| ComponentError::resource("future channel missing"))?;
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

    /// Cancels a pending write on a future's writable end (`future.cancel-write`).
    pub fn future_cancel_write(&mut self, writable: u32) -> ComponentResult<u32> {
        let Some(HandleEntry::FutureWritable { channel_id }) = self.handles.get(&writable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid future writable handle {writable}"
            )));
        };
        let ch = self
            .futures
            .get_mut(&channel_id)
            .ok_or_else(|| ComponentError::resource("future channel missing"))?;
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

    /// Drops the readable end of a future (`future.drop-readable`).
    pub fn future_drop_readable(&mut self, readable: u32) -> ComponentResult<()> {
        let Some(HandleEntry::FutureReadable { channel_id }) = self.handles.get(&readable).copied()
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
            if matches!(ch.state, FutureState::PendingRead) {
                return Err(ComponentError::resource(
                    "cannot drop future readable handle while a read is pending",
                ));
            }
            ch.readable = None;
            let (notify, buffered) = match std::mem::replace(&mut ch.state, FutureState::Completed)
            {
                FutureState::PendingWrite(_) => (ch.writable, 1usize),
                FutureState::ValueReady(_) | FutureState::DeliveredToReader(_) => (None, 1usize),
                other => {
                    ch.state = other;
                    (None, 0usize)
                }
            };
            (notify, buffered, ch.writable.is_none())
        };

        if drop_buffered > 0 {
            self.sub_buffered(drop_buffered);
        }
        self.detach_and_remove_waitable(readable);
        if let Some(w) = notify_writer {
            self.notify_waitable(
                w,
                WaitableEvent {
                    code: AsyncEventCode::FutureWrite,
                    waitable: w,
                    payload: AsyncResultCode::DROPPED,
                },
            );
        }
        if remove_channel {
            self.futures.remove(&channel_id);
        }
        Ok(())
    }

    /// Drops the writable end of a future (`future.drop-writable`).
    ///
    /// If no value was written yet and a reader is currently pending, immediately notifies the
    /// reader with [`AsyncEventCode::FutureRead`] and payload [`AsyncResultCode::DROPPED`].
    pub fn future_drop_writable(&mut self, writable: u32) -> ComponentResult<()> {
        let Some(HandleEntry::FutureWritable { channel_id }) = self.handles.get(&writable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid future writable handle {writable}"
            )));
        };

        let (notify_reader, remove_channel) = {
            let ch = self
                .futures
                .get_mut(&channel_id)
                .ok_or_else(|| ComponentError::resource("future channel missing"))?;
            if matches!(ch.state, FutureState::PendingWrite(_)) {
                return Err(ComponentError::resource(
                    "cannot drop future writable handle while a write is pending",
                ));
            }
            ch.writable = None;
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
            (notify, ch.readable.is_none())
        };

        self.detach_and_remove_waitable(writable);
        if let Some(r) = notify_reader {
            self.notify_waitable(
                r,
                WaitableEvent {
                    code: AsyncEventCode::FutureRead,
                    waitable: r,
                    payload: AsyncResultCode::DROPPED,
                },
            );
        }
        if remove_channel {
            self.futures.remove(&channel_id);
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Streams (`stream.*`)
    // -------------------------------------------------------------------------

    /// Allocates a new stream `(readable, writable)` handle pair for optional element type `elem_ty`
    /// with default per-stream capacity (`max_buffered_items`).
    pub fn stream_new(&mut self, elem_ty: Option<ValType>) -> ComponentResult<(u32, u32)> {
        self.stream_new_with_capacity(elem_ty, self.max_buffered_items)
    }

    /// Allocates a new stream `(readable, writable)` handle pair with an explicit per-stream FIFO
    /// capacity cap (clamped to `max_buffered_items`).
    pub fn stream_new_with_capacity(
        &mut self,
        elem_ty: Option<ValType>,
        capacity: usize,
    ) -> ComponentResult<(u32, u32)> {
        self.ensure_handle_capacity(2)?;
        let channel_id = self.alloc_channel_id()?;
        let readable = self.alloc_handle(HandleEntry::StreamReadable { channel_id }, true)?;
        let writable = self.alloc_handle(HandleEntry::StreamWritable { channel_id }, true)?;
        self.streams.insert(
            channel_id,
            StreamChannel {
                elem_ty,
                readable: Some(readable),
                writable: Some(writable),
                capacity: capacity.min(self.max_buffered_items),
                buffer: VecDeque::new(),
                pending_read_max: None,
                delivered_read: Vec::new(),
                pending_write_waiting: false,
            },
        );
        Ok((readable, writable))
    }

    /// Returns the element [`ValType`] of a stream handle (readable or writable).
    pub fn stream_elem_type(&self, handle: u32) -> ComponentResult<Option<&ValType>> {
        let channel_id = match self.handles.get(&handle) {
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
        Ok(ch.elem_ty.as_ref())
    }

    /// Writes `items` into a stream's writable end (`stream.write`).
    ///
    /// Returns:
    /// - `(written << 4) | COMPLETED` when one or more items were accepted (or 0 for empty writes),
    /// - `DROPPED` if the readable end has been dropped,
    /// - `BLOCKED` if the stream's per-channel capacity is currently full (marking the writer
    ///   waiting until a reader drains space).
    pub fn stream_write(
        &mut self,
        writable: u32,
        items: Vec<ComponentVal>,
    ) -> ComponentResult<u32> {
        let Some(HandleEntry::StreamWritable { channel_id }) = self.handles.get(&writable).copied()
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
            if ch.pending_write_waiting {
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
                ch.capacity.saturating_sub(ch.buffer.len()),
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
                ch.delivered_read = delivered;
                for item in remaining.into_iter().take(extra_count) {
                    ch.buffer.push_back(item);
                }
            }

            let total_written = u32::try_from(deliver_count + extra_count)
                .map_err(|_| ComponentError::canon("stream write count overflow"))?;
            let read_count_u32 = u32::try_from(deliver_count)
                .map_err(|_| ComponentError::canon("stream read count overflow"))?;
            if let Some(r) = readable_opt {
                self.notify_waitable(
                    r,
                    WaitableEvent {
                        code: AsyncEventCode::StreamRead,
                        waitable: r,
                        payload: AsyncResultCode::completed(read_count_u32)?,
                    },
                );
            }
            return AsyncResultCode::completed(total_written);
        }

        // No pending reader: buffer up to channel capacity and global limit.
        if ch_free == 0 {
            if let Some(ch) = self.streams.get_mut(&channel_id) {
                ch.pending_write_waiting = true;
            }
            return Ok(AsyncResultCode::BLOCKED);
        }
        if global_free == 0 {
            return Err(ComponentError::limit(format!(
                "async buffered item limit {} exceeded",
                self.max_buffered_items
            )));
        }

        let accept = items.len().min(ch_free).min(global_free);
        self.add_buffered(accept)?;
        if let Some(ch) = self.streams.get_mut(&channel_id) {
            for item in items.into_iter().take(accept) {
                ch.buffer.push_back(item);
            }
        }
        let accept_u32 = u32::try_from(accept)
            .map_err(|_| ComponentError::canon("stream write count overflow"))?;
        AsyncResultCode::completed(accept_u32)
    }

    /// Reads up to `max_items` from a stream's readable end (`stream.read`).
    ///
    /// Returns:
    /// - `((n << 4) | COMPLETED, items)` when items were immediately read from the FIFO buffer,
    /// - `(DROPPED, vec![])` when the buffer is empty and the writable end has been dropped (EOF),
    /// - `(BLOCKED, vec![])` when the buffer is empty and the writable end is still open.
    pub fn stream_read(
        &mut self,
        readable: u32,
        max_items: usize,
    ) -> ComponentResult<(u32, Vec<ComponentVal>)> {
        let Some(HandleEntry::StreamReadable { channel_id }) = self.handles.get(&readable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid stream readable handle {readable}"
            )));
        };

        let (result_code, out, wake_writer) = {
            let ch = self
                .streams
                .get_mut(&channel_id)
                .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
            if ch.pending_read_max.is_some() {
                return Err(ComponentError::resource(
                    "stream readable end already has a pending read",
                ));
            }
            if !ch.delivered_read.is_empty() {
                let take_n = max_items.min(ch.delivered_read.len());
                let drained: Vec<ComponentVal> = ch.delivered_read.drain(..take_n).collect();
                let n_u32 = u32::try_from(drained.len())
                    .map_err(|_| ComponentError::canon("stream read count overflow"))?;
                (AsyncResultCode::completed(n_u32)?, drained, None)
            } else if max_items == 0 {
                if ch.buffer.is_empty() && ch.writable.is_none() {
                    (AsyncResultCode::DROPPED, Vec::new(), None)
                } else {
                    (AsyncResultCode::completed(0)?, Vec::new(), None)
                }
            } else if !ch.buffer.is_empty() {
                let take_n = max_items.min(ch.buffer.len());
                let mut drained = Vec::with_capacity(take_n);
                for _ in 0..take_n {
                    if let Some(item) = ch.buffer.pop_front() {
                        drained.push(item);
                    }
                }
                let wake = if ch.pending_write_waiting && ch.buffer.len() < ch.capacity {
                    ch.pending_write_waiting = false;
                    ch.writable
                } else {
                    None
                };
                let n_u32 = u32::try_from(drained.len())
                    .map_err(|_| ComponentError::canon("stream read count overflow"))?;
                (AsyncResultCode::completed(n_u32)?, drained, wake)
            } else if ch.writable.is_none() {
                (AsyncResultCode::DROPPED, Vec::new(), None)
            } else {
                ch.pending_read_max = Some(max_items);
                (AsyncResultCode::BLOCKED, Vec::new(), None)
            }
        };

        if !out.is_empty() {
            self.sub_buffered(out.len());
        }
        if let Some(w) = wake_writer {
            self.notify_waitable(
                w,
                WaitableEvent {
                    code: AsyncEventCode::StreamWrite,
                    waitable: w,
                    payload: AsyncResultCode::COMPLETED,
                },
            );
        }
        Ok((result_code, out))
    }

    /// Retrieves items delivered to a previously blocked `stream_read` after a
    /// [`AsyncEventCode::StreamRead`] notification arrived.
    pub fn stream_take_delivered(&mut self, readable: u32) -> ComponentResult<Vec<ComponentVal>> {
        let Some(HandleEntry::StreamReadable { channel_id }) = self.handles.get(&readable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid stream readable handle {readable}"
            )));
        };
        let ch = self
            .streams
            .get_mut(&channel_id)
            .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
        let delivered = std::mem::take(&mut ch.delivered_read);
        self.sub_buffered(delivered.len());
        Ok(delivered)
    }

    /// Cancels a pending read on a stream's readable end (`stream.cancel-read`).
    pub fn stream_cancel_read(&mut self, readable: u32) -> ComponentResult<u32> {
        let Some(HandleEntry::StreamReadable { channel_id }) = self.handles.get(&readable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid stream readable handle {readable}"
            )));
        };
        let ch = self
            .streams
            .get_mut(&channel_id)
            .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
        if ch.pending_read_max.take().is_some() {
            Ok(AsyncResultCode::CANCELLED)
        } else if !ch.delivered_read.is_empty() {
            let n = u32::try_from(ch.delivered_read.len())
                .map_err(|_| ComponentError::canon("stream read count overflow"))?;
            AsyncResultCode::completed(n)
        } else if ch.writable.is_none() && ch.buffer.is_empty() {
            Ok(AsyncResultCode::DROPPED)
        } else {
            Err(ComponentError::resource(
                "stream.cancel-read called with no pending read",
            ))
        }
    }

    /// Cancels a pending write on a stream's writable end (`stream.cancel-write`).
    pub fn stream_cancel_write(&mut self, writable: u32) -> ComponentResult<u32> {
        let Some(HandleEntry::StreamWritable { channel_id }) = self.handles.get(&writable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid stream writable handle {writable}"
            )));
        };
        let ch = self
            .streams
            .get_mut(&channel_id)
            .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
        if ch.pending_write_waiting {
            ch.pending_write_waiting = false;
            Ok(AsyncResultCode::CANCELLED)
        } else if ch.readable.is_none() {
            Ok(AsyncResultCode::DROPPED)
        } else {
            Err(ComponentError::resource(
                "stream.cancel-write called with no pending write",
            ))
        }
    }

    /// Drops the readable end of a stream (`stream.drop-readable`).
    pub fn stream_drop_readable(&mut self, readable: u32) -> ComponentResult<()> {
        let Some(HandleEntry::StreamReadable { channel_id }) = self.handles.get(&readable).copied()
        else {
            return Err(ComponentError::resource(format!(
                "invalid stream readable handle {readable}"
            )));
        };

        let (notify_writer, dropped_items, remove_channel) = {
            let ch = self
                .streams
                .get_mut(&channel_id)
                .ok_or_else(|| ComponentError::resource("stream channel missing"))?;
            if ch.pending_read_max.is_some() {
                return Err(ComponentError::resource(
                    "cannot drop stream readable handle while a read is pending",
                ));
            }
            ch.readable = None;
            let dropped_items = ch.buffer.len() + ch.delivered_read.len();
            ch.buffer.clear();
            ch.delivered_read.clear();
            let notify = if ch.pending_write_waiting {
                ch.pending_write_waiting = false;
                ch.writable
            } else {
                None
            };
            (notify, dropped_items, ch.writable.is_none())
        };

        if dropped_items > 0 {
            self.sub_buffered(dropped_items);
        }
        self.detach_and_remove_waitable(readable);
        if let Some(w) = notify_writer {
            self.notify_waitable(
                w,
                WaitableEvent {
                    code: AsyncEventCode::StreamWrite,
                    waitable: w,
                    payload: AsyncResultCode::DROPPED,
                },
            );
        }
        if remove_channel {
            self.streams.remove(&channel_id);
        }
        Ok(())
    }

    /// Drops the writable end of a stream (`stream.drop-writable`).
    ///
    /// If the FIFO buffer is empty and a reader is currently pending, notifies the reader with
    /// [`AsyncEventCode::StreamRead`] and payload [`AsyncResultCode::DROPPED`] (EOF).
    pub fn stream_drop_writable(&mut self, writable: u32) -> ComponentResult<()> {
        let Some(HandleEntry::StreamWritable { channel_id }) = self.handles.get(&writable).copied()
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
            if ch.pending_write_waiting {
                return Err(ComponentError::resource(
                    "cannot drop stream writable handle while a write is pending",
                ));
            }
            ch.writable = None;
            let notify = if ch.pending_read_max.is_some() && ch.buffer.is_empty() {
                ch.pending_read_max = None;
                ch.readable
            } else {
                None
            };
            (notify, ch.readable.is_none())
        };

        self.detach_and_remove_waitable(writable);
        if let Some(r) = notify_reader {
            self.notify_waitable(
                r,
                WaitableEvent {
                    code: AsyncEventCode::StreamRead,
                    waitable: r,
                    payload: AsyncResultCode::DROPPED,
                },
            );
        }
        if remove_channel {
            self.streams.remove(&channel_id);
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Waitable Sets (`waitable-set.*`, `waitable.join`)
    // -------------------------------------------------------------------------

    /// Allocates a new empty waitable set (`waitable-set.new`).
    pub fn waitable_set_new(&mut self) -> ComponentResult<u32> {
        let handle = self.alloc_handle(HandleEntry::WaitableSet, false)?;
        self.waitable_sets
            .insert(handle, WaitableSetEntry::default());
        Ok(handle)
    }

    /// Joins `waitable` to waitable set `set`, or detaches it from its current set when `set == 0`
    /// (`waitable.join`).
    pub fn waitable_join(&mut self, waitable: u32, set: u32) -> ComponentResult<()> {
        if !self.waitables.contains_key(&waitable) {
            return Err(ComponentError::resource(format!(
                "handle {waitable} is not a valid waitable"
            )));
        }
        if set != 0 && !self.waitable_sets.contains_key(&set) {
            return Err(ComponentError::resource(format!(
                "invalid waitable-set handle {set}"
            )));
        }

        // Detach from any previous set, preserving any undelivered event for this waitable.
        let prev_set = self.waitables.get(&waitable).and_then(|m| m.joined_set);
        let mut carried_event = None;
        if let Some(old_set_id) = prev_set
            && let Some(old_set) = self.waitable_sets.get_mut(&old_set_id)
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
        }

        if let Some(meta) = self.waitables.get_mut(&waitable) {
            if let Some(ev) = carried_event {
                meta.pending_event = Some(ev);
            }
            if set == 0 {
                meta.joined_set = None;
                return Ok(());
            }
            meta.joined_set = Some(set);
            let pending = meta.pending_event.take();
            if let Some(target_set) = self.waitable_sets.get_mut(&set) {
                target_set.members.insert(waitable);
                if let Some(ev) = pending {
                    target_set.events.push_back(ev);
                }
            }
        }
        Ok(())
    }

    /// Polls `set` for the next ready [`WaitableEvent`] without blocking (`waitable-set.poll`).
    pub fn waitable_set_poll(&mut self, set: u32) -> ComponentResult<Option<WaitableEvent>> {
        let entry = self.waitable_sets.get_mut(&set).ok_or_else(|| {
            ComponentError::resource(format!("invalid waitable-set handle {set}"))
        })?;
        Ok(entry.events.pop_front())
    }

    /// Drops `set` (`waitable-set.drop`), rejecting the drop if any waitables are still joined.
    pub fn waitable_set_drop(&mut self, set: u32) -> ComponentResult<()> {
        let entry = self.waitable_sets.get(&set).ok_or_else(|| {
            ComponentError::resource(format!("invalid waitable-set handle {set}"))
        })?;
        if !entry.members.is_empty() {
            return Err(ComponentError::resource(format!(
                "cannot drop waitable-set {set} with {} live joined waitable(s)",
                entry.members.len()
            )));
        }
        self.waitable_sets.remove(&set);
        self.handles.remove(&set);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Subtasks (`subtask.*`)
    // -------------------------------------------------------------------------

    /// Allocates a new subtask handle in [`SubtaskState::Starting`].
    pub fn subtask_new(&mut self) -> ComponentResult<u32> {
        let handle = self.alloc_handle(HandleEntry::Subtask, true)?;
        self.subtasks.insert(
            handle,
            SubtaskEntry {
                state: SubtaskState::Starting,
                result: None,
            },
        );
        Ok(handle)
    }

    /// Transitions a subtask from [`SubtaskState::Starting`] to [`SubtaskState::Started`],
    /// notifying any joined waitable set.
    pub fn subtask_start(&mut self, subtask: u32) -> ComponentResult<()> {
        let entry = self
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
            subtask,
            WaitableEvent {
                code: AsyncEventCode::Subtask,
                waitable: subtask,
                payload: SubtaskState::Started as u32,
            },
        );
        Ok(())
    }

    /// Transitions a subtask from `Starting` or `Started` to [`SubtaskState::Returned`], storing
    /// its optional result and notifying any joined waitable set.
    pub fn subtask_complete(
        &mut self,
        subtask: u32,
        result: Option<ComponentVal>,
    ) -> ComponentResult<()> {
        let entry = self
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
            subtask,
            WaitableEvent {
                code: AsyncEventCode::Subtask,
                waitable: subtask,
                payload: SubtaskState::Returned as u32,
            },
        );
        Ok(())
    }

    /// Returns the current [`SubtaskState`] of `subtask`.
    pub fn subtask_state(&self, subtask: u32) -> ComponentResult<SubtaskState> {
        self.subtasks
            .get(&subtask)
            .map(|e| e.state)
            .ok_or_else(|| ComponentError::resource(format!("invalid subtask handle {subtask}")))
    }

    /// Takes the stored result of a completed subtask.
    pub fn subtask_take_result(&mut self, subtask: u32) -> ComponentResult<Option<ComponentVal>> {
        let entry = self
            .subtasks
            .get_mut(&subtask)
            .ok_or_else(|| ComponentError::resource(format!("invalid subtask handle {subtask}")))?;
        Ok(entry.result.take())
    }

    /// Cancels `subtask` (`subtask.cancel`), returning the resulting [`SubtaskState`] code.
    pub fn subtask_cancel(&mut self, subtask: u32) -> ComponentResult<u32> {
        let new_state = {
            let entry = self.subtasks.get_mut(&subtask).ok_or_else(|| {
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
            subtask,
            WaitableEvent {
                code: AsyncEventCode::Subtask,
                waitable: subtask,
                payload: st as u32,
            },
        );
        Ok(st as u32)
    }

    /// Drops a resolved subtask handle (`subtask.drop`).
    ///
    /// Rejects dropping a subtask that is still in `Starting` or `Started` state.
    pub fn subtask_drop(&mut self, subtask: u32) -> ComponentResult<()> {
        let entry = self
            .subtasks
            .get(&subtask)
            .ok_or_else(|| ComponentError::resource(format!("invalid subtask handle {subtask}")))?;
        if !entry.state.is_resolved() {
            return Err(ComponentError::resource(format!(
                "cannot drop unresolved subtask {subtask} in state {:?}",
                entry.state
            )));
        }
        self.subtasks.remove(&subtask);
        self.detach_and_remove_waitable(subtask);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Error Contexts (`error-context.*`)
    // -------------------------------------------------------------------------

    /// Allocates a new `error-context` handle storing `debug_message` (`error-context.new`).
    pub fn error_context_new(&mut self, debug_message: impl Into<String>) -> ComponentResult<u32> {
        let msg = debug_message.into();
        if msg.len() > self.max_debug_message_bytes {
            return Err(ComponentError::limit(format!(
                "error-context debug message length {} exceeds limit {}",
                msg.len(),
                self.max_debug_message_bytes
            )));
        }
        let handle = self.alloc_handle(HandleEntry::ErrorContext, false)?;
        self.error_contexts.insert(handle, msg);
        Ok(handle)
    }

    /// Returns the debug message associated with `handle` (`error-context.debug-message`).
    pub fn error_context_debug_message(&self, handle: u32) -> ComponentResult<&str> {
        self.error_contexts
            .get(&handle)
            .map(String::as_str)
            .ok_or_else(|| {
                ComponentError::resource(format!("invalid error-context handle {handle}"))
            })
    }

    /// Drops an `error-context` handle (`error-context.drop`).
    pub fn error_context_drop(&mut self, handle: u32) -> ComponentResult<()> {
        if self.error_contexts.remove(&handle).is_none() {
            return Err(ComponentError::resource(format!(
                "invalid error-context handle {handle}"
            )));
        }
        self.handles.remove(&handle);
        Ok(())
    }
}

fn validate_opt_val_against_type(
    val: Option<&ComponentVal>,
    ty: Option<&ValType>,
) -> ComponentResult<()> {
    match (val, ty) {
        (None, None) => Ok(()),
        (Some(v), Some(t)) if v.matches_type(t) => Ok(()),
        (Some(_), None) => Err(ComponentError::canon(
            "unit future does not accept a payload value",
        )),
        (None, Some(t)) => Err(ComponentError::canon(format!(
            "typed future requires a payload value of type {t:?}"
        ))),
        (Some(_), Some(t)) => Err(ComponentError::canon(format!(
            "future value does not match element type {t:?}"
        ))),
    }
}
