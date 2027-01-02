//! Single `/proc/self/mountinfo` parser shared by `layr-core`, `layr-vfs-fuse`, and `layr-cli`.

use crate::fsutil::lossy;
use std::{io, path::PathBuf, str::from_utf8};

/// One parsed `/proc/self/mountinfo` entry with octal-unescaped paths and source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountRow {
    pub mount_id: u64,
    pub parent_id: u64,
    pub dev: u64,
    pub mount_point: PathBuf,
    pub fstype: String,
    pub source: String,
}

impl MountRow {
    /// True when this row belongs to LayrFS connection `dev` serving `layr:<key>`.
    /// Matches both `fusermount3` (`fuse.layrfs`) and direct `mount(2)` (`fuse`).
    pub fn is_layr(&self, dev: u64, key: &str) -> bool {
        self.dev == dev && self.is_layr_source(key)
    }

    /// True when this row has LayrFS fstype and logical key `key` (legacy `layr:<key>` or
    /// per-mount instance `layr@<16-hex>:<key>`).
    pub fn is_layr_source(&self, key: &str) -> bool {
        if !matches!(self.fstype.as_str(), "fuse.layrfs" | "fuse") {
            return false;
        }
        match self.source.strip_prefix("layr@") {
            Some(rest) => {
                rest.split_once(':').is_some_and(|(h, k)| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()) && k == key)
            }
            None => self.source.strip_prefix("layr:") == Some(key),
        }
    }

    /// True when this row has LayrFS fstype and exact mount source `source` (e.g. `layr@<16-hex>:<key>`).
    pub fn is_layr_exact(&self, source: &str) -> bool {
        matches!(self.fstype.as_str(), "fuse.layrfs" | "fuse") && self.source == source
    }
}

fn unescape_octal(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'\\'
            && i + 3 < raw.len()
            && (b'0'..=b'3').contains(&raw[i + 1])
            && (b'0'..=b'7').contains(&raw[i + 2])
            && (b'0'..=b'7').contains(&raw[i + 3])
        {
            let byte = ((raw[i + 1] - b'0') << 6) | ((raw[i + 2] - b'0') << 3) | (raw[i + 3] - b'0');
            out.push(byte);
            i += 4;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    out
}

fn bytes_to_path(bytes: Vec<u8>) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(lossy(&bytes).into_owned())
    }
}

fn parse_dev(raw: &[u8]) -> Option<u64> {
    let s = from_utf8(raw).ok()?;
    let (maj, min) = s.split_once(':')?;
    let (maj, min): (u32, u32) = (maj.parse().ok()?, min.parse().ok()?);
    #[cfg(target_os = "linux")]
    {
        Some(libc::makedev(maj, min) as u64)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Some((u64::from(maj) << 32) | u64::from(min))
    }
}

fn parse_row(line: &[u8]) -> Option<MountRow> {
    let sep = line.windows(3).position(|w| w == b" - ")?;
    let mut left = line[..sep].split(|&b| b == b' ').filter(|c| !c.is_empty());
    let mut right = line[sep + 3..].split(|&b| b == b' ').filter(|c| !c.is_empty());
    let number = |col: &[u8]| from_utf8(col).ok()?.parse().ok();
    let (mount_id, parent_id, dev) = (number(left.next()?)?, number(left.next()?)?, parse_dev(left.next()?)?);
    let (_root, mp) = (left.next()?, left.next()?);
    Some(MountRow {
        mount_id,
        parent_id,
        dev,
        mount_point: bytes_to_path(unescape_octal(mp)),
        fstype: from_utf8(right.next()?).ok()?.to_owned(),
        source: lossy(&unescape_octal(right.next()?)).into_owned(),
    })
}

/// Parse `/proc/self/mountinfo` bytes in kernel order (last row at a path is topmost).
pub fn parse(raw: &[u8]) -> Vec<MountRow> {
    raw.split(|&b| b == b'\n').filter_map(parse_row).collect()
}

/// Read and parse `/proc/self/mountinfo` on Linux; returns an empty list on other OSes.
pub fn read() -> io::Result<Vec<MountRow>> {
    #[cfg(target_os = "linux")]
    {
        Ok(parse(&std::fs::read("/proc/self/mountinfo")?))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(vec![])
    }
}

/// Rewind and parse an already-open `/proc/self/mountinfo` handle without allocating a new FD.
#[cfg(target_os = "linux")]
pub fn read_file(file: &mut std::fs::File) -> io::Result<Vec<MountRow>> {
    use std::io::{Read, Seek};
    file.rewind()?;
    let mut raw = Vec::new();
    file.read_to_end(&mut raw)?;
    Ok(parse(&raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_optional_fields_escapes_and_both_fuse_fstypes() {
        let raw = concat!(
            "287 461 0:181 / /work/my\\040dir/a\\011b\\134c rw,nosuid shared:484 master:2 - fuse.layrfs layr:p/a\\040line rw,user_id=1000\n",
            "288 461 0:182 / /work/direct rw - fuse layr:p/a rw\n",
            "289 461 0:183 / /work/prefix rw - fuse.layrfs layr:p/ab rw\n",
            "290 461 0:184 / /work/inst rw - fuse.layrfs layr@0123456789abcdef:p/a rw\n",
            "291 461 0:185 / /work/badhex rw - fuse.layrfs layr@nothex:p/a rw\n",
            "292 461 0:186 / /work/hash rw - fuse.layrfs layr:p/a#0123456789abcdef rw\n",
            "293 461 0:187 / /work/malformed rw - fuse.layrfs layr@demo/main rw\n",
            "294 461 0:188 / /work/atkey rw - fuse.layrfs layr@0123456789abcdef:@demo/main rw\n",
            "malformed line without separator\n",
            "1 2 bad:dev / /x rw - ext4 /dev/sda1 rw\n",
        );
        let rows = parse(raw.as_bytes());
        assert_eq!(rows.len(), 8);
        assert_eq!((rows[0].mount_id, rows[0].parent_id), (287, 461));
        assert_eq!(rows[0].mount_point, PathBuf::from("/work/my dir/a\tb\\c"));
        assert_eq!(rows[0].source, "layr:p/a line");
        assert!(rows[0].is_layr(rows[0].dev, "p/a line"));

        assert!(rows[1].is_layr(rows[1].dev, "p/a"));
        assert!(!rows[1].is_layr(rows[1].dev, "p/ab"));
        assert!(!rows[2].is_layr(rows[2].dev, "p/a"));
        assert!(rows[2].is_layr(rows[2].dev, "p/ab"));
        assert!(rows[3].is_layr(rows[3].dev, "p/a"));
        assert!(rows[3].is_layr_exact("layr@0123456789abcdef:p/a"));
        assert!(!rows[3].is_layr_exact("layr@fedcba9876543210:p/a"));
        assert!(!rows[3].is_layr(rows[3].dev, "@0123456789abcdef:p/a"));
        assert!(!rows[3].is_layr(rows[3].dev, "p/ab"));
        assert!(!rows[4].is_layr(rows[4].dev, "p/a"));
        assert!(!rows[5].is_layr(rows[5].dev, "p/a"));
        assert!(rows[5].is_layr(rows[5].dev, "p/a#0123456789abcdef"));
        assert!(!rows[6].is_layr_source("@demo/main"));
        assert!(rows[7].is_layr_source("@demo/main"));
        assert!(rows[7].is_layr_exact("layr@0123456789abcdef:@demo/main"));

        #[cfg(target_os = "linux")]
        assert_eq!(rows[0].dev, libc::makedev(0, 181) as u64);
    }
}
