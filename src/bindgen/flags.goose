namespace wbind;

import std;
import component.wit;
import bindgen.ident;

// Host and guest bindings expose identical flags operations. The canonical
// memory representation uses u8/u16 for small sets and 32-bit words otherwise.
fn emit_flags(out: u8[>..]&, doc: const wcomp::WitDoc&, td: wcomp::WitTypeDef, name: const u8[:], serde: bool) {
    let n = td.fields_len;
    let words = (n+31)/32;
    let wide = words > 2;
    var ty: u8[>..] = [];
    rust_ident(ty, name, IdentCase.Camel);
    var storage: u8[>..] = [];
    if wide { format(storage, "[u32; ", words, "]"); }
    else { storage.append(if words == 2 { "u64" } else { "u32" }); }
    format(out, "    /// Generated from WIT flags \x60", name, "\x60.\n    #[derive(::core::clone::Clone, ::core::marker::Copy, ::core::fmt::Debug, ");
    if !wide { out.append("::core::default::Default, "); }
    out.append("::core::cmp::PartialEq, ::core::cmp::Eq, ::core::hash::Hash");
    if serde { out.append(", serde::Serialize, serde::Deserialize"); }
    format(out, ")]\n    pub struct ", ty, "(pub ", storage, ");\n");
    if wide { format(out, "    impl ::core::default::Default for ", ty, " {\n        fn default() -> Self { Self::empty() }\n    }\n"); }
    format(out, "    impl ", ty, " {\n");
    var used = Names {};
    for i in n {
        let field = wcomp::wit_str(doc, doc.params[td.fields_start+i].name);
        var base: u8[>..] = [];
        rust_ident(base, field, IdentCase.Flag);
        let id = unique(used, base);
        format(out, "        /// Flag \x60", field, "\x60 (bit ", i, ").\n        pub const ", at_name(used, id), ": Self = Self(");
        if wide {
            out.push('[');
            for j in words {
                if j > 0 { out.append(", "); }
                if i/32 == j { format(out, "1u32 << ", i%32); }
                else { out.append("0u32"); }
            }
            out.push(']');
        } else { format(out, "1", storage, " << ", i); }
        out.append(");\n");
    }
    out.append("        /// Returns an empty flags set.\n        pub const fn empty() -> Self { Self(");
    if wide { format(out, "[0u32; ", words, "]) }\n        /// Returns the raw bit words.\n"); }
    else { out.append("0) }\n        /// Returns the raw bit representation.\n"); }
    format(out, "        pub const fn bits(self) -> ", storage, " { self.0 }\n");
    out.append("        /// Returns \x60true\x60 if all bits in \x60other\x60 are set in \x60self\x60.\n        pub const fn contains(self, other: Self) -> bool { ");
    if wide {
        for j in words {
            if j != 0 { out.append(" && "); }
            format(out, "(self.0[", j, "] & other.0[", j, "]) == other.0[", j, "]");
        }
    } else { out.append("(self.0 & other.0) == other.0"); }
    out.append(" }\n        /// Inserts all bits from \x60other\x60 into \x60self\x60.\n        pub fn insert(&mut self, other: Self) { ");
    if wide { format(out, "let mut i = 0; while i < ", words, " { self.0[i] |= other.0[i]; i += 1; }"); }
    else { out.append("self.0 |= other.0;"); }
    out.append(" }\n        /// Removes all bits in \x60other\x60 from \x60self\x60.\n        pub fn remove(&mut self, other: Self) { ");
    if wide { format(out, "let mut i = 0; while i < ", words, " { self.0[i] &= !other.0[i]; i += 1; }"); }
    else { out.append("self.0 &= !other.0;"); }
    out.append(" }\n    }\n");
    for i in 2 {
        let op = if i == 0 { "|" } else { "&" };
        let suffix = if i == 0 { "Or" } else { "And" };
        let method = if i == 0 { "bitor" } else { "bitand" };
        var body: u8[>..] = [];
        if wide {
            if i == 0 { body.append("self.insert(rhs);"); }
            else { format(body, "let mut i = 0; while i < ", words, " { self.0[i] &= rhs.0[i]; i += 1; }"); }
        }
        format(out, "    impl ::core::ops::Bit", suffix, " for ", ty, " {\n        type Output = Self;\n        fn ", method, "(");
        if wide { format(out, "mut self, rhs: Self) -> Self { ", body, " self"); }
        else { format(out, "self, rhs: Self) -> Self { Self(self.0 ", op, " rhs.0)"); }
        format(out, " }\n    }\n    impl ::core::ops::Bit", suffix, "Assign for ", ty, " {\n        fn ", method, "_assign(&mut self, rhs: Self) { ");
        if wide { out.append(body); }
        else { format(out, "self.0 ", op, "= rhs.0;"); }
        out.append(" }\n    }\n");
    }
}

fn flags_decode(out: u8[>..]&, rt: const u8[:], words: i64, size: i64, name: const u8[:], memory: bool, slot: i64, importing: bool) {
    out.append(name);
    out.push('(');
    if words > 2 { out.push('['); }
    for i in words {
        if i > 0 { out.append(if words == 2 { " | (" } else { ", " }); }
        if words == 2 { out.append("u64::from("); }
        if memory {
            if size < 4 { out.append("u32::from("); }
            format(out, "unsafe { ", rt, "::read_u", if size < 4 { size*8 } else { 32 }, "(__wtime_src_", slot);
            if i > 0 { format(out, ".add(", i*4, ")"); }
            out.append(") }");
            if size < 4 { out.push(')'); }
        } else if importing { out.append("(__wtime_raw_ret) as u32"); }
        else { format(out, "(__wtime_arg", slot+i, ") as u32"); }
        if words == 2 {
            out.push(')');
            if i == 1 { out.append(" << 32)"); }
        }
    }
    if words > 2 { out.push(']'); }
    out.push(')');
}

fn flags_encode(out: u8[>..]&, args: u8[>..]&, rt: const u8[:], words: i64, size: i64, raw: const u8[:], dst: i64, temp: i64&) {
    let memory = dst >= 0;
    if words == 1 {
        if memory { format(out, "    unsafe { ", rt, "::write_u", size*8, "(__wtime_dst_", dst, ", (", raw, ").bits() as u", size*8, ") };\n"); }
        else { format(args, "(", raw, ").bits() as i32"); }
        return;
    }
    var name: u8[>..] = [];
    format(name, if memory { "__wtime_flm_" } else { "__wtime_fl_" }, temp);
    temp += 1;
    format(out, "    let ", name, " = (", raw, ").bits();\n");
    if memory { out.append("    unsafe { "); }
    for i in words {
        var value: u8[>..] = [];
        if words > 2 { format(value, name, "[", i, "]"); }
        else if i == 0 { format(value, name, " as u32"); }
        else { format(value, "(", name, " >> 32) as u32"); }
        if memory {
            format(out, rt, "::write_u32(__wtime_dst_", dst);
            if i != 0 { format(out, ".add(", i*4, ")"); }
            format(out, ", ", value, "); ");
        } else {
            if i > 0 { args.append(", "); }
            format(args, value, " as i32");
        }
    }
    if memory { out.append("}\n"); }
}
