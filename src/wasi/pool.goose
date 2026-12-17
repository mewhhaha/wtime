namespace wwasi;

import std;
import wasi.native;

// The embedding owns the counters shared between its private Wasm heaps.
// Linux uses eventfd, macOS uses dispatch semaphores and Windows uses HANDLEs.
struct SlotPool {
    limit: i64 = 0,
    fds: i64[4] = [-1;4],
}

struct SlotRequest {
    stores: i64 = 0,
    instances: i64 = 0,
    memories: i64 = 0,
    tables: i64 = 0,
}

fn close_slot_pool(pool: SlotPool) {
    for fd in pool.fds {
        if fd >= 0 { let _ = close_native_pool(fd); }
    }
}

fn open_slot_pool(limit: i64) -> SlotPool {
    var pool = SlotPool { limit: limit,.. };
    for i in pool.fds.len {
        let fd = native_pool(-1,limit);
        if fd < 0 {
            close_slot_pool(pool);
            return SlotPool {};
        }
        pool.fds[i] = fd;
    }
    return pool;
}

fn slot_name(status: i64) -> const u8[:] {
    if status == 1 { return "stores"; }
    if status == 2 { return "core instances"; }
    if status == 3 { return "memories"; }
    return "tables";
}

fn restore_slots(pool: SlotPool, counts: const i64[:]) -> bool {
    var ok = true;
    for count,i in counts {
        for j in count {
            if native_pool(pool.fds[i],1) != 0 { ok = false; }
        }
    }
    return ok;
}

// Zero means success, a positive value identifies the exhausted resource,
// and a negative result indicates an I/O failure. Roll back partial claims.
fn take_slots(pool: SlotPool, needs: SlotRequest) -> i64 {
    if pool.limit == 0 { return 0; }
    var counts = [needs.stores,needs.instances,needs.memories,needs.tables];
    for i in counts.len {
        for j in counts[i] {
            let rc = native_pool(pool.fds[i],0);
            if rc != 0 {
                counts[i] = j;
                if !restore_slots(pool,counts[..i+1]) || rc != -11 { return -1; }
                return i+1;
            }
        }
    }
    return 0;
}

fn return_slots(pool: SlotPool, held: SlotRequest) -> bool {
    if pool.limit == 0 { return true; }
    return restore_slots(pool,[held.stores,held.instances,held.memories,held.tables]);
}
