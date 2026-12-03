//! Pure-Rust x86-64 machine-code assembler (`#![forbid(unsafe_code)]`).
//!
//! Emits position-independent x86-64 + SSE2 + SSE4.1 + POPCNT + BMI1/ABM
//! machine code with local labels, forward/backward branch fixups, and
//! cross-section PC-relative relocations (`Func`, `Rodata`, `Helper`).

#![allow(dead_code)]

pub(super) mod outline;

use std::collections::HashMap;

mod avx;
mod control;
mod evex;
mod scalar;
mod sse;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum Gp {
    Rax = 0,
    Rcx = 1,
    Rdx = 2,
    Rbx = 3,
    Rsp = 4,
    Rbp = 5,
    Rsi = 6,
    Rdi = 7,
    R8 = 8,
    R9 = 9,
    R10 = 10,
    R11 = 11,
    R12 = 12,
    R13 = 13,
    R14 = 14,
    R15 = 15,
}

impl Gp {
    #[inline]
    pub const fn id(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn lo(self) -> u8 {
        (self as u8) & 7
    }

    #[inline]
    pub const fn hi(self) -> u8 {
        (self as u8) >> 3
    }

    pub const fn from_id(id: u8) -> Self {
        match id {
            0 => Gp::Rax,
            1 => Gp::Rcx,
            2 => Gp::Rdx,
            3 => Gp::Rbx,
            4 => Gp::Rsp,
            5 => Gp::Rbp,
            6 => Gp::Rsi,
            7 => Gp::Rdi,
            8 => Gp::R8,
            9 => Gp::R9,
            10 => Gp::R10,
            11 => Gp::R11,
            12 => Gp::R12,
            13 => Gp::R13,
            14 => Gp::R14,
            _ => Gp::R15,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum Xmm {
    Xmm0 = 0,
    Xmm1 = 1,
    Xmm2 = 2,
    Xmm3 = 3,
    Xmm4 = 4,
    Xmm5 = 5,
    Xmm6 = 6,
    Xmm7 = 7,
    Xmm8 = 8,
    Xmm9 = 9,
    Xmm10 = 10,
    Xmm11 = 11,
    Xmm12 = 12,
    Xmm13 = 13,
    Xmm14 = 14,
    Xmm15 = 15,
    Xmm16 = 16,
    Xmm17 = 17,
    Xmm18 = 18,
    Xmm19 = 19,
    Xmm20 = 20,
    Xmm21 = 21,
    Xmm22 = 22,
    Xmm23 = 23,
    Xmm24 = 24,
    Xmm25 = 25,
    Xmm26 = 26,
    Xmm27 = 27,
    Xmm28 = 28,
    Xmm29 = 29,
    Xmm30 = 30,
    Xmm31 = 31,
}

impl Xmm {
    #[inline]
    pub const fn id(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn lo(self) -> u8 {
        (self as u8) & 7
    }

    #[inline]
    pub const fn hi(self) -> u8 {
        ((self as u8) >> 3) & 1
    }

    #[inline]
    pub const fn hi4(self) -> u8 {
        (self as u8) >> 4
    }

    pub const fn from_id(id: u8) -> Self {
        match id {
            0 => Xmm::Xmm0,
            1 => Xmm::Xmm1,
            2 => Xmm::Xmm2,
            3 => Xmm::Xmm3,
            4 => Xmm::Xmm4,
            5 => Xmm::Xmm5,
            6 => Xmm::Xmm6,
            7 => Xmm::Xmm7,
            8 => Xmm::Xmm8,
            9 => Xmm::Xmm9,
            10 => Xmm::Xmm10,
            11 => Xmm::Xmm11,
            12 => Xmm::Xmm12,
            13 => Xmm::Xmm13,
            14 => Xmm::Xmm14,
            15 => Xmm::Xmm15,
            16 => Xmm::Xmm16,
            17 => Xmm::Xmm17,
            18 => Xmm::Xmm18,
            19 => Xmm::Xmm19,
            20 => Xmm::Xmm20,
            21 => Xmm::Xmm21,
            22 => Xmm::Xmm22,
            23 => Xmm::Xmm23,
            24 => Xmm::Xmm24,
            25 => Xmm::Xmm25,
            26 => Xmm::Xmm26,
            27 => Xmm::Xmm27,
            28 => Xmm::Xmm28,
            29 => Xmm::Xmm29,
            30 => Xmm::Xmm30,
            _ => Xmm::Xmm31,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Cond {
    O = 0x0,
    No = 0x1,
    B = 0x2,  // unsigned <
    Ae = 0x3, // unsigned >=
    E = 0x4,  // ==
    Ne = 0x5, // !=
    Be = 0x6, // unsigned <=
    A = 0x7,  // unsigned >
    S = 0x8,
    Ns = 0x9,
    P = 0xa,  // parity (NaN after ucomis*)
    Np = 0xb, // not parity
    L = 0xc,  // signed <
    Ge = 0xd, // signed >=
    Le = 0xe, // signed <=
    G = 0xf,  // signed >
}

impl Cond {
    #[inline]
    pub const fn invert(self) -> Self {
        match self {
            Cond::O => Cond::No,
            Cond::No => Cond::O,
            Cond::B => Cond::Ae,
            Cond::Ae => Cond::B,
            Cond::E => Cond::Ne,
            Cond::Ne => Cond::E,
            Cond::Be => Cond::A,
            Cond::A => Cond::Be,
            Cond::S => Cond::Ns,
            Cond::Ns => Cond::S,
            Cond::P => Cond::Np,
            Cond::Np => Cond::P,
            Cond::L => Cond::Ge,
            Cond::Ge => Cond::L,
            Cond::Le => Cond::G,
            Cond::G => Cond::Le,
        }
    }
}

/// Memory operand `[base + disp]` or `[base + index*scale + disp]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mem {
    BaseDisp {
        base: Gp,
        disp: i32,
    },
    BaseIndexDisp {
        base: Gp,
        index: Gp,
        scale: u8,
        disp: i32,
    },
}

impl Mem {
    #[inline]
    pub const fn base(base: Gp) -> Self {
        Mem::BaseDisp { base, disp: 0 }
    }

    #[inline]
    pub const fn base_disp(base: Gp, disp: i32) -> Self {
        Mem::BaseDisp { base, disp }
    }

    #[inline]
    pub const fn indexed(base: Gp, index: Gp, scale: u8, disp: i32) -> Self {
        assert!(matches!(scale, 1 | 2 | 4 | 8), "invalid x86-64 SIB scale");
        assert!(
            !matches!(index, Gp::Rsp),
            "x86-64 SIB cannot use RSP as index register"
        );
        Mem::BaseIndexDisp {
            base,
            index,
            scale,
            disp,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Label(pub u32);

/// Relocation target resolved when linking `.text` and `.rodata` into the ELF `.so`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelocTarget {
    /// Defined Wasm function (index into `Module::types`, i.e. `>= imports.len()` or import trampoline).
    Func(u32),
    /// Shared runtime helper function ID (resolved by `mod.rs`).
    Helper(u32),
    /// Byte offset inside `.rodata`.
    Rodata(u32),
    /// Byte offset inside local per-function `.rodata` blob (rebased when merging `.rodata`).
    LocalRodata(u32),
    /// Start virtual address of compiled guest Wasm functions inside `.text`.
    GuestCodeStart,
    /// End virtual address of compiled guest Wasm functions inside `.text`.
    GuestCodeEnd,
    /// Virtual address of the 64-byte writable `GuardState` tail in `PT_LOAD 2` (`--guard-pages`).
    GuardState,
    /// Virtual address of the post-link sorted GC `SafepointHeader` table in `.rodata` (GC modules only).
    GcSafepointHeader,
    /// Store metadata blob, placed independently from lookup tables.
    StoreMetadata,
}

/// A PC-relative 32-bit displacement inside emitted code:
/// `*(i32*)&code[patch_off] = (target_vaddr - (fn_vaddr + next_ip_off)) as i32`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reloc {
    pub patch_off: u32,
    pub next_ip_off: u32,
    pub target: RelocTarget,
}

/// A jump-table entry stored in local `.rodata` that holds `(label_vaddr - table_base_vaddr) as i32`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JumpTablePatch {
    pub rodata_off: u32,
    pub table_rodata_off: u32,
    pub label: Label,
}

/// Machine-code safepoint record emitted immediately after a GC-safepoint `call`.
///
/// `code_off` is the function-relative return address offset (adjusted automatically by
/// `finish_labels()` across both branch relaxation and loop-header alignment NOP padding).
/// `frame_caller_ret_off` equals `frame_size + used_callee_gp.len() * 8`: when unwinding from
/// this return address (`frame_rsp = ret_addr_rsp + 8`), the caller's return address sits at
/// `[frame_rsp + frame_caller_ret_off]`, and live GC/extern roots sit at `[frame_rsp + slot]`.
/// On x86-64 `StoreCdylib`, `live_callee_mask` (5 bits for `[Rbx, Rbp, R12, R13, R14]`) lists
/// live traced GC/extern refs kept in callee-saved GP registers across a call, and
/// `pushed_callee_mask` lists the subset pushed in canonical order at `[caller_ret_rsp - 8*(pos+1)]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SafepointRecord {
    pub code_off: u32,
    pub frame_caller_ret_off: u32,
    pub gc_slots: Vec<i32>,
    pub ext_slots: Vec<i32>,
    pub live_callee_mask: u8,
    pub pushed_callee_mask: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FixupKind {
    Jmp,
    Jcc(u8),
    LeaRip,
}

#[derive(Clone, Copy, Debug)]
struct LocalFixup {
    inst_off: u32,
    patch_off: u32,
    next_ip_off: u32,
    label: Label,
    kind: FixupKind,
}

#[derive(Clone, Copy)]
pub(super) struct FragmentPatch {
    pub patch_off: u32,
    pub next_ip_off: u32,
    pub target_off: u32,
}

pub struct Asm {
    outlining: Option<Box<outline::Recorder>>,
    pub code: Vec<u8>,
    pub(super) layout_profiled: bool,
    // Canonical reachable RPO, with both endpoints resolved after branch relaxation.
    pub(super) block_labels: Vec<(Label, Label)>,
    fragment_split: Option<Label>,
    pub(super) fragment_patches: Vec<FragmentPatch>,
    /// Pre-relaxation byte length of `code` charged to `CompileBudget` during emission
    /// (recorded by `finish_labels()` so warm incremental reuse charges identical code caps).
    pub pre_relax_code_len: u32,
    pub relocs: Vec<Reloc>,
    pub local_rodata: Vec<u8>,
    pub jt_patches: Vec<JumpTablePatch>,
    /// GC safepoint records emitted after safepoint `call`s (empty for non-GC modules).
    pub safepoints: Vec<SafepointRecord>,
    /// Optional DWARF `.eh_frame`/`.debug_line` metadata (`Some` only when `debug_info == true`).
    pub debug_info: Option<crate::x64::dwarf::FnDebugInfo>,
    labels: Vec<Option<u32>>,
    /// Optional per-label code alignment (`0` = none, `16` = loop header, `32` = hot AVX2 loop).
    align_labels: Vec<u8>,
    pub(super) suppress_loop_alignment: bool,
    /// True when at least one label requested 32-byte alignment (so the linker aligns the function to 32B).
    pub has_align32: bool,
    /// When true (`x64-v3`/`x64-v4`), basic FP/V128 moves, loads, stores, and RIP ops emit VEX encodings
    /// automatically so functions never mix legacy SSE and VEX instructions.
    pub use_vex: bool,
    /// When true, the function emits wide 256/512-bit YMM/ZMM instructions without per-op
    /// `vzeroupper`, so `vzeroupper` is inserted automatically before `ret`, calls, tail-calls,
    /// and any legacy non-VEX SSE instruction.
    pub guard_legacy_sse_vzeroupper: bool,
    fixups: Vec<LocalFixup>,
    f32_pool: HashMap<u32, u32>,
    f64_pool: HashMap<u64, u32>,
}

impl Default for Asm {
    fn default() -> Self {
        Self::new()
    }
}
