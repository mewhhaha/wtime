namespace wcapi;

import std;
import wasi.pool;
import c_api.native;
import c_api.errors;
import c_api.layout;

// Engine handles own an immutable copy of the configuration. The first
// CONFIG_SIZE bytes use the same layout for both handles.
let FUEL: u64 = 0;
let EPOCH: u64 = 8;
let COMPILER: u64 = 16;
let ASYNC_STACK: u64 = 24;
let CONT_STACK: u64 = 32;
let HAS_CONT_STACK: u64 = 40;
let POOL: u64 = 48;
let POOL_LIMIT: u64 = 56;
let CACHE: u64 = 64;
let CONFIG_SIZE: u64 = 72;
let REFS: u64 = 72;


let STORE_ENGINE: u64 = 0;
let BALANCE: u64 = 8;
let DEADLINE: u64 = 16;
let HAS_DEADLINE: u64 = 24;
let INSTANCES: u64 = 32;
let HAS_POOL_SLOT: u64 = 40;
let WORKER_KEY: u64 = 48;
let WORKER_BYTES: u64 = 56;
let WORKER_PREVIOUS: u64 = 64;
let STORE_ID: u64 = 72;
let STORE_SIZE: u64 = 80;

// Entry into this library is serialized. Use a generation independent
// of the mapping address, including when a pooled Store is replaced.
var next_store_id: u64 = 1;

fn worker_ready(s: u64) -> bool {
    let key = load(s+WORKER_KEY);
    return key == 0 || (key <= 15 && (worker_mask() & (3 | ((3 as u64) << (2*key)))) == 0);
}

fn defaults(cfg: u64) {
    save(cfg+COMPILER,1);
    save(cfg+ASYNC_STACK,64*1024*1024);
}

export fn wtime_config_new() -> u64 {
    let c = alloc(CONFIG_SIZE);
    if c != 0 { defaults(c); }
    return c;
}

export fn wtime_config_delete(c: u64) {
    if c == 0 { return; }
    release(load(c+CACHE));
    release(c);
}

export fn wtime_config_consume_fuel(c: u64, enable: u32) {
    if c != 0 { save(c+FUEL,enable & 1); }
}

export fn wtime_config_epoch_interruption(c: u64, enable: u32) {
    if c != 0 { save(c+EPOCH,enable & 1); }
}

export fn wtime_config_enable_compiler(c: u64, enable: u32) {
    if c != 0 { save(c+COMPILER,enable & 1); }
}

export fn wtime_config_async_stack_size(c: u64, size: u64) {
    if c != 0 { save(c+ASYNC_STACK,size); }
}

export fn wtime_config_cont_stack_size(c: u64, size: u64) {
    if c != 0 {
        save(c+CONT_STACK,size);
        save(c+HAS_CONT_STACK,1);
    }
}

export fn wtime_config_pooling(c: u64, enable: u32, count: u32) {
    if c == 0 { return; }
    save(c+POOL,enable & 1);
    if (enable & 1) != 0 {
        save(c+POOL_LIMIT,if count == 0 { 1000 } else { count as u64 });
        save(c+ASYNC_STACK,2*1024*1024);
    }
}

export fn wtime_config_artifact_cache_dir(c: u64, ptr: u64) -> u64 {
    if c == 0 { return error("null wtime_config_t handle"); }
    var dir: u8[>..] = [];
    let err = read_string(ptr,"dir_utf8",dir);
    if err != 0 { return err; }
    if dir.len == 0 { return error("artifact_cache_dir path must not be empty"); }
    let copy = owned_string(dir);
    if copy == 0 { return error("failed to allocate cache directory"); }
    release(load(c+CACHE));
    save(c+CACHE,copy);
    return 0;
}

fn engine_pool(eng: u64) -> wwasi::SlotPool {
    var pool = wwasi::SlotPool {};
    if eng != 0 && load(eng+POOL) != 0 {
        pool.limit = load(eng+POOL_LIMIT) as i64;
        for i in pool.fds.len { pool.fds[i] = load(eng+POOL_FDS+(i as u64)*8) as i64; }
    }
    return pool;
}

fn reserve_slots(pool: wwasi::SlotPool, needs: wwasi::SlotRequest) -> u64 {
    let rc = wwasi::take_slots(pool,needs);
    if rc < 0 { return error("failed to reserve pooling resources"); }
    if rc > 0 { return error(str("maximum concurrent ",wwasi::slot_name(rc)," limit of ",pool.limit," reached")); }
    return 0;
}

export fn wtime_engine_new(c: u64, err: u64) -> u64 {
    if err != 0 { save(err,0); }
    let eng = alloc(ENGINE_SIZE);
    if eng == 0 { return fail(err,"failed to allocate engine"); }
    if c == 0 { defaults(eng); }
    else {
        for i in 0..(CACHE/8) {
            let at = (i as u64)*8;
            save(eng+at,load(c+at));
        }
        let path = load(c+CACHE);
        if path != 0 {
            var dir: u8[>..] = [];
            dir.resize(strlen(path) as i64,0);
            copy_in(path,dir);
            let copy = owned_string(dir);
            if copy == 0 { release(eng); return fail(err,"failed to allocate cache directory"); }
            save(eng+CACHE,copy);
        }
    }
    if load(eng+HAS_CONT_STACK) == 0 {
        let size = load(eng+ASYNC_STACK);
        save(eng+CONT_STACK,if size < 2097152 { size } else { 2097152 });
    }
    if load(eng+POOL) != 0 {
        let pool = wwasi::open_slot_pool(load(eng+POOL_LIMIT) as i64);
        if pool.limit == 0 {
            release(load(eng+CACHE));
            release(eng);
            return fail(err,"failed to create Engine pool");
        }
        for fd,i in pool.fds { save(eng+POOL_FDS+(i as u64)*8,fd as u64); }
    }
    save(eng+REFS,1);
    return eng;
}

fn engine_cache(eng: u64, dir: u8[>..]&) {
    let path = load(eng+CACHE);
    if path == 0 { return; }
    dir.resize(strlen(path) as i64,0);
    copy_in(path,dir);
}

fn retain_engine(eng: u64) {
    save(eng+REFS,load(eng+REFS)+1);
}

export fn wtime_engine_delete(eng: u64) {
    if eng == 0 { return; }
    let n = load(eng+REFS)-1;
    if n == 0 {
        if load(eng+POOL) != 0 { wwasi::close_slot_pool(engine_pool(eng)); }
        var node = load(eng+WARM_MEMORY);
        while node != 0 {
            let next = load(node);
            let _ = unmap(load(node+8),RESERVATION);
            release(node);
            node = next;
        }
        node = load(eng+WARM_STACKS);
        while node != 0 {
            let next = load(node);
            let _ = unmap(node,load(node+8));
            node = next;
        }
        release(load(eng+CACHE));
        release(eng);
    } else { save(eng+REFS,n); }
}

export fn wtime_store_new(eng: u64, err: u64) -> u64 {
    if err != 0 { save(err,0); }
    if eng == 0 { return fail(err,"null wtime_engine_t handle"); }
    if next_store_id == 0 { return fail(err,"Store identity limit exceeded"); }
    let s = alloc(STORE_SIZE);
    if s == 0 { return fail(err,"failed to allocate store"); }
    retain_engine(eng);
    save(s+STORE_ENGINE,eng);
    save(s+STORE_ID,next_store_id);
    next_store_id += 1;
    return s;
}

let NO_FUEL = "fuel consumption is not configured on this Store";

export fn wtime_store_set_fuel(s: u64, fuel: u64) -> u64 {
    if s == 0 { return error("null wtime_store_t handle"); }
    if load(load(s+STORE_ENGINE)+FUEL) == 0 { return error(NO_FUEL); }
    save(s+BALANCE,fuel);
    return 0;
}

export fn wtime_store_get_fuel(s: u64, out: u64) -> u64 {
    if s == 0 { return error("null wtime_store_t handle"); }
    if out == 0 { return error("null fuel_out pointer"); }
    if load(load(s+STORE_ENGINE)+FUEL) == 0 { return error(NO_FUEL); }
    save(out,load(s+BALANCE));
    return 0;
}

export fn wtime_store_set_epoch_deadline(s: u64, ticks: u64) -> u64 {
    if s == 0 { return error("null wtime_store_t handle"); }
    let eng = load(s+STORE_ENGINE);
    if load(eng+EPOCH) != 0 {
        let now = load(eng+TICKS);
        let max: u64 = 0xffffffffffffffff;
        save(s+DEADLINE,if ticks > max-now { max } else { now+ticks });
        save(s+HAS_DEADLINE,1);
    }
    return 0;
}
