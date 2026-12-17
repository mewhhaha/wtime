namespace wbind;

import std;
import component.wit;
import component.layout;
import bindgen.types;
import bindgen.ident;
import bindgen.flags;
import bindgen.guest_types;

fn guest_read(out: u8[>..]&, rt: const u8[:], ty: const u8[:], src: i64) {
    if ty == "string" {
        format(out, "unsafe { ", rt, "::lift_string(", rt, "::read_u32(__wtime_src_", src, ") as i32, ", rt, "::read_u32(__wtime_src_", src, ".add(4)) as i32) }");
        return;
    }
    let handle = async_handle(ty);
    if handle {
        out.push('<');
        guest_scalar_type(out, ty, rt != "_rt");
        out.append(">::new(");
    } else if ty == "char" { format(out, rt, "::char_from_i32("); }
    else if ty[0] == 'f' { format(out, ty, "::from_bits("); }
    format(out, "unsafe { ", rt, "::read_u", wcomp::canon_prim_size(ty)*8, "(__wtime_src_", src, ") }");
    if handle || ty[0] == 'f' { out.push(')'); }
    else if ty == "char" { out.append(" as i32)"); }
    else if ty == "bool" { out.append(" != 0"); }
    else if ty[0] == 's' { format(out, " as i", ty[1..]); }
}

fn guest_write(out: u8[>..]&, rt: const u8[:], field: const u8[:], raw: const u8[:], t: i64, temp: i64&, indent: const u8[:]) {
    if field == "string" {
        format(out, indent, "let (__wtime_msp_", temp, ", __wtime_msl_", temp, ") = ", rt, "::leak_string(", raw, ");\n");
        format(out, indent, "unsafe { ", rt, "::write_u32(__wtime_dst_", t, ", __wtime_msp_", temp, " as u32); ", rt, "::write_u32(__wtime_dst_", t, ".add(4), __wtime_msl_", temp, " as u32); }\n");
        temp += 1;
    } else {
        let bits = wcomp::canon_prim_size(field)*8;
        format(out, indent, "unsafe { ", rt, "::write_u", bits, "(__wtime_dst_", t, ", ");
        if async_handle(field) { format(out, "(", raw, ").raw()"); }
        else if field == "bool" { format(out, "u8::from(", raw, ")"); }
        else if field[0] == 'f' { format(out, field, "::to_bits(", raw, ")"); }
        else { format(out, "(", raw, ") as u", bits); }
        out.append(") };\n");
    }
}

// Canonical ABI indices and lengths are checked before pointer arithmetic.
// The caller owns temporary buffers for imports. Export results transfer the
// buffers until the post-return function traverses the same type.
let OFFSET_CHECK = ") { ::core::option::Option::Some(v) if v <= __wtime_";

recursive fn lower_memory(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, ty: const u8[:], rt: const u8[:],
    value: const u8[:], dst: i64, temp: i64&, importing: bool, borrowed: bool, indent: i64, target: i64) {
    var spaces: u8[..512] = "";
    for i in indent { spaces.push(' '); }
    let node = guest_layout(doc, scope, ty, 1);
    let result = node.definition < 0;
    let count = if result { 2 } else { doc.typedefs[node.definition].fields_len };
    let id = temp;
    if wit_generic(ty, "list") {
        let element = type_arg(ty, 0);
        let layout = guest_layout(doc, scope, element, 1);
        let v = id+1;
        let i = id+2;
        temp += 1;
        if element == "u8" {
            if importing {
                temp += 1;
                format(out, spaces, "let __wtime_bv_", v, " = ", value, ";\n");
                format(out, spaces, "let (__wtime_ll_", id, ", _) = ", rt, "::checked_list_byte_len(__wtime_bv_", v, ".len(), 1, 1);\n");
                format(out, spaces, "let __wtime_lp_", id, " = __wtime_bv_", v, ".as_ptr() as usize as i32;\n");
            } else {
                format(out, spaces, "let (__wtime_lp_", id, ", __wtime_ll_", id, ") = ", rt, "::leak_bytes(", value, ");\n");
            }
        } else {
            temp += 3;
            let borrow_items = importing && !layout.owns;
            format(out, spaces, "let __wtime_vec_", v, " = ", value, ";\n");
            format(out, spaces, "let (__wtime_ll_", id, ", __wtime_total_", v, ") = ", rt, "::checked_list_byte_len(__wtime_vec_", v, ".len(), ", layout.size, ", ", layout.align, ");\n");
            format(out, spaces, "let __wtime_lp_", id, " = if __wtime_vec_", v, ".is_empty() {\n", spaces, "    ", layout.align, "i32\n", spaces, "} else {\n");
            format(out, spaces, "    // SAFETY: \x60__wtime_total_", v, "\x60 and \x60", layout.align, "\x60 were validated by \x60checked_list_byte_len\x60.\n");
            format(out, spaces, "    let __wtime_buf_", v, " = unsafe { ", rt, "::alloc_bytes(__wtime_total_", v, ", ", layout.align, ") };\n");
            if importing { format(out, spaces, "    __wtime_cleanup.push((__wtime_buf_", v, ", __wtime_total_", v, ", ", layout.align, "));\n"); }
            format(out, spaces, "    for (__wtime_idx_", i, ", __wtime_el_", i, ") in __wtime_vec_", v, if borrow_items { ".iter()" } else { ".into_iter()" }, ".enumerate() {\n");
            format(out, spaces, "        let __wtime_off_", i, " = match __wtime_idx_", i, ".checked_mul(", layout.size, OFFSET_CHECK, "total_", v, " => v, _ => ::core::panic!(\"Canonical ABI list offset overflow\") };\n");
            format(out, spaces, "        let __wtime_dst_", i+1, ": *mut u8 = unsafe { __wtime_buf_", v, ".add(__wtime_off_", i, ") };\n");
            var arg: u8[..64] = "";
            format(arg, "__wtime_el_", i);
            lower_memory(out, doc, scope, element, rt, arg, i+1, temp, importing, borrow_items, indent+8, target);
            format(out, spaces, "    }\n", spaces, "    __wtime_buf_", v, " as usize as i32\n", spaces, "};\n");
        }
        if dst >= 0 {
            format(out, spaces, "unsafe { ", rt, "::write_u32(__wtime_dst_", dst, ", __wtime_lp_", id, " as u32); ", rt, "::write_u32(__wtime_dst_", dst, ".add(4), __wtime_ll_", id, " as u32); }\n");
        }
    } else if wit_generic(ty, "option") {
        let element = type_arg(ty, 0);
        let layout = guest_layout(doc, scope, element, 1);
        temp += 1;
        format(out, spaces, "match ", if borrowed { "&(" } else { "" }, value, if borrowed { ")" } else { "" }, " {\n");
        format(out, spaces, "    ::core::option::Option::None => unsafe { ", rt, "::write_u8(__wtime_dst_", dst, ", 0) },\n");
        format(out, spaces, "    ::core::option::Option::Some(__wtime_p) => {\n", spaces, "        unsafe { ", rt, "::write_u8(__wtime_dst_", dst, ", 1) };\n");
        format(out, spaces, "        let __wtime_dst_", id, ": *mut u8 = unsafe { __wtime_dst_", dst, ".add(", layout.align, ") };\n");
        lower_memory(out, doc, scope, element, rt, "__wtime_p", id, temp, importing, borrowed, indent+8, target);
        format(out, spaces, "    }\n", spaces, "}\n");
    } else if node.flags {
        write_flags(out, rt, node, value, dst, temp);
    } else if node.enumeration {
        format(out, spaces, "unsafe { ", rt, "::write_u", node.size*8, "(__wtime_dst_", dst, ", (", if borrowed { "*" } else { "" }, value, ") as u32 as u", node.size*8, ") };\n");
    } else if node.record {
        temp += 1;
        format(out, spaces, "let __wtime_mrec_", id, " = ", if importing && !node.owns { "&" } else { "" }, "(", value, ");\n");
        var offset: i64 = 0;
        for i in count {
            let field = doc.params[doc.typedefs[node.definition].fields_start+i];
            let item = wcomp::wit_str(doc, field.ty);
            let info = guest_layout(doc, node.members, item);
            offset = abi_align(offset, info.align);
            format(out, spaces, "let __wtime_dst_", temp, ": *mut u8 = unsafe { __wtime_dst_", dst, ".add(", offset, ") };\n");
            let pos = temp;
            temp += 1;
            offset += info.size;
            var raw: u8[..4096] = "";
            let by_ref = importing && !node.owns && (info.record || info.choice || info.optional || info.cleanup);
            if by_ref { raw.append("(&"); }
            format(raw, "__wtime_mrec_", id, ".");
            memory_field(raw, wcomp::wit_str(doc, field.name));
            if by_ref { raw.push(')'); }
            lower_memory(out, doc, node.members, item, rt, raw, pos, temp, importing, false, indent, target);
        }
    } else if node.choice {
        format(out, spaces, "match ", value, " {\n");
        for i in count {
            let item = guest_case_type(doc, node, ty, i);
            out.append(spaces);
            out.append("    ");
            guest_case(out, doc, target, node, i);
            if item.len > 0 || result { out.append("(__wtime_p)"); }
            format(out, " => {\n", spaces, "        unsafe { ", rt, "::write_u", node.tag*8, "(__wtime_dst_", dst, ", ", i);
            if !result { format(out, "u", node.tag*8); }
            out.append(") };\n");
            if item.len > 0 {
                format(out, spaces, "        let __wtime_dst_", temp, ": *mut u8 = unsafe { __wtime_dst_", dst, ".add(", node.align, ") };\n");
                let pos = temp;
                temp += 1;
                lower_memory(out, doc, node.members, item, rt, "__wtime_p", pos, temp, importing, false, indent+8, target);
            }
            format(out, spaces, "    }\n");
        }
        format(out, spaces, "}\n");
    } else if ty == "string" && importing {
        temp += 1;
        format(out, spaces, "let __wtime_msv_", id, " = ", value, ";\n", spaces, "let (__wtime_msl_", id, ", _) = ", rt, "::checked_list_byte_len(__wtime_msv_", id, ".len(), 1, 1);\n");
        format(out, spaces, "unsafe { ", rt, "::write_u32(__wtime_dst_", dst, ", __wtime_msv_", id, ".as_ptr() as usize as u32); ", rt, "::write_u32(__wtime_dst_", dst, ".add(4), __wtime_msl_", id, " as u32); }\n");
    } else if resource_type(doc, scope, ty) >= 0 {
        format(out, spaces, "unsafe { ", rt, "::write_u32(__wtime_dst_", dst, ", (", if borrowed { "*" } else { "" }, value,
            if wit_generic(ty, "borrow") { ").handle()" } else { ").into_handle()" }, ") };\n");
    } else if borrowed {
        var raw: u8[..128] = "*";
        raw.append(value);
        guest_write(out, rt, ty, raw, dst, temp, spaces);
    } else { guest_write(out, rt, ty, value, dst, temp, spaces); }
}

// A negative source supplies the two flat expressions of a list.
// Other sources name pointers into an indirect result or list element.
recursive fn lift_memory(out: u8[>..]&, expr: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64,
    ty: const u8[:], rt: const u8[:], src: i64, temp: i64&, indent: i64, target: i64,
    flat_ptr: const u8[:] = "", flat_len: const u8[:] = "") {
    var spaces: u8[..512] = "";
    for i in indent { spaces.push(' '); }
    let node = guest_layout(doc, scope, ty, 1);
    let result = node.definition < 0;
    let count = if result { 2 } else { doc.typedefs[node.definition].fields_len };
    let element = type_arg(ty, 0);
    let layout = guest_layout(doc, scope, element, 1);
    if wit_generic(ty, "list") {
        var ptr: u8[..128] = "";
        var length: u8[..128] = "";
        if src < 0 {
            ptr.append(flat_ptr);
            length.append(flat_len);
        } else {
            format(ptr, "__wtime_mlp_", temp);
            format(length, "__wtime_mll_", temp);
            temp += 1;
            format(out, spaces, "let ", ptr, " = unsafe { ", rt, "::read_u32(__wtime_src_", src, ") } as i32;\n");
            format(out, spaces, "let ", length, " = unsafe { ", rt, "::read_u32(__wtime_src_", src, ".add(4)) } as i32;\n");
        }
        if element == "u8" { format(expr, "unsafe { ", rt, "::lift_bytes(", ptr, ", ", length, ") }"); return; }
        let id = temp;
        temp += 2;
        format(out, spaces, "let __wtime_len_", id, " = (", length, ") as u32 as usize;\n");
        format(out, spaces, "let (_, __wtime_ltot_", id, ") = ", rt, "::checked_list_byte_len(__wtime_len_", id, ", ", layout.size, ", ", layout.align, ");\n");
        format(out, spaces, "let __wtime_ptr_", id, " = (", ptr, ") as u32 as usize as *const u8;\n");
        format(out, spaces, "let mut __wtime_list_", id, " = ::std::vec::Vec::with_capacity(__wtime_len_", id, ");\n");
        format(out, spaces, "for __wtime_i_", id, " in 0..__wtime_len_", id, " {\n");
        format(out, spaces, "    let __wtime_loff_", id, " = match __wtime_i_", id, ".checked_mul(", layout.size, OFFSET_CHECK, "ltot_", id, " => v, _ => ::core::panic!(\"Canonical ABI list offset overflow\") };\n");
        format(out, spaces, "    let __wtime_src_", id+1, ": *const u8 = unsafe { __wtime_ptr_", id, ".add(__wtime_loff_", id, ") };\n");
        let start = expr.len;
        lift_memory(out, expr, doc, scope, element, rt, id+1, temp, indent+4, target);
        format(out, spaces, "    __wtime_list_", id, ".push(", expr[start..], ");\n", spaces, "}\n");
        expr.resize(start);
        format(out, spaces, "unsafe { ", rt, "::dealloc_bytes(__wtime_ptr_", id, " as *mut u8, __wtime_ltot_", id, ", ", layout.align, ") };\n");
        format(expr, "__wtime_list_", id);
    } else if wit_generic(ty, "option") {
        let id = temp;
        temp += 2;
        format(out, spaces, "let __wtime_mlopt_", id, " = match unsafe { ", rt, "::read_u8(__wtime_src_", src, ") } {\n");
        format(out, spaces, "    0 => ::core::option::Option::None,\n", spaces, "    1 => {\n");
        format(out, spaces, "        let __wtime_src_", id+1, ": *const u8 = unsafe { __wtime_src_", src, ".add(", layout.align, ") };\n");
        let start = expr.len;
        lift_memory(out, expr, doc, scope, element, rt, id+1, temp, indent+8, target);
        format(out, spaces, "        ::core::option::Option::Some(", expr[start..], ")\n", spaces, "    }\n");
        expr.resize(start);
        format(out, spaces, "    _ => ::core::panic!(\"invalid option discriminant\"),\n", spaces, "};\n");
        format(expr, "__wtime_mlopt_", id);
    } else if node.flags {
        read_flags(expr, doc, target, rt, node, src);
    } else if node.enumeration {
        expr.append("match ");
        guest_discriminant(expr, rt, node, "__wtime_src_", src);
        enum_arms(expr, doc, target, node);
    } else if node.record {
        type_path(expr, doc, target, type_origin(doc, node.definition));
        expr.append(" { ");
        var offset: i64 = 0;
        for i in count {
            let field = doc.params[doc.typedefs[node.definition].fields_start+i];
            let item = wcomp::wit_str(doc, field.ty);
            let info = guest_layout(doc, node.members, item);
            offset = abi_align(offset, info.align);
            format(out, spaces, "let __wtime_src_", temp, ": *const u8 = unsafe { __wtime_src_", src, ".add(", offset, ") };\n");
            let pos = temp;
            temp += 1;
            offset += info.size;
            let start = expr.len;
            lift_memory(out, expr, doc, node.members, item, rt, pos, temp, indent, target);
            format(out, spaces, "let __wtime_mrf_", temp, " = ", expr[start..], ";\n");
            expr.resize(start);
            if i > 0 { expr.append(", "); }
            rust_ident(expr, wcomp::wit_str(doc, field.name));
            format(expr, ": __wtime_mrf_", temp);
            temp += 1;
        }
        expr.append(" }");
    } else if node.choice {
        let id = temp;
        temp += 1;
        let name = if result { "__wtime_mlres_" } else { "__wtime_mlvar_" };
        format(out, spaces, "let ", name, id, " = match ");
        guest_discriminant(out, rt, node, "__wtime_src_", src);
        out.append(" {\n");
        for i in count {
            let item = guest_case_type(doc, node, ty, i);
            format(out, spaces, "    ", i, " => {\n");
            let start = expr.len;
            if item.len > 0 {
                format(out, spaces, "        let __wtime_src_", temp, ": *const u8 = unsafe { __wtime_src_", src, ".add(", node.align, ") };\n");
                let pos = temp;
                temp += 1;
                lift_memory(out, expr, doc, node.members, item, rt, pos, temp, indent+8, target);
            } else if result { expr.append("()"); }
            format(out, spaces, "        ");
            guest_case(out, doc, target, node, i);
            if expr.len > start { format(out, "(", expr[start..], ")"); }
            expr.resize(start);
            format(out, "\n", spaces, "    }\n");
        }
        format(out, spaces, "    _ => ::core::panic!(\"invalid ", if result { "result" } else { "variant" }, " discriminant\"),\n", spaces, "};\n");
        format(expr, name, id);
    } else if resource_type(doc, scope, ty) >= 0 {
        expr.append("unsafe { ");
        type_path(expr, doc, target, type_origin(doc, node.definition));
        if wit_generic(ty, "borrow") { expr.append("Borrow"); }
        format(expr, "::from_handle(", rt, "::read_u32(__wtime_src_", src, ")) }");
    } else { guest_read(expr, rt, ty, src); }
}

recursive fn release_memory(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, ty: const u8[:],
    rt: const u8[:], src: i64, temp: i64&, indent: i64) {
    var spaces: u8[..512] = "";
    for i in indent { spaces.push(' '); }
    let node = guest_layout(doc, scope, ty, 1);
    let result = node.definition < 0;
    let count = if result { 2 } else { doc.typedefs[node.definition].fields_len };
    let id = temp;
    let element = type_arg(ty, 0);
    let layout = guest_layout(doc, scope, element, 1);
    if node.choice {
        format(out, spaces, "match ");
        guest_discriminant(out, rt, node, "__wtime_pp_", src);
        out.append(" {\n");
        for i in count {
            let item = guest_case_type(doc, node, ty, i);
            if !guest_layout(doc, node.members, item).cleanup { continue; }
            format(out, spaces, "    ", i, " => {\n");
            format(out, spaces, "        let __wtime_pp_", temp, ": *const u8 = unsafe { __wtime_pp_", src, ".add(", node.align, ") };\n");
            let pos = temp;
            temp += 1;
            release_memory(out, doc, node.members, item, rt, pos, temp, indent+8);
            format(out, spaces, "    }\n");
        }
        format(out, spaces, "    _ => {}\n", spaces, "}\n");
    } else if node.record {
        var offset: i64 = 0;
        for i in count {
            let item = guest_case_type(doc, node, ty, i);
            let info = guest_layout(doc, node.members, item);
            offset = abi_align(offset, info.align);
            if info.cleanup {
                format(out, spaces, "let __wtime_pp_", temp, ": *const u8 = unsafe { __wtime_pp_", src, ".add(", offset, ") };\n");
                let pos = temp;
                temp += 1;
                release_memory(out, doc, node.members, item, rt, pos, temp, indent);
            }
            offset += info.size;
        }
    } else if ty == "string" {
        format(out, spaces, "unsafe { ", rt, "::dealloc_bytes(", rt, "::read_u32(__wtime_pp_", src, ") as usize as *mut u8, ", rt, "::read_u32(__wtime_pp_", src, ".add(4)) as usize, 1) };\n");
    } else if wit_generic(ty, "option") {
        temp += 1;
        format(out, spaces, "if unsafe { ", rt, "::read_u8(__wtime_pp_", src, ") } == 1 {\n");
        format(out, spaces, "    let __wtime_pp_", id, ": *const u8 = unsafe { __wtime_pp_", src, ".add(", layout.align, ") };\n");
        release_memory(out, doc, scope, element, rt, id, temp, indent+4);
        format(out, spaces, "}\n");
    } else if wit_generic(ty, "list") {
        temp += 1;
        format(out, spaces, "let __wtime_plp_", id, " = unsafe { ", rt, "::read_u32(__wtime_pp_", src, ") } as usize as *mut u8;\n");
        format(out, spaces, "let __wtime_pll_", id, " = unsafe { ", rt, "::read_u32(__wtime_pp_", src, ".add(4)) } as usize;\n");
        format(out, spaces, "let (_, __wtime_ptot_", id, ") = ", rt, "::checked_list_byte_len(__wtime_pll_", id, ", ", layout.size, ", ", layout.align, ");\n");
        if layout.cleanup {
            let i = temp;
            temp += 2;
            format(out, spaces, "for __wtime_pi_", i, " in 0..__wtime_pll_", id, " {\n");
            format(out, spaces, "    let __wtime_poff_", i, " = match __wtime_pi_", i, ".checked_mul(", layout.size, OFFSET_CHECK, "ptot_", id, " => v, _ => ::core::panic!(\"Canonical ABI list offset overflow\") };\n");
            format(out, spaces, "    let __wtime_pp_", i+1, ": *const u8 = unsafe { __wtime_plp_", id, ".add(__wtime_poff_", i, ") };\n");
            release_memory(out, doc, scope, element, rt, i+1, temp, indent+4);
            format(out, spaces, "}\n");
        }
        format(out, spaces, "unsafe { ", rt, "::dealloc_bytes(__wtime_plp_", id, ", __wtime_ptot_", id, ", ", layout.align, ") };\n");
    }
}

fn guest_discriminant(out: u8[>..]&, rt: const u8[:], layout: GuestLayout, ptr: const u8[:], src: i64) {
    if layout.definition >= 0 { out.append("u32::from("); }
    format(out, "unsafe { ", rt, "::read_u", layout.tag*8, "(", ptr, src, ") }");
    if layout.definition >= 0 { out.push(')'); }
}

fn memory_field(out: u8[..4096]&, label: const u8[:]) {
    var name: u8[>..] = [];
    rust_ident(name, label);
    out.append(name);
}

fn enum_arms(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, layout: GuestLayout) {
    out.append(" { ");
    for k in doc.typedefs[layout.definition].fields_len {
        format(out, k, " => ");
        guest_case(out, doc, scope, layout, k);
        out.append(", ");
    }
    out.append("_ => ::core::panic!(\"invalid enum discriminant\") }");
}

fn write_flags(out: u8[>..]&, rt: const u8[:], layout: GuestLayout, value: const u8[:], dst: i64, temp: i64&) {
    var args: u8[>..] = [];
    flags_encode(out, args, rt, layout.flat, layout.size, value, dst, temp);
}

fn read_flags(expr: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, rt: const u8[:], layout: GuestLayout, src: i64) {
    var label: u8[>..] = [];
    type_path(label, doc, scope, type_origin(doc, layout.definition));
    flags_decode(expr, rt, layout.flat, layout.size, label, true, src, true);
}
