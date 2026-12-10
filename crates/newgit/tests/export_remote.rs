//! `newgit export --remote <name>` (docs/design/trackers.md, step 6): the
//! trackers' `main`s, composed with their history, pushed to an ordinary Git
//! repository a tracker's definition declares with `export`. A bare
//! repository stands in for GitHub.

use std::process::{Command, Output};

use camino::{Utf8Path, Utf8PathBuf};
use newgit_core::SourceSubstrate;
use newgit_core::config::WorkspaceSection;
use newgit_core::store::MetadataStore;

fn git(dir: &Utf8Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir.as_str())
        .args(args)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// A directory under the OS temp dir, unique per call and removed when the
/// returned guard drops — the same hand-rolled guard as `push.rs`.
struct TempDir(Utf8PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tempdir() -> (TempDir, Utf8PathBuf) {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("newgit-export-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir tempdir");
    let path = Utf8PathBuf::from_path_buf(dir.canonicalize().expect("canonicalize"))
        .expect("utf8 tempdir");
    (TempDir(path.clone()), path)
}

struct Fixture {
    store: Utf8PathBuf,
    mirror: Utf8PathBuf,
}

/// A project with two commits of its own, initialized, and an empty bare
/// repository to export to. `files` go into the first commit too.
fn setup(temp: &Utf8Path, files: &[(&str, &str)]) -> Fixture {
    let mirror = temp.join("mirror.git");
    git(
        temp,
        &["init", "-q", "--bare", "-b", "main", mirror.as_str()],
    );

    let repo = temp.join("store");
    std::fs::create_dir_all(repo.join("src")).expect("mkdir");
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("README.md"), "hello\n").expect("write");
    for (path, contents) in files {
        std::fs::write(repo.join(path), contents).expect("write");
    }
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    std::fs::write(repo.join("src/lib.rs"), "fn main() {}\n").expect("write");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "add lib"]);

    let store = MetadataStore::init(&repo, "proj", SourceSubstrate::Git).expect("init");
    let mut config = store.load_config().expect("config");
    config.workspace = Some(WorkspaceSection {
        root: Some(temp.join("workspaces")),
    });
    store.write_config(&config).expect("write config");
    Fixture {
        store: repo,
        mirror,
    }
}

/// Set tracker `tracker`'s `export` to `export` as written, or take it out
/// (uncommitted: definitions are read from the working tree).
fn set_export(fixture: &Fixture, tracker: &str, export: Option<&str>) {
    let path = fixture
        .store
        .join(format!(".newgit/trackers/{tracker}.toml"));
    let text = std::fs::read_to_string(&path).expect("definition");
    let mut kept: String = text
        .lines()
        .filter(|line| !line.starts_with("export "))
        .map(|line| format!("{line}\n"))
        .collect();
    if let Some(export) = export {
        kept.push_str(&format!("export = {export}\n"));
    }
    std::fs::write(&path, kept).expect("write");
}

/// Root declares target `name` at `url`; `access` inherits it when `access`.
fn define(fixture: &Fixture, name: &str, url: &Utf8Path, access: bool) {
    set_export(
        fixture,
        "root",
        Some(&format!("{{ url = \"{url}\", name = \"{name}\" }}")),
    );
    set_export(fixture, "access", access.then_some("\"inherit\""));
}

fn newgit(dir: &Utf8Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_newgit"))
        .current_dir(dir.as_str())
        .args(args)
        .output()
        .expect("newgit runs")
}

fn succeeds(dir: &Utf8Path, args: &[&str]) -> String {
    let output = newgit(dir, args);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "newgit {args:?} failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

fn fails(dir: &Utf8Path, args: &[&str]) -> String {
    let output = newgit(dir, args);
    assert!(
        !output.status.success(),
        "newgit {args:?} should have failed:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn files_at(repo: &Utf8Path, rev: &str) -> Vec<String> {
    git(repo, &["ls-tree", "-r", "--name-only", rev])
        .lines()
        .map(ToOwned::to_owned)
        .collect()
}

#[test]
fn no_export_exports_nothing_and_says_how_to_declare_one() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp, &[]);

    let stderr = fails(&fixture.store, &["export", "--remote", "github"]);
    assert!(stderr.contains("no tracker declares one"), "{stderr}");
    assert!(
        stderr.contains("export = \"github.com/<owner>/github\""),
        "{stderr}"
    );
    assert_eq!(
        git(&fixture.mirror, &["for-each-ref"]),
        "",
        "nothing pushed"
    );
}

#[test]
fn named_trackers_ship_with_their_history_and_others_stay_out() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp, &[]);
    define(&fixture, "github", &fixture.mirror, false);

    let stdout = succeeds(&fixture.store, &["export", "--remote", "github"]);
    assert!(stdout.contains("withheld: access"), "{stdout}");
    let files = files_at(&fixture.mirror, "main");
    assert!(files.contains(&"README.md".to_owned()), "{files:?}");
    assert!(files.contains(&"src/lib.rs".to_owned()), "{files:?}");
    assert!(
        files
            .iter()
            .all(|path| !path.starts_with(".newgit/trackers")),
        "`access` was not named, so `.newgit/trackers` stays out: {files:?}"
    );
    let subjects = git(&fixture.mirror, &["log", "--format=%s", "main"]);
    assert_eq!(subjects, "add lib\ninitial", "history, not one commit");
    assert_eq!(
        git(&fixture.mirror, &["rev-parse", "main"]),
        git(&fixture.store, &["rev-parse", "HEAD"]),
        "every tracker that touched these commits ships, so they are the originals"
    );
}

#[test]
fn exporting_again_fast_forwards_and_project_root_work_waits_for_merge() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp, &[]);
    define(&fixture, "github", &fixture.mirror, false);
    succeeds(&fixture.store, &["export", "--remote", "github"]);
    let first = git(&fixture.mirror, &["rev-parse", "main"]);

    std::fs::write(fixture.store.join("README.md"), "hello again\n").expect("write");
    git(&fixture.store, &["commit", "-q", "-am", "after init"]);
    let stdout = succeeds(&fixture.store, &["export", "--remote", "github"]);
    assert!(stdout.contains("newgit merge main"), "{stdout}");
    assert_eq!(
        git(&fixture.mirror, &["rev-parse", "main"]),
        first,
        "`main` has not moved, so neither has the export"
    );

    succeeds(&fixture.store, &["merge", "main"]);
    let stdout = succeeds(&fixture.store, &["export", "--remote", "github"]);
    assert!(!stdout.contains("newgit merge main"), "{stdout}");
    let second = git(&fixture.mirror, &["rev-parse", "main"]);
    assert_eq!(
        git(&fixture.mirror, &["log", "-1", "--format=%s", "main"]),
        "after init"
    );
    assert_eq!(git(&fixture.mirror, &["rev-parse", "main~1"]), first);
    assert_ne!(first, second);
}

#[test]
fn a_tracker_set_that_rewrites_history_needs_force() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp, &[]);
    // `newgit init` left `.newgit` uncommitted; `merge main` publishes it.
    git(&fixture.store, &["add", ".newgit"]);
    git(&fixture.store, &["commit", "-q", "-m", "add newgit"]);
    std::fs::write(fixture.store.join("README.md"), "after\n").expect("write");
    git(&fixture.store, &["commit", "-q", "-am", "after newgit"]);
    succeeds(&fixture.store, &["merge", "main"]);
    define(&fixture, "github", &fixture.mirror, true);
    succeeds(&fixture.store, &["export", "--remote", "github"]);
    let before = git(&fixture.mirror, &["rev-parse", "main"]);
    let files = files_at(&fixture.mirror, "main");
    assert!(
        files
            .iter()
            .any(|path| path.starts_with(".newgit/trackers/")),
        "{files:?}"
    );

    // Without `access`, the commit after its own is rebuilt.
    define(&fixture, "github", &fixture.mirror, false);
    let dry = succeeds(
        &fixture.store,
        &["export", "--remote", "github", "--dry-run"],
    );
    assert!(dry.contains("dry run"), "{dry}");
    assert_eq!(git(&fixture.mirror, &["rev-parse", "main"]), before);

    let stderr = fails(&fixture.store, &["export", "--remote", "github"]);
    assert!(stderr.contains("--force"), "{stderr}");
    assert_eq!(git(&fixture.mirror, &["rev-parse", "main"]), before);

    succeeds(&fixture.store, &["export", "--remote", "github", "--force"]);
    let files = files_at(&fixture.mirror, "main");
    assert!(
        files
            .iter()
            .all(|path| !path.starts_with(".newgit/trackers")),
        "{files:?}"
    );
}

#[test]
fn per_target_views_differ() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp, &[]);
    let private = temp.join("private.git");
    git(
        &temp,
        &["init", "-q", "--bare", "-b", "main", private.as_str()],
    );
    git(&fixture.store, &["add", ".newgit"]);
    git(&fixture.store, &["commit", "-q", "-m", "add newgit"]);
    succeeds(&fixture.store, &["merge", "main"]);
    // Root's mirror, on `trunk`, without the definitions; and `access`'s own,
    // rooted at it.
    set_export(
        &fixture,
        "root",
        Some(&format!(
            "{{ url = \"{}\", name = \"public\", branch = \"trunk\" }}",
            fixture.mirror
        )),
    );
    set_export(
        &fixture,
        "access",
        Some(&format!("{{ url = \"{private}\", name = \"private\" }}")),
    );
    succeeds(&fixture.store, &["export", "--remote", "public"]);
    succeeds(&fixture.store, &["export", "--remote", "private"]);

    let public = files_at(&fixture.mirror, "trunk");
    let private = files_at(&private, "main");
    assert!(
        public
            .iter()
            .all(|path| !path.starts_with(".newgit/trackers")),
        "{public:?}"
    );
    assert!(
        private.contains(&"root.toml".to_owned()) && !private.contains(&"README.md".to_owned()),
        "rooted at `access`, its own files at the top: {private:?}"
    );
}

#[test]
fn a_secret_in_the_history_refuses_the_export() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp, &[(".env", "TOKEN=hunter2\n")]);
    succeeds(&fixture.store, &["tracker", "create", "runtime-env"]);
    succeeds(&fixture.store, &["tracker", "track", "runtime-env", ".env"]);
    define(&fixture, "github", &fixture.mirror, false);

    let stderr = fails(&fixture.store, &["export", "--remote", "github"]);
    assert!(stderr.contains("runtime-env"), "{stderr}");
    assert_eq!(
        git(&fixture.mirror, &["for-each-ref"]),
        "",
        "nothing pushed"
    );
}

#[test]
fn a_tracker_outside_git_cannot_export_and_root_cannot_inherit() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp, &[]);
    succeeds(&fixture.store, &["tracker", "create", "runtime-env"]);
    define(&fixture, "github", &fixture.mirror, false);
    set_export(&fixture, "runtime-env", Some("\"inherit\""));
    let stderr = fails(&fixture.store, &["export", "--remote", "github"]);
    assert!(stderr.contains("outside Git"), "{stderr}");

    set_export(&fixture, "runtime-env", None);
    set_export(&fixture, "root", Some("\"inherit\""));
    let stderr = fails(&fixture.store, &["export", "--remote", "github"]);
    assert!(stderr.contains("root has no parent"), "{stderr}");
    assert_eq!(
        git(&fixture.mirror, &["for-each-ref"]),
        "",
        "nothing pushed"
    );
}

#[test]
fn an_unknown_target_names_the_declared_ones() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp, &[]);
    set_export(&fixture, "root", Some("\"github.com/acme/widget\""));
    let stderr = fails(&fixture.store, &["export", "--remote", "gitlab"]);
    assert!(stderr.contains("declared: widget"), "{stderr}");
}

/// A pull request merged on the target: a branch, merged with a merge
/// commit, then one more commit straight onto `main` — in a clone of the
/// mirror, as GitHub's merge button would leave it. Returns the new tip.
fn merge_on_target(temp: &Utf8Path, fixture: &Fixture) -> String {
    let clone = temp.join("elsewhere");
    git(
        temp,
        &["clone", "-q", fixture.mirror.as_str(), clone.as_str()],
    );
    git(&clone, &["checkout", "-q", "-b", "feature"]);
    std::fs::write(clone.join("src/feature.rs"), "pub fn f() {}\n").expect("write");
    git(&clone, &["add", "."]);
    git(&clone, &["commit", "-q", "-m", "add feature"]);
    git(&clone, &["checkout", "-q", "main"]);
    git(
        &clone,
        &[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "Merge pull request #1",
            "feature",
        ],
    );
    std::fs::write(clone.join("README.md"), "hello from the target\n").expect("write");
    git(&clone, &["commit", "-q", "-am", "edit on the target"]);
    git(&clone, &["push", "-q", "origin", "main"]);
    git(&clone, &["rev-parse", "main"])
}

#[test]
fn commits_merged_on_the_target_come_into_main_before_the_push() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp, &[]);
    define(&fixture, "github", &fixture.mirror, false);
    succeeds(&fixture.store, &["export", "--remote", "github"]);
    let theirs = merge_on_target(&temp, &fixture);

    let dry = succeeds(
        &fixture.store,
        &["export", "--remote", "github", "--dry-run"],
    );
    assert!(dry.contains("Would bring in 3 commits"), "{dry}");
    assert_ne!(
        git(&fixture.store, &["rev-parse", "HEAD"]),
        theirs,
        "a dry run moves nothing"
    );

    let stdout = succeeds(&fixture.store, &["export", "--remote", "github"]);
    assert!(stdout.contains("Brought in 3 commits"), "{stdout}");
    assert_eq!(git(&fixture.mirror, &["rev-parse", "main"]), theirs);
    assert_eq!(
        git(&fixture.store, &["rev-parse", "HEAD"]),
        theirs,
        "the project root fast-forwarded to the target's commits"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.store.join("README.md")).expect("read"),
        "hello from the target\n"
    );

    // `main` holds them now: work after them exports as a fast-forward.
    std::fs::write(fixture.store.join("src/lib.rs"), "fn main() { }\n").expect("write");
    git(&fixture.store, &["commit", "-q", "-am", "after the pull"]);
    succeeds(&fixture.store, &["merge", "main"]);
    let stdout = succeeds(&fixture.store, &["export", "--remote", "github"]);
    assert!(!stdout.contains("Brought in"), "{stdout}");
    assert_eq!(git(&fixture.mirror, &["rev-parse", "main~1"]), theirs);
}

#[test]
fn project_root_work_of_its_own_leaves_the_target_commits_to_bring_in_by_hand() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp, &[]);
    define(&fixture, "github", &fixture.mirror, false);
    succeeds(&fixture.store, &["export", "--remote", "github"]);
    let theirs = merge_on_target(&temp, &fixture);
    std::fs::write(fixture.store.join("src/lib.rs"), "fn main() { }\n").expect("write");
    git(&fixture.store, &["commit", "-q", "-am", "ours"]);
    let ours = git(&fixture.store, &["rev-parse", "HEAD"]);

    let stderr = fails(&fixture.store, &["export", "--remote", "github"]);
    assert!(stderr.contains("git pull"), "{stderr}");
    assert!(stderr.contains("newgit merge main"), "{stderr}");
    assert_eq!(git(&fixture.mirror, &["rev-parse", "main"]), theirs);
    assert_eq!(git(&fixture.store, &["rev-parse", "HEAD"]), ours);
}

#[test]
fn force_replaces_the_target_instead_of_pulling() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp, &[]);
    define(&fixture, "github", &fixture.mirror, false);
    succeeds(&fixture.store, &["export", "--remote", "github"]);
    let ours = git(&fixture.mirror, &["rev-parse", "main"]);
    merge_on_target(&temp, &fixture);

    let stdout = succeeds(&fixture.store, &["export", "--remote", "github", "--force"]);
    assert!(!stdout.contains("Brought in"), "{stdout}");
    assert_eq!(git(&fixture.mirror, &["rev-parse", "main"]), ours);
    assert_eq!(git(&fixture.store, &["rev-parse", "HEAD"]), ours);
}

#[test]
fn a_target_shipping_every_tracker_pulls_with_newgit_committed() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp, &[]);
    git(&fixture.store, &["add", ".newgit"]);
    git(&fixture.store, &["commit", "-q", "-m", "add newgit"]);
    succeeds(&fixture.store, &["merge", "main"]);
    define(&fixture, "github", &fixture.mirror, true);
    git(&fixture.store, &["add", ".newgit/trackers"]);
    git(&fixture.store, &["commit", "-q", "-m", "add export target"]);
    succeeds(&fixture.store, &["merge", "main"]);
    succeeds(&fixture.store, &["export", "--remote", "github"]);
    let theirs = merge_on_target(&temp, &fixture);

    let stdout = succeeds(&fixture.store, &["export", "--remote", "github"]);
    assert!(stdout.contains("Brought in 3 commits"), "{stdout}");
    assert_eq!(git(&fixture.mirror, &["rev-parse", "main"]), theirs);
    assert_eq!(git(&fixture.store, &["rev-parse", "HEAD"]), theirs);
}

#[test]
fn a_target_withholding_a_tracker_cannot_be_pulled_from() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp, &[]);
    git(&fixture.store, &["add", ".newgit"]);
    git(&fixture.store, &["commit", "-q", "-m", "add newgit"]);
    succeeds(&fixture.store, &["merge", "main"]);
    define(&fixture, "github", &fixture.mirror, false);
    succeeds(&fixture.store, &["export", "--remote", "github"]);
    let theirs = merge_on_target(&temp, &fixture);
    let ours = git(&fixture.store, &["rev-parse", "HEAD"]);

    let stderr = fails(&fixture.store, &["export", "--remote", "github"]);
    assert!(stderr.contains("withholds a tracker"), "{stderr}");
    assert_eq!(git(&fixture.mirror, &["rev-parse", "main"]), theirs);
    assert_eq!(git(&fixture.store, &["rev-parse", "HEAD"]), ours);
}
