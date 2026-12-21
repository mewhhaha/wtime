namespace wgoose;

import std;
import binary;
import aot.store_layout;
import wasi.store_machine;
import wasi.store_cont;
import wasi.store_collect;
import wasi.native;
import wasi.runner_compile;
import types.types;
import types.error;
import decode.module;
import decode.decoder;
import validate.validator;
import runtime.store;
import runtime.canonical;
import goose_host.host;
import aot.serialized;
import aot.store_metadata;
import aot.store_elf;
import aot.x64_fast_store;

root struct NativeImage {
    fast: bool = false,
    buf: u8[>..] = [],
    rx: i64 = 0,
    end: i64 = 0,
    entry: i64 = 0,
    meta_bytes: u8[>..] = [],
    first_off: i64 = 0,
    last_off: i64 = 0,
    init_off: i64 = 0,
    def_offs: i64[>..] = [],
    host_offs: i64[>..] = [],
    export_offs: i64[>..] = [],
}

fn compile_worker(slot: i64, total: i64, input: const u8[:], tag: i64, out: u8[>..]&) -> bool {
    return wfast::fast_store_worker(slot, total, input, tag, out);
}

fn reset_engine(eng: wrt::Engine&) {
    eng.pool.budget = wdec::DecodeBudget {};
    eng.pool.bytes.clear();
    eng.pool.customs.clear();
    eng.pool.subtypes.clear();
    eng.pool.type_groups.clear();
    eng.pool.val_types.clear();
    eng.pool.fields.clear();
    eng.pool.imports.clear();
    eng.pool.functions.clear();
    eng.pool.tables.clear();
    eng.pool.memories.clear();
    eng.pool.globals.clear();
    eng.pool.exports.clear();
    eng.pool.has_start = false;
    eng.pool.start_func = 0;
    eng.pool.elements.clear();
    eng.pool.elem_exprs.clear();
    eng.pool.data.clear();
    eng.pool.bodies.clear();
    eng.pool.tags.clear();
    eng.pool.has_data_count = false;
    eng.pool.data_count = 0;
    eng.pool.saw_data_count_op = false;
    eng.pool.saw_cont_op = false;
    eng.pool.saw_gc_op = false;
    eng.pool.saw_host_tail = false;
    eng.pool.insns.clear();
    eng.pool.insn_offsets.clear();
    eng.pool.u32_pool.clear();
    eng.pool.catches.clear();
    eng.pool.resume_handlers.clear();
    eng.pool.local_types.clear();
    eng.pool.root_maps_complete = false;
    eng.pool.root_maps.clear();
    eng.pool.root_words.clear();
    eng.pool.import_order.clear();
    eng.pool.imported_funcs = 0;
    eng.pool.imported_tables = 0;
    eng.pool.imported_memories = 0;
    eng.pool.imported_globals = 0;
    eng.pool.imported_tags = 0;
    eng.modules.clear();
    eng.hint_offsets.clear();
    eng.lowered.clear();
    eng.controls.clear();
    eng.plans.clear();
    eng.function_plans.clear();
    eng.label_plans.clear();
    eng.canonical_ids.clear();
    eng.canonical_parents.clear();
    eng.canonical_groups.clear();
    eng.canonical_keys.clear();
    eng.canonical_buckets.clear();
    eng.canonical_bytes = 0;
    eng.fast_fns.clear();
}

// Single-use images may replay to recover a precise trap backtrace.
// Only admit host calls whose external effects are captured by dispatch_effect.
fn eligible(m: const wdec::Module&) -> bool {
    if m.has_start || m.memories.len != 1 || m.memories[0].shared ||
        m.memories[0].page_size_log2 != 16 ||
        !m.memories[0].limits.has_max || m.memories[0].limits.min > 65536 ||
        m.tags.len != 0 { return false; }
    for imp in m.imports {
        let name = wdec::mod_slice(m,imp.module_span);
        if imp.kind != wdec::ImportKindTag.Func || (name != "goose" && name != "env") { return false; }
    }
    var start = false;
    var memory = false;
    for ex in m.exports {
        let name = wdec::mod_slice(m,ex.name);
        if name == "__set_stack_limits" { return false; }
        if name == "memory" && ex.kind == wtype::ExternalKind.Memory { memory = true; }
        if name == "_start" && ex.kind == wtype::ExternalKind.Func && ex.index >= m.imported_funcs {
            let ty = m.subtypes[m.functions[ex.index-m.imported_funcs]];
            start = ty.len1 == 0 && ty.len2 == 0;
        }
    }
    if !start || !memory { return false; }
    // Exclude atomics and relaxed SIMD from deterministic replay.
    var loops = false;
    for ins in m.insns {
        if ins.opcode == 0x03 { loops = true; }
        if ins.opcode >= 0xfe00 || (ins.opcode & 0xff00) == 0xfa00 { return false; }
    }
    return loops;
}

fn start_image(eng: wrt::Engine&, s: wrt::Store&, host: Host&, m: const wdec::Module&,
               meta: const waot::StoreMeta&, code: const waot::StoreCode&,
               memories: wwasi::NativeMemory[>..]&, ready: i64&) -> bool {
    if meta.gc || meta.continuations || !wwasi::native_tables_supported(m,meta) { return false; }
    var frames: u8[>..] = [];
    let bounds = wwasi::native_bounds(m,meta);
    // Keep a small initial native stack. Deeper recursion can use
    // the decoded engine's full depth limit on stack exhaustion.
    let size = bounds.floor+wwasi::SHORT_STACK+16;
    frames.resize(size+15,0);
    let begin = wwasi::native_frame_padding(frames);
    let end = begin+size;
    let frame = frames[begin..end];
    var error: u8[>..] = [];
    if !wwasi::native_layout(m,meta,code,s,0,frame,error,0,[],false,0,0,true) { return false; }
    var indices: u32[>..] = [];
    if wwasi::map_memories(m,meta,s,frame,begin,bounds,memories,indices,null,true).len != 0 { return false; }
    // The only memory belongs to this single-use image. Synchronous
    // callbacks can borrow it until run_native releases the mapping.
    s.mems[0].view_base = memories[0].base;
    s.wasi_memory = 0;
    var types: wwasi::FiberType[>..] = [];
    var tags: wwasi::FiberTag[>..] = [];
    var offsets: i32[>..] = [];
    var stacks: wwasi::Fiber[>..] = [];
    var handles: wwasi::FiberHandle[>..] = [];
    var free_head: u64 = 0;
    var bound: u8[>..] = [];
    var frame_offsets: i64[>..] = [];
    var pool = wwasi::FiberPool {};
    var fibers = wwasi::FiberStore { types,tags,offsets,stacks,handles,free_head,bound,pool,frame_offsets,null };
    fn get_fibers() -> wwasi::FiberStore { return fibers; }
    var layouts: wwasi::HeapLayout[>..] = [];
    var exceptions: wwasi::HeapLayout[>..] = [];
    var fields: u32[>..] = [];
    var roots: wwasi::RootRange[>..] = [];
    var images: wwasi::TraceImage[>..] = [];
    var maps: u8[>..] = [];
    var pins: u64[>..] = [];
    var trace = wwasi::NativeTrace { layouts,exceptions,fields,roots,images,maps,pins,null,null };
    let init = wwasi::native_call(frames,begin,end,s,memories,code.init,0,wrt::HOST_GOOSE,trace,get_fibers) { k,id =>
        goose_dispatch(eng,s,host,id)
    };
    if init != 0 { return false; }
    var reserve: i64 = -1;
    let wide = m.memories[0].index_type == wtype::IndexType.I64;
    let width = if wide { wtype::ValKind.I64 } else { wtype::ValKind.I32 };
    var target: u64 = 0;
    for ex,i in m.exports {
        if wdec::mod_slice(m,ex.name) != "goose.reserve" { continue; }
        if ex.kind != wtype::ExternalKind.Func || ex.index < m.imported_funcs { return false; }
        let ty = eng.pool.subtypes[eng.pool.functions[ex.index-m.imported_funcs]];
        if ty.len1 != 2 || ty.len2 != 1 || eng.pool.val_types[ty.start1].kind != width ||
            eng.pool.val_types[ty.start1+1].kind != width ||
            eng.pool.val_types[ty.start2].kind != width { return false; }
        reserve = i;
        target = code.defs[ex.index-m.imported_funcs];
    }
    fn callback(k: u32, id: u32) -> wtype::Error {
        let binding = host.bindings[id];
        var params = Params {};
        var reply = Reply {};
        var err = arguments(s,binding,params);
        if wtype::err_is_ok(err) { err = dispatch_effect(s,host,binding.op,params,reply); }
        // Exit is nonreturning, including when another import follows it.
        if s.wasi_exited { return failure("guest exited"); }
        if wtype::err_is_ok(err) && reply.append {
            if reserve < 0 { return failure("missing native reserve"); }
            // Follow the Store reentry convention. The suspended caller
            // owns the stack above sp. Place two inputs and one result
            // below it, then restore its registers even on a nested trap.
            let f = frames[begin..end];
            let base = binary::u64le(f,wwasi::CTX+144);
            let sp = binary::u64le(f,256);
            if sp < base+(bounds.floor as u64)+(waot::STORE_CALL_BYTES as u64) || sp > binary::u64le(f,288) {
                return failure("insufficient stack for native reserve");
            }
            let offset = (((sp-base) as i64)-24)& -16;
            var parked: u8[104] = [0;104];
            for j in parked.len { parked[j] = f[248+j]; }
            let args = base+(offset as u64);
            wwasi::put64(f,288,args);
            wwasi::put64(f,320,args);
            wwasi::put64(f,328,args+16);
            wwasi::put64(f,offset,if wide { reply.control as! u64 } else { (reply.control as! u32) as u64 });
            wwasi::put64(f,offset+8,host.pending.len as u64);
            let rc = wwasi::native_call(frames,begin,end,s,memories,code.exports[meta.export_slots[reserve]],
                target,wrt::HOST_GOOSE,trace,get_fibers) { kind,nested =>
                failure("nested import during native reserve")
            };
            for j in parked.len { frames[begin+248+j] = parked[j]; }
            if rc != 0 { return failure("native reserve trapped"); }
            let result = binary::u64le(frames,begin+offset+16);
            let dest = if wide { address(result as! i64) } else { (result as! u32) as i64 };
            err = write(s,dest,host.pending);
            host.pending.clear();
        }
        if wtype::err_is_ok(err) { err = deliver(s,binding,reply); }
        return err;
    }
    host.recording = true;
    ready = clock_ns();
    for ex,i in m.exports {
        if wdec::mod_slice(m,ex.name) != "_start" { continue; }
        let status = wwasi::native_call(frames,begin,end,s,memories,code.exports[meta.export_slots[i]],
            code.defs[ex.index-m.imported_funcs],wrt::HOST_GOOSE,trace,get_fibers,callback);
        return status == 0 || s.wasi_exited;
    }
    return false;
}

// Try streaming header decode + section validate + parallel 1-pass fast Store
// compilation directly from raw Wasm bytes. Fall back cleanly to full decoded
// validation/compilation for uncommon opcodes, validation errors, or non-eligible shapes.
fn compile_guest(eng: wrt::Engine&, raw: const u8[:], img: NativeImage&) -> i64, wtype::Error, bool {
    let native = wwasi::native_store_cpu() >= 0;
    if native {
        let ed = wdec::decode_module_opt(raw, eng.config.features, eng.config.limits, eng.pool, true);
        if !wtype::err_is_ok(ed) { return -1, ed, false; }
        eng.pool.bytes.append(raw);
        var vst = wval::ValState {};
        let ev = wval::validate_module_sections(eng.pool, eng.config.features, raw, vst, eng.config.limits);
        if !wtype::err_is_ok(ev) { return -1, ev, false; }
        let ec = wrt::intern_module_types(eng, eng.pool);
        if !wtype::err_is_ok(ec) { return -1, ec, false; }
        if wfast::fast_store_compile(
            raw,
            eng.pool,
            eng.config.limits,
            eng.canonical_ids,
            eng.canonical_parents.len as u32,
            img.buf,
            img.rx,
            img.end,
            img.entry,
            img.meta_bytes,
            img.first_off,
            img.last_off,
            img.init_off,
            img.def_offs,
            img.host_offs,
            img.export_offs,
        ) {
            img.fast = true;
            eng.modules.push(wrt::module_entry(eng.pool));
            return 0, wtype::err_ok(), true;
        }
        reset_engine(eng);
    }
    let mid,err,stage = wrt::engine_compile_single_stage(eng,raw,native,false);
    if native && stage == wrt::CompileStage.Validate {
        let fallback,problem,_ = wrt::validate_single(eng,false,false,false);
        return fallback,problem,false;
    }
    return mid,err,native && wtype::err_is_ok(err) && eligible(eng.pool);
}

fn run_native(eng: wrt::Engine&, s: wrt::Store&, host: Host&, raw: const u8[:],
              img: const NativeImage&, compiled: i64&, ready: i64&) -> bool {
    var memories: wwasi::NativeMemory[>..] = [];
    var ok = false;
    if img.fast {
        var desc: u8[96] = [0; 96];
        let base = wwasi::native_store_image(img.buf, desc, img.rx, img.end, img.entry);
        if base > 0 {
            var m = wdec::Module {};
            var meta = waot::StoreMeta {};
            var code = waot::StoreCode {};
            if waot::decode_store_metadata(img.meta_bytes, m, meta) {
                let code_base = (base as u64) + (img.rx as u64);
                code.first = code_base + (img.first_off as u64);
                code.last = code_base + (img.last_off as u64);
                code.init = code_base + (img.init_off as u64);
                for off in img.def_offs { code.defs.push(code_base + (off as u64)); }
                for off in img.host_offs { code.hosts.push(code_base + (off as u64)); }
                for off in img.export_offs { code.exports.push(code_base + (off as u64)); }
                ok = start_image(eng, s, host, m, meta, code, memories, ready);
            }
            if s.mems.len != 0 { s.mems[0].view_base = 0; }
            wwasi::release_memories(memories);
            let _ = wwasi::native_store_release(base, img.buf.len);
        }
    } else {
        var image: u8[>..] = [];
        var error: u8[>..] = [];
        if wwasi::runner_module(eng,raw,waot::StoreProfile {},image,error) != waot::CompileOutcome.Compiled { return false; }
        compiled = clock_ns();
        // Only the in-process compiler's own image reaches the native mapper.
        var elf = waot::StoreElf {};
        if !waot::store_elf(image,elf,false) { return false; }
        var desc: u8[96] = [0;96];
        let base = wwasi::map_store_image(image,elf,desc);
        if base <= 0 { return false; }
        var m = wdec::Module {};
        var meta = waot::StoreMeta {};
        var code = waot::StoreCode {};
        if waot::store_descriptor(image,elf,base as u64,desc,m,meta,code) {
            ok = start_image(eng,s,host,m,meta,code,memories,ready);
        }
        if s.mems.len != 0 { s.mems[0].view_base = 0; }
        wwasi::release_memories(memories);
        let _ = wwasi::native_store_release(base,wwasi::store_mapping_length(image.len,elf));
    }
    if !ok {
        host.recording = false;
        host.token_at = 0;
        host.pending.clear();
        host.stderr.clear();
        // Only the imports have been linked. Leave those intact for the
        // interpreter and discard the private image's memory and operands.
        s.mems.clear();
        s.fast_mem0.clear();
        s.total_mem_bytes = 0;
        s.wasi_memory = -1;
        s.stack.clear();
        host.failure.clear();
        host.skip_output = host.output_count;
        if img.fast {
            reset_engine(eng);
            let _, _ = wrt::engine_compile_single(eng, raw);
        }
    }
    return ok;
}
