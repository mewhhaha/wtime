//! First stage of direct lowering. Each validated instruction becomes a
//! six-byte operation. Variable-sized operands stay in the admission
//! projection, indexed in source order. No native code escapes validation.
use crate::x64::module;
use wtime_validate::{Immediate, Instruction};

// Packing avoids two padding bytes per operation. All fields are
// accessed by value, including the potentially unaligned operand.
#[repr(C, packed(2))]
#[derive(Clone, Copy)]
pub(super) struct Op {
    pub opcode: u16,
    // Index, block signature, memory offset, literal bits, or position
    // of a complex operand in the retained instruction slice.
    pub arg: u32,
}

/// Short-lived direct codegen input. Keep wide literal bits here so
/// tiering sessions retain only the original admission projection.
#[derive(Default)]
pub(in crate::x64::compile) struct Program {
    pub(super) ops: Vec<Op>,
    pub(super) literals: Vec<u64>,
    retained: u32,
}

impl Program {
    pub fn new(count: usize) -> Self {
        Self {
            ops: Vec::with_capacity(count),
            ..Self::default()
        }
    }

    #[inline(always)]
    pub fn visit(&mut self, ins: &Instruction) -> bool {
        let keep = module::needs_admission(ins);
        self.push(ins, self.retained);
        self.retained += u32::from(keep);
        keep
    }

    /// The non-projected path addresses complex operands in the original body.
    pub(super) fn lower_body(&mut self, instructions: &[Instruction]) {
        self.ops.clear();
        self.literals.clear();
        self.ops.reserve(instructions.len());
        for (pos, ins) in instructions.iter().enumerate() {
            self.push(ins, pos as u32);
        }
    }

    fn literal(&mut self, bits: u64) -> u32 {
        let index = self.literals.len() as u32;
        self.literals.push(bits);
        index
    }

    #[inline(always)]
    fn push(&mut self, ins: &Instruction, position: u32) {
        let opcode = ins.opcode;
        // A validated immediate already identifies the operand format.
        // Only scalar memory32 offsets fit the direct addressing mode.
        let arg = match &ins.immediate {
            Immediate::Index(i)
                if matches!(
                    opcode,
                    0xc | 0xd | 0x10 | 0x20..=0x24 | 0x3f | 0x40 | 0xfc0b
                ) =>
            {
                *i
            }
            Immediate::Block(b) if matches!(opcode, 2..=4) => {
                i32::try_from(*b).unwrap_or(i32::MIN) as u32
            }
            Immediate::BlockType(_) if matches!(opcode, 2..=4) => i32::MIN as u32,
            Immediate::MemArg { memory, offset, .. } if matches!(opcode, 0x28..=0x3e) => {
                if *memory == 0 {
                    u32::try_from(*offset).unwrap_or(u32::MAX)
                } else {
                    u32::MAX
                }
            }
            Immediate::I32(n) => *n as u32,
            Immediate::I64(n) => self.literal(*n as u64),
            Immediate::F32(bits) => *bits,
            Immediate::F64(bits) => self.literal(*bits),
            _ => position,
        };
        self.ops.push(Op { opcode, arg });
    }
}
