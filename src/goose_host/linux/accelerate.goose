namespace wgoose;

import std;
import wasi.store_machine;
import wasi.store_cont;
import wasi.store_collect;
import wasi.native;
import wasi.runner_compile;
import types.types;
import types.error;
import validate.validator;
import decode.module;
import runtime.store;
import goose_host.host;
import aot.serialized;
import aot.store_metadata;
import aot.store_elf;


// Only deterministic, isolated programs can restart in the interpreter
// to recover an exact trap offset. No input, clocks, files, shared state,
// or imports that call back into a guest are allowed on this path.
fn eligible(m: const wdec::Module&) -> bool {
    if m.has_start || m.memories.len != 1 || m.memories[0].shared ||
        m.memories[0].index_type != wtype::IndexType.I32 || m.memories[0].page_size_log2 != 16 ||
        !m.memories[0].limits.has_max || m.memories[0].limits.max > 65536 ||
        m.tags.len != 0 { return false; }
    for imp in m.imports {
        if imp.kind != wdec::ImportKindTag.Func || wdec::mod_slice(m,imp.module_span) != "goose" { return false; }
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
    ready = clock_ns();
    for ex,i in m.exports {
        if wdec::mod_slice(m,ex.name) != "_start" { continue; }
        let status = wwasi::native_call(frames,begin,end,s,memories,code.exports[meta.export_slots[i]],
            code.defs[ex.index-m.imported_funcs],wrt::HOST_GOOSE,trace,get_fibers) { k,id =>
            goose_dispatch(eng,s,host,id)
        };
        return status == 0 || s.wasi_exited;
    }
    return false;
}

fn run_native(eng: wrt::Engine&, s: wrt::Store&, host: Host&, raw: const u8[:],
              compiled: i64&, ready: i64&) -> bool {
    if wwasi::native_store_cpu() < 0 || !eligible(eng.pool) { return false; }
    // Only the native candidate needs vector widths and frame metadata.
    // Codegen limits must not reject an otherwise valid interpreted guest.
    let checked = wval::validate_for_codegen(eng.pool,eng.config.features,eng.config.limits);
    if !wtype::err_is_ok(checked) { return false; }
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
    var memories: wwasi::NativeMemory[>..] = [];
    var ok = false;
    if waot::store_descriptor(image,elf,base as u64,desc,m,meta,code) {
        ok = start_image(eng,s,host,m,meta,code,memories,ready);
    }
    if s.mems.len != 0 { s.mems[0].view_base = 0; }
    wwasi::release_memories(memories);
    let _ = wwasi::native_store_release(base,wwasi::store_mapping_length(image.len,elf));
    if !ok {
        // Only the imports have been linked. Leave those intact for the
        // interpreter and discard the private image's memory and operands.
        s.mems.clear();
        s.fast_mem0.clear();
        s.total_mem_bytes = 0;
        s.wasi_memory = -1;
        s.stack.clear();
        host.failure.clear();
        host.skip_output = host.output_count;
    }
    return ok;
}
