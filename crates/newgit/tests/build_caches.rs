//! Build caches with no configuration: an ignored directory holding a
//! `CACHEDIR.TAG` (what Cargo writes into `target/`) goes with `stop
//! --evict` and `remove` as declared `disposable` output does, and a new or
//! restored workspace that lacks one gets a copy-on-write clone of the
//! newest a sibling has, in the background. `keep_caches = true` in
//! `~/.newgit/config.toml` keeps them through an eviction instead.

mod evict_support;

use camino::{Utf8Path, Utf8PathBuf};
use evict_support::*;
use serde_json::Value;

const TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# made by a test\n";

/// newgit with `HOME` in the test's directory, so this machine's own
/// `~/.newgit/config.toml` is never read.
fn ng(temp: &Utf8Path, args: &[&str]) -> Run {
    std::fs::create_dir_all(temp.join("home/.newgit")).expect("mkdir home");
    newgit_env(
        &temp.join("store"),
        args,
        &[
            ("HOME", temp.join("home").as_str()),
            ("GIT_AUTHOR_NAME", "test"),
            ("GIT_AUTHOR_EMAIL", "test@example.com"),
            ("GIT_COMMITTER_NAME", "test"),
            ("GIT_COMMITTER_EMAIL", "test@example.com"),
        ],
    )
}

fn ng_ok(temp: &Utf8Path, args: &[&str]) -> Run {
    let run = ng(temp, args);
    assert!(
        run.status.success(),
        "newgit {args:?} failed:\nstdout:\n{}\nstderr:\n{}",
        run.stdout,
        run.stderr
    );
    run
}

/// A `target/` that says it is a cache, holding `build` with `content`.
fn cache(workspace: &Utf8Path, content: &str) {
    std::fs::create_dir_all(workspace.join("target/debug")).expect("mkdir");
    std::fs::write(workspace.join("target/CACHEDIR.TAG"), TAG).expect("tag");
    std::fs::write(workspace.join("target/debug/build"), content).expect("write");
}

/// Whether this filesystem clones: where it does not, seeding must skip
/// rather than copy.
fn clones_here(temp: &Utf8Path) -> bool {
    let from = temp.join("probe");
    std::fs::create_dir_all(&from).expect("mkdir");
    std::fs::write(from.join("f"), "x").expect("write");
    let ok = newgit_core::caches::clone_tree(&from, &temp.join("probe-clone")).is_ok();
    let _ = std::fs::remove_dir_all(temp.join("probe-clone"));
    ok
}

/// Wait for the background seeding of `instance` to finish: it writes its
/// log, a line per cache, when it is done.
fn seeded(temp: &Utf8Path, instance: &str) -> String {
    for _ in 0..400 {
        let text = std::fs::read_to_string(log_of(temp, instance)).unwrap_or_default();
        if !text.is_empty() {
            return text;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("no seeding log for `{instance}`");
}

fn log_of(temp: &Utf8Path, instance: &str) -> Utf8PathBuf {
    let store = newgit_core::store::MetadataStore::discover(&temp.join("store"))
        .expect("store")
        .store;
    let slug = store.find_branch(instance).expect("instance").slug;
    store.paths().logs.join(slug).join("caches.log")
}

#[test]
fn a_cache_goes_with_an_eviction_without_a_declaration() {
    let (_guard, temp) = tempdir("caches-evict");
    setup(&temp);
    ng_ok(&temp, &["spawn", "x"]);
    let ws = temp.join("workspaces/x");
    cache(&ws, "built\n");
    std::fs::write(ws.join("notes.txt"), "mine\n").expect("write");

    let run = ng_ok(&temp, &["stop", "--evict", "x", "--json"]);
    let out: Value = serde_json::from_str(&run.stdout).expect("json");
    assert_eq!(
        out["evicted"]["disposed"],
        serde_json::json!([{ "path": "target", "resource": null, "files": null }]),
        "{}",
        run.stdout
    );
    assert_eq!(out["evicted"]["discarded"], serde_json::json!([]));
    assert_eq!(out["evicted"]["kept"], serde_json::json!([]));
    assert!(!ws.join("target").exists());

    let status = ng_ok(&temp, &["status"]);
    assert!(
        status
            .stdout
            .contains("dropped as disposable, for its build to refill: `target` (cache)"),
        "{}",
        status.stdout
    );
    ng_ok(&temp, &["start", "x"]);
    assert_eq!(
        std::fs::read_to_string(ws.join("notes.txt")).expect("back"),
        "mine\n"
    );
}

#[test]
fn an_untagged_ignored_file_beside_a_cache_still_refuses() {
    let (_guard, temp) = tempdir("caches-refuse");
    setup(&temp);
    ng_ok(&temp, &["spawn", "x"]);
    let ws = temp.join("workspaces/x");
    cache(&ws, "built\n");
    // A forged tag is no tag.
    std::fs::create_dir_all(ws.join("target/other")).expect("mkdir");
    std::fs::write(ws.join("target/other/CACHEDIR.TAG"), "Signature: no\n").expect("write");
    std::fs::write(ws.join(".gitignore"), "target/\n.env\n").expect("write");
    git(&ws, &["add", ".gitignore"]);
    git(&ws, &["commit", "-q", "-m", "ignore .env"]);
    std::fs::write(ws.join(".env"), "SECRET=1\n").expect("write");

    let run = ng(&temp, &["stop", "--evict", "x"]);
    assert!(!run.status.success(), "{}", run.stdout);
    assert!(run.stderr.contains("`.env`"), "{}", run.stderr);
    assert!(!run.stderr.contains("`target"), "{}", run.stderr);
    assert!(
        ws.join("target/debug/build").exists(),
        "nothing was deleted"
    );
}

#[test]
fn remove_names_the_cache_it_drops() {
    let (_guard, temp) = tempdir("caches-remove");
    setup(&temp);
    ng_ok(&temp, &["spawn", "x"]);
    cache(&temp.join("workspaces/x"), "built\n");
    let run = ng_ok(&temp, &["remove", "x"]);
    assert!(
        run.stdout
            .contains("dropped:   `target` (cache), disposable (its build refills it)"),
        "{}",
        run.stdout
    );
    assert!(
        !run.stdout.contains("no checkpoint holds"),
        "{}",
        run.stdout
    );
}

#[test]
fn spawn_seeds_a_cache_from_the_newest_sibling() {
    let (_guard, temp) = tempdir("caches-seed");
    setup(&temp);
    ng_ok(&temp, &["spawn", "x"]);
    ng_ok(&temp, &["spawn", "y"]);
    cache(&temp.join("workspaces/x"), "older\n");
    std::thread::sleep(std::time::Duration::from_millis(50));
    cache(&temp.join("workspaces/y"), "newer\n");

    ng_ok(&temp, &["spawn", "z"]);
    let ws = temp.join("workspaces/z");
    let log = seeded(&temp, "z");
    if clones_here(&temp) {
        assert_eq!(
            std::fs::read_to_string(ws.join("target/debug/build")).expect("seeded"),
            "newer\n",
            "{log}"
        );
        assert!(log.contains("`target`: cloned from"), "{log}");
        assert_eq!(git_out(&ws, &["status", "--porcelain"]), "");
    } else {
        assert!(!ws.join("target").exists(), "never a full copy");
        assert!(log.contains("a full copy is never made"), "{log}");
    }
    // Nothing is left beside the workspaces.
    let leftovers: Vec<String> = std::fs::read_dir(temp.join("workspaces"))
        .expect("read")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".seeding-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn start_after_an_eviction_seeds_the_cache_again() {
    let (_guard, temp) = tempdir("caches-start");
    setup(&temp);
    if !clones_here(&temp) {
        return;
    }
    ng_ok(&temp, &["spawn", "x"]);
    ng_ok(&temp, &["spawn", "y"]);
    cache(&temp.join("workspaces/x"), "x's\n");
    cache(&temp.join("workspaces/y"), "y's\n");
    ng_ok(&temp, &["stop", "--evict", "x"]);
    let ws = temp.join("workspaces/x");
    assert!(!ws.join("target").exists());
    let _ = std::fs::remove_file(log_of(&temp, "x"));

    ng_ok(&temp, &["start", "x"]);
    let log = seeded(&temp, "x");
    assert_eq!(
        std::fs::read_to_string(ws.join("target/debug/build")).expect("seeded"),
        "y's\n",
        "{log}"
    );
}

#[test]
fn keep_caches_keeps_them_through_an_eviction() {
    let (_guard, temp) = tempdir("caches-keep");
    setup(&temp);
    std::fs::create_dir_all(temp.join("home/.newgit")).expect("mkdir");
    std::fs::write(
        temp.join("home/.newgit/config.toml"),
        "keep_caches = true\n",
    )
    .expect("write");
    ng_ok(&temp, &["spawn", "x"]);
    let ws = temp.join("workspaces/x");
    cache(&ws, "built\n");
    std::fs::write(ws.join("notes.txt"), "mine\n").expect("write");

    let run = ng_ok(&temp, &["stop", "--evict", "x", "--json"]);
    let out: Value = serde_json::from_str(&run.stdout).expect("json");
    assert_eq!(
        out["evicted"]["kept"],
        serde_json::json!(["target"]),
        "{}",
        run.stdout
    );
    assert_eq!(out["evicted"]["disposed"], serde_json::json!([]));
    assert_eq!(
        std::fs::read_to_string(ws.join("target/debug/build")).expect("kept"),
        "built\n"
    );
    assert!(!ws.join("notes.txt").exists(), "the rest went");
    // Evicted all the same: a second eviction deletes nothing.
    ng_ok(&temp, &["stop", "--evict", "x"]);
    assert!(ws.join("target/debug/build").exists());

    ng_ok(&temp, &["start", "x"]);
    assert_eq!(
        std::fs::read_to_string(ws.join("notes.txt")).expect("back"),
        "mine\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("target/debug/build")).expect("still there"),
        "built\n"
    );
    assert!(!ws.join(".newgit/local/kept-caches").exists());
    assert_eq!(git_out(&ws, &["status", "--porcelain"]), "?? notes.txt\n");

    // And an evicted one with its cache kept removes cleanly.
    ng_ok(&temp, &["stop", "--evict", "x"]);
    let run = ng_ok(&temp, &["remove", "x"]);
    assert!(run.stdout.contains("`target` (cache)"), "{}", run.stdout);
    assert!(!ws.exists());
}

#[test]
fn something_written_beside_a_kept_cache_still_stops_the_restore() {
    let (_guard, temp) = tempdir("caches-keep-written");
    setup(&temp);
    std::fs::create_dir_all(temp.join("home/.newgit")).expect("mkdir");
    std::fs::write(
        temp.join("home/.newgit/config.toml"),
        "keep_caches = true\n",
    )
    .expect("write");
    ng_ok(&temp, &["spawn", "x"]);
    let ws = temp.join("workspaces/x");
    cache(&ws, "built\n");
    ng_ok(&temp, &["stop", "--evict", "x"]);
    std::fs::write(ws.join("stray.txt"), "written since\n").expect("write");

    let run = ng(&temp, &["start", "x"]);
    assert!(!run.status.success(), "{}", run.stdout);
    assert!(
        run.stderr.contains("holds more than its marker"),
        "{}",
        run.stderr
    );
    assert!(ws.join("stray.txt").exists());
}
