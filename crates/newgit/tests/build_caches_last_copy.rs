//! A build cache is a tagged directory that holds no work, and newgit never
//! deletes the project's last copy of one: not when ignore rules cover only
//! some of a tagged directory, not when a spawn fails after the store's copy
//! was moved in, and not in what cleanup deletes.

mod evict_support;

use camino::Utf8Path;
use evict_support::*;
use serde_json::{Value, json};

const TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# made by a test\n";

fn cache(dir: &Utf8Path, content: &str) {
    std::fs::create_dir_all(dir.join("debug")).expect("mkdir");
    std::fs::write(dir.join("CACHEDIR.TAG"), TAG).expect("tag");
    std::fs::write(dir.join("debug/build"), content).expect("write");
}

fn clones_here(temp: &Utf8Path) -> bool {
    cache(&temp.join("probe"), "x");
    let ok =
        newgit_core::caches::clone_cache(&temp.join("probe"), &temp.join("probe-clone")).is_ok();
    let _ = std::fs::remove_dir_all(temp.join("probe-clone"));
    ok
}

fn json_of(run: &Run) -> Value {
    serde_json::from_str(&run.stdout).unwrap_or_else(|_| panic!("json: {}", run.stderr))
}

fn read(path: &Utf8Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|_| "<missing>".to_owned())
}

/// Rules that ignore the tag (and any one name asked of Git) but not
/// `notes/draft.md`: `notes/` holds work, so it is no cache, and its draft
/// reaches no other instance, directly or through the store.
#[test]
fn a_tagged_directory_holding_an_unignored_file_is_no_cache() {
    for rules in [
        "target/\nnotes/*\n!notes/draft.md\n",
        "target/\n.*\nCACHEDIR.TAG\n",
    ] {
        let (_guard, temp) = tempdir("caches-holds-work");
        let store = setup(&temp);
        let repo = store.paths().project_root.clone();
        std::fs::write(repo.join(".gitignore"), rules).expect("write");
        git(&repo, &["commit", "-qam", "ignore"]);
        newgit_ok(&repo, &["spawn", "x"]);
        let x = temp.join("workspaces/x");
        std::fs::create_dir_all(x.join("notes")).expect("mkdir");
        std::fs::write(x.join("notes/CACHEDIR.TAG"), TAG).expect("tag");
        std::fs::write(x.join("notes/draft.md"), "mine\n").expect("write");

        let out = json_of(&newgit_ok(&repo, &["spawn", "y", "--json"]));
        assert_eq!(out["caches"], json!([]), "{rules:?}");
        assert_eq!(read(&temp.join("workspaces/y/notes/draft.md")), "<missing>");

        let out = json_of(&newgit_ok(&repo, &["remove", "x", "--json"]));
        assert_eq!(out["caches"], json!([]), "{rules:?}");
        assert!(!store.paths().metadata_root.join("caches/notes").exists());
        newgit_ok(&repo, &["spawn", "z"]);
        assert_eq!(read(&temp.join("workspaces/z/notes/draft.md")), "<missing>");
    }
}

/// A spawn that fails writing its record (`.newgit/branches` read-only)
/// has not taken the store's copy, and cleanup keeps it.
#[test]
fn a_failed_spawn_keeps_the_last_copy() {
    let (_guard, temp) = tempdir("caches-failed-spawn");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    // Live throughout, so cleanup keeps the store.
    newgit_ok(&repo, &["spawn", "keeper"]);
    newgit_ok(&repo, &["spawn", "x"]);
    cache(&temp.join("workspaces/x/target"), "built\n");
    newgit_ok(&repo, &["remove", "x"]);
    let stored = store.paths().metadata_root.join("caches/target");
    assert!(stored.exists());

    let branches = store.paths().metadata_root.join("branches");
    chmod(&branches, 0o555);
    let failed = newgit(&repo, &["spawn", "y"]);
    chmod(&branches, 0o755);
    assert!(!failed.status.success(), "{}", failed.stdout);
    assert_eq!(read(&stored.join("debug/build")), "built\n");

    newgit_ok(&repo, &["cleanup"]);
    assert_eq!(read(&stored.join("debug/build")), "built\n");
}

/// Cleanup deleting a workspace no record claims puts its caches away
/// first, as it does a seeding's clone: newgit never deletes a last copy.
#[test]
fn cleanup_keeps_the_last_copy_in_whatever_it_deletes() {
    let (_guard, temp) = tempdir("caches-orphan");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    // Live throughout, so cleanup keeps the store.
    newgit_ok(&repo, &["spawn", "keeper"]);
    newgit_ok(&repo, &["spawn", "x"]);
    cache(&temp.join("workspaces/x/target"), "in x\n");
    std::fs::remove_file(store.paths().metadata_root.join("branches/x.toml")).expect("rm record");

    newgit_ok(&repo, &["cleanup"]);
    assert!(!temp.join("workspaces/x").exists());
    let caches = store.paths().metadata_root.join("caches");
    assert_eq!(read(&caches.join("target/debug/build")), "in x\n");

    let seeding = temp.join("workspaces/.gone.seeding");
    cache(&seeding.join("clone"), "a clone\n");
    std::fs::write(
        seeding.join(newgit_core::caches::SEEDING_MARKER),
        "out/target",
    )
    .expect("write");
    newgit_ok(&repo, &["cleanup"]);
    assert!(!seeding.exists());
    assert_eq!(read(&caches.join("out/target/debug/build")), "a clone\n");
}

/// Taking a copy out of the store leaves none of the directories it sat
/// in, so a later last copy at one of them is stored.
#[test]
fn taking_a_copy_leaves_no_empty_directory_in_the_store() {
    let (_guard, temp) = tempdir("caches-take-parents");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    std::fs::write(repo.join(".gitignore"), "target/\nbuild/\n").expect("write");
    git(&repo, &["commit", "-qam", "ignore build"]);
    newgit_ok(&repo, &["spawn", "x"]);
    newgit_ok(&repo, &["stop", "--evict", "x"]);
    let caches = store.paths().metadata_root.join("caches");
    cache(&caches.join("build/cache"), "stored\n");

    let out = json_of(&newgit_ok(&repo, &["start", "x", "--json"]));
    assert_eq!(out["caches"][0]["how"], "moved");
    assert!(!caches.join("build").exists());

    newgit_ok(&repo, &["spawn", "y"]);
    cache(&temp.join("workspaces/y/build"), "whole\n");
    let out = json_of(&newgit_ok(&repo, &["remove", "y", "--json"]));
    assert_eq!(
        out["caches"],
        json!([{ "path": "build", "action": "stored" }])
    );
}

/// A `start` cut short with a cache another workspace also has: the next
/// `start` deletes it from what it saves aside, which keeps only the
/// user's.
#[test]
fn a_saved_aside_copy_keeps_no_cache_another_workspace_has() {
    let (_guard, temp) = tempdir("caches-saved-aside");
    if !clones_here(&temp) {
        return;
    }
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    newgit_ok(&repo, &["spawn", "y"]);
    let x = temp.join("workspaces/x");
    cache(&x.join("target"), "x\n");
    cache(&temp.join("workspaces/y/target"), "y\n");
    newgit_ok(&repo, &["stop", "--evict", "x"]);

    let killed = newgit_env(
        &repo,
        &["start", "x"],
        &[("NEWGIT_TEST_KILL_AT", "restore-before-undo")],
    );
    assert_eq!(killed.status.code(), Some(137), "{}", killed.stderr);
    assert_eq!(read(&x.join("target/debug/build")), "y\n", "cloned from y");

    newgit_ok(&repo, &["start", "x"]);
    let saved = temp.join("workspaces/.x.interrupted-restore");
    assert!(saved.exists());
    assert!(
        !saved.join("target").exists(),
        "y has one, so it is not kept"
    );
    assert_eq!(read(&x.join("target/debug/build")), "y\n");
}
