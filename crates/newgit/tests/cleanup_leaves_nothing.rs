//! `remove` of a project's last instance, then `cleanup --purge-archived`,
//! leaves nothing under the workspace root: not the source template, not
//! its lock, not a cache clone whose process died, not the root.

mod evict_support;

use evict_support::*;

#[test]
fn cleanup_after_the_last_remove_leaves_nothing() {
    let (_guard, temp) = tempdir("cleanup-nothing");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    let root = temp.join("workspaces");
    // What a seeding whose process is gone left behind.
    std::fs::create_dir_all(root.join(".x.seeding-999999-0/debug")).expect("mkdir");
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
    assert!(!root.exists());
}

#[test]
fn cleanup_keeps_what_a_live_instance_uses() {
    let (_guard, temp) = tempdir("cleanup-live");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    newgit_ok(&repo, &["cleanup"]);
    let root = temp.join("workspaces");
    assert!(root.join("x").is_dir());
    #[cfg(target_os = "macos")]
    assert!(root.join(".source-template").is_dir());
}
