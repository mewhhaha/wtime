namespace wrt;

import types.types;
import runtime.store;

// Frame and label storage belongs to the scheduler. Keep parked values in
// the Store so the collector can trace them through the worker's waiter.
struct ParkedStack {
    waiting: bool = false,
    fuel: u64 = 0,
    frame_start: i64 = 0,
    frame_count: i64 = 0,
    frame_cap: i64 = 0,
    label_start: i64 = 0,
    label_count: i64 = 0,
    label_cap: i64 = 0,
    value_start: i64 = 0,
    value_cap: i64 = 0,
    stack_len: i64 = 0,
    locals_len: i64 = 0,
}

// Reuse each worker's stack storage across time slices. Top-level
// invocations always start at depth zero, so frame offsets already match.
fn park_stack(s: Store&, w: ParkedStack&, frames: CallFrame[>..]&, labels: LabelFrame[>..]&) {
    w.fuel = s.fuel_remaining;
    w.waiting = s.waiters[s.scope].blocked;
    w.frame_count = s.frames.len;
    w.label_count = s.labels.len;
    w.stack_len = s.stack.len;
    w.locals_len = s.locals.len;
    if w.frame_count > w.frame_cap {
        w.frame_start = frames.len;
        w.frame_cap = w.frame_count * 2;
        frames.resize(w.frame_start + w.frame_cap, CallFrame {});
    }
    if w.label_count > w.label_cap {
        w.label_start = labels.len;
        w.label_cap = w.label_count * 2;
        labels.resize(w.label_start + w.label_cap, LabelFrame {});
    }
    if w.stack_len + w.locals_len > w.value_cap {
        w.value_start = s.parked_values.len;
        w.value_cap = (w.stack_len + w.locals_len) * 2;
        s.parked_values.resize(w.value_start + w.value_cap, wtype::Value {});
    }
    for i in w.frame_count { frames[w.frame_start + i] = s.frames[i]; }
    for i in w.label_count { labels[w.label_start + i] = s.labels[i]; }
    for i in w.stack_len { s.parked_values[w.value_start + i] = s.stack[i]; }
    for i in w.locals_len { s.parked_values[w.value_start + w.stack_len + i] = s.locals[i]; }
    s.waiters[s.scope].parked_start = w.value_start;
    s.waiters[s.scope].parked_len = w.stack_len + w.locals_len;
    s.frames.resize(0, CallFrame {});
    s.labels.resize(0, LabelFrame {});
    s.stack.resize(0, wtype::Value {});
    s.locals.resize(0, wtype::Value {});
}

fn restore_stack(s: Store&, w: ParkedStack&, frames: const CallFrame[:], labels: const LabelFrame[:]) {
    for i in w.frame_count { s.frames.push(frames[w.frame_start + i]); }
    for i in w.label_count { s.labels.push(labels[w.label_start + i]); }
    for i in w.stack_len { s.stack.push(s.parked_values[w.value_start + i]); }
    for i in w.locals_len { s.locals.push(s.parked_values[w.value_start + w.stack_len + i]); }
    if w.waiting { s.stack.push(wtype::val_u32(s.waiters[s.scope].result)); }
    s.waiters[s.scope].parked_len = 0;
    s.fuel_remaining = w.fuel;
    w.frame_count = 0;
}
