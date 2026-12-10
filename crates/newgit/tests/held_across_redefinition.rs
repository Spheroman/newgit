//! What a tracker's files are held as follows what the tracker was when
//! they were held, not what its definition says now: a deposit-only
//! tracker's files are held under it (`.newgit/deposits/<tracker>/<file>`),
//! and a definition that then gives it workspace paths and turns it
//! `public` in one change still meets them held (#538's third verification).
//!
//! New tests live in their own file per AGENTS.md's "Working in parallel".

#![allow(dead_code)]

include!("support/fake_remote.rs");

const SECRET: &str = "API_KEY=deposit-held\n";

fn all(output: &Output) -> String {
    format!(
        "status={:?}\n--stdout--\n{}\n--stderr--\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn commit_definitions(fixture: &Fixture, message: &str) {
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", message]);
    fixture.ok(&fixture.store, &["merge", "main"]);
}

/// Whether any repo on the fake remote holds `needle`, in any object.
fn on_remote(fixture: &Fixture, needle: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(&fixture.remote.repos) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let repo = Utf8PathBuf::from_path_buf(entry.path()).expect("utf8");
        repo.join("HEAD").is_file()
            && git(
                &repo,
                &[
                    "cat-file",
                    "--batch-all-objects",
                    "--batch-check=%(objectname) %(objecttype)",
                ],
            )
            .lines()
            .filter_map(|line| line.split_once(' '))
            .any(|(oid, kind)| {
                String::from_utf8_lossy(&git_output(&repo, &["cat-file", kind, oid]).stdout)
                    .contains(needle)
            })
    })
}

#[test]
fn a_deposit_only_tracker_given_paths_and_made_public_meets_its_files_held() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    let data = temp.join("dbdata");

    // 1. Deposit-only, private: its dump captured encrypted, held under it.
    fixture.ok(&fixture.store, &["tracker", "create", "db-snapshots"]);
    let resource = fixture.store.join(".newgit/resources/db.toml");
    std::fs::create_dir_all(resource.parent().expect("parent")).expect("mkdir");
    std::fs::write(
        &resource,
        format!(
            "ownership = \"branch\"\n\n[checkpoint]\nmode = \"command\"\ncommand = \"cat {data} > {{{{snapshot.path}}}}/db.sql && echo {{{{snapshot.path}}}}/db.sql\"\ninto_tracker = \"db-snapshots\"\n\n[restore]\nmode = \"command\"\ncommand = \"true\"\n"
        ),
    )
    .expect("write resource");
    commit_definitions(&fixture, "db");
    fixture.ok(&fixture.store, &["spawn", "feature-a"]);
    let a = workspace_of(&fixture, "feature-a");
    std::fs::write(&data, SECRET).expect("write");
    let first = fixture.newgit(&a, &["checkpoint"]);
    assert!(first.status.success(), "{}", all(&first));
    let held = std::fs::read_to_string(fixture.store.join(".newgit/local/sealed-paths.json"))
        .expect("held");
    assert!(
        held.contains(".newgit/deposits/db-snapshots/db.sql"),
        "{held}"
    );

    // 2. One change: it owns `db.sql` in the workspace now, and is public.
    //    (Its resource goes with it: a tracker that owns paths is not
    //    deposited into.)
    std::fs::remove_file(&resource).expect("rm resource");
    let definition = fixture.store.join(".newgit/trackers/db-snapshots.toml");
    let text = std::fs::read_to_string(&definition).expect("definition");
    let kept: String = text
        .lines()
        .filter(|line| !line.starts_with("audience") && !line.starts_with("paths"))
        .map(|line| format!("{line}\n"))
        .collect();
    std::fs::write(
        &definition,
        format!("audience = \"public\"\npaths = [\"db.sql\"]\n{kept}"),
    )
    .expect("write definition");
    commit_definitions(&fixture, "db-snapshots owns db.sql, public");
    let _ = fixture.newgit(&a, &["pull"]);
    std::fs::write(a.join("db.sql"), SECRET).expect("write");

    // 3. Refused until released, by what it is held as; nothing goes.
    let refused = fixture.newgit(&a, &["checkpoint"]);
    let said = all(&refused);
    assert!(!refused.status.success(), "{said}");
    assert!(
        said.contains("allow-plaintext .newgit/deposits/db-snapshots/db.sql"),
        "{said}"
    );
    assert!(!on_remote(&fixture, "deposit-held"), "{said}");

    fixture.ok(
        &a,
        &[
            "tracker",
            "allow-plaintext",
            ".newgit/deposits/db-snapshots/db.sql",
        ],
    );
    let released = fixture.newgit(&a, &["checkpoint"]);
    assert!(released.status.success(), "{}", all(&released));
    assert!(on_remote(&fixture, "deposit-held"));
}
