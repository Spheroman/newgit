//! The newgit remote: a Worker that keeps binding records and checkpoints
//! and mints Git credentials for a project's Artifacts repos (see
//! `docs/design/remote.md`).
//!
//! The rest of newgit talks to it through [`Remote`], so tests can stand in a
//! fake whose "repos" are local bare repositories. [`HttpRemote`] is the real
//! one.

use std::collections::BTreeMap;
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::{NewgitError, Result};
use crate::materializer::create_dir_all;
use crate::store::expand_home;

/// Where `newgit login` points when no project says otherwise.
pub const DEFAULT_REMOTE_URL: &str = "https://newgit.dev";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Me {
    pub login: String,
    pub kind: String,
    pub token_id: String,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
pub struct RepoLocation {
    pub repo: String,
    /// `None` when the repo does not exist yet.
    pub remote: Option<String>,
}

/// A project just created: `<owner>/<name>`, and one repo per tracker in Git.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CreatedProject {
    pub name: String,
    pub owner: String,
    /// `<owner>/<name>`: how every other call names it.
    pub key: String,
    /// Its Git endpoint, `https://<remote>/<owner>/<name>.git`.
    pub endpoint: String,
    /// The one write to the repo of each tracker in Git outside a merge: for pushing
    /// its existing history.
    pub seeds: Vec<SeedCredential>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SeedCredential {
    pub tracker: String,
    #[serde(flatten)]
    pub credential: RepoCredential,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Member {
    pub login: String,
}

/// A branch: one commit per tracker in Git.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RemoteBranch {
    pub name: String,
    pub list: std::collections::BTreeMap<String, String>,
}

/// A tag: a name for one root commit on root's `main`, with the index that
/// commit pins. It never moves.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RemoteTag {
    pub name: String,
    pub list: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub annotation: Option<crate::endpoint::TagAnnotation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectView {
    pub name: String,
    pub owner: String,
    pub key: String,
    pub endpoint: String,
    pub default_branch: String,
    pub members: Vec<Member>,
    pub branches: Vec<RemoteBranch>,
}

impl ProjectView {
    pub fn default_list(&self) -> Option<&std::collections::BTreeMap<String, String>> {
        self.branches
            .iter()
            .find(|branch| branch.name == self.default_branch)
            .map(|branch| &branch.list)
    }
}

/// A Git password for one repo, good for minutes.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RepoCredential {
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub remote: Option<String>,
    pub username: String,
    pub password: String,
    pub expires_at: String,
    /// Why the remote serves this repo's tracker narrower than its
    /// definition says, when it does (a fork held to its upstream's
    /// audience): said on a write, so the writer learns who will read it.
    #[serde(default)]
    pub capped: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteInstance {
    pub name: String,
    pub owner: String,
    #[serde(default)]
    pub agent: Option<String>,
    pub base_rev: String,
    #[serde(default)]
    pub head_rev: Option<String>,
    /// The trackers in Git it has forked: the ones it changed.
    #[serde(default)]
    pub forks: Vec<String>,
    /// Only its owner sees it until its work is merged.
    #[serde(default)]
    pub private: bool,
}

/// What registering an instance returns: its record, and the workspace's own
/// token — scoped to this instance, renewed by itself, revoked with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredInstance {
    pub instance: RemoteInstance,
    /// The project's Git endpoint: what the workspace's `origin` fetches.
    pub endpoint: String,
    pub token: String,
    pub token_id: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteCheckpoint {
    pub instance: String,
    pub id: String,
    pub created_by: String,
    #[serde(default)]
    pub agent: Option<String>,
    pub created_at: String,
    pub record: serde_json::Value,
}

/// A pull request: an instance's work proposed for a branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemotePull {
    pub number: u64,
    pub title: String,
    /// Left out of lists; only one pull request's own answer has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// `open`, `closed`, or `merged`.
    pub state: String,
    #[serde(default)]
    pub is_draft: bool,
    pub author: String,
    #[serde(default)]
    pub agent: Option<String>,
    /// The instance whose work it proposes; its latest push is the head.
    pub instance: String,
    /// The branch it proposes the work for.
    pub base_ref_name: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub closed_at: Option<String>,
    #[serde(default)]
    pub merged_by: Option<String>,
    /// The instance's latest push. Left out of lists; `None` once the
    /// instance is gone, or another has its name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<PullHead>,
}

/// Where a pull request's head is: a checkpoint, `spawn --from-checkpoint`'s
/// `<instance>/<checkpoint>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullHead {
    pub checkpoint: String,
    pub instance: String,
    pub id: String,
    pub created_by: String,
    #[serde(default)]
    pub agent: Option<String>,
    pub created_at: String,
    /// The commit the instance's workspace was at when it pushed.
    #[serde(default)]
    pub commit: Option<String>,
}

/// What `pr create` asks the remote for.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewPullRequest<'a> {
    pub instance: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<&'a str>,
    pub title: &'a str,
    pub body: &'a str,
    pub draft: bool,
    /// The commit the workspace is at: refused unless the remote has it as
    /// the instance's head, so nothing unpushed is proposed.
    pub head_rev: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub interval: u64,
    pub expires_in: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginPoll {
    Pending {
        interval: Option<u64>,
    },
    Done {
        login: String,
        token: String,
        token_id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Read,
    Write,
}

impl Scope {
    fn as_str(self) -> &'static str {
        match self {
            Scope::Read => "read",
            Scope::Write => "write",
        }
    }
}

/// Everything newgit asks of a remote. Methods take the project by name;
/// the token is the implementation's.
pub trait Remote: Send + Sync {
    fn url(&self) -> &str;
    fn me(&self) -> Result<Me>;
    /// Create `<you>/<name>` with one repo per tracker in Git in `trackers`.
    fn create_project(&self, name: &str, trackers: &[String]) -> Result<CreatedProject>;
    fn project(&self, project: &str) -> Result<ProjectView>;
    /// Create a branch from a list; refused if it exists (branches move by merge).
    fn create_branch(
        &self,
        project: &str,
        branch: &str,
        list: &std::collections::BTreeMap<String, String>,
    ) -> Result<()>;
    /// An instance's fork of one tracker in Git, made the first time it is asked for.
    fn fork(&self, project: &str, instance: &str, tracker: &str) -> Result<RepoLocation>;
    /// Create the repo of a tracker in Git carved after the project was, and
    /// the one write that seeds it.
    fn create_tracker_repo(&self, project: &str, tracker: &str) -> Result<SeedCredential>;
    /// Record that `tracker` here is `home` (`<owner>/<project>[/<path>]`)
    /// elsewhere: its repo is its home's, and the merge that adds it reads
    /// it there. Only who may add the tracker records it, and only a reader
    /// of its home.
    fn link_tracker(&self, project: &str, tracker: &str, home: &str) -> Result<()>;
    /// Start merging into `branch`, whose index must still be `base`, to
    /// make index `list`. The remote asks Git how each pin moves: a move
    /// forward along that tracker's own `main` needs only root's
    /// maintainers; any other needs that tracker's, and one off its `main`
    /// gets a write password for it. Root always gets one. Finishing must
    /// land exactly `list`.
    fn begin_merge(
        &self,
        project: &str,
        branch: &str,
        base: &std::collections::BTreeMap<String, String>,
        list: &std::collections::BTreeMap<String, String>,
        uploaded: bool,
    ) -> Result<BegunMerge>;
    /// Send `pack`, holding `commit` and what `tracker`'s repo lacks of it,
    /// before a merge begins: the remote pushes it to `commit`'s landing ref
    /// itself. So `begin` can read the merge's commits, and needs to hand
    /// out no write password. Too large, or a remote from before this:
    /// [`UploadRefused`], and the merge pushes with a password as before.
    fn upload_objects(&self, project: &str, tracker: &str, commit: &str, pack: &[u8])
    -> Result<()>;
    /// What the remote has not written down yet, read without rolling it
    /// up, and how its webhook pulls stand. `quick`: give up within seconds,
    /// for `newgit status`, which must not wait on the network.
    fn state(&self, project: &str, quick: bool) -> Result<RemoteState>;
    /// Land it: `branch`'s list moves from `base` to `list` in one
    /// compare-and-swap, the merge's only commit point. Root's branch then
    /// follows, and each of `moves` is made. Where it landed, and what
    /// could not follow.
    fn finish_merge(
        &self,
        project: &str,
        branch: &str,
        base: &std::collections::BTreeMap<String, String>,
        list: &std::collections::BTreeMap<String, String>,
        moves: &[RefMove],
    ) -> Result<LandedMerge>;
    /// Every tag, by name.
    fn tags(&self, project: &str) -> Result<Vec<RemoteTag>>;
    /// Tag root commit `root`, which must be on root's `main`, as `name`.
    /// The same tag again is answered as it is; another commit, or another
    /// annotation, is refused: a tag never moves.
    fn create_tag(
        &self,
        project: &str,
        name: &str,
        root: &str,
        annotation: Option<&crate::endpoint::TagAnnotation>,
    ) -> Result<RemoteTag>;
    fn add_member(&self, project: &str, login: &str) -> Result<bool>;
    fn remove_member(&self, project: &str, login: &str) -> Result<bool>;
    /// Delete the project: its repos, its record, and every token pinned to
    /// it. Owner only. Returns how many repos went with it.
    fn delete_project(&self, project: &str) -> Result<usize>;
    /// `private`: only its owner sees it until its work is merged.
    /// Register instance `name`, minting its token. With `adopt`, an
    /// instance of that name the caller already owns there (with the same
    /// privacy) is taken back instead of refused: what a machine whose
    /// project moved off this remote and back does. Its earlier tokens are
    /// revoked.
    fn register_instance(
        &self,
        project: &str,
        name: &str,
        base_rev: &str,
        private: bool,
        adopt: bool,
    ) -> Result<RegisteredInstance>;
    fn instance(&self, project: &str, name: &str) -> Result<RemoteInstance>;
    fn remove_instance(&self, project: &str, name: &str) -> Result<()>;
    fn credential(&self, project: &str, repo: &str, scope: Scope) -> Result<RepoCredential>;
    /// Several repos' passwords in one request, in order: each one, or the
    /// error it would have had alone.
    fn credentials(
        &self,
        project: &str,
        repos: &[String],
        scope: Scope,
    ) -> Result<Vec<Result<RepoCredential>>>;
    /// Save checkpoint `id`'s record; `head_rev`, when given, is the
    /// instance's head from now on, moved in the same request.
    fn put_checkpoint(
        &self,
        project: &str,
        instance: &str,
        id: &str,
        record: &serde_json::Value,
        head_rev: Option<&str>,
    ) -> Result<()>;
    fn checkpoint(&self, project: &str, instance: &str, id: &str) -> Result<RemoteCheckpoint>;
    fn checkpoints(&self, project: &str, instance: Option<&str>) -> Result<Vec<RemoteCheckpoint>>;
    fn revoke_token(&self, id: &str) -> Result<()>;
    /// An agent or instance token replaces itself; the old one is revoked.
    fn renew(&self) -> Result<(String, String)>;
    /// Open a pull request for an instance's pushed work.
    fn create_pull(&self, project: &str, new: &NewPullRequest<'_>) -> Result<RemotePull>;
    /// One pull request, its body and head included.
    fn pull(&self, project: &str, number: u64) -> Result<RemotePull>;
    /// Pull requests in `state` (`open`, `closed`, `merged`, `all`), most
    /// recently updated first.
    fn pulls(&self, project: &str, state: &str, limit: usize) -> Result<Vec<RemotePull>>;
}

type Cache<T> = std::sync::LazyLock<std::sync::RwLock<std::collections::HashMap<String, T>>>;

/// Who each token is, by remote and token, for this run.
static ME_CACHE: Cache<Me> = std::sync::LazyLock::new(Default::default);
/// Each project as last read, by remote and project, until a write.
static PROJECT_CACHE: Cache<ProjectView> = std::sync::LazyLock::new(Default::default);

fn read_cache<T>(
    cache: &'static Cache<T>,
) -> std::sync::RwLockReadGuard<'static, std::collections::HashMap<String, T>> {
    cache
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write_cache<T>(
    cache: &'static Cache<T>,
) -> std::sync::RwLockWriteGuard<'static, std::collections::HashMap<String, T>> {
    cache
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The real remote, over HTTPS.
pub struct HttpRemote {
    url: String,
    token: Option<String>,
    agent: ureq::Agent,
}

/// How often a merge's begin or finish asks again while the remote checks
/// it, unless the remote's `Retry-After` says otherwise.
const CHECK_POLL: Duration = Duration::from_secs(10);

/// How long a merge waits on the remote's check before giving up. The
/// remote counts a check running longer than 45 minutes as failed, so this
/// only ends a wait on a remote that never answers.
const CHECK_LIMIT: Duration = Duration::from_secs(60 * 60);

/// Requests that fail to arrive in a row while polling a check before the
/// wait gives up: one dropped connection should not cost a 40-minute check.
const CHECK_UNREACHABLE_TRIES: u32 = 3;

/// One answer from the remote.
struct Reply {
    status: u16,
    text: String,
    /// `Retry-After`, in seconds, when it sent one.
    retry_after: Option<u64>,
}

impl HttpRemote {
    pub fn new(url: &str, token: Option<String>) -> Self {
        let config = ureq::Agent::config_builder()
            // The remote's error bodies say why; read them rather than
            // turning every 4xx into an opaque transport error.
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(60)))
            .build();
        Self {
            url: url.trim_end_matches('/').to_owned(),
            token,
            agent: config.into(),
        }
    }

    pub fn start_login(&self) -> Result<DeviceCode> {
        self.send("POST", "/v1/login/device", None)
    }

    pub fn poll_login(&self, device_code: &str) -> Result<LoginPoll> {
        #[derive(Deserialize)]
        struct Poll {
            status: String,
            #[serde(default)]
            interval: Option<u64>,
            #[serde(default)]
            login: Option<String>,
            #[serde(default)]
            token: Option<String>,
            #[serde(default)]
            token_id: Option<String>,
            #[serde(default)]
            error: Option<String>,
        }
        let (status, text) = self.request(
            "POST",
            "/v1/login/poll",
            Some(serde_json::json!({ "device_code": device_code })),
        )?;
        let poll: Poll = parse(&text, status)?;
        match (poll.status.as_str(), poll.login, poll.token, poll.token_id) {
            ("pending", ..) => Ok(LoginPoll::Pending {
                interval: poll.interval,
            }),
            ("done", Some(login), Some(token), Some(token_id)) => Ok(LoginPoll::Done {
                login,
                token,
                token_id,
            }),
            _ => Err(NewgitError::Remote {
                status,
                message: poll.error.unwrap_or_else(|| "login failed".to_owned()),
            }),
        }
    }

    fn send<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<T> {
        let reply = self.request_with(method, path, body)?;
        if !(200..300).contains(&reply.status) {
            return Err(remote_error_on(method, path, reply.status, &reply.text));
        }
        parse(&reply.text, reply.status)
    }

    /// A call the remote may answer only after it has run Git over every
    /// tracker repo a merge moves: a merge's begin and finish. The first time
    /// a large history is there (t3code's 365 MiB), fetching it takes many
    /// minutes, so the remote runs the check in the background and answers
    /// `202 {"checking": true}` until it is done. This asks again, the same
    /// request, until it gets the real answer.
    fn send_checked<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: serde_json::Value,
    ) -> Result<T> {
        self.send_waiting(
            method,
            path,
            body,
            "checking the merge",
            "a first look at a large tracker takes several minutes",
        )
    }

    /// [`Self::send_checked`] for anything the remote answers `202` while it
    /// works: asked again until it is done, saying `doing` once a minute.
    fn send_waiting<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: serde_json::Value,
        doing: &str,
        why: &str,
    ) -> Result<T> {
        let started = std::time::Instant::now();
        let mut checking = false;
        let mut said_minutes = 0;
        let mut unreachable = 0;
        loop {
            let reply = match self.request_with(method, path, Some(body.clone())) {
                Ok(reply) => reply,
                // Once the check is under way, a request that did not arrive
                // is asked again: the check carries on without it.
                Err(error @ NewgitError::RemoteUnreachable { .. }) if checking => {
                    unreachable += 1;
                    if unreachable >= CHECK_UNREACHABLE_TRIES {
                        return Err(error);
                    }
                    std::thread::sleep(CHECK_POLL);
                    continue;
                }
                Err(error) => return Err(error),
            };
            unreachable = 0;
            if reply.status != 202 {
                if !(200..300).contains(&reply.status) {
                    return Err(remote_error_on(method, path, reply.status, &reply.text));
                }
                return parse(&reply.text, reply.status);
            }
            checking = true;
            let elapsed = started.elapsed();
            if elapsed >= CHECK_LIMIT {
                return Err(NewgitError::Remote {
                    status: reply.status,
                    message: format!(
                        "{} was still {doing} after {} minutes; it carries on there, so running this again picks it up",
                        self.host(),
                        CHECK_LIMIT.as_secs() / 60
                    ),
                });
            }
            let minutes = elapsed.as_secs() / 60;
            if minutes > said_minutes {
                said_minutes = minutes;
                eprintln!("{} is still {doing} ({minutes} min); {why}", self.host());
            }
            let wait = reply
                .retry_after
                .map_or(CHECK_POLL, |seconds| Duration::from_secs(seconds.min(60)));
            std::thread::sleep(wait);
        }
    }

    /// The remote's host, as people know it: `newgit.dev`.
    fn host(&self) -> &str {
        self.url
            .split_once("://")
            .map_or(self.url.as_str(), |(_, rest)| rest)
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<(u16, String)> {
        let reply = self.request_with(method, path, body)?;
        Ok((reply.status, reply.text))
    }

    fn request_with(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<Reply> {
        // Anything but a read, or a credential, may change a project: what
        // was read of one is read again.
        if method != "GET" && !path.ends_with("/credentials") {
            write_cache(&PROJECT_CACHE).clear();
        }
        let started = std::time::Instant::now();
        let reply = self.request_untimed(method, path, body);
        // `NEWGIT_TRACE=1`: each call to the remote and how long it took, as
        // `GIT_TRACE` says what Git ran. Method, path, and status only.
        if std::env::var_os("NEWGIT_TRACE").is_some_and(|value| !value.is_empty() && value != "0") {
            let status = reply
                .as_ref()
                .map_or_else(|_| "failed".to_owned(), |reply| reply.status.to_string());
            eprintln!(
                "newgit trace: {method} {path} {status} {}ms",
                started.elapsed().as_millis()
            );
        }
        reply
    }

    fn request_untimed(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<Reply> {
        let agent = &self.agent;
        let url = format!("{}{path}", self.url);
        let unreachable = |error: ureq::Error| NewgitError::RemoteUnreachable {
            url: self.url.clone(),
            detail: error.to_string(),
        };
        let auth = self.token.as_ref().map(|token| format!("Bearer {token}"));
        let mut response = match method {
            "GET" | "DELETE" => {
                let mut request = if method == "GET" {
                    agent.get(&url)
                } else {
                    agent.delete(&url)
                };
                if let Some(auth) = &auth {
                    request = request.header("authorization", auth);
                }
                request.call().map_err(unreachable)?
            }
            _ => {
                let mut request = if method == "PUT" {
                    agent.put(&url)
                } else {
                    agent.post(&url)
                };
                if let Some(auth) = &auth {
                    request = request.header("authorization", auth);
                }
                request
                    .send_json(body.unwrap_or_else(|| serde_json::json!({})))
                    .map_err(unreachable)?
            }
        };
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse().ok());
        let text = response.body_mut().read_to_string().map_err(unreachable)?;
        Ok(Reply {
            status,
            text,
            retry_after,
        })
    }
}

fn parse<T: DeserializeOwned>(text: &str, status: u16) -> Result<T> {
    serde_json::from_str(text).map_err(|error| NewgitError::Remote {
        status,
        message: format!(
            "unexpected response ({error}): {}",
            text.chars().take(200).collect::<String>()
        ),
    })
}

/// [`remote_error`], naming the call when the remote failed on its side: a
/// 5xx says nothing about which of a command's requests it was.
fn remote_error_on(method: &str, path: &str, status: u16, text: &str) -> NewgitError {
    match remote_error(status, text) {
        NewgitError::Remote { status, message } if status >= 500 => NewgitError::Remote {
            status,
            message: format!("{message} (on {method} {path})"),
        },
        error => error,
    }
}

fn remote_error(status: u16, text: &str) -> NewgitError {
    #[derive(Deserialize)]
    struct Body {
        error: String,
    }
    let message = serde_json::from_str::<Body>(text)
        .map(|body| body.error)
        .unwrap_or_else(|_| text.chars().take(200).collect());
    NewgitError::Remote { status, message }
}

/// A remote with no pull request routes (newgit.dev's Worker, or a `newgit
/// serve` from before them) answers 404 "no route": said as that, not as a
/// missing pull request.
fn no_pulls_here(error: NewgitError) -> NewgitError {
    match error {
        NewgitError::Remote {
            status: 404,
            message,
        } if message.contains("no route for") => NewgitError::Unsupported(
            "this remote has no pull requests yet: they are on `newgit serve`, not newgit.dev's Worker".to_owned(),
        ),
        error => error,
    }
}

/// A project's path: `<owner>/<name>`, each part encoded.
fn project_path(project: &str) -> String {
    project
        .split('/')
        .map(segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn segment(value: &str) -> String {
    // Names are already restricted to URL-safe characters; encode the rest
    // anyway so a stray one cannot change the route.
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

impl Remote for HttpRemote {
    fn url(&self) -> &str {
        &self.url
    }

    fn me(&self) -> Result<Me> {
        // Who a token is never changes: asked once per token per run.
        let key = format!("{} {}", self.url, self.token.as_deref().unwrap_or_default());
        if let Some(me) = read_cache(&ME_CACHE).get(&key) {
            return Ok(me.clone());
        }
        let me: Me = self.send("GET", "/v1/me", None)?;
        write_cache(&ME_CACHE).insert(key, me.clone());
        Ok(me)
    }

    fn create_project(&self, name: &str, trackers: &[String]) -> Result<CreatedProject> {
        self.send(
            "POST",
            "/v1/projects",
            Some(serde_json::json!({ "name": name, "trackers": trackers })),
        )
    }

    fn project(&self, project: &str) -> Result<ProjectView> {
        // Read once per run until something here changes the remote: a
        // checkpoint and the merge after it read the same project.
        let key = format!("{} {project}", self.url);
        if let Some(view) = read_cache(&PROJECT_CACHE).get(&key) {
            return Ok(view.clone());
        }
        let view: ProjectView = self.send(
            "GET",
            &format!("/v1/projects/{}", project_path(project)),
            None,
        )?;
        write_cache(&PROJECT_CACHE).insert(key, view.clone());
        Ok(view)
    }

    fn create_branch(
        &self,
        project: &str,
        branch: &str,
        list: &std::collections::BTreeMap<String, String>,
    ) -> Result<()> {
        let _: serde_json::Value = self.send(
            "PUT",
            &format!(
                "/v1/projects/{}/branches/{}",
                project_path(project),
                segment(branch)
            ),
            Some(serde_json::json!({ "list": list })),
        )?;
        Ok(())
    }

    fn create_tracker_repo(&self, project: &str, tracker: &str) -> Result<SeedCredential> {
        self.send(
            "POST",
            &format!("/v1/projects/{}/trackers", project_path(project)),
            Some(serde_json::json!({ "name": tracker })),
        )
    }

    fn link_tracker(&self, project: &str, tracker: &str, home: &str) -> Result<()> {
        let _: serde_json::Value = self.send(
            "POST",
            &format!("/v1/projects/{}/trackers", project_path(project)),
            Some(serde_json::json!({ "name": tracker, "link": home })),
        )?;
        Ok(())
    }

    fn begin_merge(
        &self,
        project: &str,
        branch: &str,
        base: &std::collections::BTreeMap<String, String>,
        list: &std::collections::BTreeMap<String, String>,
        uploaded: bool,
    ) -> Result<BegunMerge> {
        let body = serde_json::json!({ "base": base, "list": list, "uploaded": uploaded });
        let started: BegunMerge = self.send_checked(
            "POST",
            &format!(
                "/v1/projects/{}/branches/{}/merge",
                project_path(project),
                segment(branch)
            ),
            body,
        )?;
        Ok(started)
    }

    fn state(&self, project: &str, quick: bool) -> Result<RemoteState> {
        let path = format!("/v1/projects/{}/state", project_path(project));
        if !quick {
            return self.send("GET", &path, None);
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(3)))
            .build()
            .into();
        let mut request = agent.get(format!("{}{path}", self.url));
        if let Some(token) = &self.token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let unreachable = |error: ureq::Error| NewgitError::RemoteUnreachable {
            url: self.url.clone(),
            detail: error.to_string(),
        };
        let mut response = request.call().map_err(unreachable)?;
        let status = response.status().as_u16();
        let text = response.body_mut().read_to_string().map_err(unreachable)?;
        if !(200..300).contains(&status) {
            return Err(remote_error_on("GET", &path, status, &text));
        }
        parse(&text, status)
    }

    fn upload_objects(
        &self,
        project: &str,
        tracker: &str,
        commit: &str,
        pack: &[u8],
    ) -> Result<()> {
        let path = format!(
            "/v1/projects/{}/objects/{}/{commit}",
            project_path(project),
            segment(tracker)
        );
        let started = std::time::Instant::now();
        // Its own agent: a pack takes longer than the sixty seconds any
        // other request may.
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(10 * 60)))
            .build()
            .into();
        let mut request = agent
            .post(format!("{}{path}", self.url))
            .header("content-type", "application/x-git-packfile");
        if let Some(token) = &self.token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let unreachable = |error: ureq::Error| NewgitError::RemoteUnreachable {
            url: self.url.clone(),
            detail: error.to_string(),
        };
        let mut response = request.send(pack).map_err(unreachable)?;
        let status = response.status().as_u16();
        let text = response.body_mut().read_to_string().map_err(unreachable)?;
        if std::env::var_os("NEWGIT_TRACE").is_some_and(|value| !value.is_empty() && value != "0") {
            eprintln!(
                "newgit trace: POST {path} {status} {}ms ({} bytes)",
                started.elapsed().as_millis(),
                pack.len()
            );
        }
        if (200..300).contains(&status) {
            return Ok(());
        }
        // Too large for the Worker, or a remote without the route: the
        // merge pushes with a password instead.
        if status == 413 || status == 404 && text.contains("no route") {
            return Err(NewgitError::UploadRefused(status));
        }
        Err(remote_error_on("POST", &path, status, &text))
    }

    fn finish_merge(
        &self,
        project: &str,
        branch: &str,
        base: &std::collections::BTreeMap<String, String>,
        list: &std::collections::BTreeMap<String, String>,
        moves: &[RefMove],
    ) -> Result<LandedMerge> {
        let landed: LandedMerge = self.send_checked(
            "PUT",
            &format!(
                "/v1/projects/{}/branches/{}",
                project_path(project),
                segment(branch)
            ),
            serde_json::json!({ "base": base, "list": list, "moves": moves }),
        )?;
        Ok(landed)
    }

    fn fork(&self, project: &str, instance: &str, tracker: &str) -> Result<RepoLocation> {
        // The remote copies the tracker's repository into the fork in the
        // background (t3code's 365 MiB takes many minutes); it answers 202
        // until the copy is done.
        self.send_waiting(
            "POST",
            &format!(
                "/v1/projects/{}/instances/{}/trackers/{}/fork",
                project_path(project),
                segment(instance),
                segment(tracker)
            ),
            serde_json::json!({}),
            &format!("forking `{tracker}` for `{instance}`"),
            "the remote copies a tracker's repository the first time an instance changes it",
        )
    }

    fn add_member(&self, project: &str, login: &str) -> Result<bool> {
        #[derive(Deserialize)]
        struct Added {
            added: bool,
        }
        let added: Added = self.send(
            "POST",
            &format!("/v1/projects/{}/members", project_path(project)),
            Some(serde_json::json!({ "login": login })),
        )?;
        Ok(added.added)
    }

    fn remove_member(&self, project: &str, login: &str) -> Result<bool> {
        #[derive(Deserialize)]
        struct Removed {
            removed: bool,
        }
        let removed: Removed = self.send(
            "DELETE",
            &format!(
                "/v1/projects/{}/members/{}",
                project_path(project),
                segment(login)
            ),
            None,
        )?;
        Ok(removed.removed)
    }

    fn delete_project(&self, project: &str) -> Result<usize> {
        #[derive(Deserialize)]
        struct Deleted {
            repos_deleted: usize,
        }
        let deleted: Deleted = self.send(
            "DELETE",
            &format!("/v1/projects/{}", project_path(project)),
            None,
        )?;
        Ok(deleted.repos_deleted)
    }

    fn register_instance(
        &self,
        project: &str,
        name: &str,
        base_rev: &str,
        private: bool,
        adopt: bool,
    ) -> Result<RegisteredInstance> {
        #[derive(Deserialize)]
        struct Registered {
            #[serde(flatten)]
            instance: RemoteInstance,
            endpoint: String,
            token: String,
            token_id: String,
        }
        let registered: Registered = self.send(
            "POST",
            &format!("/v1/projects/{}/instances", project_path(project)),
            Some(serde_json::json!({
                "name": name, "base_rev": base_rev, "private": private, "adopt": adopt,
            })),
        )?;
        Ok(RegisteredInstance {
            instance: registered.instance,
            endpoint: registered.endpoint,
            token: registered.token,
            token_id: registered.token_id,
        })
    }

    fn instance(&self, project: &str, name: &str) -> Result<RemoteInstance> {
        self.send(
            "GET",
            &format!(
                "/v1/projects/{}/instances/{}",
                project_path(project),
                segment(name)
            ),
            None,
        )
    }

    fn tags(&self, project: &str) -> Result<Vec<RemoteTag>> {
        #[derive(Deserialize)]
        struct Tags {
            tags: Vec<RemoteTag>,
        }
        let tags: Tags = self.send(
            "GET",
            &format!("/v1/projects/{}/tags", project_path(project)),
            None,
        )?;
        Ok(tags.tags)
    }

    fn create_tag(
        &self,
        project: &str,
        name: &str,
        root: &str,
        annotation: Option<&crate::endpoint::TagAnnotation>,
    ) -> Result<RemoteTag> {
        // Whether the commit is on `main` may take the remote's Git to say,
        // for one far back in a long history.
        self.send_waiting(
            "PUT",
            &format!(
                "/v1/projects/{}/tags/{}",
                project_path(project),
                segment(name)
            ),
            serde_json::json!({ "root": root, "annotation": annotation }),
            "checking the tag",
            "a first look at a long history takes several minutes",
        )
    }

    fn remove_instance(&self, project: &str, name: &str) -> Result<()> {
        let _: serde_json::Value = self.send(
            "DELETE",
            &format!(
                "/v1/projects/{}/instances/{}",
                project_path(project),
                segment(name)
            ),
            None,
        )?;
        Ok(())
    }

    fn credential(&self, project: &str, repo: &str, scope: Scope) -> Result<RepoCredential> {
        self.send(
            "POST",
            &format!("/v1/projects/{}/credentials", project_path(project)),
            Some(serde_json::json!({ "repo": repo, "scope": scope.as_str() })),
        )
    }

    fn credentials(
        &self,
        project: &str,
        repos: &[String],
        scope: Scope,
    ) -> Result<Vec<Result<RepoCredential>>> {
        #[derive(Deserialize)]
        struct Answers {
            credentials: Vec<serde_json::Value>,
        }
        // The remote answers at most this many repos a request (a 400 past it).
        const AT_MOST: usize = 50;
        let mut answered = Vec::with_capacity(repos.len());
        for chunk in repos.chunks(AT_MOST) {
            let answers: Answers = self.send(
                "POST",
                &format!("/v1/projects/{}/credentials", project_path(project)),
                Some(serde_json::json!({ "repos": chunk, "scope": scope.as_str() })),
            )?;
            // Matched to the repos asked by position: an answer short of
            // them would leave a repo with someone else's password, or none.
            if answers.credentials.len() != chunk.len() {
                return Err(NewgitError::Remote {
                    status: 0,
                    message: format!(
                        "the remote answered {} credentials for {} repos asked",
                        answers.credentials.len(),
                        chunk.len()
                    ),
                });
            }
            answered.extend(answers.credentials);
        }
        Ok(answered
            .into_iter()
            .map(
                |answer| match answer.get("status").and_then(|status| status.as_u64()) {
                    Some(status) => Err(NewgitError::Remote {
                        status: status as u16,
                        message: answer
                            .get("error")
                            .and_then(|error| error.as_str())
                            .unwrap_or_default()
                            .to_owned(),
                    }),
                    None => serde_json::from_value(answer).map_err(|error| NewgitError::Remote {
                        status: 0,
                        message: format!(
                            "the remote answered a credential newgit cannot read: {error}"
                        ),
                    }),
                },
            )
            .collect())
    }

    fn put_checkpoint(
        &self,
        project: &str,
        instance: &str,
        id: &str,
        record: &serde_json::Value,
        head_rev: Option<&str>,
    ) -> Result<()> {
        let _: serde_json::Value = self.send(
            "PUT",
            &format!(
                "/v1/projects/{}/checkpoints/{}/{}",
                project_path(project),
                segment(instance),
                segment(id)
            ),
            Some(match head_rev {
                Some(head_rev) => serde_json::json!({ "record": record, "head_rev": head_rev }),
                None => serde_json::json!({ "record": record }),
            }),
        )?;
        Ok(())
    }

    fn checkpoint(&self, project: &str, instance: &str, id: &str) -> Result<RemoteCheckpoint> {
        self.send(
            "GET",
            &format!(
                "/v1/projects/{}/checkpoints/{}/{}",
                project_path(project),
                segment(instance),
                segment(id)
            ),
            None,
        )
    }

    fn checkpoints(&self, project: &str, instance: Option<&str>) -> Result<Vec<RemoteCheckpoint>> {
        #[derive(Deserialize)]
        struct List {
            checkpoints: Vec<RemoteCheckpoint>,
        }
        let query = instance
            .map(|name| format!("?instance={}", segment(name)))
            .unwrap_or_default();
        let list: List = self.send(
            "GET",
            &format!("/v1/projects/{}/checkpoints{query}", project_path(project)),
            None,
        )?;
        Ok(list.checkpoints)
    }

    fn revoke_token(&self, id: &str) -> Result<()> {
        let _: serde_json::Value =
            self.send("DELETE", &format!("/v1/tokens/{}", segment(id)), None)?;
        Ok(())
    }

    fn create_pull(&self, project: &str, new: &NewPullRequest<'_>) -> Result<RemotePull> {
        let body = serde_json::to_value(new).map_err(|error| NewgitError::Remote {
            status: 0,
            message: format!("could not encode the pull request: {error}"),
        })?;
        self.send(
            "POST",
            &format!("/v1/projects/{}/pulls", project_path(project)),
            Some(body),
        )
        .map_err(no_pulls_here)
    }

    fn pull(&self, project: &str, number: u64) -> Result<RemotePull> {
        self.send(
            "GET",
            &format!("/v1/projects/{}/pulls/{number}", project_path(project)),
            None,
        )
        .map_err(no_pulls_here)
    }

    fn pulls(&self, project: &str, state: &str, limit: usize) -> Result<Vec<RemotePull>> {
        #[derive(Deserialize)]
        struct List {
            pulls: Vec<RemotePull>,
        }
        let list: List = self
            .send(
                "GET",
                &format!(
                    "/v1/projects/{}/pulls?state={}&limit={limit}",
                    project_path(project),
                    segment(state)
                ),
                None,
            )
            .map_err(no_pulls_here)?;
        Ok(list.pulls)
    }

    fn renew(&self) -> Result<(String, String)> {
        #[derive(Deserialize)]
        struct Renewed {
            token: String,
            id: String,
        }
        let renewed: Renewed = self.send("POST", "/v1/tokens/renew", None)?;
        Ok((renewed.token, renewed.id))
    }
}

// ── Where tokens live ──────────────────────────────────────────────────────

/// A login, as `newgit login` saved it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedLogin {
    pub login: String,
    pub token: String,
    pub token_id: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct AuthFile {
    #[serde(default)]
    remotes: BTreeMap<String, SavedLogin>,
}

/// `~/.newgit/auth.toml`: one login per remote URL, readable by its owner only.
pub fn auth_path() -> Utf8PathBuf {
    expand_home(Utf8Path::new("~/.newgit/auth.toml"))
}

pub fn saved_login(url: &str) -> Result<Option<SavedLogin>> {
    Ok(read_auth(&auth_path())?
        .remotes
        .get(normalize(url))
        .cloned())
}

pub fn save_login(url: &str, login: SavedLogin) -> Result<()> {
    let path = auth_path();
    let mut file = read_auth(&path)?;
    file.remotes.insert(normalize(url).to_owned(), login);
    write_private(
        &path,
        &toml::to_string(&file).expect("auth file serializes"),
    )
}

pub fn forget_login(url: &str) -> Result<Option<SavedLogin>> {
    let path = auth_path();
    let mut file = read_auth(&path)?;
    let removed = file.remotes.remove(normalize(url));
    write_private(
        &path,
        &toml::to_string(&file).expect("auth file serializes"),
    )?;
    Ok(removed)
}

fn normalize(url: &str) -> &str {
    url.trim_end_matches('/')
}

fn read_auth(path: &Utf8Path) -> Result<AuthFile> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).map_err(|source| NewgitError::TomlRead {
            path: path.to_path_buf(),
            source,
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(AuthFile::default()),
        Err(source) => Err(NewgitError::io(path, source)),
    }
}

/// Write a secret: created owner-only, never readable by anyone else.
/// Staged under a name no other writer uses (this process, and a counter
/// within it) and renamed into place, so writers running at once never
/// truncate or move each other's staging file: each rename lands whole.
pub fn write_private(path: &Utf8Path, contents: &str) -> Result<()> {
    static STAGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        create_dir_all(parent)?;
    }
    let staging = Utf8PathBuf::from(format!(
        "{path}.{}.{}.tmp",
        std::process::id(),
        STAGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    {
        use std::io::Write as _;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options
            .open(&staging)
            .map_err(|source| NewgitError::io(&staging, source))?;
        file.write_all(contents.as_bytes())
            .map_err(|source| NewgitError::io(&staging, source))?;
    }
    std::fs::rename(&staging, path).map_err(|source| {
        let _ = std::fs::remove_file(&staging);
        NewgitError::io(path, source)
    })
}

/// Where a workspace keeps its own token: inside `.git/`, so it is never
/// committed or pushed, and goes when the workspace goes.
pub fn workspace_token_path(workspace: &Utf8Path) -> Utf8PathBuf {
    workspace.join(".git/newgit/token")
}

/// Beside the token, the remote that minted it: a token is only ever
/// sent to that remote.
pub fn workspace_token_url_path(workspace: &Utf8Path) -> Utf8PathBuf {
    workspace.join(".git/newgit/token-url")
}

/// The workspace's token, whichever remote minted it: for keeping it (an
/// eviction), never for sending it; [`workspace_token_for`] is that.
pub fn workspace_token(workspace: &Utf8Path) -> Result<Option<String>> {
    read_trimmed(&workspace_token_path(workspace))
}

/// The remote the workspace's token was minted by, when it says.
pub fn workspace_token_url(workspace: &Utf8Path) -> Result<Option<String>> {
    read_trimmed(&workspace_token_url_path(workspace))
}

/// The workspace's token, if it may be sent to `project` on the remote at
/// `url`. Two things must say so, on every read:
///
/// - the instance's own binding (its record in the store its marker names)
///   is to `project` on `url` ([`crate::branch::RemoteBinding::is_on`]),
///   so `[remote]` changing under an instance (a teammate's commit, an
///   edit, a `checkout`) never hands its token to the remote it names now;
/// - the token was minted by `url`. One from before newgit recorded who
///   minted it names nobody and is never trusted on its own: the binding
///   above vouches for it, since registration writes both, and it is
///   stamped `url`'s here. An instance with no binding has no token to send.
///
/// The token is read only after both say so, and both are read again
/// after it: registration elsewhere writes who minted it, then the token,
/// then the binding, so a token read in the middle of that is never taken
/// for the one the checks were about.
///
/// Anything else is `None`, and the caller acts as the login or refuses.
pub fn workspace_token_for(
    workspace: &Utf8Path,
    url: &str,
    project: &str,
) -> Result<Option<String>> {
    let bound_here = || -> Result<bool> {
        let Some((store_root, binding)) = workspace_instance(workspace)? else {
            return Ok(false);
        };
        let reported = reported_endpoint(&store_root, url, project);
        Ok(binding.is_some_and(|bound| bound.is_on(url, project, reported.as_deref())))
    };
    if !bound_here()? {
        return Ok(None);
    }
    let minted_by = workspace_token_url(workspace)?;
    if minted_by
        .as_deref()
        .is_some_and(|minted_by| normalize(minted_by) != normalize(url))
    {
        return Ok(None);
    }
    crate::evict::pause_point("workspace-token-read");
    let Some(token) = workspace_token(workspace)? else {
        return Ok(None);
    };
    if minted_by.is_none() {
        write_private(&workspace_token_url_path(workspace), normalize(url))?;
    }
    // Nothing moved under it: the same token, still `url`'s, beside a
    // binding still to `url`.
    let unchanged = workspace_token(workspace)?.as_deref() == Some(token.as_str())
        && workspace_token_url(workspace)?
            .is_some_and(|minted_by| normalize(&minted_by) == normalize(url))
        && bound_here()?;
    Ok(unchanged.then_some(token))
}

/// The store and the binding of the instance whose workspace is
/// `workspace`, read from its record: `None` when the workspace names no
/// instance (no marker, or a record since removed), and no binding when
/// that instance is registered nowhere.
pub fn workspace_instance(
    workspace: &Utf8Path,
) -> Result<Option<(Utf8PathBuf, Option<crate::branch::RemoteBinding>)>> {
    let marker_path = crate::materializer::workspace_marker_path(workspace);
    if !marker_path.is_file() {
        return Ok(None);
    }
    let marker: crate::materializer::WorkspaceMarker = crate::store::read_toml_at(&marker_path)?;
    match crate::store::MetadataStore::at(marker.store_root.clone()).find_branch(&marker.branch) {
        Ok(branch) => Ok(Some((marker.store_root, branch.remote))),
        Err(NewgitError::UnknownBranchInstance(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether the workspace holds a token `url` minted, or one from before
/// newgit recorded who minted it (which only a binding to `url` vouches
/// for, as [`workspace_token_for`] says). Reads only: nothing is stamped.
pub fn workspace_has_token_from(workspace: &Utf8Path, url: &str) -> Result<bool> {
    if workspace_token(workspace)?.is_none() {
        return Ok(false);
    }
    Ok(workspace_token_url(workspace)?
        .is_none_or(|minted_by| normalize(&minted_by) == normalize(url)))
}

/// What the remote at `url` named `project`'s Git endpoint when it was
/// linked here (`remote add`, `clone`, `init` joining): kept in the store's
/// `.newgit/local/`, never committed, so only that remote's own word says
/// it. Behind a TLS proxy, or with serve's `--url` set to another name than
/// the one clients use, it is not `<url>/<project>.git`.
#[derive(Debug, Serialize, Deserialize)]
struct ReportedEndpoint {
    url: String,
    project: String,
    endpoint: String,
}

fn reported_endpoint_path(store_root: &Utf8Path) -> Utf8PathBuf {
    store_root.join(".newgit/local/remote-endpoint.toml")
}

/// The endpoint the remote at `url` reported for `project` when it was
/// linked here, if it was that remote and that project: anything recorded
/// for another is not this one's word.
pub fn reported_endpoint(store_root: &Utf8Path, url: &str, project: &str) -> Option<String> {
    let text = std::fs::read_to_string(reported_endpoint_path(store_root)).ok()?;
    let reported: ReportedEndpoint = toml::from_str(&text).ok()?;
    (normalize(&reported.url) == normalize(url) && reported.project == project)
        .then_some(reported.endpoint)
}

/// Keep what the remote at `url` reported as `project`'s Git endpoint.
pub fn record_reported_endpoint(
    store_root: &Utf8Path,
    url: &str,
    project: &str,
    endpoint: &str,
) -> Result<()> {
    let text = toml::to_string(&ReportedEndpoint {
        url: normalize(url).to_owned(),
        project: project.to_owned(),
        endpoint: endpoint.to_owned(),
    })
    .map_err(|error| NewgitError::Unsupported(format!("recording the endpoint: {error}")))?;
    write_private(&reported_endpoint_path(store_root), &text)
}

/// Keep `token`, minted by `url`, as the workspace's own.
pub fn write_workspace_token(workspace: &Utf8Path, url: &str, token: &str) -> Result<()> {
    write_private(&workspace_token_url_path(workspace), normalize(url))?;
    write_private(&workspace_token_path(workspace), token)
}

/// Forget the workspace's token, and which remote minted it.
pub fn remove_workspace_token(workspace: &Utf8Path) -> Result<()> {
    for path in [
        workspace_token_path(workspace),
        workspace_token_url_path(workspace),
    ] {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => return Err(NewgitError::io(&path, source)),
        }
    }
    Ok(())
}

fn read_trimmed(path: &Utf8Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text.trim().to_owned()).filter(|text| !text.is_empty())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(NewgitError::io(path, source)),
    }
}

/// Git's `Authorization` header for a repo credential, for one command.
/// A merge the remote began: a write password for each repo it may push to,
/// and where it lands.
#[derive(Debug, Clone, Deserialize)]
pub struct BegunMerge {
    pub credentials: Vec<SeedCredential>,
    /// The trackers whose refs this merge may ask to move. Empty from a
    /// remote that does not say, which hands a password for each instead.
    #[serde(default)]
    pub writes: Vec<String>,
    /// The lowest tracker covering everything the merge touches; the
    /// trackers above it roll up to it. None from a remote before anchors.
    #[serde(default)]
    pub anchor: Option<String>,
}

/// What a remote has not written down yet, and its webhook pulls
/// (`GET /v1/projects/<p>/state`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RemoteState {
    #[serde(default)]
    pub branches: Vec<BranchState>,
    #[serde(default)]
    pub pulls: Vec<PullState>,
    #[serde(default)]
    pub ended: Vec<PullEnded>,
    /// How each export target's mirror stands, from a remote that exports
    /// (`newgit serve`); none from one that leaves exports to the client.
    #[serde(default)]
    pub exports: Vec<ExportState>,
}

/// One export target's mirror, as the remote that pushes it says.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportState {
    pub target: String,
    /// `up to date`, `behind`, or `failing`.
    pub state: String,
    /// Landings on the project since its last export finished.
    #[serde(default)]
    pub behind: u64,
    #[serde(default)]
    pub failures: u32,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub retry_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchState {
    pub name: String,
    /// Per parent, how many moves below it are not rolled up yet.
    #[serde(default)]
    pub pending: std::collections::BTreeMap<String, usize>,
    pub rollup_failed: Option<Failed>,
    /// Pinned trackers whose own `main` moved on past the pin.
    #[serde(default)]
    pub pinned: Vec<HeldPin>,
}

/// A pinned tracker held behind its own `main`: promoting it is moving the pin.
#[derive(Debug, Clone, Deserialize)]
pub struct HeldPin {
    pub tracker: String,
    pub pin: String,
    pub main: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Failed {
    pub at: String,
    pub why: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullState {
    pub target: String,
    pub commit: String,
    pub queued_at: String,
    pub attempts: u32,
    pub last_error: Option<String>,
    /// What it is doing: `queued` behind another, `looking`, `asking
    /// GitHub`, `landing`, `tagging`. None from a remote that does not say.
    #[serde(default)]
    pub step: Option<String>,
    /// Waiting out a failure until then.
    #[serde(default)]
    pub retry_at: Option<String>,
    /// Why GitHub could not say which pull request the commit came from,
    /// while it is asked again.
    #[serde(default)]
    pub lookup_failed: Option<String>,
    /// Nothing was moving the queue on; reading the state started it again.
    #[serde(default)]
    pub stalled: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PullEnded {
    pub target: String,
    pub commit: String,
    pub outcome: String,
    pub why: Option<String>,
    pub at: String,
    /// The tag it was the pull of, for a tag made on the mirror: a pull of
    /// its own, beside the pull of the commit it names.
    #[serde(default)]
    pub tag: Option<String>,
}

impl RemoteState {
    /// What a person should know, one line each: what is not written down
    /// (and why, when rolling it up failed), pulls waiting or failing, and
    /// pulls refused or given up. Nothing when all is written down.
    pub fn notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        for branch in &self.branches {
            for (parent, count) in &branch.pending {
                let changes = if *count == 1 { "change" } else { "changes" };
                let mut note = format!(
                    "`{}`: `{}` has {count} {changes} below it not rolled up yet",
                    branch.name,
                    parent.split("__").collect::<Vec<_>>().join("/")
                );
                match &branch.rollup_failed {
                    Some(failed) => note.push_str(&format!(
                        "; its last roll-up failed ({}), so reads serve its last commit",
                        failed.why
                    )),
                    None => note.push_str(" (the next read, or the sweep, writes it down)"),
                }
                notes.push(note);
            }
        }
        for branch in &self.branches {
            for held in &branch.pinned {
                notes.push(format!(
                    "`{}`: `{}` is pinned at {}; its own `main` is at {} (moving the pin promotes it)",
                    branch.name,
                    held.tracker.split("__").collect::<Vec<_>>().join("/"),
                    short_commit(&held.pin),
                    short_commit(&held.main)
                ));
            }
        }
        for pull in &self.pulls {
            let mut parts = Vec::new();
            match pull.step.as_deref() {
                Some("looking") => parts.push("looking at the mirror".to_owned()),
                Some("asking GitHub") => {
                    parts.push("asking GitHub which pull request it came from".to_owned())
                }
                Some("queued") => parts.push("behind another".to_owned()),
                Some(step) => parts.push(step.to_owned()),
                None => {}
            }
            if let Some(why) = &pull.last_error {
                parts.push(if pull.attempts > 0 {
                    let attempts = if pull.attempts == 1 {
                        "attempt"
                    } else {
                        "attempts"
                    };
                    format!("{} failed {attempts}; last: {why}", pull.attempts)
                } else {
                    format!("last: {why}")
                });
            }
            if let Some(why) = &pull.lookup_failed {
                parts.push(format!(
                    "GitHub could not say ({why}), so it waits and asks again"
                ));
            }
            if let Some(at) = &pull.retry_at {
                parts.push(format!("tried again at {at}"));
            }
            if pull.stalled {
                parts.push("nothing was moving it on; asking for this started it again".to_owned());
            }
            let mut note = format!(
                "the webhook's pull from `{}` at {} is waiting",
                pull.target,
                short_commit(&pull.commit)
            );
            if !parts.is_empty() {
                note.push_str(&format!(" ({})", parts.join("; ")));
            }
            notes.push(note);
        }
        // Per target, what was refused or given up since its last pull that
        // landed or found its commit on `main` already: that one says the
        // trouble is over. A redelivery refused again is said once.
        let mut troubles: std::collections::BTreeMap<&str, Vec<&PullEnded>> =
            std::collections::BTreeMap::new();
        for ended in &self.ended {
            let since = troubles.entry(ended.target.as_str()).or_default();
            if ended.outcome == "refused" || ended.outcome == "gave up" {
                since.retain(|earlier| earlier.commit != ended.commit || earlier.tag != ended.tag);
                since.push(ended);
            } else {
                since.clear();
            }
        }
        for export in &self.exports {
            let landings = if export.behind == 1 {
                "landing"
            } else {
                "landings"
            };
            match export.state.as_str() {
                "failing" => {
                    let mut note = format!(
                        "the export to `{}` is failing ({} {}): {}",
                        export.target,
                        export.failures,
                        if export.failures == 1 {
                            "attempt"
                        } else {
                            "attempts"
                        },
                        export.last_error.as_deref().unwrap_or("no reason given")
                    );
                    if export.behind > 0 {
                        note.push_str(&format!("; it is {} {landings} behind", export.behind));
                    }
                    if let Some(at) = &export.retry_at {
                        note.push_str(&format!("; tried again at {at}"));
                    }
                    notes.push(note);
                }
                "behind" => notes.push(format!(
                    "the export to `{}` is {} {landings} behind (exporting)",
                    export.target, export.behind
                )),
                _ => {}
            }
        }
        for ended in troubles.values().flatten() {
            notes.push(format!(
                "the webhook's pull from `{}` at {} {} ({}): {}",
                ended.target,
                short_commit(&ended.commit),
                if ended.outcome == "refused" {
                    "was refused"
                } else {
                    "gave up"
                },
                ended.at,
                ended.why.as_deref().unwrap_or("no reason given")
            ));
        }
        notes
    }
}

fn short_commit(commit: &str) -> &str {
    &commit[..commit.len().min(12)]
}

/// A merge the remote landed.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LandedMerge {
    /// What could not follow the landing.
    #[serde(default)]
    pub behind: Vec<String>,
    /// Where it landed, worked out once its commits were there to read.
    /// None from a remote that does not say.
    #[serde(default)]
    pub anchor: Option<String>,
    /// The branch had moved since the merge's base, and the remote merged
    /// onto what it is now: what landed is not the merge's own index.
    #[serde(default)]
    pub merged: bool,
}

/// Where a merge's commit waits in a tracker's repo until the remote lands
/// it: objects first, then the list moves, then the branches follow.
pub fn landing_ref(commit: &str) -> String {
    format!("refs/newgit/landing/{commit}")
}

/// A branch of a tracker's repo a merge asks the remote to move once it has
/// landed: by compare-and-swap on `old` (none: absent), to a commit already
/// at its landing ref.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefMove {
    pub tracker: String,
    pub branch: String,
    pub old: Option<String>,
    pub new: String,
}

pub fn basic_auth_header(credential: &RepoCredential) -> String {
    use base64_lite::encode;
    format!(
        "Authorization: Basic {}",
        encode(format!("{}:{}", credential.username, credential.password).as_bytes())
    )
}

/// Standard base64, which Basic auth wants. Small enough not to need a crate.
mod base64_lite {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub fn encode(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let n = (u32::from(chunk[0]) << 16)
                | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
                | u32::from(*chunk.get(2).unwrap_or(&0));
            for (index, shift) in [18, 12, 6, 0].into_iter().enumerate() {
                if index <= chunk.len() {
                    out.push(ALPHABET[((n >> shift) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    /// URL-safe, unpadded — how newgit tokens encode their payload.
    pub fn decode_url(text: &str) -> Option<Vec<u8>> {
        let mut bits = 0u32;
        let mut count = 0;
        let mut out = Vec::with_capacity(text.len() * 3 / 4);
        for byte in text.bytes() {
            let value = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'-' | b'+' => 62,
                b'_' | b'/' => 63,
                b'=' => continue,
                _ => return None,
            };
            bits = (bits << 6) | u32::from(value);
            count += 6;
            if count >= 8 {
                count -= 8;
                out.push((bits >> count) as u8);
                bits &= (1 << count) - 1;
            }
        }
        Some(out)
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn decodes_what_it_encodes() {
            for input in ["", "f", "fo", "foo", "foob", "{\"exp\":1791250317}"] {
                let encoded = super::encode(input.as_bytes())
                    .trim_end_matches('=')
                    .replace('+', "-")
                    .replace('/', "_");
                assert_eq!(
                    super::decode_url(&encoded).as_deref(),
                    Some(input.as_bytes())
                );
            }
        }

        #[test]
        fn matches_rfc_4648_vectors() {
            for (input, expected) in [
                ("", ""),
                ("f", "Zg=="),
                ("fo", "Zm8="),
                ("foo", "Zm9v"),
                ("foob", "Zm9vYg=="),
                ("fooba", "Zm9vYmE="),
                ("foobar", "Zm9vYmFy"),
            ] {
                assert_eq!(super::encode(input.as_bytes()), expected);
            }
        }
    }
}

/// When a newgit token expires (unix seconds), read from its own payload. The
/// signature is the server's to check; this only decides when to renew.
pub fn token_expiry(token: &str) -> Option<i64> {
    let body = token.strip_prefix("ngt_")?.split('.').next()?;
    let bytes = base64_lite::decode_url(body)?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    claims.get("exp")?.as_i64()
}

/// The workspace enclosing `start`, if it has its own token for `project`
/// on `url` ([`workspace_token_for`]): the nearest ancestor with
/// `.git/newgit/token`. One whose token is another remote's, or whose
/// instance is bound to another, has none.
pub fn enclosing_workspace_token(
    start: &Utf8Path,
    url: &str,
    project: &str,
) -> Result<Option<(Utf8PathBuf, String)>> {
    let mut dir = Some(start);
    while let Some(current) = dir {
        if workspace_token_path(current).is_file() {
            return Ok(workspace_token_for(current, url, project)?
                .map(|token| (current.to_path_buf(), token)));
        }
        dir = current.parent();
    }
    Ok(None)
}

/// Renew a workspace token when it has less than this left.
pub const RENEW_WITHIN_SECONDS: i64 = 2 * 24 * 60 * 60;

/// A client for the workspace's own token, renewing (and saving) it first
/// when it is close to expiry. Renewal revokes the replaced token.
pub fn workspace_remote(url: &str, workspace: &Utf8Path, token: String) -> Result<HttpRemote> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default();
    let due = token_expiry(&token).is_none_or(|exp| exp - now < RENEW_WITHIN_SECONDS);
    let remote = HttpRemote::new(url, Some(token));
    if !due {
        return Ok(remote);
    }
    let (renewed, _) = remote.renew()?;
    write_workspace_token(workspace, url, &renewed)?;
    Ok(HttpRemote::new(url, Some(renewed)))
}

/// A client for the saved login of `url`.
pub fn login_remote(url: &str) -> Result<HttpRemote> {
    let login = saved_login(url)?.ok_or_else(|| NewgitError::NotLoggedIn(url.to_owned()))?;
    Ok(HttpRemote::new(url, Some(login.token)))
}

/// Whose credential an operation runs on.
#[derive(Debug, Clone, Copy)]
pub enum Acting<'a> {
    /// The saved login: for what only a person does (spawn, remove).
    Login,
    /// A workspace's own token when it has one, else the login: for what an
    /// instance does to itself (push, checkpoint). A sandbox holding only the
    /// workspace token can still do all of it.
    Workspace(&'a Utf8Path),
}

type Connect = dyn Fn(Acting<'_>) -> Result<Box<dyn Remote>> + Send + Sync;

/// A project's link to its remote: which project, where, and how to get a
/// client acting as someone. Tests build one over a fake [`Remote`].
pub struct RemoteLink {
    pub project: String,
    pub url: String,
    /// The endpoint this remote reported for the project when it was
    /// linked here ([`reported_endpoint`]), if it was recorded.
    pub reported: Option<String>,
    connect: Box<Connect>,
}

impl std::fmt::Debug for RemoteLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteLink")
            .field("project", &self.project)
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

impl RemoteLink {
    pub fn new(
        project: impl Into<String>,
        url: impl Into<String>,
        connect: impl Fn(Acting<'_>) -> Result<Box<dyn Remote>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            project: project.into(),
            url: url.into(),
            reported: None,
            connect: Box::new(connect),
        }
    }

    /// This link, knowing the endpoint its remote reported for the project.
    #[must_use]
    pub fn reporting(mut self, reported: Option<String>) -> Self {
        self.reported = reported;
        self
    }

    /// Whether `binding` is to this project on this remote
    /// ([`crate::branch::RemoteBinding::is_on`]).
    pub fn holds(&self, binding: &crate::branch::RemoteBinding) -> bool {
        binding.is_on(&self.url, &self.project, self.reported.as_deref())
    }

    /// The URLs Git reaches this remote's project at, each one this remote
    /// named: its URL, the endpoint it reported when linked here, and
    /// `binding`'s endpoint when the binding is on this remote. Behind a
    /// proxy they name different hosts, and each is this remote's.
    pub fn own_urls(&self, binding: Option<&crate::branch::RemoteBinding>) -> Vec<String> {
        let mut urls = vec![self.url.clone()];
        urls.extend(self.reported.clone());
        urls.extend(
            binding
                .filter(|binding| self.holds(binding))
                .map(|binding| binding.endpoint.clone()),
        );
        urls
    }

    /// The real remote over HTTPS.
    pub fn http(project: &str, url: &str) -> Self {
        let base = url.trim_end_matches('/').to_owned();
        let key = project.to_owned();
        Self::new(
            project,
            base.clone(),
            move |acting| -> Result<Box<dyn Remote>> {
                match acting {
                    Acting::Workspace(workspace) => {
                        match workspace_token_for(workspace, &base, &key)? {
                            Some(token) => Ok(Box::new(workspace_remote(&base, workspace, token)?)),
                            None => Ok(Box::new(login_remote(&base)?)),
                        }
                    }
                    Acting::Login => Ok(Box::new(login_remote(&base)?)),
                }
            },
        )
    }

    pub fn connect(&self, acting: Acting<'_>) -> Result<Box<dyn Remote>> {
        (self.connect)(acting)
    }

    /// The project's Git endpoint, as this client names it.
    pub fn endpoint(&self) -> String {
        format!("{}/{}.git", self.url.trim_end_matches('/'), self.project)
    }
}

#[cfg(test)]
mod credential_requests {
    use super::{HttpRemote, Remote as _, Scope};
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};

    /// A remote on a local port that answers every credentials request with
    /// `answer(asked)` repos' worth, and says how many each asked.
    fn remote(answer: fn(usize) -> usize) -> (HttpRemote, std::sync::mpsc::Receiver<usize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let (sent, asked) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let repos = body["repos"].as_array().map_or(0, Vec::len);
                let _ = sent.send(repos);
                let (status, reply) = if repos > 50 {
                    (400, serde_json::json!({ "error": "at most 50 repos" }))
                } else {
                    let credentials: Vec<serde_json::Value> = (0..answer(repos))
                        .map(|n| serde_json::json!({ "repo": format!("r{n}"), "remote": "u", "username": "x", "password": "p", "expires_at": "2099-01-01T00:00:00Z" }))
                        .collect();
                    (200, serde_json::json!({ "credentials": credentials }))
                };
                let text = reply.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                    text.len()
                );
            }
        });
        (HttpRemote::new(&url, Some("t".to_owned())), asked)
    }

    #[test]
    fn more_than_fifty_repos_go_in_requests_of_fifty() {
        let (remote, asked) = remote(|asked| asked);
        let repos: Vec<String> = (0..120).map(|n| format!("o.p.t.t{n}")).collect();
        let answers = remote
            .credentials("o/p", &repos, Scope::Read)
            .expect("answered");
        assert_eq!(answers.len(), 120);
        assert!(answers.iter().all(Result::is_ok));
        assert_eq!(asked.try_iter().collect::<Vec<_>>(), [50, 50, 20]);
        // None asked, nothing sent.
        assert!(
            remote
                .credentials("o/p", &[], Scope::Read)
                .expect("none")
                .is_empty()
        );
        assert!(asked.try_iter().next().is_none());
    }

    #[test]
    fn an_answer_short_of_the_repos_asked_is_refused() {
        let (remote, _) = remote(|asked| asked - 1);
        let repos: Vec<String> = (0..3).map(|n| format!("o.p.t.t{n}")).collect();
        let error = remote
            .credentials("o/p", &repos, Scope::Read)
            .expect_err("short");
        assert!(
            error
                .to_string()
                .contains("answered 2 credentials for 3 repos"),
            "{error}"
        );
    }
}
