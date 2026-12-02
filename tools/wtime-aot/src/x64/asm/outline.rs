use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::sync::Arc;

use super::{Asm, Gp, Mem, Reloc, RelocTarget};
use crate::x64::module::MAX_TOTAL_CODE_BYTES;
use crate::x64::outline::{FunctionPlan, MAX_INSTRUCTIONS, NativeOutlineSite};

/// An opaque emission leaves a gap until the next IR instruction begins with
/// its normal frame. Only whitelisted encoders advance the stable frame offset.
pub(super) struct Recorder {
    stable: Option<u32>,
    sites: Arc<[NativeOutlineSite]>,
    site: usize,
    next_byte: u32,
    count: usize,
    body: Vec<u8>,
    conflict: bool,
    groups: BTreeMap<u32, Vec<u8>>,
}

impl Recorder {
    fn record_next(&mut self, start: u32, end: u32) -> bool {
        if self.stable != Some(start) || start == end {
            return false;
        }
        self.stable = Some(end);
        self.sites.get(self.site).is_some_and(|s| {
            start == self.next_byte && end <= s.end && self.count < MAX_INSTRUCTIONS
        })
    }

    fn append(&mut self, end: u32, bytes: &[u8]) {
        let site = self.sites[self.site];
        self.next_byte = end;
        self.count += 1;
        self.body.extend_from_slice(bytes);
        if end == site.end {
            self.body.push(0xc3); // ret preserves flags and allocatable registers
            match self.groups.entry(site.group) {
                Entry::Vacant(slot) => {
                    slot.insert(std::mem::take(&mut self.body));
                }
                Entry::Occupied(slot) => {
                    self.conflict |= slot.get() != &self.body;
                    self.body.clear();
                }
            }
            self.site += 1;
            self.count = 0;
            if let Some(next) = self.sites.get(self.site) {
                self.next_byte = next.start;
            }
        }
    }
}

impl Asm {
    pub(in crate::x64) fn begin_outlining(&mut self, plan: &FunctionPlan) {
        self.outlining = Some(Box::new(Recorder {
            stable: None,
            sites: Arc::clone(&plan.sites),
            site: 0,
            next_byte: plan.sites[0].start,
            count: 0,
            body: Vec::new(),
            conflict: false,
            groups: BTreeMap::new(),
        }));
    }

    pub(in crate::x64) fn outline_frame_boundary(&mut self) {
        let pc = self.pos();
        if let Some(recorder) = self.outlining.as_mut() {
            recorder.stable = Some(pc);
        }
    }

    pub(in crate::x64) fn end_outline_frame(&mut self) {
        if let Some(recorder) = self.outlining.as_mut() {
            recorder.stable = None;
        }
    }

    /// The closure emits one relocation-free instruction (or a no-op).
    #[inline]
    pub(super) fn outline_gp(&mut self, registers_ok: bool, emit: impl FnOnce(&mut Self)) {
        if self.outlining.is_none() {
            emit(self);
            return;
        }
        let start = self.pos();
        emit(self);
        let end = self.pos();
        if registers_ok
            && let Some(r) = self.outlining.as_mut()
            && r.record_next(start, end)
        {
            r.append(end, &self.code[start as usize..end as usize]);
        }
    }

    /// Re-encode positive fixed frame offsets with space for the return address.
    /// The original instruction encoder chooses SIB/disp8/disp32.
    #[inline]
    pub(super) fn outline_mem(
        &mut self,
        registers_ok: bool,
        mem: Mem,
        emit: impl Fn(&mut Self, Mem),
    ) {
        if self.outlining.is_none() {
            emit(self, mem);
            return;
        }
        let start = self.pos();
        emit(self, mem);
        let end = self.pos();
        let adjusted = match mem {
            Mem::BaseDisp {
                base: Gp::Rsp,
                disp,
            } if disp >= 0 => match disp.checked_add(8) {
                Some(d) => Some(Mem::base_disp(Gp::Rsp, d)),
                None => return,
            },
            Mem::BaseDisp { base: Gp::Rsp, .. }
            | Mem::BaseIndexDisp { base: Gp::Rsp, .. }
            | Mem::BaseIndexDisp { index: Gp::Rsp, .. } => return,
            _ => None,
        };
        if !registers_ok
            || !self
                .outlining
                .as_mut()
                .is_some_and(|r| r.record_next(start, end))
        {
            return;
        }
        if let Some(mem) = adjusted {
            emit(self, mem);
            self.outlining
                .as_mut()
                .unwrap()
                .append(end, &self.code[end as usize..]);
            self.code.truncate(end as usize);
        } else {
            self.outlining
                .as_mut()
                .unwrap()
                .append(end, &self.code[start as usize..end as usize]);
        }
    }

    /// Apply checked sites before the normal branch-relaxation and alignment pass.
    pub(in crate::x64) fn finish_outlining(
        &mut self,
        plan: &FunctionPlan,
        first_helper: u32,
    ) -> Result<(), String> {
        let r = self
            .outlining
            .as_ref()
            .ok_or("native outline recorder missing")?;
        if crate::sha256::digest(&self.code) != plan.digest {
            return Err(format!(
                "native outline digest mismatch for definition {}",
                plan.ordinal
            ));
        }
        if r.site != r.sites.len() || r.conflict {
            return Err(format!(
                "unproved instruction, frame position or inconsistent group in native outline definition {}",
                plan.ordinal
            ));
        }
        let sites = &plan.sites;
        let contains_entry = |pc| {
            sites
                .get(sites.partition_point(|s| s.end <= pc))
                .is_some_and(|s| s.start < pc)
        };
        let overlaps = |from, to| {
            sites
                .get(sites.partition_point(|s| s.end <= from))
                .is_some_and(|s| s.start < to)
        };
        if self.labels.iter().flatten().any(|&pc| contains_entry(pc))
            || self.safepoints.iter().any(|sp| contains_entry(sp.code_off))
            || self
                .fixups
                .iter()
                .any(|f| overlaps(f.inst_off, f.next_ip_off))
            || self
                .relocs
                .iter()
                .any(|r| overlaps(r.patch_off, r.next_ip_off))
        {
            return Err(
                "native outline site crosses a label, safepoint, branch or relocation".into(),
            );
        }
        let mut code = Vec::with_capacity(self.code.len());
        let mut calls = Vec::with_capacity(sites.len());
        let mut diffs = Vec::with_capacity(sites.len());
        let mut previous = 0;
        for site in sites.iter() {
            code.extend_from_slice(&self.code[previous as usize..site.start as usize]);
            let pc = code.len() as u32;
            code.extend_from_slice(&[0xe8, 0, 0, 0, 0]);
            calls.push(Reloc {
                patch_off: pc + 1,
                next_ip_off: pc + 5,
                target: RelocTarget::Helper(first_helper + site.group),
            });
            previous = site.end;
            diffs.push(previous - code.len() as u32);
        }
        code.extend_from_slice(&self.code[previous as usize..]);
        let remap = |pc| {
            let n = sites.partition_point(|s| s.end <= pc);
            if n == 0 { pc } else { pc - diffs[n - 1] }
        };
        for pc in self.labels.iter_mut().flatten() {
            *pc = remap(*pc);
        }
        for sp in &mut self.safepoints {
            sp.code_off = remap(sp.code_off);
        }
        for f in &mut self.fixups {
            f.inst_off = remap(f.inst_off);
            f.patch_off = remap(f.patch_off);
            f.next_ip_off = remap(f.next_ip_off);
        }
        for r in &mut self.relocs {
            r.patch_off = remap(r.patch_off);
            r.next_ip_off = remap(r.next_ip_off);
        }
        self.relocs.extend(calls);
        super::super::sort::sort_by_u32_key(&mut self.relocs, |r| r.patch_off);
        self.code = code;
        Ok(())
    }
}

/// Place leaves inside the Store's guest PC range so faults inside a shared
/// memory operation unwind through the active Wasm trap/interrupt handler.
pub(in crate::x64) fn link_leaves(
    asms: &mut [Asm],
    helper_offsets: &mut Vec<u64>,
    base: usize,
) -> Result<Vec<u8>, String> {
    let mut groups = BTreeMap::new();
    for asm in asms {
        if let Some(recorder) = asm.outlining.take() {
            for (id, body) in recorder.groups {
                match groups.entry(id) {
                    Entry::Vacant(slot) => {
                        slot.insert(body);
                    }
                    Entry::Occupied(slot) if slot.get() != &body => {
                        return Err("conflicting native outline group across functions".into());
                    }
                    Entry::Occupied(_) => {}
                }
            }
        }
    }
    let first = helper_offsets.len();
    if let Some((&last, _)) = groups.last_key_value() {
        helper_offsets.resize(first + last as usize + 1, 0);
    }
    let mut text = Vec::new();
    for (id, body) in groups {
        let start = base + text.len();
        if body.len() > MAX_TOTAL_CODE_BYTES.saturating_sub(start) {
            return Err("native outline helper pool exceeds code size limit".into());
        }
        helper_offsets[first + id as usize] = start as u64;
        text.extend_from_slice(&body);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::x64::{NativeOutlineFunction, NativeOutlinePlan};

    fn plan(bytes: &[u8], sites: Vec<NativeOutlineSite>) -> NativeOutlinePlan {
        NativeOutlinePlan::new(vec![NativeOutlineFunction {
            defined_ordinal: 0,
            body_sha256: crate::sha256::digest(bytes),
            sites,
        }])
        .unwrap()
    }

    #[test]
    fn rebases_frame_operands_across_disp8_limit_and_preserves_join_and_root_pc() {
        // A stack spill at +120 fits a signed byte before CALL and needs a
        // four-byte displacement at +128 inside its leaf. Also test [rsp].
        let emit = |a: &mut Asm| {
            a.mov_rm(true, Gp::Rdx, Mem::base_disp(Gp::Rsp, 120));
            a.mov_mr(true, Mem::base(Gp::Rsp), Gp::Rdx);
        };
        let mut original = Asm::new();
        emit(&mut original);
        let end = original.pos();
        let plan = plan(
            &original.code,
            vec![NativeOutlineSite {
                start: 0,
                end,
                group: 2,
            }],
        );
        let p = plan.function(0).unwrap();
        let mut a = Asm::new();
        a.begin_outlining(p);
        a.outline_frame_boundary();
        emit(&mut a);
        let label = a.new_label();
        a.bind(label);
        a.record_safepoint(32, vec![16], vec![]);
        a.finish_outlining(p, 7).unwrap();
        assert_eq!(a.code, &[0xe8, 0, 0, 0, 0]);
        assert_eq!(a.relocs[0].target, RelocTarget::Helper(9));
        assert_eq!(a.labels[label.0 as usize], Some(5));
        assert_eq!(a.safepoints[0].code_off, 5);
        assert_eq!(a.safepoints[0].gc_slots, &[16]);
        let mut offs = vec![0; 7];
        let leaf = link_leaves(&mut [a], &mut offs, 4096).unwrap();
        assert_eq!(offs[9], 4096);
        assert_eq!(
            leaf,
            &[
                0x48, 0x8b, 0x94, 0x24, 0x80, 0, 0, 0, 0x48, 0x89, 0x54, 0x24, 8, 0xc3
            ]
        );
    }

    #[test]
    fn valid_digest_cannot_authorize_opaque_bytes_stack_changes_or_partial_instructions() {
        fn check(emit: impl Fn(&mut Asm), start: u32) {
            let mut raw = Asm::new();
            emit(&mut raw);
            let site = NativeOutlineSite {
                start,
                end: raw.pos(),
                group: 0,
            };
            let plan = plan(&raw.code, vec![site]);
            let p = plan.function(0).unwrap();
            let mut a = Asm::new();
            a.begin_outlining(p);
            a.outline_frame_boundary();
            emit(&mut a);
            assert!(a.finish_outlining(p, 0).is_err());
        }
        check(
            |a| {
                a.mov_ri32(Gp::Rax, 1234);
                a.emit_u8(0x90);
                a.mov_rr(true, Gp::Rdx, Gp::Rax);
            },
            0,
        );
        check(
            |a| {
                a.mov_rr(true, Gp::Rdx, Gp::Rsp);
                a.mov_ri32(Gp::Rax, 1234);
            },
            0,
        );
        check(
            |a| {
                a.mov_rm(true, Gp::Rdx, Mem::base_disp(Gp::Rsp, -8));
                a.mov_ri32(Gp::Rax, 1234);
            },
            0,
        );
        check(
            |a| {
                a.mov_ri32(Gp::Rax, 1234);
                a.mov_ri32(Gp::Rdx, 5678);
            },
            1,
        );
        check(
            |a| {
                a.mov_ri32(Gp::Rax, 1234);
                let l = a.new_label();
                a.bind(l);
                a.outline_frame_boundary();
                a.mov_ri32(Gp::Rdx, 5678);
            },
            0,
        );
        check(
            |a| {
                a.mov_ri32(Gp::Rax, 1234);
                a.record_safepoint(8, vec![], vec![]);
                a.mov_ri32(Gp::Rdx, 5678);
            },
            0,
        );
    }
}
