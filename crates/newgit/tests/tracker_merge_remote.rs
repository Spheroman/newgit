//! `newgit tracker merge` on a shared tracker outside Git moves the
//! remote's `main` too: the tracker repo's branch `main`, as that of a
//! tracker in Git is. A checkpoint's sync never pushes a shared tracker's `main`,
//! so without this a merge reached nobody but this machine.

#![allow(dead_code)]

include!("support/fake_remote.rs");

/// `name` defined with `audience`, owning `site`, and an instance
/// `landing` that has captured content for it.
fn captured(fixture: &Fixture, name: &str, audience: &str) -> Utf8PathBuf {
    fixture.ok(
        &fixture.store,
        &["tracker", "create", name, "--audience", audience],
    );
    fixture.ok(&fixture.store, &["tracker", "track", name, "site"]);
    fixture.ok(&fixture.store, &["spawn", "landing"]);
    let workspace = workspace_of(fixture, "landing");
    std::fs::create_dir_all(workspace.join("site")).expect("mkdir");
    std::fs::write(workspace.join("site/index.html"), "<h1>v1</h1>\n").expect("write");
    fixture.ok(&workspace, &["tracker", "capture", name]);
    workspace
}

fn local_main(fixture: &Fixture, tracker: &str) -> String {
    git(
        &fixture.store.join(".newgit/local/trackers.git"),
        &["rev-parse", &format!("refs/trackers/{tracker}/main")],
    )
}

#[test]
fn merging_a_shared_remote_tracker_moves_its_main_on_the_remote() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    // A page the remote serves, so `public` and plaintext (#338); encrypted
    // trackers' merges are in tests/encrypted_trackers.rs.
    let workspace = captured(&fixture, "site", "public");

    let output = fixture.ok(&workspace, &["tracker", "merge", "site"]);
    assert!(
        output.contains("`main` moved on jack/store too"),
        "{output}"
    );
    let repo = fixture.remote.repo("jack.store.t.site");
    assert_eq!(
        git(&repo, &["rev-parse", "refs/heads/main"]),
        local_main(&fixture, "site")
    );
    assert_eq!(git(&repo, &["show", "main:site/index.html"]), "<h1>v1</h1>");

    // A later merge moves it again, and a checkpoint alone does not.
    std::fs::write(workspace.join("site/index.html"), "<h1>v2</h1>\n").expect("write");
    fixture.ok(&workspace, &["tracker", "capture", "site"]);
    fixture.ok(&workspace, &["checkpoint"]);
    assert_eq!(
        git(&repo, &["show", "main:site/index.html"]),
        "<h1>v1</h1>",
        "a checkpoint's sync never moves a shared tracker's main"
    );
    fixture.ok(&workspace, &["tracker", "merge", "site"]);
    assert_eq!(git(&repo, &["show", "main:site/index.html"]), "<h1>v2</h1>");
    assert_eq!(
        git(&repo, &["rev-parse", "refs/heads/main"]),
        local_main(&fixture, "site")
    );
}
