namespace wwasi;

import types.error;
import types.types;
import decode.module;
import runtime.store;
import runtime.view_io;
import runtime.memory_views;
import wasi.preview1;
import wasi.preview1_files;
import wasi.command_threads;
import wasi.thread_group;
import wasi.native;

// Resolve the entry in the supplied compiled module. The embedding can
// compile several modules on the same Engine before registering imports.
fn register_wasi_threads(eng: wrt::Engine&, s: wrt::Store&, m: wrt::ModuleHandle) -> wtype::Error {
    if !wrt::module_handle_valid(eng,m) || eng.engine_id != s.engine_id {
        return wtype::err_new(wtype::ErrorKind.Host,"module or Store belongs to another engine");
    }
    let entry = eng.modules[m.index];
    for ex in eng.pool.exports[entry.exports_start..entry.exports_start+entry.exports_len] {
        if wrt::eng_mod_slice(eng,m.index,ex.name) != "wasi_thread_start" { continue; }
        if ex.kind != wtype::ExternalKind.Func {
            return wtype::err_new(wtype::ErrorKind.Link,"export 'wasi_thread_start' must be a function");
        }
        var index: u32 = 0;
        if ex.index >= entry.imported_funcs {
            index = eng.pool.functions[entry.functions_start+(ex.index-entry.imported_funcs) as i64];
        } else {
            var n: u32 = 0;
            for imp in eng.pool.imports[entry.imports_start..entry.imports_start+entry.imports_len] {
                if imp.kind != wdec::ImportKindTag.Func && imp.kind != wdec::ImportKindTag.ExactFunc { continue; }
                if n == ex.index { index = imp.type_idx; break; }
                n += 1;
            }
        }
        let ty = wrt::eng_subtype(eng,m.index,index);
        if ty.len1 != 2 || ty.len2 != 0 || eng.pool.val_types[ty.start1].kind != wtype::ValKind.I32 ||
            eng.pool.val_types[ty.start1+1].kind != wtype::ValKind.I32 {
            return wtype::err_new(wtype::ErrorKind.Link,"export 'wasi_thread_start' must have signature (i32, i32) -> ()");
        }
        let one: wtype::ValType[1] = [wtype::vt_i32()];
        return wrt::store_add_host_func(eng,s,"wasi","thread-spawn",wrt::HOST_WASI,WASI_THREAD_SPAWN,one,one);
    }
    return wtype::err_new(wtype::ErrorKind.Link,"wasi-threads module does not export function 'wasi_thread_start'");
}

// Only the owner closes OS handles. Workers reconstruct guest file
// numbers under the same descriptor lock used by the command runner.
fn with_thread_files<Run>(s: wrt::Store&, views: wrt::MemoryViews&, shared: wrt::ShareableMemory,
                          config: WasiThreadsConfig, files: Preview1Files&) -> wtype::Error {
    p1_init(files);
    var descriptors: u8[>..] = [];
    descriptors.resize(COMMAND_FILES_SIZE,0);
    let address = native_store_frame(descriptors);
    if address <= 0 || !publish_files(address,files) {
        return wtype::err_new(wtype::ErrorKind.Host,"cannot initialize WASI descriptors");
    }
    let names = if files.names.len == 0 { 0 } else { native_store_frame(files.names) };
    let err = with_wasi_threads(s,views,shared,config) { ctx =>
        group_write(ctx,376,address as u64);
        group_write(ctx,384,names as u64);
        group_write(ctx,392,files.names.len as u64);
        Run(ctx);
    };
    if !read_files(address,files) {
        files.table.clear();
        return wtype::err_new(wtype::ErrorKind.Host,"cannot reload WASI descriptors");
    }
    return err;
}

fn dispatch_thread_host(ctx: WasiThreadsCtx, files: Preview1Files&, s: wrt::Store&, kind: u32, op: u32) -> wtype::Error {
    if kind == wrt::HOST_WASI && op == WASI_THREAD_SPAWN {
        let arg = wtype::val_as_u32(s.stack.pop());
        s.stack.push(wtype::val_u32(spawn_thread(ctx,arg)));
        return wtype::err_ok();
    }
    let base = group_read(ctx,376) as i64;
    if base != 0 && files.names.len == 0 && group_read(ctx,392) != 0 {
        if !copy_command_input(files.names,group_read(ctx,384) as i64,group_read(ctx,392) as i64) {
            return wtype::err_new(wtype::ErrorKind.Host,"cannot load WASI preopen names");
        }
    }
    let e = dispatch_files(base,files,s,kind,op);
    if s.wasi_exited && ctx.child && worker_owner() == ctx.address {
        let slot = wrt::view_io(13,0,2,0);
        let tid = wrt::view_atomic(slot,16,8,0,0,0)>>32;
        thread_exit(ctx,tid as u32,s.wasi_exit_code as! u32);
    }
    return e;
}
