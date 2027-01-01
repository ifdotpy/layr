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
use FrameStop::*;
use layr_objects::fsutil::opt_io;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const JOURNAL_MAGIC: &[u8; 8] = b"LYRJ0002";
/// Upper bound for a single `JournalOp` frame payload (only holds 1-2 paths + metadata).
const MAX_FRAME_LEN: usize = 1024 * 1024;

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
const TAG_RETIRED_SYMLINK: u8 = 16;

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
        snapped: bool,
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
    /// Remembered target of a deleted tracked symlink so re-adding the path stamps both targets.
    RetiredSymlink {
        path: String,
        target: String,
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
    ///
    /// Only a crash-truncated tail (incomplete initial header prefix or incomplete trailing frame)
    /// is truncated. A corrupt header or corrupt frame preserves a backup copy alongside `path`
    /// without modifying `path` and returns an error.
    pub fn open_and_replay(path: impl AsRef<Path>) -> Result<(Self, Vec<JournalOp>)> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let raw = opt_io(fs::read(&path))?.unwrap_or_default();
        let (ops, mut offset) = if raw.is_empty() {
            (vec![], 0)
        } else if let Some(body) = raw.strip_prefix(JOURNAL_MAGIC) {
            let (ops, valid, stop) = decode_frames(body);
            if let Corrupt(reason) = stop {
                return Err(preserve_corrupt_journal(&path, &raw, reason));
            }
            (ops, (JOURNAL_MAGIC.len() + valid) as u64)
        } else if raw.len() < JOURNAL_MAGIC.len() && JOURNAL_MAGIC.starts_with(&raw) {
            // Crash during the initial header write before any frames existed.
            (vec![], 0)
        } else {
            return Err(preserve_corrupt_journal(&path, &raw, "corrupt journal header"));
        };

        let mut file = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&path)?;

        // Truncate any torn crash tail beyond the last CRC-valid frame.
        file.set_len(offset)?;
        file.seek(SeekFrom::Start(offset))?;
        if offset == 0 {
            file.write_all(JOURNAL_MAGIC)?;
            file.flush()?;
            offset = JOURNAL_MAGIC.len() as u64;
        }

        let record_count = ops.len() as u64;
        let scratch = Vec::with_capacity(256);
        Ok((Self { path, file, offset, record_count, torn: false, scratch }, ops))
    }

    /// Recovery needs at least one valid record. Inspect only the first frame,
    /// without replaying or repairing the live journal.
    pub fn has_records(path: &Path) -> Result<bool> {
        const MAX_FIRST_FRAME_LEN: u32 = 64 * 1024 * 1024;
        let mut file = File::open(path)?;
        let file_len = file.metadata()?.len();
        let mut header = [0; 16];
        file.read_exact(&mut header)?;
        if &header[..8] != JOURNAL_MAGIC {
            return Ok(false);
        }
        let mut frame = header[8..].to_vec();
        let len = u32::from_le_bytes(frame[..4].try_into().unwrap());
        if len == 0 || len > MAX_FIRST_FRAME_LEN || u64::from(len) > file_len.saturating_sub(16) {
            return Ok(false);
        }
        file.take(u64::from(len)).read_to_end(&mut frame)?;
        Ok(!decode_frames(&frame).0.is_empty())
    }

    /// Read and decode every frame of an existing `journal.bin` WITHOUT modifying the file. A valid
    /// prefix is sufficient for replay, but cannot prove that deleting an offline workspace is safe,
    /// so a torn tail is an error here, like an I/O error or a corrupt header.
    pub fn read_complete_ops(path: &Path) -> Result<Vec<JournalOp>> {
        let raw = fs::read(path)?;
        if raw.is_empty() {
            return Ok(vec![]);
        }
        let Some(body) = raw.strip_prefix(JOURNAL_MAGIC) else {
            return Err(VfsError::Io(format!("corrupt journal header in {}", path.display())));
        };
        let (ops, valid, stop) = decode_frames(body);
        if stop != Eof || valid != body.len() {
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
            return Err(VfsError::Io(format!(
                "journal {} ends in a torn frame (remount the line to compact and recover)",
                self.path.display()
            )));
        }
        self.scratch.clear();
        encode_frame(op, &mut self.scratch)?;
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

    pub fn record_count(&self) -> u64 {
        self.record_count
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Atomic `temp + sync_data + rename` journal compaction.
    pub fn compact(&mut self, ops: &[JournalOp]) -> Result<()> {
        let parent = self.path.parent().ok_or_else(|| VfsError::Io("journal path has no parent".into()))?;
        let tmp_path = parent.join(format!(".journal.tmp.{}.{}", std::process::id(), rand::random::<u32>()));

        let mut total_bytes = JOURNAL_MAGIC.len() as u64;
        let mut tmp = OpenOptions::new().create_new(true).read(true).write(true).open(&tmp_path)?;
        let mut frame = Vec::with_capacity(256);
        let res = (|| -> Result<()> {
            tmp.write_all(JOURNAL_MAGIC)?;
            for op in ops {
                frame.clear();
                encode_frame(op, &mut frame)?;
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

fn encode_frame(op: &JournalOp, buf: &mut Vec<u8>) -> Result<()> {
    buf.resize(8, 0);
    encode_op_into(op, buf);
    let (hdr, payload) = buf.split_at_mut(8);
    if payload.len() > MAX_FRAME_LEN {
        return Err(VfsError::InvalidInput(format!("journal frame length {} exceeds maximum {MAX_FRAME_LEN}", payload.len())));
    }
    hdr[..4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    hdr[4..].copy_from_slice(&crc32fast::hash(payload).to_le_bytes());
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameStop {
    Eof,
    TruncatedTail,
    Corrupt(&'static str),
}

fn preserve_corrupt_journal(path: &Path, raw: &[u8], reason: &str) -> VfsError {
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("journal.bin");
    let backup = path.with_file_name(format!("{fname}.corrupt.{}.{}", std::process::id(), rand::random::<u32>()));
    let note = match OpenOptions::new().create_new(true).write(true).open(&backup).and_then(|mut f| {
        f.write_all(raw)?;
        f.sync_data()
    }) {
        Ok(()) => format!("preserved copy at {}", backup.display()),
        Err(e) => format!("failed to save backup copy at {}: {e}", backup.display()),
    };
    VfsError::Io(format!("corrupt journal {} ({reason}); {note}", path.display()))
}

/// Decode the valid frames at the start of `buf`, the byte length of that prefix,
/// and why decoding stopped (clean EOF, crash-truncated tail, or corruption).
fn decode_frames(buf: &[u8]) -> (Vec<JournalOp>, usize, FrameStop) {
    let mut ops = vec![];
    let mut rest = buf;
    let mut valid = 0;
    while !rest.is_empty() {
        if rest.len() < 8 {
            return (ops, valid, TruncatedTail);
        }
        let len = u32::from_le_bytes(rest[0..4].try_into().unwrap()) as usize;
        let expected_crc = u32::from_le_bytes(rest[4..8].try_into().unwrap());
        let Some(frame_len) = (1..=MAX_FRAME_LEN).contains(&len).then(|| 8usize.checked_add(len)).flatten() else {
            return (ops, valid, Corrupt("invalid frame length"));
        };
        if frame_len > rest.len() {
            if rest.len() > 8 && !(TAG_WRITE..=TAG_RETIRED_SYMLINK).contains(&rest[8]) {
                return (ops, valid, Corrupt("invalid frame tag"));
            }
            return (ops, valid, TruncatedTail);
        }
        let payload = &rest[8..frame_len];
        if crc32fast::hash(payload) != expected_crc {
            return (ops, valid, Corrupt("frame checksum mismatch"));
        }
        let Some(op) = decode_op(payload) else {
            return (ops, valid, Corrupt("invalid frame payload"));
        };
        ops.push(op);
        rest = &rest[frame_len..];
        valid = buf.len() - rest.len();
    }
    (ops, valid, Eof)
}

trait JournalField: Sized {
    fn encode_to(&self, out: &mut Vec<u8>);
    fn decode_from(c: &mut &[u8]) -> Option<Self>;
}

impl JournalField for bool {
    fn encode_to(&self, out: &mut Vec<u8>) {
        out.push(u8::from(*self));
    }
    fn decode_from(c: &mut &[u8]) -> Option<Self> {
        Some(*c.split_off_first()? != 0)
    }
}
macro_rules! le_int_field {
    ($( $int:ty ),*) => { $(
        impl JournalField for $int {
            fn encode_to(&self, out: &mut Vec<u8>) { out.extend_from_slice(&self.to_le_bytes()); }
            fn decode_from(c: &mut &[u8]) -> Option<Self> {
                let (bytes, rest) = c.split_first_chunk()?;
                *c = rest;
                Some(<$int>::from_le_bytes(*bytes))
            }
        }
    )* };
}
le_int_field!(u32, u64, i64);

impl JournalField for String {
    fn encode_to(&self, out: &mut Vec<u8>) {
        let bytes = self.as_bytes();
        (bytes.len() as u32).encode_to(out);
        out.extend_from_slice(bytes);
    }
    fn decode_from(c: &mut &[u8]) -> Option<Self> {
        let len = u32::decode_from(c)? as usize;
        std::str::from_utf8(c.split_off(..len)?).ok().map(ToOwned::to_owned)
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

        #[cfg(test)]
        fn encode_op(op: &JournalOp) -> Vec<u8> {
            let mut out = Vec::with_capacity(64);
            encode_op_into(op, &mut out);
            out
        }

        fn decode_op(mut c: &[u8]) -> Option<JournalOp> {
            match *c.split_off_first()? {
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
    TAG_SET_MTIME => SetMtime { path, mtime, mtime_nsec; snapped },
    TAG_EPOCH_PUSH => EpochPush { epoch_id, label, timestamp },
    TAG_EPOCH_ROLLBACK => EpochRollback { target_epoch, new_active_epoch },
    TAG_DEMOTE => Demote { path },
    TAG_RETIRED_SYMLINK => RetiredSymlink { path, target },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_torn_tail_and_atomic_compaction() {
        let dir = std::env::temp_dir().join(format!("layr-journal-{}-{}", std::process::id(), rand::random::<u32>()));
        let path = dir.join("journal.bin");

        let ops = vec![
            JournalOp::ManagedLink { path: ".git".into(), target: "/tmp/native-git".into(), mtime_ns: 1_700_000_000_000_000_005 },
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
            JournalOp::EpochPush { epoch_id: 0, label: "before-refactor".into(), timestamp: 1_750_000_002 },
            JournalOp::Truncate {
                path: "a.txt".into(),
                upper_file: "e_1/files/u_2".into(),
                epoch: 1,
                size: 0,
                mtime: 1_750_000_003,
                mtime_nsec: 999_999_999,
            },
            JournalOp::RetiredSymlink { path: "cur".into(), target: "pkg/a".into() },
        ];

        {
            let (mut j, existing) = MetadataJournal::open_and_replay(&path).unwrap();
            assert!(existing.is_empty());
            for op in &ops {
                j.append(op).unwrap();
            }
            j.sync().unwrap();
            assert_eq!(j.record_count(), ops.len() as u64);
            assert!(j.offset > 8);
        }

        // Simulate a torn crash write of a trailing RetiredSymlink (tag 16) frame at EOF.
        {
            let mut partial = vec![];
            encode_frame(&JournalOp::RetiredSymlink { path: "torn".into(), target: "dst".into() }, &mut partial).unwrap();
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(&partial[..11]).unwrap();
        }

        assert!(MetadataJournal::has_records(&path).unwrap());
        let bad = dir.join("bad.bin");
        fs::write(&bad, [JOURNAL_MAGIC.as_slice(), &[0u8; 8]].concat()).unwrap();
        assert!(!MetadataJournal::has_records(&bad).unwrap());
        let huge = dir.join("huge.bin");
        fs::write(&huge, [JOURNAL_MAGIC.as_slice(), &u32::MAX.to_le_bytes(), &[0u8; 4]].concat()).unwrap();
        assert!(!MetadataJournal::has_records(&huge).unwrap());
        assert!(MetadataJournal::read_complete_ops(&path).is_err());
        let (mut j, replayed) = MetadataJournal::open_and_replay(&path).unwrap();
        assert_eq!(replayed, ops);
        assert_eq!(MetadataJournal::read_complete_ops(&path).unwrap(), ops);

        // Bad header fails closed in read_complete_ops; read-only fd failure marks torn and compact recovers.
        let corrupt = dir.join("corrupt.bin");
        fs::write(&corrupt, b"BAD").unwrap();
        assert!(MetadataJournal::read_complete_ops(&corrupt).is_err());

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

        // Compact down to ManagedLink + Truncate + RetiredSymlink and clear torn flag.
        let compacted = vec![ops[0].clone(), ops[4].clone(), ops[5].clone()];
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

    #[test]
    fn corrupt_header_and_mid_file_frame_preserve_backup_and_fail_closed() {
        let dir = std::env::temp_dir().join(format!("layr-journal-corrupt-{}-{}", std::process::id(), rand::random::<u32>()));
        fs::create_dir_all(&dir).unwrap();

        let count_backups = |prefix: &str| -> Vec<PathBuf> {
            fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(prefix)))
                .collect()
        };

        // 1. Corrupt header (short and full-length) must NOT zero the file and must save a backup copy.
        for (name, bytes) in [("bad_short.bin", b"BAD".as_slice()), ("bad_hdr.bin", b"NOTMAGIC12345678".as_slice())] {
            let p = dir.join(name);
            fs::write(&p, bytes).unwrap();
            let err = MetadataJournal::open_and_replay(&p).unwrap_err();
            assert!(err.to_string().contains("corrupt journal header"), "{err}");
            assert_eq!(fs::read(&p).unwrap(), bytes, "original file must remain untouched");
            let backups = count_backups(&format!("{name}.corrupt."));
            assert_eq!(backups.len(), 1);
            assert_eq!(fs::read(&backups[0]).unwrap(), bytes);
        }

        // 2. Truncated prefix of the initial magic header IS a torn tail and recovers cleanly.
        let torn_hdr = dir.join("torn_hdr.bin");
        fs::write(&torn_hdr, &JOURNAL_MAGIC[..4]).unwrap();
        let (_j, ops) = MetadataJournal::open_and_replay(&torn_hdr).unwrap();
        assert!(ops.is_empty());
        assert_eq!(fs::read(&torn_hdr).unwrap(), JOURNAL_MAGIC);

        // 3. Corrupt frame in the middle (followed by intact frames) must fail closed and keep a backup.
        let mid = dir.join("mid.bin");
        let ops_in = vec![
            JournalOp::Demote { path: "first".into() },
            JournalOp::Demote { path: "second".into() },
            JournalOp::Demote { path: "third".into() },
        ];
        {
            let (mut j, _) = MetadataJournal::open_and_replay(&mid).unwrap();
            for op in &ops_in {
                j.append(op).unwrap();
            }
        }
        let mut raw_mid = fs::read(&mid).unwrap();
        let frame0_end = JOURNAL_MAGIC.len() + 8 + encode_op(&ops_in[0]).len();
        // Flip a byte in frame 1's payload; frame 2 after it is intact.
        raw_mid[frame0_end + 8] ^= 0xFF;
        fs::write(&mid, &raw_mid).unwrap();
        let err = MetadataJournal::open_and_replay(&mid).unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"), "{err}");
        assert_eq!(fs::read(&mid).unwrap(), raw_mid, "mid-file corruption must not truncate valid trailing frames");
        let backups = count_backups("mid.bin.corrupt.");
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read(&backups[0]).unwrap(), raw_mid);

        // 4. Complete-length corrupt frame at EOF must also fail closed and keep a backup.
        let mut raw_end = fs::read(&mid).unwrap();
        raw_end[frame0_end + 8] ^= 0xFF; // restore frame 1
        let last = raw_end.len() - 1;
        raw_end[last] ^= 0x01; // corrupt final byte of frame 2
        let end_bad = dir.join("end_bad.bin");
        fs::write(&end_bad, &raw_end).unwrap();
        let err = MetadataJournal::open_and_replay(&end_bad).unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"), "{err}");
        assert_eq!(fs::read(&end_bad).unwrap(), raw_end);
        assert_eq!(count_backups("end_bad.bin.corrupt.").len(), 1);

        // 5. Partial frame at EOF (torn payload of a real frame) truncates cleanly.
        let torn_tail = dir.join("torn_tail.bin");
        let frame1_end = frame0_end + 8 + encode_op(&ops_in[1]).len();
        let valid_all = {
            let mut b = fs::read(&mid).unwrap();
            b[frame0_end + 8] ^= 0xFF;
            b
        };
        fs::write(&torn_tail, &valid_all[..frame1_end + 10]).unwrap();
        let (_j, recovered) = MetadataJournal::open_and_replay(&torn_tail).unwrap();
        assert_eq!(recovered, ops_in[..2]);
        assert!(count_backups("torn_tail.bin.corrupt.").is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn encode_frame_rejects_oversized_payload_above_max_frame_len() {
        let huge = JournalOp::Symlink { path: "link".into(), target: "x".repeat(MAX_FRAME_LEN + 16), mtime: 1, mtime_nsec: 0 };
        let mut buf = Vec::new();
        assert!(encode_frame(&huge, &mut buf).is_err(), "oversized journal frame must fail closed");
    }
}
