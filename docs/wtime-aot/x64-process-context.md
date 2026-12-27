# Standalone x64 process prefix

The first 1024 bytes of the program context precede the per-module globals.
The cdylib context, the support frame and the thread control page have their
own layouts. THREAD_CONTEXT is an offset in the control page. CTX_BYTES is
the length copied into that page. FILE_BUFFER is reset through the advanced
destination pointer after the copy, so its displacement is FILE_BUFFER minus
CTX_BYTES.

Edit the slot table in scripts/x64_context.py. Each reservation has a unique
name, byte offset and byte size. The generator rejects overlap, partial words
and out-of-range fields. Offsets and sizes must be integers. Stock ENV_KEYS
covers [392, 904). Its capacity also drives the emitted option check. The
wildcard path needs two words. Reducing the capacity in a disposable build
makes the released tail available to its extensions.

Run these from the repository root and review the generated diff.

```sh
python3 -B scripts/x64_context.py --write
python3 -B scripts/test_x64_context.py -v
python3 -B scripts/build.py --check-only
```

The build checks the stock block and the indexed environment grant writer
before regenerating constants. Review changes to the complete sequence in
host_options, including its stride, base, bound and count update. A 56-entry
table with an extra eight bytes added to ENV_KEYS would overwrite byte 840
on the final valid grant, even with the correct count check.

A private builder can verify the
stock block with check(aot) and replace render() with render(56, extensions)
before invoking the linker helpers. Each item in extensions is a tuple of
name, start and size. Both stock and private builds must pass the same
layout checks. Keep the generated block checked in for direct Goose builds.

The table describes claimed storage. It cannot infer intended ownership
from arbitrary instruction bytes, register aliases or a new literal offset.
Use named constants, audit new emitters and copy paths on upgrade, and run
the consumer's private-profile checks before publishing a new pin.
