//! Build caches at their edges: a store that already has a copy, a tag
//! ignored without its directory, a `start` cut short with the store's
//! copy inside, a store that cannot take one, a cache also declared
//! `disposable`, a gitlink Git knows only from its index, and what cleanup
//! may delete.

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

fn json_of(run: &Run) -> Value {
    serde_json::from_str(&run.stdout).unwrap_or_else(|_| panic!("json: {}", run.stderr))
}

fn read(path: &Utf8Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|_| "<missing>".to_owned())
}

fn ignore(repo: &Utf8Path, rules: &str) {
    std::fs::write(repo.join(".gitignore"), rules).expect("write");
    git(repo, &["commit", "-qam", "ignore"]);
}

/// A last copy that arrives where the store already has one is dropped,
/// saying so, and the stored one is kept.
#[test]
fn the_store_keeps_its_copy_and_the_newcomer_is_dropped() {
    let (_guard, temp) = tempdir("caches-store-has-one");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    cache(&temp.join("workspaces/x/target"), "new\n");
    let stored = store.paths().metadata_root.join("caches/target");
    cache(&stored, "old\n");

    let out = json_of(&newgit_ok(&repo, &["remove", "x", "--json"]));
    assert_eq!(
        out["caches"],
        json!([{ "path": "target", "action": "dropped", "why": "the store already has one" }])
    );
    assert_eq!(read(&stored.join("debug/build")), "old\n");
}

/// A cache inside or around one the store holds is dropped with the
/// reason, and neither hides or deletes the other.
#[test]
fn a_cache_nested_in_or_around_a_stored_one_is_dropped() {
    for (stored_path, arriving, why) in [
        (
            "build/cache",
            "build",
            "the store holds `build/cache`, inside it",
        ),
        (
            "build",
            "build/cache",
            "the store holds `build`, which contains it",
        ),
    ] {
        let (_guard, temp) = tempdir("caches-nested");
        let store = setup(&temp);
        let repo = store.paths().project_root.clone();
        ignore(&repo, "target/\nbuild/\n");
        newgit_ok(&repo, &["spawn", "x"]);
        cache(&temp.join("workspaces/x").join(arriving), "new\n");
        let caches = store.paths().metadata_root.join("caches");
        cache(&caches.join(stored_path), "old\n");

        let out = json_of(&newgit_ok(&repo, &["remove", "x", "--json"]));
        assert_eq!(
            out["caches"],
            json!([{ "path": arriving, "action": "dropped", "why": why }]),
            "{arriving}"
        );
        assert_eq!(read(&caches.join(stored_path).join("debug/build")), "old\n");
    }
}

/// `CACHEDIR.TAG` ignored by name leaves its directory unignored: `notes/`
/// is no cache, is never cloned, and an eviction still refuses over its
/// ignored `local.env`.
#[test]
fn a_directory_whose_tag_alone_is_ignored_is_no_cache() {
    let (_guard, temp) = tempdir("caches-tag-only");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    ignore(&repo, "target/\nCACHEDIR.TAG\n*.env\n");
    newgit_ok(&repo, &["spawn", "x"]);
    let x = temp.join("workspaces/x");
    std::fs::create_dir_all(x.join("notes")).expect("mkdir");
    std::fs::write(x.join("notes/CACHEDIR.TAG"), TAG).expect("tag");
    std::fs::write(x.join("notes/draft.md"), "mine\n").expect("write");
    std::fs::write(x.join("notes/local.env"), "SECRET=1\n").expect("write");

    let out = json_of(&newgit_ok(&repo, &["spawn", "y", "--json"]));
    assert_eq!(out["caches"], json!([]));
    assert!(!temp.join("workspaces/y/notes").exists());

    let run = refused(&repo, &["stop", "--evict", "x"], "not evicting `x`");
    assert!(run.stderr.contains("notes/local.env"), "{}", run.stderr);
    assert_eq!(read(&x.join("notes/draft.md")), "mine\n");
}

/// A `start` killed after the store's copy was moved in: the next `start`
/// takes the cache back out of what it saves aside, and brings it back.
#[test]
fn an_interrupted_start_does_not_strand_the_last_copy() {
    let (_guard, temp) = tempdir("caches-interrupted-start");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    let ws = temp.join("workspaces/x");
    cache(&ws.join("target"), "built\n");
    newgit_ok(&repo, &["stop", "--evict", "x"]);
    let stored = store.paths().metadata_root.join("caches/target");
    assert!(stored.exists());

    let killed = newgit_env(
        &repo,
        &["start", "x"],
        &[("NEWGIT_TEST_KILL_AT", "restore-before-undo")],
    );
    assert_eq!(killed.status.code(), Some(137), "{}", killed.stderr);
    assert_eq!(read(&ws.join("target/debug/build")), "built\n");

    newgit_ok(&repo, &["start", "x"]);
    assert_eq!(read(&ws.join("target/debug/build")), "built\n");
    let saved = temp.join("workspaces/.x.interrupted-restore");
    assert!(saved.exists(), "what was at the path is kept");
    assert!(!saved.join("target").exists(), "but not the cache");
    assert!(!stored.exists());
}

/// A store that cannot take the last copy says why, and never that another
/// workspace has one.
#[test]
fn a_store_that_cannot_take_it_says_why() {
    let (_guard, temp) = tempdir("caches-store-fails");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    cache(&temp.join("workspaces/x/target"), "built\n");
    // A file where the store's directory goes.
    std::fs::write(store.paths().metadata_root.join("caches"), "").expect("write");

    let out = json_of(&newgit_ok(&repo, &["remove", "x", "--json"]));
    assert_eq!(out["caches"][0]["action"], "dropped");
    let why = out["caches"][0]["why"].as_str().expect("why");
    assert!(!why.contains("another workspace"), "{why}");
    assert!(why.contains("could not be made"), "{why}");
}

/// A cache also declared `disposable` is a cache: its last copy is kept,
/// and `disposed` does not list it.
#[test]
fn a_cache_declared_disposable_is_still_a_cache() {
    let (_guard, temp) = tempdir("caches-disposable");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    std::fs::write(
        store.paths().resources.join("build-output.toml"),
        "ownership = \"workspace\"\ndisposable = [\"target\"]\n",
    )
    .expect("write resource");
    newgit_ok(&repo, &["spawn", "x"]);
    cache(&temp.join("workspaces/x/target"), "built\n");

    let out = json_of(&newgit_ok(&repo, &["stop", "--evict", "x", "--json"]));
    assert_eq!(
        out["caches"],
        json!([{ "path": "target", "action": "stored" }])
    );
    assert_eq!(out["evicted"]["disposed"], json!([]));
    let stored = store.paths().metadata_root.join("caches/target");
    assert_eq!(read(&stored.join("debug/build")), "built\n");
}

/// A gitlink at `sub` that only the index knows (no `.git` on disk) makes
/// `git check-ignore` fail for `sub/out`: that costs only `sub/out`, and
/// `target` is still seeded.
#[test]
fn a_gitlink_only_the_index_knows_costs_only_its_own_path() {
    let (_guard, temp) = tempdir("caches-gitlink");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    let head = git_out(&repo, &["rev-parse", "HEAD"]);
    git(
        &repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},sub", head.trim()),
        ],
    );
    git(&repo, &["commit", "-qm", "a gitlink"]);
    newgit_ok(&repo, &["spawn", "x"]);
    let x = temp.join("workspaces/x");
    cache(&x.join("sub/out"), "under the gitlink\n");
    cache(&x.join("target"), "top\n");

    let out = json_of(&newgit_ok(&repo, &["spawn", "y", "--json"]));
    let changes = out["caches"].as_array().expect("caches");
    let target = changes
        .iter()
        .find(|change| change["path"] == "target")
        .unwrap_or_else(|| panic!("target is reported: {}", out["caches"]));
    assert!(
        !target["why"]
            .as_str()
            .unwrap_or_default()
            .contains("check-ignore"),
        "{target}"
    );
    assert!(!temp.join("workspaces/y/sub/out").exists());
}

/// After a kill at `evict-after-rename`, a second `stop --evict` says the
/// instance is evicted and puts the cache away too.
#[test]
fn a_second_eviction_recovers_the_cache_too() {
    let (_guard, temp) = tempdir("caches-second-evict");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    cache(&temp.join("workspaces/x/target"), "built\n");
    let killed = newgit_env(
        &repo,
        &["stop", "x", "--evict"],
        &[("NEWGIT_TEST_KILL_AT", "evict-after-rename")],
    );
    assert_eq!(killed.status.code(), Some(137));

    let out = json_of(&newgit_ok(&repo, &["stop", "--evict", "x", "--json"]));
    assert_eq!(
        out["caches"],
        json!([{ "path": "target", "action": "stored" }])
    );
    let stored = store.paths().metadata_root.join("caches/target");
    assert_eq!(read(&stored.join("debug/build")), "built\n");
    assert!(!temp.join("workspaces/.x.evicting").exists());
}

/// `remove` puts away the caches of a workspace an earlier eviction moved
/// aside and was killed before deleting, first thing.
#[test]
fn remove_recovers_what_an_interrupted_eviction_moved_aside() {
    let (_guard, temp) = tempdir("caches-remove-trash");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    cache(&temp.join("workspaces/x/target"), "built\n");
    let killed = newgit_env(
        &repo,
        &["stop", "x", "--evict"],
        &[("NEWGIT_TEST_KILL_AT", "evict-after-rename")],
    );
    assert_eq!(killed.status.code(), Some(137));

    let out = json_of(&newgit_ok(&repo, &["remove", "x", "--json"]));
    assert_eq!(
        out["caches"],
        json!([{ "path": "target", "action": "stored" }])
    );
    let stored = store.paths().metadata_root.join("caches/target");
    assert_eq!(read(&stored.join("debug/build")), "built\n");
    assert!(!temp.join("workspaces/.x.evicting").exists());
}

/// Emptying the store leaves nothing behind it in `.newgit/local/`.
#[test]
fn emptying_the_store_leaves_nothing() {
    let (_guard, temp) = tempdir("caches-empty-store");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    cache(&temp.join("workspaces/x/target"), "built\n");
    newgit_ok(&repo, &["remove", "x"]);
    let caches = store.paths().metadata_root.join("caches");
    assert!(caches.exists());
    newgit_ok(&repo, &["cleanup"]);
    assert!(!caches.exists());
    let local = store.paths().metadata_root.join("local");
    let left: Vec<String> = std::fs::read_dir(&local)
        .expect("read")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("caches.deleting"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// Cleanup deletes a seeding directory beside a gone workspace only when
/// newgit's marker says newgit made it.
#[test]
fn cleanup_deletes_only_seeding_dirs_newgit_marked() {
    let (_guard, temp) = tempdir("caches-seeding-marker");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    let root = temp.join("workspaces");
    let marked = root.join(".gone.seeding");
    let unmarked = root.join(".other.seeding");
    std::fs::create_dir_all(marked.join("clone")).expect("mkdir");
    std::fs::write(marked.join(newgit_core::caches::SEEDING_MARKER), "newgit\n").expect("write");
    std::fs::create_dir_all(&unmarked).expect("mkdir");
    std::fs::write(unmarked.join("mine.txt"), "not newgit's\n").expect("write");

    let run = newgit_ok(&repo, &["cleanup"]);
    assert!(!marked.exists());
    assert_eq!(read(&unmarked.join("mine.txt")), "not newgit's\n");
    assert!(run.stdout.contains(".other.seeding") || run.stderr.contains(".other.seeding"));
}
