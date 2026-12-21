namespace wgoose;

import runtime.store;
import types.error;
import goose_host.host;

root struct NativeImage {}

fn compile_worker(slot: i64, total: i64, input: const u8[:], tag: i64, out: u8[>..]&) -> bool {
    let _ = slot; let _ = total; let _ = input; let _ = tag; let _ = out;
    return false;
}

// Bootstrap and portable hosts use the decoded interpreter.
fn compile_guest(eng: wrt::Engine&, raw: const u8[:], img: NativeImage&) -> i64, wtype::Error, bool {
    let _ = img;
    let mid,err = wrt::engine_compile_single(eng,raw);
    return mid,err,false;
}

fn run_native(eng: wrt::Engine&, s: wrt::Store&, host: Host&, raw: const u8[:],
              img: const NativeImage&, compiled: i64&, ready: i64&) -> bool {
    let _ = img;
    return false;
}
