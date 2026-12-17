namespace waot;

import std;
import binary;
import types.types;
import runtime.digest;
import aot.x64_asm;
import aot.store_object;
import aot.store_outline;
import aot.store_dwarf;

// Hot block numbers are indices in the original reachable reverse
// postorder. The input slices are borrowed only during compilation.
struct NativeStartupFunction {
    defined_ordinal: u32,
    block_count: u32,
    hot_blocks: const u32[:],
}

struct NativeStartupPlan {
    wasm_sha256: const u8[:],
    functions: const NativeStartupFunction[:],
    metadata_adjacent: bool,
}

// Half-open ELF file offsets. Empty cold and local_rodata spans mean
// absent. The blocks span indexes NativeStartupLayout.blocks.
struct NativeStartupFunctionRange {
    defined_ordinal: u32 = 0,
    entry: wtype::Span = wtype::Span {},
    cold: wtype::Span = wtype::Span {},
    local_rodata: wtype::Span = wtype::Span {},
    blocks: wtype::Span = wtype::Span {},
}

root struct NativeStartupLayout {
    functions: NativeStartupFunctionRange[>..] = [],
    blocks: wtype::Span[>..] = [],
    store_metadata: wtype::Span = wtype::Span {},
}

// Borrowed for a single build, never retained by an incremental session.
struct StorePlacement {
    layout: NativeStartupLayout&? = null,
    startup: const NativeStartupPlan&? = null,
    outline: const NativeOutlinePlan&? = null,
}

fn check_startup(plan: const NativeStartupPlan&, raw: const u8[:], count: i64, error: u8[>..]&) -> bool {
    var hash: u8[>..] = [];
    wrt::sha256(raw,hash);
    if hash != plan.wasm_sha256 {
        error.append("startup layout profile identifies a different Wasm module");
        return false;
    }
    var prev: i64 = -1;
    var total: i64 = 0;
    for f in plan.functions {
        total += f.hot_blocks.len;
        if total > 4194304 { error.append("too many startup block hints"); return false; }
        var valid = f.defined_ordinal > prev && f.block_count > 0 && f.hot_blocks.len > 0 && f.hot_blocks[0] == 0;
        var last: i64 = -1;
        for i in f.hot_blocks {
            if i <= last || i >= f.block_count { valid = false; }
            last = i;
        }
        if !valid {
            format(error,"invalid startup block indices or ordinal in definition ",f.defined_ordinal);
            return false;
        }
        prev = f.defined_ordinal;
    }
    if prev >= count { error.append("startup layout references a missing definition"); return false; }
    return true;
}

// Until the definition is complete each kind-5 fixup names the LEA
// displacement in the body. The incremental cache also uses that form.
// Assign the actual slot here, once per build, including on cache hits.
fn store_local_tables(a: X64Asm&, first: i64) -> wtype::Span {
    let end = a.fixups.len;
    var span = wtype::Span {};
    var prev: i64 = -1;
    for i in first..end {
        let fx = a.fixups[i];
        if fx.kind != 5 { continue; }
        if prev < 0 {
            while (a.rodata.len&3) != 0 { a.rodata.push(0); }
            span.start = (STORE_RO as i64)+a.rodata.len;
        }
        if prev != fx.pos {
            a.fixups.push(X64Fixup { fx.pos,a.rodata.len,2 });
            prev = fx.pos;
        }
        a.fixups[i].pos = a.rodata.len;
        binary::write_u32le(a.rodata,0);
    }
    if prev >= 0 { span.end = (STORE_RO as i64)+a.rodata.len; }
    return span;
}

fn region_index(regions: const X64Region[:], pc: i64) -> i64 {
    var lo: i64 = 0;
    var hi = regions.len;
    while lo+1 < hi {
        let mid = (lo+hi)/2;
        if regions[mid].start <= pc { lo = mid; }
        else { hi = mid; }
    }
    return lo;
}

// Derive edges from the same label references that will be relocated.
// Include table targets and exception transfers. Exclude out-of-function
// calls, traps and stubs. Walk iteratively to bound host stack usage.
fn startup_definition(a: X64Asm&, layout: NativeStartupLayout&, ordinal: i64, first: i64, fixes: i64) {
    let n = a.regions.len-first;
    let base = a.regions[first].start;
    let slot = layout.blocks.len;
    var edges: i64[>..] = [];
    var cursors: i64[>..] = [];
    var j = fixes;
    for i in n {
        let next = if i+1 < n { a.regions[first+i+1].start } else { a.code.len };
        cursors.push(edges.len);
        if i+1 < n && a.regions[first+i].falls_through { edges.push(i+1); }
        while j < a.fixups.len && a.fixups[j].pos < next {
            let fx = a.fixups[j];
            j += 1;
            if fx.kind != 0 && fx.kind != 5 { continue; }
            let target = a.labels[fx.label];
            if target >= base && target < a.code.len {
                edges.push(region_index(a.regions[first..],target));
            }
        }
        edges.push(-1);
    }
    var work: i64[>..<] = [];
    var post: i64[>..] = [];
    var seen: u8[>..] = [];
    seen.resize(n,0);
    work.push(0);
    seen[0] = 1;
    while work.len > 0 {
        let i = work[work.len-1];
        let to = edges[cursors[i]];
        if to < 0 { post.push(work.pop()); continue; }
        cursors[i] += 1;
        if seen[to] == 0 { seen[to] = 1; work.push(to); }
    }
    for i in post.len {
        a.regions[first+post[post.len-i-1]].slot = slot+i;
        layout.blocks.push(wtype::Span {});
    }
    layout.functions[ordinal] = NativeStartupFunctionRange {
        defined_ordinal: ordinal as u32, blocks: wtype::Span { slot,slot+post.len }, ..
    };
}

fn startup_select(a: X64Asm&, layout: const NativeStartupLayout&, plan: const NativeStartupPlan&,
                  error: u8[>..]&) -> bool {
    var selected: u8[>..] = [];
    var hot: u8[>..] = [];
    selected.resize(layout.functions.len,0);
    hot.resize(layout.blocks.len,0);
    for f in plan.functions {
        let span = layout.functions[f.defined_ordinal].blocks;
        if span.end-span.start != f.block_count {
            format(error,"startup layout block count mismatch for definition ",f.defined_ordinal);
            return false;
        }
        selected[f.defined_ordinal] = 1;
        for i in f.hot_blocks { hot[span.start+i] = 1; }
    }
    for r,i in a.regions {
        if selected[r.ordinal] != 0 { a.regions[i].hot = r.slot >= 0 && hot[r.slot] != 0; }
    }
    return true;
}

fn startup_pc(regions: const X64Region[:], pc: i64) -> i64 {
    let r = regions[region_index(regions,pc)];
    return r.dest+(pc-r.start);
}

// Move whole regions with their internal short branches intact. When a
// fallthrough becomes non-contiguous, materialize it as a near jump.
// Return PCs belong to the region containing the call, even at its end.
fn startup_place(a: X64Asm&, layout: NativeStartupLayout&, first_label: i64) {
    let n = a.regions.len;
    if n == 0 { return; }
    var order: i64[>..] = [];
    var pc: i64 = 0;
    var maps: i64 = 0;
    for r,i in a.regions {
        while maps < a.safepoints.len && binary::u32le(a.safepoints,maps) <= r.start { maps += 16; }
        a.regions[i].maps = maps;
        if r.hot { order.push(i); }
    }
    for r,i in a.regions { if !r.hot { order.push(i); } }
    a.regions.push(X64Region { start: a.code.len, ordinal: -1, maps: a.safepoints.len, .. });
    for i,k in order {
        let r = a.regions[i];
        let next = a.regions[i+1];
        a.regions[i].dest = pc;
        let start = pc;
        pc += next.start-r.start;
        if r.falls_through && next.ordinal == r.ordinal && (k+1 == n || order[k+1] != i+1) { pc += 5; }
        if r.slot >= 0 { layout.blocks[r.slot] = wtype::Span { start,pc }; }
        var span = if r.hot { layout.functions[r.ordinal].entry } else { layout.functions[r.ordinal].cold };
        if span.end == 0 { span.start = start; }
        span.end = pc;
        if r.hot { layout.functions[r.ordinal].entry = span; }
        else { layout.functions[r.ordinal].cold = span; }
    }
    if !a.splitting { return; }
    var code: u8[>..] = [];
    var moved: u8[>..] = [];
    for i,k in order {
        let r = a.regions[i];
        let next = a.regions[i+1];
        code.append(a.code[r.start..next.start]);
        if r.falls_through && next.ordinal == r.ordinal && (k+1 == n || order[k+1] != i+1) {
            code.push(0xe9);
            binary::write_i32le(code,(next.dest-code.len-4) as i32);
        }
        var p = r.maps;
        while p < next.maps {
            let ret = r.dest+((binary::u32le(a.safepoints,p) as i64)-r.start);
            binary::write_u32le(moved,ret as u32);
            moved.append(a.safepoints[p+4..p+16]);
            p += 16;
        }
    }
    for pos,i in a.labels {
        if pos >= 0 && pos < a.code.len && i != first_label { a.labels[i] = startup_pc(a.regions,pos); }
    }
    for fx,i in a.fixups {
        if fx.kind != 5 { a.fixups[i].pos = startup_pc(a.regions,fx.pos); }
    }
    a.code.clear();
    a.code.append(code);
    a.safepoints.clear();
    a.safepoints.append(moved);
}

fn startup_file_offsets(layout: NativeStartupLayout&, code: i64, metadata: i64, length: i64) {
    let start = (STORE_RO as i64)+metadata;
    layout.store_metadata = wtype::Span { start,start+length };
    for f,i in layout.functions {
        layout.functions[i].entry = wtype::Span { f.entry.start+code,f.entry.end+code };
        if f.cold.end != 0 { layout.functions[i].cold = wtype::Span { f.cold.start+code,f.cold.end+code }; }
    }
    for b,i in layout.blocks { layout.blocks[i] = wtype::Span { b.start+code,b.end+code }; }
}

// The bridge and prologue always remain in the entry fragment. The
// epilogue is last in whichever fragment contains it. Stop that frame
// at the epilogue and cover the other fragment to its physical end.
fn startup_debug(a: const X64Asm&, layout: const NativeStartupLayout&, defs: DebugDefinition[>..]&, imports: u32) {
    let count = defs.len;
    for i in count {
        let f = defs[i];
        let ranges = layout.functions[f.index-imports];
        let hot = ranges.entry;
        let cold = ranges.cold;
        let delta = hot.start-f.entry;
        let ep = startup_pc(a.regions,f.epilogue);
        let push = if f.push < 0 { -1 } else { f.push+delta };
        defs[i] = DebugDefinition { hot.start,f.save+delta,f.body+delta,push,
            if ep < hot.end { ep } else { hot.end },hot.end,f.index,f.line };
        if cold.end == 0 { continue; }
        let limit = if ep >= cold.start { ep } else { cold.end };
        let frame = if f.push < 0 { -1 } else { DWARF_INHERIT_RBP };
        defs.push(DebugDefinition { cold.start,-1,cold.start,frame,limit,cold.end,f.index,f.line });
    }
}
