namespace wcomp;

import std;
import types.error;
import types.types;
import component.reader;
import component.sections;

// Validation summaries retain exactly the information needed across
// instantiation, aliases and re-exports. Zero is an unknown entry.
struct ValueInfo {
    flat: i64 = 0,
    pointer: bool = false,
    borrowed: bool = false,
}

struct StaticInfo {
    tag: u8 = 0,
    shape: i64 = 0,
    local_resource: bool = false,
    value: ValueInfo = ValueInfo {},
    result: ValueInfo = ValueInfo {},
    memory64: bool = false,
    callback: bool = false,
}

struct IndexSpace {
    start: i64 = 0,
    count: i64 = 0,
    capacity: i64 = 0,
}

struct NamedEntry {
    group: i64,
    name: CompName,
    sort: u8,
    info: i64,
    next: i64,
}

// Each scope has a separate index space per sort. A shape is a group
// of named exports, shared by every instance of the same declaration.
root struct CompState {
    module_resources: ModuleResources[>..] = [],
    retain_all: bool = false,
    spaces: IndexSpace[>..] = [],
    slots: i64[>..] = [],
    infos: StaticInfo[>..] = [],
    groups: i64 = 0,
    names: NamedEntry[>..] = [],
    buckets: i64[>..] = [],
    err: wtype::Error = wtype::Error {},
}

fn invalid(v: CompState&, message: const u8[:]) {
    if wtype::err_is_ok(v.err) { v.err = wtype::err_new(wtype::ErrorKind.Validation, message); }
}

fn rejected(v: const CompState&) -> bool { return !wtype::err_is_ok(v.err); }

fn save_info(v: CompState&, info: StaticInfo) -> i64 {
    v.infos.push(info);
    return v.infos.len-1;
}

fn new_group(v: CompState&) -> i64 {
    v.groups += 1;
    return v.groups;
}

fn name_bucket(c: const Component&, group: i64, name: CompName, size: i64) -> i64 {
    var h: u64 = (group as u64) ^ 2166136261;
    for b in comp_name(c, name) { h = ((h ^ (b as u64))*16777619) & 4294967295; }
    return (h & ((size-1) as u64)) as i64;
}

fn find_name(c: const Component&, v: const CompState&, group: i64, name: CompName) -> i64 {
    if group == 0 || v.buckets.len == 0 { return -1; }
    var id = v.buckets[name_bucket(c, group, name, v.buckets.len)];
    while id >= 0 {
        let n = v.names[id];
        if n.group == group && comp_name(c, name) == comp_name(c, n.name) { return id; }
        id = n.next;
    }
    return -1;
}

fn add_name(c: const Component&, v: CompState&, group: i64, name: CompName, sort: u8 = 0, info: i64 = 0) {
    if v.names.len >= v.buckets.len {
        let size = if v.buckets.len == 0 { 32 } else { v.buckets.len*2 };
        v.buckets.clear();
        v.buckets.resize(size, -1);
        for id in v.names.len {
            let entry = v.names[id];
            let j = name_bucket(c, entry.group, entry.name, size);
            v.names[id].next = v.buckets[j];
            v.buckets[j] = id;
        }
    }
    let j = name_bucket(c, group, name, v.buckets.len);
    let next = v.buckets[j];
    v.buckets[j] = v.names.len;
    v.names.push(NamedEntry { group: group, name: name, sort: sort, info: info, next: next });
}

fn unique_name(c: const Component&, v: CompState&, group: i64, name: CompName, kind: const u8[:], suffix: const u8[:] = "") -> bool {
    if find_name(c, v, group, name) < 0 { return true; }
    var msg: u8[>..] = [];
    format(msg, "duplicate ", kind, " '", comp_name(c, name), "'", suffix);
    invalid(v, msg);
    return false;
}

let SPACE_COUNT: i64 = 147;

fn begin_scope(v: CompState&) {
    v.spaces.resize(v.spaces.len+SPACE_COUNT, IndexSpace {});
}

fn end_scope(v: CompState&) {
    v.spaces.resize(v.spaces.len-SPACE_COUNT);
}

fn push_index(v: CompState&, sort: u8, info: i64 = 0, count: i64 = 1) {
    let pos = v.spaces.len-SPACE_COUNT+sort;
    var space = v.spaces[pos];
    // Value, component, table and global spaces need only bounds. In
    // particular, start result counts must not force a large allocation.
    if v.retain_all || (sort != 2 && sort != 4 && sort != CORE_TABLE && sort != CORE_GLOBAL) {
        if space.count == space.capacity {
            let first = v.slots.len;
            space.capacity = if space.capacity == 0 { 4 } else { space.capacity*2 };
            v.slots.resize(first+space.capacity, 0);
            for i in space.count { v.slots[first+i] = v.slots[space.start+i]; }
            space.start = first;
        }
        v.slots[space.start+space.count] = info;
    }
    space.count += count;
    v.spaces[pos] = space;
}

fn sort_name(sort: u8) -> const u8[:] {
    if sort == 1 { return "func"; }
    if sort == 2 { return "value"; }
    if sort == 3 { return "type"; }
    if sort == 4 { return "component"; }
    if sort == 5 { return "instance"; }
    if sort == CORE_FUNC { return "core Func"; }
    if sort == CORE_MEMORY { return "core Memory"; }
    if sort == CORE_TABLE { return "core Table"; }
    if sort == CORE_GLOBAL { return "core Global"; }
    if sort == CORE_TYPE { return "core Type"; }
    if sort == CORE_MODULE { return "core Module"; }
    return "core Instance";
}

fn space_size(v: const CompState&, sort: u8) -> i64 {
    return v.spaces[v.spaces.len-SPACE_COUNT+sort].count;
}

fn lookup(v: const CompState&, sort: u8, index: i64, outer: i64 = 0) -> i64 {
    let space = v.spaces[v.spaces.len-(outer+1)*SPACE_COUNT+sort];
    if index < 0 || index >= space.count { return -1; }
    if space.capacity == 0 { return 0; }
    return v.slots[space.start+index];
}

fn checked_index(v: CompState&, sort: u8, index: i64, outer: i64 = 0, label: const u8[:] = "") -> i64 {
    let id = lookup(v, sort, index, outer);
    if id >= 0 { return id; }
    let space = v.spaces[v.spaces.len-(outer+1)*SPACE_COUNT+sort];
    var msg: u8[>..] = [];
    format(msg, if label.len == 0 { sort_name(sort) } else { label }, " index ", index, " out of bounds (have ", space.count, ")");
    invalid(v, msg);
    return 0;
}

fn value_info(v: CompState&, ty: i64) -> ValueInfo {
    if ty == NO_VALUE { return ValueInfo {}; }
    if ty == -13 { return ValueInfo { flat: 2, pointer: true, .. }; }
    if ty < 0 { return ValueInfo { flat: 1, .. }; }
    let id = checked_index(v, 3, ty, 0, "valtype");
    let info = v.infos[id];
    if info.tag < 0x64 {
        var msg: u8[>..] = [];
        format(msg, "type index ", ty, " is not a defined value type");
        invalid(v, msg);
    }
    return info.value;
}

fn combine_info(info: ValueInfo&, child: ValueInfo, variant: bool = false) {
    info.pointer = info.pointer || child.pointer;
    info.borrowed = info.borrowed || child.borrowed;
    if variant {
        if child.flat > info.flat { info.flat = child.flat; }
    } else {
        // Only comparisons to ABI arity thresholds use this summary.
        if info.flat < 2147483648 { info.flat += child.flat; }
    }
}

fn check_alias(c: const Component&, v: CompState&, it: CompItem) {
    var id: i64 = 0;
    if it.tag == 2 {
        let levels = v.spaces.len/SPACE_COUNT-1;
        if it.index > levels {
            var msg: u8[>..] = [];
            format(msg, "outer alias count ", it.index, " exceeds enclosing scope depth ", levels);
            invalid(v, msg);
            return;
        }
        id = checked_index(v, it.sort, it.aux, it.index);
    } else {
        let inst = if it.tag == 1 { checked_index(v, CORE_INSTANCE, it.index) } else { checked_index(v, 5, it.index, 0, "alias instance") };
        let member = find_name(c, v, v.infos[inst].shape, it.name);
        if member >= 0 && v.names[member].sort == it.sort { id = v.names[member].info; }
        if it.sort == 3 {
            if id == 0 { id = save_info(v, StaticInfo { tag: 0x7f, value: ValueInfo { flat: 1, .. }, .. }); }
            else if v.infos[id].local_resource { id = save_info(v, StaticInfo { tag: 0x3f, .. }); }
        }
    }
    if !rejected(v) { push_index(v, it.sort, id); }
}

fn check_desc(v: CompState&, d: CompDescriptor) -> i64 {
    if d.sort == CORE_MODULE { return checked_index(v, CORE_TYPE, d.index); }
    if d.sort == 2 { let _ = value_info(v, d.index); return 0; }
    if d.sort == 3 {
        if d.flags == 1 { return save_info(v, StaticInfo { tag: 0x3f, .. }); }
        let id = checked_index(v, 3, d.index);
        if v.infos[id].local_resource { return save_info(v, StaticInfo { tag: 0x3f, .. }); }
        return id;
    }
    let id = lookup(v, 3, d.index);
    let label = sort_name(d.sort);
    var msg: u8[>..] = [];
    if id < 0 {
        format(msg, label, " extern type ", d.index, " out of bounds");
        invalid(v, msg);
        return 0;
    }
    let tag = v.infos[id].tag;
    if (d.sort == 1 && tag != 0x40 && tag != 0x43) || (d.sort == 4 && tag != 0x41) || (d.sort == 5 && tag != 0x42) {
        format(msg, label, " extern type ", d.index, if d.sort == 5 { " is not an " } else { " is not a " }, label, " type");
        invalid(v, msg);
    }
    return id;
}

fn check_instance(c: const Component&, v: CompState&, it: CompItem, core: bool) {
    let instantiate = it.tag == 0;
    let group = new_group(v);
    var id: i64 = 0;
    if instantiate { id = checked_index(v, if core { CORE_MODULE } else { 4 }, it.index); }
    let label = if core {
        if instantiate { "core instantiate arg" } else { "inline core export" }
    } else {
        if instantiate { "component instantiate arg" } else { "inline instance export" }
    };
    for i in it.first..it.end {
        let f = c.fields[i];
        if !unique_name(c, v, group, f.name, label) { return; }
        let info = checked_index(v, f.sort, f.value);
        if rejected(v) { return; }
        add_name(c, v, group, f.name, f.sort, info);
    }
    if !instantiate { id = save_info(v, StaticInfo { shape: group, .. }); }
    push_index(v, if core { CORE_INSTANCE } else { 5 }, id);
}
