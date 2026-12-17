# Embedding wtime

Goose hosts use the modules under [src](../src/). The [host functions example](../examples/embedding.goose) links a host callback and invokes a guest export. The [suspension example](../examples/suspension.goose) keeps a continuation alive across collection, resumes it and releases the root. Run both examples on Linux x64 after building the tools.

```sh
python3 -B scripts/build.py
python3 -B scripts/check_examples.py
```

An engine sets feature policy and limits. A Store owns instances, memories, tables and references. Keep handles with the Store that created them. See the [runtime implementation](../src/runtime/) for the ownership and generation checks.

## C embedding

Build the [public C API](../include/wtime.h) with `python3 -B scripts/build.py --target wtime-c-api`. See the [linking guide](development.md#c-linking-and-embedding) for library names by platform. The [clients](../tests/fixtures/c-api/) show lifecycle management, callback registration, invalidated handles and command execution. CI runs them against the shared library and static archive.

## Native modules

AOT guest libraries implement [ABI 8](wtime-aot/x64-abi.md). The embedding library and the AOT guest library have different entry points. Load only native artifacts from a trusted source. Store images must match the target architecture, configuration and compiler identity.

The earlier embedding API is documented in the [v0.16.0 guide](https://github.com/mewhhaha/wtime/blob/v0.16.0/docs/embedding.md).
