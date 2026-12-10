//! Build caches with no configuration: an ignored directory holding a
//! `CACHEDIR.TAG` (what Cargo writes into `target/`) goes with `stop
//! --evict` and `remove` as declared `disposable` output does, the
//! project's last copy into its cache store, and a workspace `spawn` or
//! `start` makes gets a copy-on-write clone of the freshest copy before
//! anything runs in it. A venv is never cloned, and a tagged directory
//! holding a Git repository is not a cache.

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

/// Whether this filesystem clones: where it does not, nothing is seeded.
fn clones_here(temp: &Utf8Path) -> bool {
    cache(&temp.join("probe"), "x");
    let ok =
        newgit_core::caches::clone_cache(&temp.join("probe"), &temp.join("probe-clone")).is_ok();
    let _ = std::fs::remove_dir_all(temp.join("probe-clone"));
    ok
}

fn json_of(run: &Run) -> Value {
    serde_json::from_str(&run.stdout).expect("json")
}

fn read(path: &Utf8Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

#[test]
fn the_last_copy_is_stored_at_eviction_and_seeded_back_at_start() {
    let (_guard, temp) = tempdir("caches-last-copy");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    let ws = temp.join("workspaces/x");
    cache(&ws.join("target"), "built\n");
    std::fs::write(ws.join("notes.txt"), "mine\n").expect("write");

    let out = json_of(&newgit_ok(&repo, &["stop", "--evict", "x", "--json"]));
    assert_eq!(
        out["caches"],
        json!([{ "path": "target", "action": "stored" }])
    );
    assert_eq!(out["evicted"]["disposed"], json!([]));
    assert_eq!(out["evicted"]["discarded"], json!([]));
    assert!(!ws.join("target").exists());
    let stored = store.paths().metadata_root.join("caches/target");
    assert_eq!(read(&stored.join("debug/build")), "built\n");

    // Moved back, not cloned: it works with no copy-on-write, and the
    // store keeps no second copy.
    let out = json_of(&newgit_ok(&repo, &["start", "x", "--json"]));
    assert_eq!(read(&ws.join("notes.txt")), "mine\n");
    assert_eq!(
        out["caches"],
        json!([{ "path": "target", "action": "seeded", "how": "moved", "from": stored }])
    );
    assert_eq!(read(&ws.join("target/debug/build")), "built\n");
    assert_eq!(git_out(&ws, &["status", "--porcelain"]), "?? notes.txt\n");
    assert!(!stored.exists());

    // `cleanup --purge-archived` empties the store.
    newgit_ok(&repo, &["stop", "--evict", "x"]);
    assert!(stored.exists());
    newgit_ok(&repo, &["cleanup", "--purge-archived"]);
    assert!(!stored.exists());
}

#[test]
fn a_cache_another_workspace_holds_is_dropped() {
    let (_guard, temp) = tempdir("caches-dropped");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    newgit_ok(&repo, &["spawn", "y"]);
    cache(&temp.join("workspaces/x/target"), "x\n");
    cache(&temp.join("workspaces/y/target"), "y\n");

    let run = newgit_ok(&repo, &["stop", "--evict", "x"]);
    assert!(
        run.stdout
            .contains("`target` has a CACHEDIR.TAG; dropped as a build cache"),
        "{}",
        run.stdout
    );
    assert!(!store.paths().metadata_root.join("caches/target").exists());

    // y held the last copy, now that x is evicted.
    let out = json_of(&newgit_ok(&repo, &["remove", "y", "--json"]));
    assert_eq!(
        out["caches"],
        json!([{ "path": "target", "action": "stored" }])
    );
    assert_eq!(out["disposed"], json!([]));
}

#[test]
fn spawn_seeds_from_the_freshest_copy_before_anything_runs() {
    let (_guard, temp) = tempdir("caches-seed");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    newgit_ok(&repo, &["spawn", "y"]);
    cache(&temp.join("workspaces/x/target"), "older\n");
    std::thread::sleep(std::time::Duration::from_millis(50));
    cache(&temp.join("workspaces/y/target"), "newer\n");

    let out = json_of(&newgit_ok(&repo, &["spawn", "z", "--json"]));
    let ws = temp.join("workspaces/z");
    if clones_here(&temp) {
        assert_eq!(
            out["caches"],
            json!([{
                "path": "target",
                "action": "seeded",
                "how": "cloned",
                "from": temp.join("workspaces/y/target"),
            }])
        );
        assert_eq!(read(&ws.join("target/debug/build")), "newer\n");
        assert_eq!(git_out(&ws, &["status", "--porcelain"]), "");
    } else {
        assert!(!ws.join("target").exists(), "never a full copy");
    }
    let leftovers: Vec<String> = std::fs::read_dir(temp.join("workspaces"))
        .expect("read")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".seeding"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn a_venv_is_never_seeded() {
    let (_guard, temp) = tempdir("caches-venv");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    std::fs::write(repo.join(".gitignore"), "target/\n.venv/\n").expect("write");
    git(&repo, &["commit", "-qam", "ignore .venv"]);
    newgit_ok(&repo, &["spawn", "x"]);
    // uv tags its venvs; their scripts name this workspace's python.
    let venv = temp.join("workspaces/x/.venv");
    cache(&venv, "x\n");
    std::fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").expect("write");

    let out = json_of(&newgit_ok(&repo, &["spawn", "y", "--json"]));
    assert_eq!(out["caches"], json!([]));
    assert!(!temp.join("workspaces/y/.venv").exists());

    // A cache all the same: dropped at eviction, and never stored.
    let out = json_of(&newgit_ok(&repo, &["stop", "--evict", "x", "--json"]));
    assert_eq!(
        out["caches"],
        json!([{
            "path": ".venv",
            "action": "dropped",
            "why": "a venv names its own path, so it is never stored",
        }])
    );
    assert!(!store.paths().metadata_root.join("caches/.venv").exists());
}

#[test]
fn a_repository_inside_a_tagged_directory_refuses() {
    let (_guard, temp) = tempdir("caches-git-inside");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    let ws = temp.join("workspaces/x");
    cache(&ws.join("target"), "built\n");
    // As `pip install -e git+…` clones into `.venv/src/<pkg>`.
    std::fs::create_dir_all(ws.join("target/src/pkg/.git")).expect("mkdir");
    std::fs::write(ws.join("target/src/pkg/work.py"), "mine\n").expect("write");

    let run = refused(&repo, &["stop", "--evict", "x"], "not evicting `x`");
    assert!(run.stderr.contains("`target/ (3 files)`"), "{}", run.stderr);
    assert!(
        ws.join("target/src/pkg/work.py").exists(),
        "nothing was deleted"
    );
}

#[test]
fn a_forged_tag_is_no_tag() {
    let (_guard, temp) = tempdir("caches-forged");
    let store = setup(&temp);
    let repo = store.paths().project_root.clone();
    newgit_ok(&repo, &["spawn", "x"]);
    let ws = temp.join("workspaces/x");
    std::fs::create_dir_all(ws.join("target")).expect("mkdir");
    std::fs::write(ws.join("target/CACHEDIR.TAG"), "Signature: no\n").expect("write");
    refused(&repo, &["stop", "--evict", "x"], "`target/ (1 file)`");
    assert!(ws.join("target/CACHEDIR.TAG").exists());
}
