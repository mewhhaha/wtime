// Private Linux x64 host library. The module owns a sealed ABI 8 image
// and per-body code lengths. Sessions own separate arrays for each handle.
import std;
import os;
import types.error;
import types.types;
import types.features;
import decode.module;
import decode.decoder;
import validate.validator;
import aot.cache;
import aot.x64_codegen;
import aot.pgo;
import c_api.native;
import runtime.digest;
import binary;

extern fn tier_memfd(name: u64, flags: i64) -> i64 = "wt_c_memfd";
extern fn tier_fcntl(fd: i64, cmd: i64, flags: i64) -> i64 = "wt_c_fcntl";
extern fn tier_write(fd: i64, ptr: u64, n: i64) -> i64 = "wt_c_write";
extern fn tier_close(fd: i64) -> i64 = "wt_c_close";

fn image_fd(image: const u8[:]) -> i64 {
    let fd = tier_memfd(wcapi::address("wtime-tier\x00"),3);
    if fd < 0 { return -1; }
    if tier_write_all(fd,image) && tier_fcntl(fd,1033,15) == 0 { return fd; }
    let _ = tier_close(fd);
    return -1;
}

fn tier_supported(m: const wdec::Module&) -> bool {
    if m.bodies.len == 0 || m.imported_globals != 0 || wdec::mod_total_memories(m) > 1 ||
        m.imported_tables != 0 || wdec::mod_total_tags(m) != 0 { return false; }
    // The Rust baseline admits static call_indirect tables and up to
    // 65,536 inline externref slots. Pen uses the latter for host handles.
    var slots: u64 = 0;
    for table in m.tables {
        let ty = table.ty;
        if ty.element.heap.kind != wtype::HeapKind.Extern { continue; }
        if !ty.limits.has_max || ty.limits.max != ty.limits.min || ty.limits.min > 65536 { return false; }
        slots += ty.limits.min;
        if slots > 65536 { return false; }
    }
    for el in m.elements {
        if el.mode == wdec::SegmentModeKind.Active &&
            m.tables[el.table_idx].ty.element.heap.kind == wtype::HeapKind.Extern { return false; }
    }
    for g in m.globals {
        if g.ty.value.kind == wtype::ValKind.Ref || g.ty.value.kind == wtype::ValKind.V128 { return false; }
    }
    if wdec::mod_total_memories(m) == 1 {
        let mem,_ = wdec::mod_memory_type(m,0);
        if mem.index_type == wtype::IndexType.I64 || mem.shared { return false; }
    }
    for ty in m.subtypes {
        if ty.comp_kind != wtype::CompositeKind.Func { return false; }
    }
    for ins in m.insns {
        let op = ins.opcode;
        if (op == 0x25 || op == 0x26) && m.tables[ins.a].ty.element.heap.kind != wtype::HeapKind.Extern { return false; }
        if op == 0x14 || op == 0x15 || op == 0xfc0c || (op >= 0xfc0e && op <= 0xfc11 && op != 0xfc10) ||
            (op >= 0xfe00 && op <= 0xfeff) { return false; }
    }
    return true;
}

export fn wtime_tier_compile_v1(wasm: u64, n: u64, name: u64, size: u64, timeout: u64, out: u64) -> i32 {
    let start = clock_ns();
    let limits = wtype::limits_default();
    if timeout == 0 || out == 0 || wasm == 0 || n > (limits.max_module_bytes as u64) ||
        name == 0 || size == 0 || size > 256 { return -1; }
    var cpu: u8[>..] = [];
    cpu.resize(size as i64,0);
    wcapi::copy_in(name,cpu);
    var isa: i32 = 0;
    let supported = wcapi::cpu();
    if cpu == "native" { isa = if supported == 15 { 4 } else if (supported&7) == 7 { 3 } else { 2 }; }
    else { isa = waot::x64_profile(cpu); }
    if isa == 0 || (isa >= 3 && (supported&7) != 7) || (isa == 4 && supported != 15) { return -1; }
    var raw: u8[>..] = [];
    raw.resize(n as i64,0);
    wcapi::copy_in(wasm,raw);
    let features = wtype::features_all_phase3_core();
    var m = wdec::Module {};
    let ed = wdec::decode_module(raw,features,limits,m);
    if !wtype::err_is_ok(ed) { return -1; }
    let ev = wval::validate_for_codegen(m,features,limits);
    if !wtype::err_is_ok(ev) { return -1; }
    if ((clock_ns()-start) as u64) >= timeout { return -1; }
    if !tier_supported(m) { return -2; }
    var pg = waot::Pgo { tiered: true, tier_start: start, tier_timeout: timeout, .. };
    var image: u8[>..] = [];
    let err = waot::compile_x64_elf(m,true,false,"","",&pg,image,false,false,false,[],isa);
    if ((clock_ns()-start) as u64) >= timeout { return -1; }
    if !wtype::err_is_ok(err) || pg.tier_bytes.len != m.bodies.len { return -2; }
    let fd = image_fd(image);
    if fd < 0 { return -1; }
    let count = m.bodies.len as u64;
    let module = wcapi::alloc(16+8*count+80);
    if module == 0 { let _ = tier_close(fd); return -1; }
    wcapi::save(module,fd as u64);
    wcapi::save(module+8,count);
    for bytes,i in pg.tier_bytes { wcapi::save(module+16+8*(i as u64),bytes); }
    cache_open(module+16+8*count,raw,isa);
    wcapi::save(out,module);
    return fd as i32;
}

export fn wtime_tier_module_drop_v1(module: u64) {
    if module != 0 {
        let _ = tier_close(wcapi::load(module) as i64);
        let dir = wcapi::load(module+16+8*wcapi::load(module+8)) as! i64;
        if dir >= 0 { let _ = tier_close(dir); }
        wcapi::release(module);
    }
}

export fn wtime_tier_attach_v1(module: u64, ctx: u64, call: u64) -> u64 {
    if module == 0 || ctx == 0 || call == 0 || wcapi::load(ctx+24) != 0 { return 0; }
    // [module, publishing, pending, counts[n], state[n]]. The dispatch
    // entry reads only pending, counts and state via the ABI profiling slot.
    let session = wcapi::alloc(24+16*wcapi::load(module+8));
    if session == 0 { return 0; }
    wcapi::save(session,module);
    let n = wcapi::load(module+8);
    if cache_restore(module+16+8*n,session+24+8*n,n) { wcapi::save(session+8,1); }
    wcapi::save(ctx+24,session+16);
    return session;
}

export fn wtime_tier_poll_v1(session: u64, output: u64) -> i32 {
    if session == 0 || output == 0 { return -1; }
    let m = wcapi::load(session);
    let count = wcapi::load(m+8);
    let counters = session+24;
    let states = counters+8*count;
    let publishing = wcapi::load(session+8) != 0;
    if !publishing {
        if wcapi::load(session+16) == 0 { return 0; }
        wcapi::save(session+16,0);
    }
    // Snapshot one batch. Crossings during that batch remain pending until
    // the next selection. A suspended frame keeps its original return PC.
    var bytes: u64 = 0;
    var hot: i32 = 0;
    for i in count as i64 {
        let off = 8*(i as u64);
        let state = wcapi::load(states+off);
        if publishing {
            if state != 1 { continue; }
            wcapi::save(states+off,2);
            bytes += wcapi::load(m+16+off);
            hot += 1;
        } else if state == 0 && wcapi::load(counters+off) >= 4 {
            wcapi::save(states+off,1);
            wcapi::save(session+8,1);
        }
    }
    if publishing {
        wcapi::save(session+8,0);
        cache_save(m+16+8*count,states,count);
        wcapi::save(output,(bytes+4095)&0xfffffffffffff000);
    }
    return hot;
}

export fn wtime_tier_session_drop_v1(session: u64) {
    // The host destroys its instance before releasing the session.
    if session != 0 { wcapi::release(session); }
}

fn main() {}

// Cache only the set of hot definitions. No executable bytes, addresses
// or instance data ever come from disk. Recompile both versions in the
// sealed image and publish the restored selection on the owner's poll.
extern fn tier_fstat(fd: i64, data: u64) -> i64 = "wt_c_fstat";
extern fn tier_uid() -> i64 = "wt_c_geteuid";
extern fn tier_mkdir(fd: i64, name: u64, mode: i64) -> i64 = "wt_c_mkdirat";
extern fn tier_rename(fd: i64, name: u64, dst: i64, path: u64) -> i64 = "wt_c_renameat";
extern fn tier_unlink(fd: i64, name: u64, flags: i64) -> i64 = "wt_c_unlinkat";
extern fn tier_random(buf: u64, n: i64, flags: i64) -> i64 = "wt_c_getrandom";

fn tier_write_all(fd: i64, image: const u8[:]) -> bool {
    var done: i64 = 0;
    while done < image.len {
        let n = tier_write(fd,wcapi::address(image[done..]),image.len-done);
        if n == -4 { continue; }
        if n <= 0 { return false; }
        done += n;
    }
    return true;
}

// The Linux embedding has no libc dependency. Look up the launch-time
// option directly, without passing a host environment to the guest.
fn tier_cache_path(path: u8[>..]&) -> bool {
    let fd = wcapi::open_dir(-100,wcapi::address("/proc/self/environ\x00"),0x80000,0);
    if fd < 0 { return false; }
    var buf: u8[4096] = [0;4096];
    let key = "WTIME_AOT_TIER_CACHE=";
    var pos: i64 = 0;
    var found = false;
    loop {
        let n = wcapi::read_signal(fd,wcapi::address(buf),4096);
        if n == -4 { continue; }
        if n <= 0 { break; }
        for b in buf[..n] {
            if b == 0 {
                if pos == key.len { found = true; break; }
                pos = 0;
            } else if pos == key.len {
                path.push(b);
                if path.len == 4096 { break; }
            } else if pos >= 0 && key[pos] == b { pos += 1; }
            else { pos = -1; }
        }
        if found || path.len == 4096 { break; }
    }
    let _ = tier_close(fd);
    if !found || path.len == 0 { return false; }
    path.push(0);
    return true;
}

fn tier_directory(parent: i64, path: const u8[:]) -> i64 {
    let name = wcapi::address(path);
    let made = tier_mkdir(parent,name,448);
    if made != 0 && made != -17 { return -1; }
    let fd = wcapi::open_dir(parent,name,0xb0000,0); // CLOEXEC | NOFOLLOW | DIRECTORY
    if fd < 0 { return -1; }
    var stat: u8[144] = [0;144];
    if tier_fstat(fd,wcapi::address(stat)) == 0 && (binary::u32le(stat,24)&63) == 0 &&
        binary::u32le(stat,28) == tier_uid() { return fd; }
    let _ = tier_close(fd);
    return -1;
}

fn cache_open(cache: u64, raw: const u8[:], isa: i32) {
    wcapi::save(cache,0xffffffffffffffff);
    var path: u8[>..] = [];
    if !tier_cache_path(path) { return; }
    let root = tier_directory(-100,path);
    if root < 0 { return; }
    let dir = tier_directory(root,"x64-inc\x00");
    let _ = tier_close(root);
    if dir < 0 { return; }
    var key: u8[>..] = [];
    key.append("wtime/goose/x64/tier/1");
    key.push(isa as u8);
    wrt::sha256(raw,key);
    var name: u8[>..] = [];
    wrt::sha256_hex(key,name);
    name.append(".bin\x00");
    wcapi::save(cache,dir as u64);
    wcapi::copy_out(cache+8,name);
}

fn cache_restore(cache: u64, states: u64, n: u64) -> bool {
    let dir = wcapi::load(cache) as! i64;
    if dir < 0 { return false; }
    let fd = wcapi::open_dir(dir,cache+8,0xa0800,0);
    if fd < 0 { return false; }
    let count = n as i64;
    var blob: u8[>..] = [];
    blob.resize(count+33,0);
    var pos: i64 = 0;
    while pos < blob.len {
        let k = wcapi::read_signal(fd,wcapi::address(blob[pos..]),(blob.len-pos) as u64);
        if k == -4 { continue; }
        if k <= 0 { break; }
        pos += k;
    }
    let _ = tier_close(fd);
    if pos != count+32 { return false; }
    var digest: u8[>..] = [];
    wrt::sha256(blob[..count],digest);
    if digest[..] != blob[count..pos] { return false; }
    var restored = false;
    for b,i in blob[..count] {
        if b == 1 { wcapi::save(states+8*(i as u64),1); restored = true; }
    }
    return restored;
}

fn cache_save(cache: u64, states: u64, n: u64) {
    let dir = wcapi::load(cache) as! i64;
    if dir < 0 { return; }
    var nonce: u8[16] = [0;16];
    if tier_random(wcapi::address(nonce),16,1) != 16 { return; }
    var tmp: u8[>..] = [];
    wrt::digest_hex(nonce,tmp);
    tmp.push(0);
    var blob: u8[>..] = [];
    for i in n as i64 { blob.push(if wcapi::load(states+8*(i as u64)) == 2 { 1 } else { 0 }); }
    var digest: u8[>..] = [];
    wrt::sha256(blob,digest);
    blob.append(digest);
    let name = wcapi::address(tmp);
    let fd = wcapi::open_dir(dir,name,0xa00c1,384); // Private O_EXCL staging file
    if fd < 0 { return; }
    let ok = tier_write_all(fd,blob);
    if tier_close(fd) != 0 || !ok || tier_rename(dir,name,dir,cache+8) != 0 {
        let _ = tier_unlink(dir,name,0);
    }
}
