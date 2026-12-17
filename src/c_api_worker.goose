// Private dd worker library. Keep this constructor out of the public C ABI.
import wasi.store_collect;
import c_api.instances;
import c_api.errors;
import c_api.handles;
import c_api.modules;
import c_api.snapshot;
import c_api.native;

// One dedicated, unpooled Store per guest. The caller owns the Store on
// this thread and may send epoch ticks from another thread.
export fn wtime_worker_store_new(eng: u64, limit: u64, err: u64) -> u64 {
    if eng == 0 { return wcapi::fail(err,"null wtime_engine_t handle"); }
    if wcapi::load(eng+wcapi::POOL) != 0 { return wcapi::fail(err,"keyed workers cannot use pooled memories"); }
    if wcapi::worker_pku() != 1 { return wcapi::fail(err,"worker protection keys unavailable"); }
    let previous = wcapi::worker_mask();
    let key = wcapi::worker_allocate(0,0);
    if key < 1 || key > 15 { return wcapi::fail(err,"failed to allocate worker protection key"); }
    let s = wcapi::wtime_store_new(eng,err);
    if s == 0 {
        wcapi::worker_set_mask(previous);
        let _ = wcapi::worker_free(key as u64);
        return 0;
    }
    wcapi::save(s+wcapi::WORKER_KEY,key as u64);
    wcapi::save(s+wcapi::WORKER_BYTES,limit);
    wcapi::save(s+wcapi::WORKER_PREVIOUS,previous);
    return s;
}

fn main() {}
