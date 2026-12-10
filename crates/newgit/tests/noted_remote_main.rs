//! A spawn that fetches a per-user tracker notes as "on the remote" only
//! the `main` the remote named, never this machine's own `main`, which a
//! fetch from a remote with none leaves as it was (#538's second security
//! verification). What is noted is what every check skips as already sent.
//!
//! New tests live in their own file per AGENTS.md's "Working in parallel".

#![allow(dead_code)]

include!("support/fake_remote.rs");

fn all(output: &Output) -> String {
    format!(
        "status={:?}\n--stdout--\n{}\n--stderr--\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn a_spawn_never_notes_a_main_the_remote_does_not_have() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(
        &fixture.store,
        &["tracker", "create", "mine", "--audience", "user"],
    );
    fixture.ok(&fixture.store, &["tracker", "track", "mine", ".env.mine"]);
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", "mine"]);
    fixture.ok(&fixture.store, &["merge", "main"]);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    std::fs::write(a.join(".env.mine"), "API_KEY=fine\n").expect("write");
    fixture.ok(&a, &["checkpoint"]);

    // Merged with no key: `main` here, plaintext, never sent.
    let keys = temp.join("published-keys");
    let aside = temp.join("published-keys-aside");
    std::fs::rename(&keys, &aside).expect("keys aside");
    std::fs::create_dir_all(&keys).expect("no keys");
    std::fs::write(a.join(".env.mine"), "API_KEY=offline\n").expect("write");
    fixture.ok(&a, &["checkpoint"]);
    fixture.ok(&a, &["tracker", "merge", "mine"]);
    std::fs::remove_dir_all(&keys).expect("rm");
    std::fs::rename(&aside, &keys).expect("keys back");

    let store = fixture.store.join(".newgit/local/trackers.git");
    let main = git(&store, &["rev-parse", "refs/trackers/mine/main"]);
    let main = main.trim();
    assert!(
        !git(
            &fixture.remote.repo("jack.store.t.mine.jack"),
            &["for-each-ref"]
        )
        .contains("refs/trackers/mine/main"),
        "the remote has no `main` of `mine`"
    );
    only_on_the_remote(&fixture, "feature-a");

    let spawned = fixture.newgit(
        &fixture.store,
        &["spawn", "review", "--from-checkpoint", "feature-a/ckpt_001"],
    );
    assert!(spawned.status.success(), "{}", all(&spawned));
    let noted = git(
        &store,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/newgit",
        ],
    );
    let wrong: Vec<&str> = noted
        .lines()
        .filter(|line| line.starts_with(main) && line.contains("/mine/"))
        .collect();
    assert!(
        wrong.is_empty(),
        "this machine's own `main` {main} noted as on the remote:\n{}",
        wrong.join("\n")
    );
}

/// When the remote does have a per-user `main`, the spawn that fetched it
/// notes it as on the remote, so nothing sends it again. (The other half of
/// the test above: without it, never noting anything would pass too.)
#[test]
fn a_spawn_notes_the_main_the_remote_has() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(
        &fixture.store,
        &["tracker", "create", "mine", "--audience", "user"],
    );
    fixture.ok(&fixture.store, &["tracker", "track", "mine", ".env.mine"]);
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", "mine"]);
    fixture.ok(&fixture.store, &["merge", "main"]);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    std::fs::write(a.join(".env.mine"), "API_KEY=fine\n").expect("write");
    fixture.ok(&a, &["checkpoint"]);
    fixture.ok(&a, &["tracker", "merge", "mine"]);
    // The merge's `main` rides this checkpoint's sync.
    fixture.ok(&a, &["checkpoint"]);
    let theirs = git(
        &fixture.remote.repo("jack.store.t.mine.jack"),
        &["rev-parse", "refs/trackers/mine/main"],
    );
    let theirs = theirs.trim().to_owned();

    // Forget every note of `has`, so only the spawn can make one.
    let store = fixture.store.join(".newgit/local/trackers.git");
    for line in git(
        &store,
        &["for-each-ref", "--format=%(refname)", "refs/newgit"],
    )
    .lines()
    {
        if line.contains("/has/mine/") {
            git(&store, &["update-ref", "-d", line]);
        }
    }
    only_on_the_remote(&fixture, "feature-a");
    let spawned = fixture.newgit(
        &fixture.store,
        &["spawn", "review", "--from-checkpoint", "feature-a/ckpt_002"],
    );
    assert!(spawned.status.success(), "{}", all(&spawned));
    let noted = git(
        &store,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/newgit",
        ],
    );
    assert!(
        noted
            .lines()
            .any(|line| line.starts_with(&theirs) && line.contains("/has/mine/")),
        "the remote's `main` {theirs} is not noted:\n{noted}"
    );
}
