//! `move_main` moves a tracker's `main` only from where the caller last saw
//! it (#493's review). A checkpoint that encrypts a per-user `main` builds
//! the new history without moving `main` (`Branch::Unmoved`), then moves it
//! once; a `tracker merge` made in another instance meanwhile is kept, not
//! overwritten.

use camino::{Utf8Path, Utf8PathBuf};
use newgit_core::tracker_repo::{Branch, CaptureAt, TrackerRepo};

fn tempdir() -> (tempfile::TempDir, Utf8PathBuf) {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = Utf8PathBuf::from_path_buf(temp.path().canonicalize().expect("canonicalize"))
        .expect("utf8 tempdir");
    (temp, path)
}

fn deposit(repo: &TrackerRepo, dir: &Utf8Path, text: &str, branch: Branch<'_>) -> String {
    std::fs::write(dir.join("notes.md"), text).expect("write");
    repo.deposit(
        dir,
        CaptureAt {
            parent: None,
            branch,
            message: text,
            seal: None,
            private: false,
        },
    )
    .expect("deposit")
    .rev
}

#[test]
fn main_moves_only_from_where_it_was_seen() {
    let (_temp, root) = tempdir();
    let content = root.join("content");
    std::fs::create_dir_all(&content).expect("mkdir");
    let repo = TrackerRepo::new(&root.join("trackers.git"), &root.join("checkouts"), "notes");

    let seen = deposit(&repo, &content, "one", Branch::Main);
    let rebuilt = deposit(&repo, &content, "two", Branch::Unmoved);
    assert_eq!(
        repo.main().as_deref(),
        Some(seen.as_str()),
        "Unmoved moves nothing"
    );

    // Something else moved `main` meanwhile: it is kept.
    let merged = deposit(&repo, &content, "three", Branch::Main);
    assert!(!repo.move_main(&seen, &rebuilt).expect("move_main"));
    assert_eq!(repo.main().as_deref(), Some(merged.as_str()));

    // From where it is, it moves.
    assert!(repo.move_main(&merged, &rebuilt).expect("move_main"));
    assert_eq!(repo.main().as_deref(), Some(rebuilt.as_str()));
}
