//! What the push gate reads to decide a commit may go (#538's second
//! security verification): every file a commit introduces is an age file
//! whose header names exactly the audience's keys, and a blob at the
//! record's path is exactly a recipients record. A file that only begins
//! like an age file, or anything else at the record's path, is caught.
//!
//! New tests live in their own file per AGENTS.md's "Working in parallel".

use std::process::Command;

use camino::{Utf8Path, Utf8PathBuf};
use newgit_core::crypt::{RECIPIENTS_PATH, Recipient, Recipients, usable_key};
use newgit_core::tracker_repo::{Branch, CaptureAt, TrackerRepo};

fn tempdir() -> (tempfile::TempDir, Utf8PathBuf) {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = Utf8PathBuf::from_path_buf(temp.path().canonicalize().expect("canonicalize"))
        .expect("utf8 tempdir");
    (temp, path)
}

/// A fresh ed25519 key's public half, as `login`'s recipient.
fn recipient(root: &Utf8Path, login: &str) -> Recipient {
    let private = root.join(format!("{login}_key"));
    let status = Command::new("ssh-keygen")
        .args([
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            login,
            "-f",
            private.as_str(),
        ])
        .status()
        .expect("ssh-keygen");
    assert!(status.success());
    let line = std::fs::read_to_string(format!("{private}.pub")).expect("public key");
    Recipient {
        who: format!("user:{login}"),
        key: usable_key(&line).expect("usable"),
    }
}

fn git(git_dir: &Utf8Path, args: &[&str], stdin: Option<&[u8]>) -> String {
    use std::io::Write as _;
    let mut child = Command::new("git")
        .arg(format!("--git-dir={git_dir}"))
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("git");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(stdin.unwrap_or_default())
        .expect("write");
    let output = child.wait_with_output().expect("git");
    assert!(output.status.success(), "git {args:?}");
    String::from_utf8(output.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}

/// A commit (no parent) whose tree holds `files`, made with plumbing, as
/// anything with access to the store could make one.
fn commit_of(git_dir: &Utf8Path, files: &[(&str, &[u8])]) -> String {
    let mut entries = Vec::new();
    for (path, bytes) in files {
        let blob = git(git_dir, &["hash-object", "-w", "--stdin"], Some(bytes));
        entries.extend_from_slice(format!("100644 {blob}\t{path}\0").as_bytes());
    }
    let index = git_dir.join("plumbing-index");
    let _ = std::fs::remove_file(&index);
    let with_index = |args: &[&str], stdin: Option<&[u8]>| {
        let output = Command::new("git")
            .arg(format!("--git-dir={git_dir}"))
            .args(args)
            .env("GIT_INDEX_FILE", index.as_str())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write as _;
                child
                    .stdin
                    .take()
                    .expect("stdin")
                    .write_all(stdin.unwrap_or_default())?;
                child.wait_with_output()
            })
            .expect("git");
        assert!(output.status.success(), "git {args:?}");
        String::from_utf8(output.stdout)
            .expect("utf8")
            .trim()
            .to_owned()
    };
    with_index(&["update-index", "-z", "--index-info"], Some(&entries));
    let tree = with_index(&["write-tree"], None);
    git(git_dir, &["commit-tree", &tree, "-m", "made by hand"], None)
}

struct Lane {
    _temp: tempfile::TempDir,
    root: Utf8PathBuf,
    git_dir: Utf8PathBuf,
    repo: TrackerRepo,
    jack: Recipients,
}

fn lane() -> Lane {
    let (temp, root) = tempdir();
    let git_dir = root.join("trackers.git");
    let repo = TrackerRepo::new(&git_dir, &root.join("checkouts"), "env");
    let jack = Recipients::new([recipient(&root, "jack")]);
    // One capture, so the store exists.
    let content = root.join("content");
    std::fs::create_dir_all(&content).expect("mkdir");
    std::fs::write(content.join("a"), "a\n").expect("write");
    repo.deposit(
        &content,
        CaptureAt {
            parent: None,
            branch: Branch::Main,
            message: "first",
            seal: Some(&jack),
            private: true,
        },
    )
    .expect("deposit");
    Lane {
        _temp: temp,
        root,
        git_dir,
        repo,
        jack,
    }
}

#[test]
fn a_record_is_exactly_what_newgit_writes() {
    let (_temp, root) = tempdir();
    let jack = Recipients::new([recipient(&root, "jack")]);
    let text = jack.to_text();
    assert!(Recipients::is_record(text.as_bytes()));
    assert!(!Recipients::is_record(b"API_KEY=hunter2\n"));
    // A secret in a comment, or after a well-formed record.
    assert!(!Recipients::is_record(
        format!("{text}# API_KEY=hunter2\n").as_bytes()
    ));
    assert!(!Recipients::is_record(
        text.replacen("# Every", "# API_KEY=hunter2 Every", 1)
            .as_bytes()
    ));
    // Not a key age encrypts to, or not a login.
    let key = &jack.iter().next().expect("one").key;
    assert!(!Recipients::is_record(
        text.replace(key.as_str(), "ssh-ed25519 hunter2").as_bytes()
    ));
    // Any login spelling is a record (`ana_corp`, as GitHub Enterprise
    // spells logins); a secret in its place passes for one, but never for
    // the audience's own record, which is what the gate compares to.
    assert!(Recipients::is_record(
        text.replace("user:jack", "user:ana_corp").as_bytes()
    ));
    let forged = text.replace("user:jack", "API_KEY=hunter2");
    assert!(forged.as_bytes() != text.as_bytes());
}

#[test]
fn an_encrypted_capture_passes_the_gate() {
    let lane = lane();
    let main = lane.repo.main().expect("main");
    let unsent = lane
        .repo
        .unsent(&main, &[], Some(&lane.jack))
        .expect("unsent");
    assert_eq!(unsent.plaintext, None);
    assert_eq!(unsent.stale, None);
}

#[test]
fn a_file_that_only_begins_like_an_age_file_is_caught() {
    let lane = lane();
    let commit = commit_of(
        &lane.git_dir,
        &[("a", b"age-encryption.org/v1\nAPI_KEY=hunter2\n")],
    );
    let unsent = lane
        .repo
        .unsent(&commit, &[], Some(&lane.jack))
        .expect("unsent");
    assert!(
        unsent.plaintext.is_some() || unsent.stale.is_some(),
        "{unsent:?}"
    );
    assert!(unsent.bad.contains(&commit), "{unsent:?}");
}

#[test]
fn a_file_encrypted_to_other_keys_is_caught() {
    let lane = lane();
    let ana = Recipients::new([recipient(&lane.root, "ana")]);
    let sealed = ana.encrypt("env", b"API_KEY=hunter2\n").expect("encrypt");
    let commit = commit_of(
        &lane.git_dir,
        &[("a", &sealed), (RECIPIENTS_PATH, ana.to_text().as_bytes())],
    );
    let unsent = lane
        .repo
        .unsent(&commit, &[], Some(&lane.jack))
        .expect("unsent");
    assert!(unsent.stale.is_some(), "{unsent:?}");
}

#[test]
fn anything_but_a_record_at_the_record_path_is_plaintext() {
    let lane = lane();
    let sealed = lane.jack.encrypt("env", b"fine\n").expect("encrypt");
    let commit = commit_of(
        &lane.git_dir,
        &[("a", &sealed), (RECIPIENTS_PATH, b"API_KEY=hunter2\n")],
    );
    for recipients in [None, Some(&lane.jack)] {
        let unsent = lane.repo.unsent(&commit, &[], recipients).expect("unsent");
        assert!(
            unsent
                .plaintext
                .as_deref()
                .is_some_and(|found| found.contains(RECIPIENTS_PATH)),
            "{unsent:?}"
        );
    }
    // The record of these keys, exactly, passes.
    let commit = commit_of(
        &lane.git_dir,
        &[
            ("a", &sealed),
            (RECIPIENTS_PATH, lane.jack.to_text().as_bytes()),
        ],
    );
    let unsent = lane
        .repo
        .unsent(&commit, &[], Some(&lane.jack))
        .expect("unsent");
    assert_eq!((unsent.plaintext, unsent.stale), (None, None));
}

#[test]
fn a_capture_refuses_a_file_at_the_record_path_encrypted_or_not() {
    let lane = lane();
    let content = lane.root.join("deposit");
    std::fs::create_dir_all(content.join(".newgit")).expect("mkdir");
    std::fs::write(content.join(RECIPIENTS_PATH), "API_KEY=hunter2\n").expect("write");
    for seal in [None, Some(&lane.jack)] {
        let refused = lane.repo.deposit(
            &content,
            CaptureAt {
                parent: None,
                branch: Branch::Unmoved,
                message: "deposit",
                seal,
                private: true,
            },
        );
        assert!(refused.is_err(), "{seal:?}");
    }
}
