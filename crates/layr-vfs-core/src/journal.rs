//! `O(1)` append-only binary framed metadata journal per line.
//!
//! Fixes critical bugs from the LayrFS review:
//! - Tracks write offset in memory (`offset: u64`) — ZERO `fstat` syscalls per op!
//! - CRC32-checksummed length-prefixed binary frames with strict bounds checking
//!   (zero unchecked slice indexing panics; crash-truncated tails are cleanly truncated).
//! - Persists `ManagedLink` records (`.git`, `target/`, `out/`) so symlinks survive
//!   `save`, `goto`, `reset`, `switch_base`, compaction, and daemon restarts.
//! - Atomic `temp + sync_data + rename` compaction.

use crate::types::{VfsError, VfsResult as Result};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const JOURNAL_MAGIC: &[u8; 8] = b"LYRJ0002";

/// Journal operation tags.
const TAG_WRITE: u8 = 1;
const TAG_CREATE: u8 = 2;
const TAG_MKDIR: u8 = 3;
const TAG_UNLINK: u8 = 4;
const TAG_RMDIR: u8 = 5;
const TAG_RENAME: u8 = 6;
const TAG_SYMLINK: u8 = 7;
const TAG_MANAGED_LINK: u8 = 8;
const TAG_REMOVE_MANAGED_LINK: u8 = 9;
const TAG_CHMOD: u8 = 10;
const TAG_TRUNCATE: u8 = 11;
const TAG_SET_MTIME: u8 = 12;
const TAG_EPOCH_PUSH: u8 = 13;
const TAG_EPOCH_ROLLBACK: u8 = 14;
const TAG_DEMOTE: u8 = 15;

/// Durable metadata mutation record appended to `journal.bin`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JournalOp {
    Write {
        path: String,
        upper_file: String,
        epoch: u64,
        size: u64,
        mtime: i64,
        mode: u32,
        mtime_nsec: u32,
    },
    Create {
        path: String,
        upper_file: String,
        epoch: u64,
        mode: u32,
        mtime: i64,
        mtime_nsec: u32,
    },
    Mkdir {
        path: String,
        mode: u32,
        mtime: i64,
        opaque: bool,
        mtime_nsec: u32,
        clean: bool,
    },
    /// `mtime_ns` (in this, the next two and the managed link ops): when the parent's entries
    /// changed, in nanoseconds since the epoch, or 0 when the parent keeps its time (older frames,
    /// compaction, a removal that found no link).
    Unlink {
        path: String,
        mtime_ns: u64,
    },
    Rmdir {
        path: String,
        mtime_ns: u64,
    },
    Rename {
        from: String,
        to: String,
        mtime_ns: u64,
    },
    Symlink {
        path: String,
        target: String,
        mtime: i64,
        mtime_nsec: u32,
    },
    /// Managed infrastructure symlink (`.git`, `target/`, `out/`) preserved across
    /// `save`, `goto`, `reset`, `switch_base`, compaction, and replay.
    ManagedLink {
        path: String,
        target: String,
        mtime_ns: u64,
    },
    /// `whiteout`: the removal also hides the lower entry the link shadowed (a POSIX unlink).
    RemoveManagedLink {
        path: String,
        mtime_ns: u64,
        whiteout: bool,
    },
    Chmod {
        path: String,
        mode: u32,
    },
    Truncate {
        path: String,
        upper_file: String,
        epoch: u64,
        size: u64,
        mtime: i64,
        mtime_nsec: u32,
    },
    SetMtime {
        path: String,
        mtime: i64,
        mtime_nsec: u32,
    },
    EpochPush {
        epoch_id: u64,
        label: String,
        timestamp: i64,
    },
    EpochRollback {
        target_epoch: u64,
        new_active_epoch: u64,
    },
    /// Clear an upper entry/whiteout back to lower-layer visibility (used when compacting
    /// journals that retain earlier frozen checkpoints).
    Demote {
        path: String,
    },
}

/// Append-only binary journal tracking write offset purely in memory.
#[derive(Debug)]
pub struct MetadataJournal {
    path: PathBuf,
    file: File,
    /// Exact byte offset in memory — zero `fstat()` calls on append!
    offset: u64,
    record_count: u64,
    /// An append failed and its torn frame could not be cut off. Replay stops at that frame and
    /// would drop every frame after it, so appends fail until a compaction rewrites the file.
    torn: bool,
    /// Reusable frame encoding buffer so `append()` does zero heap allocations on steady state.
    scratch: Vec<u8>,
}

impl MetadataJournal {
    /// Open or create `path`, replay all valid CRC32-verified frames, and position
    /// the write handle at the exact end of the last valid frame.
    pub fn open_and_replay(path: impl AsRef<Path>) -> Result<(Self, Vec<JournalOp>)> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut ops = Vec::new();
        let valid_end: u64;

        if path.is_file() {
            let mut raw = Vec::new();
            File::open(&path)?.read_to_end(&mut raw)?;
            if let Some(body) = raw.strip_prefix(JOURNAL_MAGIC) {
                let (decoded, end_pos) = decode_frames(body);
                ops = decoded;
                valid_end = (JOURNAL_MAGIC.len() as u64).saturating_add(end_pos as u64);
            } else {
                // Empty or corrupt header: reset cleanly rather than panicking.
                valid_end = 0;
            }
        } else {
            valid_end = 0;
        }

        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?;

        let offset = if valid_end == 0 {
            file.set_len(0)?;
            file.seek(SeekFrom::Start(0))?;
            file.write_all(JOURNAL_MAGIC)?;
            file.flush()?;
            JOURNAL_MAGIC.len() as u64
        } else {
            // Truncate any torn crash tail beyond the last CRC-valid frame.
            file.set_len(valid_end)?;
            file.seek(SeekFrom::Start(valid_end))?;
            valid_end
        };

        let record_count = ops.len() as u64;
        Ok((
            Self {
                path,
                file,
                offset,
                record_count,
                torn: false,
                scratch: Vec::with_capacity(256),
            },
            ops,
        ))
    }

    /// Recovery needs at least one valid record. Inspect only the first frame,
    /// without replaying or repairing the live journal.
    pub fn has_records(path: &Path) -> Result<bool> {
        let mut file = File::open(path)?;
        let mut header = [0; 16];
        file.read_exact(&mut header)?;
        if &header[..8] != JOURNAL_MAGIC { return Ok(false); }
        let mut frame = header[8..].to_vec();
        let len = u32::from_le_bytes(frame[..4].try_into().unwrap());
        file.take(u64::from(len)).read_to_end(&mut frame)?;
        Ok(!decode_frames(&frame).0.is_empty())
    }

    /// Read and decode all CRC-valid frames from an existing `journal.bin` WITHOUT modifying or
    /// truncating the file (fail-closed on I/O errors or corrupt headers).
    pub fn read_ops(path: &Path) -> Result<Vec<JournalOp>> {
        Self::read_existing(path, false)
    }

    /// A valid prefix is sufficient for replay, but cannot prove that
    /// deleting an offline workspace is safe.
    pub fn read_complete_ops(path: &Path) -> Result<Vec<JournalOp>> {
        Self::read_existing(path, true)
    }

    fn read_existing(path: &Path, require_complete: bool) -> Result<Vec<JournalOp>> {
        let mut raw = Vec::new();
        File::open(path)?.read_to_end(&mut raw)?;
        if raw.is_empty() { return Ok(Vec::new()); }
        let Some(body) = raw.strip_prefix(JOURNAL_MAGIC) else {
            return Err(VfsError::Io(format!("corrupt journal header in {}", path.display())));
        };
        let (ops, valid) = decode_frames(body);
        if require_complete && valid != body.len() {
            return Err(VfsError::Io(format!("incomplete journal in {}", path.display())));
        }
        Ok(ops)
    }

    /// Whether an earlier append left an unrepaired torn frame at the end of the journal.
    pub fn is_torn(&self) -> bool {
        self.torn
    }

    /// Append one `JournalOp` in `O(1)` without calling `fstat` or heap allocating. Fails closed while torn.
    pub fn append(&mut self, op: &JournalOp) -> Result<u64> {
        if self.torn {
            return Err(VfsError::Io(format!("journal {} ends in a torn frame (remount the line to compact and recover)", self.path.display())));
        }
        self.scratch.clear();
        self.scratch.resize(8, 0);
        encode_op_into(op, &mut self.scratch);
        let payload = &self.scratch[8..];
        let len = payload.len() as u32;
        let crc = crc32fast::hash(payload);
        self.scratch[0..4].copy_from_slice(&len.to_le_bytes());
        self.scratch[4..8].copy_from_slice(&crc.to_le_bytes());
        if let Err(e) = self.file.write_all(&self.scratch) {
            // A frame can be written in part (`EFBIG`, `ENOSPC`): cut it off, so later frames replay.
            self.torn = self.file.set_len(self.offset).and_then(|()| self.file.seek(SeekFrom::Start(self.offset))).is_err();
            return Err(e.into());
        }
        self.offset = self.offset.saturating_add(self.scratch.len() as u64);
        self.record_count = self.record_count.saturating_add(1);
        Ok(self.offset)
    }

    pub fn sync(&mut self) -> Result<()> {
        self.file.flush()?;
        self.file.sync_data()?;
        Ok(())
    }

    pub fn byte_offset(&self) -> u64 {
        self.offset
    }

    pub fn record_count(&self) -> u64 {
        self.record_count
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Atomic `temp + sync_data + rename` journal compaction.
    pub fn compact(&mut self, ops: &[JournalOp]) -> Result<()> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| VfsError::Io("journal path has no parent".into()))?;
        let tmp_name = format!(
            ".journal.tmp.{}.{}",
            std::process::id(),
            rand::random::<u32>()
        );
        let tmp_path = parent.join(tmp_name);

        let mut total_bytes = JOURNAL_MAGIC.len() as u64;
        let mut tmp = OpenOptions::new().create_new(true).read(true).write(true).open(&tmp_path)?;
        let res = (|| -> Result<()> {
            tmp.write_all(JOURNAL_MAGIC)?;
            for op in ops {
                let payload = encode_op(op);
                let frame = wrap_frame(&payload);
                tmp.write_all(&frame)?;
                total_bytes = total_bytes.saturating_add(frame.len() as u64);
            }
            tmp.flush()?;
            tmp.sync_data()?;
            fs::rename(&tmp_path, &self.path)?;
            Ok(())
        })();
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }
        // Keep the already-open replacement descriptor even if syncing the parent dir fails,
        // so later appends never target the unlinked old fd.
        self.file = tmp;
        self.offset = total_bytes;
        self.record_count = ops.len() as u64;
        self.torn = false;
        File::open(parent)?.sync_all()?;
        Ok(())
    }
}

fn wrap_frame(payload: &[u8]) -> Vec<u8> {
    let crc = crc32fast::hash(payload);
    let len = payload.len() as u32;
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn decode_frames(buf: &[u8]) -> (Vec<JournalOp>, usize) {
    let mut ops = Vec::new();
    let mut pos = 0usize;
    while pos.saturating_add(8) <= buf.len() {
        let len = u32::from_le_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize;
        let expected_crc =
            u32::from_le_bytes([buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]]);
        let payload_start = pos + 8;
        let payload_end = match payload_start.checked_add(len) {
            Some(end) if end <= buf.len() => end,
            _ => break, // Torn crash frame at tail
        };
        let payload = &buf[payload_start..payload_end];
        if crc32fast::hash(payload) != expected_crc {
            break; // Checksum mismatch at torn tail
        }
        match decode_op(payload) {
            Some(op) => {
                ops.push(op);
                pos = payload_end;
            }
            None => break,
        }
    }
    (ops, pos)
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn is_empty(&self) -> bool {
        self.pos >= self.buf.len()
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        if end > self.buf.len() {
            return None;
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Some(slice)
    }
}

trait JournalField: Sized {
    fn encode_to(&self, out: &mut Vec<u8>);
    fn decode_from(c: &mut Cursor<'_>) -> Option<Self>;
}

impl JournalField for bool {
    fn encode_to(&self, out: &mut Vec<u8>) { out.push(u8::from(*self)); }
    fn decode_from(c: &mut Cursor<'_>) -> Option<Self> { Some(c.take(1)?[0] != 0) }
}
impl JournalField for u32 {
    fn encode_to(&self, out: &mut Vec<u8>) { out.extend_from_slice(&self.to_le_bytes()); }
    fn decode_from(c: &mut Cursor<'_>) -> Option<Self> { Some(u32::from_le_bytes(c.take(4)?.try_into().ok()?)) }
}
impl JournalField for u64 {
    fn encode_to(&self, out: &mut Vec<u8>) { out.extend_from_slice(&self.to_le_bytes()); }
    fn decode_from(c: &mut Cursor<'_>) -> Option<Self> { Some(u64::from_le_bytes(c.take(8)?.try_into().ok()?)) }
}
impl JournalField for i64 {
    fn encode_to(&self, out: &mut Vec<u8>) { out.extend_from_slice(&self.to_le_bytes()); }
    fn decode_from(c: &mut Cursor<'_>) -> Option<Self> { Some(i64::from_le_bytes(c.take(8)?.try_into().ok()?)) }
}
impl JournalField for String {
    fn encode_to(&self, out: &mut Vec<u8>) {
        let bytes = self.as_bytes();
        (bytes.len() as u32).encode_to(out);
        out.extend_from_slice(bytes);
    }
    fn decode_from(c: &mut Cursor<'_>) -> Option<Self> {
        let len = u32::decode_from(c)? as usize;
        std::str::from_utf8(c.take(len)?).ok().map(ToOwned::to_owned)
    }
}

/// `; fields` names trailing fields added after the format shipped: a frame written before them
/// ends early and decodes them as zero or `false`, and older readers ignore the extra bytes.
macro_rules! journal_op_codec {
    ($( $tag:ident => $variant:ident { $( $field:ident ),* $(; $( $late:ident ),+ )? } ),* $(,)?) => {
        fn encode_op_into(op: &JournalOp, out: &mut Vec<u8>) {
            match op {
                $( JournalOp::$variant { $( $field, )* $( $( $late, )+ )? } => {
                    out.push($tag);
                    $( $field.encode_to(out); )*
                    $( $( $late.encode_to(out); )+ )?
                } )*
            }
        }

        fn encode_op(op: &JournalOp) -> Vec<u8> {
            let mut out = Vec::with_capacity(64);
            encode_op_into(op, &mut out);
            out
        }

        fn decode_op(payload: &[u8]) -> Option<JournalOp> {
            let mut c = Cursor::new(payload);
            let tag = c.take(1)?[0];
            match tag {
                $( $tag => Some(JournalOp::$variant {
                    $( $field: JournalField::decode_from(&mut c)?, )*
                    $( $( $late: if c.is_empty() { Default::default() } else { JournalField::decode_from(&mut c)? }, )+ )?
                }), )*
                _ => None,
            }
        }
    };
}

journal_op_codec! {
    TAG_WRITE => Write { path, upper_file, epoch, size, mtime, mode; mtime_nsec },
    TAG_CREATE => Create { path, upper_file, epoch, mode, mtime; mtime_nsec },
    TAG_MKDIR => Mkdir { path, mode, mtime, opaque; mtime_nsec, clean },
    TAG_UNLINK => Unlink { path; mtime_ns },
    TAG_RMDIR => Rmdir { path; mtime_ns },
    TAG_RENAME => Rename { from, to; mtime_ns },
    TAG_SYMLINK => Symlink { path, target, mtime; mtime_nsec },
    TAG_MANAGED_LINK => ManagedLink { path, target; mtime_ns },
    TAG_REMOVE_MANAGED_LINK => RemoveManagedLink { path; mtime_ns, whiteout },
    TAG_CHMOD => Chmod { path, mode },
    TAG_TRUNCATE => Truncate { path, upper_file, epoch, size, mtime; mtime_nsec },
    TAG_SET_MTIME => SetMtime { path, mtime, mtime_nsec },
    TAG_EPOCH_PUSH => EpochPush { epoch_id, label, timestamp },
    TAG_EPOCH_ROLLBACK => EpochRollback { target_epoch, new_active_epoch },
    TAG_DEMOTE => Demote { path },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_torn_tail_and_atomic_compaction() {
        let dir = std::env::temp_dir().join(format!(
            "layr-journal-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let path = dir.join("journal.bin");

        let ops = vec![
            JournalOp::ManagedLink {
                path: ".git".into(),
                target: "/tmp/native-git".into(),
                mtime_ns: 1_700_000_000_000_000_005,
            },
            JournalOp::Create {
                path: "a.txt".into(),
                upper_file: "e_0/files/u_1".into(),
                epoch: 0,
                mode: 0o644,
                mtime: 1_750_000_000,
                mtime_nsec: 0,
            },
            JournalOp::Write {
                path: "a.txt".into(),
                upper_file: "e_0/files/u_1".into(),
                epoch: 0,
                size: 12,
                mtime: 1_750_000_001,
                mode: 0o644,
                mtime_nsec: 123_456_789,
            },
            JournalOp::EpochPush {
                epoch_id: 0,
                label: "before-refactor".into(),
                timestamp: 1_750_000_002,
            },
            JournalOp::Truncate {
                path: "a.txt".into(),
                upper_file: "e_1/files/u_2".into(),
                epoch: 1,
                size: 0,
                mtime: 1_750_000_003,
                mtime_nsec: 999_999_999,
            },
        ];

        {
            let (mut j, existing) = MetadataJournal::open_and_replay(&path).unwrap();
            assert!(existing.is_empty());
            for op in &ops {
                j.append(op).unwrap();
            }
            j.sync().unwrap();
            assert_eq!(j.record_count(), ops.len() as u64);
            assert!(j.byte_offset() > 8);
        }

        // Simulate a torn crash write at the tail
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(&[0xFF, 0x00, 0x11, 0x22, 0x33]).unwrap();
        }

        assert!(MetadataJournal::has_records(&path).unwrap());
        let bad = dir.join("bad.bin");
        fs::write(&bad, [JOURNAL_MAGIC.as_slice(), &[0u8; 8]].concat()).unwrap();
        assert!(!MetadataJournal::has_records(&bad).unwrap());
        assert_eq!(MetadataJournal::read_ops(&path).unwrap(), ops);
        assert!(MetadataJournal::read_complete_ops(&path).is_err());
        let (mut j, replayed) = MetadataJournal::open_and_replay(&path).unwrap();
        assert_eq!(replayed, ops);
        assert_eq!(MetadataJournal::read_complete_ops(&path).unwrap(), ops);

        // Bad header fails closed in read_ops; read-only fd failure marks torn and compact recovers.
        let corrupt = dir.join("corrupt.bin");
        fs::write(&corrupt, b"BAD").unwrap();
        assert!(MetadataJournal::read_ops(&corrupt).is_err());

        #[cfg(target_os = "linux")]
        {
            j.file = File::open("/dev/null").unwrap();
            assert!(j.sync().is_err(), "sync_data on /dev/null must propagate EINVAL");
        }
        j.file = File::open(&path).unwrap();
        assert!(!j.is_torn());
        assert!(j.append(&ops[0]).is_err());
        assert!(j.is_torn());
        assert!(j.append(&ops[0]).is_err());

        // Compact down to just ManagedLink + Truncate and clear torn flag.
        let compacted = vec![ops[0].clone(), ops[4].clone()];
        j.compact(&compacted).unwrap();
        assert!(!j.is_torn());
        drop(j);

        let (_j2, replayed2) = MetadataJournal::open_and_replay(&path).unwrap();
        assert_eq!(replayed2, compacted);

        let _ = fs::remove_dir_all(&dir);
    }

    /// A frame written before a trailing field existed (`mtime_nsec`, `whiteout`) still decodes.
    #[test]
    fn a_frame_without_its_trailing_fields_still_decodes() {
        let op = JournalOp::Symlink { path: "l".into(), target: "t".into(), mtime: 5, mtime_nsec: 7 };
        let full = encode_op(&op);
        assert_eq!(decode_op(&full), Some(op));
        let legacy = &full[..full.len() - 4];
        assert_eq!(decode_op(legacy), Some(JournalOp::Symlink { path: "l".into(), target: "t".into(), mtime: 5, mtime_nsec: 0 }));
        // Each trailing field that is missing decodes as zero or `false`.
        let op = JournalOp::RemoveManagedLink { path: "l".into(), mtime_ns: 9, whiteout: true };
        let full = encode_op(&op);
        assert_eq!(decode_op(&full), Some(op));
        let removed = |mtime_ns| Some(JournalOp::RemoveManagedLink { path: "l".into(), mtime_ns, whiteout: false });
        assert_eq!(decode_op(&full[..full.len() - 1]), removed(9));
        assert_eq!(decode_op(&full[..full.len() - 9]), removed(0));
    }
}
