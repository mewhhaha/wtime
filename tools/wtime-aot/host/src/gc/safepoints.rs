//! Mapped safepoint decoding and return-address lookups.

use crate::abi::{CompactSafepointEntry, SafepointEntry, SafepointHeader};
use crate::config::RegisteredCodeRange;

use wtime_aot::x64::gc_rt::{
    STORE_COMPACT_SAFEPOINTS, STORE_COMPACT_SAFEPOINTS_V2, STORE_COMPACT_SAFEPOINTS_V3,
    STORE_COMPACT_SAFEPOINTS_V3_HEADER_LEN, STORE_COMPACT_SAFEPOINTS_V3_SENTINEL,
    STORE_WIDE_SAFEPOINTS_V2,
};
use wtime_aot::x64::module::MAX_TOTAL_RODATA_BYTES;

pub(super) enum SafepointSlots<'a> {
    Wide(std::slice::Iter<'a, i32>),
    Compact {
        bytes: &'a [u8],
        remaining: u32,
        previous: i32,
    },
}

impl Iterator for SafepointSlots<'_> {
    type Item = i32;

    fn next(&mut self) -> Option<i32> {
        match self {
            Self::Wide(roots) => roots.next().copied(),
            Self::Compact {
                bytes,
                remaining,
                previous,
            } => {
                if *remaining == 0 {
                    return None;
                }
                // Mark the iterator exhausted if a malformed delta or escape
                // cannot be decoded. Successful decoding restores the count.
                let next_remaining = *remaining - 1;
                *remaining = 0;
                let (&first, rest) = bytes.split_first()?;
                if first == 255 {
                    let (absolute, tail) = rest.split_first_chunk::<4>()?;
                    *previous = i32::from_le_bytes(*absolute);
                    *bytes = tail;
                } else {
                    *previous = previous.checked_add(i32::from(first) * 8)?;
                    *bytes = rest;
                }
                *remaining = next_remaining;
                Some(*previous)
            }
        }
    }
}

pub(super) struct SafepointHit<'a> {
    pub(super) frame_caller_ret_off: u32,
    pub(super) slots: SafepointSlots<'a>,
    pub(super) live_callee_mask: u8,
    pub(super) pushed_callee_mask: u8,
}

#[derive(Clone, Copy)]
pub(super) struct SafepointPcCacheEntry {
    pub(super) ret_pc: usize,
    pub(super) range_idx: u32,
    pub(super) entry_idx: u32,
}

fn safepoint_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.get(offset..)?.first_chunk()?))
}

struct SafepointsV3<'a> {
    entries: &'a [[u8; 12]],
    frames: &'a [[u8; 8]],
    counts: &'a [[u8; 8]],
    stream: &'a [u8],
}

impl<'a> SafepointsV3<'a> {
    fn parse(bytes: &'a [u8]) -> Option<Self> {
        let header_len = STORE_COMPACT_SAFEPOINTS_V3_HEADER_LEN;
        let (header, body) = bytes.split_at_checked(header_len)?;
        let entries = safepoint_u32(header, 0)? as usize;
        let frames = safepoint_u32(header, 20)? as usize;
        let counts = safepoint_u32(header, 24)? as usize;
        if safepoint_u32(header, 4)? != STORE_COMPACT_SAFEPOINTS_V3
            || safepoint_u32(header, 8)? as usize != header_len
            || safepoint_u32(header, 16)? as usize != bytes.len()
            || frames > entries
            || counts > entries
        {
            return None;
        }
        let (entries, body) = body.split_at_checked(entries.checked_mul(12)?)?;
        let (frames, body) = body.split_at_checked(frames.checked_mul(8)?)?;
        let (counts, root_section) = body.split_at_checked(counts.checked_mul(8)?)?;
        let (len, stream) = root_section.split_first_chunk::<4>()?;
        if safepoint_u32(header, 12)? as usize != bytes.len() - root_section.len()
            || u32::from_le_bytes(*len) as usize != stream.len()
        {
            return None;
        }
        Some(Self {
            entries: entries.as_chunks().0,
            frames: frames.as_chunks().0,
            counts: counts.as_chunks().0,
            stream,
        })
    }

    fn lookup(&self, rel_pc: u32) -> Option<usize> {
        self.entries
            .binary_search_by_key(&rel_pc, |entry| {
                u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]])
            })
            .ok()
    }

    fn decode(&self, entry_idx: usize) -> Option<SafepointHit<'a>> {
        fn overflow(records: &[[u8; 8]], entry_idx: usize) -> Option<u32> {
            let idx = u32::try_from(entry_idx).ok()?;
            let position = records
                .binary_search_by_key(&idx, |entry| {
                    u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]])
                })
                .ok()?;
            safepoint_u32(records.get(position)?, 4)
        }
        let entry = self.entries.get(entry_idx)?;
        let start = safepoint_u32(entry, 4)? as usize;
        let frame_word = u16::from_le_bytes([entry[8], entry[9]]);
        let slot_word = u16::from_le_bytes([entry[10], entry[11]]);
        let sentinel = STORE_COMPACT_SAFEPOINTS_V3_SENTINEL;
        let frame_caller_ret_off = match frame_word & sentinel {
            field if field == sentinel => overflow(self.frames, entry_idx)?,
            field => 8 + u32::from(field) * 16,
        };
        let num_slots = match slot_word & sentinel {
            field if field == sentinel => {
                let count = overflow(self.counts, entry_idx)?;
                if count < u32::from(sentinel) {
                    return None;
                }
                count
            }
            field => u32::from(field),
        };
        Some(SafepointHit {
            frame_caller_ret_off,
            slots: compact_safepoint_slots(self.stream, start, num_slots)?,
            live_callee_mask: (slot_word >> 11) as u8,
            pushed_callee_mask: (frame_word >> 11) as u8,
        })
    }
}

/// The registered range belongs to a compiler-produced Store image, whose
/// read-only data precedes the executable code without an unmapped gap.
/// Registration carries no exact rodata length, so also bound the declared
/// table extent by the start of guest code.
unsafe fn mapped_safepoints_v3(range: &RegisteredCodeRange) -> Option<SafepointsV3<'_>> {
    let ptr = range.safepoint_header.cast::<u8>();
    let available = range.code_start.checked_sub(ptr.addr())?;
    if available < STORE_COMPACT_SAFEPOINTS_V3_HEADER_LEN {
        return None;
    }
    let size = u32::from_le(unsafe { ptr.add(16).cast::<u32>().read() }) as usize;
    if !(STORE_COMPACT_SAFEPOINTS_V3_HEADER_LEN..=available.min(MAX_TOTAL_RODATA_BYTES))
        .contains(&size)
    {
        return None;
    }
    SafepointsV3::parse(unsafe { std::slice::from_raw_parts(ptr, size) })
}

fn compact_safepoint_slots(stream: &[u8], start: usize, count: u32) -> Option<SafepointSlots<'_>> {
    let bytes = stream.get(start..)?;
    if count as usize > bytes.len() {
        return None;
    }
    Some(SafepointSlots::Compact {
        bytes,
        remaining: count,
        previous: 0,
    })
}

unsafe fn mapped_legacy_entries<T>(
    range: &RegisteredCodeRange,
    hdr: SafepointHeader,
) -> Option<&[T]> {
    let start = usize::try_from(hdr.entries_rel_off).ok()?;
    let slots = usize::try_from(hdr.slots_rel_off).ok()?;
    let count = hdr.num_entries as usize;
    let end = start.checked_add(count.checked_mul(std::mem::size_of::<T>())?)?;
    if start < std::mem::size_of::<SafepointHeader>()
        || !start.is_multiple_of(std::mem::align_of::<T>())
        || !slots.is_multiple_of(4)
        || end > slots
        || slots > MAX_TOTAL_RODATA_BYTES
    {
        return None;
    }
    let entries = unsafe { range.safepoint_header.cast::<u8>().add(start).cast::<T>() };
    Some(unsafe { std::slice::from_raw_parts(entries, count) })
}

#[inline]
unsafe fn decode_legacy_safepoint_entry(
    range: &RegisteredCodeRange,
    hdr: SafepointHeader,
    entry_idx: usize,
) -> Option<SafepointHit<'_>> {
    let hdr_bytes = range.safepoint_header.cast::<u8>();
    if matches!(
        hdr.encoding,
        STORE_COMPACT_SAFEPOINTS | STORE_COMPACT_SAFEPOINTS_V2
    ) {
        let entries = unsafe { mapped_legacy_entries::<CompactSafepointEntry>(range, hdr)? };
        let e = entries.get(entry_idx)?;
        let start = hdr.slots_rel_off as usize;
        if start.checked_add(4)? > MAX_TOTAL_RODATA_BYTES {
            return None;
        }
        let slots = unsafe { hdr_bytes.add(start) };
        let len = unsafe { slots.cast::<u32>().read() } as usize;
        if (start + 4).checked_add(len)? > MAX_TOTAL_RODATA_BYTES {
            return None;
        }
        let stream = unsafe { std::slice::from_raw_parts(slots.add(4), len) };
        let (frame_words, num_slots, live_callee_mask, pushed_callee_mask) =
            if hdr.encoding == STORE_COMPACT_SAFEPOINTS_V2 {
                (
                    e.frame_words & 0x07ff,
                    e.num_slots & 0x07ff,
                    (e.num_slots >> 11) as u8,
                    (e.frame_words >> 11) as u8,
                )
            } else {
                (e.frame_words, e.num_slots, 0, 0)
            };
        return Some(SafepointHit {
            frame_caller_ret_off: u32::from(frame_words) * 8,
            slots: compact_safepoint_slots(stream, e.first_byte as usize, u32::from(num_slots))?,
            live_callee_mask,
            pushed_callee_mask,
        });
    }
    if !matches!(hdr.encoding, 0 | STORE_WIDE_SAFEPOINTS_V2) {
        return None;
    }
    let entries = unsafe { mapped_legacy_entries::<SafepointEntry>(range, hdr)? };
    let e = entries.get(entry_idx)?;
    let (num_slots, live_callee_mask, pushed_callee_mask) =
        if hdr.encoding == STORE_WIDE_SAFEPOINTS_V2 {
            (
                (e.num_slots & 0x003f_ffff) as usize,
                ((e.num_slots >> 22) & 0x1f) as u8,
                ((e.num_slots >> 27) & 0x1f) as u8,
            )
        } else {
            (e.num_slots as usize, 0, 0)
        };
    let start =
        (hdr.slots_rel_off as usize).checked_add((e.first_slot_idx as usize).checked_mul(4)?)?;
    if start.checked_add(num_slots.checked_mul(4)?)? > MAX_TOTAL_RODATA_BYTES {
        return None;
    }
    let roots =
        unsafe { std::slice::from_raw_parts(hdr_bytes.add(start).cast::<i32>(), num_slots) };
    Some(SafepointHit {
        frame_caller_ret_off: e.frame_caller_ret_off,
        slots: SafepointSlots::Wide(roots.iter()),
        live_callee_mask,
        pushed_callee_mask,
    })
}

#[inline]
fn lookup_safepoint_indexed(
    ranges: &[RegisteredCodeRange],
    ret_pc: usize,
) -> Option<(usize, usize, SafepointHit<'_>)> {
    let idx = ranges.partition_point(|r| r.code_end <= ret_pc);
    let range = ranges.get(idx)?;
    if ret_pc < range.code_start || ret_pc >= range.code_end || range.safepoint_header.is_null() {
        return None;
    }
    let rel_pc = u32::try_from(ret_pc - range.code_start).ok()?;
    let hdr = unsafe { *range.safepoint_header };
    if hdr.num_entries == 0 {
        return None;
    }
    // The registered native module owns these immutable, compiler-produced
    // rodata ranges. No index or slot data is copied into a worker's heap.
    if hdr.encoding == STORE_COMPACT_SAFEPOINTS_V3 {
        let table = unsafe { mapped_safepoints_v3(range)? };
        let entry_idx = table.lookup(rel_pc)?;
        return Some((idx, entry_idx, table.decode(entry_idx)?));
    }
    let entry_idx = match hdr.encoding {
        STORE_COMPACT_SAFEPOINTS | STORE_COMPACT_SAFEPOINTS_V2 => {
            let entries = unsafe { mapped_legacy_entries::<CompactSafepointEntry>(range, hdr)? };
            entries
                .binary_search_by_key(&rel_pc, |e| e.ret_pc_rel)
                .ok()?
        }
        0 | STORE_WIDE_SAFEPOINTS_V2 => {
            let entries = unsafe { mapped_legacy_entries::<SafepointEntry>(range, hdr)? };
            entries
                .binary_search_by_key(&rel_pc, |e| e.ret_pc_rel)
                .ok()?
        }
        _ => return None,
    };
    let hit = unsafe { decode_legacy_safepoint_entry(range, hdr, entry_idx)? };
    Some((idx, entry_idx, hit))
}

#[inline]
pub(super) fn lookup_safepoint_cached<'a>(
    ranges: &'a [RegisteredCodeRange],
    pc_cache: &mut [SafepointPcCacheEntry; 64],
    ret_pc: usize,
) -> Option<SafepointHit<'a>> {
    if ret_pc != 0 {
        let slot = ((ret_pc >> 2) ^ (ret_pc >> 8)) & 63;
        let ce = pc_cache[slot];
        if ce.ret_pc == ret_pc {
            let range = ranges.get(ce.range_idx as usize)?;
            let entry_idx = ce.entry_idx as usize;
            let hdr = unsafe { *range.safepoint_header };
            if hdr.encoding == STORE_COMPACT_SAFEPOINTS_V3 {
                return unsafe { mapped_safepoints_v3(range)? }.decode(entry_idx);
            }
            return unsafe { decode_legacy_safepoint_entry(range, hdr, entry_idx) };
        }
        let (range_idx, entry_idx, hit) = lookup_safepoint_indexed(ranges, ret_pc)?;
        if let (Ok(range_idx), Ok(entry_idx)) = (u32::try_from(range_idx), u32::try_from(entry_idx))
        {
            pc_cache[slot] = SafepointPcCacheEntry {
                ret_pc,
                range_idx,
                entry_idx,
            };
        }
        return Some(hit);
    }
    None
}

/// Async-signal-safe, allocation-free lookup of a return address's `frame_caller_ret_off`
/// from a registered module's mapped safepoint table (`SafepointsV3` or legacy encodings).
#[inline]
pub(crate) unsafe fn lookup_safepoint_frame_off_raw(
    code_start: usize,
    code_end: usize,
    safepoint_header: *const SafepointHeader,
    ret_pc: usize,
) -> Option<u32> {
    if ret_pc < code_start || ret_pc >= code_end || safepoint_header.is_null() {
        return None;
    }
    let range = RegisteredCodeRange {
        code_start,
        code_end,
        safepoint_header,
    };
    let rel_pc = u32::try_from(ret_pc - code_start).ok()?;
    let hdr = unsafe { *safepoint_header };
    if hdr.num_entries == 0 {
        return None;
    }
    if hdr.encoding == STORE_COMPACT_SAFEPOINTS_V3 {
        let table = unsafe { mapped_safepoints_v3(&range)? };
        let entry_idx = table.lookup(rel_pc)?;
        return Some(table.decode(entry_idx)?.frame_caller_ret_off);
    }
    let entry_idx = match hdr.encoding {
        STORE_COMPACT_SAFEPOINTS | STORE_COMPACT_SAFEPOINTS_V2 => {
            let entries = unsafe { mapped_legacy_entries::<CompactSafepointEntry>(&range, hdr)? };
            entries
                .binary_search_by_key(&rel_pc, |e| e.ret_pc_rel)
                .ok()?
        }
        0 | STORE_WIDE_SAFEPOINTS_V2 => {
            let entries = unsafe { mapped_legacy_entries::<SafepointEntry>(&range, hdr)? };
            entries
                .binary_search_by_key(&rel_pc, |e| e.ret_pc_rel)
                .ok()?
        }
        _ => return None,
    };
    let hit = unsafe { decode_legacy_safepoint_entry(&range, hdr, entry_idx)? };
    Some(hit.frame_caller_ret_off)
}

#[cfg(test)]
#[inline]
fn lookup_safepoint(ranges: &[RegisteredCodeRange], ret_pc: usize) -> Option<SafepointHit<'_>> {
    lookup_safepoint_indexed(ranges, ret_pc).map(|(_, _, h)| h)
}

#[cfg(test)]
#[test]
fn mapped_safepoints_preserve_prefixes_escapes_and_wide_frames() {
    use wtime_aot::x64::{
        asm::{Asm, SafepointRecord},
        gc_rt::build_safepoint_table,
    };
    let slots = [-16, 0, 8, 3000, 3021];
    for (store, frame, live_mask, pushed_mask, expected_encoding) in [
        (false, 32, 0u8, 0u8, 0u32),
        (true, 32, 0, 0, 1),
        (true, 524288, 0, 0, 0),
        (true, 32, 0b10101, 0b11011, 2),
        (true, 20000, 0b01011, 0b11111, 3),
    ] {
        let mut asm = Asm::new();
        for (i, n) in [0, 1, 3, 4, 5, 4].into_iter().enumerate() {
            asm.safepoints.push(SafepointRecord {
                code_off: 2 * i as u32,
                frame_caller_ret_off: frame,
                gc_slots: slots[..n].to_vec(),
                ext_slots: slots[..n.min(1)].to_vec(),
                live_callee_mask: live_mask,
                pushed_callee_mask: pushed_mask,
            });
        }
        let table = build_safepoint_table(&[asm], &[16], 0, 16, store).unwrap();
        // Simulate mapped rodata with the alignment guaranteed by the ELF emitter.
        let mut mapped = vec![0u32; table.len().div_ceil(4)];
        for (dst, bytes) in mapped.iter_mut().zip(table.chunks(4)) {
            let mut word = [0; 4];
            word[..bytes.len()].copy_from_slice(bytes);
            *dst = u32::from_le_bytes(word);
        }
        assert_eq!(mapped[1], expected_encoding);
        let ranges = [RegisteredCodeRange {
            code_start: 100,
            code_end: 112,
            safepoint_header: mapped.as_ptr().cast(),
        }];
        for (i, n) in [0, 1, 3, 4, 5, 4].into_iter().enumerate() {
            let pc = 100 + i * 2;
            let hit = lookup_safepoint(&ranges, pc).unwrap();
            assert_eq!(hit.frame_caller_ret_off, frame);
            assert_eq!(hit.live_callee_mask, live_mask);
            assert_eq!(hit.pushed_callee_mask, pushed_mask);
            assert_eq!(hit.slots.collect::<Vec<_>>(), slots[..n]);
            assert!(lookup_safepoint(&ranges, pc + 1).is_none());
        }
        for pc in [99, 112] {
            assert!(lookup_safepoint(&ranges, pc).is_none());
        }
    }
}

#[cfg(test)]
type V3SafepointCase = (u32, usize, u8, u8);

#[cfg(test)]
fn v3_safepoint_fixture() -> (Vec<u8>, Vec<i32>, Vec<V3SafepointCase>) {
    use wtime_aot::x64::{
        asm::{Asm, SafepointRecord},
        gc_rt::build_safepoint_table,
    };

    let slots: Vec<i32> = [-16, 0]
        .into_iter()
        .chain((1..70_000).map(|i| i * 8))
        .collect();
    let cases = vec![
        (20_184, 3, 0b10101, 0b11011),
        (40_008, 2047, 0b00111, 0b10001),
        (16_384, 2046, 0b11111, 0b01010),
        (32_744, slots.len(), 0b10000, 0b01101),
        (u32::MAX, 0, 0b01100, 0b00001),
    ];
    let mut asm = Asm::new();
    for (i, &(frame, count, live, pushed)) in cases.iter().enumerate().rev() {
        asm.safepoints.push(SafepointRecord {
            code_off: 2 * i as u32,
            frame_caller_ret_off: frame,
            gc_slots: slots[..count].to_vec(),
            ext_slots: slots[..count.min(1)].to_vec(),
            live_callee_mask: live,
            pushed_callee_mask: pushed,
        });
    }
    let bytes = build_safepoint_table(&[asm], &[0], 0, 0, true).unwrap();
    (bytes, slots, cases)
}

#[cfg(test)]
#[test]
fn mapped_v3_safepoints_preserve_large_frames_counts_and_masks() {
    let (bytes, slots, cases) = v3_safepoint_fixture();
    assert_eq!(safepoint_u32(&bytes, 4), Some(STORE_COMPACT_SAFEPOINTS_V3));
    let v3 = SafepointsV3::parse(&bytes).unwrap();
    assert_eq!(
        v3.frames
            .iter()
            .map(|record| safepoint_u32(record, 0).unwrap())
            .collect::<Vec<_>>(),
        [1, 2, 4]
    );
    assert_eq!(
        v3.counts
            .iter()
            .map(|record| safepoint_u32(record, 0).unwrap())
            .collect::<Vec<_>>(),
        [1, 3]
    );
    assert_eq!(
        v3.stream.len(),
        slots.len() + 4,
        "all prefixes share one stream and one escape"
    );
    assert_eq!(
        v3.entries[0][8] as u32 | ((v3.entries[0][9] as u32 & 7) << 8),
        (20_184 - 8) / 16
    );
    assert_eq!(
        bytes.len(),
        28 + 12 * cases.len() + 8 * 5 + 4 + v3.stream.len()
    );

    let mut mapped = vec![0u32; bytes.len().div_ceil(4)];
    for (dst, src) in mapped.iter_mut().zip(bytes.chunks(4)) {
        let mut word = [0; 4];
        word[..src.len()].copy_from_slice(src);
        *dst = u32::from_le_bytes(word);
    }
    let code_start = mapped.as_ptr().addr() + bytes.len();
    let ranges = [RegisteredCodeRange {
        code_start,
        code_end: code_start + 2 * cases.len(),
        safepoint_header: mapped.as_ptr().cast(),
    }];
    let mut cache = [SafepointPcCacheEntry {
        ret_pc: 0,
        range_idx: 0,
        entry_idx: 0,
    }; 64];
    for (i, (frame, count, live, pushed)) in cases.into_iter().enumerate() {
        let pc = code_start + 2 * i;
        for _ in 0..2 {
            let hit = lookup_safepoint_cached(&ranges, &mut cache, pc).unwrap();
            assert_eq!(hit.frame_caller_ret_off, frame);
            assert_eq!(hit.live_callee_mask, live);
            assert_eq!(hit.pushed_callee_mask, pushed);
            assert!(hit.slots.eq(slots[..count].iter().copied()));
        }
        assert!(lookup_safepoint(&ranges, pc + 1).is_none());
    }
}

#[cfg(test)]
#[test]
fn v3_safepoints_check_truncation_overflow_records_and_slot_decoding() {
    let (bytes, _, _) = v3_safepoint_fixture();
    let entries_end = 28 + 12 * 5;
    let counts_start = entries_end + 8 * 3;
    let stream_start = counts_start + 8 * 2 + 4;
    for offset in [0, 8, 12, 16, 20, 24, stream_start - 4] {
        let mut malformed = bytes.clone();
        malformed[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(SafepointsV3::parse(&malformed).is_none(), "offset {offset}");
    }
    for end in [
        0,
        27,
        entries_end - 1,
        counts_start,
        stream_start,
        bytes.len() - 1,
    ] {
        assert!(SafepointsV3::parse(&bytes[..end]).is_none());
    }
    for (offset, value, entry) in [
        (28 + 4, u32::MAX, 0),           // invalid stream offset
        (entries_end, 0, 1),             // missing frame overflow entry
        (counts_start, 0, 1),            // missing slot-count overflow entry
        (counts_start + 4, u32::MAX, 1), // slot count exceeds available stream
        (counts_start + 4, 2046, 1),     // overflow count below sentinel
    ] {
        let mut malformed = bytes.clone();
        malformed[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        assert!(
            SafepointsV3::parse(&malformed)
                .unwrap()
                .decode(entry)
                .is_none()
        );
    }
    let mut slots = compact_safepoint_slots(&[255, 0], 0, 1).unwrap();
    assert_eq!(slots.next(), None);
    assert_eq!(slots.next(), None);

    let mut stream = vec![255];
    stream.extend_from_slice(&i32::MAX.to_le_bytes());
    stream.push(1);
    let mut slots = compact_safepoint_slots(&stream, 0, 2).unwrap();
    assert_eq!(slots.next(), Some(i32::MAX));
    assert_eq!(slots.next(), None);
    assert_eq!(slots.next(), None);
}
