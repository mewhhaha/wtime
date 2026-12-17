namespace wwasi;

import runtime.store;
import runtime.view_io;
import wasi.native;

// The host owns the clock, and joins its tickers before closing it. The
// kernel mappings stay at fixed addresses across independent Goose heaps.
// Clock words are the gate, epoch, list head and registration count.
// Each node holds the ABI interrupt word, deadline, armed flag and next node.
root struct EpochClock {
    engine_id: u64 = 0,
    base: i64 = 0,
}

fn epoch_load(base: i64, off: u64) -> u64 {
    return wrt::view_atomic(base,off,8,0,0,0);
}

fn epoch_write(base: i64, off: u64, value: u64) {
    let _ = wrt::view_atomic(base,off,8,1,value,0);
}

fn epoch_lock(base: i64) {
    while wrt::view_atomic(base,0,8,8,0,1) != 0 {}
}

fn open_epoch_clock(clock: EpochClock&, eng: const wrt::Engine&) -> bool {
    if clock.base != 0 || eng.engine_id == 0 || wrt::view_io(15,0,0,0) <= 0 { return false; }
    let base = native_store_heap(4096);
    if base <= 0 { return false; }
    clock.base = base;
    clock.engine_id = eng.engine_id;
    return true;
}

fn registered_epoch_store_count(clock: const EpochClock&) -> u64 {
    return if clock.base > 0 { epoch_load(clock.base,24) } else { 0 };
}

fn close_epoch_clock(clock: EpochClock&) -> bool {
    if clock.base <= 0 || registered_epoch_store_count(clock) != 0 { return false; }
    if native_store_release(clock.base,4096) != 0 { return false; }
    clock.base = 0;
    clock.engine_id = 0;
    return true;
}

// Register before binding any native modules. A command watcher or an
// external interrupt source retains exclusive ownership of its own word.
fn register_epoch_store(clock: const EpochClock&, s: wrt::Store&) -> bool {
    let base = clock.base;
    if base <= 0 || s.engine_id != clock.engine_id || s.native_epoch != 0 || s.budget.interrupt_word != 0 { return false; }
    let node = native_store_heap(4096);
    if node <= 0 { return false; }
    epoch_lock(base);
    epoch_write(node,24,epoch_load(base,16));
    epoch_write(base,16,node as u64);
    epoch_write(base,24,epoch_load(base,24)+1);
    s.native_epoch = base;
    s.native_epoch_node = node as u64;
    s.budget.interrupt_word = s.native_epoch_node;
    epoch_write(base,0,0);
    return true;
}

// Release all native instances first. The same gate protects traversal
// and removal so a concurrent increment cannot visit a released word.
fn unregister_epoch_store(clock: const EpochClock&, s: wrt::Store&) -> bool {
    let base = clock.base;
    if base <= 0 || s.native_epoch != base || s.native_epoch_node == 0 { return false; }
    epoch_lock(base);
    var prev = base;
    var link: u64 = 16;
    loop {
        let node = epoch_load(prev,link);
        if node == 0 { epoch_write(base,0,0); return false; }
        if node == s.native_epoch_node {
            epoch_write(prev,link,epoch_load(node as i64,24));
            epoch_write(base,24,epoch_load(base,24)-1);
            s.native_epoch = 0;
            s.native_epoch_node = 0;
            s.budget.interrupt_word = 0;
            epoch_write(base,0,0);
            return native_store_release(node as i64,4096) == 0;
        }
        prev = node as i64;
        link = 24;
    }
}

fn future_epoch(current: u64, ticks: u64) -> u64 {
    let max: u64 = 0xffffffffffffffff;
    return if ticks > max-current { max } else { current+ticks };
}

fn set_epoch_deadline(s: wrt::Store&, ticks: u64) -> bool {
    let base = s.native_epoch;
    if base <= 0 || s.native_epoch_node == 0 { return false; }
    let node = s.native_epoch_node as i64;
    epoch_lock(base);
    let current = epoch_load(base,8);
    let deadline = future_epoch(current,ticks);
    epoch_write(node,8,deadline);
    epoch_write(node,16,1);
    epoch_write(node,0,if deadline <= current { 0x7fff0002 } else { 0 });
    epoch_write(base,0,0);
    return true;
}

// A joined host thread needs only the clock handle, never a Store borrow.
fn increment_epoch(base: i64) -> u64 {
    if base <= 0 { return 0; }
    epoch_lock(base);
    let epoch = future_epoch(epoch_load(base,8),1);
    epoch_write(base,8,epoch);
    var node = epoch_load(base,16) as i64;
    while node != 0 {
        if epoch_load(node,16) != 0 && epoch_load(node,8) <= epoch { epoch_write(node,0,0x7fff0002); }
        node = epoch_load(node,24) as i64;
    }
    epoch_write(base,0,0);
    return epoch;
}
