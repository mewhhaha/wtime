"""Focused differential tests for x64 sparse equality-filtered scan loop narrowing."""
import argparse
import os
from pathlib import Path
import subprocess
import tempfile

DRIVER_C = r"""
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <xmmintrin.h>

typedef int32_t (*host_fn_t)(void *, void *, uint32_t, uint64_t, uint64_t, uint64_t *);
typedef void *(*fn_new)(void *, host_fn_t, uint64_t, uint8_t *);
typedef void (*fn_drop)(void *);
typedef int32_t (*fn_call)(void *, const uint8_t *, size_t, uint64_t, uint64_t *, uint8_t *);
typedef void (*fn_mem)(void *, uint8_t **, size_t *);

static uint64_t hash_mem(const uint8_t *p, size_t n) {
    uint64_t h = 14695981039346656037ULL;
    for (size_t i = 0; i < n; i++) {
        if (p[i]) {
            h ^= (uint64_t)i * 1099511628211ULL ^ p[i];
            h *= 1099511628211ULL;
        }
    }
    return h;
}

int main(int argc, char **argv) {
    if (argc < 2) { fprintf(stderr, "usage: driver so_path\n"); return 2; }
    void *dl = dlopen(argv[1], RTLD_NOW);
    if (!dl) { fprintf(stderr, "dlopen: %s\n", dlerror()); return 3; }
    fn_new b_new = (fn_new)dlsym(dl, "wtime_aot_new");
    fn_drop b_drop = (fn_drop)dlsym(dl, "wtime_aot_drop");
    fn_call b_call = (fn_call)dlsym(dl, "wtime_aot_call_export");
    fn_mem b_mem = (fn_mem)dlsym(dl, "wtime_aot_mem_data");
    if (!b_new || !b_drop || !b_call || !b_mem) { fprintf(stderr, "dlsym failed\n"); return 4; }

    uint8_t tr = 0;
    void *h = b_new(NULL, NULL, 0, &tr);
    if (!h) { fprintf(stderr, "new failed tr=%u\n", tr); return 5; }
    size_t mem_len = 0;
    uint8_t *mem = NULL;
    b_mem(h, &mem, &mem_len);
    if (!mem || mem_len < 65536) { fprintf(stderr, "mem failed\n"); return 6; }

    char name[64];
    unsigned long long arg = 0;
    while (scanf("%63s %llx", name, &arg) == 2) {
        memset(mem, 0, mem_len);
        uint64_t res = 0;
        tr = 0;
        // Round upward in the host to expose missing Wasm rounding isolation.
        _mm_setcsr(0x5f80);
        int32_t rc = b_call(h, (const uint8_t *)name, strlen(name), (uint64_t)arg, &res, &tr);
        if (_mm_getcsr() != 0x5f80) { fprintf(stderr, "host MXCSR changed in %s\n", name); return 7; }
        uint64_t mh = hash_mem(mem, mem_len);
        printf("%s %08llx rc=%d tr=%u res=%08llx mem=%016llx\n",
               name, arg, rc, (unsigned)tr, (unsigned long long)(uint32_t)res, (unsigned long long)mh);
    }

    b_drop(h);
    dlclose(dl);
    return 0;
}
"""


def leb_u32(v: int) -> bytes:
    out = bytearray()
    while True:
        c = v & 0x7F
        v >>= 7
        if v:
            c |= 0x80
        out.append(c)
        if not v:
            return bytes(out)


def leb_i32(v: int) -> bytes:
    v &= 0xFFFFFFFF
    if v >= 0x80000000:
        v -= 0x100000000
    out = bytearray()
    while True:
        c = v & 0x7F
        v >>= 7
        if (v == 0 and (c & 0x40) == 0) or (v == -1 and (c & 0x40) != 0):
            out.append(c)
            return bytes(out)
        out.append(c | 0x80)


def sec(sid: int, payload: bytes) -> bytes:
    return bytes([sid]) + leb_u32(len(payload)) + payload


def body(locals_spec: list[tuple[int, int]], code: bytes | bytearray) -> bytes:
    p = bytearray(leb_u32(len(locals_spec)))
    for cnt, ty in locals_spec:
        p += leb_u32(cnt) + bytes([ty])
    p += bytes(code) + b"\x0b"
    return leb_u32(len(p)) + bytes(p)


def i32c(v: int) -> bytes:
    return b"\x41" + leb_i32(v)


def lget(i: int) -> bytes:
    return b"\x20" + leb_u32(i)


def lset(i: int) -> bytes:
    return b"\x21" + leb_u32(i)


def ltee(i: int) -> bytes:
    return b"\x22" + leb_u32(i)


def build_test_wasm(use_select=False) -> bytes:
    # Types:
    # 0: (i32) -> i32
    # 1: (i32, i32, i32) -> i32   (edge / pure callee helpers)
    # 2: (i32, i32, i32, i32, i32) -> i32 (trap-order callee)
    # 3: (i32) -> ()              (void side-effect helper for cold_br_call test)
    types = bytearray([4])
    types += bytes([0x60, 1, 0x7F, 1, 0x7F])
    types += bytes([0x60, 3, 0x7F, 0x7F, 0x7F, 1, 0x7F])
    types += bytes([0x60, 5, 0x7F, 0x7F, 0x7F, 0x7F, 0x7F, 1, 0x7F])
    types += bytes([0x60, 1, 0x7F, 0])

    # Helper functions (indices 0..4):
    # f0 ($edge): (u, v, n) -> ((v == (u+1)%n) | (v == (u+3)%n))
    def either(a, b):
        if use_select:
            return i32c(1) + a + b + b"\x1b"
        return a + b + b"\x72"

    h_edge = (
        lget(0) + i32c(1) + b"\x6a" + lget(2) + b"\x70" + lset(3)
        + lget(0) + i32c(3) + b"\x6a" + lget(2) + b"\x70" + lset(4)
        + either(lget(1) + lget(3) + b"\x46", lget(1) + lget(4) + b"\x46")
    )
    # f1 ($trap_order): (v, a, b, c, d) -> k1 = a /s b, k2 = c /s d; (v == k1) | (v == k2)
    h_trap_order = (
        lget(1) + lget(2) + b"\x6d" + lset(5)
        + lget(3) + lget(4) + b"\x6d" + lset(6)
        + either(lget(0) + lget(5) + b"\x46", lget(0) + lget(6) + b"\x46")
    )
    # f2 ($trap_rev): (v, a, b, c, d) -> t1 = a /s b; t2 = c /s d; k = t2 + t1; v == k (reversed inside binop!)
    h_trap_rev = (
        lget(1) + lget(2) + b"\x6d" + lset(5)
        + lget(3) + lget(4) + b"\x6d" + lset(6)
        + lget(0) + lget(6) + lget(5) + b"\x6a\x46"
    )
    # f3 ($dead_trap): (v, a, b) -> tmp = a /u b; tmp = 5; v == tmp (dead trap must NOT be dropped!)
    h_dead_trap = (
        lget(1) + lget(2) + b"\x6e" + lset(3)
        + i32c(5) + lset(3)
        + lget(0) + lget(3) + b"\x46"
    )
    # f4 ($mark_void): (x) -> mem[500 + (x & 63)] += 1
    h_mark_void = (
        lget(0) + i32c(63) + b"\x71" + i32c(500) + b"\x6a"
        + lget(0) + i32c(63) + b"\x71" + i32c(500) + b"\x6a\x2d\x00\x00"
        + i32c(1) + b"\x6a\x3a\x00\x00"
    )

    # Test functions (all type 0: (packed: i32) -> i32):
    # f5 narrow_1k: init=p&0xff, lim=(p>>8)&0xff, k1=(p>>16)&0xff; returns (acc << 8) | final_v
    b_narrow_1k = (
        lget(0) + i32c(0xFF) + b"\x71" + lset(4)                  # v = init
        + lget(0) + i32c(8) + b"\x76" + i32c(0xFF) + b"\x71" + lset(2)  # lim
        + lget(0) + i32c(16) + b"\x76" + i32c(0xFF) + b"\x71" + lset(3) # k1
        + i32c(1) + lset(5)                                       # acc = 1
        + b"\x02\x40\x03\x40"
        + lget(4) + lget(2) + b"\x4f\x0d\x01"
        + lget(4) + lget(3) + b"\x46\x04\x40"
        + lget(5) + i32c(31) + b"\x6c" + lget(4) + b"\x6a" + i32c(7) + b"\x6a" + lset(5)
        + lget(4) + i32c(64) + b"\x6a" + lget(4) + i32c(1) + b"\x6a\x3a\x00\x00"
        + b"\x0b"
        + lget(4) + i32c(1) + b"\x6a" + lset(4) + b"\x0c\x00\x0b\x0b"
        + lget(5) + i32c(8) + b"\x74" + lget(4) + b"\x73"
    )

    # f6 narrow_2k: init=p&0xf, lim=(p>>4)&0xf, k1=(p>>8)&0xf, k2=(p>>12)&0xf; returns acc ^ (cnt<<24) ^ (v<<16)
    b_narrow_2k = (
        lget(0) + i32c(15) + b"\x71" + lset(5)                     # v = init
        + lget(0) + i32c(4) + b"\x76" + i32c(15) + b"\x71" + lset(2)  # lim
        + lget(0) + i32c(8) + b"\x76" + i32c(15) + b"\x71" + lset(3)  # k1
        + lget(0) + i32c(12) + b"\x76" + i32c(15) + b"\x71" + lset(4) # k2
        + i32c(5) + lset(6)                                        # acc
        + i32c(0) + lset(7)                                        # cnt
        + b"\x02\x40\x03\x40"
        + lget(5) + lget(2) + b"\x4f\x0d\x01"
        + lget(5) + lget(3) + b"\x46" + lget(5) + lget(4) + b"\x46\x72\x04\x40"
        + lget(6) + i32c(131) + b"\x6c" + lget(5) + b"\x6a" + i32c(3) + b"\x6a" + lset(6)
        + lget(7) + i32c(320) + b"\x6a" + lget(5) + b"\x3a\x00\x00"
        + lget(7) + i32c(1) + b"\x6a" + lset(7)
        + b"\x0b"
        + lget(5) + i32c(1) + b"\x6a" + lset(5) + b"\x0c\x00\x0b\x0b"
        + lget(6) + lget(7) + i32c(24) + b"\x74\x73" + lget(5) + i32c(16) + b"\x74\x73"
    )

    # f7 narrow_u32max: init = 0xFFFFFFF8 + (p&7), lim = 0xFFFFFFFF (or 0xFFFFFFFE if bit 16 set),
    #                   k1 = 0xFFFFFFF8 + ((p>>4)&7), k2 = 0xFFFFFFF8 + ((p>>8)&7)
    b_narrow_u32max = (
        i32c(-8) + lget(0) + i32c(7) + b"\x71\x6a" + lset(4)          # v = init
        + i32c(-1) + lget(0) + i32c(16) + b"\x76" + i32c(1) + b"\x71\x6b" + lset(1) # lim
        + i32c(-8) + lget(0) + i32c(4) + b"\x76" + i32c(7) + b"\x71\x6a" + lset(2)  # k1
        + i32c(-8) + lget(0) + i32c(8) + b"\x76" + i32c(7) + b"\x71\x6a" + lset(3)  # k2
        + i32c(17) + lset(5)                                           # acc
        + b"\x02\x40\x03\x40"
        + lget(4) + lget(1) + b"\x4f\x0d\x01"
        + lget(4) + lget(2) + b"\x46" + lget(4) + lget(3) + b"\x46\x72\x04\x40"
        + lget(5) + i32c(37) + b"\x6c" + lget(4) + b"\x73" + lset(5)
        + b"\x0b"
        + lget(4) + i32c(1) + b"\x6a" + lset(4) + b"\x0c\x00\x0b\x0b"
        + lget(5) + lget(4) + b"\x73"
    )

    # f8 dowhile_1k: unguarded do-while (must NOT mis-narrow when init >= limit!)
    b_dowhile_1k = (
        lget(0) + i32c(15) + b"\x71" + lset(1)
        + lget(0) + i32c(4) + b"\x76" + i32c(15) + b"\x71" + lset(2)
        + lget(0) + i32c(8) + b"\x76" + i32c(15) + b"\x71" + lset(3)
        + i32c(0) + lset(4)
        + b"\x03\x40"
        + lget(1) + lget(3) + b"\x46\x04\x40"
        + lget(4) + lget(1) + b"\x6a" + i32c(100) + b"\x6a" + lset(4)
        + b"\x0b"
        + lget(1) + i32c(1) + b"\x6a" + ltee(1) + lget(2) + b"\x49\x0d\x00\x0b"
        + lget(4) + lget(1) + i32c(16) + b"\x74\x73"
    )

    # f9 narrow_2k_trap: writes mem[65530 + v] = v + 0x50 (OOB traps for v >= 6!)
    b_narrow_2k_trap = (
        lget(0) + i32c(15) + b"\x71" + lset(1)                         # k1
        + lget(0) + i32c(4) + b"\x76" + i32c(15) + b"\x71" + lset(2)   # k2
        + i32c(0) + lset(3)                                            # v = 0
        + i32c(0) + lset(4)                                            # acc
        + b"\x02\x40\x03\x40"
        + lget(3) + i32c(12) + b"\x4f\x0d\x01"
        + lget(3) + lget(1) + b"\x46" + lget(3) + lget(2) + b"\x46\x72\x04\x40"
        + lget(3) + i32c(65530) + b"\x6a" + lget(3) + i32c(0x50) + b"\x6a\x3a\x00\x00"
        + lget(4) + i32c(17) + b"\x6c" + lget(3) + b"\x6a" + lset(4)
        + b"\x0b"
        + lget(3) + i32c(1) + b"\x6a" + lset(3) + b"\x0c\x00\x0b\x0b"
        + lget(4)
    )

    # f10 callee_2k: u = p&15, n = (p>>4)&15, init = (p>>8)&15; calls $edge(u, v, n)
    b_callee_2k = (
        lget(0) + i32c(15) + b"\x71" + lset(1)                         # u
        + lget(0) + i32c(4) + b"\x76" + i32c(15) + b"\x71" + lset(2)   # n = limit
        + lget(0) + i32c(8) + b"\x76" + i32c(15) + b"\x71" + lset(3)   # v = init
        + i32c(3) + lset(4)                                            # acc
        + i32c(0) + lset(5)                                            # cnt
        + b"\x02\x40\x03\x40"
        + lget(3) + lget(2) + b"\x4f\x0d\x01"
        + lget(1) + lget(3) + lget(2) + b"\x10\x00\x04\x40"            # call $edge
        + lget(4) + i32c(41) + b"\x6c" + lget(3) + b"\x6a" + i32c(1) + b"\x6a" + lset(4)
        + lget(5) + i32c(200) + b"\x6a" + lget(3) + b"\x3a\x00\x00"
        + lget(5) + i32c(1) + b"\x6a" + lset(5)
        + b"\x0b"
        + lget(3) + i32c(1) + b"\x6a" + lset(3) + b"\x0c\x00\x0b\x0b"
        + lget(4) + lget(3) + i32c(16) + b"\x74\x73"
    )

    # f11 callee_trap_order: mode = p&3, lim = (p>>4)&7, init = (p>>8)&7
    # mode 0: a=INT_MIN,b=-1 (overflow), c=1,d=0 (divide) -> MUST trap overflow(6)
    # mode 1: a=1,b=0 (divide), c=INT_MIN,d=-1 (overflow) -> MUST trap divide(5)
    # mode 2: a=6,b=2 (3), c=10,d=5 (2) -> no trap
    # mode 3: same as mode 0 but via $trap_rev (reversed binary child trap order) -> MUST still trap overflow(6)
    b_callee_trap_order = (
        lget(0) + i32c(3) + b"\x71" + lset(1)                          # mode
        + lget(0) + i32c(4) + b"\x76" + i32c(7) + b"\x71" + lset(2)    # lim
        + lget(0) + i32c(8) + b"\x76" + i32c(7) + b"\x71" + lset(3)    # v = init
        + i32c(0) + lset(8)                                            # acc
        # set a(4),b(5),c(6),d(7)
        + lget(1) + i32c(0) + b"\x46\x04\x40"
        + i32c(-2147483648) + lset(4) + i32c(-1) + lset(5) + i32c(1) + lset(6) + i32c(0) + lset(7)
        + b"\x05"
        + lget(1) + i32c(1) + b"\x46\x04\x40"
        + i32c(1) + lset(4) + i32c(0) + lset(5) + i32c(-2147483648) + lset(6) + i32c(-1) + lset(7)
        + b"\x05"
        + lget(1) + i32c(2) + b"\x46\x04\x40"
        + i32c(6) + lset(4) + i32c(2) + lset(5) + i32c(10) + lset(6) + i32c(5) + lset(7)
        + b"\x05"
        + i32c(-2147483648) + lset(4) + i32c(-1) + lset(5) + i32c(1) + lset(6) + i32c(0) + lset(7)
        + b"\x0b\x0b\x0b"
        + lget(1) + i32c(3) + b"\x47\x04\x40"
        + b"\x02\x40\x03\x40"
        + lget(3) + lget(2) + b"\x4f\x0d\x01"
        + lget(3) + lget(4) + lget(5) + lget(6) + lget(7) + b"\x10\x01\x04\x40"  # call $trap_order
        + lget(8) + i32c(13) + b"\x6c" + lget(3) + b"\x6a" + lset(8)
        + b"\x0b"
        + lget(3) + i32c(1) + b"\x6a" + lset(3) + b"\x0c\x00\x0b\x0b"
        + b"\x05"
        + b"\x02\x40\x03\x40"
        + lget(3) + lget(2) + b"\x4f\x0d\x01"
        + lget(3) + lget(4) + lget(5) + lget(6) + lget(7) + b"\x10\x02\x04\x40"  # call $trap_rev
        + lget(8) + i32c(13) + b"\x6c" + lget(3) + b"\x6a" + lset(8)
        + b"\x0b"
        + lget(3) + i32c(1) + b"\x6a" + lset(3) + b"\x0c\x00\x0b\x0b"
        + b"\x0b"
        + lget(8) + lget(3) + i32c(16) + b"\x74\x73"
    )

    # f12 callee_dead_trap: lim = p&7, div = (p>>4)&7
    b_callee_dead_trap = (
        lget(0) + i32c(7) + b"\x71" + lset(1)                          # lim
        + lget(0) + i32c(4) + b"\x76" + i32c(7) + b"\x71" + lset(2)    # div
        + i32c(0) + lset(3)                                            # v = 0
        + i32c(0) + lset(4)                                            # acc
        + b"\x02\x40\x03\x40"
        + lget(3) + lget(1) + b"\x4f\x0d\x01"
        + lget(3) + i32c(10) + lget(2) + b"\x10\x03\x04\x40"           # call $dead_trap
        + lget(4) + lget(3) + b"\x6a" + lset(4)
        + b"\x0b"
        + lget(3) + i32c(1) + b"\x6a" + lset(3) + b"\x0c\x00\x0b\x0b"
        + lget(4)
    )

    # f13 shape2_skip_ne: Shape 2 `block { (v != k1) & (v != k2); br_if 0; ... br_if 0; call $mark_void; end }`
    b_shape2 = (
        lget(0) + i32c(15) + b"\x71" + lset(1)                         # v = init
        + lget(0) + i32c(4) + b"\x76" + i32c(15) + b"\x71" + lset(2)   # lim
        + lget(0) + i32c(8) + b"\x76" + i32c(15) + b"\x71" + lset(3)   # k1
        + lget(0) + i32c(12) + b"\x76" + i32c(15) + b"\x71" + lset(4)  # k2
        + i32c(1) + lset(5)                                            # acc
        + b"\x02\x40\x03\x40"
        + lget(1) + lget(2) + b"\x4f\x0d\x01"
        + b"\x02\x40"                                                  # skip block @3
        + lget(1) + lget(3) + b"\x47" + lget(1) + lget(4) + b"\x47\x71\x0d\x00"
        + lget(5) + i32c(29) + b"\x6c" + lget(1) + b"\x6a" + lset(5)
        # Trailing `br_if 0; local.get v; call $mark_void; end` tests vs_match_cold_br_call safety!
        + lget(1) + i32c(1) + b"\x71\x0d\x00"                          # skip call if v is odd
        + lget(1) + b"\x10\x04"                                        # call $mark_void(v)
        + b"\x0b"
        + lget(1) + i32c(1) + b"\x6a" + lset(1) + b"\x0c\x00\x0b\x0b"
        + lget(5) + lget(1) + i32c(20) + b"\x74\x73"
    )

    # f14 early_br_exit: tests `br 2` (exit outer block keeping v=match) & `br 0` (continue to 2nd match)
    # init=0, lim=16, k1=p&15, k2=(p>>4)&15, stop_on=(p>>8)&15, skip_on=(p>>12)&15
    b_early_br = (
        lget(0) + i32c(15) + b"\x71" + lset(1)                         # k1
        + lget(0) + i32c(4) + b"\x76" + i32c(15) + b"\x71" + lset(2)   # k2
        + lget(0) + i32c(8) + b"\x76" + i32c(15) + b"\x71" + lset(3)   # stop_on
        + lget(0) + i32c(12) + b"\x76" + i32c(15) + b"\x71" + lset(4)  # skip_on
        + i32c(0) + lset(5)                                            # v = 0
        + i32c(7) + lset(6)                                            # acc
        + b"\x02\x40\x03\x40"
        + lget(5) + i32c(16) + b"\x4f\x0d\x01"
        + lget(5) + lget(1) + b"\x46" + lget(5) + lget(2) + b"\x46\x72\x04\x40"
        + lget(5) + lget(4) + b"\x46\x0d\x00"                          # if v == skip_on: br 0 (latch)
        + lget(6) + i32c(53) + b"\x6c" + lget(5) + b"\x6a" + lset(6)
        + lget(5) + lget(3) + b"\x46\x0d\x02"                          # if v == stop_on: br 2 (outer exit!)
        + lget(6) + i32c(1) + b"\x6a" + lset(6)
        + b"\x0b"
        + lget(5) + i32c(1) + b"\x6a" + lset(5) + b"\x0c\x00\x0b\x0b"
        + lget(6) + lget(5) + i32c(24) + b"\x74\x73"
    )

    # f15 unsafe_br_loop: body has `br 1` (re-enters loop @2 without v+=1! Must NOT be narrowed!)
    b_unsafe_br_loop = (
        lget(0) + i32c(7) + b"\x71" + lset(1)                          # k1
        + i32c(0) + lset(2)                                            # v = 0
        + i32c(0) + lset(3)                                            # acc
        + b"\x02\x40\x03\x40"
        + lget(2) + i32c(8) + b"\x4f\x0d\x01"
        + lget(2) + lget(1) + b"\x46\x04\x40"
        + lget(3) + i32c(1) + b"\x6a" + lset(3)
        + lget(3) + i32c(3) + b"\x49\x0d\x01"                          # while acc < 3: br 1 (re-enter loop @2!)
        + b"\x0b"
        + lget(2) + i32c(1) + b"\x6a" + lset(2) + b"\x0c\x00\x0b\x0b"
        + lget(3)
    )

    # f16 unsafe_mut_key: body mutates k1 (must NOT be narrowed!)
    b_unsafe_mut_key = (
        lget(0) + i32c(7) + b"\x71" + lset(1)                          # k1
        + i32c(0) + lset(2)                                            # v = 0
        + i32c(0) + lset(3)                                            # acc
        + b"\x02\x40\x03\x40"
        + lget(2) + i32c(16) + b"\x4f\x0d\x01"
        + lget(2) + lget(1) + b"\x46\x04\x40"
        + lget(3) + i32c(19) + b"\x6c" + lget(2) + b"\x6a" + lset(3)
        + lget(1) + i32c(3) + b"\x6a" + lset(1)                        # mutates k1!
        + b"\x0b"
        + lget(2) + i32c(1) + b"\x6a" + lset(2) + b"\x0c\x00\x0b\x0b"
        + lget(3)
    )

    # f17 nested_sparse: 2D nested sparse loops + non-empty operand stack + flipped le_u + xor/compound key
    b_nested = (
        lget(0) + i32c(7) + b"\x71" + lset(1)                          # ok1
        + lget(0) + i32c(4) + b"\x76" + i32c(7) + b"\x71" + lset(2)    # ok2
        + lget(0) + i32c(8) + b"\x76" + i32c(7) + b"\x71" + lset(3)    # ik1
        + lget(0) + i32c(12) + b"\x76" + i32c(7) + b"\x71" + lset(4)   # ik2
        + i32c(0) + lset(5)                                            # ov
        + i32c(1) + lset(7)                                            # acc
        + i32c(0x1234)                                                 # live value on operand stack!
        + b"\x02\x40\x03\x40"
        + i32c(8) + lget(5) + b"\x4d\x0d\x01"                          # 8 <=u ov -> br_if 1 (flipped!)
        + lget(5) + lget(1) + b"\x46" + lget(5) + lget(2) + b"\x46\x72\x04\x40"
        + i32c(0) + lset(6)                                            # iv = 0
        + b"\x02\x40\x03\x40"
        + lget(6) + i32c(8) + b"\x4f\x0d\x01"
        # inner 2-key with compound RHS: (iv == (ik1 + ov) & 7) | (iv ^ ((ik2 + 1) ^ (ov * 3) & 7) == 0)
        + lget(6) + lget(3) + lget(5) + b"\x6a" + i32c(7) + b"\x71\x46"
        + lget(6) + lget(4) + i32c(1) + b"\x6a" + lget(5) + i32c(3) + b"\x6c\x73" + i32c(7) + b"\x71\x73\x45\x72"
        + b"\x04\x40"
        + lget(7) + i32c(73) + b"\x6c" + lget(5) + i32c(8) + b"\x6c" + lget(6) + b"\x6a\x6a" + lset(7)
        + b"\x0b"
        + i32c(1) + lget(6) + b"\x6a" + lset(6) + b"\x0c\x00\x0b\x0b"  # commutative 1 + iv
        + b"\x0b"
        + lget(5) + i32c(1) + b"\x6a" + lset(5) + b"\x0c\x00\x0b\x0b"
        + lget(7) + b"\x6a"                                            # add live 0x1234 from operand stack!
    )

    # f18 unpinned_locals: 12 scalar locals so v/limit/k1/k2 are unpinned on stack frame
    b_unpinned = bytearray()
    for i in range(1, 9):
        b_unpinned += lget(0) + i32c(i) + b"\x6a" + lset(i)
    # Use locals 1..8 heavily in a tiny warm loop so they take all 5 pin slots
    b_unpinned += i32c(0) + lset(9)
    b_unpinned += b"\x02\x40\x03\x40" + lget(9) + i32c(4) + b"\x4f\x0d\x01"
    for i in range(1, 9):
        b_unpinned += lget(i) + i32c(1) + b"\x6a" + lset(i)
    b_unpinned += lget(9) + i32c(1) + b"\x6a" + lset(9) + b"\x0c\x00\x0b\x0b"
    # Now locals 9(v), 10(lim), 11(k1), 12(k2) run sparse loop unpinned
    b_unpinned += (
        lget(0) + i32c(15) + b"\x71" + lset(9)
        + lget(0) + i32c(4) + b"\x76" + i32c(15) + b"\x71" + lset(10)
        + lget(0) + i32c(8) + b"\x76" + i32c(15) + b"\x71" + lset(11)
        + lget(0) + i32c(12) + b"\x76" + i32c(15) + b"\x71" + lset(12)
        + b"\x02\x40\x03\x40"
        + lget(9) + lget(10) + b"\x4f\x0d\x01"
        + lget(9) + lget(11) + b"\x46" + lget(9) + lget(12) + b"\x46\x72\x04\x40"
        + lget(1) + i32c(31) + b"\x6c" + lget(9) + b"\x6a" + lset(1)
        + b"\x0b"
        + lget(9) + i32c(1) + b"\x6a" + lset(9) + b"\x0c\x00\x0b\x0b"
        + lget(1) + lget(2) + b"\x73" + lget(9) + i32c(16) + b"\x74\x73"
    )

    func_types = [1, 2, 2, 1, 3] + [0] * 14
    funcs = leb_u32(len(func_types)) + bytes(func_types)
    mem = bytes([1, 0x01, 1, 1])  # fixed 64 KiB

    exports_list = [
        ("wtime:memory", 2, 0),
        ("narrow_1k", 0, 5),
        ("narrow_2k", 0, 6),
        ("narrow_u32max", 0, 7),
        ("dowhile_1k", 0, 8),
        ("narrow_2k_trap", 0, 9),
        ("callee_2k", 0, 10),
        ("callee_trap_order", 0, 11),
        ("callee_dead_trap", 0, 12),
        ("shape2_skip_ne", 0, 13),
        ("early_br_exit", 0, 14),
        ("unsafe_br_loop", 0, 15),
        ("unsafe_mut_key", 0, 16),
        ("nested_sparse", 0, 17),
        ("unpinned_locals", 0, 18),
    ]
    exps = bytearray(leb_u32(len(exports_list)))
    for name, kind, idx in exports_list:
        nb = name.encode()
        exps += leb_u32(len(nb)) + nb + bytes([kind]) + leb_u32(idx)

    bodies = [
        body([(2, 0x7F)], h_edge),
        body([(2, 0x7F)], h_trap_order),
        body([(2, 0x7F)], h_trap_rev),
        body([(1, 0x7F)], h_dead_trap),
        body([], h_mark_void),
        body([(5, 0x7F)], b_narrow_1k),
        body([(7, 0x7F)], b_narrow_2k),
        body([(5, 0x7F)], b_narrow_u32max),
        body([(4, 0x7F)], b_dowhile_1k),
        body([(4, 0x7F)], b_narrow_2k_trap),
        body([(5, 0x7F)], b_callee_2k),
        body([(8, 0x7F)], b_callee_trap_order),
        body([(4, 0x7F)], b_callee_dead_trap),
        body([(5, 0x7F)], b_shape2),
        body([(6, 0x7F)], b_early_br),
        body([(3, 0x7F)], b_unsafe_br_loop),
        body([(3, 0x7F)], b_unsafe_mut_key),
        body([(7, 0x7F)], b_nested),
        body([(12, 0x7F)], b_unpinned),
    ]
    code = bytearray(leb_u32(len(bodies)))
    for b in bodies:
        code += b

    return (
        b"\x00asm\x01\x00\x00\x00"
        + sec(1, bytes(types))
        + sec(3, funcs)
        + sec(5, mem)
        + sec(7, bytes(exps))
        + sec(10, bytes(code))
    )


def build_input_script() -> str:
    lines = []
    # 1. narrow_1k: edge values
    for init in (0, 1, 5, 10, 255):
        for lim in (0, 1, 5, 10, 255):
            for k1 in (0, 1, 4, 5, 9, 10, 255):
                lines.append(f"narrow_1k {init | (lim << 8) | (k1 << 16):x}")
    # 2. narrow_2k: exhaustive 4-bit matrix (4096 combinations!)
    for p in range(4096):
        lines.append(f"narrow_2k {p:x}")
    # 3. narrow_u32max
    for bit16 in (0, 1):
        for init in (0, 4, 6, 7):
            for k1 in (0, 4, 6, 7):
                for k2 in (0, 4, 6, 7):
                    lines.append(f"narrow_u32max {init | (k1 << 4) | (k2 << 8) | (bit16 << 16):x}")
    # 4. dowhile_1k
    for init in (0, 1, 5, 10, 15):
        for lim in (0, 1, 5, 10, 15):
            for k1 in (0, 1, 5, 10, 15):
                lines.append(f"dowhile_1k {init | (lim << 4) | (k1 << 8):x}")
    # 5. narrow_2k_trap: all pairs (0..11) x (0..11) including OOB + ascending partial writes!
    for k1 in range(12):
        for k2 in range(12):
            lines.append(f"narrow_2k_trap {k1 | (k2 << 4):x}")
    # 6. callee_2k: u in 0..7, n in 0..7 (includes n==0, n==1, n==2, wrap!), init in (0, 1, 3, 7)
    for u in (0, 1, 2, 5, 7):
        for n in (0, 1, 2, 3, 4, 7):
            for init in (0, 1, 3, 7):
                lines.append(f"callee_2k {u | (n << 4) | (init << 8):x}")
    # 7. callee_trap_order
    for mode in (0, 1, 2, 3):
        for lim in (0, 1, 4):
            for init in (0, 1, 4):
                lines.append(f"callee_trap_order {mode | (lim << 4) | (init << 8):x}")
    # 8. callee_dead_trap
    for lim in (0, 1, 6):
        for div in (0, 1, 2):
            lines.append(f"callee_dead_trap {lim | (div << 4):x}")
    # 9. shape2_skip_ne
    for init in (0, 1, 4, 8):
        for lim in (0, 1, 6, 12):
            for k1 in (0, 2, 5, 13):
                for k2 in (0, 2, 7, 13):
                    lines.append(f"shape2_skip_ne {init | (lim << 4) | (k1 << 8) | (k2 << 12):x}")
    # 10. early_br_exit
    for k1 in (1, 5, 10):
        for k2 in (1, 5, 10):
            for stop_on in (0, 1, 5, 10):
                for skip_on in (0, 1, 5, 10):
                    lines.append(f"early_br_exit {k1 | (k2 << 4) | (stop_on << 8) | (skip_on << 12):x}")
    # 11. unsafe_br_loop & unsafe_mut_key
    for k1 in range(8):
        lines.append(f"unsafe_br_loop {k1:x}")
        lines.append(f"unsafe_mut_key {k1:x}")
    # 12. nested_sparse
    for ok1 in (0, 2, 6):
        for ok2 in (0, 2, 6):
            for ik1 in (0, 3, 7):
                for ik2 in (0, 3, 7):
                    lines.append(f"nested_sparse {ok1 | (ok2 << 4) | (ik1 << 8) | (ik2 << 12):x}")
    # 13. unpinned_locals
    for init in (0, 2, 8):
        for lim in (0, 2, 10):
            for k1 in (0, 2, 5, 12):
                for k2 in (0, 2, 9, 12):
                    lines.append(f"unpinned_locals {init | (lim << 4) | (k1 << 8) | (k2 << 12):x}")
    return "\n".join(lines) + "\n"


def build_standalone_wasm() -> bytes:
    """Standalone WASI _start module exercising a 2-key callee-filtered sparse loop."""
    # Types: 0=(i32)->(), 1=(i32,i32,i32)->i32, 2=()->()
    types = bytearray([3])
    types += bytes([0x60, 1, 0x7F, 0])
    types += bytes([0x60, 3, 0x7F, 0x7F, 0x7F, 1, 0x7F])
    types += bytes([0x60, 0, 0])
    mod_n = b"wasi_snapshot_preview1"
    fn_n = b"proc_exit"
    imp = bytes([1]) + leb_u32(len(mod_n)) + mod_n + leb_u32(len(fn_n)) + fn_n + bytes([0x00, 0x00])
    funcs = bytes([2, 1, 2])
    mem = bytes([1, 0x00, 1])
    exps = bytearray([2])
    for name, kind, idx in [("memory", 2, 0), ("_start", 0, 2)]:
        nb = name.encode()
        exps += leb_u32(len(nb)) + nb + bytes([kind]) + leb_u32(idx)
    # f1 ($edge): (u, v, n) -> (v == (u+1)%n) | (v == (u+3)%n)
    b_edge = (
        lget(0) + i32c(1) + b"\x6a" + lget(2) + b"\x70" + lset(3)
        + lget(0) + i32c(3) + b"\x6a" + lget(2) + b"\x70" + lset(4)
        + lget(1) + lget(3) + b"\x46" + lget(1) + lget(4) + b"\x46\x72"
    )
    # f2 (_start): u=0..15, inner v=0..16 filtered by $edge(u, v, 16), acc = acc*7 + v + 1, exit(acc & 0x7f)
    b_start = (
        i32c(0) + lset(0)  # u
        + i32c(1) + lset(2)  # acc
        + b"\x02\x40\x03\x40"
        + lget(0) + i32c(16) + b"\x4f\x0d\x01"
        + i32c(0) + lset(1)  # v = 0
        + b"\x02\x40\x03\x40"
        + lget(1) + i32c(16) + b"\x4f\x0d\x01"
        + lget(0) + lget(1) + i32c(16) + b"\x10\x01\x04\x40"  # call $edge (idx 1)
        + lget(2) + i32c(7) + b"\x6c" + lget(1) + b"\x6a" + i32c(1) + b"\x6a" + lset(2)
        + b"\x0b"
        + lget(1) + i32c(1) + b"\x6a" + lset(1) + b"\x0c\x00\x0b\x0b"
        + lget(2) + lget(1) + b"\x6a" + lset(2)  # observe final v == 16!
        + lget(0) + i32c(1) + b"\x6a" + lset(0) + b"\x0c\x00\x0b\x0b"
        + lget(2) + i32c(0x7F) + b"\x71\x10\x00"  # proc_exit(acc & 0x7f)
    )
    code = bytearray([2]) + body([(2, 0x7F)], b_edge) + body([(3, 0x7F)], b_start)
    return (
        b"\x00asm\x01\x00\x00\x00"
        + sec(1, bytes(types))
        + sec(2, imp)
        + sec(3, funcs)
        + sec(5, mem)
        + sec(7, bytes(exps))
        + sec(10, bytes(code))
    )


def run_driver(driver: Path, so: Path, script: str) -> list[str]:
    out = subprocess.check_output([str(driver), str(so)], input=script, text=True, timeout=60)
    return out.splitlines()


def check(aot: Path, bootstrap: Path | None, reference: Path | None) -> None:
    wasm_bytes = build_test_wasm()
    script = build_input_script()
    n_cases = script.count("\n")

    with tempfile.TemporaryDirectory(prefix="wtime-sparse-") as td:
        tmp = Path(td)
        os.chmod(tmp, 0o700)
        wasm = tmp / "sparse.wasm"
        wasm.write_bytes(wasm_bytes)
        driver = tmp / "driver"
        c_src = tmp / "driver.c"
        c_src.write_text(DRIVER_C)
        subprocess.run(["cc", "-O2", str(c_src), "-ldl", "-o", str(driver)], check=True)

        # Build Goose variants: optimized (default), --baseline, --guard-pages, --spectre-mitigations, --debug-info
        variants = [
            ("goose-opt", [str(aot), str(wasm), "--backend", "x64", "--cdylib", "-o", str(tmp / "g_opt.so")]),
            ("goose-baseline", [str(aot), str(wasm), "--backend", "x64", "--cdylib", "--baseline", "-o", str(tmp / "g_base.so")]),
            ("goose-guards", [str(aot), str(wasm), "--backend", "x64", "--cdylib", "--guard-pages", "-o", str(tmp / "g_grd.so")]),
            ("goose-spectre", [str(aot), str(wasm), "--backend", "x64", "--cdylib", "--spectre-mitigations", "-o", str(tmp / "g_spec.so")]),
            ("goose-debug", [str(aot), str(wasm), "--backend", "x64", "--cdylib", "--debug-info", "-o", str(tmp / "g_dbg.so")]),
        ]
        # Also test cached build + PGO gen/use round-trip!
        cache_dir = tmp / "cache"
        cache_dir.mkdir(mode=0o700)
        cached_so = Path(subprocess.check_output(
            [str(aot), "build", str(wasm), "--backend", "x64", "--cdylib", "--cache", str(cache_dir)],
            text=True, timeout=60,
        ).strip())

        pgo_prof = tmp / "sparse.pgo"
        pgo_gen_so = tmp / "g_pgogen.so"
        pgo_use_so = tmp / "g_pgouse.so"
        subprocess.run([str(aot), str(wasm), "--backend", "x64", "--cdylib", "--pgo-gen", str(pgo_prof), "-o", str(pgo_gen_so)], check=True, timeout=60)
        # Train profile on a small subset so pgo_prof is generated
        _ = run_driver(driver, pgo_gen_so, "\n".join(script.splitlines()[:100]) + "\n")
        assert pgo_prof.exists() and pgo_prof.stat().st_size > 0, "PGO profile not written"
        subprocess.run([str(aot), str(wasm), "--backend", "x64", "--cdylib", "--pgo-use", str(pgo_prof), "-o", str(pgo_use_so)], check=True, timeout=60)

        sos: list[tuple[str, Path]] = []
        for label, cmd in variants:
            subprocess.run(cmd, check=True, timeout=60)
            sos.append((label, Path(cmd[-1])))
        sos.append(("goose-cached", cached_so))
        sos.append(("goose-pgo-gen", pgo_gen_so))
        sos.append(("goose-pgo-use", pgo_use_so))

        if bootstrap is not None:
            ref_so = tmp / "ref.so"
            subprocess.run([str(bootstrap), str(wasm), "--backend", "x64", "--cdylib", "-o", str(ref_so)], check=True, timeout=60)
            sos.insert(0, ("bootstrap", ref_so))

        # Select evaluates both keys, including divisions that can trap.
        conditional = tmp / "conditional.wasm"
        conditional.write_bytes(build_test_wasm(use_select=True))
        library = tmp / "conditional.so"
        subprocess.run([aot, conditional, "--backend", "x64", "--cdylib", "-o", library], check=True)
        sos.append(("select", library))
        baseline_label, baseline_so = sos[0]
        expected = run_driver(driver, baseline_so, script)
        assert len(expected) == n_cases, (len(expected), n_cases)

        for label, so in sos[1:]:
            got = run_driver(driver, so, script)
            if got != expected:
                for i, (e, g) in enumerate(zip(expected, got)):
                    if e != g:
                        raise SystemExit(f"MISMATCH {label} vs {baseline_label} at case {i}:\n  exp: {e}\n  got: {g}")
                raise SystemExit(f"Length mismatch {label}: {len(got)} vs {len(expected)}")

        # Verify sparse narrowing actually fired on graph_bfs (zero `call` inside `run`).
        if reference is not None:
            gbfs = reference / "graph_bfs.wasm"
            gbfs_so = tmp / "gbfs.so"
            subprocess.run([str(aot), str(gbfs), "--backend", "x64", "--cdylib", "-o", str(gbfs_so)], check=True, timeout=60)
            dis = subprocess.check_output(["objdump", "-d", "-M", "intel", str(gbfs_so)], text=True)
            lines = dis.splitlines()
            idx = next(i for i, l in enumerate(lines) if "811c9dc5" in l)
            fn_lines = []
            for l in lines[idx:]:
                fn_lines.append(l)
                if "\tret" in l:
                    break
            assert not any("\tcall " in l for l in fn_lines), "graph_bfs run() still contains a call instruction!"
        # Standalone executable parity check (opt vs baseline vs bootstrap).
        st_wasm = tmp / "standalone_sparse.wasm"
        st_wasm.write_bytes(build_standalone_wasm())
        st_bins: list[tuple[str, Path]] = []
        for label, extra in (("goose-opt", []), ("goose-baseline", ["--baseline"])):
            out_bin = tmp / f"st_{label}.elf"
            subprocess.run([str(aot), str(st_wasm), "--backend", "x64", *extra, "-o", str(out_bin)], check=True, timeout=60)
            st_bins.append((label, out_bin))
        if bootstrap is not None:
            ref_bin = tmp / "st_ref.elf"
            subprocess.run([str(bootstrap), str(st_wasm), "--backend", "x64", "-o", str(ref_bin)], check=True, timeout=60)
            st_bins.insert(0, ("bootstrap", ref_bin))
        st_rcs = [(label, subprocess.run([str(b)], timeout=30).returncode) for label, b in st_bins]
        assert len({rc for _, rc in st_rcs}) == 1 and st_rcs[0][1] > 0, f"Standalone mismatch: {st_rcs}"

        print(f"Matched {n_cases} sparse-loop differential cases across {len(sos)} cdylib builds + {len(st_bins)} standalone builds (exit={st_rcs[0][1]})")


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--aot", type=Path, default=Path("build/wtime-aot"))
    p.add_argument("--bootstrap", type=Path)
    args = p.parse_args()
    check(args.aot.resolve(), args.bootstrap.resolve() if args.bootstrap else None, Path("tests/fixtures/aot"))
