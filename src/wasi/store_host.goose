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
import wasi.store_machine;
import wasi.store_cont;
import wasi.store_collect;

// ABI 5 records the outstanding exception on StoreState. Format it
// before releasing the owning slab. An exception has no trap backtrace.
fn append_command_failure(error: u8[>..]&, status: i64, frame: const u8[:]) {
    error.append(native_trap(status));
    if status == 255 {
        error.append(" (0x");
        store_hex(error,binary::u64le(frame,128));
        error.push(')');
    }
}

fn native_start(m: const wdec::Module&, meta: const waot::StoreMeta&, code: const waot::StoreCode&,
    files: Preview1Files&, s: wrt::Store&, memories: NativeMemory[>..]&, fibers: FiberStore&, frame: u8[>..]&, limits: wrt::ExecutionLimits, error: u8[>..]&, interrupt: u64 = 0) -> i32 {
    if meta.ctx_bytes > 67108864 { error.append("invalid native Store context size"); return 1; }
    let bounds = native_bounds(m,meta);
    frame.resize(bounds.size,0);
    if !native_layout(m,meta,code,s,0,frame,error) { return 1; }
    if !fiber_link(fibers,m,meta,code,binary::u64le(frame,304)) { error.append("invalid continuation signature"); return 1; }
    var indices: u32[>..] = [];
    let invalid = map_memories(m,meta,s,frame,0,bounds,memories,indices);
    if invalid.len != 0 { error.append(invalid); return 1; }
    for ex in m.exports {
        if ex.kind == wtype::ExternalKind.Memory && wdec::mod_slice(m,ex.name) == "memory" {
            s.wasi_memory = indices[ex.index];
        }
    }
    if interrupt != 0 { put64(frame,CTX+216,interrupt); }
    if limits.has_fuel {
        if limits.fuel == 0 { error.append("out of fuel"); return 1; }
        var fuel = limits.fuel;
        if !m.has_start { fuel -= 1; }
        put64(frame,232,if fuel > 0x7fffffffffffffff { 0x7fffffffffffffff } else { fuel });
    }
    var layouts: HeapLayout[>..] = [];
    var tags: HeapLayout[>..] = [];
    var fields: u32[>..] = [];
    var roots: RootRange[>..] = [];
    var images: TraceImage[>..] = [];
    var maps: u8[>..] = [];
    var pins: u64[>..] = [];
    var trace = NativeTrace { layouts,tags,fields,roots,images,maps,pins };
    if meta.gc { trace_register(trace,m,meta,code,meta.canon,0,bounds.tables,bounds.elements); }
    fn get_fibers() -> FiberStore { return fibers; }
    let init = native_call(frame,0,frame.len,s,memories,code.init,0,wrt::HOST_WASI,trace,get_fibers) { k,id => wasi_dispatch_files(files,s,k,id) };
    if s.wasi_exited { error.clear(); return s.wasi_exit_code; }
    if init != 0 { append_command_failure(error,init,frame); return 1; }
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
        let status = native_call(frame,0,frame.len,s,memories,code.exports[slot],func,wrt::HOST_WASI,trace,get_fibers) { k,id => wasi_dispatch_files(files,s,k,id) };
        if s.wasi_exited { error.clear(); return s.wasi_exit_code; }
        if status == 0 { error.clear(); return 0; }
        append_command_failure(error,status,frame);
        if status != 255 && func >= code.first {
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
    files: Preview1Files&, s: wrt::Store&, limits: wrt::ExecutionLimits, error: u8[>..]&, interrupt: u64 = 0) -> i32 {
    error.clear();
    error.append("failed to instantiate core module: ");
    if m.imported_funcs != m.imports.len || !native_tables_supported(m,meta,false,false,true) ||
        meta.memory_max.len > 65 || (limits.timeout_ns >= 0 && interrupt == 0) {
        error.append("unsupported native Store features");
        return 1;
    }
    var memories: NativeMemory[>..] = [];
    var frame: u8[>..] = [];
    var types: FiberType[>..] = [];
    var tags: FiberTag[>..] = [];
    var offsets: i32[>..] = [];
    var stacks: Fiber[>..] = [];
    var handles: FiberHandle[>..] = [];
    var free_head: u64 = 0;
    var bound: u8[>..] = [];
    var frame_offsets: i64[>..] = [];
    var pool = FiberPool {};
    var fibers = FiberStore { types,tags,offsets,stacks,handles,free_head,bound,pool,frame_offsets };
    let status = native_start(m,meta,code,files,s,memories,fibers,frame,limits,error,interrupt);
    release_fibers(fibers);
    if frame.len >= CTX { release_exceptions(frame); }
    release_memories(memories);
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
    return run_core_image(data[image.start..image.start+image.length],files,s,limits,error);
}

// Called only with the compiler's own image or an explicitly trusted
// artifact after checking its envelope, host ISA and configuration.
fn run_core_image(raw: const u8[:], files: Preview1Files&, s: wrt::Store&, limits: wrt::ExecutionLimits,
    error: u8[>..]&) -> i32 {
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
        status = native_instance(m,meta,code,files,s,limits,error,limits.interrupt_word);
    } else { error.append("invalid native Store descriptor"); }
    let _ = native_store_release(base,raw.len);
    return status;
}
