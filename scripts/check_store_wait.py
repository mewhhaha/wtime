"""Exercise the Linux x64 Store callbacks with native threads and trusted test images."""
from concurrent.futures import ThreadPoolExecutor
import ctypes as c
from hashlib import sha256
import json
from pathlib import Path
import re
import subprocess
import sys
import time

from check_native_scalars import ROOT, bindings, message, serialize


def await_condition(check):
    deadline = time.monotonic() + 5
    while not check():
        assert time.monotonic() < deadline, "wait queue did not reach the expected state"
        time.sleep(0.001)


class Store:
    def __init__(self, path):
        self.lib = c.CDLL(str(path))
        self.wait = self.lib.wt_wait
        self.wait.argtypes = [c.c_void_p, c.c_void_p, c.c_uint64, c.c_int64, c.c_uint32]
        self.notify = self.lib.wt_notify
        self.notify.argtypes = [c.c_void_p, c.c_void_p, c.c_uint32]
        self.queue = (c.c_uint64 * 3)()
        self.interrupt = c.c_uint32()
        self.memory = c.create_string_buffer(65536)
        self.desc = (c.c_uint64 * 4)(c.addressof(self.memory), 65536, 1, 1)

    def frame(self, size=4096):
        frame = (c.c_uint64 * ((512 + size) // 8))()
        frame[152 // 8] = c.cast(self.wait, c.c_void_p).value
        frame[160 // 8] = c.cast(self.notify, c.c_void_p).value
        frame[432 // 8] = c.addressof(self.queue)
        frame[512 // 8] = c.addressof(self.memory)
        frame[(512+24) // 8] = c.addressof(self.desc)
        frame[(512+144) // 8] = c.addressof(frame)
        frame[(512+216) // 8] = c.addressof(self.interrupt)
        return frame


def exercise_callbacks(store):
    state = store.frame()
    address = c.addressof(store.memory)
    value = c.c_uint64.from_buffer(store.memory)
    value.value = 1 << 32
    assert store.wait(state, address, 0, 0, 1) == 1
    assert store.wait(state, address, 0, 0, 0) == 2
    before = time.monotonic_ns()
    assert store.wait(state, address, value.value, 12_000_000, 1) == 2
    assert time.monotonic_ns() - before >= 12_000_000
    with ThreadPoolExecutor(max_workers=3) as pool:
        try:
            def park(addr, wide, timeout):
                last = store.queue[2]
                task = pool.submit(store.wait, store.frame(), addr, value.value, timeout, wide)
                await_condition(lambda: store.queue[2] != last)
                return task

            first = park(address, 1, -1)
            other = park(address + 8, 0, -1)
            second = park(address, 0, 5_000_000_000)
            value.value = 0
            assert store.notify(state, address, 0) == 0
            assert store.notify(state, address, 1) == 1
            assert first.result(timeout=2) == 0
            assert not second.done() and not other.done()
            assert store.notify(state, address, 0xffffffff) == 1
            assert second.result(timeout=2) == 0
            assert store.notify(state, address, 1) == 0 and not other.done()
            store.interrupt.value = 1
            assert other.result(timeout=2) == 0
        finally:
            store.interrupt.value = 1
    assert not any(store.queue)
    store.interrupt.value = 0
    print("Goose callbacks passed mixed-width FIFO, count, address, deadline and interrupt checks")


def workers(tmp, cache):
    # WABT cannot parse thread commands. Extract both modules verbatim
    # from the locked fixture and reproduce its shared import and actions.
    name = "threads/test/core/threads/wait_notify.wast"
    lock = json.loads((ROOT / "docs/architecture/corpus-lock.json").read_text())
    source = (cache / name).read_bytes()
    assert sha256(source).hexdigest() == next(i["sha256"] for i in lock["files"] if i["path"] == name)
    modules = re.findall(rb"^  (\(module\n.*?^  \))$", source, re.M | re.S)
    assert len(modules) == 2 and b'(memory (export "shared") 1 1 shared)' in source
    for i, module in enumerate(modules):
        wat = tmp / f"worker-{i}.wat"
        wat.write_bytes(module)
        subprocess.run(["wat2wasm", "--enable-threads", wat, "-o", wat.with_suffix(".wasm")], check=True)
        yield wat.with_suffix(".wasm").read_bytes()


class Worker:
    """Minimal ABI 5 loader for the two no-argument workers with one imported page."""

    def __init__(self, path, store):
        self.lib = c.CDLL(str(path))
        self.desc = (c.c_uint64 * 12)()
        self.lib.wt_store_get_desc.restype = None
        self.lib.wt_store_get_desc(self.desc)
        assert self.desc[0] == (5 | (4 << 32))
        self.frame = store.frame(self.desc[1])
        self.ctx = c.addressof(self.frame) + 512
        assert c.CFUNCTYPE(c.c_uint32, c.c_void_p)(self.desc[8])(self.ctx) == 0

    def invoke(self, index):
        # Both modules declare distinct signatures in function order.
        def entry(slot):
            table = self.desc[slot]
            ptr = table + c.c_int32.from_address(table + 4 * index).value
            if slot == 9:
                assert self.desc[2] <= ptr < self.desc[3]
            return ptr

        tramp = c.CFUNCTYPE(c.c_uint32, *([c.c_void_p] * 4))(entry(11))
        result = c.c_uint64()
        status = tramp(self.ctx, entry(9), None, c.byref(result))
        assert status == 0, status
        return result.value


def replay(tmp, cache, library, store):
    lib = bindings(library)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    assert engine, message(lib, err)
    instances = []
    try:
        for i, raw in enumerate(workers(tmp, cache)):
            mod = lib.wtime_module_new(engine, raw, len(raw), c.byref(err))
            assert mod, message(lib, err)
            try:
                path = tmp / f"worker-{i}.cwasm"
                path.write_bytes(serialize(lib, mod))
                instances.append(Worker(path, store))
            finally:
                lib.wtime_module_delete(mod)
    finally:
        lib.wtime_engine_delete(engine)
    one, two = instances
    with ThreadPoolExecutor(max_workers=2) as pool:
        wait = pool.submit(one.invoke, 0)
        assert pool.submit(two.invoke, 0).result(timeout=5) == 0
        pool.submit(two.invoke, 1).result(timeout=5)
        assert wait.result(timeout=5) == 0
    assert not any(store.queue)
    print(f"{library}: locked wait_notify.wast workers passed on two native threads")


if __name__ == "__main__":
    queue, cache, library = map(Path, sys.argv[1:])
    store = Store(queue)
    exercise_callbacks(store)
    replay(queue.parent, cache, library, store)
