//! SQLite owns line membership and layer heads. The journal owns edits, checkpoints
//! and managed links. Persist only the mount properties that neither records.
use super::*;

const FILE: &str = "mount.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MountMetadata {
    key: String,
    mount_inode: u64,
    baseline_mtime: i64,
    use_uring: bool,
    // Required fields: a partial or old record must never grant additional writes.
    read_only: bool,
    allow_write: Vec<String>,
    deny_write: Vec<String>,
}

fn read_metadata(state: &Path) -> Result<MountMetadata> {
    let path = state.join(FILE);
    if !path.symlink_metadata().context("missing mount metadata, cannot determine write policy")?.is_file() {
        bail!("invalid mount metadata");
    }
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

pub(super) fn save_baseline(vfs: &LineVfs) -> Result<()> {
    let mut metadata = read_metadata(vfs.state_dir())?;
    metadata.baseline_mtime = vfs.baseline_mtime();
    write_file_atomic(&vfs.state_dir().join(FILE), &serde_json::to_vec(&metadata)?)
}

pub(super) fn mount(
    host: &VfsHostState,
    key: String,
    vfs: Arc<LineVfs>,
    config: FuseMountConfig,
    recovery_inode: Option<u64>,
) -> Result<()> {
    let point = &config.mount_point;
    let inode = empty_mount_inode(point)?;
    if let Some(expected) = recovery_inode {
        if inode != expected {
            bail!("mount directory has been replaced: {}", point.display());
        }
    } else if point.parent().is_some_and(|p| p.ends_with("lines")) {
        let WritePolicy { read_only, allow_write, deny_write } = vfs.write_policy();
        let metadata = MountMetadata {
            key: key.clone(),
            mount_inode: inode,
            baseline_mtime: vfs.baseline_mtime(),
            use_uring: config.use_uring,
            read_only,
            allow_write,
            deny_write,
        };
        write_file_atomic(&vfs.state_dir().join(FILE), &serde_json::to_vec(&metadata)?)?;
    }
    host.hub.mount_line(key, vfs, config)
}

fn empty_mount_inode(point: &Path) -> Result<u64> {
    let meta = point.symlink_metadata()?;
    if !meta.is_dir() {
        bail!("not a directory or is a symlink: {}", point.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != point.parent().context("missing parent")?.metadata()?.dev() {
            bail!("already mounted: {}", point.display());
        }
    }
    if fs::read_dir(point)?.next().is_some() {
        bail!("refusing to mount over nonempty directory {}", point.display());
    }
    #[cfg(unix)]
    return Ok(std::os::unix::fs::MetadataExt::ino(&meta));
    #[cfg(not(unix))]
    Ok(0)
}

#[cfg(target_os = "linux")]
pub(crate) fn detach_dead_mount(point: &Path, key: &str) -> Result<()> {
    // A killed FUSE server leaves a disconnected kernel mount (ENOTCONN). Canonicalize
    // through the parent when `point` itself fails with ENOTCONN, then detach each
    // disconnected `layr:<key>` connection stacked at `canonical` (aliases first, primary last).
    // Scoping by `(canonical, top.dev)` ensures we never touch another `LAYR_HOME` that uses
    // the same `<project>/<line>` key, while alias-first detach keeps `canonical` present on
    // partial failure so retries and the core mount guard always see surviving aliases.
    // Always canonicalize the parent and join the leaf name without following a leaf symlink
    // (works both when `point` returns ENOTCONN and if `lines/<name>` was swapped for a symlink).
    let parent = point.parent().context("missing mount parent")?;
    let name = point.file_name().context("missing mount name")?;
    let canonical = fs::canonicalize(parent)?.join(name);
    for _ in 0..8 {
        let rows = layr_objects::mountinfo::read().context("read /proc/self/mountinfo")?;
        let Some(top) = rows.iter().rfind(|r| r.mount_point == canonical) else {
            return Ok(());
        };
        if !top.is_layr_source(key) {
            bail!("refusing to replace existing mount {}", canonical.display());
        }
        layr_vfs_fuse::detach_dead_layr_mounts(&canonical, top.dev, key)
            .with_context(|| format!("could not unmount disconnected line {}", canonical.display()))?;
    }
    bail!("too many stacked mounts at {}", canonical.display())
}

fn recovery_metadata(root: &Path, storage: &str, key: &str, strict_journal: bool) -> Result<(PathBuf, MountMetadata)> {
    if !storage.strip_prefix('-').is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())) {
        bail!("missing or invalid FUSE storage identifier");
    }
    let state = root.join(storage);
    let journal = state.join("journal.bin");
    if !state.symlink_metadata()?.is_dir()
        || !journal.symlink_metadata()?.is_file()
        || !state.join("epochs").symlink_metadata()?.is_dir()
    {
        bail!("invalid FUSE state directory or journal");
    }
    let meta = read_metadata(&state)?;
    if meta.key != key {
        bail!("mount metadata belongs to a different line");
    }
    // LineVfs::open would initialize an empty or corrupt journal. Destructive close recovery
    // validates every frame (`read_complete_ops`) so a truncated tail is never silently dropped.
    let valid = if strict_journal {
        !layr_vfs_core::MetadataJournal::read_complete_ops(&journal)?.is_empty()
    } else {
        layr_vfs_core::MetadataJournal::has_records(&journal)?
    };
    if !valid {
        bail!("no valid records in the FUSE journal");
    }
    Ok((state, meta))
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Recovery {
    Startup,
    Unknown,
    Unmounted,
    Historical,
    RestartRisk,
}

/// The errors in host.json are a startup snapshot. Inspect only those lines,
/// without opening a writable Repo or replaying a mounted line's journal.
pub fn status<'a>(home: &Path, st: &'a HostStateFile, mounted: &[String], complete: bool) -> BTreeMap<&'a str, Recovery> {
    use Recovery::*;
    use rusqlite::OptionalExtension;

    let mut projects = BTreeMap::new();
    let mut classify = |key: &'a str| {
        let Some((project, name)) = key.split_once('/') else { return Startup };
        let live = mounted.iter().any(|k| k == key);
        if (!live && !complete) || Repo::validate_open_project_name(project).is_err() {
            return Unknown;
        }
        let dir = home.join("projects").join(project);
        let db = projects.entry(project).or_insert_with(|| {
            // A read-only WAL connection could otherwise create the missing shared-memory file.
            if dir.join("meta.sqlite-wal").exists() && !dir.join("meta.sqlite-shm").exists() {
                return None;
            }
            layr_core::ProjectDb::open_probe(&dir.join("meta.sqlite"))
        });
        let Some(db) = db else { return Unknown };
        let row = db
            .query_row("SELECT storage_id FROM lines WHERE name=?1 AND mount_kind='fuse' AND is_attached=0", [name], |r| {
                r.get::<_, Option<String>>(0)
            })
            .optional();
        match row {
            Err(_) => Unknown,
            Ok(None) => Historical,
            Ok(Some(_)) if !live => Unmounted,
            Ok(Some(id)) => {
                let root = dir.join("vfs-state");
                if root.symlink_metadata().is_ok_and(|m| m.is_dir())
                    && recovery_metadata(&root, &id.unwrap_or_default(), key, false).is_ok()
                {
                    Historical
                } else {
                    RestartRisk
                }
            }
        }
    };
    st.recovery_errors.keys().map(|k| (k.as_str(), classify(k))).collect()
}

pub(super) fn recover_line(host: &VfsHostState, repo: &Repo, name: &str, strict_journal: bool) -> Result<()> {
    Repo::validate_line_name(name)?;
    let _lock = repo.try_lock_line_workspace(name)?;
    let Some(line) = repo.get_line(name)? else {
        return Ok(());
    };
    if line.mount_kind != "fuse" || line.is_attached {
        return Ok(());
    }
    let key = hub_key(&repo.project, name);
    if host.hub.get_line(&key).is_some() {
        return Ok(());
    }
    let root = repo.validated_project_subdir("vfs-state").context("invalid vfs-state directory")?;
    let (state, meta) = recovery_metadata(&root, line.storage_key(), &key, strict_journal)?;
    let point = repo.validated_project_subdir("lines").context("invalid lines directory")?.join(name);
    #[cfg(target_os = "linux")]
    detach_dead_mount(&point, &key)?;
    if empty_mount_inode(&point)? != meta.mount_inode {
        bail!("mount directory has been replaced: {}", point.display());
    }
    let request = MountLineRequest {
        project: repo.project.clone(),
        line_name: name.to_owned(),
        mount_point: point.to_string_lossy().into_owned(),
        state_dir: state.to_string_lossy().into_owned(),
        baseline_mtime: meta.baseline_mtime,
        use_uring: meta.use_uring,
        layer_heads: line.layer_heads,
        managed_links: BTreeMap::new(),
        write_policy: WritePolicy { read_only: meta.read_only, allow_write: meta.allow_write, deny_write: meta.deny_write },
    };
    mount_line_blocking(host, request, Some(meta.mount_inode))
}

pub fn recover(host: &VfsHostState) -> BTreeMap<String, String> {
    let mut errors = BTreeMap::new();
    let fuse_active = host.vfs_backend.starts_with("linux-fuse3");
    let projects = match Repo::list_projects(&host.home) {
        Ok(projects) => projects,
        Err(e) => {
            if fuse_active {
                errors.insert("projects".to_owned(), format!("{e:#}"));
            }
            return errors;
        }
    };
    for project in projects {
        let lines = Repo::open(&host.home, &project).and_then(|repo| Ok((repo.list_lines()?, repo)));
        match lines {
            Ok((lines, repo)) => {
                for line in lines {
                    // Pre-storage-id FUSE lines have no mount.json and cannot be remounted;
                    // `layr close --force` retires them without polluting `recovery_errors`.
                    if line.mount_kind == "fuse"
                        && !line.is_attached
                        && line.storage_id.is_some()
                        && host.hub.get_line(&hub_key(&project, &line.name)).is_none()
                    {
                        if !fuse_active {
                            let state_dir = repo
                                .validated_project_subdir("vfs-state")
                                .unwrap_or_else(|| repo.project_dir.join("vfs-state"))
                                .join(line.storage_key());
                            #[cfg(target_os = "linux")]
                            let (why, action) = if !layr_vfs_fuse::fuse_direct_io_mmap_available() {
                                ("Linux >= 6.6 with FUSE direct-I/O mmap is required", "upgrade kernel or downgrade Layr")
                            } else {
                                (
                                    "FUSE3 is unavailable on this host (check /dev/fuse and fusermount3)",
                                    "restore FUSE3 access or inspect upper files",
                                )
                            };
                            #[cfg(not(target_os = "linux"))]
                            let (why, action) = ("FUSE3 is unavailable on this host", "inspect upper files");
                            errors.insert(
                                hub_key(&project, &line.name),
                                format!(
                                    "stranded FUSE line (host backend is '{}'; {why}): {action} to preserve uncommitted work (state at {}, upper files under {}/epochs)",
                                    host.vfs_backend, state_dir.display(), state_dir.display(),
                                ),
                            );
                        } else if let Err(e) = recover_line(host, &repo, &line.name, false) {
                            errors.insert(hub_key(&project, &line.name), format!("{e:#}"));
                        }
                    }
                }
            }
            Err(e) => {
                if fuse_active {
                    errors.insert(project, format!("{e:#}"));
                }
            }
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stranded_fuse_line_reports_real_vfs_state_path_when_backend_is_materialized() {
        let dir = std::env::temp_dir().join(format!("layr-rec-stranded-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let repo = Repo::init(&home, "demo").unwrap();
        let sid = "-0123456789abcdef0123456789abcdef";
        repo.db
            .write(|tx| {
                tx.execute("UPDATE lines SET mount_kind='fuse', storage_id=?1 WHERE name='main'", rusqlite::params![sid])?;
                Ok(())
            })
            .unwrap();
        let mut host = VfsHostState::new(home.clone());
        host.vfs_backend = "materialized".to_owned();
        let errs = recover(&host);
        let msg = errs.get("demo/main").expect("stranded FUSE line must be reported");
        let expected_state = repo.project_dir.join("vfs-state").join(sid);
        assert!(msg.contains(&expected_state.display().to_string()), "expected state path in: {msg}");
        assert!(msg.contains("/epochs"), "expected epochs hint in: {msg}");
        let _ = fs::remove_dir_all(&dir);
    }
}
