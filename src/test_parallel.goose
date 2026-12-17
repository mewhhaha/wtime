import std;
import os;
import binary;
import types.parallel;
import types.parallel_io;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("ordered map: ",label); exit(1); }
}

fn double(input: const u8[:], index: i64, seen: u64&) -> u64 {
    seen += 1;
    let value = binary::u32le(input,index*4);
    // Keep an independent sequence number for each thread.
    let tid = wtype::map_control(15,0,0,0) as u64;
    return (tid << 32) | (seen << 16) | (value*2);
}

fn worker(work: wtype::OrderedWork, input: const u8[:], tag: i64) -> bool {
    if tag != 1 || input.len != work.count*4 { return false; }
    var seen: u64 = 0;
    return wtype::map_lane(work) { i => double(input,i,seen) };
}

fn main() {
    if wtype::dispatch_ordered_worker(worker) { return; }
    var bytes: u8[>..] = [];
    for i in 10000 {
        bytes.push(i as! u8);
        bytes.push((i>>8) as u8);
        bytes.push(0);
        bytes.push(0);
    }
    var out: u64[>..] = [];
    let counts: i64[4] = [1,2,3,8];
    for threads in counts {
        var seen: u64 = 0;
        let ok = wtype::map_ordered(bytes,1,10000,threads,out) { i => double(bytes,i,seen) };
        check(ok && out.len == 10000,"result length");
        var tids: u64[>..] = [];
        var counters: u64[>..] = [];
        for result,i in out {
            check((result&65535) == (i as u64)*2,"input order");
            let tid = result >> 32;
            var slot: i64 = 0;
            while slot < tids.len && tids[slot] != tid { slot += 1; }
            if slot == tids.len { tids.push(tid); counters.push(0); }
            counters[slot] += 1;
            check(((result>>16)&65535) == counters[slot],"thread-local state");
        }
        check(tids.len <= threads,"thread count");
        print("ordered ",out.len," items across ",tids.len," of ",threads," threads");
    }
    let empty = wtype::map_ordered([],1,0,4,out) { i => i as u64 };
    check(empty && out.len == 0,"empty input");
    // The worker deliberately rejects the tag. A serial fallback would
    // succeed here, so this also proves the private linker ran a worker.
    let complete = wtype::map_ordered(bytes,2,10000,4,out) { i => i as u64 };
    check(!complete && out.len == 0,"discard results after a failed worker");
}
