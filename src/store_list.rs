//! `layr store list [--json]`: the stores of this user on this machine (docs/commands.md, "Find the stores").
//!
//! A program that does not run in the person's shell (Layr.app opened from Finder, a launchd job) has no
//! LAYR_ROOT and finds only the default store. This command finds the stores from LAYR_ROOT, the default
//! store, and LAYR_ROOT in the service jobs of layr: launchd agents on macOS, systemd units on Linux. It never
//! opens a store: an open writes to it.

use anyhow::Result;
use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(Serialize)]
struct Found {
    path: String,
    /// The store of this process: LAYR_ROOT, else the default store.
    current: bool,
    /// The folder is a layr store (a marker or the layout of one).
    store: bool,
    /// The number of project folders; null when the folder is not a store.
    projects: Option<usize>,
    /// A `layr daemon` job serves the store.
    daemon: bool,
    /// Where the store was found: `LAYR_ROOT`, `default`, `launchd <label>` or `systemd <unit>`.
    sources: Vec<String>,
}

pub(crate) fn run(json: bool) -> Result<i32> {
    let current = resolve(&crate::store::default_root());
    let mut found: Vec<Found> = Vec::new();
    let mut add = |path: &Path, source: String, daemon: bool| {
        let path = resolve(path);
        let i = match found.iter().position(|f| f.path == path.to_string_lossy()) {
            Some(i) => i,
            None => {
                let store = crate::store_version::is_store(&path).unwrap_or(false);
                found.push(Found {
                    path: path.to_string_lossy().into_owned(),
                    current: path == current,
                    store,
                    projects: store.then(|| projects(&path)),
                    daemon: false,
                    sources: Vec::new(),
                });
                found.len() - 1
            }
        };
        found[i].daemon |= daemon;
        found[i].sources.push(source);
    };
    if let Some(root) = std::env::var_os("LAYR_ROOT").filter(|r| !r.is_empty()) {
        add(Path::new(&root), "LAYR_ROOT".into(), false);
    }
    add(&crate::store::builtin_root(), "default".into(), false);
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        for job in jobs(Path::new(&home)) {
            add(&job.root, job.source, job.daemon);
        }
    }
    found.sort_by(|a, b| (!a.current, !a.daemon, &a.path).cmp(&(!b.current, !b.daemon, &b.path)));
    if json {
        println!("{}", serde_json::to_string(&found)?);
        return Ok(0);
    }
    for f in &found {
        let what = match f.projects {
            Some(1) => "1 project".to_string(),
            Some(n) => format!("{n} projects"),
            None => "not a store".to_string(),
        };
        let mark = if f.current { "*" } else { " " };
        let daemon = if f.daemon { ", daemon" } else { "" };
        println!("{mark} {}\t{what}{daemon}\t({})", f.path, f.sources.join(", "));
    }
    Ok(0)
}

fn resolve(path: &Path) -> PathBuf {
    crate::store::resolve_root(path).unwrap_or_else(|_| path.to_path_buf())
}

fn projects(root: &Path) -> usize {
    std::fs::read_dir(root.join("projects"))
        .map(|entries| entries.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).count())
        .unwrap_or(0)
}

/// The command runs `layr daemon`, also inside a `sh -c` string: `exec "$HOME/.local/bin/layr" daemon >>log`.
fn runs_daemon(args: &[String]) -> bool {
    let words: Vec<&str> =
        args.iter().flat_map(|a| a.split_whitespace()).map(|w| w.trim_matches(|c| c == '"' || c == '\'')).collect();
    words.windows(2).any(|w| (w[0] == "layr" || w[0].ends_with("/layr")) && w[1] == "daemon")
}

struct Job {
    root: PathBuf,
    source: String,
    daemon: bool,
}

/// The launchd agents in ~/Library/LaunchAgents that set LAYR_ROOT.
#[cfg(target_os = "macos")]
fn jobs(home: &Path) -> Vec<Job> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(home.join("Library/LaunchAgents"))
        .map(|entries| entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "plist")).collect())
        .unwrap_or_default();
    files.sort();
    files
        .iter()
        .filter_map(|path| {
            let text = plist_xml(path)?;
            let root = plist_env(&text, "LAYR_ROOT")?;
            let label =
                plist_value(&text, "Label").unwrap_or_else(|| path.file_stem().unwrap_or_default().to_string_lossy().into());
            let daemon = runs_daemon(&plist_args(&text));
            Some(Job { root: PathBuf::from(root), source: format!("launchd {label}"), daemon })
        })
        .collect()
}

/// The XML text of a plist; a binary plist goes through plutil.
#[cfg(target_os = "macos")]
fn plist_xml(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    if !bytes.starts_with(b"bplist") {
        return String::from_utf8(bytes).ok();
    }
    let out = std::process::Command::new("/usr/bin/plutil").args(["-convert", "xml1", "-o", "-"]).arg(path).output().ok()?;
    out.status.success().then(|| String::from_utf8(out.stdout).ok()).flatten()
}

/// The `<string>` after `<key>{key}</key>`.
#[cfg(target_os = "macos")]
fn plist_value(text: &str, key: &str) -> Option<String> {
    let (_, after) = text.split_once(&format!("<key>{key}</key>"))?;
    let after = after.trim_start().strip_prefix("<string>")?;
    after.split_once("</string>").map(|(v, _)| unescape(v))
}

#[cfg(target_os = "macos")]
fn plist_env(text: &str, name: &str) -> Option<String> {
    let (_, env) = text.split_once("<key>EnvironmentVariables</key>")?;
    let env = env.split("</dict>").next()?;
    plist_value(env, name).filter(|v| !v.is_empty())
}

#[cfg(target_os = "macos")]
fn plist_args(text: &str) -> Vec<String> {
    let Some((_, args)) = text.split_once("<key>ProgramArguments</key>") else { return Vec::new() };
    args.split("</array>")
        .next()
        .unwrap_or("")
        .split("<string>")
        .skip(1)
        .filter_map(|s| s.split_once("</string>").map(|(v, _)| unescape(v)))
        .collect()
}

#[cfg(target_os = "macos")]
fn unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

/// The systemd units (the user's and the system's) that set LAYR_ROOT.
#[cfg(not(target_os = "macos"))]
fn jobs(home: &Path) -> Vec<Job> {
    let mut files: Vec<PathBuf> = Vec::new();
    for dir in [home.join(".config/systemd/user"), PathBuf::from("/etc/systemd/system")] {
        if let Ok(entries) = std::fs::read_dir(dir) {
            files.extend(entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "service")));
        }
    }
    files.sort();
    files
        .iter()
        .filter_map(|path| {
            let text = std::fs::read_to_string(path).ok()?;
            let root = text.lines().filter_map(|l| l.trim().strip_prefix("Environment=")).find_map(unit_env)?;
            let exec: Vec<String> = text.lines().filter_map(|l| l.trim().strip_prefix("ExecStart=")).map(String::from).collect();
            let daemon = runs_daemon(&exec);
            let unit = path.file_name().unwrap_or_default().to_string_lossy();
            Some(Job { root: PathBuf::from(root), source: format!("systemd {unit}"), daemon })
        })
        .collect()
}

/// LAYR_ROOT in the value of an `Environment=` line: `LAYR_ROOT=/x "OTHER=y"` or `"LAYR_ROOT=/a b"`.
#[cfg(not(target_os = "macos"))]
fn unit_env(value: &str) -> Option<String> {
    let mut rest = value.trim();
    while !rest.is_empty() {
        let (word, tail) = match rest.strip_prefix('"') {
            Some(quoted) => quoted.split_once('"').unwrap_or((quoted, "")),
            None => rest.split_once(char::is_whitespace).unwrap_or((rest, "")),
        };
        if let Some(root) = word.strip_prefix("LAYR_ROOT=").filter(|r| !r.is_empty()) {
            return Some(root.to_string());
        }
        rest = tail.trim_start();
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn runs_daemon_finds_the_daemon_in_a_shell_string() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(super::runs_daemon(&args(&["/Users/a/.local/bin/layr", "daemon"])));
        assert!(super::runs_daemon(&args(&["/bin/sh", "-c", "exec \"$HOME/.local/bin/layr\" daemon >>log 2>&1"])));
        assert!(!super::runs_daemon(&args(&["/bin/bash", "on-change.sh", "layr", "cloud", "60"])));
        assert!(!super::runs_daemon(&args(&["/usr/bin/layr-desk", "daemon"])));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn unit_env_reads_plain_and_quoted_values() {
        assert_eq!(super::unit_env("LAYR_ROOT=/srv/layr").as_deref(), Some("/srv/layr"));
        assert_eq!(super::unit_env("A=1 \"LAYR_ROOT=/a b\" C=2").as_deref(), Some("/a b"));
        assert_eq!(super::unit_env("LAYR_ROOTS=/x"), None);
        assert_eq!(super::unit_env("LAYR_ROOT="), None);
    }
}
