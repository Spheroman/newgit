//! [`newgit_core::caches::seed`] on plain repositories: what it clones,
//! from where, and what it never touches.

use std::process::Command;

use camino::{Utf8Path, Utf8PathBuf};
use newgit_core::caches::{self, CacheStore, CacheWhat, NotCaches, Seeding};

const TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n";

fn temp() -> (tempfile::TempDir, Utf8PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path =
        Utf8PathBuf::from_path_buf(dir.path().canonicalize().expect("canonical")).expect("utf8");
    (dir, path)
}

fn repo(root: &Utf8Path, name: &str, ignore: &str) -> Utf8PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let ok = Command::new("git")
        .args(["init", "-q", dir.as_str()])
        .status()
        .expect("git")
        .success();
    assert!(ok);
    std::fs::write(dir.join(".gitignore"), ignore).expect("write");
    dir
}

fn cache(dir: &Utf8Path, content: &str) {
    std::fs::create_dir_all(dir).expect("mkdir");
    std::fs::write(dir.join("CACHEDIR.TAG"), TAG).expect("tag");
    std::fs::write(dir.join("out"), content).expect("write");
}

fn store(root: &Utf8Path) -> CacheStore {
    CacheStore::new(root.join("store"), root.join("caches.lock"))
}

fn clones(root: &Utf8Path) -> bool {
    cache(&root.join("probe"), "x");
    let ok = caches::clone_cache(&root.join("probe"), &root.join("probe-clone")).is_ok();
    let _ = std::fs::remove_dir_all(root.join("probe-clone"));
    ok
}

#[test]
fn seeds_the_freshest_and_leaves_what_is_there() {
    let (_guard, root) = temp();
    if !clones(&root) {
        return;
    }
    let old = repo(&root, "old", "target/\n.next/\n");
    let new = repo(&root, "new", "target/\n.next/\n");
    let fresh = repo(&root, "fresh", "target/\n.next/\n");
    let store = store(&root);
    cache(&old.join("target"), "old");
    cache(&old.join(".next/cache"), "next");
    std::thread::sleep(std::time::Duration::from_millis(50));
    cache(&new.join("target"), "new");

    let changes = caches::seed(
        &fresh,
        &[old, new.clone(), fresh.clone()],
        &store,
        &NotCaches::default(),
    );
    assert_eq!(
        std::fs::read_to_string(fresh.join("target/out")).expect("seeded"),
        "new"
    );
    assert!(changes.iter().any(|change| change.path == "target"
        && change.what
            == CacheWhat::Seeded {
                from: new.join("target"),
                how: Seeding::Cloned,
                left_out: 0,
            }));
    // A cache one level inside an ignored directory, too.
    assert_eq!(
        std::fs::read_to_string(fresh.join(".next/cache/out")).expect("seeded"),
        "next"
    );

    std::fs::write(fresh.join("target/out"), "built here").expect("write");
    assert!(caches::seed(&fresh, &[new], &store, &NotCaches::default()).is_empty());
    assert_eq!(
        std::fs::read_to_string(fresh.join("target/out")).expect("kept"),
        "built here"
    );
}

#[test]
fn the_store_copy_is_moved_in_not_cloned() {
    let (_guard, root) = temp();
    let fresh = repo(&root, "fresh", "target/\n");
    let store = store(&root);
    cache(&store.dir.join("target"), "stored");
    let changes = caches::seed(&fresh, &[], &store, &NotCaches::default());
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(
        changes[0].what,
        CacheWhat::Seeded {
            from: store.dir.join("target"),
            how: Seeding::Moved,
            left_out: 0,
        }
    );
    assert_eq!(
        std::fs::read_to_string(fresh.join("target/out")).expect("seeded"),
        "stored"
    );
    assert!(!store.dir.join("target").exists(), "no second copy");
}

#[test]
fn a_path_the_workspace_does_not_ignore_is_not_seeded() {
    let (_guard, root) = temp();
    let sibling = repo(&root, "sibling", "target/\n");
    let fresh = repo(&root, "fresh", "");
    cache(&sibling.join("target"), "x");
    assert!(caches::seed(&fresh, &[sibling], &store(&root), &NotCaches::default()).is_empty());
    assert!(!fresh.join("target").exists());
}

#[test]
fn a_venv_is_not_seeded() {
    let (_guard, root) = temp();
    let sibling = repo(&root, "sibling", ".venv/\n");
    let fresh = repo(&root, "fresh", ".venv/\n");
    cache(&sibling.join(".venv"), "x");
    std::fs::write(sibling.join(".venv/pyvenv.cfg"), "home = /usr/bin\n").expect("write");
    assert!(caches::seed(&fresh, &[sibling], &store(&root), &NotCaches::default()).is_empty());
    assert!(!fresh.join(".venv").exists());
}

#[test]
fn nothing_is_seeded_into_a_tree_a_resource_builds() {
    let (_guard, root) = temp();
    let sibling = repo(&root, "sibling", "node_modules/\n");
    let fresh = repo(&root, "fresh", "node_modules/\n");
    cache(&sibling.join("node_modules/.vitest-cache"), "x");
    let built = [Utf8PathBuf::from("node_modules")];
    let rules = NotCaches {
        built: &built,
        trackers: &[],
    };
    assert!(caches::seed(&fresh, &[sibling], &store(&root), &rules).is_empty());
    assert!(!fresh.join("node_modules").exists());
}
