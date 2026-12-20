namespace wrt;

import types.error;
import types.types;
import runtime.store;

fn scalar_memory_width(op: u16) -> u8 {
    // Loads 0x28..0x35 and stores 0x36..0x3e in opcode order.
    let widths: u8[23] = [4,8,4,8,1,1,2,2,1,1,2,2,4,4, 4,8,4,8,1,2,1,2,4];
    if op < 0x28 || op > 0x3e { return 0; }
    return widths[op-0x28];
}

// Both source execution and verified compact accesses use these scalar
// operations. The caller has already checked address addition.
fn scalar_load(s: Store&, mem_addr: u32, ea: u64, op: u16) -> wtype::Error {
    if op == 0x28 {
        let v, e = mem_load_u32(s, mem_addr, ea);
        if wtype::err_is_ok(e) { s.stack.push(wtype::val_u32(v)); }
        return e;
    } else if op == 0x29 {
        let v, e = mem_load_u64(s, mem_addr, ea);
        if wtype::err_is_ok(e) { s.stack.push(wtype::val_u64(v)); }
        return e;
    } else if op == 0x2A {
        let v, e = mem_load_u32(s, mem_addr, ea);
        if wtype::err_is_ok(e) { s.stack.push(wtype::val_f32_bits(v)); }
        return e;
    } else if op == 0x2B {
        let v, e = mem_load_u64(s, mem_addr, ea);
        if wtype::err_is_ok(e) { s.stack.push(wtype::val_f64_bits(v)); }
        return e;
    } else if op == 0x2C {
        let v, e = mem_load_u8(s, mem_addr, ea);
        if wtype::err_is_ok(e) { s.stack.push(wtype::val_i32((v as! i8))); }
        return e;
    } else if op == 0x2D {
        let v, e = mem_load_u8(s, mem_addr, ea);
        if wtype::err_is_ok(e) { s.stack.push(wtype::val_u32(v)); }
        return e;
    } else if op == 0x2E {
        let v, e = mem_load_u16(s, mem_addr, ea);
        if wtype::err_is_ok(e) { s.stack.push(wtype::val_i32((v as! i16))); }
        return e;
    } else if op == 0x2F {
        let v, e = mem_load_u16(s, mem_addr, ea);
        if wtype::err_is_ok(e) { s.stack.push(wtype::val_u32(v)); }
        return e;
    } else if op == 0x30 {
        let v, e = mem_load_u8(s, mem_addr, ea);
        if wtype::err_is_ok(e) { s.stack.push(wtype::val_i64((v as! i8))); }
        return e;
    } else if op == 0x31 {
        let v, e = mem_load_u8(s, mem_addr, ea);
        if wtype::err_is_ok(e) { s.stack.push(wtype::val_u64(v)); }
        return e;
    } else if op == 0x32 {
        let v, e = mem_load_u16(s, mem_addr, ea);
        if wtype::err_is_ok(e) { s.stack.push(wtype::val_i64((v as! i16))); }
        return e;
    } else if op == 0x33 {
        let v, e = mem_load_u16(s, mem_addr, ea);
        if wtype::err_is_ok(e) { s.stack.push(wtype::val_u64(v)); }
        return e;
    } else if op == 0x34 {
        let v, e = mem_load_u32(s, mem_addr, ea);
        if wtype::err_is_ok(e) { s.stack.push(wtype::val_i64((v as! i32))); }
        return e;
    } else {
        let v, e = mem_load_u32(s, mem_addr, ea);
        if wtype::err_is_ok(e) { s.stack.push(wtype::val_u64(v)); }
        return e;
    }
}

fn scalar_store(s: Store&, mem_addr: u32, ea: u64, op: u16, val: wtype::Value) -> wtype::Error {
    if op == 0x36 || op == 0x38 || op == 0x3E {
        return mem_store_u32(s, mem_addr, ea, wtype::val_as_u32(val));
    } else if op == 0x37 || op == 0x39 {
        return mem_store_u64(s, mem_addr, ea, wtype::val_as_u64(val));
    } else if op == 0x3A || op == 0x3C {
        return mem_store_u8(s, mem_addr, ea, val.lo as! u8);
    } else {
        return mem_store_u16(s, mem_addr, ea, val.lo as! u16);
    }
}
