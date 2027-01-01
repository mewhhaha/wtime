#!/usr/bin/env python3
"""Uses shared libraries of onepass and of wtime-aot in the same way, through all
functions of the C interface, and compares what they answer. Needs wat2wasm."""
import argparse
import ctypes
from ctypes import POINTER, byref, c_char_p, c_int32, c_size_t, c_uint8, c_uint32, c_uint64, c_void_p
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import threading

HOST = ctypes.CFUNCTYPE(c_int32, c_void_p, POINTER(c_void_p), c_uint32, c_uint64, c_uint64, POINTER(c_uint64))
MAIN = """(module
  (import "h" "f" (func $f (param i32) (result i32)))
  (import "h" "g" (func $g (param f64)))
  (import "h" "r" (func $r (param externref i64) (result f32)))
  (import "h" "s" (func $s (param externref) (result i64)))
  (import "h" "n" (func $n (result f64)))
  (import "squid:par" "dispatch" (func $par (param i32) (result i32)))
  (memory (export "memory") 2 10)
  (memory (export "squid:host_ro") 0 3)
  (memory (export "squid:host_rw_out") 0 2)
  (global $count (export "count") (mut i32) (i32.const 7))
  (global (export "fixed") i64 (i64.const -5))
  (global (export "pi") f64 (f64.const 3.25))
  (global (export "half") (mut f32) (f32.const 0.5))
  (global $wide (export "wide") (mut i64) (i64.const 0x123456789abcdef))
  (data (i32.const 16) "hello") (data (i32.const 70000) "far")
  (data $later "0123456789")
  (table 6 funcref) (elem (i32.const 0) $add4 $inc $deep4 $trap4 $wide4)
  (table $refs 3 3 externref)
  (type $t (func (param i32) (result i32)))
  (func $start (global.set $count (i32.add (global.get $count) (i32.const 1)))) (start $start)
  (func $add4 (param i32 i32 i32 i32) (result i32)
    (global.set $count (i32.add (global.get $count) (i32.const 1)))
    (i32.store8 (i32.add (local.get 3) (local.get 0)) (local.get 1))
    (i32.add (i32.mul (i32.add (local.get 0) (local.get 1)) (global.get $count)) (i32.add (local.get 2) (memory.grow (i32.const 1)))))
  (func $deep4 (param i32 i32 i32 i32) (result i32) (call $rec (i32.const 100000000)))
  (func $trap4 (param i32 i32 i32 i32) (result i32) (i32.load (i32.const -4)))
  (func $wide4 (param i64 i64 i64 i64) (result i64) (i64.add (i64.mul (local.get 0) (local.get 1)) (i64.sub (local.get 2) (local.get 3))))
  (func $inc (export "inc") (param i32) (result i32) (global.set $count (i32.add (global.get $count) (i32.const 1))) (i32.add (local.get 0) (i32.const 1)))
  (func (export "cb") (param i32) (result i32) (i32.add (i32.const 100) (call $f (local.get 0))))
  (func (export "cbg") (param f64) (call $g (f64.mul (local.get 0) (f64.const 2))))
  (func (export "cbr") (param externref) (result f32) (call $r (local.get 0) (i64.const 0x1234567890)))
  (func (export "cbs") (param externref) (result i64) (call $s (local.get 0)))
  (func (export "cbn") (result f64) (f64.add (f64.const 1) (call $n)))
  (func (export "par") (param i32) (result i32) (call $par (local.get 0)))
  (func (export "read") (param i32) (result i32) (i32.load8_u (local.get 0)))
  (func (export "read64") (param i32) (result i64) (i64.load offset=65535 (local.get 0)))
  (func (export "div") (param i32) (result i32) (i32.div_s (i32.const -2147483648) (local.get 0)))
  (func (export "rem") (param i64) (result i64) (i64.rem_u (i64.const 1000) (local.get 0)))
  (func (export "un") (param i32) (result i32) unreachable)
  (func (export "tab") (param i32) (result i32) (call_indirect (type $t) (i32.const 5) (local.get 0)))
  (func (export "trunc") (param f64) (result i32) (i32.trunc_f64_s (local.get 0)))
  (func $rec (export "rec") (param i32) (result i32)
    (if (result i32) (local.get 0) (then (i32.add (i32.const 1) (call $rec (i32.sub (local.get 0) (i32.const 1))))) (else (i32.const 0))))
  (func (export "halved") (param f32) (result f32) (f32.mul (local.get 0) (f32.const 0.5)))
  (func (export "grow") (param i32) (result i32) (memory.grow (local.get 0)))
  (func (export "size") (result i32) (memory.size))
  (func (export "keep") (param externref) (table.set $refs (i32.const 1) (local.get 0)))
  (func (export "kept") (param i32) (result externref) (table.get $refs (local.get 0)))
  (func (export "drop") (param i32) (table.set $refs (local.get 0) (ref.null extern)))
  (func (export "null") (param externref) (result i32) (ref.is_null (local.get 0)))
  (func (export "init") (param i32) (result i32) (memory.init $later (local.get 0) (i32.const 2) (i32.const 5)) (i32.load (local.get 0)))
  (func (export "zero") (param i32) (memory.fill (local.get 0) (i32.const 0) (i32.const 70000)))
  (func (export "hread") (param i32) (result i64) (i64.load (memory 1) (local.get 0)))
  (func (export "hfar") (param i32) (result i32) (i32.load16_u (memory 1) offset=0x90000000 (local.get 0)))
  (func (export "hsize") (param i32) (result i32) (i32.add (i32.mul (memory.size 1) (i32.const 100)) (memory.size 2)))
  (func (export "hsum") (param i32) (result i32) (local $i i32) (local $s i32)
    (loop $l (local.set $s (i32.add (i32.mul (local.get $s) (i32.const 31)) (i32.load8_u (memory 1) (local.get $i))))
      (br_if $l (i32.lt_u (local.tee $i (i32.add (local.get $i) (i32.const 1))) (local.get 0))))
    (local.get $s))
  (func (export "hwrite") (param i32) (i32.store (memory 2) offset=1 (local.get 0) (i32.const 0x11223344)))
  (func (export "hloop") (param i32) (local $i i32)
    (loop $l (i32.store8 (memory 2) (local.get $i) (i32.xor (i32.load8_u (memory 1) (local.get $i)) (i32.const 90)))
      (br_if $l (i32.lt_u (local.tee $i (i32.add (local.get $i) (i32.const 1))) (local.get 0)))))
  (func (export "hcopy") (param i32) (memory.copy 2 1 (i32.const 3) (i32.const 1) (local.get 0)))
  (func (export "hin") (param i32) (memory.copy 0 1 (local.get 0) (i32.const 0) (i32.const 100)))
  (func (export "hout") (param i32) (memory.copy 2 0 (i32.const 0) (i32.const 16) (local.get 0)))
  (func (export "hfill") (param i32) (memory.fill 2 (i32.const 1) (i32.const 0xab) (local.get 0)))
  (func (export "squid:allocate") (param i32) (result i32) (global.set $count (i32.add (global.get $count) (i32.const 1)))
    (if (i32.eq (local.get 0) (i32.const 13)) (then unreachable))
    (if (i32.eq (local.get 0) (i32.const 14)) (then (return (call $f (i32.const 14)))))
    (i32.mul (local.get 0) (i32.const 8)))
  (func (export "squid:reset") (param i32) (result i32) (i32.load (local.get 0)))
  (func (export "") (result i32) (i32.const 77))
  (func (export "a\\00b") (result i32) (i32.const 78))
  (func (export "two") (param i32 i32) (result i32) (i32.const 79))
  (func (export "none")))"""
BIG = """(module (memory (export "memory") i64 1 PAGES)
  (func (export "goose.reserve") (param i64 i64) (result i64) (i64.const 5))
  (func (export "read") (param i64) (result i64) (i64.load8_u offset=OFFSET (local.get 0)))
  (func (export "write") (param i64) (i64.store (local.get 0) (i64.const -1)))
  (func (export "sums") (param i64) (result i64) (i64.load (i64.add (i64.mul (local.get 0) (i64.const 8)) (local.get 0))))
  (func (export "fill") (param i64) (memory.fill (local.get 0) (i32.const 1) (i64.const 100)))
  (func (export "grow") (param i64) (result i64) (memory.grow (local.get 0)))
  (func (export "wtime:allocate") (param i32) (result i32) (local.get 0))
  (func (export "wtime:reset") (param i32) (result i64) (i64.const 1))
  (func (export "squid:reset") (param i32) (result i32) (i32.const 2))
  (func (export "wtime:finish_invocation") (result i32) (i32.const 9)))"""


def pointer(value):
    return c_void_p(value)


class Library:
    """Writes down what every call answers."""

    def __init__(self, path):
        self.api = ctypes.CDLL(str(path))
        for name in ("new", "drop"):
            getattr(self.api, "wtime_aot_" + name).restype = c_void_p if name == "new" else None
        self.api.wtime_aot_mem_grow.restype = ctypes.c_int64
        self.log = []
        self.callback = HOST(self.host)
        self.h = None
        self.depth = 0

    def f(self, name, *args):
        return getattr(self.api, "wtime_aot_" + name)(*args)

    def note(self, *what):
        self.log.append(" ".join(str(x) for x in what))

    def new(self, pages=0, callback=True):
        trap = c_uint8(255)
        self.h = self.f("new", pointer(1234), self.callback if callback else None, c_uint64(pages), byref(trap))
        self.note("new", pages, bool(self.h), trap.value)

    def call(self, name, value=0):
        name = name.encode()
        result, trap = c_uint64(0xeeee), c_uint8(255)
        status = self.f("call_export", pointer(self.h), name, c_size_t(len(name)), c_uint64(value & (1 << 64) - 1), byref(result), byref(trap))
        self.note("call", name, value, status, hex(result.value), trap.value)
        return result.value

    def fixed(self, name, *args, handle=None):
        result, trap = c_int32(-77), c_uint8(255)
        status = self.f(name, pointer(self.h) if handle is None else handle, *map(c_uint32, args), byref(result), byref(trap))
        self.note(name, *args, status, result.value, trap.value)

    def get(self, name, handle=None, f="get_global"):
        value, tag = c_uint64(0xeeee), c_uint8(255)
        status = self.f(f, pointer(self.h) if handle is None else handle, name.encode(), c_size_t(len(name)), byref(value), byref(tag))
        self.note(f, name, status, hex(value.value), tag.value)

    def set(self, name, value):
        self.note("set", name, self.f("set_global", pointer(self.h), name.encode(), c_size_t(len(name)), c_uint64(value)))

    def memory(self, handle=None, f="mem_data"):
        at, size = c_void_p(1), c_size_t(1)
        self.f(f, pointer(self.h) if handle is None else handle, byref(at), byref(size))
        return at.value, size.value

    def grow(self, n):
        self.note("mem_grow", n, self.f("mem_grow", pointer(self.h), c_uint64(n)))

    def bind(self, name, index, data, size=None):
        self.note(name, index, self.f(name, pointer(self.h), c_uint32(index), data, c_size_t(ctypes.sizeof(data) if size is None else size)))

    def unbind(self, name, index):
        self.note(name, index, self.f(name, pointer(self.h), c_uint32(index)))

    def host(self, user, call, index, token, payload, result):
        active = ctypes.cast(call, c_void_p)
        at, size = self.memory(active, "active_mem_data")
        self.note("host", user, index, hex(token), hex(payload), size, hex(result[0]), call[1] == at,
                  ctypes.string_at(at + 16, 5) if size else None)
        self.fixed("call_allocate", 1)
        self.call("inc", 1)
        self.get("count", active, "active_get_global")
        self.get("count")
        if index == 0:
            if payload == 1:
                return 1
            if payload == 14:
                self.depth += 1
                self.fixed("active_allocate", 14 if self.depth < 20 else 1, handle=active)
            else:
                self.fixed("active_allocate", payload, handle=active)
                self.fixed("active_reset", 16, handle=active)
                self.fixed("active_reset", 0xffffffff, handle=active)
        if index == 5:
            self.workers(active, payload)
        result[0] = {0: 5, 1: 1, 2: struct.unpack("<I", struct.pack("<f", 1.5))[0] | 7 << 32, 3: 1 << 40, 4: struct.unpack("<Q", struct.pack("<d", 2.5))[0], 5: 3}[index]
        return 0

    def workers(self, active, slot):
        answers = [None] * 8

        def run(k):
            for _ in range(20):
                args = (c_uint64 * 4)(k, k * 10 | 1 << 40, 5, 1000)
                result, trap = c_uint64(0xeeee), c_uint8(255)
                status = self.f("call_pure_worker", active, c_uint32(slot), args, byref(result), byref(trap))
                answers[k] = status, result.value, trap.value
        threads = [threading.Thread(target=run, args=(k,)) for k in range(8)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        at, _ = self.memory(active, "active_mem_data")
        self.note("workers", slot, answers, ctypes.string_at(at + 1000, 8))


def names(x):
    x.note(x.f("abi_version"), x.f("import_count"))
    for i in [*range(7), 1 << 31]:
        a, b, n, m = c_char_p(), c_char_p(), c_size_t(), c_size_t()
        status = x.f("import_name", c_uint32(i), byref(a), byref(n), byref(b), byref(m))
        x.note(status, a.value and a.value[:n.value], b.value and b.value[:m.value])
    for i in range(25):
        a, n = c_char_p(), c_size_t()
        x.note(x.f("trap_message", c_uint8(i), byref(a), byref(n)), a.value and a.value[:n.value])


def floats(x, *values):
    return [struct.unpack("<Q", struct.pack("<d", v))[0] for v in values]


def main_session(x):
    names(x)
    x.new(1)
    x.new(5)
    x.new()
    x.call("inc", 41)
    for name in ("count", "fixed", "pi", "half", "wide", "nothing", ""):
        x.get(name)
    for name in ("count", "fixed", "half", "wide", "nothing"):
        x.set(name, 0x123456789a)
        x.get(name)
    x.call("inc", 1 << 40)
    for value in (0, 1, 14, 2, 13):
        x.depth = 0
        x.call("cb", value)
    x.call("cbg", floats(x, 1.25)[0])
    for name in ("cbr", "cbs", "cbn", "keep", "null"):
        x.call(name, 0xfedcba9876543210)
    for i in (0, 1, 2, 3, -1):
        x.call("kept", i)
    x.call("drop", 1)
    x.call("kept", 1)
    x.call("drop", 9)
    x.call("null", 0)
    for slot in range(8):
        x.call("par", slot)
    x.get("count")
    for i in (16, 70002, 131071, 131072, -1):
        x.call("read", i)
    for i in (65528, 65529, 65530, -1):
        x.call("read64", i)
    for name in ("div", "rem", "un", "tab"):
        for i in (0, 1, 2, -1, 5, 6, 1000):
            x.call(name, i)
    for v in floats(x, 1.5, 1e10, float("nan"), -2147483648.5, -2147483649.0):
        x.call("trunc", v)
    for i in (0, 10, 1000, 100000000, 3):
        x.call("rec", i)
    x.call("halved", 0x7fc00000)
    x.call("halved", 0xff00000040400000)
    for i in (0, 1, 100, 1):
        x.call("grow", i)
        x.call("size")
    for n in (0, 1, 3, 100, -1, 1):
        x.grow(n)
        x.note(x.memory()[1])
    x.call("read", 5 * 65536)
    x.call("init", 100)
    x.call("init", -3)
    x.call("read", 70002)
    x.call("zero", 1000)
    x.call("read", 70002)
    x.call("zero", 0xfffff000)
    for name in ("", "a\0b", "two", "none", "missing", "memory"):
        x.call(name)
    at, size = x.memory()
    x.note(size, ctypes.string_at(at, 32), ctypes.string_at(at + 1000, 16))
    for i in (0, 5, 13, 1 << 30):
        x.fixed("call_allocate", i)
    for i in (16, 0xffffffff):
        x.fixed("call_reset", i)
    x.fixed("call_finish_invocation")
    # Memory of the host.
    source = (c_uint8 * 150000)(*(i * i >> 3 & 255 for i in range(150000)))
    target = (c_uint8 * 100000)()
    x.call("hread", 0)
    x.call("hsize")
    x.call("hcopy", 0)
    x.call("hcopy", 1)
    x.bind("bind_rw_memory", 1, source)
    x.bind("bind_ro_memory", 2, target)
    x.bind("bind_ro_memory", 3, source)
    x.bind("bind_ro_memory", 1, source, 200000)
    x.bind("bind_ro_memory", 1, pointer(0), 1)
    x.bind("bind_ro_memory", 1, pointer(-10 & (1 << 64) - 1), 100)
    x.bind("bind_ro_memory", 1, pointer(at + 100), 100)
    x.bind("bind_ro_memory", 1, source)
    x.bind("bind_rw_memory", 2, ctypes.cast(ctypes.addressof(source) + 149999, c_void_p), 100)
    x.bind("bind_rw_memory", 2, target)
    x.call("hsize")
    for i in (0, 149992, 149993, -8, -1):
        x.call("hread", i)
    x.call("hfar", 0)
    x.call("hfar", 0x70000000)
    x.call("hsum", 150000)
    x.call("hsum", 150001)
    for i in (0, 99995, 99996, -1):
        x.call("hwrite", i)
    for name in ("hcopy", "hfill", "hout", "hloop"):
        for i in (0, 1, 20, 64, 65, 5000, 99997, 99999, 100000, 100001, 150000, -1):
            x.call(name, i)
            x.note(hash(bytes(target)))
    for i in (200, 5 * 65536 - 100, 6 * 65536 - 100, 7 * 65536 - 100, 9 * 65536 - 99, 10 * 65536 - 99, -50):
        x.call("hin", i)
    x.call("par", 0)
    x.unbind("unbind_rw_memory", 1)
    x.unbind("unbind_rw_memory", 2)
    x.unbind("unbind_ro_memory", 1)
    x.call("par", 0)
    x.call("hread", 0)
    at, size = x.memory()
    x.note(size, hash(ctypes.string_at(at, size)))
    first = x.h
    x.new(callback=False)
    x.call("cb", 0)
    x.get("count")
    x.f("drop", pointer(x.h))
    x.h = first
    x.get("count")
    x.f("drop", pointer(first))
    x.h = None
    x.f("drop", None)
    x.call("inc")
    x.grow(1)
    x.get("count")
    x.set("count", 1)
    x.fixed("call_allocate", 1)
    x.fixed("call_finish_invocation")
    x.note(x.memory())


def big_session(x):
    x.new()
    x.new(100)
    for i in (0, 65535, 65536, 1 << 31, 1 << 33, 1 << 34, 1 << 40, 1 << 43, 1 << 47, 1 << 62, -1, -65536):
        for name in ("read", "write", "sums", "fill"):
            x.call(name, i)
    for i in (1, 98, 1, 0, -1, 1 << 40):
        x.call("grow", i)
    x.call("read", 6500000)
    x.call("goose.reserve")
    x.fixed("call_allocate", 3)
    x.fixed("call_reset", 3)
    x.fixed("call_finish_invocation")
    x.note(x.memory()[1])
    x.f("drop", pointer(x.h))


def threads(path):
    """Traps on many threads, each with an instance of its own."""
    failed = []

    def run():
        x = Library(path)
        x.new()
        for i in range(300):
            x.log.clear()
            x.call("read", 16)
            x.call("read", -1)
            x.call("rec", 100000000 if i % 50 == 0 else 5)
            if [line.split()[3] for line in x.log] != ["0", "1", "1" if i % 50 == 0 else "0"]:
                failed.append(x.log)
        x.f("drop", pointer(x.h))
    all_threads = [threading.Thread(target=run) for _ in range(8)]
    for t in all_threads:
        t.start()
    for t in all_threads:
        t.join()
    return failed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compiler", nargs="+", default=[str(Path(__file__).parent / "build/onepass")])
    parser.add_argument("--wtime-aot", default="wtime-aot")
    parser.add_argument("--show", action="store_true")
    args = parser.parse_args()
    wrong = 0
    with tempfile.TemporaryDirectory() as folder:
        folder = Path(folder)
        sources = [("main", MAIN, main_session)]
        sources += [(f"big{pages}", BIG.replace("PAGES", pages).replace("OFFSET", offset), big_session)
                    for pages, offset in (("100", "0"), ("", "0x7fffffff"), ("0x100000000", "0x100000000"))]
        for name, source, session in sources:
            (folder / f"{name}.wat").write_text(source)
            subprocess.run(["wat2wasm", "--enable-all", folder / f"{name}.wat", "-o", folder / f"{name}.wasm"], check=True)
            logs = []
            for kind, command in (("own", [*args.compiler]), ("wtime", [args.wtime_aot])):
                path = folder / f"{name}-{kind}.so"
                subprocess.run([*command, folder / f"{name}.wasm", "--cdylib", "-o", path], check=True)
                x = Library(path)
                session(x)
                logs.append(x.log)
            for own, other in zip(*logs):
                if args.show:
                    print(own)
                if own != other:
                    wrong += 1
                    print(f"{name}: {own}\n  wtime: {other}")
            wrong += len(logs[0]) != len(logs[1])
            print(name, len(logs[0]), "answers compared", flush=True)
        failed = threads(folder / "main-own.so")
        wrong += len(failed)
        print("threads", failed[:1] or "right")
    sys.exit(1 if wrong else 0)


if __name__ == "__main__":
    main()
