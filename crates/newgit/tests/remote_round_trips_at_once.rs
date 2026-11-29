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
