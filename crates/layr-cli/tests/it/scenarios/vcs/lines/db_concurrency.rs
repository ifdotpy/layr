//! Commands running at the same time on sibling lines of one project never fail with
//! "database is locked" and never lose or hide a commit: each process shares one SQLite
//! connection across its own calls, and no call carries a snapshot into the next.

use std::collections::BTreeSet;
use std::fs;

use crate::support::RepoFixture;

/// Parallel `snap`, `status` and radar queries on four lines: every snap lands, each line's
/// history has every commit, and the radar sees every line that committed the shared file.
#[test]
fn parallel_snap_status_and_radar_never_lock_or_lose_commits() {
    const ROUNDS: usize = 4;
    let fx = RepoFixture::init("parallel-lines", "demo");
    fs::write(fx.main.join("shared.txt"), "base\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "base"]).ok().unwrap();
    let lines: Vec<String> = (0..4).map(|i| format!("w{i}")).collect();
    for line in &lines {
        fx.layr(&fx.main, ["fork", line.as_str()]).ok().unwrap();
    }
    std::thread::scope(|s| {
        for line in &lines {
            let (fx, dir) = (&fx, fx.line(line));
            s.spawn(move || {
                for round in 0..ROUNDS {
                    fs::write(dir.join("shared.txt"), format!("{line} {round}\n")).unwrap();
                    fx.layr(&dir, ["snap", "-m", &format!("{line} {round}")]).ok().unwrap();
                    fx.layr(&dir, ["status"]).ok().unwrap();
                }
            });
        }
        s.spawn(|| {
            for _ in 0..2 * ROUNDS {
                fx.layr(&fx.main, ["--json", "status", "shared.txt"]).ok().unwrap();
            }
        });
    });
    for line in &lines {
        let out = fx.layr(&fx.line(line), ["--json", "log"]).ok().unwrap();
        let log: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
        let messages: BTreeSet<&str> = log.as_array().unwrap().iter().filter_map(|c| c["message"].as_str()).collect();
        for round in 0..ROUNDS {
            assert!(messages.contains(format!("{line} {round}").as_str()), "line {line} lost round {round}: {messages:?}");
        }
    }
    let out = fx.layr(&fx.main, ["--json", "status", "shared.txt"]).ok().unwrap();
    let who: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let seen: BTreeSet<&str> = who["matches"].as_array().unwrap().iter().filter_map(|m| m["line"].as_str()).collect();
    assert_eq!(seen, lines.iter().map(String::as_str).collect(), "radar after parallel snaps: {who}");
}
