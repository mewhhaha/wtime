namespace wbind;

import std;
import component.wit;
import bindgen.ident;
import bindgen.types;
import bindgen.flags;
import bindgen.guest_types;
import bindgen.guest_memory;

fn core_type(ty: const u8[:]) -> const u8[:] {
    if ty == "f32" || ty == "f64" { return ty; }
    if ty == "u64" || ty == "s64" { return "i64"; }
    return "i32";
}

fn guest_lift(out: u8[>..]&, rt: const u8[:], ty: const u8[:], raw: const u8[:]) {
    if async_handle(ty) {
        out.push('<');
        guest_scalar_type(out, ty, rt != "_rt");
        format(out, ">::new((", raw, ") as u32)");
    } else if ty == "s32" || ty == "s64" || ty == "f32" || ty == "f64" { out.append(raw); }
    else if ty == "bool" { format(out, "(", raw, ") != 0"); }
    else if ty == "char" { format(out, rt, "::char_from_i32(", raw, ")"); }
    else {
        format(out, "(", raw, ") as ");
        rust_type(out, ty);
    }
}

fn guest_lower(out: u8[>..]&, ty: const u8[:], value: const u8[:]) {
    if async_handle(ty) { format(out, "(", value, ").raw() as i32"); }
    else if ty == "f32" || ty == "f64" { out.append(value); }
    else if ty == "bool" { format(out, "i32::from(", value, ")"); }
    else if ty == "char" { format(out, "(", value, ") as u32 as i32"); }
    else { format(out, "(", value, ") as ", core_type(ty)); }
}

fn guest_field(doc: const wcomp::WitDoc&, layout: GuestLayout, ty: const u8[:], i: i64) -> const u8[:] {
    if !layout.record { return ty; }
    return wcomp::wit_str(doc, doc.params[doc.typedefs[layout.definition].fields_start+i].ty);
}

fn guest_field_name(out: u8[>..]&, doc: const wcomp::WitDoc&, layout: GuestLayout, i: i64) {
    rust_ident(out, wcomp::wit_str(doc, doc.params[doc.typedefs[layout.definition].fields_start+i].name));
}

// Canonical ABI flattens records in declaration order. Cases share one
// payload, joining the overlapping slots independently of their tags.
enum FlatKind { I32, I64, F32, F64 }

fn flat_name(kind: FlatKind) -> const u8[:] {
    if kind == FlatKind.I64 { return "i64"; }
    if kind == FlatKind.F32 { return "f32"; }
    if kind == FlatKind.F64 { return "f64"; }
    return "i32";
}

fn join_kind(a: FlatKind, b: FlatKind) -> FlatKind {
    if a == b { return a; }
    if (a == FlatKind.I32 && b == FlatKind.F32) || (a == FlatKind.F32 && b == FlatKind.I32) { return FlatKind.I32; }
    return FlatKind.I64;
}

fn case_count(doc: const wcomp::WitDoc&, item: GuestLayout) -> i64 {
    return if item.definition < 0 { 2 } else { doc.typedefs[item.definition].fields_len };
}

fn arm_type(doc: const wcomp::WitDoc&, item: GuestLayout, ty: const u8[:], i: i64) -> const u8[:] {
    if item.optional { return if i == 0 { "" } else { type_arg(ty,0) }; }
    return guest_case_type(doc,item,ty,i);
}

fn arm_name(out: u8[>..]&, doc: const wcomp::WitDoc&, target: i64, item: GuestLayout, i: i64) {
    if item.optional { out.append(if i == 0 { "::core::option::Option::None" } else { "::core::option::Option::Some" }); }
    else { guest_case(out,doc,target,item,i); }
}

recursive fn flat_kinds(kinds: FlatKind[..16]&, doc: const wcomp::WitDoc&, scope: i64, ty: const u8[:]) {
    if ty.len == 0 { return; }
    let item = guest_layout(doc,scope,ty);
    if item.record {
        for i in doc.typedefs[item.definition].fields_len {
            flat_kinds(kinds,doc,item.members,guest_field(doc,item,ty,i));
        }
    } else if item.optional {
        kinds.push(FlatKind.I32);
        flat_kinds(kinds,doc,scope,type_arg(ty,0));
    } else if item.choice {
        kinds.push(FlatKind.I32);
        let base = kinds.len;
        for i in case_count(doc,item) {
            var fields: FlatKind[..16] = [];
            flat_kinds(fields,doc,item.members,guest_case_type(doc,item,ty,i));
            for field,j in fields {
                if base+j == kinds.len { kinds.push(field); }
                else { kinds[base+j] = join_kind(kinds[base+j],field); }
            }
        }
    } else {
        let core = core_type(ty);
        let kind = if core == "i64" { FlatKind.I64 } else if core == "f32" { FlatKind.F32 }
            else if core == "f64" { FlatKind.F64 } else { FlatKind.I32 };
        for _ in item.flat { kinds.push(kind); }
    }
}

// A float and an integer share bits, not a numeric conversion. Widen
// 32-bit payloads through u32 so the upper half is always zero.
fn flat_cast(out: u8[>..]&, expr: const u8[:], src: FlatKind, dst: FlatKind) {
    if src == dst { out.append(expr); }
    else if dst == FlatKind.F32 { format(out,"f32::from_bits((",expr,") as u32)"); }
    else if dst == FlatKind.F64 { format(out,"f64::from_bits((",expr,") as u64)"); }
    else if src == FlatKind.F64 { format(out,"f64::to_bits(",expr,") as i64"); }
    else if src == FlatKind.F32 && dst == FlatKind.I64 { format(out,"i64::from(f32::to_bits(",expr,"))"); }
    else if src == FlatKind.F32 { format(out,"f32::to_bits(",expr,") as i32"); }
    else if dst == FlatKind.I64 { format(out,"i64::from((",expr,") as u32)"); }
    else { format(out,"(",expr,") as i32"); }
}

fn flat_copy(item: GuestLayout, ty: const u8[:]) -> bool {
    return !item.record && !item.optional && !item.choice && !item.owns && ty != "string" && !wit_generic(ty,"list");
}

fn guest_lower_flat(out: u8[>..]&, args: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, ty: const u8[:],
    value: const u8[:], rt: const u8[:], temp: i64&, importing: bool) {
    var slots = Names {};
    lower_slots(out,slots,doc,scope,scope,ty,value,rt,temp,importing && !guest_layout(doc,scope,ty).owns,4);
    for i in slots.ends.len {
        if args.len > 0 { args.append(", "); }
        args.append(at_name(slots,i));
    }
}

recursive fn lower_slots(out: u8[>..]&, slots: Names&, doc: const wcomp::WitDoc&, scope: i64, target: i64,
    ty: const u8[:], value: const u8[:], rt: const u8[:], temp: i64&, borrow: bool, indent: i64) {
    let item = guest_layout(doc,scope,ty);
    var spaces: u8[..512] = "";
    for _ in indent { spaces.push(' '); }
    let id = temp;
    if item.record {
        temp += 1;
        format(out,spaces,"let __wtime_rec_",id," = ",if borrow { "&" } else { "" },"(",value,");\n");
        for i in doc.typedefs[item.definition].fields_len {
            let field = guest_field(doc,item,ty,i);
            let by_ref = borrow && !flat_copy(guest_layout(doc,item.members,field),field);
            var raw: u8[..4096] = "";
            if by_ref { raw.append("(&"); }
            format(raw,"__wtime_rec_",id,".");
            memory_field(raw,wcomp::wit_str(doc,doc.params[doc.typedefs[item.definition].fields_start+i].name));
            if by_ref { raw.push(')'); }
            lower_slots(out,slots,doc,item.members,target,field,raw,rt,temp,borrow,indent);
        }
        return;
    }
    if item.optional || item.choice {
        temp += 1;
        var joined: FlatKind[..16] = [];
        flat_kinds(joined,doc,scope,ty);
        let prefix = if item.optional { "opt" } else if item.definition < 0 { "res" } else { "var" };
        format(out,spaces,"let ");
        if joined.len > 1 { out.push('('); }
        for i in joined.len {
            if i > 0 { out.append(", "); }
            let start = slots.data.len;
            format(slots.data,"__wtime_",prefix,"_",id,"_",i);
            slots.ends.push(slots.data.len);
            out.append(slots.data[start..]);
        }
        if joined.len > 1 { out.push(')'); }
        out.append(" = match ");
        if borrow { format(out,"&(",value,")"); } else { out.append(value); }
        out.append(" {\n");
        let owner = if item.optional { scope } else { item.members };
        for i in case_count(doc,item) {
            let field = arm_type(doc,item,ty,i);
            let param = if item.optional { "__wtime_inner" } else { "__wtime_p" };
            let none = item.optional && i == 0;
            format(out,spaces,"    ");
            arm_name(out,doc,target,item,i);
            if !none && (field.len != 0 || item.definition < 0) { format(out,"(",param,")"); }
            out.append(" => ");
            if !none { format(out,"{\n"); }
            let begin = slots.ends.len;
            let start = slots.data.len;
            var kinds: FlatKind[..16] = [];
            if field.len > 0 {
                var raw: u8[..4096] = "";
                if borrow && flat_copy(guest_layout(doc,owner,field),field) { raw.push('*'); }
                raw.append(param);
                flat_kinds(kinds,doc,owner,field);
                lower_slots(out,slots,doc,owner,target,field,raw,rt,temp,borrow,indent+8);
            }
            if !none { format(out,spaces,"        "); }
            if joined.len > 1 { out.push('('); }
            format(out,i,"i32");
            for j in 1..joined.len {
                out.append(", ");
                if j <= kinds.len { flat_cast(out,at_name(slots,begin+j-1),kinds[j-1],joined[j]); }
                else {
                    let name = flat_name(joined[j]);
                    format(out,if name[0] == 'f' { "0.0" } else { "0" },name);
                }
            }
            slots.ends.resize(begin);
            slots.data.resize(start);
            if joined.len > 1 { out.push(')'); }
            if none { out.append(",\n"); } else { format(out,"\n",spaces,"    }\n"); }
        }
        format(out,spaces,"};\n");
        return;
    }
    if item.enumeration { format(slots.data,"(",value,") as u32 as i32"); }
    else if item.resource { format(slots.data,"(",value,if item.owns { ").into_handle() as i32" } else { ").handle() as i32" }); }
    else if ty == "string" || wit_generic(ty,"list") {
        let code = if ty == "string" { "s" } else { "l" };
        if !borrow && (ty == "string" || ty == "list<u8>") {
            temp += 1;
            let name = if ty == "string" { "string" } else { "bytes" };
            format(out,spaces,"let (__wtime_",code,"p_",id,", __wtime_",code,"l_",id,") = ",rt,"::leak_",name,"(",value,");\n");
            format(out,spaces,"__wtime_cleanup.push((__wtime_",code,"p_",id," as u32 as usize as *mut u8, __wtime_",code,"l_",id," as u32 as usize, 1));\n");
        } else if ty == "string" {
            temp += 1;
            format(out,spaces,"let __wtime_sv_",id," = ",value,";\n",spaces,"let (__wtime_sl_",id,", _) = ",rt,
                "::checked_list_byte_len(__wtime_sv_",id,".len(), 1, 1);\n",spaces,"let __wtime_sp_",id," = __wtime_sv_",id,".as_ptr() as usize as i32;\n");
        } else { lower_memory(out,doc,scope,ty,rt,value,-1,temp,true,false,indent,target); }
        format(slots.data,"__wtime_",code,"p_",id);
        slots.ends.push(slots.data.len);
        format(slots.data,"__wtime_",code,"l_",id);
    } else if item.flags && item.flat > 1 {
        temp += 1;
        format(out,spaces,"let __wtime_fl_",id," = (",value,").bits();\n");
        for i in item.flat {
            if i > 0 { slots.ends.push(slots.data.len); }
            if item.flat > 2 { format(slots.data,"__wtime_fl_",id,"[",i,"] as i32"); }
            else if i == 0 { format(slots.data,"__wtime_fl_",id," as u32 as i32"); }
            else { format(slots.data,"(__wtime_fl_",id," >> 32) as u32 as i32"); }
        }
    } else if item.flags { format(slots.data,"(",value,").bits() as i32"); }
    else { guest_lower(slots.data,ty,value); }
    slots.ends.push(slots.data.len);
}

// A direct signature has at most 16 slots. A slot can narrow from
// i64 to i32 to f32, so even nested joins need at most two casts.
struct InputSlot {
    text: u8[..128] = "",
}

fn guest_decode(out: u8[>..]&, expr: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, ty: const u8[:],
    rt: const u8[:], slot: i64&, temp: i64&, importing: bool) {
    let item = guest_layout(doc,scope,ty);
    if importing && item.flat > 1 {
        format(out,"    let __wtime_src_",temp,": *const u8 = __wtime_ret_area.0.as_ptr();\n");
        temp += 1;
        lift_memory(out,expr,doc,scope,ty,rt,temp-1,temp,4,scope);
        return;
    }
    var args: InputSlot[..16] = [];
    for i in item.flat {
        var slot_arg = InputSlot {};
        if importing { slot_arg.text.append("__wtime_raw_ret"); }
        else { format(slot_arg.text,"__wtime_arg",slot+i); }
        args.push(slot_arg);
    }
    lift_slots(out,expr,doc,scope,scope,ty,rt,args,0,temp,4);
    slot += item.flat;
}

recursive fn lift_slots(out: u8[>..]&, expr: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64,
    target: i64, ty: const u8[:], rt: const u8[:], slots: const InputSlot[:], base: i64, temp: i64&, indent: i64) {
    let item = guest_layout(doc,scope,ty);
    var spaces: u8[..512] = "";
    for _ in indent { spaces.push(' '); }
    let raw = slots[base].text;
    if item.record {
        type_path(expr,doc,target,type_origin(doc,item.definition));
        expr.append(" { ");
        var cursor = base;
        for i in doc.typedefs[item.definition].fields_len {
            let field = guest_field(doc,item,ty,i);
            let pos = expr.len;
            lift_slots(out,expr,doc,item.members,target,field,rt,slots,cursor,temp,indent);
            cursor += guest_layout(doc,item.members,field).flat;
            format(out,spaces,"let __wtime_rf_",temp," = ",expr[pos..],";\n");
            expr.resize(pos);
            if i > 0 { expr.append(", "); }
            guest_field_name(expr,doc,item,i);
            format(expr,": __wtime_rf_",temp);
            temp += 1;
        }
        expr.append(" }");
    } else if item.choice || item.optional {
        let tag = if item.optional { "option" } else if item.definition < 0 { "result" } else { "variant" };
        let label = expr.len;
        format(expr,"__wtime_l",tag[..3],"_",temp);
        temp += 1;
        format(out,spaces,"let ",expr[label..]," = match (",raw,") as u32 {\n");
        var joined: FlatKind[..16] = [];
        flat_kinds(joined,doc,scope,ty);
        let owner = if item.optional { scope } else { item.members };
        for i in case_count(doc,item) {
            let field = arm_type(doc,item,ty,i);
            if item.optional && i == 0 {
                format(out,spaces,"    0 => ::core::option::Option::None,\n");
                continue;
            }
            format(out,spaces,"    ",i," => {\n");
            let pos = expr.len;
            if field.len > 0 {
                var kinds: FlatKind[..16] = [];
                flat_kinds(kinds,doc,owner,field);
                var args: InputSlot[..16] = [];
                for kind,j in kinds {
                    var slot_arg = InputSlot {};
                    narrow_slot(slot_arg.text,slots[base+1+j].text,joined[1+j],kind);
                    args.push(slot_arg);
                }
                lift_slots(out,expr,doc,owner,target,field,rt,args,0,temp,indent+8);
            } else if item.definition < 0 { expr.append("()"); }
            format(out,spaces,"        ");
            arm_name(out,doc,target,item,i);
            if expr.len > pos { format(out,"(",expr[pos..],")"); expr.resize(pos); }
            format(out,"\n",spaces,"    }\n");
        }
        format(out,spaces,"    _ => ::core::panic!(\"invalid ",tag," discriminant\"),\n",spaces,"};\n");
    } else if ty == "string" {
        format(expr,"unsafe { ",rt,"::lift_string(",raw,", ",slots[base+1].text,") }");
    } else if wit_generic(ty,"list") {
        lift_memory(out,expr,doc,scope,ty,rt,-1,temp,indent,target,raw,slots[base+1].text);
    } else if item.flags {
        type_path(expr,doc,target,type_origin(doc,item.definition));
        expr.push('(');
        if item.flat > 2 { expr.push('['); }
        for i in item.flat {
            if i > 0 { expr.append(if item.flat == 2 { " | (" } else { ", " }); }
            if item.flat == 2 { expr.append("u64::from("); }
            format(expr,"(",slots[base+i].text,") as u32");
            if item.flat == 2 {
                expr.push(')');
                if i == 1 { expr.append(" << 32)"); }
            }
        }
        if item.flat > 2 { expr.push(']'); }
        expr.push(')');
    } else if item.enumeration {
        format(expr,"match (",raw,") as u32");
        enum_arms(expr,doc,target,item);
    } else if item.resource {
        expr.append("unsafe { ");
        type_path(expr,doc,target,type_origin(doc,item.definition));
        if !item.owns { expr.append("Borrow"); }
        format(expr,"::from_handle((",raw,") as u32) }");
    } else { guest_lift(expr,rt,ty,raw); }
}

fn narrow_slot(out: u8[..128]&, expr: const u8[:], src: FlatKind, dst: FlatKind) {
    var text: u8[>..] = [];
    flat_cast(text,expr,src,dst);
    out.append(text);
}
