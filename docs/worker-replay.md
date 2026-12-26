# Single-threaded Goose worker history

The optional `goose_host.trace` module provides the runtime for
`goose-tools debug`. It uses the decoded interpreter and a separate, closed
host. Standard wtime invocations and the WASI resolver are unchanged.
For opt-in cooperative `thread_fn` scheduling, see
[deterministic Goose worker schedules](worker-schedules.md).

## Execution

Use a fresh engine and `wdebug::Session` with `prepare` for one Wasm module.
Pass a fresh `Run` to each `execute` call.

- `Mode.Normal` runs the worker without logging. A trap is an error.
- `Mode.Record` records stops, mapped scalar bits and host events. A guest
  trap or a checked Goose abort after a mapped statement is a reproducible
  outcome. Its preceding stops remain available. Host failures, invalid
  modules, fuel exhaustion and other resource failures still reject the run.
- `Mode.Replay` verifies every ordered event, simulated dispatch, location,
  frame depth and mapped value as execution proceeds. A nonnegative `until`
  is a zero-based dynamic stop. With `until = -1`, replay always starts from
  a fresh instance and also verifies termination, scalar globals, memory
  length, dense words, sparse page addresses and the allocated bytes in
  order. The terminal state of two different builds need not agree.

Each stop names the previous stop in its invocation and the nearest mapped
caller's pre-call stop. The v2 entry bit separates two calls to the same
function within one statement. A v1 file retains its original, more limited
mapping. Caller values reflect the last observation before the call.

## Checkpoints

After every 256 probes the interpreter can pause at a completed host
boundary. A bounded in-process snapshot preserves the next instruction,
frames, labels, locals, operands, fuel, globals, segment drop flags, memory
contents and growth, and the event and dispatch cursors. A seek creates an
instance of the same engine, restores the closest eligible snapshot, and
re-executes through the target probe. A request at stop 512 may resume
after the first 512 probes, then must execute and verify probe 512.

Snapshots use a conservative 32 MiB logical budget per recording. Large
states, reference-bearing stacks and register continuations can skip a
snapshot. A seek falls back to the nearest earlier checkpoint or the beginning.
No fuel is replenished when restoring. Full replay ignores every checkpoint.

## Saving and comparing

`save_trace` and `open_trace` work on bytes. The CLI handles the selected
files outside the sandbox. A recording includes the **full original module**,
source excerpts, constants, input values, clock and random words. Treat it
as private. The v1 file layout uses little-endian integers.

| Field | Encoding |
| --- | --- |
| Magic | Eight bytes, `GSRW0001` |
| Lengths | Module size and host read count, both u32 |
| Module | Original Wasm bytes |
| Reads | u8 tag (1 input, 2 clock, 3 random) and 64 raw bits per observation |
| State | SHA-256 of the canonical transcript and final state from `state_digest` |
| File checksum | SHA-256 of all preceding bytes |

Checksums detect corruption. They do not authenticate the producer.
Reopening validates lengths, tags and the module under the same sandbox,
then reconstructs history using only recorded reads. The regenerated state
digest must agree. The file contains no executable snapshots, native code
cache, store handles, stacks or trusted program counters.

`reuse_inputs` supplies the original read sequence to a fresh session for a
changed module. It permits different simulated outputs but never a new live
read. Missing, reordered or unused reads fail the comparison. Verify each
build separately before reporting the earliest observable difference.

## Host contract and bounds

| Import | Meaning |
| --- | --- |
| `env.worker_input` | () → i64, an input between 0 and 1,000,000 |
| `env.gs_os_clock_ns` | () → i64, monotonic clock |
| `env.gs_os_random_u64` | () → i64, random word bits |
| `env.worker_dispatch` | (i64) → (), simulated output with no outside effects |
| `goose.debug_point` | (i32) → (), row in `goose.debug.v1` or `goose.debug.v2` |
| `goose.abort` | Checked failure with a bounded, sanitized message copied from private guest memory |

Other standard Goose imports bind to rejecting stubs. Unknown imports,
module start sections, shared memory, threads, exception handling, GC and
unsupported nondeterminism fail closed. There are no filesystem, network
or process callbacks. Limits include 10 million fuel per invocation, 64 MiB
private memory, an empty table, a 1 MiB module, 4,096 map rows, 64 scalar
locals per row, 65,536 dynamic stops, 1,048,576 mapped values and 4,096
events including dispatches. Programs may dispatch zero or more times.

`python3 -B scripts/test.py` runs a self-contained mapped Wasm loop through
both memory layouts, including memory growth, a deliberate trap, checkpoint
corruption, file reopening and a rejected missing input. The companion
goose-tools fixture build runs `src/test_replay.goose` on actual goosew
output and exercises source-level commands at the terminal.
