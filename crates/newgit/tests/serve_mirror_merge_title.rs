// A webhook pull on `newgit serve` that has to merge is titled after what it
// merged, not after who pushed (#496): ``Merge `mirror` (jack/mirror main @
// 1a2b3c4d) into main``. The pusher is the merge commit's author, which is
// all a login says; the title ends up in both histories and on GitHub.
//
// The same setup as `serve_mirror_pull.rs`'s second test: `main` here moved
// the same file elsewhere meanwhile, so the pull cannot fast-forward.

include!("support/serve.rs");
include!("support/serve_mirror.rs");

#[test]
fn a_webhook_merge_is_titled_after_what_it_merged_not_who_pushed() {
    let (_guard, temp) = tempdir();
    let github = Github::new(&temp);
    let mirror = github.repo("jack/mirror");
    let server = start_mirrored(&temp, &github, &no_api());
    let home = temp.join("jack");
    github.for_client(&home);
    let token = login(&server, &home, "jack");
    let store = mirrored_project(&temp, &home, &server);
    mirror_main_until(&mirror, |tip| !tip.is_empty());

    // On the mirror: a change to the end of a file, pushed by `jack`.
    let work = mirror_clone(&home, &temp, &mirror, "pr");
    let a = std::fs::read_to_string(work.join("crates/serve/a.rs")).expect("a.rs");
    std::fs::write(
        work.join("crates/serve/a.rs"),
        a.replace("fn five() {}", "fn five() { 5 }"),
    )
    .expect("write");
    git(&home, &work, &["commit", "-q", "-am", "five returns five"]);
    git(&home, &work, &["push", "-q", "origin", "main"]);
    let pushed = git(&home, &work, &["rev-parse", "HEAD"]);

    // Meanwhile here: the start of the same file.
    let a = std::fs::read_to_string(store.join("crates/serve/a.rs")).expect("a.rs");
    std::fs::write(
        store.join("crates/serve/a.rs"),
        a.replace("fn one() {}", "fn one() { 1 }"),
    )
    .expect("write");
    git(&home, &store, &["commit", "-q", "-am", "here: one"]);
    newgit(&home, &store, &["merge", "main"]);

    let (status, answer) = deliver(&server, "push", "d-1", &push_event(&pushed, "jack"));
    assert_eq!(status, 202, "{answer}");
    let done = pulls_done(&server, &token);
    assert_eq!(last_ended(&done)["outcome"], "landed", "{done}");

    let view = temp.join("title-view");
    let url = format!("{}/jack/store.git", server.url);
    let cloned = git_as(&token, &temp, &["clone", "-q", &url, view.as_str()]);
    assert!(cloned.status.success(), "clone");
    let title = git(&home, &view, &["log", "-1", "--format=%s"]);
    assert_eq!(
        title,
        format!(
            "Merge `mirror` (jack/mirror main @ {}) into main",
            &pushed[..8]
        ),
        "the merge is named for what it merged"
    );
    assert!(
        !title.contains("`jack`"),
        "the pusher is not what was merged: {title}"
    );
}
