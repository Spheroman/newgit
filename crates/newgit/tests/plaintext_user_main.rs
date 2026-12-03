//! A per-user tracker whose `main` is plaintext (merged before encryption,
//! #338, or while no remote was linked) does not stop every checkpoint
//! (#493). A per-user `main` rides every checkpoint's sync, so the
//! checkpoint encrypts it itself, as it encrypts a rev made for a stale
//! audience: a sealed history started in place of the plaintext one. The
//! plaintext never leaves the machine, and the developer is told what
//! happened to it.

#![allow(dead_code)]

include!("support/fake_remote.rs");

const SECRET: &str = "NOTE=plaintext-before-encryption\n";

/// `notes` (per-user, synced) with a plaintext `main` holding [`SECRET`],
/// merged from `feature-a` while this copy was not linked to the remote
/// (`.newgit/local/unlinked`, as `newgit init` leaves a copy that could not
/// join): nothing is encrypted without a remote to name the audience, which
/// is also what every capture before #338 was. Then linked again. The
/// workspace of `feature-a`.
fn plaintext_main(fixture: &Fixture) -> Utf8PathBuf {
    fixture.ok(
        &fixture.store,
        &[
            "tracker",
            "create",
            "notes",
            "--audience",
            "user",
            "--storage",
            "remote",
        ],
    );
    fixture.ok(&fixture.store, &["tracker", "track", "notes", "NOTES.md"]);
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", "notes"]);
    fixture.ok(&fixture.store, &["merge", "main"]);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(fixture, "feature-a");
    std::fs::write(workspace.join("NOTES.md"), SECRET).expect("write");
    let unlinked = fixture.store.join(".newgit/local/unlinked");
    std::fs::write(&unlinked, "jack/store\n").expect("write");
    fixture.ok(&workspace, &["checkpoint"]);
    fixture.ok(&workspace, &["tracker", "merge", "notes"]);
    std::fs::remove_file(&unlinked).expect("rm");
    let main = main_of(fixture);
    let blob = git_output(
        &tracker_store(fixture),
        &["cat-file", "blob", &format!("{main}:NOTES.md")],
    )
    .stdout;
    assert_eq!(blob, SECRET.as_bytes(), "`main` is plaintext to start with");
    assert!(!anywhere_on_the_remote(
        fixture,
        "plaintext-before-encryption"
    ));
    workspace
}

fn tracker_store(fixture: &Fixture) -> Utf8PathBuf {
    fixture.store.join(".newgit/local/trackers.git")
}

fn main_of(fixture: &Fixture) -> String {
    git(
        &tracker_store(fixture),
        &["rev-parse", "refs/trackers/notes/main"],
    )
}

/// Whether any object in any repo the remote holds has `needle` in it,
/// whatever ref (or none) reaches it.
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

fn notes_repo(fixture: &Fixture) -> Utf8PathBuf {
    fixture.remote.repo("jack.store.t.notes.jack")
}

fn all(output: &Output) -> String {
    format!(
        "status={:?}\n--stdout--\n{}\n--stderr--\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The checkpoint encrypts the plaintext `main` itself, sends only the
/// encrypted one, and says what became of the plaintext rev.
#[test]
fn a_plaintext_per_user_main_is_encrypted_by_the_checkpoint_and_never_sent() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let workspace = plaintext_main(&fixture);
    let plain = main_of(&fixture);

    let checkpoint = fixture.newgit(&workspace, &["checkpoint"]);
    assert!(checkpoint.status.success(), "{}", all(&checkpoint));
    let stderr = String::from_utf8_lossy(&checkpoint.stderr).into_owned();
    let short = &plain[..12];
    assert!(
        stderr.contains("`notes`") && stderr.contains(short) && stderr.contains("plaintext"),
        "the plaintext `main` is said, by tracker and rev: {stderr}"
    );
    assert!(
        !anywhere_on_the_remote(&fixture, "plaintext-before-encryption"),
        "the plaintext never reached the remote"
    );

    // `main` moved to the encrypted history, which does not carry the
    // plaintext one: it starts in its place.
    let sealed = main_of(&fixture);
    assert_ne!(sealed, plain);
    let store = tracker_store(&fixture);
    let history = git(&store, &["rev-list", &sealed]);
    assert!(
        !history.lines().any(|commit| commit == plain),
        "the encrypted `main` does not contain the plaintext rev"
    );
    let blob = git_output(&store, &["cat-file", "blob", &format!("{sealed}:NOTES.md")]).stdout;
    assert!(blob.starts_with(b"age-encryption.org/v1\n"));

    // The remote has the encrypted `main`, and it reads back.
    let repo = notes_repo(&fixture);
    assert!(repo.exists(), "the per-user tracker was sent");
    assert_eq!(
        git(&repo, &["rev-parse", "refs/trackers/notes/main"]),
        sealed
    );
    // The plaintext rev stays here, never sent.
    assert!(
        git_output(&store, &["cat-file", "-e", &format!("{plain}^{{commit}}")])
            .status
            .success(),
        "the plaintext rev is kept on this machine"
    );

    // And the next checkpoint goes through without saying it again.
    std::fs::write(workspace.join("NOTES.md"), "NOTE=after\n").expect("write");
    let again = fixture.newgit(&workspace, &["checkpoint"]);
    assert!(again.status.success(), "{}", all(&again));
    assert!(
        !String::from_utf8_lossy(&again.stderr).contains("plaintext"),
        "{}",
        all(&again)
    );
    assert!(!anywhere_on_the_remote(
        &fixture,
        "plaintext-before-encryption"
    ));
    assert!(!anywhere_on_the_remote(&fixture, "NOTE=after"));
}

/// A `newgit tracker capture` first changes nothing about it: the instance
/// rev it makes is encrypted, and the checkpoint still encrypts `main`.
#[test]
fn capturing_first_then_checkpointing_sends_without_plaintext() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let workspace = plaintext_main(&fixture);
    fixture.ok(&workspace, &["tracker", "capture", "notes"]);
    let checkpoint = fixture.newgit(&workspace, &["checkpoint"]);
    assert!(checkpoint.status.success(), "{}", all(&checkpoint));
    assert!(!anywhere_on_the_remote(
        &fixture,
        "plaintext-before-encryption"
    ));
}

/// When it cannot be encrypted (GitHub's keys unreachable, so nobody can
/// say who the owner's keys are now), nothing is sent, `main` stays where
/// it was, and the refusal names the rev as the tracker's `main` and gives
/// the command that moves it, never advice that loops.
#[test]
fn a_plaintext_main_that_cannot_be_encrypted_is_refused_as_main_with_the_command_that_works() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let workspace = plaintext_main(&fixture);
    let plain = main_of(&fixture);
    // Linked: the instance's capture is encrypted, and the keys it read
    // are what an offline capture falls back to.
    fixture.ok(&workspace, &["tracker", "capture", "notes"]);

    let checkpoint = Command::new(env!("CARGO_BIN_EXE_newgit"))
        .current_dir(workspace.as_str())
        .args(["checkpoint"])
        .env("HOME", temp.join("home").as_str())
        .env("NEWGIT_KEYS_URL", "http://127.0.0.1:1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@e")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@e")
        .output()
        .expect("runs");
    let said = all(&checkpoint);
    assert!(
        !anywhere_on_the_remote(&fixture, "plaintext-before-encryption"),
        "{said}"
    );
    assert_eq!(main_of(&fixture), plain, "`main` is where it was: {said}");
    let short = &plain[..12];
    assert!(
        said.contains(&format!("its `main` ({short}) would send")),
        "{said}"
    );
    assert!(said.contains("newgit tracker merge notes"), "{said}");
    assert!(!said.contains("capture the tracker again"), "{said}");

    // And the command it names does work: `main` is the instance's
    // encrypted rev, and the next checkpoint sends without plaintext.
    fixture.ok(&workspace, &["tracker", "merge", "notes"]);
    let checkpoint = fixture.newgit(&workspace, &["checkpoint"]);
    assert!(checkpoint.status.success(), "{}", all(&checkpoint));
    assert!(!anywhere_on_the_remote(
        &fixture,
        "plaintext-before-encryption"
    ));
    assert!(notes_repo(&fixture).exists());
}
