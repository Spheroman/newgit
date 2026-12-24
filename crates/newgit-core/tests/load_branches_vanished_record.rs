//! A record removed while another command lists every record. `remove`
//! archives a record by renaming it away, holding only its own instance's
//! lock, so a record can vanish between `load_branches`' listing and its
//! read. That used to fail a command on another instance.

use std::process::Command;
use std::sync::mpsc;
use std::thread;

use camino::{Utf8Path, Utf8PathBuf};
use newgit_core::SourceSubstrate;
use newgit_core::manager::BranchManager;
use newgit_core::store::MetadataStore;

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

fn tempdir() -> (tempfile::TempDir, Utf8PathBuf) {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = Utf8PathBuf::from_path_buf(temp.path().canonicalize().expect("canonicalize"))
        .expect("utf8 tempdir");
    (temp, path)
}

fn setup(temp: &Utf8Path) -> MetadataStore {
    let repo = temp.join("store");
    std::fs::create_dir_all(&repo).expect("mkdir");
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("README.md"), "hello\n").expect("write");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "initial"]);

    let store = MetadataStore::init(&repo, "proj", SourceSubstrate::Git).expect("init");
    let mut config = store.load_config().expect("config");
    config.workspace = Some(newgit_core::config::WorkspaceSection {
        root: Some(temp.join("workspaces")),
    });
    store.write_config(&config).expect("write config");
    store
}

fn manager_at(root: &Utf8Path) -> BranchManager {
    BranchManager::open(MetadataStore::at(root.to_path_buf())).expect("manager")
}

/// A record removed while another command lists the records is not an
/// error for that command: `remove` archives the record by renaming it, so
/// it can vanish between the listing and the read. The instance is gone,
/// and the listing goes on without it. A `stop --evict` racing a `remove`
/// of another instance used to fail reading the removed one's record.
#[test]
fn a_record_removed_while_records_are_listed_is_skipped() {
    let (_guard, temp) = tempdir();
    let store = setup(&temp);
    let root = store.paths().project_root.clone();
    manager_at(&root).spawn("x", None).expect("spawn x");
    manager_at(&root).spawn("y", None).expect("spawn y");
    let record = store.paths().branches.join("y.toml");
    let aside = temp.join("y.toml.aside");

    let (done_tx, done_rx) = mpsc::channel();
    let remover = thread::spawn(move || {
        for _ in 0..2000 {
            std::fs::rename(&record, &aside).expect("archive");
            std::fs::rename(&aside, &record).expect("restore");
        }
        done_tx.send(()).expect("send");
    });

    let mut loads = 0;
    while done_rx.try_recv().is_err() {
        let branches = store
            .load_branches()
            .unwrap_or_else(|error| panic!("load {loads} failed: {error}"));
        assert!(branches.iter().any(|branch| branch.name == "x"));
        loads += 1;
    }
    remover.join().expect("remover");
    assert!(loads > 0);
}
