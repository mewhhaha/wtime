"""Generate and check the standalone x64 prefix. All ranges are half-open bytes."""
from pathlib import Path
import re
import sys

SIZE = 1024
WORD = 8
BEGIN = "// BEGIN standalone context (scripts/x64_context.py)\n"
END = "// END standalone context\n"

# The low six words also have mode-specific uses. This is not the cdylib
# layout, a support frame, or the control page containing a thread copy.
FIXED = (
    ("CTX_CORE", 0, 48),
    ("HW_CAPS_SLOT", 48, 8),
    ("CLOCK_STEP", 56, 8), ("CLOCK_ORIGIN", 64, 8), ("TIMING_PATH", 72, 8),
    ("START_NS", 80, 8), ("END_NS", 88, 8), ("RESERVING", 96, 8),
    ("OUTPUT_LIMIT", 104, 8), ("DIR_COUNT", 112, 8), ("TABLE_BASE", 120, 8),
    ("DIR_FDS", 128, 32 * WORD), ("ENV_COUNT", 384, 8),
    ("ENVP", 904, 8), ("PROGRAM", 912, 8), ("CTX_PROFILE", 920, 8),
    ("FILE_WRITTEN", 928, 8), ("THREAD_CONTROL", 936, 8),
    ("OWNER_CONTROL", 944, 8), ("HOST_STATE", 952, 8),
    ("FAST_DISP_SLOT", 960, 8), ("CTX_MEM0_LEN", 968, 8),
    ("CTX_RESERVED", 976, 8), ("ROOT_GRANT", 984, 8),
    ("FORK_STATE", 992, 8), ("FILE_BUFFER", 1000, 8),
)


def layout(env_limit=64, extensions=()):
    """Extensions can claim whole words only in released grants or the tail."""
    if type(env_limit) is not int or not 2 <= env_limit <= 64:
        raise ValueError("invalid ENV_KEYS capacity (wildcard uses two words)")
    slots = [*FIXED, ("ENV_KEYS", 392, env_limit * WORD), *extensions]
    seen = {"CTX_BYTES", "CTX_ENV_LIMIT"}
    occupied = {}
    for name, start, size in slots:
        if not re.fullmatch("[A-Z][A-Z_0-9]*", name) or name in seen:
            raise ValueError(f"invalid or duplicate context name {name}")
        seen.add(name)
        if (type(start) is not int or type(size) is not int or start < 0
                or size <= 0 or start + size > SIZE):
            raise ValueError(f"invalid range for {name}: {start}, {size}")
        for byte in range(start, start + size):
            if byte in occupied:
                raise ValueError(f"{name} overlaps {occupied[byte]} at byte {byte}")
            occupied[byte] = name
        if start % WORD or size % WORD:
            raise ValueError(f"unaligned reservation {name}")
    return sorted(slots, key=lambda slot: slot[1])


def render(env_limit=64, extensions=()):
    lines = [BEGIN, f"const CTX_BYTES: i32 = {SIZE};\n",
             f"const CTX_ENV_LIMIT: i32 = {env_limit};\n"]
    for name, start, size in layout(env_limit, extensions):
        lines.append(f"const {name}: i32 = {start}; // [{start}, {start+size})\n")
    return "".join(lines) + END


def check(aot, write=False):
    path = aot / "x64_asm.goose"
    asm = path.read_text()
    if asm.count(BEGIN) != 1 or asm.count(END) != 1 or asm.index(END) < asm.index(BEGIN):
        raise ValueError("missing or duplicate x64 context block")
    expected = asm[:asm.index(BEGIN)] + render() + asm[asm.index(END)+len(END):]
    if asm != expected and not write:
        raise ValueError("stale x64 context, run scripts/x64_context.py --write after review")
    check_grant_writer((aot / "x64_host.goose").read_text())
    if asm != expected:
        path.write_text(expected)


def check_grant_writer(host):
    # The final valid index touches the next reservation if either the base
    # or the stride drifts. Review this small emitter as a unit, including
    # the count update. Ignore indentation, blank lines and line comments.
    lines = [line.partition("//")[0].strip() for line in host.splitlines()]
    code = [line for line in lines if line]
    bound = "x64_cmp_ri(a, true, R10, CTX_ENV_LIMIT);"
    store = "x64_store_idx64(a, R15, RCX, RSI);"
    writer = [
        'host_option(a, "--allow-env", output);',
        "host_next_arg(a, invalid);",
        "x64_mov_rm(a, true, R10, R15, ENV_COUNT);",
        bound,
        "x64_jcc(a, CC_AE, invalid);",
        "x64_mov_rr(a, true, RCX, R10);",
        f"x64_shift_imm(a, true, 4, RCX, {WORD.bit_length() - 1});",
        "x64_add_ri(a, true, RCX, ENV_KEYS);",
        store,
        "x64_add_ri(a, true, R10, 1);",
        "x64_mov_mr(a, true, R15, ENV_COUNT, R10);",
        "x64_jmp(a, next);",
    ]
    if code.count(writer[0]) != 1 or code.count(store) != 1:
        raise ValueError("missing or duplicate x64 grant writer")
    start = code.index(writer[0])
    if code.count(bound) != 1 or code[start:start + len(writer)] != writer:
        raise ValueError("unexpected x64 grant bound or indexed store")


if __name__ == "__main__":
    if sys.argv[1:] not in ([], ["--write"]):
        sys.exit("usage: x64_context.py [--write]")
    check(Path(__file__).resolve().parents[1] / "src/aot", bool(sys.argv[1:]))
