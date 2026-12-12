//! Shared compact input to direct and SSA lowering. Each validated instruction becomes a
//! six-byte operation. Variable-sized operands stay in the admission
//! projection, indexed in source order. No native code escapes validation.
use crate::x64::module;
use wtime_validate::{FunctionBody, Immediate, Instruction};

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

/// Short-lived codegen input. Keep wide literal bits here so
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

    /// One representation for the two consumers. Preserve extended
    /// operands in the projection. A memory offset that cannot be
    /// represented directly uses the same sentinel as a secondary memory.
    #[inline(always)]
    pub fn visit(&mut self, ins: &Instruction) -> bool {
        let keep = module::needs_admission(ins)
            || matches!(ins.immediate, Immediate::MemArg { offset, .. } if offset >= u32::MAX as u64);
        self.push(ins, self.retained);
        self.retained += u32::from(keep);
        keep
    }

    /// Reuse one instruction buffer per SSA worker. Only already-validated
    /// scalar operations can be packed here. Scalar alignment hints are
    /// immaterial to x64 lowering. Complex operands stay lossless.
    pub fn expand(&self, projection: &FunctionBody, scratch: &mut FunctionBody) {
        scratch.locals.clone_from(&projection.locals);
        scratch.span = projection.span;
        scratch.instructions.clear();
        scratch.instructions.reserve(self.ops.len());
        let mut extended = projection.instructions.iter();
        for &Op { opcode, arg } in &self.ops {
            let immediate = match opcode {
                2..=4 if matches!(arg as i32, -64 | -4..=-1) => Immediate::Block(arg as i32 as i64),
                0xc | 0xd | 0x20..=0x22 => Immediate::Index(arg),
                0x28..=0x3e if arg != u32::MAX => Immediate::MemArg {
                    memory: 0,
                    offset: arg as u64,
                    align: 0,
                },
                0x41 => Immediate::I32(arg as i32),
                0x42 => Immediate::I64(self.literals[arg as usize] as i64),
                0x43 => Immediate::F32(arg),
                0x44 => Immediate::F64(self.literals[arg as usize]),
                0 | 1 | 5 | 0xb | 0xf | 0x1a | 0x1b | 0x45..=0xc4 => Immediate::None,
                _ => {
                    let ins = extended
                        .next()
                        .expect("extended operand missing from projection");
                    assert_eq!(ins.opcode, opcode);
                    scratch.instructions.push(ins.clone());
                    continue;
                }
            };
            scratch.instructions.push(Instruction { opcode, immediate });
        }
        assert!(extended.next().is_none());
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
