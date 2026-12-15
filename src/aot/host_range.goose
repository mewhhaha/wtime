namespace waot;

import std;
import types.types;
import decode.module;
import aot.library;

// Compact host-range loop plan shared by the x64 backend (precomputed by
// aot.c_host_range in wtime-aot for cdylib modules with read-only host views).

struct HrSum {
    bias: u32 = 0,
    n_locals: i64 = 0,
    l0: u32 = 0,
    l1: u32 = 0,
    l2: u32 = 0,
}

fn hr_sum_get(s: const HrSum&, i: i64) -> u32 {
    if i == 0 { return s.l0; }
    if i == 1 { return s.l1; }
    return s.l2;
}

struct HrEnd {
    key: u32 = 0,
    cutoff: u32 = 0,
    bias: u64 = 0,
    n_locals: i64 = 0,
    locals: u32[8] = [0; 8],
}

struct HrRead {
    offset: i64 = 0,
    memory: u32 = 0,
    address: HrSum = HrSum {},
}

struct HrGuard {
    start: i64 = 0,
    end: i64 = 0,
    pops_cond: bool = true,
}

root struct HrPlan {
    valid: bool = false,
    is_counted: bool = false,
    is_direct_limit: bool = false,
    end: i64 = 0,
    head: i64 = 0,
    head_cond_start: i64 = -1,
    cursor: u32 = 0,
    cutoff: u32 = 0,
    counter: u32 = 0,
    headroom: u32 = 0,
    stride: u32 = 0,
    reads: HrRead[>..] = [],
    guards: HrGuard[>..] = [],
    views: HrEnd[>..] = [],
    spans: HrEnd[>..] = [],
}

fn hr_decode_ends(w: const u64[:], p: i64&, out: HrEnd[>..]&) {
    let n = w[p] as i64;
    p += 1;
    out.clear();
    for _ in 0..n {
        let kc = w[p];
        let bias = w[p + 1];
        let nl = w[p + 2] as i64;
        var locs: u32[8] = [0; 8];
        for j in 0..4 {
            let pair = w[p + 3 + j];
            locs[j * 2] = (pair & 0xFFFFFFFF) as! u32;
            locs[j * 2 + 1] = (pair >> 32) as! u32;
        }
        p += 7;
        out.push(HrEnd { key: (kc & 0xFFFFFFFF) as! u32, cutoff: (kc >> 32) as! u32, bias: bias, n_locals: nl, locals: locs });
    }
}

fn hr_load_pre_plan(w: const u64[:], body: i64, loop_ip: i64, dst: HrPlan&) -> bool {
    var p: i64 = 0;
    while p < w.len {
        let next_p = w[p] as i64;
        if (w[p + 1] as! i64) == body && (w[p + 2] as! i64) == loop_ip {
            let flags = w[p + 3];
            dst.valid = true;
            dst.is_counted = (flags & 1) != 0;
            dst.is_direct_limit = (flags & 2) != 0;
            dst.end = w[p + 4] as! i64;
            dst.head = w[p + 5] as! i64;
            dst.head_cond_start = w[p + 6] as! i64;
            dst.cursor = (w[p + 7] & 0xFFFFFFFF) as! u32;
            dst.cutoff = (w[p + 7] >> 32) as! u32;
            dst.counter = (w[p + 8] & 0xFFFFFFFF) as! u32;
            dst.headroom = (w[p + 8] >> 32) as! u32;
            dst.stride = w[p + 9] as! u32;
            p += 10;
            let nr = w[p] as i64;
            p += 1;
            dst.reads.clear();
            for _ in 0..nr {
                let roff = w[p] as! i64;
                let rmem = w[p + 1] as! u32;
                let bn = w[p + 2];
                let l01 = w[p + 3];
                let l2 = w[p + 4] as! u32;
                p += 5;
                dst.reads.push(HrRead {
                    offset: roff,
                    memory: rmem,
                    address: HrSum {
                        bias: (bn & 0xFFFFFFFF) as! u32,
                        n_locals: (bn >> 32) as i64,
                        l0: (l01 & 0xFFFFFFFF) as! u32,
                        l1: (l01 >> 32) as! u32,
                        l2: l2,
                    },
                });
            }
            let ng = w[p] as i64;
            p += 1;
            dst.guards.clear();
            for _ in 0..ng {
                dst.guards.push(HrGuard { start: w[p] as! i64, end: w[p + 1] as! i64, pops_cond: w[p + 2] != 0 });
                p += 3;
            }
            hr_decode_ends(w, p, dst.views);
            hr_decode_ends(w, p, dst.spans);
            return true;
        }
        p = next_p;
    }
    return false;
}

fn hr_find_read(plan: const HrPlan&, off: i64) -> i64 {
    for i in 0..plan.reads.len {
        if plan.reads[i].offset == off { return i; }
    }
    return -1;
}

fn hr_find_guard(plan: const HrPlan&, off: i64) -> i64 {
    for i in 0..plan.guards.len {
        if plan.guards[i].start == off { return i; }
    }
    return -1;
}
