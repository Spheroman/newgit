//! `checkpoint` and `undo` never fail because a tracker cannot be encrypted
//! (nobody in its audience has a key, or the remote is out of reach before
//! this machine ever read who its audience is). The tracker is captured
//! unencrypted on this machine, as with no remote; the sync leaves it out,
//! saying why; and the first checkpoint that can encrypt it sends it, never
//! the plaintext.
//!
//! New tests live in their own file per AGENTS.md's "Working in parallel".

#![allow(dead_code)]

include!("support/fake_remote.rs");

const SECRET: &str = "API_KEY=offline-hunter2\n";
const LATER: &str = "API_KEY=offline-later\n";

fn all(output: &Output) -> String {
    format!(
        "status={:?}\n--stdout--\n{}\n--stderr--\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn anywhere_on_the_remote(fixture: &Fixture, needle: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(&fixture.remote.repos) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let repo = Utf8PathBuf::from_path_buf(entry.path()).expect("utf8");
        let objects = git(
            &repo,
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname) %(objecttype)",
            ],
        );
        objects.lines().any(|line| {
            let Some((oid, "blob")) = line.split_once(' ') else {
                return false;
            };
            let bytes = git_output(&repo, &["cat-file", "blob", oid]).stdout;
            bytes
                .windows(needle.len())
                .any(|window| window == needle.as_bytes())
        })
    })
}

/// `env` (`project-devs`, outside Git) owning `.env.shared`.
fn with_env(fixture: &Fixture) {
    fixture.ok(&fixture.store, &["tracker", "create", "env"]);
    fixture.ok(&fixture.store, &["tracker", "track", "env", ".env.shared"]);
}

/// The env repo's instance branch holds `.env.shared` as an age file.
fn sent_encrypted(fixture: &Fixture) -> bool {
    let output = git_output(
        &fixture.remote.repo("jack.store.t.env"),
        &[
            "cat-file",
            "blob",
            "refs/trackers/env/instances/feature-a:.env.shared",
        ],
    );
    output.status.success() && output.stdout.starts_with(b"age-encryption.org/v1\n")
}

/// Write `first`, checkpoint, write `second`, undo: the checkpoint and the
/// undo both succeed, and the undo puts `first` back.
fn checkpoint_then_undo(fixture: &Fixture, workspace: &Utf8Path) -> String {
    std::fs::write(workspace.join(".env.shared"), SECRET).expect("write");
    let checkpoint = fixture.newgit(workspace, &["checkpoint"]);
    let said = all(&checkpoint);
    assert!(checkpoint.status.success(), "checkpoint: {said}");
    std::fs::write(workspace.join(".env.shared"), LATER).expect("write");
    let undo = fixture.newgit(workspace, &["undo", "--to", "ckpt_001"]);
    assert!(undo.status.success(), "undo: {}", all(&undo));
    assert_eq!(
        std::fs::read_to_string(workspace.join(".env.shared")).expect("read"),
        SECRET,
        "undo restored it"
    );
    said
}

#[test]
fn with_no_key_a_checkpoint_keeps_it_here_and_a_later_one_sends_it_encrypted() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    with_env(&fixture);
    // Nobody in `project-devs` has a key GitHub publishes.
    let keys = temp.join("published-keys");
    let aside = temp.join("published-keys-aside");
    std::fs::rename(&keys, &aside).expect("move keys aside");
    std::fs::create_dir_all(&keys).expect("an empty key directory");

    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let said = checkpoint_then_undo(&fixture, &workspace);
    assert!(
        said.contains("`env` is not in checkpoint ckpt_001 on the remote")
            && said.contains("could not be encrypted"),
        "the sync says why it left `env` out: {said}"
    );
    assert!(
        said.contains("remote:   synced to jack/store, without `env`"),
        "the rest synced: {said}"
    );
    assert!(!anywhere_on_the_remote(&fixture, "offline-hunter2"));
    assert!(!anywhere_on_the_remote(&fixture, "offline-later"));

    // Keys published again: the next checkpoint encrypts it and sends it.
    std::fs::remove_dir_all(&keys).expect("rm");
    std::fs::rename(&aside, &keys).expect("keys back");
    let checkpoint = fixture.newgit(&workspace, &["checkpoint"]);
    let said = all(&checkpoint);
    assert!(checkpoint.status.success(), "{said}");
    assert!(!said.contains("is not in checkpoint"), "{said}");
    assert!(sent_encrypted(&fixture), "{said}");
    assert!(
        !anywhere_on_the_remote(&fixture, "offline-hunter2"),
        "the plaintext captured while it could not be encrypted never leaves: {said}"
    );
    assert!(!anywhere_on_the_remote(&fixture, "offline-later"));
}

#[test]
fn with_the_remote_unreachable_checkpoint_and_undo_work_and_the_next_sync_encrypts() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    with_env(&fixture);
    // A port nothing listens on, for the project and for the saved login:
    // this machine has never read who `project-devs` is.
    let config = fixture.store.join(".newgit/config.toml");
    let auth = temp.join("home/.newgit/auth.toml");
    let point = |from: &str, to: &str| {
        for file in [&config, &auth] {
            let text = std::fs::read_to_string(file)
                .expect("read")
                .replace(from, to);
            std::fs::write(file, text).expect("write");
        }
    };
    let offline = "http://127.0.0.1:9";
    point(&fixture.remote.url, offline);

    let spawn = fixture.newgit(&fixture.store, &["spawn", "feature-a"]);
    assert!(spawn.status.success(), "{}", all(&spawn));
    let workspace = workspace_of(&fixture, "feature-a");
    let said = checkpoint_then_undo(&fixture, &workspace);
    assert!(
        said.contains("`env` is kept on this machine unencrypted for now"),
        "{said}"
    );
    assert!(said.contains("remote:   not synced"), "{said}");

    // Back online: the next checkpoint encrypts it and sends it.
    point(offline, &fixture.remote.url);
    let checkpoint = fixture.newgit(&workspace, &["checkpoint"]);
    let said = all(&checkpoint);
    assert!(checkpoint.status.success(), "{said}");
    assert!(said.contains("remote:   synced to jack/store"), "{said}");
    assert!(!said.contains("is not in checkpoint"), "{said}");
    assert!(sent_encrypted(&fixture), "{said}");
    assert!(
        !anywhere_on_the_remote(&fixture, "offline-hunter2"),
        "{said}"
    );
    assert!(!anywhere_on_the_remote(&fixture, "offline-later"), "{said}");
}

#[test]
fn a_per_user_tracker_merges_with_no_key_and_is_encrypted_when_it_syncs() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(
        &fixture.store,
        &["tracker", "create", "mine", "--audience", "user"],
    );
    fixture.ok(&fixture.store, &["tracker", "track", "mine", ".env.mine"]);
    let keys = temp.join("published-keys");
    let aside = temp.join("published-keys-aside");
    std::fs::rename(&keys, &aside).expect("move keys aside");
    std::fs::create_dir_all(&keys).expect("an empty key directory");

    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    std::fs::write(workspace.join(".env.mine"), SECRET).expect("write");
    fixture.ok(&workspace, &["tracker", "capture", "mine"]);
    let merge = fixture.newgit(&workspace, &["tracker", "merge", "mine"]);
    assert!(merge.status.success(), "{}", all(&merge));

    std::fs::remove_dir_all(&keys).expect("rm");
    std::fs::rename(&aside, &keys).expect("keys back");
    let checkpoint = fixture.newgit(&workspace, &["checkpoint"]);
    assert!(checkpoint.status.success(), "{}", all(&checkpoint));
    assert!(
        fixture.remote.repo("jack.store.t.mine.jack").exists(),
        "{}",
        all(&checkpoint)
    );
    assert!(!anywhere_on_the_remote(&fixture, "offline-hunter2"));
}
