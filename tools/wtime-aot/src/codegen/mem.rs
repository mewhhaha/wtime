//! Rust emission for linear memory accesses and memory length tracking.

use super::abi::{ret_err_expr, try_suffix};
use super::function::{Emitter, Function};
use super::module::Module;
use super::{Res, Target};
use wtime_types::ValType;
use wtime_validate::{Immediate, Instruction};

impl Emitter {
    /// Refreshes `ml` (and `mf` in chunked 64-bit mode) after a call that may
    /// grow memory or after `memory.grow`, re-establishing LLVM's dominating
    /// `MIN_BYTES <= ml <= cap` range proof.
    pub(super) fn refresh_ml(&mut self, module: &Module) -> Res<()> {
        if !self.uses_ml {
            return Ok(());
        }
        let oob = ret_err_expr(self.ret_abi, "Trap::OutOfBounds")?;
        if module.memory64 {
            if module.fixed64.is_none() {
                self.line("ml = ctx.outer.fast();");
                if !module.flat64 {
                    self.line("mf = ctx.outer.is_flat();");
                    self.line(&format!("if ml > mb.len() {{ return {oob}; }}"));
                } else if module.cap64.is_some() {
                    if module.min_bytes > 0 {
                        self.line(&format!(
                            "if ml < MIN_BYTES || ml > CAP64 {{ return {oob}; }}"
                        ));
                    } else {
                        self.line(&format!("if ml > CAP64 {{ return {oob}; }}"));
                    }
                } else if module.min_bytes > 0 {
                    self.line(&format!(
                        "if ml < MIN_BYTES || ml > mb.len() {{ return {oob}; }}"
                    ));
                } else {
                    self.line(&format!("if ml > mb.len() {{ return {oob}; }}"));
                }
            }
        } else if module.fixed32.is_none() {
            self.line("ml = ctx.mem.len;");
            let max_expr = if module.target == Target::BlotCdylib {
                "mb.len()"
            } else {
                "CAP32"
            };
            if module.min_bytes > 0 {
                self.line(&format!(
                    "if ml < MIN_BYTES || ml > {max_expr} {{ return {oob}; }}"
                ));
            } else {
                self.line(&format!("if ml > {max_expr} {{ return {oob}; }}"));
            }
        }
        Ok(())
    }
}

impl Function<'_> {
    /// The length a memory access checks against: the constant of a fixed
    /// memory, otherwise the local `ml` kept by the prologue and `refresh_ml`.
    pub(super) fn ml(&self) -> String {
        if self.module.memory64 {
            match self.module.fixed64 {
                Some(bytes) => format!("{bytes}usize"),
                None => "ml".into(),
            }
        } else {
            match self.module.fixed32 {
                Some(bytes) => format!("{bytes}usize"),
                None => "ml".into(),
            }
        }
    }

    pub(super) fn address(&self, v: &str) -> String {
        if self.module.memory64 {
            format!("({v} as u64)")
        } else {
            format!("({v} as u32 as u64)")
        }
    }

    fn memarg(&self, i: &Instruction) -> Res<u64> {
        match i.immediate {
            Immediate::MemArg {
                memory: 0, offset, ..
            } => Ok(offset),
            _ => Err("memory instruction on another memory".into()),
        }
    }

    pub(super) fn load(&self, e: &mut Emitter, i: &Instruction) -> Res<()> {
        let ml = self.ml();
        let suf = try_suffix(e.ret_abi)?;
        let offset = self.memarg(i)?;
        let (a, _) = e.pop()?;
        // (bytes, result type, conversion of the loaded unsigned integer)
        let (n, t, conversion) = match i.opcode {
            0x28 => (4, ValType::I32, "{} as i32"),
            0x29 => (8, ValType::I64, "{} as i64"),
            0x2a => (4, ValType::F32, "f32::from_bits({})"),
            0x2b => (8, ValType::F64, "f64::from_bits({})"),
            0x2c => (1, ValType::I32, "{} as i8 as i32"),
            0x2d => (1, ValType::I32, "{} as i32"),
            0x2e => (2, ValType::I32, "{} as i16 as i32"),
            0x2f => (2, ValType::I32, "{} as i32"),
            0x30 => (1, ValType::I64, "{} as i8 as i64"),
            0x31 => (1, ValType::I64, "{} as i64"),
            0x32 => (2, ValType::I64, "{} as i16 as i64"),
            0x33 => (2, ValType::I64, "{} as i64"),
            0x34 => (4, ValType::I64, "{} as i32 as i64"),
            0x35 => (4, ValType::I64, "{} as i64"),
            0xfd00 => (16, ValType::V128, "{}"),
            op => return Err(format!("load {op:#x}")),
        };
        let loaded = if !self.module.memory64 && self.module.target == Target::BlotCdylib {
            format!("t!(m32s::l{}(mb, {ml}, {a} as u32, {offset}){suf})", n * 8)
        } else if !self.module.memory64 {
            format!("t!(m32::l{}(mb, {ml}, {a} as u32, {offset}){suf})", n * 8)
        } else if self.module.cap64.is_some() {
            format!(
                "t!(m64f::l{}::<CAP64>(mb, {ml}, {}, {offset}){suf})",
                n * 8,
                self.address(&a)
            )
        } else if self.module.flat64 || e.in_flat_region {
            format!(
                "t!(m64::fl{}(mb, {ml}, {}, {offset}){suf})",
                n * 8,
                self.address(&a)
            )
        } else {
            format!(
                "t!(m64::l{}(mb, {ml}, &ctx.outer, {}, {offset}){suf})",
                n * 8,
                self.address(&a)
            )
        };
        e.push(t, &conversion.replace("{}", &loaded))
    }

    pub(super) fn store(&self, e: &mut Emitter, i: &Instruction) -> Res<()> {
        let ml = self.ml();
        let suf = try_suffix(e.ret_abi)?;
        let offset = self.memarg(i)?;
        let (v, _) = e.pop()?;
        let (a, _) = e.pop()?;
        // (bytes, the stored unsigned integer)
        let (n, value) = match i.opcode {
            0x36 => (4, format!("{v} as u32")),
            0x37 => (8, format!("{v} as u64")),
            0x38 => (4, format!("{v}.to_bits()")),
            0x39 => (8, format!("{v}.to_bits()")),
            0x3a | 0x3c => (1, format!("{v} as u8")),
            0x3b | 0x3d => (2, format!("{v} as u16")),
            0x3e => (4, format!("{v} as u32")),
            0xfd0b => (16, v.to_string()),
            op => return Err(format!("store {op:#x}")),
        };
        let store = if !self.module.memory64 && self.module.target == Target::BlotCdylib {
            format!(
                "t!(m32s::s{}(mb, {ml}, {a} as u32, {offset}, {value}){suf});",
                n * 8
            )
        } else if !self.module.memory64 {
            format!(
                "t!(m32::s{}(mb, {ml}, {a} as u32, {offset}, {value}){suf});",
                n * 8
            )
        } else if self.module.cap64.is_some() {
            format!(
                "t!(m64f::s{}::<CAP64>(mb, {ml}, {}, {offset}, {value}){suf});",
                n * 8,
                self.address(&a)
            )
        } else if self.module.flat64 || e.in_flat_region {
            format!(
                "t!(m64::fs{}(mb, {ml}, {}, {offset}, {value}){suf});",
                n * 8,
                self.address(&a)
            )
        } else {
            format!(
                "t!(m64::s{}(mb, {ml}, &mut ctx.outer, {}, {offset}, {value}){suf});",
                n * 8,
                self.address(&a)
            )
        };
        e.line(&store);
        Ok(())
    }
}
