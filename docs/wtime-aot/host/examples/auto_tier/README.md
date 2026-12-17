# Linux x86-64 tier compiler

The optional `libwtime_tier.so` companion uses the same five host functions as Rust wtime. It requires a mounted `/proc`, executable sealed memfds and a single owner per instance. The ordinary compiler and guest ABI 8 work independently of this library.

## Use with Pen

Run from the extracted x86-64 Linux wtime-aot package. Use a Pen build with tier support. The host loads the library into its own process, so use a trusted installation.

```sh
export PEN_WTIME_AOT_BIN="$PWD/wtime-aot"
export PEN_WTIME_AOT_TIER_LIB="$PWD/libwtime_tier.so"
export PEN_WTIME_AOT_TIER_TRACE=1
host/examples/auto_tier/check_pen.sh /path/to/pen /path/to/game.wasm /path/to/assets /path/to/input.steps 1200
```

The check requires a promotion and compares every frame of the full and tiered runs. It prints a temporary directory with logs, traces and screenshots. A small guest may need more frames to become hot.

## Embedding

1. Call `wtime_tier_compile_v1` with the Wasm bytes, CPU name, deadline budget in nanoseconds and module output pointer. A nonnegative result is a borrowed sealed fd. Load the image via `/proc/self/fd/<fd>` while the module is alive. Only an admission rejection (`-2`) permits fallback. A compile failure, invalid CPU or timeout returns `-1`.
2. Call `wtime_tier_attach_v1` once per fresh ABI 8 instance, passing the module, instance pointer and matching `wtime_aot_call_export`. Keep all three alive. Each attachment has separate counters.
3. Call `wtime_tier_poll_v1` on the owner thread between guest calls or during a suspended host callback. A positive result reports newly published bodies and writes the page-rounded size of their optimized code. Zero means no publication. A negative result means stop polling. A call crossing the four-entry threshold schedules selection at the next poll. Publication affects subsequent entries, including reentrant calls.
4. Destroy the guest first, then call `wtime_tier_session_drop_v1`. Unload all images before `wtime_tier_module_drop_v1` closes the fd. Unload the compiler last.

The Goose compiler emits both versions into the same sealed image. This avoids background executable mappings and keeps suspended return addresses valid. It increases initial compilation work and image size relative to compiling only the baseline. Publication is synchronous and may perform local file I/O.

For optional reuse, set `WTIME_AOT_TIER_CACHE` to a private directory before launching the process. The Linux plugin reads the initial environment through `/proc/self/environ`. Changes via `setenv` after launch have no effect. Hot selections in `x64-inc` are keyed by Wasm and CPU profile and checked before use. They contain no machine code or instance state. Rust and Goose use separate cache formats. Missing, truncated or invalid records leave counter-based promotion active. Concurrent writers can replace one another's selections.
