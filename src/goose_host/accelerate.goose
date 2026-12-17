namespace wgoose;

import runtime.store;
import types.error;
import goose_host.host;

// Bootstrap and portable hosts use the decoded interpreter.
fn compile_guest(eng: wrt::Engine&, raw: const u8[:]) -> i64, wtype::Error, bool {
    let mid,err = wrt::engine_compile_single(eng,raw);
    return mid,err,false;
}

fn run_native(eng: wrt::Engine&, s: wrt::Store&, host: Host&, raw: const u8[:],
              compiled: i64&, ready: i64&) -> bool {
    return false;
}
