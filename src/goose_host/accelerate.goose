namespace wgoose;

import runtime.store;
import goose_host.host;

// Bootstrap and portable hosts use the decoded interpreter.
fn run_native(eng: wrt::Engine&, s: wrt::Store&, host: Host&, raw: const u8[:],
              compiled: i64&, ready: i64&) -> bool {
    return false;
}
