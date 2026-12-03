//! Moving a linked project to another remote with `newgit remote add --url`
//! (#494): two fake remotes, the project linked to the first, and a login
//! only to the second. The move talks to the second alone, creates the
//! project there when its `<owner>/<name>` is yours, and leaves no Git
//! config of the first behind.

#![allow(dead_code)]

include!("support/fake_remote.rs");

/// The project linked to the fixture's remote, a second remote beside it,
/// and the saved login swapped to that second one only.
fn second_remote(fixture: &Fixture) -> FakeRemote {
    let repos = fixture.temp.join("artifacts-b");
    std::fs::create_dir_all(&repos).expect("mkdir");
    let other = FakeRemote::start(repos);
    std::fs::write(
        fixture.temp.join("home/.newgit/auth.toml"),
        format!(
            "[remotes.\"{}\"]\nlogin = \"jack\"\ntoken = \"{}\"\ntoken_id = \"{LOGIN_TOKEN_ID}\"\n",
            other.url,
            fake_token(LOGIN_TOKEN_ID)
        ),
    )
    .expect("write auth");
    other
}

fn git_config(dir: &Utf8Path) -> String {
    git(dir, &["config", "--list", "--local"])
}

#[test]
fn remote_add_moves_a_linked_project_without_touching_the_old_remote() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    assert!(workspace.join(".git/newgit/token").exists());
    let other = second_remote(&fixture);
    let asked_before = fixture.remote.requests().len();

    // `jack/store` is not on the second remote, and jack is its owner: made.
    let stdout = fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);

    assert_eq!(
        fixture.remote.requests().len(),
        asked_before,
        "nothing was asked of the old remote: {:?}",
        &fixture.remote.requests()[asked_before..]
    );
    assert!(
        stdout.contains(&format!("Created `jack/store` on {}", other.url)),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "moved from `jack/store` on {}",
            fixture.remote.url
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains("left there:"),
        "it says what stayed behind: {stdout}"
    );
    assert!(stdout.contains("feature-a"), "{stdout}");
    let root = other.repo("jack.store.t.root");
    assert!(files_at(&root, "main").contains("README.md"));
    {
        let state = other.state.lock().expect("state");
        assert_eq!(
            state.branches["jack/store"]["main"]["root"],
            git(&root, &["rev-parse", "main"])
        );
    }
    let config =
        std::fs::read_to_string(fixture.store.join(".newgit/config.toml")).expect("config");
    assert!(
        config.contains(&format!("url = \"{}\"", other.url)),
        "{config}"
    );

    // `origin` and Git's credentials are the new remote's, and only its.
    let local = git_config(&fixture.store);
    assert!(
        local.contains(&format!("remote.origin.url={}/jack/store.git", other.url)),
        "{local}"
    );
    assert!(
        local.contains(&format!("credential.{}.helper=", other.url)),
        "{local}"
    );
    assert!(
        !local.contains(&format!("credential.{}.", fixture.remote.url)),
        "the old remote's credential config is gone: {local}"
    );

    // The instance is registered nowhere until its next checkpoint, which
    // registers it on the new remote; the old one still hears nothing.
    assert!(!workspace.join(".git/newgit/token").exists());
    let record = fixture.ok(&fixture.store, &["status", "feature-a", "--json"]);
    assert!(!record.contains(&fixture.remote.url), "{record}");
    let in_workspace = git_config(&workspace);
    assert!(
        in_workspace.contains(&format!("remote.origin.url={}/jack/store.git", other.url)),
        "{in_workspace}"
    );
    assert!(
        !in_workspace.contains(&format!("credential.{}.", fixture.remote.url)),
        "{in_workspace}"
    );
    std::fs::write(workspace.join("NOTES.md"), "moved\n").expect("write");
    fixture.ok(&workspace, &["checkpoint"]);
    assert!(
        other.requests().iter().any(
            |(method, path, _)| method == "POST" && path == "/v1/projects/jack/store/instances"
        ),
        "{:?}",
        other.requests()
    );
    assert!(workspace.join(".git/newgit/token").exists());
    assert_eq!(fixture.remote.requests().len(), asked_before);
}

#[test]
fn remote_add_with_your_own_owner_and_name_creates_it() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let other = second_remote(&fixture);

    let stdout = fixture.ok(
        &fixture.store,
        &[
            "remote",
            "add",
            "--url",
            &other.url,
            "--project",
            "jack/moved",
        ],
    );
    assert!(
        stdout.contains(&format!("Created `jack/moved` on {}", other.url)),
        "{stdout}"
    );
    assert!(other.repo("jack.moved.t.root").exists());
    let config =
        std::fs::read_to_string(fixture.store.join(".newgit/config.toml")).expect("config");
    assert!(config.contains("project = \"jack/moved\""), "{config}");

    // Someone else's that is not there is still refused, saying what would
    // create one of yours.
    let output = fixture.newgit(
        &fixture.store,
        &[
            "remote",
            "add",
            "--url",
            &other.url,
            "--project",
            "ana/elsewhere",
        ],
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("only ana can create it"), "{stderr}");
    assert!(stderr.contains("--project elsewhere"), "{stderr}");
}

#[test]
fn remote_add_on_the_same_remote_keeps_everything_where_it_is() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");

    let stdout = fixture.ok(&fixture.store, &["remote", "add"]);
    assert!(stdout.contains("Linked to `jack/store`"), "{stdout}");
    assert!(!stdout.contains("moved from"), "{stdout}");
    assert!(workspace.join(".git/newgit/token").exists());
    let local = git_config(&fixture.store);
    assert!(
        local.contains(&format!("credential.{}.helper=", fixture.remote.url)),
        "{local}"
    );
}
