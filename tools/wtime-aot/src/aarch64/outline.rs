//! Checked outlining of finalized, pre-link function bodies. Offsets in split
//! functions count entry bytes followed immediately by cold bytes (no padding).
use super::asm::{A64Asm, A64RelocKind, A64RelocTarget, Fixup};
use super::lower::{Fragment, StartupCode};
use crate::x64::NativeOutlineSite;
use std::cell::Cell;
use std::collections::{BTreeMap, btree_map::Entry};
use std::ops::Range;

// The lowering driver constructs an assembler for each fragment on the current
// worker. Scope recording to those constructors, including early exits.
thread_local! { static RECORD: Cell<bool> = const { Cell::new(false) }; }
pub(super) fn recording<T>(lower: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            RECORD.set(self.0);
        }
    }
    let _reset = Reset(RECORD.replace(true));
    lower()
}

#[derive(Default)]
pub(super) struct Recording {
    pub words: Vec<u32>, // Zero marks a gap between whitelisted encoders.
    pub fixups: Vec<Fixup>,
    pub original_len: usize, // Excludes conditional veneers appended by finish().
}

impl Recording {
    pub fn for_current_function() -> Option<Box<Self>> {
        RECORD.get().then(Box::default)
    }
}

// Same bound as the x64 outline recorder.
const MAX_INSTRUCTIONS: usize = 24;
pub(super) type Groups = BTreeMap<u32, Vec<u32>>;

fn add_group(groups: &mut Groups, id: u32, words: &[u32]) -> Result<(), String> {
    match groups.entry(id) {
        Entry::Vacant(slot) => {
            slot.insert(words.to_vec());
        }
        Entry::Occupied(slot) if slot.get() != words => {
            return Err("conflicting native outline group".into());
        }
        Entry::Occupied(_) => {}
    }
    Ok(())
}

pub(super) fn merge(groups: &mut Groups, other: Groups) -> Result<(), String> {
    for (id, body) in other {
        add_group(groups, id, &body)?;
    }
    Ok(())
}

pub(super) fn apply(
    asm: &mut A64Asm,
    receipt: &mut StartupCode,
    digest: [u8; 32],
    sites: &[NativeOutlineSite],
    frame_blocks: &[bool],
    groups: &mut Groups,
) -> Result<(), String> {
    let entry_len = asm.pos();
    let mut hash = crate::sha256::Sha256::new();
    hash.update(&asm.code);
    if let Some(cold) = &receipt.cold {
        hash.update(&cold.asm.code);
    }
    if hash.finish() != digest {
        return Err("native outline digest mismatch".into());
    }
    let first_cold = sites.partition_point(|s| (s.start as usize) < entry_len);
    if first_cold < sites.len() && receipt.cold.is_none() {
        return Err("native outline site outside function".into());
    }
    for (fragment, base, slice) in [
        (Fragment::Entry, 0, &sites[..first_cold]),
        (Fragment::Cold, entry_len, &sites[first_cold..]),
    ] {
        let body = match fragment {
            Fragment::Entry => &mut *asm,
            Fragment::Cold => {
                let Some(cold) = &mut receipt.cold else {
                    continue;
                };
                &mut cold.asm
            }
        };
        if slice.is_empty() {
            body.outline = None;
            continue;
        }
        let mut blocks: Vec<_> = receipt
            .blocks
            .iter()
            .zip(frame_blocks)
            .filter(|((f, r), safe)| *f == fragment && **safe && !r.is_empty())
            .map(|((_, r), _)| r.clone())
            .collect();
        blocks.sort_unstable_by_key(|r| r.start);
        let local_sites: Vec<_> = slice
            .iter()
            .map(|s| Site {
                range: s.start as usize - base..s.end as usize - base,
                group: s.group,
            })
            .collect();
        let map = rewrite(body, &local_sites, &blocks, groups)?;
        for (f, r) in &mut receipt.blocks {
            if *f == fragment {
                *r = map.pc(r.start)..map.pc(r.end);
            }
        }
        if let Some(cold) = &mut receipt.cold {
            for (from, to) in &mut cold.branches {
                for p in [from, to] {
                    if p.fragment == fragment {
                        p.offset = map.pc(p.offset);
                    }
                }
            }
            for (_, targets) in &mut cold.jump_tables {
                for p in targets {
                    if p.fragment == fragment {
                        p.offset = map.pc(p.offset);
                    }
                }
            }
        }
    }
    Ok(())
}

struct Site {
    range: Range<usize>,
    group: u32,
}
struct Remap(Vec<(usize, usize)>);
impl Remap {
    fn pc(&self, pc: usize) -> usize {
        let n = self.0.partition_point(|&(end, _)| end <= pc);
        pc - n.checked_sub(1).map_or(0, |i| self.0[i].1)
    }
}

fn rewrite(
    asm: &mut A64Asm,
    sites: &[Site],
    blocks: &[Range<usize>],
    groups: &mut Groups,
) -> Result<Remap, String> {
    let record = asm
        .outline
        .take()
        .ok_or("missing native outline recording")?;
    let overlaps = |start, end| {
        sites
            .get(sites.partition_point(|s| s.range.end <= start))
            .is_some_and(|s| s.range.start < end)
    };
    let internal = |pc| {
        sites
            .get(sites.partition_point(|s| s.range.end <= pc))
            .is_some_and(|s| s.range.start < pc)
    };
    if asm.labels.iter().flatten().any(|&pc| internal(pc))
        || asm
            .safepoints
            .iter()
            .any(|s| overlaps(s.code_off as usize, s.code_off as usize + 1))
        || record.fixups.iter().any(|f| overlaps(f.off, f.off + 4))
        || asm.relocs.iter().any(|r| {
            overlaps(
                r.patch_off,
                r.patch_off
                    + match r.kind {
                        A64RelocKind::Branch26 => 4,
                        A64RelocKind::AdrpAdd => 8,
                    },
            )
        })
    {
        return Err("native outline crosses a label, safepoint, branch or relocation".into());
    }
    let mut out = A64Asm::new();
    let mut previous = 0;
    let mut map = Remap(Vec::with_capacity(sites.len()));
    for site in sites {
        let Range { start, end } = site.range;
        // The shared plan caps sites at 24 native instructions. Its byte bounds
        // accommodate variable-width x64 instructions, so check the A64 count.
        if start % 4 != 0
            || end % 4 != 0
            || !(2..=MAX_INSTRUCTIONS).contains(&(site.range.len() / 4))
            || end > record.original_len
            || !blocks
                .get(blocks.partition_point(|b| b.end <= start))
                .is_some_and(|b| b.start <= start && end <= b.end)
        {
            return Err("native outline outside aligned, framed block instructions".into());
        }
        let words = record
            .words
            .get(start / 4..end / 4)
            .filter(|words| !words.contains(&0))
            .ok_or("unproved native outline instruction")?;
        if !words
            .iter()
            .zip(asm.code[start..end].as_chunks::<4>().0)
            .all(|(&word, bytes)| word.to_le_bytes() == *bytes)
        {
            return Err("native outline instruction changed during finalization".into());
        }
        add_group(groups, site.group, words)?;
        out.code.extend_from_slice(&asm.code[previous..start]);
        out.bl_reloc(A64RelocTarget::Helper(
            super::FIRST_OUTLINE_HELPER + site.group,
        ));
        map.0.push((end, end - out.pos()));
        previous = end;
    }
    out.code
        .extend_from_slice(&asm.code[previous..record.original_len]);
    asm.code = out.code;
    for pc in asm.labels.iter_mut().flatten() {
        *pc = map.pc(*pc);
    }
    for sp in &mut asm.safepoints {
        sp.code_off = map.pc(sp.code_off as usize) as u32;
    }
    for r in &mut asm.relocs {
        r.patch_off = map.pc(r.patch_off);
    }
    asm.relocs.extend(out.relocs);
    asm.relocs.sort_unstable_by_key(|r| r.patch_off);
    let mut fixups = record.fixups;
    for f in &mut fixups {
        f.off = map.pc(f.off);
    }
    asm.refinish(fixups)?;
    Ok(map)
}

/// Each outstanding thunk call targets a helper slot. Before a fragment would
/// push that slot out of BL range, bind it to a B veneer and start a new slot.
/// B-only veneers preserve NZCV, LR and all registers live across the site.
pub(super) struct Thunks {
    groups: Groups,
    slots: BTreeMap<u32, usize>,
    earliest: Option<usize>,
    veneers: Vec<super::asm::A64Reloc>,
}

impl Thunks {
    pub fn new(groups: Groups) -> Self {
        Self {
            groups,
            slots: BTreeMap::new(),
            earliest: None,
            veneers: Vec::new(),
        }
    }

    pub fn before_fragment(
        &mut self,
        text: &mut Vec<u8>,
        helpers: &mut Vec<Option<usize>>,
        next_len: usize,
    ) {
        // Allow for alignment and for every thunk and veneer at the tail.
        let tail = 16 + self.groups.len() * (MAX_INSTRUCTIONS + 2) * 4;
        if self
            .earliest
            .is_some_and(|pc| text.len() - pc + next_len + tail >= 1 << 27)
        {
            let base = text.len();
            let mut island = A64Asm::new();
            for slot in self.slots.values_mut() {
                helpers[*slot] = Some(base + island.pos());
                *slot = helpers.len();
                helpers.push(None);
                island.b_reloc(A64RelocTarget::Helper(*slot as u32));
            }
            text.extend_from_slice(&island.code);
            self.veneers
                .extend(island.relocs.into_iter().map(|mut reloc| {
                    reloc.patch_off += base;
                    reloc
                }));
            self.earliest = Some(base);
        }
    }

    pub fn bind_calls(&mut self, asm: &mut A64Asm, base: usize, helpers: &mut Vec<Option<usize>>) {
        if self.groups.is_empty() {
            return;
        }
        for r in &mut asm.relocs {
            if let A64RelocTarget::Helper(h) = r.target
                && h >= super::FIRST_OUTLINE_HELPER
            {
                let slot = self
                    .slots
                    .entry(h - super::FIRST_OUTLINE_HELPER)
                    .or_insert_with(|| {
                        helpers.push(None);
                        helpers.len() - 1
                    });
                r.target = A64RelocTarget::Helper(*slot as u32);
                self.earliest.get_or_insert(base + r.patch_off);
            }
        }
    }

    pub fn link(self, text: &mut Vec<u8>, helpers: &mut [Option<usize>]) -> Result<(), String> {
        for (id, words) in self.groups {
            if (words.len() + 1) * 4 > super::MAX_TOTAL_CODE_BYTES.saturating_sub(text.len()) {
                return Err("native outline thunks exceed .text limit".into());
            }
            helpers[self.slots[&id]] = Some(text.len());
            let mut thunk = A64Asm::new();
            for word in words {
                thunk.emit(word);
            }
            thunk.ret();
            text.extend_from_slice(&thunk.code);
        }
        super::patch_a64_relocs(text, 0, 0, &self.veneers, |t| {
            let A64RelocTarget::Helper(h) = t else {
                unreachable!()
            };
            Ok(helpers[h as usize].ok_or("missing native outline veneer target")? as u64)
        })
    }
}
