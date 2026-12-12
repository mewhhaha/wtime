use super::{
    Asm, FixupKind, FragmentPatch, JumpTablePatch, Label, LocalFixup, Reloc, SafepointRecord,
};
use std::collections::HashMap;

impl Asm {
    pub fn new() -> Self {
        Self {
            code: Vec::with_capacity(256),
            pre_relax_code_len: 0,
            relocs: Vec::new(),
            local_rodata: Vec::new(),
            jt_patches: Vec::new(),
            safepoints: Vec::new(),
            debug_info: None,
            layout_profiled: false,
            block_labels: Vec::new(),
            fragment_split: None,
            fragment_patches: Vec::new(),
            labels: Vec::new(),
            align_labels: Vec::new(),
            suppress_loop_alignment: false,
            has_align32: false,
            use_vex: false,
            guard_legacy_sse_vzeroupper: false,
            fixups: Vec::new(),
            outlining: None,
            f32_pool: HashMap::new(),
            f64_pool: HashMap::new(),
        }
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            code: Vec::with_capacity(cap),
            pre_relax_code_len: 0,
            relocs: Vec::new(),
            local_rodata: Vec::new(),
            jt_patches: Vec::new(),
            safepoints: Vec::new(),
            debug_info: None,
            layout_profiled: false,
            block_labels: Vec::new(),
            fragment_split: None,
            fragment_patches: Vec::new(),
            labels: Vec::new(),
            align_labels: Vec::new(),
            suppress_loop_alignment: false,
            has_align32: false,
            use_vex: false,
            guard_legacy_sse_vzeroupper: false,
            fixups: Vec::new(),
            outlining: None,
            f32_pool: HashMap::new(),
            f64_pool: HashMap::new(),
        }
    }

    #[inline]
    pub fn intern_f32(&mut self, bits: u32) -> u32 {
        if let Some(&off) = self.f32_pool.get(&bits) {
            return off;
        }
        let off = self.add_local_rodata(4, &bits.to_le_bytes());
        self.f32_pool.insert(bits, off);
        off
    }

    #[inline]
    pub fn intern_f64(&mut self, bits: u64) -> u32 {
        if let Some(&off) = self.f64_pool.get(&bits) {
            return off;
        }
        let off = self.add_local_rodata(8, &bits.to_le_bytes());
        self.f64_pool.insert(bits, off);
        off
    }

    #[inline]
    pub fn pos(&self) -> u32 {
        u32::try_from(self.code.len()).expect("function machine code exceeded u32::MAX")
    }

    /// Records a precise GC safepoint at the current code offset (the return address immediately
    /// following a `call` instruction).
    pub fn record_safepoint(
        &mut self,
        frame_caller_ret_off: u32,
        gc_slots: Vec<i32>,
        ext_slots: Vec<i32>,
    ) {
        self.record_safepoint_with_callee_masks(frame_caller_ret_off, gc_slots, ext_slots, 0, 0);
    }

    /// Records a precise GC safepoint with x86-64 `StoreCdylib` callee-saved GP register masks.
    pub fn record_safepoint_with_callee_masks(
        &mut self,
        frame_caller_ret_off: u32,
        gc_slots: Vec<i32>,
        ext_slots: Vec<i32>,
        live_callee_mask: u8,
        pushed_callee_mask: u8,
    ) {
        self.safepoints.push(SafepointRecord {
            code_off: self.pos(),
            frame_caller_ret_off,
            gc_slots,
            ext_slots,
            live_callee_mask,
            pushed_callee_mask,
        });
    }

    #[inline]
    pub fn new_label(&mut self) -> Label {
        let id = u32::try_from(self.labels.len()).expect("label count exceeded u32::MAX");
        self.labels.push(None);
        self.align_labels.push(0);
        Label(id)
    }

    #[inline]
    pub fn mark_align16(&mut self, label: Label) {
        if !self.suppress_loop_alignment
            && let Some(slot) = self.align_labels.get_mut(label.0 as usize)
            && *slot < 16
        {
            *slot = 16;
        }
    }

    #[inline]
    pub fn mark_align32(&mut self, label: Label) {
        if !self.suppress_loop_alignment
            && let Some(slot) = self.align_labels.get_mut(label.0 as usize)
        {
            *slot = 32;
            self.has_align32 = true;
        }
    }

    #[inline]
    pub fn bind(&mut self, label: Label) {
        self.end_outline_frame();
        debug_assert!(self.labels[label.0 as usize].is_none(), "label bound twice");
        self.labels[label.0 as usize] = Some(self.pos());
    }

    pub(in crate::x64) fn block_range_offsets(&self) -> Result<Vec<std::ops::Range<u32>>, String> {
        self.block_labels
            .iter()
            .map(|&(start, end)| {
                let a = self.labels[start.0 as usize].ok_or("unbound startup block start")?;
                let b = self.labels[end.0 as usize].ok_or("unbound startup block end")?;
                if b < a {
                    return Err("inverted startup block range".into());
                }
                Ok(a..b)
            })
            .collect()
    }

    pub(in crate::x64) fn mark_fragment_split(&mut self) {
        debug_assert!(self.fragment_split.is_none());
        let label = self.new_label();
        self.bind(label);
        // Explicit startup placement aligns both independently linked fragments.
        self.align_labels[label.0 as usize] = 32;
        self.has_align32 = true;
        self.fragment_split = Some(label);
    }

    pub(in crate::x64) fn fragment_split(&self) -> Option<u32> {
        self.fragment_split
            .and_then(|label| self.labels[label.0 as usize])
    }

    /// Appends `n` bytes of canonical x86-64 multi-byte NOP padding (1..=15 bytes).
    fn emit_nops(buf: &mut Vec<u8>, mut n: usize) {
        const NOPS: [&[u8]; 9] = [
            &[0x90],
            &[0x66, 0x90],
            &[0x0f, 0x1f, 0x00],
            &[0x0f, 0x1f, 0x40, 0x00],
            &[0x0f, 0x1f, 0x44, 0x00, 0x00],
            &[0x66, 0x0f, 0x1f, 0x44, 0x00, 0x00],
            &[0x0f, 0x1f, 0x80, 0x00, 0x00, 0x00, 0x00],
            &[0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
            &[0x66, 0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        ];
        while n > 0 {
            let chunk = n.min(9);
            buf.extend_from_slice(NOPS[chunk - 1]);
            n -= chunk;
        }
    }

    /// A taken Jcc preserves EFLAGS. A short jump to the same Jcc predicate
    /// at a nearby site therefore reaches the original cold trap without
    /// affecting registers, the stack, or the fallthrough fast path.
    pub(in crate::x64) fn share_trap_branches<const N: usize>(
        &mut self,
        traps: &[Option<Label>; N],
    ) {
        if self.fixups.len() < 2 || traps.iter().all(Option::is_none) {
            return;
        }
        let split = self.fragment_split();
        let crosses_cut = |a: u32, b: u32| split.is_some_and(|cut| (a < cut) != (b < cut));
        // Keep the last unmodified guard for each (trap, condition). Anchors
        // stay in the same fragment and are never themselves redirected.
        let mut anchors = [[None; 16]; N];
        for i in (0..self.fixups.len()).rev() {
            let fix = self.fixups[i];
            let FixupKind::Jcc(condition) = fix.kind else {
                continue;
            };
            let Some(trap) = traps.iter().position(|&t| t == Some(fix.label)) else {
                continue;
            };
            let Some(target) = self.labels[fix.label.0 as usize] else {
                continue;
            };
            // Allow ordinary relaxation to shorten branches already near their target.
            if !crosses_cut(fix.inst_off, target) && fix.inst_off.abs_diff(target) < 176 {
                continue;
            }
            let (pos, label) =
                anchors[trap][condition as usize].get_or_insert((fix.inst_off, None));
            if *pos == fix.inst_off {
                continue;
            }
            if *pos - fix.inst_off > 120 || crosses_cut(fix.inst_off, *pos) {
                *pos = fix.inst_off;
                *label = None;
                continue;
            }
            self.fixups[i].label = *label.get_or_insert_with(|| {
                let anchor = self.new_label();
                self.labels[anchor.0 as usize] = Some(*pos);
                anchor
            });
        }
    }

    /// Resolves all local branch fixups, relaxing branches whose target lies within `rel8`
    /// (`[-128, 127]`) from 5/6-byte `rel32` encodings to 2-byte `rel8` encodings while
    /// keeping `labels` and `relocs` exact, then pads `align16`-marked labels (e.g. loop
    /// headers) to 16-byte boundaries using canonical multi-byte NOPs whenever all crossing
    /// `rel8` branches remain safely within `i8` range. Must be called before linking.
    pub fn finish_labels(&mut self) -> Result<(), String> {
        self.finish_labels_with_passes(4)
    }

    /// Shorten branches that already fit. Baseline code skips the additional
    /// passes that find branches brought into range by earlier savings.
    pub(in crate::x64) fn finish_baseline_labels(&mut self) -> Result<(), String> {
        self.finish_labels_with_passes(1)
    }

    fn finish_labels_with_passes(&mut self, passes: usize) -> Result<(), String> {
        if self.code.len() > i32::MAX as usize {
            return Err(format!(
                "function machine code ({} B) exceeds rel32 range",
                self.code.len()
            ));
        }
        self.pre_relax_code_len = self.code.len() as u32;
        let has_align16 = self.align_labels.iter().any(|&a| a != 0);
        let n_fix = self.fixups.len();
        let split = self.fragment_split();
        let retain_branches = has_align16 || split.is_some();
        if n_fix == 0 && !has_align16 {
            return Ok(());
        }
        // Validate every fixup label upfront.
        let mut target_orig = Vec::with_capacity(n_fix);
        for f in &self.fixups {
            let t = self
                .labels
                .get(f.label.0 as usize)
                .and_then(|&o| o)
                .ok_or_else(|| format!("unbound label {}", f.label.0))?;
            target_orig.push(t);
        }
        // Precompute worst-case loop-alignment padding crossed by each branch so relaxing a
        // cold prologue/trap branch near +/-127 bytes to `rel8` never prevents 16-byte loop
        // alignment of a hot loop header it jumps over.
        let align_pad_margin: Vec<i64> = if has_align16 && n_fix > 0 {
            let code_len = self.code.len() as u32;
            let mut sites: Vec<(u32, u32)> = self
                .labels
                .iter()
                .zip(&self.align_labels)
                .filter_map(|(&off, &want)| {
                    (want != 0)
                        .then_some(off)
                        .flatten()
                        .map(|o| (o, u32::from(want)))
                })
                .filter(|&(off, _)| off > 0 && off < code_len)
                .collect();
            super::super::sort::sort_u32_pairs(&mut sites);
            let mut dedup: Vec<(u32, u8)> = Vec::with_capacity(sites.len());
            for (off, req) in sites {
                let req = req as u8;
                if let Some(last) = dedup.last_mut()
                    && last.0 == off
                {
                    last.1 = last.1.max(req);
                } else {
                    dedup.push((off, req));
                }
            }
            let mut prefix = Vec::with_capacity(dedup.len() + 1);
            prefix.push(0i64);
            for &(_, align) in &dedup {
                prefix.push(prefix.last().unwrap() + i64::from(align - 1));
            }
            let padding_through =
                |offset| prefix[dedup.partition_point(|&(site, _)| site <= offset)];
            self.fixups
                .iter()
                .zip(&target_orig)
                .map(|(f, &target)| (padding_through(f.inst_off) - padding_through(target)).abs())
                .collect()
        } else {
            Vec::new()
        };

        // Monotonic branch relaxation (up to 4 passes catch cascading shrinks cleanly):
        // - `jmp` directly to the immediately following instruction (`rel == 0`): 5 B -> 0 B (saves 5 B)
        // - `jmp rel32` within `rel8`: 5 B -> 2 B (saves 3 B)
        // - `jcc rel32` within `rel8`: 6 B -> 2 B (saves 4 B)
        // Mode: 0 = rel32, 1 = rel8, 2 = elided 0-byte fallthrough jmp.
        let mut mode = vec![0u8; n_fix];
        let mut saved_prefix = vec![0u32; n_fix + 1];
        let mut any_changed = false;
        let save_for = |kind: FixupKind, m: u8| -> u32 {
            match (kind, m) {
                (FixupKind::Jmp, 2) => 5,
                (FixupKind::Jmp, 1) => 3,
                (FixupKind::Jcc(_), 1) => 4,
                _ => 0,
            }
        };
        for pass in 0..passes {
            let mut changed = false;
            let shift_of = |orig_off: u32, fixups: &[LocalFixup], prefix: &[u32]| -> u32 {
                let idx = fixups.partition_point(|fx| fx.next_ip_off <= orig_off);
                prefix[idx]
            };
            for (i, f) in self.fixups.iter().enumerate() {
                if split.is_some_and(|offset| (f.inst_off < offset) != (target_orig[i] < offset)) {
                    continue;
                }
                let cur_m = mode[i];
                let cur_save = save_for(f.kind, cur_m);
                // No offsets have moved yet on the first pass. Avoid a
                // binary search per branch through an all-zero prefix.
                let mut t_cur = i64::from(target_orig[i]);
                if pass != 0 {
                    t_cur -= i64::from(shift_of(target_orig[i], &self.fixups, &saved_prefix));
                }
                // Check if a forward `Jmp` lands directly on the byte immediately after itself
                // (0-byte fallthrough). Backward/self jumps (`target_orig[i] < f.next_ip_off`)
                // MUST never be elided or infinite loops (`L: jmp L`) and empty cycles vanish.
                if matches!(f.kind, FixupKind::Jmp) && cur_m < 2 && target_orig[i] >= f.next_ip_off
                {
                    let add_save = 5 - cur_save;
                    let ip_zero = i64::from(f.inst_off) - i64::from(saved_prefix[i]);
                    if (t_cur - i64::from(add_save)) == ip_zero {
                        mode[i] = 2;
                        any_changed = true;
                        changed = true;
                        continue;
                    }
                }
                if cur_m == 0 && !matches!(f.kind, FixupKind::LeaRip) {
                    let save = save_for(f.kind, 1);
                    let ip_cur = i64::from(f.inst_off) - i64::from(saved_prefix[i]) + 2;
                    let adj = if target_orig[i] >= f.next_ip_off {
                        i64::from(save)
                    } else {
                        0
                    };
                    let rel = (t_cur - adj) - ip_cur;
                    let margin = align_pad_margin.get(i).copied().unwrap_or(0);
                    let fits_with_margin = if rel >= 0 {
                        i8::try_from(rel.saturating_add(margin)).is_ok()
                    } else {
                        i8::try_from(rel.saturating_sub(margin)).is_ok()
                    };
                    if i8::try_from(rel).is_ok() && fits_with_margin {
                        mode[i] = 1;
                        any_changed = true;
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
            let mut acc = 0u32;
            for (i, f) in self.fixups.iter().enumerate() {
                saved_prefix[i] = acc;
                acc += save_for(f.kind, mode[i]);
            }
            saved_prefix[n_fix] = acc;
        }

        struct PostBranch {
            inst_off: u32,
            patch_off: u32,
            next_ip_off: u32,
            target_off: u32,
            cur_rel: i64,
            is_rel8: bool,
        }
        let mut post_branches: Vec<PostBranch> = if retain_branches {
            Vec::with_capacity(n_fix)
        } else {
            Vec::new()
        };

        if !any_changed {
            for (i, f) in self.fixups.iter().enumerate() {
                let rel = i128::from(target_orig[i]) - i128::from(f.next_ip_off);
                let rel32 = i32::try_from(rel)
                    .map_err(|_| "local branch displacement exceeds rel32".to_string())?;
                let p = f.patch_off as usize;
                let end = p
                    .checked_add(4)
                    .ok_or("local branch patch offset overflow")?;
                if end > self.code.len() {
                    return Err(format!(
                        "local branch patch offset {p} exceeds code len {}",
                        self.code.len()
                    ));
                }
                self.code[p..end].copy_from_slice(&rel32.to_le_bytes());
                if retain_branches {
                    post_branches.push(PostBranch {
                        inst_off: f.inst_off,
                        patch_off: f.patch_off,
                        next_ip_off: f.next_ip_off,
                        target_off: target_orig[i],
                        cur_rel: i64::from(rel32),
                        is_rel8: false,
                    });
                }
            }
        } else {
            // Recompute final exact label offsets, reloc offsets, and compact machine code in O(code.len()).
            let shift_of = |orig_off: u32| -> u32 {
                let idx = self.fixups.partition_point(|fx| fx.next_ip_off <= orig_off);
                saved_prefix[idx]
            };
            for off in self.labels.iter_mut().flatten() {
                *off -= shift_of(*off);
            }
            for rel in &mut self.relocs {
                let sh = shift_of(rel.patch_off);
                rel.patch_off -= sh;
                rel.next_ip_off -= sh;
            }
            for sp in &mut self.safepoints {
                sp.code_off -= shift_of(sp.code_off);
            }
            if let Some(ref mut dbg) = self.debug_info {
                for act in &mut dbg.unwind_actions {
                    let off = act.code_off_mut();
                    *off -= shift_of(*off);
                }
                dbg.prologue_end_off -= shift_of(dbg.prologue_end_off);
            }

            let total_saved = saved_prefix[n_fix] as usize;
            let mut new_code = Vec::with_capacity(self.code.len() - total_saved);
            let mut cursor = 0usize;
            for (i, f) in self.fixups.iter().enumerate() {
                let inst_start = f.inst_off as usize;
                let orig_end = f.next_ip_off as usize;
                new_code.extend_from_slice(&self.code[cursor..inst_start]);
                let target_new = self.labels[f.label.0 as usize].unwrap();
                match mode[i] {
                    2 => {
                        debug_assert_eq!(target_new, new_code.len() as u32);
                    }
                    1 => {
                        let new_inst_off = new_code.len() as u32;
                        let new_next_ip = new_inst_off + 2;
                        let rel = i64::from(target_new) - i64::from(new_next_ip);
                        let rel8 = i8::try_from(rel)
                            .map_err(|_| "short branch displacement overflow".to_string())?;
                        match f.kind {
                            FixupKind::Jmp => {
                                new_code.push(0xeb);
                                new_code.push(rel8 as u8);
                            }
                            FixupKind::Jcc(c) => {
                                new_code.push(0x70 + c);
                                new_code.push(rel8 as u8);
                            }
                            FixupKind::LeaRip => unreachable!(),
                        }
                        if retain_branches {
                            post_branches.push(PostBranch {
                                inst_off: new_inst_off,
                                patch_off: new_inst_off + 1,
                                next_ip_off: new_next_ip,
                                target_off: target_new,
                                cur_rel: i64::from(rel8),
                                is_rel8: true,
                            });
                        }
                    }
                    _ => {
                        let new_inst_off = new_code.len() as u32;
                        let orig_len = (orig_end - inst_start) as u32;
                        let new_next_ip = new_inst_off + orig_len;
                        let rel = i128::from(target_new) - i128::from(new_next_ip);
                        let rel32 = i32::try_from(rel)
                            .map_err(|_| "local branch displacement exceeds rel32".to_string())?;
                        let patch_off = match f.kind {
                            FixupKind::Jmp => {
                                new_code.push(0xe9);
                                new_code.extend_from_slice(&rel32.to_le_bytes());
                                new_inst_off + 1
                            }
                            FixupKind::Jcc(c) => {
                                new_code.push(0x0f);
                                new_code.push(0x80 + c);
                                new_code.extend_from_slice(&rel32.to_le_bytes());
                                new_inst_off + 2
                            }
                            FixupKind::LeaRip => {
                                let p_rel = (f.patch_off as usize) - inst_start;
                                new_code
                                    .extend_from_slice(&self.code[inst_start..inst_start + p_rel]);
                                new_code.extend_from_slice(&rel32.to_le_bytes());
                                new_inst_off + (p_rel as u32)
                            }
                        };
                        if retain_branches {
                            post_branches.push(PostBranch {
                                inst_off: new_inst_off,
                                patch_off,
                                next_ip_off: new_next_ip,
                                target_off: target_new,
                                cur_rel: i64::from(rel32),
                                is_rel8: false,
                            });
                        }
                    }
                }
                cursor = orig_end;
            }
            new_code.extend_from_slice(&self.code[cursor..]);
            debug_assert_eq!(new_code.len(), self.code.len() - total_saved);
            self.code = new_code;
        }
        self.fixups.clear();

        // Optional 16-byte loop header alignment via multi-byte NOPs (skipped cleanly on any
        // label whose padding would push a crossing `rel8` branch out of `[-128, 127]` or
        // exceed `MAX_FN_CODE_BYTES`).
        if has_align16 && !self.code.is_empty() {
            let code_len = self.code.len() as u32;
            let mut align_offs: Vec<(u32, u32)> = self
                .labels
                .iter()
                .zip(&self.align_labels)
                .filter_map(|(&off, &want)| {
                    (want != 0)
                        .then_some(off)
                        .flatten()
                        .map(|o| (o, u32::from(want)))
                })
                .filter(|&(off, _)| off > 0 && off < code_len)
                .collect();
            super::super::sort::sort_u32_pairs(&mut align_offs);
            // Deduplicate identical offsets, keeping the stricter alignment requirement.
            let mut deduped: Vec<(u32, u8)> = Vec::with_capacity(align_offs.len());
            for (off, req) in align_offs {
                let req = req as u8;
                if let Some(last) = deduped.last_mut()
                    && last.0 == off
                {
                    last.1 = last.1.max(req);
                } else {
                    deduped.push((off, req));
                }
            }

            let mut pads: Vec<(u32, u32)> = Vec::new();
            let mut total_pad: u32 = 0;
            for (orig_off, req) in deduped {
                let align = u32::from(req);
                let mask = align - 1;
                let cur_off = orig_off.wrapping_add(total_pad);
                let pad = (align - (cur_off & mask)) & mask;
                if pad == 0 {
                    continue;
                }
                if self
                    .code
                    .len()
                    .saturating_add(total_pad as usize + pad as usize)
                    > crate::x64::module::MAX_FN_CODE_BYTES
                {
                    continue;
                }
                let mut safe = true;
                for br in &post_branches {
                    let delta = if br.inst_off < orig_off && br.target_off >= orig_off {
                        i64::from(pad)
                    } else if br.inst_off >= orig_off && br.target_off < orig_off {
                        -i64::from(pad)
                    } else {
                        0
                    };
                    if delta != 0 {
                        let next_rel = br.cur_rel + delta;
                        let fits = if br.is_rel8 {
                            i8::try_from(next_rel).is_ok()
                        } else {
                            i32::try_from(next_rel).is_ok()
                        };
                        if !fits {
                            safe = false;
                            break;
                        }
                    }
                }
                if !safe {
                    continue;
                }
                for br in &mut post_branches {
                    if br.inst_off < orig_off && br.target_off >= orig_off {
                        br.cur_rel += i64::from(pad);
                    } else if br.inst_off >= orig_off && br.target_off < orig_off {
                        br.cur_rel -= i64::from(pad);
                    }
                }
                pads.push((orig_off, pad));
                total_pad += pad;
            }

            if !pads.is_empty() {
                let mut pad_prefix = Vec::with_capacity(pads.len() + 1);
                let mut acc = 0u32;
                pad_prefix.push(0u32);
                for &(_, p) in &pads {
                    acc += p;
                    pad_prefix.push(acc);
                }
                let pad_shift = |orig_off: u32| -> u32 {
                    let idx = pads.partition_point(|&(poff, _)| poff <= orig_off);
                    pad_prefix[idx]
                };

                let mut padded = Vec::with_capacity(self.code.len() + total_pad as usize);
                let mut cursor = 0usize;
                for &(poff, pad) in &pads {
                    let po = poff as usize;
                    padded.extend_from_slice(&self.code[cursor..po]);
                    Self::emit_nops(&mut padded, pad as usize);
                    cursor = po;
                }
                padded.extend_from_slice(&self.code[cursor..]);
                debug_assert_eq!(padded.len(), self.code.len() + total_pad as usize);

                // Patch all branch displacements at their shifted offsets.
                for br in &mut post_branches {
                    let shift = pad_shift(br.inst_off);
                    br.inst_off += shift;
                    br.patch_off += shift;
                    br.next_ip_off += shift;
                    br.target_off += pad_shift(br.target_off);
                    let p = br.patch_off as usize;
                    if br.is_rel8 {
                        padded[p] = (br.cur_rel as i8) as u8;
                    } else {
                        padded[p..p + 4].copy_from_slice(&(br.cur_rel as i32).to_le_bytes());
                    }
                }
                // Shift all bound labels (`>= poff`) and relocations (`patch_off >= poff`).
                for off in self.labels.iter_mut().flatten() {
                    *off += pad_shift(*off);
                }
                for rel in &mut self.relocs {
                    let sh = pad_shift(rel.patch_off);
                    rel.patch_off += sh;
                    rel.next_ip_off += sh;
                }
                // A safepoint's `code_off` is the return address pushed by the preceding `call`.
                // Padding inserted AT `poff == sp.code_off` sits AFTER the `call` (before the next
                // aligned label), so only padding strictly BEFORE `sp.code_off` shifts it.
                for sp in &mut self.safepoints {
                    let idx = pads.partition_point(|&(poff, _)| poff < sp.code_off);
                    sp.code_off += pad_prefix[idx];
                }
                if let Some(ref mut dbg) = self.debug_info {
                    for act in &mut dbg.unwind_actions {
                        let off = act.code_off_mut();
                        let idx = pads.partition_point(|&(poff, _)| poff < *off);
                        *off += pad_prefix[idx];
                    }
                    let pidx = pads.partition_point(|&(poff, _)| poff < dbg.prologue_end_off);
                    dbg.prologue_end_off += pad_prefix[pidx];
                }
                self.code = padded;
                self.pre_relax_code_len = self.pre_relax_code_len.max(self.code.len() as u32);
            }
        }
        if let Some(split) = self.fragment_split() {
            if split == 0 || split >= self.pos() || !split.is_multiple_of(32) {
                // The original relative branches and contiguous layout remain valid.
                self.fragment_split = None;
            } else {
                for branch in post_branches {
                    if (branch.inst_off < split) != (branch.target_off < split) {
                        if branch.is_rel8 {
                            return Err("cross-fragment branch was shortened".into());
                        }
                        self.fragment_patches.push(FragmentPatch {
                            patch_off: branch.patch_off,
                            next_ip_off: branch.next_ip_off,
                            target_off: branch.target_off,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// Fallibly extracts resolved `(rodata_off, table_rodata_off, label_code_off)` jump-table
    /// entries after `finish_labels()` for optional incremental function cache snapshotting.
    pub fn try_export_jt_entries(&self) -> Option<Vec<(u32, u32, u32)>> {
        let mut out = Vec::new();
        out.try_reserve_exact(self.jt_patches.len()).ok()?;
        for jt in &self.jt_patches {
            let off = self.labels.get(jt.label.0 as usize).and_then(|&o| o)?;
            out.push((jt.rodata_off, jt.table_rodata_off, off));
        }
        Some(out)
    }

    /// Reconstructs a link-ready `Asm` from cached buffers and pre-built jump-table metadata
    /// with zero heap allocations.
    pub fn from_cached_parts(
        code: Vec<u8>,
        pre_relax_code_len: u32,
        relocs: Vec<Reloc>,
        local_rodata: Vec<u8>,
        labels: Vec<Option<u32>>,
        jt_patches: Vec<JumpTablePatch>,
        safepoints: Vec<SafepointRecord>,
    ) -> Self {
        Self {
            pre_relax_code_len: pre_relax_code_len.max(code.len() as u32),
            code,
            relocs,
            local_rodata,
            jt_patches,
            safepoints,
            debug_info: None,
            layout_profiled: false,
            block_labels: Vec::new(),
            fragment_split: None,
            fragment_patches: Vec::new(),
            labels,
            align_labels: Vec::new(),
            suppress_loop_alignment: false,
            has_align32: false,
            use_vex: false,
            guard_legacy_sse_vzeroupper: false,
            fixups: Vec::new(),
            outlining: None,
            f32_pool: HashMap::new(),
            f64_pool: HashMap::new(),
        }
    }

    /// Fallibly builds `(labels, jt_patches)` from cached `(rodata_off, table_rodata_off, label_off)` tuples.
    pub fn try_build_cached_jt(
        jt_entries: &[(u32, u32, u32)],
    ) -> Option<(Vec<Option<u32>>, Vec<JumpTablePatch>)> {
        let mut labels = Vec::new();
        labels.try_reserve_exact(jt_entries.len()).ok()?;
        let mut jt_patches = Vec::new();
        jt_patches.try_reserve_exact(jt_entries.len()).ok()?;
        for (i, &(rodata_off, table_rodata_off, label_off)) in jt_entries.iter().enumerate() {
            labels.push(Some(label_off));
            jt_patches.push(JumpTablePatch {
                rodata_off,
                table_rodata_off,
                label: Label(i as u32),
            });
        }
        Some((labels, jt_patches))
    }

    /// Resolves jump-table entries in `local_rodata` once `fn_vaddr` and `local_rodata_vaddr` are known.
    pub fn patch_jump_tables(
        &mut self,
        fn_vaddr: u64,
        local_rodata_vaddr: u64,
        cold_vaddr: Option<u64>,
    ) -> Result<(), String> {
        let cold = self.fragment_split().zip(cold_vaddr);
        for jt in &self.jt_patches {
            let label_off = self
                .labels
                .get(jt.label.0 as usize)
                .and_then(|&o| o)
                .ok_or_else(|| format!("unbound jt label {}", jt.label.0))?;
            let (base, relative) = match cold {
                Some((split, cold)) if label_off >= split => (cold, label_off - split),
                _ => (fn_vaddr, label_off),
            };
            let target_vaddr = base
                .checked_add(u64::from(relative))
                .ok_or("jump table target vaddr overflow")?;
            let base_vaddr = local_rodata_vaddr
                .checked_add(u64::from(jt.table_rodata_off))
                .ok_or("jump table base vaddr overflow")?;
            let rel = i128::from(target_vaddr) - i128::from(base_vaddr);
            let rel32 = i32::try_from(rel)
                .map_err(|_| "jump table displacement exceeds rel32".to_string())?;
            let p = jt.rodata_off as usize;
            let end = p.checked_add(4).ok_or("jump table patch offset overflow")?;
            if end > self.local_rodata.len() {
                return Err(format!(
                    "jump table patch offset {p} exceeds local_rodata len {}",
                    self.local_rodata.len()
                ));
            }
            self.local_rodata[p..end].copy_from_slice(&rel32.to_le_bytes());
        }
        Ok(())
    }

    /// Patches cached `(rodata_off, table_rodata_off, label_off)` jump-table entries directly into
    /// a destination `.rodata` slice (zero-copy linking from `Arc<IncCacheData>`).
    pub fn patch_cached_jump_tables_in_slice(
        dst_local_rodata: &mut [u8],
        jt_entries: &[(u32, u32, u32)],
        fn_vaddr: u64,
        local_rodata_vaddr: u64,
    ) -> Result<(), String> {
        for &(rodata_off, table_rodata_off, label_off) in jt_entries {
            let target_vaddr = fn_vaddr
                .checked_add(u64::from(label_off))
                .ok_or("jump table target vaddr overflow")?;
            let base_vaddr = local_rodata_vaddr
                .checked_add(u64::from(table_rodata_off))
                .ok_or("jump table base vaddr overflow")?;
            let rel = i128::from(target_vaddr) - i128::from(base_vaddr);
            let rel32 = i32::try_from(rel)
                .map_err(|_| "jump table displacement exceeds rel32".to_string())?;
            let p = rodata_off as usize;
            let end = p.checked_add(4).ok_or("jump table patch offset overflow")?;
            if end > dst_local_rodata.len() {
                return Err(format!(
                    "jump table patch offset {p} exceeds local_rodata len {}",
                    dst_local_rodata.len()
                ));
            }
            dst_local_rodata[p..end].copy_from_slice(&rel32.to_le_bytes());
        }
        Ok(())
    }

    /// Appends aligned raw bytes to `local_rodata`, returning the starting offset.
    pub fn add_local_rodata(&mut self, align: usize, bytes: &[u8]) -> u32 {
        assert!(
            align.is_power_of_two(),
            "local_rodata alignment must be a non-zero power of two"
        );
        let mask = align - 1;
        while (self.local_rodata.len() & mask) != 0 {
            self.local_rodata.push(0);
        }
        let off = u32::try_from(self.local_rodata.len()).expect("local_rodata exceeded u32::MAX");
        self.local_rodata.extend_from_slice(bytes);
        off
    }

    /// Appends a rel32 jump table for `targets` to `local_rodata`, returning the table base offset.
    pub fn add_jump_table(&mut self, targets: &[Label]) -> u32 {
        while (self.local_rodata.len() & 3) != 0 {
            self.local_rodata.push(0);
        }
        let base = u32::try_from(self.local_rodata.len()).expect("local_rodata exceeded u32::MAX");
        for &lbl in targets {
            let off =
                u32::try_from(self.local_rodata.len()).expect("local_rodata exceeded u32::MAX");
            self.local_rodata.extend_from_slice(&0i32.to_le_bytes());
            self.jt_patches.push(JumpTablePatch {
                rodata_off: off,
                table_rodata_off: base,
                label: lbl,
            });
        }
        base
    }
}
