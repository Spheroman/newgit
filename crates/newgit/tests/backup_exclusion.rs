//! Workspaces are kept out of Time Machine (#471), and nothing that isn't
//! newgit's is. The default workspace root is newgit's own, so the root is
//! marked. A configured `[workspace] root` might hold the user's own work,
//! so only what newgit creates under it is: each workspace and the source
//! templates.

#![cfg(target_os = "macos")]

use std::process::{Command, Output};

use camino::{Utf8Path, Utf8PathBuf};
use newgit_core::SourceSubstrate;
use newgit_core::config::WorkspaceSection;
use newgit_core::store::MetadataStore;

const EXCLUDE_ATTRIBUTE: &str = "com.apple.metadata:com_apple_backup_excludeItem";

fn git(dir: &Utf8Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir.as_str())
        .args(args)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A directory under the OS temp dir, unique per call, removed on drop.
struct TempDir(Utf8PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tempdir() -> (TempDir, Utf8PathBuf) {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("newgit-backup-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir tempdir");
    let path = Utf8PathBuf::from_path_buf(dir.canonicalize().expect("canonicalize"))
        .expect("utf8 tempdir");
    (TempDir(path.clone()), path)
}

/// A project at `temp/store`, with `root` as its `[workspace] root`, or the
/// default root when `None`.
fn setup(temp: &Utf8Path, root: Option<Utf8PathBuf>) -> MetadataStore {
    let repo = temp.join("store");
    std::fs::create_dir_all(&repo).expect("mkdir");
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("README.md"), "hello\n").expect("write");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "initial"]);

    let store = MetadataStore::init(&repo, "proj", SourceSubstrate::Git).expect("init");
    if root.is_some() {
        let mut config = store.load_config().expect("config");
        config.workspace = Some(WorkspaceSection { root });
        store.write_config(&config).expect("write config");
    }
    store
}

/// `newgit` in `repo`, with `home` as its home, so the default workspace
/// root lands under the test's directory.
fn newgit(repo: &Utf8Path, home: &Utf8Path, args: &[&str]) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_newgit"))
        .current_dir(repo.as_str())
        .args(args)
        .env("HOME", home.as_str())
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("newgit runs");
    assert!(
        output.status.success(),
        "newgit {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn excluded(path: &Utf8Path) -> bool {
    assert!(path.exists(), "{path} does not exist");
    Command::new("xattr")
        .args(["-p", EXCLUDE_ATTRIBUTE, path.as_str()])
        .output()
        .expect("xattr runs")
        .status
        .success()
}

fn templates(root: &Utf8Path) -> Vec<Utf8PathBuf> {
    std::fs::read_dir(root)
        .expect("read root")
        .map(|entry| {
            Utf8PathBuf::from_path_buf(entry.expect("entry").path()).expect("utf8 template")
        })
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.starts_with(".source-template"))
        })
        .collect()
}

#[test]
fn the_default_workspace_root_is_marked() {
    let (_guard, temp) = tempdir();
    let home = temp.join("home");
    std::fs::create_dir_all(&home).expect("mkdir home");
    let store = setup(&temp, None);
    let repo = store.paths().project_root.clone();

    newgit(&repo, &home, &["spawn", "x"]);

    // `~/.newgit/workspaces/proj-<hash>/`, the one root under this home.
    let roots: Vec<_> = std::fs::read_dir(home.join(".newgit/workspaces"))
        .expect("the default workspaces directory")
        .map(|entry| Utf8PathBuf::from_path_buf(entry.expect("entry").path()).expect("utf8"))
        .collect();
    let [root] = roots.as_slice() else {
        panic!("expected one default root, found {roots:?}");
    };
    assert!(excluded(root), "the default root {root} is not marked");
    assert!(
        !excluded(&repo.join(".newgit")),
        "the project's store is marked"
    );
}

#[test]
fn under_a_configured_root_only_what_newgit_made_is_marked() {
    let (_guard, temp) = tempdir();
    let home = temp.join("home");
    std::fs::create_dir_all(&home).expect("mkdir home");
    // A root shared with the user's own work.
    let root = temp.join("code");
    let mine = root.join("my-other-project");
    std::fs::create_dir_all(&mine).expect("mkdir mine");
    let store = setup(&temp, Some(root.clone()));
    let repo = store.paths().project_root.clone();

    newgit(&repo, &home, &["spawn", "x"]);

    assert!(!excluded(&root), "the configured root {root} is marked");
    assert!(!excluded(&mine), "the user's own {mine} is marked");
    assert!(excluded(&root.join("x")), "the workspace is not marked");
    let templates = templates(&root);
    assert!(!templates.is_empty(), "no source template under {root}");
    for template in templates {
        assert!(excluded(&template), "{template} is not marked");
    }
}

/// A restore moves the clone's entries into the workspace, not the staging
/// directory itself, so a workspace it has to create is marked on its own.
#[test]
fn a_workspace_a_restore_recreates_is_marked() {
    let (_guard, temp) = tempdir();
    let home = temp.join("home");
    std::fs::create_dir_all(&home).expect("mkdir home");
    let root = temp.join("code");
    let store = setup(&temp, Some(root.clone()));
    let repo = store.paths().project_root.clone();
    newgit(&repo, &home, &["spawn", "x"]);
    newgit(&repo, &home, &["checkpoint", "x"]);
    let workspace = root.join("x");
    std::fs::remove_dir_all(&workspace).expect("delete the workspace");

    newgit(&repo, &home, &["start", "x"]);

    assert!(excluded(&workspace), "the restored workspace is not marked");
    assert!(!excluded(&root), "the configured root {root} is marked");
}
