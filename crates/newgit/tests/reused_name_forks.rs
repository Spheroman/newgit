//! An instance spawned under a name used before and removed is a new
//! instance: its first checkpoint makes its forks again (#500). `remove`
//! deletes the forks on the remote, so what this machine remembered of
//! them must go too, or the new instance writes to a fork that does not
//! exist (`404: … does not exist yet`).
//!
//! New tests live in their own file per AGENTS.md's "Working in parallel".

#![allow(dead_code)]

include!("support/fake_remote.rs");

fn forks_asked(fixture: &Fixture, before: usize) -> usize {
    fixture.remote.requests()[before..]
        .iter()
        .filter(|(method, path, _)| method == "POST" && path.ends_with("/fork"))
        .count()
}

#[test]
fn a_reused_name_makes_its_forks_again() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);

    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    std::fs::write(workspace.join("first.txt"), "first life\n").expect("write");
    fixture.ok(&workspace, &["checkpoint"]);

    fixture.ok(&fixture.store, &["remove", "feature-a"]);

    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    std::fs::write(workspace.join("second.txt"), "second life\n").expect("write");
    let before = fixture.remote.requests().len();
    let run = fixture.newgit(&workspace, &["checkpoint"]);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        run.status.success() && !stderr.contains("not on the remote"),
        "the reused name's first checkpoint did not reach the remote:\n{stderr}"
    );
    assert_eq!(
        forks_asked(&fixture, before),
        1,
        "root's fork is made again, not taken from the first life"
    );
}

/// A machine that removed the name with an earlier newgit still has the
/// first instance's forks remembered, with no instance to tell them by:
/// asked again, not trusted.
#[test]
fn an_earlier_newgits_record_of_the_forks_is_asked_again() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);

    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    std::fs::write(workspace.join("first.txt"), "first life\n").expect("write");
    fixture.ok(&workspace, &["checkpoint"]);
    let record = fixture
        .store
        .join(".newgit/local/forks/feature-a/root.json");
    let first: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&record).expect("remembered")).expect("json");

    fixture.ok(&fixture.store, &["remove", "feature-a"]);
    assert!(!record.exists(), "remove forgets the forks it deleted");

    // What an earlier newgit left behind: the fork alone.
    std::fs::create_dir_all(record.parent().expect("parent")).expect("mkdir");
    let old = serde_json::json!({ "repo": first["repo"], "remote": first["remote"] });
    std::fs::write(&record, old.to_string()).expect("write");

    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    std::fs::write(workspace.join("second.txt"), "second life\n").expect("write");
    let before = fixture.remote.requests().len();
    let run = fixture.newgit(&workspace, &["checkpoint"]);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        run.status.success() && !stderr.contains("not on the remote"),
        "an old record sent the checkpoint to a deleted fork:\n{stderr}"
    );
    assert_eq!(
        forks_asked(&fixture, before),
        1,
        "the fork is asked for again"
    );

    // Remembered for this instance now: not asked a third time.
    std::fs::write(workspace.join("second.txt"), "again\n").expect("write");
    let before = fixture.remote.requests().len();
    fixture.ok(&workspace, &["checkpoint"]);
    assert_eq!(forks_asked(&fixture, before), 0, "the fork is remembered");
}
