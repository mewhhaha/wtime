# Experimental Goose worker replay

`src/goose_host/replay.goose` is an optional host used by the goose-tools debug
command. It does not change the default runtime, native trap reconstruction, or
WASI. Feed the companion mapped worker to `src/test_replay.goose` on stdin.
The goose-tools fixture build runs it automatically.

Call `wdebug::prepare` with a fresh engine and session for a single module.
Supply a new `Run` to each `execute` call. Normal mode does no logging.
Record mode replaces the in-memory history and only marks a successful run
complete. Replay mode never samples a live input. A nonnegative `until` stops
at that zero-based dynamic source occurrence, discarding the temporary Store.
A full replay checks event order and count, dispatch, point and mapped local
values, scalar globals, memory length, and dense or sparse backing bytes and
addresses. Sparse allocation order must match too. Use the same decoded
engine and session throughout. This covers worker state, not an arbitrary
Store snapshot.

| Import | Meaning |
| --- | --- |
| `env.worker_input` | () → i64, the supplied queue depth |
| `env.gs_os_clock_ns` | () → i64, monotonic host clock |
| `env.gs_os_random_u64` | () → i64, random word bits |
| `env.worker_dispatch` | (i64) → (), one simulated decision |
| `goose.debug_point` | (i32) → (), index into `goose.debug.v1` |

The nine standard imports always declared by goosew bind to rejecting stubs.
Any other import fails before instantiation. The untrusted worker profile keeps
fuel (10 million per call), a 64 MiB memory limit and threads disabled. This
host further restricts features, permits only one private memory and an empty
table, and rejects module start sections. Limits are 1 MiB per module, 4096 map
rows, printable ASCII labels up to 512 bytes, 64 mapped locals per row, 1024
dynamic stops and 64 host events including the decision. There is no replay
fallback on missing or extra events, and no disk, network or process callback.
