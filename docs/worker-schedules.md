# Deterministic Goose worker schedules

Use `goose_host.schedule_trace` for a bounded set of cooperating Goose
`thread_fn` workers. The usual [single-worker debugger](worker-replay.md)
and other wtime hosts keep their existing permissions. This mode is opt-in.

## Model

T0 invokes `_start`. Every successful `thread_spawn` copies the argument
packet before the parent can reuse it and assigns the next ID, T1 through
T4. Each child starts a private interpreter Store, calls the module's
`goose.packet_alloc`, copies the packet and invokes `goose.worker`. IDs
are allocated in creation order and never reused. Each worker has its own
memory, globals, frames and operands. No guest OS threads, native code,
shared linear memory, files, network or process APIs are involved.

A turn ends after a spawn, join, queue operation, slot operation, mutex
operation, explicit yield, trap or return. Mapped probes, observation
reads and simulated job dispatches do not preempt a worker. For a blocked
join, receive or lock the caller cannot resume past that operation until
the condition holds. The scheduler records every runnable set and chosen
ID, including forced turns. At each turn with a choice, one ASCII digit
selects a ready worker. Missing digits select the lowest ready ID in
prefix mode. Exact mode rejects missing digits. Both reject unavailable
IDs and unused suffixes.

For example, after main creates two workers and blocks on the first join,
the prefix `0012` lets T1 and T2 both read slot zero before either can write
it. This is the checked-in claim example in goose-tools. Its full path
`0012110` dispatches twice. Replacing the store with a compare-and-swap
keeps the same eleven turns and dispatches once.

## Host contract

All ordinary debugger import checks still apply. The scheduling host also
recognizes the following signatures. The `goose` calls follow the wasm32
compiler ABI. The `env` calls are explicit simulated resources for
reproductions. No access to shared host memory is granted.

| Import | Arguments and result | Semantics |
| --- | --- | --- |
| `goose.thread_spawn` | (i32, i32, i32, i32) → i64 | Worker function, packet pointer, length, zero flags |
| `goose.thread_wait` | (i64, i32, i32) → i32 | Join an existing worker, no error buffer |
| `goose.hardware_threads` | () → i64 | Four available worker IDs |
| `goose.qput` | (i32, i32, i32) → i32 | FIFO send by queue key, pointer and length, up to 8 bytes |
| `goose.qget` | (i32, i32, i64, i32) → i32 | Blocking receive, both timeout fields zero |
| `goose.qpoll` | (i32, i32) → i32 | Nonblocking receive, zero on empty |
| `env.worker_load`, `env.worker_atomic_load` | (i64) → i64 | Plain read or acquire read of a numbered slot |
| `env.worker_store` | (i64, i64) → () | Plain write of a new value |
| `env.worker_cas` | (i64, i64, i64) → i64 | Slot, expected value, replacement. Returns the old value and writes only on equality |
| `env.worker_lock`, `env.worker_unlock` | (i64) → () | Acquire or release a numbered, nonrecursive mutex |
| `env.worker_yield` | () → () | Explicit turn boundary |

Queues use the compiler's zeroed 16-byte receive descriptor. The first
eight bytes describe the pointer and length. Bytes 8–15 hold the bounded
payload in the receiver's own memory. Dynamic queue limits (`qlimit`),
timed receives, contained failures and invalid unlocks fail explicitly.
Some imports such as `qlimit` are declared even when unused. These bind
to rejecting stubs. Unknown imports and incompatible signatures fail at
preparation. There is no fallback to another host.

## Inspecting a failure

Each action carries the executing worker, last mapped stop and a vector
clock. Spawn transfers the parent's clock to the child. Join, receive,
lock and acquire operations merge the completed worker, sent message,
released mutex or publishing atomic write respectively. A successful CAS
publishes the new clock. Execution order alone creates no such edge.

A reported conflict pairs unordered accesses by different workers to one
modeled slot when at least one writes and the pair is not entirely atomic.
The runtime compares the most recent read and write of each kind per
worker. It counts these witnesses and retains the first 256 pairs for
inspection. This check covers the modeled slots only. A second worker
dispatching the same integer job is reported separately. A run can contain
a race even when its outcome looks correct.

If every unfinished worker is waiting with no runnable continuation, the
recording ends in deadlock. The final waits include join targets, empty
queue keys and mutex owners. An empty queue can stall the entire group
without a cycle. The first checked guest trap stops the group. Host errors
and resource exhaustion reject the run.

## Runtime API

Use a fresh engine and session with `prepare(eng, d, raw, true)`, then a
`Schedule` with integer `input` in 0..1,000,000. Pass it to
`run_workers(eng, d, p, prefix, execution, until)`.

- `Execution.Normal` runs the scheduler without recording. This is also
  the only mode that accepts a module without a source map.
- `Execution.Record` completes a prefix. `Execution.Exact` requires all
  contested decisions. Both retain mapped stops, host actions and the
  terminal state. These modes require `goose.debug.v2`.
- `Execution.Scan` completes a prefix without retaining a verified
  terminal state. An explorer can branch on each other ready ID after
  its prefix. A selected witness must run again in exact mode.
- `Execution.Replay` uses an empty prefix. A nonnegative `until` replays
  every worker from the beginning until that global source stop. The
  default `-1` verifies the whole group. Thread-local checkpoints cannot
  resume a group. Calls and previous visits link only within a worker.

Full verification checks each turn, action, vector clock, source stop,
mapped scalar, trap, dispatch, conflict, wait and remaining fuel. Small
dense memories are compared as words. Sparse addresses and bytes, private
globals, segment flags, suspended frames, labels, stack and locals are
hashed. Terminal checks also cover packets, consumed messages, shared
slot values and lock owners. `compare_schedule` runs a changed build
against the exact original path and ordered observations. It rejects
different runnable sets or turn counts and verifies the candidate
independently. Different source layouts or behaviors may be intentional.

A live run captures host clock and random words once. With `synthetic`
enabled, the clock counts reads starting at one. Each random read uses
`x = x * 48271 mod 2147483647`, starting from `input + 1`. These values
make parallel search reproducible and are for simulation only. A frozen
run requires every input, clock and random read in the original order by
worker and type. Missing or unused observations reject replay.

## Portable recording and limits

Only a verified recording can be saved. All integers use little endian.

| Field | Encoding |
| --- | --- |
| Magic | Eight bytes, `GSPW0001` |
| Header | u32 module length, input, choice count and read count, then u8 observations flag (0 live, 1 virtual) |
| Module and choices | Original Wasm bytes, then one ASCII worker ID per contested turn |
| Captures | For each read, u8 worker, u8 tag (1 input, 2 clock, 3 random), 64 value bits |
| State | SHA-256 of the canonical scheduled transcript and terminal state |
| File checksum | SHA-256 of all preceding bytes |

Treat recordings as private. They include the original module, mapped
source excerpts and host values. Checksums detect corruption without
authenticating a file. Opening a recording validates all bounds and
imports, rebuilds the history from guest bytes and frozen observations,
checks the recorded digest and runs full verification. Files cannot supply
native code, trusted stacks, program counters or executable snapshots.

The group shares a 10 million fuel allowance and 64 MiB total linear
memory. The module limit is 1 MiB. Other bounds are four spawned workers,
1,024 turns, 16 zero-initialized i64 slots, 16 mutexes, 64 KiB of total
spawn packets, 128 pending queue packets, 4,096 actions, 65,536 stops and
1,048,576 mapped values. The maximum portable recording is 1,090,649
bytes. Exceeding a bound is an error. Reaching a caller's search budget
only establishes what happened in the explored schedules.

Run `python3 -B scripts/test.py` for dense and sparse execution, clock
ordering, replay corruption checks, shared budgets and trace reopening.
The companion CLI suite uses actual goosew output, a terminal and a
separate model of every order in the claim example.
