//! Generates `pub mod net_op` directly from `crates/layr-cli/tests/it/costs_net/<group>/<op>.rs`.
//!
//! Because `NetOp::from_ssot` is private to `layr_objects::cost`, production code cannot
//! construct any network operation tag whose contract file does not exist in `costs_net/`.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn valid_ident(seg: &str) -> bool {
    !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn collect_ops(root: &Path) -> BTreeMap<String, Vec<String>> {
    println!("cargo:rerun-if-changed={}", root.display());
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let entries = fs::read_dir(root).unwrap_or_else(|e| panic!("read {}: {e}", root.display()));
    for entry in entries {
        let entry = entry.expect("read_dir entry");
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let group = entry.file_name().to_string_lossy().into_owned();
        assert!(valid_ident(&group), "invalid costs_net group directory `{group}`");
        println!("cargo:rerun-if-changed={}", path.display());
        let mut ops = Vec::new();
        for sub in fs::read_dir(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display())) {
            let sub = sub.expect("read_dir sub");
            let sp = sub.path();
            if !sp.is_file() || sp.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let stem = sp.file_stem().unwrap().to_string_lossy().into_owned();
            if stem == "mod" {
                continue;
            }
            assert!(valid_ident(&stem), "invalid costs_net contract file `{group}/{stem}.rs`");
            ops.push(stem);
        }
        ops.sort();
        if !ops.is_empty() {
            groups.insert(group, ops);
        }
    }
    groups
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let costs_net_dir = manifest_dir.join("../layr-cli/tests/it/costs_net");
    assert!(costs_net_dir.is_dir(), "costs_net SSOT directory missing at {}", costs_net_dir.display());
    let groups = collect_ops(&costs_net_dir);
    assert!(!groups.is_empty(), "costs_net SSOT directory has no contract files");

    let mut code = String::from(
        "/// Compile-time SSOT network operation tags generated from `tests/it/costs_net/<group>/<op>.rs`.\npub mod net_op {\n    use super::NetOp;\n",
    );
    let mut all_refs = Vec::new();
    for (group, ops) in &groups {
        code.push_str(&format!("    pub mod {group} {{\n        use super::NetOp;\n"));
        for op in ops {
            let const_name = op.to_ascii_uppercase();
            code.push_str(&format!("        pub const {const_name}: NetOp = NetOp::from_ssot(\"{group}/{op}\");\n"));
            all_refs.push(format!("{group}::{const_name}"));
        }
        code.push_str("    }\n");
    }
    code.push_str("    pub const ALL: &[NetOp] = &[\n");
    for r in &all_refs {
        code.push_str(&format!("        {r},\n"));
    }
    code.push_str("    ];\n}\n");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    fs::write(out_dir.join("net_ops.rs"), code).expect("write net_ops.rs");
}
