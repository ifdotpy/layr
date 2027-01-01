//! Minimal, fail-closed LLVM bitstream reader for ThinLTO index `.thinlto.bc` files.
//!
//! Reads the module path table directly from `MODULE_BLOCK` (8) -> `MODULE_STRTAB_BLOCK` (19)
//! (`MST_CODE_ENTRY` = 1, ignoring `MST_CODE_HASH` = 2) and skips all other subblocks in O(1).

use std::collections::HashMap;
use std::str::from_utf8;

const BC_MAGIC: &[u8; 4] = b"BC\xc0\xde";
const WRAP_MAGIC: &[u8; 4] = b"\xde\xc0\x17\x0b";
const BLOCKINFO_ID: u32 = 0;
const MODULE_ID: u32 = 8;
const MODULE_STRTAB_ID: u32 = 19;
const MAX_ABBREVS: usize = 4096;
const MAX_ABBREV_OPS: usize = 1024;
const MAX_ARRAY_ELTS: u64 = 1_048_576;
const CHAR6: &[u8; 64] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._";

#[derive(Clone, Copy)]
enum Op {
    Lit(u64),
    Fixed(u32),
    Vbr(u32),
    Char6,
    Array,
    Blob,
}

impl Op {
    fn is_scalar(self) -> bool {
        !matches!(self, Op::Array | Op::Blob)
    }

    fn min_bits(self) -> u64 {
        match self {
            Op::Lit(_) => 0,
            Op::Fixed(w) => w as u64,
            Op::Vbr(w) => w as u64,
            Op::Char6 => 6,
            Op::Array | Op::Blob => 0,
        }
    }
}

struct Bits<'a> {
    data: &'a [u8],
    bit: u64,
    len_bits: u64,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Option<Self> {
        Some(Self { data, bit: 0, len_bits: (data.len() as u64).checked_mul(8)? })
    }

    fn rem(&self) -> u64 {
        self.len_bits.saturating_sub(self.bit)
    }

    fn read(&mut self, n: u32) -> Option<u64> {
        if n == 0 {
            return Some(0);
        }
        if n > 64 || self.rem() < n as u64 {
            return None;
        }
        let mut out = 0u64;
        let mut got = 0u32;
        while got < n {
            let byte = *self.data.get((self.bit / 8) as usize)?;
            let off = (self.bit % 8) as u32;
            let take = (8 - off).min(n - got);
            let mask = ((1u16 << take) - 1) as u8;
            out |= (((byte >> off) & mask) as u64) << got;
            self.bit += take as u64;
            got += take;
        }
        Some(out)
    }

    fn read_vbr(&mut self, width: u32) -> Option<u64> {
        if !(2..=32).contains(&width) {
            return None;
        }
        let cont = 1u64 << (width - 1);
        let pay_mask = cont - 1;
        let (mut out, mut shift) = (0u64, 0u32);
        loop {
            let chunk = self.read(width)?;
            let low = chunk & pay_mask;
            if shift >= 64 {
                return None;
            }
            let shifted = low.checked_shl(shift)?;
            if shifted >> shift != low {
                return None;
            }
            out |= shifted;
            if chunk & cont == 0 {
                return Some(out);
            }
            shift = shift.checked_add(width - 1)?;
        }
    }

    fn align32(&mut self) -> Option<()> {
        let next = self.bit.checked_add(31)? & !31;
        (next <= self.len_bits).then(|| self.bit = next)
    }

    fn read_blob(&mut self) -> Option<&'a [u8]> {
        let len = usize::try_from(self.read_vbr(6)?).ok()?;
        self.align32()?;
        let start = (self.bit / 8) as usize;
        let end = start.checked_add(len)?;
        let slice = self.data.get(start..end)?;
        self.bit = (end as u64).checked_mul(8)?;
        self.align32()?;
        Some(slice)
    }

    fn read_op(&mut self, op: Op) -> Option<u64> {
        match op {
            Op::Lit(v) => Some(v),
            Op::Fixed(w) => self.read(w),
            Op::Vbr(w) => self.read_vbr(w),
            Op::Char6 => Some(CHAR6[self.read(6)? as usize] as u64),
            Op::Array | Op::Blob => None,
        }
    }

    fn read_abbrev_def(&mut self) -> Option<Vec<Op>> {
        let n = usize::try_from(self.read_vbr(5)?).ok()?;
        if n == 0 || n > MAX_ABBREV_OPS {
            return None;
        }
        let mut ops = Vec::with_capacity(n);
        let mut i = 0;
        while i < n {
            let op = if self.read(1)? != 0 {
                Op::Lit(self.read_vbr(8)?)
            } else {
                match self.read(3)? {
                    1 => {
                        let w = self.read_vbr(5)?;
                        (w <= 64).then_some(Op::Fixed(w as u32))?
                    }
                    2 => {
                        let w = self.read_vbr(5)?;
                        (2..=32).contains(&w).then_some(Op::Vbr(w as u32))?
                    }
                    3 if i > 0 && i + 2 == n => Op::Array,
                    4 => Op::Char6,
                    5 if i > 0 && i + 1 == n => Op::Blob,
                    _ => return None,
                }
            };
            if matches!(ops.last(), Some(Op::Array)) && !op.is_scalar() {
                return None;
            }
            ops.push(op);
            i += 1;
        }
        Some(ops)
    }

    fn read_record(&mut self, id: u64, abbrevs: &[Vec<Op>], collect: bool) -> Option<(u64, Vec<u64>, Option<&'a [u8]>)> {
        let mut vals = Vec::new();
        if id == 3 {
            let code = self.read_vbr(6)?;
            let count = self.read_vbr(6)?;
            if count > self.rem() / 6 || count > MAX_ARRAY_ELTS {
                return None;
            }
            if collect {
                vals.reserve(usize::try_from(count).ok()?.min(4096));
            }
            for _ in 0..count {
                let v = self.read_vbr(6)?;
                if collect {
                    vals.push(v);
                }
            }
            return Some((code, vals, None));
        }
        let idx = usize::try_from(id.checked_sub(4)?).ok()?;
        let abbrev = abbrevs.get(idx)?;
        let code = self.read_op(*abbrev.first()?)?;
        let mut blob = None;
        let mut i = 1;
        while i < abbrev.len() {
            match abbrev[i] {
                Op::Array => {
                    let elt = *abbrev.get(i + 1)?;
                    let count = self.read_vbr(6)?;
                    let mb = elt.min_bits();
                    if count > MAX_ARRAY_ELTS || (count > 0 && (mb == 0 || count > self.rem() / mb)) {
                        return None;
                    }
                    if collect {
                        vals.reserve(usize::try_from(count).ok()?);
                    }
                    for _ in 0..count {
                        let v = self.read_op(elt)?;
                        if collect {
                            vals.push(v);
                        }
                    }
                    break;
                }
                Op::Blob => {
                    blob = Some(self.read_blob()?);
                    break;
                }
                op => {
                    let v = self.read_op(op)?;
                    if collect {
                        vals.push(v);
                    }
                    i += 1;
                }
            }
        }
        Some((code, vals, blob))
    }

    fn read_subblock_hdr(&mut self, parent_end: u64) -> Option<(u32, u32, u64)> {
        let block_id = u32::try_from(self.read_vbr(8)?).ok()?;
        let code_len = u32::try_from(self.read_vbr(4)?).ok()?;
        if !(2..=32).contains(&code_len) {
            return None;
        }
        self.align32()?;
        let words = self.read(32)?;
        let end = self.bit.checked_add(words.checked_mul(32)?)?;
        (end <= parent_end).then_some((block_id, code_len, end))
    }

    fn finish_block(&mut self, end: u64) -> Option<()> {
        self.align32()?;
        (self.bit == end).then_some(())
    }
}

fn push_abbrev(list: &mut Vec<Vec<Op>>, abbrev: Vec<Op>) -> Option<()> {
    (list.len() < MAX_ABBREVS).then(|| list.push(abbrev))
}

fn parse_blockinfo(bits: &mut Bits<'_>, code_len: u32, end: u64, info: &mut HashMap<u32, Vec<Vec<Op>>>) -> Option<()> {
    let mut cur_bid: Option<u32> = None;
    while bits.bit < end {
        match bits.read(code_len)? {
            0 => return bits.finish_block(end),
            2 => push_abbrev(info.entry(cur_bid?).or_default(), bits.read_abbrev_def()?)?,
            3 => {
                let (code, vals, _) = bits.read_record(3, &[], true)?;
                match code {
                    1 if vals.len() == 1 => cur_bid = Some(u32::try_from(vals[0]).ok()?),
                    2 | 3 => {}
                    _ => return None,
                }
            }
            _ => return None,
        }
    }
    None
}

fn parse_strtab(bits: &mut Bits<'_>, code_len: u32, end: u64, info: &HashMap<u32, Vec<Vec<Op>>>) -> Option<Vec<String>> {
    let mut abbrevs = info.get(&MODULE_STRTAB_ID).cloned().unwrap_or_default();
    let mut paths = Vec::new();
    while bits.bit < end {
        match bits.read(code_len)? {
            0 => {
                bits.finish_block(end)?;
                return Some(paths);
            }
            2 => push_abbrev(&mut abbrevs, bits.read_abbrev_def()?)?,
            id if id >= 3 => {
                let (code, vals, blob) = bits.read_record(id, &abbrevs, true)?;
                match code {
                    1 => {
                        if vals.is_empty() {
                            return None;
                        }
                        let mut raw = Vec::with_capacity(vals.len() - 1 + blob.map_or(0, <[u8]>::len));
                        for &v in &vals[1..] {
                            raw.push(u8::try_from(v).ok()?);
                        }
                        if let Some(b) = blob {
                            raw.extend_from_slice(b);
                        }
                        if raw.is_empty() || raw.contains(&0) {
                            return None;
                        }
                        paths.push(from_utf8(&raw).ok()?.to_owned());
                    }
                    2 => {}
                    _ => return None,
                }
            }
            _ => return None,
        }
    }
    None
}

fn parse_module(bits: &mut Bits<'_>, code_len: u32, end: u64, info: &mut HashMap<u32, Vec<Vec<Op>>>) -> Option<Vec<String>> {
    let mut abbrevs = info.get(&MODULE_ID).cloned().unwrap_or_default();
    let mut paths: Option<Vec<String>> = None;
    while bits.bit < end {
        match bits.read(code_len)? {
            0 => {
                bits.finish_block(end)?;
                return paths;
            }
            1 => {
                let (sub_id, sub_cl, sub_end) = bits.read_subblock_hdr(end)?;
                match sub_id {
                    BLOCKINFO_ID => parse_blockinfo(bits, sub_cl, sub_end, info)?,
                    MODULE_STRTAB_ID => {
                        if paths.is_some() {
                            return None;
                        }
                        paths = Some(parse_strtab(bits, sub_cl, sub_end, info)?);
                    }
                    _ => bits.bit = sub_end,
                }
            }
            2 => push_abbrev(&mut abbrevs, bits.read_abbrev_def()?)?,
            id if id >= 3 => {
                bits.read_record(id, &abbrevs, false)?;
            }
            _ => return None,
        }
    }
    None
}

fn unwrap_bitcode(bytes: &[u8]) -> Option<&[u8]> {
    if let Some(rest) = bytes.strip_prefix(BC_MAGIC) {
        return Some(rest);
    }
    if bytes.starts_with(WRAP_MAGIC) && bytes.len() >= 20 {
        let ver = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
        let off = u32::from_le_bytes(bytes[8..12].try_into().ok()?) as usize;
        let size = u32::from_le_bytes(bytes[12..16].try_into().ok()?) as usize;
        let end = off.checked_add(size)?;
        if ver == 0 && off >= 20 && size >= 4 && end <= bytes.len() {
            return bytes[off..end].strip_prefix(BC_MAGIC);
        }
    }
    None
}

/// Extract all module path strings from a ThinLTO index `.thinlto.bc` file.
/// Returns `None` on any malformed bitstream, missing/duplicate `MODULE_STRTAB_BLOCK`,
/// empty/NUL/non-UTF-8 module path, or unrecognized record inside `MODULE_STRTAB_BLOCK`.
pub(super) fn parse_thinlto_module_paths(bytes: &[u8]) -> Option<Vec<String>> {
    let payload = unwrap_bitcode(bytes)?;
    let mut bits = Bits::new(payload)?;
    let mut info = HashMap::new();
    let mut paths: Option<Vec<String>> = None;
    let total = bits.len_bits;
    while bits.bit < total {
        if bits.read(2)? != 1 {
            return None;
        }
        let (bid, cl, end) = bits.read_subblock_hdr(total)?;
        match bid {
            BLOCKINFO_ID => parse_blockinfo(&mut bits, cl, end, &mut info)?,
            MODULE_ID => {
                if paths.is_some() {
                    return None;
                }
                paths = Some(parse_module(&mut bits, cl, end, &mut info)?);
            }
            _ => bits.bit = end,
        }
    }
    paths.filter(|p| !p.is_empty())
}

#[cfg(test)]
pub(super) mod test_bc {
    use super::*;

    pub(super) struct Writer {
        buf: Vec<u8>,
        cur: u32,
        nbits: u32,
        stack: Vec<(u32, usize)>,
    }

    impl Writer {
        pub(super) fn new() -> Self {
            Self { buf: BC_MAGIC.to_vec(), cur: 0, nbits: 0, stack: Vec::new() }
        }

        pub(super) fn emit(&mut self, val: u64, n: u32) {
            for i in 0..n {
                self.cur |= (((val >> i) & 1) as u32) << self.nbits;
                self.nbits += 1;
                if self.nbits == 32 {
                    self.buf.extend_from_slice(&self.cur.to_le_bytes());
                    self.cur = 0;
                    self.nbits = 0;
                }
            }
        }

        pub(super) fn emit_vbr(&mut self, mut val: u64, w: u32) {
            let thresh = 1u64 << (w - 1);
            while val >= thresh {
                self.emit((val & (thresh - 1)) | thresh, w);
                val >>= w - 1;
            }
            self.emit(val, w);
        }

        pub(super) fn flush(&mut self) {
            if self.nbits > 0 {
                self.buf.extend_from_slice(&self.cur.to_le_bytes());
                self.cur = 0;
                self.nbits = 0;
            }
        }

        pub(super) fn enter(&mut self, bid: u32, new_cl: u32, cur_cl: u32) {
            self.emit(1, cur_cl);
            self.emit_vbr(bid as u64, 8);
            self.emit_vbr(new_cl as u64, 4);
            self.flush();
            let pos = self.buf.len();
            self.buf.extend_from_slice(&0u32.to_le_bytes());
            self.stack.push((new_cl, pos));
        }

        pub(super) fn exit(&mut self) {
            let (cl, pos) = self.stack.pop().unwrap();
            self.emit(0, cl);
            self.flush();
            let words = ((self.buf.len() - pos - 4) / 4) as u32;
            self.buf[pos..pos + 4].copy_from_slice(&words.to_le_bytes());
        }

        pub(super) fn unabbrev(&mut self, cl: u32, code: u64, ops: &[u64]) {
            self.emit(3, cl);
            self.emit_vbr(code, 6);
            self.emit_vbr(ops.len() as u64, 6);
            for &op in ops {
                self.emit_vbr(op, 6);
            }
        }

        pub(super) fn define_abbrev(&mut self, cl: u32, ops: &[Op]) {
            self.emit(2, cl);
            self.emit_vbr(ops.len() as u64, 5);
            for &op in ops {
                match op {
                    Op::Lit(v) => {
                        self.emit(1, 1);
                        self.emit_vbr(v, 8);
                    }
                    Op::Fixed(w) => {
                        self.emit(0, 1);
                        self.emit(1, 3);
                        self.emit_vbr(w as u64, 5);
                    }
                    Op::Vbr(w) => {
                        self.emit(0, 1);
                        self.emit(2, 3);
                        self.emit_vbr(w as u64, 5);
                    }
                    Op::Array => {
                        self.emit(0, 1);
                        self.emit(3, 3);
                    }
                    Op::Char6 => {
                        self.emit(0, 1);
                        self.emit(4, 3);
                    }
                    Op::Blob => {
                        self.emit(0, 1);
                        self.emit(5, 3);
                    }
                }
            }
        }

        pub(super) fn exit_without_end(&mut self) {
            let (_, pos) = self.stack.pop().unwrap();
            self.flush();
            let words = ((self.buf.len() - pos - 4) / 4) as u32;
            self.buf[pos..pos + 4].copy_from_slice(&words.to_le_bytes());
        }

        pub(super) fn finish(self) -> Vec<u8> {
            assert!(self.stack.is_empty());
            assert_eq!(self.nbits, 0);
            self.buf
        }
    }

    pub(super) fn wrap_bitcode(bc: &[u8], offset: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(WRAP_MAGIC);
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&(bc.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.resize(offset as usize, 0);
        out.extend_from_slice(bc);
        out
    }

    pub(in crate::action_cache) fn build_test_index(paths: &[&str], wrapped: bool) -> Vec<u8> {
        let mut w = Writer::new();
        w.enter(MODULE_ID, 3, 2);
        w.unabbrev(3, 1, &[2]);
        w.enter(MODULE_STRTAB_ID, 3, 3);
        for (i, p) in paths.iter().enumerate() {
            let mut ops = vec![i as u64];
            ops.extend(p.bytes().map(u64::from));
            w.unabbrev(3, 1, &ops);
            w.unabbrev(3, 2, &[1, 2, 3, 4, 5]);
        }
        w.exit();
        w.exit();
        let bc = w.finish();
        if wrapped { wrap_bitcode(&bc, 20) } else { bc }
    }
}

#[cfg(test)]
mod tests {
    use super::test_bc::{Writer, build_test_index, wrap_bitcode};
    use super::*;

    fn char6(b: u8) -> u64 {
        CHAR6.iter().position(|&c| c == b).unwrap() as u64
    }

    #[test]
    fn parses_raw_and_wrapped_unabbrev_indices() {
        let raw = build_test_index(&["obj/a.o", "obj/b.o"], false);
        assert_eq!(parse_thinlto_module_paths(&raw), Some(vec!["obj/a.o".into(), "obj/b.o".into()]));
        let wrapped = build_test_index(&["obj/a.o", "obj/b.o"], true);
        assert_eq!(parse_thinlto_module_paths(&wrapped), Some(vec!["obj/a.o".into(), "obj/b.o".into()]));
        let off32 = wrap_bitcode(&raw, 32);
        assert_eq!(parse_thinlto_module_paths(&off32), Some(vec!["obj/a.o".into(), "obj/b.o".into()]));
    }

    #[test]
    fn parses_abbrevs_blob_and_blockinfo_at_top_and_module_levels() {
        let mut w = Writer::new();
        // Top-level BLOCKINFO setting abbrev 4 for MODULE_STRTAB_BLOCK (Array(Char6))
        w.enter(BLOCKINFO_ID, 2, 2);
        w.unabbrev(2, 1, &[MODULE_STRTAB_ID as u64]);
        w.define_abbrev(2, &[Op::Lit(1), Op::Vbr(6), Op::Array, Op::Char6]);
        w.unabbrev(2, 2, b"MST".iter().map(|&b| b as u64).collect::<Vec<_>>().as_slice());
        w.unabbrev(2, 3, &[1, b'E' as u64]);
        w.exit();
        // Skipped IDENTIFICATION block (id 13)
        w.enter(13, 3, 2);
        w.unabbrev(3, 1, &[b'X' as u64]);
        w.exit();
        w.enter(MODULE_ID, 3, 2);
        // Module-level BLOCKINFO adding abbrev 5 (Array(Fixed(8))) and 6 (Blob)
        w.enter(BLOCKINFO_ID, 2, 3);
        w.unabbrev(2, 1, &[MODULE_STRTAB_ID as u64]);
        w.define_abbrev(2, &[Op::Lit(1), Op::Fixed(4), Op::Array, Op::Fixed(8)]);
        w.define_abbrev(2, &[Op::Lit(1), Op::Vbr(4), Op::Blob]);
        w.exit();
        w.enter(MODULE_STRTAB_ID, 3, 3);
        // Local abbrev 7: Array(VBR(6))
        w.define_abbrev(3, &[Op::Lit(1), Op::Vbr(4), Op::Array, Op::Vbr(6)]);
        // id 4: Char6 "a.o"
        w.emit(4, 3);
        w.emit_vbr(0, 6);
        w.emit_vbr(3, 6);
        for &b in b"a.o" {
            w.emit(char6(b), 6);
        }
        // id 5: Fixed(8) "dir/b.o"
        w.emit(5, 3);
        w.emit(1, 4);
        w.emit_vbr(7, 6);
        for &b in b"dir/b.o" {
            w.emit(b as u64, 8);
        }
        // id 6: Blob "dir/c.o"
        let blob = b"dir/c.o";
        w.emit(6, 3);
        w.emit_vbr(2, 4);
        w.emit_vbr(blob.len() as u64, 6);
        w.flush();
        for &b in blob {
            w.emit(b as u64, 8);
        }
        w.flush();
        // id 7: VBR(6) "d.o"
        w.emit(7, 3);
        w.emit_vbr(3, 4);
        w.emit_vbr(3, 6);
        for &b in b"d.o" {
            w.emit_vbr(b as u64, 6);
        }
        // Ignored MST_CODE_HASH (2)
        w.unabbrev(3, 2, &[9, 8, 7, 6, 5]);
        w.exit();
        // Skipped GLOBALVAL_SUMMARY_BLOCK (20)
        w.enter(20, 4, 3);
        w.unabbrev(4, 10, &[14]);
        w.exit();
        w.exit();
        // Skipped top-level STRTAB_BLOCK (23)
        w.enter(23, 3, 2);
        w.define_abbrev(3, &[Op::Lit(1), Op::Blob]);
        w.emit(4, 3);
        w.emit_vbr(0, 6);
        w.flush();
        w.exit();

        let bc = w.finish();
        assert_eq!(parse_thinlto_module_paths(&bc), Some(vec!["a.o".into(), "dir/b.o".into(), "dir/c.o".into(), "d.o".into()]));
    }

    #[test]
    fn fails_closed_on_malformed_and_unexpected_inputs() {
        assert!(parse_thinlto_module_paths(b"").is_none());
        assert!(parse_thinlto_module_paths(b"not bitcode").is_none());
        assert!(parse_thinlto_module_paths(b"BC\xc0\xde").is_none());
        assert!(parse_thinlto_module_paths(&[0xde, 0xc0, 0x17, 0x0b, 0, 0, 0, 0]).is_none());

        let raw = build_test_index(&["a.o"], false);
        let mut bad_ver = wrap_bitcode(&raw, 20);
        bad_ver[4] = 1;
        assert!(parse_thinlto_module_paths(&bad_ver).is_none());

        let mut trunc = raw.clone();
        trunc.truncate(raw.len() - 4);
        assert!(parse_thinlto_module_paths(&trunc).is_none());

        // Missing MODULE_STRTAB_BLOCK
        let mut no_mst = Writer::new();
        no_mst.enter(MODULE_ID, 3, 2);
        no_mst.unabbrev(3, 1, &[2]);
        no_mst.exit();
        assert!(parse_thinlto_module_paths(&no_mst.finish()).is_none());

        // Duplicate MODULE_STRTAB_BLOCK
        let mut dup = Writer::new();
        dup.enter(MODULE_ID, 3, 2);
        for _ in 0..2 {
            dup.enter(MODULE_STRTAB_ID, 3, 3);
            dup.unabbrev(3, 1, &[0, b'a' as u64]);
            dup.exit();
        }
        dup.exit();
        assert!(parse_thinlto_module_paths(&dup.finish()).is_none());

        // Empty path, NUL byte, op > 255, and unrecognized record code 3 in MODULE_STRTAB_BLOCK
        for (code, ops) in
            [(1, vec![0]), (1, vec![0, b'a' as u64, 0, b'b' as u64]), (1, vec![0, 256]), (3, vec![0, 1]), (1, vec![0, 0xff])]
        {
            let mut w = Writer::new();
            w.enter(MODULE_ID, 3, 2);
            w.enter(MODULE_STRTAB_ID, 3, 3);
            w.unabbrev(3, code, &ops);
            w.exit();
            w.exit();
            assert!(parse_thinlto_module_paths(&w.finish()).is_none(), "expected None for code={code} ops={ops:?}");
        }

        // Invalid abbrev ID
        let mut bad_abbr = Writer::new();
        bad_abbr.enter(MODULE_ID, 3, 2);
        bad_abbr.enter(MODULE_STRTAB_ID, 3, 3);
        bad_abbr.emit(4, 3);
        bad_abbr.exit();
        bad_abbr.exit();
        assert!(parse_thinlto_module_paths(&bad_abbr.finish()).is_none());

        // Missing END_BLOCK (blob ends exactly on 32-bit block boundary with no END_BLOCK)
        let mut no_end = Writer::new();
        no_end.enter(MODULE_ID, 3, 2);
        no_end.enter(MODULE_STRTAB_ID, 3, 3);
        no_end.define_abbrev(3, &[Op::Lit(1), Op::Vbr(4), Op::Blob]);
        no_end.emit(4, 3);
        no_end.emit_vbr(0, 4);
        no_end.emit_vbr(3, 6);
        no_end.flush();
        for &b in b"a.o" {
            no_end.emit(b as u64, 8);
        }
        no_end.exit_without_end();
        no_end.exit();
        assert!(parse_thinlto_module_paths(&no_end.finish()).is_none());

        // Block length overrun
        let mut bad_len = raw.clone();
        bad_len[8] = 0xff;
        assert!(parse_thinlto_module_paths(&bad_len).is_none());

        // Malformed VBR width (1) and unterminated VBR
        let mut b1 = Bits::new(&[0xff; 16]).unwrap();
        assert!(b1.read_vbr(1).is_none());
        assert!(b1.read_vbr(6).is_none());
    }

    #[test]
    fn rejects_zero_width_array_elements_immediately() {
        use std::time::{Duration, Instant};
        for (in_strtab, elem) in [(true, Op::Lit(b'a' as u64)), (true, Op::Fixed(0)), (false, Op::Lit(0))] {
            let mut w = Writer::new();
            w.enter(MODULE_ID, 3, 2);
            if in_strtab {
                w.enter(MODULE_STRTAB_ID, 3, 3);
            }
            w.define_abbrev(3, &[Op::Lit(1), Op::Vbr(4), Op::Array, elem]);
            w.emit(4, 3);
            w.emit_vbr(0, 4);
            w.emit_vbr(MAX_ARRAY_ELTS, 6);
            w.exit();
            if in_strtab {
                w.exit();
            }
            let bc = w.finish();
            let started = Instant::now();
            assert!(parse_thinlto_module_paths(&bc).is_none());
            assert!(
                started.elapsed() < Duration::from_millis(10),
                "zero-width array took {:?} (in_strtab={in_strtab})",
                started.elapsed()
            );
        }
    }

    #[test]
    fn rejects_unabbrev_record_with_huge_operand_count_without_oom() {
        let mut w = Writer::new();
        w.enter(MODULE_ID, 3, 2);
        w.enter(MODULE_STRTAB_ID, 3, 3);
        // Emit UNABBREV_RECORD (id=3), code=1, count=1_000_000_000, with no trailing operands.
        w.emit(3, 3);
        w.emit_vbr(1, 6);
        w.emit_vbr(1_000_000_000, 6);
        w.exit();
        w.exit();
        assert!(parse_thinlto_module_paths(&w.finish()).is_none());
    }
}
