namespace wrt;

import std;
import types.error;
import types.types;
import runtime.store;
import runtime.exec;
import runtime.invoke;
import runtime.perf;
import runtime.compact_groups;

// A group may keep two integer operands in temporaries. Charge their
// logical height at each source boundary, before executing the operation.
fn compact_tick(s: Store&, height: i64) -> wtype::Error {
    if store_is_cancelled(s) { return wtype::err_new(wtype::ErrorKind.ResourceLimit,"execution cancelled"); }
    if s.fuel_active {
        if s.fuel_remaining == 0 { return wtype::err_new(wtype::ErrorKind.ResourceLimit,"fuel exhausted"); }
        s.fuel_remaining -= 1;
    }
    if height > s.limits.max_stack_height {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit,"operand stack limit");
    }
    let counters = s.perf;
    if counters {
        counter_add(counters.source_dispatches,1);
        counter_add(counters.compact_steps,1);
    }
    return wtype::err_ok();
}

fn compact_pending(s: Store&, height: i64, left: u32, right: u32) {
    if height >= 1 { s.stack.push(wtype::val_u32(left)); }
    if height == 2 { s.stack.push(wtype::val_u32(right)); }
}

// The dispatch loop has charged the first local.get and advanced the pc.
// If an interior observation or limit would interfere, execute only that
// instruction. Poll is the caller's interruption hook at a source boundary.
fn execute_compact_fusion<Poll>(s: Store&, p: CompactPattern) -> wtype::Error {
    let fi = s.frames.len-1;
    if fi < 0 || (p.length != 3 && p.length != 4) {
        return wtype::err_trap(wtype::TrapCode.Other,"unverified fusion pattern");
    }
    let frame = s.frames[fi];
    let base = frame.locals_base;
    if p.input >= frame.locals_count || s.locals[base+p.input].kind != wtype::ValKind.I32 {
        return wtype::err_trap(wtype::TrapCode.Other,"unverified fusion local type");
    }
    let req = s.cursor_request;
    let observe = req.pending && req.addr == frame.func_addr && req.generation == s.funcs[frame.func_addr].generation &&
        req.pc > p.first && req.pc < p.first+p.length;
    if observe || (s.fuel_active && s.fuel_remaining < (p.length-1) as u64) ||
       s.limits.max_stack_height-s.stack.len < 2 || frame.ip-frame.entry_ip != p.first+1 {
        s.stack.push(s.locals[base+p.input]);
        return wtype::err_ok();
    }
    var left = wtype::val_as_u32(s.locals[base+p.input]);
    var right: u32 = 0;
    var height: i64 = 1;
    for stage in 1..p.length {
        Poll(p.first+stage);
        let err = compact_tick(s,s.stack.len+height);
        if !wtype::err_is_ok(err) {
            compact_pending(s,height,left,right);
            return err;
        }
        s.frames[fi].ip += 1;
        if stage == 1 {
            if p.length == 3 {
                if p.rhs >= frame.locals_count || s.locals[base+p.rhs].kind != wtype::ValKind.I32 {
                    return wtype::err_trap(wtype::TrapCode.Other,"unverified fusion local type");
                }
                right = wtype::val_as_u32(s.locals[base+p.rhs]);
            } else { right = p.rhs; }
            height = 2;
        } else if stage == 2 {
            left += right;
            height = 1;
        } else {
            if p.output >= frame.locals_count { return wtype::err_trap(wtype::TrapCode.Other,"fusion output local index"); }
            s.locals[base+p.output] = wtype::val_u32(left);
            height = 0;
        }
    }
    compact_pending(s,height,left,right);
    return wtype::err_ok();
}

// A successful leaf call needs no separate frame. On interruption the
// argument becomes local zero in a real frame above the untouched caller.
// A declined call leaves the stack and budget for ordinary dispatch.
fn try_compact_leaf<Poll>(eng: const Engine&, s: Store&, leaves: const CompactLeaves&,
        caller: i64, f: FuncHandle) -> bool,wtype::Error {
    if s.engine_id != eng.engine_id || !func_handle_valid(s,f) {
        return false,wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle");
    }
    let target = s.funcs[f.addr];
    let body = target.local_idx;
    if target.is_host || target.inst_id != caller || leaves.engine != eng.engine_id ||
       !module_handle_valid(eng,leaves.source) || leaves.source.index != target.mod_id ||
       body < 0 || body >= leaves.entries.len || leaves.entries[body].body != body {
        return false,wtype::err_ok();
    }
    let leaf = leaves.entries[body];
    let start = s.stack.len-1;
    if start < 0 { return false,wtype::err_trap(wtype::TrapCode.Other,"call stack underflow"); }
    if s.frames.len >= s.limits.max_call_depth {
        return false,wtype::err_new(wtype::ErrorKind.ResourceLimit,"call depth exhausted");
    }
    let req = s.cursor_request;
    if (s.fuel_active && s.fuel_remaining < 6) || start+2 > s.limits.max_stack_height ||
       (req.pending && req.addr == f.addr && req.generation == f.generation) {
        return false,wtype::err_ok();
    }
    if s.stack[start].kind != wtype::ValKind.I32 {
        return false,wtype::err_new(wtype::ErrorKind.Host,"argument type mismatch");
    }
    let argument = s.stack.pop();
    var left: u32 = 0;
    var right: u32 = 0;
    var height: i64 = 0;
    for pc in 6 {
        Poll(pc);
        let err = compact_tick(s,start+height);
        if !wtype::err_is_ok(err) {
            s.stack.push(argument);
            let restored = push_guest_frame(eng,s,f.addr,start);
            if !wtype::err_is_ok(restored) { return false,restored; }
            s.frames[s.frames.len-1].ip += pc;
            compact_pending(s,height,left,right);
            return false,err;
        }
        if pc == 0 { left = wtype::val_as_u32(argument); height = 1; }
        else if pc == 1 { right = leaf.multiplier; height = 2; }
        else if pc == 2 { left *= right; height = 1; }
        else if pc == 3 { right = leaf.addend; height = 2; }
        else if pc == 4 { left += right; height = 1; }
    }
    s.stack.push(wtype::val_u32(left));
    return true,wtype::err_ok();
}
