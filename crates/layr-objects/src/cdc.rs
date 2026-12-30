//! Deterministic Gear-hash FastCDC content-defined chunking for large build-cache files.
//!
//! Parameters: min 64 KiB, normalized avg 256 KiB, max 1 MiB.
//! Used exclusively by `ObjectPool::ingest_cache` for files larger than 1 MiB; `put_blob`,
//! `put_file`, `blob_object_id`, and EROFS/ext4 fixed-size block images remain untouched.

use std::sync::OnceLock;

pub const FASTCDC_MIN: usize = 64 * 1024;
pub const FASTCDC_AVG: usize = 256 * 1024;
pub const FASTCDC_MAX: usize = 1024 * 1024;

// Normalized chunking (NC=2) Gear masks on high bits (depend on full rolling window).
const MASK_S: u64 = !0u64 << (64 - 20);
const MASK_L: u64 = !0u64 << (64 - 16);

fn gear_table() -> &'static [u64; 256] {
    static GEAR: OnceLock<[u64; 256]> = OnceLock::new();
    GEAR.get_or_init(|| {
        std::array::from_fn(|i| {
            let h = blake3::hash(&[b'L', b'G', i as u8]);
            u64::from_le_bytes(h.as_bytes()[..8].try_into().unwrap())
        })
    })
}

fn next_cut(data: &[u8], gear: &[u64; 256]) -> usize {
    let n = data.len();
    if n <= FASTCDC_MIN {
        return n;
    }
    let max_pos = n.min(FASTCDC_MAX);
    let mid_pos = max_pos.min(FASTCDC_AVG);
    let mut fp = 0u64;
    let mut i = FASTCDC_MIN;
    while i < mid_pos {
        fp = (fp << 1).wrapping_add(gear[data[i] as usize]);
        i += 1;
        if (fp & MASK_S) == 0 {
            return i;
        }
    }
    while i < max_pos {
        fp = (fp << 1).wrapping_add(gear[data[i] as usize]);
        i += 1;
        if (fp & MASK_L) == 0 {
            return i;
        }
    }
    max_pos
}

/// Partition `data` into content-defined slices in `[FASTCDC_MIN, FASTCDC_MAX]` (last slice may be shorter).
pub fn fastcdc_chunks(data: &[u8]) -> Vec<&[u8]> {
    let gear = gear_table();
    let mut out = Vec::with_capacity(data.len() / FASTCDC_AVG + 1);
    let mut pos = 0;
    while pos < data.len() {
        let len = next_cut(&data[pos..], gear);
        out.push(&data[pos..pos + len]);
        pos += len;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fastcdc_preserves_bytes_and_recovers_after_insertion() {
        let mut buf = vec![0u8; 4 * 1024 * 1024];
        blake3::Hasher::new().update(b"layr-cdc-seed").finalize_xof().fill(&mut buf);
        let c1 = fastcdc_chunks(&buf);
        assert_eq!(c1.concat(), buf);
        assert!(c1[..c1.len() - 1].iter().all(|c| (FASTCDC_MIN..=FASTCDC_MAX).contains(&c.len())));

        // Inserting 137 bytes near the start shifts fixed-size chunks 100%, but FastCDC re-syncs.
        let mut shifted = Vec::with_capacity(buf.len() + 137);
        shifted.extend_from_slice(&buf[..4096]);
        shifted.extend_from_slice(&[0x5Au8; 137]);
        shifted.extend_from_slice(&buf[4096..]);
        let c2 = fastcdc_chunks(&shifted);
        assert_eq!(c2.concat(), shifted);
        let s1: std::collections::HashSet<&[u8]> = c1.iter().copied().collect();
        let reused: usize = c2.iter().filter(|c| s1.contains(*c)).map(|c| c.len()).sum();
        assert!(reused * 100 / shifted.len() >= 60, "expected >=60% chunk reuse, got {}%", reused * 100 / shifted.len());
    }

    #[test]
    fn ingest_cache_uses_fastcdc_and_supports_blob_window_and_checkout() {
        let dir = std::env::temp_dir().join(format!("layr-cdc-pool-{}", rand::random::<u64>()));
        let (src, dst, pool) = (dir.join("src"), dir.join("dst"), crate::ObjectPool::open(dir.join("pool")).unwrap());
        std::fs::create_dir_all(&src).unwrap();
        let mut big = vec![0u8; 2 * 1024 * 1024 + 54321];
        blake3::Hasher::new().update(b"layr-cache-big").finalize_xof().fill(&mut big);
        std::fs::write(src.join("big.bin"), &big).unwrap();
        let (tid, bytes) = pool.ingest_dir_as_cache_tree(&src).unwrap();
        assert_eq!(bytes, big.len() as u64);
        let tree = crate::Tree::decode(&pool.get_blob(&tid).unwrap()).unwrap();
        let fid = tree.entries["big.bin"].object_id.unwrap();
        let m = pool.get_chunk_manifest(&fid).unwrap();
        assert_eq!(m.chunk_lens.len(), m.chunks.len());
        assert!(m.chunks.len() >= 4, "expected variable FastCDC chunks, got {}", m.chunks.len());
        // Verify random-access `blob_window` across chunk boundaries.
        let off = (m.chunk_lens[0] as u64).saturating_sub(17);
        assert_eq!(pool.blob_window(&fid, off, 17).unwrap(), &big[off as usize..off as usize + 17]);
        let off2 = m.chunk_lens[0] as u64 + 13;
        assert_eq!(pool.blob_window(&fid, off2, 64).unwrap(), &big[off2 as usize..off2 as usize + 64]);
        // Verify full checkout restores byte-exact file.
        pool.checkout_cache_tree(&tid, &dst).unwrap();
        assert_eq!(std::fs::read(dst.join("big.bin")).unwrap(), big);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
