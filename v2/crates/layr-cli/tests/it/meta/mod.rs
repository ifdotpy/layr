pub const PILLARS: &[&str] = &["caches", "fs", "network", "surface", "vcs", "workflows"];

pub fn manifest_dir() -> std::path::PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")))
}

mod hygiene;
mod readme_sync;
