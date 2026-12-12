//! Relocate a batch of hot bodies against the resident baseline. No
//! duplicated runtime, export wrappers, Wasm data segments or cold code.

use super::{Asm, LinkContext, align_up_checked, patch_relocs_in_slice};

pub(in crate::x64::compile) struct TierTargets {
    pub(super) call: u64,
    pub(super) ro_distance: u64,
    pub(super) functions: Vec<u64>,
    pub(super) helpers: Vec<u64>,
}

struct Body {
    definition: usize,
    entry: usize,
    data: usize,
    asm: Asm,
}

/// A batch of optimized functions awaiting its final mapping address.
pub struct TierPatch<'a> {
    baseline: &'a TierTargets,
    imports: usize,
    bodies: Vec<Body>,
    text: usize,
    bytes: usize,
}

const PAGE: usize = 4096;
const ENDBR64: [u8; 4] = [0xf3, 0x0f, 0x1e, 0xfa];

impl<'a> TierPatch<'a> {
    pub(in crate::x64::compile) fn new(
        baseline: &'a TierTargets,
        imports: usize,
        compiled: Vec<(usize, Asm)>,
    ) -> Result<Self, String> {
        let mut bodies = Vec::with_capacity(compiled.len());
        let (mut text, mut data) = (0usize, 0usize);
        for (definition, asm) in compiled {
            // Keep the original body's loop alignment after the indirect landing pad.
            let code = align_up_checked(
                text.checked_add(ENDBR64.len())
                    .ok_or("tier code overflow")?,
                32,
            )?;
            data = align_up_checked(data, 64)?;
            let entry = code - ENDBR64.len();
            text = code
                .checked_add(asm.code.len())
                .ok_or("tier code overflow")?;
            let data_len = asm.local_rodata.len();
            bodies.push(Body {
                definition,
                entry,
                data,
                asm,
            });
            data = data.checked_add(data_len).ok_or("tier data overflow")?;
        }
        let text = align_up_checked(text, PAGE)?;
        let bytes = text
            .checked_add(align_up_checked(data, PAGE)?)
            .ok_or("tier image overflow")?;
        Ok(Self {
            baseline,
            imports,
            bodies,
            text,
            bytes,
        })
    }

    /// Page-aligned size of the code prefix. Protect it read-execute after linking.
    pub fn text_bytes(&self) -> usize {
        self.text
    }

    /// Total mapping size. Any pages after the code prefix are read-only data.
    pub fn mapped_bytes(&self) -> usize {
        self.bytes
    }

    /// Link into a fresh page-aligned mapping near the original library.
    /// The caller supplies the address of that library's wtime_aot_call_export.
    /// Returns (definition ordinal, entry address) pairs to publish only after
    /// code permissions have been finalized. The mapping must never move.
    pub fn link_into(self, call: usize, mapping: &mut [u8]) -> Result<Vec<(usize, usize)>, String> {
        let base = mapping.as_ptr() as usize;
        if !base.is_multiple_of(PAGE) || mapping.len() != self.bytes {
            return Err("invalid tier mapping".into());
        }
        let text = (call as u64)
            .checked_sub(self.baseline.call)
            .ok_or("invalid call entry")?;
        let ro = text
            .checked_sub(self.baseline.ro_distance)
            .ok_or("invalid baseline data")?;
        let addresses = |offsets: &[u64]| {
            offsets
                .iter()
                .map(|&off| text.checked_add(off).ok_or("baseline address overflow"))
                .collect::<Result<Vec<_>, _>>()
        };
        let mut functions = addresses(&self.baseline.functions)?;
        let helpers = addresses(&self.baseline.helpers)?;
        let mut entries = Vec::with_capacity(self.bodies.len());
        // Direct calls within this batch can skip dispatch. All other calls
        // use stable baseline entries so future promotions stay visible.
        for b in &self.bodies {
            functions[self.imports + b.definition] = (base + b.entry) as u64;
            entries.push((b.definition, base + b.entry));
        }
        // Text addresses are absolute here. Shared constants stay in the
        // baseline, while jump tables and local constants follow this batch.
        let ctx = LinkContext {
            tx_vaddr: 0,
            ro_vaddr: ro,
            local_ro_vaddr: (base + self.text) as u64,
            guest_code_start_vaddr: base as u64,
            guest_code_end_vaddr: (base + self.text) as u64,
            guard_state_vaddr: None,
            gc_safepoint_vaddr: None,
            func_text_offs: &functions,
            helper_text_offs: &helpers,
            store_metadata_vaddr: None,
        };
        mapping[..self.text].fill(0xcc);
        for mut b in self.bodies {
            let code = b.entry + ENDBR64.len();
            let addr = (base + code) as u64;
            let data = self.text + b.data;
            b.asm.patch_jump_tables(addr, (base + data) as u64, None)?;
            mapping[data..data + b.asm.local_rodata.len()].copy_from_slice(&b.asm.local_rodata);
            mapping[b.entry..code].copy_from_slice(&ENDBR64);
            let dst = &mut mapping[code..code + b.asm.code.len()];
            dst.copy_from_slice(&b.asm.code);
            patch_relocs_in_slice(dst, addr, addr, &b.asm.relocs, Some(b.data as u64), &ctx)?;
        }
        Ok(entries)
    }
}
