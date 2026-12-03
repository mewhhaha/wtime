//! Pure-Rust (`#![forbid(unsafe_code)]`) DWARF `.eh_frame` (CIE + FDE unwind tables)
//! and DWARF v4 `.debug_line` (native PC -> Wasm function index / bytecode offset)
//! emitters shared by `--backend x64` and `--backend aarch64`.

use super::asm::Gp;

/// Target architecture for DWARF CFI and line-number emission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DwarfArch {
    X86_64,
    AArch64,
}

/// Maps an x86-64 `Gp` register (ModRM numbering) to its System V AMD64 DWARF register number.
#[inline]
pub const fn x64_gp_dwarf_reg(g: Gp) -> u8 {
    match g {
        Gp::Rax => 0,
        Gp::Rdx => 1,
        Gp::Rcx => 2,
        Gp::Rbx => 3,
        Gp::Rsi => 4,
        Gp::Rdi => 5,
        Gp::Rbp => 6,
        Gp::Rsp => 7,
        Gp::R8 => 8,
        Gp::R9 => 9,
        Gp::R10 => 10,
        Gp::R11 => 11,
        Gp::R12 => 12,
        Gp::R13 => 13,
        Gp::R14 => 14,
        Gp::R15 => 15,
    }
}

/// Compact prologue/cold-stub CFA unwind event captured during lowering and kept exact
/// across x86-64 branch relaxation and loop-header alignment padding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnwindAction {
    /// Update CFA offset from current CFA register: `DW_CFA_def_cfa_offset(cfa_offset)`.
    DefCfaOffset { code_off: u32, cfa_offset: u32 },
    /// Update CFA base register and offset: `DW_CFA_def_cfa(dwarf_reg, cfa_offset)`.
    DefCfa {
        code_off: u32,
        dwarf_reg: u8,
        cfa_offset: u32,
    },
    /// Record `dwarf_reg` saved at `CFA - neg_offset` (`neg_offset` must be a multiple of 8).
    SaveReg {
        code_off: u32,
        dwarf_reg: u8,
        neg_offset: u32,
    },
}

impl UnwindAction {
    #[inline]
    pub const fn code_off(self) -> u32 {
        match self {
            Self::DefCfaOffset { code_off, .. }
            | Self::DefCfa { code_off, .. }
            | Self::SaveReg { code_off, .. } => code_off,
        }
    }

    #[inline]
    pub fn code_off_mut(&mut self) -> &mut u32 {
        match self {
            Self::DefCfaOffset { code_off, .. }
            | Self::DefCfa { code_off, .. }
            | Self::SaveReg { code_off, .. } => code_off,
        }
    }
}

/// Per-function unwind and prologue-end metadata captured when `debug_info == true`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FnDebugInfo {
    pub unwind_actions: Vec<UnwindAction>,
    pub prologue_end_off: u32,
}

/// Pre-link input for one compiled function entry in `.eh_frame` and `.debug_line`.
#[derive(Clone, Copy, Debug)]
pub struct DebugFnInput<'a> {
    pub wasm_func_idx: u32,
    pub wasm_body_off: u32,
    pub text_off: u64,
    pub code_len: u32,
    pub info: Option<&'a FnDebugInfo>,
}

/// Pre-planned `.eh_frame` section whose byte length is final before ELF layout planning,
/// with PC-relative `initial_location` patches resolved once `eh_frame_vaddr` and `text_vaddr` are known.
pub struct PlannedEhFrame {
    bytes: Vec<u8>,
    /// `(field_off_in_eh_frame, fn_text_off)` pairs for `DW_EH_PE_pcrel | DW_EH_PE_sdata4` patching.
    patches: Vec<(usize, u64)>,
}

impl PlannedEhFrame {
    #[inline]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Resolves all FDE `initial_location` fields (`DW_EH_PE_pcrel | DW_EH_PE_sdata4`) against
    /// final ELF virtual addresses and returns the finalized `.eh_frame` section bytes.
    pub fn finalize(mut self, eh_frame_vaddr: u64, text_vaddr: u64) -> Result<Vec<u8>, String> {
        for (field_off, fn_text_off) in self.patches {
            let field_va = eh_frame_vaddr
                .checked_add(field_off as u64)
                .ok_or("dwarf: .eh_frame field vaddr overflow")?;
            let target_va = text_vaddr
                .checked_add(fn_text_off)
                .ok_or("dwarf: .eh_frame target vaddr overflow")?;
            let rel = i128::from(target_va) - i128::from(field_va);
            let rel32 = i32::try_from(rel)
                .map_err(|_| "dwarf: .eh_frame PC-relative offset exceeds sdata4 range")?;
            self.bytes[field_off..field_off + 4].copy_from_slice(&rel32.to_le_bytes());
        }
        Ok(self.bytes)
    }
}

fn push_uleb128(out: &mut Vec<u8>, mut val: u64) {
    loop {
        let mut byte = (val & 0x7f) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

fn push_sleb128(out: &mut Vec<u8>, mut val: i64) {
    loop {
        let mut byte = (val & 0x7f) as u8;
        val >>= 7;
        let done = (val == 0 && (byte & 0x40) == 0) || (val == -1 && (byte & 0x40) != 0);
        if !done {
            byte |= 0x80;
        }
        out.push(byte);
        if done {
            break;
        }
    }
}

fn push_cfa_advance(out: &mut Vec<u8>, delta_units: u32) {
    if delta_units == 0 {
        return;
    }
    if delta_units <= 63 {
        // DW_CFA_advance_loc (high 2 bits = 0x01)
        out.push(0x40 | (delta_units as u8));
    } else if delta_units <= u8::MAX as u32 {
        // DW_CFA_advance_loc1
        out.push(0x02);
        out.push(delta_units as u8);
    } else if delta_units <= u16::MAX as u32 {
        // DW_CFA_advance_loc2
        out.push(0x03);
        out.extend_from_slice(&(delta_units as u16).to_le_bytes());
    } else {
        // DW_CFA_advance_loc4
        out.push(0x04);
        out.extend_from_slice(&delta_units.to_le_bytes());
    }
}

fn push_cfa_offset(out: &mut Vec<u8>, dwarf_reg: u8, factored_off: u64) {
    if dwarf_reg <= 63 {
        // DW_CFA_offset (high 2 bits = 0x02)
        out.push(0x80 | dwarf_reg);
        push_uleb128(out, factored_off);
    } else {
        // DW_CFA_offset_extended (0x05)
        out.push(0x05);
        push_uleb128(out, u64::from(dwarf_reg));
        push_uleb128(out, factored_off);
    }
}

fn finish_record_8byte_aligned(out: &mut Vec<u8>, len_pos: usize) -> Result<(), String> {
    while !(out.len() - len_pos).is_multiple_of(8) {
        out.push(0x00); // DW_CFA_nop
    }
    let body_len = out.len() - len_pos - 4;
    let body_len_u32 = u32::try_from(body_len).map_err(|_| "dwarf: CIE/FDE record exceeds u32")?;
    out[len_pos..len_pos + 4].copy_from_slice(&body_len_u32.to_le_bytes());
    Ok(())
}

/// Plans a standards-compliant `.eh_frame` section containing one CIE (`"zR"`, encoding
/// `DW_EH_PE_pcrel | DW_EH_PE_sdata4 = 0x1b`) and one FDE per compiled function, sorted by
/// ascending `text_off` and terminated with a 4-byte zero sentinel.
pub fn plan_eh_frame(arch: DwarfArch, fns: &[DebugFnInput<'_>]) -> Result<PlannedEhFrame, String> {
    let mut sorted: Vec<DebugFnInput<'_>> =
        fns.iter().copied().filter(|f| f.code_len > 0).collect();
    sorted.sort_unstable_by_key(|f| f.text_off);

    let (code_align, ra_reg): (u32, u8) = match arch {
        DwarfArch::X86_64 => (1, 16),  // RIP
        DwarfArch::AArch64 => (4, 30), // X30 (LR)
    };

    let mut out = Vec::with_capacity(64 + sorted.len() * 48);
    let mut patches = Vec::with_capacity(sorted.len());

    // ---- CIE at offset 0 ----
    let cie_len_pos = out.len();
    out.extend_from_slice(&0u32.to_le_bytes()); // length placeholder
    out.extend_from_slice(&0u32.to_le_bytes()); // CIE_id == 0
    out.push(1); // Version 1 (standard Linux ELF .eh_frame CIE with "zR" augmentation)
    out.extend_from_slice(b"zR\0"); // Augmentation string
    push_uleb128(&mut out, u64::from(code_align)); // Code alignment factor
    push_sleb128(&mut out, -8); // Data alignment factor (-8)
    push_uleb128(&mut out, u64::from(ra_reg)); // Return address column
    push_uleb128(&mut out, 1); // Augmentation data length = 1
    out.push(0x1b); // FDE encoding: DW_EH_PE_pcrel (0x10) | DW_EH_PE_sdata4 (0x0b)
    // Initial CFA instructions
    match arch {
        DwarfArch::X86_64 => {
            // DW_CFA_def_cfa: r7 (rsp) ofs 8
            out.push(0x0c);
            push_uleb128(&mut out, 7);
            push_uleb128(&mut out, 8);
            // DW_CFA_offset: r16 (rip) at cfa - 8 (factored 1 * -8)
            push_cfa_offset(&mut out, 16, 1);
        }
        DwarfArch::AArch64 => {
            // DW_CFA_def_cfa: r31 (sp) ofs 0
            out.push(0x0c);
            push_uleb128(&mut out, 31);
            push_uleb128(&mut out, 0);
        }
    }
    finish_record_8byte_aligned(&mut out, cie_len_pos)?;

    // ---- One FDE per function ----
    for f in &sorted {
        let fde_len_pos = out.len();
        out.extend_from_slice(&0u32.to_le_bytes()); // length placeholder
        let cie_ptr_off = u32::try_from(out.len()).map_err(|_| "dwarf: .eh_frame exceeds u32")?;
        out.extend_from_slice(&cie_ptr_off.to_le_bytes()); // CIE pointer (back to offset 0)
        let pc_begin_off = out.len();
        out.extend_from_slice(&0i32.to_le_bytes()); // initial_location (patched in finalize)
        patches.push((pc_begin_off, f.text_off));
        out.extend_from_slice(&f.code_len.to_le_bytes()); // address_range
        push_uleb128(&mut out, 0); // augmentation data length = 0

        if let Some(info) = f.info
            && !info.unwind_actions.is_empty()
        {
            let mut actions = info.unwind_actions.clone();
            actions.sort_by_key(|a| a.code_off());
            let mut cur_off = 0u32;
            for act in actions {
                let target_off = act.code_off().min(f.code_len);
                if target_off > cur_off {
                    let delta = target_off - cur_off;
                    debug_assert_eq!(delta % code_align, 0);
                    push_cfa_advance(&mut out, delta / code_align);
                    cur_off = target_off;
                }
                match act {
                    UnwindAction::DefCfaOffset { cfa_offset, .. } => {
                        out.push(0x0e); // DW_CFA_def_cfa_offset
                        push_uleb128(&mut out, u64::from(cfa_offset));
                    }
                    UnwindAction::DefCfa {
                        dwarf_reg,
                        cfa_offset,
                        ..
                    } => {
                        out.push(0x0c); // DW_CFA_def_cfa
                        push_uleb128(&mut out, u64::from(dwarf_reg));
                        push_uleb128(&mut out, u64::from(cfa_offset));
                    }
                    UnwindAction::SaveReg {
                        dwarf_reg,
                        neg_offset,
                        ..
                    } => {
                        debug_assert_eq!(neg_offset % 8, 0);
                        push_cfa_offset(&mut out, dwarf_reg, u64::from(neg_offset / 8));
                    }
                }
            }
        }
        finish_record_8byte_aligned(&mut out, fde_len_pos)?;
    }

    // Zero-length terminator record.
    out.extend_from_slice(&0u32.to_le_bytes());
    Ok(PlannedEhFrame {
        bytes: out,
        patches,
    })
}

/// Builds a compact DWARF v4 `.debug_line` section mapping every compiled function's native PC
/// range `[text_vaddr + text_off .. text_vaddr + text_off + code_len)` to its Wasm bytecode
/// offset (line) and Wasm function index (column `wasm_func_idx + 1` and DWARF v4 discriminator).
pub fn build_debug_line(
    arch: DwarfArch,
    text_vaddr: u64,
    fns: &[DebugFnInput<'_>],
) -> Result<Vec<u8>, String> {
    let mut sorted: Vec<DebugFnInput<'_>> =
        fns.iter().copied().filter(|f| f.code_len > 0).collect();
    sorted.sort_unstable_by_key(|f| f.text_off);

    let min_insn_len: u8 = match arch {
        DwarfArch::X86_64 => 1,
        DwarfArch::AArch64 => 4,
    };

    let mut out = Vec::with_capacity(128 + sorted.len() * 32);
    // unit_length placeholder (u32, 32-bit DWARF)
    out.extend_from_slice(&0u32.to_le_bytes());
    // version = 4 (DWARF v4)
    out.extend_from_slice(&4u16.to_le_bytes());
    // header_length placeholder
    let hdr_len_pos = out.len();
    out.extend_from_slice(&0u32.to_le_bytes());
    let hdr_start = out.len();

    out.push(min_insn_len); // minimum_instruction_length
    out.push(1); // maximum_operations_per_instruction (DWARF v4)
    out.push(1); // default_is_stmt
    out.push((-5i8) as u8); // line_base
    out.push(14); // line_range
    out.push(13); // opcode_base
    // standard_opcode_lengths for opcodes 1..=12
    out.extend_from_slice(&[0, 1, 1, 1, 1, 0, 0, 0, 1, 0, 0, 1]);
    // include_directories: empty NUL-terminated list
    out.push(0);
    // file_names: entry 1 = "module.wasm"
    out.extend_from_slice(b"module.wasm\0");
    push_uleb128(&mut out, 0); // directory index
    push_uleb128(&mut out, 0); // mtime
    push_uleb128(&mut out, 0); // file size
    out.push(0); // end of file_names

    let hdr_len = u32::try_from(out.len() - hdr_start)
        .map_err(|_| "dwarf: .debug_line header exceeds u32")?;
    out[hdr_len_pos..hdr_len_pos + 4].copy_from_slice(&hdr_len.to_le_bytes());

    let min_u = u32::from(min_insn_len);
    for f in &sorted {
        let fn_va = text_vaddr
            .checked_add(f.text_off)
            .ok_or("dwarf: .debug_line address overflow")?;

        // DW_LNE_set_address (extended opcode 2, 8-byte address)
        out.push(0x00);
        push_uleb128(&mut out, 9);
        out.push(0x02);
        out.extend_from_slice(&fn_va.to_le_bytes());

        // DW_LNS_set_column (standard opcode 5): 1-based Wasm function index
        out.push(0x05);
        push_uleb128(&mut out, u64::from(f.wasm_func_idx) + 1);

        // DW_LNE_set_discriminator (DWARF v4 extended opcode 4): exact 0-based Wasm function index
        let mut disc_buf = Vec::with_capacity(8);
        push_uleb128(&mut disc_buf, u64::from(f.wasm_func_idx));
        out.push(0x00);
        push_uleb128(&mut out, 1 + disc_buf.len() as u64);
        out.push(0x04);
        out.extend_from_slice(&disc_buf);

        // Line starts at 1 after reset/end_sequence; advance to Wasm bytecode offset (>= 1).
        let line_target = i64::from(f.wasm_body_off.max(1));
        if line_target != 1 {
            out.push(0x03); // DW_LNS_advance_line
            push_sleb128(&mut out, line_target - 1);
        }
        out.push(0x01); // DW_LNS_copy (row at function entry)

        let mut last_off = 0u32;
        if let Some(info) = f.info
            && info.prologue_end_off > 0
            && info.prologue_end_off < f.code_len
            && info.prologue_end_off.is_multiple_of(min_u)
        {
            out.push(0x0a); // DW_LNS_set_prologue_end
            out.push(0x02); // DW_LNS_advance_pc
            push_uleb128(&mut out, u64::from(info.prologue_end_off / min_u));
            out.push(0x01); // DW_LNS_copy
            last_off = info.prologue_end_off;
        }

        let rem = f.code_len - last_off;
        if rem > 0 {
            out.push(0x02); // DW_LNS_advance_pc
            push_uleb128(&mut out, u64::from(rem.div_ceil(min_u)));
        }
        // DW_LNE_end_sequence (extended opcode 1)
        out.push(0x00);
        push_uleb128(&mut out, 1);
        out.push(0x01);
    }

    let unit_len = u32::try_from(out.len() - 4).map_err(|_| "dwarf: .debug_line exceeds u32")?;
    out[0..4].copy_from_slice(&unit_len.to_le_bytes());
    Ok(out)
}
