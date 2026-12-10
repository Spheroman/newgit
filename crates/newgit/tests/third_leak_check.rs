//! The third security verification of #538: what it found the guards got
//! wrong while holding. A login with `_` must not stop every sync; a
//! deposit's file names are not workspace paths; and a failed audience read
//! is answered once per command, not once per tracker.
//!
//! New tests live in their own file per AGENTS.md's "Working in parallel".

#![allow(dead_code)]

include!("support/fake_remote.rs");

const SECRET: &str = "API_KEY=third-hunter2\n";

fn all(output: &Output) -> String {
    format!(
        "status={:?}\n--stdout--\n{}\n--stderr--\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn commit_definitions(fixture: &Fixture, message: &str) {
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", message]);
    fixture.ok(&fixture.store, &["merge", "main"]);
}

fn held(fixture: &Fixture) -> Vec<String> {
    let text = std::fs::read_to_string(fixture.store.join(".newgit/local/sealed-paths.json"))
        .unwrap_or_else(|_| "[]".to_owned());
    serde_json::from_str(&text).expect("parses")
}

/// Whether any repo on the fake remote holds `needle`, in any object.
fn on_remote(fixture: &Fixture, needle: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(&fixture.remote.repos) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let repo = Utf8PathBuf::from_path_buf(entry.path()).expect("utf8");
        repo.join("HEAD").is_file()
            && git(
                &repo,
                &[
                    "cat-file",
                    "--batch-all-objects",
                    "--batch-check=%(objectname) %(objecttype)",
                ],
            )
            .lines()
            .filter_map(|line| line.split_once(' '))
            .any(|(oid, kind)| {
                String::from_utf8_lossy(&git_output(&repo, &["cat-file", kind, oid]).stdout)
                    .contains(needle)
            })
    })
}

/// Whether any blob of `tracker`'s repo on the remote is an age file.
fn age_on_remote(fixture: &Fixture, repo: &str) -> bool {
    let repo = fixture.remote.repo(repo);
    git(
        &repo,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname) %(objecttype)",
        ],
    )
    .lines()
    .filter_map(|line| line.split_once(' '))
    .filter(|(_, kind)| *kind == "blob")
    .any(|(oid, _)| {
        git_output(&repo, &["cat-file", "blob", oid])
            .stdout
            .starts_with(b"age-encryption.org/v1\n")
    })
}

/// A member whose login has an underscore, as GitHub Enterprise Managed
/// Users spell them: checkpoints and merges sync, encrypted to both.
#[test]
fn a_member_with_an_underscore_in_their_login_does_not_stop_the_sync() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    publish_ssh_key(&temp, "ana_corp", &temp.join("ana_corp/.ssh/id_ed25519"));
    fixture.remote.state.lock().expect("state").members =
        Some(vec!["ana_corp".to_owned(), "jack".to_owned()]);
    fixture.ok(&fixture.store, &["tracker", "create", "env"]);
    fixture.ok(&fixture.store, &["tracker", "track", "env", ".env.shared"]);
    commit_definitions(&fixture, "env");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    std::fs::write(a.join(".env.shared"), SECRET).expect("write");

    for args in [
        &["checkpoint"][..],
        &["checkpoint"],
        &["tracker", "merge", "env"],
    ] {
        let output = fixture.newgit(&a, args);
        let said = all(&output);
        assert!(output.status.success(), "{args:?}: {said}");
        assert!(!said.contains("not on the remote"), "{args:?}: {said}");
        assert!(!said.contains("not sent"), "{args:?}: {said}");
    }
    assert!(age_on_remote(&fixture, "jack.store.t.env"));
    assert!(!on_remote(&fixture, "third-hunter2"));
}

/// A deposit whose file is named `README.md` is held under its tracker,
/// not as the workspace's `README.md`: committing that file with Git still
/// syncs.
#[test]
fn a_deposit_file_is_held_under_its_tracker_not_as_a_workspace_path() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let data = temp.join("dbdata");
    fixture.ok(&fixture.store, &["tracker", "create", "db-snapshots"]);
    std::fs::create_dir_all(fixture.store.join(".newgit/resources")).expect("mkdir");
    std::fs::write(
        fixture.store.join(".newgit/resources/db.toml"),
        format!(
            "ownership = \"branch\"\n\n[checkpoint]\nmode = \"command\"\ncommand = \"cat {data} > {{{{snapshot.path}}}}/README.md && echo {{{{snapshot.path}}}}/README.md\"\ninto_tracker = \"db-snapshots\"\n\n[restore]\nmode = \"command\"\ncommand = \"true\"\n"
        ),
    )
    .expect("write resource");
    commit_definitions(&fixture, "db");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    std::fs::write(&data, "rows\n").expect("write");
    fixture.ok(&a, &["checkpoint"]);
    let recorded = held(&fixture);
    assert!(
        recorded.contains(&".newgit/deposits/db-snapshots/README.md".to_owned()),
        "{recorded:?}"
    );
    assert!(!recorded.contains(&"README.md".to_owned()), "{recorded:?}");

    std::fs::write(a.join("README.md"), "hello\nmore\n").expect("write");
    git(&a, &["commit", "-qam", "readme"]);
    let second = fixture.newgit(&a, &["checkpoint"]);
    let said = all(&second);
    assert!(second.status.success(), "{said}");
    assert!(!said.contains("allow-plaintext"), "{said}");
    assert!(!said.contains("not synced"), "{said}");
}

/// How many times a `checkpoint` asks the remote for the project (its
/// members), with `trackers` trackers of the same audience to capture and
/// the project's members unreadable.
fn project_reads_with_members_unreadable(trackers: usize) -> usize {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    for n in 0..trackers {
        let name = format!("env{n}");
        let file = format!(".env.{n}");
        fixture.ok(&fixture.store, &["tracker", "create", &name]);
        fixture.ok(&fixture.store, &["tracker", "track", &name, &file]);
    }
    commit_definitions(&fixture, "trackers");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    for n in 0..trackers {
        std::fs::write(a.join(format!(".env.{n}")), SECRET).expect("write");
    }
    let before = {
        let mut state = fixture.remote.state.lock().expect("state");
        state.not_a_member.insert("jack/store".to_owned());
        state.requests.len()
    };
    let _ = fixture.newgit(&a, &["checkpoint"]);
    let state = fixture.remote.state.lock().expect("state");
    state.requests[before..]
        .iter()
        .filter(|(method, path, _)| method == "GET" && path == "/v1/projects/jack/store")
        .count()
}

/// A failed audience read is answered from memory for the rest of the
/// command: three trackers of one audience ask the remote no more times
/// than one does.
#[test]
fn a_failed_audience_read_is_asked_once_per_command() {
    let one = project_reads_with_members_unreadable(1);
    let three = project_reads_with_members_unreadable(3);
    assert_eq!(one, three, "one tracker: {one} reads, three: {three}");
}
