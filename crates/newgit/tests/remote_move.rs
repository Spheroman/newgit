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
/// agent's Git holds) keeps everything, binding included, and `remote add`
/// says it is not finished. Nothing in between hands either remote's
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
    assert_eq!(read_token(&workspace), old_token);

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
