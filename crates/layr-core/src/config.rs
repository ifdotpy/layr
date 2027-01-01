use crate::git_remotes;
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use layr_objects::decode_b64_array;
use layr_objects::fsutil::{FileStatKey, lstat_opt, opt_io, write_file_atomic};
use rand::{TryRng, rngs::SysRng};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::str;
use toml::{Table, Value, from_str};
use x25519_dalek::{PublicKey as X25519Public, StaticSecret as X25519Secret};

/// Global machine configuration at `~/.layr/config.toml` (ADR-0002, ADR-0008).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GlobalConfig {
    pub peer: LocalPeerConfig,
    #[serde(default)]
    pub remotes: BTreeMap<String, RemotePolicyConfig>,
    #[serde(default)]
    pub defaults: DefaultsConfig,
    /// Commit author for new commits. The peer name stays the mesh identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<AuthorConfig>,
}

/// `[author]` in `~/.layr/config.toml`: the person shown as author of new commits.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthorConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub email: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocalPeerConfig {
    pub id: String,
    pub name: String,
    pub sign_secret_b64: String,
    pub sign_public_b64: String,
    pub box_secret_b64: String,
    pub box_public_b64: String,
    #[serde(default = "default_email")]
    pub email: String,
}

fn default_email() -> String {
    "peer@layr.local".to_string()
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DefaultsConfig {
    #[serde(default = "default_cache_limit_gb")]
    pub cache_limit_gb: u64,
    #[serde(default = "default_cache_history")]
    pub cache_history: usize,
}

fn default_cache_limit_gb() -> u64 {
    100
}
fn default_cache_history() -> usize {
    3
}

/// Symmetric local policy for any `Remote` (`peer://`, `s3://`, `git://`, `layr://`) (ADR-0008).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemotePolicyConfig {
    pub url: String,
    /// Lower priority = tried first in read-through cascade (e.g. LAN = 10, local S3 = 20, cloud = 100).
    #[serde(default = "default_priority")]
    pub priority: u32,
    #[serde(default)]
    pub caches: CacheSyncPolicy,
    /// Which layers may sync with this remote. For `git://`, strictly `["main"]`.
    #[serde(default = "default_layers")]
    pub layers: Vec<String>,
    #[serde(default)]
    pub peer_id: Option<String>,
    #[serde(default)]
    pub auth_token: Option<String>,
    #[serde(default)]
    pub sync: SyncMode,
}

impl Default for RemotePolicyConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            priority: default_priority(),
            caches: CacheSyncPolicy::default(),
            layers: default_layers(),
            peer_id: None,
            auth_token: None,
            sync: SyncMode::default(),
        }
    }
}

fn default_priority() -> u32 {
    50
}
fn default_layers() -> Vec<String> {
    vec!["main".to_string()]
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SyncMode {
    #[default]
    Manual,
    Continuous,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CacheSyncPolicy {
    Auto,
    #[default]
    OnDemand,
    Never,
}

/// Per-repository declarative configuration checked into `layr.toml`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RepoConfig {
    #[serde(default)]
    pub layers: BTreeMap<String, LayerDecl>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub remotes: BTreeMap<String, RemotePolicyConfig>,
    #[serde(default)]
    pub caches: BTreeMap<String, CacheDecl>,
    #[serde(default)]
    pub checks: BTreeMap<String, CheckDecl>,
    #[serde(default)]
    pub protect: BTreeMap<String, ProtectDecl>,
    /// Git settings for line folders. Read from the project-local `layr.toml` only.
    #[serde(default, skip_serializing_if = "GitDecl::is_empty")]
    pub git: GitDecl,
    #[serde(default, skip_serializing_if = "RebaseDecl::is_empty")]
    pub rebase: RebaseDecl,
    #[serde(default, skip_serializing_if = "ActionCacheDecl::is_empty")]
    pub action_cache: ActionCacheDecl,
    /// Line lifecycle policy. Read from the project-local `layr.toml` only.
    #[serde(default, skip_serializing_if = "LinesDecl::is_empty")]
    pub lines: LinesDecl,
    /// Project-local `[caches.<name>]` tables without `path`. They set only the eviction
    /// limits of a cache that the tracked `layr.toml` declares.
    #[serde(skip)]
    pub cache_limits: BTreeMap<String, CacheLimits>,
}

/// `history` and `limit_gb` for a cache declared elsewhere.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CacheLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_gb: Option<u64>,
}

/// Move `[caches.<name>]` tables without `path` out of `tbl`.
pub fn take_cache_limits(tbl: &mut Table) -> Result<BTreeMap<String, CacheLimits>> {
    let mut out = BTreeMap::new();
    let Some(caches) = tbl.get_mut("caches").and_then(|v| v.as_table_mut()) else { return Ok(out) };
    let partial: Vec<String> =
        caches.iter().filter(|(_, v)| v.as_table().is_some_and(|t| !t.contains_key("path"))).map(|(k, _)| k.clone()).collect();
    for name in partial {
        let value = caches.remove(&name).expect("listed above");
        let limits: CacheLimits =
            value.try_into().with_context(|| format!("[caches.{name}] without `path` may only set `history` and `limit_gb`"))?;
        out.insert(name, limits);
    }
    Ok(out)
}

/// `[action_cache]` in `layr.toml` (project-local or tracked).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActionCacheDecl {
    /// Built-in Clang diagnostic plugins (without `-load`) that are read-only and safe to cache.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clang_plugins: Vec<String>,
    /// Extra exact compiler flag tokens accepted by `layr-cc` and included in the cache key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_flags: Vec<String>,
    /// Local byte cap for `layr-cc` action cache entries in MiB (default 4096; `0` = unlimited).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_mb: Option<u64>,
}

impl ActionCacheDecl {
    pub fn is_empty(&self) -> bool {
        self.clang_plugins.is_empty() && self.allow_flags.is_empty() && self.max_mb.is_none()
    }
}

/// `[lines]` in the project-local `layr.toml`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LinesDecl {
    /// `lines.archive_after_days`: `layr sys sweep` archives native lines with no activity
    /// (commit, changed file, creation) for this many days. Unset means never.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_after_days: Option<u32>,
}

impl LinesDecl {
    pub fn is_empty(&self) -> bool {
        self.archive_after_days.is_none()
    }
}

/// `[rebase]` in `layr.toml`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RebaseDecl {
    /// `rebase.stop_on_conflicts`: `layr git rebase` and `layr land --rebase` stop at the first
    /// step with new conflicts and leave the line unchanged, as `--stop-on-conflicts` does.
    /// Unset or false keeps ADR-0004: conflicts are recorded in the rebased commits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_on_conflicts: Option<bool>,
}

impl RebaseDecl {
    pub fn is_empty(&self) -> bool {
        self.stop_on_conflicts.is_none()
    }
}

/// `[git]` in the project-local `layr.toml`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitDecl {
    /// `git.origin`: the URL of `origin` in every line's `.git/config`. It wins over a git remote
    /// named `origin`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

impl GitDecl {
    pub fn is_empty(&self) -> bool {
        self.origin.is_none()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LayerDecl {
    /// `"public"` (base `main` only), `"git"` (Git-backed stacked access layer, ADR-0009),
    /// `"private"` (client-side AEAD encrypted, ADR-0003), or `"asset"` (E2EE large-asset layer).
    #[serde(default)]
    pub visibility: String,
    /// Glob patterns owned by this layer (e.g. `["internal/**"]` or `[".env*", "secrets/**"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// True when the `paths` key was explicitly written in TOML (distinguishes omitted `paths` from `paths = []`).
    #[serde(skip)]
    pub paths_set: bool,
    /// Dedicated Git remote URL for `visibility = "git"` layers (ADR-0009).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    /// Optional local cache limit in GiB for `visibility = "asset"` layers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cache_gb: Option<u64>,
    /// Enable automatic snapshotting on changes in this layer.
    #[serde(default)]
    pub auto_snap: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CacheDecl {
    /// Directory relative to the workspace root, without `.` components or a trailing slash.
    #[serde(deserialize_with = "workspace_rel")]
    pub path: String,
    /// Opaque relocation adapter identifier.
    #[serde(default = "default_adapter")]
    pub adapter: String,
    /// Keep this many most recently used entries per platform. Unset: no automatic eviction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<usize>,
    /// Keep the entries of this cache under this size. Unset: no automatic eviction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_gb: Option<u64>,
}

/// Spell a declared path one way, so `./a//b/` is `a/b` everywhere. A path that is not
/// workspace-relative stays as written for the mount's validation to reject.
fn workspace_rel<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    let raw = String::deserialize(d)?;
    let parts: Vec<&str> = raw.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    Ok(if raw.starts_with('/') || parts.is_empty() { raw } else { parts.join("/") })
}

fn default_adapter() -> String {
    "none".to_string()
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckDecl {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(default)]
    pub save_caches: bool,
    #[serde(default)]
    pub peer: Option<String>,
    /// Public output files to retain, even after a failed attempt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<String>,
    /// Explicit execution dependencies for result reuse. An empty list means no tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Restrict only metric comparisons. Reuse always keys on the complete environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compare_env: Option<Vec<String>>,
    /// All tracked inputs. Both this list and an explicit tools declaration are needed for reuse.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProtectDecl {
    #[serde(default)]
    pub checks: Vec<String>,
    #[serde(default)]
    pub require_approval: bool,
}

impl LocalPeerConfig {
    pub fn generate(name: &str) -> Self {
        let mut sign_bytes = [0u8; 32];
        let mut box_bytes = [0u8; 32];
        SysRng.try_fill_bytes(&mut sign_bytes).expect("OS CSPRNG");
        SysRng.try_fill_bytes(&mut box_bytes).expect("OS CSPRNG");
        let sign_key = SigningKey::from_bytes(&sign_bytes);
        let sign_pub = sign_key.verifying_key();
        let box_sec = X25519Secret::from(box_bytes);
        let box_pub = X25519Public::from(&box_sec);
        let id = hex::encode(&blake3::hash(sign_pub.as_bytes()).as_bytes()[..12]);
        Self {
            id,
            name: name.to_string(),
            sign_secret_b64: B64.encode(sign_bytes),
            sign_public_b64: B64.encode(sign_pub.as_bytes()),
            box_secret_b64: B64.encode(box_bytes),
            box_public_b64: B64.encode(box_pub.as_bytes()),
            email: format!("{name}@layr.local"),
        }
    }

    pub fn signing_key(&self) -> Result<SigningKey> {
        Ok(SigningKey::from_bytes(&decode_b64_array(&self.sign_secret_b64, "sign secret")?))
    }

    pub fn box_secret_bytes(&self) -> Result<[u8; 32]> {
        decode_b64_array(&self.box_secret_b64, "box secret")
    }

    pub fn box_public_bytes(&self) -> Result<[u8; 32]> {
        decode_b64_array(&self.box_public_b64, "box public")
    }

    pub fn sign_bytes(&self, msg: &[u8]) -> Result<String> {
        let sk = self.signing_key()?;
        let sig: Signature = sk.sign(msg);
        Ok(B64.encode(sig.to_bytes()))
    }
}

pub fn verify_peer_signature(pub_sign_b64: &str, msg: &[u8], sig_b64: &str) -> Result<bool> {
    let vk = VerifyingKey::from_bytes(&decode_b64_array(pub_sign_b64, "pubkey")?)?;
    let sig = Signature::from_bytes(&decode_b64_array(sig_b64, "sig")?);
    Ok(vk.verify(msg, &sig).is_ok())
}

/// Explicit Layr home override from `$LAYR_HOME` or `$LAYR2_HOME`, if non-empty.
pub fn layr_home_env() -> Option<PathBuf> {
    ["LAYR_HOME", "LAYR2_HOME"].into_iter().find_map(|k| env::var(k).ok().filter(|v| !v.trim().is_empty())).map(PathBuf::from)
}

/// Resolve Layr home directory (`$LAYR_HOME`, `$LAYR2_HOME`, or `~/.layr`).
pub fn layr_home() -> PathBuf {
    layr_home_env().unwrap_or_else(|| PathBuf::from(env::var("HOME").unwrap_or_else(|_| "/tmp".to_string())).join(".layr"))
}

impl GlobalConfig {
    pub fn load_or_init(home: &Path) -> Result<Self> {
        fs::create_dir_all(home)?;
        let path = home.join("config.toml");
        if path.is_file() {
            let text = fs::read_to_string(&path)?;
            return from_str(&text).with_context(|| format!("parse {}", path.display()));
        }
        let host = hostname_fallback();
        let cfg = Self {
            peer: LocalPeerConfig::generate(&host),
            remotes: BTreeMap::new(),
            defaults: DefaultsConfig::default(),
            author: None,
        };
        cfg.save(home)?;
        Ok(cfg)
    }

    /// Name and email for new commits. The first value that is set wins:
    /// `LAYR_AUTHOR_NAME` / `LAYR_AUTHOR_EMAIL`, then `[author]` in this file, then the global
    /// Git `user.name` / `user.email`, then the peer name and email.
    pub fn commit_identity(&self) -> (String, String) {
        let cfg = self.author.clone().unwrap_or_default();
        // Both Git values come from one `git config` run, made only if a value is needed.
        let git = std::cell::OnceCell::new();
        let pick = |env_key: &str, cfg_val: &str, git_key: &str, peer_val: &str| -> String {
            let env_val = env::var(env_key).unwrap_or_default();
            if !env_val.trim().is_empty() {
                return env_val.trim().to_string();
            }
            if !cfg_val.trim().is_empty() {
                return cfg_val.trim().to_string();
            }
            if let Some(v) = git.get_or_init(git_global_identity).get(git_key) {
                return v.clone();
            }
            peer_val.to_string()
        };
        (
            pick("LAYR_AUTHOR_NAME", &cfg.name, "user.name", &self.peer.name),
            pick("LAYR_AUTHOR_EMAIL", &cfg.email, "user.email", &self.peer.email),
        )
    }

    pub fn save(&self, home: &Path) -> Result<()> {
        fs::create_dir_all(home)?;
        write_file_atomic(&home.join("config.toml"), toml::to_string_pretty(self)?.as_bytes(), "config", Some(0o600), false)
    }
}

impl RepoConfig {
    pub fn parse(text: &str) -> Result<Self> {
        let raw_tbl: Table = from_str(text)?;
        let mut cfg: Self = from_str(text)?;
        for (name, decl) in &mut cfg.layers {
            decl.paths_set = raw_tbl
                .get("layers")
                .and_then(|v| v.get(name))
                .and_then(|v| v.as_table())
                .is_some_and(|t| t.contains_key("paths"));
            if decl.visibility.trim().is_empty() {
                decl.visibility = if name == "main" {
                    "public".to_string()
                } else if decl.remote.is_some() {
                    "git".to_string()
                } else if decl.max_cache_gb.is_some() {
                    "asset".to_string()
                } else {
                    "private".to_string()
                };
            }
            if name == "main" && decl.visibility != "public" {
                bail!("layer 'main' must have visibility = 'public'");
            }
            if !matches!(decl.visibility.as_str(), "public" | "git" | "private" | "asset") {
                bail!("layer '{name}' has invalid visibility '{}' (expected public, git, private, or asset)", decl.visibility);
            }
        }
        Ok(cfg)
    }

    fn resolve_layr_toml(line_root: &Path) -> Result<Option<PathBuf>> {
        let path = line_root.join("layr.toml");
        let Some(meta) = lstat_opt(&path)? else {
            return Ok(None);
        };
        if meta.is_symlink() {
            let root = fs::canonicalize(line_root)?;
            let resolved = fs::canonicalize(&path).with_context(|| format!("resolve symlink {}", path.display()))?;
            if !resolved.starts_with(&root) || !resolved.is_file() {
                bail!("refusing to load symlink {} outside {}", path.display(), line_root.display());
            }
            Ok(Some(resolved))
        } else if meta.is_file() {
            Ok(Some(path))
        } else {
            bail!("refusing to load non-regular {}", path.display());
        }
    }

    pub fn load(line_root: &Path) -> Result<Self> {
        let Some(target) = Self::resolve_layr_toml(line_root)? else {
            return Ok(Self::default());
        };
        let text = fs::read_to_string(&target)?;
        Self::parse(&text).with_context(|| format!("parse {}", line_root.join("layr.toml").display()))
    }

    /// Parse a project-local `layr.toml`, which may set limits for tracked caches.
    pub fn parse_project_local(text: &str) -> Result<Self> {
        let mut tbl: Table = from_str(text)?;
        let limits = take_cache_limits(&mut tbl)?;
        let mut cfg = Self::parse(&toml::to_string(&tbl)?)?;
        cfg.cache_limits = limits;
        Ok(cfg)
    }

    /// Load merged `[action_cache]` settings from `<project_dir>/layr.toml` and the Git workspace
    /// root's `layr.toml`, cached in-process only when the file's stat key is settled and trusted.
    pub fn load_action_cache(project_dir: &Path, cwd: &Path) -> ActionCacheDecl {
        use std::sync::{Mutex, OnceLock};
        static CACHE: OnceLock<Mutex<HashMap<PathBuf, (FileStatKey, ActionCacheDecl)>>> = OnceLock::new();
        #[derive(Deserialize, Default)]
        struct ActionCacheOnly {
            #[serde(default)]
            action_cache: ActionCacheDecl,
        }
        let read_one = |path: &Path| -> ActionCacheDecl {
            if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
                return ActionCacheDecl::default();
            }
            let Ok(file) = fs::File::open(path) else {
                return ActionCacheDecl::default();
            };
            let now = crate::now_unix();
            let stat = file.metadata().ok().map(|m| FileStatKey::of(&m));
            let trusted = stat.as_ref().is_some_and(|s| s.trusted(&file, now));
            let map = CACHE.get_or_init(Default::default);
            if trusted
                && let Some(s) = &stat
                && let Some((k, v)) = map.lock().unwrap().get(path)
                && k == s
            {
                return v.clone();
            }
            let val = fs::read_to_string(path)
                .ok()
                .and_then(|s| from_str::<ActionCacheOnly>(&s).ok())
                .map(|c| c.action_cache)
                .unwrap_or_default();
            if trusted && let Some(s) = stat {
                map.lock().unwrap().insert(path.to_path_buf(), (s, val.clone()));
            }
            val
        };
        let mut out = ActionCacheDecl::default();
        let merge = |dst: &mut ActionCacheDecl, src: ActionCacheDecl| {
            crate::repo::push_unique(&mut dst.clang_plugins, src.clang_plugins.into_iter().filter(|s| !s.is_empty()));
            crate::repo::push_unique(&mut dst.allow_flags, src.allow_flags.into_iter().filter(|s| !s.is_empty()));
            dst.max_mb = dst.max_mb.or(src.max_mb);
        };
        merge(&mut out, read_one(&project_dir.join("layr.toml")));
        if let Some(line_root) = cwd.ancestors().find(|d| d.join(".git").exists()) {
            merge(&mut out, read_one(&line_root.join("layr.toml")));
        }
        out
    }

    /// Render as a TOML table, with `cache_limits` back under `[caches]`.
    pub fn to_table(&self) -> Result<Table> {
        let mut tbl: Table = from_str(&toml::to_string_pretty(self)?)?;
        if !self.cache_limits.is_empty() {
            let caches = tbl.entry("caches").or_insert_with(|| Value::Table(Table::new()));
            let caches = caches.as_table_mut().context("[caches] is not a table")?;
            for (name, limits) in &self.cache_limits {
                caches.entry(name.clone()).or_insert(Value::try_from(limits)?);
            }
        }
        Ok(tbl)
    }

    pub fn save(&self, line_root: &Path) -> Result<()> {
        let target = Self::resolve_layr_toml(line_root)?.unwrap_or_else(|| line_root.join("layr.toml"));
        fs::write(target, toml::to_string_pretty(&self.to_table()?)?)?;
        Ok(())
    }

    /// Insert or update `[layers.<name>]` in `<line_root>/layr.toml` while preserving unknown
    /// tables (e.g. `[probe.*]`) and existing layer keys, returning `(path, previous_bytes)` for rollback.
    pub fn insert_layer_preserving(line_root: &Path, name: &str, decl: &LayerDecl) -> Result<(PathBuf, Option<Vec<u8>>)> {
        let target = Self::resolve_layr_toml(line_root)?.unwrap_or_else(|| line_root.join("layr.toml"));
        let prev = opt_io(fs::read(&target))?;
        let mut root: Table = match &prev {
            Some(b) => {
                let s = str::from_utf8(b)?;
                Self::parse(s).with_context(|| format!("parse {}", line_root.join("layr.toml").display()))?;
                from_str(s)?
            }
            None => Table::new(),
        };
        let entry = root
            .entry("layers")
            .or_insert_with(|| Value::Table(Table::new()))
            .as_table_mut()
            .context("[layers] in layr.toml is not a table")?
            .entry(name.to_string())
            .or_insert_with(|| Value::Table(Table::new()))
            .as_table_mut()
            .with_context(|| format!("[layers.{name}] in layr.toml is not a table"))?;
        for (k, v) in Value::try_from(decl)?.as_table().into_iter().flatten() {
            if k != "auto_snap" || v.as_bool() == Some(true) {
                entry.insert(k.clone(), v.clone());
            }
        }
        if decl.paths_set && decl.paths.is_empty() {
            entry.insert("paths".into(), Value::Array(vec![]));
        }
        let rendered = toml::to_string_pretty(&root)?;
        Self::parse(&rendered)?;
        write_file_atomic(&target, rendered.as_bytes(), "layr.toml", None, false)?;
        Ok((target, prev))
    }
}

/// Global Git `user.name` and `user.email`, each the last value set as `git config --get`
/// reports it, with empty values left out. Uses a pure-Rust fast path and falls back to `git`
/// on `[include]`/`[includeIf]`, non-UTF-8 files, or backslash escapes.
fn git_global_identity() -> BTreeMap<String, String> {
    if let Some(fast) = try_git_global_identity_fast() {
        return fast;
    }
    let out = crate::git::clean_git_cmd()
        .args(["config", "--global", "-z", "--get-regexp", r"^user\.(name|email)$"])
        .stdin(process::Stdio::null())
        .stderr(process::Stdio::null())
        .output();
    let mut found = BTreeMap::new();
    let Ok(out) = out else { return found };
    if !out.status.success() {
        return found;
    }
    // `-z` prints `<key>\n<value>\0` per entry, in file order: a later entry wins.
    for entry in out.stdout.split(|&b| b == 0) {
        let entry = String::from_utf8_lossy(entry);
        if entry.is_empty() {
            continue;
        }
        // A key set without `=` has no newline and no value.
        let (key, value) = entry.split_once('\n').unwrap_or((&entry, ""));
        let value = value.trim();
        if value.is_empty() {
            found.remove(key);
        } else {
            found.insert(key.to_owned(), value.to_owned());
        }
    }
    found
}

fn try_git_global_identity_fast() -> Option<BTreeMap<String, String>> {
    let Some(path) = git_remotes::git_global_config_file() else {
        return Some(BTreeMap::new());
    };
    let mut found = BTreeMap::new();
    let Some(raw) = opt_io(fs::read_to_string(&path)).ok()? else { return Some(found) };
    let ok = git_remotes::scan_simple_git_config(&raw, |sec, k, raw_v| {
        if sec != "user" || (k != "name" && k != "email") {
            return true;
        }
        let fk = format!("user.{k}");
        let Some(raw_v) = raw_v else {
            found.remove(&fk);
            return true;
        };
        let Some(v) = git_remotes::strip_git_cfg_val(raw_v) else {
            return false;
        };
        if v.is_empty() {
            found.remove(&fk);
        } else {
            found.insert(fk, v);
        }
        true
    });
    ok.then_some(found)
}

fn hostname_fallback() -> String {
    if let Ok(h) = env::var("HOSTNAME")
        && !h.trim().is_empty()
    {
        return h;
    }
    #[cfg(unix)]
    {
        let mut buf = [0u8; 128];
        // SAFETY: gethostname writes NUL-terminated ASCII into buf.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
        if rc == 0
            && let Some((head, _)) = buf.split_once(|&b| b == 0)
            && let Ok(s) = str::from_utf8(head)
            && !s.is_empty()
        {
            return s.split('.').next().unwrap_or(s).to_string();
        }
    }
    "workstation".to_string()
}

#[cfg(test)]
mod preserving_edit_tests {
    use super::*;

    #[test]
    fn insert_layer_preserving_keeps_unknown_tables_and_known_sections() {
        let dir = env::temp_dir().join(format!("layr-cfg-preserve-{}-{}", process::id(), uuid::Uuid::now_v7().simple()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("layr.toml"), "[checks.fast]\ncommand = \"true\"\n\n[probe.surface]\ncmd = \"python3 probe.py\"\n")
            .unwrap();
        let decl = LayerDecl { visibility: "private".into(), paths: vec!["secrets/**".into()], ..Default::default() };
        let (path, prev) = RepoConfig::insert_layer_preserving(&dir, "sec", &decl).unwrap();
        assert!(prev.is_some());
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("[probe.surface]"), "unknown [probe.*] table must survive:\n{raw}");
        assert!(raw.contains("python3 probe.py"), "unknown table values must survive:\n{raw}");
        let parsed = RepoConfig::load(&dir).unwrap();
        assert!(parsed.checks.contains_key("fast"));
        assert_eq!(parsed.layers["sec"].paths, vec!["secrets/**"]);

        // Updating an existing [layers.<name>] preserves unset remote, auto_snap, and extra keys.
        fs::write(
            dir.join("layr.toml"),
            "[layers.gitl]\nvisibility = \"git\"\nremote = \"git@example.com:org/gitl.git\"\nauto_snap = true\nowner = \"team-a\"\n",
        )
        .unwrap();
        let upd = LayerDecl { visibility: "git".into(), paths: vec!["gitl/**".into()], ..Default::default() };
        let (path2, _) = RepoConfig::insert_layer_preserving(&dir, "gitl", &upd).unwrap();
        let raw2 = fs::read_to_string(&path2).unwrap();
        assert!(raw2.contains("owner = \"team-a\""), "extra layer key must survive:\n{raw2}");
        let parsed2 = RepoConfig::load(&dir).unwrap();
        assert_eq!(parsed2.layers["gitl"].remote.as_deref(), Some("git@example.com:org/gitl.git"));
        assert!(parsed2.layers["gitl"].auto_snap);
        assert_eq!(parsed2.layers["gitl"].paths, vec!["gitl/**"]);
        let _ = fs::remove_dir_all(&dir);
    }
}
