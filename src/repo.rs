//! A rubble folder: scanning, the `.mbr/blobs` content store, and the
//! metadata-backed file listing.

use crate::db::{BlobMeta, Db, PathRecord, Remote};
use crate::{rclone, util};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub const BLOBS_DIR: &str = ".mbr/blobs";
/// The metadata store (see [`crate::db`]).
pub const DB_DIR: &str = ".mbr/db";
pub const RCLONE_CONFIG_FILE: &str = ".mbr/rclone.conf";
/// Scratch space for downloads being verified and backups being sealed.
pub const TMP_DIR: &str = ".mbr/tmp";
/// Where local blobs that fail verification are moved, so the bytes are
/// kept but no longer count as a good copy.
pub const CORRUPT_DIR: &str = ".mbr/corrupt";
/// Copies of a blob (local + remotes) to keep, unless the folder says
/// otherwise: dropping a local copy needs this many verified remote ones.
pub const DEFAULT_MIN_COPIES: u32 = 2;
/// Folder (relative to the root) where blobs found on a remote, but never
/// seen before, get a name: `unnamed/<hash>`.
pub const UNNAMED_DIR: &str = "unnamed";

pub struct Repo {
    pub root: PathBuf,
    pub db: Db,
}

/// What a scan did.
#[derive(Debug, Default)]
pub struct ScanReport {
    /// Paths seen for the first time (moved into the blob store now, or
    /// pre-existing blob symlinks adopted into the database).
    pub added: Vec<String>,
    /// Paths that already existed but now hold different content; the old
    /// row was closed and a new one opened ("previous version").
    pub replaced: Vec<String>,
    /// Tracked paths that no longer exist on disk, now marked removed.
    pub removed: Vec<String>,
}

impl ScanReport {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.replaced.is_empty() && self.removed.is_empty()
    }
}

/// Everything the UIs display about one active file.
#[derive(Debug, Clone)]
pub struct FileStatus {
    pub path: String,
    pub hash: String,
    pub size: u64,
    pub added_at: i64,
    /// The blob file exists in the local `.mbr/blobs` store.
    pub present_locally: bool,
    /// Remotes recorded as storing this blob.
    pub remotes: Vec<String>,
    /// Other active paths pointing at the same blob.
    pub other_names: Vec<String>,
    /// Paths that pointed at the same blob in the past (now removed).
    pub past_names: Vec<String>,
    /// Blobs this path pointed at before the current one, newest first.
    pub previous_versions: Vec<PreviousVersion>,
    /// The blob's tags, date and fields.
    pub meta: BlobMeta,
}

/// A blob a path pointed at in the past.
#[derive(Debug, Clone)]
pub struct PreviousVersion {
    pub hash: String,
    pub added_at: i64,
    pub removed_at: i64,
    pub size: u64,
    pub present_locally: bool,
    pub remotes: Vec<String>,
}

impl FileStatus {
    /// Copies known to exist: the local one, if present, plus remotes.
    pub fn copies(&self) -> usize {
        usize::from(self.present_locally) + self.remotes.len()
    }
}

impl PreviousVersion {
    /// Where this old blob is still stored, for display.
    pub fn stored_summary(&self) -> String {
        match (self.present_locally, self.remotes.is_empty()) {
            (true, true) => "local only".to_owned(),
            (true, false) => format!("local, {}", self.remotes.join(", ")),
            (false, true) => "NOT STORED ANYWHERE".to_owned(),
            (false, false) => self.remotes.join(", "),
        }
    }
}

/// Result of scanning a remote and reconciling the database with it.
#[derive(Debug, Default)]
pub struct RemoteCheck {
    /// Blobs we expected on the remote and found.
    pub present: Vec<String>,
    /// Blobs we expected on the remote but did not find (unrecorded in db).
    pub missing: Vec<String>,
    /// Known blobs found on the remote that we did not expect there
    /// (recorded in db).
    pub discovered: Vec<String>,
    /// Blobs found on the remote that the database had never heard of:
    /// recorded, and given the name `unnamed/<hash>`.
    pub adopted: Vec<String>,
}

/// A blob no active path points at: an old version or a deleted file.
#[derive(Debug, Clone)]
pub struct Unreferenced {
    pub hash: String,
    pub size: u64,
    /// When the last path pointing at it went away (0 if none ever did).
    pub removed_at: i64,
    pub present_locally: bool,
    pub remotes: Vec<String>,
}

/// Outcome of verifying the local copy of a blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalHealth {
    Ok,
    /// Not present locally; nothing to verify.
    Missing,
    /// Its content no longer matches its hash. It was moved to `moved_to`
    /// (under [`CORRUPT_DIR`]), so it now counts as missing.
    Corrupt {
        moved_to: PathBuf,
    },
}

/// Outcome of verifying the copy of a blob stored on a remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteHealth {
    Ok,
    /// The remote does not have it.
    Missing,
    /// The remote's copy did not match the hash and was deleted, so that
    /// pushing again replaces it.
    Corrupt,
}

/// Outcome of trying to drop a local copy (see [`drop_local_blob`]).
#[derive(Debug, Clone, Default)]
pub struct DropOutcome {
    pub hash: String,
    /// Remotes confirmed, just now, to hold a copy of the right size.
    pub verified: Vec<String>,
    /// Remotes recorded as holding it that turned out not to.
    pub absent: Vec<String>,
    /// Remotes holding something else under its name, or unreachable,
    /// with the reason. Neither counts as a copy.
    pub doubtful: Vec<(String, String)>,
    /// The local copy was removed.
    pub dropped: bool,
}

impl DropOutcome {
    /// One-line explanation of why the local copy was kept.
    pub fn kept_reason(&self, min_copies: u32) -> String {
        let mut text = format!(
            "kept {}: {} verified remote cop{} (need {min_copies})",
            util::short_hash(&self.hash),
            self.verified.len(),
            if self.verified.len() == 1 { "y" } else { "ies" },
        );
        for (remote, why) in &self.doubtful {
            text += &format!("; {remote}: {why}");
        }
        text
    }
}

/// One active path found on disk by [`ingest_tree`].
#[derive(Debug, Clone)]
pub struct ScannedEntry {
    /// Path relative to the root, `/`-separated.
    pub path: String,
    pub hash: String,
    /// Size of the local blob, if it is present.
    pub size: Option<u64>,
}

enum Entry {
    File(PathBuf),
    /// A symlink into `.mbr/blobs`, carrying the hash it names.
    BlobLink(PathBuf, String),
}

/// What bringing the folder in line with a sync did (see
/// [`Repo::apply_synced`]).
#[derive(Debug, Default)]
pub struct SyncApplied {
    /// Files whose link was created, changed or removed.
    pub updated: Vec<String>,
    /// Files changed here since the last scan, left as they are: the next
    /// scan records them, as the newest change.
    pub kept: Vec<String>,
    /// Files that could not be updated, with the reason.
    pub skipped: Vec<(String, String)>,
    /// Some remote was added, changed or removed: the rclone settings need
    /// writing again ([`Repo::write_rclone_config`]).
    pub remotes_changed: bool,
    /// Blobs erased on another device ([`Repo::erase_blob`]) whose local
    /// copy went too.
    pub erased: Vec<String>,
}

/// Suffix of the hidden symlink staged next to a file while it is being
/// ingested (`dir/.name.mbr-ingest`). If mbr dies after moving the file
/// into the store but before renaming the link into place, the next scan
/// finds the staged link and finishes the job.
const STAGED_SUFFIX: &str = ".mbr-ingest";

impl Repo {
    /// Attach mbr to `root`: create the `.mbr` store, database, and
    /// repository-local rclone config.
    pub fn init(root: &Path) -> Result<Self, String> {
        if !root.is_dir() {
            return Err(format!("{} is not a directory", root.display()));
        }
        std::fs::create_dir_all(root.join(BLOBS_DIR))
            .map_err(|e| format!("cannot create {BLOBS_DIR}: {e}"))?;
        let root = root
            .canonicalize()
            .map_err(|e| format!("cannot resolve {}: {e}", root.display()))?;
        ensure_rclone_config(&root.join(RCLONE_CONFIG_FILE))?;
        let db = Db::open(&root.join(DB_DIR))?;
        let mut repo = Self { root, db };
        repo.carry_over_password_check()?;
        // Made now rather than when the first remote is set up, so devices
        // syncing the folder never each make their own: one joining
        // another's folder gets its id with the rest.
        repo.folder_id()?;
        repo.absorb_rclone_config()?;
        Ok(repo)
    }

    /// Whether `root` already has the `.mbr` store and database.
    pub fn is_initialized(root: &Path) -> bool {
        root.join(BLOBS_DIR).is_dir() && root.join(DB_DIR).is_dir()
    }

    /// Open an already-attached folder (or one being initialized).
    pub fn open(root: &Path) -> Result<Self, String> {
        let root = root
            .canonicalize()
            .map_err(|e| format!("cannot resolve {}: {e}", root.display()))?;
        if !Self::is_initialized(&root) {
            return Err(format!(
                "{} is not an mbr folder (run `mbr init` there first)",
                root.display()
            ));
        }
        let db = Db::open(&root.join(DB_DIR))?;
        let mut repo = Self { root, db };
        repo.carry_over_password_check()?;
        // Made now rather than when the first remote is set up, so devices
        // syncing the folder never each make their own: one joining
        // another's folder gets its id with the rest.
        repo.folder_id()?;
        repo.absorb_rclone_config()?;
        Ok(repo)
    }

    /// Earlier versions kept the master password's check in the folder's
    /// `local.json`: move it into the metadata, where peers see it.
    fn carry_over_password_check(&mut self) -> Result<(), String> {
        if self.password_check()?.is_none()
            && let Some(check) = crate::state::read_local(&self.root).password_check
        {
            self.db
                .set_setting(crate::metadata::PASSWORD_CHECK_SETTING, &check)?;
        }
        Ok(())
    }

    /// Walk up from `start` to find the nearest attached folder.
    pub fn discover(start: &Path) -> Result<Self, String> {
        let start = start
            .canonicalize()
            .map_err(|e| format!("cannot resolve {}: {e}", start.display()))?;
        let mut dir = start.as_path();
        loop {
            if Self::is_initialized(dir) {
                return Self::open(dir);
            }
            match dir.parent() {
                Some(parent) => dir = parent,
                None => {
                    return Err(format!(
                        "no mbr folder found at or above {} (run `mbr init` first)",
                        start.display()
                    ));
                }
            }
        }
    }

    // ── blob store ──

    /// Local path of a blob: `.mbr/blobs/aa/bb/<hash>`.
    pub fn blob_path(&self, hash: &str) -> PathBuf {
        blob_path_in(&self.root, hash)
    }

    /// The rclone config owned by this repository.
    pub fn rclone_config_path(&self) -> PathBuf {
        self.root.join(RCLONE_CONFIG_FILE)
    }

    /// Select this repository's rclone configuration for librclone.
    pub fn configure_rclone(&self) -> Result<(), String> {
        let path = self.rclone_config_path();
        ensure_rclone_config(&path)?;
        rclone::set_config_path(&path)
    }

    /// Run `f` with librclone using this repository's configuration (see
    /// [`rclone::with_config`]), then record any settings rclone changed
    /// meanwhile (a refreshed sign-in token, …) in the database.
    pub fn with_rclone<T>(&mut self, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let path = self.rclone_config_path();
        ensure_rclone_config(&path)?;
        let result = rclone::with_config(&path, f);
        if let Err(e) = self.absorb_rclone_config() {
            log::warn!("cannot record the rclone settings: {e}");
        }
        result
    }

    pub fn blob_present(&self, hash: &str) -> bool {
        self.blob_path(hash).is_file()
    }

    // ── scanning ──

    /// Inspect the folder: move new regular files into the blob store
    /// (leaving symlinks behind), adopt untracked blob symlinks, and mark
    /// vanished paths as removed.
    pub fn scan(&mut self) -> Result<ScanReport, String> {
        let entries = ingest_tree(&self.root)?;
        self.apply_scan(entries)
    }

    /// The database half of [`Repo::scan`]: record what [`ingest_tree`]
    /// found, in one batch. Paths tracked but absent from `entries` are
    /// marked removed.
    pub fn apply_scan(&mut self, entries: Vec<ScannedEntry>) -> Result<ScanReport, String> {
        self.db.batch(|db| {
            let mut report = ScanReport::default();
            let mut active: HashMap<String, PathRecord> = db
                .list_paths()?
                .into_iter()
                .filter(PathRecord::is_active)
                .map(|r| (r.path.clone(), r))
                .collect();

            for entry in entries {
                if let Some(size) = entry.size {
                    db.upsert_blob(&entry.hash, size)?;
                }
                match active.remove(&entry.path) {
                    Some(record) if record.hash == entry.hash => {}
                    Some(_) => {
                        db.insert_path(&entry.path, &entry.hash)?;
                        report.replaced.push(entry.path);
                    }
                    None => {
                        db.insert_path(&entry.path, &entry.hash)?;
                        report.added.push(entry.path);
                    }
                }
            }

            // Anything still tracked but not seen on disk is a removal.
            let mut gone: Vec<PathRecord> = active.into_values().collect();
            gone.sort_by(|a, b| a.path.cmp(&b.path));
            for record in gone {
                db.remove_path(&record.path)?;
                report.removed.push(record.path);
            }
            Ok(report)
        })
    }

    // ── syncing ──

    /// Take in what a sync with another device wrote to the database (see
    /// [`crate::peers`]), and make the folder match: a file the sync
    /// added, changed or removed gets its link created, changed or removed
    /// — dangling until its blob is downloaded, like a restored file —
    /// unless it was changed here since the last scan, then it is left
    /// alone. Don't scan meanwhile: the scan would take a file the sync
    /// added, but not yet linked, for one removed here.
    pub fn apply_synced(&mut self) -> Result<SyncApplied, String> {
        let before = self.active_paths()?;
        let remotes = self.db.remote_records()?;
        let known: Vec<String> = self.db.known_hashes()?;
        self.db.reload()?;
        let after = self.active_paths()?;
        let mut applied = SyncApplied {
            remotes_changed: remotes != self.db.remote_records()?,
            ..SyncApplied::default()
        };
        let paths: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
        for path in paths {
            let (old, new) = (before.get(path), after.get(path));
            if old == new {
                continue;
            }
            match relink(
                &self.root,
                path,
                old.map(String::as_str),
                new.map(String::as_str),
            ) {
                Ok(true) => applied.updated.push(path.clone()),
                Ok(false) => applied.kept.push(path.clone()),
                Err(e) => applied.skipped.push((path.clone(), e)),
            }
        }
        // A blob the folder no longer knows of at all, not even as a past
        // name, was erased.
        let still: HashSet<String> = self.db.known_hashes()?.into_iter().collect();
        for hash in known.into_iter().filter(|h| !still.contains(h)) {
            let blob = self.blob_path(&hash);
            if blob.is_file() {
                match remove_blob_file(&blob) {
                    Ok(()) => applied.erased.push(hash),
                    Err(e) => applied
                        .skipped
                        .push((hash, format!("cannot remove the erased blob: {e}"))),
                }
            }
        }
        Ok(applied)
    }

    /// The blob each current file names.
    fn active_paths(&mut self) -> Result<BTreeMap<String, String>, String> {
        Ok(self
            .db
            .list_paths()?
            .into_iter()
            .filter(PathRecord::is_active)
            .map(|r| (r.path, r.hash))
            .collect())
    }

    // ── status ──

    /// The full annotated listing of active files.
    pub fn status(&mut self) -> Result<Vec<FileStatus>, String> {
        // Ordered by path, then added_at.
        let paths = self.db.list_paths()?;
        let sizes: HashMap<String, u64> = self
            .db
            .list_blobs()?
            .into_iter()
            .map(|b| (b.hash, b.size))
            .collect();
        let mut remotes_of: HashMap<String, Vec<String>> = HashMap::new();
        for (hash, remote) in self.db.list_blob_remotes()? {
            remotes_of.entry(hash).or_default().push(remote);
        }
        let mut by_hash: HashMap<&str, Vec<&PathRecord>> = HashMap::new();
        let mut by_path: HashMap<&str, Vec<&PathRecord>> = HashMap::new();
        for record in &paths {
            by_hash.entry(&record.hash).or_default().push(record);
            by_path.entry(&record.path).or_default().push(record);
        }

        let mut statuses = Vec::new();
        for record in paths.iter().filter(|r| r.is_active()) {
            let mut other_names = Vec::new();
            let mut past_names = Vec::new();
            for other in &by_hash[record.hash.as_str()] {
                if other.path == record.path {
                    continue;
                }
                if other.is_active() {
                    other_names.push(other.path.clone());
                } else if !past_names.contains(&other.path) {
                    past_names.push(other.path.clone());
                }
            }
            // A name that is current elsewhere isn't interesting as history.
            past_names.retain(|p| !other_names.contains(p));

            let mut previous_versions: Vec<PreviousVersion> = Vec::new();
            for old in &by_path[record.path.as_str()] {
                if old.is_active() || old.hash == record.hash {
                    continue;
                }
                if previous_versions.iter().any(|v| v.hash == old.hash) {
                    continue;
                }
                previous_versions.push(PreviousVersion {
                    hash: old.hash.clone(),
                    added_at: old.added_at,
                    removed_at: old.removed_at.unwrap_or(0),
                    size: sizes.get(&old.hash).copied().unwrap_or(0),
                    present_locally: self.blob_present(&old.hash),
                    remotes: remotes_of.get(&old.hash).cloned().unwrap_or_default(),
                });
            }
            previous_versions.sort_by_key(|v| std::cmp::Reverse(v.removed_at));

            statuses.push(FileStatus {
                path: record.path.clone(),
                hash: record.hash.clone(),
                size: sizes.get(&record.hash).copied().unwrap_or(0),
                added_at: record.added_at,
                present_locally: self.blob_present(&record.hash),
                remotes: remotes_of.get(&record.hash).cloned().unwrap_or_default(),
                other_names,
                past_names,
                previous_versions,
                meta: self.db.blob_meta(&record.hash),
            });
        }
        statuses.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(statuses)
    }

    /// Resolve a user-supplied spec (active path, full hash, or unique hash
    /// prefix) to a blob hash.
    pub fn resolve_spec(&mut self, spec: &str) -> Result<String, String> {
        if let Some(record) = self.db.active_path(spec)? {
            return Ok(record.hash);
        }
        // Stored hashes are lowercase hex.
        let hex = spec.to_ascii_lowercase();
        if util::is_hash(&hex) {
            return Ok(hex);
        }
        if hex.len() >= 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let matches: Vec<String> = self
                .db
                .list_blobs()?
                .into_iter()
                .map(|b| b.hash)
                .filter(|h| h.starts_with(&hex))
                .collect();
            match matches.len() {
                1 => return Ok(matches.into_iter().next().unwrap()),
                n if n > 1 => return Err(format!("hash prefix '{spec}' is ambiguous")),
                _ => {}
            }
        }
        Err(format!("'{spec}' matches no tracked file or blob"))
    }

    // ── copies ──

    /// How many copies of each blob to keep (see [`DEFAULT_MIN_COPIES`]).
    pub fn min_copies(&mut self) -> Result<u32, String> {
        Ok(self
            .db
            .setting("min_copies")?
            .and_then(|v| v.parse().ok())
            .filter(|&n| n >= 1)
            .unwrap_or(DEFAULT_MIN_COPIES))
    }

    pub fn set_min_copies(&mut self, n: u32) -> Result<(), String> {
        if n == 0 {
            return Err("at least one copy must be kept".to_owned());
        }
        self.db.set_setting("min_copies", &n.to_string())
    }

    /// The remotes recorded as holding `hash`.
    pub fn holders(&mut self, hash: &str) -> Result<Vec<Remote>, String> {
        let mut remotes = Vec::new();
        for name in self.db.remotes_for_blob(hash)? {
            if let Some(remote) = self.db.remote(&name)? {
                remotes.push(remote);
            }
        }
        Ok(remotes)
    }

    /// Remove the local copy of `hash` if at least [`Repo::min_copies`]
    /// remotes are confirmed, right now, to hold it; see
    /// [`drop_local_blob`]. The records are updated with what was found.
    pub fn drop_blob(&mut self, hash: &str) -> Result<DropOutcome, String> {
        let holders = self.holders(hash)?;
        let min_copies = self.min_copies()?;
        let root = self.root.clone();
        let outcome = self.with_rclone(|| drop_local_blob(&root, hash, &holders, min_copies))?;
        self.record_drop(&outcome)?;
        Ok(outcome)
    }

    /// Record what [`drop_local_blob`] learned about the remotes.
    pub fn record_drop(&mut self, outcome: &DropOutcome) -> Result<(), String> {
        for remote in &outcome.absent {
            self.db.unset_blob_on_remote(&outcome.hash, remote)?;
        }
        Ok(())
    }

    /// Blobs no active path points at, oldest removal first.
    pub fn unreferenced_blobs(&mut self) -> Result<Vec<Unreferenced>, String> {
        let paths = self.db.list_paths()?;
        let active: HashSet<&str> = paths
            .iter()
            .filter(|p| p.is_active())
            .map(|p| p.hash.as_str())
            .collect();
        let mut removed_at: HashMap<&str, i64> = HashMap::new();
        for p in &paths {
            let at = removed_at.entry(p.hash.as_str()).or_default();
            *at = (*at).max(p.removed_at.unwrap_or(0));
        }
        let mut remotes_of: HashMap<String, Vec<String>> = HashMap::new();
        for (hash, remote) in self.db.list_blob_remotes()? {
            remotes_of.entry(hash).or_default().push(remote);
        }
        let mut found: Vec<Unreferenced> = self
            .db
            .list_blobs()?
            .into_iter()
            .filter(|b| !active.contains(b.hash.as_str()))
            .map(|b| Unreferenced {
                removed_at: removed_at.get(b.hash.as_str()).copied().unwrap_or(0),
                present_locally: self.blob_present(&b.hash),
                remotes: remotes_of.remove(&b.hash).unwrap_or_default(),
                hash: b.hash,
                size: b.size,
            })
            .collect();
        found.sort_by_key(|u| u.removed_at);
        Ok(found)
    }

    /// Delete a blob everywhere — every remote recorded as holding it, and
    /// the local copy — and forget it. Path rows that pointed at it stay as
    /// history. Refuses blobs an active path still points at.
    pub fn purge_blob(&mut self, hash: &str) -> Result<(), String> {
        let paths = self.db.list_paths()?;
        if let Some(p) = paths.iter().find(|p| p.is_active() && p.hash == hash) {
            return Err(format!(
                "blob {} is still in use by {}",
                util::short_hash(hash),
                p.path
            ));
        }
        let holders = self.holders(hash)?;
        self.with_rclone(|| {
            holders
                .iter()
                .try_for_each(|r| rclone::delete_blob(&r.target, hash))
        })?;
        let blob = self.blob_path(hash);
        if blob.is_file() {
            remove_blob_file(&blob)
                .map_err(|e| format!("cannot remove {}: {e}", blob.display()))?;
        }
        self.db.forget_blob(hash)
    }

    /// Erase a blob from this folder and forget it ever was: its local copy
    /// goes, the files naming it go (and on the devices syncing the folder,
    /// once they sync), and so do its records, metadata and past names (see
    /// [`Db::erase_blob`]). Refused while any remote is recorded as holding
    /// it: delete it there first ([`Repo::delete_from_remote`]), so nothing
    /// is left behind that the folder no longer knows of.
    pub fn erase_blob(&mut self, hash: &str) -> Result<(), String> {
        let holders = self.db.remotes_for_blob(hash)?;
        if !holders.is_empty() {
            return Err(format!(
                "blob {} is still stored on {}: delete it there first",
                util::short_hash(hash),
                holders.join(", ")
            ));
        }
        let named: Vec<String> = self
            .db
            .list_paths()?
            .into_iter()
            .filter(|p| p.is_active() && p.hash == hash)
            .map(|p| p.path)
            .collect();
        for path in &named {
            // A file changed here since the last scan is left alone: the
            // next scan records it as a new one.
            relink(&self.root, path, Some(hash), None)?;
        }
        let blob = self.blob_path(hash);
        if blob.is_file() {
            remove_blob_file(&blob)
                .map_err(|e| format!("cannot remove {}: {e}", blob.display()))?;
        }
        self.db.erase_blob(hash)
    }

    /// Remove one name of a blob: the file `path` goes, and is recorded as
    /// removed (on the devices syncing the folder too, once they sync).
    /// The blob stays: under its other names, or else as an old version
    /// (see [`Repo::unreferenced_blobs`]). Refused if the file was changed
    /// here since the last scan.
    pub fn remove_name(&mut self, path: &str) -> Result<(), String> {
        let record = self
            .db
            .active_path(path)?
            .ok_or_else(|| format!("{path} is not a tracked file"))?;
        if !relink(&self.root, path, Some(&record.hash), None)? {
            return Err(format!("{path} changed since the last scan: rescan first"));
        }
        self.db.remove_path(path)
    }

    /// Rename (or move) the file `from` to `to`, a path in the folder
    /// (folders in it are made as needed). Returns the new path, cleaned
    /// up (see [`clean_path`]). Refused if `to` is taken, or `from` was
    /// changed here since the last scan.
    pub fn rename(&mut self, from: &str, to: &str) -> Result<String, String> {
        let to = clean_path(to)?;
        if to == from {
            return Ok(to);
        }
        let record = self
            .db
            .active_path(from)?
            .ok_or_else(|| format!("{from} is not a tracked file"))?;
        let taken = self.db.active_path(&to)?.is_some()
            || std::fs::symlink_metadata(self.root.join(&to)).is_ok();
        if taken {
            return Err(format!("{to} already exists"));
        }
        if !relink(&self.root, &to, None, Some(&record.hash))? {
            return Err(format!("{to} already exists"));
        }
        match relink(&self.root, from, Some(&record.hash), None) {
            Ok(true) => {}
            outcome => {
                relink(&self.root, &to, Some(&record.hash), None).ok();
                return Err(match outcome {
                    Err(e) => e,
                    _ => format!("{from} changed since the last scan: rescan first"),
                });
            }
        }
        self.db.batch(|db| {
            db.remove_path(from)?;
            db.insert_path(&to, &record.hash)
        })?;
        Ok(to)
    }

    /// Make every file naming blob `old` name `new` instead (stored with
    /// [`store_file`], of `size` bytes), as a new version of each: `old`
    /// stays as their previous version. `new` takes over the tags, date
    /// and fields of `old`. Files changed here since the last scan are left
    /// alone. Returns the files changed.
    pub fn replace_blob(&mut self, old: &str, new: &str, size: u64) -> Result<Vec<String>, String> {
        let root = self.root.clone();
        let named: Vec<String> = self
            .db
            .list_paths()?
            .into_iter()
            .filter(|p| p.is_active() && p.hash == old)
            .map(|p| p.path)
            .collect();
        let meta = self.db.blob_meta(old);
        self.db.batch(|db| {
            db.upsert_blob(new, size)?;
            for tag in &meta.tags {
                db.add_tag(new, tag)?;
            }
            if meta.date.is_some() {
                db.set_date(new, meta.date)?;
            }
            for (name, value) in &meta.fields {
                db.set_field(new, name, Some(value))?;
            }
            let mut changed = Vec::new();
            for path in named {
                if relink(&root, &path, Some(old), Some(new))? {
                    db.insert_path(&path, new)?;
                    changed.push(path);
                }
            }
            Ok(changed)
        })
    }

    /// Delete the copy of `hash` stored on `remote`, and its record.
    pub fn delete_from_remote(&mut self, remote: &Remote, hash: &str) -> Result<(), String> {
        self.with_rclone(|| rclone::delete_blob(&remote.target, hash))?;
        self.db.unset_blob_on_remote(hash, &remote.name)
    }

    /// Re-hash the local copy of `hash`; see [`verify_local_blob`].
    pub fn verify_local(&self, hash: &str) -> Result<LocalHealth, String> {
        verify_local_blob(&self.root, hash)
    }

    /// Download the copy of `hash` on `remote` and check it, recording the
    /// outcome; see [`verify_remote_blob`].
    pub fn verify_on_remote(
        &mut self,
        remote: &Remote,
        hash: &str,
    ) -> Result<RemoteHealth, String> {
        let root = self.root.clone();
        let health = self.with_rclone(|| verify_remote_blob(&root, &remote.target, hash))?;
        self.record_remote_health(&remote.name, hash, &health)?;
        Ok(health)
    }

    /// Record the outcome of [`verify_remote_blob`].
    pub fn record_remote_health(
        &mut self,
        remote: &str,
        hash: &str,
        health: &RemoteHealth,
    ) -> Result<(), String> {
        match health {
            RemoteHealth::Ok => self.db.set_blob_on_remote(hash, remote),
            RemoteHealth::Missing | RemoteHealth::Corrupt => {
                self.db.unset_blob_on_remote(hash, remote)
            }
        }
    }

    // ── remote operations ──

    /// Push one blob to a remote and record it there.
    pub fn push_blob(&mut self, remote: &Remote, hash: &str) -> Result<(), String> {
        let blob = self.blob_path(hash);
        if !blob.is_file() {
            return Err(format!(
                "blob {} is not present locally; fetch it first",
                util::short_hash(hash)
            ));
        }
        self.with_rclone(|| rclone::push_blob(&remote.target, &blob, hash))?;
        self.db.set_blob_on_remote(hash, &remote.name)
    }

    /// Blobs not yet recorded on `remote` (candidates for "push all").
    pub fn blobs_missing_on_remote(&mut self, remote: &str) -> Result<Vec<String>, String> {
        let stored: HashSet<String> = self.db.blobs_on_remote(remote)?.into_iter().collect();
        Ok(self
            .db
            .list_blobs()?
            .into_iter()
            .map(|b| b.hash)
            .filter(|h| !stored.contains(h) && self.blob_present(h))
            .collect())
    }

    /// Download a blob from the first configured remote that has it,
    /// verifying its hash. Returns the name of the remote used.
    pub fn fetch_blob(&mut self, hash: &str) -> Result<String, String> {
        if self.blob_present(hash) {
            return Err(format!(
                "blob {} is already present",
                util::short_hash(hash)
            ));
        }
        let remotes = self.holders(hash)?;
        let blob = self.blob_path(hash);
        self.with_rclone(|| download_blob(&remotes, hash, &blob))
    }

    /// Download a blob from one specific remote, verifying its hash.
    pub fn fetch_blob_from(&mut self, remote: &Remote, hash: &str) -> Result<(), String> {
        if self.blob_present(hash) {
            return Err(format!(
                "blob {} is already present",
                util::short_hash(hash)
            ));
        }
        let blob = self.blob_path(hash);
        let holders = [remote.clone()];
        self.with_rclone(|| download_blob(&holders, hash, &blob))?;
        Ok(())
    }

    /// Blobs recorded on `remote` but missing locally (candidates for
    /// "download everything from this remote").
    pub fn blobs_missing_locally(&mut self, remote: &str) -> Result<Vec<String>, String> {
        Ok(self
            .db
            .blobs_on_remote(remote)?
            .into_iter()
            .filter(|h| !self.blob_present(h))
            .collect())
    }

    /// List everything on a remote (verifying it is reachable) and
    /// reconcile the database with it; see [`Repo::apply_remote_listing`].
    pub fn scan_remote(&mut self, remote: &Remote) -> Result<RemoteCheck, String> {
        let found = self.with_rclone(|| rclone::list_blobs(&remote.target))?;
        self.apply_remote_listing(remote, found)
    }

    /// Reconcile the database with the blobs actually found on a remote
    /// (the second half of [`Repo::scan_remote`], split out so the slow
    /// rclone listing can run on another thread):
    ///
    /// - recorded blobs that are gone lose their record;
    /// - every blob found is recorded as stored there;
    /// - blobs the database never heard of are added, and named
    ///   `unnamed/<hash>` (a symlink into the blob store, like any other
    ///   tracked file, dangling until the blob is fetched).
    pub fn apply_remote_listing(
        &mut self,
        remote: &Remote,
        found: Vec<rclone::RemoteBlob>,
    ) -> Result<RemoteCheck, String> {
        let root = self.root.clone();
        self.db.batch(|db| {
            let found: HashMap<String, u64> = found.into_iter().map(|b| (b.hash, b.size)).collect();
            let expected: HashSet<String> = db.blobs_on_remote(&remote.name)?.into_iter().collect();
            let sized: HashSet<String> = db.list_blobs()?.into_iter().map(|b| b.hash).collect();
            let known: HashSet<String> = db.known_hashes()?.into_iter().collect();

            let mut check = RemoteCheck::default();
            for hash in &expected {
                if found.contains_key(hash) {
                    check.present.push(hash.clone());
                } else {
                    db.unset_blob_on_remote(hash, &remote.name)?;
                    check.missing.push(hash.clone());
                }
            }
            for (hash, &size) in &found {
                if !sized.contains(hash) {
                    db.upsert_blob(hash, size)?;
                }
                if !known.contains(hash) {
                    let path = name_unnamed_blob(&root, hash)?;
                    if db.active_path(&path)?.is_none() {
                        db.insert_path(&path, hash)?;
                    }
                    check.adopted.push(hash.clone());
                } else if !expected.contains(hash) {
                    check.discovered.push(hash.clone());
                }
                if !expected.contains(hash) {
                    db.set_blob_on_remote(hash, &remote.name)?;
                }
            }
            check.present.sort();
            check.missing.sort();
            check.discovered.sort();
            check.adopted.sort();
            Ok(check)
        })
    }

    /// Ask a remote whether it stores each of `hashes`, updating the
    /// database to match. Returns `(hash, stored)` pairs.
    pub fn check_blobs(
        &mut self,
        remote: &Remote,
        hashes: &[String],
    ) -> Result<Vec<(String, bool)>, String> {
        let found = self.with_rclone(|| {
            hashes
                .iter()
                .map(|h| Ok((h.clone(), rclone::stat_blob(&remote.target, h)?)))
                .collect::<Result<Vec<_>, String>>()
        })?;
        found
            .into_iter()
            .map(|(hash, size)| {
                self.record_blob_check(&remote.name, &hash, size)?;
                Ok((hash, size.is_some()))
            })
            .collect()
    }

    /// Record the outcome of [`rclone::stat_blob`] for one blob: stored on
    /// `remote` with `size`, or not stored there.
    pub fn record_blob_check(
        &mut self,
        remote: &str,
        hash: &str,
        size: Option<u64>,
    ) -> Result<(), String> {
        match size {
            Some(size) => {
                if !self.db.has_blob(hash)? {
                    self.db.upsert_blob(hash, size)?;
                }
                self.db.set_blob_on_remote(hash, remote)
            }
            None => self.db.unset_blob_on_remote(hash, remote),
        }
    }
}

/// Create the `unnamed/<hash>` symlink for a blob first seen on a remote,
/// unless something already occupies that name. Returns the path.
fn name_unnamed_blob(root: &Path, hash: &str) -> Result<String, String> {
    let rel = Path::new(UNNAMED_DIR).join(hash);
    let abs = root.join(&rel);
    if std::fs::symlink_metadata(&abs).is_err() {
        std::fs::create_dir_all(root.join(UNNAMED_DIR))
            .map_err(|e| format!("cannot create {UNNAMED_DIR}/: {e}"))?;
        link_blob(root, &rel, hash)?;
    }
    Ok(rel_str(&rel))
}

/// Make `path` name blob `new` (or nothing), provided it still names `old`
/// (or nothing) as the database said before: `false` if it was changed
/// meanwhile, and so left alone.
fn relink(root: &Path, path: &str, old: Option<&str>, new: Option<&str>) -> Result<bool, String> {
    let rel = Path::new(path);
    let safe = rel
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    if !safe || new.is_some_and(|h| !util::is_hash(h)) {
        return Err("not a valid tracked path".to_owned());
    }
    let abs = root.join(rel);
    let here = match std::fs::symlink_metadata(&abs) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("cannot inspect {}: {e}", abs.display())),
        Ok(meta) if meta.file_type().is_symlink() => match blob_link_hash(&abs) {
            Some(hash) => Some(hash),
            None => return Ok(false),
        },
        Ok(_) => return Ok(false),
    };
    if here.as_deref() == new {
        return Ok(true);
    }
    if here.as_deref() != old {
        return Ok(false);
    }
    if here.is_some() {
        std::fs::remove_file(&abs).map_err(|e| format!("cannot remove {}: {e}", abs.display()))?;
    }
    match new {
        Some(hash) => {
            if let Some(parent) = abs.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
            }
            link_blob(root, rel, hash)?;
        }
        None => {
            // Folders the removal emptied go too.
            let mut dir = abs.parent();
            while let Some(d) = dir.filter(|d| *d != root) {
                if std::fs::remove_dir(d).is_err() {
                    break;
                }
                dir = d.parent();
            }
        }
    }
    Ok(true)
}

/// Create the symlink `rel` (relative to `root`) pointing at blob `hash`.
pub(crate) fn link_blob(root: &Path, rel: &Path, hash: &str) -> Result<(), String> {
    let abs = root.join(rel);
    symlink(&link_target(root, rel, hash), &abs)
        .map_err(|e| format!("cannot symlink {}: {e}", abs.display()))
}

/// The relative symlink target that makes `rel` (relative to `root`)
/// point at the blob `hash`.
fn link_target(root: &Path, rel: &Path, hash: &str) -> PathBuf {
    let depth = rel.components().count() - 1;
    PathBuf::from("../".repeat(depth)).join(
        blob_path_in(root, hash)
            .strip_prefix(root)
            .expect("blob path is under root"),
    )
}

/// Download `hash` from the first of `holders` that delivers intact data,
/// verifying the content hash before the blob lands in place. Returns the
/// name of the remote used. Pure filesystem + rclone — safe off-thread.
pub fn download_blob(holders: &[Remote], hash: &str, blob: &Path) -> Result<String, String> {
    if holders.is_empty() {
        return Err(format!(
            "blob {} is not recorded on any remote",
            util::short_hash(hash)
        ));
    }
    std::fs::create_dir_all(blob.parent().unwrap())
        .map_err(|e| format!("cannot create blob directory: {e}"))?;
    let tmp = blob.with_extension("part");

    let mut last_err = String::new();
    for remote in holders {
        match rclone::fetch_blob(&remote.target, hash, &tmp) {
            Ok(()) => match util::sha256_file(&tmp) {
                Ok(actual) if actual == hash => {
                    return make_readonly(&tmp)
                        .and_then(|()| std::fs::rename(&tmp, blob))
                        .map(|()| remote.name.clone())
                        .map_err(|e| {
                            std::fs::remove_file(&tmp).ok();
                            format!("cannot finalize blob: {e}")
                        });
                }
                Ok(_) => last_err = format!("remote '{}' returned corrupt data", remote.name),
                Err(e) => last_err = e,
            },
            Err(e) => last_err = format!("remote '{}': {e}", remote.name),
        }
        std::fs::remove_file(&tmp).ok();
    }
    Err(format!("could not fetch blob: {last_err}"))
}

/// Remove the local copy of `hash` under `root` if at least `min_copies`
/// of `holders` are confirmed, right now, to hold a copy of the same size.
/// Remotes are asked directly rather than trusting the records. Pure
/// filesystem + rclone — safe off-thread; record the outcome with
/// [`Repo::record_drop`].
pub fn drop_local_blob(
    root: &Path,
    hash: &str,
    holders: &[Remote],
    min_copies: u32,
) -> Result<DropOutcome, String> {
    let blob = blob_path_in(root, hash);
    let size = std::fs::metadata(&blob)
        .map_err(|_| format!("blob {} is not present locally", util::short_hash(hash)))?
        .len();
    let mut outcome = DropOutcome {
        hash: hash.to_owned(),
        ..DropOutcome::default()
    };
    for remote in holders {
        match rclone::stat_blob(&remote.target, hash) {
            Ok(Some(found)) if found == size => outcome.verified.push(remote.name.clone()),
            Ok(Some(found)) => outcome.doubtful.push((
                remote.name.clone(),
                format!("holds {found} bytes instead of {size}"),
            )),
            Ok(None) => outcome.absent.push(remote.name.clone()),
            Err(e) => outcome.doubtful.push((remote.name.clone(), e)),
        }
    }
    if outcome.verified.len() >= min_copies as usize {
        remove_blob_file(&blob).map_err(|e| format!("cannot remove {}: {e}", blob.display()))?;
        outcome.dropped = true;
    }
    Ok(outcome)
}

/// Re-hash the local copy of `hash` under `root`. A copy that no longer
/// matches is moved into [`CORRUPT_DIR`] (kept, but no longer counted), so
/// it can be downloaded again. Pure filesystem — safe off-thread.
pub fn verify_local_blob(root: &Path, hash: &str) -> Result<LocalHealth, String> {
    let blob = blob_path_in(root, hash);
    if !blob.is_file() {
        return Ok(LocalHealth::Missing);
    }
    if util::sha256_file(&blob)? == hash {
        return Ok(LocalHealth::Ok);
    }
    let dir = root.join(CORRUPT_DIR);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {CORRUPT_DIR}: {e}"))?;
    let moved_to = dir.join(format!("{hash}.{}", util::now()));
    std::fs::rename(&blob, &moved_to)
        .map_err(|e| format!("cannot move corrupt blob {}: {e}", blob.display()))?;
    Ok(LocalHealth::Corrupt { moved_to })
}

/// Download the copy of `hash` stored under `target` and check its hash.
/// A corrupt copy is deleted from the remote, so that pushing again
/// replaces it (rclone could otherwise skip a same-sized file). Pure
/// filesystem + rclone — safe off-thread; record the outcome with
/// [`Repo::record_remote_health`].
pub fn verify_remote_blob(root: &Path, target: &str, hash: &str) -> Result<RemoteHealth, String> {
    let dir = root.join(TMP_DIR);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {TMP_DIR}: {e}"))?;
    let tmp = dir.join(format!("{hash}.verify"));
    let fetched = rclone::fetch_blob(target, hash, &tmp);
    let actual = fetched.as_ref().ok().map(|()| util::sha256_file(&tmp));
    std::fs::remove_file(&tmp).ok();
    match (fetched, actual) {
        (Err(e), _) if rclone::is_not_found(&e) => Ok(RemoteHealth::Missing),
        (Err(e), _) => Err(e),
        (Ok(()), Some(Ok(actual))) if actual == hash => Ok(RemoteHealth::Ok),
        (Ok(()), Some(Ok(_))) => {
            rclone::delete_blob(target, hash)?;
            Ok(RemoteHealth::Corrupt)
        }
        (Ok(()), Some(Err(e))) => Err(e),
        (Ok(()), None) => unreachable!("a successful fetch is always hashed"),
    }
}

/// Make a blob file read-only, so programs that write into files in place
/// fail instead of silently changing content stored under its old hash.
fn make_readonly(path: &Path) -> std::io::Result<()> {
    let mut permissions = std::fs::metadata(path)?.permissions();
    if !permissions.readonly() {
        permissions.set_readonly(true);
        std::fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

/// Delete a (read-only) blob file.
fn remove_blob_file(path: &Path) -> std::io::Result<()> {
    // Windows refuses to delete read-only files; Unix only cares about
    // the directory.
    #[cfg(windows)]
    {
        let mut permissions = std::fs::metadata(path)?.permissions();
        permissions.set_readonly(false);
        std::fs::set_permissions(path, permissions)?;
    }
    std::fs::remove_file(path)
}

/// Local path of a blob under `root`: `.mbr/blobs/aa/bb/<hash>`.
pub fn blob_path_in(root: &Path, hash: &str) -> PathBuf {
    root.join(BLOBS_DIR)
        .join(&hash[..2])
        .join(&hash[2..4])
        .join(hash)
}

/// The filesystem half of [`Repo::scan`]: move new regular files under
/// `root` into the blob store (leaving symlinks behind) and list every
/// tracked-looking path with its hash. Touches no database, so it is safe
/// to run off the UI thread; feed the result to [`Repo::apply_scan`].
pub fn ingest_tree(root: &Path) -> Result<Vec<ScannedEntry>, String> {
    let mut entries = Vec::new();
    collect_entries(root, root, &mut entries)?;
    let mut scanned = Vec::with_capacity(entries.len());
    for entry in entries {
        let (rel, hash) = match entry {
            Entry::File(rel) => {
                let hash = ingest_file(root, &rel)?;
                (rel, hash)
            }
            Entry::BlobLink(rel, hash) => (rel, hash),
        };
        let blob = blob_path_in(root, &hash);
        let size = std::fs::metadata(&blob).ok().map(|m| {
            // Also protects blobs stored before mbr made them read-only.
            if !m.permissions().readonly() {
                make_readonly(&blob).ok();
            }
            m.len()
        });
        scanned.push(ScannedEntry {
            path: rel_str(&rel),
            hash,
            size,
        });
    }
    Ok(scanned)
}

/// Put the file `src` at the top of the folder at `root`, called `name`
/// or, if that is taken, `name (2)`, `name (3)`… (before the extension);
/// the next scan ingests it. It is copied, or moved with `take`. Returns
/// its path in the folder, or `None` if one of those names already holds
/// the same content: then nothing is added (and with `take`, `src` goes).
///
/// A copy is written under a dot name first, which scans skip, so a scan
/// never ingests half a file.
pub fn add_file(root: &Path, src: &Path, name: &str, take: bool) -> Result<Option<String>, String> {
    let name = Path::new(name)
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    let bare = name.trim_start_matches('.');
    let name = if bare.is_empty() || bare.len() < name.len() {
        format!("_{bare}")
    } else {
        bare.to_owned()
    };
    let fail = |e: std::io::Error| format!("cannot add {}: {e}", src.display());
    // Hashed only if some name is taken, and then only once.
    let mut src_hash = None;
    let mut dest = None;
    for candidate in name_candidates(root, &name) {
        let Ok(meta) = std::fs::symlink_metadata(&candidate) else {
            dest = Some(candidate);
            break;
        };
        let here = if meta.file_type().is_symlink() {
            blob_link_hash(&candidate)
        } else if meta.is_file() && std::fs::metadata(src).is_ok_and(|m| m.len() == meta.len()) {
            Some(util::sha256_file(&candidate)?)
        } else {
            None
        };
        let Some(here) = here else { continue };
        if src_hash.is_none() {
            src_hash = Some(util::sha256_file(src)?);
        }
        if src_hash.as_ref() == Some(&here) {
            if take {
                std::fs::remove_file(src).map_err(fail)?;
            }
            return Ok(None);
        }
    }
    let dest = dest.expect("names never run out");
    if !(take && std::fs::rename(src, &dest).is_ok()) {
        let mut partial = OsString::from(".");
        partial.push(dest.file_name().unwrap());
        partial.push(".mbr-add");
        let partial = root.join(partial);
        let copied = std::fs::copy(src, &partial).and_then(|_| std::fs::rename(&partial, &dest));
        if let Err(e) = copied {
            std::fs::remove_file(&partial).ok();
            return Err(fail(e));
        }
        if take {
            std::fs::remove_file(src).map_err(fail)?;
        }
    }
    Ok(Some(rel_str(dest.strip_prefix(root).unwrap())))
}

/// `dir/name`, then `dir/name (2)`, `dir/name (3)`… without end.
fn name_candidates<'a>(dir: &'a Path, name: &'a str) -> impl Iterator<Item = PathBuf> + 'a {
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    };
    std::iter::once(name.to_owned())
        .chain((2..).map(move |n| format!("{stem} ({n}){ext}")))
        .map(|name| dir.join(name))
}

/// Move the file at `file` into the blob store under `root` (or drop it,
/// if that content is already stored), read-only. Returns its hash and
/// size. Pure filesystem — safe off-thread; record it with
/// [`Repo::replace_blob`].
pub fn store_file(root: &Path, file: &Path) -> Result<(String, u64), String> {
    let hash = util::sha256_file(file)?;
    let size = std::fs::metadata(file)
        .map_err(|e| format!("cannot stat {}: {e}", file.display()))?
        .len();
    let blob = blob_path_in(root, &hash);
    if blob.is_file() {
        std::fs::remove_file(file).ok();
    } else {
        std::fs::create_dir_all(blob.parent().unwrap())
            .and_then(|()| make_readonly(file))
            .and_then(|()| std::fs::rename(file, &blob))
            .map_err(|e| format!("cannot move {} into blob store: {e}", file.display()))?;
    }
    Ok((hash, size))
}

/// A path typed by the user for a file in the folder, `/`-separated:
/// slashes at either end dropped, `\` taken as `/`. Refused if it would
/// leave the folder or hide from scans (a part starting with a dot).
fn clean_path(path: &str) -> Result<String, String> {
    let path = path.trim().replace('\\', "/");
    let parts: Vec<&str> = path
        .trim_matches('/')
        .split('/')
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        return Err("the new name is empty".to_owned());
    }
    if let Some(part) = parts.iter().find(|p| p.starts_with('.')) {
        return Err(format!(
            "'{part}': names starting with a dot are not tracked"
        ));
    }
    Ok(parts.join("/"))
}

/// Move a regular file into the blob store and symlink it back. Returns
/// the content hash.
///
/// The symlink is staged under a hidden name first, so at every instant
/// either the original file or a link to its blob exists (or, after a
/// crash, a staged link that [`collect_entries`] recovers).
fn ingest_file(root: &Path, rel: &Path) -> Result<String, String> {
    let abs = root.join(rel);
    let hash = util::sha256_file(&abs)?;
    let blob = blob_path_in(root, &hash);
    let target = link_target(root, rel, &hash);
    let staged = staged_link_path(&abs);
    std::fs::remove_file(&staged).ok();
    symlink(&target, &staged).map_err(|e| format!("cannot symlink {}: {e}", abs.display()))?;

    let moved = !blob.is_file();
    let stored = if moved {
        std::fs::create_dir_all(blob.parent().unwrap())
            .and_then(|()| std::fs::rename(&abs, &blob))
            .map_err(|e| format!("cannot move {} into blob store: {e}", abs.display()))
    } else {
        // Content already stored; this file is a duplicate.
        std::fs::remove_file(&abs)
            .map_err(|e| format!("cannot remove duplicate {}: {e}", abs.display()))
    };
    if let Err(e) = stored {
        std::fs::remove_file(&staged).ok();
        return Err(e);
    }

    if let Err(e) = std::fs::rename(&staged, &abs) {
        // Put the content back where the user left it.
        if moved {
            std::fs::rename(&blob, &abs).ok();
        } else {
            std::fs::copy(&blob, &abs).ok();
        }
        std::fs::remove_file(&staged).ok();
        return Err(format!("cannot symlink {}: {e}", abs.display()));
    }
    Ok(hash)
}

/// `dir/.name.mbr-ingest` for `dir/name`.
fn staged_link_path(abs: &Path) -> PathBuf {
    let mut name = OsString::from(".");
    name.push(abs.file_name().expect("ingested path has a file name"));
    name.push(STAGED_SUFFIX);
    abs.with_file_name(name)
}

/// For a leftover staged link (see [`STAGED_SUFFIX`]), the path it was
/// meant to replace.
fn staged_link_destination(staged: &Path) -> Option<PathBuf> {
    let name = staged.file_name()?.to_str()?;
    let original = name.strip_prefix('.')?.strip_suffix(STAGED_SUFFIX)?;
    (!original.is_empty()).then(|| staged.with_file_name(original))
}

/// Finish or discard an interrupted ingest. Returns the restored path if
/// the staged link was moved into place.
fn recover_staged_link(staged: &Path) -> Option<PathBuf> {
    let dest = staged_link_destination(staged)?;
    let dest_free = std::fs::symlink_metadata(&dest).is_err();
    // `exists` follows the link: the blob made it into the store.
    if dest_free && staged.exists() && std::fs::rename(staged, &dest).is_ok() {
        return Some(dest);
    }
    // The original is still there (crash before the move): drop the link.
    std::fs::remove_file(staged).ok();
    None
}

fn rel_str(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Recursively list ingestable entries under `dir`, as paths relative to
/// `root`. Dot-entries (including `.mbr`) are skipped, as are symlinks
/// that don't point into the blob store.
fn collect_entries(root: &Path, dir: &Path, out: &mut Vec<Entry>) -> Result<(), String> {
    let entries =
        std::fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let mut abs = entry.path();
        if name.to_string_lossy().starts_with('.') {
            let is_link = entry.file_type().is_ok_and(|t| t.is_symlink());
            if !(is_link && name.to_string_lossy().ends_with(STAGED_SUFFIX)) {
                continue;
            }
            match recover_staged_link(&abs) {
                Some(restored) => abs = restored,
                None => continue,
            }
        }
        let meta = std::fs::symlink_metadata(&abs)
            .map_err(|e| format!("cannot stat {}: {e}", abs.display()))?;
        let rel = abs.strip_prefix(root).unwrap().to_path_buf();
        if meta.is_dir() {
            collect_entries(root, &abs, out)?;
        } else if meta.file_type().is_symlink() {
            if let Some(hash) = blob_link_hash(&abs) {
                out.push(Entry::BlobLink(rel, hash));
            }
        } else if meta.is_file() {
            out.push(Entry::File(rel));
        }
    }
    Ok(())
}

/// If `link` is a symlink into the `.mbr/blobs` store, the hash it names.
fn blob_link_hash(link: &Path) -> Option<String> {
    let target = std::fs::read_link(link).ok()?;
    let name = target.file_name()?.to_string_lossy().into_owned();
    let components: Vec<_> = target.components().collect();
    let in_blobs = components.windows(2).any(|pair| {
        pair[0].as_os_str() == std::ffi::OsStr::new(".mbr")
            && pair[1].as_os_str() == std::ffi::OsStr::new("blobs")
    });
    (in_blobs && util::is_hash(&name)).then_some(name)
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

/// Ensure the repository-local rclone config exists, with restrictive
/// permissions since it holds OAuth tokens and other secrets.
pub fn ensure_rclone_config(path: &Path) -> Result<(), String> {
    if path.is_file() {
        restrict_config_permissions(path)?;
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    std::fs::write(path, "").map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    restrict_config_permissions(path)
}

fn restrict_config_permissions(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("cannot secure {}: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}
