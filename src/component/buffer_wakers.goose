namespace wcomp;

import component.linker;
import wasi.reactor;

// Keep a reference until the first release of capacity or cancellation.
// Reactor notifications can coalesce. Each registration is consumed once.
fn register_buffer_waker(inst: ComponentInstance&, w: wwasi::ReactorWaker) -> u64 {
    let token = inst.next_buffer_token;
    if w.address <= 0 || token == 0 { return 0; }
    inst.next_buffer_token = if token == 0xffffffffffffffff { 0 } else { token+1 };
    inst.buffer_wakers.push(BufferWaker { token, wwasi::waker_clone(w) });
    return token;
}

fn unregister_buffer_waker(inst: ComponentInstance&, token: u64) {
    for i in inst.buffer_wakers.len {
        if inst.buffer_wakers[i].token == token {
            wwasi::waker_close(inst.buffer_wakers[i].waker);
            let last = inst.buffer_wakers.len-1;
            if i != last { inst.buffer_wakers[i] = inst.buffer_wakers[last]; }
            inst.buffer_wakers.resize(last, BufferWaker { 0, wwasi::ReactorWaker {} });
            return;
        }
    }
}

fn release_buffer_wakers(inst: ComponentInstance&, wake: bool = false) {
    for i in inst.buffer_wakers.len {
        if wake { let _ = wwasi::reactor_wake(inst.buffer_wakers[i].waker); }
        wwasi::waker_close(inst.buffer_wakers[i].waker);
    }
    inst.buffer_wakers.clear();
}
