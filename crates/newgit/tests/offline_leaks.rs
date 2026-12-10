//! A non-`public` tracker's content never reaches the remote unencrypted,
//! whatever path gets it there: captured offline in plaintext, then sent
//! through a ref the checkpoint did not capture (a dropped tracker, a
//! deposit-only one whose checkpoint was degraded), or after its
//! definition turned `public` (#538's security verification).
//!
//! New tests live in their own file per AGENTS.md's "Working in parallel".

#![allow(dead_code)]

include!("support/fake_remote.rs");

const OK1: &str = "API_KEY=online-first\n";
const SECRET: &str = "API_KEY=offline-hunter2\n";
const SECRET2: &str = "API_KEY=offline-hunter3\n";
const NEEDLES: &[&str] = &["offline-hunter2", "offline-hunter3", "online-first"];

fn all(output: &Output) -> String {
    format!(
        "status={:?}\n--stdout--\n{}\n--stderr--\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Every object of every type in every repo on the fake remote (reachable
/// or not), and every checkpoint record, that holds any needle.
fn leaks(fixture: &Fixture, needles: &[&str]) -> Vec<String> {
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
            for needle in needles {
                if bytes
                    .windows(needle.len())
                    .any(|window| window == needle.as_bytes())
                {
                    let refs = git(
                        &repo,
                        &["for-each-ref", "--format=%(refname) %(objectname)"],
                    );
                    found.push(format!(
                        "{} {kind} {oid} holds `{needle}`\nrefs:\n{refs}",
                        repo.file_name().unwrap_or_default()
                    ));
                }
            }
        }
    }
    let state = fixture.remote.state.lock().expect("state");
    for (key, record) in &state.checkpoints {
        let text = record.to_string();
        for needle in needles {
            if text.contains(needle) {
                found.push(format!("checkpoint {key:?} holds `{needle}`"));
            }
        }
    }
    found
}

fn assert_clean(fixture: &Fixture, step: &str, said: &str) {
    let found = leaks(fixture, NEEDLES);
    assert!(
        found.is_empty(),
        "PLAINTEXT ON THE REMOTE after {step}:\n{}\n\nlast output:\n{said}",
        found.join("\n")
    );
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

/// `env` (`project-devs`, outside Git) owning `.env.shared`.
fn with_env(fixture: &Fixture) {
    fixture.ok(&fixture.store, &["tracker", "create", "env"]);
    fixture.ok(&fixture.store, &["tracker", "track", "env", ".env.shared"]);
}

fn run(fixture: &Fixture, dir: &Utf8Path, args: &[&str]) -> String {
    let output = fixture.newgit(dir, args);
    let said = all(&output);
    eprintln!("$ newgit {args:?}\n{said}\n");
    said
}

fn local_tracker_refs(fixture: &Fixture) -> String {
    let store = fixture.store.join(".newgit/local");
    let found = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "for d in $(find {store} -name HEAD -maxdepth 3 | xargs -n1 dirname); do echo \"== $d\"; git --git-dir=$d for-each-ref --format='%(refname) %(objectname:short)' refs/trackers; done"
        ))
        .output()
        .expect("sh");
    String::from_utf8_lossy(&found.stdout).into_owned()
}

fn env_rev(said: &str) -> String {
    said.lines()
        .find_map(|line| line.trim().strip_prefix("tracker:  env @ "))
        .expect("env rev")
        .trim()
        .to_owned()
}

fn step(fixture: &Fixture, dir: &Utf8Path, args: &[&str], what: &str) -> String {
    let said = run(fixture, dir, args);
    assert_clean(fixture, what, &said);
    said
}

/// `git` as the fixture's user: the push hook runs newgit, which must see
/// the fixture's HOME and key directory, never the real ones.
fn fixture_git(fixture: &Fixture, dir: &Utf8Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(dir.as_str())
        .args(args)
        .env("HOME", fixture.temp.join("home").as_str())
        .env(
            "NEWGIT_KEYS_URL",
            format!("file://{}", fixture.temp.join("published-keys")),
        )
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("git runs")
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
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", "audience"]);
    fixture.ok(&fixture.store, &["merge", "main"]);
}

/// Offline capture, drop, `tracker checkout --rev <the online rev>` while
/// dropped, then sync.
#[test]
fn t1c_dropped_offline_then_checkout_older_rev_then_sync() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let keys = Keys::of(&temp);
    with_env(&fixture);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let ws = workspace_of(&fixture, "feature-a");

    std::fs::write(ws.join(".env.shared"), "API_KEY=fine\n").expect("write");
    let said = run(&fixture, &ws, &["checkpoint"]);
    let online = env_rev(&said);
    assert_clean(&fixture, "online ckpt_001", &said);

    keys.gone();
    std::fs::write(ws.join(".env.shared"), SECRET).expect("write");
    let said = run(&fixture, &ws, &["checkpoint"]);
    assert_clean(&fixture, "offline ckpt_002", &said);
    let said = run(
        &fixture,
        &fixture.store,
        &["tracker", "drop", "env", "feature-a"],
    );
    assert_clean(&fixture, "drop offline", &said);
    let said = run(
        &fixture,
        &ws,
        &["tracker", "checkout", "env", "--rev", &online],
    );
    assert_clean(&fixture, "checkout older rev", &said);
    eprintln!(
        "local refs after checkout:\n{}",
        local_tracker_refs(&fixture)
    );

    keys.back();
    let said = run(&fixture, &ws, &["checkpoint"]);
    eprintln!("remote refs:\n{}", refs_on_remote(&fixture));
    assert_clean(&fixture, "online checkpoint with env dropped", &said);
}

#[test]
fn t8a_captured_offline_then_turned_public_is_it_held_back() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let keys = Keys::of(&temp);
    with_env(&fixture);
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", "env"]);
    fixture.ok(&fixture.store, &["merge", "main"]);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    keys.gone();
    std::fs::write(a.join(".env.shared"), SECRET).expect("write");
    step(&fixture, &a, &["checkpoint"], "offline ckpt (project-devs)");
    keys.back();
    // The definition arrives saying `public`, as `merge main` and `pull` bring it.
    set_audience(&fixture, "env", "public");
    let _ = run(&fixture, &a, &["pull"]);
    let said = run(&fixture, &a, &["checkpoint"]);
    let found = leaks(&fixture, &["offline-hunter2"]);
    eprintln!("remote refs:\n{}", refs_on_remote(&fixture));
    assert!(
        found.is_empty(),
        "content captured while the tracker said project-devs went out in plaintext, with no \
         `allow-plaintext`:\n{}\n{said}",
        found.join("\n")
    );
}

#[test]
fn t1d_deposit_tracker_degraded_checkpoint_after_undo() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let keys = Keys::of(&temp);
    let data = temp.join("dbdata");
    let fail = temp.join("restore-fails");
    fixture.ok(&fixture.store, &["tracker", "create", "db-snapshots"]);
    std::fs::create_dir_all(fixture.store.join(".newgit/resources")).expect("mkdir");
    std::fs::write(
        fixture.store.join(".newgit/resources/db.toml"),
        format!(
            "ownership = \"branch\"\n\n[checkpoint]\nmode = \"command\"\ncommand = \"cat {data} > {{{{snapshot.path}}}}/db.sql && echo {{{{snapshot.path}}}}/db.sql\"\ninto_tracker = \"db-snapshots\"\n\n[restore]\nmode = \"command\"\ncommand = \"test ! -e {fail} && cp {{{{state_ref}}}} {}\"\n",
            temp.join("restored.sql")
        ),
    )
    .expect("write resource");
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", "db"]);
    fixture.ok(&fixture.store, &["merge", "main"]);
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");

    std::fs::write(&data, "rows-fine\n").expect("write");
    step(&fixture, &a, &["checkpoint"], "online ckpt_001");
    keys.gone();
    std::fs::write(&data, SECRET).expect("write");
    step(&fixture, &a, &["checkpoint"], "offline ckpt_002");
    // The restore fails, so the resource is left failed; then the database
    // is down, so its capture fails too and the checkpoint is degraded.
    std::fs::write(&fail, "").expect("write");
    let said = run(&fixture, &a, &["undo", "--to", "ckpt_001"]);
    assert_clean(&fixture, "undo", &said);
    eprintln!("local refs after undo:\n{}", local_tracker_refs(&fixture));
    std::fs::remove_file(&data).expect("rm");
    keys.back();
    let said = run(&fixture, &a, &["checkpoint"]);
    eprintln!("remote refs:\n{}", refs_on_remote(&fixture));
    assert_clean(&fixture, "ONLINE degraded checkpoint", &said);
}
