//! Layr v2.2 wire framing: `LBP1` (Kinds 1–3), `LID1` binary ID lists, bitmasks, and zstd bodies.

use crate::protocol::ObjectsHasRequest;
use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Response, StatusCode, header};
use http_body_util::Full;
use layr_objects::{
    ChunkManifest, DecodedBlobFrame, GitObjKind, GitOid, MAX_BLOB_FRAME_RAW_LEN, ObjectId, ObjectPool,
    decode_and_verify_blob_frame, encode_blob_frame, zstd_compress, zstd_decompress_bounded,
};
use std::borrow::Cow;
use std::collections::HashMap;

pub const HEADER_PROTO: &str = "x-layr-proto";
pub const PROTO_VERSION: &str = "2.2";
pub const BATCH_MAGIC: &[u8; 4] = b"LBP1";
pub const IDS_MAGIC: &[u8; 4] = b"LID1";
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

pub fn decode_batch_frames(b: &[u8]) -> Result<Vec<BatchFrame>> {
    if b.get(..4) != Some(BATCH_MAGIC) {
        bail!("invalid LBP1 magic");
    }
    let count = u32_be(b, 4)?;
    if count > MAX_BATCH_GET_IDS {
        bail!("too many LBP1 items ({count})");
    }
    let (mut p, mut out) = (8usize, Vec::with_capacity(count));
    for _ in 0..count {
        let (&k, &il) = (b.get(p).context("truncated LBP1")?, b.get(p + 1).context("truncated LBP1")?);
        let id = std::str::from_utf8(b.get(p + 2..p + 2 + il as usize).context("truncated LBP1 id")?)?.into();
        p += 2 + il as usize;
        let len = u32_be(b, p)?;
        p += 4;
        out.push((k, id, b.get(p..p + len).context("truncated LBP1 payload")?.to_vec()));
        p += len;
    }
    if p != b.len() {
        bail!("trailing LBP1 bytes");
    }
    Ok(out)
}

pub fn validate_raw_blob_frame(f: &[u8]) -> Result<()> {
    if f.len() < 12 || !matches!(&f[..4], b"RAW1" | b"CHK1") {
        bail!("invalid blob frame header");
    }
    if u64::from_le_bytes(f[4..12].try_into()?) > MAX_NETWORK_FRAME_RAW_LEN {
        bail!("blob raw_len exceeds limit");
    }
    Ok(())
}

pub fn encode_lid1(blobs: &[ObjectId], git: &[GitOid]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + blobs.len() * 32 + git.len() * 20);
    out.extend_from_slice(IDS_MAGIC);
    out.extend_from_slice(&(blobs.len() as u32).to_be_bytes());
    out.extend_from_slice(&(git.len() as u32).to_be_bytes());
    for id in blobs {
        out.extend_from_slice(&id.0);
    }
    for o in git {
        out.extend_from_slice(&o.0);
    }
    out
}

pub fn decode_lid1(b: &[u8], max_ids: usize) -> Result<(Vec<ObjectId>, Vec<GitOid>)> {
    if b.get(..4) != Some(IDS_MAGIC) {
        bail!("invalid LID1 magic");
    }
    let (nb, ng) = (u32_be(b, 4)?, u32_be(b, 8)?);
    if nb.saturating_add(ng) > max_ids {
        bail!("LID1 exceeds {max_ids} ids");
    }
    let end = 12 + nb * 32;
    if b.len() != end + ng * 20 {
        bail!("LID1 length mismatch");
    }
    Ok((
        b[12..end].as_chunks::<32>().0.iter().copied().map(ObjectId).collect(),
        b[end..].as_chunks::<20>().0.iter().copied().map(GitOid).collect(),
    ))
}

pub fn parse_ids_request(h: &HeaderMap, body: &[u8], max_ids: usize) -> Result<(bool, Vec<ObjectId>, Vec<GitOid>)> {
    let raw = maybe_decompress_body(h, body, MAX_REQUEST_BODY_BYTES)?;
    if has_header_token(h, header::CONTENT_TYPE, IDS_MEDIA_TYPE) {
        let (b, g) = decode_lid1(&raw, max_ids)?;
        return Ok((true, b, g));
    }
    let r: ObjectsHasRequest = serde_json::from_slice(&raw).context("invalid ObjectsHasRequest JSON")?;
    if r.blobs.len().saturating_add(r.git.len()) > max_ids {
        bail!("JSON ID list exceeds {max_ids} ids");
    }
    Ok((
        false,
        r.blobs.iter().filter_map(|s| ObjectId::from_hex(s).ok()).collect(),
        r.git.iter().filter_map(|s| GitOid::from_hex(s).ok()).collect(),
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

pub fn has_header_token(h: &HeaderMap, name: header::HeaderName, needle: &str) -> bool {
    h.get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.split(',').any(|p| p.split(';').next().is_some_and(|t| t.trim().eq_ignore_ascii_case(needle))))
}

pub fn maybe_decompress_body<'a>(h: &HeaderMap, body: &'a [u8], max_len: usize) -> Result<Cow<'a, [u8]>> {
    if has_header_token(h, header::CONTENT_ENCODING, "zstd") {
        Ok(Cow::Owned(zstd_decompress_bounded(body, max_len)?))
    } else {
        Ok(Cow::Borrowed(body))
    }
}

pub fn maybe_compress_request(body: Vec<u8>, allow: bool) -> (Vec<u8>, bool) {
    if allow
        && body.len() >= 256
        && let Ok(z) = zstd_compress(&body)
        && z.len() < body.len()
    {
        return (z, true);
    }
    (body, false)
}

pub fn reply_maybe_zstd(
    status: StatusCode,
    ct: &'static str,
    body: Vec<u8>,
    req_h: &HeaderMap,
    allow: bool,
) -> Response<Full<Bytes>> {
    let (wire, z) = maybe_compress_request(body, allow && has_header_token(req_h, header::ACCEPT_ENCODING, "zstd"));
    let mut r = Response::new(Full::new(Bytes::from(wire)));
    *r.status_mut() = status;
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
    if z {
        r.headers_mut().insert(header::CONTENT_ENCODING, HeaderValue::from_static("zstd"));
    }
    r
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
    let (mut chunks, mut items) = (Vec::new(), vec![(BATCH_KIND_BLOB, oid.to_hex(), Vec::new())]);
    for part in payload.chunks(CHUNK) {
        let cid = ObjectId::hash_tagged(b"RAW1", part);
        chunks.push(cid);
        items.push((BATCH_KIND_BLOB, cid.to_hex(), encode_blob_frame(b"RAW1", part)?));
    }
    let m = ChunkManifest { total_len: payload.len() as u64, chunks, chunk_lens: Vec::new() };
    items[0].2 = encode_blob_frame(b"CHK1", &serde_json::to_vec(&m)?)?;
    Ok(encode_batch_frames(&items))
}

pub fn parse_action_bundle(oid: &ObjectId, raw: &[u8]) -> Result<(u64, DecodedBlobFrame, Vec<(ObjectId, Vec<u8>)>)> {
    let parsed: Vec<_> = decode_batch_frames(raw)?
        .into_iter()
        .map(|(k, h, d)| {
            if k != BATCH_KIND_BLOB {
                bail!("action bundle requires blobs");
            }
            validate_raw_blob_frame(&d)?;
            Ok((ObjectId::from_hex(&h)?, d))
        })
        .collect::<Result<_>>()?;
    let root = parsed.iter().find(|(id, _)| id == oid).context("action bundle missing root")?;
    let dec = decode_and_verify_blob_frame(oid, &root.1)?;
    let len = match &dec {
        DecodedBlobFrame::Raw(b) => b.len() as u64,
        DecodedBlobFrame::Chunked(m) => {
            let map: HashMap<_, _> = parsed.iter().map(|(id, d)| (*id, d.as_slice())).collect();
            let mut sum = 0u64;
            for c in &m.chunks {
                let DecodedBlobFrame::Raw(p) = decode_and_verify_blob_frame(c, map.get(c).context("missing action chunk")?)?
                else {
                    bail!("nested chunk {c}");
                };
                sum = sum.saturating_add(p.len() as u64);
            }
            if sum != m.total_len {
                bail!("action bundle length mismatch: manifest={}, actual={sum}", m.total_len);
            }
            sum
        }
    };
    Ok((len, dec, parsed))
}

pub fn decode_action_bundle(oid: &ObjectId, raw: &[u8]) -> Result<Vec<u8>> {
    let (_, dec, parsed) = parse_action_bundle(oid, raw)?;
    let DecodedBlobFrame::Chunked(m) = dec else {
        let DecodedBlobFrame::Raw(b) = dec else { unreachable!() };
        return Ok(b);
    };
    let map: HashMap<_, _> = parsed.into_iter().collect();
    let mut out = Vec::with_capacity((m.total_len as usize).min(4 << 20));
    for c in &m.chunks {
        let DecodedBlobFrame::Raw(p) = decode_and_verify_blob_frame(c, map.get(c).context("missing action chunk")?)? else {
            bail!("nested chunk {c}");
        };
        out.extend_from_slice(&p);
    }
    Ok(out)
}
