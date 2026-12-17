namespace waot;

import std;
import binary;
import types.error;
import types.features;
import types.parallel;
import decode.reader;
import decode.module;
import aot.serialized;
import runtime.digest;
import aot.x64_asm;

// One snapshot per module interface and compiler configuration. Entries
// follow emission order. Only the body is reusable: regenerate entry
// bridges, dispatch stubs, metadata and the final link on every build.
root struct StoreSession {
    shared_restore: bool = false,
    // The standalone baseline snapshot includes body-local SIMD constants.
    // Store snapshots keep their original four-count record format.
    body_constants: bool = false,
    enabled: bool = false,
    reused: i64 = 0,
    previous: u8[>..] = [],
    next: u8[>..] = [],
    cursor: i64 = 0,
    external: i64 = 0,

    // The parent emits the first run of changed functions while the
    // other lanes produce relocatable body records, in source order.
    lanes: i64 = 1,
    lane: i64 = 0,
    // blob_open borrows the backing buffer until all lanes join.
    input: u8[>..] = [],
    owners: u8[>..] = [],
    staged: u8[>..] = [],
    staged_at: i64 = 0,
    from_workers: i64 = 0,

}

fn session_begin(s: StoreSession&, a: X64Asm&, m: const wdec::Module&, dispatch: i64[>..]&) {
    // A hit bypasses lazy dispatch allocation. Give each type a stable
    // external label and emit only stubs referenced by the current module.
    let first = a.labels.len;
    dispatch.resize(m.subtypes.len,-1);
    a.labels.resize(first+m.subtypes.len,-1);
    for ins in m.insns {
        if ins.opcode == 0x11 || (ins.opcode >= 0x13 && ins.opcode <= 0x15) {
            dispatch[ins.a] = first+ins.a;
        }
    }
    s.external = a.labels.len;
    // Edits can affect the module-wide tail argument area, collector,
    // exception and continuation support even with identical declarations.
    binary::write_u32le(s.next,s.external as u32);
    binary::write_i32le(s.next,a.tail_args);
    s.next.push(a.caller_guards as u8);
    binary::write_i32le(s.next,a.collect as i32);
    binary::write_i32le(s.next,a.cont_op as i32);
    wrt::sha256(a.rodata,s.next);
    let end = s.previous.len-32;
    if end >= s.next.len && s.previous[..s.next.len] == s.next {
        var sum: u8[>..] = [];
        wrt::sha256(s.previous[..end],sum);
        if s.previous[end..] == sum {
            s.cursor = s.next.len;
            return;
        }
    }
    s.cursor = s.previous.len;
}

struct BodyStart {
    code: i64,
    fixes: i64,
    maps: i64,
    roots: i64,
}

// A record holds a body key, four counts, optional frame offsets, text,
// external fixups, return-PC maps and root displacements. Check the
// complete record before committing a hit to the assembler.
fn session_reuse(s: StoreSession&, a: X64Asm&, m: const wdec::Module&, i: i64,
                 label: i64, costs: const u64[:], probe: bool = false) -> bool {
    let b = m.bodies[i];
    var key: u8[>..] = [];
    binary::write_u32le(key,i as u32);
    // A changed caller can require a separate return PC even when
    // this function's own instructions have not changed.
    key.push((a.store_finish >= 0) as u8);
    wrt::sha256(wdec::mod_slice(m,b.body_span),key);
    // Fuel debits can include an inlined callee's cost.
    if costs.len != 0 {
        for ip in b.insns_start..b.insns_start+b.insns_len {
            binary::write_u64le(key,costs[ip]);
            if m.insns[ip].opcode == 0x11 {
                // A changed segment or target can invalidate a resolved
                // call even when the caller's own source and cost match.
                binary::write_i64le(key,if ip < a.fixed_calls.len { a.fixed_calls[ip] } else { -1 });
            }
        }
    }
    let at = s.next.len;
    wrt::sha256(key,s.next);
    return session_read(s,a,label,at,probe,false);
}

fn session_read(s: StoreSession&, a: X64Asm&, label: i64, at: i64, probe: bool, staged: bool) -> bool {
    let p = if staged { s.staged_at } else { s.cursor };
    let data = if staged { s.staged[..] } else { s.previous[..] };
    if staged { s.staged_at = data.len; } else { s.cursor = data.len; }
    let header = if s.body_constants { 52 } else { 48 };
    let limit = if staged { data.len } else { data.len-32 };
    if limit-p < header { return false; }
    let n = binary::u32le(data,p+32) as i64;
    let nf = binary::u32le(data,p+36) as i64;
    let nm = binary::u32le(data,p+40) as i64;
    let nr = binary::u32le(data,p+44) as i64;
    let pool_size = if s.body_constants { binary::u32le(data,p+48) as i64 } else { 0 };
    if (pool_size&15) != 0 { return false; }
    let pool_base = (a.rodata.len+15)&~15;
    let text = p+header+(if a.debug_info { 8 } else { 0 });
    let fixes = text+n;
    let maps = fixes+12*nf;
    let roots = maps+16*nm;
    let pool = roots+4*nr;
    let end = pool+pool_size;
    if end > limit { return false; }
    if staged { s.staged_at = end; } else { s.cursor = end; }
    if n == 0 || data[p..p+32] != s.next[at..] { return false; }
    if probe { return true; }
    for j in nf {
        let q = fixes+12*j;
        let target = binary::u32le(data,q+4) as i64;
        let kind = binary::u32le(data,q+8);
        if (binary::u32le(data,q) as i64)+4 > n ||
            !((kind == 0 && target < s.external) || (kind == 2 && target <= a.rodata.len) ||
              (kind == 6 && (target&15) == 0 && target+16 <= pool_size) ||
              (kind == 5 && target < n)) { return false; }
    }
    for j in nm {
        let q = maps+16*j;
        if binary::u32le(data,q) > n || (binary::u32le(data,q+8) as i64)+binary::u32le(data,q+12) > nr { return false; }
    }
    let base = a.code.len;
    if a.debug_info {
        let saved = binary::u32le(data,p+header);
        let end_pc = binary::u32le(data,p+header+4);
        if end_pc > n || end_pc == 0 || (saved != 0xffffffff && (saved as i64)+4 > end_pc) {
            return false;
        }
        a.frame_push = if saved == 0xffffffff { -1 } else { base+saved };
        a.frame_end = base+end_pc;
    }
    if pool_size > 0 {
        while a.rodata.len < pool_base { a.rodata.push(0); }
        a.rodata.append(data[pool..end]);
    }
    x64_bind(a,label);
    a.code.append(data[text..fixes]);
    for j in nf {
        let q = fixes+12*j;
        var kind = binary::u32le(data,q+8) as u8;
        var target = binary::u32le(data,q+4) as i64;
        if kind == 6 {
            kind = 2;
            target += pool_base;
        } else if kind == 5 {
            a.labels.push(base+target);
            target = a.labels.len-1;
        }
        a.fixups.push(X64Fixup { base+binary::u32le(data,q),target,kind });
    }
    for j in nm {
        let q = maps+16*j;
        binary::write_u32le(a.safepoints,(base as u32)+binary::u32le(data,q));
        binary::write_u32le(a.safepoints,binary::u32le(data,q+4));
        binary::write_u32le(a.safepoints,(a.roots.len as u32)+binary::u32le(data,q+8));
        binary::write_u32le(a.safepoints,binary::u32le(data,q+12));
    }
    for j in nr { a.roots.push(binary::u32le(data,roots+4*j)); }
    s.next.append(data[p+32..end]);
    if staged { s.from_workers += 1; } else { s.reused += 1; }
    return true;
}

let BASELINE_JOB: i64 = 0x10000;

// Preflight the cache without appending any text or consuming records.
// Each secondary lane gets one contiguous run of misses. No lane needs
// the previous snapshot, and cache hits still go through full validation.
fn session_spawn(s: StoreSession&, a: X64Asm&, m: const wdec::Module&, flags: i64,
    workers: i64[>..]&) -> i64 {
    if s.lane != 0 || s.lanes < 2 || m.bodies.len < 2 { return -1; }
    let cursor = s.cursor;
    let head = s.next.len;
    var dirty: i64 = 0;
    for i in m.bodies.len {
        let hit = session_reuse(s,a,m,i,-1,[],true);
        s.next.resize(head,0);
        s.owners.push(if hit { 255 } else { 0 });
        if !hit { dirty += 1; }
    }
    s.cursor = cursor;
    if s.lanes > dirty { s.lanes = dirty; }
    if s.lanes < 2 { return -1; }
    var ordinal: i64 = 0;
    for i in s.owners.len {
        if s.owners[i] != 0 { continue; }
        s.owners[i] = ((ordinal*s.lanes)/dirty) as u8;
        ordinal += 1;
    }
    binary::write_u32le(s.input,s.owners.len as u32);
    s.input.append(s.next[..32]);
    s.input.append(s.owners);
    s.input.append(m.bytes);
    let handle = wtype::spawn_blob_workers(s.input,BASELINE_JOB|flags,s.lanes,workers);
    if handle <= 0 { s.lanes = 1; }
    return handle;
}

fn session_join(s: StoreSession&, workers: const i64[:], handle: i64, head: i64) {
    var ok = wtype::join_blob_workers(workers);
    for slot in 1..s.lanes {
        if !ok { break; }
        var batch: u8[>..] = [];
        let size = wtype::blob_take(batch,handle,slot);
        // The labels, global constant pool and calling convention must
        // match the parent. Fall back to local emission on any mismatch.
        ok = size > head && batch.len == size && batch[..head] == s.next[..head];
        if ok { s.staged.append(batch[head..]); }
    }
    let _ = wtype::blob_close(handle);
    if !ok { s.staged.clear(); }
}

fn session_save(s: StoreSession&, a: const X64Asm&, b: BodyStart, pool_start: i64 = -1) {
    let with_pool = s.body_constants && pool_start >= 0 && a.rodata.len > pool_start;
    let pool_base = if with_pool { (pool_start+15)&~15 } else { a.rodata.len };
    var count: u32 = 0;
    for fx in a.fixups[b.fixes..] {
        if (fx.kind != 0 && fx.kind != 4) || fx.label < s.external { count += 1; }
    }
    binary::write_u32le(s.next,(a.code.len-b.code) as u32);
    binary::write_u32le(s.next,count);
    binary::write_u32le(s.next,((a.safepoints.len-b.maps)/16) as u32);
    binary::write_u32le(s.next,(a.roots.len-b.roots) as u32);
    if s.body_constants { binary::write_u32le(s.next,(a.rodata.len-pool_base) as u32); }
    if a.debug_info {
        binary::write_u32le(s.next,if a.frame_push < 0 { 0xffffffff } else { (a.frame_push-b.code) as u32 });
        binary::write_u32le(s.next,(a.frame_end-b.code) as u32);
    }
    let start = s.next.len;
    s.next.append(a.code[b.code..]);
    for fx in a.fixups[b.fixes..] {
        let pos = fx.pos-b.code;
        if (fx.kind == 0 || fx.kind == 4) && fx.label >= s.external {
            // Local displacements survive relocation of the entire body.
            // A jump table slot is relative to its own address. A branch
            // displacement is relative to the following instruction.
            let bias = if fx.kind == 4 { 0 } else { 4 };
            let delta = (a.labels[fx.label]-fx.pos-bias) as! u32;
            for k in 4 { s.next[start+pos+k] = (delta>>(8*k)) as! u8; }
        } else {
            binary::write_u32le(s.next,pos as u32);
            if with_pool && fx.kind == 2 && fx.label >= pool_base {
                // A cache-only relocation relative to this body's constants.
                binary::write_u32le(s.next,(fx.label-pool_base) as u32);
                binary::write_u32le(s.next,6);
                continue;
            }
            // Table slots refer to local labels even after a cache hit.
            let target = if fx.kind == 5 { a.labels[fx.label]-b.code } else { fx.label };
            binary::write_u32le(s.next,target as u32);
            binary::write_u32le(s.next,fx.kind as u32);
        }
    }
    for j in (a.safepoints.len-b.maps)/16 {
        let q = b.maps+16*j;
        binary::write_u32le(s.next,binary::u32le(a.safepoints,q)-(b.code as u32));
        binary::write_u32le(s.next,binary::u32le(a.safepoints,q+4));
        binary::write_u32le(s.next,binary::u32le(a.safepoints,q+8)-(b.roots as u32));
        binary::write_u32le(s.next,binary::u32le(a.safepoints,q+12));
    }
    for root in a.roots[b.roots..] { binary::write_u32le(s.next,root); }
    if with_pool { s.next.append(a.rodata[pool_base..]); }
}

// Fingerprint all input sections except code. The function section still
// binds each body to its signature. An edit that changes the length of the
// code section or its size prefix must leave the other bodies reusable.
fn session_key(raw: const u8[:], build_id: const u8[:], profile: StoreProfile, shared: bool,
               order: const u32[:], inlines: const CrossModuleInline[:], pgo: const u8[:],
               key: u8[>..]&) -> bool {
    if raw.len < 8 || build_id.len == 0 { return false; }
    var buf: u8[>..] = [];
    buf.append("WTIME-GOOSE-INC-V1");
    version_tag(buf,build_id);
    store_version(profile,buf,false,inlines);
    buf.push(store_level_byte(profile));
    buf.push(if profile.epoch { 1 } else { 0 });
    buf.push(if shared { 1 } else { 0 });
    binary::write_u32le(buf,order.len as u32);
    for id in order { binary::write_u32le(buf,id); }
    wrt::sha256(pgo,buf);
    return session_module_key(raw,buf,key);
}

// Include every non-code section. Native standalone and Store snapshots
// have distinct configuration prefixes and separate publication paths.
fn session_module_key(raw: const u8[:], buf: u8[>..]&, key: u8[>..]&) -> bool {
    if raw.len < 8 { return false; }
    buf.append(raw[..8]);
    var r = wdec::reader_new(raw,wtype::features_all_phase3_core());
    r.pos = 8;
    while r.pos < raw.len {
        let start = r.pos;
        let id,_ = wdec::r_byte(r);
        let size,err = wdec::r_u32(r);
        if !wtype::err_is_ok(err) || size > raw.len-r.pos { return false; }
        r.pos += size;
        if id != 10 { buf.append(raw[start..r.pos]); }
    }
    wrt::sha256(buf,key);
    return true;
}
