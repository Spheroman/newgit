// Garbage collection beyond the homes with a `projects` row (#469, #470):
//
// - The endpoint's cache (`<data>/endpoint/<owner>/<project>/`) is
//   emptied at every pass, except a view a fetch is being served from right
//   then, which is kept whole for that fetch and emptied at the next pass.
//   The next fetch composes the same view again, to the same ids. A fetch
//   that arrives while a cache is being emptied waits, then is served.
// - A deleted project's cache goes too, directory and all.
// - A home on disk with no row is collected like any home (its unreachable
//   objects and its kept mirror views go), never removed, and named in
//   `GET /v1/serve/status`.

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::Request;
use camino::{Utf8Path, Utf8PathBuf};
use newgit_serve::api::{ApiRequest, Caller};
use newgit_serve::{App, Config, maintenance};
use support::{HOME, config, git, landing, landing_in, project_with_root, tempdir};

/// Run in a process of its own: views composed per fetch for everyone
/// (`NEWGIT_SERVE_ROOTED=off`), no grace, and the fault file.
#[test]
fn endpoint_caches_and_orphaned_homes_are_collected() {
    let data = tempdir("gc-endpoint-orphans");
    let faults = data.join("faults");
    std::fs::write(&faults, "").expect("faults");
    let output = std::process::Command::new(std::env::current_exe().expect("this test"))
        .args(["--exact", "in_its_own_process", "--ignored", "--nocapture"])
        .env("NEWGIT_SERVE_FAULT_FILE", faults.as_str())
        .env("NEWGIT_SERVE_ROOTED", "off")
        .env("NEWGIT_SERVE_GC_GRACE_SECONDS", "0")
        .env("GC_ENDPOINT_DATA", data.as_str())
        .output()
        .expect("runs");
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = std::fs::remove_dir_all(&data);
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(60), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn held_at(faults: &Utf8Path, at: &str) -> bool {
    std::fs::read_to_string(format!("{faults}.at")).is_ok_and(|held| held == at)
}

fn has(dir: &Utf8Path, object: &str) -> bool {
    std::process::Command::new("git")
        .args(["--git-dir", dir.as_str(), "cat-file", "-e", object])
        .status()
        .expect("git")
        .success()
}

fn pkt(line: &str) -> String {
    format!("{:04x}{line}", line.len() + 4)
}

fn request(method: &str, uri: &str, token: &str, body: Vec<u8>) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(body))
        .expect("a request")
}

async fn read(response: axum::response::Response) -> (u16, Vec<u8>) {
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body");
    (status, body.to_vec())
}

/// `refs/heads/main` as the view `token` reads of `jack/p` advertises it.
fn advertised_main(runtime: &tokio::runtime::Runtime, app: &Arc<App>, token: &str) -> String {
    let (status, body) = runtime.block_on(async {
        read(
            newgit_serve::git_http::endpoint(
                app.clone(),
                request(
                    "GET",
                    "/jack/p.git/info/refs?service=git-upload-pack",
                    token,
                    Vec::new(),
                ),
            )
            .await,
        )
        .await
    });
    let text = String::from_utf8_lossy(&body).into_owned();
    assert_eq!(status, 200, "{text}");
    let at = text.find(" refs/heads/main").expect("main is advertised");
    text[at - 40..at].to_owned()
}

/// Every entry of `dir`, by name.
fn names(dir: &Utf8Path) -> Vec<String> {
    let Ok(read) = dir.read_dir_utf8() else {
        return Vec::new();
    };
    let mut names: Vec<String> = read
        .flatten()
        .map(|entry| entry.file_name().to_owned())
        .collect();
    names.sort();
    names
}

fn admin(login: &str) -> Caller {
    Caller {
        login: login.to_owned(),
        token: String::new(),
        token_id: format!("{login}-token"),
        kind: "login".to_owned(),
        agent: None,
        project: None,
        instance: None,
        expires: i64::MAX,
    }
}

#[test]
#[ignore = "run by endpoint_caches_and_orphaned_homes_are_collected, in its own process"]
fn in_its_own_process() {
    let data = Utf8PathBuf::from(std::env::var("GC_ENDPOINT_DATA").expect("data"));
    let faults = data.join("faults");
    let app = App::open(Config {
        admin_logins: "jack".to_owned(),
        dev_login_secret: Some("secret".to_owned()),
        ..config(&data.join("serve"))
    })
    .expect("opens");
    let serve = data.join("serve");
    let (root, commits) = project_with_root(&app, HOME, 1);

    // A commit large enough that its pack fills the pipe `upload-pack`
    // writes to, so the fetch below is still being served while a pass
    // runs: random, so it does not compress.
    let work = serve.join("work-jack-p");
    let mut noise = vec![0_u8; 2 * 1024 * 1024];
    {
        use std::io::Read as _;
        std::fs::File::open("/dev/urandom")
            .expect("urandom")
            .read_exact(&mut noise)
            .expect("random");
    }
    std::fs::write(work.join("noise"), &noise).expect("write");
    git(&work, &["add", "."]);
    git(&work, &["commit", "-q", "-m", "noise"]);
    let big = git(&work, &["rev-parse", "HEAD"]);
    git(
        &work,
        &[
            "push",
            "-q",
            "-f",
            root.dir().as_str(),
            &format!("HEAD:{}refs/heads/keep", root.prefix()),
        ],
    );
    app.log
        .land(&app, landing(&app, "main", None, &commits[0]))
        .expect("lands");
    app.log
        .land(&app, landing(&app, "main", Some(&commits[0]), &big))
        .expect("lands");

    let app = Arc::new(app);
    let token = {
        let answer = newgit_serve::api::handle(
            &app,
            &ApiRequest {
                method: "POST".to_owned(),
                path: "/v1/dev/login".to_owned(),
                query: Default::default(),
                bearer: None,
                dev_login: Some("secret".to_owned()),
                headers: Default::default(),
                origin: "http://localhost".to_owned(),
                body: b"{\"login\":\"jack\"}".to_vec(),
            },
        )
        .expect("logs in");
        answer.body["token"].as_str().expect("a token").to_owned()
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime");

    // A fetch composes into the cache.
    let cache = serve.join("endpoint/jack/p");
    let main = advertised_main(&runtime, &app, &token);
    assert_eq!(
        names(&cache),
        ["compose.git", "snapshots.git", "trackers.git", "views"]
    );
    let views = names(&cache.join("views"));
    assert_eq!(views.len(), 1, "{views:?}");
    let view = cache.join("views").join(&views[0]);
    // And something a stopped removal left.
    std::fs::create_dir_all(cache.join(".compose.git.gone-abcdef/objects")).expect("leftover");

    // A fetch being served: its pack is not read, so `upload-pack` waits on
    // a full pipe.
    let want = format!("{}0000{}", pkt(&format!("want {main}\n")), pkt("done\n"));
    let served = runtime.block_on(newgit_serve::git_http::endpoint(
        app.clone(),
        request(
            "POST",
            "/jack/p.git/git-upload-pack",
            &token,
            want.into_bytes(),
        ),
    ));
    assert_eq!(served.status().as_u16(), 200);
    assert!(app.serving.has(&view), "the view is counted while served");

    let pass = maintenance::run(&app);
    assert_eq!(pass.failed, Default::default(), "{pass:?}");
    assert_eq!(pass.endpoints, 1, "{pass:?}");
    assert_eq!(pass.views_serving, 1, "{pass:?}");
    assert!(pass.orphaned.is_empty(), "{pass:?}");
    assert_eq!(
        names(&cache),
        ["views"],
        "the stores and the leftover go; the view being served stays"
    );
    assert!(view.join("HEAD").is_file());

    // The fetch being served gets its whole pack.
    let (status, body) = runtime.block_on(read(served));
    assert_eq!(status, 200);
    assert!(body.starts_with(b"0008NAK\n"), "{:?}", &body[..16]);
    let check = serve.join("check.git");
    git(&serve, &["init", "-q", "--bare", check.as_str()]);
    let mut index = std::process::Command::new("git")
        .args(["--git-dir", check.as_str(), "index-pack", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("index-pack");
    {
        use std::io::Write as _;
        index
            .stdin
            .take()
            .expect("stdin")
            .write_all(&body[8..])
            .expect("the pack");
    }
    assert!(index.wait().expect("waits").success(), "a whole pack");
    assert!(has(&check, &main), "with the view's main in it");
    wait_for("the fetch's upload-pack exits", || !app.serving.has(&view));

    // Not served any more: the next pass empties the cache, and the
    // directory goes with it.
    let pass = maintenance::run(&app);
    assert_eq!(pass.endpoints, 1, "{pass:?}");
    assert_eq!(pass.views_serving, 0, "{pass:?}");
    assert!(!cache.exists(), "{:?}", names(&cache));

    // Composed again, to the same view.
    assert_eq!(advertised_main(&runtime, &app, &token), main);

    // A fetch while the cache is being emptied waits for it, then is served.
    std::fs::write(&faults, "hold-endpoint-collect\n").expect("arm");
    std::thread::scope(|scope| {
        let emptying = scope.spawn(|| maintenance::collect_endpoint(&app, HOME));
        wait_for("the pass holds the compose lock", || {
            held_at(&faults, "hold-endpoint-collect")
        });
        let fetching = scope.spawn(|| advertised_main(&runtime, &app, &token));
        std::thread::sleep(Duration::from_millis(500));
        assert!(!fetching.is_finished(), "the fetch waits for the pass");
        std::fs::write(&faults, "").expect("disarm");
        let emptied = emptying.join().expect("joined").expect("emptied");
        assert!(emptied.removed >= 4, "{emptied:?}");
        assert_eq!(fetching.join().expect("joined"), main);
    });
    assert!(
        cache.join("views").is_dir(),
        "composed again after the pass"
    );

    // A home on disk with no row: a project whose row went, with what
    // nothing reaches, and a kept mirror view.
    let (gone_root, gone_commits) = project_with_root(&app, "ana/gone", 2);
    app.log
        .land(
            &app,
            landing_in(&app, "ana/gone", "main", None, &gone_commits[1]),
        )
        .expect("lands");
    let store = gone_root.dir();
    let tree = git(
        &store,
        &["rev-parse", &format!("{}^{{tree}}", gone_commits[1])],
    );
    let loose = git(
        &store,
        &["commit-tree", &tree, "-m", "nothing reaches this"],
    );
    let kept = git(&store, &["commit-tree", &tree, "-m", "a kept view"]);
    git(&store, &["update-ref", "refs/newgit/views/root/x", &kept]);
    // And a cache of its, as a fetch before its row went would have left.
    std::fs::create_dir_all(serve.join("endpoint/ana/gone/views/0123.git")).expect("cache");
    std::fs::write(serve.join("endpoint/ana/gone/views/0123.git/HEAD"), "x").expect("HEAD");
    app.db
        .lock()
        .execute("DELETE FROM projects WHERE home = 'ana/gone'", [])
        .expect("the row goes");
    // Object times are in whole seconds.
    std::thread::sleep(Duration::from_millis(1100));

    let pass = maintenance::run(&app);
    assert_eq!(pass.orphaned, ["ana/gone"], "{pass:?}");
    assert_eq!(pass.failed, Default::default(), "{pass:?}");
    assert!(store.join("HEAD").is_file(), "the home is never removed");
    assert!(has(&store, &gone_commits[1]), "what a ref reaches is kept");
    assert!(!has(&store, &loose), "what nothing reaches is collected");
    assert_eq!(
        git(&store, &["for-each-ref", "refs/newgit/views/"]),
        "",
        "its kept views go: there is no main to keep them for"
    );
    assert!(!has(&store, &kept));
    assert!(!serve.join("endpoint/ana/gone").exists(), "its cache goes");

    // The status says so.
    let answer =
        newgit_serve::status::status(&app, app.db.lock(), &admin("jack")).expect("jack reads it");
    let last = &answer.body["gc"]["last"];
    assert_eq!(last["orphaned"], serde_json::json!(["ana/gone"]), "{last}");
    assert!(last["endpoints"].as_u64().is_some_and(|n| n >= 1), "{last}");
    assert_eq!(last["views_serving"], 0, "{last}");
}
