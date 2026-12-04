//! A workspace deleted by hand is a normal end for an instance (workspaces
//! are disposable), and `cleanup` finishes its teardown. A name `cleanup`
//! freed is then a new instance, exactly as after `remove`: spawned again,
//! it registers on the remote and its checkpoints reach it.
//!
//! New tests live in their own file per AGENTS.md's "Working in parallel".

#![allow(dead_code)]

include!("support/fake_remote.rs");

/// `feature-a` spawned, checkpointed, its workspace deleted by hand.
fn gone_by_hand(fixture: &Fixture) -> Utf8PathBuf {
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(fixture, "feature-a");
    std::fs::write(workspace.join("first.txt"), "first life\n").expect("write");
    fixture.ok(&workspace, &["checkpoint"]);
    std::fs::remove_dir_all(&workspace).expect("rm -rf");
    workspace
}

fn requests_to(fixture: &Fixture, before: usize, method: &str, suffix: &str) -> usize {
    fixture.remote.requests()[before..]
        .iter()
        .filter(|(m, path, _)| m == method && path.ends_with(suffix))
        .count()
}

#[test]
fn a_name_cleanup_freed_spawns_and_checkpoints_like_a_new_instance() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    gone_by_hand(&fixture);

    let before = fixture.remote.requests().len();
    fixture.ok(&fixture.store, &["cleanup"]);
    assert_eq!(
        requests_to(&fixture, before, "DELETE", "/instances/feature-a"),
        1,
        "cleanup takes the instance off the remote, as remove does"
    );
    assert!(
        !fixture.store.join(".newgit/local/forks/feature-a").exists(),
        "cleanup forgets the forks the remote deleted"
    );

    let spawn = fixture.newgit(&fixture.store, &["spawn", "feature-a"]);
    let stderr = String::from_utf8_lossy(&spawn.stderr);
    assert!(
        spawn.status.success() && !stderr.contains("already exists"),
        "the freed name did not register again:\n{stderr}"
    );
    let workspace = workspace_of(&fixture, "feature-a");
    std::fs::write(workspace.join("second.txt"), "second life\n").expect("write");
    let run = fixture.newgit(&workspace, &["checkpoint"]);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        run.status.success() && !stderr.contains("not on the remote"),
        "the freed name's first checkpoint did not reach the remote:\n{stderr}"
    );
}

/// The remote down while `cleanup` runs: the instance is finished here all
/// the same, the output says what stayed on the remote, and the next spawn
/// of the name takes it off before it registers.
#[test]
fn a_remote_down_during_cleanup_is_finished_at_the_next_spawn() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    gone_by_hand(&fixture);

    fixture
        .remote
        .state
        .lock()
        .expect("state")
        .fail_instance_removals = true;
    let out = fixture.ok(&fixture.store, &["cleanup"]);
    assert!(
        out.contains("Finalized `feature-a`") && out.contains("could not remove it from"),
        "cleanup did not finish locally, or did not say what it left:\n{out}"
    );
    assert!(
        !fixture
            .store
            .join(".newgit/branches/feature-a.toml")
            .exists(),
        "the record is archived"
    );
    assert!(
        !fixture.store.join(".newgit/local/forks/feature-a").exists(),
        "cleanup forgets the forks either way"
    );

    // Still down at the spawn: the spawn says so, and the checkpoint after
    // the remote is back takes it off and registers.
    let spawn = fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    assert!(spawn.contains("the remote is down"), "{spawn}");
    fixture
        .remote
        .state
        .lock()
        .expect("state")
        .fail_instance_removals = false;
    let workspace = workspace_of(&fixture, "feature-a");
    std::fs::write(workspace.join("second.txt"), "second life\n").expect("write");
    let before = fixture.remote.requests().len();
    let run = fixture.newgit(&workspace, &["checkpoint"]);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        run.status.success() && !stderr.contains("not on the remote"),
        "the checkpoint did not reach the remote:\n{stderr}"
    );
    assert_eq!(
        requests_to(&fixture, before, "DELETE", "/instances/feature-a"),
        1,
        "the earlier instance was taken off first"
    );
    assert!(
        !fixture
            .store
            .join(".newgit/local/remote-removals/feature-a.json")
            .exists(),
        "and is forgotten once it is"
    );
}

/// The remote down during cleanup and back by the spawn: the spawn
/// registers at once.
#[test]
fn a_spawn_after_the_remote_is_back_registers_at_once() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    gone_by_hand(&fixture);

    fixture
        .remote
        .state
        .lock()
        .expect("state")
        .fail_instance_removals = true;
    fixture.ok(&fixture.store, &["cleanup"]);
    fixture
        .remote
        .state
        .lock()
        .expect("state")
        .fail_instance_removals = false;

    let spawn = fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    assert!(!spawn.contains("not on the remote yet"), "{spawn}");
}

/// What the remote holds of the instance that nothing here does (its
/// checkpoints purged, say) is never deleted: the instance is left as it
/// is, on both sides, with how to bring the work here.
#[test]
fn work_only_the_remote_holds_is_not_deleted() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    gone_by_hand(&fixture);
    fixture.remote.state.lock().expect("state").heads.insert(
        "feature-a".to_owned(),
        "1234567890abcdef1234567890abcdef12345678".to_owned(),
    );

    let before = fixture.remote.requests().len();
    let run = fixture.newgit(&fixture.store, &["cleanup"]);
    let stderr = String::from_utf8_lossy(&run.stderr);
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(run.status.success(), "{stdout}\n{stderr}");
    assert!(
        stderr.contains("not finishing `feature-a`") && stderr.contains("only copy"),
        "cleanup did not say why it left it:\n{stderr}"
    );
    assert!(!stdout.contains("Finalized `feature-a`"), "{stdout}");
    assert_eq!(
        requests_to(&fixture, before, "DELETE", "/instances/feature-a"),
        0,
        "nothing was deleted on the remote"
    );
    assert!(
        fixture
            .store
            .join(".newgit/branches/feature-a.toml")
            .exists(),
        "the record stays"
    );
}

#[test]
fn a_dry_run_says_it_would_take_it_off_the_remote() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    gone_by_hand(&fixture);

    let before = fixture.remote.requests().len();
    let out = fixture.ok(&fixture.store, &["cleanup", "--dry-run"]);
    assert!(out.contains("would be removed from"), "{out}");
    assert_eq!(
        requests_to(&fixture, before, "DELETE", "/instances/feature-a"),
        0
    );
    assert!(
        fixture
            .store
            .join(".newgit/branches/feature-a.toml")
            .exists()
    );
}
