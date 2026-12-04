// The one-time update of binding records (#494) against a real `newgit
// serve`. A binding from before newgit recorded the remote's URL, at an
// endpoint that is not `<url>/<project>.git` (as behind a proxy that names
// another host), is cleared on this machine; the instance's next checkpoint
// registers again with `adopt`, and serve hands its owner the same instance
// with a new token and revokes the one minted for it before.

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
fn a_cleared_binding_takes_its_instance_back_on_serve() {
    let (_guard, temp) = tempdir();
    let server = start(&temp.join("a"));
    let home = temp.join("jack");
    login(&server, &home, "jack");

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
    newgit(&home, &store, &["remote", "add", "--url", &server.url]);
    git(&home, &store, &["commit", "-q", "-am", "link"]);

    newgit(&home, &store, &["spawn", "feature-a"]);
    let workspace = Utf8PathBuf::from(newgit(&home, &store, &["status", "feature-a", "--path"]));
    let before = token_of(&workspace);
    assert_eq!(instance_as(&server, &before), 200);

    // As a newgit from before the update left it: the binding records no
    // URL, and names its endpoint at another host than `[remote]`'s; the
    // token names no remote; the update has not run.
    let path = store.join(".newgit/branches/feature-a.toml");
    let text = std::fs::read_to_string(&path).expect("record");
    let proxied = server.url.replace("127.0.0.1", "localhost");
    let old: String = text
        .lines()
        .filter(|line| !line.starts_with("url = "))
        .map(|line| format!("{}\n", line.replace(&server.url, &proxied)))
        .collect();
    assert!(old.contains(&format!("endpoint = \"{proxied}/jack/store.git\"")));
    std::fs::write(&path, old).expect("write");
    std::fs::remove_file(workspace.join(".git/newgit/token-url")).expect("token-url");
    std::fs::remove_file(store.join(".newgit/local/updates/remote-urls")).expect("done");

    std::fs::write(workspace.join("notes.txt"), "after\n").expect("write");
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
    assert!(
        said.contains("cleared the remote binding of `feature-a`"),
        "{said}"
    );
    assert!(!said.contains("409"), "{said}");
    assert!(!said.contains("already exists"), "{said}");
    let after = token_of(&workspace);
    assert_ne!(after, before);
    assert_eq!(instance_as(&server, &after), 200);
    assert_eq!(
        instance_as(&server, &before),
        401,
        "the token minted before is revoked"
    );
    let record = std::fs::read_to_string(&path).expect("record");
    assert!(
        record.contains(&format!("url = \"{}\"", server.url)),
        "{record}"
    );
    assert!(!record.contains("moved_off"), "{record}");
}
