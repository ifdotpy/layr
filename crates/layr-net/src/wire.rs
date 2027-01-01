//! Layr v2.2 wire framing: `LBP1` (Kinds 1–3), `LID1` binary ID lists, bitmasks, and zstd bodies.

use crate::protocol::ObjectsHasRequest;
use anyhow::{Context, Result, anyhow, bail, ensure};
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Response, StatusCode, header};
use http_body_util::Full;
use layr_objects::{
    ChunkManifest, DecodedBlobFrame, GitObjKind, GitOid, MAX_BLOB_FRAME_RAW_LEN, ObjectId, ObjectPool,
    decode_and_verify_blob_frame, encode_blob_frame, zstd_compress, zstd_decompress_bounded,
};
use std::{borrow::Cow, collections::HashMap};

pub const HEADER_PROTO: &str = "x-layr-proto";
pub const PROTO_VERSION: &str = "2.2";
pub const BATCH_MAGIC: &[u8; 4] = b"LBP1";
pub const IDS_MAGIC: &[u8; 4] = b"LID1";
pub const IDS_MAGIC_V2: &[u8; 4] = b"LID2";
pub const BATCH_MEDIA_TYPE: &str = "application/vnd.layr.batch-v2";
pub const IDS_MEDIA_TYPE: &str = "application/vnd.layr.ids-v2";
pub const BATCH_KIND_BLOB: u8 = 1;
pub const BATCH_KIND_GIT: u8 = 2;
pub const BATCH_KIND_GIT_RAW: u8 = 3;
pub const MAX_NETWORK_FRAME_RAW_LEN: u64 = MAX_BLOB_FRAME_RAW_LEN;
pub const MAX_REQUEST_BODY_BYTES: usize = 128 << 20;
pub const MAX_META_BODY_BYTES: usize = 1 << 30;
pub const MAX_SINGLE_GIT_BODY_BYTES: usize = 1 << 30;
pub const MAX_PUSH_BODY_BYTES: usize = 256 << 20;
pub const MAX_PAIR_BODY_BYTES: usize = 64 << 10;
pub const MAX_HAS_IDS: usize = 65_536;
pub const MAX_BATCH_GET_IDS: usize = 4_096;
pub const MAX_BATCH_GET_BYTES: usize = 48 << 20;
pub const MAX_BATCH_GET_GIT_RAW_BYTES: usize = 16 << 20;

const GIT_KINDS: [GitObjKind; 4] = [GitObjKind::Commit, GitObjKind::Tree, GitObjKind::Blob, GitObjKind::Tag];

pub type BatchFrame = (u8, String, Vec<u8>);

fn u32_be(b: &[u8], i: usize) -> Result<usize> {
    Ok(u32::from_be_bytes(b.get(i..i + 4).context("truncated u32")?.try_into()?) as usize)
}

pub fn encode_batch_frames(items: &[BatchFrame]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + items.iter().map(|(_, id, d)| 6 + id.len() + d.len()).sum::<usize>());
    out.extend_from_slice(BATCH_MAGIC);
    out.extend_from_slice(&(items.len() as u32).to_be_bytes());
    for (k, id, d) in items {
        out.extend_from_slice(&[*k, id.len() as u8]);
        out.extend_from_slice(id.as_bytes());
        out.extend_from_slice(&(d.len() as u32).to_be_bytes());
        out.extend_from_slice(d);
    }
    out
}

pub fn decode_batch_frames(bytes: &[u8]) -> Result<Vec<BatchFrame>> {
    ensure!(bytes.get(..4) == Some(BATCH_MAGIC), "invalid LBP1 magic");
    let count = u32_be(bytes, 4)?;
    ensure!(count <= MAX_BATCH_GET_IDS, "too many LBP1 items ({count})");
    let (mut pos, mut out) = (8usize, Vec::with_capacity(count));
    for _ in 0..count {
        let [kind, id_len]: [u8; 2] = bytes.get(pos..pos + 2).context("truncated LBP1")?.try_into()?;
        pos += 2;
        let id = std::str::from_utf8(bytes.get(pos..pos + id_len as usize).context("truncated LBP1 id")?)?.into();
        pos += id_len as usize;
        let len = u32_be(bytes, pos)?;
        pos += 4;
        out.push((kind, id, bytes.get(pos..pos + len).context("truncated LBP1 payload")?.to_vec()));
        pos += len;
    }
    ensure!(pos == bytes.len(), "trailing LBP1 bytes");
    Ok(out)
}

pub fn validate_raw_blob_frame(frame: &[u8]) -> Result<()> {
    ensure!(frame.len() >= 12 && matches!(&frame[..4], b"RAW1" | b"CHK1"), "invalid blob frame header");
    ensure!(u64::from_le_bytes(frame[4..12].try_into()?) <= MAX_NETWORK_FRAME_RAW_LEN, "blob raw_len exceeds limit");
    Ok(())
}

pub fn encode_lid1(blobs: &[ObjectId], git: &[GitOid]) -> Vec<u8> {
    let v2 = git.iter().any(|o| o.byte_len() != 20);
    let git_len: usize = if v2 { git.iter().map(|o| 1 + o.byte_len()).sum() } else { git.len() * 20 };
    let mut out = Vec::with_capacity(12 + blobs.len() * 32 + git_len);
    out.extend_from_slice(if v2 { IDS_MAGIC_V2 } else { IDS_MAGIC });
    out.extend_from_slice(&(blobs.len() as u32).to_be_bytes());
    out.extend_from_slice(&(git.len() as u32).to_be_bytes());
    for id in blobs {
        out.extend_from_slice(&id.0);
    }
    for o in git {
        if v2 {
            out.push(o.byte_len() as u8);
        }
        out.extend_from_slice(o.as_bytes());
    }
    out
}

pub fn decode_lid1(bytes: &[u8], max_ids: usize) -> Result<(Vec<ObjectId>, Vec<GitOid>)> {
    let v2 = match bytes.get(..4) {
        Some(m) if m == IDS_MAGIC => false,
        Some(m) if m == IDS_MAGIC_V2 => true,
        _ => bail!("invalid LID1 magic"),
    };
    let (n_blobs, n_git) = (u32_be(bytes, 4)?, u32_be(bytes, 8)?);
    ensure!(n_blobs.saturating_add(n_git) <= max_ids, "LID1 exceeds {max_ids} ids");
    let end = 12 + n_blobs * 32;
    ensure!(bytes.len() >= end, "LID1 length mismatch");
    let blobs = bytes[12..end].as_chunks::<32>().0.iter().copied().map(ObjectId).collect();
    if !v2 {
        ensure!(bytes.len() == end + n_git * 20, "LID1 length mismatch");
        return Ok((blobs, bytes[end..].as_chunks::<20>().0.iter().copied().map(GitOid::Sha1).collect()));
    }
    let (mut pos, mut git) = (end, Vec::with_capacity(n_git));
    for _ in 0..n_git {
        let len = *bytes.get(pos).context("truncated LID2")? as usize;
        git.push(GitOid::from_slice(bytes.get(pos + 1..pos + 1 + len).context("truncated LID2")?)?);
        pos += 1 + len;
    }
    ensure!(pos == bytes.len(), "LID2 trailing bytes");
    Ok((blobs, git))
}

pub fn parse_ids_request(headers: &HeaderMap, body: &[u8], max_ids: usize) -> Result<(bool, Vec<ObjectId>, Vec<GitOid>)> {
    let raw = maybe_decompress_body(headers, body, MAX_REQUEST_BODY_BYTES)?;
    if has_header_token(headers, header::CONTENT_TYPE, IDS_MEDIA_TYPE) {
        let (blobs, git) = decode_lid1(&raw, max_ids)?;
        return Ok((true, blobs, git));
    }
    let req: ObjectsHasRequest = serde_json::from_slice(&raw).context("invalid ObjectsHasRequest JSON")?;
    if req.blobs.len().saturating_add(req.git.len()) > max_ids {
        bail!("JSON ID list exceeds {max_ids} ids");
    }
    Ok((
        false,
        req.blobs.iter().filter_map(|s| ObjectId::from_hex(s).ok()).collect(),
        req.git.iter().filter_map(|s| GitOid::from_hex(s).ok()).collect(),
    ))
}

pub fn encode_bitmask(bits: &[bool]) -> Vec<u8> {
    let mut out = vec![0u8; bits.len().div_ceil(8)];
    for (i, &b) in bits.iter().enumerate() {
        out[i / 8] |= u8::from(b) << (i % 8);
    }
    out
}

pub fn decode_bitmask(bytes: &[u8], count: usize) -> Result<Vec<bool>> {
    if bytes.len() != count.div_ceil(8) {
        bail!("bitmask length mismatch");
    }
    Ok((0..count).map(|i| (bytes[i / 8] & (1u8 << (i % 8))) != 0).collect())
}

pub fn encode_git_raw(kind: GitObjKind, body: &[u8]) -> Vec<u8> {
    [&[GIT_KINDS.iter().position(|&k| k == kind).unwrap() as u8 + 1][..], body].concat()
}

pub fn decode_git_raw(data: &[u8]) -> Result<(GitObjKind, &[u8])> {
    let (&tag, body) = data.split_first().context("empty kind-3 git")?;
    Ok((*GIT_KINDS.get(tag.wrapping_sub(1) as usize).ok_or_else(|| anyhow!("bad kind-3 tag {tag}"))?, body))
}

pub fn has_header_token(headers: &HeaderMap, name: header::HeaderName, needle: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.split(',').any(|p| p.split(';').next().is_some_and(|t| t.trim().eq_ignore_ascii_case(needle))))
}

pub fn maybe_decompress_body<'a>(headers: &HeaderMap, body: &'a [u8], max_len: usize) -> Result<Cow<'a, [u8]>> {
    if has_header_token(headers, header::CONTENT_ENCODING, "zstd") {
        Ok(Cow::Owned(zstd_decompress_bounded(body, max_len)?))
    } else {
        Ok(Cow::Borrowed(body))
    }
}

pub fn maybe_compress_request(body: Vec<u8>, allow_zstd: bool) -> (Vec<u8>, bool) {
    if allow_zstd
        && body.len() >= 256
        && let Ok(compressed) = zstd_compress(&body)
        && compressed.len() < body.len()
    {
        return (compressed, true);
    }
    (body, false)
}

pub fn reply_maybe_zstd(
    status: StatusCode,
    content_type: &'static str,
    body: Vec<u8>,
    req_headers: &HeaderMap,
    allow_zstd: bool,
) -> Response<Full<Bytes>> {
    let (wire, zstd) = maybe_compress_request(body, allow_zstd && has_header_token(req_headers, header::ACCEPT_ENCODING, "zstd"));
    let mut resp = Response::new(Full::new(Bytes::from(wire)));
    *resp.status_mut() = status;
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if zstd {
        resp.headers_mut().insert(header::CONTENT_ENCODING, HeaderValue::from_static("zstd"));
    }
    resp
}

pub fn read_action_bundle(pool: &ObjectPool, oid: &ObjectId) -> Result<Vec<u8>> {
    let ids = std::iter::once(*oid).chain(pool.chunk_manifest_ids(oid)?.into_iter().flatten());
    let items: Vec<_> = ids.map(|id| Ok((BATCH_KIND_BLOB, id.to_hex(), pool.get_blob_raw_frame(&id)?))).collect::<Result<_>>()?;
    Ok(encode_batch_frames(&items))
}

pub fn encode_action_bundle(oid: &ObjectId, payload: &[u8]) -> Result<Vec<u8>> {
    const CHUNK: usize = 1 << 20;
    if payload.len() <= CHUNK {
        return Ok(encode_batch_frames(&[(BATCH_KIND_BLOB, oid.to_hex(), encode_blob_frame(b"RAW1", payload)?)]));
    }
    let (mut chunks, mut items) = (vec![], vec![(BATCH_KIND_BLOB, oid.to_hex(), vec![])]);
    for part in payload.chunks(CHUNK) {
        let cid = ObjectId::hash_tagged(b"RAW1", part);
        chunks.push(cid);
        let mut frame = encode_blob_frame(b"RAW1", part)?;
        if frame.capacity() > frame.len().saturating_mul(2) {
            frame.shrink_to_fit();
        }
        items.push((BATCH_KIND_BLOB, cid.to_hex(), frame));
    }
    let m = ChunkManifest { total_len: payload.len() as u64, chunks, chunk_lens: vec![] };
    items[0].2 = encode_blob_frame(b"CHK1", &serde_json::to_vec(&m)?)?;
    Ok(encode_batch_frames(&items))
}

pub fn parse_action_bundle(oid: &ObjectId, raw: &[u8], assemble: bool) -> Result<(u64, Vec<u8>, Vec<(ObjectId, Vec<u8>)>)> {
    let parsed: Vec<_> = decode_batch_frames(raw)?
        .into_iter()
        .map(|(k, h, d)| {
            ensure!(k == BATCH_KIND_BLOB, "action bundle requires blobs");
            validate_raw_blob_frame(&d)?;
            Ok((ObjectId::from_hex(&h)?, d))
        })
        .collect::<Result<_>>()?;
    let root = parsed.iter().find(|(id, _)| id == oid).context("action bundle missing root")?;
    let (len, assembled) = match decode_and_verify_blob_frame(oid, &root.1)? {
        DecodedBlobFrame::Raw(b) => (b.len() as u64, if assemble { b } else { vec![] }),
        DecodedBlobFrame::Chunked(m) => {
            let max = MAX_REQUEST_BODY_BYTES as u64;
            ensure!(m.total_len <= max, "action bundle exceeds size limit");
            let map: HashMap<_, _> = parsed.iter().map(|(id, d)| (*id, d.as_slice())).collect();
            let mut decoded = HashMap::new();
            let mut out = if assemble { Vec::with_capacity((m.total_len as usize).min(4 << 20)) } else { vec![] };
            let mut sum = 0u64;
            for c in &m.chunks {
                if !decoded.contains_key(c) {
                    let DecodedBlobFrame::Raw(p) = decode_and_verify_blob_frame(c, map.get(c).context("missing action chunk")?)?
                    else {
                        bail!("nested chunk {c}");
                    };
                    decoded.insert(*c, (p.len() as u64, if assemble { p } else { vec![] }));
                }
                let (clen, bytes) = &decoded[c];
                sum = sum.saturating_add(*clen);
                ensure!(sum <= max, "action bundle exceeds size limit");
                if assemble {
                    out.extend_from_slice(bytes);
                }
            }
            ensure!(sum == m.total_len, "action bundle length mismatch: manifest={}, actual={sum}", m.total_len);
            (sum, out)
        }
    };
    Ok((len, assembled, parsed))
}

pub fn decode_action_bundle(oid: &ObjectId, raw: &[u8]) -> Result<Vec<u8>> {
    Ok(parse_action_bundle(oid, raw, true)?.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lid2_roundtrip_and_bounds_checks() {
        let b1 = ObjectId::hash_bytes(b"blob-1");
        let g1 = GitOid::Sha1([0x11; 20]);
        let g256 = GitOid::Sha256([0x22; 32]);

        // Pure SHA-1 stays on LID1.
        let enc1 = encode_lid1(&[b1], &[g1]);
        assert_eq!(&enc1[..4], IDS_MAGIC);
        assert_eq!(decode_lid1(&enc1, 16).unwrap(), (vec![b1], vec![g1]));

        // Any SHA-256 OID upgrades to LID2 and round-trips mixed/SHA-256 lists.
        let enc2 = encode_lid1(&[b1], &[g256, g1]);
        assert_eq!(&enc2[..4], IDS_MAGIC_V2);
        assert_eq!(decode_lid1(&enc2, 16).unwrap(), (vec![b1], vec![g256, g1]));

        // Bounds: max_ids, truncated payload, trailing byte, invalid OID byte length.
        assert!(decode_lid1(&enc2, 2).is_err(), "must enforce max_ids");
        assert!(decode_lid1(&enc2[..enc2.len() - 1], 16).is_err(), "must reject truncated LID2");
        let mut trailing = enc2.clone();
        trailing.push(0);
        assert!(decode_lid1(&trailing, 16).is_err(), "must reject trailing bytes");
        let mut bad_len = Vec::new();
        bad_len.extend_from_slice(IDS_MAGIC_V2);
        bad_len.extend_from_slice(&0u32.to_be_bytes());
        bad_len.extend_from_slice(&1u32.to_be_bytes());
        bad_len.push(19); // invalid Git OID length (neither 20 nor 32)
        bad_len.extend_from_slice(&[0xaa; 19]);
        assert!(decode_lid1(&bad_len, 16).is_err(), "must reject invalid OID byte length");
    }

    #[test]
    fn parse_action_bundle_rejects_amplification_and_reuses_unique_chunks() {
        let chunk = vec![0x42u8; 1 << 20];
        let cid = ObjectId::hash_tagged(b"RAW1", &chunk);
        let cframe = encode_blob_frame(b"RAW1", &chunk).unwrap();
        // Repeat the same 1 MiB chunk 200 times (> MAX_REQUEST_BODY_BYTES = 128 MiB) -> must fail.
        let bomb = ChunkManifest { total_len: 200 * (1 << 20), chunks: vec![cid; 200], chunk_lens: vec![] };
        let bjson = serde_json::to_vec(&bomb).unwrap();
        let root_id = ObjectId::hash_tagged(b"CHK1", &bjson);
        let rframe = encode_blob_frame(b"CHK1", &bjson).unwrap();
        let wire =
            encode_batch_frames(&[(BATCH_KIND_BLOB, root_id.to_hex(), rframe), (BATCH_KIND_BLOB, cid.to_hex(), cframe.clone())]);
        assert!(parse_action_bundle(&root_id, &wire, false).is_err());

        // Lie about total_len (claim 1 MiB while referencing 200 MiB of chunks) -> must also fail.
        let liar = ChunkManifest { total_len: 1 << 20, chunks: vec![cid; 200], chunk_lens: vec![] };
        let ljson = serde_json::to_vec(&liar).unwrap();
        let liar_id = ObjectId::hash_tagged(b"CHK1", &ljson);
        let lframe = encode_blob_frame(b"CHK1", &ljson).unwrap();
        let liar_wire =
            encode_batch_frames(&[(BATCH_KIND_BLOB, liar_id.to_hex(), lframe), (BATCH_KIND_BLOB, cid.to_hex(), cframe)]);
        assert!(parse_action_bundle(&liar_id, &liar_wire, false).is_err());
    }
}
