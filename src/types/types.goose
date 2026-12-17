namespace wtype;

import std;
import binary;

struct Span {
    start: i64 = 0,
    end: i64 = 0,
}

fn span_len(s: Span) -> i64 {
    if s.end > s.start { s.end - s.start } else { 0 }
}

enum IndexType {
    I32,
    I64,
}

struct Limits {
    min: u64 = 0,
    has_max: bool = false,
    max: u64 = 0,
}

fn limits_is_valid(l: Limits) -> bool {
    !l.has_max || l.min <= l.max
}

struct MemoryType {
    limits: Limits = Limits {},
    index_type: IndexType = IndexType.I32,
    shared: bool = false,
    page_size_log2: u8 = 16,
}

fn memory_addressable_pages(m: MemoryType) -> u64 {
    let bits: u32 = if m.index_type == IndexType.I64 { 64 } else { 32 };
    let shift: u32 = bits - m.page_size_log2;
    if shift >= 64 {
        return 0xFFFFFFFFFFFFFFFF;
    }
    return (1 as u64) << shift;
}

enum HeapKind {
    Func,
    Extern,
    Any,
    Eq,
    I31,
    Struct,
    Array,
    None,
    NoFunc,
    NoExtern,
    Exn,
    NoExn,
    Cont,
    NoCont,
    Defined,
    ExactDefined,
}

struct HeapType {
    kind: HeapKind = HeapKind.Func,
    idx: u32 = 0,
}

fn heap_abstract(k: HeapKind) -> HeapType {
    HeapType { kind: k, idx: 0 }
}

fn heap_defined(idx: u32) -> HeapType {
    HeapType { kind: HeapKind.Defined, idx: idx }
}

fn heap_exact(idx: u32) -> HeapType {
    HeapType { kind: HeapKind.ExactDefined, idx: idx }
}

struct RefType {
    nullable: bool = true,
    heap: HeapType = HeapType {},
}

fn ref_funcref() -> RefType {
    RefType { nullable: true, heap: heap_abstract(HeapKind.Func) }
}

fn ref_externref() -> RefType {
    RefType { nullable: true, heap: heap_abstract(HeapKind.Extern) }
}

enum ValKind {
    I32,
    I64,
    F32,
    F64,
    V128,
    Ref,
}

struct ValType {
    kind: ValKind = ValKind.I32,
    ref_type: RefType = RefType {},
}

fn vt_i32() -> ValType { ValType { kind: ValKind.I32, .. } }
fn vt_i64() -> ValType { ValType { kind: ValKind.I64, .. } }
fn vt_f32() -> ValType { ValType { kind: ValKind.F32, .. } }
fn vt_f64() -> ValType { ValType { kind: ValKind.F64, .. } }
fn vt_v128() -> ValType { ValType { kind: ValKind.V128, .. } }
fn vt_ref(rt: RefType) -> ValType { ValType { kind: ValKind.Ref, ref_type: rt } }
fn vt_funcref() -> ValType { vt_ref(ref_funcref()) }
fn vt_externref() -> ValType { vt_ref(ref_externref()) }

fn vt_is_numeric(v: ValType) -> bool {
    v.kind == ValKind.I32 || v.kind == ValKind.I64 || v.kind == ValKind.F32 || v.kind == ValKind.F64
}

fn vt_is_defaultable(v: ValType) -> bool {
    if v.kind != ValKind.Ref { return true; }
    return v.ref_type.nullable;
}

fn index_val_type(idx: IndexType) -> ValType {
    if idx == IndexType.I64 { vt_i64() } else { vt_i32() }
}

struct TableType {
    limits: Limits = Limits {},
    index_type: IndexType = IndexType.I32,
    element: RefType = RefType {},
}

struct GlobalType {
    value: ValType = ValType {},
    mutable: bool = false,
}

struct TagType {
    function: u32 = 0,
}

enum ExternalKind {
    Func,
    Table,
    Memory,
    Global,
    Tag,
}

fn external_kind_name(k: ExternalKind) -> const u8[:] {
    match k {
        Func => "Func",
        Table => "Table",
        Memory => "Memory",
        Global => "Global",
        Tag => "Tag",
    }
}

enum StorageKind {
    I8,
    I16,
    Val,
}

struct StorageType {
    kind: StorageKind = StorageKind.Val,
    val_type: ValType = ValType {},
}

fn storage_unpacked(s: StorageType) -> ValType {
    match s.kind {
        I8 => vt_i32(),
        I16 => vt_i32(),
        Val => s.val_type,
    }
}

struct FieldType {
    storage: StorageType = StorageType {},
    mutable: bool = false,
}

enum CompositeKind {
    Func,
    Struct,
    Array,
    Cont,
}

struct SubTypeRec {
    final_: bool = true,
    has_super: bool = false,
    supertype: u32 = 0,
    has_descriptor: bool = false,
    descriptor: u32 = 0,
    has_describes: bool = false,
    describes: u32 = 0,
    comp_kind: CompositeKind = CompositeKind.Func,
    // For Func: params = val_types[start1..start1+len1], results = val_types[start2..start2+len2]
    // For Struct: fields = fields[start1..start1+len1]
    // For Array: element field = fields[start1] (len1 = 1)
    // For Cont: cont_func = function type index
    start1: i64 = 0,
    len1: i64 = 0,
    start2: i64 = 0,
    len2: i64 = 0,
    cont_func: u32 = 0,
    group_idx: u32 = 0,
    member_idx: u32 = 0,
}

struct TypeGroupRec {
    explicit: bool = false,
    start: i64 = 0,
    len: i64 = 0,
}

enum RefKind {
    Null,
    Func,
    Extern,
    I31,
    Struct,
    Array,
    Exn,
    Cont,
}

struct RefVal {
    // Conversions between anyref and externref preserve the payload and
    // change which hierarchy exposes it to casts and host result matching.
    external: bool = false,
    kind: RefKind = RefKind.Null,
    heap: HeapType = HeapType {},
    idx: u32 = 0,
    gen: u64 = 0,
    owner: u64 = 0,
}

fn ref_null(h: HeapType) -> RefVal {
    RefVal { external: false, kind: RefKind.Null, heap: h, idx: 0, gen: 0, owner: 0 }
}

fn ref_func(func_addr: u32) -> RefVal {
    RefVal { external: false, kind: RefKind.Func, heap: heap_abstract(HeapKind.Func), idx: func_addr, gen: 0, owner: 0 }
}

fn ref_extern(id: u32) -> RefVal {
    RefVal { external: true, kind: RefKind.Extern, heap: heap_abstract(HeapKind.Extern), idx: id, gen: 0, owner: 0 }
}

fn ref_i31(val31: u32) -> RefVal {
    RefVal { external: false, kind: RefKind.I31, heap: heap_abstract(HeapKind.I31), idx: val31 & 0x7FFFFFFF, gen: 0, owner: 0 }
}

struct Value {
    kind: ValKind = ValKind.I32,
    lo: u64 = 0,
    hi: u64 = 0,
    ref_val: RefVal = RefVal {},
}

fn val_i32(v: i32) -> Value {
    Value { kind: ValKind.I32, lo: (v as! u32), hi: 0, ref_val: RefVal {} }
}

fn val_u32(v: u32) -> Value {
    Value { kind: ValKind.I32, lo: v, hi: 0, ref_val: RefVal {} }
}

fn val_i64(v: i64) -> Value {
    Value { kind: ValKind.I64, lo: v as! u64, hi: 0, ref_val: RefVal {} }
}

fn val_u64(v: u64) -> Value {
    Value { kind: ValKind.I64, lo: v, hi: 0, ref_val: RefVal {} }
}

fn val_f32_bits(bits: u32) -> Value {
    Value { kind: ValKind.F32, lo: bits, hi: 0, ref_val: RefVal {} }
}

fn val_f64_bits(bits: u64) -> Value {
    Value { kind: ValKind.F64, lo: bits, hi: 0, ref_val: RefVal {} }
}

fn val_v128(lo: u64, hi: u64) -> Value {
    Value { kind: ValKind.V128, lo: lo, hi: hi, ref_val: RefVal {} }
}

fn val_ref(r: RefVal) -> Value {
    Value { kind: ValKind.Ref, lo: 0, hi: 0, ref_val: r }
}

fn val_default(vt: ValType) -> Value {
    match vt.kind {
        I32 => val_i32(0),
        I64 => val_i64(0),
        F32 => val_f32_bits(0),
        F64 => val_f64_bits(0),
        V128 => val_v128(0, 0),
        Ref => val_ref(ref_null(vt.ref_type.heap)),
    }
}

fn val_as_i32(v: Value) -> i32 { (v.lo as! u32) as! i32 }
fn val_as_u32(v: Value) -> u32 { v.lo as! u32 }
fn val_as_i64(v: Value) -> i64 { v.lo as! i64 }
fn val_as_u64(v: Value) -> u64 { v.lo }
fn val_as_f32_bits(v: Value) -> u32 { v.lo as! u32 }
fn val_as_f64_bits(v: Value) -> u64 { v.lo }

fn append_hex_padded(out: u8[>..]&, v: u64, width: i64) {
    let digits: const u8[:] = "0123456789abcdef";
    var i = width - 1;
    while i >= 0 {
        let nib = ((v >> (i * 4)) & 15) as i64;
        out.push(digits[nib]);
        i -= 1;
    }
}

// Two shortest decimals can be equally close to the exact binary value.
// Goose picks the even final digit. Rust Display picks the larger magnitude.
// For odd m and x = m * 2^e, x * 10^k is a half-integer iff e + k = -1.
// Its numerator m * 5^k has the same low two bits as m, so a remainder
// of one modulo four is the case where ties-to-even rounded down.
fn round_display_tie(text: u8[>..]&, bits: u64, width: u32, bias: i64) {
    let implicit = (1 as u64) << width;
    let field = ((bits >> width) & ((2 * bias + 1) as u64)) as i64;
    if field == 0 || field > 2 * bias { return; }
    var m = (bits & (implicit - 1)) | implicit;
    var e = field - bias - (width as i64);
    while (m & 1) == 0 { m >>= 1; e += 1; }
    if e >= -1 || (m & 3) != 1 { return; }
    let dot = find(text, ".");
    if dot < 0 { return; }
    let exp = find(text, "e");
    var last = text.len - 1;
    var shift: i64 = 0;
    if exp >= 0 {
        let n, _ = parse_int(text[exp + 1..]);
        shift = n;
        last = exp - 1;
    }
    if e + last - dot - shift == -1 { text[last] += 1; }
}

// The CLI prints the shortest decimal digits without an exponent or a
// trailing ".0". Goose's formatter provides the digits and decimal scale.
fn append_decimal(out: u8[>..]&, text: const u8[:]) {
    if text == "nan" || text == "-nan" { out.append("NaN"); return; }
    var start: i64 = 0;
    if text[0] == '-' { out.push('-'); start += 1; }
    let e = find(text, "e");
    if e < 0 {
        if ends_with(text, ".0") { out.append(text[start..text.len - 2]); }
        else { out.append(text[start..]); }
        return;
    }
    let exp, _ = parse_int(text[e + 1..]);
    var digits: u8[>..] = [];
    var point = e - start + exp;
    for i in start..e {
        if text[i] == '.' { point = i - start + exp; }
        else { digits.push(text[i]); }
    }
    while digits.len > 1 && digits[digits.len - 1] == '0' { let _ = digits.pop(); }
    if point <= 0 {
        out.append("0.");
        for _ in 0..(0 - point) { out.push('0'); }
        out.append(digits);
    } else if point < digits.len {
        out.append(digits[..point]);
        out.push('.');
        out.append(digits[point..]);
    } else {
        out.append(digits);
        for _ in digits.len..point { out.push('0'); }
    }
}

// Guest arenas reserve generation zero. Rust's display starts at zero.
fn format_handle(out: u8[>..]&, owner: u64, idx: u32, gen: u64, gc: bool = false) {
    format(out, if gc { "GcRef" } else { "Handle" }, " { store: ", owner, ", index: ", idx,
        ", generation: ", if gen == 0 { 0 } else { gen - 1 }, " }");
}

fn format_value(out: u8[>..]&, v: Value, debug: bool = false) {
    match v.kind {
        I32 => {
            format(out, "I32(", val_as_i32(v), ")");
        },
        I64 => {
            format(out, "I64(", val_as_i64(v), ")");
        },
        F32 => {
            let bits = val_as_f32_bits(v);
            if debug { format(out, "F32(", bits, ")"); return; }
            let f = binary::f32_of_bits(bits);
            var text: u8[>..] = [];
            format(text, f);
            out.append("F32(");
            round_display_tie(text, bits, 23, 127);
            append_decimal(out, text);
            out.append(" [0x");
            append_hex_padded(out, bits, 8);
            out.append("])");
        },
        F64 => {
            let bits = val_as_f64_bits(v);
            if debug { format(out, "F64(", bits, ")"); return; }
            let f = binary::f64_of_bits(bits);
            var text: u8[>..] = [];
            format(text, f);
            out.append("F64(");
            round_display_tie(text, bits, 52, 1023);
            append_decimal(out, text);
            out.append(" [0x");
            append_hex_padded(out, bits, 16);
            out.append("])");
        },
        V128 => {
            out.append("V128(V128([");
            for i in 16 {
                if i > 0 { out.append(", "); }
                let half = if i < 8 { v.lo } else { v.hi };
                format(out, (half >> ((i % 8) * 8)) & 255);
            }
            out.append("]))");
        },
        Ref => {
            let r = v.ref_val;
            match r.kind {
                Null => {
                    let heap = v.ref_val.heap;
                    var name: u8[>..] = [];
                    format(name, heap.kind);
                    out.append("Ref(Null(");
                    out.append(name[find(name, ".") + 1..]);
                    if heap.kind == HeapKind.Defined || heap.kind == HeapKind.ExactDefined { format(out, "(TypeIdx(", heap.idx, "))"); }
                    out.append("))");
                },
                Func => {
                    out.append("Ref(Func(Func(");
                    format_handle(out, r.owner, r.idx, r.gen);
                    out.append(")))");
                },
                Extern => {
                    out.append(if r.external { "Ref(Extern(ExternRef(" } else { "Ref(InternalExtern(ExternRef(" });
                    format_handle(out, r.owner, r.idx, r.gen);
                    out.append(")))");
                },
                I31 => {
                    format(out, if r.external { "Ref(ExternI31(" } else { "Ref(I31(" }, ((r.idx << 1) as! i32) >> 1, "))");
                },
                Struct, Array, Cont => {
                    out.append(if r.external { "Ref(ExternGc(" } else { "Ref(Gc(" });
                    format_handle(out, r.owner, r.idx, r.gen, true);
                    out.append("))");
                },
                Exn => {
                    out.append("Ref(Exn(ExceptionRef(");
                    format_handle(out, r.owner, r.idx, r.gen);
                    out.append(")))");
                },
            }
        },
    }
}
