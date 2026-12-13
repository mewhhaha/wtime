namespace wwasi;

import std;
import binary;
import types.types;
import types.error;
import decode.module;
import runtime.store;
import aot.serialized;
import aot.store_metadata;
import aot.store_elf;
import wasi.native;
import wasi.preview1;
import wasi.preview1_files;

// The frame is allocated once, before any address is published. The
// runner's memory64 mapping never moves. No Store callbacks can resize it.
// 0..248 StoreState, 248..344 stack switch, 352..384 StoreMemDesc,
// 384..392 memory descriptor pointer, 392..396 interrupt word,
// 400..432 zero memory descriptor for the synthetic host contexts.
let CTX: i64 = 512;
let MEM_DESC: i64 = 352;
let STACK_BYTES: i64 = 4194304;
let STORE_MIRROR_MAX: u64 = 268435456;

fn put64(frame: u8[:], at: i64, v: u64) {
    for k in 8 { frame[at+k] = (v >> (8*k)) as! u8; }
}

fn put32(frame: u8[:], at: i64, v: u32) {
    for k in 4 { frame[at+k] = (v >> (8*k)) as! u8; }
}

fn store_hex(out: u8[>..]&, value: u64) {
    var width: i64 = 1;
    var n = value;
    while n >= 16 { width += 1; n >>= 4; }
    wtype::append_hex_padded(out,value,width);
}

fn native_params(m: const wdec::Module&, at: i64, n: i64, sig: wtype::Span) -> bool {
    if n != sig.end-sig.start { return false; }
    for i in n {
        let kind = m.val_types[at+i].kind;
        let code = m.bytes[sig.start+i];
        if kind == wtype::ValKind.I32 && code == 0 { continue; }
        if kind == wtype::ValKind.I64 && code == 1 { continue; }
        return false;
    }
    return true;
}

fn native_host_slot(m: const wdec::Module&, meta: const waot::StoreMeta&, ty: wtype::SubTypeRec,
    s: const wrt::Store&, host: wrt::FuncInst) -> i64 {
    if !host.is_host || host.host_kind != wrt::HOST_WASI ||
        ty.len1 != host.host_params_len || ty.len2 != host.host_results_len { return -1; }
    for i in ty.len1 {
        if m.val_types[ty.start1+i].kind != s.host_val_types[host.host_params_start+i].kind { return -1; }
    }
    for i in ty.len2 {
        if m.val_types[ty.start2+i].kind != s.host_val_types[host.host_results_start+i].kind { return -1; }
    }
    for sig, i in meta.host_sigs {
        if native_params(m,ty.start1,ty.len1,sig.params) && native_params(m,ty.start2,ty.len2,sig.results) { return i; }
    }
    return -1;
}

fn native_layout(m: const wdec::Module&, meta: const waot::StoreMeta&, code: const waot::StoreCode&,
    s: const wrt::Store&, memory: i64, f: u8[>..]&, error: u8[>..]&) -> bool {
    if meta.ctx_bytes < 240 || meta.ctx_bytes > 67108864 || meta.canon_count > m.subtypes.len {
        error.append("invalid native Store context size");
        return false;
    }
    var spill: i64 = 0;
    for ty in m.subtypes {
        if ty.comp_kind == wtype::CompositeKind.Func && ty.len1 > 6 && ty.len1-6 > spill { spill = ty.len1-6; }
    }
    let canon = (CTX+(meta.ctx_bytes as i64)+7)& -8;
    let refs = (canon+4*(meta.canon_count as i64)+7)& -8;
    let funcs = refs+8*meta.func_types.len;
    let hosts = funcs+24*meta.func_types.len;
    let tail = (hosts+32*m.imports.len+15)& -16;
    let floor = tail+16*spill+65536;
    f.resize(floor+STACK_BYTES+16,0);
    let addr = native_store_frame(f);
    if addr <= 0 { error.append("native Store frame unavailable"); return false; }
    let base = addr as u64;
    let ctx = base+(CTX as u64);
    put64(f,288,(base+(f.len as u64))&0xfffffffffffffff0);
    put64(f,304,ctx);
    put64(f,CTX,memory as u64);
    put64(f,CTX+24,base+(MEM_DESC as u64));
    put64(f,CTX+40,base+(floor as u64));
    put64(f,CTX+144,base);
    put64(f,CTX+152,base+(canon as u64));
    put64(f,CTX+160,base+(refs as u64));
    put64(f,CTX+168,base+384);
    put64(f,CTX+216,base+392);
    if spill > 0 { put64(f,216,base+(tail as u64)); }
    if memory != 0 {
        put64(f,MEM_DESC,memory as u64);
        put64(f,MEM_DESC+8,s.mems[0].byte_len);
        put64(f,MEM_DESC+16,meta.memory_max[0]);
        if m.memories[0].index_type == wtype::IndexType.I64 { put64(f,MEM_DESC+24,2); }
        put64(f,384,base+(MEM_DESC as u64));
    }
    // A single module owns this Store. Its canonical type IDs can be
    // assigned in local canonical order.
    for i in meta.canon_count { put32(f,canon+4*i,i as u32); }
    for ty, i in meta.func_types {
        let at = funcs+24*i;
        put64(f,refs+8*i,base+(at as u64));
        put32(f,at+16,meta.canon[ty]);
        if i >= m.imported_funcs {
            put64(f,at,code.defs[i-m.imported_funcs]);
            put64(f,at+8,ctx);
            put32(f,at+20,0xffffffff);
        } else {
            let imp = m.imports[i];
            let group = wdec::mod_slice(m,imp.module_span);
            let name = wdec::mod_slice(m,imp.name_span);
            let ext, found = wrt::store_lookup_link(s,group,name);
            if !found || ext.kind != wtype::ExternalKind.Func {
                format(error,"unknown import \x60",group,"::",name,"\x60");
                return false;
            }
            let slot = native_host_slot(m,meta,m.subtypes[ty],s,s.funcs[ext.addr]);
            if slot < 0 {
                format(error,"incompatible function import #",i," (\x60",group,"::",name,"\x60)");
                return false;
            }
            let host = hosts+32*i;
            put64(f,at,code.hosts[slot]);
            put64(f,at+8,base+(host as u64));
            put32(f,at+20,ext.addr);
            put64(f,host+8,ext.addr);
            put64(f,host+16,base);
            put64(f,host+24,base+400);
        }
    }
    return true;
}

fn native_wasi_call(f: u8[:], files: Preview1Files&, s: wrt::Store&, memory: i64) -> bool {
    let addr = binary::u64le(f,264);
    if addr >= (s.funcs.len as u64) { return false; }
    let func = s.funcs[addr as i64];
    if !func.is_host || func.host_kind != wrt::HOST_WASI || s.stack.len != 0 { return false; }
    let base = binary::u64le(f,CTX+144);
    let args = (binary::u64le(f,272)-base) as! i64;
    let results = (binary::u64le(f,280)-base) as! i64;
    if !binary::range_ok(f,args,8*func.host_params_len) || !binary::range_ok(f,results,8*func.host_results_len) { return false; }
    if memory != 0 && native_store_sync(s.fast_mem0,memory,0) != 0 { return false; }
    for i in func.host_params_len {
        let bits = binary::u64le(f,args+8*i);
        if s.host_val_types[func.host_params_start+i].kind == wtype::ValKind.I32 {
            s.stack.push(wtype::val_u32(bits as! u32));
        } else { s.stack.push(wtype::val_u64(bits)); }
    }
    let err = wasi_dispatch_files(files,s,func.host_kind,func.host_id);
    if !wtype::err_is_ok(err) || s.stack.len != func.host_results_len { return false; }
    for v, i in s.stack { put64(f,results+8*i,v.lo); }
    s.stack.clear();
    return memory == 0 || native_store_sync(s.fast_mem0,memory,1) == 0;
}

fn native_grow(f: u8[:], s: wrt::Store&, memory: i64) -> u64 {
    let delta = binary::u64le(f,272);
    let fail: u64 = 0xffffffffffffffff;
    if memory == 0 || binary::u64le(f,264) != binary::u64le(f,CTX+24) { return fail; }
    let old = s.mems[0].cur_pages;
    if delta > binary::u64le(f,MEM_DESC+16)-old || delta > (STORE_MIRROR_MAX>>16)-old { return fail; }
    let size = (old+delta)<<16;
    if size > s.limits.max_memory_bytes || size > s.limits.max_store_memory_bytes ||
        old+delta > s.limits.max_memory_pages || native_store_memory(memory,size as i64) != memory { return fail; }
    s.fast_mem0.resize((size>>2) as i64,0);
    s.mems[0].cur_pages = old+delta;
    s.mems[0].byte_len = size;
    s.total_mem_bytes = size;
    put64(f,MEM_DESC+8,size);
    return old;
}

fn native_call(f: u8[:], files: Preview1Files&, s: wrt::Store&, memory: i64, entry: u64, func: u64) -> i64 {
    put64(f,296,entry);
    put64(f,312,func);
    var result = native_store_enter(f,0);
    while result == -1 || result == -2 {
        if result == -2 { put64(f,336,native_grow(f,s,memory)); }
        else if native_wasi_call(f,files,s,memory) { put64(f,336,0); }
        else { put64(f,336,0x7fff0001); }
        result = native_store_enter(f,1);
    }
    return result;
}

fn native_trap(status: i64) -> const u8[:] {
    if status == 0x7fff0004 { return "out of fuel"; }
    if status == 1 { return "unreachable"; }
    if status == 2 { return "out of bounds memory access"; }
    if status == 3 { return "out of bounds table access"; }
    if status == 4 { return "indirect call type mismatch"; }
    if status == 5 { return "integer divide by zero"; }
    if status == 6 { return "integer overflow"; }
    if status == 7 { return "invalid conversion to integer"; }
    if status == 8 { return "call stack exhausted"; }
    if status == 9 || status == 11 || status == 12 { return "allocation too large"; }
    if status == 13 { return "unaligned atomic"; }
    return "native Store call failed";
}

fn native_start(m: const wdec::Module&, meta: const waot::StoreMeta&, code: const waot::StoreCode&,
    files: Preview1Files&, s: wrt::Store&, memory: i64, limits: wrt::ExecutionLimits, error: u8[>..]&) -> i32 {
    var frame: u8[>..] = [];
    if !native_layout(m,meta,code,s,memory,frame,error) { return 1; }
    if limits.has_fuel {
        if limits.fuel == 0 { error.append("out of fuel"); return 1; }
        var fuel = limits.fuel;
        if !m.has_start { fuel -= 1; }
        put64(frame,232,if fuel > 0x7fffffffffffffff { 0x7fffffffffffffff } else { fuel });
    }
    let init = native_call(frame,files,s,memory,code.init,0);
    if s.wasi_exited { error.clear(); return s.wasi_exit_code; }
    if init != 0 { error.append(native_trap(init)); return 1; }
    error.clear();
    error.append("WASI Preview 1 execution failed: ");
    for ex, i in m.exports {
        if ex.kind != wtype::ExternalKind.Func || wdec::mod_slice(m,ex.name) != "_start" { continue; }
        let ty = m.subtypes[meta.func_types[ex.index]];
        let slot = meta.export_slots[i];
        let sig = meta.export_sigs[slot];
        if ty.len1 != 0 || ty.len2 != 0 {
            error.append("typed function arity mismatch");
            return 1;
        }
        if ex.index < m.imported_funcs || sig.params.start != sig.params.end || sig.results.start != sig.results.end {
            error.append("incompatible _start signature");
            return 1;
        }
        let func = code.defs[ex.index-m.imported_funcs];
        let status = native_call(frame,files,s,memory,code.exports[slot],func);
        if s.wasi_exited { error.clear(); return s.wasi_exit_code; }
        if status == 0 { error.clear(); return 0; }
        error.append(native_trap(status));
        if func >= code.first {
            error.append("\nwasm backtrace:\n    0: module[1]+0x");
            store_hex(error,func-code.first);
            format(error," - func[",ex.index,"] \x60_start\x60+0x0\n");
        }
        return 1;
    }
    error.append("WASI module does not export function '_start'");
    return 1;
}

fn native_instance(m: const wdec::Module&, meta: const waot::StoreMeta&, code: const waot::StoreCode&,
    files: Preview1Files&, s: wrt::Store&, limits: wrt::ExecutionLimits, error: u8[>..]&) -> i32 {
    error.clear();
    error.append("failed to instantiate core module: ");
    if m.imported_funcs != m.imports.len || m.tables.len != 0 || m.tags.len != 0 || m.memories.len > 1 ||
        meta.gc || meta.exceptions || meta.threads || meta.continuations || meta.elem_bytes != 0 ||
        meta.memory_max.len > 1 || limits.timeout_ns >= 0 {
        error.append("unsupported native Store features");
        return 1;
    }
    var memory: i64 = 0;
    if m.memories.len == 1 {
        let mt = m.memories[0];
        if mt.shared || mt.page_size_log2 != 16 || mt.limits.min > (STORE_MIRROR_MAX>>16) || mt.limits.min > meta.memory_max[0] {
            error.append("unsupported native memory layout");
            return 1;
        }
        let addr, err = wrt::mem_alloc(s,mt);
        if !wtype::err_is_ok(err) || addr != 0 { error.append("failed to allocate memory"); return 1; }
        let size = s.mems[0].byte_len as i64;
        s.mems[0].is_flat0 = true;
        s.fast_mem0.resize(size>>2,0);
        for ex in m.exports {
            if ex.kind == wtype::ExternalKind.Memory && wdec::mod_slice(m,ex.name) == "memory" { s.wasi_memory = 0; }
        }
        memory = native_store_memory(0,size);
        if memory <= 0 { error.append("failed to reserve native linear memory"); return 1; }
    }
    let status = native_start(m,meta,code,files,s,memory,limits,error);
    if memory != 0 { let _ = native_store_release(memory,4328521728); }
    return status;
}

// Only the CLI's explicit --allow-precompiled path may enter this function.
// An image executes native code with the full privileges of the runner.
fn run_trusted_core(path: const u8[:], data: const u8[:], files: Preview1Files&, s: wrt::Store&,
    limits: wrt::ExecutionLimits, spectre: bool, error: u8[>..]&) -> i32 {
    format(error,"failed to deserialize precompiled module \x60",path,"\x60: ");
    var version: u8[>..] = [];
    waot::store_version(waot::StoreProfile { fuel: limits.has_fuel,epoch: limits.timeout_ns >= 0,spectre: spectre, .. },version);
    var image = waot::ModuleImage {};
    let msg = waot::module_envelope(data,version,image);
    if msg.len != 0 { error.append(msg); return 1; }
    let isa = native_store_cpu();
    if isa < 0 { error.append("native Store requires Linux x64"); return 1; }
    if (image.isa & (isa as u32)) != image.isa {
        error.append("serialized module requires unsupported host CPU features (required=0x");
        store_hex(error,image.isa);
        error.append(", host=0x");
        store_hex(error,isa as u64);
        error.push(')');
        return 1;
    }
    let raw = data[image.start..image.start+image.length];
    var elf = waot::StoreElf {};
    if !waot::store_elf(raw,elf) { error.append("invalid native Store ELF"); return 1; }
    var desc: u8[96] = [0;96];
    let base = native_store_image(raw,desc,elf.rx,elf.end,elf.entry);
    if base <= 0 { error.append("failed to map native Store ELF"); return 1; }
    var m = wdec::Module {};
    var meta = waot::StoreMeta {};
    var code = waot::StoreCode {};
    var status: i32 = 1;
    if waot::store_descriptor(raw,elf,base as u64,desc,m,meta,code) {
        status = native_instance(m,meta,code,files,s,limits,error);
    } else { error.append("invalid native Store descriptor"); }
    let _ = native_store_release(base,raw.len);
    return status;
}
