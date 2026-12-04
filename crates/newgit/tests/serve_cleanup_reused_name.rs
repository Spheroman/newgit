// `cleanup_reused_name.rs` against a real `newgit serve`: an instance whose
// workspace was deleted by hand, finished by `cleanup`, leaves its name free
// on the remote too. Spawned again, it registers (no 409 "already exists")
// and its checkpoint reaches the remote.

#![allow(dead_code)]

include!("support/serve.rs");

#[test]
fn a_name_cleanup_freed_registers_again_on_serve() {
    let (_guard, temp) = tempdir();
    let server = start(&temp);
    let home = temp.join("jack");
    login(&server, &home, "jack");

    let store = temp.join("store");
    std::fs::create_dir_all(&store).expect("mkdir");
    git(&home, &store, &["init", "-q", "-b", "main"]);
    std::fs::write(store.join("README.md"), "hello\n").expect("write");
    git(&home, &store, &["add", "."]);
    git(&home, &store, &["commit", "-q", "-m", "initial"]);
    newgit(&home, &store, &["init"]);
    let config = store.join(".newgit/config.toml");
    let mut text = std::fs::read_to_string(&config).expect("config");
    text.push_str(&format!(
        "\n[workspace]\nroot = \"{}\"\n",
        temp.join("workspaces")
    ));
    std::fs::write(&config, text).expect("write config");
    git(&home, &store, &["add", "-A"]);
    git(&home, &store, &["commit", "-q", "-m", "newgit"]);
    newgit(&home, &store, &["remote", "add", "--url", &server.url]);
    git(&home, &store, &["commit", "-q", "-am", "link"]);

    newgit(&home, &store, &["spawn", "feature-a"]);
    let workspace = temp.join("workspaces/feature-a");
    std::fs::write(workspace.join("first.txt"), "first life\n").expect("write");
    newgit(&home, &workspace, &["checkpoint"]);
    std::fs::remove_dir_all(&workspace).expect("rm -rf");

    newgit(&home, &store, &["cleanup"]);

    let spawn = run(
        env!("CARGO_BIN_EXE_newgit"),
        &home,
        &store,
        &["spawn", "feature-a"],
    );
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&spawn.stdout),
        String::from_utf8_lossy(&spawn.stderr)
    );
    assert!(
        spawn.status.success() && !said.contains("already exists"),
        "the freed name did not register again:\n{said}"
    );
    std::fs::write(workspace.join("second.txt"), "second life\n").expect("write");
    let checkpoint = run(
        env!("CARGO_BIN_EXE_newgit"),
        &home,
        &workspace,
        &["checkpoint"],
    );
    let stderr = String::from_utf8_lossy(&checkpoint.stderr);
    assert!(
        checkpoint.status.success() && !stderr.contains("not on the remote"),
        "the freed name's first checkpoint did not reach the remote:\n{stderr}"
    );
}
