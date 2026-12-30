use anyhow::Result;
use std::fs;

use crate::support::RepoFixture;

/// A Layr Cloud remote URL scoped to another project (`.../v2/p/<other>`) fails before any request and names the fix.
#[test]
fn cloud_remote_scoped_to_another_project_fails_before_any_request() -> Result<()> {
    let fx = RepoFixture::init("net-cloud-scope", "app");
    fs::write(fx.main.join("a.txt"), "a\n")?;
    fx.layr(&fx.main, ["snap", "-m", "feat: a"]).ok()?;

    // Port 1 refuses connections, so a scope error proves the check runs before any network I/O.
    fx.layr(&fx.main, ["trust", "remote", "add", "cloud", "layr://127.0.0.1:1/v2/p/other", "--local"]).ok()?;
    for args in [&["push", "cloud"][..], &["pull", "cloud"][..], &["fetch", "cloud"][..]] {
        let out = fx.layr(&fx.main, args.iter().copied()).fails()?;
        assert!(
            out.stderr.contains("remote 'cloud'")
                && out.stderr.contains("serves Layr Cloud project 'other'")
                && out.stderr.contains("this project is 'app'")
                && out.stderr.contains("layr trust remote add --local cloud http://127.0.0.1:1/v2/p/app"),
            "args={args:?} stderr={}",
            out.stderr
        );
    }

    // A URL scoped to this project passes the check and reaches the network.
    fx.layr(&fx.main, ["trust", "remote", "add", "cloud", "layr://127.0.0.1:1/v2/p/app", "--local"]).ok()?;
    let out = fx.layr(&fx.main, ["push", "cloud"]).fails()?;
    assert!(!out.stderr.contains("serves Layr Cloud project"), "stderr={}", out.stderr);
    Ok(())
}
