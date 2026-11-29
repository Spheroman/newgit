//! Operations move only the trackers they touch.
//!
//! - A push exports an instance's branch to a `branches = true` target only
//!   when the work changed something that target ships, and only then says to
//!   open a pull request there (#495). An instance that dropped a tracker
//!   never touched it, even when its branch of it is ahead of this machine's
//!   `main` (root's `main` moved the pin on the remote), which used to export
//!   a branch of nothing to that tracker's mirror and then fetch the mirror's
//!   whole history back into the workspace.
//! - `spawn --from-checkpoint` fetches no tracker whose commits are here
//!   already, and keeps the safety checkpoint of its own restore on this
//!   machine rather than pushing every tracker it binds to the remote.
//!
//! New tests live in their own file per AGENTS.md's "Working in parallel".

#![allow(dead_code)]

include!("support/fake_remote.rs");

fn bare(fixture: &Fixture, name: &str) -> Utf8PathBuf {
    let repo = fixture.temp.join(format!("{name}.git"));
    git(
        &fixture.temp,
        &["init", "-q", "--bare", "-b", "main", repo.as_str()],
    );
    repo
}

/// Tracker in Git `app` (`app/`), and two `branches = true` targets: `code`,
/// root's (which `access` inherits), and `app`, rooted at `app`. Merged, so
/// the remote has both.
fn two_targets(fixture: &Fixture) -> (Utf8PathBuf, Utf8PathBuf) {
    std::fs::create_dir_all(fixture.store.join("app")).expect("mkdir");
    std::fs::write(fixture.store.join("app/main.ts"), "app v1\n").expect("write");
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", "app"]);
    fixture.ok(
        &fixture.store,
        &["tracker", "create", "app", "--git", "--path", "app"],
    );
    let code = bare(fixture, "code");
    let app = bare(fixture, "app");
    set_export(
        &fixture.store,
        "root",
        Some(&export_to(&code, "code", "branches = true")),
    );
    set_export(&fixture.store, "access", Some("\"inherit\""));
    set_export(
        &fixture.store,
        "app",
        Some(&export_to(&app, "app", "branches = true")),
    );
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", "export targets"]);
    fixture.ok(&fixture.store, &["merge", "main"]);
    (code, app)
}

fn branches(repo: &Utf8Path) -> String {
    git(
        repo,
        &["for-each-ref", "--format=%(refname)", "refs/heads/"],
    )
}

fn has_ref(dir: &Utf8Path, name: &str) -> bool {
    git_output(dir, &["rev-parse", "-q", "--verify", name])
        .status
        .success()
}

fn push(workspace: &Utf8Path, branch: &str) -> String {
    let output = git_output(workspace, &["push", "origin", branch]);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "push failed: {stderr}");
    stderr
}

fn commit(dir: &Utf8Path, path: &str, text: &str) {
    let file = dir.join(path);
    std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
    std::fs::write(&file, text).expect("write");
    git(dir, &["add", path]);
    git(dir, &["commit", "-q", "-m", &format!("change {path}")]);
}

#[test]
fn a_push_with_no_shipped_work_exports_nowhere_and_suggests_no_pull_request() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let (code, app) = two_targets(&fixture);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");

    // The branch, pushed before any work: the same commit as `main`.
    let stderr = push(&workspace, "feature-a");
    assert_eq!(branches(&code), "", "{stderr}");
    assert_eq!(branches(&app), "", "{stderr}");
    assert!(!stderr.contains("pull request"), "{stderr}");
    assert!(!stderr.contains("exported"), "{stderr}");
}

#[test]
fn a_dropped_tracker_ahead_of_this_machines_main_is_not_work() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let (code, app) = two_targets(&fixture);

    // `app` moves on `main` (as a mirror pull moves it on the remote), and
    // this machine's own `main` of it is left behind: the pin a new spawn
    // starts from is ahead of it.
    commit(&fixture.store, "app/main.ts", "app v2\n");
    fixture.ok(&fixture.store, &["merge", "main"]);
    let trackers = fixture.store.join(".newgit/local/trackers.git");
    let behind = git(
        &fixture.store,
        &["rev-parse", "refs/newgit/trackers/app/main~1"],
    );
    git(
        &fixture.store,
        &["update-ref", "refs/newgit/trackers/app/main", &behind],
    );
    git(
        &trackers,
        &["update-ref", "refs/trackers/app/main", &behind],
    );

    fixture.ok(&fixture.store, &["spawn", "feature-a", "--drop", "app"]);
    let workspace = workspace_of(&fixture, "feature-a");
    commit(&workspace, "change.txt", "agent work\n");
    let stderr = push(&workspace, "feature-a");

    assert!(
        branches(&code).contains("refs/heads/feature-a"),
        "root's work goes to root's target: {stderr}"
    );
    assert_eq!(branches(&app), "", "app's mirror got nothing: {stderr}");
    assert!(!stderr.contains("`app`"), "{stderr}");
    assert!(
        !has_ref(&workspace, "refs/remotes/app/feature-a"),
        "nothing of app's mirror is fetched into the workspace"
    );
}

/// `newgit spawn <name> --from-checkpoint <spec>` from the project root, with
/// Git's trace of every process it starts written to `trace`.
fn spawn_traced(fixture: &Fixture, name: &str, spec: &str, trace: &Utf8Path) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_newgit"))
        .current_dir(fixture.store.as_str())
        .args(["spawn", name, "--from-checkpoint", spec])
        .env("HOME", fixture.temp.join("home").as_str())
        .env(
            "NEWGIT_KEYS_URL",
            format!("file://{}", fixture.temp.join("published-keys")),
        )
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env("GIT_TRACE2_EVENT", trace.as_str())
        .output()
        .expect("newgit runs");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "spawn failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

#[test]
fn a_spawn_from_a_remote_checkpoint_moves_only_what_it_needs() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    two_targets(&fixture);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    commit(&workspace, "change.txt", "agent work\n");
    std::fs::write(workspace.join("wip.txt"), "uncommitted\n").expect("write");
    fixture.ok(&workspace, &["checkpoint"]);
    only_on_the_remote(&fixture, "feature-a");

    let before = fixture.remote.requests().len();
    let trace = temp.join("trace.json");
    spawn_traced(&fixture, "review", "feature-a/ckpt_001", &trace);
    let review = workspace_of(&fixture, "review");
    assert!(review.join("change.txt").exists());
    assert_eq!(
        std::fs::read_to_string(review.join("wip.txt")).expect("wip"),
        "uncommitted\n"
    );

    // `app` was not changed, so its commit is here already: no fetch of it.
    let events = std::fs::read_to_string(&trace).expect("trace");
    let fetched_app = events.lines().any(|line| {
        line.contains("\"event\":\"start\"")
            && line.contains("\"fetch\"")
            && line.contains(".t.app")
    });
    assert!(
        !fetched_app,
        "fetched `app`, which the checkpoint left alone"
    );

    // Its restore's safety checkpoint stays here.
    let sent: Vec<String> = fixture.remote.requests()[before..]
        .iter()
        .filter(|(method, path, _)| method == "PUT" && path.contains("/checkpoints/review/"))
        .map(|(_, path, _)| path.clone())
        .collect();
    assert!(sent.is_empty(), "sent {sent:?}");
    let listed = fixture.ok(&fixture.store, &["checkpoints", "review"]);
    assert!(listed.contains("ckpt_002"), "kept here for redo: {listed}");
}
