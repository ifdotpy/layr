#![no_main]

use layr_core::{RepoConfig, git, git_remotes, normalize_repo_path};
use layr_net::RemoteTransport;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else { return };
    let _ = RepoConfig::parse(s);
    let _ = RepoConfig::parse_project_local(s);
    if let Ok(norm) = normalize_repo_path(s) {
        assert!(!norm.is_empty());
        assert!(!norm.starts_with('/'));
        assert!(!norm.split('/').any(|seg| seg == ".." || seg == "." || seg.is_empty()));
    }
    if git::validate_strict_git_ref_name(s).is_ok() {
        assert!(git::validate_git_ref_name(s).is_ok());
    }
    let parsed_git = RemoteTransport::parse(s).map(|t| t.is_git()).unwrap_or(false);
    if git_remotes::is_git_remote_url(s) {
        assert!(parsed_git);
    }
});
