"""Shared Library Protocol fixtures for the native AOT test adapters."""
import ctypes
import subprocess


def compile_numeric(compiler, tmp, stem, source, backend="c", flags=(), features=("--enable-all",), cached=True):
    src = tmp / (stem + ".wat")
    wasm = tmp / (stem + ".wasm")
    src.write_text(source)
    subprocess.run(["wat2wasm", *features, src, "-o", wasm], check=True)
    if cached:
        lib = subprocess.check_output([compiler, "build", wasm, "--backend", backend, "--cdylib",
                                       "--cache", tmp / "numeric-cache", *flags], text=True, timeout=120).strip()
    else:
        lib = tmp / (stem + ".so")
        subprocess.run([compiler, wasm, "--backend", backend, "--cdylib", *flags, "-o", lib], check=True, timeout=120)
    return load(lib)


def load(lib):
    api = ctypes.CDLL(lib)
    ptr, byte, word = ctypes.c_void_p, ctypes.c_uint8, ctypes.c_uint64
    api.wtime_aot_new.argtypes = [ptr, ptr, word, ctypes.POINTER(byte)]
    api.wtime_aot_new.restype = ptr
    api.wtime_aot_call_export.argtypes = [ptr, ctypes.c_char_p, ctypes.c_size_t, word,
                                          ctypes.POINTER(word), ctypes.POINTER(byte)]
    api.wtime_aot_drop.argtypes = [ptr]
    api.wtime_aot_drop.restype = None
    return api


def call_export(api, ctx, name, value):
    answer, trap = ctypes.c_uint64(), ctypes.c_uint8()
    status = api.wtime_aot_call_export(ctx, name, len(name), value,
                                       ctypes.byref(answer), ctypes.byref(trap))
    return status, trap.value if status else answer.value


def check_protocol(library):
    """Compare the full defined dynamic symbol table, even when cross-compiling."""
    expected = {"wtime_aot_" + name for name in (
        "abi_version", "active_allocate", "active_get_global", "active_mem_data", "active_reset",
        "bind_ro_memory", "bind_rw_memory", "call_allocate", "call_export", "call_finish_invocation",
        "call_pure_worker", "call_reset", "drop", "get_global", "import_count", "import_name",
        "mem_data", "mem_grow", "new", "set_global", "trap_message", "unbind_ro_memory", "unbind_rw_memory",
    )}
    table = subprocess.check_output(["readelf", "--dyn-syms", "--wide", library], text=True)
    names = set()
    for line in table.splitlines():
        fields = line.split()
        if len(fields) >= 8 and fields[4] in ("GLOBAL", "WEAK") and fields[6] != "UND":
            names.add(fields[7])
    if names != expected:
        raise RuntimeError(f"{library} missing {sorted(expected - names)}, unexpected {sorted(names - expected)}")
