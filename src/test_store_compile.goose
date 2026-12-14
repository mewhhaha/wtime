import std;
import os;
import binary;
import aot.serialized;
import aot.store_compile;

// Test bridge for options supplied by an embedding rather than the CLI.
// Additional files carry layout ordinals, a WTPGO profile and inline
// records (function indices, byte length, then a Wasm binary).
fn main() {
    let argv = args();
    if argv.len < 3 || argv.len > 6 { exit(2); }
    let profile = waot::StoreProfile {};
    var raw: u8[>..] = [];
    var error: u8[>..] = [];
    if !read_file(argv[1],raw) { exit(2); }
    var order: u32[>..] = [];
    if argv.len >= 4 {
        var data: u8[>..] = [];
        if !read_file(argv[3],data) || data.len%4 != 0 { exit(2); }
        for i in data.len/4 { order.push(binary::u32le(data,i*4)); }
    }
    var pgo: u8[>..] = [];
    if argv.len >= 5 && !read_file(argv[4],pgo) { exit(2); }
    var data: u8[>..] = [];
    var inlines: waot::CrossModuleInline[>..] = [];
    if argv.len >= 6 {
        if !read_file(argv[5],data) { exit(2); }
        var p: i64 = 0;
        while p < data.len {
            if data.len-p < 12 { exit(2); }
            let end = p+12+binary::u32le(data,p+8);
            if end > data.len { exit(2); }
            inlines.push(waot::CrossModuleInline { binary::u32le(data,p),binary::u32le(data,p+4),data[p+12..end] });
            p = end;
        }
    }
    var out: u8[>..] = [];
    if !waot::store_precompile(raw,profile,out,error,argv.len == 3,order,inlines,pgo) { write_stderr(error); exit(1); }
    if !write_file(argv[2],out) { exit(2); }
}
