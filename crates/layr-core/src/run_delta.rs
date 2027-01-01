//! A comparison is two frozen *contents* at one HEAD. A probe must never
//! reconstruct either side from the (possibly edited) working directory.
use crate::{
    Repo,
    repo::{Entries, WorkTree},
};
use anyhow::{Context, Result, bail};
use layr_objects::GitOid;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

pub struct RunDelta<'r> {
    repo: &'r Repo,
    base: WorkTree,
    work: WorkTree,
    head: Arc<Entries>,
    before: Arc<Entries>,
    after: Arc<Entries>,
    runs: OnceLock<Option<PathBuf>>,
    paths: Vec<String>,
    local_config: Vec<u8>,
}

fn changes(a: &Entries, b: &Entries) -> Vec<String> {
    let mut paths: Vec<_> = a.iter().filter(|(p, leaf)| b.get(*p) != Some(*leaf)).map(|(p, _)| p.clone()).collect();
    paths.extend(b.keys().filter(|p| !a.contains_key(*p)).cloned());
    paths.sort_unstable();
    paths
}

impl<'r> RunDelta<'r> {
    pub fn capture(repo: &'r Repo, line: &str, against: &str, no_private: bool) -> Result<Self> {
        let resolve = |rev| repo.resolve_single_rev(Some(line), "main", rev)?.context("unknown revision");
        let head_oid = resolve("@")?;
        let mut work = repo.capture_work_tree(line, &head_oid)?;
        if no_private {
            work.layer_heads.retain(|name, _| name == "main");
        } else if work.layer_heads.len() != 1 {
            bail!("comparison requires --no-private on layered lines");
        }
        let base_oid = if matches!(against, "HEAD" | "@") { head_oid.clone() } else { resolve(against)? };
        let commit = repo.get_commit(&base_oid)?.context("missing comparison base")?;
        let at_head = base_oid == head_oid;
        if commit.has_conflicts || !at_head && repo.get_commit(&head_oid)?.context("missing HEAD")?.has_conflicts {
            bail!("resolve conflicts before comparing");
        }
        let mut base = repo.pin_run_input(commit.tree_id, BTreeMap::from([("main".into(), base_oid)]))?;
        let read = |tree: &str| repo.read_git_tree_entries(&GitOid::from_hex(tree)?).map(Arc::new);
        let before = read(&base.tree_id)?;
        let head = if at_head { before.clone() } else { Arc::new(repo.read_commit_git_entries(&head_oid)?) };
        let after = if base.tree_id == work.tree_id { before.clone() } else { read(&work.tree_id)? };
        for entries in [&before, &after] {
            if entries.get("layr.toml") != head.get("layr.toml") {
                bail!("comparison requires the same saved layr.toml on both sides");
            }
        }
        let paths = changes(&before, &after);
        if !at_head {
            base.dirty_paths = changes(&head, &before);
        }
        let local_config = serde_json::to_vec(&repo.load_project_local_config()?)?;
        Ok(Self { repo, base, work, head, before, after, paths, local_config, runs: OnceLock::new() })
    }

    pub fn verify_config(&self) -> Result<()> {
        if self.local_config != serde_json::to_vec(&self.repo.load_project_local_config()?)? {
            bail!("input_changed: local configuration changed during comparison");
        }
        Ok(())
    }

    pub fn matches_work(&self, line: &str) -> Result<bool> {
        self.repo.matches_work_tree(line, &self.work.tree_id, &self.work.layer_heads)
    }

    pub fn paths(&self) -> &[String] {
        &self.paths
    }

    // The run directory has been deleted, but its parent can still be resolved
    // through symlinks such as /var -> /private/var on macOS.
    pub fn relative<'p>(&self, reported: &'p str, run: &str) -> Option<&'p Path> {
        let path = Path::new(reported);
        let path = if path.is_absolute() {
            let runs = self.repo.project_dir.join("runs");
            path.strip_prefix(runs.join(run)).ok().or_else(|| {
                let root = self
                    .runs
                    .get_or_init(|| runs.canonicalize().ok().map(|p| layr_objects::fsutil::strip_win_verbatim(&p).into_owned()))
                    .as_ref()?;
                path.strip_prefix(root.join(run)).ok()
            })?
        } else {
            path.strip_prefix(".").unwrap_or(path)
        };
        (!path.as_os_str().is_empty() && path.components().all(|c| matches!(c, Component::Normal(_)))).then_some(path)
    }

    /// Iterate over names in one of the pinned snapshots.
    pub fn files(&self, current: bool) -> impl Iterator<Item = &str> {
        (if current { &self.after } else { &self.before }).keys().map(String::as_str)
    }

    pub fn contains(&self, current: bool, path: &str) -> bool {
        (if current { &self.after } else { &self.before }).contains_key(path)
    }

    /// Identical blob bytes, independent of executable mode.
    pub fn same_content(&self, path: &str) -> bool {
        matches!((self.before.get(path), self.after.get(path)), (Some(a), Some(b)) if a.oid == b.oid && matches!(a.mode, 0o100644 | 0o100755) && matches!(b.mode, 0o100644 | 0o100755))
    }

    /// Does a selected addition require a deletion that was left out?
    pub fn can_mix(&self, selected: &[String]) -> bool {
        let selected: BTreeSet<_> = selected.iter().map(String::as_str).collect();
        for path in &selected {
            if !self.after.contains_key(*path) {
                continue;
            }
            if path.match_indices('/').any(|(i, _)| self.before.contains_key(&path[..i]) && !selected.contains(&path[..i])) {
                return false;
            }
            let prefix = format!("{path}/");
            if self
                .before
                .range(prefix.clone()..)
                .take_while(|(p, _)| p.starts_with(&prefix))
                .any(|(p, _)| !selected.contains(p.as_str()))
            {
                return false;
            }
        }
        true
    }

    /// Read a regular file from the pinned tree, never from the live line.
    pub fn content(&self, current: bool, path: &str) -> Result<Option<Vec<u8>>> {
        let entries = if current { &self.after } else { &self.before };
        let Some(entry) = entries.get(path) else { return Ok(None) };
        if !matches!(entry.mode, 0o100644 | 0o100755) {
            return Ok(None);
        }
        Ok(Some(self.repo.read_blob_bytes(&entry.oid)?))
    }

    /// Exact committed revision of the base, or of a work file known to match HEAD.
    pub fn revision(&self, current: bool, path: &str) -> Option<&str> {
        if current && self.head.get(path) != self.after.get(path) {
            return None;
        }
        let tree = if current { &self.work } else { &self.base };
        tree.layer_heads.get("main").map(String::as_str)
    }

    /// Partial content edits require two regular files with identical permissions.
    pub fn can_edit(&self, path: &str) -> bool {
        matches!((self.before.get(path), self.after.get(path)),
            (Some(old), Some(new)) if old.mode == new.mode && matches!(old.mode, 0o100644 | 0o100755))
    }

    /// The Git tree writer rejects mixtures of a file and its descendants.
    pub fn input(&self, selected: &[String]) -> Result<WorkTree> {
        self.input_with(selected, &BTreeMap::new())
    }

    /// Replace the contents of selected regular files while retaining the frozen file modes.
    pub fn input_with(&self, selected: &[String], contents: &BTreeMap<String, Vec<u8>>) -> Result<WorkTree> {
        let mut edits: BTreeMap<_, _> = selected.iter().map(|p| (p, self.after.get(p).cloned())).collect();
        let _barrier = self.repo.pool.lock_gc_shared()?;
        for (path, bytes) in contents {
            if !self.can_edit(path) || path == "layr.toml" {
                bail!("invalid partial edit for '{path}'");
            }
            let entry = edits.get_mut(path).and_then(Option::as_mut).context("missing edit target")?;
            entry.oid = self.repo.pool.put_git_object_with(self.repo.git_hash_algo(), layr_objects::GitObjKind::Blob, bytes)?;
        }
        let id = if edits.is_empty() {
            self.base.tree_id.clone()
        } else if contents.is_empty() && selected == self.paths {
            self.work.tree_id.clone()
        } else {
            let unchanged = self.before.iter().filter(|(p, _)| !edits.contains_key(p));
            let changed = edits.iter().filter_map(|(&p, v)| Some((p, v.as_ref()?)));
            self.repo.write_git_tree_from_entries(unchanged.chain(changed))?.to_hex()
        };
        // Probes start at HEAD, even when comparing against another revision.
        // Only the union of HEAD..base and the selection can differ from HEAD.
        let mut old = Entries::new();
        let mut new = Entries::new();
        let mut dirty = vec![];
        for p in self.base.dirty_paths.iter().chain(selected).collect::<BTreeSet<_>>() {
            let a = self.head.get(p);
            let b = edits.get(p).map_or_else(|| self.before.get(p), Option::as_ref);
            if a != b {
                dirty.push(p.clone());
                if let Some(leaf) = a {
                    old.insert(p.clone(), leaf.clone());
                }
                if let Some(leaf) = b {
                    new.insert(p.clone(), leaf.clone());
                }
            }
        }
        let mut tree = self.repo.pin_tree(id, self.work.layer_heads.clone(), dirty)?;
        tree.edits = Some((old, new));
        Ok(tree)
    }
}
