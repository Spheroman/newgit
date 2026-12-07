// The fake newgit remote and the fixture around it, shared by the tests that
// talk to a remote: `include!`d, so each test binary has its own copy.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use camino::{Utf8Path, Utf8PathBuf};
use serde_json::{Value, json};

// ── Fake remote ────────────────────────────────────────────────────────────

/// A token the CLI will not try to renew: its payload says it expires in 2099.
fn fake_token(id: &str) -> String {
    let payload = format!("{{\"jti\":\"{id}\",\"exp\":4070908800}}");
    let encoded: String = base64_url(payload.as_bytes());
    format!("ngt_{encoded}.sig")
}

/// Git's `Authorization: Basic` value for `user:password`: standard
/// base64, padded.
fn basic_auth(user: &str, password: &str) -> String {
    let url_safe = base64_url(format!("{user}:{password}").as_bytes());
    let mut standard: String = url_safe
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            c => c,
        })
        .collect();
    while !standard.len().is_multiple_of(4) {
        standard.push('=');
    }
    format!("Basic {standard}")
}

fn base64_url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for (index, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if index <= chunk.len() {
                out.push(ALPHABET[((n >> shift) & 63) as usize] as char);
            }
        }
    }
    out
}

#[derive(Default)]
struct State {
    /// The fake's own URL, for the endpoint it names.
    base: String,
    /// `(method, path, bearer token)` for every request, in order.
    requests: Vec<(String, String, String)>,
    /// Project key → branch name → list.
    branches: BTreeMap<String, BTreeMap<String, Value>>,
    /// Instance name → the trackers in Git it forked.
    forks: BTreeMap<String, Vec<String>>,
    /// Instance name → its head, as checkpoints move it.
    heads: BTreeMap<String, String>,
    /// Failure injection: answer instance removals with a 503, as a remote
    /// that is down would.
    fail_instance_removals: bool,
    checkpoints: BTreeMap<(String, String), Value>,
    /// Who checkpointed what, for `createdBy`.
    checkpoint_authors: BTreeMap<(String, String), String>,
    /// Instance token → the login it acts as.
    instance_tokens: BTreeMap<String, String>,
    /// Instances registered private.
    private: std::collections::BTreeSet<String>,
    /// Behave like a remote from before private instances.
    ignores_private: bool,
    /// Trackers whose definition is not on the default branch yet: like the
    /// real remote, it answers 404 for their repos' credentials.
    undefined_trackers: std::collections::BTreeSet<String>,
    /// Trackers the caller may not write: the real remote's 403.
    denied_trackers: std::collections::BTreeSet<String>,
    /// Branch → the index the merge in flight began with.
    merge_targets: BTreeMap<String, Value>,
    /// What `GET /state` answers: nothing pending, no pulls, unless set.
    remote_state: Value,
    /// Answer uploads 404, as a remote from before them does.
    refuse_uploads: bool,
    /// The project's members, when `members add`/`remove` changed them;
    /// ana and jack until then.
    members: Option<Vec<String>>,
    /// Every commit sent before a merge began, by tracker.
    uploads: Vec<(String, String)>,
    /// Where the next merges land, as the real remote says it: unset, a
    /// remote from before anchors.
    anchor: Option<String>,
    /// Failure injection: answer the next merge finish with a 502.
    fail_finish_once: bool,
    /// Answer this many merge finishes `202 {"checking": true}`, as the real
    /// remote does while its check of a large tracker runs.
    checking_finishes: usize,
    /// Failure injection: answer this many checkpoint writes with a 500.
    fail_checkpoint_writes: usize,
    /// Failure injection: answer every credential request with a 503, as a
    /// remote that is down would.
    fail_credentials: bool,
    /// Instances whose fork this login may not make: the real remote's 403
    /// for someone else's instance.
    foreign_instances: std::collections::BTreeSet<String>,
    /// Answer this many fork requests `202 {"forking": true}`, as the real
    /// remote does while Artifacts copies a large repository.
    forking: usize,
    /// Projects whose members do not include the caller: the real remote's
    /// 403.
    not_a_member: std::collections::BTreeSet<String>,
    /// Project key → tag name → the tag, as the remote answers it.
    tags: BTreeMap<String, BTreeMap<String, Value>>,
    /// Answer `GET /v1/me` with this login instead of the caller's: a
    /// remote lying about who you are.
    me_as: Option<String>,
    /// Failure injection: answer a request for several credentials with
    /// one fewer than it asked.
    short_credentials: bool,
    /// `(project, instance)` → `(owner, private)`, for every instance
    /// registered and not removed: registering one again is the real
    /// remote's 409, unless its owner asks to adopt it.
    instances: BTreeMap<(String, String), (String, bool)>,
    /// Put into every instance token this remote mints, so two fake
    /// remotes never mint the same one. Empty by default.
    token_label: String,
    /// How many instance tokens this remote has minted.
    minted: usize,
    /// Answer Git only for a password this remote issued (the login, or an
    /// instance token it minted), as a real remote checks it; otherwise
    /// any password will do.
    git_needs_a_token: bool,
}

/// A tracker's definition as the remote reads it, from `access`'s `main`:
/// `<name>.toml` at its root, or where the layout before mounts kept it.
fn definition_text(repos: &Utf8Path, project: &str, tracker: &str) -> Option<String> {
    let access = repos.join(format!("{}.t.access.git", project.replace('/', ".")));
    [format!("main:{tracker}.toml"), format!("main:.newgit/trackers/{tracker}.toml")]
        .iter()
        .find_map(|spec| {
            let output = git_output(&access, &["show", spec]);
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
        })
}

/// The index root commit `root` pins, all the way down, read from each
/// tracker's repo as the remote reads it.
fn index_of(repos: &Utf8Path, project: &str, root: &str) -> BTreeMap<String, String> {
    let mut index = BTreeMap::new();
    let mut stack = vec![("root".to_owned(), root.to_owned())];
    while let Some((tracker, commit)) = stack.pop() {
        if index.contains_key(&tracker) {
            continue;
        }
        index.insert(tracker.clone(), commit.clone());
        let repo = repos.join(format!("{}.t.{tracker}.git", project.replace('/', ".")));
        let listed = git_output(&repo, &["ls-tree", &format!("{commit}:.newgit/pins")]);
        for line in String::from_utf8_lossy(&listed.stdout).lines() {
            let Some((meta, name)) = line.split_once('\t') else { continue };
            let parts: Vec<&str> = meta.split_whitespace().collect();
            if parts.first() != Some(&"160000") {
                continue;
            }
            let child = if tracker == "root" { name.to_owned() } else { format!("{tracker}__{name}") };
            stack.push((child, parts[2].to_owned()));
        }
    }
    index
}

/// Whether `commit` is on tracker `tracker`'s own `main` in its repo.
fn on_main(repos: &Utf8Path, project: &str, tracker: &str, commit: &str) -> bool {
    let repo = repos.join(format!("{}.t.{tracker}.git", project.replace('/', ".")));
    git_output(&repo, &["merge-base", "--is-ancestor", commit, "main"])
        .status
        .success()
}

/// Ana's login token; every other login token is jack's.
const ANA_TOKEN_ID: &str = "tok_ana";

fn login_of(state: &State, token: &str) -> String {
    if token == fake_token(ANA_TOKEN_ID) {
        return "ana".to_owned();
    }
    state
        .instance_tokens
        .get(token)
        .cloned()
        .unwrap_or_else(|| "jack".to_owned())
}

struct FakeRemote {
    url: String,
    repos: Utf8PathBuf,
    state: Arc<Mutex<State>>,
}

const LOGIN_TOKEN_ID: &str = "tok_login";

impl FakeRemote {
    fn start(repos: Utf8PathBuf) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!(
            "http://127.0.0.1:{}",
            listener.local_addr().expect("addr").port()
        );
        let state = Arc::new(Mutex::new(State {
            base: url.clone(),
            ..State::default()
        }));
        let (thread_state, thread_repos) = (state.clone(), repos.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    continue;
                }
                let mut parts = request_line.split_whitespace();
                let (method, path) = (
                    parts.next().unwrap_or("").to_owned(),
                    parts.next().unwrap_or("").to_owned(),
                );
                let mut length = 0;
                let mut token = String::new();
                let mut basic = false;
                let mut git_protocol = String::new();
                let mut gzipped = false;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).expect("header");
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap_or((line, ""));
                    match name.to_ascii_lowercase().as_str() {
                        "content-length" => length = value.trim().parse().unwrap_or(0),
                        "authorization" => {
                            basic = value.trim().starts_with("Basic ");
                            token = value.trim().trim_start_matches("Bearer ").to_owned()
                        }
                        "git-protocol" => git_protocol = value.trim().to_owned(),
                        "content-encoding" => gzipped = value.contains("gzip"),
                        _ => {}
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).expect("body");
                if path.contains(".git/") {
                    let reply = git_endpoint(
                        &thread_state,
                        &thread_repos,
                        &path,
                        basic.then_some(token.as_str()),
                        &git_protocol,
                        gzipped,
                        &body,
                    );
                    let _ = stream.write_all(&reply);
                    continue;
                }
                let (status, reply) = if path.contains("/objects/") {
                    receive_objects(&thread_state, &thread_repos, &path, &body)
                } else {
                    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    route(&thread_state, &thread_repos, &method, &path, &token, &body)
                };
                let text = reply.to_string();
                // A check still running: ask again at once, so tests do not wait.
                let retry = if status == 202 { "retry-after: 0\r\n" } else { "" };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n{retry}content-length: {}\r\nconnection: close\r\n\r\n{text}",
                    text.len()
                );
            }
        });
        Self { url, repos, state }
    }

    fn requests(&self) -> Vec<(String, String, String)> {
        self.state.lock().expect("state").requests.clone()
    }

    fn repo(&self, name: &str) -> Utf8PathBuf {
        self.repos.join(format!("{name}.git"))
    }
}

/// `git fetch` from the project's endpoint: Git's smart HTTP, as the Worker
/// and its container answer it. The branch lists compose with the real
/// `newgit endpoint-compose` and `git upload-pack` serves the result, and a
/// request without a password is asked for one, which is what makes Git call
/// the credential helper.
fn git_endpoint(
    state: &Mutex<State>,
    repos: &Utf8Path,
    path: &str,
    basic: Option<&str>,
    protocol: &str,
    gzipped: bool,
    body: &[u8],
) -> Vec<u8> {
    let respond = |status: u16, extra: &str, content: &[u8]| {
        let mut reply = format!(
            "HTTP/1.1 {status} X\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n",
            content.len()
        )
        .into_bytes();
        reply.extend_from_slice(content);
        reply
    };
    let issued = |header: &str| {
        let state = state.lock().expect("state");
        !state.git_needs_a_token
            || std::iter::once(fake_token(LOGIN_TOKEN_ID))
                .chain(state.instance_tokens.keys().cloned())
                .any(|token| basic_auth("x", &token) == header)
    };
    if !basic.is_some_and(issued) {
        return respond(401, "www-authenticate: Basic realm=\"newgit\"\r\n", b"");
    }
    let (project, service) = path
        .trim_start_matches('/')
        .split_once(".git/")
        .expect("an endpoint path");
    let (branches, tags) = {
        let state = state.lock().expect("state");
        (
            state.branches.get(project).cloned().unwrap_or_default(),
            state.tags.get(project).cloned().unwrap_or_default(),
        )
    };
    let tags: serde_json::Map<String, Value> = tags
        .iter()
        .map(|(name, tag)| (name.clone(), json!({ "list": tag["list"], "annotation": tag["annotation"] })))
        .collect();
    let prefix = project.replace('/', ".");
    let mut plan_repos = serde_json::Map::new();
    for tracker in branches
        .values()
        .filter_map(Value::as_object)
        .flat_map(|list| list.keys())
    {
        plan_repos.insert(
            tracker.clone(),
            json!({
                "url": repos.join(format!("{prefix}.t.{tracker}.git")),
                "auth": "Authorization: Basic eDpw",
            }),
        );
    }
    let plan = json!({
        "dir": repos.with_file_name("endpoint"),
        "branches": branches,
        "default_branch": "main",
        "tags": tags,
        "repos": plan_repos,
    });
    let mut compose = Command::new(env!("CARGO_BIN_EXE_newgit"))
        .arg("endpoint-compose")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("newgit runs");
    compose
        .stdin
        .take()
        .expect("stdin")
        .write_all(plan.to_string().as_bytes())
        .expect("write the plan");
    let composed = compose.wait_with_output().expect("compose");
    assert!(composed.status.success(), "endpoint-compose failed");
    let view = String::from_utf8_lossy(&composed.stdout).trim().to_owned();

    let advertise = service.starts_with("info/refs");
    let mut args = vec!["upload-pack", "--stateless-rpc"];
    if advertise {
        args.push("--advertise-refs");
    }
    args.push(&view);
    let mut upload = Command::new("git")
        .args(&args)
        .env("GIT_PROTOCOL", protocol)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("git runs");
    let mut input = body.to_vec();
    if gzipped {
        let mut gunzip = Command::new("gzip")
            .arg("-dc")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("gzip runs");
        gunzip
            .stdin
            .take()
            .expect("stdin")
            .write_all(&input)
            .expect("write");
        input = gunzip.wait_with_output().expect("gunzip").stdout;
    }
    upload
        .stdin
        .take()
        .expect("stdin")
        .write_all(&input)
        .expect("write");
    let served = upload.wait_with_output().expect("upload-pack").stdout;
    if !advertise {
        return respond(
            200,
            "content-type: application/x-git-upload-pack-result\r\n",
            &served,
        );
    }
    let mut content = Vec::new();
    if !protocol.contains("version=2") {
        content.extend_from_slice(b"001e# service=git-upload-pack\n0000");
    }
    content.extend_from_slice(&served);
    respond(
        200,
        "content-type: application/x-git-upload-pack-advertisement\r\n",
        &content,
    )
}

/// A merge's commits sent before it begins, as the Worker takes them: the
/// pack into the tracker's repo (completed from what it has, as a thin pack
/// is), and the commit at its landing ref.
fn receive_objects(state: &Mutex<State>, repos: &Utf8Path, path: &str, pack: &[u8]) -> (u16, Value) {
    let mut state = state.lock().expect("state");
    if state.refuse_uploads {
        return (404, json!({ "error": format!("no route for POST {path}") }));
    }
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let ["v1", "projects", owner, name, "objects", tracker, commit] = parts.as_slice() else {
        return (400, json!({ "error": "not an objects path" }));
    };
    let repo = repos.join(format!("{owner}.{name}.t.{tracker}.git"));
    let mut index = Command::new("git")
        .args(["--git-dir", repo.as_str(), "index-pack", "--stdin", "--fix-thin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("git runs");
    index.stdin.take().expect("stdin").write_all(pack).expect("write the pack");
    let indexed = index.wait_with_output().expect("index-pack");
    if !indexed.status.success() {
        return (400, json!({ "error": String::from_utf8_lossy(&indexed.stderr) }));
    }
    git(&repo, &["update-ref", &format!("refs/newgit/landing/{commit}"), commit]);
    state.uploads.push(((*tracker).to_owned(), (*commit).to_owned()));
    (200, json!({ "tracker": tracker, "commit": commit, "ref": format!("refs/newgit/landing/{commit}") }))
}

fn route(
    state: &Mutex<State>,
    repos: &Utf8Path,
    method: &str,
    path: &str,
    token: &str,
    body: &Value,
) -> (u16, Value) {
    let mut state = state.lock().expect("state");
    state
        .requests
        .push((method.to_owned(), path.to_owned(), token.to_owned()));
    let caller = login_of(&state, token);
    let repo_url = |name: &str| repos.join(format!("{name}.git")).to_string();
    let exists = |name: &str| repos.join(format!("{name}.git")).exists();
    let segments: Vec<&str> = path.trim_start_matches('/').split(['/', '?']).collect();
    let credential = |repo: &str| json!({ "repo": repo, "remote": repo_url(repo), "username": "x", "password": "pw", "expires_at": "2099-01-01T00:00:00Z" });
    let instance_json = |state: &State, owner: &str, name: &str| {
        json!({
            "name": name, "owner": owner, "agent": null, "baseRev": "x",
            "forks": state.forks.get(name).cloned().unwrap_or_default(),
            "headRev": state.heads.get(name),
            "private": state.private.contains(name),
        })
    };
    match (method, segments.as_slice()) {
        ("GET", ["v1", "me"]) => (
            200,
            json!({
                "login": state.me_as.clone().unwrap_or_else(|| caller.clone()),
                "kind": "login",
                "token_id": "tok",
            }),
        ),
        ("POST", ["v1", "projects"]) => {
            let name = body["name"].as_str().unwrap_or_default();
            let key = format!("{caller}/{name}");
            if state.branches.contains_key(&key) {
                return (
                    409,
                    json!({ "error": format!("project `{key}` already exists") }),
                );
            }
            state.branches.insert(key.clone(), BTreeMap::new());
            let mut seeds = Vec::new();
            for tracker in body["trackers"].as_array().cloned().unwrap_or_default() {
                let tracker = tracker.as_str().unwrap_or_default();
                let repo = format!("{caller}.{name}.t.{tracker}");
                git(
                    repos,
                    &["init", "-q", "--bare", "-b", "main", &repo_url(&repo)],
                );
                let mut seed = credential(&repo);
                seed["tracker"] = json!(tracker);
                seeds.push(seed);
            }
            (
                201,
                json!({
                    "name": name, "owner": caller, "key": key,
                    "endpoint": format!("{}/{key}.git", state.base), "seeds": seeds,
                }),
            )
        }
        ("GET", ["v1", "projects", owner, name]) => {
            let key = format!("{owner}/{name}");
            if state.not_a_member.contains(&key) {
                return (403, json!({ "error": format!("not a member of {key}") }));
            }
            let Some(branches) = state.branches.get(&key) else {
                return (404, json!({ "error": format!("no project `{key}`") }));
            };
            let branches: Vec<Value> = branches
                .iter()
                .map(|(branch, list)| json!({ "name": branch, "list": list }))
                .collect();
            (
                200,
                json!({
                    "name": name, "owner": owner, "key": key, "defaultBranch": "main",
                    "endpoint": format!("{}/{key}.git", state.base),
                    "members": state
                        .members
                        .clone()
                        .unwrap_or_else(|| vec!["ana".to_owned(), "jack".to_owned()])
                        .iter()
                        .map(|login| json!({ "login": login }))
                        .collect::<Vec<_>>(),
                    "branches": branches,
                }),
            )
        }
        ("POST", ["v1", "projects", _, _, "members"]) => {
            let login = body["login"].as_str().unwrap_or_default().to_owned();
            let members = state
                .members
                .get_or_insert_with(|| vec!["ana".to_owned(), "jack".to_owned()]);
            let added = !members.contains(&login);
            if added {
                members.push(login);
                members.sort();
            }
            (200, json!({ "added": added }))
        }
        ("DELETE", ["v1", "projects", _, _, "members", login]) => {
            let members = state
                .members
                .get_or_insert_with(|| vec!["ana".to_owned(), "jack".to_owned()]);
            let before = members.len();
            members.retain(|member| member != login);
            (200, json!({ "removed": members.len() != before }))
        }
        ("DELETE", ["v1", "projects", owner, name]) => {
            let key = format!("{owner}/{name}");
            if state.branches.remove(&key).is_none() {
                return (404, json!({ "error": format!("no project `{key}`") }));
            }
            let prefix = format!("{owner}.{name}.");
            let mut deleted = 0;
            for entry in std::fs::read_dir(repos).expect("repos").flatten() {
                if entry.file_name().to_string_lossy().starts_with(&prefix) {
                    std::fs::remove_dir_all(entry.path()).expect("delete repo");
                    deleted += 1;
                }
            }
            (200, json!({ "key": key, "deleted": true, "repos_deleted": deleted }))
        }
        ("POST", ["v1", "projects", owner, name, "trackers"]) => {
            let tracker = body["name"].as_str().unwrap_or_default();
            let repo = format!("{owner}.{name}.t.{tracker}");
            if exists(&repo) {
                return (409, json!({ "error": format!("{repo} exists already") }));
            }
            git(
                repos,
                &["init", "-q", "--bare", "-b", "main", &repo_url(&repo)],
            );
            let mut seed = credential(&repo);
            seed["tracker"] = json!(tracker);
            (201, seed)
        }
        ("POST", ["v1", "projects", owner, name, "branches", branch, "merge"]) => {
            let key = format!("{owner}/{name}");
            if state
                .branches
                .get(&key)
                .and_then(|branches| branches.get(*branch))
                != Some(&body["base"])
            {
                return (
                    409,
                    json!({ "error": "the branch moved since you looked: merge again" }),
                );
            }
            // Like the Worker: every tracker whose pin changes is defined and in
            // Git, unless it only leaves the index; root and each tracker
            // whose new pin is not on its own `main` get a write password.
            let base = body["base"].as_object().cloned().unwrap_or_default();
            let list = body["list"].as_object().cloned().unwrap_or_default();
            if list.get("root").is_none() || list.get("root") == base.get("root") {
                return (400, json!({ "error": "a merge moves `root`" }));
            }
            let mut names: Vec<&String> = base.keys().chain(list.keys()).collect();
            names.sort();
            names.dedup();
            let mut credentials = Vec::new();
            let mut writes = Vec::new();
            for tracker in names {
                if base.get(tracker) == list.get(tracker) {
                    continue;
                }
                let defined = definition_text(repos, &key, tracker)
                    .filter(|text| text.contains("git = true") || tracker == "root");
                let Some(new) = list.get(tracker).and_then(Value::as_str) else {
                    continue;
                };
                if defined.is_none() && base.contains_key(tracker) {
                    return (
                        400,
                        json!({ "error": format!("`{tracker}` is not defined on `main`") }),
                    );
                }
                if !base.contains_key(tracker) {
                    continue;
                }
                if tracker == "root" || !on_main(repos, &key, tracker, new) {
                    writes.push(json!(tracker));
                    // Sent already: the remote moves its refs itself.
                    if body["uploaded"] != json!(true) {
                        let mut seed = credential(&format!("{owner}.{name}.t.{tracker}"));
                        seed["tracker"] = json!(tracker);
                        credentials.push(seed);
                    }
                }
            }
            state
                .merge_targets
                .insert(format!("{key}/{branch}"), body["list"].clone());
            (
                200,
                // As the real remote: `begin` cannot read the merge's commits
            // yet, so it says root; the finish says where it landed.
            json!({ "branch": branch, "until": "later", "credentials": credentials, "anchor": "root", "writes": writes }),
            )
        }
        ("PUT", ["v1", "projects", owner, name, "branches", branch]) => {
            if !body["base"].is_null() && state.checking_finishes > 0 {
                state.checking_finishes -= 1;
                return (202, json!({ "checking": true }));
            }
            if !body["base"].is_null() && state.fail_finish_once {
                state.fail_finish_once = false;
                return (502, json!({ "error": "the remote could not check the merge's index; try again" }));
            }
            if !body["base"].is_null() {
                let target = format!("{owner}/{name}/{branch}");
                let landed = state
                    .branches
                    .get(&format!("{owner}/{name}"))
                    .and_then(|branches| branches.get(*branch))
                    == Some(&body["list"]);
                if landed && !state.merge_targets.contains_key(&target) {
                    return (200, json!({ "name": branch, "list": body["list"], "behind": [] }));
                }
                if state.merge_targets.get(&target) != Some(&body["list"]) {
                    return (
                        400,
                        json!({ "error": "this is not the index the merge began with" }),
                    );
                }
                let key = format!("{owner}/{name}");
                let branches = state.branches.entry(key.clone()).or_default();
                if branches.get(*branch) != Some(&body["base"]) {
                    return (
                        409,
                        json!({ "error": "the branch moved since you looked: merge again" }),
                    );
                }
                // The commit point; then, like the Worker, the repos follow:
                // root's branch to the list, each asked-for move by
                // compare-and-swap, and the landing refs go.
                branches.insert((*branch).to_owned(), body["list"].clone());
                state.merge_targets.remove(&target);
                let repo_of = |tracker: &str| {
                    repos.join(format!("{}.t.{tracker}.git", key.replace('/', ".")))
                };
                let root = body["list"]["root"].as_str().unwrap_or_default().to_owned();
                let root_repo = repo_of("root");
                git(&root_repo, &["update-ref", &format!("refs/heads/{branch}"), &root]);
                let _ = git_output(&root_repo, &["update-ref", "-d", &format!("refs/newgit/landing/{root}")]);
                let mut behind = Vec::new();
                for step in body["moves"].as_array().cloned().unwrap_or_default() {
                    let tracker = step["tracker"].as_str().unwrap_or_default();
                    let new = step["new"].as_str().unwrap_or_default();
                    let old = step["old"].as_str().unwrap_or("0000000000000000000000000000000000000000");
                    let repo = repo_of(tracker);
                    let target_ref = format!("refs/heads/{}", step["branch"].as_str().unwrap_or_default());
                    if !git_output(&repo, &["update-ref", &target_ref, new, old]).status.success() {
                        behind.push(format!("`{tracker}`'s `{}` moved while this merge ran", step["branch"]));
                    }
                    let _ = git_output(&repo, &["update-ref", "-d", &format!("refs/newgit/landing/{new}")]);
                }
                return (200, json!({ "name": branch, "list": body["list"], "behind": behind, "anchor": state.anchor }));
            }
            let branches = state.branches.entry(format!("{owner}/{name}")).or_default();
            if branches.contains_key(*branch) {
                return (
                    409,
                    json!({ "error": "branches move only through `newgit merge`" }),
                );
            }
            branches.insert((*branch).to_owned(), body["list"].clone());
            (201, json!({ "name": branch, "list": body["list"] }))
        }
        ("POST", ["v1", "projects", owner, project, "instances"]) => {
            let name = body["name"].as_str().unwrap_or_default();
            let private = body["private"].as_bool() == Some(true) && !state.ignores_private;
            let key = (format!("{owner}/{project}"), name.to_owned());
            // Taken: refused, as the real remote refuses, unless its owner
            // adopts it as it was registered.
            if let Some((registered_by, was_private)) = state.instances.get(&key).cloned()
                && (body["adopt"].as_bool() != Some(true)
                    || registered_by != caller
                    || was_private != private)
            {
                return (
                    409,
                    json!({ "error": format!("instance `{name}` already exists in {}", key.0) }),
                );
            }
            if private {
                state.private.insert(name.to_owned());
            }
            state.instances.insert(key, (caller.clone(), private));
            let mut id = format!("tok_{}instance_{name}", state.token_label);
            if state.minted > 0 && !state.token_label.is_empty() {
                id.push_str(&format!("_{}", state.minted));
            }
            state.minted += 1;
            let instance_token = fake_token(&id);
            state
                .instance_tokens
                .insert(instance_token.clone(), caller.clone());
            let mut created = instance_json(&state, &caller, name);
            created["endpoint"] = json!(format!("{}/{owner}/{project}.git", state.base));
            created["token"] = json!(instance_token);
            created["token_id"] = json!(id);
            (201, created)
        }
        (
            "POST",
            [
                "v1",
                "projects",
                owner,
                project,
                "instances",
                name,
                "trackers",
                tracker,
                "fork",
            ],
        ) => {
            if state.foreign_instances.contains(*name) {
                return (
                    403,
                    json!({ "error": format!("`{name}` is someone else's instance") }),
                );
            }
            if state.forking > 0 {
                state.forking -= 1;
                return (202, json!({ "forking": true }));
            }
            let fork = format!("{owner}.{project}.i.{name}.{tracker}");
            if !exists(&fork) {
                git(
                    repos,
                    &[
                        "clone",
                        "-q",
                        "--bare",
                        &repo_url(&format!("{owner}.{project}.t.{tracker}")),
                        &repo_url(&fork),
                    ],
                );
            }
            let forks = state.forks.entry((*name).to_owned()).or_default();
            if !forks.iter().any(|known| known == tracker) {
                forks.push((*tracker).to_owned());
            }
            (200, json!({ "repo": fork, "remote": repo_url(&fork) }))
        }
        ("GET", ["v1", "projects", _, _, "instances", name]) => {
            (200, instance_json(&state, &caller, name))
        }
        ("DELETE", ["v1", "projects", _, _, "instances", _]) if state.fail_instance_removals => {
            (503, json!({ "error": "the remote is down" }))
        }
        ("DELETE", ["v1", "projects", owner, project, "instances", name]) => {
            state.heads.remove(*name);
            if state
                .instances
                .remove(&(format!("{owner}/{project}"), (*name).to_owned()))
                .is_none()
            {
                return (
                    404,
                    json!({ "error": format!("no instance `{name}` in {owner}/{project}") }),
                );
            }
            for tracker in state.forks.remove(*name).unwrap_or_default() {
                let _ = std::fs::remove_dir_all(repo_url(&format!(
                    "{owner}.{project}.i.{name}.{tracker}"
                )));
            }
            (200, json!({ "name": name, "removed": true }))
        }
        // What the remote has not written down: the fake writes everything
        // down at once, unless a test says otherwise.
        ("GET", ["v1", "projects", _, _, "state"]) => (
            200,
            if state.remote_state.is_null() {
                json!({ "branches": [], "pulls": [], "ended": [] })
            } else {
                state.remote_state.clone()
            },
        ),
        ("POST", ["v1", "projects", _, _, "credentials"]) if state.fail_credentials => {
            (503, json!({ "error": "the remote is down" }))
        }
        ("POST", ["v1", "projects", _, _, "credentials"]) => {
            // One repo, or several at once (`repos`), each answered as alone.
            let one = |repo: &str| -> (u16, Value) {
                // Like the real remote: a per-user tracker's repo is its owner's alone.
                let parts: Vec<&str> = repo.split('.').collect();
                if parts.len() == 5 && parts[2] == "t" && parts[4] != caller {
                    return (
                        403,
                        json!({ "error": format!("{repo} is {}'s own; each user reads only their own", parts[4]) }),
                    );
                }
                if parts.len() >= 4 && parts[2] == "t" && state.denied_trackers.contains(parts[3]) {
                    return (
                        403,
                        json!({ "error": format!("jack may not write {repo}: not in `{}`'s audience", parts[3]) }),
                    );
                }
                if parts.len() >= 4 && parts[2] == "t" && state.undefined_trackers.contains(parts[3]) {
                    return (
                        404,
                        json!({ "error": format!("tracker `{}` is not defined on {}/{}'s default branch", parts[3], parts[0], parts[1]) }),
                    );
                }
                if !exists(repo) {
                    // The repo of a tracker outside Git is created on first write; the repos
                    // of trackers in Git are seeded and forks made by the fork route.
                    if parts.get(2) == Some(&"t") && body["scope"] == "write" {
                        git(repos, &["init", "-q", "--bare", &repo_url(repo)]);
                    } else {
                        return (
                            404,
                            json!({ "error": format!("{repo} does not exist yet") }),
                        );
                    }
                }
                (200, credential(repo))
            };
            if let Some(list) = body["repos"].as_array() {
                // Like the real remote: at most 50 repos a request.
                if list.is_empty() || list.len() > 50 {
                    return (400, json!({ "error": "repos must list 1 to 50 repos" }));
                }
                let mut answers: Vec<Value> = list
                    .iter()
                    .map(|repo| {
                        let repo = repo.as_str().unwrap_or_default();
                        match one(repo) {
                            (200, answer) => answer,
                            (status, answer) => json!({ "repo": repo, "status": status, "error": answer["error"] }),
                        }
                    })
                    .collect();
                if state.short_credentials {
                    answers.pop();
                }
                return (200, json!({ "credentials": answers }));
            }
            one(body["repo"].as_str().unwrap_or_default())
        }
        ("PUT", ["v1", "projects", _, _, "instances", name, "head"]) => {
            if let Some(head) = body["head_rev"].as_str() {
                state.heads.insert((*name).to_owned(), head.to_owned());
            }
            (200, json!({ "name": name, "headRev": body["head_rev"] }))
        }
        ("PUT", ["v1", "projects", _, _, "checkpoints", _, _]) if state.fail_checkpoint_writes > 0 => {
            state.fail_checkpoint_writes -= 1;
            (500, json!({ "error": "the connection dropped" }))
        }
        ("PUT", ["v1", "projects", _, _, "checkpoints", instance, id]) => {
            if let Some(head) = body["head_rev"].as_str().filter(|head| !head.is_empty()) {
                state.heads.insert((*instance).to_owned(), head.to_owned());
            }
            let key = ((*instance).to_owned(), (*id).to_owned());
            state
                .checkpoints
                .insert(key.clone(), body["record"].clone());
            state.checkpoint_authors.insert(key, caller.clone());
            (
                201,
                json!({ "instance": instance, "id": id, "createdBy": caller, "createdAt": "now", "record": body["record"] }),
            )
        }
        ("GET", ["v1", "projects", _, _, "checkpoints"]) => {
            let listed: Vec<Value> = state
                .checkpoints
                .iter()
                .map(|((instance, id), record)| {
                    json!({
                        "instance": instance, "id": id,
                        "createdBy": state.checkpoint_authors.get(&(instance.clone(), id.clone())).cloned().unwrap_or_else(|| "jack".to_owned()),
                        "agent": null, "createdAt": "now", "record": record,
                    })
                })
                .collect();
            (200, json!({ "checkpoints": listed }))
        }
        ("GET", ["v1", "projects", owner, name, "tags"]) => {
            let tags: Vec<Value> = state
                .tags
                .get(&format!("{owner}/{name}"))
                .map(|tags| tags.values().cloned().collect())
                .unwrap_or_default();
            (200, json!({ "tags": tags }))
        }
        ("PUT", ["v1", "projects", owner, name, "tags", rest @ ..]) => {
            let key = format!("{owner}/{name}");
            let tag = rest.join("/").replace("%2F", "/");
            let root = body["root"].as_str().unwrap_or_default().to_owned();
            if let Some(existing) = state.tags.get(&key).and_then(|tags| tags.get(&tag)) {
                if existing["list"]["root"] == body["root"] && existing["annotation"] == body["annotation"] {
                    return (200, existing.clone());
                }
                return (409, json!({ "error": format!("tag `{tag}` names another commit already, and a tag never moves") }));
            }
            if !on_main(repos, &key, "root", &root) {
                return (400, json!({ "error": format!("root commit {root} is not on root's `main`: a tag names the project's history, so push the commit to `main` first (`git push origin main {tag}`, or `git push --follow-tags`)") }));
            }
            let made = json!({
                "name": tag, "list": index_of(repos, &key, &root),
                "annotation": body["annotation"], "createdBy": caller, "createdAt": "now",
            });
            state.tags.entry(key).or_default().insert(tag, made.clone());
            (201, made)
        }
        ("GET", ["v1", "projects", _, _, "checkpoints", instance, id]) => {
            let key = ((*instance).to_owned(), (*id).to_owned());
            match state.checkpoints.get(&key) {
                Some(record) => (
                    200,
                    json!({
                        "instance": instance, "id": id, "createdBy": state.checkpoint_authors[&key],
                        "agent": null, "createdAt": "now", "record": record,
                    }),
                ),
                None => (404, json!({ "error": "no such checkpoint" })),
            }
        }
        _ => (
            404,
            json!({ "error": format!("fake remote has no route for {method} {path}") }),
        ),
    }
}

// ── Helpers ────────────────────────────────────────────────────────────────

fn git_output(dir: &Utf8Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(dir.as_str())
        .args(args)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("git runs")
}

fn git(dir: &Utf8Path, args: &[&str]) -> String {
    let output = git_output(dir, args);
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

struct TempDir(Utf8PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tempdir() -> (TempDir, Utf8PathBuf) {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("newgit-remote-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir tempdir");
    let path = Utf8PathBuf::from_path_buf(dir.canonicalize().expect("canonicalize"))
        .expect("utf8 tempdir");
    (TempDir(path.clone()), path)
}

struct Fixture {
    temp: Utf8PathBuf,
    store: Utf8PathBuf,
    remote: FakeRemote,
}

impl Fixture {
    fn newgit(&self, dir: &Utf8Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_newgit"))
            .current_dir(dir.as_str())
            .args(args)
            .env("HOME", self.temp.join("home").as_str())
            // Members' public keys from a directory, never github.com.
            .env(
                "NEWGIT_KEYS_URL",
                format!("file://{}", self.temp.join("published-keys")),
            )
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("newgit runs")
    }

    fn ok(&self, dir: &Utf8Path, args: &[&str]) -> String {
        let output = self.newgit(dir, args);
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "newgit {args:?} failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        stdout
    }
}

/// A store, logged in to the fake remote, linked with `newgit remote add`.
fn setup(temp: &Utf8Path) -> Fixture {
    let repos = temp.join("artifacts");
    std::fs::create_dir_all(&repos).expect("mkdir");
    let remote = FakeRemote::start(repos);

    let store = temp.join("store");
    std::fs::create_dir_all(&store).expect("mkdir");
    git(&store, &["init", "-q", "-b", "main"]);
    std::fs::write(store.join("README.md"), "hello\n").expect("write");
    git(&store, &["add", "."]);
    git(&store, &["commit", "-q", "-m", "initial"]);

    // jack's SSH key, where newgit looks for one, and ana's elsewhere: both
    // published, as GitHub publishes them, for encrypting trackers outside
    // Git to the project's members.
    publish_ssh_key(temp, "jack", &temp.join("home/.ssh/id_ed25519"));
    publish_ssh_key(temp, "ana", &temp.join("ana/.ssh/id_ed25519"));

    // A saved login, as `newgit login` writes it.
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
    // The definitions are committed: the remote reads audiences from them.
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", "newgit"]);
    fixture.ok(
        &fixture.store,
        &["remote", "add", "--url", &fixture.remote.url],
    );
    fixture
}

/// Make an ed25519 key at `private` and publish its public half as
/// `login`'s, as `https://github.com/<login>.keys` would.
fn publish_ssh_key(temp: &Utf8Path, login: &str, private: &Utf8Path) {
    std::fs::create_dir_all(private.parent().expect("parent")).expect("mkdir");
    let status = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", login, "-f", private.as_str()])
        .status()
        .expect("ssh-keygen runs");
    assert!(status.success(), "ssh-keygen failed");
    let public = std::fs::read_to_string(format!("{private}.pub")).expect("public key");
    let dir = temp.join("published-keys");
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join(format!("{login}.keys")), public).expect("publish");
}

/// A tracker repo's (or fork's) commit, and the files in its tree.
fn files_at(repo: &Utf8Path, reference: &str) -> String {
    git(repo, &["ls-tree", "-r", "--name-only", reference])
}

fn split_source(repo: &Utf8Path, reference: &str) -> String {
    git(
        repo,
        &[
            "log",
            "-1",
            "--format=%(trailers:key=Newgit-Split,valueonly)",
            reference,
        ],
    )
}

fn workspace_of(fixture: &Fixture, name: &str) -> Utf8PathBuf {
    Utf8PathBuf::from(
        fixture
            .ok(&fixture.store, &["status", name, "--path"])
            .trim(),
    )
}


/// Set the `export` of the tracker `.newgit/trackers/<tracker>.toml` (under
/// `store`) defines, as written, or take it out. Uncommitted: definitions are
/// read from the working tree, and committing is the caller's.
#[allow(dead_code)]
fn set_export(store: &Utf8Path, tracker: &str, export: Option<&str>) {
    let path = store.join(format!(".newgit/trackers/{tracker}.toml"));
    let text = std::fs::read_to_string(&path).expect("definition");
    let mut kept: String = text
        .lines()
        .filter(|line| !line.starts_with("export "))
        .map(|line| format!("{line}\n"))
        .collect();
    if let Some(export) = export {
        kept.push_str(&format!("export = {export}\n"));
    }
    std::fs::write(&path, kept).expect("write");
}

/// An `export` table for a target at `url` named `name`, with `extra` keys
/// (`branch = "newgit", branches = true`) as written.
#[allow(dead_code)]
fn export_to(url: &Utf8Path, name: &str, extra: &str) -> String {
    if extra.is_empty() {
        format!("{{ url = \"{url}\", name = \"{name}\" }}")
    } else {
        format!("{{ url = \"{url}\", name = \"{name}\", {extra} }}")
    }
}

/// Forget `instance`'s checkpoints on this machine, keeping the remote's:
/// `spawn --from-checkpoint` uses a checkpoint this machine has as it is, so
/// a test of bringing one in from the remote has to be without it.
fn only_on_the_remote(fixture: &Fixture, instance: &str) {
    let _ = std::fs::remove_dir_all(fixture.store.join(".newgit/checkpoints").join(instance));
}
