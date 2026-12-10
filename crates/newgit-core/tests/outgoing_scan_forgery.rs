//! The record of passed outgoing walks (`newgit_core::scanned`, #325) never
//! stands for a commit no walk judged. From the review of #499:
//!
//! - A file's name cannot pass for a commit. A sibling branch committing a
//!   file named `\x01<id of a refused commit>` once had that commit
//!   recorded as passed, and the refused branch then went through.
//! - Rev syntax that leaves history out without `--not` (`X^!`, `A..B`) is
//!   never recorded, so a later whole walk is still whole.
//! - A deepened repo walks the history that came.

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
    let dir = std::env::temp_dir().join(format!("newgit-scan-forgery-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = Utf8PathBuf::from_path_buf(dir.canonicalize().expect("canonical")).expect("utf8");
    (TempDir(path.clone()), path)
}

/// `root`, and `env` owning `.env`, outside Git.
fn definitions() -> Vec<TrackerDefinition> {
    let mut env = TrackerDefinition::new(
        "env",
        "user".to_owned(),
        Storage::Local,
        vec![Utf8PathBuf::from(".env")],
    )
    .expect("definition");
    env.git = false;
    vec![TrackerDefinition::root(), env]
}

fn commit(repo: &Utf8Path, path: &str, contents: &str, message: &str) -> String {
    std::fs::write(repo.join(path), contents).expect("write");
    git(repo, &["add", "-f", "--", path]);
    git(repo, &["commit", "-q", "-m", message]);
    git(repo, &["rev-parse", "HEAD"])
}

fn scan(
    repo: &Utf8Path,
    rev_list: &[&str],
    all: &[TrackerDefinition],
) -> Option<(String, String, String)> {
    compose::scan_outgoing(repo, rev_list, &[], all, &HeldSealed::default(), None)
        .expect("scan")
        .outside_git
}

fn key(repo: &Utf8Path, rev_list: &[&str], all: &[TrackerDefinition]) -> Option<String> {
    scanned::key(repo, rev_list, &[], all, &HeldSealed::default(), None)
}

#[test]
fn a_file_named_like_a_commit_header_cannot_forge_a_passed_head() {
    let (_guard, repo) = tempdir();
    git(&repo, &["init", "-q", "-b", "main"]);
    let all = definitions();
    commit(&repo, "a.txt", "a\n", "a");

    git(&repo, &["checkout", "-q", "-b", "secret"]);
    let secret = commit(&repo, ".env", "TOKEN=1\n", "adds .env");
    let refused = scan(&repo, &["refs/heads/secret", "--not"], &all);
    assert_eq!(refused.map(|found| found.0), Some(secret.clone()));

    // A sibling whose file is named as the old header format marked a
    // commit, and as the new one cannot.
    git(&repo, &["checkout", "-q", "-b", "decoy", "main"]);
    commit(&repo, &format!("\u{1}{secret}"), "x\n", "decoy");
    commit(&repo, &format!("{secret} {secret}"), "x\n", "decoy 2");
    assert_eq!(scan(&repo, &["refs/heads/decoy", "--not"], &all), None);

    let key = key(&repo, &["refs/heads/decoy", "--not"], &all).expect("a key");
    let decoy = git(&repo, &["rev-parse", "decoy"]);
    assert_eq!(scanned::heads(&repo, &key), [decoy]);
    let refused = scan(&repo, &["refs/heads/secret", "--not"], &all);
    assert_eq!(
        refused.map(|found| found.0),
        Some(secret),
        "the refused commit went through on the decoy's record"
    );
}

#[test]
fn a_file_named_like_a_header_beside_a_secret_is_still_judged_with_it() {
    let (_guard, repo) = tempdir();
    git(&repo, &["init", "-q", "-b", "main"]);
    let all = definitions();
    let base = commit(&repo, "a.txt", "a\n", "a");
    std::fs::write(repo.join(format!("\u{1}{base}")), "x\n").expect("write");
    std::fs::write(repo.join("\nnewline"), "x\n").expect("write");
    std::fs::write(repo.join(".env"), "TOKEN=1\n").expect("write");
    git(&repo, &["add", "-f", "-A"]);
    git(&repo, &["commit", "-q", "-m", "all three"]);
    let found = scan(&repo, &["refs/heads/main"], &all).expect("refused");
    assert_eq!(found.1, ".env");
}

#[test]
fn rev_syntax_that_leaves_history_out_is_never_recorded() {
    let (_guard, repo) = tempdir();
    git(&repo, &["init", "-q", "-b", "main"]);
    let all = definitions();
    commit(&repo, ".env", "TOKEN=1\n", "adds .env");
    let head = commit(&repo, "a.txt", "a\n", "a");
    // These leave history out without `--not`.
    for spec in [
        format!("{head}^!"),
        format!("{head}~1..{head}"),
        format!("^{head}~1"),
    ] {
        assert_eq!(key(&repo, &[spec.as_str()], &all), None, "{spec} got a key");
        scanned::forget(&repo);
        assert_eq!(
            scan(&repo, &[spec.as_str()], &all),
            None,
            "{spec} walks one commit"
        );
        assert!(
            scan(&repo, &[head.as_str()], &all).is_some(),
            "{spec}: a later whole walk was cut short"
        );
    }
    // These name a commit, but not plainly: never recorded either.
    for spec in [
        "HEAD",
        "main",
        "refs/heads/main~0",
        "refs/heads/main@{0}",
        "refs/heads/main^{commit}",
    ] {
        assert_eq!(key(&repo, &[spec], &all), None, "{spec} got a key");
        assert!(
            scan(&repo, &[spec], &all).is_some(),
            "{spec} is walked whole"
        );
    }
    // What can be recorded: full ids and plain ref names.
    assert!(key(&repo, &[head.as_str()], &all).is_some());
    assert!(key(&repo, &["refs/heads/main"], &all).is_some());
}

#[test]
fn a_deepened_repo_walks_the_history_that_came() {
    let (_guard, temp) = tempdir();
    let origin = temp.join("origin");
    std::fs::create_dir_all(&origin).expect("mkdir");
    git(&origin, &["init", "-q", "-b", "main"]);
    let all = definitions();
    commit(&origin, ".env", "TOKEN=1\n", "adds .env");
    git(&origin, &["rm", "-q", ".env"]);
    git(&origin, &["commit", "-q", "-m", "removes .env"]);
    commit(&origin, "a.txt", "a\n", "a");

    let clone = temp.join("clone");
    std::fs::create_dir_all(&clone).expect("mkdir");
    git(
        &clone,
        &["clone", "-q", "--depth=1", &format!("file://{origin}"), "."],
    );
    let tip = git(&clone, &["rev-parse", "HEAD"]);
    assert_eq!(scan(&clone, &[tip.as_str()], &all), None);
    assert!(!scanned::heads(&clone, &key(&clone, &[tip.as_str()], &all).expect("key")).is_empty());
    git(&clone, &["fetch", "-q", "--unshallow"]);
    assert!(scan(&clone, &[tip.as_str()], &all).is_some());
}

#[test]
fn a_merge_whose_files_are_named_like_headers_is_still_judged_whole() {
    let (_guard, repo) = tempdir();
    git(&repo, &["init", "-q", "-b", "main"]);
    let all = definitions();
    let base = commit(&repo, "a.txt", "a\n", "a");
    git(&repo, &["checkout", "-q", "-b", "side"]);
    commit(&repo, "side.txt", "s\n", "side");
    git(&repo, &["checkout", "-q", "main"]);
    commit(&repo, "main.txt", "m\n", "main");
    git(&repo, &["merge", "-q", "--no-edit", "--no-commit", "side"]);
    // An evil merge: content of its own, named to look like headers.
    std::fs::write(repo.join(format!("\u{1}{base}")), "x\n").expect("write");
    std::fs::write(repo.join(".env"), "TOKEN=1\n").expect("write");
    git(&repo, &["add", "-f", "-A"]);
    git(&repo, &["commit", "-q", "-m", "evil merge"]);
    let merge = git(&repo, &["rev-parse", "HEAD"]);
    let found = compose::find_outside_git_unpublished(
        &repo,
        &[merge.as_str(), "--not", base.as_str()],
        &all,
        None,
    )
    .expect("scan")
    .expect("refused");
    assert_eq!(
        (found.0.as_str(), found.1.as_str()),
        (merge.as_str(), ".env")
    );
}
