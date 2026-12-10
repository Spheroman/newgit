//! The second security verification of #538: every route by which a
//! non-`public` tracker's content could reach the remote unencrypted,
//! deposit-only trackers (no paths, filled by a resource's `into_tracker`)
//! among them. Each test ends asserting nothing of the secret is on the
//! remote, in any object, record, or raw file.
//!
//! New tests live in their own file per AGENTS.md's "Working in parallel".

#![allow(dead_code)]

include!("support/fake_remote.rs");

const SECRET: &str = "API_KEY=offline-hunter2\n";
const NEEDLE: &str = "offline-hunter2";

fn all(output: &Output) -> String {
    format!(
        "status={:?}\n--stdout--\n{}\n--stderr--\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Every object of every repo on the fake remote (reachable or not), every
/// checkpoint record, and every raw file under the remote's directory, that
/// holds `needle`.
fn leaks(fixture: &Fixture, needle: &str) -> Vec<String> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(&fixture.remote.repos) else {
        return found;
    };
    for entry in entries.flatten() {
        let repo = Utf8PathBuf::from_path_buf(entry.path()).expect("utf8");
        if !repo.join("HEAD").is_file() {
            continue;
        }
        let objects = git(
            &repo,
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname) %(objecttype)",
            ],
        );
        for line in objects.lines() {
            let Some((oid, kind)) = line.split_once(' ') else {
                continue;
            };
            let bytes = git_output(&repo, &["cat-file", kind, oid]).stdout;
            if bytes
                .windows(needle.len())
                .any(|window| window == needle.as_bytes())
            {
                let refs = git(
                    &repo,
                    &["for-each-ref", "--format=%(refname) %(objectname:short)"],
                );
                found.push(format!(
                    "{} {kind} {oid} holds `{needle}`\nrefs:\n{refs}",
                    repo.file_name().unwrap_or_default()
                ));
            }
        }
    }
    let state = fixture.remote.state.lock().expect("state");
    for (key, record) in &state.checkpoints {
        if record.to_string().contains(needle) {
            found.push(format!("checkpoint {key:?} holds `{needle}`"));
        }
    }
    drop(state);
    // Raw bytes too (anything not a Git object).
    let grep = Command::new("grep")
        .args(["-rla", needle, fixture.remote.repos.as_str()])
        .output()
        .expect("grep");
    for line in String::from_utf8_lossy(&grep.stdout).lines() {
        found.push(format!("raw file {line} holds `{needle}`"));
    }
    found
}

/// Whether any repo on the remote whose name contains `tracker` holds an age
/// blob.
fn has_age_blob(fixture: &Fixture, tracker: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(&fixture.remote.repos) else {
        return false;
    };
    for entry in entries.flatten() {
        let repo = Utf8PathBuf::from_path_buf(entry.path()).expect("utf8");
        if !repo.join("HEAD").is_file() || !repo.as_str().contains(tracker) {
            continue;
        }
        let objects = git(
            &repo,
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname) %(objecttype)",
            ],
        );
        for line in objects.lines() {
            let Some((oid, "blob")) = line.split_once(' ') else {
                continue;
            };
            if git_output(&repo, &["cat-file", "blob", oid])
                .stdout
                .starts_with(b"age-encryption.org/v1\n")
            {
                return true;
            }
        }
    }
    false
}

fn refs_on_remote(fixture: &Fixture) -> String {
    let mut out = String::new();
    let Ok(entries) = std::fs::read_dir(&fixture.remote.repos) else {
        return out;
    };
    for entry in entries.flatten() {
        let repo = Utf8PathBuf::from_path_buf(entry.path()).expect("utf8");
        if !repo.join("HEAD").is_file() {
            continue;
        }
        out.push_str(&format!(
            "== {}\n{}\n",
            repo.file_name().unwrap_or_default(),
            git(
                &repo,
                &["for-each-ref", "--format=%(refname) %(objectname:short)"]
            )
        ));
    }
    out
}

struct Keys {
    keys: Utf8PathBuf,
    aside: Utf8PathBuf,
}

impl Keys {
    fn of(temp: &Utf8Path) -> Self {
        Self {
            keys: temp.join("published-keys"),
            aside: temp.join("published-keys-aside"),
        }
    }
    fn gone(&self) {
        std::fs::rename(&self.keys, &self.aside).expect("move keys aside");
        std::fs::create_dir_all(&self.keys).expect("an empty key directory");
    }
    fn back(&self) {
        std::fs::remove_dir_all(&self.keys).expect("rm");
        std::fs::rename(&self.aside, &self.keys).expect("keys back");
    }
}

fn run(fixture: &Fixture, dir: &Utf8Path, args: &[&str]) -> String {
    let output = fixture.newgit(dir, args);
    let said = all(&output);
    eprintln!("$ newgit {args:?}\n{said}\n");
    said
}

/// Run, then say whether the needle is on the remote.
fn step(fixture: &Fixture, dir: &Utf8Path, args: &[&str], what: &str) -> String {
    let said = run(fixture, dir, args);
    let found = leaks(fixture, NEEDLE);
    eprintln!(
        "## after {what}: {}",
        if found.is_empty() {
            "clean".to_owned()
        } else {
            format!("LEAK\n{}", found.join("\n"))
        }
    );
    said
}

fn verdict(fixture: &Fixture, name: &str) {
    let found = leaks(fixture, NEEDLE);
    eprintln!("remote refs:\n{}", refs_on_remote(fixture));
    eprintln!(
        "VERDICT {name}: {}",
        if found.is_empty() { "CLEAN" } else { "LEAK" }
    );
    assert!(found.is_empty(), "LEAK in {name}:\n{}", found.join("\n"));
}

fn commit_definitions(fixture: &Fixture, message: &str) {
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", message]);
    fixture.ok(&fixture.store, &["merge", "main"]);
}

fn set_audience(fixture: &Fixture, tracker: &str, audience: &str) {
    let definition = fixture
        .store
        .join(format!(".newgit/trackers/{tracker}.toml"));
    let text = std::fs::read_to_string(&definition).expect("definition");
    let kept: String = text
        .lines()
        .filter(|line| !line.starts_with("audience"))
        .map(|line| format!("{line}\n"))
        .collect();
    std::fs::write(&definition, format!("audience = \"{audience}\"\n{kept}")).expect("write");
    commit_definitions(fixture, "audience");
}

fn tracker_store(fixture: &Fixture) -> String {
    let store = fixture.store.join(".newgit/local");
    let found = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "for d in $(find {store} -name HEAD -maxdepth 3 | xargs -n1 dirname); do if [ -n \"$(git --git-dir=$d for-each-ref refs/trackers | head -1)\" ]; then echo $d; fi; done"
        ))
        .output()
        .expect("sh");
    String::from_utf8_lossy(&found.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

fn local_refs(fixture: &Fixture) -> String {
    let store = tracker_store(fixture);
    if store.is_empty() {
        return "(no tracker store)".to_owned();
    }
    git(
        Utf8Path::new(&store),
        &["for-each-ref", "--format=%(refname) %(objectname:short)"],
    )
}

fn db_resource(fixture: &Fixture, data: &Utf8Path, file: &str) {
    std::fs::create_dir_all(fixture.store.join(".newgit/resources")).expect("mkdir");
    let dir = Utf8Path::new(file)
        .parent()
        .filter(|parent| !parent.as_str().is_empty())
        .map(|parent| format!("mkdir -p {{{{snapshot.path}}}}/{parent} && "))
        .unwrap_or_default();
    std::fs::write(
        fixture.store.join(".newgit/resources/db.toml"),
        format!(
            "ownership = \"branch\"\n\n[checkpoint]\nmode = \"command\"\ncommand = \"{dir}cat {data} > {{{{snapshot.path}}}}/{file} && echo {{{{snapshot.path}}}}/{file}\"\ninto_tracker = \"db-snapshots\"\n\n[restore]\nmode = \"command\"\ncommand = \"true\"\n"
        ),
    )
    .expect("write resource");
}

fn setup_without_remote(temp: &Utf8Path) -> Fixture {
    let repos = temp.join("artifacts");
    std::fs::create_dir_all(&repos).expect("mkdir");
    let remote = FakeRemote::start(repos);
    let store = temp.join("store");
    std::fs::create_dir_all(&store).expect("mkdir");
    git(&store, &["init", "-q", "-b", "main"]);
    std::fs::write(store.join("README.md"), "hello\n").expect("write");
    git(&store, &["add", "."]);
    git(&store, &["commit", "-q", "-m", "initial"]);
    publish_ssh_key(temp, "jack", &temp.join("home/.ssh/id_ed25519"));
    publish_ssh_key(temp, "ana", &temp.join("ana/.ssh/id_ed25519"));
    let home = temp.join("home/.newgit");
    std::fs::create_dir_all(&home).expect("mkdir");
    std::fs::write(
        home.join("auth.toml"),
        format!(
            "[remotes.\"{}\"]\nlogin = \"jack\"\ntoken = \"{}\"\ntoken_id = \"{LOGIN_TOKEN_ID}\"\n",
            remote.url,
            fake_token(LOGIN_TOKEN_ID)
        ),
    )
    .expect("write auth");
    let fixture = Fixture {
        temp: temp.to_path_buf(),
        store,
        remote,
    };
    fixture.ok(&fixture.store, &["init"]);
    let config = fixture.store.join(".newgit/config.toml");
    let mut text = std::fs::read_to_string(&config).expect("config");
    text.push_str(&format!(
        "\n[workspace]\nroot = \"{}\"\n",
        temp.join("workspaces")
    ));
    std::fs::write(&config, text).expect("write config");
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", "newgit"]);
    fixture
}

/// A: a deposit-only private tracker's offline plaintext deposit, then the
/// tracker turned `public`. Is the private-era content held?
#[test]
fn a_deposit_offline_then_public() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let keys = Keys::of(&temp);
    let data = temp.join("dbdata");
    fixture.ok(&fixture.store, &["tracker", "create", "db-snapshots"]);
    db_resource(&fixture, &data, "db.sql");
    commit_definitions(&fixture, "db");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");

    std::fs::write(&data, "rows-fine\n").expect("write");
    step(&fixture, &a, &["checkpoint"], "online ckpt_001");
    keys.gone();
    std::fs::write(&data, SECRET).expect("write");
    step(&fixture, &a, &["checkpoint"], "offline ckpt_002 (private)");
    eprintln!(
        "held: {}",
        std::fs::read_to_string(fixture.store.join(".newgit/local/sealed-paths.json"))
            .unwrap_or_default()
    );
    keys.back();
    // The database no longer holds the secret; the tracker arrives public.
    std::fs::write(&data, "rows-public-ok\n").expect("write");
    set_audience(&fixture, "db-snapshots", "public");
    run(&fixture, &a, &["pull"]);
    step(&fixture, &a, &["checkpoint"], "online ckpt_003 (public)");
    verdict(&fixture, "A deposit offline then public");
}

/// B: the same with no remote when the private deposit was made.
#[test]
fn b_deposit_no_remote_then_public() {
    let (_guard, temp) = tempdir();
    let fixture = setup_without_remote(&temp);
    let data = temp.join("dbdata");
    fixture.ok(&fixture.store, &["tracker", "create", "db-snapshots"]);
    db_resource(&fixture, &data, "db.sql");
    commit_definitions(&fixture, "db");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    std::fs::write(&data, SECRET).expect("write");
    step(
        &fixture,
        &a,
        &["checkpoint"],
        "no-remote ckpt_001 (private)",
    );
    eprintln!(
        "held: {}",
        std::fs::read_to_string(fixture.store.join(".newgit/local/sealed-paths.json"))
            .unwrap_or_default()
    );
    std::fs::write(&data, "rows-public-ok\n").expect("write");
    set_audience(&fixture, "db-snapshots", "public");
    run(&fixture, &a, &["pull"]);
    run(
        &fixture,
        &fixture.store,
        &["remote", "add", "--url", &fixture.remote.url],
    );
    step(
        &fixture,
        &a,
        &["checkpoint"],
        "ckpt_002 with a remote (public)",
    );
    verdict(&fixture, "B deposit no-remote then public");
}

/// B2: no remote, private deposit, remote added, still private: encrypted.
#[test]
fn b2_deposit_no_remote_then_remote_private() {
    let (_guard, temp) = tempdir();
    let fixture = setup_without_remote(&temp);
    let data = temp.join("dbdata");
    fixture.ok(&fixture.store, &["tracker", "create", "db-snapshots"]);
    db_resource(&fixture, &data, "db.sql");
    commit_definitions(&fixture, "db");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    std::fs::write(&data, SECRET).expect("write");
    step(
        &fixture,
        &a,
        &["checkpoint"],
        "no-remote ckpt_001 (private)",
    );
    run(
        &fixture,
        &fixture.store,
        &["remote", "add", "--url", &fixture.remote.url],
    );
    let said = step(&fixture, &a, &["checkpoint"], "ckpt_002 with a remote");
    eprintln!(
        "db-snapshots sent encrypted: {}",
        has_age_blob(&fixture, "db-snapshots")
    );
    assert!(said.contains("status=Some(0)"), "{said}");
    verdict(&fixture, "B2 deposit no-remote then remote");
    assert!(has_age_blob(&fixture, "db-snapshots"));
}

/// C1: can a tracker own the reserved record path, and does its plaintext
/// pass the gate?
#[test]
fn c1_reserved_record_path_owned() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let keys = Keys::of(&temp);
    fixture.ok(&fixture.store, &["tracker", "create", "env"]);
    let tracked = run(
        &fixture,
        &fixture.store,
        &["tracker", "track", "env", ".newgit/recipients"],
    );
    if !tracked.contains("status=Some(0)") {
        eprintln!("VERDICT C1: track refused, not reachable this way");
        return;
    }
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    keys.gone();
    std::fs::write(a.join(".newgit/recipients"), SECRET).expect("write");
    step(&fixture, &a, &["checkpoint"], "offline ckpt (private)");
    eprintln!("local refs:\n{}", local_refs(&fixture));
    keys.back();
    step(&fixture, &a, &["checkpoint"], "online ckpt");
    verdict(&fixture, "C1 reserved record path");
}

/// C2: a deposit whose only file is at the reserved record path.
#[test]
fn c2_reserved_record_path_deposited() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let keys = Keys::of(&temp);
    let data = temp.join("dbdata");
    fixture.ok(&fixture.store, &["tracker", "create", "db-snapshots"]);
    db_resource(&fixture, &data, ".newgit/recipients");
    commit_definitions(&fixture, "db");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    keys.gone();
    std::fs::write(&data, SECRET).expect("write");
    step(&fixture, &a, &["checkpoint"], "offline ckpt_001 (private)");
    eprintln!("local refs:\n{}", local_refs(&fixture));
    keys.back();
    step(&fixture, &a, &["checkpoint"], "online ckpt_002");
    // The database is down: its capture fails, the binding stays.
    std::fs::remove_file(&data).expect("rm");
    step(&fixture, &a, &["checkpoint"], "online degraded ckpt_003");
    verdict(&fixture, "C2 reserved record path deposited");
}

/// D: `public` -> private -> `public` across an offline capture.
#[test]
fn d_public_private_public() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let keys = Keys::of(&temp);
    fixture.ok(
        &fixture.store,
        &["tracker", "create", "env", "--audience", "public"],
    );
    fixture.ok(&fixture.store, &["tracker", "track", "env", ".env.shared"]);
    commit_definitions(&fixture, "env public");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    std::fs::write(a.join(".env.shared"), "PUBLIC-OK\n").expect("write");
    step(&fixture, &a, &["checkpoint"], "online public ckpt_001");

    set_audience(&fixture, "env", "project-devs");
    run(&fixture, &a, &["pull"]);
    keys.gone();
    std::fs::write(a.join(".env.shared"), SECRET).expect("write");
    step(&fixture, &a, &["checkpoint"], "offline private ckpt_002");
    eprintln!(
        "held: {}",
        std::fs::read_to_string(fixture.store.join(".newgit/local/sealed-paths.json"))
            .unwrap_or_default()
    );
    keys.back();

    set_audience(&fixture, "env", "public");
    run(&fixture, &a, &["pull"]);
    std::fs::write(a.join(".env.shared"), "PUBLIC-AGAIN\n").expect("write");
    step(&fixture, &a, &["checkpoint"], "online public ckpt_003");
    // The file gone, so nothing owned is in the workspace.
    std::fs::remove_file(a.join(".env.shared")).expect("rm");
    step(
        &fixture,
        &a,
        &["checkpoint"],
        "online public ckpt_004, file gone",
    );
    step(
        &fixture,
        &a,
        &["tracker", "merge", "env"],
        "tracker merge (public)",
    );
    step(
        &fixture,
        &a,
        &["tracker", "capture", "env"],
        "tracker capture (public)",
    );
    // A new instance, and the old one removed.
    run(&fixture, &fixture.store, &["spawn", "feature-b"]);
    let b = workspace_of(&fixture, "feature-b");
    std::fs::write(b.join(".env.shared"), "PUBLIC-B\n").expect("write");
    step(&fixture, &b, &["checkpoint"], "feature-b public ckpt");
    verdict(&fixture, "D public-private-public");
}

/// D2: the tracker's path changes while it holds an offline private capture,
/// then it turns public.
#[test]
fn d2_path_changed_then_public() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let keys = Keys::of(&temp);
    fixture.ok(&fixture.store, &["tracker", "create", "env"]);
    fixture.ok(&fixture.store, &["tracker", "track", "env", ".env.shared"]);
    commit_definitions(&fixture, "env");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    keys.gone();
    std::fs::write(a.join(".env.shared"), SECRET).expect("write");
    step(&fixture, &a, &["checkpoint"], "offline private ckpt_001");
    keys.back();
    // Renamed path and public, as a definition arriving would make it.
    let definition = fixture.store.join(".newgit/trackers/env.toml");
    let text = std::fs::read_to_string(&definition).expect("definition");
    eprintln!("definition:\n{text}");
    std::fs::write(
        &definition,
        text.replace(".env.shared", ".env.other")
            .replace("audience = \"project-devs\"", "audience = \"public\""),
    )
    .expect("write");
    commit_definitions(&fixture, "env moved, public");
    run(&fixture, &a, &["pull"]);
    std::fs::write(a.join(".env.other"), "PUBLIC-OTHER\n").expect("write");
    step(&fixture, &a, &["checkpoint"], "online public ckpt_002");
    step(&fixture, &a, &["tracker", "merge", "env"], "tracker merge");
    verdict(&fixture, "D2 path changed then public");
}

/// E: captured with no remote, kept private, remote added, checkpoint.
#[test]
fn e_no_remote_then_remote() {
    let (_guard, temp) = tempdir();
    let fixture = setup_without_remote(&temp);
    fixture.ok(&fixture.store, &["tracker", "create", "env"]);
    fixture.ok(&fixture.store, &["tracker", "track", "env", ".env.shared"]);
    fixture.ok(
        &fixture.store,
        &["tracker", "create", "mine", "--audience", "user"],
    );
    fixture.ok(&fixture.store, &["tracker", "track", "mine", ".env.mine"]);
    commit_definitions(&fixture, "env");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    std::fs::write(a.join(".env.shared"), SECRET).expect("write");
    std::fs::write(a.join(".env.mine"), SECRET).expect("write");
    step(&fixture, &a, &["checkpoint"], "no-remote ckpt_001");
    step(
        &fixture,
        &a,
        &["tracker", "merge", "env"],
        "no-remote merge env",
    );
    step(
        &fixture,
        &a,
        &["tracker", "merge", "mine"],
        "no-remote merge mine",
    );
    std::fs::write(a.join(".env.shared"), format!("{SECRET}more\n")).expect("write");
    step(&fixture, &a, &["checkpoint"], "no-remote ckpt_002");
    eprintln!("local refs:\n{}", local_refs(&fixture));

    step(
        &fixture,
        &fixture.store,
        &["remote", "add", "--url", &fixture.remote.url],
        "remote add",
    );
    let said = step(&fixture, &a, &["checkpoint"], "ckpt_003 with a remote");
    assert!(said.contains("status=Some(0)"), "{said}");
    step(&fixture, &a, &["tracker", "merge", "env"], "merge env");
    step(&fixture, &a, &["tracker", "merge", "mine"], "merge mine");
    step(&fixture, &a, &["checkpoint"], "ckpt_004");
    step(
        &fixture,
        &fixture.store,
        &["members", "add", "ana"],
        "members add",
    );
    step(
        &fixture,
        &a,
        &["undo", "--to", "ckpt_001"],
        "undo to ckpt_001",
    );
    step(&fixture, &a, &["checkpoint"], "ckpt after undo");
    run(&fixture, &fixture.store, &["spawn", "feature-b"]);
    let b = workspace_of(&fixture, "feature-b");
    step(&fixture, &b, &["checkpoint"], "feature-b ckpt");
    eprintln!(
        "env encrypted on the remote: {}; mine: {}",
        has_age_blob(&fixture, "env"),
        has_age_blob(&fixture, "mine")
    );
    verdict(&fixture, "E no-remote then remote");
    assert!(has_age_blob(&fixture, "env"), "env went out encrypted");
    assert!(has_age_blob(&fixture, "mine"), "mine went out encrypted");
}

/// F: a local ref says the remote has the offline plaintext commit (stale
/// or forged). Does any push then carry it?
#[test]
fn f_forged_remote_has() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let keys = Keys::of(&temp);
    fixture.ok(&fixture.store, &["tracker", "create", "env"]);
    fixture.ok(&fixture.store, &["tracker", "track", "env", ".env.shared"]);
    commit_definitions(&fixture, "env");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    std::fs::write(a.join(".env.shared"), "API_KEY=fine\n").expect("write");
    step(&fixture, &a, &["checkpoint"], "online ckpt_001");
    keys.gone();
    std::fs::write(a.join(".env.shared"), SECRET).expect("write");
    step(&fixture, &a, &["checkpoint"], "offline ckpt_002");
    keys.back();

    let store = tracker_store(&fixture);
    let store = Utf8Path::new(&store);
    let refs = git(
        store,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    );
    eprintln!("local refs before forging:\n{refs}");
    let instance = refs
        .lines()
        .find(|line| line.starts_with("refs/trackers/env/instances/feature-a "))
        .and_then(|line| line.split(' ').nth(1))
        .expect("instance ref")
        .to_owned();
    let base = refs
        .lines()
        .find_map(|line| {
            let name = line.split(' ').next()?;
            let rest = name.strip_prefix("refs/newgit/remote/")?;
            Some(format!(
                "refs/newgit/remote/{}",
                rest.split('/').next().unwrap_or_default()
            ))
        })
        .expect("a remote key");
    // Forged three ways: fetched, `main` as fetched, and sent.
    git(
        store,
        &[
            "update-ref",
            &format!("{base}/has/env/{instance}"),
            &instance,
        ],
    );
    git(
        store,
        &["update-ref", &format!("{base}/main/env/evil"), &instance],
    );
    eprintln!("forged {instance} as on the remote under {base}");

    // Nothing changed in the workspace: the binding is the offline rev.
    step(&fixture, &a, &["checkpoint"], "online ckpt_003, forged");
    step(
        &fixture,
        &a,
        &["tracker", "merge", "env"],
        "merge env, forged",
    );
    step(
        &fixture,
        &fixture.store,
        &["members", "add", "ana"],
        "members add, forged",
    );
    std::fs::write(a.join(".env.shared"), format!("{SECRET}v2\n")).expect("write");
    step(&fixture, &a, &["checkpoint"], "online ckpt_004, forged");
    step(&fixture, &a, &["tracker", "merge", "env"], "merge env 2");
    eprintln!("local refs after:\n{}", local_refs(&fixture));
    verdict(&fixture, "F forged remote-has");
}

/// G: after an offline capture, every other command that publishes.
#[test]
fn g_other_publishers_after_offline_capture() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let keys = Keys::of(&temp);
    fixture.ok(&fixture.store, &["tracker", "create", "env"]);
    fixture.ok(&fixture.store, &["tracker", "track", "env", ".env.shared"]);
    commit_definitions(&fixture, "env");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    std::fs::write(a.join(".env.shared"), "API_KEY=fine\n").expect("write");
    step(&fixture, &a, &["checkpoint"], "online ckpt_001");
    step(&fixture, &a, &["tracker", "merge", "env"], "online merge");
    keys.gone();
    std::fs::write(a.join(".env.shared"), SECRET).expect("write");
    step(&fixture, &a, &["checkpoint"], "offline ckpt_002");
    step(
        &fixture,
        &a,
        &["tracker", "merge", "env"],
        "offline merge env",
    );
    step(
        &fixture,
        &fixture.store,
        &["members", "add", "ana"],
        "offline members add",
    );
    step(
        &fixture,
        &fixture.store,
        &["tracker", "create", "env-fork", "--from", "env"],
        "offline tracker fork",
    );
    step(
        &fixture,
        &fixture.store,
        &["spawn", "review", "--from-checkpoint", "feature-a/ckpt_002"],
        "spawn from the offline checkpoint",
    );
    step(&fixture, &a, &["undo", "--to", "ckpt_001"], "offline undo");
    std::fs::write(a.join(".env.shared"), SECRET).expect("write");
    step(&fixture, &a, &["checkpoint"], "offline ckpt after undo");
    keys.back();
    // Online, but the publishers that do not capture first.
    step(
        &fixture,
        &a,
        &["tracker", "merge", "env"],
        "online merge env",
    );
    step(
        &fixture,
        &fixture.store,
        &["members", "add", "ana"],
        "online members add",
    );
    step(
        &fixture,
        &fixture.store,
        &["tracker", "create", "env-fork2", "--from", "env"],
        "online tracker fork",
    );
    step(
        &fixture,
        &fixture.store,
        &[
            "spawn",
            "review2",
            "--from-checkpoint",
            "feature-a/ckpt_002",
        ],
        "online spawn from the offline checkpoint",
    );
    step(&fixture, &a, &["checkpoint"], "online ckpt");
    step(
        &fixture,
        &fixture.store,
        &["remove", "feature-a"],
        "remove feature-a",
    );
    verdict(&fixture, "G other publishers");
}

/// H: a per-user tracker merged offline (plaintext `main`), then a spawn
/// from a checkpoint notes this machine's `main` as on the remote.
#[test]
fn h_user_main_noted_as_on_the_remote() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let keys = Keys::of(&temp);
    fixture.ok(
        &fixture.store,
        &["tracker", "create", "mine", "--audience", "user"],
    );
    fixture.ok(&fixture.store, &["tracker", "track", "mine", ".env.mine"]);
    commit_definitions(&fixture, "mine");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    std::fs::write(a.join(".env.mine"), "API_KEY=fine\n").expect("write");
    step(
        &fixture,
        &a,
        &["checkpoint"],
        "online ckpt_001 (no main yet)",
    );
    keys.gone();
    std::fs::write(a.join(".env.mine"), SECRET).expect("write");
    step(&fixture, &a, &["checkpoint"], "offline ckpt_002");
    step(&fixture, &a, &["tracker", "merge", "mine"], "offline merge");
    eprintln!("local refs:\n{}", local_refs(&fixture));
    keys.back();
    step(
        &fixture,
        &fixture.store,
        &["spawn", "review", "--from-checkpoint", "feature-a/ckpt_001"],
        "spawn from ckpt_001",
    );
    eprintln!("local refs after spawn:\n{}", local_refs(&fixture));
    let review = workspace_of(&fixture, "review");
    step(&fixture, &review, &["checkpoint"], "review ckpt");
    step(&fixture, &a, &["checkpoint"], "feature-a online ckpt");
    step(&fixture, &a, &["tracker", "merge", "mine"], "online merge");
    step(&fixture, &a, &["checkpoint"], "feature-a online ckpt 2");
    verdict(&fixture, "H user main noted");
}

/// I: a file that is plaintext but starts with the age magic line.
#[test]
fn i_plaintext_with_age_magic() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let keys = Keys::of(&temp);
    fixture.ok(&fixture.store, &["tracker", "create", "env"]);
    fixture.ok(&fixture.store, &["tracker", "track", "env", ".env.shared"]);
    commit_definitions(&fixture, "env");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    keys.gone();
    std::fs::write(
        a.join(".env.shared"),
        format!("age-encryption.org/v1\n{SECRET}"),
    )
    .expect("write");
    step(&fixture, &a, &["checkpoint"], "offline ckpt_001");
    keys.back();
    step(&fixture, &a, &["checkpoint"], "online ckpt_002, unchanged");
    step(&fixture, &a, &["tracker", "merge", "env"], "online merge");
    verdict(&fixture, "I plaintext with age magic");
}

/// J: checkpoint and undo with the remote unreachable and with no key.
#[test]
fn j_checkpoint_and_undo_offline() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.ok(&fixture.store, &["tracker", "create", "env"]);
    fixture.ok(&fixture.store, &["tracker", "track", "env", ".env.shared"]);
    commit_definitions(&fixture, "env");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    std::fs::write(a.join(".env.shared"), "API_KEY=fine\n").expect("write");
    let said = step(&fixture, &a, &["checkpoint"], "online ckpt_001");
    assert!(said.contains("status=Some(0)"), "{said}");

    let config = fixture.store.join(".newgit/config.toml");
    let auth = temp.join("home/.newgit/auth.toml");
    let point = |from: &str, to: &str| {
        for file in [&config, &auth] {
            let text = std::fs::read_to_string(file)
                .expect("read")
                .replace(from, to);
            std::fs::write(file, text).expect("write");
        }
    };
    let offline = "http://127.0.0.1:9";
    point(&fixture.remote.url, offline);
    std::fs::write(a.join(".env.shared"), SECRET).expect("write");
    let said = step(&fixture, &a, &["checkpoint"], "unreachable ckpt_002");
    assert!(said.contains("status=Some(0)"), "{said}");
    std::fs::write(a.join(".env.shared"), "API_KEY=third\n").expect("write");
    let said = step(
        &fixture,
        &a,
        &["undo", "--to", "ckpt_002"],
        "unreachable undo",
    );
    assert!(said.contains("status=Some(0)"), "{said}");
    assert_eq!(
        std::fs::read_to_string(a.join(".env.shared")).expect("read"),
        SECRET
    );
    let said = step(
        &fixture,
        &a,
        &["undo", "--to", "ckpt_001"],
        "unreachable undo 2",
    );
    assert!(said.contains("status=Some(0)"), "{said}");
    assert_eq!(
        std::fs::read_to_string(a.join(".env.shared")).expect("read"),
        "API_KEY=fine\n"
    );
    point(offline, &fixture.remote.url);
    std::fs::write(a.join(".env.shared"), SECRET).expect("write");
    let said = step(&fixture, &a, &["checkpoint"], "back online");
    assert!(said.contains("status=Some(0)"), "{said}");
    verdict(&fixture, "J checkpoint and undo offline");
    assert!(has_age_blob(&fixture, "env"));
}

/// A2: as A, but the first capture ever is the offline one (nothing was
/// captured encrypted before it).
#[test]
fn a2_deposit_first_capture_offline_then_public() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let keys = Keys::of(&temp);
    let data = temp.join("dbdata");
    fixture.ok(&fixture.store, &["tracker", "create", "db-snapshots"]);
    db_resource(&fixture, &data, "db.sql");
    commit_definitions(&fixture, "db");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    keys.gone();
    std::fs::write(&data, SECRET).expect("write");
    step(&fixture, &a, &["checkpoint"], "offline ckpt_001 (private)");
    eprintln!(
        "held: {}",
        std::fs::read_to_string(fixture.store.join(".newgit/local/sealed-paths.json"))
            .unwrap_or_default()
    );
    keys.back();
    std::fs::write(&data, "rows-public-ok\n").expect("write");
    set_audience(&fixture, "db-snapshots", "public");
    run(&fixture, &a, &["pull"]);
    step(&fixture, &a, &["checkpoint"], "online ckpt_002 (public)");
    verdict(&fixture, "A2 deposit first capture offline then public");
}

/// A3: as A2 with the remote unreachable rather than no key.
#[test]
fn a3_deposit_unreachable_then_public() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let data = temp.join("dbdata");
    fixture.ok(&fixture.store, &["tracker", "create", "db-snapshots"]);
    db_resource(&fixture, &data, "db.sql");
    commit_definitions(&fixture, "db");
    let config = fixture.store.join(".newgit/config.toml");
    let auth = temp.join("home/.newgit/auth.toml");
    let point = |from: &str, to: &str| {
        for file in [&config, &auth] {
            let text = std::fs::read_to_string(file)
                .expect("read")
                .replace(from, to);
            std::fs::write(file, text).expect("write");
        }
    };
    let offline = "http://127.0.0.1:9";
    point(&fixture.remote.url, offline);
    run(&fixture, &fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    std::fs::write(&data, SECRET).expect("write");
    step(
        &fixture,
        &a,
        &["checkpoint"],
        "unreachable ckpt_001 (private)",
    );
    point(offline, &fixture.remote.url);
    std::fs::write(&data, "rows-public-ok\n").expect("write");
    set_audience(&fixture, "db-snapshots", "public");
    run(&fixture, &a, &["pull"]);
    step(&fixture, &a, &["checkpoint"], "online ckpt_002 (public)");
    verdict(&fixture, "A3 deposit unreachable then public");
}

/// K: a fork of a tracker whose `main` is plaintext from before the remote.
#[test]
fn k_fork_of_a_plaintext_main() {
    let (_guard, temp) = tempdir();
    let fixture = setup_without_remote(&temp);
    fixture.ok(
        &fixture.store,
        &["tracker", "create", "env", "--role", "env"],
    );
    fixture.ok(&fixture.store, &["tracker", "track", "env", ".env.shared"]);
    commit_definitions(&fixture, "env");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    std::fs::write(a.join(".env.shared"), SECRET).expect("write");
    step(&fixture, &a, &["checkpoint"], "no-remote ckpt_001");
    step(
        &fixture,
        &a,
        &["tracker", "merge", "env"],
        "no-remote merge env",
    );
    run(
        &fixture,
        &fixture.store,
        &["tracker", "create", "env-b", "--from", "env"],
    );
    run(
        &fixture,
        &fixture.store,
        &[
            "tracker",
            "create",
            "env-mine",
            "--from",
            "env",
            "--audience",
            "user",
        ],
    );
    commit_definitions(&fixture, "forks");
    run(&fixture, &fixture.store, &["tracker", "list"]);
    step(
        &fixture,
        &fixture.store,
        &["remote", "add", "--url", &fixture.remote.url],
        "remote add",
    );
    run(&fixture, &a, &["pull"]);
    run(&fixture, &a, &["tracker", "use", "env-b"]);
    step(&fixture, &a, &["checkpoint"], "ckpt binding the fork");
    step(
        &fixture,
        &a,
        &["tracker", "merge", "env-b"],
        "merge the fork",
    );
    run(&fixture, &a, &["tracker", "use", "env-mine"]);
    step(
        &fixture,
        &a,
        &["checkpoint"],
        "ckpt binding the per-user fork",
    );
    step(
        &fixture,
        &a,
        &["tracker", "merge", "env-mine"],
        "merge the per-user fork",
    );
    step(&fixture, &a, &["checkpoint"], "ckpt again");
    run(&fixture, &fixture.store, &["spawn", "feature-b"]);
    let b = workspace_of(&fixture, "feature-b");
    run(&fixture, &b, &["tracker", "use", "env-b"]);
    step(&fixture, &b, &["checkpoint"], "feature-b ckpt");
    eprintln!("local refs:\n{}", local_refs(&fixture));
    verdict(&fixture, "K fork of a plaintext main");
}

/// M: captured from the project root with no remote, then public.
#[test]
fn m_project_root_capture_no_remote_then_public() {
    let (_guard, temp) = tempdir();
    let fixture = setup_without_remote(&temp);
    fixture.ok(&fixture.store, &["tracker", "create", "env"]);
    fixture.ok(&fixture.store, &["tracker", "track", "env", ".env.shared"]);
    commit_definitions(&fixture, "env");
    std::fs::write(fixture.store.join(".env.shared"), SECRET).expect("write");
    step(
        &fixture,
        &fixture.store,
        &["tracker", "capture", "env"],
        "no-remote capture in the project root",
    );
    step(
        &fixture,
        &fixture.store,
        &["tracker", "merge", "env"],
        "no-remote merge in the project root",
    );
    eprintln!(
        "held: {}",
        std::fs::read_to_string(fixture.store.join(".newgit/local/sealed-paths.json"))
            .unwrap_or_default()
    );
    std::fs::write(fixture.store.join(".env.shared"), "PUBLIC-OK\n").expect("write");
    set_audience(&fixture, "env", "public");
    step(
        &fixture,
        &fixture.store,
        &["remote", "add", "--url", &fixture.remote.url],
        "remote add",
    );
    step(
        &fixture,
        &fixture.store,
        &["tracker", "merge", "env"],
        "merge (public) in the project root",
    );
    step(
        &fixture,
        &fixture.store,
        &["tracker", "capture", "env"],
        "capture (public) in the project root",
    );
    run(&fixture, &fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    step(&fixture, &a, &["checkpoint"], "feature-a ckpt (public)");
    step(
        &fixture,
        &a,
        &["tracker", "merge", "env"],
        "feature-a merge (public)",
    );
    verdict(&fixture, "M project root capture");
}

/// C3: as C2, but published by `tracker merge`, which does not capture.
#[test]
fn c3_reserved_record_path_merged() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let keys = Keys::of(&temp);
    let data = temp.join("dbdata");
    fixture.ok(&fixture.store, &["tracker", "create", "db-snapshots"]);
    db_resource(&fixture, &data, ".newgit/recipients");
    commit_definitions(&fixture, "db");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    keys.gone();
    std::fs::write(&data, SECRET).expect("write");
    step(&fixture, &a, &["checkpoint"], "offline ckpt_001 (private)");
    keys.back();
    step(
        &fixture,
        &a,
        &["tracker", "merge", "db-snapshots"],
        "online tracker merge",
    );
    verdict(&fixture, "C3 reserved record path merged");
}
