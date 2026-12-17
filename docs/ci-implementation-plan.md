# CI implementation plan for Goose wtime

> This historical plan records the workflow at PR #32. Since v0.18.0, CI uses a Goose bootstrap compiler, frozen fixtures and native tests. Rust code generation and bindings have been removed. See the [current workflow](../.github/workflows/ci.yml) and [development guide](development.md) for active checks.

[PR #32](https://github.com/mewhhaha/wtime/pull/32) splits the [baseline workflow](https://github.com/mewhhaha/wtime/blob/341feaa2/.github/workflows/ci.yml) into 29 jobs. Pull requests, pushes to main and release tags run the same checks. Every job feeds the final bundle check. GitHub repository settings remain unchanged.

The [baseline run](https://github.com/mewhhaha/wtime/actions/runs/50076903022) took **40m04s**. Linux build and verification occupied 38m10s before the last ARM64 check. Cross-compilation took 14m49s before the 21m35s Apple Silicon job could start. These paths overlapped. Optimizing only Linux would still leave about 37 minutes of work.

## Measured result and remaining work

[PR #32 at 0847424b](https://github.com/mewhhaha/wtime/actions/runs/50094370685) passed all 29 jobs in **11m43s**, a 71% reduction from 40m04s. Summed job durations fell from 108m15s to 74m11s. These are elapsed times before any billing multipliers. The merge at [50d1897d](https://github.com/mewhhaha/wtime/commit/50d1897dd33db60600396d27a3cddd6c60222e06) has the same tree. The new compiler exposed unaligned Windows token buffers. Explicitly aligning the buffers restored the original cache ownership and permission checks on native Windows.

The [post-merge run on main](https://github.com/mewhhaha/wtime/actions/runs/50096379498) passed all 29 jobs in **12m13s**, with 83m51s of combined job time. Apple Silicon conformance queued for 9s and finished at 9m35s. Core3 and phase3 took 402s and 407s in Goose. The Intel Mac native job determined the finish time on this run. It took 9m36s, including about 6m21s in eight Cargo dev builds. Removing all queue time from this run would still leave about 11m26s.

- **Runner scheduling** is the smallest remaining change. The Apple Silicon report job waited 2m12s after the tools were ready. Limiting the number of short Linux jobs that start immediately could reclaim part of that delay, at the risk of postponing other checks. A replay of the actual dependency graph with measured job durations and no queues gives a best case of 9m19s for this run.
- **Apple Silicon execution** requires a larger change. Core3 and phase3 took 374s and 378s concurrently in Goose, versus about 21s each in the debug reference. Profile the AArch64 implementation with the million-call scripts and the complete named suites before changing the compiler or interpreter. Under the same setup times and no queues, both Goose runs would need to finish in about two minutes to meet a five-minute target. Preserve full reports, semantics, resource limits and the comparisons against Rust.
- **Desktop packaging** would then determine completion. Even without queues the Windows build, native verification, Store exchange and bundle path took an estimated 7m37s. Benchmark reuse of pinned reference builds with keys covering the toolchain, reference revision, OS, architecture, flags and features. Require a working cold build and measure restore cost before adding cross-run caches.

## Job dependencies and artifacts

The table follows the [workflow in #32](https://github.com/mewhhaha/wtime/pull/32/files). Each job waits for all its direct dependencies. A dash indicates none. The last job names all 28 dependencies explicitly. The Linux checks build their own native binaries because the compiler can select CPU features specific to a runner.

| Job ID | Runner | Direct dependencies | Downloads | Uploads |
|---|---|---|---|---|
| `typecheck` | ubuntu-24.04 | — | — | — |
| `goose-build-and-test` | ubuntu-24.04 | `typecheck` | — | — |
| `linux-runtime` | ubuntu-24.04 | `typecheck` | — | — |
| `linux-bindings` | ubuntu-24.04 | `typecheck` | — | — |
| `linux-wasi` | ubuntu-24.04 | `typecheck` | — | — |
| `linux-http` | ubuntu-24.04 | `typecheck` | — | — |
| `linux-tls` | ubuntu-24.04 | `typecheck` | — | `dist-x86_64-linux` |
| `linux-conformance` | ubuntu-24.04 | `typecheck` | — | — |
| `linux-matrix` | ubuntu-24.04 | `typecheck` | — | `store-reader`, `arm64-compiler`, `aot-traces` |
| `linux-native` | ubuntu-24.04 | `typecheck` | — | — |
| `linux-backends` | ubuntu-24.04 | `typecheck` | — | — |
| `linux-c-api` | ubuntu-24.04 | `typecheck` | — | — |
| `linux-instructions` | ubuntu-24.04 | `typecheck` | — | — |
| `store-cross` | ubuntu-24.04 | — | — | `ci-store-common` |
| `build-linux-arm64` | ubuntu-24.04 | — | — | `ci-tools-aarch64-linux` |
| `build-windows` | ubuntu-24.04 | — | — | `ci-tools-x86_64-windows` |
| `build-macos-intel` | ubuntu-24.04 | — | — | `ci-tools-x86_64-macos` |
| `build-macos-arm64` | ubuntu-24.04 | — | — | `ci-tools-aarch64-macos` |
| `verify-linux-x64` | ubuntu-24.04 | `store-cross` | `ci-store-common` | `store-x86_64-linux` |
| `verify-linux-arm64` | ubuntu-24.04-arm | `store-cross`, `build-linux-arm64` | `ci-store-common`, `ci-tools-aarch64-linux` | `store-aarch64-linux`, `dist-aarch64-linux` |
| `verify-windows` | windows-latest | `store-cross`, `build-windows` | `ci-store-common`, `ci-tools-x86_64-windows` | `store-x86_64-windows`, `dist-x86_64-windows` |
| `verify-macos-intel` | macos-15-intel | `store-cross`, `build-macos-intel` | `ci-store-common`, `ci-tools-x86_64-macos` | `store-x86_64-macos`, `dist-x86_64-macos` |
| `verify-macos-arm64` | macos-15 | `store-cross`, `build-macos-arm64` | `ci-store-common`, `ci-tools-aarch64-macos` | `store-aarch64-macos`, `dist-aarch64-macos` |
| `reports-macos-arm64` | macos-15 | `build-macos-arm64` | `ci-tools-aarch64-macos` | — |
| `reports-macos-intel` | macos-15-intel | `build-macos-intel` | `ci-tools-x86_64-macos` | — |
| `reports-windows` | windows-latest | `build-windows` | `ci-tools-x86_64-windows` | — |
| `store-metadata` | ubuntu-24.04 | `linux-matrix`, `verify-linux-x64`, `verify-linux-arm64`, `verify-windows`, `verify-macos-intel`, `verify-macos-arm64` | `store-*` | — |
| `arm64-artifacts` | ubuntu-24.04-arm | `linux-matrix` | `arm64-compiler`, `aot-traces` | — |
| `release-bundle` | ubuntu-24.04 | All 28 jobs above | `dist-*` | `wtime-release` |

## Artifact contracts

The CI jobs download artifacts from their own run. The desktop builds each use `scripts/ci_desktop.sh` to produce the tools, reactor fixture and TLS assets for one platform.

| Artifact | Contents and restore location |
|---|---|
| `arm64-compiler` | Contents of `build/arm64/` restored to `build/` on ARM. Keep the compiler, original ELF, compiler Wasm, example and ARM reader together. |
| `aot-traces` | Restore `build/aot-traces/` at the same path. Produce it with `check_aot_matrix.py --save`. Keep the mitigation checks in the producing job. |
| `ci-store-common` | Contents of `images/` with all five targets’ Store images, ARM replay inputs, queue library, continuations, `clients/` and `wasi-*.wasm`. Every verifier needs foreign images for rejection tests. |
| `ci-tools-<target>` | Contents of that builder’s private `images/`. Restore after the common payload into `images/`. Keep file sets disjoint. Preserve `arm64/` for Apple Silicon, `tls-macos/` under the appropriate Mac tool directory, `tls-windows/` on Windows and `archives-arm64/` on Linux ARM. Keep the existing native chmod and link steps. |
| `store-reader`, `store-<target>` | Restore the reader as `build/store-reader/serialized.elf` and each verifier’s `fixtures/` as `build/store-<target>/`. Keep the reader executable. |
| `dist-<target>` | Five tested archives and one target checksum file per platform. Use `dist/*` or `images/archives-arm64/*` as today. Merge into `dist/` only in the final job. |
| `wtime-release` | Exactly 25 archives, `SHA256SUMS.txt` and `wtime.rb`. Retain this name and flat layout for both release consumers. |

## Execution and acceptance

1. Install goosew v2026.6-7 with its pinned SHA-256 in Actions and Docker. Keep the v0.14.0 bootstrap compiler and comparison CLI. A paired local Linux run measured 40.2s → 14.0s for type-checking and 56.2s → 19.3s for a clean build of all 12 targets.
2. Start the cross-builds and shared fixtures immediately. Use type-checking as a dependency for the Linux comparisons to reduce contention for the initial runners. Build only the tools each group needs. Keep a complete build and end-to-end pass on one runner.
3. Build the reference from `6946bfe6b63949d66119a1a79d64292728c56496` using Rust 1.99.0. On native desktop and Linux ARM64 runners, reuse the component host target directory for C and WASI dependencies. Follow the default host checks with the TLS feature build. The separate desktop report jobs can start once their own tools exist.
4. Use three workers per conformance script in CI and one by default elsewhere. Schedule heavy cases early, use independent scratch paths, preserve lock order and compare the same report paths on both hosts. Check the per-file Rust counts and all 18,480 MVP, 62,968 core3, 64,297 phase3 and 15 interactions assertions.
5. Reject a failed or skipped dependency before assembling the bundle. The local gate test passed all-success and rejected 84 combinations of a single failure, cancellation or skip. The platform inventory accounts for all 207 original non-build script invocations. Confirm the full hosted run and verify 25 archive checksums plus the Homebrew formula. The [release workflow](../.github/workflows/release.yml) still publishes only after verification.

## Rust dependencies and retirement

The [Goose implementation](../README.md) builds without Cargo. Separate three reasons Rust appears in CI.

| Use | Short-term action | Exit condition |
|---|---|---|
| Prebuilt v0.14.0 compiler and CLI | Split the compiler pin from the reference CLI pin. Test a released Goose compiler as the bootstrap in a separate experiment. | Adopt it after clean builds, compiler reproduction, cross-target and installed archive checks pass. Preserve the independent CLI comparison. |
| Historical runtime, fixtures and tests | Keep comparisons explicit. Cache reference builds only after measuring restore time. Key by OS, architecture, toolchain, reference SHA, manifest and features. Require a working cold path. | Replace individual comparisons only after equivalent independent fixtures and negative cases cover the same behavior. Keep live exchange tests for supported legacy formats. |
| Rust source output and bindings | Keep tests that compile generated projects. The Goose AOT driver currently defaults to Rust source output. Native builds select x64 or AArch64 explicitly. | Removing this feature or changing its default is a separate compatibility decision. |
