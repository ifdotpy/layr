#![no_main]

use layr_cache::CacheOriginMeta;
use layr_objects::fsutil::{normalize_rel_path, parse_query, parse_query_form, percent_encode};
use libfuzzer_sys::fuzz_target;
use std::path::Path;

fuzz_target!(|data: &[u8]| {
    let _ = serde_json::from_slice::<CacheOriginMeta>(data);
    let Ok(s) = std::str::from_utf8(data) else { return };
    for allow_pop in [false, true] {
        if let Some(norm) = normalize_rel_path(Path::new(s), allow_pop) {
            assert!(!norm.is_empty());
            assert!(!norm.starts_with('/'));
            assert!(!norm.contains('\0'));
            assert!(!norm.split('/').any(|c| c == ".." || c == "."));
        }
    }
    let _ = parse_query(s);
    let _ = parse_query_form(s);
    let enc = percent_encode(s);
    assert!(enc.is_ascii());
    if !s.is_empty() {
        let round = parse_query(&format!("k={enc}"));
        assert_eq!(round.get("k").map(String::as_str), Some(s));
    }
});
