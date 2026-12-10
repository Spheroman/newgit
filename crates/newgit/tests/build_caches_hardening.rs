//! Build caches under pressure: tracker content that carries a tag, two
//! commands at once, crashes part way, paths Git cannot be asked about, and
//! the cache store never keeping a copy a workspace has.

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

fn names_in(dir: &Utf8Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("read")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A tracker outside Git owns `data/`, which holds a CACHEDIR.TAG: it is
/// that tracker's content, never cloned into another instance and never
/// put in the cache store.
#[test]
fn a_tracker_owned_directory_with_a_tag_is_no_cache() {
    let (_guard, temp) = tempdir("caches-tracker");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["tracker", "create", "data"]);
    newgit_ok(&repo, &["tracker", "track", "data", "data"]);
    newgit_ok(&repo, &["spawn", "x"]);
    let x = temp.join("workspaces/x");
    std::fs::create_dir_all(x.join("data")).expect("mkdir");
    std::fs::write(x.join("data/CACHEDIR.TAG"), TAG).expect("tag");
    std::fs::write(x.join("data/secret.txt"), "x's own\n").expect("write");

    let out = json_of(&newgit_ok(&repo, &["spawn", "y", "--json"]));
    assert_eq!(out["caches"], json!([]));
    let y = temp.join("workspaces/y");
    assert_eq!(read(&y.join("data/secret.txt")), "<missing>");

    let out = json_of(&newgit_ok(&repo, &["stop", "--evict", "x", "--json"]));
    assert_eq!(out["caches"], json!([]));
    assert!(!store.paths().metadata_root.join("caches/data").exists());
    newgit_ok(&repo, &["start", "x"]);
    assert_eq!(read(&x.join("data/secret.txt")), "x's own\n");
}

/// An untracked directory holding only ignored content, with a cache in
/// it: the cache is found once, and its stored copy survives.
#[test]
fn a_cache_in_an_untracked_directory_is_stored_once() {
    let (_guard, temp) = tempdir("caches-once");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    let ws = temp.join("workspaces/x");
    cache(&ws.join("out/target"), "built\n");

    let out = json_of(&newgit_ok(&repo, &["stop", "--evict", "x", "--json"]));
    assert_eq!(
        out["caches"],
        json!([{ "path": "out/target", "action": "stored" }])
    );
    let stored = store.paths().metadata_root.join("caches/out/target");
    assert_eq!(read(&stored.join("debug/build")), "built\n");
}

/// Two instances hold the cache and both go at once: one copy is kept,
/// every time.
#[test]
fn two_removes_at_once_keep_a_copy() {
    for round in 0..4 {
        let (_guard, temp) = tempdir("caches-two-removes");
        let store = setup(&temp);
        let repo = store.paths().project_root.clone();
        newgit_ok(&repo, &["spawn", "x"]);
        newgit_ok(&repo, &["spawn", "y"]);
        cache(&temp.join("workspaces/x/target"), "x\n");
        cache(&temp.join("workspaces/y/target"), "y\n");
        let (a, b) = (repo.clone(), repo.clone());
        let one = std::thread::spawn(move || newgit(&a, &["remove", "x", "--json"]));
        let two = std::thread::spawn(move || newgit(&b, &["remove", "y", "--json"]));
        let (one, two) = (one.join().expect("join"), two.join().expect("join"));
        assert!(one.status.success(), "{}", one.stderr);
        assert!(two.status.success(), "{}", two.stderr);
        let stored = store.paths().metadata_root.join("caches/target");
        assert!(
            stored.join("debug/build").exists(),
            "round {round}: no copy kept ({} | {})",
            json_of(&one)["caches"],
            json_of(&two)["caches"]
        );
    }
}

/// An eviction and a remove at once: one copy is kept, every time.
#[test]
fn an_eviction_and_a_remove_at_once_keep_a_copy() {
    for round in 0..4 {
        let (_guard, temp) = tempdir("caches-evict-remove");
        let store = setup(&temp);
        let repo = store.paths().project_root.clone();
        newgit_ok(&repo, &["spawn", "x"]);
        newgit_ok(&repo, &["spawn", "y"]);
        cache(&temp.join("workspaces/x/target"), "x\n");
        cache(&temp.join("workspaces/y/target"), "y\n");
        let (a, b) = (repo.clone(), repo.clone());
        let one = std::thread::spawn(move || newgit(&a, &["stop", "--evict", "x", "--json"]));
        let two = std::thread::spawn(move || newgit(&b, &["remove", "y", "--json"]));
        let (one, two) = (one.join().expect("join"), two.join().expect("join"));
        assert!(one.status.success(), "{}", one.stderr);
        assert!(two.status.success(), "{}", two.stderr);
        let stored = store.paths().metadata_root.join("caches/target");
        assert!(
            stored.join("debug/build").exists(),
            "round {round}: no copy kept ({} | {})",
            json_of(&one)["caches"],
            json_of(&two)["caches"]
        );
    }
}

/// Killed right after the workspace was moved aside: the next `start`
/// puts the cache back rather than deleting it with what was moved.
#[test]
fn a_crash_after_the_move_aside_keeps_the_cache_for_start() {
    let (_guard, temp) = tempdir("caches-kill-start");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    let ws = temp.join("workspaces/x");
    cache(&ws.join("target"), "built\n");
    let killed = newgit_env(
        &repo,
        &["stop", "x", "--evict"],
        &[("NEWGIT_TEST_KILL_AT", "evict-after-rename")],
    );
    assert_eq!(killed.status.code(), Some(137));

    newgit_ok(&repo, &["start", "x"]);
    assert_eq!(read(&ws.join("target/debug/build")), "built\n");
    assert!(!store.paths().metadata_root.join("caches/target").exists());
    let left: Vec<String> = names_in(&temp.join("workspaces"))
        .into_iter()
        .filter(|name| name.starts_with(".x."))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// The same crash, then `cleanup`: the cache goes to the store, and the
/// next `start` takes it back.
#[test]
fn a_crash_after_the_move_aside_keeps_the_cache_for_cleanup() {
    let (_guard, temp) = tempdir("caches-kill-cleanup");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    let ws = temp.join("workspaces/x");
    cache(&ws.join("target"), "built\n");
    let killed = newgit_env(
        &repo,
        &["stop", "x", "--evict"],
        &[("NEWGIT_TEST_KILL_AT", "evict-after-rename")],
    );
    assert_eq!(killed.status.code(), Some(137));

    newgit_ok(&repo, &["cleanup"]);
    let stored = store.paths().metadata_root.join("caches/target");
    assert_eq!(read(&stored.join("debug/build")), "built\n");
    newgit_ok(&repo, &["start", "x"]);
    assert_eq!(read(&ws.join("target/debug/build")), "built\n");
}

/// Killed part way through replacing a stored copy, at each step: the
/// next change to the store finishes it, and the new copy is the one kept.
#[test]
fn a_crash_while_replacing_a_stored_copy_loses_neither() {
    for point in ["cache-store-staged", "cache-store-swapped-out"] {
        let (_guard, temp) = tempdir("caches-kill-swap");
        let store = setup(&temp);
        let repo = store.paths().project_root.clone();
        // Spawned first, so neither takes the stored copy made below.
        newgit_ok(&repo, &["spawn", "keeper"]);
        newgit_ok(&repo, &["spawn", "x"]);
        cache(&temp.join("workspaces/x/target"), "new\n");
        let stored = store.paths().metadata_root.join("caches/target");
        cache(&stored, "old\n");

        let killed = newgit_env(&repo, &["remove", "x"], &[("NEWGIT_TEST_KILL_AT", point)]);
        assert_eq!(killed.status.code(), Some(137), "{point}");
        // A copy is there at every moment, under some name.
        let caches = store.paths().metadata_root.join("caches");
        let held = [
            stored.clone(),
            caches.join(".newgit-incoming/target"),
            caches.join(".newgit-outgoing/target"),
        ];
        assert!(
            held.iter().any(|copy| copy.join("debug/build").exists()),
            "{point}"
        );

        newgit_ok(&repo, &["cleanup"]);
        assert_eq!(read(&stored.join("debug/build")), "new\n", "{point}");
        assert_eq!(names_in(&caches), ["target"], "{point}");
    }
}

/// The store's copy is moved into the workspace that wants it, so the
/// store never holds one a workspace has; a sibling's is cloned.
#[test]
fn the_store_keeps_no_copy_a_workspace_has() {
    let (_guard, temp) = tempdir("caches-no-stale");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    let ws = temp.join("workspaces/x");
    cache(&ws.join("target"), "built\n");
    newgit_ok(&repo, &["stop", "--evict", "x"]);
    let out = json_of(&newgit_ok(&repo, &["start", "x", "--json"]));
    let stored = store.paths().metadata_root.join("caches/target");
    assert_eq!(out["caches"][0]["how"], "moved");
    assert!(!stored.exists());
    assert_eq!(read(&ws.join("target/debug/build")), "built\n");

    std::fs::write(ws.join("target/debug/build"), "rebuilt in x\n").expect("write");
    let out = json_of(&newgit_ok(&repo, &["spawn", "y", "--json"]));
    if clones_here(&temp) {
        assert_eq!(out["caches"][0]["how"], "cloned");
        assert_eq!(
            read(&temp.join("workspaces/y/target/debug/build")),
            "rebuilt in x\n"
        );
    } else {
        assert_eq!(out["caches"][0]["action"], "not seeded");
    }
    assert!(!stored.exists());
}

/// A cache three levels down is found the same way in a workspace being
/// evicted, in a sibling, and in the store.
#[test]
fn a_cache_three_levels_down_works_everywhere() {
    let (_guard, temp) = tempdir("caches-depth");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    let x = temp.join("workspaces/x");
    cache(&x.join("crates/foo/target"), "deep\n");

    let out = json_of(&newgit_ok(&repo, &["spawn", "y", "--json"]));
    if clones_here(&temp) {
        assert_eq!(out["caches"][0]["path"], "crates/foo/target");
        assert_eq!(out["caches"][0]["how"], "cloned");
        let out = json_of(&newgit_ok(&repo, &["remove", "y", "--json"]));
        assert_eq!(
            out["caches"],
            json!([{ "path": "crates/foo/target", "action": "dropped" }])
        );
    } else {
        assert_eq!(out["caches"][0]["action"], "not seeded");
        newgit_ok(&repo, &["remove", "y"]);
    }

    let out = json_of(&newgit_ok(&repo, &["stop", "--evict", "x", "--json"]));
    assert_eq!(
        out["caches"],
        json!([{ "path": "crates/foo/target", "action": "stored" }])
    );
    let out = json_of(&newgit_ok(&repo, &["spawn", "z", "--json"]));
    assert_eq!(out["caches"][0]["path"], "crates/foo/target");
    assert_eq!(out["caches"][0]["how"], "moved");
    assert_eq!(
        read(&temp.join("workspaces/z/crates/foo/target/debug/build")),
        "deep\n"
    );
}

/// `spawn --from-checkpoint` says what it seeded, in JSON and in text.
#[test]
fn spawn_from_a_checkpoint_reports_its_caches() {
    let (_guard, temp) = tempdir("caches-from-checkpoint");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    cache(&temp.join("workspaces/x/target"), "built\n");
    newgit_ok(&repo, &["checkpoint", "x"]);

    let out = json_of(&newgit_ok(
        &repo,
        &["spawn", "y", "--from-checkpoint", "x/ckpt_001", "--json"],
    ));
    assert_eq!(out["caches"][0]["path"], "target");
    let run = newgit_ok(&repo, &["spawn", "z", "--from-checkpoint", "x/ckpt_001"]);
    assert!(
        run.stdout.contains("build cache `target`"),
        "{}",
        run.stdout
    );
}

/// A folder the user tagged themselves is a cache, as the tag says: the
/// eviction names the tag as the reason it goes.
#[test]
fn a_users_tagged_folder_is_dropped_saying_why() {
    let (_guard, temp) = tempdir("caches-user-tag");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    std::fs::write(repo.join(".gitignore"), "target/\nscratch/\n").expect("write");
    git(&repo, &["commit", "-qam", "ignore scratch"]);
    newgit_ok(&repo, &["spawn", "x"]);
    newgit_ok(&repo, &["spawn", "y"]);
    for name in ["x", "y"] {
        let ws = temp.join("workspaces").join(name);
        std::fs::create_dir_all(ws.join("scratch")).expect("mkdir");
        std::fs::write(ws.join("scratch/CACHEDIR.TAG"), TAG).expect("tag");
    }
    let run = newgit_ok(&repo, &["stop", "--evict", "x"]);
    assert!(
        run.stdout
            .contains("`scratch` has a CACHEDIR.TAG; dropped as a build cache"),
        "{}",
        run.stdout
    );
}

/// A path Git cannot be asked about in the new workspace (here, under a
/// committed symlink) is left out, and the rest are still seeded.
#[test]
fn a_path_under_a_symlink_does_not_stop_the_others() {
    let (_guard, temp) = tempdir("caches-symlink");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    std::os::unix::fs::symlink("elsewhere", repo.join("lib")).expect("symlink");
    git(&repo, &["add", "lib"]);
    git(&repo, &["commit", "-qm", "a symlink"]);
    newgit_ok(&repo, &["spawn", "x"]);
    let x = temp.join("workspaces/x");
    // In x, `lib` is a real directory holding a cache; in a new workspace
    // it is the symlink, which `git check-ignore` refuses to look past.
    std::fs::remove_file(x.join("lib")).expect("rm");
    cache(&x.join("lib/target"), "under\n");
    cache(&x.join("target"), "top\n");

    let out = json_of(&newgit_ok(&repo, &["spawn", "y", "--json"]));
    let paths: Vec<&str> = out["caches"]
        .as_array()
        .expect("caches")
        .iter()
        .filter_map(|change| change["path"].as_str())
        .collect();
    assert_eq!(paths, ["target"], "{}", out["caches"]);
}

/// `caches` is in every JSON report, empty or not.
#[test]
fn caches_is_always_in_json() {
    let (_guard, temp) = tempdir("caches-json");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    let out = json_of(&newgit_ok(&repo, &["spawn", "x", "--json"]));
    assert_eq!(out["caches"], json!([]));
    let out = json_of(&newgit_ok(&repo, &["stop", "x", "--json"]));
    assert_eq!(out["caches"], json!([]));
    let out = json_of(&newgit_ok(&repo, &["start", "x", "--json"]));
    assert_eq!(out["caches"], json!([]));
    let out = json_of(&newgit_ok(&repo, &["remove", "x", "--json"]));
    assert_eq!(out["caches"], json!([]));
}

/// A venv whose `pyvenv.cfg` sits a level down is still a venv.
#[test]
fn a_venv_is_found_by_the_same_two_levels_as_git() {
    let (_guard, temp) = tempdir("caches-venv-deep");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    std::fs::write(repo.join(".gitignore"), "target/\nenvs/\n").expect("write");
    git(&repo, &["commit", "-qam", "ignore envs"]);
    newgit_ok(&repo, &["spawn", "x"]);
    let x = temp.join("workspaces/x");
    cache(&x.join("envs"), "x");
    std::fs::create_dir_all(x.join("envs/py")).expect("mkdir");
    std::fs::write(x.join("envs/py/pyvenv.cfg"), "home = /usr/bin\n").expect("write");
    let out = json_of(&newgit_ok(&repo, &["spawn", "y", "--json"]));
    assert_eq!(out["caches"], json!([]));
    assert!(!temp.join("workspaces/y/envs").exists());
}

/// Cleanup collects what the old layout and a cut-short seeding left in
/// the workspace root.
#[test]
fn cleanup_collects_stray_locks_and_probes() {
    let (_guard, temp) = tempdir("caches-strays");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    let root = temp.join("workspaces");
    for stray in [
        ".source-template.lock",
        ".source-template-abc123.lock",
        ".gone.seeding.probe",
    ] {
        std::fs::write(root.join(stray), "").expect("write");
    }
    // One beside a live workspace is that seeding's own.
    std::fs::write(root.join(".x.seeding.probe"), "").expect("write");
    newgit_ok(&repo, &["cleanup"]);
    let left: Vec<String> = names_in(&root)
        .into_iter()
        .filter(|name| name.ends_with(".lock") || name.ends_with(".probe"))
        .collect();
    assert_eq!(left, [".x.seeding.probe"]);
}
