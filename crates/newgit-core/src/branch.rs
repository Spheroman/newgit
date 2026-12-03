use std::collections::BTreeMap;

use camino::Utf8PathBuf;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{NewgitError, Result};
use crate::render::RenderRecord;

/// The binding record. The workspace directory is disposable; this is not.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BranchInstance {
    pub id: String,
    pub name: String,
    pub slug: String,
    /// Git branch in the store repo (also the branch checked out in the clone).
    pub source_ref: String,
    /// Revision the workspace was materialized at.
    pub source_rev: String,
    /// The branch this instance was spawned from (`--from`, or whatever
    /// `HEAD` named at the time when it was not given), so `status` can
    /// later ask "has that branch moved since." `None` when the source
    /// branch already existed at spawn time — newgit never chose a base for
    /// it, so there is nothing to compare against. Fixed at spawn and never
    /// updated: newgit has no rebase, so the point this instance branched
    /// from does not move even as `source_rev` does at `checkpoint`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    /// `base_ref`'s tip at the moment this instance was spawned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_rev: Option<String>,
    /// Whether `spawn` created `source_ref` rather than adopting a branch
    /// that already existed. `remove` only ever deletes a branch newgit
    /// made: an adopted branch (`newgit spawn develop`) was the user's before
    /// this instance and stays theirs after it.
    #[serde(default)]
    pub created_source_branch: bool,
    pub workspace_path: Utf8PathBuf,
    pub status: InstanceStatus,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub trackers: BTreeMap<String, TrackerBinding>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub resources: BTreeMap<String, ResourceBinding>,
    /// Trackers this instance does not bind (`newgit tracker drop`); every
    /// other is bound. A dropped tracker in Git stays in the instance's history
    /// — which is composed from everything its user may read — but not in its
    /// working tree (sparse checkout), and its work is out of scope: nothing
    /// splits into it, and a merge leaves it at the branch's commit. A dropped
    /// tracker outside Git keeps its binding's content for when it is used again.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub dropped: std::collections::BTreeSet<String>,
    /// Resources a dropped tracker brought, set aside rather than released
    /// (#254, #255): taken down when the tracker was dropped, their ports
    /// still claimed, and handed back by `newgit tracker use`. Ports are for
    /// the instance's lifetime, so the files a resource renders and whatever
    /// it left running or on disk agree with its binding when it comes back.
    /// `remove` tears these down too. Never in `resources`: everything that
    /// reads that map reads what the instance binds now.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub parked: BTreeMap<String, ParkedBinding>,
    /// Where this instance lives on the project's remote, once registered.
    /// `None` for a project without a remote, or when registration has not
    /// succeeded yet (it is retried at the next checkpoint).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteBinding>,
    /// Where this instance was registered before the project moved to
    /// another remote (`newgit remote add --url`, #494). Moving back
    /// registers it there again, which takes that instance back rather than
    /// being refused because the name is taken.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub moved_off: Vec<RemoteBinding>,
    /// On the remote, only its owner sees it — its record, checkpoints, and
    /// forks — until its work is merged (`newgit spawn --private`): an
    /// embargo, for work the rest of the project must not see yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub private: bool,
    /// The checkpoint this instance's workspace was evicted to (`newgit stop
    /// --evict`): the workspace is gone, all but its marker, and `newgit
    /// start` brings it back from this checkpoint at the same path. `None`
    /// while the workspace is there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evicted: Option<String>,
    /// The checkpoint `newgit remove` took of the workspace just before it
    /// deleted it. Set only on an archived record: what `newgit spawn
    /// --from-checkpoint <instance>/<id>` brings back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_to: Option<String>,
    /// Directories beside the workspace holding what was at its path when a
    /// restore of it was cut short or failed (`.<name>.interrupted-restore`,
    /// `.<name>.restore-failed`): work no checkpoint holds. newgit never
    /// deletes one on its own; `newgit cleanup --discard-saved <path>` does,
    /// when asked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub saved_copies: Vec<Utf8PathBuf>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// An instance's place on the remote. Nothing is forked when it is
/// registered: it forks a tracker in Git the first time it changes it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteBinding {
    /// `<owner>/<name>`.
    pub project: String,
    /// The project's Git endpoint — what this workspace's `origin` fetches.
    /// As the remote names it, which behind a proxy need not start with
    /// [`Self::url`]: never what says which remote this is.
    pub endpoint: String,
    /// The remote's URL as this client named it when it registered the
    /// instance (`[remote] url`): what says which remote the binding, and
    /// the workspace's token, belong to. `None` on a binding from before
    /// newgit recorded it; see [`Self::is_on`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl RemoteBinding {
    /// Whether this is a binding to `project` on the remote at `url`, as
    /// this client names that remote. A binding from before newgit
    /// recorded its URL is judged by its endpoint: `<url>/<project>.git`
    /// exactly, or `reported`, the endpoint that remote itself named for
    /// `project` when `remote add` linked it here (behind a proxy the two
    /// differ). Anything else is taken for another remote's, never guessed
    /// at.
    pub fn is_on(&self, url: &str, project: &str, reported: Option<&str>) -> bool {
        let url = url.trim_end_matches('/');
        self.project == project
            && match &self.url {
                Some(made_under) => made_under.trim_end_matches('/') == url,
                None => {
                    self.endpoint == format!("{url}/{project}.git")
                        || reported.is_some_and(|reported| self.endpoint == reported)
                }
            }
    }
}

/// Which concrete instance of a resource this branch instance is bound to:
/// its allocated ports and rendered exports.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceBinding {
    pub definition_rev: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub resolved_ports: BTreeMap<String, u16>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub resolved_exports: BTreeMap<String, String>,
    /// Files this resource rendered per-instance values into, with the
    /// substitutions as actually applied. Recorded rather than re-derived so
    /// `newgit capture` can reverse a render whose definition has since been
    /// edited — the binding record is the source of truth for what this
    /// instance is, including what was written into its files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rendered: Vec<RenderRecord>,
    pub status: ResourceStatus,
    /// Whether `[restore]` has completed successfully on this instance at
    /// least once. `[checkpoint]` runs the day it is written; `[restore]`
    /// runs the day it is needed, which is by definition the day this
    /// instance is already in trouble — so this is the one honest way to
    /// know whether it works before that day arrives. Sticky once true: a
    /// later failed restore does not unset it, because the question this
    /// answers is "has this ever completed", not "would it complete now".
    /// Meaningless for a resource whose `[restore]` is `none` or `external`
    /// — neither runs a command that can fail.
    #[serde(default)]
    pub restore_proven: bool,
    /// Why rendering this resource's `[[render]]` files failed at bind, when
    /// it did. Kept in the record, not only in the bind's report, so
    /// `status` can say why the resource is `failed` and point at the fix:
    /// the file or the definition, then `newgit resource rebind` (#262).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render_error: Option<String>,
    /// Why an export refused to resolve at bind, when one did; as
    /// `render_error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_error: Option<String>,
    /// Why this resource's restore failed in the last undo, when it did; as
    /// `render_error`. A failed restore is retried by another undo, not by
    /// the action that starts its process, which would serve whatever the
    /// restore left half done. Cleared when a restore or its `prepare`
    /// succeeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_error: Option<String>,
    /// [`crate::resource::ResourceDefinition::prepare_rev`] of the `prepare`
    /// this binding last ran, so `status` can say when the definition's has
    /// changed since (#85). A parked resource brought back through `resume`
    /// keeps the one it had: `resume` is not `prepare`. `None` in a record
    /// written before this was kept, which `status` takes as unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepare_rev: Option<String>,
}

/// A binding a tracker drop set aside: the binding as it was, and how far
/// the drop took the resource down.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParkedBinding {
    pub binding: ResourceBinding,
    pub state: ParkedState,
}

/// What a parked resource's drop left behind, which decides what bringing
/// it back and removing the instance each run.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ParkedState {
    /// Its `suspend` ran: `use` runs `resume`, `remove` runs `[cleanup]`.
    Suspended,
    /// Its `[cleanup]` ran: `use` runs `prepare`, and `remove` has nothing
    /// left to tear down.
    CleanedUp,
    /// Nothing took it down beyond stopping its supervised process: it has
    /// no hook to, its hook failed, or it is shared with other instances.
    /// `use` runs `prepare`, on the same ports; `remove` runs `[cleanup]`.
    Untouched,
}

impl BranchInstance {
    /// Every binding holding ports: what the instance binds, and what it
    /// parked. The port ledger is this, across every record.
    pub fn port_claims(&self) -> impl Iterator<Item = (&String, &ResourceBinding)> {
        self.resources.iter().chain(
            self.parked
                .iter()
                .map(|(name, parked)| (name, &parked.binding)),
        )
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ResourceStatus {
    /// Bound; prepare has not succeeded yet. Also covers a resource that has
    /// never run prepare because a dependency is not ready — "blocked" is not
    /// stored, since it is fully derivable from `depends_on` plus the current
    /// status of each dependency and would otherwise go stale the moment the
    /// blocker clears without anything left to recompute it.
    Pending,
    Ready,
    Failed,
}

/// Which content revision of a tracker this instance is bound to.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrackerBinding {
    pub definition_rev: String,
    /// None when the tracker is bound but no content has been captured yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_rev: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum InstanceStatus {
    Active,
}

impl BranchInstance {
    pub fn new(
        name: &str,
        source_ref: impl Into<String>,
        source_rev: impl Into<String>,
        workspace_path: Utf8PathBuf,
    ) -> Result<Self> {
        validate_name(name)?;
        let slug = branch_slug(name);
        let now = Utc::now();
        Ok(Self {
            id: format!("br_{slug}_{}", now.timestamp_millis()),
            name: name.to_owned(),
            slug,
            source_ref: source_ref.into(),
            source_rev: source_rev.into(),
            base_ref: None,
            base_rev: None,
            created_source_branch: false,
            workspace_path,
            status: InstanceStatus::Active,
            trackers: BTreeMap::new(),
            resources: BTreeMap::new(),
            dropped: Default::default(),
            parked: BTreeMap::new(),
            private: false,
            evicted: None,
            removed_to: None,
            saved_copies: Vec::new(),
            created_at: now,
            remote: None,
            moved_off: Vec::new(),
            updated_at: now,
        })
    }

    /// Record the branch this instance was spawned from, when `spawn`
    /// created a new source branch and could name one.
    pub fn with_base(mut self, base_ref: String, base_rev: String) -> Self {
        self.base_ref = Some(base_ref);
        self.base_rev = Some(base_rev);
        self
    }

    pub fn short_rev(&self) -> &str {
        self.source_rev.get(..8).unwrap_or(&self.source_rev)
    }
}

/// Filesystem-safe identifier derived from the instance name; used for the
/// workspace directory and the record filename.
pub fn branch_slug(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    let mut previous_dash = false;

    for ch in name.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            previous_dash = false;
        } else if !previous_dash {
            slug.push('-');
            previous_dash = true;
        }
    }

    slug.trim_matches('-').to_owned()
}

/// The longest instance name. The slug is spliced into other systems' names
/// (`faretable-{{branch.slug}}` as a Supabase `project_id`, which Supabase
/// prefixes again for its containers, e.g. `supabase_realtime_`; a Docker
/// Compose project; a preview or remote hostname, where a DNS label is 63).
/// 40 leaves 23 characters of prefix before the 63 runs out, and is still
/// room for `fix/1234-some-descriptive-title`. The filesystem's own limit
/// (255, hit at the lock file) was never the real one.
pub const MAX_NAME_LEN: usize = 40;

/// Names double as Git branch names, so stay well inside ref-name rules.
pub fn validate_name(name: &str) -> Result<()> {
    if name.len() > MAX_NAME_LEN {
        return Err(NewgitError::NameTooLong {
            len: name.len(),
            max: MAX_NAME_LEN,
        });
    }
    let starts_ok = name
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_alphanumeric());
    let chars_ok = name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '/'));
    let refname_ok = !name.contains("..") && !name.ends_with('/') && !name.ends_with(".lock");

    if starts_ok && chars_ok && refname_ok {
        Ok(())
    } else {
        Err(NewgitError::InvalidName(name.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::{branch_slug, validate_name};

    #[test]
    fn slug_flattens_and_lowercases() {
        assert_eq!(branch_slug("Feature/A_b"), "feature-a-b");
        assert_eq!(branch_slug("auth-refactor"), "auth-refactor");
    }

    #[test]
    fn names_stay_inside_git_ref_rules() {
        assert!(validate_name("feature/login").is_ok());
        assert!(validate_name("-flag").is_err());
        assert!(validate_name("a..b").is_err());
        assert!(validate_name("a.lock").is_err());
        assert!(validate_name("").is_err());
    }
}
