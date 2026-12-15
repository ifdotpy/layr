//! Single `/proc/self/mountinfo` parser shared by `layr-core`, `layr-vfs-fuse`, and `layr-cli`.

use std::path::PathBuf;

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

    /// True when this row has LayrFS fstype and exact source `layr:<key>` (any `dev`).
    pub fn is_layr_source(&self, key: &str) -> bool {
        matches!(self.fstype.as_str(), "fuse.layrfs" | "fuse")
            && self.source.strip_prefix("layr:") == Some(key)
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
        PathBuf::from(String::from_utf8_lossy(&bytes).into_owned())
    }
}

fn parse_dev(raw: &[u8]) -> Option<u64> {
    let s = std::str::from_utf8(raw).ok()?;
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

/// Parse `/proc/self/mountinfo` bytes in kernel order (last row at a path is topmost).
pub fn parse(raw: &[u8]) -> Vec<MountRow> {
    let mut rows = Vec::new();
    for line in raw.split(|&b| b == b'\n') {
        if line.is_empty() { continue; }
        let Some(sep) = line.windows(3).position(|w| w == b" - ") else { continue; };
        let (left, right) = (&line[..sep], &line[sep + 3..]);
        let mut lcols = left.split(|&b| b == b' ').filter(|c| !c.is_empty());
        let (Some(id_b), Some(parent_b), Some(dev_b), Some(_root), Some(mp_b)) =
            (lcols.next(), lcols.next(), lcols.next(), lcols.next(), lcols.next())
        else {
            continue;
        };
        let (Ok(mount_id), Ok(parent_id)) = (
            std::str::from_utf8(id_b).ok().and_then(|s| s.parse().ok()).ok_or(()),
            std::str::from_utf8(parent_b).ok().and_then(|s| s.parse().ok()).ok_or(()),
        ) else {
            continue;
        };
        let Some(dev) = parse_dev(dev_b) else { continue; };
        let mut rcols = right.split(|&b| b == b' ').filter(|c| !c.is_empty());
        let (Some(fstype_b), Some(source_b)) = (rcols.next(), rcols.next()) else { continue; };
        let Ok(fstype) = std::str::from_utf8(fstype_b) else { continue; };
        rows.push(MountRow {
            mount_id,
            parent_id,
            dev,
            mount_point: bytes_to_path(unescape_octal(mp_b)),
            fstype: fstype.to_owned(),
            source: String::from_utf8_lossy(&unescape_octal(source_b)).into_owned(),
        });
    }
    rows
}

/// Read and parse `/proc/self/mountinfo` on Linux; returns an empty list on other OSes.
pub fn read() -> std::io::Result<Vec<MountRow>> {
    #[cfg(target_os = "linux")]
    {
        Ok(parse(&std::fs::read("/proc/self/mountinfo")?))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(Vec::new())
    }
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
            "malformed line without separator\n",
            "1 2 bad:dev / /x rw - ext4 /dev/sda1 rw\n",
        );
        let rows = parse(raw.as_bytes());
        assert_eq!(rows.len(), 3);
        assert_eq!((rows[0].mount_id, rows[0].parent_id), (287, 461));
        assert_eq!(rows[0].mount_point, PathBuf::from("/work/my dir/a\tb\\c"));
        assert_eq!(rows[0].source, "layr:p/a line");
        assert!(rows[0].is_layr(rows[0].dev, "p/a line"));

        assert!(rows[1].is_layr(rows[1].dev, "p/a"));
        assert!(!rows[1].is_layr(rows[1].dev, "p/ab"));
        assert!(!rows[2].is_layr(rows[2].dev, "p/a"));
        assert!(rows[2].is_layr(rows[2].dev, "p/ab"));

        #[cfg(target_os = "linux")]
        assert_eq!(rows[0].dev, libc::makedev(0, 181) as u64);
    }
}
