//! `history_touches_asked` reads `git log` the way the client's outgoing
//! walk does (#503): a file's name cannot pass for a commit's header, and
//! output of another shape is "cannot say", never a guess.

use camino::{Utf8Path, Utf8PathBuf};

use super::{history_touches_asked, only_pins_in};

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn log(entries: &[&str]) -> Vec<u8> {
    entries.join("\0").into_bytes()
}

#[test]
fn a_commit_of_pins_alone_touches_nothing() {
    let output = log(&["", &format!("\0{A} {B}"), "\n.newgit/pins/x", ""]);
    assert_eq!(only_pins_in(&output), Some(false));
}

#[test]
fn another_path_or_a_root_commit_touches() {
    let other = log(&["", &format!("\0{A} {B}"), "\nsrc/main.rs", ".newgit/pins/x"]);
    assert_eq!(only_pins_in(&other), Some(true));
    let root = log(&["", &format!("\0{A} "), "\n.newgit/pins/x"]);
    assert_eq!(only_pins_in(&root), Some(true));
}

#[test]
fn a_path_that_looks_like_a_header_is_a_path() {
    // `\x01<a> <b>` once read as a header with a parent, ending the commit's
    // paths: the file's name was never judged.
    let header = format!("\u{1}{A} {B}");
    let output = log(&["", &format!("\0{A} {B}"), &format!("\n{header}")]);
    assert_eq!(only_pins_in(&output), Some(true));
}

#[test]
fn output_that_is_not_read_is_cannot_say() {
    // The old format's marker, a header that is not commit ids, a path before
    // any commit, and nothing the format promises.
    for output in [
        format!("\u{1}{A} {B}\0.newgit/pins/x"),
        format!("\0\0not-an-id {B}\0.newgit/pins/x"),
        format!("\0\0{A} nope\0.newgit/pins/x"),
        ".newgit/pins/x".to_owned(),
        format!("\0\0{A} {B}\0.newgit/pins/x\0\0stray"),
    ] {
        assert_eq!(only_pins_in(output.as_bytes()), None, "{output:?}");
    }
}

struct Scratch(Utf8PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Utf8Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .current_dir(dir.as_str())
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
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn write(work: &Utf8Path, name: &str, text: &str) {
    let path = work.join(name);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, text).expect("written");
}

/// A repo whose history from `base` to `tip` adds a file named with a
/// header's look (a `\x01` and two ids), then removes it again: the tip's
/// tree differs from `base`'s only in a pin, which is when `history_touches`
/// is asked. Returns `(scratch, git dir, base, tip)`.
fn forged_history(name: &str) -> (Scratch, Utf8PathBuf, String, String) {
    let dir = std::env::temp_dir().join(format!(
        "newgit-serve-history-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let work = Utf8PathBuf::from_path_buf(dir.canonicalize().expect("canonical")).expect("utf8");
    let scratch = Scratch(work.clone());
    git(&work, &["init", "-q", "-b", "main", "."]);
    write(&work, "readme", "one");
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-q", "-m", "base"]);
    let base = git(&work, &["rev-parse", "HEAD"]);
    let forged = format!("\u{1}{A} {B}");
    write(&work, &forged, "secret");
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-q", "-m", "adds the forgery"]);
    std::fs::remove_file(work.join(&forged)).expect("removed");
    write(&work, ".newgit/pins/child", &"c".repeat(40));
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-q", "-m", "removes it, moves a pin"]);
    let tip = git(&work, &["rev-parse", "HEAD"]);
    let dot_git = work.join(".git");
    (scratch, dot_git, base, tip)
}

#[test]
fn a_file_named_like_a_header_still_counts_as_touched() {
    let (_scratch, dir, base, tip) = forged_history("forged");
    assert_eq!(history_touches_asked(&dir, &base, &tip, &[]), Some(true));
}

#[test]
fn history_of_pins_alone_is_untouched() {
    let (_scratch, dir, base, _tip) = forged_history("pins");
    let work = dir.parent().expect("work").to_owned();
    // A branch from `base` that only moves a pin.
    git(&work, &["checkout", "-q", "-b", "pins", &base]);
    write(&work, ".newgit/pins/child", &"d".repeat(40));
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-q", "-m", "pin"]);
    let tip = git(&work, &["rev-parse", "HEAD"]);
    assert_eq!(history_touches_asked(&dir, &base, &tip, &[]), Some(false));
}
