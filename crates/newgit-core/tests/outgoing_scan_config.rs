//! Nothing in a developer's Git configuration changes what the outgoing
//! walk judges (from the re-check of #499), and every argument it is given
//! is a revision:
//!
//! - `log.diffMerges=off` had `-m` print nothing for a merge, so a merge
//!   adding a `.env` of its own passed, and was recorded as passed. Set in
//!   the repo, or globally (`GIT_CONFIG_GLOBAL`).
//! - `log.showSignature=true` printed signature status before signed
//!   commits, and every push, sync and merge was refused as unreadable.
//! - A `refs/…` name that names nothing was read as a path, limiting the
//!   walk to one file, and that walk was recorded.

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
    let dir = std::env::temp_dir().join(format!("newgit-scan-config-{}-{n}", std::process::id()));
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
) -> Result<Option<(String, String, String)>, newgit_core::error::NewgitError> {
    compose::scan_outgoing(
        repo,
        rev_list,
        &[],
        &definitions(),
        &HeldSealed::default(),
        None,
    )
    .map(|found| found.outside_git)
}

fn heads(repo: &Utf8Path, rev_list: &[&str]) -> Vec<String> {
    let key = scanned::key(
        repo,
        rev_list,
        &[],
        &definitions(),
        &HeldSealed::default(),
        None,
    )
    .expect("a key");
    scanned::heads(repo, &key)
}

/// A merge that adds `.env` of its own (neither parent has it), and a
/// commit on top: `(evil merge, tip)`.
fn evil_merge(repo: &Utf8Path) -> (String, String) {
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["config", "commit.gpgSign", "false"]);
    commit(repo, "a.txt", "a\n", "a");
    git(repo, &["checkout", "-q", "-b", "side"]);
    commit(repo, "side.txt", "s\n", "side");
    git(repo, &["checkout", "-q", "main"]);
    commit(repo, "main.txt", "m\n", "main");
    git(repo, &["merge", "-q", "--no-edit", "--no-commit", "side"]);
    std::fs::write(repo.join(".env"), "TOKEN=1\n").expect("write");
    git(repo, &["add", "-f", "-A"]);
    git(repo, &["commit", "-q", "-m", "evil merge"]);
    let evil = git(repo, &["rev-parse", "HEAD"]);
    let tip = commit(repo, "later.txt", "l\n", "work on top of the merge");
    (evil, tip)
}

#[test]
fn diff_merges_off_in_the_repo_does_not_hide_an_evil_merge() {
    let (_guard, repo) = tempdir();
    let (evil, tip) = evil_merge(&repo);
    git(&repo, &["config", "log.diffMerges", "off"]);
    let found = scan(&repo, &[tip.as_str()])
        .expect("scan")
        .expect("refused");
    assert_eq!(
        (found.0.as_str(), found.1.as_str()),
        (evil.as_str(), ".env")
    );
    assert!(
        heads(&repo, &[tip.as_str()]).is_empty(),
        "a refused walk was recorded"
    );
}

/// Set only in the child run of
/// [`diff_merges_off_globally_does_not_hide_an_evil_merge`].
const CHILD: &str = "NEWGIT_SCAN_CONFIG_CHILD";

#[test]
fn diff_merges_off_globally_does_not_hide_an_evil_merge() {
    if std::env::var_os(CHILD).is_some() {
        return;
    }
    let (_guard, temp) = tempdir();
    let global = temp.join("global.gitconfig");
    std::fs::write(&global, "[log]\n\tdiffMerges = off\n").expect("write");
    // This test's own binary again, running only the child below, with the
    // global configuration set for every Git it starts.
    let child = Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            "the_global_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, temp.join("repo").as_str())
        .env("GIT_CONFIG_GLOBAL", global.as_str())
        .output()
        .expect("runs");
    let stdout = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&child.stderr)
    );
}

#[test]
fn the_global_child() {
    let Some(repo) = std::env::var_os(CHILD) else {
        return;
    };
    let repo = Utf8PathBuf::from(repo.to_string_lossy().into_owned());
    std::fs::create_dir_all(&repo).expect("mkdir");
    let (evil, tip) = evil_merge(&repo);
    assert_eq!(git(&repo, &["config", "--global", "log.diffMerges"]), "off");
    let found = scan(&repo, &[tip.as_str()])
        .expect("scan")
        .expect("refused");
    assert_eq!(
        (found.0.as_str(), found.1.as_str()),
        (evil.as_str(), ".env")
    );
    assert!(heads(&repo, &[tip.as_str()]).is_empty());
}

/// Signs every commit in `repo` with a new SSH key.
fn sign_commits(repo: &Utf8Path) {
    let key = repo.join(".git/signing-key");
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f", key.as_str()])
        .status()
        .expect("ssh-keygen runs");
    assert!(made.success());
    let public = std::fs::read_to_string(format!("{key}.pub")).expect("public key");
    let allowed = repo.join(".git/allowed-signers");
    std::fs::write(&allowed, format!("test@example.com {public}")).expect("write");
    git(repo, &["config", "gpg.format", "ssh"]);
    git(repo, &["config", "user.signingkey", &format!("{key}.pub")]);
    git(
        repo,
        &["config", "gpg.ssh.allowedSignersFile", allowed.as_str()],
    );
    git(repo, &["config", "commit.gpgSign", "true"]);
}

#[test]
fn show_signature_does_not_make_signed_history_unreadable() {
    let (_guard, repo) = tempdir();
    git(&repo, &["init", "-q", "-b", "main"]);
    sign_commits(&repo);
    git(&repo, &["config", "log.showSignature", "true"]);
    commit(&repo, "a.txt", "a\n", "a");
    let clean = commit(&repo, "b.txt", "b\n", "b");
    assert!(
        git(&repo, &["log", "-1", "--format=%G?"]) != "N",
        "the commits are signed"
    );
    assert_eq!(scan(&repo, &[clean.as_str()]).expect("read"), None);
    assert_eq!(
        heads(&repo, &[clean.as_str()]),
        std::slice::from_ref(&clean)
    );

    // A signed commit with a secret, between signed commits: found, and
    // its signature never read as a path of the one before it.
    let secret = commit(&repo, ".env", "TOKEN=1\n", "adds .env");
    let tip = commit(&repo, "c.txt", "c\n", "c");
    let found = scan(&repo, &[tip.as_str()])
        .expect("read")
        .expect("refused");
    assert_eq!(
        (found.0.as_str(), found.1.as_str()),
        (secret.as_str(), ".env")
    );
    let found = compose::find_outside_git_unpublished(&repo, &[tip.as_str()], &definitions(), None)
        .expect("read")
        .expect("refused");
    assert_eq!(found.0, secret);
}

#[test]
fn a_ref_that_names_nothing_is_an_error_never_a_path() {
    let (_guard, repo) = tempdir();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "commit.gpgSign", "false"]);
    commit(&repo, "a.txt", "a\n", "a");
    // A tracked file at the path the missing ref would be, beside a secret.
    let name = "refs/newgit/checkpoints/x/ckpt_001";
    std::fs::create_dir_all(repo.join("refs/newgit/checkpoints/x")).expect("mkdir");
    std::fs::write(repo.join(name), "x\n").expect("write");
    std::fs::write(repo.join(".env"), "TOKEN=1\n").expect("write");
    git(&repo, &["add", "-f", "-A"]);
    git(
        &repo,
        &[
            "commit",
            "-q",
            "-m",
            "a secret beside a file named as a ref",
        ],
    );
    let tip = git(&repo, &["rev-parse", "HEAD"]);

    assert!(scan(&repo, &[name, "--not"]).is_err());
    assert!(scan(&repo, &[name]).is_err());
    let record = std::fs::read_to_string(repo.join(".git/newgit-scanned")).unwrap_or_default();
    assert!(
        !record.contains(&tip),
        "the secret's commit was recorded as passed"
    );
    let found = scan(&repo, &[tip.as_str()])
        .expect("scan")
        .expect("refused");
    assert_eq!(found.1, ".env");
}

#[test]
fn files_named_as_revisions_are_never_read_as_paths() {
    let (_guard, repo) = tempdir();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "commit.gpgSign", "false"]);
    let first = commit(&repo, "a.txt", "a\n", "a");
    commit(&repo, &first, "x\n", "a file named as the first commit");
    std::fs::create_dir_all(repo.join("refs/heads")).expect("mkdir");
    std::fs::write(repo.join("refs/heads/main"), "x\n").expect("write");
    git(&repo, &["add", "-f", "-A"]);
    git(&repo, &["commit", "-q", "-m", "a file named as the ref"]);
    let secret = commit(&repo, ".env", "TOKEN=1\n", "adds .env");
    let found = scan(&repo, &["refs/heads/main", "--not", first.as_str()])
        .expect("both read as revisions")
        .expect("refused");
    assert_eq!(found.0, secret);
}
