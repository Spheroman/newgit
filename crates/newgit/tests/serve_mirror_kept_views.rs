// A webhook pull and the exports after it compose only what is new
// (docs/design/serve.md, decision 11, *What a pull or an export costs*).
// Each view of `main` they need is kept between runs in the store of the
// tracker it is rooted at (`refs/newgit/views/…`), so once it is kept no
// pull or export walks a whole history again: every walk the server's Git
// makes for them stops where the last one did. And what they compose from
// what is kept is what composing afresh gives: the rooted target's commit
// comes back to its mirror as itself, a fast-forward.

include!("support/serve.rs");
include!("support/serve_mirror.rs");

/// Every Git command the server ran, from a `GIT_TRACE2_EVENT` file.
fn traced_commands(trace: &Utf8Path) -> Vec<Vec<String>> {
    let text = std::fs::read_to_string(trace).unwrap_or_default();
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["event"] == "start")
        .map(|event| {
            event["argv"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|arg| arg.as_str().map(str::to_owned))
                .collect()
        })
        .collect()
}

/// A commit changing `app.ts` on the rooted mirror, delivered and landed,
/// and every export back up to date with the mirror at it.
fn upstream_change(
    server: &Server,
    token: &str,
    home: &Utf8Path,
    work: &Utf8Path,
    text: &str,
    delivery: &str,
) -> String {
    git(home, work, &["pull", "-q", "--ff-only", "origin", "main"]);
    std::fs::write(work.join("app.ts"), text).expect("write");
    git(home, work, &["commit", "-q", "-am", "upstream change"]);
    git(home, work, &["push", "-q", "origin", "main"]);
    let pushed = git(home, work, &["rev-parse", "HEAD"]);
    let event = serde_json::json!({
        "ref": "refs/heads/main", "after": pushed, "deleted": false,
        "repository": { "full_name": "jack/t3code" }, "pusher": { "name": "jack" },
    })
    .to_string();
    let (status, answer) = deliver(server, "push", delivery, &event);
    assert_eq!(status, 202, "{answer}");
    let done = pulls_done(server, token);
    assert_eq!(last_ended(&done)["commit"], pushed.as_str(), "{done}");
    assert_eq!(last_ended(&done)["outcome"], "landed", "{done}");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let now = state(server, token);
        let exports = now["exports"].as_array().cloned().unwrap_or_default();
        let settled = exports.len() == 2
            && exports
                .iter()
                .all(|export| export["state"] == "up to date" && export["behind"] == 0);
        let t3 = exports.iter().find(|export| export["target"] == "t3code");
        if settled && t3.is_some_and(|export| export["tip"] == pushed.as_str()) {
            break;
        }
        assert!(
            std::time::Instant::now() < until,
            "the exports never settled at {pushed}: {now}"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    pushed
}

#[test]
fn a_second_pull_and_its_exports_compose_only_what_is_new() {
    let (_guard, temp) = tempdir();
    let github = Github::new(&temp);
    let mirror = github.repo("jack/mirror");
    let t3 = github.repo("jack/t3code");
    let trace = temp.join("serve-trace.json");
    let server = start_mirrored_with(
        &temp,
        &github,
        &no_api(),
        &[("GIT_TRACE2_EVENT", trace.as_str())],
    );
    let home = temp.join("jack");
    github.for_client(&home);
    let token = login(&server, &home, "jack");
    let store = mirrored_project(&temp, &home, &server);
    mirror_main_until(&mirror, |tip| !tip.is_empty());
    set_definition_export(
        &store,
        "t3code",
        Some("{ url = \"github.com/jack/t3code\", name = \"t3code\" }"),
    );
    git(
        &home,
        &store,
        &["commit", "-q", "-am", "t3code exports on its own"],
    );
    newgit(&home, &store, &["merge", "main"]);
    mirror_main_until(&t3, |tip| !tip.is_empty());
    let work = mirror_clone(&home, &temp, &t3, "t3-work");

    // The first pull keeps what it composes.
    upstream_change(
        &server,
        &token,
        &home,
        &work,
        "export const upstream = 1\n",
        "d-1",
    );
    let devs = temp.join("serve/homes/jack/store/stores/project-devs.git");
    let kept = git(
        &home,
        &devs,
        &["for-each-ref", "--format=%(refname)", "refs/newgit/views/"],
    );
    assert!(
        kept.lines()
            .any(|reference| reference.starts_with("refs/newgit/views/t3code/trusted/")),
        "the pull's view of t3code is kept: {kept}"
    );
    assert!(
        kept.lines()
            .any(|reference| reference.starts_with("refs/newgit/views/root/checked/")),
        "the project mirror's export (which withholds t3code) is kept: {kept}"
    );

    // The second composes only what is new: every walk of a tracker's
    // history stops somewhere.
    std::fs::write(&trace, "").expect("truncate the trace");
    let pushed = upstream_change(
        &server,
        &token,
        &home,
        &work,
        "export const upstream = 2\n",
        "d-2",
    );
    let commands = traced_commands(&trace);
    assert!(!commands.is_empty(), "the server's Git was traced");
    let whole: Vec<String> = commands
        .iter()
        .filter(|argv| {
            argv.iter().any(|arg| arg == "rev-list")
                && argv.iter().any(|arg| arg == "--topo-order")
                && !argv.iter().any(|arg| arg == "--not")
        })
        .map(|argv| argv.join(" "))
        .collect();
    assert!(
        whole.is_empty(),
        "no walk of a whole history once the views are kept: {whole:#?}"
    );
    assert_eq!(
        main_file(&server, &token, &temp, "apps/t3code/app.ts"),
        "export const upstream = 2\n"
    );
    // Composed from what was kept, the commit comes back as itself.
    assert_eq!(git(&home, &t3, &["rev-parse", "refs/heads/main"]), pushed);
}
