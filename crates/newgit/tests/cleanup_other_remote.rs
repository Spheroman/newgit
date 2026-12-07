//! `cleanup` and `remove` take an instance off the remote it is registered
//! on, and no other (#529 with #494). When `[remote]` names another remote
//! than the instance's binding does (a teammate's commit, an edit by hand,
//! a move that did not reach it), the instance of that name there, if any,
//! is not this one, and is left alone.

#![allow(dead_code)]

include!("support/fake_remote.rs");

/// A second remote, with a login to both, and `[remote]` naming the second
/// with no `remote add` here: `feature-a` stays bound to the first.
fn named_by_hand(fixture: &Fixture) -> FakeRemote {
    let repos = fixture.temp.join("artifacts-b");
    std::fs::create_dir_all(&repos).expect("mkdir");
    let other = FakeRemote::start(repos);
    let auth: String = [&fixture.remote.url, &other.url]
        .iter()
        .map(|url| {
            format!(
                "[remotes.\"{url}\"]\nlogin = \"jack\"\ntoken = \"{}\"\ntoken_id = \"{LOGIN_TOKEN_ID}\"\n\n",
                fake_token(LOGIN_TOKEN_ID)
            )
        })
        .collect();
    std::fs::write(fixture.temp.join("home/.newgit/auth.toml"), auth).expect("write auth");
    let config = fixture.store.join(".newgit/config.toml");
    let text = std::fs::read_to_string(&config).expect("config");
    std::fs::write(&config, text.replace(&fixture.remote.url, &other.url)).expect("write");
    other
}

fn removals(remote: &FakeRemote) -> usize {
    remote
        .requests()
        .iter()
        .filter(|(method, path, _)| method == "DELETE" && path.ends_with("/instances/feature-a"))
        .count()
}

#[test]
fn cleanup_leaves_the_name_on_a_remote_the_instance_is_not_on() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    std::fs::write(workspace.join("first.txt"), "first life\n").expect("write");
    fixture.ok(&workspace, &["checkpoint"]);
    let other = named_by_hand(&fixture);
    std::fs::remove_dir_all(&workspace).expect("rm -rf");

    fixture.ok(&fixture.store, &["cleanup"]);
    assert_eq!(
        removals(&other),
        0,
        "cleanup asked a remote the instance is not on to remove it: {:?}",
        other.requests()
    );
    assert!(
        !fixture
            .store
            .join(".newgit/local/remote-removals/feature-a.json")
            .exists(),
        "nothing is left to remove from the linked remote later"
    );
}

#[test]
fn remove_leaves_the_name_on_a_remote_the_instance_is_not_on() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let other = named_by_hand(&fixture);

    fixture.ok(&fixture.store, &["remove", "feature-a"]);
    assert_eq!(
        removals(&other),
        0,
        "remove asked a remote the instance is not on to remove it: {:?}",
        other.requests()
    );
}
