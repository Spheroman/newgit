//! The one-time update of binding records to the format that names their
//! remote (#494), against the fake remote. State from before the update is
//! seeded by hand: a binding with no `url`, a token with no `token-url`
//! beside it, and the record that the update ran deleted, as on a store a
//! newgit from before it last opened.
//!
//! A binding whose endpoint is exactly `<url>/<project>.git` (every one on
//! newgit.dev) is stamped and goes on syncing; any other is cleared and
//! takes its instance back when it registers again. Nothing is sent while
//! updating, and at runtime nothing without a recorded remote is sent at
//! all.

#![allow(dead_code)]

include!("support/fake_remote.rs");

/// Where the update records that it ran.
fn done(fixture: &Fixture) -> Utf8PathBuf {
    fixture.store.join(".newgit/local/updates/remote-urls")
}

fn record(fixture: &Fixture, slug: &str) -> String {
    std::fs::read_to_string(fixture.store.join(format!(".newgit/branches/{slug}.toml")))
        .expect("record")
}

fn read_token(workspace: &Utf8Path) -> String {
    std::fs::read_to_string(workspace.join(".git/newgit/token"))
        .expect("token")
        .trim()
        .to_owned()
}

fn token_url(dir: &Utf8Path) -> Option<String> {
    std::fs::read_to_string(dir.join("token-url"))
        .ok()
        .map(|url| url.trim().to_owned())
}

/// The bearer tokens the remote was sent, from request `from` on.
fn tokens_sent(remote: &FakeRemote, from: usize) -> Vec<String> {
    remote.requests()[from..]
        .iter()
        .map(|(_, _, token)| token.trim().to_owned())
        .collect()
}

fn registered_since(remote: &FakeRemote, from: usize) -> bool {
    remote.requests()[from..]
        .iter()
        .any(|(method, path, _)| method == "POST" && path == "/v1/projects/jack/store/instances")
}

/// `instance`'s binding as a newgit from before the update wrote it: no
/// `url`.
fn from_before_urls(fixture: &Fixture, instance: &str) {
    let path = fixture
        .store
        .join(format!(".newgit/branches/{instance}.toml"));
    let text = std::fs::read_to_string(&path).expect("record");
    let kept: String = text
        .lines()
        .filter(|line| !line.starts_with("url = "))
        .map(|line| format!("{line}\n"))
        .collect();
    assert_ne!(kept, text, "the binding recorded its URL");
    std::fs::write(&path, kept).expect("write");
}

/// The store as a newgit from before the update left it: the record that
/// the update ran is gone.
fn not_updated_yet(fixture: &Fixture) {
    std::fs::remove_file(done(fixture)).expect("the update ran when the store was made");
}

fn forget_who_minted(dir: &Utf8Path) {
    std::fs::remove_file(dir.join("token-url")).expect("token-url");
}

/// `newgit` with the fixture's environment and `extra` on top.
fn newgit_with(fixture: &Fixture, dir: &Utf8Path, args: &[&str], extra: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_newgit"));
    command
        .current_dir(dir.as_str())
        .args(args)
        .env("HOME", fixture.temp.join("home").as_str())
        .env(
            "NEWGIT_KEYS_URL",
            format!("file://{}", fixture.temp.join("published-keys")),
        )
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com");
    for (key, value) in extra {
        command.env(key, value);
    }
    command.output().expect("newgit runs")
}

/// The first command after upgrading: a local one, whose stderr says what
/// the update did.
fn first_command(fixture: &Fixture) -> String {
    let output = fixture.newgit(&fixture.store, &["tracker", "list"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// What `newgit credential get` answers in `dir` for the project's
/// endpoint on `url`'s host.
fn newgit_credential(fixture: &Fixture, dir: &Utf8Path, url: &str) -> String {
    use std::io::Write as _;
    let (protocol, host) = url.split_once("://").expect("a URL");
    let mut child = Command::new(env!("CARGO_BIN_EXE_newgit"))
        .current_dir(dir.as_str())
        .args(["credential", "get"])
        .env("HOME", fixture.temp.join("home").as_str())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("newgit runs");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(format!("protocol={protocol}\nhost={host}\npath=jack/store.git\n\n").as_bytes())
        .expect("write");
    let output = child.wait_with_output().expect("newgit exits");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("password=").map(str::to_owned))
        .unwrap_or_default()
}

/// Every instance on newgit.dev today: its binding's endpoint is
/// `<url>/<project>.git`. The update records the URL and stamps its token
/// and an evicted copy, sending nothing; then it syncs as before, with no
/// registration and its own token.
#[test]
fn a_binding_at_the_remotes_own_endpoint_is_stamped_and_keeps_syncing() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    fixture.ok(&fixture.store, &["spawn", "feature-b"]);
    let workspace_a = workspace_of(&fixture, "feature-a");
    let workspace_b = workspace_of(&fixture, "feature-b");
    let token_a = read_token(&workspace_a);
    let token_b = read_token(&workspace_b);
    fixture.ok(&fixture.store, &["stop", "feature-b", "--evict"]);
    let saved_b = fixture.store.join(".newgit/state/feature-b/evicted");
    from_before_urls(&fixture, "feature-a");
    from_before_urls(&fixture, "feature-b");
    forget_who_minted(&workspace_a.join(".git/newgit"));
    forget_who_minted(&saved_b);
    not_updated_yet(&fixture);

    let before = fixture.remote.requests().len();
    let said = first_command(&fixture);
    assert_eq!(
        fixture.remote.requests().len(),
        before,
        "the update sends nothing: {:?}",
        &fixture.remote.requests()[before..]
    );
    assert!(said.contains("updated `feature-a`, `feature-b`"), "{said}");
    assert!(!said.contains("cleared"), "{said}");
    let url = format!("url = \"{}\"", fixture.remote.url);
    assert!(record(&fixture, "feature-a").contains(&url));
    assert!(record(&fixture, "feature-b").contains(&url));
    assert_eq!(
        token_url(&workspace_a.join(".git/newgit")).as_deref(),
        Some(fixture.remote.url.as_str())
    );
    assert_eq!(
        token_url(&saved_b).as_deref(),
        Some(fixture.remote.url.as_str())
    );
    assert!(done(&fixture).exists());
    assert_eq!(first_command(&fixture), "", "it runs once");

    let asked = fixture.remote.requests().len();
    std::fs::write(workspace_a.join("NOTES.md"), "after\n").expect("write");
    fixture.ok(&workspace_a, &["checkpoint"]);
    fixture.ok(&fixture.store, &["start", "feature-b"]);
    assert_eq!(read_token(&workspace_b), token_b);
    std::fs::write(workspace_b.join("NOTES.md"), "after\n").expect("write");
    fixture.ok(&workspace_b, &["checkpoint"]);
    assert!(
        !registered_since(&fixture.remote, asked),
        "{:?}",
        &fixture.remote.requests()[asked..]
    );
    let sent = tokens_sent(&fixture.remote, asked);
    assert!(sent.contains(&token_a), "{sent:?}");
    assert!(sent.contains(&token_b), "{sent:?}");
    assert_eq!(read_token(&workspace_a), token_a);
    assert_eq!(
        newgit_credential(&fixture, &workspace_a, &fixture.remote.url),
        token_a
    );
}

/// Made behind a proxy (the remote names its endpoint `localhost` for a
/// `127.0.0.1` URL): nothing on this machine says which remote the binding
/// is on. The update clears it and deletes its token, sending nothing, and
/// its next checkpoint registers again asking to `adopt` the instance of
/// its name, which the remote, holding it already, hands back to its owner
/// rather than refusing.
#[test]
fn a_binding_behind_a_proxy_is_cleared_and_takes_its_instance_back() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    {
        let mut state = fixture.remote.state.lock().expect("state");
        state.base = fixture.remote.url.replace("127.0.0.1", "localhost");
        state.token_label = "a_".to_owned();
    }
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let old_token = read_token(&workspace);
    from_before_urls(&fixture, "feature-a");
    forget_who_minted(&workspace.join(".git/newgit"));
    not_updated_yet(&fixture);

    let before = fixture.remote.requests().len();
    let said = first_command(&fixture);
    assert_eq!(fixture.remote.requests().len(), before);
    assert!(
        said.contains("cleared the remote binding of `feature-a` (was http://localhost"),
        "{said}"
    );
    assert!(!workspace.join(".git/newgit/token").exists());
    let bound = record(&fixture, "feature-a");
    let (now, _) = bound
        .split_once("[[moved_off]]")
        .expect("kept as moved off");
    assert!(!now.contains("[remote]"), "{bound}");
    assert!(done(&fixture).exists());

    let asked = fixture.remote.requests().len();
    std::fs::write(workspace.join("NOTES.md"), "after\n").expect("write");
    let checkpoint = fixture.newgit(&workspace, &["checkpoint"]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&checkpoint.stdout),
        String::from_utf8_lossy(&checkpoint.stderr)
    );
    assert!(checkpoint.status.success(), "{said}");
    // Registering the name the remote holds without `adopt` is its 409.
    assert!(registered_since(&fixture.remote, asked), "{said}");
    assert!(!said.contains("409"), "{said}");
    assert!(!tokens_sent(&fixture.remote, before).contains(&old_token));
    let token = read_token(&workspace);
    assert_ne!(token, old_token);
    assert_eq!(
        token_url(&workspace.join(".git/newgit")).as_deref(),
        Some(fixture.remote.url.as_str())
    );
    let bound = record(&fixture, "feature-a");
    assert!(!bound.contains("moved_off"), "{bound}");
    assert!(
        bound.contains(&format!("url = \"{}\"", fixture.remote.url)),
        "{bound}"
    );
}

/// The update could not reach this one (the binding still records no URL,
/// the token names no remote) and the update is recorded as done: at
/// runtime it is on no remote. Its checkpoint, `newgit credential`, and
/// `remote add` send that token nowhere and never stamp it; `remote add`
/// clears the binding, and the instance takes itself back for a new token.
#[test]
fn a_token_that_names_no_remote_is_never_sent_or_stamped() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.remote.state.lock().expect("state").token_label = "a_".to_owned();
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let old_token = read_token(&workspace);
    from_before_urls(&fixture, "feature-a");
    forget_who_minted(&workspace.join(".git/newgit"));
    assert!(done(&fixture).exists());

    let before = fixture.remote.requests().len();
    std::fs::write(workspace.join("NOTES.md"), "edited\n").expect("write");
    let checkpoint = fixture.newgit(&workspace, &["checkpoint"]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&checkpoint.stdout),
        String::from_utf8_lossy(&checkpoint.stderr)
    );
    assert!(said.contains("run `newgit remote add`"), "{said}");
    assert_ne!(
        newgit_credential(&fixture, &workspace, &fixture.remote.url),
        old_token
    );
    assert_eq!(token_url(&workspace.join(".git/newgit")), None);

    fixture.ok(&fixture.store, &["remote", "add"]);
    assert!(!workspace.join(".git/newgit/token").exists());
    std::fs::write(workspace.join("NOTES.md"), "again\n").expect("write");
    fixture.ok(&workspace, &["checkpoint"]);
    assert!(registered_since(&fixture.remote, before));
    assert!(
        !tokens_sent(&fixture.remote, before).contains(&old_token),
        "{:?}",
        &fixture.remote.requests()[before..]
    );
    assert_ne!(read_token(&workspace), old_token);
}

/// Beside a binding that records its URL, a token that names no remote is
/// not stamped by `remote add` either: it goes, and the instance takes
/// itself back for a token scoped to it.
#[test]
fn a_token_that_names_no_remote_beside_a_current_binding_goes() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.remote.state.lock().expect("state").token_label = "a_".to_owned();
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let old_token = read_token(&workspace);
    forget_who_minted(&workspace.join(".git/newgit"));

    assert_eq!(
        newgit_credential(&fixture, &workspace, &fixture.remote.url),
        "",
        "a registered instance with no token of its remote's gets nothing"
    );
    fixture.ok(&fixture.store, &["remote", "add"]);
    assert!(!workspace.join(".git/newgit/token").exists());

    let before = fixture.remote.requests().len();
    std::fs::write(workspace.join("NOTES.md"), "edited\n").expect("write");
    fixture.ok(&workspace, &["checkpoint"]);
    assert!(registered_since(&fixture.remote, before));
    assert!(!tokens_sent(&fixture.remote, before).contains(&old_token));
    assert_ne!(read_token(&workspace), old_token);
}

/// Killed after stamping the token, before the binding was saved: the
/// update is not recorded as done, so the next command finishes it, and
/// the instance syncs with its own token.
#[test]
fn an_interrupted_update_finishes_when_run_again() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let token = read_token(&workspace);
    from_before_urls(&fixture, "feature-a");
    forget_who_minted(&workspace.join(".git/newgit"));
    not_updated_yet(&fixture);

    let killed = newgit_with(
        &fixture,
        &fixture.store,
        &["tracker", "list"],
        &[("NEWGIT_TEST_KILL_AT", "binding-update-stamped")],
    );
    assert!(!killed.status.success());
    assert_eq!(
        token_url(&workspace.join(".git/newgit")).as_deref(),
        Some(fixture.remote.url.as_str())
    );
    assert!(!record(&fixture, "feature-a").contains("url = "));
    assert!(!done(&fixture).exists());

    let said = first_command(&fixture);
    assert!(said.contains("updated `feature-a`"), "{said}");
    assert!(record(&fixture, "feature-a").contains(&format!("url = \"{}\"", fixture.remote.url)));
    assert!(done(&fixture).exists());

    let asked = fixture.remote.requests().len();
    std::fs::write(workspace.join("NOTES.md"), "after\n").expect("write");
    fixture.ok(&workspace, &["checkpoint"]);
    assert!(!registered_since(&fixture.remote, asked));
    assert!(tokens_sent(&fixture.remote, asked).contains(&token));
}
