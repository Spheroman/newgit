//! `compose::scan_outgoing` records the heads of a walk that passed
//! (`newgit_core::scanned`, #325), and a later walk under the same rules
//! stops at them: only commits no passed walk judged are walked. What is
//! new is still judged, different rules are a different record, and a
//! record naming a commit the repo no longer has is ignored, never trusted.

use std::process::Command;

use camino::{Utf8Path, Utf8PathBuf};
use newgit_core::compose;
use newgit_core::scanned;
use newgit_core::tracker::{Storage, TrackerDefinition};
use newgit_core::tracker_repo::HeldSealed;

fn git(dir: &Utf8Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir.as_str())
        .args(["-c", "commit.gpgSign=false"])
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
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

struct TempDir(Utf8PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tempdir() -> (TempDir, Utf8PathBuf) {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("newgit-scan-record-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = Utf8PathBuf::from_path_buf(dir.canonicalize().expect("canonical")).expect("utf8");
    (TempDir(path.clone()), path)
}

/// `root`, and `env` owning `.env`: outside Git when `outside`.
fn definitions(outside: bool) -> Vec<TrackerDefinition> {
    let mut env = TrackerDefinition::new(
        "env",
        "user".to_owned(),
        Storage::Local,
        vec![Utf8PathBuf::from(".env")],
    )
    .expect("definition");
    env.git = !outside;
    vec![TrackerDefinition::root(), env]
}

fn commit(repo: &Utf8Path, path: &str, contents: &str, message: &str) -> String {
    std::fs::write(repo.join(path), contents).expect("write");
    git(repo, &["add", "-f", path]);
    git(repo, &["commit", "-q", "-m", message]);
    git(repo, &["rev-parse", "HEAD"])
}

fn scan(repo: &Utf8Path, tip: &str, all: &[TrackerDefinition]) -> Option<(String, String, String)> {
    compose::scan_outgoing(repo, &[tip], &[], all, &HeldSealed::default(), None)
        .expect("scan")
        .outside_git
}

fn key(repo: &Utf8Path, tip: &str, all: &[TrackerDefinition]) -> String {
    scanned::key(repo, &[tip], &[], all, &HeldSealed::default(), None).expect("a key")
}

#[test]
fn a_passed_walk_is_recorded_and_new_work_is_still_judged() {
    let (_guard, repo) = tempdir();
    git(&repo, &["init", "-q", "-b", "main"]);
    let all = definitions(true);
    commit(&repo, "a.txt", "a\n", "a");
    let clean = commit(&repo, "b.txt", "b\n", "b");

    assert_eq!(scan(&repo, "refs/heads/main", &all), None);
    assert_eq!(
        scanned::heads(&repo, &key(&repo, "refs/heads/main", &all)),
        std::slice::from_ref(&clean)
    );

    // New work behind the passed head is walked, and refused.
    let secret = commit(&repo, ".env", "TOKEN=1\n", "adds .env");
    let found = scan(&repo, "refs/heads/main", &all).expect("the new commit is judged");
    assert_eq!(
        (found.0.as_str(), found.1.as_str()),
        (secret.as_str(), ".env")
    );
    // A refused walk records nothing.
    assert_eq!(
        scanned::heads(&repo, &key(&repo, "refs/heads/main", &all)),
        [clean]
    );
}

#[test]
fn a_later_walk_stops_at_a_recorded_head() {
    let (_guard, repo) = tempdir();
    git(&repo, &["init", "-q", "-b", "main"]);
    let all = definitions(true);
    // `.env` is in history the record will say was judged: a walk that
    // stopped short of it is the proof that it stopped.
    commit(&repo, ".env", "TOKEN=1\n", "adds .env");
    let head = commit(&repo, "a.txt", "a\n", "a");
    assert!(
        scan(&repo, "refs/heads/main", &all).is_some(),
        "a whole walk finds it"
    );
    scanned::record(&repo, &key(&repo, "refs/heads/main", &all), &[head]);

    commit(&repo, "b.txt", "b\n", "b");
    assert_eq!(
        scan(&repo, "refs/heads/main", &all),
        None,
        "the walk went behind a recorded head"
    );
}

#[test]
fn other_rules_are_another_record() {
    let (_guard, repo) = tempdir();
    git(&repo, &["init", "-q", "-b", "main"]);
    commit(&repo, ".env", "TOKEN=1\n", "adds .env");
    // Passed while `.env` was in Git: nothing to refuse then.
    let inside = definitions(false);
    assert_eq!(scan(&repo, "refs/heads/main", &inside), None);
    // Taken out of Git, the same history is walked whole again.
    let outside = definitions(true);
    assert_ne!(
        key(&repo, "refs/heads/main", &inside),
        key(&repo, "refs/heads/main", &outside)
    );
    assert!(scan(&repo, "refs/heads/main", &outside).is_some());
}

#[test]
fn a_record_naming_a_commit_that_is_gone_is_ignored() {
    let (_guard, repo) = tempdir();
    git(&repo, &["init", "-q", "-b", "main"]);
    let all = definitions(true);
    let secret = commit(&repo, ".env", "TOKEN=1\n", "adds .env");
    scanned::record(
        &repo,
        &key(&repo, "refs/heads/main", &all),
        &["0123456789abcdef0123456789abcdef01234567".to_owned()],
    );
    let found = scan(&repo, "refs/heads/main", &all).expect("walked whole");
    assert_eq!(found.0, secret);
}

#[test]
fn excluding_anything_but_commit_ids_is_never_recorded() {
    let (_guard, repo) = tempdir();
    git(&repo, &["init", "-q", "-b", "main"]);
    let all = definitions(true);
    commit(&repo, "a.txt", "a\n", "a");
    let held = HeldSealed::default();
    // What `--all` or a ref name leaves out can move: no record can stand
    // for it. And a rev that is not a plain ref name may be rev syntax.
    for rev_list in [
        &["refs/heads/main", "--not", "--all"][..],
        &["refs/heads/main", "--not", "main"],
        &["main"],
        &["refs/heads/main~1"],
    ] {
        assert_eq!(scanned::key(&repo, rev_list, &[], &all, &held, None), None);
    }
    // Objects borrowed from elsewhere (a push's quarantine) neither.
    let env = [(
        "GIT_ALTERNATE_OBJECT_DIRECTORIES".to_owned(),
        "/x".to_owned(),
    )];
    assert_eq!(
        scanned::key(&repo, &["refs/heads/main"], &env, &all, &held, None),
        None
    );
}
