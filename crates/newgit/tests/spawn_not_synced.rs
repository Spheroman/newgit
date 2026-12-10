//! A checkpoint whose sync left a tracker out (it could not be encrypted to
//! its audience then) says so when someone spawns from it, instead of
//! leaving that tracker silently as whatever the spawning machine has.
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
fn spawning_a_checkpoint_that_left_a_tracker_out_says_the_author_did_not_sync_it() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["tracker", "create", "env"]);
    fixture.ok(&fixture.store, &["tracker", "track", "env", ".env.shared"]);
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", "env"]);
    fixture.ok(&fixture.store, &["merge", "main"]);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");

    // Nobody in the audience has a key: the checkpoint keeps `env` here and
    // syncs without it.
    let keys = fixture.temp.join("published-keys");
    std::fs::rename(&keys, fixture.temp.join("published-keys-aside")).expect("keys aside");
    std::fs::create_dir_all(&keys).expect("no keys");
    std::fs::write(workspace.join(".env.shared"), "API_KEY=kept-here\n").expect("write");
    let checkpoint = fixture.newgit(&workspace, &["checkpoint"]);
    assert!(checkpoint.status.success(), "{}", all(&checkpoint));
    {
        let state = fixture.remote.state.lock().expect("state");
        let record = state
            .checkpoints
            .get(&("feature-a".to_owned(), "ckpt_001".to_owned()))
            .expect("synced");
        assert_eq!(record["not_synced"], serde_json::json!(["env"]), "{record}");
    }
    only_on_the_remote(&fixture, "feature-a");

    let spawned = fixture.newgit(
        &fixture.store,
        &["spawn", "review", "--from-checkpoint", "feature-a/ckpt_001"],
    );
    let said = all(&spawned);
    assert!(spawned.status.success(), "{said}");
    assert!(
        said.contains("tracker `env`: the author's checkpoint did not sync it"),
        "{said}"
    );
    let review = Utf8PathBuf::from(
        fixture
            .ok(&fixture.store, &["status", "review", "--path"])
            .trim(),
    );
    assert!(!review.join(".env.shared").exists(), "{said}");
}
