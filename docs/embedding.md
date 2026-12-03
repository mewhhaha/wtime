# Embedding wtime

Use Rust 1.99.0 and the four production crates. The runtime has no external
production dependencies. The [native examples](../examples/README.md) compile
against the public API. Proposal support refers to the [pinned core scope](architecture/scope.md),
not an automatically updating WebAssembly version. WASI, browser/JavaScript APIs,
and JIT compilation are outside this implementation.

## Engine, module, store and imports

An `Engine` fixes feature policy and resource limits. `Engine::compile` decodes
and validates a binary into an immutable `Module`. Modules can be reused with
stores from the same engine. A `Store` owns instances, memories, tables, globals,
functions and references. Handles are opaque and checked for store ownership
and generation; handles from another store are errors.

Create a `Linker` for the engine, register imports with `define`, then call
`instantiate(&mut store, &module)`. Import matching checks structural/canonical
types and limits; exact function imports also require exact type identity.
Instantiation runs the start function. Imported-state writes made before a
failing start function remain visible; failure does not roll back host state.
Only successful instantiation publishes its instance handle.

`create_host_func` accepts a `FuncType` and a checked callback returning typed
values. `create_host_func_with_caller` supplies a temporary `Caller` for reentry
and collection; `create_host_func_with_outcome` can return a guest exception.
For signatures containing concrete module reference types, use
`create_module_host_func(&module, type_index, callback)`; it supplies the type
context before instantiation. Unbound host APIs reject concrete type indices.
Use `create_module_tag` for the corresponding concrete tag payload context.
The runtime checks argument/result counts and types. A host error stays distinct
from a guest trap. Never retain a `Caller` beyond its callback.

## Typed functions and stateful `TypedStore<T>`

For scalar and SIMD signatures (`i32`, `u32`, `i64`, `u64`, `f32`, `f64`, `V128`,
unit `()`, and multi-value tuples up to 8 elements), `wtime-runtime` provides a
zero-unsafe, zero-dependency statically typed layer on top of `Store`:

- `Store::typed_func::<P, R>(func)` and `Store::exported_typed_func::<P, R>(instance, name)`
  (or `instance.typed_func::<P, R>(&store, name)`) validate the exact WebAssembly
  signature up front and return a copyable `TypedFunc<P, R>`.
- `TypedFunc::call(&mut store, params)` encodes parameters on the stack without
  intermediate argument allocations and returns `Result<R>`. Guest traps, fuel
  exhaustion, and cancellation propagate directly; uncaught exceptions and
  unhandled suspensions return an `ErrorKind::Host` error (use `Store::invoke`
  with `TypedFunc::func()` to inspect `RunOutcome::Exception` or
  `RunOutcome::Suspended`).
- `Store::wrap_host_func`, `Store::register_typed_host_func`, and
  `Linker::define_typed_func` (plus their `*_with_caller` variants) derive the
  `FuncType` automatically from `P: WasmParams` and `R: WasmResults`.
- `TypedStore<T>` pairs a `Store` with owned `T: Send + Sync + 'static` host
  state while implementing `Deref<Target = Store>` and `DerefMut`. Use
  `TypedStore::data` / `data_mut` for direct `&T` / `&mut T` access,
  `TypedStore::into_inner` to recover `(Store, T)`, and
  `TypedStore::define_host_func` / `define_host_func_with_caller` to register
  typed host callbacks receiving `&mut T` or `&mut TypedCaller<'_, T>` without
  locks or `unsafe` code, including across reentrant calls and `start`
  functions:

```rust,no_run
use wtime_runtime::{Config, Engine, Linker, TypedStore};

#[derive(Default)]
struct Metrics {
    calls: u32,
}

# fn demo(wasm: &[u8]) -> wtime_runtime::Result<()> {
let engine = Engine::new(Config::default())?;
let module = engine.compile(wasm)?;
let mut store = TypedStore::new(&engine, Metrics::default());
let mut linker = Linker::new(&engine);

store.define_host_func(&mut linker, "env", "add", |m, (a, b): (i32, i32)| {
    m.calls += 1;
    Ok(a.wrapping_add(b))
})?;

let instance = linker.instantiate(&mut store, &module)?;
let run = store.exported_typed_func::<(i32, i32), i32>(instance, "run")?;
let sum = run.call(&mut store, (20, 22))?;
assert_eq!(sum, 42);
assert_eq!(store.data().calls, 1);
let (_store, metrics) = store.into_inner();
assert_eq!(metrics.calls, 1);
# Ok(())
# }
```

To allow adding future variants without breaking downstream crates, `TrapCode`,
`ErrorContext`, and `ExecutionPolicy` are marked `#[non_exhaustive]`.

## Outcomes, limits and cancellation

`Store::invoke` returns `Returned`, `Exception`, or `Suspended`. A suspension
contains its tag, payload and one-shot continuation. Resume through a guest
function whose signature accepts that continuation type, as the suspension
example does. Reusing a consumed continuation traps. Uncaught exceptions are
objects, not Rust panics. Invalid binary, disabled feature, link error, resource
limit and guest trap remain separate structured error categories.

`Config::limits` bounds module size, type work, locals, stack/call depth, memory
pages/bytes and table size. Aggregate store object, memory and table budgets
prevent many individually small allocations from bypassing limits. Canonical
types, GC storage, mark work and captured continuation bytes have separate
budgets. Fuel bounds guest instruction execution. Memory byte
budgets are independent of custom page size. A memory64 address is still checked
against its allocated byte length before conversion to a host index; choosing
64-bit indices does not allocate the entire address space. Table64 uses i64
indices and the same explicit element budget. Failed guest growth returns the
specified failure sentinel.

An unshared linear memory is stored as 64 KiB pages that are allocated on the
first write to them; unwritten pages read as zeros. Host memory use therefore
follows the bytes a guest writes, not its declared or grown size: a module with
a 4 GiB initial memory, or a memory64 module that grows to many GiB but touches
little of it, does not reserve or zero that much host memory. Memory byte
budgets still count the full logical size. Shared memories keep a contiguous,
zero-filled backing.

Because pages are allocated when first written, running out of host memory
surfaces at that write rather than at creation or `memory.grow`: a guest
store, `memory.fill`, `memory.copy`, data segment initialization,
`Store::write_memory`, or `Store::read_memory` (for both unshared and shared
memories) then fails with a `ResourceLimit` error rather than aborting, and
failed writes leave memory unchanged. Guest table creation, element segment
initialization, active call-frame local/argument buffers, and active control
label stacks likewise use fallible reservation and enforce aggregate live
budgets (`max_total_locals` and `max_store_memory_bytes`), with zero-copy
`try_table` catch clauses, so deep recursion with large local tables, nested
blocks, or large catch lists fails cleanly with `ResourceLimit`. Bulk operations work in
64 KiB chunks, so, as with cancellation, chunks completed before the failure
remain written. `memory.grow` itself still returns -1 when the configured
budgets or the page table cannot accommodate the new size, or when a written
partial last page (with custom page sizes) cannot be extended.

Obtain a `CancellationToken` from the store and send its clone to another host
thread. `cancel()` requests cancellation at guest instruction boundaries;
`reset()` permits later calls. Cancellation is a resource outcome and cleans
up active frames. Guest atomic waits poll cancellation at 20-millisecond intervals
and remove their waiter registration when cancelled. An arbitrary blocking host callback must implement its own
cancellation policy.

## Reference lifetime and collection

GC objects and detached continuation frames are nonmoving and generation
checked. Guest frames, tables, globals, exception payloads and published return
values keep their referenced objects alive. For a GC reference retained by host
code, keep the `RootToken` returned by `Store::root` alive. `root_value` returns
a `ValueRootToken` for any supported reference family, including external and
exception references; cloned tokens retain the same root until the final clone
is dropped. Owned external resources are dropped when collection finds them
unreachable. When done retaining
published results, call `release_published(&values)`; simply dropping the Rust
`Value` does not notify the store. Dropping a root token removes that explicit
root. Collection traces references through descriptors, exception objects and
continuation captures. A stale reference is rejected, never dereferenced as a
native pointer.

## Concurrency

Use separate stores on separate host threads. Ordinary handles cannot cross
stores. `share_memory` produces a shareable capability; `import_shared_memory`
creates a checked local handle in a store from the same engine. Shared accesses
use synchronized backing storage, with a shared coordinator for sequentially
consistent atomics and wait/notify. Ordinary accesses do not expose an unsafely
aliased Rust slice. Reference heaps and continuations are store-owned and are
not transferred with shared memory.

See [architecture/api.md](architecture/api.md) for the compact interface
contract and [release-readiness.md](release-readiness.md) for measured gates and
remaining evidence requirements.
