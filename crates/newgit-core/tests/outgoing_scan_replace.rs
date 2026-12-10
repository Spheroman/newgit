//! The outgoing walk judges the objects a push sends (from the final check
//! of #499):
//!
//! - `git log` follows `refs/replace/*`, and `git push` packs the originals:
//!   a commit replaced by a copy without its `.env` passed, and was recorded
//!   as passed, while the push sent the `.env`. The walk runs with
//!   `--no-replace-objects`.
//! - Grafts (`info/grafts`), which a push honours too, change what the walk
//!   reaches as they change, so a grafted walk is judged and never recorded.
//! - `i18n.logOutputEncoding` in UTF-16 or UTF-32 made every walk
//!   unreadable, so nothing could be pushed.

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
    let dir = std::env::temp_dir().join(format!("newgit-scan-replace-{}-{n}", std::process::id()));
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

fn scan(repo: &Utf8Path, rev_list: &[&str]) -> Option<(String, String, String)> {
    compose::scan_outgoing(
        repo,
        rev_list,
        &[],
        &definitions(),
        &HeldSealed::default(),
        None,
    )
    .expect("scan")
    .outside_git
}

fn key(repo: &Utf8Path, rev_list: &[&str]) -> Option<String> {
    scanned::key(
        repo,
        rev_list,
        &[],
        &definitions(),
        &HeldSealed::default(),
        None,
    )
}

#[test]
fn a_replaced_commit_is_judged_as_the_push_sends_it() {
    let (_guard, repo) = tempdir();
    git(&repo, &["init", "-q", "-b", "main"]);
    let base = commit(&repo, "a.txt", "a\n", "a");
    // X adds `.env` beside `b.txt`.
    std::fs::write(repo.join(".env"), "TOKEN=1\n").expect("write");
    std::fs::write(repo.join("b.txt"), "b\n").expect("write");
    git(&repo, &["add", "-f", ".env", "b.txt"]);
    git(&repo, &["commit", "-q", "-m", "b"]);
    let secret = git(&repo, &["rev-parse", "HEAD"]);
    let tip = commit(&repo, "c.txt", "c\n", "c");
    // X2: the same commit without the `.env`, and X replaced by it.
    git(&repo, &["checkout", "-q", "-b", "copy", &base]);
    let copy = commit(&repo, "b.txt", "b\n", "b");
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["replace", &secret, &copy]);
    assert!(
        !git(&repo, &["log", "--name-only", "--format=", &secret, "-1"]).contains(".env"),
        "Git itself now shows the copy"
    );

    let rev_list = [tip.as_str(), "--not", base.as_str()];
    let found = scan(&repo, &rev_list).expect("refused");
    assert_eq!(
        (found.0.as_str(), found.1.as_str()),
        (secret.as_str(), ".env")
    );
    let key = key(&repo, &rev_list).expect("a key");
    assert!(
        scanned::heads(&repo, &key).is_empty(),
        "a refused walk was recorded"
    );

    // The replace ref gone: still refused, and nothing recorded passed it.
    git(&repo, &["replace", "-d", &secret]);
    assert!(scan(&repo, &rev_list).is_some());
    assert!(scanned::heads(&repo, &key).is_empty());
}

#[test]
fn a_grafted_history_is_judged_and_never_recorded() {
    let (_guard, repo) = tempdir();
    git(&repo, &["init", "-q", "-b", "main"]);
    let secret = commit(&repo, ".env", "TOKEN=1\n", "adds .env");
    git(&repo, &["rm", "-q", "--cached", ".env"]);
    git(&repo, &["commit", "-q", "-m", "takes it out of Git"]);
    let cut = commit(&repo, "a.txt", "a\n", "a");
    let tip = commit(&repo, "b.txt", "b\n", "b");
    // A graft makes `cut` a root: a push sends nothing behind it either.
    let grafts = repo.join(".git/info/grafts");
    std::fs::create_dir_all(grafts.parent().expect("info")).expect("mkdir");
    std::fs::write(&grafts, format!("{cut}\n")).expect("write");

    assert_eq!(scan(&repo, &[tip.as_str()]), None);
    assert_eq!(
        key(&repo, &[tip.as_str()]),
        None,
        "a grafted walk got a key"
    );
    assert!(
        !std::fs::read_to_string(repo.join(".git/newgit-scanned"))
            .unwrap_or_default()
            .contains(&tip),
        "a grafted walk was recorded"
    );

    // The graft gone, the whole history is walked, and refused.
    std::fs::remove_file(&grafts).expect("rm");
    let found = scan(&repo, &[tip.as_str()]).expect("refused");
    assert_eq!(found.0, secret);
}

#[test]
fn any_log_output_encoding_is_read() {
    for encoding in ["UTF-16", "UTF-16LE", "UTF-32", "ISO-8859-1"] {
        let (_guard, repo) = tempdir();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "i18n.logOutputEncoding", encoding]);
        let clean = commit(&repo, "a.txt", "a\n", "a");
        assert_eq!(scan(&repo, &[clean.as_str()]), None, "{encoding}");
        let secret = commit(&repo, ".env", "TOKEN=1\n", "adds .env");
        let tip = commit(&repo, "b.txt", "b\n", "b");
        let found = scan(&repo, &[tip.as_str()]).unwrap_or_else(|| panic!("{encoding}: passed"));
        assert_eq!(found.0, secret, "{encoding}");
    }
}
