# Security Policy

## Goose runtime and host boundaries

The interpreter and AOT compiler are written in Goose. The [worker isolation
model](docs/architecture/security-model.md#scope-of-the-goose-rewrite) describes
the Goose implementation separately from the historical Rust design.

- The CLI's `untrusted-worker` profile sets interpreter limits. Embedders
  configure their own limits. Run mutually untrusted tenants in separate
  restricted processes or containers and enforce resource limits there.
  HTTP listener workers share the host's OS privileges.
- Treat native programs, libraries, precompiled images and caches as trusted
  code. Use private, operator-owned cache directories. Keep compiler identity
  checks enabled. A matching fingerprint establishes compatibility only.
- For standalone x64 and ARM64 programs the launcher must enforce time and
  stack limits. See the [worker model](docs/architecture/security-model.md#scope-of-the-goose-rewrite)
  for the distinction between standalone programs and Store execution.
- The C and Rust source backends rely on the operator's toolchains. The
  optional `--system-tls` build uses the host's TLS provider. Provider
  calls are private to the host.

## Version history

[The final Rust release](https://github.com/mewhhaha/wtime/tree/v0.16.0)
contains the Rust workspace and its original security documentation.
Include the exact version, platform and build options in reports for either
implementation.

## Reporting a Vulnerability

Please report suspected security issues (sandbox escapes, memory safety bugs,
out-of-bounds memory/table accesses, unhandled panics/DoS on malformed Wasm, or
ABI/FFI soundness bugs) privately through the repository's GitHub Security
Advisories workflow (`https://github.com/mewhhaha/wtime/security/advisories/new`)
rather than opening a public issue.

Please include the following details.

- Affected module, tool or AOT backend and exact commit SHA or version.
- Minimal `.wat` / `.wasm` reproducer and exact invocation/flags.
- Observed vs. expected outcome (error category, crash, or wrong result).
