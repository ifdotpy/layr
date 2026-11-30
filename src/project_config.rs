//! Recorded project configuration updates, including hidden overlay routing.

use crate::ctx::Ctx;
use crate::errors::{error, Kind as ErrorKind};

use crate::repo::Repo;
use crate::store::Project;
use anyhow::Result;

pub fn set_config(locked: &crate::store::LockedProject<'_>, ctx: &Ctx, repo: &Repo, key: &str, value: serde_json::Value) -> Result<()> {
    locked.check(&repo.p)?;
    if key == crate::objstore::MaintenanceInterval::KEY && !value.is_null() {
        crate::objstore::MaintenanceInterval::parse(&value)?;
    }
    if key == crate::cache_limit::KEY && !value.is_null() {
        crate::cache_limit::parse(&value).map_err(|e| error(ErrorKind::Failed, format!("{e:#}")))?;
    }
    if key == Project::GC_EVICT_KEY && !value.is_null() && !matches!(value.as_str(), Some("on" | "off")) {
        return Err(error(ErrorKind::Failed, format!("{key} is on or off")));
    }
    if key == crate::gitbridge::GIT_ORIGIN_KEY && !value.is_null() && !value.as_str().is_some_and(crate::gitbridge::origin_setting_ok) {
        return Err(error(
            ErrorKind::Failed,
            format!("{key} is an https://, ssh:// or git:// URL, or user@host:path, without a password, spaces or quotes"),
        ));
    }
    if key == "line.kind" && !value.is_null() && !matches!(value.as_str(), Some("fast" | "classic")) {
        return Err(error(ErrorKind::Failed, "line.kind is fast or classic"));
    }
    if !repo.p.is_overlay() {
        if let Some(rest) = key.strip_prefix("overlay.") {
            let name = rest.split('.').next().unwrap_or("");
            if let Some(info) = repo.overlay_info(name)? {
                if rest == name || rest == format!("{name}.hidden") {
                    return Err(error(ErrorKind::Failed, "overlay visibility changes only through overlay show-to-project"));
                }
                if info.hidden {
                    let orepo = repo.overlay_repo(name)?;
                    orepo.require(ctx, "access")?;
                    let _lock = orepo.p.lock_maintenance()?;
                    return set_config(&_lock, ctx, &orepo, key, value);
                }
            }
        }
    }
    let mut rec = crate::model::DraftRecord::new("config");
    let mut m = serde_json::Map::new();
    m.insert(key.to_string(), value);
    rec.data = serde_json::json!({"config": m});
    repo.commit_record(locked, ctx, rec)?;
    Ok(())
}
