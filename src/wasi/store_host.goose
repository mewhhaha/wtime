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
import wasi.store_target;
import wasi.command_threads;
import runtime.module_workers;
import runtime.view_io;
import types.features;
import wasi.preview1;
import wasi.preview1_files;
import wasi.store_machine;
import wasi.store_cont;
import wasi.store_collect;

// ABI 5 records the outstanding exception on StoreState. Format it
// before releasing the owning slab. An exception has no trap backtrace.
fn append_command_failure(error: u8[>..]&, status: i64, frame: const u8[:]) {
    if status == 255 { append_native_exception(error,binary::u64le(frame,128)); }
    else { error.append(native_trap(status)); }
}

fn native_start(m: const wdec::Module&, meta: const waot::StoreMeta&, code: const waot::StoreCode&,
    files: Preview1Files&, s: wrt::Store&, memories: NativeMemory[>..]&, fibers: FiberStore&, storage: u8[>..]&, limits: wrt::ExecutionLimits, error: u8[>..]&, interrupt: u64, lane: CommandLane, children: i64[>..]&, started: bool&, heap: i64) -> i32 {
    if meta.ctx_bytes > 67108864 { error.append("invalid native Store context size"); return 1; }
    let bounds = native_bounds(m,meta);
    storage.resize(bounds.size+15,0);
    let begin = native_frame_padding(storage);
    let frame = storage[begin..begin+bounds.size];
    if !native_layout(m,meta,code,s,0,frame,error,0,[],false,0,heap) { return 1; }
    if !fiber_link(fibers,m,meta,code,binary::u64le(frame,304)) { error.append("invalid continuation signature"); return 1; }
    var indices: u32[>..] = [];
    if lane.group != 0 { put64(frame,432,(lane.group+16) as u64); }
    if !bind_command_memories(m,meta,lane,s,memories,indices) {
        error.append("cannot bind shared memory import");
        return 1;
    }
    // A one-shot command owns this mapping until native_instance returns.
    // Stay within the existing mirrored memory cap even on memory.grow.
    var direct = false;
    if lane.group == 0 && indices.len == 0 && m.memories.len == 1 && s.mems.len == 0 &&
       !meta.gc && !meta.continuations && s.private_key == 0 && wrt::view_io(15,0,0,0) > 0 {
        let mt = m.memories[0];
        direct = !mt.shared && mt.index_type == wtype::IndexType.I32 && mt.page_size_log2 == 16 &&
                 mt.limits.has_max && mt.limits.max <= (STORE_MIRROR_MAX>>16);
    }
    let invalid = map_memories(m,meta,s,frame,begin,bounds,memories,indices,null,direct);
    if invalid.len != 0 { error.append(invalid); return 1; }
    if direct { s.mems[0].view_base = memories[0].base; }
    for ex in m.exports {
        if ex.kind == wtype::ExternalKind.Memory && wdec::mod_slice(m,ex.name) == "memory" {
            s.wasi_memory = indices[ex.index];
        }
    }
    if interrupt != 0 {
        // A CLI epoch timer interrupts Wasm at a poll point. A parked
        // wait still needs a notification, timeout or Store interrupt.
        if limits.timeout_ns >= 0 { put64(frame,504,binary::u64le(frame,CTX+216)); }
        put64(frame,CTX+216,interrupt);
    }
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
    var callers = NativeCallers {};
    var trace = NativeTrace { layouts,tags,fields,roots,images,maps,pins,null,&callers };
    if meta.gc { trace_register(trace,m,meta,code,meta.canon,begin,bounds.tables,bounds.elements); }
    else if s.native_signal_recovery || meta.continuations {
        maps.append(code.maps);
        images.push(TraceImage { code.first,code.last,0,maps.len,begin });
    }
    fn get_fibers() -> FiberStore { return fibers; }
    let init = native_call(storage,begin,begin+bounds.size,s,memories,code.init,0,wrt::HOST_WASI,trace,get_fibers) { k,id =>
        command_dispatch(lane,limits,files,s,children,k,id)
    };
    if s.wasi_exited { error.clear(); return s.wasi_exit_code; }
    if init != 0 { append_command_failure(error,init,frame); return 1; }
    error.clear();
    error.append(if lane.preview1_only { "guest execution failed: " } else { "WASI Preview 1 execution failed: " });
    let child = lane.tid != 0;
    let name = if child { "wasi_thread_start" } else { "_start" };
    for ex, i in m.exports {
        if ex.kind != wtype::ExternalKind.Func || wdec::mod_slice(m,ex.name) != name { continue; }
        let ty = m.subtypes[meta.func_types[ex.index]];
        let slot = meta.export_slots[i];
        let sig = meta.export_sigs[slot];
        if ty.len1 != (if child { 2 } else { 0 }) || ty.len2 != 0 {
            error.append("typed function arity mismatch");
            return 1;
        }
        if ex.index < m.imported_funcs || sig.params.end-sig.params.start != ty.len1 || sig.results.start != sig.results.end {
            error.append("incompatible _start signature");
            return 1;
        }
        let func = code.defs[ex.index-m.imported_funcs];
        if child {
            let at = bounds.floor-16;
            let args = binary::u64le(frame,CTX+144)+(at as u64);
            put64(frame,at,lane.tid);
            put64(frame,at+8,lane.argument);
            put64(frame,320,args);
            put64(frame,328,args+16);
            started = true;
            let _ = wrt::view_atomic(lane.pending,0,8,1,1,0);
        }
        callers.len = 0;
        let status = native_call(storage,begin,begin+bounds.size,s,memories,code.exports[slot],func,wrt::HOST_WASI,trace,get_fibers) { k,id =>
            command_dispatch(lane,limits,files,s,children,k,id)
        };
        if child && !s.wasi_exited && status != 0 {
            error.clear();
            format(error,"WASI thread ",lane.tid," trapped: ");
            append_command_failure(error,status,frame);
            return 1;
        }
        if s.wasi_exited { error.clear(); return s.wasi_exit_code; }
        if status == 0 { error.clear(); return 0; }
        append_command_failure(error,status,frame);
        if status != 255 && meta.continuations && callers.len > 0 {
            error.append("\nwasm backtrace:\n");
            for pc,i in callers.addresses[..callers.len] {
                var best: u64 = 0;
                var index: u32 = 0;
                for addr,j in code.defs {
                    if addr <= pc && addr > best {
                        best = addr;
                        index = m.imported_funcs+(j as u32);
                    }
                }
                format(error,"    ",i,": module[1]+0x");
                store_hex(error,pc-code.first);
                if best != 0 {
                    format(error," - func[",index,"]");
                    for symbol in m.exports {
                        if symbol.kind == wtype::ExternalKind.Func && symbol.index == index {
                            format(error," \x60",wdec::mod_slice(m,symbol.name),"\x60");
                            break;
                        }
                    }
                    error.append("+0x");
                    store_hex(error,pc-best);
                }
                error.push(10);
            }
        } else if status != 255 && func >= code.first {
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
    files: Preview1Files&, s: wrt::Store&, limits: wrt::ExecutionLimits, error: u8[>..]&, interrupt: u64 = 0, lane: CommandLane = CommandLane {}) -> i32 {
    error.clear();
    error.append(if lane.preview1_only { "failed to instantiate module: " } else { "failed to instantiate core module: " });
    if m.imported_funcs+(if lane.group != 0 { m.imported_memories } else { 0 }) != m.imports.len || !native_tables_supported(m,meta,false,false,true) ||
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
    var fibers = FiberStore { types,tags,offsets,stacks,handles,free_head,bound,pool,frame_offsets,null };
    var children: i64[>..] = [];
    var started = lane.tid == 0;
    let heap = if meta.gc { take_native_heap(null) } else { 0 };
    let status = native_start(m,meta,code,files,s,memories,fibers,frame,limits,error,interrupt,lane,children,started,heap);
    if lane.group != 0 {
        // A child failing before publication is a rejected spawn. Once
        // live, its trap or proc_exit terminates even a blocked parent.
        if started && (s.wasi_exited || error.len != 0) {
            if error.len != 0 {
                write_stderr("wtime-run: "); write_stderr(error); write_stderr("\n");
            }
            let _ = wrt::view_io(23,0,0,status);
        }
        if started && lane.tid != 0 { release_command_id(lane.group,lane.tid); }
        join_children(children,true);
    }
    release_fibers(fibers);
    if frame.len >= CTX { release_exceptions(frame[native_frame_padding(frame)..]); }
    if heap > 0 { release_native_heap(null,heap); }
    if lane.group == 0 && memories.len == 1 && s.mems[0].view_base == memories[0].base {
        s.mems[0].view_base = 0;
    }
    release_memories(memories);
    return status;
}

// Only the CLI's explicit --allow-precompiled path may enter this function.
// An image executes native code with the full privileges of the runner.
fn run_trusted_core(eng: wrt::Engine&, lane: CommandLane, path: const u8[:], data: const u8[:], files: Preview1Files&, s: wrt::Store&,
    limits: wrt::ExecutionLimits, spectre: bool, error: u8[>..]&) -> i32 {
    format(error,"failed to deserialize precompiled module \x60",path,"\x60: ");
    var version: u8[>..] = [];
    waot::store_version(waot::StoreProfile { fuel: limits.has_fuel,epoch: limits.timeout_ns >= 0,spectre: spectre, .. },version,false,[],STORE_TARGET);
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
    return run_core_image(eng,lane,data[image.start..image.start+image.length],files,s,limits,error);
}

// Called only with the compiler's own image or an explicitly trusted
// artifact after checking its envelope, host ISA and configuration.
fn run_core_image(eng: wrt::Engine&, request: CommandLane, raw: const u8[:], files: Preview1Files&, s: wrt::Store&, limits: wrt::ExecutionLimits,
    error: u8[>..]&) -> i32 {
    let arm = waot::store_arch(STORE_TARGET) == "aarch64";
    var elf = waot::StoreElf {};
    if !waot::store_elf(raw,elf,arm) { error.append("invalid native Store ELF"); return 1; }
    var desc: u8[96] = [0;96];
    let base = map_store_image(raw,elf,desc);
    let mapped_len = store_mapping_length(raw.len,elf);
    if base <= 0 { error.append("failed to map native Store ELF"); return 1; }
    var m = wdec::Module {};
    var meta = waot::StoreMeta {};
    var code = waot::StoreCode {};
    var status: i32 = 1;
    if waot::store_descriptor(raw,elf,base as u64,desc,m,meta,code) {
        let problem = wrt::check_pool_module(eng.pool_limits,m,meta.ctx_bytes);
        if problem.len != 0 {
            error.append(problem);
            let _ = native_store_release(base,mapped_len);
            return 1;
        }
        var lane = request;
        var group: u8[>..] = [];
        var image: u8[>..] = [];
        var descriptors: u8[>..] = [];
        var spawn = false;
        for imp in m.imports {
            if wdec::mod_slice(m,imp.module_span) == "wasi" && wdec::mod_slice(m,imp.name_span) == "thread-spawn" { spawn = true; }
        }
        if !lane.preview1_only && lane.tid == 0 && (spawn || m.imported_memories != 0) && m.imported_memories <= 65 {
            group.resize(COMMAND_HEADER+8*m.imported_memories,0);
            lane.group = native_store_frame(group);
            if spawn {
                p1_init(files);
                descriptors.resize(COMMAND_FILES_SIZE,0);
                lane.descriptors = native_store_frame(descriptors);
                image.append(raw);
                lane.image = native_store_frame(image);
                lane.length = image.len;
            }
        }
        if lane.group < 0 || lane.image < 0 {
            error.append("cannot create native command group");
        } else if lane.tid == 0 && spawn && (lane.descriptors <= 0 || !publish_files(lane.descriptors,files)) {
            error.append("cannot initialize WASI descriptors");
        } else if thread_imports(eng,s,m,meta,lane,error) {
            status = native_instance(m,meta,code,files,s,limits,error,limits.interrupt_word,lane);
            if lane.tid == 0 && lane.descriptors > 0 && !read_files(lane.descriptors,files) {
                files.table.clear();
                error.append("cannot recover WASI descriptors");
                status = 1;
            }
        }
        if lane.tid == 0 && lane.group > 0 { release_group(lane.group,m.imported_memories); }
    } else { error.append("invalid native Store descriptor"); }
    let _ = native_store_release(base,mapped_len);
    return status;
}

// Only the private Linux launcher starts these workers. Each receives a
// separate Wasm address space and initializes an independent native Store.
fn command_worker() -> bool {
    if wrt::view_io(13,0,1,0) != COMMAND_JOB { return false; }
    var files = Preview1Files {};
    let result = run_child(files);
    let _ = wrt::view_io(13,0,5,result);
    return true;
}

fn run_child(files: Preview1Files&) -> i64 {
    var packet: u8[>..] = [];
    let address = wrt::view_io(13,0,3,0);
    if !copy_command_input(packet,address,wrt::view_io(13,0,2,0)) { return -1; }
    var pos: i64 = 8;
    var requests: CommandRequest[>..] = [];
    if !wrt::worker_array(packet,pos,requests) || requests.len != 1 { return -1; }
    var lane = requests[0].lane;
    lane.pending = address;
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let e = wrt::engine_init(eng,wtype::config_all_phase3());
    if !wtype::err_is_ok(e) { return -1; }
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    if !command_context(packet,pos,s,files) || pos != packet.len { return -1; }
    let hosts = wasi_register_imports(eng,s);
    if !wtype::err_is_ok(hosts) { return -1; }
    var image: u8[>..] = [];
    if !copy_command_input(image,lane.image,lane.length) { return -1; }
    var error: u8[>..] = [];
    return run_core_image(eng,lane,image,files,s,requests[0].limits,error);
}
