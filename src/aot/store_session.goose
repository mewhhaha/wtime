namespace waot;

import std;
import os;
import runtime.digest;
import aot.serialized;
import aot.store_incremental;
import aot.store_compile;

// The embedding owns a private, trusted directory and supplies an identity
// for the compiler build. A checksum detects accidental damage only. No
// cached bytes are executed here. Empty directory disables disk access.
fn store_precompile_incremental(raw: const u8[:], profile: StoreProfile, out: u8[>..]&, error: u8[>..]&,
                                directory: const u8[:], build_id: const u8[:], shared: bool = false,
                                order: const u32[:] = [], inlines: const CrossModuleInline[:] = [],
                                pgo: const u8[:] = "") -> bool, i64 {
    var s = StoreSession { shared_restore: shared, .. };
    var path: u8[>..] = [];
    if directory.len != 0 && session_key(raw,build_id,profile,shared,order,inlines,pgo,s.next) {
        format(path,directory,"/x64-inc");
        if make_dir(directory) && make_dir(path) {
            path.push('/');
            wrt::digest_hex(s.next,path);
            path.append(".bin");
            s.enabled = true;
            if file_exists(path) { let _ = read_file(path,s.previous); }
        }
    }
    if !store_precompile_snapshot(s,raw,profile,out,error,order,inlines,pgo) { return false,0; }
    if s.enabled { let _ = write_file_atomic(path,s.next); }
    return true,s.reused;
}
