mod differential;
mod execution;
mod memory;
mod simd;

use super::op::RegOp;
use super::{get_or_compile_ref, is_admitted};
use crate::{Config, Engine, ExecutionPolicy, External, FeatureSet, Linker, RunOutcome};
use crate::{ErrorKind, RefValue, Store, V128, ValType, Value, trap};
use std::sync::Arc;

fn leb_u32(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn sec(id: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![id];
    leb_u32(&mut out, payload.len() as u32);
    out.extend_from_slice(payload);
    out
}

fn body(locals: &[(u32, u8)], code: &[u8]) -> Vec<u8> {
    let mut p = Vec::new();
    leb_u32(&mut p, locals.len() as u32);
    for &(c, t) in locals {
        leb_u32(&mut p, c);
        p.push(t);
    }
    p.extend_from_slice(code);
    p.push(0x0b);
    let mut out = Vec::new();
    leb_u32(&mut out, p.len() as u32);
    out.extend_from_slice(&p);
    out
}

fn wasm_mod(secs: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"\x00asm\x01\x00\x00\x00".to_vec();
    for s in secs {
        out.extend_from_slice(s);
    }
    out
}

fn simd_op(code: &mut Vec<u8>, sub: u32) {
    code.push(0xfd);
    leb_u32(code, sub);
}
