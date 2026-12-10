//! Encrypting trackers outside Git to their audience (#338): who a capture
//! is encrypted to, checking a rev against that before it is published, and
//! publishing `main` without overwriting what this machine has not seen.
//! The age and Git side is in [`crate::crypt`] and [`crate::tracker_repo`].
//!
//! Recipients are computed, never read back. They are the members the
//! audience names, as the remote lists them (the remote is the membership
//! authority), by the keys GitHub publishes for each. This machine keeps the
//! last list it read in `.newgit/local/audience.json`, so a capture with no
//! network still encrypts to someone. Nothing is sent until the list has
//! been read again and every commit the remote does not have yet has been
//! checked against it: one encrypted to anyone else (a member removed since,
//! for instance) is made again, encrypted to the members as they are now, on
//! the last commit the remote has, and the stale one is never sent. A
//! removed member keeps whatever the remote held while they were a member,
//! and nothing captured after their removal reaches the remote encrypted to
//! them.
//!
//! A workspace path at which this machine has held encrypted content is
//! never captured or sent unencrypted just because a definition (which
//! arrives through `access`, `newgit merge main`, and `pull`) now puts it in
//! a `public` tracker or a tracker in Git, whatever that tracker is called:
//! that waits for `newgit tracker allow-plaintext <path>` on this machine.
//! It is a confirmation, not a boundary: anything that can run commands in
//! the workspace can run that one too. A machine that has never held the
//! content has nothing to hold back. It knows paths (compared case-folded),
//! not content: the same content copied or moved to another path is not
//! held back.

use std::collections::BTreeMap;

use camino::Utf8PathBuf;
use serde::{Deserialize, Serialize};

use super::{BranchManager, tracker_repo};
use crate::branch::BranchInstance;
use crate::crypt::{Recipient, Recipients};
use crate::error::{NewgitError, Result};
use crate::remote::{Acting, Scope, basic_auth_header};
use crate::source::GitSource;
use crate::tracker::TrackerDefinition;
use crate::tracker_repo::Branch;

/// `main` of one tracker, encrypted again to its audience as it is now.
#[derive(Debug, Clone)]
pub struct Reencrypted {
    pub tracker: String,
    /// Whether it has a `main` at all (on the remote or here).
    pub merged: bool,
    /// The new `main`, or `None` when `main` was already encrypted to
    /// exactly these recipients (or there is none, or it failed).
    pub rev: Option<String>,
    /// Who it is encrypted to now.
    pub recipients: Recipients,
    /// The set this machine last encrypted it to, when that was another.
    pub previous: Option<Recipients>,
    /// Members of its audience with no key age can encrypt to.
    pub keyless: Vec<String>,
    /// Why it was not re-encrypted, when it was not.
    pub error: Option<String>,
}

/// The key [`BranchManager::audience_failures`] keeps a failure to reach the
/// remote or GitHub at all under: no audience is spelled this way.
pub(super) const UNREACHABLE: &str = "\0unreachable";

/// A failed audience read, kept to answer again with the same error.
#[derive(Debug)]
pub(super) enum Failed {
    Remote { status: u16, message: String },
    WrongIdentity(String),
    Encryption(String),
    Other(String),
}

impl Failed {
    fn of(error: &NewgitError) -> Self {
        match error {
            NewgitError::Remote { status, message } => Self::Remote {
                status: *status,
                message: message.clone(),
            },
            NewgitError::WrongIdentity { message, .. } => Self::WrongIdentity(message.clone()),
            NewgitError::Encryption { message, .. } => Self::Encryption(message.clone()),
            other => Self::Other(other.to_string()),
        }
    }

    /// The same error again, for `tracker`.
    fn again(&self, tracker: &str) -> NewgitError {
        match self {
            Self::Remote { status, message } => NewgitError::Remote {
                status: *status,
                message: message.clone(),
            },
            Self::WrongIdentity(message) => NewgitError::WrongIdentity {
                tracker: tracker.to_owned(),
                message: message.clone(),
            },
            Self::Encryption(message) => NewgitError::Encryption {
                tracker: tracker.to_owned(),
                message: message.clone(),
            },
            Self::Other(message) => NewgitError::Unsupported(message.clone()),
        }
    }
}

/// Why a tracker's content could not be encrypted in this command.
#[derive(Debug, Clone)]
pub(super) struct Unsealed {
    pub why: String,
    /// Whether sending it is refused outright, rather than waited out.
    pub refused: bool,
}

/// Who a tracker's audience is right now.
#[derive(Debug, Clone)]
pub(super) struct Audience {
    pub recipients: Recipients,
    pub keyless: Vec<String>,
}

/// Whether the member list has to be read from the remote now, or may come
/// from what this machine last read when the remote cannot be reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fresh {
    /// Before anything is published.
    Required,
    /// For a capture, which publishes nothing by itself.
    Preferred,
}

/// What this machine last read of the project's members and their keys,
/// and the set it last encrypted each tracker to. Written only by this
/// machine, from the remote and GitHub; never from a tracker's tree.
#[derive(Debug, Default, Serialize, Deserialize)]
struct AudienceCache {
    #[serde(default)]
    members: Option<Vec<String>>,
    #[serde(default)]
    me: Option<String>,
    /// Usable keys by login.
    #[serde(default)]
    keys: BTreeMap<String, Vec<String>>,
    /// The recipients each tracker was last encrypted to here, as
    /// [`Recipients::to_text`] writes them.
    #[serde(default)]
    used: BTreeMap<String, String>,
}

/// Who `recipients` are, each login with its keys' fingerprints, and loudly
/// what changed when `previous` was another set: what is printed wherever a
/// tracker's recipients are.
pub fn describe_recipients(
    tracker: &str,
    recipients: &Recipients,
    previous: Option<&Recipients>,
) -> String {
    let listing = recipients.listing("    ");
    match previous {
        Some(previous) => format!(
            "  CHANGED: `{tracker}` is now encrypted to a different set than this machine last \
             used. Check each key against `ssh-keygen -lf` on its owner's machine:\n{}\n  now:\n{listing}",
            recipients.changes_from(previous, "    ")
        ),
        None => format!("  `{tracker}` is encrypted to:\n{listing}"),
    }
}

impl BranchManager {
    fn audience_cache_path(&self) -> Utf8PathBuf {
        let store = &self.store.paths().tracker_store;
        store
            .parent()
            .map_or_else(|| store.clone(), camino::Utf8Path::to_path_buf)
            .join("audience.json")
    }

    fn load_audience_cache(&self) -> AudienceCache {
        std::fs::read_to_string(self.audience_cache_path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn save_audience_cache(&self, cache: &AudienceCache) -> Result<()> {
        let text = serde_json::to_string_pretty(cache).map_err(|error| NewgitError::Remote {
            status: 0,
            message: format!("could not write the audience cache: {error}"),
        })?;
        crate::remote::write_private(&self.audience_cache_path(), &text)
    }

    /// Forget the member lists read in this process: after `members add`
    /// or `remove` changed them.
    pub(super) fn forget_audiences(&self) {
        self.audiences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// Who `definition`'s audience is: its logins from the remote (the
    /// members for `project-devs`, the caller for `user`, the one named for
    /// `user:<login>`), each by its usable GitHub keys. Read once per
    /// process. With [`Fresh::Preferred`], what this machine last read when
    /// the remote or GitHub cannot be reached. Refused when nobody in it
    /// has a key: content encrypted to no one would be lost, and content
    /// left in plaintext would be a lie.
    pub(super) fn audience_of(
        &self,
        definition: &TrackerDefinition,
        branch: Option<&BranchInstance>,
        fresh: Fresh,
    ) -> Result<Audience> {
        let failed = |message: String| NewgitError::Encryption {
            tracker: definition.name.clone(),
            message,
        };
        let memo = self
            .audiences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&definition.audience)
            .cloned();
        let audience = match memo {
            Some(audience) => audience,
            None => match self
                .failed_audience(definition)
                .map_or_else(|| self.read_audience(definition, branch), Err)
                .inspect_err(|error| self.remember_failed_audience(definition, error))
            {
                Ok(audience) => {
                    self.audiences
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(definition.audience.clone(), audience.clone());
                    audience
                }
                Err(error) if fresh == Fresh::Preferred => {
                    let Some(audience) = self.cached_audience(definition) else {
                        return Err(error);
                    };
                    eprintln!(
                        "warning: could not read who `{}` is for ({error}); encrypting to the \
                         members and keys this machine last read. They are read again, and \
                         the rev encrypted again if they changed, before anything is sent",
                        definition.name
                    );
                    audience
                }
                Err(error) => return Err(error),
            },
        };
        if audience.recipients.is_empty() {
            return Err(failed(format!(
                "nobody in its audience ({}) has a key it can be encrypted to: newgit encrypts \
                 to the ssh-ed25519 and ssh-rsa keys GitHub publishes at \
                 https://github.com/<login>.keys. Add one there; if a server has to read this \
                 tracker, its audience is `public`",
                audience.keyless.join(", ")
            )));
        }
        Ok(audience)
    }

    /// Why reading `definition`'s audience failed earlier in this command,
    /// as the same error, if it did ([`BranchManager::audience_failures`]).
    fn failed_audience(&self, definition: &TrackerDefinition) -> Option<NewgitError> {
        let failures = self
            .audience_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        failures
            .get(&definition.audience)
            .or_else(|| failures.get(UNREACHABLE))
            .map(|failed| failed.again(&definition.name))
    }

    fn remember_failed_audience(&self, definition: &TrackerDefinition, error: &NewgitError) {
        let failed = Failed::of(error);
        // Not reaching the remote or GitHub at all (no HTTP status) is
        // every audience's failure, not only this one's.
        let key = match error {
            NewgitError::Remote { status: 0, .. } => UNREACHABLE,
            _ => definition.audience.as_str(),
        };
        self.audience_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(key.to_owned())
            .or_insert(failed);
    }

    /// [`Self::audience_of`] from the remote and GitHub, remembered here.
    fn read_audience(
        &self,
        definition: &TrackerDefinition,
        branch: Option<&BranchInstance>,
    ) -> Result<Audience> {
        let link = self
            .remote
            .as_ref()
            .ok_or_else(|| NewgitError::Encryption {
                tracker: definition.name.clone(),
                message: "the project has no remote to read its members from".to_owned(),
            })?;
        let acting = match branch {
            Some(branch) => Acting::Workspace(&branch.workspace_path),
            None => Acting::Login,
        };
        let mut cache = self.load_audience_cache();
        let logins: Vec<String> = match definition.audience.as_str() {
            "project-devs" => {
                let members: Vec<String> = link
                    .connect(acting)?
                    .project(&link.project)?
                    .members
                    .into_iter()
                    .map(|member| member.login.to_lowercase())
                    .collect();
                cache.members = Some(members.clone());
                members
            }
            "user" => {
                let me = self.pinned_me(link, acting, &cache, &definition.name)?;
                cache.me = Some(me.clone());
                vec![me]
            }
            other => vec![other.strip_prefix("user:").unwrap_or(other).to_lowercase()],
        };
        let mut keys = BTreeMap::new();
        for login in &logins {
            keys.insert(login.clone(), self.usable_keys(login)?);
        }
        cache.keys.extend(keys.clone());
        // Remembering is a convenience for the next capture offline; not
        // being able to is no reason to fail this one.
        let _ = self.save_audience_cache(&cache);
        Ok(audience_from(&logins, &keys))
    }

    /// Who `user` is: the login saved by `newgit login` (else the one this
    /// machine last encrypted a per-user tracker to), which the remote's
    /// answer has to match. The remote does not get to decide whose keys a
    /// per-user tracker is encrypted to.
    fn pinned_me(
        &self,
        link: &crate::remote::RemoteLink,
        acting: Acting<'_>,
        cache: &AudienceCache,
        tracker: &str,
    ) -> Result<String> {
        let answered = link.connect(acting)?.me()?.login.to_lowercase();
        let pinned = crate::remote::saved_login(&link.url)?
            .map(|saved| saved.login.to_lowercase())
            .or_else(|| cache.me.clone());
        match pinned {
            Some(pinned) if pinned == answered => Ok(pinned),
            Some(pinned) => Err(NewgitError::WrongIdentity {
                tracker: tracker.to_owned(),
                message: format!(
                    "the remote says you are `{answered}`, but this machine is logged in as \
                     `{pinned}` (`newgit login`), so it is not encrypted to `{answered}`'s keys. \
                     If you meant to switch accounts, run `newgit login` again"
                ),
            }),
            None => Err(NewgitError::Encryption {
                tracker: tracker.to_owned(),
                message: format!(
                    "this machine has no saved login to check the remote's answer (`{answered}`) \
                     against, so it is not encrypted to it; run `newgit login`"
                ),
            }),
        }
    }

    /// [`Self::audience_of`] from what this machine last read, if it read
    /// this audience before.
    fn cached_audience(&self, definition: &TrackerDefinition) -> Option<Audience> {
        let cache = self.load_audience_cache();
        let logins = match definition.audience.as_str() {
            "project-devs" => cache.members.clone()?,
            "user" => vec![cache.me.clone()?],
            other => vec![other.strip_prefix("user:").unwrap_or(other).to_lowercase()],
        };
        if !logins.iter().all(|login| cache.keys.contains_key(login)) {
            return None;
        }
        Some(audience_from(&logins, &cache.keys))
    }

    /// Remember `recipients` as what `tracker` was last encrypted to here,
    /// and return what it was before when that was another set (an empty
    /// set the first time).
    fn note_used(&self, tracker: &str, recipients: &Recipients) -> Option<Recipients> {
        let mut cache = self.load_audience_cache();
        let previous = cache
            .used
            .get(tracker)
            .and_then(|text| Recipients::parse(text));
        if previous.as_ref() == Some(recipients) {
            return None;
        }
        cache.used.insert(tracker.to_owned(), recipients.to_text());
        let _ = self.save_audience_cache(&cache);
        Some(previous.unwrap_or_default())
    }

    /// Say who `tracker` is now encrypted to, when that is not the set this
    /// machine last used for it (and the first time).
    fn announce(&self, tracker: &str, audience: &Audience) {
        if let Some(previous) = self.note_used(tracker, &audience.recipients) {
            let previous = (!previous.is_empty()).then_some(&previous);
            eprintln!(
                "{}",
                describe_recipients(tracker, &audience.recipients, previous)
            );
            if !audience.keyless.is_empty() {
                eprintln!(
                    "  warning: {} {} no ssh-ed25519 or ssh-rsa key on GitHub, so they cannot \
                     decrypt `{tracker}` until they add one",
                    audience.keyless.join(", "),
                    if audience.keyless.len() == 1 {
                        "has"
                    } else {
                        "have"
                    },
                );
            }
        }
    }

    /// What a capture of `definition` is encrypted to, or `None` when it is
    /// stored as plaintext (see
    /// [`TrackerDefinition::encrypted_to_audience`]; a project with no
    /// remote has nowhere for it to go, so nothing to encrypt for). A
    /// capture in plaintext of a path this machine has held encrypted is
    /// refused ([`Self::refuse_releasing`]).
    pub(super) fn seal_for(
        &self,
        definition: &TrackerDefinition,
        branch: Option<&BranchInstance>,
    ) -> Result<Option<Recipients>> {
        // A tracker in Git is committed, not captured: what it would push
        // is judged at the push gate.
        if definition.git {
            return Ok(None);
        }
        if !definition.encrypted_to_audience() {
            let paths = self.owned_paths(definition, branch)?;
            self.refuse_releasing(definition, &paths)?;
            return Ok(None);
        }
        // Private content kept here in plaintext, for want of a remote or
        // of the means to encrypt it, is held as if encrypted (the capture
        // records what it commits: `CaptureAt::private`): it never leaves
        // unencrypted (the tracker turned `public`, or its files committed
        // with Git) without `newgit tracker allow-plaintext`.
        if self.remote.is_none() {
            return Ok(None);
        }
        // Who it is for cannot be said (nobody in it has a key, or the
        // remote cannot be reached and this machine never read it): kept
        // here unencrypted, as with no remote, so a checkpoint or an undo
        // never fails for want of the network. Nothing of it is sent until
        // a capture can encrypt it (the sync leaves it out, saying why),
        // and the sync that can encrypts the unsent commits again first.
        let audience = match self.audience_of(definition, branch, Fresh::Preferred) {
            Ok(audience) => audience,
            Err(error) => {
                let why = one_line(&error.to_string());
                eprintln!(
                    "warning: `{}` is kept on this machine unencrypted for now, since it cannot \
                     be encrypted to its audience ({why}); nothing of it is sent until it can be",
                    definition.name
                );
                self.note_unsealed(&definition.name, &error);
                return Ok(None);
            }
        };
        self.announce(&definition.name, &audience);
        Ok(Some(audience.recipients))
    }

    /// The files `definition` owns in `branch`'s workspace (the project
    /// root without one), as a capture would collect them.
    fn owned_paths(
        &self,
        definition: &TrackerDefinition,
        branch: Option<&BranchInstance>,
    ) -> Result<Vec<String>> {
        if definition.paths.is_empty() {
            return Ok(Vec::new());
        }
        let root = branch.map_or_else(
            || self.store.paths().project_root.clone(),
            |branch| branch.workspace_path.clone(),
        );
        Ok(crate::tracker::collect_owned_files(&root, definition)?
            .into_iter()
            .map(|(relative, _)| relative.into_string())
            .collect())
    }

    /// Refuse to put `paths` of `definition` anywhere unencrypted when this
    /// machine has held encrypted content at any of them
    /// ([`crate::tracker_repo::held_sealed`]) and the developer has not released
    /// them here with `newgit tracker allow-plaintext`. Keyed by path:
    /// whatever the tracker claiming them is called now, a definition
    /// renamed, replaced, or narrowed claims the same files. Definitions
    /// arrive from elsewhere (`access`, `newgit merge main`, `pull`), so a
    /// definition alone does not turn encryption off. A confirmation, not a
    /// boundary: anything that can run commands here can run that one.
    pub(super) fn refuse_releasing(
        &self,
        definition: &TrackerDefinition,
        paths: &[String],
    ) -> Result<()> {
        if definition.encrypted_to_audience() || paths.is_empty() {
            return Ok(());
        }
        let held = self.held_sealed_paths()?;
        let mut found: Vec<String> = paths
            .iter()
            .filter_map(|path| held.held_as(Some(&definition.name), path))
            .collect();
        if found.is_empty() {
            return Ok(());
        }
        found.sort_unstable();
        found.dedup();
        let found: Vec<&str> = found.iter().map(String::as_str).collect();
        Err(NewgitError::PlaintextRefused(refusal_text(
            &definition.name,
            definition,
            &found,
        )))
    }

    /// Release `paths` on this machine (`newgit tracker allow-plaintext`):
    /// their content may be captured, committed, and sent unencrypted from
    /// now on, as whatever definition claims them says. The ones that were
    /// held back; a path held again (captured encrypted again) is held back
    /// again.
    pub fn allow_plaintext(&self, paths: &[String]) -> Result<Vec<String>> {
        crate::tracker_repo::release_sealed(&self.store.paths().tracker_store, paths)
    }

    /// Every path this machine holds back from being stored unencrypted.
    /// Compared case-folded ([`crate::tracker_repo::fold_path`]); an error
    /// when the file is there but does not parse.
    pub fn held_sealed_paths(&self) -> Result<crate::tracker_repo::HeldSealed> {
        crate::tracker_repo::held_sealed(&self.store.paths().tracker_store)
    }

    /// Where this store keeps what it knows the linked remote has: under a
    /// key for the remote's URL and project, so a store linked to another
    /// remote, or to a project made again under the same name, starts with
    /// nothing counted as already there. `None` with no remote.
    fn remote_refs(&self) -> Option<String> {
        use sha2::Digest as _;
        let link = self.remote.as_ref()?;
        let digest = sha2::Sha256::digest(format!("{}\n{}", link.url, link.project).as_bytes());
        let key: String = digest[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Some(format!("refs/newgit/remote/{key}"))
    }

    /// Forget everything this store counts as already on a remote: what
    /// `newgit remote add` and `remote delete` do, since a project linked
    /// again (another remote, or one deleted and made again under the same
    /// name, which [`Self::remote_refs`] cannot tell apart) has none of it.
    /// Commits encrypted to a set that is no longer the audience are then
    /// made again before anything is sent there.
    pub fn forget_what_the_remote_has(&self) -> Result<()> {
        let store = &self.store.paths().tracker_store;
        if !store.join("HEAD").is_file() {
            return Ok(());
        }
        let location = format!("--git-dir={store}");
        let refs = crate::source::run_git_env(
            &[
                &location,
                "for-each-ref",
                "--format=delete %(refname)",
                "refs/newgit/remote/",
            ],
            &[],
        )?;
        if !refs.trim().is_empty() {
            crate::source::run_git_stdin(
                &[&location, "update-ref", "--stdin"],
                format!("{}\n", refs.trim()).as_bytes(),
            )?;
        }
        self.forget_unsent();
        Ok(())
    }

    /// Where the tracker store remembers what it last sent to `repo`'s
    /// `destination` on the linked remote: a ref, so Git keeps the commit
    /// it names.
    pub(super) fn sent_ref(&self, repo: &str, destination: &str) -> String {
        format!(
            "{}/sent/{repo}/{}",
            self.remote_refs()
                .unwrap_or_else(|| "refs/newgit/unlinked".to_owned()),
            destination.trim_start_matches("refs/")
        )
    }

    /// Where the linked remote's `main` of `tracker`, as last fetched, is
    /// kept (its other branches beside it).
    fn remote_main_refs(&self, tracker: &str) -> Option<String> {
        Some(format!("{}/main/{tracker}", self.remote_refs()?))
    }

    /// Every ref in this store naming a commit of `tracker` the linked
    /// remote has: what this machine sent there, its `main` as last
    /// fetched, and revs fetched from it. A fork's repo on the remote starts
    /// at its upstream's branches (#415), so what the remote has of its
    /// upstreams (what `from` names, and what this machine recorded it
    /// started at) counts too: the history a fork starts with is never made
    /// again, and a narrower fork's first send encrypts its content to its
    /// own audience in a commit on top of it, which every reader of the
    /// fork could read already. That is safe only because a fork's audience
    /// is never wider than its upstream's (the client's ceiling, held on
    /// `serve` by `cap_forks`): were it wider, what this counts as present
    /// would be history the fork's readers could not read, never sent to
    /// them in a form they could.
    pub(super) fn remote_has(&self, tracker: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        let mut next = vec![tracker.to_owned()];
        let records = self.recorded_forks();
        while let Some(at) = next.pop() {
            if !seen.insert(at.clone()) {
                continue;
            }
            out.extend(self.remote_has_own(&at));
            let from = self
                .trackers
                .iter()
                .find(|definition| definition.name == at)
                .and_then(|definition| definition.from.clone());
            next.extend(from);
            next.extend(
                records
                    .iter()
                    .filter(|(fork, _)| *fork == at)
                    .map(|(_, upstream)| upstream.clone()),
            );
        }
        out
    }

    /// [`Self::remote_has`] for `tracker`'s own repo alone.
    pub(super) fn remote_has_own(&self, tracker: &str) -> Vec<String> {
        let Some(base) = self.remote_refs() else {
            return Vec::new();
        };
        let store = format!("--git-dir={}", self.store.paths().tracker_store);
        let Ok(refs) = crate::source::run_git_env(
            &[
                &store,
                "for-each-ref",
                "--format=%(refname)",
                &format!("{base}/sent/"),
                &format!("{base}/main/{tracker}/"),
                &format!("{base}/has/{tracker}/"),
            ],
            &[],
        ) else {
            return Vec::new();
        };
        // A sent ref is `<base>/sent/<repo>/trackers/<tracker>/…`, and a
        // repo's name has no `/` in it: matched exactly there, never as a
        // substring a repo's name could hold.
        let sent_prefix = format!("{base}/sent/");
        let own = format!("trackers/{tracker}/");
        refs.lines()
            .map(str::trim)
            .filter(|name| match name.strip_prefix(&sent_prefix) {
                None => true,
                Some(sent) => sent
                    .split_once('/')
                    .is_some_and(|(_, destination)| destination.starts_with(&own)),
            })
            .map(ToOwned::to_owned)
            .collect()
    }

    /// Remember that the linked remote has `commit` of `tracker` (fetched
    /// from it).
    pub(super) fn note_remote_has(&self, tracker: &str, commit: &str) {
        let Some(base) = self.remote_refs() else {
            return;
        };
        let store = format!("--git-dir={}", self.store.paths().tracker_store);
        let Ok(full) = crate::source::run_git_env(
            &[
                &store,
                "rev-parse",
                "-q",
                "--verify",
                &format!("{commit}^{{commit}}"),
            ],
            &[],
        ) else {
            return;
        };
        let full = full.trim();
        let _ = crate::source::run_git_env(
            &[
                &store,
                "update-ref",
                &format!("{base}/has/{tracker}/{full}"),
                full,
            ],
            &[],
        );
        self.forget_unsent();
    }

    /// `rev`, or `rev` made safe to publish and encrypted to exactly the
    /// audience as the remote has it now: what every rev of an encrypted
    /// tracker goes through before it is published. Every commit under it
    /// the remote does not have yet and that is encrypted to anyone else is
    /// made again, on the last commit the remote has ([`Self::remote_has`]),
    /// so nothing encrypted to a member removed since is ever sent; then,
    /// when `rev` is one the remote has but encrypted to another set, its
    /// content is encrypted again in a commit on top (on `on`).
    pub(super) fn sealed_to_current(
        &self,
        definition: &TrackerDefinition,
        rev: &str,
        branch: Option<&BranchInstance>,
        on: Branch<'_>,
        message: &str,
    ) -> Result<String> {
        if !definition.encrypted_to_audience() || self.remote.is_none() {
            return Ok(rev.to_owned());
        }
        let audience = self.audience_of(definition, branch, Fresh::Required)?;
        // Said whenever it is not the set this machine last used, whether
        // or not anything has to be encrypted again.
        self.announce(&definition.name, &audience);
        let lane = self.lane(&definition.name);
        let known = self.remote_has(&definition.name);
        let unsent = self.unsent(definition, rev, &known, Some(&audience.recipients))?;
        let rev = lane
            .rebuild_unsent(&unsent, &audience.recipients, on)?
            .unwrap_or_else(|| rev.to_owned());
        if lane.sealed_to(&rev, &audience.recipients)? {
            return Ok(rev);
        }
        Ok(lane.reseal(&rev, &audience.recipients, on, message)?.rev)
    }

    /// A per-user tracker's `main`, about to ride a checkpoint's sync,
    /// encrypted to its owner as they are now ([`Self::sealed_to_current`],
    /// on `main`): its rev after. A `main` merged while no remote was
    /// linked, or before newgit encrypted anything (#338), is plaintext,
    /// and nothing else moves it, so without this every checkpoint would be
    /// refused for a rev no capture touches (#493). The plaintext commits
    /// are replaced, not carried: the encrypted history starts in their
    /// place, and they stay on this machine, unsent, which is said. When it
    /// cannot be encrypted, `main` stays as it was and the sync's refusal
    /// ([`Self::refuse_plaintext_main`]) says why.
    ///
    /// The new history is built without moving `main`, then `main` moves
    /// to it once, only if it is still at `main`: a `tracker merge` made in
    /// another instance meanwhile is never overwritten (that is an error
    /// here, and checkpointing again encrypts what it made), and a rebuild
    /// that fails partway leaves `main` where it was.
    pub(super) fn sealed_user_main(
        &self,
        definition: &TrackerDefinition,
        main: &str,
        branch: &BranchInstance,
    ) -> Result<String> {
        if definition.audience != "user" || !definition.encrypted_to_audience() {
            return Ok(main.to_owned());
        }
        let known = self.remote_has(&definition.name);
        let plaintext = self
            .unsent(definition, main, &known, None)
            .ok()
            .and_then(|unsent| unsent.plaintext);
        let sealed = match self.sealed_to_current(
            definition,
            main,
            Some(branch),
            Branch::Unmoved,
            &format!("{}: `main`, encrypted to its audience", definition.name),
        ) {
            Ok(sealed) => sealed,
            Err(error) => {
                self.note_reseal_failure(&definition.name, error.to_string());
                return Ok(main.to_owned());
            }
        };
        if sealed == main {
            return Ok(sealed);
        }
        if !self.lane(&definition.name).move_main(main, &sealed)? {
            return Err(NewgitError::Encryption {
                tracker: definition.name.clone(),
                message: format!(
                    "its `main` moved while it was being encrypted (it was {main}), so it is \
                     left as it is now and nothing is sent; checkpoint again to encrypt it"
                ),
            });
        }
        if plaintext.is_some() {
            eprintln!(
                "  `{name}`: its `main` ({main}) held plaintext from before it was encrypted; \
                 `main` is {sealed} now, the same content encrypted in a new history, and the \
                 plaintext rev stays on this machine, never sent",
                name = definition.name,
            );
        }
        Ok(sealed)
    }

    /// Encrypt every shared tracker's `main` again, to its audience's
    /// members as the remote lists them now: what `members add` and
    /// `members remove` do. Each tracker's `main` is fetched from the remote
    /// first, so a merge made elsewhere is what gets re-encrypted rather
    /// than overwritten. One tracker failing does not stop the rest; each
    /// says how it went.
    pub fn reencrypt_for_audience(&self) -> Vec<Reencrypted> {
        self.forget_audiences();
        if self.remote.is_none() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for definition in &self.trackers {
            // A per-user tracker is its owner's alone, and `user:<login>`
            // is one person whatever the membership.
            if !definition.encrypted_to_audience() || definition.audience != "project-devs" {
                continue;
            }
            let mut entry = Reencrypted {
                tracker: definition.name.clone(),
                merged: false,
                rev: None,
                recipients: Recipients::default(),
                previous: None,
                keyless: Vec::new(),
                error: None,
            };
            if let Err(error) = self.reencrypt_main(definition, &mut entry) {
                entry.error = Some(error.to_string());
            }
            out.push(entry);
        }
        out
    }

    fn reencrypt_main(
        &self,
        definition: &TrackerDefinition,
        entry: &mut Reencrypted,
    ) -> Result<()> {
        let lane = self.lane(&definition.name);
        let main = match self.fetch_remote_main(definition, Acting::Login)? {
            Some(theirs) => Some(lane.adopt_main(&theirs)?),
            // Never published: this machine's own, if it has one.
            None => lane.main(),
        };
        let audience = self.audience_of(definition, None, Fresh::Required)?;
        entry.recipients = audience.recipients.clone();
        entry.keyless = audience.keyless.clone();
        entry.previous = self
            .note_used(&definition.name, &audience.recipients)
            .filter(|previous| !previous.is_empty());
        let Some(main) = main else {
            return Ok(());
        };
        entry.merged = true;
        // A `main` never published may have commits under it encrypted to
        // someone removed since: made again first, as any send does.
        let known = self.remote_has(&definition.name);
        let unsent = self.unsent(definition, &main, &known, Some(&audience.recipients))?;
        let rebuilt = lane.rebuild_unsent(&unsent, &audience.recipients, Branch::Main)?;
        let current = rebuilt.clone().unwrap_or_else(|| main.clone());
        let rev = if lane.sealed_to(&current, &audience.recipients)? {
            match rebuilt {
                Some(rev) => rev,
                None => return Ok(()),
            }
        } else {
            lane.reseal(
                &current,
                &audience.recipients,
                Branch::Main,
                &format!(
                    "{}: encrypted to its audience as it is now",
                    definition.name
                ),
            )?
            .rev
        };
        self.publish_main(definition, &rev, Acting::Login)?;
        lane.set_main(&rev)?;
        entry.rev = Some(rev);
        Ok(())
    }

    /// The shared (encrypted) trackers someone without a usable key could
    /// not read, by name.
    pub fn encrypted_trackers(&self) -> Vec<String> {
        self.trackers
            .iter()
            .filter(|definition| definition.encrypted_to_audience())
            .map(|definition| definition.name.clone())
            .collect()
    }

    /// The usable keys GitHub publishes for `login`.
    pub fn usable_keys(&self, login: &str) -> Result<Vec<String>> {
        Ok(self
            .keys
            .keys(login)?
            .iter()
            .filter_map(|line| crate::crypt::usable_key(line))
            .collect())
    }

    /// The remote's `main` of `definition`, fetched into this store (not
    /// made this machine's `main`): its commit, or `None` when the remote
    /// has none.
    fn fetch_remote_main(
        &self,
        definition: &TrackerDefinition,
        acting: Acting<'_>,
    ) -> Result<Option<String>> {
        let Some(link) = &self.remote else {
            return Ok(None);
        };
        let remote = link.connect(acting)?;
        let repo = tracker_repo(&link.project, definition, "");
        let store = self.store.paths().tracker_store.clone();
        crate::tracker_repo::ensure_store(&store)?;
        let landing = self
            .remote_main_refs(&definition.name)
            .expect("a linked remote has refs");
        // Whatever was fetched before stops counting as the remote's
        // before it is asked again: gone when the remote has none now.
        let _ = crate::source::run_git_env(
            &[
                &format!("--git-dir={store}"),
                "update-ref",
                "-d",
                &format!("{landing}/main"),
            ],
            &[],
        );
        self.forget_unsent();
        let credential = match remote.credential(&link.project, &repo, Scope::Read) {
            Ok(credential) => credential,
            // Never published: there is nothing there to bring.
            Err(NewgitError::Remote { status: 404, .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        GitSource::fetch_refs(
            &[&format!("--git-dir={store}")],
            credential.remote.as_deref().unwrap_or_default(),
            &[format!("+refs/heads/*:{landing}/*")],
            Some(&basic_auth_header(&credential)),
        )?;
        Ok(crate::source::run_git_env(
            &[
                &format!("--git-dir={store}"),
                "rev-parse",
                "-q",
                "--verify",
                &format!("{landing}/main^{{commit}}"),
            ],
            &[],
        )
        .ok()
        .map(|commit| commit.trim().to_owned()))
    }

    /// Make the remote's `main` of `definition` this machine's, when this
    /// machine has none or one behind it: what `newgit tracker pull`, and a
    /// spawn in a fresh clone, start from. Only a shared tracker outside
    /// Git, whose `main` lives on the remote. Its `main` after, if any.
    pub(super) fn bring_remote_main(
        &self,
        definition: &TrackerDefinition,
        acting: Acting<'_>,
    ) -> Result<Option<String>> {
        let lane = self.lane(&definition.name);
        if definition.git || definition.audience == "user" || self.remote.is_none() {
            return Ok(lane.main());
        }
        let Some(theirs) = self.fetch_remote_main(definition, acting)? else {
            return Ok(lane.main());
        };
        match lane.main() {
            Some(main) if lane.contains(&main, &theirs)? => Ok(Some(main)),
            _ => lane.adopt_main(&theirs).map(Some),
        }
    }

    /// Move the remote's `main` for a shared tracker outside Git (whose
    /// synced state lives there) to `rev`. A checkpoint's sync
    /// pushes only such a tracker's pins and instance branches, never its
    /// `main`, so this is the one way that `main` moves.
    ///
    /// On the remote a tracker repo's `main` is its branch `main`, as that
    /// of a tracker in Git is: the repo's default branch, what the Worker's
    /// `LANDING_PAGE` reads, and what anything reading a tracker by branch
    /// gets. A per-user tracker's `main` already rides every checkpoint.
    ///
    /// Never over what this machine has not seen: the remote's `main` is
    /// fetched first, and `rev` must contain it, contain a rev it only
    /// re-encrypts, or (the one history replacement) be the sealed history
    /// that started in place of a plaintext one containing it. Otherwise it
    /// is refused, and the remote's `main` is made this machine's so
    /// `newgit tracker pull` brings it. The push is leased on the `main` it
    /// checked, so a merge landing in between is not overwritten either.
    ///
    /// Returns the remote project, and why the remote serves the tracker
    /// narrower than its definition says when it does (a fork held to its
    /// upstream, #437).
    pub(super) fn publish_main(
        &self,
        definition: &TrackerDefinition,
        rev: &str,
        acting: Acting<'_>,
    ) -> Result<Option<(String, Option<String>)>> {
        if definition.git || definition.audience == "user" {
            return Ok(None);
        }
        let Some(link) = &self.remote else {
            return Ok(None);
        };
        let lane = self.lane(&definition.name);
        let mut theirs = self.fetch_remote_main(definition, acting)?;
        // Judged against what the remote has, `main` just fetched included.
        self.refuse_plaintext(definition, rev)?;
        self.refuse_stale(definition, rev, None)?;
        let refuse_behind = |theirs: &str| -> Result<()> {
            if self.incorporates(definition, rev, theirs)? {
                return Ok(());
            }
            lane.adopt_main(theirs)?;
            Err(NewgitError::Unsupported(format!(
                "the remote's `main` of `{name}` has changes {rev} does not include (merged \
                 from somewhere else since this machine last saw it), so nothing was \
                 published: that would overwrite them. In the instance, `newgit tracker pull \
                 {name} --keep-mine` pulls them and puts your version back on top (each file \
                 you have REPLACES theirs, a file you deleted since the rev you started from is \
                 deleted again, files only they added stay; there is no content merge), \
                 then `newgit tracker merge {name}` publishes it. To take theirs instead, \
                 `newgit tracker pull {name}` (your version stays at {rev})",
                name = definition.name,
            )))
        };
        if let Some(theirs) = &theirs {
            refuse_behind(theirs)?;
        }
        let remote = link.connect(acting)?;
        let repo = tracker_repo(&link.project, definition, "");
        let credential = remote.credential(&link.project, &repo, Scope::Write)?;
        let capped = credential.capped.clone();
        let url = credential.remote.clone().unwrap_or_default();
        let auth = basic_auth_header(&credential);
        let first_public = !definition.encrypted_to_audience()
            && theirs.is_none()
            && self.remote_has_own(&definition.name).is_empty();
        let location = format!("--git-dir={}", self.store.paths().tracker_store);
        let pin = format!("refs/trackers/{}/pins/{rev}", definition.name);
        // The invariant every push of tracker content holds (see
        // [`Self::refuse_plaintext_push`]).
        self.refuse_plaintext_push(definition, &[pin.as_str(), rev], None)?;
        let pushing = super::tracker_push_location(&location, definition);
        GitSource::push_refs(&pushing, &url, &[format!("{pin}:{pin}")], Some(&auth))?;
        // A fork's repo is made by its first write, which the pin just was,
        // and it starts at its upstream's `main` (#437): that is the `main`
        // to lease on, and to hold `rev` to, not none.
        if theirs.is_none() && definition.from.is_some() {
            theirs = self.fetch_remote_main(definition, acting)?;
            if let Some(theirs) = &theirs {
                refuse_behind(theirs)?;
            }
        }
        GitSource::push_leased(
            &pushing,
            &url,
            &lane.full(rev)?,
            "refs/heads/main",
            theirs.as_deref(),
            Some(&auth),
        )?;
        // The remote has it now.
        if let Some(landing) = self.remote_main_refs(&definition.name) {
            let _ = crate::source::run_git_env(
                &[
                    &location,
                    "update-ref",
                    &format!("{landing}/main"),
                    &lane.full(rev)?,
                ],
                &[],
            );
            self.forget_unsent();
        }
        if first_public {
            announce_public(&definition.name, &link.project);
        }
        Ok(Some((link.project.clone(), capped)))
    }

    /// Whether publishing `rev` as `main` keeps everything in `theirs`.
    fn incorporates(
        &self,
        definition: &TrackerDefinition,
        rev: &str,
        theirs: &str,
    ) -> Result<bool> {
        let lane = self.lane(&definition.name);
        if lane.contains(rev, theirs)? {
            return Ok(true);
        }
        // The one replacement: a sealed history started in place of a
        // plaintext one, over a plaintext `main` that one contains.
        if definition.encrypted_to_audience()
            && lane.plaintext_in_history(theirs)?.is_some()
            && let Some(replaced) = lane.replaces(rev)?
        {
            return lane.contains(&replaced, theirs);
        }
        // Commits that only re-encrypt (the same content as their parent,
        // as `members add` and `remove` make), back to one `rev` contains.
        let mut walk = theirs.to_owned();
        for _ in 0..64 {
            let Some(parent) = lane.parent_of(&walk) else {
                return Ok(false);
            };
            if !lane.same_content(&walk, &parent).unwrap_or(false) {
                return Ok(false);
            }
            if lane.contains(rev, &parent)? {
                return Ok(true);
            }
            walk = parent;
        }
        Ok(false)
    }

    /// The one invariant every push of a tracker's content holds, checked
    /// right before it, whatever path got there: every file a commit the
    /// push would send introduces (everything behind `tips` the remote is
    /// not known to have) of a tracker whose audience is not `public` is an
    /// age file whose header names exactly its audience's keys, and its
    /// record is exactly the record of those keys. Read from the headers
    /// themselves, never from how a ref came to point where it does, so a
    /// branch moved by a capture made offline, a checkout, an undo, or a
    /// merge is judged the same way; and a file that only begins like an age
    /// file, or one at the record's path, is caught. Refused whole.
    pub(super) fn refuse_plaintext_push(
        &self,
        definition: &TrackerDefinition,
        tips: &[&str],
        branch: Option<&BranchInstance>,
    ) -> Result<()> {
        if !definition.encrypted_to_audience() {
            return Ok(());
        }
        let audience = self.audience_of(definition, branch, Fresh::Required)?;
        let known = self.remote_has(&definition.name);
        let lane = self.lane(&definition.name);
        for tip in tips {
            let unsent = lane.unsent(tip, &known, Some(&audience.recipients))?;
            if let Some(found) = unsent.plaintext.or(unsent.stale) {
                return Err(NewgitError::PlaintextRefused(format!(
                    "tracker `{}`: this push would send {found}, which is not encrypted to \
                     its audience (`{}`, not `public`), so nothing was pushed. A checkpoint \
                     that can encrypt it to its audience sends it encrypted instead",
                    definition.name, definition.audience
                )));
            }
        }
        Ok(())
    }

    /// Refuse to send a rev of an encrypted tracker that would carry a file
    /// that is not age ciphertext: the backstop on every path where tracker
    /// content leaves this machine, whatever wrote the rev. Every file the
    /// commits the remote lacks introduce is checked, not the record. And a
    /// tracker this machine encrypted whose definition now says otherwise
    /// is refused outright ([`Self::refuse_unsealing`]).
    pub(super) fn refuse_plaintext(&self, definition: &TrackerDefinition, rev: &str) -> Result<()> {
        self.refuse_plaintext_saying(definition, rev, |found| {
            format!(
                "rev {rev} would send {found} in plaintext, so it is not sent; capture the \
                 tracker again (`newgit checkpoint` or `newgit tracker capture {}`) to encrypt \
                 it",
                definition.name
            )
        })
    }

    /// [`Self::refuse_plaintext`] for a per-user tracker's `main`, which a
    /// checkpoint's sync sends alongside the instance. A capture never
    /// moves `main`, so the advice is what does: the checkpoint encrypting
    /// it ([`Self::sealed_user_main`]) once it can, or a merge putting the
    /// instance's encrypted rev in its place.
    pub(super) fn refuse_plaintext_main(
        &self,
        definition: &TrackerDefinition,
        main: &str,
    ) -> Result<()> {
        let why = self
            .reseal_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&definition.name)
            .cloned();
        self.refuse_plaintext_saying(definition, main, |found| {
            format!(
                "its `main` ({main}) would send {found} in plaintext, so nothing of it is sent. \
                 {}`newgit tracker merge {name}`, in an instance that binds it, makes that \
                 instance's encrypted rev its `main` instead (capturing again does not: a \
                 capture never moves `main`)",
                match why {
                    Some(why) => format!("It could not be encrypted: {why}. "),
                    None => String::new(),
                },
                name = definition.name,
            )
        })
    }

    fn refuse_plaintext_saying(
        &self,
        definition: &TrackerDefinition,
        rev: &str,
        refusal: impl FnOnce(&str) -> String,
    ) -> Result<()> {
        let known = self.remote_has(&definition.name);
        let lane = self.lane(&definition.name);
        if !definition.encrypted_to_audience() {
            if self.held_sealed_paths()?.is_empty() {
                return Ok(());
            }
            // Everything the remote would receive, not only the tip: an
            // earlier unsent commit may hold a path the tip does not.
            let paths = lane.unsent_paths(rev, &known)?;
            return self.refuse_releasing(definition, &paths);
        }
        let unsent = self.unsent(definition, rev, &known, None)?;
        lane.refuse_merge(&unsent)?;
        let Some(found) = unsent.plaintext else {
            return Ok(());
        };
        Err(NewgitError::Encryption {
            tracker: definition.name.clone(),
            message: refusal(&found),
        })
    }

    /// Refuse to send `rev` unless every commit of it the remote does not
    /// have yet is encrypted to exactly the audience as the remote has it
    /// now (and `rev` itself is): what checkpoint sync and publishing `main`
    /// check, after anything stale was encrypted again.
    pub(super) fn refuse_stale(
        &self,
        definition: &TrackerDefinition,
        rev: &str,
        branch: Option<&BranchInstance>,
    ) -> Result<()> {
        if !definition.encrypted_to_audience() {
            return Ok(());
        }
        let audience = self.audience_of(definition, branch, Fresh::Required)?;
        self.announce(&definition.name, &audience);
        let lane = self.lane(&definition.name);
        let known = self.remote_has(&definition.name);
        let stale = self
            .unsent(definition, rev, &known, Some(&audience.recipients))?
            .stale;
        let found = match stale {
            Some(found) => found,
            None if lane.sealed_to(rev, &audience.recipients)? => return Ok(()),
            None => format!("rev {rev}"),
        };
        let why = self
            .reseal_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&definition.name)
            .cloned();
        Err(NewgitError::Encryption {
            tracker: definition.name.clone(),
            message: format!(
                "{found} is not encrypted to the audience as it is now ({}), so nothing of rev \
                 {rev} is sent. {}",
                audience.recipients.logins(),
                match why {
                    Some(why) => format!("It could not be encrypted again to them: {why}"),
                    None => "`newgit checkpoint` encrypts it to them again, given a key on \
                             this machine that opens it"
                        .to_owned(),
                }
            ),
        })
    }

    /// [`crate::tracker_repo::TrackerRepo::unsent`], once per command for
    /// the same question: a send asks it to rebuild, then again to check
    /// for plaintext and for a stale set, and reading every unsent blob's
    /// header three times is what made a large send slow. An answer for
    /// any recipients answers `None` (plaintext is judged either way).
    /// Forgotten whenever what the remote has changes
    /// ([`Self::forget_unsent`]).
    pub(super) fn unsent(
        &self,
        definition: &TrackerDefinition,
        rev: &str,
        known: &[String],
        recipients: Option<&Recipients>,
    ) -> Result<crate::tracker_repo::Unsent> {
        let lane = self.lane(&definition.name);
        let key = format!(
            "{}\n{}\n{}",
            definition.name,
            lane.full(rev)?,
            known.join(" ")
        );
        let asked = recipients.map(Recipients::to_text);
        {
            let memo = self
                .unsent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(answers) = memo.get(&key) {
                let found = match &asked {
                    Some(asked) => answers.get(asked),
                    None => answers.values().next(),
                };
                if let Some(found) = found {
                    return Ok(found.clone());
                }
            }
        }
        let unsent = lane.unsent(rev, known, recipients)?;
        self.unsent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(key)
            .or_default()
            .insert(asked.unwrap_or_default(), unsent.clone());
        Ok(unsent)
    }

    /// Forget every [`Self::unsent`] answer: what the remote has changed.
    pub(super) fn forget_unsent(&self) {
        self.unsent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// Remember why `tracker` could not be encrypted again in this
    /// command, for the refusal that follows.
    pub(super) fn note_reseal_failure(&self, tracker: &str, why: String) {
        self.reseal_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(tracker.to_owned(), why);
    }

    /// Remember that what `tracker` holds in this command could not be
    /// encrypted to its audience, and why: the checkpoint's sync leaves it
    /// out rather than refusing everything, and catches up at the next one
    /// that can encrypt it. Except when the remote lied about who you are
    /// ([`NewgitError::WrongIdentity`]): that sync is refused.
    pub(super) fn note_unsealed(&self, tracker: &str, error: &NewgitError) {
        self.unsealed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                tracker.to_owned(),
                Unsealed {
                    why: one_line(&error.to_string()),
                    refused: matches!(error, NewgitError::WrongIdentity { .. }),
                },
            );
    }

    /// `tracker` is encrypted to its audience as it is now, after all.
    pub(super) fn forget_unsealed(&self, tracker: &str) {
        self.unsealed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(tracker);
    }

    /// Why `tracker` could not be encrypted in this command, if it could not.
    pub(super) fn unsealed(&self, tracker: &str) -> Option<Unsealed> {
        self.unsealed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(tracker)
            .cloned()
    }
}

/// What [`BranchManager::refuse_releasing`] says: the paths, where they
/// would go, and the exact command that releases them.
fn refusal_text(name: &str, definition: &TrackerDefinition, found: &[&str]) -> String {
    let path = crate::tracker::tracker_path(name);
    let listed = found
        .iter()
        .map(|path| format!("`{path}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let goes = if definition.git {
        format!(
            "`{name}` is a tracker in Git (`.newgit/trackers/{path}.toml`), so it would be \
             committed and pushed as it is"
        )
    } else {
        format!(
            "`{name}`'s definition (`.newgit/trackers/{path}.toml`) says `audience = \
             \"public\"`, so it would be stored in plaintext on the remote"
        )
    };
    let command = found
        .iter()
        .map(|path| shell_quote(path))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "{listed} held content encrypted to its audience on this machine (captured encrypted \
         here, or decrypted into a workspace here), and {goes}. Definitions arrive through \
         `access`, `newgit merge main`, and `pull`, so nothing at {} is captured or sent \
         unencrypted until you release it on this machine: `newgit tracker allow-plaintext \
         {command}`. (The guard knows paths, not content: the same content copied or moved \
         to another path is not held back.) Who changed the definitions: `git log -p -- \
         .newgit/trackers/`",
        if found.len() == 1 {
            "that path"
        } else {
            "those paths"
        },
    )
}

/// `value` as a shell reads it back: bare when it is plain.
pub(super) fn shell_quote(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if plain {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', r"'\''"))
    }
}

/// An audience from its logins and each one's usable keys.
fn audience_from(logins: &[String], keys: &BTreeMap<String, Vec<String>>) -> Audience {
    let mut recipients = Recipients::default();
    let mut keyless = Vec::new();
    for login in logins {
        let usable = keys.get(login).cloned().unwrap_or_default();
        if usable.is_empty() {
            keyless.push(login.clone());
        }
        for key in usable {
            recipients.insert(Recipient {
                who: format!("user:{login}"),
                key,
            });
        }
    }
    Audience {
        recipients,
        keyless,
    }
}

/// `text` on one line: an error's continuation lines folded in.
pub(super) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Said once, when a `public` tracker's history first reaches the remote:
/// all of it is readable there, unencrypted, including what was captured
/// while it never left this machine.
pub(super) fn announce_public(tracker: &str, project: &str) {
    eprintln!(
        "notice: `{tracker}` is public: its history is now on {project}, unencrypted, for \
         anyone to read"
    );
}
