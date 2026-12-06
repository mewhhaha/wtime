//! RFC 7541 HPACK header compression/decompression and strict RFC 9113 §8.2 header &
//! pseudo-header validation.
//!
//! Includes:
//! - Complete RFC 7541 Appendix A static table (all 61 entries).
//! - FIFO dynamic table with exact RFC 7541 §4.1 entry sizing (`name.len() + value.len() + 32`),
//!   `SETTINGS_HEADER_TABLE_SIZE` enforcement, and strict Dynamic Table Size Update placement and
//!   chain-length validation.
//! - Overflow-safe variable-length integer codec (RFC 7541 §5.1).
//! - Strict RFC 9113 §8.2 / §8.3 request, response, and trailer header validation.

use std::collections::VecDeque;

use super::huffman::{huffman_decode, huffman_encode_into, huffman_encoded_len};
use super::{H2Error, H2ErrorCode, H2Header, H2RequestHead, H2ResponseHead};

/// Raw decoded HPACK header field list (`(name_bytes, value_bytes)` pairs).
pub type RawHeaderList = Vec<(Vec<u8>, Vec<u8>)>;

/// Per-entry overhead in octets specified by RFC 7541 §4.1 and RFC 9113 §6.5.2.
pub const HEADER_ENTRY_OVERHEAD: usize = 32;

/// Default HPACK dynamic table size (`SETTINGS_HEADER_TABLE_SIZE`, RFC 9113 §6.5.2).
pub const DEFAULT_HEADER_TABLE_SIZE: usize = 4_096;

/// Default maximum decoded header list size (`SETTINGS_MAX_HEADER_LIST_SIZE`).
pub const DEFAULT_MAX_HEADER_LIST_SIZE: usize = 65_536;

/// Maximum consecutive Dynamic Table Size Updates permitted at the beginning of a single header
/// block (RFC 7541 §4.2 requires at most 2 in normal operation; capping at 8 guards against
/// size-update flood attacks).
pub const MAX_DYNAMIC_TABLE_SIZE_UPDATES_PER_BLOCK: usize = 8;

/// Complete RFC 7541 Appendix A static table (61 entries, 1-indexed on the wire).
pub const STATIC_TABLE: [(&str, &str); 61] = [
    (":authority", ""),                   // 1
    (":method", "GET"),                   // 2
    (":method", "POST"),                  // 3
    (":path", "/"),                       // 4
    (":path", "/index.html"),             // 5
    (":scheme", "http"),                  // 6
    (":scheme", "https"),                 // 7
    (":status", "200"),                   // 8
    (":status", "204"),                   // 9
    (":status", "206"),                   // 10
    (":status", "304"),                   // 11
    (":status", "400"),                   // 12
    (":status", "404"),                   // 13
    (":status", "500"),                   // 14
    ("accept-charset", ""),               // 15
    ("accept-encoding", "gzip, deflate"), // 16
    ("accept-language", ""),              // 17
    ("accept-ranges", ""),                // 18
    ("accept", ""),                       // 19
    ("access-control-allow-origin", ""),  // 20
    ("age", ""),                          // 21
    ("allow", ""),                        // 22
    ("authorization", ""),                // 23
    ("cache-control", ""),                // 24
    ("content-disposition", ""),          // 25
    ("content-encoding", ""),             // 26
    ("content-language", ""),             // 27
    ("content-length", ""),               // 28
    ("content-location", ""),             // 29
    ("content-range", ""),                // 30
    ("content-type", ""),                 // 31
    ("cookie", ""),                       // 32
    ("date", ""),                         // 33
    ("etag", ""),                         // 34
    ("expect", ""),                       // 35
    ("expires", ""),                      // 36
    ("from", ""),                         // 37
    ("host", ""),                         // 38
    ("if-match", ""),                     // 39
    ("if-modified-since", ""),            // 40
    ("if-none-match", ""),                // 41
    ("if-range", ""),                     // 42
    ("if-unmodified-since", ""),          // 43
    ("last-modified", ""),                // 44
    ("link", ""),                         // 45
    ("location", ""),                     // 46
    ("max-forwards", ""),                 // 47
    ("proxy-authenticate", ""),           // 48
    ("proxy-authorization", ""),          // 49
    ("range", ""),                        // 50
    ("referer", ""),                      // 51
    ("refresh", ""),                      // 52
    ("retry-after", ""),                  // 53
    ("server", ""),                       // 54
    ("set-cookie", ""),                   // 55
    ("strict-transport-security", ""),    // 56
    ("transfer-encoding", ""),            // 57
    ("user-agent", ""),                   // 58
    ("vary", ""),                         // 59
    ("via", ""),                          // 60
    ("www-authenticate", ""),             // 61
];

// -----------------------------------------------------------------------------
// Overflow-Safe Variable-Length Integer Codec (RFC 7541 §5.1)
// -----------------------------------------------------------------------------

/// Encodes an unsigned integer `value` into `dst` using an `N`-bit prefix (`1..=8`) combined with
/// `first_byte_bits` in the upper bits (RFC 7541 §5.1).
pub fn encode_hpack_int(dst: &mut Vec<u8>, prefix_bits: u8, first_byte_bits: u8, value: usize) {
    debug_assert!((1..=8).contains(&prefix_bits));
    let max_prefix = ((1u16 << prefix_bits) - 1) as usize;
    if value < max_prefix {
        dst.push(first_byte_bits | (value as u8));
        return;
    }
    dst.push(first_byte_bits | (max_prefix as u8));
    let mut rem = value - max_prefix;
    while rem >= 128 {
        dst.push(((rem & 0x7f) as u8) | 0x80);
        rem >>= 7;
    }
    dst.push(rem as u8);
}

/// Decodes an RFC 7541 §5.1 variable-length integer with an `N`-bit prefix (`1..=8`), advancing
/// `*pos` past the decoded integer.
///
/// Rejects truncated encodings, integer overflows, and excessively long continuation chains.
pub fn decode_hpack_int(src: &[u8], pos: &mut usize, prefix_bits: u8) -> Result<usize, H2Error> {
    if !(1..=8).contains(&prefix_bits) {
        return Err(H2Error::connection(
            H2ErrorCode::InternalError,
            "invalid HPACK integer prefix width",
        ));
    }
    if *pos >= src.len() {
        return Err(H2Error::connection(
            H2ErrorCode::CompressionError,
            "truncated HPACK integer",
        ));
    }
    let max_prefix = ((1u16 << prefix_bits) - 1) as u8;
    let first = src[*pos] & max_prefix;
    *pos += 1;

    if first < max_prefix {
        return Ok(usize::from(first));
    }

    let mut value = u64::from(max_prefix);
    let mut shift: u32 = 0;

    loop {
        if *pos >= src.len() {
            return Err(H2Error::connection(
                H2ErrorCode::CompressionError,
                "truncated HPACK multi-byte integer",
            ));
        }
        // Reject overly long encodings (> 5 continuation bytes / > 35 bits) to avoid DoS and
        // overflow.
        if shift >= 35 {
            return Err(H2Error::connection(
                H2ErrorCode::CompressionError,
                "HPACK integer exceeds maximum supported width",
            ));
        }
        let octet = src[*pos];
        *pos += 1;

        let part = u64::from(octet & 0x7f).checked_shl(shift).ok_or_else(|| {
            H2Error::connection(
                H2ErrorCode::CompressionError,
                "HPACK integer shift overflow",
            )
        })?;
        value = value.checked_add(part).ok_or_else(|| {
            H2Error::connection(H2ErrorCode::CompressionError, "HPACK integer overflow")
        })?;
        if value > u64::from(u32::MAX) {
            return Err(H2Error::connection(
                H2ErrorCode::CompressionError,
                "HPACK integer exceeds 32-bit bound",
            ));
        }
        if (octet & 0x80) == 0 {
            break;
        }
        shift += 7;
    }

    usize::try_from(value)
        .map_err(|_| H2Error::connection(H2ErrorCode::CompressionError, "HPACK integer overflow"))
}

// -----------------------------------------------------------------------------
// Dynamic Table (RFC 7541 §4)
// -----------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct DynamicTable {
    entries: VecDeque<(Vec<u8>, Vec<u8>)>,
    size: usize,
    max_size: usize,
    hard_max_size: usize,
}

impl DynamicTable {
    fn new(max_size: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            size: 0,
            max_size,
            hard_max_size: max_size,
        }
    }

    fn entry_size(name: &[u8], value: &[u8]) -> usize {
        name.len()
            .saturating_add(value.len())
            .saturating_add(HEADER_ENTRY_OVERHEAD)
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn size(&self) -> usize {
        self.size
    }

    fn max_size(&self) -> usize {
        self.max_size
    }

    fn hard_max_size(&self) -> usize {
        self.hard_max_size
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.size = 0;
    }

    fn evict_to(&mut self, target_size: usize) {
        while self.size > target_size {
            if let Some((n, v)) = self.entries.pop_back() {
                self.size = self.size.saturating_sub(Self::entry_size(&n, &v));
            } else {
                self.size = 0;
                break;
            }
        }
    }

    fn insert(&mut self, name: Vec<u8>, value: Vec<u8>) {
        let entry_sz = Self::entry_size(&name, &value);
        if entry_sz > self.max_size {
            // RFC 7541 §4.4: attempting to add an entry larger than max size empties the table
            // without treating it as an error.
            self.clear();
            return;
        }
        let target = self.max_size - entry_sz;
        self.evict_to(target);
        self.entries.push_front((name, value));
        self.size = self.size.saturating_add(entry_sz);
    }

    fn apply_size_update(&mut self, new_max: usize) -> Result<(), H2Error> {
        if new_max > self.hard_max_size {
            return Err(H2Error::connection(
                H2ErrorCode::CompressionError,
                format!(
                    "HPACK dynamic table size update ({new_max}) exceeds negotiated maximum ({})",
                    self.hard_max_size
                ),
            ));
        }
        self.max_size = new_max;
        self.evict_to(new_max);
        Ok(())
    }

    fn set_hard_max_size(&mut self, new_hard_max: usize) {
        self.hard_max_size = new_hard_max;
        if self.max_size > new_hard_max {
            self.max_size = new_hard_max;
            self.evict_to(new_hard_max);
        }
    }

    fn set_hard_max_size_deferred(&mut self, new_hard_max: usize) {
        self.hard_max_size = new_hard_max;
    }

    fn get_indexed(&self, index: usize) -> Option<(&[u8], &[u8])> {
        if index == 0 {
            return None;
        }
        if index <= STATIC_TABLE.len() {
            let (n, v) = STATIC_TABLE[index - 1];
            return Some((n.as_bytes(), v.as_bytes()));
        }
        let dyn_idx = index - STATIC_TABLE.len() - 1;
        self.entries
            .get(dyn_idx)
            .map(|(n, v)| (n.as_slice(), v.as_slice()))
    }

    fn find(&self, name: &[u8], value: &[u8]) -> (Option<usize>, Option<usize>) {
        let mut name_match: Option<usize> = None;

        for (i, &(sn, sv)) in STATIC_TABLE.iter().enumerate() {
            if sn.as_bytes() == name {
                let idx = i + 1;
                if sv.as_bytes() == value {
                    return (Some(idx), Some(idx));
                }
                if name_match.is_none() {
                    name_match = Some(idx);
                }
            }
        }

        for (i, (dn, dv)) in self.entries.iter().enumerate() {
            if dn.as_slice() == name {
                let idx = STATIC_TABLE.len() + 1 + i;
                if dv.as_slice() == value {
                    return (Some(idx), Some(idx));
                }
                if name_match.is_none() {
                    name_match = Some(idx);
                }
            }
        }

        (None, name_match)
    }
}

// -----------------------------------------------------------------------------
// HPACK Decoder (RFC 7541)
// -----------------------------------------------------------------------------

/// Stateful RFC 7541 HPACK header block decoder.
#[derive(Clone, Debug)]
pub struct HpackDecoder {
    dynamic: DynamicTable,
    max_header_list_size: usize,
    max_size_updates_per_block: usize,
    /// When a `SETTINGS_HEADER_TABLE_SIZE` reduction has been acknowledged by the peer, RFC 7541
    /// §4.2 requires a Dynamic Table Size Update `<= required_size_update` at the start of the
    /// next decoded header block.
    required_size_update: Option<usize>,
}

impl Default for HpackDecoder {
    fn default() -> Self {
        Self::new(DEFAULT_HEADER_TABLE_SIZE, DEFAULT_MAX_HEADER_LIST_SIZE)
    }
}

impl HpackDecoder {
    /// Creates a new HPACK decoder with the given `max_table_size` (`SETTINGS_HEADER_TABLE_SIZE`)
    /// and `max_header_list_size` (`SETTINGS_MAX_HEADER_LIST_SIZE`).
    pub fn new(max_table_size: usize, max_header_list_size: usize) -> Self {
        Self {
            dynamic: DynamicTable::new(max_table_size),
            max_header_list_size,
            max_size_updates_per_block: MAX_DYNAMIC_TABLE_SIZE_UPDATES_PER_BLOCK,
            required_size_update: None,
        }
    }

    /// Updates the hard maximum dynamic table size advertised via `SETTINGS_HEADER_TABLE_SIZE`.
    pub fn set_max_table_size(&mut self, max_table_size: usize) {
        self.dynamic.set_hard_max_size(max_table_size);
        if let Some(req) = self.required_size_update {
            self.required_size_update = Some(req.min(max_table_size));
        }
    }

    /// Applies a `SETTINGS_HEADER_TABLE_SIZE` update at the RFC 7541 §4.2 / RFC 9113 §4.3
    /// `SETTINGS(ACK)` boundary.
    ///
    /// If `new_max` is smaller than the currently active dynamic table max size, records that the
    /// peer MUST emit a Dynamic Table Size Update `<= new_max` at the start of its next header
    /// block rather than immediately rejecting in-flight blocks sent prior to the `ACK`.
    pub fn acknowledge_max_table_size(&mut self, new_max: usize) {
        let needs_reduction = new_max < self.dynamic.max_size();
        self.dynamic.set_hard_max_size_deferred(new_max);
        if needs_reduction {
            self.required_size_update = Some(match self.required_size_update {
                Some(prev) => prev.min(new_max),
                None => new_max,
            });
        }
    }

    /// Updates `SETTINGS_MAX_HEADER_LIST_SIZE` enforced during decoding.
    pub fn set_max_header_list_size(&mut self, max_header_list_size: usize) {
        self.max_header_list_size = max_header_list_size;
    }

    /// Returns the current dynamic table size in octets (RFC 7541 §4.1).
    pub fn dynamic_table_size(&self) -> usize {
        self.dynamic.size()
    }

    /// Returns the current number of entries in the dynamic table.
    pub fn dynamic_table_len(&self) -> usize {
        self.dynamic.len()
    }

    /// Returns the current effective maximum dynamic table size.
    pub fn dynamic_table_max_size(&self) -> usize {
        self.dynamic.max_size()
    }

    /// Returns the hard maximum dynamic table size from `SETTINGS_HEADER_TABLE_SIZE`.
    pub fn hard_max_table_size(&self) -> usize {
        self.dynamic.hard_max_size()
    }

    /// Returns an immutable view of dynamic table entry `idx` (`0` = most recently inserted).
    pub fn dynamic_entry(&self, idx: usize) -> Option<(&[u8], &[u8])> {
        self.dynamic
            .entries
            .get(idx)
            .map(|(n, v)| (n.as_slice(), v.as_slice()))
    }

    /// Decodes a complete HPACK header block fragment into raw `(name, value)` byte pairs while
    /// enforcing `SETTINGS_MAX_HEADER_LIST_SIZE`, Huffman validity, and Dynamic Table Size Update
    /// placement rules.
    pub fn decode_block(&mut self, block: &[u8]) -> Result<RawHeaderList, H2Error> {
        let mut headers = Vec::new();
        let mut pos = 0usize;
        let mut seen_header = false;
        let mut size_updates = 0usize;
        let mut header_list_size = 0usize;
        let mut min_size_update_seen: Option<usize> = None;

        while pos < block.len() {
            let first = block[pos];

            if (first & 0x80) != 0 {
                // RFC 7541 §6.1: Indexed Header Field Representation (7-bit prefix).
                self.enforce_required_size_update(&mut min_size_update_seen)?;
                let idx = decode_hpack_int(block, &mut pos, 7)?;
                let (name, value) = self.dynamic.get_indexed(idx).ok_or_else(|| {
                    H2Error::connection(
                        H2ErrorCode::CompressionError,
                        format!("HPACK indexed header index {idx} out of range"),
                    )
                })?;
                let name = name.to_vec();
                let value = value.to_vec();
                seen_header = true;
                self.account_header_size(&mut header_list_size, &name, &value)?;
                headers.push((name, value));
            } else if (first & 0x40) != 0 {
                // RFC 7541 §6.2.1: Literal Header Field with Incremental Indexing (6-bit prefix).
                self.enforce_required_size_update(&mut min_size_update_seen)?;
                let name_idx = decode_hpack_int(block, &mut pos, 6)?;
                let name = self.decode_name(block, &mut pos, name_idx, header_list_size)?;
                let value = self.decode_string(block, &mut pos, header_list_size, name.len())?;
                seen_header = true;
                self.account_header_size(&mut header_list_size, &name, &value)?;
                self.dynamic.insert(name.clone(), value.clone());
                headers.push((name, value));
            } else if (first & 0x20) != 0 {
                // RFC 7541 §6.3: Dynamic Table Size Update (5-bit prefix).
                if seen_header {
                    return Err(H2Error::connection(
                        H2ErrorCode::CompressionError,
                        "HPACK dynamic table size update must occur before any header field",
                    ));
                }
                size_updates += 1;
                if size_updates > self.max_size_updates_per_block {
                    return Err(H2Error::connection(
                        H2ErrorCode::CompressionError,
                        "excessive chained HPACK dynamic table size updates",
                    ));
                }
                let new_size = decode_hpack_int(block, &mut pos, 5)?;
                self.dynamic.apply_size_update(new_size)?;
                min_size_update_seen = Some(match min_size_update_seen {
                    Some(prev) => prev.min(new_size),
                    None => new_size,
                });
            } else {
                // RFC 7541 §6.2.2 (Without Indexing, 0000xxxx) and §6.2.3 (Never Indexed, 0001xxxx).
                self.enforce_required_size_update(&mut min_size_update_seen)?;
                let name_idx = decode_hpack_int(block, &mut pos, 4)?;
                let name = self.decode_name(block, &mut pos, name_idx, header_list_size)?;
                let value = self.decode_string(block, &mut pos, header_list_size, name.len())?;
                seen_header = true;
                self.account_header_size(&mut header_list_size, &name, &value)?;
                headers.push((name, value));
            }
        }

        self.enforce_required_size_update(&mut min_size_update_seen)?;

        Ok(headers)
    }

    fn enforce_required_size_update(
        &mut self,
        min_size_update_seen: &mut Option<usize>,
    ) -> Result<(), H2Error> {
        if let Some(required) = self.required_size_update {
            if min_size_update_seen.is_none_or(|seen| seen > required) {
                return Err(H2Error::connection(
                    H2ErrorCode::CompressionError,
                    format!(
                        "missing required HPACK dynamic table size update <= {required} after SETTINGS_HEADER_TABLE_SIZE reduction"
                    ),
                ));
            }
            self.required_size_update = None;
        }
        Ok(())
    }

    fn account_header_size(
        &self,
        running_total: &mut usize,
        name: &[u8],
        value: &[u8],
    ) -> Result<(), H2Error> {
        let entry = DynamicTable::entry_size(name, value);
        *running_total = running_total.saturating_add(entry);
        if *running_total > self.max_header_list_size {
            return Err(H2Error::connection(
                H2ErrorCode::EnhanceYourCalm,
                format!(
                    "decoded header list size ({}) exceeds SETTINGS_MAX_HEADER_LIST_SIZE ({})",
                    *running_total, self.max_header_list_size
                ),
            ));
        }
        Ok(())
    }

    fn remaining_string_budget(&self, header_list_size: usize, already_in_field: usize) -> usize {
        self.max_header_list_size
            .saturating_sub(header_list_size)
            .saturating_sub(HEADER_ENTRY_OVERHEAD)
            .saturating_sub(already_in_field)
    }

    fn decode_name(
        &self,
        block: &[u8],
        pos: &mut usize,
        name_idx: usize,
        header_list_size: usize,
    ) -> Result<Vec<u8>, H2Error> {
        if name_idx == 0 {
            self.decode_string(block, pos, header_list_size, 0)
        } else {
            let (name, _) = self.dynamic.get_indexed(name_idx).ok_or_else(|| {
                H2Error::connection(
                    H2ErrorCode::CompressionError,
                    format!("HPACK literal header name index {name_idx} out of range"),
                )
            })?;
            Ok(name.to_vec())
        }
    }

    fn decode_string(
        &self,
        block: &[u8],
        pos: &mut usize,
        header_list_size: usize,
        already_in_field: usize,
    ) -> Result<Vec<u8>, H2Error> {
        if *pos >= block.len() {
            return Err(H2Error::connection(
                H2ErrorCode::CompressionError,
                "truncated HPACK string literal",
            ));
        }
        let huffman = (block[*pos] & 0x80) != 0;
        let len = decode_hpack_int(block, pos, 7)?;
        let end = pos.checked_add(len).ok_or_else(|| {
            H2Error::connection(
                H2ErrorCode::CompressionError,
                "HPACK string length overflow",
            )
        })?;
        if end > block.len() {
            return Err(H2Error::connection(
                H2ErrorCode::CompressionError,
                "HPACK string literal extends past end of header block",
            ));
        }
        let raw = &block[*pos..end];
        *pos = end;

        let budget = self.remaining_string_budget(header_list_size, already_in_field);
        if huffman {
            // Allow decoding up to `budget + 1` so `account_header_size` reports the exact
            // `EnhanceYourCalm` header-list-size limit error if the decoded length exceeds
            // `budget` by 1 or more bytes, while preventing unbounded expansion.
            let decoded = huffman_decode(raw, budget.saturating_add(1))?;
            if decoded.len() > budget {
                return Err(H2Error::connection(
                    H2ErrorCode::EnhanceYourCalm,
                    format!(
                        "decoded header list exceeds SETTINGS_MAX_HEADER_LIST_SIZE ({})",
                        self.max_header_list_size
                    ),
                ));
            }
            Ok(decoded)
        } else {
            if raw.len() > budget {
                return Err(H2Error::connection(
                    H2ErrorCode::EnhanceYourCalm,
                    format!(
                        "decoded header list exceeds SETTINGS_MAX_HEADER_LIST_SIZE ({})",
                        self.max_header_list_size
                    ),
                ));
            }
            Ok(raw.to_vec())
        }
    }
}

// -----------------------------------------------------------------------------
// HPACK Encoder (RFC 7541)
// -----------------------------------------------------------------------------

/// Stateful RFC 7541 HPACK header block encoder.
#[derive(Clone, Debug)]
pub struct HpackEncoder {
    dynamic: DynamicTable,
    use_huffman: bool,
    pending_min_table_size: Option<usize>,
    pending_target_table_size: Option<usize>,
}

impl Default for HpackEncoder {
    fn default() -> Self {
        Self::new(DEFAULT_HEADER_TABLE_SIZE)
    }
}

impl HpackEncoder {
    /// Creates a new HPACK encoder with dynamic table capacity `max_table_size` and Huffman
    /// compression enabled when it shortens strings.
    pub fn new(max_table_size: usize) -> Self {
        Self {
            dynamic: DynamicTable::new(max_table_size),
            use_huffman: true,
            pending_min_table_size: None,
            pending_target_table_size: None,
        }
    }

    /// Enables or disables RFC 7541 Appendix B Huffman string encoding.
    pub fn set_use_huffman(&mut self, enabled: bool) {
        self.use_huffman = enabled;
    }

    /// Updates the peer-advertised `SETTINGS_HEADER_TABLE_SIZE`, scheduling RFC 7541 §4.2 Dynamic
    /// Table Size Update instructions at the beginning of the next encoded header block.
    pub fn set_max_table_size(&mut self, new_max: usize) {
        let prev_min = self
            .pending_min_table_size
            .unwrap_or(self.dynamic.max_size());
        self.pending_min_table_size = Some(prev_min.min(new_max));
        self.pending_target_table_size = Some(new_max);
        self.dynamic.set_hard_max_size(new_max);
        let _ = self.dynamic.apply_size_update(new_max);
    }

    /// Returns the current dynamic table size in octets.
    pub fn dynamic_table_size(&self) -> usize {
        self.dynamic.size()
    }

    /// Returns the current number of entries in the dynamic table.
    pub fn dynamic_table_len(&self) -> usize {
        self.dynamic.len()
    }

    /// Encodes a slice of `(name, value)` header pairs into a new HPACK header block.
    pub fn encode(&mut self, headers: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(headers, &mut out);
        out
    }

    /// Encodes a slice of `(name, value)` header pairs into `out`.
    pub fn encode_into(&mut self, headers: &[(&[u8], &[u8])], out: &mut Vec<u8>) {
        // Emit pending Dynamic Table Size Update(s) per RFC 7541 §4.2.
        if let Some(target) = self.pending_target_table_size.take() {
            if let Some(min_sz) = self.pending_min_table_size.take()
                && min_sz < target
            {
                encode_hpack_int(out, 5, 0x20, min_sz);
            }
            encode_hpack_int(out, 5, 0x20, target);
        }

        for &(name, value) in headers {
            let sensitive = is_sensitive_header_name(name);
            let (exact_match, name_match) = self.dynamic.find(name, value);

            if !sensitive && let Some(idx) = exact_match {
                encode_hpack_int(out, 7, 0x80, idx);
                continue;
            }

            let entry_sz = DynamicTable::entry_size(name, value);
            let should_index = !sensitive && entry_sz <= self.dynamic.max_size();

            if should_index {
                // RFC 7541 §6.2.1: Literal Header Field with Incremental Indexing (01xxxxxx).
                if let Some(n_idx) = name_match {
                    encode_hpack_int(out, 6, 0x40, n_idx);
                } else {
                    out.push(0x40);
                    self.encode_string(name, out);
                }
                self.encode_string(value, out);
                self.dynamic.insert(name.to_vec(), value.to_vec());
            } else {
                // RFC 7541 §6.2.3 (Never Indexed, 0001xxxx) for sensitive headers;
                // RFC 7541 §6.2.2 (Without Indexing, 0000xxxx) for oversized entries.
                let prefix_mask = if sensitive { 0x10 } else { 0x00 };
                if let Some(n_idx) = name_match {
                    encode_hpack_int(out, 4, prefix_mask, n_idx);
                } else {
                    out.push(prefix_mask);
                    self.encode_string(name, out);
                }
                self.encode_string(value, out);
            }
        }
    }

    fn encode_string(&self, data: &[u8], out: &mut Vec<u8>) {
        if self.use_huffman {
            let hlen = huffman_encoded_len(data);
            if hlen < data.len() {
                encode_hpack_int(out, 7, 0x80, hlen);
                huffman_encode_into(data, out);
                return;
            }
        }
        encode_hpack_int(out, 7, 0x00, data.len());
        out.extend_from_slice(data);
    }

    /// Encodes a validated [`H2RequestHead`] into an HPACK header block.
    pub fn encode_request_head(&mut self, head: &H2RequestHead) -> Result<Vec<u8>, H2Error> {
        validate_outgoing_request_head(head)?;
        let mut pairs: Vec<(&[u8], &[u8])> = Vec::with_capacity(head.headers.len() + 4);
        pairs.push((b":method", head.method.as_bytes()));
        if head.method != "CONNECT" {
            pairs.push((b":scheme", head.scheme.as_bytes()));
            if !head.authority.is_empty() {
                pairs.push((b":authority", head.authority.as_bytes()));
            }
            pairs.push((b":path", head.path.as_bytes()));
        } else {
            pairs.push((b":authority", head.authority.as_bytes()));
        }
        for h in &head.headers {
            pairs.push((h.name.as_bytes(), h.value.as_slice()));
        }
        Ok(self.encode(&pairs))
    }

    /// Encodes a validated [`H2ResponseHead`] into an HPACK header block.
    pub fn encode_response_head(&mut self, head: &H2ResponseHead) -> Result<Vec<u8>, H2Error> {
        validate_outgoing_response_head(head)?;
        let status_str = head.status.to_string();
        let mut pairs: Vec<(&[u8], &[u8])> = Vec::with_capacity(head.headers.len() + 1);
        pairs.push((b":status", status_str.as_bytes()));
        for h in &head.headers {
            pairs.push((h.name.as_bytes(), h.value.as_slice()));
        }
        Ok(self.encode(&pairs))
    }

    /// Encodes validated trailer headers into an HPACK header block.
    pub fn encode_trailers(&mut self, trailers: &[H2Header]) -> Result<Vec<u8>, H2Error> {
        validate_outgoing_trailers(trailers)?;
        let mut pairs: Vec<(&[u8], &[u8])> = Vec::with_capacity(trailers.len());
        for h in trailers {
            pairs.push((h.name.as_bytes(), h.value.as_slice()));
        }
        Ok(self.encode(&pairs))
    }
}

fn is_sensitive_header_name(name: &[u8]) -> bool {
    matches!(name, b"authorization" | b"proxy-authorization")
}

// -----------------------------------------------------------------------------
// Strict RFC 9113 §8.2 / §8.3 Header & Pseudo-Header Validation
// -----------------------------------------------------------------------------

fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// Returns `true` iff `name` is a valid HTTP/2 regular header field name per RFC 9113 §8.2.1:
/// non-empty lowercase ASCII HTTP token characters only (no uppercase, control chars, or `:`).
pub fn is_valid_h2_header_name(name: &[u8]) -> bool {
    !name.is_empty() && name.iter().all(|&b| !b.is_ascii_uppercase() && is_tchar(b))
}

/// Returns `true` iff `value` is a valid HTTP/2 header field value per RFC 9113 §8.2.1:
/// no NUL/CR/LF/CTL bytes and no leading or trailing ASCII space (`0x20`) or horizontal tab
/// (`0x09`).
pub fn is_valid_h2_header_value(value: &[u8]) -> bool {
    if let Some(&first) = value.first()
        && (first == b' ' || first == b'\t')
    {
        return false;
    }
    if let Some(&last) = value.last()
        && (last == b' ' || last == b'\t')
    {
        return false;
    }
    value
        .iter()
        .all(|&b| b == b'\t' || (0x20..=0x7e).contains(&b) || b >= 0x80)
}

/// Returns `true` iff `(name, value)` violates RFC 9113 §8.2.2 connection-specific header rules
/// in an HTTP/2 **request** header block (where `te: trailers` is permitted case-insensitively).
pub fn is_forbidden_connection_header(name: &str, value: &[u8]) -> bool {
    is_forbidden_connection_header_in_context(name, value, HeaderMessageContext::Request)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeaderMessageContext {
    Request,
    Response,
    Trailers,
}

fn is_forbidden_connection_header_in_context(
    name: &str,
    value: &[u8],
    ctx: HeaderMessageContext,
) -> bool {
    match name {
        "connection" | "keep-alive" | "proxy-connection" | "transfer-encoding" | "upgrade" => true,
        // RFC 9113 §8.2.2: `te` is only permitted in requests with the single token `trailers`
        // (case-insensitive per RFC 9110 §10.1.4). It is always forbidden in responses/trailers.
        "te" => match ctx {
            HeaderMessageContext::Request => !value.eq_ignore_ascii_case(b"trailers"),
            HeaderMessageContext::Response | HeaderMessageContext::Trailers => true,
        },
        _ => false,
    }
}

fn is_valid_method(method: &[u8]) -> bool {
    !method.is_empty() && method.iter().all(|&b| is_tchar(b))
}

fn is_valid_scheme(scheme: &[u8]) -> bool {
    let Some((&first, rest)) = scheme.split_first() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && rest
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn is_valid_authority(authority: &[u8]) -> bool {
    if authority.is_empty() {
        return false;
    }
    // RFC 9113 §8.3.1: `:authority` MUST NOT include userinfo (`@`), whitespace, or control chars.
    authority
        .iter()
        .all(|&b| (0x21..=0x7e).contains(&b) && b != b'@')
}

/// Validates RFC 9110 §9.3.6 / RFC 9113 §8.5 `CONNECT` `:authority` (`host ":" port`).
fn is_valid_connect_authority(authority: &[u8]) -> bool {
    if !is_valid_authority(authority) {
        return false;
    }
    let Ok(s) = std::str::from_utf8(authority) else {
        return false;
    };
    let (host, port_str) = if let Some(rest) = s.strip_prefix('[') {
        let Some((ipv6, after_bracket)) = rest.split_once(']') else {
            return false;
        };
        let Some(port) = after_bracket.strip_prefix(':') else {
            return false;
        };
        (ipv6, port)
    } else {
        let Some((h, port)) = s.rsplit_once(':') else {
            return false;
        };
        if h.contains(':') || h.contains('[') || h.contains(']') {
            return false;
        }
        (h, port)
    };
    if host.is_empty() || port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    matches!(port_str.parse::<u16>(), Ok(p) if p > 0)
}

fn is_valid_path_value(path: &[u8], method: &str, scheme: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    // Reject non-visible ASCII, whitespace, and raw fragment delimiters (`#` is never transmitted
    // in HTTP request-target / `:path` per RFC 9110 §7.1 / RFC 3986).
    if !path
        .iter()
        .all(|&b| (0x21..=0x7e).contains(&b) && b != b'#')
    {
        return false;
    }
    if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
        if method == "OPTIONS" && path == b"*" {
            return true;
        }
        return path[0] == b'/';
    }
    true
}

fn parse_content_length_value(val: &[u8], stream_id: u32) -> Result<u64, H2Error> {
    let s = std::str::from_utf8(val).map_err(|_| {
        H2Error::stream(
            stream_id,
            H2ErrorCode::ProtocolError,
            "non-UTF8 content-length header",
        )
    })?;
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(H2Error::stream(
            stream_id,
            H2ErrorCode::ProtocolError,
            "invalid content-length header",
        ));
    }
    s.parse::<u64>().map_err(|_| {
        H2Error::stream(
            stream_id,
            H2ErrorCode::ProtocolError,
            "content-length overflow",
        )
    })
}

fn validate_regular_header(
    stream_id: u32,
    name_bytes: &[u8],
    value: &[u8],
    content_length: &mut Option<u64>,
    ctx: HeaderMessageContext,
) -> Result<String, H2Error> {
    if !is_valid_h2_header_name(name_bytes) {
        return Err(H2Error::stream(
            stream_id,
            H2ErrorCode::ProtocolError,
            "invalid HTTP/2 header name (must be lowercase ASCII token)",
        ));
    }
    if !is_valid_h2_header_value(value) {
        return Err(H2Error::stream(
            stream_id,
            H2ErrorCode::ProtocolError,
            "invalid HTTP/2 header value",
        ));
    }
    // `is_valid_h2_header_name` guarantees pure ASCII.
    let name = String::from_utf8(name_bytes.to_vec()).map_err(|_| {
        H2Error::stream(
            stream_id,
            H2ErrorCode::ProtocolError,
            "non-UTF8 HTTP/2 header name",
        )
    })?;
    if is_forbidden_connection_header_in_context(&name, value, ctx) {
        return Err(H2Error::stream(
            stream_id,
            H2ErrorCode::ProtocolError,
            format!("forbidden HTTP/1.1 connection-specific header `{name}`"),
        ));
    }
    if name == "content-length" {
        let parsed = parse_content_length_value(value, stream_id)?;
        if let Some(prev) = *content_length {
            if prev != parsed {
                return Err(H2Error::stream(
                    stream_id,
                    H2ErrorCode::ProtocolError,
                    "conflicting duplicate content-length headers",
                ));
            }
        } else {
            *content_length = Some(parsed);
        }
    }
    Ok(name)
}

/// Validates decoded HPACK request headers per RFC 9113 §8.2 & §8.3.1, returning the structured
/// [`H2RequestHead`] and optional parsed `content-length`.
pub fn validate_request_headers(
    stream_id: u32,
    raw_headers: RawHeaderList,
    end_stream: bool,
) -> Result<(H2RequestHead, Option<u64>), H2Error> {
    let mut method: Option<String> = None;
    let mut scheme: Option<String> = None;
    let mut authority: Option<String> = None;
    let mut path: Option<String> = None;
    let mut host_header: Option<String> = None;
    let mut regular_headers = Vec::new();
    let mut seen_regular = false;
    let mut content_length: Option<u64> = None;

    for (name_bytes, value_bytes) in raw_headers {
        if name_bytes.starts_with(b":") {
            if seen_regular {
                return Err(H2Error::stream(
                    stream_id,
                    H2ErrorCode::ProtocolError,
                    "pseudo-header appeared after regular header field",
                ));
            }
            if !is_valid_h2_header_value(&value_bytes) {
                return Err(H2Error::stream(
                    stream_id,
                    H2ErrorCode::ProtocolError,
                    "invalid pseudo-header value",
                ));
            }
            let val_str = String::from_utf8(value_bytes).map_err(|_| {
                H2Error::stream(
                    stream_id,
                    H2ErrorCode::ProtocolError,
                    "non-UTF8 pseudo-header value",
                )
            })?;
            match name_bytes.as_slice() {
                b":method" => {
                    if method.is_some() {
                        return Err(H2Error::stream(
                            stream_id,
                            H2ErrorCode::ProtocolError,
                            "duplicate :method pseudo-header",
                        ));
                    }
                    if !is_valid_method(val_str.as_bytes()) {
                        return Err(H2Error::stream(
                            stream_id,
                            H2ErrorCode::ProtocolError,
                            "invalid :method pseudo-header",
                        ));
                    }
                    method = Some(val_str);
                }
                b":scheme" => {
                    if scheme.is_some() {
                        return Err(H2Error::stream(
                            stream_id,
                            H2ErrorCode::ProtocolError,
                            "duplicate :scheme pseudo-header",
                        ));
                    }
                    if !is_valid_scheme(val_str.as_bytes()) {
                        return Err(H2Error::stream(
                            stream_id,
                            H2ErrorCode::ProtocolError,
                            "invalid :scheme pseudo-header",
                        ));
                    }
                    scheme = Some(val_str);
                }
                b":authority" => {
                    if authority.is_some() {
                        return Err(H2Error::stream(
                            stream_id,
                            H2ErrorCode::ProtocolError,
                            "duplicate :authority pseudo-header",
                        ));
                    }
                    if !val_str.is_empty() && !is_valid_authority(val_str.as_bytes()) {
                        return Err(H2Error::stream(
                            stream_id,
                            H2ErrorCode::ProtocolError,
                            "invalid :authority pseudo-header",
                        ));
                    }
                    authority = Some(val_str);
                }
                b":path" => {
                    if path.is_some() {
                        return Err(H2Error::stream(
                            stream_id,
                            H2ErrorCode::ProtocolError,
                            "duplicate :path pseudo-header",
                        ));
                    }
                    path = Some(val_str);
                }
                _ => {
                    return Err(H2Error::stream(
                        stream_id,
                        H2ErrorCode::ProtocolError,
                        "unknown or disallowed request pseudo-header",
                    ));
                }
            }
        } else {
            seen_regular = true;
            let name = validate_regular_header(
                stream_id,
                &name_bytes,
                &value_bytes,
                &mut content_length,
                HeaderMessageContext::Request,
            )?;
            if name == "host" {
                if host_header.is_some() {
                    return Err(H2Error::stream(
                        stream_id,
                        H2ErrorCode::ProtocolError,
                        "duplicate host header",
                    ));
                }
                let host_str = String::from_utf8(value_bytes.clone()).map_err(|_| {
                    H2Error::stream(
                        stream_id,
                        H2ErrorCode::ProtocolError,
                        "non-UTF8 host header",
                    )
                })?;
                if !is_valid_authority(host_str.as_bytes()) {
                    return Err(H2Error::stream(
                        stream_id,
                        H2ErrorCode::ProtocolError,
                        "invalid host header",
                    ));
                }
                host_header = Some(host_str);
            }
            regular_headers.push(H2Header {
                name,
                value: value_bytes,
            });
        }
    }

    let method = method.ok_or_else(|| {
        H2Error::stream(
            stream_id,
            H2ErrorCode::ProtocolError,
            "missing required :method pseudo-header",
        )
    })?;

    if method == "CONNECT" {
        // RFC 9113 §8.5: CONNECT requests omit :scheme and :path and require valid `host:port` :authority.
        if scheme.is_some() || path.is_some() {
            return Err(H2Error::stream(
                stream_id,
                H2ErrorCode::ProtocolError,
                "CONNECT request must not include :scheme or :path",
            ));
        }
        let authority = authority
            .filter(|a| is_valid_connect_authority(a.as_bytes()))
            .ok_or_else(|| {
                H2Error::stream(
                    stream_id,
                    H2ErrorCode::ProtocolError,
                    "CONNECT request requires valid host:port :authority",
                )
            })?;
        return Ok((
            H2RequestHead {
                method,
                scheme: String::new(),
                authority,
                path: String::new(),
                headers: regular_headers,
                end_stream,
            },
            content_length,
        ));
    }

    let scheme = scheme.ok_or_else(|| {
        H2Error::stream(
            stream_id,
            H2ErrorCode::ProtocolError,
            "missing required :scheme pseudo-header",
        )
    })?;
    let path = path.ok_or_else(|| {
        H2Error::stream(
            stream_id,
            H2ErrorCode::ProtocolError,
            "missing required :path pseudo-header",
        )
    })?;
    if !is_valid_path_value(path.as_bytes(), &method, &scheme) {
        return Err(H2Error::stream(
            stream_id,
            H2ErrorCode::ProtocolError,
            "invalid or empty :path pseudo-header",
        ));
    }

    if let (Some(auth), Some(host)) = (&authority, &host_header)
        && !auth.eq_ignore_ascii_case(host)
    {
        return Err(H2Error::stream(
            stream_id,
            H2ErrorCode::ProtocolError,
            "host header does not match :authority pseudo-header",
        ));
    }

    let resolved_authority = authority.or(host_header).unwrap_or_default();

    if end_stream
        && let Some(cl) = content_length
        && cl != 0
    {
        return Err(H2Error::stream(
            stream_id,
            H2ErrorCode::ProtocolError,
            "END_STREAM request has non-zero content-length",
        ));
    }

    Ok((
        H2RequestHead {
            method,
            scheme,
            authority: resolved_authority,
            path,
            headers: regular_headers,
            end_stream,
        },
        content_length,
    ))
}

/// Validates decoded HPACK response headers per RFC 9113 §8.2 & §8.3.2, returning the structured
/// [`H2ResponseHead`] and optional parsed `content-length`.
pub fn validate_response_headers(
    stream_id: u32,
    raw_headers: RawHeaderList,
    end_stream: bool,
) -> Result<(H2ResponseHead, Option<u64>), H2Error> {
    let mut status: Option<u16> = None;
    let mut regular_headers = Vec::new();
    let mut seen_regular = false;
    let mut content_length: Option<u64> = None;

    for (name_bytes, value_bytes) in raw_headers {
        if name_bytes.starts_with(b":") {
            if seen_regular {
                return Err(H2Error::stream(
                    stream_id,
                    H2ErrorCode::ProtocolError,
                    "pseudo-header appeared after regular response header",
                ));
            }
            if name_bytes != b":status" {
                return Err(H2Error::stream(
                    stream_id,
                    H2ErrorCode::ProtocolError,
                    "disallowed pseudo-header in response",
                ));
            }
            if status.is_some() {
                return Err(H2Error::stream(
                    stream_id,
                    H2ErrorCode::ProtocolError,
                    "duplicate :status pseudo-header",
                ));
            }
            if value_bytes.len() != 3 || !value_bytes.iter().all(|b| b.is_ascii_digit()) {
                return Err(H2Error::stream(
                    stream_id,
                    H2ErrorCode::ProtocolError,
                    "invalid :status pseudo-header",
                ));
            }
            let code = u16::from(value_bytes[0] - b'0') * 100
                + u16::from(value_bytes[1] - b'0') * 10
                + u16::from(value_bytes[2] - b'0');
            if !(100..=599).contains(&code) || code == 101 {
                return Err(H2Error::stream(
                    stream_id,
                    H2ErrorCode::ProtocolError,
                    format!("disallowed HTTP/2 response status code {code}"),
                ));
            }
            status = Some(code);
        } else {
            seen_regular = true;
            let name = validate_regular_header(
                stream_id,
                &name_bytes,
                &value_bytes,
                &mut content_length,
                HeaderMessageContext::Response,
            )?;
            regular_headers.push(H2Header {
                name,
                value: value_bytes,
            });
        }
    }

    let status = status.ok_or_else(|| {
        H2Error::stream(
            stream_id,
            H2ErrorCode::ProtocolError,
            "missing required :status pseudo-header",
        )
    })?;

    Ok((
        H2ResponseHead {
            status,
            headers: regular_headers,
            end_stream,
        },
        content_length,
    ))
}

/// Validates decoded HPACK trailing headers per RFC 9113 §8.1 & §8.2 (no pseudo-headers, lowercase
/// token names, valid values, no connection-specific headers).
pub fn validate_trailers(
    stream_id: u32,
    raw_headers: RawHeaderList,
) -> Result<Vec<H2Header>, H2Error> {
    let mut trailers = Vec::with_capacity(raw_headers.len());
    let mut dummy_cl: Option<u64> = None;
    for (name_bytes, value_bytes) in raw_headers {
        if name_bytes.starts_with(b":") {
            return Err(H2Error::stream(
                stream_id,
                H2ErrorCode::ProtocolError,
                "pseudo-header is forbidden in trailers",
            ));
        }
        let name = validate_regular_header(
            stream_id,
            &name_bytes,
            &value_bytes,
            &mut dummy_cl,
            HeaderMessageContext::Trailers,
        )?;
        trailers.push(H2Header {
            name,
            value: value_bytes,
        });
    }
    Ok(trailers)
}

pub(crate) fn validate_outgoing_request_head(head: &H2RequestHead) -> Result<(), H2Error> {
    if !is_valid_method(head.method.as_bytes()) {
        return Err(H2Error::protocol("invalid outgoing HTTP/2 :method"));
    }
    if head.method == "CONNECT" {
        if !is_valid_connect_authority(head.authority.as_bytes()) {
            return Err(H2Error::protocol(
                "outgoing CONNECT request requires valid host:port :authority",
            ));
        }
    } else {
        if !is_valid_scheme(head.scheme.as_bytes()) {
            return Err(H2Error::protocol("invalid outgoing HTTP/2 :scheme"));
        }
        if !is_valid_path_value(head.path.as_bytes(), &head.method, &head.scheme) {
            return Err(H2Error::protocol("invalid outgoing HTTP/2 :path"));
        }
        if !head.authority.is_empty() && !is_valid_authority(head.authority.as_bytes()) {
            return Err(H2Error::protocol("invalid outgoing HTTP/2 :authority"));
        }
    }
    let mut cl = None;
    for h in &head.headers {
        let _ = validate_regular_header(
            0,
            h.name.as_bytes(),
            &h.value,
            &mut cl,
            HeaderMessageContext::Request,
        )?;
    }
    Ok(())
}

pub(crate) fn validate_outgoing_response_head(head: &H2ResponseHead) -> Result<(), H2Error> {
    if !(100..=599).contains(&head.status) || head.status == 101 {
        return Err(H2Error::protocol(format!(
            "invalid outgoing HTTP/2 :status {}",
            head.status
        )));
    }
    let mut cl = None;
    for h in &head.headers {
        let _ = validate_regular_header(
            0,
            h.name.as_bytes(),
            &h.value,
            &mut cl,
            HeaderMessageContext::Response,
        )?;
    }
    Ok(())
}

pub(crate) fn validate_outgoing_trailers(trailers: &[H2Header]) -> Result<(), H2Error> {
    let mut cl = None;
    for h in trailers {
        if h.name.starts_with(':') {
            return Err(H2Error::protocol("pseudo-header is forbidden in trailers"));
        }
        let _ = validate_regular_header(
            0,
            h.name.as_bytes(),
            &h.value,
            &mut cl,
            HeaderMessageContext::Trailers,
        )?;
    }
    Ok(())
}
