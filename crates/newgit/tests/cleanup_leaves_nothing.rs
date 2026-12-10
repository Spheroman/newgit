//! `remove` of a project's last instance, then `cleanup --purge-archived`,
//! leaves nothing under the workspace root: not the source template (its
//! lock is in `.newgit/local/`), not a cache clone a seeding left, and not
//! the project's cache store.

mod evict_support;

use evict_support::*;

#[test]
fn cleanup_after_the_last_remove_leaves_nothing() {
    let (_guard, temp) = tempdir("cleanup-nothing");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    let root = temp.join("workspaces");
    // What a seeding cut short left behind, marked as newgit's.
    std::fs::create_dir_all(root.join(".x.seeding/clone/debug")).expect("mkdir");
    std::fs::write(
        root.join(".x.seeding")
            .join(newgit_core::caches::SEEDING_MARKER),
        "newgit\n",
    )
    .expect("write");
    std::fs::create_dir_all(store.paths().metadata_root.join("caches/target")).expect("mkdir");
    newgit_ok(&repo, &["remove", "x"]);
    newgit_ok(&repo, &["cleanup", "--purge-archived"]);
    let left: Vec<String> = std::fs::read_dir(&root)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    assert!(left.is_empty(), "left behind: {left:?}");
    assert!(!store.paths().metadata_root.join("caches").exists());
}

#[test]
fn cleanup_keeps_what_a_live_instance_uses() {
    let (_guard, temp) = tempdir("cleanup-live");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    std::fs::create_dir_all(temp.join("workspaces/.x.seeding")).expect("mkdir");
    newgit_ok(&repo, &["cleanup"]);
    let root = temp.join("workspaces");
    assert!(root.join("x").is_dir());
    assert!(
        root.join(".x.seeding").is_dir(),
        "a live workspace's seeding is its own"
    );
    #[cfg(target_os = "macos")]
    assert!(root.join(".source-template").is_dir());
}
