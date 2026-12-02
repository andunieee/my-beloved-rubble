//! Scanning and spec resolution against real temporary folders. No rclone
//! calls are made, so these run without network or remote configuration.

#![cfg(unix)]

use mbr::Repo;
use std::fs;
use std::path::{Path, PathBuf};

/// A fresh empty directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("mbr-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn active(repo: &mut Repo, path: &str) -> mbr::repo::FileStatus {
    repo.status()
        .unwrap()
        .into_iter()
        .find(|s| s.path == path)
        .unwrap_or_else(|| panic!("{path} is not tracked"))
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).unwrap().file_type().is_symlink()
}

#[test]
fn scan_ingests_dedups_replaces_and_removes() {
    let tmp = TempDir::new("scan");
    let root = &tmp.0;
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("a.txt"), "apple").unwrap();
    fs::write(root.join("sub/b.txt"), "apple").unwrap();
    fs::write(root.join(".hidden"), "ignored").unwrap();

    let mut repo = Repo::init(root).unwrap();
    let report = repo.scan().unwrap();
    assert_eq!(report.added, ["a.txt", "sub/b.txt"]);
    assert!(is_symlink(&root.join("a.txt")));
    assert!(is_symlink(&root.join("sub/b.txt")));
    assert!(!is_symlink(&root.join(".hidden")));
    // Symlinks resolve to the original content.
    assert_eq!(fs::read_to_string(root.join("sub/b.txt")).unwrap(), "apple");

    let a = active(&mut repo, "a.txt");
    assert!(a.present_locally);
    assert_eq!(a.size, 5);
    assert_eq!(a.other_names, ["sub/b.txt"]);

    // Nothing changed: rescanning is a no-op.
    assert!(repo.scan().unwrap().is_empty());

    // Replace a.txt's content: old row closes, a previous version appears.
    let old_hash = a.hash;
    fs::remove_file(root.join("a.txt")).unwrap();
    fs::write(root.join("a.txt"), "banana").unwrap();
    let report = repo.scan().unwrap();
    assert_eq!(report.replaced, ["a.txt"]);
    let a = active(&mut repo, "a.txt");
    assert_ne!(a.hash, old_hash);
    assert_eq!(a.previous_versions.len(), 1);
    assert_eq!(a.previous_versions[0].hash, old_hash);
    assert_eq!(a.previous_versions[0].stored_summary(), "local only");

    // Remove sub/b.txt; the row closes but the blob stays in the store.
    fs::remove_file(root.join("sub/b.txt")).unwrap();
    let report = repo.scan().unwrap();
    assert_eq!(report.removed, ["sub/b.txt"]);
    assert!(repo.blob_present(&old_hash));
}

#[test]
fn resolve_spec_accepts_paths_and_hash_prefixes() {
    let tmp = TempDir::new("resolve");
    fs::write(tmp.0.join("x"), "x").unwrap();
    let mut repo = Repo::init(&tmp.0).unwrap();
    repo.scan().unwrap();
    let hash = active(&mut repo, "x").hash;

    assert_eq!(repo.resolve_spec("x").unwrap(), hash);
    assert_eq!(repo.resolve_spec(&hash).unwrap(), hash);
    assert_eq!(repo.resolve_spec(&hash[..8]).unwrap(), hash);
    assert_eq!(repo.resolve_spec(&hash.to_uppercase()).unwrap(), hash);
    assert_eq!(repo.resolve_spec(&hash[..8].to_uppercase()).unwrap(), hash);
    assert!(repo.resolve_spec(&hash[..5]).is_err());
    assert!(repo.resolve_spec("nope").is_err());
}

#[test]
fn discover_walks_up_from_subdirectories() {
    let tmp = TempDir::new("discover");
    fs::create_dir_all(tmp.0.join("deep/er")).unwrap();
    Repo::init(&tmp.0).unwrap();
    let repo = Repo::discover(&tmp.0.join("deep/er")).unwrap();
    assert_eq!(repo.root, tmp.0.canonicalize().unwrap());
}

#[test]
fn scan_recovers_interrupted_ingest() {
    let tmp = TempDir::new("recover");
    let root = &tmp.0;
    fs::write(root.join("moved"), "moved").unwrap();
    let mut repo = Repo::init(root).unwrap();
    repo.scan().unwrap();

    // Crash after the move into the store, before the staged link was
    // renamed into place: only the hidden link remains.
    fs::rename(root.join("moved"), root.join(".moved.mbr-ingest")).unwrap();
    // Crash before the move: the original file and a stale staged link.
    fs::write(root.join("kept"), "kept").unwrap();
    std::os::unix::fs::symlink(".mbr/blobs/00/00/nothing", root.join(".kept.mbr-ingest")).unwrap();

    let report = repo.scan().unwrap();
    assert_eq!(report.added, ["kept"]);
    assert!(report.removed.is_empty());
    assert_eq!(fs::read_to_string(root.join("moved")).unwrap(), "moved");
    assert_eq!(fs::read_to_string(root.join("kept")).unwrap(), "kept");
    assert!(is_symlink(&root.join("kept")));
    assert!(fs::symlink_metadata(root.join(".moved.mbr-ingest")).is_err());
    assert!(fs::symlink_metadata(root.join(".kept.mbr-ingest")).is_err());
}

#[test]
fn ingest_tree_then_apply_scan_matches_scan() {
    let tmp = TempDir::new("split");
    fs::write(tmp.0.join("f"), "f").unwrap();
    let mut repo = Repo::init(&tmp.0).unwrap();
    let entries = mbr::repo::ingest_tree(&repo.root).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].size, Some(1));
    let report = repo.apply_scan(entries).unwrap();
    assert_eq!(report.added, ["f"]);
    assert!(repo.scan().unwrap().is_empty());
}

#[test]
fn added_files_get_a_free_name_and_are_ingested() {
    let tmp = TempDir::new("add");
    let root = tmp.0.join("folder");
    let outside = tmp.0.join("outside");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(root.join("photo.jpg"), "first").unwrap();
    let mut repo = Repo::init(&root).unwrap();
    repo.scan().unwrap();

    let src = outside.join("photo.jpg");
    fs::write(&src, "second").unwrap();
    let added = mbr::repo::add_file(&root, &src, "photo.jpg", false).unwrap();
    assert_eq!(added.as_deref(), Some("photo (2).jpg"));
    assert!(src.exists(), "a copy leaves the original");
    fs::write(outside.join("taken"), "third").unwrap();
    let added = mbr::repo::add_file(&root, &outside.join("taken"), "photo.jpg", true).unwrap();
    assert_eq!(added.as_deref(), Some("photo (3).jpg"));
    assert!(!outside.join("taken").exists(), "a move takes the original");
    // Names can't climb out of the folder or hide from the scan.
    let added = mbr::repo::add_file(&root, &src, "../.secret", false).unwrap();
    assert_eq!(added.as_deref(), Some("_secret"));

    let mut added = repo.scan().unwrap().added;
    added.sort();
    assert_eq!(added, ["_secret", "photo (2).jpg", "photo (3).jpg"]);
    assert_eq!(
        fs::read_to_string(root.join("photo (3).jpg")).unwrap(),
        "third"
    );
}

#[test]
fn adding_a_file_already_there_under_its_name_skips_it() {
    let tmp = TempDir::new("add-again");
    let root = tmp.0.join("folder");
    let outside = tmp.0.join("outside");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(root.join("photo.jpg"), "first").unwrap();
    let mut repo = Repo::init(&root).unwrap();
    repo.scan().unwrap();

    // Same name, same content: already there (as a blob link).
    let same = outside.join("photo.jpg");
    fs::write(&same, "first").unwrap();
    assert_eq!(
        mbr::repo::add_file(&root, &same, "photo.jpg", false).unwrap(),
        None
    );
    // Same name, other content: added next to it.
    let other = outside.join("other");
    fs::write(&other, "second").unwrap();
    let added = mbr::repo::add_file(&root, &other, "photo.jpg", false).unwrap();
    assert_eq!(added.as_deref(), Some("photo (2).jpg"));
    // ...and that one, not yet scanned, is found again too; a move of
    // something already there takes the original all the same.
    assert_eq!(
        mbr::repo::add_file(&root, &other, "photo.jpg", true).unwrap(),
        None
    );
    assert!(!other.exists());
    // Same content under another name is a new name.
    let added = mbr::repo::add_file(&root, &same, "copy.jpg", false).unwrap();
    assert_eq!(added.as_deref(), Some("copy.jpg"));

    let mut added = repo.scan().unwrap().added;
    added.sort();
    assert_eq!(added, ["copy.jpg", "photo (2).jpg"]);
}

#[test]
fn a_name_can_be_removed_leaving_the_blob() {
    let tmp = TempDir::new("remove-name");
    let root = &tmp.0;
    fs::write(root.join("a.txt"), "same").unwrap();
    fs::create_dir_all(root.join("dir")).unwrap();
    fs::write(root.join("dir/b.txt"), "same").unwrap();
    let mut repo = Repo::init(root).unwrap();
    repo.scan().unwrap();
    let hash = active(&mut repo, "a.txt").hash;

    repo.remove_name("dir/b.txt").unwrap();
    assert!(!root.join("dir").exists(), "the emptied folder goes too");
    assert!(repo.blob_present(&hash));
    let a = active(&mut repo, "a.txt");
    assert!(a.other_names.is_empty());
    assert_eq!(a.past_names, ["dir/b.txt"]);
    assert!(repo.scan().unwrap().is_empty());
    assert!(repo.remove_name("dir/b.txt").is_err());

    // The last name: the blob stays, as an old version.
    repo.remove_name("a.txt").unwrap();
    assert!(repo.status().unwrap().is_empty());
    assert_eq!(repo.unreferenced_blobs().unwrap()[0].hash, hash);

    // A file changed since the last scan is left alone.
    fs::write(root.join("c.txt"), "c").unwrap();
    repo.scan().unwrap();
    fs::remove_file(root.join("c.txt")).unwrap();
    fs::write(root.join("c.txt"), "changed").unwrap();
    assert!(repo.remove_name("c.txt").is_err());
    assert_eq!(fs::read_to_string(root.join("c.txt")).unwrap(), "changed");
}

#[test]
fn files_can_be_renamed_and_moved() {
    let tmp = TempDir::new("rename");
    let root = &tmp.0;
    fs::write(root.join("a.txt"), "a").unwrap();
    fs::write(root.join("b.txt"), "b").unwrap();
    let mut repo = Repo::init(root).unwrap();
    repo.scan().unwrap();
    let hash = active(&mut repo, "a.txt").hash;

    let to = repo.rename("a.txt", " /deep\\er/folder/a2.txt/ ").unwrap();
    assert_eq!(to, "deep/er/folder/a2.txt");
    assert!(is_symlink(&root.join(&to)));
    assert_eq!(fs::read_to_string(root.join(&to)).unwrap(), "a");
    assert!(!root.join("a.txt").exists());
    let moved = active(&mut repo, &to);
    assert_eq!(moved.hash, hash);
    assert_eq!(moved.past_names, ["a.txt"]);
    assert!(repo.scan().unwrap().is_empty());

    // And back up, the emptied folders going.
    repo.rename(&to, "a.txt").unwrap();
    assert!(!root.join("deep").exists());
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "a");

    assert!(repo.rename("a.txt", "b.txt").is_err(), "taken");
    assert!(
        repo.rename("a.txt", "b.txt/inside").is_err(),
        "b.txt is a file"
    );
    assert!(repo.rename("a.txt", "dir/.hidden").is_err());
    assert!(repo.rename("a.txt", "../out").is_err());
    assert!(repo.rename("a.txt", "/").is_err());
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "a");
    assert!(repo.scan().unwrap().is_empty());
}

#[test]
fn a_blob_can_be_replaced_by_a_new_version() {
    let tmp = TempDir::new("replace");
    let root = &tmp.0;
    fs::write(root.join("a.txt"), "big content").unwrap();
    fs::write(root.join("b.txt"), "big content").unwrap();
    let mut repo = Repo::init(root).unwrap();
    repo.scan().unwrap();
    let old = active(&mut repo, "a.txt").hash;
    repo.db.add_tag(&old, "beach").unwrap();

    let file = root.join(".mbr/tmp/new");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "small").unwrap();
    let (new, size) = mbr::repo::store_file(root, &file).unwrap();
    assert_eq!(size, 5);
    let mut changed = repo.replace_blob(&old, &new, size).unwrap();
    changed.sort();
    assert_eq!(changed, ["a.txt", "b.txt"]);
    assert_eq!(fs::read_to_string(root.join("b.txt")).unwrap(), "small");
    let a = active(&mut repo, "a.txt");
    assert_eq!(a.hash, new);
    assert_eq!(a.previous_versions[0].hash, old);
    assert!(a.meta.tags.contains("beach"));
    assert!(repo.scan().unwrap().is_empty());
}
