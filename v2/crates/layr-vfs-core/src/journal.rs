//! `O(1)` append-only binary framed metadata journal per line.
//!
//! Fixes critical bugs from the LayrFS review:
//! - Tracks write offset in memory (`offset: u64`) — ZERO `fstat` syscalls per op!
//! - CRC32-checksummed length-prefixed binary frames with strict bounds checking
//!   (zero unchecked slice indexing panics; crash-truncated tails are cleanly truncated).
//! - Persists `ManagedLink` records (`.git`, `target/`, `out/`) so symlinks survive
//!   `save`, `goto`, `reset`, `switch_base`, compaction, and daemon restarts.
//! - Atomic `temp + sync_data + rename` compaction.

use crate::types::{VfsError, VfsResult};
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
    },
    Create {
        path: String,
        upper_file: String,
        epoch: u64,
        mode: u32,
        mtime: i64,
    },
    Mkdir {
        path: String,
        mode: u32,
        mtime: i64,
        opaque: bool,
    },
    Unlink {
        path: String,
    },
    Rmdir {
        path: String,
    },
    Rename {
        from: String,
        to: String,
    },
    Symlink {
        path: String,
        target: String,
        mtime: i64,
    },
    /// Managed infrastructure symlink (`.git`, `target/`, `out/`) preserved across
    /// `save`, `goto`, `reset`, `switch_base`, compaction, and replay.
    ManagedLink {
        path: String,
        target: String,
    },
    RemoveManagedLink {
        path: String,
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
pub struct MetadataJournal {
    path: PathBuf,
    file: File,
    /// Exact byte offset in memory — zero `fstat()` calls on append!
    offset: u64,
    record_count: u64,
}

impl std::fmt::Debug for MetadataJournal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetadataJournal")
            .field("path", &self.path)
            .field("offset", &self.offset)
            .field("record_count", &self.record_count)
            .finish()
    }
}

impl MetadataJournal {
    /// Open or create `path`, replay all valid CRC32-verified frames, and position
    /// the write handle at the exact end of the last valid frame.
    pub fn open_and_replay(path: impl AsRef<Path>) -> VfsResult<(Self, Vec<JournalOp>)> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut ops = Vec::new();
        let valid_end: u64;

        if path.is_file() {
            let mut raw = Vec::new();
            File::open(&path)?.read_to_end(&mut raw)?;
            if raw.len() >= JOURNAL_MAGIC.len() && &raw[..8] == JOURNAL_MAGIC {
                let (decoded, end_pos) = decode_frames(&raw[8..]);
                ops = decoded;
                valid_end = 8u64.saturating_add(end_pos as u64);
            } else if raw.is_empty() {
                valid_end = 0;
            } else {
                // Corrupt header: reset cleanly rather than panicking.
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
            },
            ops,
        ))
    }

    /// Recovery needs at least one valid record. Inspect only the first frame,
    /// without replaying or repairing the live journal.
    pub fn has_records(path: &Path) -> VfsResult<bool> {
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
    pub fn read_ops(path: &Path) -> VfsResult<Vec<JournalOp>> {
        Self::read_existing(path, false)
    }

    /// A valid prefix is sufficient for replay, but cannot prove that
    /// deleting an offline workspace is safe.
    pub fn read_complete_ops(path: &Path) -> VfsResult<Vec<JournalOp>> {
        Self::read_existing(path, true)
    }

    fn read_existing(path: &Path, require_complete: bool) -> VfsResult<Vec<JournalOp>> {
        let mut raw = Vec::new();
        File::open(path)?.read_to_end(&mut raw)?;
        if raw.is_empty() { return Ok(Vec::new()); }
        if raw.len() < JOURNAL_MAGIC.len() || &raw[..8] != JOURNAL_MAGIC {
            return Err(VfsError::Io(format!("corrupt journal header in {}", path.display())));
        }
        let (ops, valid) = decode_frames(&raw[8..]);
        if require_complete && valid != raw.len() - 8 {
            return Err(VfsError::Io(format!("incomplete journal in {}", path.display())));
        }
        Ok(ops)
    }

    /// Append one `JournalOp` in `O(1)` without calling `fstat`.
    pub fn append(&mut self, op: &JournalOp) -> VfsResult<u64> {
        let payload = encode_op(op);
        let frame = wrap_frame(&payload);
        self.file.write_all(&frame)?;
        self.offset = self.offset.saturating_add(frame.len() as u64);
        self.record_count = self.record_count.saturating_add(1);
        Ok(self.offset)
    }

    pub fn sync(&mut self) -> VfsResult<()> {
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
    pub fn compact(&mut self, ops: &[JournalOp]) -> VfsResult<()> {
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
        {
            let mut tmp = File::create(&tmp_path)?;
            tmp.write_all(JOURNAL_MAGIC)?;
            for op in ops {
                let payload = encode_op(op);
                let frame = wrap_frame(&payload);
                tmp.write_all(&frame)?;
                total_bytes = total_bytes.saturating_add(frame.len() as u64);
            }
            tmp.flush()?;
            tmp.sync_data()?;
        }

        fs::rename(&tmp_path, &self.path)?;

        let mut new_file = OpenOptions::new().read(true).write(true).open(&self.path)?;
        new_file.seek(SeekFrom::Start(total_bytes))?;
        self.file = new_file;
        self.offset = total_bytes;
        self.record_count = ops.len() as u64;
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

fn push_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_i64(out: &mut Vec<u8>, v: i64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn encode_op(op: &JournalOp) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    match op {
        JournalOp::Write {
            path,
            upper_file,
            epoch,
            size,
            mtime,
            mode,
        } => {
            out.push(TAG_WRITE);
            push_str(&mut out, path);
            push_str(&mut out, upper_file);
            push_u64(&mut out, *epoch);
            push_u64(&mut out, *size);
            push_i64(&mut out, *mtime);
            push_u32(&mut out, *mode);
        }
        JournalOp::Create {
            path,
            upper_file,
            epoch,
            mode,
            mtime,
        } => {
            out.push(TAG_CREATE);
            push_str(&mut out, path);
            push_str(&mut out, upper_file);
            push_u64(&mut out, *epoch);
            push_u32(&mut out, *mode);
            push_i64(&mut out, *mtime);
        }
        JournalOp::Mkdir {
            path,
            mode,
            mtime,
            opaque,
        } => {
            out.push(TAG_MKDIR);
            push_str(&mut out, path);
            push_u32(&mut out, *mode);
            push_i64(&mut out, *mtime);
            out.push(u8::from(*opaque));
        }
        JournalOp::Unlink { path } => {
            out.push(TAG_UNLINK);
            push_str(&mut out, path);
        }
        JournalOp::Rmdir { path } => {
            out.push(TAG_RMDIR);
            push_str(&mut out, path);
        }
        JournalOp::Rename { from, to } => {
            out.push(TAG_RENAME);
            push_str(&mut out, from);
            push_str(&mut out, to);
        }
        JournalOp::Symlink {
            path,
            target,
            mtime,
        } => {
            out.push(TAG_SYMLINK);
            push_str(&mut out, path);
            push_str(&mut out, target);
            push_i64(&mut out, *mtime);
        }
        JournalOp::ManagedLink { path, target } => {
            out.push(TAG_MANAGED_LINK);
            push_str(&mut out, path);
            push_str(&mut out, target);
        }
        JournalOp::RemoveManagedLink { path } => {
            out.push(TAG_REMOVE_MANAGED_LINK);
            push_str(&mut out, path);
        }
        JournalOp::Chmod { path, mode } => {
            out.push(TAG_CHMOD);
            push_str(&mut out, path);
            push_u32(&mut out, *mode);
        }
        JournalOp::Truncate {
            path,
            upper_file,
            epoch,
            size,
            mtime,
        } => {
            out.push(TAG_TRUNCATE);
            push_str(&mut out, path);
            push_str(&mut out, upper_file);
            push_u64(&mut out, *epoch);
            push_u64(&mut out, *size);
            push_i64(&mut out, *mtime);
        }
        JournalOp::SetMtime {
            path,
            mtime,
            mtime_nsec,
        } => {
            out.push(TAG_SET_MTIME);
            push_str(&mut out, path);
            push_i64(&mut out, *mtime);
            push_u32(&mut out, *mtime_nsec);
        }
        JournalOp::EpochPush {
            epoch_id,
            label,
            timestamp,
        } => {
            out.push(TAG_EPOCH_PUSH);
            push_u64(&mut out, *epoch_id);
            push_str(&mut out, label);
            push_i64(&mut out, *timestamp);
        }
        JournalOp::EpochRollback { target_epoch, new_active_epoch } => {
            out.push(TAG_EPOCH_ROLLBACK);
            push_u64(&mut out, *target_epoch);
            push_u64(&mut out, *new_active_epoch);
        }
        JournalOp::Demote { path } => {
            out.push(TAG_DEMOTE);
            push_str(&mut out, path);
        }
    }
    out
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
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

    fn read_u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn read_u32(&mut self) -> Option<u32> {
        let b = self.take(4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self) -> Option<u64> {
        let b = self.take(8)?;
        Some(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_i64(&mut self) -> Option<i64> {
        let b = self.take(8)?;
        Some(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_str(&mut self) -> Option<String> {
        let len = self.read_u32()? as usize;
        let b = self.take(len)?;
        std::str::from_utf8(b).ok().map(ToOwned::to_owned)
    }
}

fn decode_op(payload: &[u8]) -> Option<JournalOp> {
    let mut c = Cursor::new(payload);
    let tag = c.read_u8()?;
    let op = match tag {
        TAG_WRITE => JournalOp::Write {
            path: c.read_str()?,
            upper_file: c.read_str()?,
            epoch: c.read_u64()?,
            size: c.read_u64()?,
            mtime: c.read_i64()?,
            mode: c.read_u32()?,
        },
        TAG_CREATE => JournalOp::Create {
            path: c.read_str()?,
            upper_file: c.read_str()?,
            epoch: c.read_u64()?,
            mode: c.read_u32()?,
            mtime: c.read_i64()?,
        },
        TAG_MKDIR => JournalOp::Mkdir {
            path: c.read_str()?,
            mode: c.read_u32()?,
            mtime: c.read_i64()?,
            opaque: c.read_u8()? != 0,
        },
        TAG_UNLINK => JournalOp::Unlink { path: c.read_str()? },
        TAG_RMDIR => JournalOp::Rmdir { path: c.read_str()? },
        TAG_RENAME => JournalOp::Rename {
            from: c.read_str()?,
            to: c.read_str()?,
        },
        TAG_SYMLINK => JournalOp::Symlink {
            path: c.read_str()?,
            target: c.read_str()?,
            mtime: c.read_i64()?,
        },
        TAG_MANAGED_LINK => JournalOp::ManagedLink {
            path: c.read_str()?,
            target: c.read_str()?,
        },
        TAG_REMOVE_MANAGED_LINK => JournalOp::RemoveManagedLink { path: c.read_str()? },
        TAG_CHMOD => JournalOp::Chmod {
            path: c.read_str()?,
            mode: c.read_u32()?,
        },
        TAG_TRUNCATE => JournalOp::Truncate {
            path: c.read_str()?,
            upper_file: c.read_str()?,
            epoch: c.read_u64()?,
            size: c.read_u64()?,
            mtime: c.read_i64()?,
        },
        TAG_SET_MTIME => JournalOp::SetMtime {
            path: c.read_str()?,
            mtime: c.read_i64()?,
            mtime_nsec: c.read_u32()?,
        },
        TAG_EPOCH_PUSH => JournalOp::EpochPush {
            epoch_id: c.read_u64()?,
            label: c.read_str()?,
            timestamp: c.read_i64()?,
        },
        TAG_EPOCH_ROLLBACK => JournalOp::EpochRollback {
            target_epoch: c.read_u64()?,
            new_active_epoch: c.read_u64()?,
        },
        TAG_DEMOTE => JournalOp::Demote { path: c.read_str()? },
        _ => return None,
    };
    Some(op)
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
            },
            JournalOp::Create {
                path: "a.txt".into(),
                upper_file: "e_0/files/u_1".into(),
                epoch: 0,
                mode: 0o644,
                mtime: 1_750_000_000,
            },
            JournalOp::Write {
                path: "a.txt".into(),
                upper_file: "e_0/files/u_1".into(),
                epoch: 0,
                size: 12,
                mtime: 1_750_000_001,
                mode: 0o644,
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

        // Compact down to just ManagedLink + Truncate
        let compacted = vec![ops[0].clone(), ops[4].clone()];
        j.compact(&compacted).unwrap();
        drop(j);

        let (_j2, replayed2) = MetadataJournal::open_and_replay(&path).unwrap();
        assert_eq!(replayed2, compacted);

        let _ = fs::remove_dir_all(&dir);
    }
}
