#![no_main]

use http::{HeaderMap, HeaderValue};
use layr_net::wire::{IDS_MEDIA_TYPE, decode_batch_frames, decode_bitmask, parse_ids_request, validate_raw_blob_frame};
use layr_objects::{ObjectId, Tree, decode_and_verify_blob_frame, encode_blob_frame};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = Tree::decode(data);
    let _ = decode_batch_frames(data);
    let _ = validate_raw_blob_frame(data);
    let fake_id = ObjectId::hash_bytes(data);
    let _ = decode_and_verify_blob_frame(&fake_id, data);
    for magic in [b"RAW1", b"CHK1"] {
        if let Ok(frame) = encode_blob_frame(magic, data) {
            let _ = decode_and_verify_blob_frame(&ObjectId::hash_tagged(magic, data), &frame);
        }
    }
    if let Some((&count, rest)) = data.split_first() {
        let _ = decode_bitmask(rest, usize::from(count));
    }
    let mut headers = HeaderMap::new();
    let _ = parse_ids_request(&headers, data, 1024);
    headers.insert(http::header::CONTENT_TYPE, HeaderValue::from_static(IDS_MEDIA_TYPE));
    let _ = parse_ids_request(&headers, data, 1024);
});
