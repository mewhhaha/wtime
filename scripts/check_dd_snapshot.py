"""Run an extra request between dd's hibernate and wake on a fresh Goose C Store."""
from contextlib import ExitStack
import ctypes as c
from hashlib import sha256
from pathlib import Path
import struct
import subprocess
import sys

from check_native_scalars import bindings, message, Bytes, Val


def transcode(data, option):
    return subprocess.check_output(["zstd", "-q", option, "-c"], input=data)


def request(wasm, snapshot):
    lib = bindings(Path(__file__).resolve().parents[1] / "build/libwtime_c_api.so")
    ptr, size = c.c_void_p, c.c_size_t
    for name, result, *args in (
        ("store_capture_snapshot", ptr, ptr, c.POINTER(ptr)),
        ("snapshot_to_bytes", ptr, ptr, c.POINTER(Bytes)),
        ("snapshot_from_bytes", ptr, c.c_char_p, size, c.POINTER(ptr)),
        ("snapshot_delete", None, ptr),
        ("store_restore_snapshot", ptr, ptr, ptr),
        ("instance_memory_read", ptr, ptr, ptr, c.c_char_p, size, ptr, size),
        ("instance_memory_write", ptr, ptr, ptr, c.c_char_p, size, ptr, size),
    ):
        fn = getattr(lib, "wtime_" + name)
        fn.argtypes, fn.restype = args, result
    with ExitStack() as cleanup:
        def new(kind, fn, *args):
            err = ptr()
            handle = fn(*args, c.byref(err))
            assert handle, message(lib, err)
            cleanup.callback(getattr(lib, "wtime_" + kind + "_delete"), handle)
            return handle

        def check(err):
            assert not err, message(lib, err)

        engine = new("engine", lib.wtime_engine_new, None)
        module = new("module", lib.wtime_module_new, engine, wasm, len(wasm))
        store = new("store", lib.wtime_store_new, engine)
        linker = new("linker", lib.wtime_linker_new, engine)
        logs = []
        callback = c.CFUNCTYPE(ptr, ptr, c.POINTER(Val), size, c.POINTER(Val), size)

        @callback
        def log(user, args, nargs, results, nresults):
            logs.append((args[0].bits, args[1].bits))

        @callback
        def now(user, args, nargs, results, nresults):
            results[0] = Val(1, 1700000000001)

        check(lib.wtime_linker_define_func(linker, b"dd", b"log", (c.c_uint8 * 2)(), 2, None, 0, log, None, None))
        check(lib.wtime_linker_define_func(linker, b"dd", b"now_ms", None, 0, c.byref(c.c_uint8(1)), 1, now, None, None))
        inst = new("instance", lib.wtime_linker_instantiate, linker, store, module)
        snap = new("snapshot", lib.wtime_snapshot_from_bytes, snapshot, len(snapshot))
        check(lib.wtime_store_restore_snapshot(store, snap))

        def call(name, *args, results=1):
            inputs = (Val * len(args))(*(Val(0, v) for v in args))
            out = Val()
            check(lib.wtime_instance_call(store, inst, name, inputs, len(args), c.byref(out), results))
            return out.bits

        def read(off, length):
            assert length <= 65536
            buf = c.create_string_buffer(length)
            check(lib.wtime_instance_memory_read(store, inst, b"memory", off, buf, length))
            return buf.raw

        body = b"goose"
        start = call(b"dd_alloc", len(body))
        check(lib.wtime_instance_memory_write(store, inst, b"memory", start, body, len(body)))
        response = call(b"dd_handle", start, len(body))
        assert read(response & 0xffffffff, response >> 32) == b"2T:goose"
        assert [read(*pair) for pair in logs] == [body]
        call(b"dd_dealloc", start, len(body), results=0)
        updated = new("snapshot", lib.wtime_store_capture_snapshot, store)
        wire = Bytes()
        check(lib.wtime_snapshot_to_bytes(updated, c.byref(wire)))
        cleanup.callback(lib.wtime_bytes_delete, c.byref(wire))
        return c.string_at(wire.data, wire.len)


if __name__ == "__main__":
    root = Path(sys.argv[1])
    wasm, = root.glob("*/worker.wasm")
    blob = (root / "in.ddpw").read_bytes()
    assert len(blob) < 16 * 1024
    assert blob[:12] == b"DDPW0001\x01\0\0\0" and sha256(blob[:-32]).digest() == blob[-32:]
    raw = transcode(blob[20:-32], "-d")
    assert len(raw) == struct.unpack_from("<Q", blob, 12)[0]
    updated = request(wasm.read_bytes(), raw)
    out = blob[:12] + struct.pack("<Q", len(updated)) + transcode(updated, "-1")
    (root / "out.ddpw").write_bytes(out + sha256(out).digest())
    print("Goose restored dd snapshot, served 2T:goose, logged request and captured new snapshot")
