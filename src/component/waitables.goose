// Low-level Store clients without a component allocator use fixed-layout
// reads. Canonical calls provide their own allocator-aware delivery path.
namespace wcomp;

import runtime.store;
import component.linker;
import component.channels;
import component.future_values;
import component.indirect;
import component.transfers;
import component.events;
import component.error;

fn read_future(s: wrt::Store&, inst: ComponentInstance&, index: i64, mem: i64, ptr: u64) -> u32, ComponentError {
    let ch = inst.channels[index];
    if inst.bindings.types[ch.ty-128].tag != 0x65 { return 0, canon_error("missing component stream adapter"); }
    if ch.consumed { return 0, canon_error("future already read"); }
    if !ch.ready { return if ch.writer == 0 { CHANNEL_DROPPED } else { CHANNEL_BLOCKED }, ComponentError {}; }
    if ch.value.ty != 0 {
        // Direct Store clients have no guest allocator. Leave allocated
        // lists and strings queued for the component call adapter.
        if ch.saved.length != 0 { return 0, canon_error("missing realloc canonical option"); }
        let mark = inst.children.len;
        let val = future_value(inst, index);
        let base = inst.transfers.len;
        let next, _, e = store_payload(s, inst, mem, ptr, val, ch.reader_scope);
        finish_transfers(inst, base, e.kind != ComponentErrorKind.None || next.ty != 0);
        inst.children.resize(mark, ComponentVal {});
        if e.kind != ComponentErrorKind.None { return 0, e; }
        if next.ty != 0 { return 0, canon_error("unsupported future payload"); }
    }
    consume_future(inst, index);
    return 0, ComponentError {};
}

fn next_event(s: wrt::Store&, inst: ComponentInstance&, set: u32, wait: bool, scope: i64 = 0) -> WaitEvent, ComponentError {
    return next_event_with(s, inst, set, wait, scope) { store, instance, slot, target_read =>
        let _, e = read_future(store,instance,slot,target_read.memory,target_read.ptr);
        e
    };
}

fn cancel_channel(s: wrt::Store&, inst: ComponentInstance&, index: i64, read: bool) -> u32, ComponentError {
    return cancel_channel_with(s, inst, index, read) { store, instance, slot, target_read =>
        let _, e = read_future(store,instance,slot,target_read.memory,target_read.ptr);
        e
    };
}

fn poll_set(s: wrt::Store&, inst: ComponentInstance&, target: WaitTarget, wait: bool) -> u32, ComponentError {
    return poll_set_with(s, inst, target, wait) { store, instance, slot, target_read =>
        let _, e = read_future(store,instance,slot,target_read.memory,target_read.ptr);
        e
    };
}
