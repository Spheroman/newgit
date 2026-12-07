// Moving a project between two real `newgit serve`s and back (#494). The
// instance registered on the first is taken back when the project returns:
// serve answers its owner's `adopt` with a fresh token and revokes the
// tokens minted for it before, and refuses anyone else, or the name alone,
// with 409 as it always did.

#![allow(dead_code)]

include!("support/serve.rs");

fn instance_as(server: &Server, token: &str) -> u16 {
    http(
        &server.url,
        "GET",
        "/v1/projects/jack/store/instances/feature-a",
        &[("authorization", &format!("Bearer {token}"))],
        "",
    )
    .0
}

fn token_of(workspace: &Utf8Path) -> String {
    std::fs::read_to_string(workspace.join(".git/newgit/token"))
        .expect("token")
        .trim()
        .to_owned()
}

#[test]
fn a_project_moved_away_and_back_takes_its_instance_back() {
    let (_guard, temp) = tempdir();
    let first = start(&temp.join("a"));
    let second = start(&temp.join("b"));
    let home = temp.join("jack");
    let login_first = login(&first, &home, "jack");
    login(&second, &home, "jack");

    let store = temp.join("store");
    std::fs::create_dir_all(&store).expect("mkdir");
    git(&home, &store, &["init", "-q", "-b", "main"]);
    std::fs::write(store.join("README.md"), "root\n").expect("write");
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
    newgit(&home, &store, &["remote", "add", "--url", &first.url]);
    git(&home, &store, &["commit", "-q", "-am", "link"]);

    newgit(&home, &store, &["spawn", "feature-a"]);
    let workspace = Utf8PathBuf::from(newgit(&home, &store, &["status", "feature-a", "--path"]));
    let on_first = token_of(&workspace);
    assert_eq!(instance_as(&first, &on_first), 200);

    // Away: the instance registers on the second at its next checkpoint.
    newgit(&home, &store, &["remote", "add", "--url", &second.url]);
    std::fs::write(workspace.join("notes.txt"), "away\n").expect("write");
    newgit(&home, &workspace, &["checkpoint"]);
    let on_second = token_of(&workspace);
    assert_eq!(instance_as(&second, &on_second), 200);
    assert_ne!(
        instance_as(&second, &on_first),
        200,
        "the first's token is not the second's"
    );

    // Back: the first still has `feature-a`, registered by jack. Its
    // checkpoint takes that instance back, with a new token, and the one
    // minted for it before stops working.
    newgit(&home, &store, &["remote", "add", "--url", &first.url]);
    std::fs::write(workspace.join("notes.txt"), "back\n").expect("write");
    let checkpoint = run(
        env!("CARGO_BIN_EXE_newgit"),
        &home,
        &workspace,
        &["checkpoint"],
    );
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&checkpoint.stdout),
        String::from_utf8_lossy(&checkpoint.stderr)
    );
    assert!(checkpoint.status.success(), "{said}");
    assert!(!said.contains("already exists"), "{said}");
    let back = token_of(&workspace);
    assert_ne!(back, on_first);
    assert_eq!(instance_as(&first, &back), 200);
    assert_eq!(
        instance_as(&first, &on_first),
        401,
        "the earlier token is revoked"
    );
    let record =
        std::fs::read_to_string(store.join(".newgit/branches/feature-a.toml")).expect("record");
    assert!(
        record.contains(&format!("endpoint = \"{}/jack/store.git\"", first.url)),
        "{record}"
    );

    // The name alone, or the instance as it was not registered, is still
    // refused.
    let authorization = format!("Bearer {login_first}");
    let (status, answer) = http(
        &first.url,
        "POST",
        "/v1/projects/jack/store/instances",
        &[("authorization", &authorization)],
        r#"{"name":"feature-a","base_rev":"0000000000000000000000000000000000000000"}"#,
    );
    assert_eq!(status, 409, "{answer}");
    let (status, answer) = http(
        &first.url,
        "POST",
        "/v1/projects/jack/store/instances",
        &[("authorization", &authorization)],
        r#"{"name":"feature-a","base_rev":"0000000000000000000000000000000000000000","private":true,"adopt":true}"#,
    );
    assert_eq!(status, 409, "{answer}");
}
