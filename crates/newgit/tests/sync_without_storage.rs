//! What newgit says now that whether a tracker syncs is not a setting: a
//! tracker outside Git syncs whenever the project has a remote. With none,
//! `tracker create` and `tracker list` say it stays on this machine; a
//! `public` tracker's history reaching the remote is said once; a
//! checkpoint naming a rev its author never synced says so; and an offline
//! spawn says what it could not fetch in one line.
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

/// A project with no `[remote]`, initialized with `newgit init`.
fn unlinked(temp: &Utf8Path) -> Fixture {
    let repos = temp.join("artifacts");
    std::fs::create_dir_all(&repos).expect("mkdir");
    let store = temp.join("store");
    std::fs::create_dir_all(&store).expect("mkdir");
    git(&store, &["init", "-q", "-b", "main"]);
    std::fs::write(store.join("README.md"), "hello\n").expect("write");
    git(&store, &["add", "."]);
    git(&store, &["commit", "-q", "-m", "initial"]);
    let fixture = Fixture {
        temp: temp.to_path_buf(),
        store,
        remote: FakeRemote::start(repos),
    };
    fixture.ok(&fixture.store, &["init"]);
    fixture
}

#[test]
fn with_no_remote_create_and_list_say_it_stays_on_this_machine() {
    let (_guard, temp) = tempdir();
    let fixture = unlinked(&temp);
    let created = fixture.ok(&fixture.store, &["tracker", "create", "env"]);
    assert!(
        created.contains("stays on this machine until the project has a remote"),
        "{created}"
    );
    assert!(
        !created.contains("syncs to the project's remote"),
        "{created}"
    );
    let public = fixture.ok(
        &fixture.store,
        &["tracker", "create", "site", "--audience", "public"],
    );
    assert!(
        public.contains("stays on this machine until the project has a remote")
            && public.contains("unencrypted"),
        "{public}"
    );

    let list = fixture.ok(&fixture.store, &["tracker", "list"]);
    let row = |name: &str| {
        list.lines()
            .find(|line| line.trim_start().starts_with(name))
            .unwrap_or_else(|| panic!("{name} listed:\n{list}"))
            .to_owned()
    };
    assert!(row("env").contains("this machine only"), "{list}");
    assert!(!row("env").contains("encrypted"), "{list}");
    assert!(!list.contains("STORAGE"), "{list}");

    let json = fixture.ok(&fixture.store, &["tracker", "list", "--json"]);
    let value: Value = serde_json::from_str(&json).expect("json");
    let env = value["trackers"]
        .as_array()
        .expect("trackers")
        .iter()
        .find(|tracker| tracker["name"] == "env")
        .expect("env");
    assert_eq!(env["encrypted"], false, "nothing leaves, so nothing is");
    assert!(env.get("storage").is_none(), "{env}");
}

#[test]
fn with_a_remote_create_and_list_say_it_syncs_encrypted() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let created = fixture.ok(&fixture.store, &["tracker", "create", "env"]);
    assert!(
        created.contains("syncs to the project's remote encrypted"),
        "{created}"
    );
    let list = fixture.ok(&fixture.store, &["tracker", "list"]);
    assert!(list.contains("project-devs, encrypted"), "{list}");
}

#[test]
fn tracker_create_has_no_storage_flag() {
    let (_guard, temp) = tempdir();
    let fixture = unlinked(&temp);
    let output = fixture.newgit(
        &fixture.store,
        &["tracker", "create", "env", "--storage", "local"],
    );
    assert!(!output.status.success(), "{}", all(&output));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--storage"),
        "{}",
        all(&output)
    );
}

#[test]
fn a_public_trackers_history_reaching_the_remote_is_said_once() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(
        &fixture.store,
        &["tracker", "create", "notes", "--audience", "public"],
    );
    fixture.ok(&fixture.store, &["tracker", "track", "notes", "notes.txt"]);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    std::fs::write(workspace.join("notes.txt"), "kept here once\n").expect("write");
    let first = fixture.newgit(&workspace, &["checkpoint"]);
    let said = all(&first);
    assert!(first.status.success(), "{said}");
    assert!(
        said.contains("`notes` is public: its history is now on jack/store, unencrypted"),
        "{said}"
    );

    std::fs::write(workspace.join("notes.txt"), "and again\n").expect("write");
    let second = fixture.newgit(&workspace, &["checkpoint"]);
    assert!(second.status.success(), "{}", all(&second));
    assert!(!all(&second).contains("is public:"), "{}", all(&second));
}

/// An older newgit kept a tracker with `storage = "local"` on its author's
/// machine, so their checkpoint names a rev the remote never got. Spawning
/// it elsewhere says that, rather than only that the repo does not exist.
#[test]
fn a_checkpoint_naming_a_rev_never_synced_says_the_author_never_synced_it() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["tracker", "create", "notes"]);
    fixture.ok(&fixture.store, &["tracker", "track", "notes", "notes.txt"]);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    std::fs::write(workspace.join("notes.txt"), "on my machine\n").expect("write");
    fixture.ok(&workspace, &["checkpoint"]);

    // As the older client left it: no repo for `notes` on the remote, and a
    // rev in the record that only the author's machine ever had.
    std::fs::remove_dir_all(fixture.remote.repo("jack.store.t.notes")).expect("rm repo");
    let never = "0123456789abcdef0123456789abcdef01234567";
    {
        let mut state = fixture.remote.state.lock().expect("state");
        let record = state
            .checkpoints
            .get_mut(&("feature-a".to_owned(), "ckpt_001".to_owned()))
            .expect("synced");
        for tracker in record["tracker_states"].as_array_mut().expect("states") {
            if tracker["name"] == "notes" {
                tracker["content_rev"] = Value::String(never.to_owned());
            }
        }
    }
    only_on_the_remote(&fixture, "feature-a");

    let spawned = fixture.newgit(
        &fixture.store,
        &["spawn", "review", "--from-checkpoint", "feature-a/ckpt_001"],
    );
    let said = all(&spawned);
    assert!(spawned.status.success(), "{said}");
    assert!(
        said.contains("tracker `notes`: its rev 0123456789ab is not on the remote: the author never synced this tracker"),
        "{said}"
    );
    assert!(!said.contains("refused:"), "{said}");
}

#[test]
fn an_offline_spawn_says_in_one_line_which_mains_it_could_not_bring() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    for tracker in ["alpha", "beta"] {
        fixture.ok(&fixture.store, &["tracker", "create", tracker]);
        fixture.ok(
            &fixture.store,
            &["tracker", "track", tracker, &format!("{tracker}.txt")],
        );
    }
    let offline = "http://127.0.0.1:9";
    for file in [
        fixture.store.join(".newgit/config.toml"),
        temp.join("home/.newgit/auth.toml"),
    ] {
        let text = std::fs::read_to_string(&file)
            .expect("read")
            .replace(&fixture.remote.url, offline);
        std::fs::write(&file, text).expect("write");
    }
    let spawned = fixture.newgit(&fixture.store, &["spawn", "offline"]);
    let said = all(&spawned);
    assert!(spawned.status.success(), "{said}");
    let lines: Vec<&str> = said
        .lines()
        .filter(|line| line.contains("could not bring"))
        .collect();
    assert_eq!(lines.len(), 1, "one line for every tracker: {said}");
    assert!(
        lines[0].contains("`alpha`, `beta`") && lines[0].contains("newgit tracker pull"),
        "{said}"
    );
}
