//! Content of a non-`public` tracker captured in plaintext, because it could
//! not be encrypted then (offline, no key) or the project had no remote, is
//! held as if it had been encrypted: the intent was. Turned `public`, or
//! committed with Git, it does not leave this machine without `newgit
//! tracker allow-plaintext` (#538's security verification).
//!
//! New tests live in their own file per AGENTS.md's "Working in parallel".

#![allow(dead_code)]

include!("support/fake_remote.rs");

const SECRET: &str = "API_KEY=offline-held\n";

fn all(output: &Output) -> String {
    format!(
        "status={:?}\n--stdout--\n{}\n--stderr--\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn held(fixture: &Fixture) -> Vec<String> {
    let text = std::fs::read_to_string(fixture.store.join(".newgit/local/sealed-paths.json"))
        .unwrap_or_else(|_| "[]".to_owned());
    serde_json::from_str(&text).expect("parses")
}

/// Every repo on the fake remote holding `needle` in any object.
fn on_remote(fixture: &Fixture, needle: &str) -> Vec<String> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(&fixture.remote.repos) else {
        return found;
    };
    for entry in entries.flatten() {
        let repo = Utf8PathBuf::from_path_buf(entry.path()).expect("utf8");
        if !repo.join("HEAD").is_file() {
            continue;
        }
        let objects = git(
            &repo,
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname) %(objecttype)",
            ],
        );
        let holds = objects.lines().any(|line| {
            let Some((oid, kind)) = line.split_once(' ') else {
                return false;
            };
            String::from_utf8_lossy(&git_output(&repo, &["cat-file", kind, oid]).stdout)
                .contains(needle)
        });
        if holds {
            found.push(repo.to_string());
        }
    }
    found
}

/// `env` (`project-devs`, outside Git) owning `.env.shared`, merged, and
/// `feature-a` checkpointed with `SECRET` while nobody in the audience has
/// a key: kept here in plaintext. Returns the workspace.
fn captured_offline(fixture: &Fixture) -> Utf8PathBuf {
    fixture.ok(&fixture.store, &["tracker", "create", "env"]);
    fixture.ok(&fixture.store, &["tracker", "track", "env", ".env.shared"]);
    commit_definitions(fixture, "env");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(fixture, "feature-a");

    let keys = fixture.temp.join("published-keys");
    let aside = fixture.temp.join("published-keys-aside");
    std::fs::rename(&keys, &aside).expect("keys aside");
    std::fs::create_dir_all(&keys).expect("no keys");
    std::fs::write(workspace.join(".env.shared"), SECRET).expect("write");
    let checkpoint = fixture.newgit(&workspace, &["checkpoint"]);
    assert!(checkpoint.status.success(), "{}", all(&checkpoint));
    std::fs::remove_dir_all(&keys).expect("rm");
    std::fs::rename(&aside, &keys).expect("keys back");
    assert!(on_remote(fixture, "offline-held").is_empty());
    workspace
}

fn commit_definitions(fixture: &Fixture, message: &str) {
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", message]);
    fixture.ok(&fixture.store, &["merge", "main"]);
}

/// Rewrite `env`'s definition with `edit`, as `merge main` brings it.
fn redefine(fixture: &Fixture, workspace: &Utf8Path, edit: impl Fn(&str) -> String) {
    let path = fixture.store.join(".newgit/trackers/env.toml");
    let text = std::fs::read_to_string(&path).expect("env");
    std::fs::write(&path, edit(&text)).expect("write");
    commit_definitions(fixture, "env redefined");
    fixture.ok(workspace, &["pull"]);
}

#[test]
fn content_captured_offline_is_held_when_the_tracker_turns_public() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let workspace = captured_offline(&fixture);
    assert!(
        held(&fixture).contains(&".env.shared".to_owned()),
        "{:?}",
        held(&fixture)
    );

    redefine(&fixture, &workspace, |text| {
        text.replace("audience = \"project-devs\"", "audience = \"public\"")
    });
    let refused = fixture.newgit(&workspace, &["checkpoint"]);
    let said = all(&refused);
    assert!(!refused.status.success(), "{said}");
    assert!(said.contains("allow-plaintext"), "{said}");
    assert!(on_remote(&fixture, "offline-held").is_empty(), "{said}");

    // Released on purpose, it goes, as any public tracker's content does.
    fixture.ok(&workspace, &["tracker", "allow-plaintext", ".env.shared"]);
    let released = fixture.newgit(&workspace, &["checkpoint"]);
    assert!(released.status.success(), "{}", all(&released));
    assert!(!on_remote(&fixture, "offline-held").is_empty());
}

#[test]
fn content_captured_offline_is_held_at_the_git_push_gate() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let workspace = captured_offline(&fixture);

    redefine(&fixture, &workspace, |text| {
        if text.contains("git = false") {
            text.replace("git = false", "git = true")
        } else {
            format!("git = true\n{text}")
        }
    });
    git(&workspace, &["add", "-f", ".env.shared"]);
    git(&workspace, &["commit", "-q", "-m", "commit the env file"]);
    let refused = fixture.newgit(&workspace, &["checkpoint"]);
    let said = all(&refused);
    assert!(!refused.status.success(), "{said}");
    assert!(said.contains("tracker in Git"), "{said}");
    assert!(said.contains("allow-plaintext"), "{said}");
    assert!(on_remote(&fixture, "offline-held").is_empty(), "{said}");
}

/// [`setup`] without its last step: a project with no `[remote]` yet.
fn setup_without_remote(temp: &Utf8Path) -> Fixture {
    let repos = temp.join("artifacts");
    std::fs::create_dir_all(&repos).expect("mkdir");
    let remote = FakeRemote::start(repos);
    let store = temp.join("store");
    std::fs::create_dir_all(&store).expect("mkdir");
    git(&store, &["init", "-q", "-b", "main"]);
    std::fs::write(store.join("README.md"), "hello\n").expect("write");
    git(&store, &["add", "."]);
    git(&store, &["commit", "-q", "-m", "initial"]);
    publish_ssh_key(temp, "jack", &temp.join("home/.ssh/id_ed25519"));
    let home = temp.join("home/.newgit");
    std::fs::create_dir_all(&home).expect("mkdir");
    std::fs::write(
        home.join("auth.toml"),
        format!(
            "[remotes.\"{}\"]\nlogin = \"jack\"\ntoken = \"{}\"\ntoken_id = \"{LOGIN_TOKEN_ID}\"\n",
            remote.url,
            fake_token(LOGIN_TOKEN_ID)
        ),
    )
    .expect("write auth");
    let fixture = Fixture {
        temp: temp.to_path_buf(),
        store,
        remote,
    };
    fixture.ok(&fixture.store, &["init"]);
    let config = fixture.store.join(".newgit/config.toml");
    let mut text = std::fs::read_to_string(&config).expect("config");
    text.push_str(&format!(
        "\n[workspace]\nroot = \"{}\"\n",
        temp.join("workspaces")
    ));
    std::fs::write(&config, text).expect("write config");
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", "newgit"]);
    fixture
}

/// No remote: a `project-devs` tracker is captured in plaintext, as it
/// always was without one. Turned `public` and a remote added, its
/// checkpoint is refused until the path is released, and nothing reaches
/// the remote before then.
#[test]
fn content_captured_without_a_remote_is_held_when_the_tracker_turns_public() {
    let (_guard, temp) = tempdir();
    let fixture = setup_without_remote(&temp);
    fixture.ok(&fixture.store, &["tracker", "create", "env"]);
    fixture.ok(&fixture.store, &["tracker", "track", "env", ".env.shared"]);
    commit_definitions(&fixture, "env");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    std::fs::write(workspace.join(".env.shared"), SECRET).expect("write");
    let checkpoint = fixture.newgit(&workspace, &["checkpoint"]);
    assert!(checkpoint.status.success(), "{}", all(&checkpoint));
    assert!(
        held(&fixture).contains(&".env.shared".to_owned()),
        "{:?}",
        held(&fixture)
    );

    redefine(&fixture, &workspace, |text| {
        text.replace("audience = \"project-devs\"", "audience = \"public\"")
    });
    fixture.ok(
        &fixture.store,
        &["remote", "add", "--url", &fixture.remote.url],
    );
    let refused = fixture.newgit(&workspace, &["checkpoint"]);
    let said = all(&refused);
    assert!(!refused.status.success(), "{said}");
    assert!(said.contains("allow-plaintext"), "{said}");
    assert!(on_remote(&fixture, "offline-held").is_empty(), "{said}");

    fixture.ok(&workspace, &["tracker", "allow-plaintext", ".env.shared"]);
    let released = fixture.newgit(&workspace, &["checkpoint"]);
    assert!(released.status.success(), "{}", all(&released));
    assert!(!on_remote(&fixture, "offline-held").is_empty());
}
