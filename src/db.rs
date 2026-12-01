//! The metadata store of a rubble folder: an [iroh-docs] replica whose
//! entry values live in an [iroh-blobs] store, both under `.mbr/db/`, laid
//! out as iroh-docs' own `Docs::persistent` would. Devices sharing a folder
//! each keep a replica of the same namespace and sync them ([`Shared`],
//! [`crate::peers`]).
//!
//! An iroh-docs entry is identified by `(key, author)`, each device writing
//! as its own author, and a newer entry replaces an older one with the same
//! key and author. Writing an entry also deletes the same author's entries
//! whose keys it prefixes, so every key segment here ends with a NUL byte:
//! no key is ever a prefix of another. An empty entry is a deletion. Reads
//! take the newest entry of each key, whichever device wrote it, so the
//! last write wins everywhere, deletions included.
//!
//! Keys (segments shown separated by `/`, each actually NUL-terminated):
//!
//! ```text
//! setting/<key>                 → value
//! device/<endpoint-id>          → name
//! remote/<name>                 → JSON (RemoteRecord)
//! local/<author>/remote/<name>  → JSON (RemoteRecord)  this device's only
//! local/<author>/on/<remote>/<sha256> → "1"            the same for locations
//! blob/<sha256>/<size>          → "1"
//! on/<remote>/<sha256>          → "1"   the blob is stored on the remote
//! path/<path>/<µs>/<sha256|->   → "1"   from then on, the path names the blob ("-": nothing)
//! tag/<sha256>/<tag>            → "1"   the blob is tagged so
//! date/<sha256>                 → JSON (BlobDate)  the blob's own date
//! field/<sha256>/<key>          → value            a structured field of the blob
//! ```
//!
//! Remotes of the `local` backend (a disk or directory) are particular to
//! the machine that set them up, so they and their locations live under
//! `local/<author>/…`: other devices ignore those entries and don't
//! exchange their values.
//!
//! Everything but settings, devices, remotes, dates and fields is carried by
//! the key itself, with the same one-byte value. Dates and fields have a value
//! of their own so that the last write wins, like any other entry: were
//! they in the key, two devices setting different ones would each keep
//! theirs. A path's history is a log of events that are never rewritten:
//! each event closes the path's previous one.
//!
//! The whole store is read into memory on open and kept in step with every
//! write, so reads never touch the disk; entries a sync brought in show
//! once the store is read again ([`Db::reload`]).
//!
//! [iroh-docs]: https://docs.rs/iroh-docs
//! [iroh-blobs]: https://docs.rs/iroh-blobs

use iroh_blobs::store::fs::FsStore;
use iroh_docs::store::Query;
use iroh_docs::store::fs::Store as DocStore;
use iroh_docs::sync::ProtocolMessage;
use iroh_docs::{Author, AuthorId, Capability, NamespaceId, NamespaceSecret, SyncOutcome};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

/// The iroh-docs store, inside the database directory.
const DOCS_FILE: &str = "docs.redb";
/// This device's author id, as iroh-docs' `Docs::persistent` keeps it.
const AUTHOR_FILE: &str = "default-author";
/// The iroh-blobs store holding entry values, inside the database directory.
const BLOBS_DIR: &str = "blobs";
/// The value of entries that carry everything in their key.
const MARKER: &[u8] = b"1";
/// The blob store tag keeping [`MARKER`].
const MARKER_TAG: &[u8] = b"marker";
/// The path event segment meaning "the path names nothing any more".
const REMOVED: &str = "-";

pub struct Db {
    rt: tokio::runtime::Runtime,
    shared: Shared,
    author: Author,
    /// The hash of [`MARKER`], stored once.
    marker: iroh_blobs::Hash,
    cache: Cache,
    /// Inside [`Db::batch`]: writes are committed when it ends.
    batching: bool,
    /// The last path event timestamp handed out (µs), to keep them unique.
    clock: u64,
}

/// One name a path held: from `added_at` until `removed_at` (unix seconds).
#[derive(Debug, Clone)]
pub struct PathRecord {
    pub path: String,
    pub hash: String,
    pub added_at: i64,
    pub removed_at: Option<i64>,
}

impl PathRecord {
    pub fn is_active(&self) -> bool {
        self.removed_at.is_none()
    }
}

/// A content-addressed blob the folder knows of.
#[derive(Debug, Clone)]
pub struct BlobRecord {
    pub hash: String,
    pub size: u64,
}

/// A remote, as the rest of mbr uses it.
#[derive(Debug, Clone)]
pub struct Remote {
    pub name: String,
    /// rclone destination this remote maps to, e.g. `_crypt-mbr-drive:`.
    pub target: String,
}

/// Everything known about a remote: enough to write its rclone settings
/// again (see [`crate::remotes::render_config`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteRecord {
    /// rclone backend of the storage itself (`drive`, `s3`, `local`, …).
    pub backend: String,
    /// The bucket, share or folder named when setting it up.
    pub spec: String,
    /// Wrapped in a crypt layer keyed with the master password.
    pub encrypt: bool,
    /// Receives metadata backups.
    #[serde(default)]
    pub metadata_backup: bool,
    /// The settings of the storage's rclone section, besides its `type`,
    /// exactly as they are in `rclone.conf` (secrets obscured).
    #[serde(default)]
    pub config: BTreeMap<String, String>,
}

impl RemoteRecord {
    fn target(&self, name: &str) -> String {
        crate::remotes::Layout {
            name: name.to_owned(),
            encrypt: self.encrypt,
        }
        .target()
    }
}

/// One event in a path's history.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PathEvent {
    /// When it happened (unix µs).
    pub at: u64,
    /// The blob the path names from then on; none once it is removed.
    pub hash: Option<String>,
}

/// When a blob's content dates from, as opposed to when it was added: a
/// moment, give or take `uncertainty` seconds (see [`crate::meta`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobDate {
    /// Unix seconds.
    pub at: i64,
    #[serde(default)]
    pub uncertainty: u64,
}

/// What the user said about a blob: tags, its date, structured fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobMeta {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub tags: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<BlobDate>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, String>,
}

impl BlobMeta {
    pub fn is_empty(&self) -> bool {
        self.tags.is_empty() && self.date.is_none() && self.fields.is_empty()
    }
}

/// The whole metadata, as backed up (see [`Db::export`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dump {
    pub settings: BTreeMap<String, String>,
    pub remotes: BTreeMap<String, RemoteRecord>,
    /// Blob sizes by hash.
    pub blobs: BTreeMap<String, u64>,
    /// The blobs stored on each remote.
    pub locations: BTreeMap<String, BTreeSet<String>>,
    /// Every path's history, oldest event first.
    pub paths: BTreeMap<String, Vec<PathEvent>>,
    /// Tags, dates and fields, by blob hash.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub meta: BTreeMap<String, BlobMeta>,
}

/// The store as a sync with another device sees it: shared between the
/// [`Db`] and the threads syncing it (see [`crate::peers`]).
#[derive(Clone)]
pub struct Shared {
    docs: Arc<tokio::sync::Mutex<Docs>>,
    blobs: FsStore,
    /// This device's author: its local-only entries are keyed by it.
    author: Author,
}

struct Docs {
    store: DocStore,
    /// The folder's namespace: its only replica.
    namespace: NamespaceId,
}

/// The store, in memory.
#[derive(Default)]
struct Cache {
    settings: BTreeMap<String, String>,
    /// Devices that announced themselves in this folder, by endpoint id.
    devices: BTreeMap<String, String>,
    remotes: BTreeMap<String, RemoteRecord>,
    /// Every size recorded for each blob (normally exactly one).
    blobs: BTreeMap<String, BTreeSet<u64>>,
    /// `(hash, remote)` pairs.
    locations: BTreeSet<(String, String)>,
    paths: BTreeMap<String, Vec<PathEvent>>,
    /// Only blobs with some metadata have an entry.
    meta: BTreeMap<String, BlobMeta>,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// A key made of `segments`, each NUL-terminated.
fn key(segments: &[&str]) -> Vec<u8> {
    let mut key = Vec::new();
    for segment in segments {
        key.extend_from_slice(segment.as_bytes());
        key.push(0);
    }
    key
}

/// The segments of a key made by [`key`].
fn segments(key: &[u8]) -> Option<Vec<&str>> {
    let body = key.strip_suffix(&[0])?;
    body.split(|&b| b == 0)
        .map(|s| std::str::from_utf8(s).ok())
        .collect()
}

/// Whether a remote is local to the machine that set it up: a disk or
/// directory, whose path and contents aren't shared with other devices.
fn is_local_record(record: &RemoteRecord) -> bool {
    record.backend == "local"
}

/// The key of a local-only entry of `author`: `local/<author>/<rest>`.
fn local_key(author: &str, rest: &[&str]) -> Vec<u8> {
    let mut segments = vec!["local", author];
    segments.extend_from_slice(rest);
    key(&segments)
}

/// A segment may not hold the separator.
fn check_segment(s: &str) -> Result<(), String> {
    if s.contains('\0') {
        return Err(format!("{s:?} contains a NUL byte"));
    }
    Ok(())
}

fn random_bytes() -> [u8; 32] {
    use argon2::password_hash::rand_core::{OsRng, RngCore};
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    bytes
}

fn now_micros() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

fn seconds(micros: u64) -> i64 {
    (micros / 1_000_000) as i64
}

impl Db {
    /// Open the store in the directory `dir`, creating it if need be.
    pub fn open(dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(err)?;
        let mut docs = DocStore::persistent(dir.join(DOCS_FILE)).map_err(err)?;
        let blobs = rt
            .block_on(FsStore::load(dir.join(BLOBS_DIR)))
            .map_err(err)?;

        let existing = docs
            .list_namespaces()
            .map_err(err)?
            .next()
            .transpose()
            .map_err(err)?;
        let namespace = match existing {
            Some((id, _)) => id,
            None => {
                let secret = NamespaceSecret::from_bytes(&random_bytes());
                let id = secret.id();
                docs.new_replica(secret).map_err(err)?;
                id
            }
        };

        let author_file = dir.join(AUTHOR_FILE);
        let saved = match std::fs::read_to_string(&author_file) {
            Ok(text) => {
                let id: AuthorId = text.trim().parse().map_err(err)?;
                docs.get_author(&id).map_err(err)?
            }
            Err(_) => None,
        };
        let author = match saved {
            Some(author) => author,
            None => {
                let author = Author::from_bytes(&random_bytes());
                docs.import_author(author.clone()).map_err(err)?;
                std::fs::write(&author_file, author.id().to_string())
                    .map_err(|e| format!("cannot write {}: {e}", author_file.display()))?;
                author
            }
        };

        let marker = rt
            .block_on(blobs.add_bytes(MARKER).with_named_tag(MARKER_TAG))
            .map_err(err)?
            .hash;
        let mut db = Self {
            rt,
            shared: Shared {
                docs: Arc::new(tokio::sync::Mutex::new(Docs {
                    store: docs,
                    namespace,
                })),
                blobs,
                author: author.clone(),
            },
            author,
            marker,
            cache: Cache::default(),
            batching: false,
            clock: 0,
        };
        db.reload()?;
        Ok(db)
    }

    /// The shared half of the store, for syncing it with other devices.
    pub fn shared(&self) -> Shared {
        self.shared.clone()
    }

    fn docs(&self) -> tokio::sync::MutexGuard<'_, Docs> {
        self.shared.docs.blocking_lock()
    }

    /// The value of the entry with `hash`, if this device has it yet.
    fn value_bytes(&self, hash: iroh_blobs::Hash, what: &str) -> Option<Vec<u8>> {
        match self.rt.block_on(self.shared.blobs.get_bytes(hash)) {
            Ok(bytes) => Some(bytes.to_vec()),
            Err(e) => {
                log::debug!("value of {what:?} not available yet: {e}");
                None
            }
        }
    }

    /// Read the whole store into memory again.
    pub fn reload(&mut self) -> Result<(), String> {
        let me = self.author.id().to_string();
        let mut cache = Cache::default();
        let mut settings: Vec<(String, iroh_blobs::Hash)> = Vec::new();
        let mut devices: Vec<(String, iroh_blobs::Hash)> = Vec::new();
        let mut remotes: Vec<(String, iroh_blobs::Hash, AuthorId)> = Vec::new();
        let mut local_remotes: Vec<(String, iroh_blobs::Hash)> = Vec::new();
        let mut locations: Vec<(String, String, AuthorId)> = Vec::new();
        let mut local_locations: Vec<(String, String)> = Vec::new();
        let mut dates: Vec<(String, iroh_blobs::Hash)> = Vec::new();
        let mut fields: Vec<(String, String, iroh_blobs::Hash)> = Vec::new();
        // The newest entry of every key, whoever wrote it.
        let entries: Vec<_> = {
            let mut docs = self.docs();
            let namespace = docs.namespace;
            docs.store
                .get_many(namespace, Query::single_latest_per_key().build())
                .map_err(err)?
                .collect::<Result<_, _>>()
                .map_err(err)?
        };
        for entry in entries {
            let Some(parts) = segments(entry.key()) else {
                continue;
            };
            match parts[..] {
                ["setting", name] => settings.push((name.to_owned(), entry.content_hash())),
                ["device", id] => devices.push((id.to_owned(), entry.content_hash())),
                ["remote", name] => {
                    remotes.push((name.to_owned(), entry.content_hash(), entry.author()))
                }
                // Local remotes and where their blobs are stay on the device
                // that made them: other devices ignore these entries.
                ["local", author, "remote", name] if author == me.as_str() => {
                    local_remotes.push((name.to_owned(), entry.content_hash()));
                }
                ["local", author, "on", remote, hash] if author == me.as_str() => {
                    local_locations.push((remote.to_owned(), hash.to_owned()));
                }
                ["blob", hash, size] => {
                    if let Ok(size) = size.parse() {
                        cache.blobs.entry(hash.to_owned()).or_default().insert(size);
                    }
                }
                ["on", remote, hash] => {
                    locations.push((remote.to_owned(), hash.to_owned(), entry.author()))
                }
                ["path", path, at, hash] => {
                    let Ok(at) = at.parse() else { continue };
                    let hash = (hash != REMOVED).then(|| hash.to_owned());
                    cache
                        .paths
                        .entry(path.to_owned())
                        .or_default()
                        .push(PathEvent { at, hash });
                    self.clock = self.clock.max(at);
                }
                ["tag", hash, tag] => {
                    let meta = cache.meta.entry(hash.to_owned()).or_default();
                    meta.tags.insert(tag.to_owned());
                }
                ["date", hash] => dates.push((hash.to_owned(), entry.content_hash())),
                ["field", hash, name] => {
                    fields.push((hash.to_owned(), name.to_owned(), entry.content_hash()))
                }
                _ => {}
            }
        }

        for (name, hash) in settings {
            let Some(bytes) = self.value_bytes(hash, &name) else {
                continue;
            };
            cache
                .settings
                .insert(name, String::from_utf8_lossy(&bytes).into_owned());
        }

        for (id, hash) in devices {
            let Some(bytes) = self.value_bytes(hash, &id) else {
                continue;
            };
            cache
                .devices
                .insert(id, String::from_utf8_lossy(&bytes).into_owned());
        }

        for (hash, value) in dates {
            let Some(bytes) = self.value_bytes(value, &hash) else {
                continue;
            };
            match serde_json::from_slice(&bytes) {
                Ok(date) => cache.meta.entry(hash).or_default().date = Some(date),
                Err(e) => log::warn!("ignoring the unreadable date of {hash}: {e}"),
            }
        }
        for (hash, name, value) in fields {
            let Some(bytes) = self.value_bytes(value, &name) else {
                continue;
            };
            cache
                .meta
                .entry(hash)
                .or_default()
                .fields
                .insert(name, String::from_utf8_lossy(&bytes).into_owned());
        }

        // Remotes kept in the shared metadata. A local one written by an
        // earlier version (under a plain `remote/` key) is moved to this
        // device's own key; one from another device is ignored.
        let mut migrate_remotes = Vec::new();
        for (name, hash, author) in remotes {
            let Some(bytes) = self.value_bytes(hash, &name) else {
                continue;
            };
            let record: RemoteRecord = match serde_json::from_slice(&bytes) {
                Ok(record) => record,
                Err(e) => {
                    log::warn!("ignoring unreadable remote '{name}': {e}");
                    continue;
                }
            };
            if is_local_record(&record) {
                if author.to_string() == me {
                    cache.remotes.insert(name.clone(), record);
                    migrate_remotes.push(name);
                }
            } else {
                cache.remotes.insert(name, record);
            }
        }
        for (name, hash) in local_remotes {
            let Some(bytes) = self.value_bytes(hash, &name) else {
                continue;
            };
            match serde_json::from_slice(&bytes) {
                Ok(record) => {
                    cache.remotes.insert(name, record);
                }
                Err(e) => log::warn!("ignoring unreadable local remote '{name}': {e}"),
            }
        }

        // Blob locations, only for remotes this device knows. A local
        // remote's locations count only when this device wrote them.
        let mut migrate_locations = Vec::new();
        for (remote, hash, author) in locations {
            let Some(record) = cache.remotes.get(&remote) else {
                continue;
            };
            if is_local_record(record) {
                if author.to_string() == me {
                    cache.locations.insert((hash.clone(), remote.clone()));
                    migrate_locations.push((remote, hash));
                }
            } else {
                cache.locations.insert((hash, remote));
            }
        }
        for (remote, hash) in local_locations {
            if cache.remotes.get(&remote).is_some_and(is_local_record) {
                cache.locations.insert((hash, remote));
            }
        }

        if !migrate_remotes.is_empty() || !migrate_locations.is_empty() {
            self.batch(|db| {
                for name in &migrate_remotes {
                    let record = cache
                        .remotes
                        .get(name)
                        .ok_or_else(|| format!("remote '{name}' vanished"))?;
                    let json = serde_json::to_vec(record).map_err(err)?;
                    db.put(&local_key(&me, &["remote", name]), &json)?;
                    db.delete(&key(&["remote", name]))?;
                }
                for (remote, hash) in &migrate_locations {
                    db.put(&local_key(&me, &["on", remote, hash]), MARKER)?;
                    db.delete(&key(&["on", remote, hash]))?;
                }
                Ok(())
            })?;
        }

        for events in cache.paths.values_mut() {
            events.sort();
        }
        self.cache = cache;
        Ok(())
    }

    // ── writing entries ──

    /// Set `key` to `value`, keeping the value in the blob store under a tag
    /// named after the key (so it is never garbage collected).
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), String> {
        let hash = if value == MARKER {
            self.marker
        } else {
            self.rt
                .block_on(
                    self.shared
                        .blobs
                        .add_bytes(value.to_vec())
                        .with_named_tag(key),
                )
                .map_err(err)?
                .hash
        };
        {
            let mut docs = self.docs();
            let namespace = docs.namespace;
            let mut replica = docs.store.open_replica(&namespace).map_err(err)?;
            self.rt
                .block_on(replica.insert(key, &self.author, hash, value.len() as u64))
                .map_err(err)?;
        }
        self.commit()
    }

    /// Delete `key` (for every device: the deletion is the newest entry).
    fn delete(&mut self, key: &[u8]) -> Result<(), String> {
        {
            let mut docs = self.docs();
            let namespace = docs.namespace;
            let mut replica = docs.store.open_replica(&namespace).map_err(err)?;
            self.rt
                .block_on(replica.delete_prefix(key, &self.author))
                .map_err(err)?;
        }
        if value_tagged(key) {
            self.rt
                .block_on(self.shared.blobs.tags().delete(key))
                .map_err(err)?;
        }
        self.commit()
    }

    /// Commit what was written, unless a batch is running.
    fn commit(&mut self) -> Result<(), String> {
        if self.batching {
            return Ok(());
        }
        self.docs().store.flush().map_err(err)?;
        self.rt.block_on(self.shared.blobs.sync_db()).map_err(err)
    }

    /// Run `f`, committing its writes once at the end (much faster than
    /// one by one). Not a transaction: writes made before an error stay.
    pub fn batch<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let nested = std::mem::replace(&mut self.batching, true);
        let result = f(self);
        self.batching = nested;
        let committed = self.commit();
        let value = result?;
        committed.map(|()| value)
    }

    /// A timestamp for a new path event: now, but always after the last.
    fn tick(&mut self) -> u64 {
        self.clock = now_micros().max(self.clock + 1);
        self.clock
    }

    // ── paths ──

    /// Every name ever recorded, active and removed alike, ordered by path
    /// and then by when it was added.
    pub fn list_paths(&mut self) -> Result<Vec<PathRecord>, String> {
        Ok(self
            .cache
            .paths
            .iter()
            .flat_map(|(path, events)| records(path, events))
            .collect())
    }

    /// The active record for `path`, if any.
    pub fn active_path(&mut self, path: &str) -> Result<Option<PathRecord>, String> {
        Ok(self
            .cache
            .paths
            .get(path)
            .and_then(|events| records(path, events).pop())
            .filter(PathRecord::is_active))
    }

    /// From now on, `path` names `hash` (closing what it named before).
    pub fn insert_path(&mut self, path: &str, hash: &str) -> Result<(), String> {
        let at = self.tick();
        self.record_path_event(path, at, Some(hash))
    }

    /// From now on, `path` names nothing.
    pub fn remove_path(&mut self, path: &str) -> Result<(), String> {
        let at = self.tick();
        self.record_path_event(path, at, None)
    }

    fn record_path_event(&mut self, path: &str, at: u64, hash: Option<&str>) -> Result<(), String> {
        check_segment(path)?;
        let stamp = format!("{at:020}");
        let named = hash.unwrap_or(REMOVED);
        check_segment(named)?;
        self.put(&key(&["path", path, &stamp, named]), MARKER)?;
        let events = self.cache.paths.entry(path.to_owned()).or_default();
        events.push(PathEvent {
            at,
            hash: hash.map(str::to_owned),
        });
        events.sort();
        Ok(())
    }

    // ── blobs ──

    /// Record blob `hash` with `size`, replacing any other size recorded.
    pub fn upsert_blob(&mut self, hash: &str, size: u64) -> Result<(), String> {
        check_segment(hash)?;
        let known = self.cache.blobs.get(hash).cloned().unwrap_or_default();
        if known.len() == 1 && known.contains(&size) {
            return Ok(());
        }
        self.put(&key(&["blob", hash, &size.to_string()]), MARKER)?;
        for old in known.iter().filter(|&&s| s != size) {
            self.delete(&key(&["blob", hash, &old.to_string()]))?;
        }
        self.cache
            .blobs
            .insert(hash.to_owned(), BTreeSet::from([size]));
        Ok(())
    }

    /// Forget a blob entirely: its size, every remote record and its
    /// metadata. Path events naming it stay, as history.
    pub fn forget_blob(&mut self, hash: &str) -> Result<(), String> {
        for size in self.cache.blobs.remove(hash).unwrap_or_default() {
            self.delete(&key(&["blob", hash, &size.to_string()]))?;
        }
        for remote in self.remotes_for_blob(hash)? {
            self.unset_blob_on_remote(hash, &remote)?;
        }
        let meta = self.blob_meta(hash);
        for tag in &meta.tags {
            self.remove_tag(hash, tag)?;
        }
        self.set_date(hash, None)?;
        for name in meta.fields.keys() {
            self.set_field(hash, name, None)?;
        }
        Ok(())
    }

    /// Forget a blob and every name it ever had: each event that made a
    /// path name it now makes the path name nothing, from the same moment
    /// on. The rest of each path's history stays as it was.
    pub fn erase_blob(&mut self, hash: &str) -> Result<(), String> {
        self.batch(|db| {
            let named: Vec<(String, u64)> = db
                .cache
                .paths
                .iter()
                .flat_map(|(path, events)| {
                    events
                        .iter()
                        .filter(|e| e.hash.as_deref() == Some(hash))
                        .map(|e| (path.clone(), e.at))
                })
                .collect();
            for (path, at) in named {
                let stamp = format!("{at:020}");
                db.put(&key(&["path", &path, &stamp, REMOVED]), MARKER)?;
                db.delete(&key(&["path", &path, &stamp, hash]))?;
                let events = db.cache.paths.entry(path).or_default();
                for event in events.iter_mut().filter(|e| e.at == at) {
                    event.hash = None;
                }
            }
            db.forget_blob(hash)
        })
    }

    pub fn has_blob(&mut self, hash: &str) -> Result<bool, String> {
        Ok(self.cache.blobs.contains_key(hash))
    }

    pub fn list_blobs(&mut self) -> Result<Vec<BlobRecord>, String> {
        Ok(self
            .cache
            .blobs
            .iter()
            .filter_map(|(hash, sizes)| {
                Some(BlobRecord {
                    hash: hash.clone(),
                    size: *sizes.last()?,
                })
            })
            .collect())
    }

    /// Every hash the store knows of: recorded blobs, and blobs any path
    /// (current or past) ever named.
    pub fn known_hashes(&mut self) -> Result<Vec<String>, String> {
        let mut known: BTreeSet<String> = self.cache.blobs.keys().cloned().collect();
        for events in self.cache.paths.values() {
            known.extend(events.iter().filter_map(|e| e.hash.clone()));
        }
        Ok(known.into_iter().collect())
    }

    // ── tags, dates, fields ──

    /// The metadata of `hash` (empty if it has none).
    pub fn blob_meta(&self, hash: &str) -> BlobMeta {
        self.cache.meta.get(hash).cloned().unwrap_or_default()
    }

    /// The metadata of every blob that has some, by hash.
    pub fn all_meta(&self) -> &BTreeMap<String, BlobMeta> {
        &self.cache.meta
    }

    /// Every tag in use, with how many blobs have it.
    pub fn tags(&self) -> BTreeMap<String, usize> {
        let mut tags = BTreeMap::new();
        for tag in self.cache.meta.values().flat_map(|m| &m.tags) {
            *tags.entry(tag.clone()).or_default() += 1;
        }
        tags
    }

    /// Every field name in use, with how many blobs have it.
    pub fn field_names(&self) -> BTreeMap<String, usize> {
        let mut names = BTreeMap::new();
        for name in self.cache.meta.values().flat_map(|m| m.fields.keys()) {
            *names.entry(name.clone()).or_default() += 1;
        }
        names
    }

    /// Drop the cached metadata of `hash` once there is none left.
    fn tidy_meta(&mut self, hash: &str) {
        if self.cache.meta.get(hash).is_some_and(BlobMeta::is_empty) {
            self.cache.meta.remove(hash);
        }
    }

    pub fn add_tag(&mut self, hash: &str, tag: &str) -> Result<(), String> {
        check_segment(hash)?;
        check_segment(tag)?;
        if tag.is_empty() {
            return Err("a tag can't be empty".to_owned());
        }
        if self
            .cache
            .meta
            .get(hash)
            .is_some_and(|m| m.tags.contains(tag))
        {
            return Ok(());
        }
        self.put(&key(&["tag", hash, tag]), MARKER)?;
        let meta = self.cache.meta.entry(hash.to_owned()).or_default();
        meta.tags.insert(tag.to_owned());
        Ok(())
    }

    pub fn remove_tag(&mut self, hash: &str, tag: &str) -> Result<(), String> {
        if !self
            .cache
            .meta
            .get(hash)
            .is_some_and(|m| m.tags.contains(tag))
        {
            return Ok(());
        }
        self.delete(&key(&["tag", hash, tag]))?;
        if let Some(meta) = self.cache.meta.get_mut(hash) {
            meta.tags.remove(tag);
        }
        self.tidy_meta(hash);
        Ok(())
    }

    /// Set the date of `hash`, or clear it.
    pub fn set_date(&mut self, hash: &str, date: Option<BlobDate>) -> Result<(), String> {
        check_segment(hash)?;
        let current = self.cache.meta.get(hash).and_then(|m| m.date);
        if current == date {
            return Ok(());
        }
        let k = key(&["date", hash]);
        match date {
            Some(date) => self.put(&k, &serde_json::to_vec(&date).map_err(err)?)?,
            None => self.delete(&k)?,
        }
        self.cache.meta.entry(hash.to_owned()).or_default().date = date;
        self.tidy_meta(hash);
        Ok(())
    }

    /// Set the field `name` of `hash` to `value`, or clear it.
    pub fn set_field(&mut self, hash: &str, name: &str, value: Option<&str>) -> Result<(), String> {
        check_segment(hash)?;
        check_segment(name)?;
        if name.is_empty() {
            return Err("a field needs a name".to_owned());
        }
        let current = self
            .cache
            .meta
            .get(hash)
            .and_then(|m| m.fields.get(name))
            .map(String::as_str);
        if current == value {
            return Ok(());
        }
        let k = key(&["field", hash, name]);
        match value {
            Some(value) => {
                self.put(&k, value.as_bytes())?;
                let meta = self.cache.meta.entry(hash.to_owned()).or_default();
                meta.fields.insert(name.to_owned(), value.to_owned());
            }
            None => {
                self.delete(&k)?;
                if let Some(meta) = self.cache.meta.get_mut(hash) {
                    meta.fields.remove(name);
                }
                self.tidy_meta(hash);
            }
        }
        Ok(())
    }

    // ── remotes ──

    /// Record a new remote.
    pub fn add_remote(&mut self, name: &str, record: &RemoteRecord) -> Result<(), String> {
        if self.cache.remotes.contains_key(name) {
            return Err(format!("remote '{name}' already exists"));
        }
        self.set_remote_record(name, record)
    }

    /// The key of a local-only entry of this device.
    fn local_key(&self, rest: &[&str]) -> Vec<u8> {
        local_key(&self.author.id().to_string(), rest)
    }

    /// Move where `name`'s blobs are recorded, when it becomes local or
    /// stops being so.
    fn move_locations(&mut self, name: &str, to_local: bool) -> Result<(), String> {
        let hashes: Vec<String> = self
            .cache
            .locations
            .iter()
            .filter(|(_, remote)| remote == name)
            .map(|(hash, _)| hash.clone())
            .collect();
        for hash in hashes {
            if to_local {
                self.put(&self.local_key(&["on", name, &hash]), MARKER)?;
                self.delete(&key(&["on", name, &hash]))?;
            } else {
                self.put(&key(&["on", name, &hash]), MARKER)?;
                self.delete(&self.local_key(&["on", name, &hash]))?;
            }
        }
        Ok(())
    }

    /// Replace everything recorded about remote `name`.
    pub fn set_remote_record(&mut self, name: &str, record: &RemoteRecord) -> Result<(), String> {
        check_segment(name)?;
        if self.cache.remotes.get(name) == Some(record) {
            return Ok(());
        }
        let was_local = self.cache.remotes.get(name).is_some_and(is_local_record);
        let now_local = is_local_record(record);
        if was_local != now_local {
            self.move_locations(name, now_local)?;
        }
        let json = serde_json::to_vec(record).map_err(err)?;
        if now_local {
            // A local remote's path and contents are this machine's: keep
            // it out of the shared metadata, under this device's own key.
            if !was_local {
                self.delete(&key(&["remote", name]))?;
            }
            self.put(&self.local_key(&["remote", name]), &json)?;
        } else {
            if was_local {
                self.delete(&self.local_key(&["remote", name]))?;
            }
            self.put(&key(&["remote", name]), &json)?;
        }
        self.cache.remotes.insert(name.to_owned(), record.clone());
        Ok(())
    }

    /// Forget remote `name` and which blobs it stores.
    pub fn remove_remote(&mut self, name: &str) -> Result<(), String> {
        if !self.cache.remotes.contains_key(name) {
            return Err(format!("no remote named '{name}'"));
        }
        let local = self.cache.remotes.get(name).is_some_and(is_local_record);
        self.batch(|db| {
            for hash in db.blobs_on_remote(name)? {
                db.unset_blob_on_remote(&hash, name)?;
            }
            // Delete both keys, in case a local remote still has the old
            // shared key from before it was kept apart.
            db.delete(&key(&["remote", name]))?;
            db.delete(&db.local_key(&["remote", name]))?;
            if local {
                db.delete(&db.local_key(&["on", name]))?;
            }
            db.cache.remotes.remove(name);
            Ok(())
        })
    }

    /// Rename remote `old` to `name`, carrying its blob records over.
    pub fn rename_remote(&mut self, old: &str, name: &str) -> Result<(), String> {
        if name == old {
            return Ok(());
        }
        if self.cache.remotes.contains_key(name) {
            return Err(format!("remote '{name}' already exists"));
        }
        let record = self
            .remote_record(old)?
            .ok_or_else(|| format!("no remote named '{old}'"))?;
        let stored = self.blobs_on_remote(old)?;
        self.batch(|db| {
            db.add_remote(name, &record)?;
            for hash in &stored {
                db.set_blob_on_remote(hash, name)?;
            }
            db.remove_remote(old)
        })
    }

    pub fn remote_record(&mut self, name: &str) -> Result<Option<RemoteRecord>, String> {
        Ok(self.cache.remotes.get(name).cloned())
    }

    /// Every remote's record, by name.
    pub fn remote_records(&mut self) -> Result<BTreeMap<String, RemoteRecord>, String> {
        Ok(self.cache.remotes.clone())
    }

    pub fn list_remotes(&mut self) -> Result<Vec<Remote>, String> {
        Ok(self
            .cache
            .remotes
            .iter()
            .map(|(name, record)| Remote {
                name: name.clone(),
                target: record.target(name),
            })
            .collect())
    }

    pub fn remote(&mut self, name: &str) -> Result<Option<Remote>, String> {
        Ok(self.cache.remotes.get(name).map(|record| Remote {
            name: name.to_owned(),
            target: record.target(name),
        }))
    }

    // ── blob ↔ remote presence ──

    pub fn set_blob_on_remote(&mut self, hash: &str, remote: &str) -> Result<(), String> {
        check_segment(hash)?;
        check_segment(remote)?;
        let pair = (hash.to_owned(), remote.to_owned());
        if self.cache.locations.contains(&pair) {
            return Ok(());
        }
        if self.cache.remotes.get(remote).is_some_and(is_local_record) {
            self.put(&self.local_key(&["on", remote, hash]), MARKER)?;
        } else {
            self.put(&key(&["on", remote, hash]), MARKER)?;
        }
        self.cache.locations.insert(pair);
        Ok(())
    }

    pub fn unset_blob_on_remote(&mut self, hash: &str, remote: &str) -> Result<(), String> {
        let pair = (hash.to_owned(), remote.to_owned());
        if !self.cache.locations.contains(&pair) {
            return Ok(());
        }
        if self.cache.remotes.get(remote).is_some_and(is_local_record) {
            self.delete(&self.local_key(&["on", remote, hash]))?;
        } else {
            self.delete(&key(&["on", remote, hash]))?;
        }
        self.cache.locations.remove(&pair);
        Ok(())
    }

    /// All `(hash, remote)` pairs.
    pub fn list_blob_remotes(&mut self) -> Result<Vec<(String, String)>, String> {
        Ok(self.cache.locations.iter().cloned().collect())
    }

    /// Remotes recorded as storing `hash`.
    pub fn remotes_for_blob(&mut self, hash: &str) -> Result<Vec<String>, String> {
        Ok(self
            .cache
            .locations
            .range((hash.to_owned(), String::new())..)
            .take_while(|(h, _)| h == hash)
            .map(|(_, remote)| remote.clone())
            .collect())
    }

    /// Hashes recorded as stored on `remote`.
    pub fn blobs_on_remote(&mut self, remote: &str) -> Result<Vec<String>, String> {
        Ok(self
            .cache
            .locations
            .iter()
            .filter(|(_, r)| r == remote)
            .map(|(hash, _)| hash.clone())
            .collect())
    }

    // ── metadata backup targets ──

    /// Choose whether remote `name` receives metadata backups.
    pub fn set_metadata_remote(&mut self, name: &str, enabled: bool) -> Result<(), String> {
        let mut record = self
            .remote_record(name)?
            .ok_or_else(|| format!("no remote named '{name}'"))?;
        record.metadata_backup = enabled;
        self.set_remote_record(name, &record)
    }

    /// Remotes chosen to receive metadata backups.
    pub fn metadata_remotes(&mut self) -> Result<Vec<Remote>, String> {
        Ok(self
            .cache
            .remotes
            .iter()
            .filter(|(_, record)| record.metadata_backup)
            .map(|(name, record)| Remote {
                name: name.clone(),
                target: record.target(name),
            })
            .collect())
    }

    // ── devices ──

    /// Devices that have announced themselves in this folder's metadata,
    /// by endpoint id. Being listed here does not make a device a peer:
    /// the user still adds it explicitly on each side.
    pub fn devices(&self) -> BTreeMap<String, String> {
        self.cache.devices.clone()
    }

    // ── settings ──

    pub fn setting(&mut self, key: &str) -> Result<Option<String>, String> {
        Ok(self.cache.settings.get(key).cloned())
    }

    pub fn set_setting(&mut self, name: &str, value: &str) -> Result<(), String> {
        check_segment(name)?;
        if self.cache.settings.get(name).map(String::as_str) == Some(value) {
            return Ok(());
        }
        self.put(&key(&["setting", name]), value.as_bytes())?;
        self.cache
            .settings
            .insert(name.to_owned(), value.to_owned());
        Ok(())
    }

    // ── export ──

    /// The whole metadata, for a backup.
    pub fn export(&mut self) -> Result<Dump, String> {
        let mut locations: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (hash, remote) in &self.cache.locations {
            locations
                .entry(remote.clone())
                .or_default()
                .insert(hash.clone());
        }
        Ok(Dump {
            settings: self.cache.settings.clone(),
            remotes: self.cache.remotes.clone(),
            blobs: self
                .list_blobs()?
                .into_iter()
                .map(|b| (b.hash, b.size))
                .collect(),
            locations,
            paths: self.cache.paths.clone(),
            meta: self.cache.meta.clone(),
        })
    }

    /// Write everything in `dump` into this store (meant to be empty).
    pub fn import(&mut self, dump: &Dump) -> Result<(), String> {
        self.batch(|db| {
            for (name, value) in &dump.settings {
                db.set_setting(name, value)?;
            }
            for (name, record) in &dump.remotes {
                db.set_remote_record(name, record)?;
            }
            for (hash, &size) in &dump.blobs {
                db.upsert_blob(hash, size)?;
            }
            for (remote, hashes) in &dump.locations {
                for hash in hashes {
                    db.set_blob_on_remote(hash, remote)?;
                }
            }
            for (path, events) in &dump.paths {
                for event in events {
                    db.record_path_event(path, event.at, event.hash.as_deref())?;
                    db.clock = db.clock.max(event.at);
                }
            }
            for (hash, meta) in &dump.meta {
                for tag in &meta.tags {
                    db.add_tag(hash, tag)?;
                }
                db.set_date(hash, meta.date)?;
                for (name, value) in &meta.fields {
                    db.set_field(hash, name, Some(value))?;
                }
            }
            Ok(())
        })
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        if let Err(e) = self.commit() {
            log::warn!("cannot commit the database: {e}");
        }
        self.rt.block_on(self.shared.blobs.shutdown()).ok();
    }
}

// ── syncing with other devices ──

/// The store's half of a sync (see [`crate::peers`]): iroh-docs' set
/// reconciliation over the entries, then the values some entries name
/// (settings, devices, remotes) that one side lacks. Callable from any
/// thread; the [`Db`] sees what a sync brought in after [`Db::reload`].
impl Shared {
    /// The folder's namespace.
    pub async fn namespace(&self) -> NamespaceId {
        self.docs.lock().await.namespace
    }

    /// The namespace's secret: whoever holds it can write to the folder.
    pub async fn secret(&self) -> Result<[u8; 32], String> {
        let mut docs = self.docs.lock().await;
        let namespace = docs.namespace;
        let replica = docs.store.open_replica(&namespace).map_err(err)?;
        Ok(replica.secret_key().map_err(err)?.to_bytes())
    }

    /// Announce this device in the folder's synced metadata. Every peer
    /// learns the device's id and name, but still has to add it explicitly
    /// before syncing with it. Writing the same name again is a no-op.
    pub async fn announce_device(&self, id: &str, name: &str) -> Result<(), String> {
        check_segment(id)?;
        let key = key(&["device", id]);
        let value = name.as_bytes();
        let hash = iroh_blobs::Hash::new(value);
        let mut docs = self.docs.lock().await;
        let namespace = docs.namespace;
        let entries = docs
            .store
            .get_many(
                namespace,
                Query::single_latest_per_key().key_exact(&key).build(),
            )
            .map_err(err)?;
        let mut unchanged = false;
        for entry in entries {
            let entry = entry.map_err(err)?;
            if entry.content_hash() == hash
                && entry.content_len() == value.len() as u64
                && self.blobs.has(hash).await.map_err(err)?
            {
                unchanged = true;
                break;
            }
        }
        if unchanged {
            return Ok(());
        }
        self.blobs
            .add_bytes(value.to_vec())
            .with_named_tag(&key)
            .await
            .map_err(err)?;
        let mut replica = docs.store.open_replica(&namespace).map_err(err)?;
        replica
            .insert(&key, &self.author, hash, value.len() as u64)
            .await
            .map_err(err)?;
        drop(docs);
        self.flush().await
    }

    /// Whether the store records anything besides settings and device
    /// announcements: files, blobs or remotes. A folder that doesn't can
    /// join another device's.
    pub async fn holds_files(&self) -> Result<bool, String> {
        let mut docs = self.docs.lock().await;
        let namespace = docs.namespace;
        let entries = docs
            .store
            .get_many(namespace, Query::single_latest_per_key().build())
            .map_err(err)?;
        for entry in entries {
            let key = entry.map_err(err)?.key().to_vec();
            if !key.starts_with(b"setting\0")
                && !key.starts_with(b"device\0")
                && !key.starts_with(b"local\0")
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Make the namespace `secret` opens the folder's, dropping the old one
    /// and everything in it: the folder joins another device's. Refused
    /// once the folder records files (a sync running alongside may have
    /// brought some in since this one looked).
    pub async fn adopt(&self, secret: [u8; 32]) -> Result<(), String> {
        let secret = NamespaceSecret::from_bytes(&secret);
        let mut docs = self.docs.lock().await;
        let old = docs.namespace;
        if secret.id() == old {
            return Ok(());
        }
        let entries = docs
            .store
            .get_many(old, Query::single_latest_per_key().build())
            .map_err(err)?;
        // Local-only entries belong to this machine, not to the folder:
        // they don't stop it joining another, and this device's own come
        // along. Other devices' stay with them.
        let mine = local_key(&self.author.id().to_string(), &[]);
        let mut local = Vec::new();
        for entry in entries {
            let entry = entry.map_err(err)?;
            if entry.key().starts_with(b"local\0") {
                if entry.key().starts_with(&mine) {
                    local.push((
                        entry.key().to_vec(),
                        entry.content_hash(),
                        entry.content_len(),
                    ));
                }
            } else if !entry.key().starts_with(b"setting\0")
                && !entry.key().starts_with(b"device\0")
            {
                return Err("this folder has files now: it can't join another".to_owned());
            }
        }
        let id = secret.id();
        docs.store
            .import_namespace(Capability::Write(secret))
            .map_err(err)?;
        {
            let mut replica = docs.store.open_replica(&id).map_err(err)?;
            for (key, hash, len) in local {
                replica
                    .insert(&key, &self.author, hash, len)
                    .await
                    .map_err(err)?;
            }
        }
        docs.store.close_replica(old);
        docs.store.remove_replica(&old).map_err(err)?;
        docs.namespace = id;
        docs.store.flush().map_err(err)
    }

    /// The first message of a set reconciliation.
    pub async fn initial_message(&self) -> Result<ProtocolMessage, String> {
        let mut docs = self.docs.lock().await;
        let namespace = docs.namespace;
        let mut replica = docs.store.open_replica(&namespace).map_err(err)?;
        replica.sync_initial_message().map_err(err)
    }

    /// Take in a reconciliation message from the device `from`: the reply,
    /// if the reconciliation isn't over. (iroh-docs' processing can't move
    /// between threads, so it runs on a blocking one.)
    pub async fn process(
        &self,
        message: ProtocolMessage,
        from: [u8; 32],
        outcome: &mut SyncOutcome,
    ) -> Result<Option<ProtocolMessage>, String> {
        let docs = self.docs.clone();
        let mut progress = std::mem::take(outcome);
        let (reply, progress) = tokio::task::spawn_blocking(move || {
            let mut docs = docs.blocking_lock();
            let namespace = docs.namespace;
            let mut replica = docs.store.open_replica(&namespace).map_err(err)?;
            let reply = tokio::runtime::Handle::current()
                .block_on(replica.sync_process_message(message, from, &mut progress))
                .map_err(err)?;
            Ok::<_, String>((reply, progress))
        })
        .await
        .map_err(err)??;
        *outcome = progress;
        Ok(reply)
    }

    /// The key and value hash of every entry whose value is kept in the
    /// blob store (the newest of each key).
    async fn values(&self) -> Result<Vec<(Vec<u8>, iroh_blobs::Hash)>, String> {
        let mut docs = self.docs.lock().await;
        let namespace = docs.namespace;
        let mut values = Vec::new();
        let entries = docs
            .store
            .get_many(namespace, Query::single_latest_per_key().build())
            .map_err(err)?;
        for entry in entries {
            let entry = entry.map_err(err)?;
            if value_tagged(entry.key()) && self.owns(entry.key()) {
                values.push((entry.key().to_vec(), entry.content_hash()));
            }
        }
        Ok(values)
    }

    /// Whether the value of `key` belongs to this device: local-only
    /// entries of other devices are not exchanged.
    fn owns(&self, key: &[u8]) -> bool {
        if !key.starts_with(b"local\0") {
            return true;
        }
        segments(key)
            .and_then(|parts| {
                parts
                    .get(1)
                    .map(|author| author.to_string() == self.author.id().to_string())
            })
            .unwrap_or(false)
    }

    /// The values entries name that are missing here: `(key, hash)`.
    pub async fn missing_values(&self) -> Result<Vec<(Vec<u8>, iroh_blobs::Hash)>, String> {
        let mut missing = Vec::new();
        for (key, hash) in self.values().await? {
            if !self.blobs.has(hash).await.map_err(err)? {
                missing.push((key, hash));
            }
        }
        Ok(missing)
    }

    /// The values among `hashes` that entries here name, and that are here.
    pub async fn read_values(
        &self,
        hashes: &[iroh_blobs::Hash],
    ) -> Result<Vec<(iroh_blobs::Hash, Vec<u8>)>, String> {
        let named: BTreeSet<iroh_blobs::Hash> =
            self.values().await?.into_iter().map(|(_, h)| h).collect();
        let mut found = Vec::new();
        for hash in hashes.iter().filter(|h| named.contains(*h)) {
            if let Ok(bytes) = self.blobs.get_bytes(*hash).await {
                found.push((*hash, bytes.to_vec()));
            }
        }
        Ok(found)
    }

    /// Keep `value` as the value of `key`, if it is the one named: its
    /// hash must be `hash`.
    pub async fn write_value(
        &self,
        key: &[u8],
        hash: iroh_blobs::Hash,
        value: Vec<u8>,
    ) -> Result<(), String> {
        if iroh_blobs::Hash::new(&value) != hash || !value_tagged(key) || !self.owns(key) {
            return Err("received a value that doesn't match its entry".to_owned());
        }
        self.blobs
            .add_bytes(value)
            .with_named_tag(key)
            .await
            .map_err(err)?;
        Ok(())
    }

    /// Commit what a sync wrote.
    pub async fn flush(&self) -> Result<(), String> {
        self.docs.lock().await.store.flush().map_err(err)?;
        self.blobs.sync_db().await.map_err(err)
    }
}

/// Whether the value of `key` is kept under a tag of its own (see
/// [`Db::put`]).
fn value_tagged(key: &[u8]) -> bool {
    key.starts_with(b"setting\0")
        || key.starts_with(b"device\0")
        || key.starts_with(b"remote\0")
        || key.starts_with(b"date\0")
        || key.starts_with(b"field\0")
        || matches!(segments(key).as_deref(), Some(["local", _, "remote", _]))
}

/// The names `path` held, from its history: each event closes the one
/// before it.
fn records(path: &str, events: &[PathEvent]) -> Vec<PathRecord> {
    let mut records: Vec<PathRecord> = Vec::new();
    for event in events {
        if let Some(open) = records.last_mut().filter(|r| r.is_active()) {
            open.removed_at = Some(seconds(event.at));
        }
        if let Some(hash) = &event.hash {
            records.push(PathRecord {
                path: path.to_owned(),
                hash: hash.clone(),
                added_at: seconds(event.at),
                removed_at: None,
            });
        }
    }
    records
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store in a fresh directory, removed when dropped.
    struct TestDb {
        db: Option<Db>,
        dir: std::path::PathBuf,
    }

    impl TestDb {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("mbr-db-{name}-{}", std::process::id()));
            std::fs::remove_dir_all(&dir).ok();
            let db = Db::open(&dir).unwrap();
            Self { db: Some(db), dir }
        }

        /// Close and open the store again.
        fn reopen(&mut self) {
            drop(self.db.take());
            self.db = Some(Db::open(&self.dir).unwrap());
        }
    }

    impl std::ops::Deref for TestDb {
        type Target = Db;
        fn deref(&self) -> &Db {
            self.db.as_ref().unwrap()
        }
    }

    impl std::ops::DerefMut for TestDb {
        fn deref_mut(&mut self) -> &mut Db {
            self.db.as_mut().unwrap()
        }
    }

    impl Drop for TestDb {
        fn drop(&mut self) {
            drop(self.db.take());
            std::fs::remove_dir_all(&self.dir).ok();
        }
    }

    fn record(backend: &str) -> RemoteRecord {
        RemoteRecord {
            backend: backend.to_owned(),
            encrypt: true,
            ..RemoteRecord::default()
        }
    }

    #[test]
    fn keys_never_prefix_each_other() {
        let a = key(&["remote", "drive"]);
        let b = key(&["remote", "drive2"]);
        assert!(!b.starts_with(&a));
        assert_eq!(segments(&b).unwrap(), ["remote", "drive2"]);
        assert!(check_segment("a\0b").is_err());
    }

    #[test]
    fn devices_are_announced_and_reloaded() {
        let mut db = TestDb::new("devices");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(db.shared().announce_device("abc", "phone"))
            .unwrap();
        // The same announcement is a no-op, and a folder with only one can
        // still join another device's folder.
        rt.block_on(db.shared().announce_device("abc", "phone"))
            .unwrap();
        db.reload().unwrap();
        assert_eq!(db.devices().get("abc").map(String::as_str), Some("phone"));
        assert!(!db.rt.block_on(db.shared().holds_files()).unwrap());
    }

    #[test]
    fn everything_survives_reopening() {
        let mut db = TestDb::new("reopen");
        db.set_setting("min_copies", "3").unwrap();
        db.add_remote("drive", &record("drive")).unwrap();
        db.add_remote("drive2", &record("s3")).unwrap();
        db.upsert_blob("ab", 1).unwrap();
        db.upsert_blob("ab", 2).unwrap();
        db.set_blob_on_remote("ab", "drive").unwrap();
        db.set_blob_on_remote("ab", "drive").unwrap();
        db.insert_path("p", "ab").unwrap();
        db.reopen();

        assert_eq!(db.setting("min_copies").unwrap().as_deref(), Some("3"));
        let names: Vec<String> = db
            .list_remotes()
            .unwrap()
            .into_iter()
            .map(|r| r.name)
            .collect();
        assert_eq!(
            names,
            ["drive", "drive2"],
            "a key prefixing another deletes nothing"
        );
        assert_eq!(
            db.remote("drive").unwrap().unwrap().target,
            "_crypt-mbr-drive:"
        );
        assert_eq!(db.list_blobs().unwrap()[0].size, 2);
        assert_eq!(db.remotes_for_blob("ab").unwrap(), ["drive"]);
        assert_eq!(db.active_path("p").unwrap().unwrap().hash, "ab");
    }

    #[test]
    fn paths_keep_their_history() {
        let mut db = TestDb::new("history");
        db.insert_path("p", "one").unwrap();
        db.insert_path("p", "two").unwrap();
        db.remove_path("p").unwrap();
        assert!(db.active_path("p").unwrap().is_none());
        db.insert_path("p", "one").unwrap();
        db.reopen();
        let history: Vec<(String, bool)> = db
            .list_paths()
            .unwrap()
            .into_iter()
            .map(|r| (r.hash.clone(), r.is_active()))
            .collect();
        assert_eq!(
            history,
            [
                ("one".to_owned(), false),
                ("two".to_owned(), false),
                ("one".to_owned(), true)
            ]
        );
    }

    #[test]
    fn renaming_a_remote_keeps_its_blobs_and_settings() {
        let mut db = TestDb::new("rename");
        db.add_remote("a", &record("drive")).unwrap();
        db.add_remote("taken", &record("s3")).unwrap();
        db.set_blob_on_remote("h", "a").unwrap();
        db.set_metadata_remote("a", true).unwrap();
        assert!(db.rename_remote("a", "taken").is_err());
        assert!(db.rename_remote("nope", "b").is_err());
        db.rename_remote("a", "b").unwrap();
        db.reopen();
        assert!(db.remote("a").unwrap().is_none());
        assert_eq!(db.remote_record("b").unwrap().unwrap().backend, "drive");
        assert_eq!(db.remotes_for_blob("h").unwrap(), ["b"]);
        assert_eq!(db.metadata_remotes().unwrap()[0].name, "b");
    }

    #[test]
    fn removed_remotes_and_blobs_stay_removed() {
        let mut db = TestDb::new("remove");
        assert!(db.set_metadata_remote("nope", true).is_err());
        db.add_remote("a", &record("drive")).unwrap();
        db.upsert_blob("h", 1).unwrap();
        db.set_blob_on_remote("h", "a").unwrap();
        db.remove_remote("a").unwrap();
        db.upsert_blob("g", 1).unwrap();
        db.forget_blob("g").unwrap();
        db.reopen();
        assert!(db.list_remotes().unwrap().is_empty());
        assert!(db.list_blob_remotes().unwrap().is_empty());
        assert!(!db.has_blob("g").unwrap());
        assert!(db.has_blob("h").unwrap());
    }

    #[test]
    fn metadata_survives_reopening_and_goes_with_the_blob() {
        let mut db = TestDb::new("meta");
        let date = BlobDate {
            at: 5,
            uncertainty: 2,
        };
        db.upsert_blob("h", 1).unwrap();
        db.add_tag("h", "a").unwrap();
        db.add_tag("h", "ab").unwrap();
        db.add_tag("g", "a").unwrap();
        db.set_date("h", Some(date)).unwrap();
        db.set_field("h", "camera", Some("x")).unwrap();
        db.set_field("h", "camera", Some("y")).unwrap();
        db.set_field("h", "place", Some("z")).unwrap();
        db.set_field("h", "place", None).unwrap();
        db.reopen();
        let meta = db.blob_meta("h");
        assert_eq!(meta.tags, BTreeSet::from(["a".to_owned(), "ab".to_owned()]));
        assert_eq!(meta.date, Some(date));
        assert_eq!(
            meta.fields,
            BTreeMap::from([("camera".to_owned(), "y".to_owned())])
        );
        assert_eq!(
            db.tags(),
            BTreeMap::from([("a".to_owned(), 2), ("ab".to_owned(), 1)])
        );
        assert_eq!(db.field_names().len(), 1);

        db.forget_blob("h").unwrap();
        db.reopen();
        assert!(db.blob_meta("h").is_empty());
        assert_eq!(db.tags().len(), 1);
    }

    #[test]
    fn erased_blobs_leave_no_names_behind() {
        let mut db = TestDb::new("erase");
        db.upsert_blob("h", 1).unwrap();
        db.insert_path("p", "old").unwrap();
        db.insert_path("p", "h").unwrap();
        db.insert_path("p", "new").unwrap();
        db.insert_path("q", "h").unwrap();
        db.add_tag("h", "t").unwrap();
        db.erase_blob("h").unwrap();
        db.reopen();
        assert!(!db.known_hashes().unwrap().contains(&"h".to_owned()));
        assert!(db.active_path("q").unwrap().is_none());
        let history: Vec<(String, bool)> = db
            .list_paths()
            .unwrap()
            .into_iter()
            .filter(|r| r.path == "p")
            .map(|r| (r.hash.clone(), r.is_active()))
            .collect();
        // "old" is closed when "h" came, not when "new" did.
        assert_eq!(
            history,
            [("old".to_owned(), false), ("new".to_owned(), true)]
        );
        assert!(db.tags().is_empty());
    }

    #[test]
    fn known_hashes_include_path_only_blobs() {
        let mut db = TestDb::new("known");
        db.upsert_blob("stored", 1).unwrap();
        db.insert_path("p", "named").unwrap();
        assert_eq!(db.known_hashes().unwrap(), ["named", "stored"]);
    }

    #[test]
    fn exports_import_into_an_identical_store() {
        let mut db = TestDb::new("export");
        db.set_setting("folder_id", "0123456789ab").unwrap();
        db.add_remote("a", &record("drive")).unwrap();
        db.upsert_blob("h", 5).unwrap();
        db.set_blob_on_remote("h", "a").unwrap();
        db.insert_path("dir/it's here", "h").unwrap();
        db.remove_path("dir/it's here").unwrap();
        db.add_tag("h", "t").unwrap();
        db.set_date(
            "h",
            Some(BlobDate {
                at: 1,
                uncertainty: 0,
            }),
        )
        .unwrap();
        db.set_field("h", "k", Some("v")).unwrap();
        let dump = db.export().unwrap();

        let mut copy = TestDb::new("import");
        copy.import(&dump).unwrap();
        copy.reopen();
        assert_eq!(copy.export().unwrap(), dump);
        // New events still come after the imported ones.
        copy.insert_path("dir/it's here", "g").unwrap();
        assert_eq!(
            copy.active_path("dir/it's here").unwrap().unwrap().hash,
            "g"
        );
    }
}
