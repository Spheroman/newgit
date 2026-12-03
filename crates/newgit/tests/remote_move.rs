//! Moving a linked project to another remote with `newgit remote add --url`
//! (#494): two fake remotes, the project linked to the first, and a login
//! only to the second. The move talks to the second alone, creates the
//! project there when its `<owner>/<name>` is yours, and leaves no Git
//! config of the first behind.
//!
//! The bar for all of it: one remote's credentials are never sent to
//! another, whatever was interrupted and in whatever order things ran.

#![allow(dead_code)]

include!("support/fake_remote.rs");

/// The project linked to the fixture's remote, a second remote beside it,
/// and the saved login swapped to that second one only. The second mints
/// instance tokens of its own, never the first's.
fn second_remote(fixture: &Fixture) -> FakeRemote {
    let repos = fixture.temp.join("artifacts-b");
    std::fs::create_dir_all(&repos).expect("mkdir");
    let other = FakeRemote::start(repos);
    other.state.lock().expect("state").token_label = "b_".to_owned();
    log_in_to(fixture, &[&other.url]);
    other
}

/// `~/.newgit/auth.toml` with a login to each of `urls`, and no other.
fn log_in_to(fixture: &Fixture, urls: &[&str]) {
    let text: String = urls
        .iter()
        .map(|url| {
            format!(
                "[remotes.\"{url}\"]\nlogin = \"jack\"\ntoken = \"{}\"\ntoken_id = \"{LOGIN_TOKEN_ID}\"\n\n",
                fake_token(LOGIN_TOKEN_ID)
            )
        })
        .collect();
    std::fs::write(fixture.temp.join("home/.newgit/auth.toml"), text).expect("write auth");
}

fn git_config(dir: &Utf8Path) -> String {
    git(dir, &["config", "--list", "--local"])
}

/// The instance's binding record, as `newgit` keeps it.
fn record(fixture: &Fixture, slug: &str) -> String {
    std::fs::read_to_string(fixture.store.join(format!(".newgit/branches/{slug}.toml")))
        .expect("record")
}

/// The bearer tokens `remote` was sent, from request `from` on.
fn tokens_sent(remote: &FakeRemote, from: usize) -> Vec<String> {
    remote.requests()[from..]
        .iter()
        .map(|(_, _, token)| token.trim().to_owned())
        .collect()
}

fn registered_on(remote: &FakeRemote) -> bool {
    remote
        .requests()
        .iter()
        .any(|(method, path, _)| method == "POST" && path == "/v1/projects/jack/store/instances")
}

/// What Git itself would hand `url`'s host for the project's endpoint, from
/// `dir`, through whatever credential config `dir` has. Empty when nothing
/// answers.
fn git_fill(fixture: &Fixture, dir: &Utf8Path, url: &str) -> String {
    use std::io::Write as _;
    let (protocol, host) = url.split_once("://").expect("a URL");
    let mut child = Command::new("git")
        .current_dir(dir.as_str())
        .args(["credential", "fill"])
        .env("HOME", fixture.temp.join("home").as_str())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "/usr/bin/false")
        .env("SSH_ASKPASS", "/usr/bin/false")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("git runs");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(format!("protocol={protocol}\nhost={host}\npath=jack/store.git\n\n").as_bytes())
        .expect("write");
    let output = child.wait_with_output().expect("git exits");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("password=").map(str::to_owned))
        .unwrap_or_default()
}

/// What `newgit credential get` answers in `dir` for `url`'s host.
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

fn read_token(workspace: &Utf8Path) -> String {
    std::fs::read_to_string(workspace.join(".git/newgit/token"))
        .expect("token")
        .trim()
        .to_owned()
}

/// After a move, the instance's next checkpoint registers it on `other`,
/// and nothing `other` was ever sent is `old_token`.
fn registers_with_its_own_token(
    fixture: &Fixture,
    workspace: &Utf8Path,
    other: &FakeRemote,
    old_token: &str,
) {
    std::fs::write(workspace.join("NOTES.md"), "moved\n").expect("write");
    fixture.ok(workspace, &["checkpoint"]);
    assert!(registered_on(other), "{:?}", other.requests());
    assert!(
        !tokens_sent(other, 0).iter().any(|sent| sent == old_token),
        "the old remote's token reached the new one: {:?}",
        other.requests()
    );
    let token = read_token(workspace);
    assert_ne!(token, old_token);
    assert_eq!(
        std::fs::read_to_string(workspace.join(".git/newgit/token-url"))
            .expect("token-url")
            .trim(),
        other.url
    );
}

#[test]
fn remote_add_moves_a_linked_project_without_touching_the_old_remote() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let old_token = read_token(&workspace);
    let other = second_remote(&fixture);
    let asked_before = fixture.remote.requests().len();

    // `jack/store` is not on the second remote, and jack is its owner: made.
    let stdout = fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);

    assert_eq!(
        fixture.remote.requests().len(),
        asked_before,
        "nothing was asked of the old remote: {:?}",
        &fixture.remote.requests()[asked_before..]
    );
    assert!(
        stdout.contains(&format!("Created `jack/store` on {}", other.url)),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "moved from `jack/store` on {}",
            fixture.remote.url
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains("left there:"),
        "it says what stayed behind: {stdout}"
    );
    assert!(stdout.contains("feature-a"), "{stdout}");
    let root = other.repo("jack.store.t.root");
    assert!(files_at(&root, "main").contains("README.md"));
    {
        let state = other.state.lock().expect("state");
        assert_eq!(
            state.branches["jack/store"]["main"]["root"],
            git(&root, &["rev-parse", "main"])
        );
    }
    let config =
        std::fs::read_to_string(fixture.store.join(".newgit/config.toml")).expect("config");
    assert!(
        config.contains(&format!("url = \"{}\"", other.url)),
        "{config}"
    );

    // `origin` and Git's credentials are the new remote's, and only its.
    let local = git_config(&fixture.store);
    assert!(
        local.contains(&format!("remote.origin.url={}/jack/store.git", other.url)),
        "{local}"
    );
    assert!(
        local.contains(&format!("credential.{}.helper=", other.url)),
        "{local}"
    );
    assert!(
        !local.contains(&format!("credential.{}.", fixture.remote.url)),
        "the old remote's credential config is gone: {local}"
    );

    // The instance is registered nowhere until its next checkpoint, which
    // registers it on the new remote; the old one still hears nothing.
    assert!(!workspace.join(".git/newgit/token").exists());
    let bound = record(&fixture, "feature-a");
    let (now, moved_off) = bound.split_once("[[moved_off]]").expect("moved_off");
    assert!(!now.contains(&fixture.remote.url), "unbound: {bound}");
    assert!(
        moved_off.contains(&format!("{}/jack/store.git", fixture.remote.url)),
        "where it was is kept, for moving back: {bound}"
    );
    let in_workspace = git_config(&workspace);
    assert!(
        in_workspace.contains(&format!("remote.origin.url={}/jack/store.git", other.url)),
        "{in_workspace}"
    );
    assert!(
        !in_workspace.contains(&format!("credential.{}.", fixture.remote.url)),
        "{in_workspace}"
    );
    registers_with_its_own_token(&fixture, &workspace, &other, &old_token);
    assert_eq!(fixture.remote.requests().len(), asked_before);
    let bound = record(&fixture, "feature-a");
    assert!(
        bound.contains(&format!("endpoint = \"{}/jack/store.git\"", other.url)),
        "{bound}"
    );
}

#[test]
fn remote_add_with_your_own_owner_and_name_creates_it() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let other = second_remote(&fixture);

    let stdout = fixture.ok(
        &fixture.store,
        &[
            "remote",
            "add",
            "--url",
            &other.url,
            "--project",
            "jack/moved",
        ],
    );
    assert!(
        stdout.contains(&format!("Created `jack/moved` on {}", other.url)),
        "{stdout}"
    );
    assert!(other.repo("jack.moved.t.root").exists());
    let config =
        std::fs::read_to_string(fixture.store.join(".newgit/config.toml")).expect("config");
    assert!(config.contains("project = \"jack/moved\""), "{config}");

    // Someone else's that is not there is still refused, saying what would
    // create one of yours.
    let output = fixture.newgit(
        &fixture.store,
        &[
            "remote",
            "add",
            "--url",
            &other.url,
            "--project",
            "ana/elsewhere",
        ],
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("only ana can create it"), "{stderr}");
    assert!(stderr.contains("--project elsewhere"), "{stderr}");
}

#[test]
fn remote_add_on_the_same_remote_keeps_everything_where_it_is() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let token = read_token(&workspace);
    // A token from before newgit recorded who minted it.
    std::fs::remove_file(workspace.join(".git/newgit/token-url")).expect("token-url");

    let stdout = fixture.ok(&fixture.store, &["remote", "add"]);
    assert!(stdout.contains("Linked to `jack/store`"), "{stdout}");
    assert!(!stdout.contains("moved from"), "{stdout}");
    assert!(!stdout.contains("another remote"), "{stdout}");
    assert_eq!(read_token(&workspace), token);
    assert_eq!(
        std::fs::read_to_string(workspace.join(".git/newgit/token-url"))
            .expect("the token now says who minted it")
            .trim(),
        fixture.remote.url
    );
    assert!(record(&fixture, "feature-a").contains(&format!(
        "endpoint = \"{}/jack/store.git\"",
        fixture.remote.url
    )));
    let local = git_config(&fixture.store);
    assert!(
        local.contains(&format!("credential.{}.helper=", fixture.remote.url)),
        "{local}"
    );
}

/// Interrupted right after `[remote]` was written: running `remote add`
/// again sees `[remote]` already naming the new remote, and must still
/// move the instances, judged from their bindings.
#[test]
fn running_remote_add_again_finishes_an_interrupted_move() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let old_token = read_token(&workspace);
    let other = second_remote(&fixture);
    let config = fixture.store.join(".newgit/config.toml");
    let text = std::fs::read_to_string(&config).expect("config");
    std::fs::write(&config, text.replace(&fixture.remote.url, &other.url)).expect("write");

    let stdout = fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);
    assert!(
        stdout.contains("instances registered on another remote: feature-a"),
        "{stdout}"
    );
    assert!(!workspace.join(".git/newgit/token").exists());
    assert_ne!(git_fill(&fixture, &workspace, &other.url), old_token);
    assert!(
        !git_config(&fixture.store).contains(&format!("credential.{}.", fixture.remote.url)),
        "the project root's old helper goes too"
    );
    registers_with_its_own_token(&fixture, &workspace, &other, &old_token);
}

/// `remote delete`, then `remote add` elsewhere: `[remote]` named nothing
/// in between, and the instances still move.
#[test]
fn remote_add_after_remote_delete_moves_the_instances() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let old_token = read_token(&workspace);
    fixture.ok(&fixture.store, &["remote", "delete", "jack/store"]);
    let other = second_remote(&fixture);

    let stdout = fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);
    assert!(
        stdout.contains("instances registered on another remote: feature-a"),
        "{stdout}"
    );
    assert!(!workspace.join(".git/newgit/token").exists());
    registers_with_its_own_token(&fixture, &workspace, &other, &old_token);
}

/// An evicted workspace keeps its token and Git config beside the
/// instance's state, and `start` puts them back: neither may bring the old
/// remote back.
#[test]
fn an_evicted_instance_comes_back_without_the_old_remote() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let old_token = read_token(&workspace);
    fixture.ok(&fixture.store, &["stop", "feature-a", "--evict"]);
    let saved = fixture.store.join(".newgit/state/feature-a/evicted");
    assert!(saved.join("token").exists(), "the eviction kept the token");
    let other = second_remote(&fixture);

    fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);
    assert!(!saved.join("token").exists());
    let saved_config = std::fs::read_to_string(saved.join("config")).expect("saved config");
    assert!(
        !saved_config.contains(&format!("[credential \"{}\"]", fixture.remote.url)),
        "{saved_config}"
    );

    // `start` checkpoints, which registers it here with a token of its own.
    fixture.ok(&fixture.store, &["start", "feature-a"]);
    assert!(registered_on(&other));
    assert_ne!(read_token(&workspace), old_token);
    let in_workspace = git_config(&workspace);
    assert!(
        !in_workspace.contains(&format!("credential.{}.", fixture.remote.url)),
        "{in_workspace}"
    );
    assert_ne!(git_fill(&fixture, &workspace, &other.url), old_token);
    registers_with_its_own_token(&fixture, &workspace, &other, &old_token);
}

/// A workspace whose `.git/config` cannot be changed (a `config.lock` an
/// agent's Git holds) keeps its binding and Git config, but not its token,
/// and `remote add` says it is not finished. Nothing in between hands either remote's
/// credentials to the other; running it again finishes.
#[test]
fn a_locked_workspace_keeps_its_binding_until_remote_add_runs_again() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let old_token = read_token(&workspace);
    let other = second_remote(&fixture);
    std::fs::write(workspace.join(".git/config.lock"), "").expect("lock");

    let output = fixture.newgit(&fixture.store, &["remote", "add", "--url", &other.url]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "run `newgit remote add --url {}` again",
            other.url
        )),
        "{stderr}"
    );
    assert!(
        record(&fixture, "feature-a").contains(&format!("{}/jack/store.git", fixture.remote.url)),
        "still bound where it was"
    );
    // The token went first, before anything that could fail: only the
    // binding, which is what lets the next run finish, is kept.
    assert!(!workspace.join(".git/newgit/token").exists());

    // Git still has the old host's helper here, and newgit answers it
    // nothing: not the new remote's login. The new host never gets the old
    // remote's token either.
    std::fs::remove_file(workspace.join(".git/config.lock")).expect("unlock");
    assert_eq!(git_fill(&fixture, &workspace, &fixture.remote.url), "");
    assert_eq!(
        newgit_credential(&fixture, &workspace, &fixture.remote.url),
        ""
    );
    assert_ne!(
        newgit_credential(&fixture, &workspace, &other.url),
        old_token
    );

    let stdout = fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);
    assert!(stdout.contains("feature-a"), "{stdout}");
    registers_with_its_own_token(&fixture, &workspace, &other, &old_token);
}

/// Moving back registers the instance there again, which takes back the
/// instance it was rather than being refused because the name is taken.
#[test]
fn moving_back_takes_the_same_instance_back() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let first_token = read_token(&workspace);
    let other = second_remote(&fixture);
    fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);
    registers_with_its_own_token(&fixture, &workspace, &other, &first_token);
    let second_token = read_token(&workspace);

    log_in_to(&fixture, &[&fixture.remote.url, &other.url]);
    let asked_before = fixture.remote.requests().len();
    let stdout = fixture.ok(
        &fixture.store,
        &["remote", "add", "--url", &fixture.remote.url],
    );
    assert!(stdout.contains("Linked to `jack/store`"), "{stdout}");
    assert!(stdout.contains("feature-a"), "{stdout}");

    std::fs::write(workspace.join("NOTES.md"), "back\n").expect("write");
    let checkpoint = fixture.newgit(&workspace, &["checkpoint"]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&checkpoint.stdout),
        String::from_utf8_lossy(&checkpoint.stderr)
    );
    assert!(checkpoint.status.success(), "{said}");
    assert!(!said.contains("already exists"), "{said}");
    let bound = record(&fixture, "feature-a");
    assert!(
        bound.contains(&format!(
            "endpoint = \"{}/jack/store.git\"",
            fixture.remote.url
        )),
        "{bound}"
    );
    assert!(
        bound.contains(&format!("{}/jack/store.git", other.url)),
        "the remote it left is kept: {bound}"
    );
    let token = read_token(&workspace);
    assert!(
        !tokens_sent(&fixture.remote, asked_before).contains(&second_token),
        "the second remote's token never reached the first"
    );
    assert_ne!(token, second_token);
}

/// `newgit credential` answers only the host of the remote the project is
/// linked to; a helper someone wrote by hand for the old host stays.
#[test]
fn the_credential_helper_answers_only_the_linked_host() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let old_section = format!("credential.{}", fixture.remote.url);
    git(
        &fixture.store,
        &["config", &format!("{old_section}.username"), "me"],
    );
    git(
        &fixture.store,
        &[
            "config",
            "--add",
            &format!("{old_section}.helper"),
            "!my-tool credential",
        ],
    );
    // Another host's section with only a helper written by hand: not
    // newgit's, so nothing in it goes, however much it looks like newgit's.
    let by_hand = "credential.http://by-hand.test";
    for (key, value) in [("helper", "!my-tool credential"), ("useHttpPath", "true")] {
        git(
            &fixture.store,
            &["config", &format!("{by_hand}.{key}"), value],
        );
    }
    let other = second_remote(&fixture);
    fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);

    let local = git_config(&fixture.store);
    assert!(
        local.contains(&format!("{by_hand}.helper=!my-tool credential"))
            && local.contains(&format!("{by_hand}.usehttppath=true")),
        "{local}"
    );
    assert!(
        local.contains(&format!("{old_section}.username=me")),
        "{local}"
    );
    let helpers: Vec<&str> = local
        .lines()
        .filter(|line| line.starts_with(&format!("{old_section}.")))
        .collect();
    assert_eq!(
        helpers,
        [
            format!("{old_section}.username=me"),
            format!("{old_section}.helper=!my-tool credential")
        ],
        "only newgit's own entries for the old host are gone: {local}"
    );
    assert_eq!(
        newgit_credential(&fixture, &fixture.store, &fixture.remote.url),
        ""
    );
    assert_eq!(
        newgit_credential(&fixture, &fixture.store, &other.url),
        fake_token(LOGIN_TOKEN_ID)
    );
    // The right host over another protocol is not the remote either.
    let https = other.url.replace("http://", "https://");
    assert_eq!(newgit_credential(&fixture, &fixture.store, &https), "");
}

/// Only this repository's own `.git/config` is read and changed: what the
/// user's global config holds (a helper for the old host, even newgit's own
/// for some other host) is not newgit's to judge or remove, and neither
/// stops the move.
#[test]
fn forgetting_the_old_host_reads_only_the_repository_config() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let newgits = git(
        &fixture.store,
        &[
            "config",
            "--local",
            "--get-all",
            &format!("credential.{}.helper", fixture.remote.url),
        ],
    );
    let newgits = newgits.lines().last().expect("newgit's helper").to_owned();
    let global = fixture.temp.join("home/.gitconfig");
    for (key, value) in [
        (format!("credential.{}.helper", fixture.remote.url), "store"),
        (
            "credential.http://elsewhere.test.helper".to_owned(),
            &newgits,
        ),
    ] {
        git(
            &fixture.store,
            &["config", "--file", global.as_str(), "--add", &key, value],
        );
    }
    let before = std::fs::read_to_string(&global).expect("global");
    let other = second_remote(&fixture);
    fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);

    let local = git_config(&fixture.store);
    assert!(
        !local.contains(&format!("credential.{}.", fixture.remote.url)),
        "{local}"
    );
    assert_eq!(std::fs::read_to_string(&global).expect("global"), before);
}

/// Make the workspace's token one from before newgit recorded who minted
/// it: every instance on a machine at upgrade has one like it.
fn forget_who_minted(workspace: &Utf8Path) {
    std::fs::remove_file(workspace.join(".git/newgit/token-url")).expect("token-url");
}

/// `[remote]` changed with no `remote add` here: a teammate's commit, an
/// edit by hand, or a `checkout` of an older config.
fn name_remote_by_hand(fixture: &Fixture, url: &str) {
    let config = fixture.store.join(".newgit/config.toml");
    let text = std::fs::read_to_string(&config).expect("config");
    std::fs::write(&config, text.replace(&fixture.remote.url, url)).expect("write");
}

/// A move cut short after the workspace's `origin` and credential helper
/// were pointed at the new remote, before its token went: still bound to
/// the old remote, with an old token that names no remote. Git asking for
/// the new host's password never gets that token.
#[test]
fn an_interrupted_move_never_hands_an_unstamped_token_to_the_new_remote() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let old_token = read_token(&workspace);
    forget_who_minted(&workspace);
    let other = second_remote(&fixture);
    name_remote_by_hand(&fixture, &other.url);
    let helper = git(
        &workspace,
        &[
            "config",
            "--local",
            "--get-all",
            &format!("credential.{}.helper", fixture.remote.url),
        ],
    );
    let helper = helper.lines().last().expect("newgit's helper").to_owned();
    git(
        &workspace,
        &[
            "config",
            "remote.origin.url",
            &format!("{}/jack/store.git", other.url),
        ],
    );
    git(
        &workspace,
        &[
            "config",
            "--add",
            &format!("credential.{}.helper", other.url),
            &helper,
        ],
    );

    assert_ne!(git_fill(&fixture, &workspace, &other.url), old_token);
    assert_ne!(
        newgit_credential(&fixture, &workspace, &other.url),
        old_token
    );
    assert!(
        !std::fs::read_to_string(workspace.join(".git/newgit/token-url"))
            .is_ok_and(|minted_by| minted_by.trim() == other.url),
        "the old token is never labelled the new remote's"
    );

    // Running `remote add` again finishes the move.
    fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);
    registers_with_its_own_token(&fixture, &workspace, &other, &old_token);
}

/// `[remote]` names another remote with no `remote add` run here: the
/// instance is still registered on the first, its token names no remote,
/// and its next checkpoint sends that token nowhere. It says to move it.
#[test]
fn a_remote_changed_without_remote_add_never_gets_an_unstamped_token() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let old_token = read_token(&workspace);
    forget_who_minted(&workspace);
    let other = second_remote(&fixture);
    name_remote_by_hand(&fixture, &other.url);

    std::fs::write(workspace.join("NOTES.md"), "edited\n").expect("write");
    let checkpoint = fixture.newgit(&workspace, &["checkpoint"]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&checkpoint.stdout),
        String::from_utf8_lossy(&checkpoint.stderr)
    );
    assert!(
        !tokens_sent(&other, 0).contains(&old_token),
        "the first remote's token reached the second: {:?}",
        other.requests()
    );
    assert!(said.contains("run `newgit remote add`"), "{said}");
    assert_ne!(
        newgit_credential(&fixture, &workspace, &other.url),
        old_token
    );

    fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);
    registers_with_its_own_token(&fixture, &workspace, &other, &old_token);
}

/// Registration wrote the token and saving the binding failed: an
/// instance bound nowhere, with a token that names no remote. Moving never
/// labels that token the new remote's; the instance registers there for a
/// token of its own.
#[test]
fn an_unbound_instance_never_has_its_token_labelled_another_remotes() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let old_token = read_token(&workspace);
    forget_who_minted(&workspace);
    let path = fixture.store.join(".newgit/branches/feature-a.toml");
    let text = std::fs::read_to_string(&path).expect("record");
    let start = text.find("[remote]\n").expect("a binding");
    let end = text[start + 1..]
        .find("\n[")
        .map_or(text.len(), |at| start + 2 + at);
    std::fs::write(&path, format!("{}{}", &text[..start], &text[end..])).expect("write");
    assert!(!record(&fixture, "feature-a").contains("endpoint"));
    let other = second_remote(&fixture);

    fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);
    assert!(!workspace.join(".git/newgit/token").exists());
    assert_ne!(
        newgit_credential(&fixture, &workspace, &other.url),
        old_token
    );
    registers_with_its_own_token(&fixture, &workspace, &other, &old_token);
}

/// Evicted while bound to the first remote, with a saved token that names
/// no remote; `[remote]` then names the second, and the move has not run
/// for this instance. `start` does not hand the saved token back labelled
/// the second remote's.
#[test]
fn start_never_labels_a_saved_token_another_remotes() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let old_token = read_token(&workspace);
    forget_who_minted(&workspace);
    fixture.ok(&fixture.store, &["stop", "feature-a", "--evict"]);
    // The eviction's checkpoint stamped it; saved before newgit did, it
    // would name no remote.
    let saved = fixture.store.join(".newgit/state/feature-a/evicted");
    let _ = std::fs::remove_file(saved.join("token-url"));
    assert!(saved.join("token").exists());
    let other = second_remote(&fixture);
    name_remote_by_hand(&fixture, &other.url);

    let output = fixture.newgit(&fixture.store, &["start", "feature-a"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !std::fs::read_to_string(workspace.join(".git/newgit/token-url"))
            .is_ok_and(|minted_by| minted_by.trim() == other.url),
        "the first remote's token came back labelled the second's"
    );
    assert!(!tokens_sent(&other, 0).contains(&old_token));
}

/// A remote that names its endpoints otherwise than its URL (serve behind
/// a TLS proxy without `--url`, or `localhost` for `127.0.0.1`): moving
/// back still takes the same instance back, judged by the URL it was
/// registered under.
#[test]
fn moving_back_behind_a_proxy_takes_the_same_instance_back() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let first_token = read_token(&workspace);
    let other = second_remote(&fixture);
    other.state.lock().expect("state").base = other.url.replace("127.0.0.1", "localhost");
    fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);
    registers_with_its_own_token(&fixture, &workspace, &other, &first_token);
    assert!(record(&fixture, "feature-a").contains("localhost"));

    log_in_to(&fixture, &[&fixture.remote.url, &other.url]);
    fixture.ok(
        &fixture.store,
        &["remote", "add", "--url", &fixture.remote.url],
    );
    fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);
    std::fs::write(workspace.join("NOTES.md"), "back\n").expect("write");
    let checkpoint = fixture.newgit(&workspace, &["checkpoint"]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&checkpoint.stdout),
        String::from_utf8_lossy(&checkpoint.stderr)
    );
    assert!(checkpoint.status.success(), "{said}");
    assert!(!said.contains("already exists"), "{said}");
    let bound = record(&fixture, "feature-a");
    let (now, _) = bound.split_once("[[moved_off]]").unwrap_or((&bound, ""));
    assert!(
        now.contains(&format!("url = \"{}\"", other.url)),
        "registered on the second remote again: {bound}"
    );
}

/// Undoing newgit's credential config for a host removes what newgit
/// wrote and nothing else: an empty helper entry and a `useHttpPath`
/// a person wrote for that host stay.
#[test]
fn forgetting_a_host_keeps_what_a_person_wrote_for_it() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let other = second_remote(&fixture);
    let section = format!("credential.{}", other.url);
    git(
        &fixture.store,
        &["config", &format!("{section}.useHttpPath"), "true"],
    );
    fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);
    for value in ["", "!my-tool credential"] {
        git(
            &fixture.store,
            &["config", "--add", &format!("{section}.helper"), value],
        );
    }

    log_in_to(&fixture, &[&fixture.remote.url, &other.url]);
    fixture.ok(
        &fixture.store,
        &["remote", "add", "--url", &fixture.remote.url],
    );
    let local = git_config(&fixture.store);
    let left: Vec<&str> = local
        .lines()
        .filter(|line| line.starts_with(&format!("{section}.")))
        .collect();
    assert_eq!(
        left,
        [
            format!("{section}.usehttppath=true"),
            format!("{section}.helper="),
            format!("{section}.helper=!my-tool credential"),
        ],
        "{local}"
    );
    // What newgit wrote for the host it is linked to now is all there, and
    // its record of writing `useHttpPath` names only that host.
    assert!(
        local.contains(&format!(
            "newgit.credentialusehttppath={}",
            fixture.remote.url
        )),
        "{local}"
    );
    assert!(
        !local.contains(&format!("newgit.credentialusehttppath={}", other.url)),
        "{local}"
    );
}

/// `newgit` with the fixture's environment and `extra` on top.
fn newgit_with(
    fixture: &Fixture,
    dir: &Utf8Path,
    args: &[&str],
    extra: &[(&str, String)],
) -> Output {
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

/// `git fetch origin` in `dir`, as an agent runs it: Git asks whatever
/// credential config `dir` has (newgit's, with the fixture's login), and
/// never prompts.
fn fetches(fixture: &Fixture, dir: &Utf8Path) {
    let output = Command::new("git")
        .current_dir(dir.as_str())
        .args(["fetch", "-q", "origin"])
        .env("HOME", fixture.temp.join("home").as_str())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "/usr/bin/false")
        .env("SSH_ASKPASS", "/usr/bin/false")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git fetch in {dir} failed: {}\n{}",
        String::from_utf8_lossy(&output.stderr),
        git_config(dir)
    );
}

/// Make `instance`'s binding and token ones from before newgit recorded
/// the remote's URL: every instance on a machine at upgrade has them.
fn from_before_urls(fixture: &Fixture, workspace: &Utf8Path, instance: &str) {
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
    forget_who_minted(workspace);
}

/// Behind a proxy (the remote names its endpoints `localhost` for a
/// `127.0.0.1` URL), Git in a moved workspace gets a password the remote
/// takes: the login before the instance registers, its own token after.
/// Running `remote add` again keeps that.
#[test]
fn behind_a_proxy_git_gets_a_password_and_remote_add_keeps_it() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let other = second_remote(&fixture);
    let named = other.url.replace("127.0.0.1", "localhost");
    {
        let mut state = other.state.lock().expect("state");
        state.base = named.clone();
        state.git_needs_a_token = true;
    }
    fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);
    fetches(&fixture, &workspace);
    fetches(&fixture, &fixture.store);

    std::fs::write(workspace.join("NOTES.md"), "moved\n").expect("write");
    fixture.ok(&workspace, &["checkpoint"]);
    assert!(
        git_config(&workspace).contains(&format!("remote.origin.url={named}/jack/store.git")),
        "{}",
        git_config(&workspace)
    );
    let token = read_token(&workspace);
    assert_eq!(git_fill(&fixture, &workspace, &named), token);
    fetches(&fixture, &workspace);

    fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);
    assert_eq!(git_fill(&fixture, &workspace, &named), token);
    fetches(&fixture, &workspace);
    fetches(&fixture, &fixture.store);
    assert_eq!(git_fill(&fixture, &workspace, &fixture.remote.url), "");
}

/// A binding from before newgit recorded the URL, made behind a proxy (its
/// endpoint is not `<url>/<project>.git`), is still on that remote: the
/// endpoint the remote itself reports says so. `remote add` keeps it and
/// its token, and its checkpoints sync as before.
#[test]
fn a_binding_from_before_urls_behind_a_proxy_stays_where_it_is() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let named = fixture.remote.url.replace("127.0.0.1", "localhost");
    fixture.remote.state.lock().expect("state").base = named.clone();
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let token = read_token(&workspace);
    from_before_urls(&fixture, &workspace, "feature-a");

    fixture.ok(
        &fixture.store,
        &["remote", "add", "--url", &fixture.remote.url],
    );
    let bound = record(&fixture, "feature-a");
    assert!(!bound.contains("moved_off"), "{bound}");
    assert!(
        bound.contains(&format!("endpoint = \"{named}/jack/store.git\"")),
        "{bound}"
    );
    assert_eq!(read_token(&workspace), token);

    let asked = fixture.remote.requests().len();
    std::fs::write(workspace.join("NOTES.md"), "edited\n").expect("write");
    fixture.ok(&workspace, &["checkpoint"]);
    assert!(
        !fixture.remote.requests()[asked..].iter().any(
            |(method, path, _)| method == "POST" && path == "/v1/projects/jack/store/instances"
        ),
        "{:?}",
        &fixture.remote.requests()[asked..]
    );
    assert!(tokens_sent(&fixture.remote, asked).contains(&token));
}

/// Moving away and back with a binding from before newgit recorded the
/// URL, made behind a proxy: the endpoint the remote reports says the
/// instance there is this one, so it is taken back, not refused.
#[test]
fn moving_back_takes_back_an_instance_bound_before_urls_behind_a_proxy() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let named = fixture.remote.url.replace("127.0.0.1", "localhost");
    fixture.remote.state.lock().expect("state").base = named.clone();
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let first_token = read_token(&workspace);
    from_before_urls(&fixture, &workspace, "feature-a");
    let other = second_remote(&fixture);
    fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);
    registers_with_its_own_token(&fixture, &workspace, &other, &first_token);

    log_in_to(&fixture, &[&fixture.remote.url, &other.url]);
    fixture.ok(
        &fixture.store,
        &["remote", "add", "--url", &fixture.remote.url],
    );
    std::fs::write(workspace.join("NOTES.md"), "back\n").expect("write");
    let checkpoint = fixture.newgit(&workspace, &["checkpoint"]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&checkpoint.stdout),
        String::from_utf8_lossy(&checkpoint.stderr)
    );
    assert!(checkpoint.status.success(), "{said}");
    assert!(!said.contains("already exists"), "{said}");
    let bound = record(&fixture, "feature-a");
    let (now, _) = bound.split_once("[[moved_off]]").unwrap_or((&bound, ""));
    assert!(
        now.contains(&format!("endpoint = \"{named}/jack/store.git\"")),
        "{bound}"
    );
}

/// The same, but the remote has since come to name its endpoint
/// otherwise: nothing says the instance there is this one, so it is not
/// taken, and the checkpoint says what to do.
#[test]
fn an_instance_nothing_says_is_this_one_is_not_taken_and_says_what_to_do() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let named = fixture.remote.url.replace("127.0.0.1", "localhost");
    fixture.remote.state.lock().expect("state").base = named;
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let first_token = read_token(&workspace);
    from_before_urls(&fixture, &workspace, "feature-a");
    let other = second_remote(&fixture);
    fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);
    registers_with_its_own_token(&fixture, &workspace, &other, &first_token);

    fixture.remote.state.lock().expect("state").base = "http://renamed.test".to_owned();
    log_in_to(&fixture, &[&fixture.remote.url, &other.url]);
    fixture.ok(
        &fixture.store,
        &["remote", "add", "--url", &fixture.remote.url],
    );
    std::fs::write(workspace.join("NOTES.md"), "back\n").expect("write");
    let checkpoint = fixture.newgit(&workspace, &["checkpoint"]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&checkpoint.stdout),
        String::from_utf8_lossy(&checkpoint.stderr)
    );
    assert!(
        said.contains("nothing here says it is this instance"),
        "{said}"
    );
    assert!(
        said.contains("spawn this work again under another name"),
        "{said}"
    );
}

/// A move cut short (the token went, the binding stayed), then a move
/// back: the instance is bound to the remote it is linked to again, with
/// no token. Git there gets nothing rather than the full login, and the
/// next checkpoint takes the instance back for a token scoped to it.
#[test]
fn moving_back_over_a_move_cut_short_gets_the_instance_its_own_token_again() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    // Each token it mints its own, so taking the instance back is seen.
    fixture.remote.state.lock().expect("state").token_label = "a_".to_owned();
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let old_token = read_token(&workspace);
    let other = second_remote(&fixture);
    std::fs::write(workspace.join(".git/config.lock"), "").expect("lock");
    let output = fixture.newgit(&fixture.store, &["remote", "add", "--url", &other.url]);
    assert!(!output.status.success());
    std::fs::remove_file(workspace.join(".git/config.lock")).expect("unlock");
    assert!(!workspace.join(".git/newgit/token").exists());

    log_in_to(&fixture, &[&fixture.remote.url, &other.url]);
    fixture.ok(
        &fixture.store,
        &["remote", "add", "--url", &fixture.remote.url],
    );
    assert!(!workspace.join(".git/newgit/token").exists());
    assert_eq!(
        newgit_credential(&fixture, &workspace, &fixture.remote.url),
        "",
        "a registered instance with no token is not handed the login"
    );

    let asked = fixture.remote.requests().len();
    std::fs::write(workspace.join("NOTES.md"), "back\n").expect("write");
    fixture.ok(&workspace, &["checkpoint"]);
    assert!(
        fixture.remote.requests()[asked..].iter().any(
            |(method, path, _)| method == "POST" && path == "/v1/projects/jack/store/instances"
        ),
        "{:?}",
        &fixture.remote.requests()[asked..]
    );
    let token = read_token(&workspace);
    assert_ne!(token, old_token);
    assert_ne!(token, fake_token(LOGIN_TOKEN_ID));
    assert_eq!(
        std::fs::read_to_string(workspace.join(".git/newgit/token-url"))
            .expect("token-url")
            .trim(),
        fixture.remote.url
    );
    assert_eq!(
        newgit_credential(&fixture, &workspace, &fixture.remote.url),
        token
    );
}

/// `newgit credential get` for `url`'s host in `workspace`, paused where
/// it reads the workspace's token: `meanwhile` runs there (if it gets
/// there), as a registration on another remote would. What it answered.
fn credential_while(
    fixture: &Fixture,
    workspace: &Utf8Path,
    url: &str,
    meanwhile: impl FnOnce(),
) -> String {
    use std::io::Write as _;
    let pauses = fixture.temp.join("pauses");
    std::fs::create_dir_all(&pauses).expect("mkdir");
    let (protocol, host) = url.split_once("://").expect("a URL");
    let mut child = Command::new(env!("CARGO_BIN_EXE_newgit"))
        .current_dir(workspace.as_str())
        .args(["credential", "get"])
        .env("HOME", fixture.temp.join("home").as_str())
        .env("NEWGIT_TEST_PAUSE_AT", "workspace-token-read")
        .env("NEWGIT_TEST_PAUSE_DIR", pauses.as_str())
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
    let mut meanwhile = Some(meanwhile);
    let started = std::time::Instant::now();
    while started.elapsed().as_secs() < 30 {
        if child.try_wait().expect("wait").is_some() {
            break;
        }
        if pauses.join("workspace-token-read.paused").exists()
            && let Some(meanwhile) = meanwhile.take()
        {
            meanwhile();
            std::fs::write(pauses.join("workspace-token-read.go"), "").expect("go");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let output = child.wait_with_output().expect("newgit exits");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("password=").map(str::to_owned))
        .unwrap_or_default()
}

/// Rewrite `workspace`'s token, who minted it, and its instance's
/// binding, as registering it on `to` (from `from`) does.
fn registered_elsewhere(
    fixture: &Fixture,
    workspace: &Utf8Path,
    from: &str,
    to: &str,
    token: &str,
) {
    std::fs::write(workspace.join(".git/newgit/token-url"), to).expect("token-url");
    std::fs::write(workspace.join(".git/newgit/token"), token).expect("token");
    let path = fixture.store.join(".newgit/branches/feature-a.toml");
    let text = std::fs::read_to_string(&path).expect("record");
    std::fs::write(&path, text.replace(from, to)).expect("record");
}

/// Registration on another remote rewriting the token, who minted it, and
/// the binding while `newgit credential` reads them: a token read before
/// never goes to the remote the registration was for.
#[test]
fn a_token_read_while_registration_elsewhere_rewrites_it_goes_nowhere() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let first_token = read_token(&workspace);
    let other = second_remote(&fixture);
    name_remote_by_hand(&fixture, &other.url);

    let answered = credential_while(&fixture, &workspace, &other.url, || {
        registered_elsewhere(
            &fixture,
            &workspace,
            &fixture.remote.url,
            &other.url,
            "tok_registered_on_b",
        );
    });
    assert_ne!(answered, first_token);
}

/// The other way about: the checks pass, then registration elsewhere
/// rewrites everything before the token is read. The token read then is
/// not the one the checks were about, and goes nowhere.
#[test]
fn a_token_rewritten_after_the_checks_goes_nowhere() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let workspace = workspace_of(&fixture, "feature-a");
    let first_token = read_token(&workspace);
    let other = second_remote(&fixture);
    fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);
    registers_with_its_own_token(&fixture, &workspace, &other, &first_token);

    let answered = credential_while(&fixture, &workspace, &other.url, || {
        registered_elsewhere(
            &fixture,
            &workspace,
            &other.url,
            &fixture.remote.url,
            "tok_registered_on_a",
        );
    });
    assert_ne!(answered, "tok_registered_on_a");
}

/// Taking newgit's helpers out of `.git/config` is all or nothing: a step
/// that fails part way (here Git refuses to write a helper back) leaves
/// the file as it was, so a helper written by hand is never lost.
#[test]
fn a_failed_rewrite_of_the_helpers_loses_nothing_written_by_hand() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let section = format!("credential.{}", fixture.remote.url);
    git(
        &fixture.store,
        &[
            "config",
            "--add",
            &format!("{section}.helper"),
            "!my-tool credential",
        ],
    );
    let lines = |config: &str| -> Vec<String> {
        config
            .lines()
            .filter(|line| line.starts_with(&format!("{section}.")))
            .map(str::to_owned)
            .collect()
    };
    let before = lines(&git_config(&fixture.store));
    let other = second_remote(&fixture);

    let bin = fixture.temp.join("refusing-git");
    std::fs::create_dir_all(&bin).expect("mkdir");
    let real = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .expect("sh runs");
    let real = String::from_utf8_lossy(&real.stdout).trim().to_owned();
    let script = bin.join("git");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = '!my-tool credential' ]; then \
             echo 'refused' >&2; exit 1; fi\ndone\nexec '{real}' \"$@\"\n"
        ),
    )
    .expect("write");
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let path = format!("{bin}:{}", std::env::var("PATH").unwrap_or_default());
    let output = newgit_with(
        &fixture,
        &fixture.store,
        &["remote", "add", "--url", &other.url],
        &[("PATH", path)],
    );
    assert!(!output.status.success());
    assert_eq!(lines(&git_config(&fixture.store)), before);

    fixture.ok(&fixture.store, &["remote", "add", "--url", &other.url]);
    assert_eq!(
        lines(&git_config(&fixture.store)),
        [format!("{section}.helper=!my-tool credential")]
    );
}
