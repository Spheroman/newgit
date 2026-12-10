//! [`newgit_core::caches::seed`] on plain repositories: what it clones,
//! from where, and what it never touches.

use std::process::Command;

use camino::{Utf8Path, Utf8PathBuf};
use newgit_core::caches;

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

fn clones(root: &Utf8Path) -> bool {
    cache(&root.join("probe"), "x");
    let ok = caches::clone_tree(&root.join("probe"), &root.join("probe-clone")).is_ok();
    let _ = std::fs::remove_dir_all(root.join("probe-clone"));
    ok
}

#[test]
fn a_rename_never_lands_on_what_is_there() {
    let (_guard, root) = temp();
    std::fs::create_dir(root.join("from")).expect("mkdir");
    std::fs::write(root.join("from/f"), "seeded").expect("write");
    // Even an empty directory, which a plain rename would replace.
    std::fs::create_dir(root.join("to")).expect("mkdir");
    let error = caches::rename_new(&root.join("from"), &root.join("to")).expect_err("refused");
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert!(root.join("from/f").exists());
    caches::rename_new(&root.join("from"), &root.join("fresh")).expect("free path");
    assert!(root.join("fresh/f").exists());
}

#[test]
fn seeds_the_newest_and_leaves_what_is_there() {
    let (_guard, root) = temp();
    if !clones(&root) {
        return;
    }
    let old = repo(&root, "old", "target/\n.next/\n");
    let new = repo(&root, "new", "target/\n.next/\n");
    let fresh = repo(&root, "fresh", "target/\n.next/\n");
    cache(&old.join("target"), "old");
    cache(&old.join(".next/cache"), "next");
    std::thread::sleep(std::time::Duration::from_millis(50));
    cache(&new.join("target"), "new");

    let log = caches::seed(&fresh, &[old.clone(), new.clone(), fresh.clone()]);
    assert_eq!(
        std::fs::read_to_string(fresh.join("target/out")).expect("seeded"),
        "new",
        "{log:?}"
    );
    // A cache one level inside an ignored directory, too.
    assert_eq!(
        std::fs::read_to_string(fresh.join(".next/cache/out")).expect("seeded"),
        "next",
        "{log:?}"
    );

    // Seeding again changes nothing that is there.
    std::fs::write(fresh.join("target/out"), "built here").expect("write");
    let again = caches::seed(&fresh, &[new]);
    assert!(again.is_empty(), "{again:?}");
    assert_eq!(
        std::fs::read_to_string(fresh.join("target/out")).expect("kept"),
        "built here"
    );
}

#[test]
fn a_path_the_workspace_does_not_ignore_is_not_seeded() {
    let (_guard, root) = temp();
    let sibling = repo(&root, "sibling", "target/\n");
    let fresh = repo(&root, "fresh", "");
    cache(&sibling.join("target"), "x");
    let log = caches::seed(&fresh, &[sibling]);
    assert!(!fresh.join("target").exists());
    assert!(
        log.iter().any(|line| line.contains("not ignored")),
        "{log:?}"
    );
}

#[test]
fn nothing_is_seeded_into_what_is_not_a_workspace() {
    let (_guard, root) = temp();
    let sibling = repo(&root, "sibling", "target/\n");
    cache(&sibling.join("target"), "x");
    let stub = root.join("stub");
    std::fs::create_dir_all(&stub).expect("mkdir");
    assert!(caches::seed(&stub, &[sibling]).is_empty());
    assert!(!stub.join("target").exists());
}
