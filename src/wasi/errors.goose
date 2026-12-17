namespace wwasi;

import types.error;
import types.types;
import runtime.store;

// WASI Preview 1 errno constants
let ERRNO_SUCCESS: u32 = 0;
let ERRNO_BADF: u32 = 8;
let ERRNO_EXIST: u32 = 20;
let ERRNO_FAULT: u32 = 21;
let ERRNO_INVAL: u32 = 28;
let ERRNO_IO: u32 = 29;
let ERRNO_NAMETOOLONG: u32 = 37;
let ERRNO_NOENT: u32 = 44;
let ERRNO_NOSPC: u32 = 51;
let ERRNO_NOSYS: u32 = 52;
let ERRNO_SPIPE: u32 = 70;
let ERRNO_NOTCAPABLE: u32 = 76;

fn errno(s: wrt::Store&, code: u32) -> wtype::Error {
    s.stack.push(wtype::val_u32(code));
    return wtype::err_ok();
}
