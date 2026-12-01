//! Overlay epochs reuse the immutable v2 writer and reader with separate age identities.
use super::{backend::Backend, keys, reader, writer, Options, Report, Store};
use crate::sync_local::fetch::{caches_of_lines, states_of_lines};
use crate::{ctx::Ctx, model::Record, oplog, repo::Repo, store::Project};
use anyhow::{bail, Context, Result};
use ed25519_dalek::VerifyingKey;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct LayerAccess {
    pub recipient: String,
    pub identity: Option<String>,
    /// The chunk key of a cache layer whose identity this machine holds (`layr_store::chunks::key`):
    /// its files go up as content-defined chunks. Without it they go up as frames.
    pub chunk_key: Option<[u8; 32]>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Key {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    pub overlay: String,
    pub name: String,
    pub epoch: String,
    pub parent: String,
    pub store: String,
    pub recipient: String,
    pub readers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revocation: Option<String>,
    #[serde(default)]
    pub access_mode: layr_store::epochs::Mode,
}

#[derive(Clone)]
pub(crate) struct Published {
    pub key: Key,
    pub record: Record,
    pub line: String,
}

impl Published {
    pub fn prefix(&self) -> String {
        format!("overlays/{}/epochs/{}", self.key.overlay, self.key.epoch)
    }
    fn object(&self) -> String {
        format!(
            "overlays/{}/keys/{}-{}.{}",
            self.key.overlay,
            self.key.epoch,
            self.record.id,
            if self.key.hidden { "age" } else { "json" }
        )
    }
    fn order(&self) -> (i64, &str, u64) {
        (self.record.time, &self.record.machine, self.record.seq)
    }
}

/// The push options of the overlay `orepo`: with `--line`, only the states that those lines show and the caches they
/// start from.
fn layer_selection(repo: &Repo, orepo: &Repo, opts: &Options) -> Result<Options> {
    let mut selected = opts.clone();
    if !opts.lines.is_empty() {
        let mut keep = states_of_lines(repo, orepo, &opts.lines, false)?;
        keep.extend(caches_of_lines(repo, orepo, &opts.lines)?);
        selected.only_states = Some(keep);
    }
    Ok(selected)
}

/// The fetch options of the overlay `name`. A plain fetch, pull or clone of a cache overlay takes only its records
/// (owner decision 2026-11-13: caches are the contents of an overlay, copied only when the command asks for data of
/// the overlay). The cache states stay on the remote until `fetch --overlay <name>`, `--line`, or a command that
/// needs one (`fetch_caches_on_demand`) asks for them. Each line can have a cache of gigabytes.
fn fetch_selection(repo: &Repo, name: &str, opts: &Options) -> Result<Options> {
    let mut selected = opts.clone();
    if repo.cache_data_overlay(name)? && !opts.takes_cache_states(name) {
        selected.plain_cache_fetch = true;
        selected.only_caches = Some(BTreeSet::new());
        selected.only_states = Some(BTreeSet::new());
    }
    Ok(selected)
}

/// The signers of `keys` that `trusted` does not name yet. A signer that it names with another key is an error.
fn not_trusted_yet(
    keys: &BTreeMap<String, VerifyingKey>,
    trusted: &BTreeMap<String, VerifyingKey>,
) -> std::result::Result<BTreeSet<String>, String> {
    let mut waiting = BTreeSet::new();
    for (machine, key) in keys {
        match trusted.get(machine) {
            Some(known) if known == key => {}
            Some(_) => return Err(machine.clone()),
            None => {
                waiting.insert(machine.clone());
            }
        }
    }
    Ok(waiting)
}

pub(crate) fn trusted_keys(repo: &Repo) -> Result<BTreeMap<String, VerifyingKey>> {
    let mut keys = BTreeMap::new();
    keys.insert(repo.p.store.machine.id.clone(), repo.p.store.machine.key.verifying_key());
    for (machine, public) in repo.p.db.trusted_keys()? {
        let bytes: [u8; 32] = hex::decode(public)?.try_into().map_err(|_| anyhow::anyhow!("invalid trusted key"))?;
        keys.insert(machine, VerifyingKey::from_bytes(&bytes)?);
    }
    Ok(keys)
}

fn parse(line: &str, parent: &str, recipient: &str, trusted: &BTreeMap<String, VerifyingKey>) -> Result<Published> {
    let record = oplog::parse_line(line)?.record;
    let signer = trusted.get(&record.machine).context("overlay key signer is not trusted")?;
    let record = oplog::verify_line(line, signer)?.record;
    crate::model::validate(&record)?;
    if record.op != "overlay.key" {
        bail!("published overlay key is not an overlay.key record");
    }
    let key: Key = serde_json::from_value(record.data.clone()).context("invalid overlay key record")?;
    crate::store::check_name("overlay", &key.name)?;
    if key.parent != parent
        || key.store != recipient
        || key.overlay != record.project
        || !crate::model::is_uuid(&key.overlay)
        || !crate::model::is_uuid(&key.epoch)
        || !keys::valid_recipient(&key.recipient)
    {
        bail!("overlay key does not match its project, store or epoch");
    }
    Ok(Published { key, record, line: line.into() })
}

pub(crate) fn published(
    backend: &Backend,
    parent: &str,
    recipient: &str,
    trusted: &BTreeMap<String, VerifyingKey>,
    authorities: &BTreeMap<String, crate::overlay_managers::Authority>,
) -> Result<(BTreeMap<String, Published>, Vec<String>)> {
    published_objects(backend, None, parent, recipient, trusted, authorities, backend.overlay_key_objects()?)
}

/// The local copies of the published key objects of a store remote, under its folder.
const KEY_OBJECTS: &str = "overlay-key-objects";

/// The published key `object`, and whether it came from the local copies under `cache`. A published key object does
/// not change: its name holds the key epoch and the id of its signed record. Each fetch read all of them, one request
/// each: 140 requests and 15 of the 30 seconds of a fetch (2026-11-28).
fn key_object(backend: &Backend, cache: Option<&std::path::Path>, object: &str) -> Result<(Vec<u8>, bool)> {
    let path = cache.map(|dir| dir.join(KEY_OBJECTS).join(object.replace('/', "%")));
    if let Some(bytes) = path.as_ref().and_then(|path| std::fs::read(path).ok()) {
        return Ok((bytes, true));
    }
    let bytes = backend.get(object)?.context("overlay key disappeared")?;
    if let Some(path) = &path {
        // A copy that is not written is read from the store again next time.
        let _ = path.parent().map(std::fs::create_dir_all);
        let _ = crate::fsutil::atomic_write(path, &bytes, 0o600);
    }
    Ok((bytes, false))
}

fn read_key(
    bytes: &[u8],
    object: &str,
    parent: &str,
    recipient: &str,
    trusted: &BTreeMap<String, VerifyingKey>,
) -> Result<Published> {
    let line = std::str::from_utf8(bytes)?.trim_end_matches('\n');
    let next = parse(line, parent, recipient, trusted)?;
    if next.key.hidden {
        bail!("hidden overlay key was published without encryption");
    }
    if next.object() != object {
        bail!("overlay key differs from its object name");
    }
    Ok(next)
}

fn published_objects(
    backend: &Backend,
    cache: Option<&std::path::Path>,
    parent: &str,
    recipient: &str,
    trusted: &BTreeMap<String, VerifyingKey>,
    authorities: &BTreeMap<String, crate::overlay_managers::Authority>,
    objects: Vec<super::backend::Object>,
) -> Result<(BTreeMap<String, Published>, Vec<String>)> {
    let mut found: BTreeMap<String, Published> = BTreeMap::new();
    let mut refused = Vec::new();
    for object in objects {
        let parts: Vec<_> = object.key.split('/').collect();
        if parts.len() != 4 || parts[2] != "keys" || !parts[3].ends_with(".json") {
            continue;
        }
        // The signature of a local copy is checked as that of the store's object; a copy that fails it goes, and
        // the store's object counts.
        let next = match key_object(backend, cache, &object.key)? {
            (bytes, true) => match read_key(&bytes, &object.key, parent, recipient, trusted) {
                Ok(next) => next,
                Err(_) => {
                    if let Some(dir) = cache {
                        let _ = std::fs::remove_file(dir.join(KEY_OBJECTS).join(object.key.replace('/', "%")));
                    }
                    let (bytes, _) = key_object(backend, cache, &object.key)?;
                    read_key(&bytes, &object.key, parent, recipient, trusted)?
                }
            },
            (bytes, false) => read_key(&bytes, &object.key, parent, recipient, trusted)?,
        };
        // A key can arrive before the record of its overlay's creator: a fetch lists the keys of the remote,
        // and the creator record of a new overlay comes with a later fetch. Skip the key until then. A bail
        // here failed every fetch for minutes and stopped the macOS runner's ticks (2026-11-18).
        let Some(authority) = authorities.get(&next.key.name) else {
            refused.push(format!("overlay {}: skipped overlay.key: no creator authority yet", next.key.name));
            continue;
        };
        if !authority.permits(&next.record, &next.line) {
            refused.push(format!(
                "overlay {}: refused overlay.key signer {} (not a key manager)",
                next.key.name, next.record.machine
            ));
            continue;
        }
        // A key of an earlier overlay of this name, which a key manager removed and created again: the store keeps
        // the old keys, and they named "conflicting overlay identities" (2026-11-29).
        if authority.overlay.as_ref().is_some_and(|id| *id != next.key.overlay) {
            continue;
        }
        if let Some(old) = found.get(&next.key.name) {
            if old.key.overlay != next.key.overlay {
                bail!("conflicting overlay identities for {}", next.key.name);
            }
            if old.order() >= next.order() {
                continue;
            }
        }
        found.insert(next.key.name.clone(), next);
    }
    Ok((found, refused))
}

/// Discover encrypted manifests only after a caller's reader slot opens.
/// No name or count is returned for objects the caller cannot open.
pub(crate) fn discover_hidden(
    backend: &Backend,
    parent: &str,
    recipient: &str,
    trusted: &BTreeMap<String, VerifyingKey>,
    machine: Option<(&str, &ed25519_dalek::SigningKey)>,
    person: Option<&crate::person::Access>,
    paper: Option<&str>,
    cached: &BTreeMap<String, String>,
    objects: Vec<super::backend::Object>,
) -> Result<BTreeMap<String, (Published, String, crate::overlay_managers::Authority)>> {
    let mut found: BTreeMap<String, (Published, String, crate::overlay_managers::Authority)> = BTreeMap::new();
    for object in objects {
        let parts: Vec<_> = object.key.split('/').collect();
        if parts.len() != 4 || parts[2] != "keys" || !parts[3].ends_with(".age") {
            continue;
        }
        let Some(epoch) = parts[3].get(..36).filter(|_| parts[3].as_bytes().get(36) == Some(&b'-')) else {
            continue;
        };
        if !crate::model::is_uuid(parts[1]) || !crate::model::is_uuid(epoch) {
            continue;
        }
        let prefix = format!("overlays/{}/epochs/{epoch}", parts[1]);
        let scoped = backend.scoped(&prefix)?;
        let mut identity = None;
        if let Some((machine, key)) = machine {
            if let Some(slot) = scoped.get(&format!("slots/machine-{machine}.age"))? {
                identity = keys::open_machine_slot(&slot, key).ok();
            }
        }
        if identity.is_none() {
            if let Some(person) = person {
                let slot_name = layr_store::person::slot_name(&person.login, &keys::recipient_of(&person.identity)?)?;
                if let Some(slot) = scoped.get(&format!("slots/{slot_name}"))? {
                    identity = keys::open_slot(&slot, &person.identity).ok();
                }
            }
        }
        if identity.is_none() {
            if let Some(paper) = paper {
                if let Some(slot) = scoped.get("slots/paper.age")? {
                    let opener = keys::identity_from_paper(paper).map_err(|_| anyhow::anyhow!("invalid paper key"))?;
                    identity = keys::open_slot(&slot, &opener).ok();
                }
            }
        }
        let cache_key = format!("{parent}/{recipient}/{prefix}");
        let Some(identity) = identity.or_else(|| cached.get(&cache_key).cloned()) else {
            continue;
        };
        let body = backend.get(&object.key)?.context("hidden overlay manifest disappeared")?;
        let line = String::from_utf8(keys::decrypt(&identity, &body)?)?;
        let published = parse(&line, parent, recipient, trusted)?;
        if !published.key.hidden || published.object() != object.key || keys::recipient_of(&identity)? != published.key.recipient
        {
            bail!("hidden overlay manifest differs from its slot or object");
        }
        let records = reader::records(&scoped, &identity, &published.key.overlay)?;
        if !records.lines.contains(&line) {
            bail!("hidden overlay key is absent from its own log");
        }
        let (name, authority) =
            layr_model::authority::from_overlay_lines(parent, &published.key.overlay, &records.lines, trusted)?;
        if name != published.key.name || !authority.permits(&published.record, &line) {
            bail!("hidden overlay key has no creator authority");
        }
        if found.get(&name).is_some_and(|(old, _, _)| old.order() >= published.order()) {
            continue;
        }
        found.insert(name, (published, identity, authority));
    }
    Ok(found)
}

pub(crate) fn open_identity(
    backend: &Backend,
    key: &Key,
    machine: Option<(&str, &ed25519_dalek::SigningKey)>,
    person: Option<&crate::person::Access>,
    paper: Option<&str>,
) -> Result<Option<String>> {
    let checked = |identity: String| -> Result<String> {
        if keys::recipient_of(&identity)? != key.recipient {
            bail!("overlay slot does not match its signed recipient");
        }
        Ok(identity)
    };
    if let Some((machine, signing)) = machine {
        if key.readers.contains_key(&format!("machine:{machine}")) {
            if let Some(slot) = backend.get(&format!("slots/machine-{machine}.age"))? {
                if let Ok(identity) = keys::open_machine_slot(&slot, signing) {
                    return Ok(Some(checked(identity)?));
                }
            }
        }
    }
    if let Some(person) = person {
        let recipient = keys::recipient_of(&person.identity)?;
        if key.readers.contains_key(&format!("person:{}={recipient}", person.login)) {
            let slot = format!("slots/{}", layr_store::person::slot_name(&person.login, &recipient)?);
            if let Some(slot) = backend.get(&slot)? {
                if let Ok(identity) = keys::open_slot(&slot, &person.identity) {
                    return Ok(Some(checked(identity)?));
                }
            }
        }
    }
    if let Some(paper) = paper {
        let opener = keys::identity_from_paper(paper).map_err(|_| anyhow::anyhow!("invalid paper key"))?;
        if let Some(slot) = backend.get("slots/paper.age")? {
            if let Ok(identity) = keys::open_slot(&slot, &opener) {
                return Ok(Some(checked(identity)?));
            }
        }
    }
    if !key.hidden && key.access_mode == layr_store::epochs::Mode::Public {
        let descriptor = super::Descriptor {
            format: 2,
            project: key.overlay.clone(),
            recipient: key.recipient.clone(),
            mode: Default::default(),
        };
        let manifest = layr_store::public::Manifest::parse(
            &backend.get("public.json")?.context("public overlay has no manifest")?,
            &descriptor,
        )?;
        let slot = backend.get("slots/public.age")?.context("public overlay has no slot")?;
        return Ok(Some(checked(manifest.open(&slot)?)?));
    }
    Ok(None)
}

fn layer(store: &Store, published: &Published, identity: Option<String>, cache: bool) -> Result<Store> {
    let chunk_key = identity.as_deref().filter(|_| cache).map(|identity| layr_store::chunks::key(identity, &published.key.epoch));
    Ok(Store {
        backend: store.backend.scoped(&published.prefix())?,
        url: store.url.clone(),
        project: published.key.overlay.clone(),
        machine: store.machine.clone(),
        key: store.key.clone(),
        dir: store.dir.join("overlays").join(&published.key.overlay).join(&published.key.epoch),
        paper_key_text: None,
        person: None,
        pin: None,
        aws_profile: store.aws_profile.clone(),
        force_public: false,
        public_clone: false,
        public_reader: std::sync::atomic::AtomicBool::new(false),
        mode: None,
        epoch: None,
        epoch_public: false,
        publishing_epoch: false,
        layer: Some(LayerAccess { recipient: published.key.recipient.clone(), identity, chunk_key }),
    })
}

fn merge(report: &mut Report, next: Report, name: &str, direction: &str) {
    if next.records > 0 || next.states > 0 {
        report.overlays.push(format!("{name}: {} records, {} states", next.records, next.states));
    }
    report.records += next.records;
    report.states += next.states;
    if direction == "push" {
        report.overlay_transfers.push((
            name.into(),
            crate::model::Transfer {
                direction: direction.into(),
                records_sent: next.records,
                states_sent: next.states,
                bytes_sent: next.bytes,
                state_ids_sent: next.state_ids,
                ..Default::default()
            },
        ));
    }
    report.files += next.files;
    report.bytes += next.bytes;
    report.overlaps += next.overlaps;
    report.gaps.extend(next.gaps.into_iter().map(|gap| format!("overlay {name}: {gap}")));
    report.omitted.extend(next.omitted.into_iter().map(|item| format!("overlay {name}: {item}")));
}

fn local_key(store: &Store, id: &str, epoch: &str) -> std::path::PathBuf {
    store.dir.join("overlay-keys").join(id).join(format!("{epoch}.age"))
}

pub(super) fn push(store: &Store, ctx: &Ctx, repo: &Repo, opts: &Options, report: &mut Report) -> Result<()> {
    let stage = crate::trace::span("store overlay key list");
    let descriptor = store.root_descriptor()?;
    let trusted = trusted_keys(repo)?;
    let mut objects = Vec::new();
    for name in repo.visible_overlay_names(ctx)? {
        if let Ok(overlay) = repo.overlay_repo(&name) {
            objects.extend(store.backend.list(&format!("overlays/{}/keys/", overlay.p.id))?);
        }
    }
    drop(stage);
    let stage = crate::trace::span("store overlay authorities");
    let parent_lines: Vec<_> = repo.p.export_jsonl()?.lines().map(str::to_owned).collect();
    let mut authorities = crate::overlay_managers::from_lines(&repo.p.id, &parent_lines, &trusted)?;
    drop(stage);
    let listed = key_epochs(&objects);
    let stage = crate::trace::span("store overlay key read");
    let (remote, refused) =
        published_objects(&store.backend, Some(&store.dir), &repo.p.id, &descriptor.recipient, &trusted, &authorities, objects)?;
    drop(stage);
    report.omitted.extend(refused);
    // A push that a full disk or a signal stopped left the partial tree of a cache build: it goes before the next one.
    match repo.stale_stages() {
        Ok(found) => {
            for path in found {
                if let Err(error) = repo.p.trash_background(&path) {
                    eprintln!("warning: staging folder {} stays: {error:#}", path.display());
                }
            }
        }
        Err(error) => eprintln!("warning: staging folders not checked: {error:#}"),
    }
    let paper_recipient = if let Some(paper) = &store.paper_key_text {
        Some(keys::recipient_of(&keys::identity_from_paper(paper).map_err(|_| anyhow::anyhow!("invalid paper key"))?)?)
    } else {
        store.pin.as_ref().and_then(|pin| pin.paper_recipient.clone())
    };
    for name in repo.visible_overlay_names(ctx)? {
        if !opts.takes_layer(&name) {
            report.omitted.push(format!("overlay {name}: not in --overlay"));
            continue;
        }
        if let Some(p) = repo.overlay_info(&name)?.and_then(|i| i.platform).filter(|p| opts.other_platform(&name, Some(p))) {
            report.omitted.push(format!("overlay {name}: an overlay of platform {p}"));
            continue;
        }
        // A machine trusted since the last cache save reads the caches from this push on, not only
        // after the next save.
        if repo.shares_with_machines(&name)? {
            repo.sync_cache_readers(ctx, &name);
        }
        let orepo = match repo.overlay_repo(&name) {
            Ok(orepo) => orepo,
            Err(_) => {
                report.omitted.push(format!("overlay {name}: no key on this machine"));
                continue;
            }
        };
        // The overlay's project lock covers its key records only. The upload (minutes for the first push of a cache)
        // and the sweep run under the lock of the remote folder, so `line new` and `save --overlays` do not wait.
        // A key change deletes the old epoch: it carries the kept caches that are here (`kept_here`, before the lock).
        let regenerable = repo.regenerable_overlay(&name)?;
        // A cache is regenerable: a failure of its push (a key change whose kept states the store cannot give, a
        // refused upload) must not fail the push of the project and of the other overlays. The project records went
        // before (`writer::push`), but the CI jobs stopped at the exit code: their check results waited, the merge job
        // merged nothing, and a runner reformatted its disk after three such runs (2026-11-25). A key change publishes its
        // key last, so a reader that left gets no new key, and the next push tries the overlay again.
        let mut one = || -> Result<()> {
            let manager = match authorities.get(&name) {
                Some(authority) => authority.machines.contains(&store.machine),
                None => crate::overlay_managers::of(repo, &name)?.machines.contains(&store.machine),
            };
            let kept_old = match remote.get(&name) {
                Some(old)
                    if regenerable
                        && manager
                        && rotates(&orepo, previous_key(repo, &orepo, Some(old), &descriptor.recipient, &trusted)?.as_ref())? =>
                {
                    Some(kept_here(store, repo, &orepo, &name, old)?)
                }
                _ => None,
            };
            let lock = orepo.p.lock_maintenance()?;
            let hidden = repo.need_overlay(&name)?.hidden;
            if !authorities.contains_key(&name) {
                authorities.insert(name.clone(), crate::overlay_managers::of(repo, &name)?);
            }
            let authority = authorities.get(&name).context("overlay has no creator authority")?;
            let overlay_lines: Vec<_> = orepo.p.export_jsonl()?.lines().map(str::to_owned).collect();
            authority.validate(&overlay_lines, &orepo.p.id, &trusted)?;
            let readers = key_readers(&orepo);
            let previous = previous_key(repo, &orepo, remote.get(&name), &descriptor.recipient, &trusted)?;
            let revocation = orepo.p.db.overlay_config("overlay.revocation")?.and_then(|value| value.as_str().map(str::to_owned));
            let access_mode = super::epochs::overlay_mode(&orepo)?;
            if hidden && access_mode != layr_store::epochs::Mode::Private {
                bail!("hidden overlays must remain private");
            }
            let rotate = previous.as_ref().is_none_or(|old| rotation_due(&old.key, &readers, revocation.as_deref(), access_mode));
            let reader_change = previous.as_ref().is_none_or(|old| old.key.readers != readers);
            if (rotate || reader_change) && !authority.machines.contains(&store.machine) {
                report.omitted.push(format!(
                    "overlay {name}: key change requires a key manager; signer {} is not a manager",
                    store.machine
                ));
                return Ok(());
            }
            // A key change starts an epoch that has only the states present here, and the push deletes the trees of the
            // older epoch: each kept cache of the old epoch that `kept_here` found must be here now. gc can evict one
            // meanwhile, and the key can change after the check: the push stops then, and the key stays.
            if rotate && regenerable && manager && remote.contains_key(&name) {
                let Some(kept_old) = &kept_old else {
                    bail!("overlay {name}: the key changed while the push ran; run the push again");
                };
                if let Some(gone) = kept_old.iter().find(|id| !state_here(&orepo, id)) {
                    bail!(
                        "overlay {name}: kept cache state {} went from this machine before the key change; run the push again",
                        crate::ids::short(gone)
                    );
                }
            }
            let published = if rotate {
                let identity = keys::generate_identity();
                let epoch = crate::ids::new_id();
                let path = local_key(store, &orepo.p.id, &epoch);
                std::fs::create_dir_all(path.parent().context("overlay key parent")?)?;
                crate::fsutil::atomic_write(&path, &keys::machine_slot(&identity, &store.key.verifying_key())?, 0o600)?;
                let key = Key {
                    hidden,
                    access_mode,
                    overlay: orepo.p.id.clone(),
                    name: name.clone(),
                    epoch,
                    parent: repo.p.id.clone(),
                    store: descriptor.recipient.clone(),
                    recipient: keys::recipient_of(&identity)?,
                    readers: readers.clone(),
                    revocation,
                };
                let mut record = crate::model::DraftRecord::new("overlay.key");
                record.data = serde_json::to_value(&key)?;
                let record = lock.append(record, &ctx.actor())?;
                let line = orepo.p.db.record_line(&record.machine, record.seq)?.context("overlay key record missing")?;
                Published { key, record, line }
            } else {
                let mut published = previous.context("overlay has no key record")?;
                // Adding a reader does not change the recipient, but its signed reader set must travel.
                if published.key.readers != readers || published.key.hidden != hidden || published.key.access_mode != access_mode
                {
                    published.key.readers = readers.clone();
                    published.key.hidden = hidden;
                    published.key.access_mode = access_mode;
                    let mut record = crate::model::DraftRecord::new("overlay.key");
                    record.data = serde_json::to_value(&published.key)?;
                    published.record = lock.append(record, &ctx.actor())?;
                    published.line = orepo
                        .p
                        .db
                        .record_line(&published.record.machine, published.record.seq)?
                        .context("overlay key record missing")?;
                }
                published
            };
            drop(lock);
            let identity = layer_identity(store, &orepo.p.id, &published)?;
            let scoped = layer(store, &published, identity.clone(), repo.chunked_overlay(&name)?)?;
            if let Some(identity) = &identity {
                // A slot never changes within an epoch, and a conditional write of one that is there still costs a
                // request: one listing finds the slots that exist, and only the missing ones are written. A listing
                // that fails writes them all, as before.
                let present: BTreeSet<String> =
                    scoped.backend.list("slots/").map(|objects| objects.into_iter().map(|o| o.key).collect()).unwrap_or_default();
                let put_slot = |key: String, body: &dyn Fn() -> Result<Vec<u8>>| -> Result<()> {
                    if !present.contains(&key) {
                        scoped.backend.put_new(&key, body()?)?;
                    }
                    Ok(())
                };
                for principal in readers.keys() {
                    if let Some(machine) = principal.strip_prefix("machine:") {
                        if let Some(public) = trusted.get(machine) {
                            put_slot(format!("slots/machine-{machine}.age"), &|| keys::machine_slot(identity, public))?;
                        }
                    } else if let Some((login, recipient)) = principal.strip_prefix("person:").and_then(|s| s.split_once('=')) {
                        put_slot(format!("slots/{}", layr_store::person::slot_name(login, recipient)?), &|| {
                            keys::seal_slot(identity, recipient)
                        })?;
                    }
                }
                if let Some(recipient) = &paper_recipient {
                    put_slot("slots/paper.age".into(), &|| keys::seal_slot(identity, recipient))?;
                } else if !repo.shares_with_machines(&name)? {
                    // An overlay that the trusted machines share is regenerable: the paper key need not open it.
                    report.omitted.push(format!("overlay {name}: no paper slot; run once with LAYR_PAPER_KEY_FILE to add it"));
                }
            }
            let push_lock = writer::push_folder_lock(&scoped)?;
            // Test only (tests/t190-overlay-push-lock.sh): a slow upload of the overlay.
            if let Some(ms) = std::env::var("LAYR_TEST_OVERLAY_PUSH_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
            let selected = layer_selection(repo, &orepo, opts)?;
            let pushed = writer::push_locked(&scoped, ctx, &orepo, &selected)?;
            let moved = pushed.records > 0 || pushed.states > 0;
            merge(report, pushed, &name, "push");
            // The push record names the epoch and the store, so eviction counts a copy only where readers find it.
            if let Some((_, transfer)) = report.overlay_transfers.last_mut().filter(|(n, _)| *n == name) {
                transfer.epoch = Some(published.key.epoch.clone());
                transfer.store = Some(descriptor.recipient.clone());
            }
            // The push makes the old caches of the overlay dead on the remote too: delete them now.
            // The sweep never fails the push: what it cannot delete now waits for a later pass. A pass reads every kept
            // tree from the remote, so a push that sent nothing skips it while the kept set is the one of the last pass of
            // this machine and that pass is younger than the chunk grace (`sweep_due`).
            if moved && std::env::var_os("LAYR_TRACE").is_some() {
                eprintln!("trace sweep of {name} is due: the push sent records or states");
            }
            if !opts.no_cache_sweep && repo.limited_history(&name)? && (moved || sweep_due(repo, &name, &scoped)?) {
                match sweep_layer(repo, &name, &orepo, &scoped, false) {
                    Ok(swept) => {
                        if swept.refused.is_none() {
                            note_sweep(repo, &name, &scoped);
                        }
                        if !swept.trees.is_empty() || !swept.packs.is_empty() {
                            eprintln!(
                                "layr: overlay {name}: deleted {} dead cache state(s) and {} part(s) ({} bytes), {} dead chunk(s) in {} pack object(s) ({} bytes) in the remote",
                                swept.trees.len(),
                                swept.parts.len(),
                                swept.bytes,
                                swept.chunks,
                                swept.packs.len(),
                                swept.chunk_bytes
                            );
                        }
                        if let Some(refused) = &swept.refused {
                            eprintln!("warning: overlay {name}: the remote refused a delete of a dead cache state ({refused}); the rest stays for a later pass");
                        }
                    }
                    Err(e) => eprintln!(
                        "warning: overlay {name}: the sweep of dead cache states stopped ({e:#}); it runs again at the next push"
                    ),
                }
            }
            drop(push_lock);
            if let Some(identity) = &identity {
                if access_mode == layr_store::epochs::Mode::Service {
                    let recipient =
                        store.service_recipient(repo)?.context("service overlay requires a configured service recipient")?;
                    scoped.backend.put_new("slots/service.age", keys::seal_slot(identity, &recipient)?)?;
                }
                if access_mode == layr_store::epochs::Mode::Public {
                    let descriptor = scoped.descriptor()?;
                    let manifest = if let Some(bytes) = scoped.backend.get("public.json")? {
                        layr_store::public::Manifest::parse(&bytes, &descriptor)?
                    } else {
                        let manifest = layr_store::public::Manifest::new(
                            &descriptor,
                            keys::generate_identity(),
                            store.machine.clone(),
                            &store.key,
                        )?;
                        scoped.backend.put_new("public.json", serde_json::to_vec(&manifest)?)?;
                        manifest
                    };
                    scoped
                        .backend
                        .put_new("slots/public.age", keys::seal_slot(identity, &keys::recipient_of(&manifest.identity)?)?)?;
                }
            }
            // Publish the key after its epoch is complete. It contains the exact signed record, never an identity.
            let body = if hidden {
                keys::encrypt(&published.key.recipient, published.line.as_bytes())?
            } else {
                published.line.as_bytes().to_vec()
            };
            store.backend.put_new(&published.object(), body)?;
            // The key of this epoch is published: the caches of the older epochs have no reader now.
            if repo.regenerable_overlay(&name)? {
                // The sweep never fails the push: what it cannot delete now waits for a later pass.
                match sweep_old_epochs(store, &orepo.p.id, &published.key.epoch, &listed, false) {
                    Ok(swept) => {
                        if !swept.trees.is_empty() || !swept.parts.is_empty() || !swept.packs.is_empty() {
                            eprintln!(
                                "layr: overlay {name}: deleted {} cache state(s), {} part(s) and {} chunk object(s) of older key epochs in the remote",
                                swept.trees.len(),
                                swept.parts.len(),
                                swept.packs.len()
                            );
                        }
                        if let Some(refused) = &swept.refused {
                            eprintln!("warning: overlay {name}: the remote refused a delete of the older key epochs ({refused}); the rest stays for a later pass");
                        }
                    }
                    Err(e) => eprintln!(
                        "warning: overlay {name}: the sweep of the older key epochs stopped ({e:#}); it runs again at the next push"
                    ),
                }
            }
            Ok(())
        };
        match one() {
            Ok(()) => {}
            Err(e) if regenerable => {
                eprintln!("warning: overlay {name}: the push of this cache stopped ({e:#}); the rest of the push goes on, and the next push tries it again");
                report.omitted.push(format!("overlay {name}: the push stopped: {e:#}"));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Whether the next push of an overlay whose key is `old` starts a new key epoch: a reader left, the revocation
/// changed, or the access mode became closer. A new reader only joins the epoch.
fn rotation_due(
    old: &Key,
    readers: &BTreeMap<String, String>,
    revocation: Option<&str>,
    access_mode: layr_store::epochs::Mode,
) -> bool {
    old.access_mode > access_mode
        || old.revocation.as_deref() != revocation
        || old.readers.keys().any(|reader| !readers.contains_key(reader))
}

/// The readers of the overlay `orepo` as its key names them (principal to role name).
fn key_readers(orepo: &Repo) -> BTreeMap<String, String> {
    orepo
        .policy()
        .access
        .into_iter()
        .filter(|(_, role)| *role >= crate::access::Role::Reader)
        .map(|(principal, role)| (principal, role.name().into()))
        .collect()
}

/// The key epoch that the store `store` publishes now for each overlay of `repo` (by name), from one key listing
/// (`published`).
pub(super) fn published_epochs(store: &Store, repo: &Repo, recipient: &str) -> Result<BTreeMap<String, String>> {
    let trusted = trusted_keys(repo)?;
    let parent_lines: Vec<_> = repo.p.export_jsonl()?.lines().map(str::to_owned).collect();
    let authorities = crate::overlay_managers::from_lines(&repo.p.id, &parent_lines, &trusted)?;
    let (layers, _) = published(&store.backend, &repo.p.id, recipient, &trusted, &authorities)?;
    Ok(layers.into_iter().map(|(name, layer)| (name, layer.key.epoch)).collect())
}

/// The key epoch of the overlay `orepo` in the store whose root recipient is `store`, when no key change waits: the
/// epoch of the newest local `overlay.key` record for that store. None when there is no such record, or when the
/// next push starts a new epoch (`rotation_due`): eviction then counts no copy in that store
/// (`store_remote::cache_store_copies`). Some(None): the store has no key epochs (a plain layer of Layr Cloud).
pub(crate) fn settled_epoch(orepo: &Repo, store: &str) -> Result<Option<Option<String>>> {
    let mut newest: Option<(Record, Key)> = None;
    for rec in orepo.p.db.records_with_op("overlay.key")? {
        let Ok(key) = serde_json::from_value::<Key>(rec.data.clone()) else { continue };
        if key.store != store {
            continue;
        }
        let order = |r: &Record| (r.time, r.machine.clone(), r.seq);
        if newest.as_ref().is_none_or(|(old, _)| order(&rec) > order(old)) {
            newest = Some((rec, key));
        }
    }
    let Some((_, key)) = newest else {
        return Ok(Some(None));
    };
    let revocation = orepo.p.db.overlay_config("overlay.revocation")?.and_then(|value| value.as_str().map(str::to_owned));
    let access_mode = super::epochs::overlay_mode(orepo)?;
    if rotation_due(&key, &key_readers(orepo), revocation.as_deref(), access_mode) {
        return Ok(None);
    }
    Ok(Some(Some(key.epoch)))
}

/// Restore the state `id` of the overlay `orepo` (overlay `name` of `parent`) from the store remote `remote` of the
/// project: from the layer that the store publishes now. A read of an evicted cache state (`Repo::check_state`)
/// comes here; it works under the overlay's lock (`sync_local::fetch::publish_restored`).
pub(crate) fn restore_overlay_state(ctx: &Ctx, parent: &Repo, orepo: &Repo, name: &str, remote: &str, id: &str) -> Result<()> {
    let mut store = super::open_named(remote, parent)?;
    store.configure(ctx, &super::ConfigureOptions::default())?;
    if store.is_api() {
        let scoped = api_layer(&store, name, &orepo.p.id)?;
        reader::restore_states(&scoped, orepo, &[id.to_string()])?;
        return Ok(());
    }
    let descriptor = store.root_descriptor()?;
    let trusted = trusted_keys(parent)?;
    let parent_lines: Vec<_> = parent.p.export_jsonl()?.lines().map(str::to_owned).collect();
    let authorities = crate::overlay_managers::from_lines(&parent.p.id, &parent_lines, &trusted)?;
    let (layers, _) = published(&store.backend, &parent.p.id, &descriptor.recipient, &trusted, &authorities)?;
    let layer_key = layers.get(name).with_context(|| format!("{remote} publishes no key of overlay {name}"))?;
    let identity = layer_identity(&store, &orepo.p.id, layer_key)?;
    let scoped = layer(&store, layer_key, identity, parent.chunked_overlay(name).unwrap_or(false))?;
    reader::restore_states(&scoped, orepo, &[id.to_string()])?;
    Ok(())
}

/// Before a key change of the cache overlay `orepo` (overlay `name` of `repo`): the push deletes the trees of the old
/// epoch, and the new epoch gets only the states that are here. Returns the states that the records keep
/// (`cache_kept`), that the old epoch `old` holds, and that are here; the caller checks again under the lock that
/// they are still here. A kept state that is not here (gc evicted it, or another machine made it) is left out with a
/// warning. A tree in the old epoch whose record is not here yet (another machine pushed it after this machine's last
/// fetch) stops the push: fetch first. Runs before the overlay lock.
fn kept_here(store: &Store, repo: &Repo, orepo: &Repo, name: &str, old: &Published) -> Result<Vec<String>> {
    let kept = repo.cache_kept(name)?.unwrap_or_default();
    let identity = layer_identity(store, &orepo.p.id, old)?;
    let scoped = layer(store, old, identity, false)?;
    let mut in_old = Vec::new();
    for id in reader::attempts(&scoped.backend)?.into_keys() {
        if orepo.p.db.state(&id)?.is_none() {
            bail!(
                "overlay {name}: the old key epoch holds cache state {} whose record is not here; run layr fetch first, \
                 then the push that changes the key",
                crate::ids::short(&id)
            );
        }
        if kept.contains(&id) {
            in_old.push(id);
        }
    }
    // A kept cache that is not on this machine stays out of the new epoch: a cache is regenerable. A key change
    // fetched each one first: 44 states of target.macos-aarch64 were about 200 GB, more than the disk of the Mac had
    // free, and one state of target.linux-x86_64 named a chunk that no pack held. Both keys never changed, and the
    // caches of those platforms were not saved again (2026-11-28).
    // A kept cache that is here only as objects goes into the new epoch: the push reads its files from the object
    // store and builds no folder (`sync_local::Local::open`).
    let away = in_old.iter().filter(|id| !state_here(orepo, id)).count();
    if away > 0 {
        eprintln!(
            "warning: overlay {name}: {away} kept cache state(s) are not on this machine; the key change leaves them out"
        );
        in_old.retain(|id| state_here(orepo, id));
    }
    Ok(in_old)
}

/// Whether a push can read the cache state `id` of `orepo` here: its folder, or its tree and times table in the
/// object store. A read error counts as not here.
fn state_here(orepo: &Repo, id: &str) -> bool {
    orepo.p.has_state(id) || crate::objstore::verified(&orepo.p, id).is_ok_and(|found| found.is_some())
}

/// The key that the next push of the overlay `orepo` builds on: the newest of the key that the store publishes
/// (`remote`) and the local `overlay.key` records for the store `recipient` (a record whose publication was
/// interrupted is the source of its retry).
fn previous_key(
    repo: &Repo,
    orepo: &Repo,
    remote: Option<&Published>,
    recipient: &str,
    trusted: &BTreeMap<String, VerifyingKey>,
) -> Result<Option<Published>> {
    let mut previous = remote.cloned();
    for line in orepo.p.effective_jsonl()?.lines() {
        let rec = oplog::parse_line(line)?.record;
        if rec.op == "overlay.key" && rec.data["store"].as_str() == Some(recipient) {
            let next = parse(line, &repo.p.id, recipient, trusted)?;
            if previous.as_ref().is_none_or(|old| next.order() > old.order()) {
                previous = Some(next);
            }
        }
    }
    Ok(previous)
}

/// Whether the next push of the overlay `orepo` after the key `previous` starts a new key epoch (`rotation_due`).
fn rotates(orepo: &Repo, previous: Option<&Published>) -> Result<bool> {
    let revocation = orepo.p.db.overlay_config("overlay.revocation")?.and_then(|value| value.as_str().map(str::to_owned));
    let access_mode = super::epochs::overlay_mode(orepo)?;
    Ok(previous.is_none_or(|old| rotation_due(&old.key, &key_readers(orepo), revocation.as_deref(), access_mode)))
}

/// The overlay and epoch of each overlay key object in `objects` (`overlays/<overlay>/keys/<epoch>-<record>.<ext>`).
fn key_epochs(objects: &[super::backend::Object]) -> BTreeSet<(String, String)> {
    objects
        .iter()
        .filter_map(|o| {
            let parts: Vec<_> = o.key.split('/').collect();
            let epoch = parts.get(3)?.get(..36).filter(|_| parts[3].as_bytes().get(36) == Some(&b'-'))?;
            (parts.len() == 4 && parts[0] == "overlays" && parts[2] == "keys" && crate::model::is_uuid(epoch))
                .then(|| (parts[1].to_owned(), epoch.to_owned()))
        })
        .collect()
}

/// Delete (with `dry_run`: only list) the cache states of the overlay `overlay` in its key epochs
/// that `listed` names and that are not `current`. A reader takes only the newest published key, so
/// nothing reads these states. `listed` comes from the key listing that chose `current`: an epoch
/// whose key a manager publishes after that listing, or whose key is not published yet (a rotation
/// in flight), is never touched. The records and slots of an old epoch stay; they are small.
fn sweep_old_epochs(
    store: &Store,
    overlay: &str,
    current: &str,
    listed: &BTreeSet<(String, String)>,
    dry_run: bool,
) -> Result<super::sweep::Swept> {
    let mut swept = super::sweep::Swept::default();
    for (_, epoch) in listed.iter().filter(|(o, e)| o == overlay && e != current) {
        let prefix = format!("overlays/{overlay}/epochs/{epoch}/states/");
        let (trees, parts): (Vec<_>, Vec<_>) =
            store.backend.list(&prefix)?.into_iter().map(|o| o.key).partition(|k| k.ends_with(".tree.age"));
        // Parts first, then the trees, as in `sweep::sweep`.
        for key in parts {
            if dry_run || swept.delete(&store.backend, &key) {
                swept.parts.push(key);
            }
        }
        for key in trees {
            if dry_run || swept.delete(&store.backend, &key) {
                swept.trees.push(key);
            }
        }
        if swept.refused.is_some() {
            break;
        }
        // Chunk packs of the old epoch: nothing names them once its trees are gone. Packs and
        // indexes go after the trees, so a reader never finds a tree without its chunks.
        let chunks: Vec<String> =
            store.backend.list(&format!("overlays/{overlay}/epochs/{epoch}/chunks/"))?.into_iter().map(|o| o.key).collect();
        for key in chunks {
            if dry_run || swept.delete(&store.backend, &key) {
                swept.packs.push(key);
            }
        }
    }
    Ok(swept)
}

/// The age identity of the layer `published` of the overlay project `overlay`: from its slot in the
/// store, else from this machine's local key file. None: this machine cannot read the layer.
fn layer_identity(store: &Store, overlay: &str, published: &Published) -> Result<Option<String>> {
    let mut identity = if store.backend.can_read() {
        open_identity(
            &store.backend.scoped(&published.prefix())?,
            &published.key,
            Some((&store.machine, &store.key)),
            store.person.as_ref(),
            store.paper_key_text.as_deref(),
        )?
    } else {
        None
    };
    if identity.is_none() {
        let path = local_key(store, overlay, &published.key.epoch);
        if path.exists() {
            let opened = keys::open_machine_slot(&std::fs::read(path)?, &store.key)?;
            if keys::recipient_of(&opened)? != published.key.recipient {
                bail!("local overlay key differs from its signed recipient");
            }
            identity = Some(opened);
        }
    }
    Ok(identity)
}

/// The file in the layer store where a push notes its last complete sweep pass: the time, then the kept states.
const SWEEP_PASS: &str = "sweep-pass";

fn kept_text(repo: &Repo, name: &str) -> Result<Option<String>> {
    Ok(repo.cache_kept(name)?.map(|kept| kept.into_iter().collect::<Vec<_>>().join("\n")))
}

/// Whether a push that sent nothing to cache overlay `name` sweeps its layer `scoped`: when the kept set changed since
/// the last complete pass of this machine (a line went, another push made a state live), when no pass is noted, or when
/// the noted pass is older than the chunk grace (dead chunks wait for a second pass that late).
fn sweep_due(repo: &Repo, name: &str, scoped: &Store) -> Result<bool> {
    let due = |reason: &str| {
        if std::env::var_os("LAYR_TRACE").is_some() {
            eprintln!("trace sweep of {name} is due: {reason}");
        }
        Ok(true)
    };
    let Some(kept) = kept_text(repo, name)? else { return due("no kept set") };
    let Ok(noted) = std::fs::read_to_string(scoped.dir.join(SWEEP_PASS)) else { return due("no pass noted") };
    let Some((time, ids)) = noted.split_once('\n') else { return due("the note is damaged") };
    let Ok(time) = time.parse::<i64>() else { return due("the note is damaged") };
    if ids != kept {
        return due("the kept set changed");
    }
    if chrono::Utc::now().timestamp() - time >= super::sweep::chunk_grace() {
        return due("the last pass is older than the chunk grace");
    }
    Ok(false)
}

/// Note a complete pass for `sweep_due`. A failed write only makes the next push sweep again.
fn note_sweep(repo: &Repo, name: &str, scoped: &Store) {
    if let Ok(Some(kept)) = kept_text(repo, name) {
        let text = format!("{}\n{kept}", chrono::Utc::now().timestamp());
        let _ = crate::fsutil::atomic_write(&scoped.dir.join(SWEEP_PASS), text.as_bytes(), 0o600);
    }
}

/// The sweep of the layer `scoped` of cache overlay `name` (`sweep::sweep`) with the live set of the records.
fn sweep_layer(repo: &Repo, name: &str, orepo: &Repo, scoped: &Store, dry_run: bool) -> Result<super::sweep::Swept> {
    let Some(kept) = repo.cache_kept(name)? else { return Ok(Default::default()) };
    let known = |id: &str| orepo.p.db.state(id).ok().flatten().is_some();
    let parent = |id: &str| orepo.p.db.state(id).ok().flatten().and_then(|s| s.parents.first().cloned());
    let local: Vec<String> = orepo.p.export_jsonl()?.lines().map(str::to_owned).collect();
    super::sweep::sweep(scoped, &local, &kept, &known, &parent, dry_run)
}

/// Delete (with `dry_run`: only list) the dead cache states of each cache overlay of `repo` in the
/// store `store`: the dead states of the current epoch of each overlay, and all cache states of its
/// older epochs. The current epoch of an overlay that this machine cannot read is skipped.
pub(crate) fn sweep_caches(store: &Store, ctx: &Ctx, repo: &Repo, dry_run: bool) -> Result<Vec<(String, super::sweep::Swept)>> {
    let descriptor = store.root_descriptor()?;
    let trusted = trusted_keys(repo)?;
    let mut objects = Vec::new();
    let mut names = Vec::new();
    for name in repo.visible_overlay_names(ctx)? {
        if !repo.regenerable_overlay(&name)? {
            continue;
        }
        if let Ok(overlay) = repo.overlay_repo(&name) {
            objects.extend(store.backend.list(&format!("overlays/{}/keys/", overlay.p.id))?);
            names.push(name);
        }
    }
    let parent_lines: Vec<_> = repo.p.export_jsonl()?.lines().map(str::to_owned).collect();
    let authorities = crate::overlay_managers::from_lines(&repo.p.id, &parent_lines, &trusted)?;
    let listed = key_epochs(&objects);
    let (remote, _) =
        published_objects(&store.backend, Some(&store.dir), &repo.p.id, &descriptor.recipient, &trusted, &authorities, objects)?;
    let mut out = Vec::new();
    for name in names {
        let Some(published) = remote.get(&name) else { continue };
        let orepo = repo.overlay_repo(&name)?;
        let old = sweep_old_epochs(store, &orepo.p.id, &published.key.epoch, &listed, dry_run)?;
        let Some(identity) = layer_identity(store, &orepo.p.id, published)? else {
            out.push((name.clone(), old));
            continue;
        };
        let scoped = layer(store, published, Some(identity), repo.chunked_overlay(&name)?)?;
        let _push = writer::push_folder_lock(&scoped)?;
        let mut swept = sweep_layer(repo, &name, &orepo, &scoped, dry_run)?;
        swept.trees.extend(old.trees);
        swept.parts.extend(old.parts);
        swept.packs.extend(old.packs);
        swept.refused = swept.refused.or(old.refused);
        out.push((name.clone(), swept));
    }
    Ok(out)
}

fn open_overlay_project<'a>(ctx: &'a Ctx, repo: &Repo, name: &str) -> Result<Project<'a>> {
    let pname = format!("{}%{name}", repo.p.name);
    if crate::store::db_file(&ctx.store.project_dir(&pname)?).exists() {
        Project::open_partial(&ctx.store, &pname)
    } else {
        Project::create_empty_overlay(&ctx.store, &pname)
    }
}

fn read_overlay(store: &mut Store, ctx: &Ctx, repo: &Repo, layer: &mut Repo, name: &str, opts: &Options) -> Result<Report> {
    let opts = &fetch_selection(repo, name, opts)?;
    if repo.limited_history(name)? || !opts.lines.is_empty() {
        reader::fetch_layer(store, ctx, layer, opts, repo)
    } else {
        reader::fetch(store, ctx, layer, opts)
    }
}

const SELECTION_OMISSION: &str = "overlays outside --overlay were skipped";

fn main_only(opts: &Options) -> bool {
    opts.overlays.as_ref().is_some_and(|only| only.len() == 1 && only.contains(crate::overlay::MAIN))
}

/// Only exclude ids positively known here. New visible overlays can have parent metadata but no local
/// project yet, and hidden overlays reveal their names only after their slots and manifests open.
fn excluded_overlay_ids(repo: &Repo, opts: &Options) -> Result<BTreeSet<String>> {
    let mut excluded = BTreeSet::new();
    if opts.overlays.is_some() {
        for name in repo.overlay_candidates()?.into_iter().filter(|name| !opts.takes_layer(name)) {
            let pname = format!("{}%{name}", repo.p.name);
            if !crate::store::db_file(&repo.p.store.project_dir(&pname)?).exists() {
                continue;
            }
            if let Ok(project) = Project::open_partial(repo.p.store, &pname) {
                if !project.id.is_empty() {
                    excluded.insert(project.id);
                }
            }
        }
    }
    Ok(excluded)
}

pub(super) fn fetch(store: &Store, ctx: &Ctx, repo: &Repo, opts: &Options, report: &mut Report) -> Result<()> {
    if main_only(opts) {
        report.omitted.push(SELECTION_OMISSION.into());
        return Ok(());
    }
    let excluded = excluded_overlay_ids(repo, opts)?;
    let mut skipped = !excluded.is_empty();
    let descriptor = store.root_descriptor()?;
    let trusted = trusted_keys(repo)?;
    let parent_lines: Vec<_> = repo.p.export_jsonl()?.lines().map(str::to_owned).collect();
    let mut authorities = crate::overlay_managers::from_lines(&repo.p.id, &parent_lines, &trusted)?;
    let objects = store.backend.overlay_key_objects_filtered(|id| !excluded.contains(id))?;
    let (mut published, refused) = published_objects(
        &store.backend,
        Some(&store.dir),
        &repo.p.id,
        &descriptor.recipient,
        &trusted,
        &authorities,
        objects.clone(),
    )?;
    report.omitted.extend(refused);
    let hidden = if store.is_public_reader() {
        BTreeMap::new()
    } else {
        discover_hidden(
            &store.backend,
            &repo.p.id,
            &descriptor.recipient,
            &trusted,
            Some((&store.machine, &store.key)),
            store.person.as_ref(),
            opts.paper_key.as_deref().or(store.paper_key_text.as_deref()),
            &BTreeMap::new(),
            objects,
        )?
    };
    let mut identities = BTreeMap::new();
    for (name, (key, identity, authority)) in hidden {
        if published.contains_key(&name) {
            continue;
        }
        identities.insert(name.clone(), identity);
        authorities.insert(name.clone(), authority);
        published.insert(name, key);
    }
    for (name, published) in published {
        let info = repo.overlay_info(&name).ok().flatten();
        if !opts.takes_layer(&name) {
            skipped = true;
            continue;
        }
        if let Some(p) = info.and_then(|i| i.platform).filter(|p| opts.other_platform(&name, Some(p))) {
            report.omitted.push(format!("overlay {name}: an overlay of platform {p}"));
            continue;
        }
        let mut one = || -> Result<()> {
            if store.is_public_reader() && published.key.access_mode != layr_store::epochs::Mode::Public {
                return Ok(());
            }
            if !published.key.hidden && repo.overlay_info(&name)?.is_none() {
                bail!("overlay key names an unknown overlay {name}");
            }
            let backend = store.backend.scoped(&published.prefix())?;
            let identity = open_identity(
                &backend,
                &published.key,
                Some((&store.machine, &store.key)),
                store.person.as_ref(),
                opts.paper_key.as_deref().or(store.paper_key_text.as_deref()),
            )?
            .or_else(|| identities.remove(&name));
            let Some(identity) = identity else {
                if !published.key.hidden {
                    report.omitted.push(format!("overlay {name}: no key on this machine"));
                }
                return Ok(());
            };
            let mut op = open_overlay_project(ctx, repo, &name)?;
            if !op.id.is_empty() && op.id != published.key.overlay {
                bail!("overlay {name} has another project id");
            }
            // Overlay records must use the same trusted machine keys as the parent. The layer's own fetch below reads
            // the same segments: both skip the ones read and checked before (`seen-records` of the layer).
            let local: Vec<String> =
                if op.id.is_empty() { Vec::new() } else { op.export_jsonl()?.lines().map(str::to_owned).collect() };
            let seen = reader::seen_file(&store.dir.join("overlays").join(&published.key.overlay).join(&published.key.epoch));
            let records =
                reader::records_with_local(&backend, &identity, &published.key.overlay, &local, Some((&seen, &store.key)))?;
            let trusted = trusted_keys(repo)?;
            // A machine trusted after this fetch read the project records (a long clone, while a runner that
            // was just trusted pushes) has records here before its trust record: they wait for a later fetch.
            let waiting = not_trusted_yet(&records.keys, &trusted)
                .map_err(|machine| anyhow::anyhow!("overlay {name}: record signer {machine} is trusted here with another key"))?;
            let lines: Vec<String> = records
                .lines
                .iter()
                .filter(|line| oplog::parse_line(line).is_ok_and(|s| !waiting.contains(&s.record.machine)))
                .cloned()
                .collect();
            if !waiting.is_empty() {
                let names: Vec<&str> = waiting.iter().map(String::as_str).collect();
                report.omitted.push(format!(
                    "overlay {name}: records of machine {} not trusted here yet; a later fetch takes them",
                    names.join(", ")
                ));
            }
            if !lines.contains(&published.line) {
                bail!("overlay {name}: published key is absent from the overlay log");
            }
            authorities.get(&name).context("overlay has no creator authority")?.validate(
                &lines,
                &published.key.overlay,
                &trusted,
            )?;
            // An epoch includes the complete log, so a new reader needs no older layer identity.
            if op.id.is_empty() {
                op.lock_maintenance()?.import_lines(&lines, crate::store::Trust::All)?;
                op.reload_id()?;
            }
            let mut orepo = Repo { restore_from_remote: true, p: op, ctx: None };
            for (machine, key) in records.keys.iter().filter(|(machine, _)| !waiting.contains(*machine)) {
                crate::machine_trust::trust(
                    &orepo.p.lock_maintenance()?,
                    ctx,
                    &orepo.p,
                    machine,
                    &hex::encode(key.to_bytes()),
                    None,
                )?;
            }
            let mut scoped = layer(store, &published, Some(identity), repo.chunked_overlay(&name).unwrap_or(false))?;
            let fetched = read_overlay(&mut scoped, ctx, repo, &mut orepo, &name, opts)?;
            merge(report, fetched, &name, "fetch");
            // Fetched states of another machine move its overlay lines: the history limit applies now, as after a
            // local move, so the states beyond it go in this command.
            repo.after_overlay_move(ctx, &name);
            Ok(())
        };
        match one() {
            // An overlay that the fetch did not name fails alone: the fetch reports it, and the clone or fetch of
            // the rest goes on.
            Err(e) if opts.overlays.is_none() => report.omitted.push(format!("overlay {name}: {e:#}")),
            r => r?,
        }
    }
    if skipped {
        report.omitted.push(SELECTION_OMISSION.into());
    }
    Ok(())
}

/// A plain overlay layer of a Layr Cloud project: the routes under `overlays/<name>/`, the project's object
/// store, no keys, slots or epochs (docs/cloud-rfc.md 7.0).
fn api_layer(store: &Store, name: &str, project: &str) -> Result<Store> {
    Ok(Store {
        backend: store.backend.scoped(&format!("overlays/{name}"))?,
        url: store.url.clone(),
        project: project.into(),
        machine: store.machine.clone(),
        key: store.key.clone(),
        dir: store.dir.join("overlays").join(name),
        paper_key_text: None,
        person: None,
        pin: None,
        aws_profile: None,
        force_public: false,
        public_clone: false,
        public_reader: std::sync::atomic::AtomicBool::new(false),
        mode: None,
        epoch: None,
        epoch_public: false,
        publishing_epoch: false,
        layer: None,
    })
}

/// Pushes each overlay that this caller sees to its plain layer on Layr Cloud, then moves its line refs.
/// A hidden overlay stays here: Layr Cloud has no Secret overlay layer yet.
pub(super) fn api_push(store: &Store, ctx: &Ctx, repo: &Repo, opts: &Options, report: &mut Report) -> Result<()> {
    for name in repo.visible_overlay_names(ctx)? {
        let info = repo.need_overlay(&name)?;
        if !opts.takes_layer(&name) {
            report.omitted.push(format!("overlay {name}: not in --overlay"));
            continue;
        }
        if opts.other_platform(&name, info.platform.as_deref()) {
            report.omitted.push(format!("overlay {name}: an overlay of platform {}", info.platform.as_deref().unwrap_or("")));
            continue;
        }
        if info.hidden {
            report.omitted.push(format!("overlay {name}: hidden overlays wait for Secret layers on Layr Cloud"));
            continue;
        }
        if repo.shares_with_machines(&name)? {
            repo.sync_cache_readers(ctx, &name);
        }
        let Ok(orepo) = repo.overlay_repo(&name) else {
            report.omitted.push(format!("overlay {name}: not on this machine"));
            continue;
        };
        // The server serves a plain layer to every reader of the project (a Public project: everyone) until it
        // keeps per-overlay readers (docs/cloud-rfc.md 7.0). A cache (readers: trusted machines) or another
        // overlay with a reader list stays here.
        if !readable_by_all(&orepo.policy().access) {
            report.omitted.push(format!(
                "overlay {name}: its readers are limited, and Layr Cloud would serve it to every reader of the project"
            ));
            continue;
        }
        let scoped = api_layer(store, &name, &orepo.p.id)?;
        scoped.private_dir()?;
        let _push = writer::push_folder_lock(&scoped)?;
        let selected = layer_selection(repo, &orepo, opts)?;
        let mut pushed = writer::push_locked(&scoped, ctx, &orepo, &selected)?;
        super::push_refs(&scoped, &orepo, &mut pushed)?;
        merge(report, pushed, &name, "push");
        // A plain layer has no key epochs; the record names the store (`push`).
        if let Some((_, transfer)) = report.overlay_transfers.last_mut().filter(|(n, _)| *n == name) {
            transfer.store = store.root_descriptor().ok().map(|d| d.recipient);
        }
    }
    Ok(())
}

/// Whether an overlay's policy lets everyone (`*`) read it: only such an overlay goes to Layr Cloud as a plain
/// layer.
fn readable_by_all(access: &BTreeMap<String, crate::access::Role>) -> bool {
    access.get("*").is_some_and(|role| *role >= crate::access::Role::Reader)
}

/// Fetches each overlay that the project records name from its plain layer on Layr Cloud.
pub(super) fn api_fetch(store: &Store, ctx: &Ctx, repo: &Repo, opts: &Options, report: &mut Report) -> Result<()> {
    if main_only(opts) {
        report.omitted.push(SELECTION_OMISSION.into());
        return Ok(());
    }
    let mut skipped = false;
    let api = store.backend.api().context("not a Layr Cloud remote")?;
    for name in repo.overlay_names()? {
        let Some(info) = repo.overlay_info(&name)? else { continue };
        if info.hidden {
            continue;
        }
        if !opts.takes_layer(&name) {
            skipped = true;
            continue;
        }
        if opts.other_platform(&name, info.platform.as_deref()) {
            continue;
        }
        let mut one = || -> Result<()> {
            let scope = format!("overlays/{name}/");
            let op = open_overlay_project(ctx, repo, &name)?;
            // A new copy takes the overlay id from the first record of the layer; the records check it after.
            let project = if op.id.is_empty() {
                let segments = api.segments(&scope)?;
                let Some(first) = segments.iter().min_by_key(|s| s.first) else { return Ok(()) };
                let body =
                    api.get_segment(&scope, &first.writer, first.first, first.last)?.context("overlay segment disappeared")?;
                let line = String::from_utf8(body)?.lines().next().map(str::to_owned).context("empty overlay segment")?;
                oplog::parse_line(&line)?.record.project
            } else {
                op.id.clone()
            };
            let mut orepo = Repo { restore_from_remote: true, p: op, ctx: None };
            let mut scoped = api_layer(store, &name, &project)?;
            scoped.private_dir()?;
            let mut fetched = read_overlay(&mut scoped, ctx, repo, &mut orepo, &name, opts)?;
            super::fetch_refs(&scoped, &orepo, &mut fetched)?;
            merge(report, fetched, &name, "fetch");
            repo.after_overlay_move(ctx, &name);
            Ok(())
        };
        match one() {
            // An overlay that the fetch did not name fails alone: the fetch reports it and goes on.
            Err(e) if opts.overlays.is_none() => report.omitted.push(format!("overlay {name}: {e:#}")),
            r => r?,
        }
    }
    if skipped {
        report.omitted.push(SELECTION_OMISSION.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_fetch_excludes_known_ids_but_keeps_unknown_ones() -> Result<()> {
        let root = std::env::temp_dir().join(crate::ids::new_id());
        std::fs::create_dir_all(&root)?;
        let cleanup = crate::repo::Temp::plain(root.clone());
        let ctx = super::super::writer::tests::context(&root);
        let store = super::super::writer::tests::remote(&root, &ctx);
        super::super::writer::initialize_plain(&store, super::super::format::Mode::Private)?;
        let repo = Repo { restore_from_remote: true, p: Project::create_empty(&ctx.store, "fixture")?, ctx: None };
        let selected = Project::create_overlay(&ctx.store, "fixture%selected", &ctx.actor(), serde_json::json!({}))?;
        let excluded = Project::create_overlay(&ctx.store, "fixture%excluded", &ctx.actor(), serde_json::json!({}))?;
        let unknown = crate::ids::new_id();
        for id in [&selected.id, &excluded.id, &unknown] {
            store.backend.put_new(&format!("overlays/{id}/keys/unrelated"), vec![0])?;
        }
        let opts = Options { overlays: Some(BTreeSet::from(["selected".into()])), ..Default::default() };
        let excluded_ids = excluded_overlay_ids(&repo, &opts)?;
        assert_eq!(excluded_ids, BTreeSet::from([excluded.id.clone()]));
        // Folder-capable backends prune before listing keys, also inside a scoped backend.
        let scoped = store.backend.scoped("namespace")?;
        for id in [&selected.id, &excluded.id, &unknown] {
            scoped.put_new(&format!("overlays/{id}/keys/unrelated"), vec![0])?;
        }
        let files = root.join("remote");
        super::super::backend::FILE_REQUESTS
            .lock()
            .map_err(|_| anyhow::anyhow!("file request log poisoned"))?
            .insert(files.clone(), Vec::new());
        let objects = scoped.overlay_key_objects_filtered(|id| !excluded_ids.contains(id))?;
        let requests = super::super::backend::FILE_REQUESTS
            .lock()
            .map_err(|_| anyhow::anyhow!("file request log poisoned"))?
            .remove(&files)
            .context("file request log missing")?;
        assert_eq!(requests.len(), 2, "only selected and unknown key folders are listed: {requests:?}");
        assert!(requests.iter().all(|(operation, key)| *operation == "list" && !key.contains(&excluded.id)));
        assert_eq!(objects.len(), 2);
        assert!(objects.iter().all(|o| !o.key.contains(&excluded.id)));
        // The transport fixture lacks delimiter support, exercising the full-list fallback.
        let (backend, peer) = super::super::gateway::tests::file_transport(store.backend.clone());
        let objects = backend.overlay_key_objects_filtered(|id| !excluded_ids.contains(id))?;
        let requests = peer.finish();
        assert_eq!(requests.len(), 2, "one folder attempt and one fallback listing: {requests:?}");
        assert_eq!(objects.len(), 2);
        assert!(objects.iter().any(|o| o.key.contains(&selected.id)));
        assert!(objects.iter().any(|o| o.key.contains(&unknown)));
        assert!(objects.iter().all(|o| !o.key.contains(&excluded.id)));
        crate::free::finish(&ctx);
        drop(selected);
        drop(excluded);
        drop(repo);
        drop(store);
        let projects = ctx.store.root.join("projects");
        drop(ctx);
        // Project databases may still be mounted: remove them through the native filesystem first.
        crate::fs::remove(&projects)?;
        cleanup.discard()?;
        assert!(!root.exists(), "fixture cleanup left the temporary store behind");
        Ok(())
    }

    #[test]
    fn main_only_fetch_makes_no_overlay_requests() -> Result<()> {
        let root = std::env::temp_dir().join(crate::ids::new_id());
        std::fs::create_dir_all(&root)?;
        let cleanup = crate::repo::Temp::plain(root.clone());
        let ctx = super::super::writer::tests::context(&root);
        let mut store = super::super::writer::tests::remote(&root, &ctx);
        super::super::writer::initialize_plain(&store, super::super::format::Mode::Private)?;
        // Match the benchmark's 63 overlay folders. No matching JSON or age manifest is needed:
        // the regression is the inventory requests, before any key can be used.
        for _ in 0..63 {
            store.backend.put_new(&format!("overlays/{}/keys/unrelated", crate::ids::new_id()), vec![0])?;
        }
        let (backend, peer) = super::super::gateway::tests::file_transport(store.backend.clone());
        store.backend = backend;
        let repo = Repo { restore_from_remote: true, p: Project::create_empty(&ctx.store, "fixture")?, ctx: None };
        let opts = Options { overlays: Some(BTreeSet::from([crate::overlay::MAIN.to_string()])), ..Default::default() };
        let mut report = Report::default();
        fetch(&store, &ctx, &repo, &opts, &mut report)?;
        let requests = peer.finish();
        assert!(requests.is_empty(), "main-only fetch made overlay discovery requests: {requests:?}");
        assert_eq!(report.omitted, ["overlays outside --overlay were skipped"]);
        crate::free::finish(&ctx);
        drop(repo);
        drop(store);
        let projects = ctx.store.root.join("projects");
        drop(ctx);
        // Project databases may still be mounted: remove them through the native filesystem first.
        crate::fs::remove(&projects)?;
        cleanup.discard()?;
        assert!(!root.exists(), "fixture cleanup left the temporary store behind");
        Ok(())
    }

    #[test]
    fn only_an_overlay_that_everyone_reads_goes_to_layr_cloud_plain() {
        use crate::access::Role;
        let cache = BTreeMap::from([("machine:01a12290-0000-7000-8000-000000000001".to_string(), Role::Reader)]);
        assert!(!readable_by_all(&cache), "a cache overlay (trusted machines) stays here");
        assert!(!readable_by_all(&BTreeMap::from([("user:501".to_string(), Role::Admin)])));
        assert!(!readable_by_all(&BTreeMap::new()));
        assert!(readable_by_all(&BTreeMap::from([("*".to_string(), Role::Reader)])));
        assert!(readable_by_all(&BTreeMap::from([("*".to_string(), Role::Writer)])));
    }

    #[test]
    fn a_signer_not_trusted_yet_waits_and_another_key_fails() {
        let key = |n: u8| ed25519_dalek::SigningKey::from_bytes(&[n; 32]).verifying_key();
        let keys: BTreeMap<String, VerifyingKey> = [("a".to_string(), key(1)), ("r".to_string(), key(2))].into();
        let trusted: BTreeMap<String, VerifyingKey> = [("a".to_string(), key(1))].into();
        assert_eq!(not_trusted_yet(&keys, &trusted), Ok(BTreeSet::from(["r".to_string()])));
        let other: BTreeMap<String, VerifyingKey> = [("a".to_string(), key(1)), ("r".to_string(), key(3))].into();
        assert_eq!(not_trusted_yet(&keys, &other), Err("r".to_string()));
        assert_eq!(not_trusted_yet(&keys, &keys), Ok(BTreeSet::new()));
    }
    #[test]
    #[ignore = "invoked by t35 with its actual store and machine keys"]
    fn overlay_ciphertexts_reject_nonreader_keys() {
        // Only t35 sets these folders and keys.
        let Some(root) = std::env::var_os("LAYR_TEST_OVERLAY_DIR").map(std::path::PathBuf::from) else { return };
        let croot = std::path::PathBuf::from(std::env::var("LAYR_TEST_OVERLAY_C_ROOT").unwrap());
        let aroot = std::path::PathBuf::from(std::env::var("LAYR_TEST_OVERLAY_A_ROOT").unwrap());
        let signing = |root: &std::path::Path| {
            let bytes: [u8; 32] =
                hex::decode(std::fs::read_to_string(root.join("machine/key")).unwrap().trim()).unwrap().try_into().unwrap();
            ed25519_dalek::SigningKey::from_bytes(&bytes)
        };
        let backend = Backend::file(root.clone());
        let a = signing(&aroot);
        let c = signing(&croot);
        let aid = std::fs::read_to_string(aroot.join("machine/id")).unwrap();
        let vault =
            keys::open_machine_slot(&backend.get(&format!("slots/machine-{}.age", aid.trim())).unwrap().unwrap(), &a).unwrap();
        let mut count = 0;
        for object in backend.list("overlays/").unwrap() {
            if !object.key.ends_with(".age") {
                continue;
            }
            let body = backend.get(&object.key).unwrap().unwrap();
            assert!(keys::decrypt(&vault, &body).is_err(), "vault opened {}", object.key);
            assert!(keys::open_machine_slot(&body, &c).is_err(), "C opened {}", object.key);
            count += 1;
        }
        assert!(count >= 4, "no overlay ciphertexts checked");
        // The mount drops the paper opener after its first read. Layer identities stay in memory.
        let mut access = super::super::browse::Access {
            paper: Some(std::fs::read_to_string(root.parent().unwrap().join("paper")).unwrap()),
            ..Default::default()
        };
        let url = format!("file://{}", root.display());
        let browse = super::super::browse::Browse::open(&url, &Default::default(), &access).unwrap();
        access.identity = Some(browse.identity().to_string());
        access.paper = None;
        let mut refreshed = super::super::browse::Browse::open(&url, &Default::default(), &access).unwrap();
        let entry = refreshed.lines.iter().find(|line| line.name == "main").unwrap().files[".env"].clone();
        assert!(refreshed.read(&entry).unwrap().ends_with(b"private-epoch-one\n"));
    }

    #[test]
    #[ignore = "invoked by t35 after it removes reader B"]
    fn a_removed_reader_cannot_substitute_the_layer_recipient() {
        // Only t35 sets these folders and keys.
        let Some(root) = std::env::var_os("LAYR_TEST_OVERLAY_DIR").map(std::path::PathBuf::from) else { return };
        let aroot = std::path::PathBuf::from(std::env::var("LAYR_TEST_OVERLAY_A_ROOT").unwrap());
        let broot = std::path::PathBuf::from(std::env::var("LAYR_TEST_OVERLAY_B_ROOT").unwrap());
        let signing = |root: &std::path::Path| {
            let bytes: [u8; 32] =
                hex::decode(std::fs::read_to_string(root.join("machine/key")).unwrap().trim()).unwrap().try_into().unwrap();
            ed25519_dalek::SigningKey::from_bytes(&bytes)
        };
        let backend = Backend::file(root.clone());
        let mut published: Vec<_> = backend
            .list("overlays/")
            .unwrap()
            .into_iter()
            .filter(|o| o.key.contains("/keys/"))
            .map(|o| {
                let line = String::from_utf8(backend.get(&o.key).unwrap().unwrap()).unwrap();
                oplog::parse_line(&line).unwrap().record
            })
            .collect();
        published.sort_by(|a, b| (a.time, &a.machine, a.seq).cmp(&(b.time, &b.machine, b.seq)));
        let original = published.last().unwrap();
        let key: Key = serde_json::from_value(original.data.clone()).unwrap();
        let aid = std::fs::read_to_string(aroot.join("machine/id")).unwrap();
        let bid = std::fs::read_to_string(broot.join("machine/id")).unwrap().trim().to_string();
        let scoped = backend.scoped(&format!("overlays/{}/epochs/{}", key.overlay, key.epoch)).unwrap();
        let identity = keys::open_machine_slot(
            &scoped.get(&format!("slots/machine-{}.age", aid.trim())).unwrap().unwrap(),
            &signing(&aroot),
        )
        .unwrap();
        let malicious_identity = keys::generate_identity();
        let mut forged = original.clone();
        forged.id = crate::ids::new_id();
        forged.machine = bid.clone();
        forged.seq = 1000000;
        forged.time = crate::ids::now_ms() + 1;
        forged.data["recipient"] = serde_json::json!(keys::recipient_of(&malicious_identity).unwrap());
        forged.data["epoch"] = serde_json::json!(crate::ids::new_id());
        let forged_line = oplog::sign_line(&forged, &signing(&broot)).unwrap();
        let path = format!("overlays/{}/keys/{}-{}.json", key.overlay, forged.data["epoch"].as_str().unwrap(), forged.id);
        assert!(backend.put_new(&path, forged_line.into_bytes()).unwrap());
        let output = std::process::Command::new(std::env::var("LAYR_TEST_BINARY").unwrap())
            .args(["--project", "project", "push", "archive", "--json"])
            .env("LAYR_ROOT", &aroot)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(report["omitted"].as_array().unwrap().iter().any(|v| v.as_str().unwrap().contains(&bid)), "{report}");
        let records = reader::records(&scoped, &identity, &key.overlay).unwrap();
        let mut source = reader::Reader::new(&scoped, &identity, &records.keys);
        let mut found = false;
        for (state, attempt) in reader::attempts(&scoped).unwrap() {
            let (_, _, tree) = source.tree(&state, &attempt).unwrap();
            if let Some(entry) = tree.files.get(".env") {
                found |= source.read(entry).unwrap().ends_with(b"private-after-forgery\n");
            }
        }
        assert!(found, "A did not encrypt its new state to the manager's key");
        for object in scoped.list("states/").unwrap() {
            assert!(keys::decrypt(&malicious_identity, &scoped.get(&object.key).unwrap().unwrap()).is_err());
        }
    }

    #[test]
    fn a_key_record_binds_the_parent_store_overlay_and_signer() {
        let signer = ed25519_dalek::SigningKey::from_bytes(&[8; 32]);
        let machine = crate::ids::new_id();
        let parent = crate::ids::new_id();
        let store = keys::recipient_of(&keys::generate_identity()).unwrap();
        let overlay = crate::ids::new_id();
        let mut rec = Record::untrusted_preview("overlay.key");
        rec.id = crate::ids::new_id();
        rec.machine = machine.clone();
        rec.project = overlay.clone();
        rec.seq = 2;
        rec.time = 1;
        rec.data = serde_json::to_value(Key {
            hidden: false,
            overlay,
            name: "private".into(),
            epoch: crate::ids::new_id(),
            parent: parent.clone(),
            store: store.clone(),
            recipient: keys::recipient_of(&keys::generate_identity()).unwrap(),
            readers: BTreeMap::new(),
            revocation: None,
            access_mode: layr_store::epochs::Mode::Private,
        })
        .unwrap();
        let line = oplog::sign_line(&rec, &signer).unwrap();
        let trusted = BTreeMap::from([(machine, signer.verifying_key())]);
        assert!(parse(&line, &parent, &store, &trusted).is_ok());
        assert!(parse(&line, &crate::ids::new_id(), &store, &trusted).is_err());
        assert!(parse(&line, &parent, "age1other", &trusted).is_err());
        assert!(parse(&line, &parent, &store, &BTreeMap::new()).is_err());
        rec.data["recipient"] = serde_json::json!(keys::recipient_of(&keys::generate_identity()).unwrap());
        let changed = line.replace(
            &serde_json::from_str::<serde_json::Value>(&line).unwrap()["r"]["data"]["recipient"].as_str().unwrap().to_string(),
            rec.data["recipient"].as_str().unwrap(),
        );
        assert!(parse(&changed, &parent, &store, &trusted).is_err());
    }

    #[test]
    fn a_key_before_its_creator_record_is_skipped_and_the_fetch_goes_on() {
        let signer = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
        let machine = crate::ids::new_id();
        let parent = crate::ids::new_id();
        let store = keys::recipient_of(&keys::generate_identity()).unwrap();
        let mut rec = Record::untrusted_preview("overlay.key");
        rec.id = crate::ids::new_id();
        rec.machine = machine.clone();
        rec.project = crate::ids::new_id();
        rec.seq = 2;
        rec.time = 1;
        rec.data = serde_json::to_value(Key {
            hidden: false,
            overlay: rec.project.clone(),
            name: "fresh".into(),
            epoch: crate::ids::new_id(),
            parent: parent.clone(),
            store: store.clone(),
            recipient: keys::recipient_of(&keys::generate_identity()).unwrap(),
            readers: BTreeMap::new(),
            revocation: None,
            access_mode: layr_store::epochs::Mode::Private,
        })
        .unwrap();
        let line = oplog::sign_line(&rec, &signer).unwrap();
        let trusted = BTreeMap::from([(machine, signer.verifying_key())]);
        let object = parse(&line, &parent, &store, &trusted).unwrap().object();
        let root = std::env::temp_dir().join(crate::ids::new_id());
        let backend = Backend::file(root.clone());
        backend.put_new(&object, format!("{line}\n").into_bytes()).unwrap();
        let objects = backend.list("overlays/").unwrap();
        let (found, refused) = published_objects(&backend, None, &parent, &store, &trusted, &BTreeMap::new(), objects).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(found.is_empty());
        assert_eq!(refused, vec!["overlay fresh: skipped overlay.key: no creator authority yet".to_string()]);
    }
}
