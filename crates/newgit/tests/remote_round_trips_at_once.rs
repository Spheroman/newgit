//! An operation's round trips to the remote, at once. A push fetched each
//! tracker's `main` and pushed each fork one after another, and a spawn from
//! a checkpoint asked for each tracker's credential on its own: against
//! newgit.dev every one is a fresh connection, so in sequence they were most
//! of the operation. Now they go together, and a failure among them is said
//! as it was, and moves none of the refs the others fetched.
//!
//! New tests live in their own file per AGENTS.md's "Working in parallel".

#![allow(dead_code)]

include!("support/fake_remote.rs");

/// A project with a second tracker in Git, `private`, published, and an
/// instance `feature` with committed work, checkpointed to the remote.
fn published_with_work(fixture: &Fixture) -> Utf8PathBuf {
    std::fs::create_dir_all(fixture.store.join("private")).expect("mkdir");
    std::fs::write(fixture.store.join("private/x.txt"), "x\n").expect("write");
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", "private"]);
    fixture.ok(
        &fixture.store,
        &["tracker", "create", "private", "--git", "--path", "private"],
    );
    fixture.ok(&fixture.store, &["merge", "main"]);
    fixture.ok(&fixture.store, &["spawn", "feature"]);
    let workspace = workspace_of(fixture, "feature");
    std::fs::write(workspace.join("work.txt"), "work\n").expect("write");
    git(&workspace, &["add", "-A"]);
    git(&workspace, &["commit", "-q", "-m", "work"]);
    fixture.ok(&workspace, &["checkpoint"]);
    workspace
}

fn refs_under(repo: &Utf8Path, prefix: &str) -> String {
    git(
        repo,
        &["for-each-ref", "--format=%(objectname) %(refname)", prefix],
    )
}

/// Seconds into the day of a trace2 event's `time`.
fn seconds(time: &str) -> f64 {
    let clock = time
        .split('T')
        .nth(1)
        .unwrap_or_default()
        .trim_end_matches('Z');
    clock
        .split(':')
        .map(|part| part.parse::<f64>().unwrap_or_default())
        .fold(0.0, |total, part| total * 60.0 + part)
}

/// Each Git process in a `GIT_TRACE2_EVENT` file: argv after `git`, and
/// when it started and exited.
fn processes(trace: &Utf8Path) -> Vec<(Vec<String>, f64, f64)> {
    let mut started: BTreeMap<String, (Vec<String>, f64)> = BTreeMap::new();
    let mut ran = Vec::new();
    for event in std::fs::read_to_string(trace)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
    {
        let sid = event["sid"].as_str().unwrap_or_default().to_owned();
        let time = seconds(event["time"].as_str().unwrap_or_default());
        match event["event"].as_str() {
            Some("start") => {
                let argv = event["argv"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .skip(1)
                    .filter_map(|arg| arg.as_str().map(ToOwned::to_owned))
                    .collect();
                started.insert(sid, (argv, time));
            }
            Some("exit") => {
                if let Some((argv, start)) = started.remove(&sid) {
                    ran.push((argv, start, time));
                }
            }
            _ => {}
        }
    }
    ran
}

#[test]
fn a_failed_tracker_fetch_is_named_and_moves_no_ref() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    published_with_work(&fixture);

    // Something new on the remote for root's fetch to bring, and private's
    // repo broken, so its fetch fails while root's comes.
    let root_repo = fixture.remote.repo("jack.store.t.root");
    git(
        &fixture.store,
        &[
            "push",
            "-q",
            root_repo.as_str(),
            "HEAD:refs/heads/elsewhere",
        ],
    );
    let private_repo = fixture.remote.repo("jack.store.t.private");
    let head = private_repo.join("HEAD");
    let kept = std::fs::read_to_string(&head).expect("HEAD");
    std::fs::write(&head, "not a ref\n").expect("break the repo");
    let before = refs_under(&fixture.store, "refs/newgit/remote/");

    let merge = fixture.newgit(&fixture.store, &["merge", "feature", "--into", "main"]);
    let stderr = String::from_utf8_lossy(&merge.stderr);
    assert!(!merge.status.success(), "the merge fails: {stderr}");
    // Said as the fetch on its own would say it: private's repo, and the
    // refs it was to write, never where they waited.
    assert!(
        stderr.contains(private_repo.as_str())
            && stderr.contains("+refs/heads/*:refs/newgit/remote/private/*"),
        "names private's fetch: {stderr}"
    );
    assert!(
        !stderr.contains("refs/newgit/fetching"),
        "says where the refs go, not where they waited: {stderr}"
    );
    assert_eq!(
        refs_under(&fixture.store, "refs/newgit/remote/"),
        before,
        "no tracker's refs moved, root's neither"
    );
    assert_eq!(
        refs_under(&fixture.store, "refs/newgit/fetching/"),
        "",
        "nothing is left waiting"
    );

    // Mended, the same merge brings root's new branch with the rest.
    std::fs::write(&head, kept).expect("mend the repo");
    fixture.ok(&fixture.store, &["merge", "feature", "--into", "main"]);
    assert!(
        refs_under(&fixture.store, "refs/newgit/remote/root/elsewhere").contains("elsewhere"),
        "{}",
        refs_under(&fixture.store, "refs/newgit/remote/")
    );
    assert_eq!(refs_under(&fixture.store, "refs/newgit/fetching/"), "");
}

#[test]
fn a_merge_fetches_every_tracker_at_once() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    published_with_work(&fixture);
    let trace = temp.join("merge.trace");
    let output = Command::new(env!("CARGO_BIN_EXE_newgit"))
        .current_dir(fixture.store.as_str())
        .args(["merge", "feature", "--into", "main"])
        .env("HOME", fixture.temp.join("home").as_str())
        .env(
            "NEWGIT_KEYS_URL",
            format!("file://{}", fixture.temp.join("published-keys")),
        )
        .env("GIT_TRACE2_EVENT", trace.as_str())
        .output()
        .expect("runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let fetches: Vec<(f64, f64)> = processes(&trace)
        .into_iter()
        .filter(|(argv, _, _)| {
            argv.iter().any(|arg| arg == "fetch")
                && argv.iter().any(|arg| arg.contains("refs/newgit/fetching/"))
        })
        .map(|(_, start, end)| (start, end))
        .collect();
    assert!(
        fetches.len() >= 2,
        "a fetch per tracker in Git, each into refs of its own: {fetches:?}"
    );
    let overlapping = fetches.iter().enumerate().any(|(index, (start, end))| {
        fetches
            .iter()
            .enumerate()
            .any(|(other, (from, _))| other != index && from >= start && from < end)
    });
    assert!(overlapping, "one started while another ran: {fetches:?}");
}

#[test]
fn a_spawn_from_a_checkpoint_asks_every_credential_at_once() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let workspace = published_with_work(&fixture);
    std::fs::write(workspace.join("private/y.txt"), "y\n").expect("write");
    fixture.ok(&workspace, &["checkpoint"]);
    only_on_the_remote(&fixture, "feature");

    let before = fixture.remote.requests().len();
    let spawned = fixture.ok(
        &fixture.store,
        &["spawn", "review", "--from-checkpoint", "feature/ckpt_002"],
    );
    let credentials = fixture.remote.requests()[before..]
        .iter()
        .filter(|(method, path, _)| method == "POST" && path.ends_with("/credentials"))
        .count();
    // root, private and the project's own trackers in Git, in one request.
    assert_eq!(credentials, 1, "{spawned}");
    let review = workspace_of(&fixture, "review");
    assert_eq!(
        std::fs::read_to_string(review.join("private/y.txt")).expect("y"),
        "y\n",
        "the checkpoint's uncommitted work came, from private's fork"
    );
    assert!(review.join("work.txt").exists(), "and its committed work");
}

#[test]
fn a_held_packed_refs_lock_does_not_fail_the_fetch() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    published_with_work(&fixture);
    let root_repo = fixture.remote.repo("jack.store.t.root");
    git(
        &fixture.store,
        &[
            "push",
            "-q",
            root_repo.as_str(),
            "HEAD:refs/heads/elsewhere",
        ],
    );
    // Another Git packing refs (a `gc`, maintenance, another newgit
    // deleting a ref) holds the lock: a fetch never needs it.
    let lock = fixture.store.join(".git/packed-refs.lock");
    std::fs::write(&lock, "").expect("hold the lock");
    fixture.ok(&fixture.store, &["merge", "feature", "--into", "main"]);
    assert!(
        refs_under(&fixture.store, "refs/newgit/remote/root/elsewhere").contains("elsewhere"),
        "the refs moved: {}",
        refs_under(&fixture.store, "refs/newgit/remote/")
    );

    // What could not be swept under the lock goes with the next fetch.
    std::fs::remove_file(&lock).expect("release the lock");
    std::fs::write(fixture.store.join("more.txt"), "more\n").expect("write");
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", "more"]);
    fixture.ok(&fixture.store, &["merge", "main"]);
    assert_eq!(refs_under(&fixture.store, "refs/newgit/fetching/"), "");
}

#[test]
fn a_ref_in_the_way_is_said_as_its_fetch_and_leaves_nothing() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    published_with_work(&fixture);
    let private_repo = fixture.remote.repo("jack.store.t.private");
    git(&private_repo, &["branch", "foo", "main"]);
    fixture.ok(&fixture.store, &["merge", "feature", "--into", "main"]);
    assert!(refs_under(&fixture.store, "refs/newgit/remote/private/foo").contains("foo"));

    // The remote replaces `foo` by `foo/bar`, which `foo` here is in the way of.
    git(&private_repo, &["branch", "-D", "foo"]);
    git(&private_repo, &["branch", "foo/bar", "main"]);
    let before = refs_under(&fixture.store, "refs/newgit/remote/");
    let merge = fixture.newgit(&fixture.store, &["merge", "feature", "--into", "main"]);
    let stderr = String::from_utf8_lossy(&merge.stderr);
    assert!(!merge.status.success(), "{stderr}");
    assert!(
        stderr.contains(private_repo.as_str())
            && stderr.contains("+refs/heads/*:refs/newgit/remote/private/*")
            && stderr.contains("refs/newgit/remote/private/foo"),
        "names private's fetch and the ref in the way: {stderr}"
    );
    assert!(!stderr.contains("refs/newgit/fetching"), "{stderr}");
    assert_eq!(refs_under(&fixture.store, "refs/newgit/remote/"), before);
    assert_eq!(refs_under(&fixture.store, "refs/newgit/fetching/"), "");
}

#[test]
fn a_credential_answer_short_of_the_repos_sends_nothing() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let workspace = published_with_work(&fixture);
    std::fs::write(workspace.join("work.txt"), "more\n").expect("write");
    std::fs::write(workspace.join("private/x.txt"), "more\n").expect("write");
    git(&workspace, &["add", "-A"]);
    git(&workspace, &["commit", "-q", "-m", "both"]);
    fixture
        .remote
        .state
        .lock()
        .expect("state")
        .short_credentials = true;
    let checkpoint = fixture.newgit(&workspace, &["checkpoint"]);
    let stderr = String::from_utf8_lossy(&checkpoint.stderr);
    let stdout = String::from_utf8_lossy(&checkpoint.stdout);
    assert!(
        format!("{stdout}{stderr}").contains("credentials for 2 repos asked"),
        "refused, not zipped short: {stdout}{stderr}"
    );
    let state = fixture.remote.state.lock().expect("state");
    assert!(
        !state
            .checkpoints
            .contains_key(&("feature".to_owned(), "ckpt_002".to_owned())),
        "no record names what was never pushed"
    );
}

#[test]
fn a_spawn_that_fails_leaves_your_own_trackers_as_they_were() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(
        &fixture.store,
        &[
            "tracker",
            "create",
            "runtime-env",
            "--audience",
            "user",
            "--storage",
            "remote",
        ],
    );
    fixture.ok(
        &fixture.store,
        &["tracker", "track", "runtime-env", ".env.local"],
    );
    fixture.ok(&fixture.store, &["spawn", "feature"]);
    let workspace = workspace_of(&fixture, "feature");
    std::fs::write(workspace.join(".env.local"), "KEY=one\n").expect("write");
    std::fs::write(workspace.join("work.txt"), "work\n").expect("write");
    git(&workspace, &["add", "work.txt"]);
    git(&workspace, &["commit", "-q", "-m", "work"]);
    fixture.ok(&workspace, &["checkpoint"]);
    only_on_the_remote(&fixture, "feature");

    // The remote's runtime-env has a ref this machine does not, which a
    // spawn brings; root's fork gone, so the spawn composes nothing.
    let env_repo = fixture.remote.repo("jack.store.t.runtime-env.jack");
    let tip = git(
        &env_repo,
        &[
            "for-each-ref",
            "--format=%(objectname)",
            "--count=1",
            "refs/trackers/runtime-env/",
        ],
    );
    git(
        &env_repo,
        &["update-ref", "refs/trackers/runtime-env/extra", tip.trim()],
    );
    let fork = fixture.remote.repo("jack.store.i.feature.root");
    let aside = temp.join("fork-aside.git");
    std::fs::rename(&fork, &aside).expect("move the fork aside");
    let store = fixture.store.join(".newgit/local/trackers.git");
    let before = refs_under(&store, "refs/trackers/runtime-env/");

    let spawn = fixture.newgit(
        &fixture.store,
        &["spawn", "review", "--from-checkpoint", "feature/ckpt_001"],
    );
    assert!(
        !spawn.status.success(),
        "{}",
        String::from_utf8_lossy(&spawn.stderr)
    );
    assert_eq!(
        refs_under(&store, "refs/trackers/runtime-env/"),
        before,
        "a spawn that failed fetched none of your own tracker"
    );

    // With the fork back, the spawn brings it.
    std::fs::rename(&aside, &fork).expect("put the fork back");
    let _ = fixture.newgit(&fixture.store, &["remove", "review", "--purge"]);
    fixture.ok(
        &fixture.store,
        &["spawn", "again", "--from-checkpoint", "feature/ckpt_001"],
    );
    assert!(
        refs_under(&store, "refs/trackers/runtime-env/extra").contains("extra"),
        "{}",
        refs_under(&store, "refs/trackers/runtime-env/")
    );
}
