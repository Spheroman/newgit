use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use camino::{Utf8Path, Utf8PathBuf};
use chrono::Utc;

use crate::branch::{
    BranchInstance, ParkedBinding, ParkedState, RemoteBinding, ResourceBinding, ResourceStatus,
    TrackerBinding, branch_slug, validate_name,
};
use crate::checkpoint::{
    CheckpointLog, CheckpointReason, CheckpointRecord, HASH_STATE_REF_PREFIX, OffBranch,
    RecoveryRecord, ResourceState, RestoreFailure, SourceState, TrackerState,
};
use crate::cleanup::{
    ArchivedCheckpoints, CleanupOutcome, FinalizedInstance, FinalizedRemote, HookDetail,
    HookOutcome, PrunedInstall, PrunedRev, PurgedCheckpoints, SnapshotRoots, may_tear_down,
    orphan_workspaces,
};
use crate::config::ProjectConfig;
use crate::deposit_diff::{DepositDiff, diff_deposits};
use crate::error::{NewgitError, Result};
use crate::export::{self, ExportFilter, ExportPlan, prepare_destination};
use crate::export_target::ExportTarget;
use crate::exports::{RenderContext, STATE_REF_PLACEHOLDER, render, unresolved_placeholder};
use crate::installs::{Admission, InstallReport, InstallStore, TreeRender};
use crate::lock::{InstanceLock, LOCKED_ENV, locked_env_value};
use crate::materializer::{
    Materializer, RealDirMaterializer, SOURCE_TEMPLATE_DIR, exclude_produced_paths,
    exclude_tracker_paths, template_for, unexclude_tracker_paths,
};
use crate::ports;
use crate::remote::{Acting, Remote, RemoteLink, Scope, basic_auth_header};
use crate::render::{self, RenderRecord};
use crate::resource::{
    Captures, CheckpointMode, DataEdges, GraphProblem, ResourceDefinition, ResourceGraph,
    RestoreMode, parse_captures, resolve_graph,
};
use crate::source::{GitSource, RefUpdate};
use crate::store::MetadataStore;
use crate::supervisor::{ProcessState, StopOutcome, Supervisor, run_captured, run_foreground};
use crate::templates::{instantiate, resource_template};
use crate::tracker::{
    DEFINITIONS_DIR, TrackerDefinition, collect_files, collect_owned_files, content_rev,
    normalize_path, symlinked_parent, tracker_path,
};
use crate::tracker_repo::{
    Branch, CaptureAt, TrackerRepo, clear_owned_paths, copy_file, parse_tracker_state_ref,
    pinned_revs, prune_unreferenced,
};

mod caches;
mod encryption;
mod evict;
mod held_ports;
mod remove;
mod retention;
pub use encryption::{Reencrypted, describe_recipients};
mod definition_problems;
mod export_check;
mod pull;
pub use pull::{PullOutcome, PulledTracker};
mod reset;
mod run_logs;
pub use reset::{HeldBack, ResetLine, ResetOutcome};
use run_logs::{last_action_log, last_log_line};
mod pull_request;
pub use pull_request::PullRequestSpec;
mod binding_update;
use binding_update::cleared_for;
mod relink;
pub use relink::Relinked;
mod stale_render;
pub use stale_render::{PossiblyStale, StaleRender};
mod stale_definition;
pub use stale_definition::UnboundResource;
mod target_push;
mod upstream;
use target_push::{Pushing, PutBack};
pub use upstream::{UpstreamMerging, UpstreamPull};

/// The store remote a workspace's `git push` is forwarded to.
const PUBLISH_REMOTE: &str = "origin";

/// The largest pack a merge sends the remote before it begins: under the
/// Worker's own limit (`OBJECTS_MAX_BYTES` in remote/src/index.ts). A larger
/// one (a first import) is pushed with a write password instead.
const MERGE_UPLOAD_MAX_BYTES: usize = 90 * 1024 * 1024;

/// Orchestrates branch-instance lifecycle against one store.
#[derive(Debug)]
pub struct BranchManager {
    store: MetadataStore,
    /// Held rather than built per call: constructing one probes the
    /// filesystem for copy-on-write support, which is two file writes and a
    /// `cp`. Once per manager, not once per lookup.
    installs: InstallStore,
    config: ProjectConfig,
    source: GitSource,
    trackers: Vec<TrackerDefinition>,
    resources: Vec<ResourceDefinition>,
    /// The resolved graph: bind order, lifecycle order, inferred data edges,
    /// and why it does not hold together if it doesn't. Resources whose
    /// dependencies are unresolved are still ordered; see `graph_problems`.
    graph: ResourceGraph,
    /// The project's remote, when `[remote]` is configured.
    remote: Option<RemoteLink>,
    /// The project `[remote]` names when this copy is not linked to it
    /// (`newgit init` could not join): `remote` is `None`, and everything
    /// that would publish refuses, naming this.
    unlinked: Option<String>,
    /// The tracker owning everything no other tracker claims. Held apart
    /// from `trackers`, the ones newgit captures from files: root's history
    /// is the project's own Git history, committed with Git.
    root: TrackerDefinition,
    /// Committed trackers with their own histories, composed into workspaces
    /// (docs/design/trackers.md, step 3): `project` and any tracker carved out of root.
    carved: Vec<TrackerDefinition>,
    /// The instance locks this manager holds right now, by slug (see
    /// [`crate::lock`]). A nested call for an instance already locked gets
    /// the held lock back instead of waiting on its own process; the entry
    /// dies with the last guard.
    locks: Mutex<BTreeMap<String, Weak<InstanceLock>>>,
    /// Where members' public keys come from, to encrypt trackers outside
    /// Git to their audience (#338): GitHub, or `$NEWGIT_KEYS_URL`'s base.
    keys: crate::crypt::PublishedKeys,
    /// Each audience's recipients as read from the remote and GitHub in
    /// this process, so a command reads them once.
    audiences: Mutex<BTreeMap<String, encryption::Audience>>,
    /// Each audience whose read failed in this process, and why; and, under
    /// [`encryption::UNREACHABLE`], a failure to reach the remote or GitHub
    /// at all, which every audience would meet again. Answered from here
    /// for the rest of the command, so a black-holed network costs one
    /// timeout per command, not one per tracker.
    audience_failures: Mutex<BTreeMap<String, encryption::Failed>>,
    /// Why a tracker's rev could not be encrypted again to its audience in
    /// this command, by tracker: said when the sync then refuses it.
    reseal_failures: Mutex<BTreeMap<String, String>>,
    /// Trackers whose content in this command could not be encrypted to
    /// their audience, and why: kept here, left out of the sync.
    unsealed: Mutex<BTreeMap<String, encryption::Unsealed>>,
    /// What each send would carry ([`crate::tracker_repo::Unsent`]), by
    /// tracker, rev, what the remote has, and recipients: worked out once
    /// per command, though a send checks it more than once.
    unsent: Mutex<BTreeMap<String, BTreeMap<String, crate::tracker_repo::Unsent>>>,
    /// [`crate::tracker_repo::fork_records`], read once ([`Self::recorded_forks`])
    /// and dropped when this manager records or forgets a fork: a sync asked
    /// for them a dozen times (#325).
    recorded_forks: Mutex<Option<Vec<(String, String)>>>,
    /// For [`Self::target_at_origin`]: the store's `origin` URLs, and each
    /// export URL as Git would use it. Configuration this manager never
    /// writes, asked about on every export (#325).
    origin_spellings: Mutex<Option<OriginSpellings>>,
    /// [`Self::touched_trackers`]'s verdict for a tracker, by its name, its
    /// instance tip, its `main` and the remote's: commits, so the verdict is the same
    /// each time they are (routing asks once per export target, #325).
    touched: Mutex<BTreeMap<TouchedKey, bool>>,
    /// Forks whose definitions need fixing, as `(tracker, why)`: only a
    /// manager opened with [`BranchManager::open_to_repair`] has any.
    fork_problems: Vec<(String, String)>,
    /// Evicted instances this manager is bringing back right now, by slug:
    /// the undo that does it needs the workspace every other command is
    /// refused while the record says `evicted` (see
    /// [`BranchManager::start_instance`]).
    restoring: Mutex<BTreeSet<String>>,
}

/// An instance in [`BranchManager`]'s `restoring` for as long as this lives.
struct Restoring<'a> {
    set: &'a Mutex<BTreeSet<String>>,
    slug: String,
}

impl<'a> Restoring<'a> {
    fn new(set: &'a Mutex<BTreeSet<String>>, slug: &str) -> Self {
        set.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(slug.to_owned());
        Self {
            set,
            slug: slug.to_owned(),
        }
    }
}

impl Drop for Restoring<'_> {
    fn drop(&mut self) {
        self.set
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.slug);
    }
}

/// An instance's lock as a command holds it; dropping the last guard for an
/// instance releases it. See [`BranchManager::lock_instance`].
#[derive(Debug)]
pub struct HeldLock(Arc<InstanceLock>);

impl HeldLock {
    pub fn slug(&self) -> &str {
        self.0.slug()
    }
}

/// What creating a tracker in Git did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateCodeTrackerOutcome {
    pub path: Utf8PathBuf,
    /// The tracker its history was carved out of.
    pub source: String,
    /// How many commits it starts with.
    pub commits: u32,
    /// Its definition says `export = "inherit"`: it ships wherever the tracker
    /// it was carved out of ships. False when its audience is narrower than
    /// that tracker's, which an export would send it past.
    pub inherits_export: bool,
}

/// What `newgit pull --remote <target>` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRemoteOutcome {
    pub target: String,
    pub url: String,
    pub branch: String,
    /// The tracker a rooted target is rooted at; `None` for one composed
    /// from the project.
    pub root: Option<String>,
    /// How many commits on the target were new here.
    pub commits: usize,
    /// Whether they came in by a real merge (the tracker's `main`, or the
    /// project root, had moved too) rather than a fast-forward.
    pub merged: bool,
    /// For a rooted target, how many of the tracker's commits its pin moved
    /// over.
    pub pinned: usize,
    /// The project root's new tip, when it moved.
    pub view: Option<String>,
}

/// Which view commit a commit from a target stands for, when it came from
/// here: by the note naming the root commit it was composed from (an
/// exported commit, rebuilt without withheld trackers, is noted too), by a
/// canonical id a rebuilt commit of ours names, or by a root commit split
/// from it. Its view commit is that root commit composed for every tracker
/// here.
struct Recognise {
    repo: Utf8PathBuf,
    root: String,
    /// Canonical id → the rebuilt commit that names it.
    canonical: BTreeMap<String, String>,
    /// View commit a root commit was split from → that root commit.
    split_from: BTreeMap<String, String>,
    views: BTreeMap<String, String>,
}

impl Recognise {
    fn new(repo: &Utf8Path, root: &str) -> Result<Self> {
        let git = |args: &[&str]| {
            let mut full = vec!["-C", repo.as_str()];
            full.extend_from_slice(args);
            crate::source::run_git_env(&full, &[]).unwrap_or_default()
        };
        let mut canonical = BTreeMap::new();
        for line in git(&[
            "notes",
            "--ref",
            crate::compose::CANONICAL_NOTES_REF,
            "list",
        ])
        .lines()
        {
            if let Some((blob, rebuilt)) = line.split_once(' ') {
                let text = git(&["cat-file", "blob", blob]);
                if let Some(original) = text.trim().strip_prefix("canonical ") {
                    canonical.insert(original.to_owned(), rebuilt.to_owned());
                }
            }
        }
        let mut split_from = BTreeMap::new();
        let glob = format!("--glob=refs/newgit/trackers/{root}/*");
        let listing = git(&[
            "log",
            &glob,
            "--format=%H%x00%(trailers:key=Newgit-Split,valueonly)%x01",
        ]);
        for record in listing.split('\x01') {
            if let Some((commit, source)) = record.trim().split_once('\0') {
                let source = source.trim();
                if !source.is_empty() {
                    split_from.insert(source.to_owned(), commit.to_owned());
                }
            }
        }
        Ok(Self {
            repo: repo.to_path_buf(),
            root: root.to_owned(),
            canonical,
            split_from,
            views: BTreeMap::new(),
        })
    }

    /// The view commit `commit` stands for here, if it came from here.
    fn view_of(&mut self, manager: &BranchManager, commit: &str) -> Result<Option<String>> {
        let noted = |id: &str| -> Result<Option<String>> {
            Ok(crate::compose::read_root(&self.repo, id)?
                .filter(|(tracker, _)| tracker == &self.root)
                .map(|(_, root)| root))
        };
        let root_commit = match noted(commit)? {
            Some(root) => Some(root),
            None => match self.canonical.get(commit).cloned() {
                Some(rebuilt) => noted(&rebuilt)?,
                None => self.split_from.get(commit).cloned(),
            },
        };
        let Some(root_commit) = root_commit else {
            return Ok(None);
        };
        if let Some(view) = self.views.get(&root_commit) {
            return Ok(Some(view.clone()));
        }
        let view = manager.compose_here("refs/newgit/pull/recognised", &root_commit)?;
        if let Some(view) = &view {
            self.views.insert(root_commit, view.clone());
        }
        Ok(view)
    }
}

/// What a `git push` from the project root did.
#[derive(Debug)]
pub struct ProjectPushOutcome {
    /// `None` when the push sent only tags.
    pub merge: Option<MergeOutcome>,
    /// Each target that had something new, or failed.
    pub exports: Vec<ProjectPushExport>,
    /// Each tag the push made or deleted, in the order it named them.
    pub tags: Vec<ProjectPushTag>,
}

/// One tag a push from the project root sent: to the remote first, which
/// is where the project's tags are, then to each export target.
#[derive(Debug)]
pub struct ProjectPushTag {
    pub name: String,
    /// The remote's answer. A refusal here leaves the targets untouched.
    pub remote: std::result::Result<(), String>,
    /// Each target, in order: pushed (true), there already (false), or why not.
    pub targets: Vec<(String, std::result::Result<bool, String>)>,
}

#[derive(Debug)]
pub struct ProjectPushExport {
    pub target: String,
    pub result: std::result::Result<RemoteExportOutcome, String>,
}

/// What `tracker create --git --mount --from` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportGitTrackerOutcome {
    /// The definition, where the project root's working tree now has it.
    pub path: Utf8PathBuf,
    pub mount: Utf8PathBuf,
    /// The imported history's tip: the tracker's `main`, unchanged.
    pub main: String,
    /// How many commits that history has.
    pub commits: usize,
    /// The view commit that brought it in, now the project root's tip.
    pub view: String,
    /// The history has a `.gitmodules`, which Git does not read under a
    /// mount: its submodules are not checked out.
    pub submodules: bool,
}

/// What `spawn --from-checkpoint` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnFromCheckpointOutcome {
    /// The instance as it stands after the restore.
    pub branch: BranchInstance,
    pub spawned: SpawnOutcome,
    pub undo: UndoOutcome,
    /// Each `autostart` action started once the restore was done. Started
    /// after it rather than at the spawn, so the restore does not stop a
    /// process the checkpoint never had running.
    pub started: Vec<StopStartResource>,
    /// Who took the checkpoint, and the agent that did, if one did; `None`
    /// for a checkpoint taken on this machine, which records neither.
    pub author: Option<String>,
    pub agent: Option<String>,
    /// Trackers that did not come across, and why; plus the restore's own.
    pub warnings: Vec<String>,
}

impl SpawnFromCheckpointOutcome {
    /// Complete when the restore was, and every resource the instance ended
    /// up with is ready. Asked of the record the restore left rather than of
    /// `spawned`, because the restore runs after the bind: it can bring back
    /// a resource the bind failed, fail one the bind brought up, or bind one
    /// for a tracker the checkpoint had and the spawn did not — and a
    /// resource the checkpoint holds no state for keeps what the bind left.
    /// The question `SpawnOutcome::is_complete` and `UndoOutcome::is_complete`
    /// each ask, asked of both steps together.
    pub fn is_complete(&self) -> bool {
        self.undo.is_complete()
            && self
                .branch
                .resources
                .values()
                .all(|binding| binding.status == ResourceStatus::Ready)
            && self
                .started
                .iter()
                .all(|start| start.status != StopStartStatus::Failed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnOutcome {
    pub branch: BranchInstance,
    pub record_path: Utf8PathBuf,
    /// Build caches cloned in from another workspace ([`crate::caches`]).
    pub caches: Vec<crate::caches::CacheChange>,
    /// False when the instance attached to a pre-existing source branch.
    pub created_source_branch: bool,
    pub trackers: Vec<TrackerBindOutcome>,
    pub resources: Vec<ResourceBindOutcome>,
    /// Each `autostart` action spawn tried to start, dependencies first. A
    /// resource whose start failed did not come up, and counts as failed.
    pub started: Vec<StopStartResource>,
    /// Set when this name's checkpoint directory already held records from a
    /// previous, archived instance, so numbering continues rather than
    /// restarting. See [`InheritedCheckpoints`].
    pub inherited_checkpoints: Option<InheritedCheckpoints>,
    /// Why the instance is not on the project's remote yet, when it has one
    /// and registering failed. The instance works locally regardless, and
    /// registration is retried at its next checkpoint.
    pub remote_warning: Option<String>,
    /// Why the project root's commits could not be split into its tracker
    /// branches. Spawning goes on: nothing has left the machine, and the same
    /// split runs again before anything does.
    pub projection_warning: Option<String>,
    /// The shared trackers whose `main` could not be brought from the
    /// remote, all in one line, and why (the first one's reason).
    pub unfetched_warning: Option<String>,
    /// Mounted trackers the instance starts behind their `follow` ref:
    /// `(tracker, commits behind, follow)`. Said, never pulled.
    pub behind: Vec<(String, usize, String)>,
    /// Why the workspace was `git clone`d rather than cloned from the
    /// source template on macOS. The workspace is the same either way; the
    /// spawn was only slower.
    pub template_warning: Option<String>,
    /// Files that look like local secrets (`.env.local`, `master.key`),
    /// gitignored in the project root and present there, that the new
    /// workspace does not have: no tracker carries them, so the instance
    /// lacks what the root's commands read (#83). Said, never copied.
    pub left_behind: Vec<Utf8PathBuf>,
}

/// Checkpoint numbering is per name, and `remove` archives the binding record
/// without deleting the checkpoint files — so spawning a fresh instance under
/// a name that has been removed before continues the old numbering, and its
/// first checkpoint comes back as `ckpt_004` on an instance thirty seconds
/// old (#84).
///
/// Restarting at `ckpt_001` is not available: the old `ckpt_001.toml` is
/// still on disk (that is what `newgit cleanup --purge-archived` exists to
/// release), and reusing the id would make it ambiguous which of two
/// checkpoints `newgit undo ckpt_001` meant. So `spawn` says it instead, at
/// the moment it becomes true, rather than leaving the number to be
/// explained after the fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InheritedCheckpoints {
    /// How many records the name already carries.
    pub existing: usize,
    /// The id the first checkpoint on this instance will get.
    pub next_id: String,
}

impl SpawnOutcome {
    /// Resources that did not come up ready: `Failed` (export, render, or
    /// prepare itself failed) and `Pending` (prepare never ran because a
    /// dependency blocked it) both count, and so does a `Ready` resource with
    /// a non-empty `blocked_by` — one with no `prepare` to withhold, whose
    /// command actions are refused all the same (#209). A blocked resource
    /// is not a milder case than a failed one — it is equally unusable either
    /// way, it just failed for a reason one step upstream.
    pub fn failed_resources(&self) -> Vec<&str> {
        let mut failed: Vec<&str> = self
            .resources
            .iter()
            .filter(|resource| resource.status != ResourceStatus::Ready || resource.is_blocked())
            .map(|resource| resource.name.as_str())
            .collect();
        for start in &self.started {
            if start.status == StopStartStatus::Failed && !failed.contains(&start.name.as_str()) {
                failed.push(&start.name);
            }
        }
        failed
    }

    /// The instance is complete when every resource bound cleanly. Mirrors
    /// `UndoOutcome::is_complete` — same question, asked at spawn instead of
    /// restore.
    pub fn is_complete(&self) -> bool {
        self.failed_resources().is_empty()
    }
}

/// How a resource was bound at spawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceBindOutcome {
    pub name: String,
    pub ports: BTreeMap<String, u16>,
    pub status: ResourceStatus,
    /// Present when a `prepare` action ran: (succeeded, log path).
    pub prepare: Option<(bool, Utf8PathBuf)>,
    /// Resource dependencies that were not ready when this resource was
    /// bound. They withheld `prepare` if there was one to run, and
    /// `newgit action` refuses this resource's command actions until they
    /// are repaired — so a resource with any is blocked whatever its own
    /// `status` says, and counts as not bound (#209).
    pub blocked_by: Vec<String>,
    /// Whether `blocked_by` withheld a runnable `prepare`. False for a
    /// blocked resource with no `prepare` to run, which is blocked all the
    /// same but not *at* `prepare`.
    pub prepare_withheld: bool,
    /// Export names `prepare` published through `captures`.
    pub captured: Vec<String>,
    /// One warning per declared capture `prepare` never emitted.
    pub missing_captures: Vec<String>,
    /// Files rendered before `prepare`, and what it cost to render them.
    pub rendered: Vec<RenderOutcome>,
    /// Why a render failed, when one did. A render failure blocks `prepare`
    /// the way a failed dependency does: a `prepare` run against unrendered
    /// config would start a service on the wrong port.
    pub render_error: Option<String>,
    /// Why an export refused to resolve, when one did. Separate from
    /// `render_error` so the report names what actually went wrong: an
    /// export that never resolved is not a file that failed to render.
    pub export_error: Option<String>,
    /// What the install store did, when this resource declares a tree it
    /// produces. `None` means the resource is not eligible for it.
    pub install: Option<InstallReport>,
    /// A binding a tracker drop parked came back through `resume` rather
    /// than `prepare`; `prepare` then holds that action's result.
    pub resumed: bool,
}

impl ResourceBindOutcome {
    /// Whether a dependency kept this resource from coming up. Its own
    /// `status` can still be `Ready` — a resource with no runnable `prepare`
    /// is bound `Ready` because nothing was withheld from it — but every
    /// surface that reports on it (`status`, `action`, `spawn`) says
    /// blocked, and so does this.
    pub fn is_blocked(&self) -> bool {
        !self.blocked_by.is_empty()
    }
}

/// Rendered files temporarily reverted to committed values, and the content
/// to put back. The workspace must end a capture exactly as it started it —
/// the instance is still running against those rendered values.
#[derive(Debug, Default)]
struct RenderedRestore {
    files: Vec<(Utf8PathBuf, String)>,
    /// Why capturing this content would be wrong (#260): a rendered value
    /// newgit could not place, or content that would no longer render.
    /// `tracker capture` refuses on it; the safety captures newgit takes on
    /// its own (checkpoint, re-bind, checkout) record it anyway, because
    /// refusing those would lose the work they exist to keep.
    refusal: Option<NewgitError>,
}

impl RenderedRestore {
    fn restore(self) -> Result<()> {
        for (path, contents) in self.files {
            write_rendered(&path, &contents)?;
        }
        Ok(())
    }
}

/// One rendered file.
///
/// Carries no warning about lost hand edits: at bind there are none, and a
/// caveat printed when nothing is wrong is silent at the moment something
/// is. That report lives in `render_drift`, which speaks at checkpoint and
/// before a re-render, naming the file and how much of it is about to go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderOutcome {
    pub path: Utf8PathBuf,
    pub replacements: usize,
    /// The tracker owning the path, if any. `None` means source-owned.
    pub tracker: Option<String>,
}

/// One `[[render]]` target checked against the working tree. What
/// `BranchManager::render_check` reports, one per `path` across every
/// resource — `render --check`'s per-file line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderCheckTarget {
    pub resource: String,
    pub path: Utf8PathBuf,
    /// The tracker owning the path, if any. `None` means source-owned.
    pub tracker: Option<String>,
    /// `None` when `path` could not be read from the working tree at all —
    /// distinct from every `find` failing to match inside it.
    pub checks: Option<Vec<render::FindCheck>>,
    /// The path is inside the resource's `[identity] produces`. Its input
    /// is a stored tree, not the working tree, so there is nothing here to
    /// check: the store reports a render that matched nothing when it
    /// stores one.
    pub in_built_tree: bool,
}

impl RenderCheckTarget {
    /// The path was readable and every `find` matched its declared count.
    pub fn ok(&self) -> bool {
        self.in_built_tree
            || self
                .checks
                .as_ref()
                .is_some_and(|checks| checks.iter().all(render::FindCheck::ok))
    }
}

/// One variable of the command environment, and the declaration it came
/// from. `check_env_names` guarantees every name has exactly one declaring
/// resource, so the origin is never a guess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvVar {
    pub name: String,
    pub value: String,
    pub source: EnvSource,
}

/// Where a command-environment variable is declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvSource {
    /// A key in the resource's `[exports]`.
    Export { resource: String },
    /// Captured from an action's stdout, with no `[exports]` key of its own.
    Capture { resource: String, action: String },
    /// A port's `env` name.
    Port { resource: String, port: String },
    /// `NEWGIT_BRANCH` and `NEWGIT_WORKSPACE`, set by newgit itself.
    Newgit,
}

impl std::fmt::Display for EnvSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Export { resource } => write!(f, "{resource} [exports]"),
            Self::Capture { resource, action } => {
                write!(f, "{resource} [actions.{action}] captures")
            }
            Self::Port { resource, port } => write!(f, "{resource} [ports.{port}]"),
            Self::Newgit => f.write_str("newgit"),
        }
    }
}

/// The declaration a bound export value came from: an `[exports]` key when
/// there is one (a capture of the same name only refines it), otherwise the
/// action that captures it. A binding whose definition has since vanished
/// is still an export of that resource.
fn export_source(resource: &str, definition: Option<&ResourceDefinition>, key: &str) -> EnvSource {
    let capturing_action = definition
        .filter(|definition| !definition.exports.contains_key(key))
        .and_then(|definition| {
            definition
                .actions
                .iter()
                .find(|(_, action)| action.captures.iter().any(|name| name == key))
        });
    match capturing_action {
        Some((action, _)) => EnvSource::Capture {
            resource: resource.to_owned(),
            action: action.clone(),
        },
        None => EnvSource::Export {
            resource: resource.to_owned(),
        },
    }
}

/// The signal a command-less action sends: its own, else the resource's
/// stop signal.
fn action_signal(definition: &ResourceDefinition, action: &crate::resource::ActionSpec) -> String {
    action
        .signal
        .clone()
        .unwrap_or_else(|| definition.stop_signal())
}

/// The long-running action `undo` and `start` bring a resource back with:
/// the first one it defines, by name.
fn long_running_action(
    definition: &ResourceDefinition,
) -> Option<(&str, &crate::resource::ActionSpec)> {
    definition
        .actions
        .iter()
        .find(|(_, action)| action.long_running)
        .map(|(name, action)| (name.as_str(), action))
}

/// Who a one-shot command runs for, which decides where its input comes
/// from and where its output goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OneShot {
    /// newgit runs it on someone's behalf (a spawn's `prepare`, a restore):
    /// no input, output to its log only.
    Hook,
    /// Asked for by name with `newgit action`: the input newgit was given,
    /// and output to the terminal and the log, or with `--quiet` the log
    /// only. Quiet moves output; it does not take input away (#89).
    Asked { quiet: bool },
}

/// The action that retries a resource whose own run failed, naming only
/// actions it defines (#262): the one that builds its tree (`prepare`, or
/// the recompute action), else its long-running action. `None` when it has
/// neither, as a resource with only a `[restore]` does.
fn retry_command(definition: &ResourceDefinition) -> Option<String> {
    let name = &definition.name;
    let builds = definition.producing_action();
    if definition
        .actions
        .get(builds)
        .is_some_and(|action| action.command.is_some() && !action.long_running)
    {
        return Some(format!("newgit action {name}.{builds}"));
    }
    if let Some((action, _)) = definition
        .autostart_action()
        .or_else(|| long_running_action(definition))
    {
        return Some(format!("newgit action {name}.{action}"));
    }
    None
}

/// What `newgit resource rebind` did.
#[derive(Debug, Clone)]
pub struct RebindOutcome {
    pub instance: String,
    /// The bind, reported as spawn reports each resource.
    pub bound: ResourceBindOutcome,
    /// Its `autostart` action, when it has one and bound ready.
    pub started: Vec<StopStartResource>,
}

/// What `newgit action <resource>.<action>` would do, without doing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionPlan {
    /// A command-less action (e.g. `stop`): signal the supervised process.
    Signal { signal: String },
    /// Run this exact command — rendered, in this directory, with
    /// [`BranchManager::assemble_env`] layered over the caller's environment.
    Command {
        command: String,
        cwd: Utf8PathBuf,
        /// Started under supervision rather than run to completion.
        long_running: bool,
        /// Names read out of stdout into the binding's exports.
        captures: Vec<String>,
    },
}

/// What running an action did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionOutcome {
    /// Long-running action started under supervision.
    Started {
        pid: u32,
        log: Utf8PathBuf,
    },
    Stopped(StopOutcome),
    /// One-shot command finished with this exit code.
    Ran {
        code: i32,
        log: Utf8PathBuf,
        /// One warning per declared capture the command never emitted.
        missing_captures: Vec<String>,
        /// Present when this was the action that builds `[identity]
        /// produces`, and so had a tree worth publishing.
        install: Option<InstallReport>,
    },
}

/// What `newgit stop` or `newgit start` did to an instance: one entry per
/// resource it acted on, none when there was nothing to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopStartOutcome {
    pub instance: String,
    pub resources: Vec<StopStartResource>,
    /// Ports `start` moved because another program holds the one the
    /// binding named (#441).
    pub moved_ports: Vec<MovedPort>,
    /// What happened to the workspace: evicted by `stop --evict`, or
    /// brought back by the `start` after it. `None` when it stayed put.
    pub workspace: Option<WorkspaceChange>,
    /// Said along the way, as `undo` says them, by the restore.
    pub warnings: Vec<String>,
    /// Build caches dropped or stored by an eviction, or cloned into the
    /// workspace a `start` brought back ([`crate::caches`]).
    pub caches: Vec<crate::caches::CacheChange>,
}

/// A claimed port `newgit start` found held by a program that is not newgit
/// and replaced with a free one, so the rendered files and the exports agree
/// with where the service will actually listen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovedPort {
    pub resource: String,
    pub port: String,
    pub from: u16,
    pub to: u16,
}

impl MovedPort {
    /// `` `db`'s `api` from 47600 to 47601 ``.
    fn describe(&self) -> String {
        format!(
            "`{}`'s `{}` from {} to {}",
            self.resource, self.port, self.from, self.to
        )
    }
}

/// What `newgit start` gathers while it brings resources back, besides
/// each resource's own result.
#[derive(Default)]
struct StartReport {
    moved_ports: Vec<MovedPort>,
    warnings: Vec<String>,
    /// Running dependents of a resource whose port moved, stopped to be
    /// started again when the walk reaches them.
    restarts: Vec<StoppedResource>,
}

/// What [`BranchManager::reclaim_busy_ports`] did to one resource.
#[derive(Default)]
struct Reclaim {
    /// Saved to the binding record, whatever came after.
    moved: Vec<MovedPort>,
    warnings: Vec<String>,
    /// Why the resource cannot start now: a held port that could not move,
    /// or files that could not be rendered for the new one.
    error: Option<String>,
}

/// What `newgit stop --evict`, or the `newgit start` after it, did to an
/// instance's workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceChange {
    /// Checkpointed to `checkpoint`, then deleted. `discarded` is what went
    /// with it that no checkpoint carries and nothing declared disposable:
    /// ignored paths no tracker owns and no resource rebuilds (only with
    /// `--discard-ignored`).
    Evicted {
        checkpoint: String,
        discarded: Vec<crate::evict::Discarded>,
        /// Ignored paths a resource declares `disposable`, dropped with the
        /// workspace for its build to refill (#447).
        disposed: Vec<crate::evict::Disposed>,
        /// What of the workspace's `.git/` no checkpoint and no save keeps
        /// (reflogs, intent-to-add, hand-set index flags), said before the
        /// delete.
        not_kept: Vec<String>,
    },
    /// Materialized again and restored to `checkpoint`.
    Restored { checkpoint: String },
    /// Deleted by hand, and made again: from `checkpoint`, the instance's
    /// latest, or from its source branch when it had none.
    Rebuilt { checkpoint: Option<String> },
    /// Already evicted, to `checkpoint`: nothing was deleted.
    AlreadyEvicted { checkpoint: String },
}

impl StopStartOutcome {
    /// Whether every resource it acted on ended up as asked.
    pub fn ok(&self) -> bool {
        self.resources
            .iter()
            .all(|resource| resource.status != StopStartStatus::Failed)
    }
}

/// One resource `newgit stop` or `newgit start` acted on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopStartResource {
    pub name: String,
    /// The long-running action stopped or started — the one `start` runs
    /// again, so a stop and the start after it name the same action.
    pub action: String,
    pub status: StopStartStatus,
    /// Why, when `status` is `Failed`.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopStartStatus {
    Stopped,
    Started,
    Failed,
}

impl StopStartStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Started => "started",
            Self::Failed => "failed",
        }
    }
}

/// What `newgit stop` stopped and `newgit start` has not yet brought back,
/// at `.newgit/state/<slug>/stopped.toml`. Living in the state directory,
/// it goes with the instance on `remove`.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct StoppedRecord {
    #[serde(default)]
    resources: Vec<StoppedResource>,
}

/// One thing `start` owes: `action` is the long-running action to start
/// again, or `resume` for a resource whose `suspend` ran. A resource can owe
/// both, and `resume` is never a long-running action's name, so the two
/// never collide.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct StoppedResource {
    name: String,
    action: String,
}

impl StoppedResource {
    fn is_resume(&self) -> bool {
        self.action == "resume"
    }
}

/// How a tracker's content landed in a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackerBindOutcome {
    pub name: String,
    pub content_rev: Option<String>,
    pub files: usize,
    pub origin: BindOrigin,
    /// Re-renders that failed after the lane head landed. See
    /// [`RestoreReport::warnings`].
    pub warnings: Vec<String>,
    /// Why the remote's `main` of this shared tracker could not be brought
    /// in, when it could not: a spawn says it once for every tracker.
    pub unfetched: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindOrigin {
    /// Projected from the lane head.
    LaneHead,
    /// Bound with no captured content yet.
    Nothing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceReport {
    pub branch: BranchInstance,
    pub workspace_exists: bool,
    /// Live HEAD of the workspace clone, when it can be read.
    pub live_rev: Option<String>,
    /// What the workspace has checked out when it is not the instance's
    /// own branch — read live, like `live_rev`.
    pub off_branch: Option<OffBranch>,
    pub trackers: Vec<TrackerReport>,
    pub resources: Vec<ResourceReport>,
    /// How far `branch.base_ref` has moved since this instance branched,
    /// computed fresh from the store's own refs on every call. `None` when
    /// the instance has no recorded base, or its base branch no longer
    /// exists in the store to compare against.
    pub base: Option<BaseReport>,
    pub readiness: Readiness,
}

/// Whether an instance works right now — checked, not remembered: each
/// resource bound, each tree it builds present, each port of a running one
/// answering. What `status` and the end of `spawn` say.
///
/// A running process whose port is not answering *yet* is not a problem: a
/// dev server that compiles before it listens is doing what it should. It is
/// `starting`, a state of its own that neither fails `is_ready` nor counts as
/// a problem, and that clears by itself once the port answers. Where a
/// deadline was declared — a `[ready]`, or no process to watch — it is
/// starting only within `timeout_seconds`, and a problem after (#276).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Readiness {
    /// What is wrong, one line each; empty when ready.
    pub problems: Vec<String>,
    /// What is not up yet: a running process whose ports have not
    /// answered, or a resource whose `[ready]` check does not pass.
    pub starting: Vec<Starting>,
}

impl Readiness {
    /// Nothing is wrong. A process that is still starting is not wrong.
    pub fn is_ready(&self) -> bool {
        self.problems.is_empty()
    }

    pub fn is_starting(&self) -> bool {
        !self.starting.is_empty()
    }
}

/// A resource that is not up yet: a running process whose ports are not
/// answering, or one whose `[ready]` check does not pass yet (#276).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Starting {
    pub resource: String,
    /// The ports that have not answered, by name. Empty when `[ready]`
    /// names a check of its own.
    pub ports: BTreeMap<String, u16>,
    /// How its `[ready]` check failed, when it names one (`GET
    /// http://127.0.0.1:5173/ answered 500`).
    pub check: Option<String>,
    /// The log of its supervised process's run, when one is running: where
    /// a server that crashed inside a wrapper that stayed up says why.
    pub log: Option<Utf8PathBuf>,
}

impl Starting {
    /// One line, for `status` and the end of `spawn`.
    pub fn message(&self) -> String {
        let log = self
            .log
            .as_ref()
            .map(|log| format!("; its log is {log}"))
            .unwrap_or_default();
        match &self.check {
            Some(check) => format!("`{}` is still starting: {check}{log}", self.resource),
            None => format!(
                "`{}` is still starting: not answering yet on {}{log}",
                self.resource,
                self.port_list()
            ),
        }
    }

    fn port_list(&self) -> String {
        self.ports
            .iter()
            .map(|(name, port)| format!("{name} ({port})"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The problem it is once its `[ready] timeout_seconds` has passed
    /// (#276): what the check answered, what to do about it, and, for a
    /// supervised process, its log and how that ends. `logs` is the
    /// instance's log directory, for one with no process of its own.
    fn overdue(
        &self,
        definition: &ResourceDefinition,
        timeout: std::time::Duration,
        logs: &Utf8Path,
    ) -> String {
        let name = &self.resource;
        let what = self
            .check
            .clone()
            .unwrap_or_else(|| format!("not answering on {}", self.port_list()));
        let longer =
            format!("give it a longer `[ready] timeout_seconds` in .newgit/resources/{name}.toml");
        if let Some(log) = &self.log {
            let tail = crate::supervisor::log_tail(log, OVERDUE_TAIL_LINES)
                .into_iter()
                .map(|line| format!("\n    | {line}"))
                .collect::<String>();
            return format!(
                "`{name}` is not up after {}s ({what}); its process is running, so either it \
                 failed inside a wrapper that stayed up (its log says), or it needs longer and \
                 you can {longer}; its log is {log}{tail}",
                timeout.as_secs()
            );
        }
        let retry = match retry_command(definition) {
            Some(retry) => format!("bring it back with `{retry}`, or {longer}"),
            None => format!("bring it back, or {longer}"),
        };
        format!(
            "`{name}` is not up after {}s ({what}); newgit runs no process of it to watch, so \
             it may have gone down — {retry}; its logs are under {logs}",
            timeout.as_secs()
        )
    }
}

/// How much of a supervised process's log a not-up problem shows.
const OVERDUE_TAIL_LINES: usize = 8;

/// Whether `path` is named the way local secrets and per-machine settings
/// usually are: `.env`, `.env.local`, `.env.development.local`,
/// `local.env`, `.envrc`, `.dev.vars`, `.npmrc`, `*.key`, `*.pem`, or
/// anything with `secret` or `credential` in its name. A name test, not a content test: it decides
/// only whether a spawn mentions a file it left behind, so the cost of a
/// miss is the silence there was before (#83).
fn looks_like_local_secret(path: &Utf8Path) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    name.starts_with(".env")
        || name.ends_with(".env")
        || name.starts_with(".dev.vars")
        || name == ".npmrc"
        || [".key", ".pem", ".p12", ".pfx", ".jks", ".keystore"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
        || name.contains("secret")
        || name.contains("credential")
}

/// Whether something accepts connections on `port` of this machine.
fn port_answers(port: u16) -> bool {
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_millis(300)).is_ok()
}

/// How long `spawn` waits for the ports of what it started to answer before
/// it reports them as still starting, when no definition says otherwise.
pub const DEFAULT_READY_WAIT: std::time::Duration =
    std::time::Duration::from_secs(crate::resource::DEFAULT_READY_TIMEOUT_SECONDS);

/// The most one run of a `[ready] command` may take. A check that hangs
/// is a failed check, and the wait it is part of goes on.
const READY_CHECK_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether a GET of `url` answers 200–399, redirects not followed. `Err`
/// says what it answered instead.
///
/// Asked directly, never through `HTTP_PROXY` / `ALL_PROXY`: the check is of
/// a server on this machine, and a proxy that cannot reach it would make a
/// server that is up read as starting.
///
/// An `https://` certificate is checked against this machine's trust store,
/// not a bundled list, so a local one trusted there (mkcert's) passes.
fn http_answers(url: &str) -> std::result::Result<(), String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .proxy(None)
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(std::time::Duration::from_secs(2)))
        .build()
        .into();
    match agent.get(url).call() {
        Ok(response) if (200..400).contains(&response.status().as_u16()) => Ok(()),
        Ok(response) => Err(format!("GET {url} answered {}", response.status().as_u16())),
        // Said plainly: a TLS error reads like the server being down, and
        // it is not. ureq does not expose the rustls error to match on.
        Err(error) if error.to_string().contains("certificate") => Err(format!(
            "GET {url}: this machine does not trust its certificate ({error}); a local \
             certificate has to be trusted by the system, as `mkcert -install` does, or the \
             check can ask `http://`"
        )),
        Err(error) => Err(format!("GET {url}: {error}")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseReport {
    pub base_ref: String,
    /// Commits `base_ref`'s current tip has that this instance's spawn
    /// point did not.
    pub ahead: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceReport {
    pub name: String,
    /// `running`, `stopped`, `ready`, `not started`, `pending`, `failed`, or
    /// `—` (unbound).
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackerReport {
    pub name: String,
    /// None when the tracker is defined but this instance has no binding.
    pub content_rev: Option<String>,
    /// The lane head/default, when one has been merged.
    pub lane_head: Option<String>,
    /// The bound rev and the lane head are two revs holding the same
    /// content: one is the other encrypted to other recipients (#338).
    pub same_content: bool,
}

impl TrackerReport {
    /// The lane has content this instance never had: pulling is safe advice.
    pub fn never_pulled(&self) -> bool {
        self.lane_head.is_some() && self.content_rev.is_none()
    }

    /// Bound content differs from the lane head. Without rev ancestry the
    /// direction is unknowable — this instance may be ahead, behind, or
    /// diverged — so callers must not advise one direction.
    pub fn diverged(&self) -> bool {
        self.content_rev.is_some()
            && self.lane_head.is_some()
            && self.content_rev != self.lane_head
            && !self.same_content
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveOutcome {
    pub branch: BranchInstance,
    pub archived_record: Utf8PathBuf,
    /// What each resource's cleanup hook did, dependents first.
    pub hooks: Vec<HookOutcome>,
    /// The checkpoint history discarded, when removal was asked to purge it.
    pub purged_checkpoints: Option<PurgedCheckpoints>,
    /// How many checkpoints removal left behind instead — retained disk the
    /// caller should be told about, since nothing reaches them any more.
    pub kept_checkpoints: usize,
    /// The checkpoint that holds the workspace removal deleted, which the
    /// archived record names as `removed_to`: the one removal took first
    /// (reason `remove`), or for an evicted instance the one it was evicted
    /// to. `newgit spawn --from-checkpoint <instance>/<id>` brings it back.
    /// `None` when there was no workspace to take, with `--purge`, or when
    /// the checkpoint failed under `--force`.
    pub checkpoint: Option<String>,
    /// Ignored paths a resource declares `disposable`, deleted with the
    /// workspace for its build to refill (#447).
    pub disposed: Vec<crate::evict::Disposed>,
    /// Build caches dropped with the workspace, or stored as the project's
    /// last copy ([`crate::caches`]).
    pub caches: Vec<crate::caches::CacheChange>,
    /// What the removal deleted that no checkpoint holds (ignored files
    /// nothing rebuilds, Git-only state such as the stash, and with
    /// `--purge` or a failed checkpoint under `--force`, uncommitted work),
    /// each said for a reader.
    pub lost: Vec<String>,
    /// Resource state the removal left in place: its capture failed, so no
    /// checkpoint holds it, and its `[cleanup]` did not run.
    pub left: Vec<LeftState>,
    /// What the checkpoint said along the way.
    pub warnings: Vec<String>,
    /// Why the instance could not be removed from the remote, when it was on
    /// one: its fork and token outlive it until removed there.
    pub remote_warning: Option<String>,
    /// What happened to the instance's source branch in the store, and why.
    pub source_branch: SourceBranchOutcome,
    /// The workspace's HEAD when no ref in the store contained it: commits
    /// made after the last checkpoint, deleted with the workspace. Only
    /// when no checkpoint was taken first (`--purge`, or `--force` past a
    /// failed one), since the checkpoint takes them into the store.
    pub unsaved_workspace_head: Option<String>,
    /// Saved copies of what was at the workspace path when a restore was
    /// cut short or failed ([`BranchInstance::saved_copies`]): kept, since
    /// no checkpoint holds them.
    pub saved_copies: Vec<Utf8PathBuf>,
}

/// One resource's state a removal left where it is, because the
/// checkpoint taken first could not capture it ([`RemoveOutcome::left`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftState {
    pub resource: String,
    /// Why its capture failed.
    pub reason: String,
    /// Its `[cleanup] command` as it would have run, which names where the
    /// state is and removes it by hand. `None` when it has none to run (no
    /// hook, or ownership newgit never tears down): nothing would have
    /// deleted it anyway.
    pub cleanup: Option<String>,
}

/// What [`BranchManager::remove_forced`] left of each resource in
/// `uncaptured`, from the hooks it did not run.
fn left_state(hooks: &[HookOutcome], uncaptured: &BTreeMap<String, String>) -> Vec<LeftState> {
    hooks
        .iter()
        .filter_map(|hook| {
            let reason = uncaptured.get(&hook.resource)?;
            let cleanup = match &hook.detail {
                HookDetail::SkippedUncaptured(command) => Some(command.clone()),
                HookDetail::SkippedUnresolved { command, .. } => Some(command.clone()),
                _ => None,
            };
            Some(LeftState {
                resource: hook.resource.clone(),
                reason: reason.clone(),
                cleanup,
            })
        })
        .collect()
}

/// What `remove` should do with the instance's source branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SourceBranchPolicy {
    /// Delete it when it holds nothing unique — newgit created it, nothing
    /// has it checked out, and its tip is already on another branch, a tag,
    /// or the remote. Otherwise keep it and say which of those failed.
    #[default]
    Auto,
    /// Keep it whatever it holds.
    Keep,
    /// Delete it whatever it holds. Still refuses a branch checked out in
    /// the store, before anything is torn down.
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceBranchOutcome {
    /// Deleted at `tip`. `found_on` names one other ref whose history holds
    /// the tip (`main`, `origin/feature-a`, `tag v1.2`) — `None` only when
    /// the deletion was forced past commits that existed nowhere else.
    Deleted {
        tip: String,
        found_on: Option<String>,
        /// Whether a checkpoint ref in the store still reaches `tip` after
        /// removal — i.e. whether `git branch <name> <tip>` keeps working
        /// past the next `git gc`.
        pinned_by_checkpoint: bool,
    },
    Kept(KeptBranch),
    /// The branch was already gone from the store.
    Missing,
}

/// Why `remove` left the source branch in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeptBranch {
    /// `--keep-branch`.
    Asked,
    /// It existed before `spawn`; newgit adopted it and does not own it.
    Adopted,
    /// Checked out in the store at this path.
    CheckedOut(Utf8PathBuf),
    /// Its tip is on no other branch, tag, or remote ref — deleting it is
    /// the only way these commits stop being a branch.
    Unique { tip: String },
    /// Its tip is on no local ref, and the publish remote could not be
    /// reached to confirm it has the tip. Keeping is the safe direction.
    RemoteUnconfirmed { tip: String, error: String },
    /// The branch moved while removal ran, so the deletion — guarded on the
    /// tip it decided about — did not happen. `now` is where it points.
    Moved {
        expected: String,
        now: Option<String>,
    },
}

/// Whether, and how, [`BranchManager::ref_holding`] may read the outbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutboxRead {
    /// Bring it up to date with the publish remote first (a network fetch),
    /// and count it only if that succeeded.
    Refresh,
    /// Read it as it stands — only right after a `Refresh`.
    AsIs,
    /// Do not count it.
    Skip,
}

/// What [`BranchManager::ref_holding`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Holding {
    found_on: Option<String>,
    /// `found_on` came from the outbox.
    via_outbox: bool,
    /// The outbox refresh failed, so the remote went uncounted.
    remote_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportOutcome {
    pub destination: Utf8PathBuf,
    /// Branch name in the exported repository (the instance's source ref).
    pub branch: String,
    pub instance: String,
    /// Workspace HEAD the export was taken from.
    pub source_head: String,
    /// The single commit the export produced.
    pub commit: String,
    pub plan: ExportPlan,
    /// Committed files the export's own `.gitignore` still matches.
    pub still_gitignored: Vec<Utf8PathBuf>,
}

/// Why a tracker in Git is in a remote export, or that it is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportReason {
    /// Its definition declares the target: the view is rooted at it.
    Root,
    /// It says `export = "inherit"`, all the way up to the tracker declaring
    /// the target.
    Inherited,
    /// Neither: its history stays out.
    Withheld,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportedTracker {
    pub name: String,
    pub audience: String,
    pub reason: ExportReason,
    /// Its `main`, or `None` when it has no history yet.
    pub commit: Option<String>,
    /// The project root has commits in it that `main` does not: work this
    /// export leaves behind until `newgit merge main`.
    pub unmerged: bool,
}

struct ComposedExport {
    tip: String,
    commits: usize,
}

/// An instance's branch, exported to one `branches = true` target after a
/// push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchExport {
    pub target: String,
    pub url: String,
    /// The repository as the target names it (`github.com/owner/repo`, or the URL as
    /// written): what `gh pr create -R` takes.
    pub repo: String,
    pub branch: String,
    /// `gh` in the workspace resolves to this target, so `gh pr create`
    /// needs no `-R`. False when the work belongs to more than one target.
    pub gh_resolved: bool,
    /// The work ships here. False for a target that only holds this branch
    /// from an earlier push (the work there was reset away), which is
    /// brought up to date but is no place for a pull request.
    pub holds_work: bool,
    pub result: std::result::Result<BranchExported, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchExported {
    /// The target's branch is the pushed commit itself — every tracker the
    /// history touched ships — so `gh pr create` finds it with no flags.
    pub same_commits: bool,
    /// Trackers in Git this target does not ship.
    pub withheld: Vec<String>,
    /// The branch there was replaced, not added to: what newgit last put
    /// there was built on commits the target has under other ids.
    pub replaced: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemoteExportOptions {
    /// Replace the target branch even when the export does not descend from it.
    pub force: bool,
    /// Compose and check, but push nothing.
    pub dry_run: bool,
    /// A `git push` from the project root: only if the target's view moved
    /// since the last export, and never pulling from an ahead target.
    pub from_push: bool,
    /// With `force`: replace the branch even when that puts back commits a
    /// rewrite there removed since this machine last exported to it (a
    /// force-push, perhaps to purge a secret). Without it, such a push is
    /// refused, naming how many it would put back.
    pub republish: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteExportOutcome {
    pub target: ExportTarget,
    /// Where Git pushed (or would have).
    pub url: String,
    /// Every tracker in Git, shipped or withheld.
    pub trackers: Vec<ExportedTracker>,
    /// The composed history's tip.
    pub tip: String,
    pub commits: usize,
    /// False on a dry run.
    pub pushed: bool,
    /// Why the project root's own work could not be compared with `main`.
    pub project_root_error: Option<String>,
    /// Commits the target's branch had that `main` did not — merged there,
    /// say, as a pull request — brought into `main` before pushing (or, on a
    /// dry run, that would be). Zero when the target was not ahead.
    pub pulled: u32,
    /// With `force`, commits this push puts back on the target that a
    /// rewrite there (a force-push since this machine last exported to it)
    /// had removed. Zero otherwise.
    pub restored: usize,
}

/// What `newgit tracker pull --keep-mine` did: see
/// [`BranchManager::pull_tracker_keep_mine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptMine {
    /// This instance's files as captured before the pull.
    pub mine: String,
    /// The `main` pulled.
    pub main: Option<String>,
    /// The rev mine and `main` share, against which mine's deletions are
    /// judged. `None` when they share none: then nothing was deleted, and a
    /// file mine deleted came back from `main`.
    pub base: Option<String>,
    /// Mine on top of it: what the instance is bound to now.
    pub rev: String,
    /// Files of `main` that mine replaced.
    pub files: usize,
    /// Files mine deleted since `base` that `main` still had: deleted again.
    pub deleted: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointOutcome {
    pub record: CheckpointRecord,
    pub record_path: Utf8PathBuf,
    pub warnings: Vec<String>,
    /// Why the checkpoint is not on the remote, when there is one and syncing
    /// failed. (Also among `warnings`.)
    pub sync_error: Option<String>,
    /// Whether the sync was refused here for a security reason (plaintext,
    /// a stale set of recipients, content held encrypted that would leave
    /// unencrypted, a tracker outside Git in what Git would push), rather
    /// than failing to reach the remote: the command fails, though the
    /// checkpoint stays.
    pub sync_refused: bool,
    /// Trackers the remote refused, so left out of a sync that otherwise
    /// went through. (Each is also among `warnings`, with why.)
    pub left_out: Vec<String>,
    /// Resources that were not up, so not captured.
    pub degraded: Vec<String>,
    /// Why each resource whose capture failed failed, said without
    /// claiming the checkpoint was aborted (it went ahead without it).
    pub capture_failures: BTreeMap<String, String>,
}

/// A resource capture's failure, as a checkpoint that went ahead without
/// it says it: [`NewgitError::CheckpointCommandFailed`] says the checkpoint
/// was aborted, which is true only where it refuses the checkpoint.
fn capture_failure(error: &NewgitError) -> String {
    match error {
        NewgitError::CheckpointCommandFailed { code, log, .. } => {
            format!("its checkpoint command exited with {code}; log: {log}")
        }
        other => other.to_string(),
    }
}

/// A `git push` from a workspace, published: the checkpoint taken first, and
/// the remote it was forwarded to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushOutcome {
    pub checkpoint: CheckpointOutcome,
    pub remote: String,
    pub url: String,
    /// The instance's branch, exported to each `branches = true` target.
    pub exports: Vec<BranchExport>,
}

/// What `checkpoint --verify` found: a checkpoint, a real restore of it, a
/// second checkpoint, and whether the two agree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyOutcome {
    pub before: CheckpointRecord,
    pub undo: UndoOutcome,
    pub after: CheckpointRecord,
    pub resources: Vec<VerifyResource>,
}

impl VerifyOutcome {
    /// The restore is proven when the middle `undo` completed cleanly and
    /// every resource whose restore could fail landed on the state ref it
    /// started from — which needs `before` to have captured it at all.
    pub fn is_proven(&self) -> bool {
        self.undo.is_complete()
            && self
                .resources
                .iter()
                .filter(|resource| resource.exercised)
                .all(|resource| resource.agree && !resource.degraded)
    }
}

/// One resource's before/after comparison from a verify run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyResource {
    pub name: String,
    /// False for `[restore] mode = "none"` — nothing ran
    /// that could prove or disprove anything, so agreement here is trivial.
    pub exercised: bool,
    /// `before` went ahead without this resource, which was not up: there
    /// was no state to compare, so its restore is unproven whatever the
    /// two refs say.
    pub degraded: bool,
    pub before_state_ref: Option<String>,
    pub after_state_ref: Option<String>,
    pub agree: bool,
    /// On an exercised mismatch only: which half of the round trip broke.
    pub cause: Option<MismatchCause>,
    /// On a mismatch between `into_tracker` deposits only: what differs
    /// between two of them, and where both live.
    pub diff: Option<VerifyDiff>,
}

/// The deposit diff shown under a MISMATCH, and which pair it compares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyDiff {
    pub pair: DiffPair,
    pub result: std::result::Result<DepositDiff, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffPair {
    /// The checkpoint before the restore against the one after it — what
    /// the restore changed, for every cause but an unstable checkpoint.
    BeforeAfter,
    /// `after` against the control taken straight after it. Nothing was
    /// restored between those two, so every line that differs is the
    /// checkpoint's own noise — exactly what an unstable checkpoint needs
    /// to show, without the restore's changes mixed in.
    AfterControl,
}

/// Why `before` and `after` disagree. A mismatch has two opposite fixes —
/// a `[restore]` that lands on the wrong state, or a `[checkpoint]` that
/// never produces the same ref twice — and the two refs alone cannot say
/// which. A control checkpoint can: the resource checkpointed once more
/// straight after `after`, with nothing restored in between. Either way the
/// verify still fails; this is evidence for the person fixing it, never a
/// reason to call a mismatch verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MismatchCause {
    /// The restore command itself failed during the undo, so of course the
    /// state moved. No control was taken.
    RestoreFailed,
    /// The control reproduced `after`: the checkpoint is stable, so the
    /// restore landed on a different state than the one checkpointed.
    RestoreLandedElsewhere,
    /// The control differed from `after` with nothing restored between
    /// them: the checkpoint command does not produce the same ref for the
    /// same state, so this run could not judge the restore at all.
    CheckpointUnstable { control_state_ref: Option<String> },
    /// The control checkpoint could not be taken.
    ControlFailed(String),
}

/// What this undo knows about a resource beyond the checkpoint being
/// restored — the facts a `recompute` needs to decide whether to run at all.
#[derive(Debug, Clone, Copy)]
struct RestoreContext<'a> {
    /// This resource's state ref in the safety checkpoint taken moments ago:
    /// the workspace as it stood before this undo touched anything.
    pre_undo_state_ref: Option<&'a str>,
    /// What the instance dropped before this undo, when the undo restored
    /// a different binding. An install whose store key that move reaches
    /// ([`BranchManager::install_binding`]) is not the tree the checkpoint
    /// describes even when its identity paths are unchanged.
    dropped_before: Option<&'a BTreeSet<String>>,
    /// A resource this one depends on whose recompute rebuilt or refilled
    /// its tree earlier in this undo. A tree rebuilt from its inputs holds
    /// none of what a dependent generated into it (`node_modules/.prisma`
    /// under `node_modules`), so the dependent's own unchanged identity says
    /// nothing about whether its output is still there.
    rebuilt_dependency: Option<&'a str>,
    force_recompute: bool,
}

/// What one `newgit undo` should touch.
#[derive(Debug, Default, Clone)]
pub struct UndoOptions {
    /// Checkpoint id to restore; the latest when absent.
    pub to: Option<String>,
    /// Restore only these resources, leaving source, trackers, and every
    /// other resource untouched. Empty means the whole snapshot.
    pub only: Vec<String>,
    /// Re-run `recompute` restores even when identity is unchanged — for a
    /// tree that has been damaged out from under its lockfile, which the
    /// identity hash cannot see.
    pub force_recompute: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoOutcome {
    /// Whether `--only` narrowed this undo. A partial undo restores no source
    /// and no tracker content, so it is not a snapshot the instance was ever
    /// in — callers report it differently on purpose.
    pub partial: bool,
    /// The checkpoint that was restored.
    pub restored: CheckpointRecord,
    /// Safety checkpoint taken first — restoring it again is redo.
    pub safety: CheckpointRecord,
    pub trackers: Vec<UndoTrackerOutcome>,
    pub resources: Vec<UndoResourceOutcome>,
    /// Written when any resource restore failed.
    pub recovery_record: Option<Utf8PathBuf>,
    pub warnings: Vec<String>,
}

impl UndoOutcome {
    /// Resources whose restore failed.
    ///
    /// A restore command is not transactional: one that fails halfway (reset
    /// the schema, then fail to load the rows) leaves its resource in neither
    /// the pre-undo state nor the checkpoint state. newgit cannot fix that,
    /// but it must not describe the instance as restored when it happened.
    pub fn failed_resources(&self) -> Vec<&str> {
        self.resources
            .iter()
            .filter(|resource| !resource.ok)
            .map(|resource| resource.name.as_str())
            .collect()
    }

    pub fn is_complete(&self) -> bool {
        self.recovery_record.is_none() && self.failed_resources().is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoTrackerOutcome {
    pub name: String,
    /// None means the checkpoint had no content: owned paths were cleared.
    pub rev: Option<String>,
    pub files: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoResourceOutcome {
    /// What the restore did, for display: `none`, `recompute(prepare)`,
    /// `command`, `not restored` for one whose checkpoint
    /// holds no state for it; `+ restarted` when a process came back.
    pub action: String,
    pub name: String,
    /// Whether the restore action itself succeeded. A restore that runs
    /// nothing always does, so this says nothing about whether the resource
    /// is up — that is `status`.
    pub ok: bool,
    /// The status the resource is left in, as `newgit status` will report
    /// it. A restore that ran nothing leaves the status it found, so a
    /// `prepare` that failed before the undo is still `Failed` after it,
    /// with `ok` true. A restart that failed leaves it as the restore did:
    /// that is the process's failure, not the binding's.
    pub status: ResourceStatus,
    /// The resource was running at checkpoint time and its restore was ok,
    /// but its process is not running again: starting it failed, or it was
    /// held back behind a dependency whose restore failed (then
    /// `blocked_by` names it). `ok` stays true — the restore did what it
    /// set out to — and the process reads as never started until a start
    /// succeeds.
    pub restart_failed: bool,
    /// Dependencies not `Ready` once the undo is done, as `newgit status`
    /// derives `blocked(..)` from them.
    pub blocked_by: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureReport {
    pub rev: String,
    pub files: usize,
    /// False when the content was identical to the previous binding.
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedReport {
    pub rev: String,
    pub files: usize,
    /// False when the lane head already pointed at this content.
    pub changed: bool,
    /// Declared paths with nothing on disk in the store repo. Reported rather
    /// than silently skipped: a lane seeded from half its paths is a bug you
    /// want to hear about now, not at the first `spawn`.
    pub missing_paths: Vec<Utf8PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    pub rev: String,
    pub files: usize,
    /// Where the pre-restore content was saved, when it differed.
    pub safety_rev: Option<String>,
    /// Re-renders that failed after the content moved. Reported rather than
    /// swallowed: the workspace is then running on committed defaults, which
    /// is a different thing from what the instance was bound to.
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeTrackerOutcome {
    pub tracker: String,
    pub rev: String,
    /// The remote project whose copy of the tracker's `main` moved too, for
    /// a tracker stored there.
    pub published: Option<String>,
    /// Why the remote serves the tracker narrower than its definition says,
    /// when it does: a fork held to its upstream's audience, whatever its
    /// definition says now (#437). Readers its definition names may be
    /// refused there.
    pub capped: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddTrackerOutcome {
    pub path: Utf8PathBuf,
    pub ignored_patterns: Vec<String>,
}

/// What a checkpoint's sync left out, by tracker, and why.
#[derive(Debug, Default)]
struct Synced {
    /// Refused by the remote: no definition for it there yet.
    left_out: Vec<(String, String)>,
    /// Not encrypted to its audience in this command, so not sent.
    unsealed: Vec<(String, String)>,
}

/// What `newgit tracker create <name> --from <upstream>` made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkTrackerOutcome {
    pub path: Utf8PathBuf,
    pub upstream: String,
    pub audience: String,
    pub role: String,
    /// The upstream had no role, and now fills this one too.
    pub upstream_role_added: bool,
    pub priority: i32,
    /// The commit both `main`s are at.
    pub main: String,
    pub commits: usize,
    pub paths: Vec<Utf8PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackPathsOutcome {
    pub path: Utf8PathBuf,
    pub added_paths: Vec<Utf8PathBuf>,
    pub ignored_patterns: Vec<String>,
    /// At least one newly tracked path already has content in the store repo,
    /// so the lane can be seeded from it without spawning anything.
    pub seedable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddResourceOutcome {
    pub path: Utf8PathBuf,
    /// Companion definitions created because the template depends on them.
    pub companions_created: Vec<Utf8PathBuf>,
    /// Tracker lanes created because the template deposits into them.
    pub trackers_created: Vec<Utf8PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveTrackerOutcome {
    pub path: Utf8PathBuf,
    /// Pattern lines dropped from the store repo's `.gitignore`.
    pub gitignore_removed: Vec<String>,
    /// Live instances whose workspace had this tracker's paths cleared from
    /// `.git/info/exclude`.
    pub workspaces_cleared: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveResourceOutcome {
    pub path: Utf8PathBuf,
    /// `--force` only: instances whose binding was dropped and ports released.
    pub unbound_instances: Vec<String>,
}

impl BranchManager {
    /// Open the project. A fork whose definition needs fixing
    /// ([`crate::tracker::fork_problems`]) refuses, saying what to type;
    /// [`Self::open_to_repair`] opens anyway, for the commands that fix it.
    pub fn open(store: MetadataStore) -> Result<Self> {
        let manager = Self::open_to_repair(store)?;
        if manager.fork_problems.is_empty() {
            return Ok(manager);
        }
        let list: Vec<String> = manager
            .fork_problems
            .iter()
            .map(|(name, why)| format!("  `{}`: {why}", tracker_path(name)))
            .collect();
        Err(NewgitError::Unsupported(format!(
            "{} needs fixing first:\n{}\n(`newgit tracker list` and `newgit tracker remove` \
             still work meanwhile)",
            if list.len() == 1 {
                "a fork's definition"
            } else {
                "forks' definitions"
            },
            list.join("\n")
        )))
    }

    /// [`Self::open`], with what is wrong with forks' definitions kept in
    /// [`Self::fork_problems`] rather than refused.
    pub fn open_to_repair(store: MetadataStore) -> Result<Self> {
        store.ensure_initialized()?;
        let config = store.load_config()?;
        let source = GitSource::open(&store.paths().project_root, config.project.source)?;
        let mut trackers = store.load_tracker_definitions()?;
        // `newgit init` writes both, and writes whichever is missing again.
        let root = trackers.iter().position(TrackerDefinition::owns_everything);
        let access = crate::tracker::ACCESS_TRACKER;
        let missing = match root {
            None => Some("root"),
            Some(_) if !trackers.iter().any(|definition| definition.name == access) => Some(access),
            Some(_) => None,
        };
        if let Some(missing) = missing {
            return Err(NewgitError::Unsupported(format!(
                "`{DEFINITIONS_DIR}/{missing}.toml` is missing: `newgit init` writes it again"
            )));
        }
        crate::tracker::resolve_ownership(&mut trackers)?;
        let fork_problems = check_fork_records(&store, &trackers);
        let root = trackers.remove(
            trackers
                .iter()
                .position(TrackerDefinition::owns_everything)
                .expect("checked above"),
        );
        // Trackers in Git are composed into workspaces; the rest are captured
        // from files.
        let (carved, trackers): (Vec<_>, Vec<_>) =
            trackers.into_iter().partition(TrackerDefinition::carved);
        let resources = store.load_resource_definitions()?;
        let tracker_names: BTreeSet<String> = trackers.iter().map(|t| t.name.clone()).collect();
        let graph = resolve_graph(&resources, &tracker_names);
        // Only built when some resource could actually use it: constructing
        // it ensures the local-ignore rule, and a project with no install to
        // share has no business gaining an `installs/` line.
        let installs = if resources
            .iter()
            .any(|definition| !definition.identity_produces().is_empty())
        {
            store.install_store()
        } else {
            InstallStore::at(store.paths().installs.clone())
        };
        let unlinked = std::fs::read_to_string(store.paths().unlinked_file())
            .ok()
            .map(|project| project.trim().to_owned());
        let remote = config
            .remote
            .as_ref()
            .zip(config.remote_project())
            .filter(|_| unlinked.is_none())
            .map(|(section, project)| RemoteLink::http(project, &section.url));
        let manager = Self {
            store,
            installs,
            config,
            source,
            trackers,
            resources,
            graph,
            remote,
            unlinked,
            root,
            carved,
            locks: Mutex::new(BTreeMap::new()),
            keys: crate::crypt::PublishedKeys::from_env(),
            audiences: Mutex::new(BTreeMap::new()),
            audience_failures: Mutex::new(BTreeMap::new()),
            reseal_failures: Mutex::new(BTreeMap::new()),
            unsealed: Mutex::new(BTreeMap::new()),
            unsent: Mutex::new(BTreeMap::new()),
            recorded_forks: Mutex::new(None),
            origin_spellings: Mutex::new(None),
            touched: Mutex::new(BTreeMap::new()),
            fork_problems,
            restoring: Mutex::new(BTreeSet::new()),
        };
        // Before anything reads a binding: one in the format before
        // bindings named their remote is brought to it, once.
        manager.update_bindings();
        Ok(manager)
    }

    /// What this machine recorded each fork started at, for split: a commit
    /// that drops or changes `from` is still held to it.
    fn fork_records(&self) -> Vec<crate::tracker::EarlierFork> {
        self.recorded_forks()
            .into_iter()
            .map(|(fork, upstream)| crate::tracker::EarlierFork {
                audience: self
                    .all_definitions()
                    .into_iter()
                    .find(|definition| definition.name == upstream)
                    .map(|definition| definition.audience),
                fork,
                upstream,
            })
            .collect()
    }

    /// Every `(fork, upstream)` this machine has recorded
    /// ([`crate::tracker_repo::fork_records`]), read once per manager.
    pub(crate) fn recorded_forks(&self) -> Vec<(String, String)> {
        let mut cached = self
            .recorded_forks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(records) = &*cached {
            return records.clone();
        }
        let Ok(records) = crate::tracker_repo::fork_records(&self.store.paths().tracker_store)
        else {
            return Vec::new();
        };
        *cached = Some(records.clone());
        records
    }

    /// This manager recorded or forgot a fork: read them again.
    fn forks_changed(&self) {
        *self
            .recorded_forks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Forks whose definitions need fixing, as `(tracker, why)`, when this
    /// manager was opened with [`Self::open_to_repair`].
    pub fn fork_problems(&self) -> &[(String, String)] {
        &self.fork_problems
    }

    /// Hold `slug`'s lock for the rest of the command: every command that
    /// changes an instance takes it first, so two of them cannot interleave
    /// their load-change-save (#212). Waits for another process holding it.
    /// Within this manager it is reentrant — `checkpoint_verify` calling
    /// `undo` gets the lock it already holds — so a nested call never waits
    /// for its own caller.
    pub fn lock_instance(&self, slug: &str, name: &str) -> Result<HeldLock> {
        if let Some(held) = self.held_lock(slug) {
            return Ok(HeldLock(held));
        }
        let lock = Arc::new(self.store.lock_instance(slug, name)?);
        self.locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(slug.to_owned(), Arc::downgrade(&lock));
        Ok(HeldLock(lock))
    }

    /// Lock the instance `instance` names and load its record under the
    /// lock: the shape of every command that will save that record back.
    fn locked_branch(&self, instance: &str) -> Result<(HeldLock, BranchInstance)> {
        // A name resolves to its slug without the lock; the slug is what the
        // lock is keyed on, and only the record's contents can change.
        let found = self.store.find_branch(instance)?;
        let lock = self.lock_instance(&found.slug, &found.name)?;
        let branch = self.store.find_branch(&found.slug)?;
        Ok((lock, branch))
    }

    /// Every instance lock this manager holds right now.
    fn held_locks(&self) -> Vec<Arc<InstanceLock>> {
        self.locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter_map(Weak::upgrade)
            .collect()
    }

    fn held_lock(&self, slug: &str) -> Option<Arc<InstanceLock>> {
        self.locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(slug)
            .and_then(Weak::upgrade)
    }

    /// The shared store of built trees. One per manager — see the field.
    fn installs(&self) -> &InstallStore {
        &self.installs
    }

    /// Ways the resource graph is incomplete. An empty slice means it resolves.
    pub fn graph_problems(&self) -> &[GraphProblem] {
        &self.graph.problems
    }

    /// Edges read out of `{{exports.*}}` rather than declared in
    /// `depends_on`, so `newgit resource list` can show them.
    pub fn data_edges(&self) -> &DataEdges {
        &self.graph.data_edges
    }

    pub fn remote_link(&self) -> Option<&RemoteLink> {
        self.remote.as_ref()
    }

    /// The gate for commands that act on the graph — `spawn`, `run`, `action`,
    /// `checkpoint`, `undo`. Commands that *build* the graph
    /// (`tracker create`, `tracker track`, `resource add`) must not call this:
    /// they are how an incomplete graph gets completed. Nor may teardown,
    /// which is the way out of one — see [`Self::remove`].
    pub fn require_resolvable_graph(&self) -> Result<()> {
        match self.graph.problems.first() {
            Some(problem) => Err(problem.clone().into_error()),
            None => Ok(()),
        }
    }

    pub fn store(&self) -> &MetadataStore {
        &self.store
    }

    /// `{{scripts}}` — the store's `.newgit/scripts/`.
    ///
    /// A resource definition is read from the store, but anything it shells
    /// out to used to be read from the workspace, where it is subject to
    /// source materialization: the two halves of one definition lived under
    /// different rules, and only the TOML half was editable in place. A
    /// script here resolves like the definition that calls it, so iterating on
    /// a `prepare` does not mean committing every attempt.
    fn scripts_dir(&self) -> &str {
        self.store.paths().scripts.as_str()
    }

    pub fn tracker_definitions(&self) -> &[TrackerDefinition] {
        &self.trackers
    }

    /// The root tracker: owns everything no other tracker claims.
    pub fn root_tracker(&self) -> &TrackerDefinition {
        &self.root
    }

    /// Trackers in Git: committed, with their own histories, composed into
    /// workspaces. `project` is always one.
    pub fn carved_trackers(&self) -> &[TrackerDefinition] {
        &self.carved
    }

    /// Create a tracker in Git mounted at `paths` (one path: its mount). Carving
    /// is a commit (docs/design/trackers.md, *Carving is a commit*): the
    /// definition is committed in the project root, and splitting that commit
    /// makes one root commit that removes the files from root's tree and pins
    /// the new tracker's first commit, which holds them at its own root.
    /// History before it stays in root, where the view already shows it, so
    /// no id changes.
    pub fn create_git_tracker(
        &self,
        name: &str,
        audience: &str,
        paths: &[Utf8PathBuf],
    ) -> Result<CreateCodeTrackerOutcome> {
        validate_name(name)?;
        // `t3code/repos` or just `repos`: where it goes is `--path`.
        let (asked_parent, name) = match name.rsplit_once('/') {
            Some((parent, leaf)) => (Some(parent), leaf),
            None => (None, name),
        };
        if !crate::tracker::name_fits_id(name) {
            return Err(NewgitError::InvalidName(name.to_owned()));
        }
        let [mount] = paths else {
            return Err(NewgitError::Unsupported(format!(
                "a tracker in Git is mounted at one path: `newgit tracker create {name} --git \
                 --path <path>`"
            )));
        };
        let definition = TrackerDefinition::in_git(name, audience.to_owned(), mount)?;
        if definition.mount.as_str() == "." {
            return Err(NewgitError::Unsupported(format!(
                "`{name}` would be mounted at `.`, beside root: carve a directory (`--path apps/{name}`)"
            )));
        }
        // Inside another tracker's mount it is that tracker's child: defined
        // in its own `.newgit/trackers/`, mounted relative to it, and pinned
        // by its commits, so it goes wherever that tracker goes. The deepest
        // mount wins, so the outer tracker gives those files up.
        let parent = self
            .carved
            .iter()
            .filter(|tracker| {
                tracker.name != crate::tracker::ACCESS_TRACKER
                    && tracker.mounted()
                    && tracker.mount != definition.mount
                    && definition.mount.starts_with(&tracker.mount)
            })
            .max_by_key(|tracker| tracker.mount.components().count())
            .cloned();
        // Carved around a tracker, this one would not hold it: that tracker
        // stays its old parent's, and a view rooted here would lack its files.
        // Making it a child is a move, which changes its id.
        if let Some(inside) = self.carved.iter().find(|tracker| {
            tracker.mounted()
                && tracker.mount != definition.mount
                && tracker.mount.starts_with(&definition.mount)
        }) {
            return Err(NewgitError::Unsupported(format!(
                "`{}` is mounted inside `{}`, and a tracker cannot be carved around another yet: \
                 it would not become this one's child, and a view rooted here would lack its \
                 files",
                crate::tracker::tracker_path(&inside.name),
                definition.mount
            )));
        }
        let parent_path = parent
            .as_ref()
            .map(|parent| crate::tracker::tracker_path(&parent.name));
        if let Some(asked) = asked_parent
            && parent_path.as_deref() != Some(asked)
        {
            return Err(NewgitError::Unsupported(format!(
                "`{asked}/{name}` is not where --path {} puts it: that is `{}`",
                definition.mount,
                parent_path.map_or_else(|| name.to_owned(), |path| format!("{path}/{name}"))
            )));
        }
        // Carved out of a tracker, its files were going wherever that tracker
        // ships, and carving must not quietly drop them from a mirror. Not
        // past their audience, though.
        let parent_audience = parent
            .as_ref()
            .map_or(self.root.audience.as_str(), |parent| {
                parent.audience.as_str()
            });
        let inherits_export = audience == parent_audience || audience == "public";
        let definition = if inherits_export {
            definition.with_export(vec![crate::export_target::ExportEntry::Inherit])?
        } else {
            definition
        };
        let (definition, placed) = match &parent {
            Some(parent) => {
                let relative = definition
                    .mount
                    .strip_prefix(&parent.mount)
                    .expect("filtered to mounts under it");
                let definition = TrackerDefinition::in_git(name, audience.to_owned(), relative)?
                    .with_export(definition.export.clone())?;
                let mut placed = definition.clone();
                placed.nest_under(&parent.name, &parent.mount);
                (definition, placed)
            }
            None => (definition.clone(), definition),
        };
        self.refuse_root(&placed.name, "it always exists")?;
        if let Some(parent) = &parent
            && name == crate::tracker::leaf_name(&parent.name)
        {
            return Err(NewgitError::Unsupported(format!(
                "`{name}` cannot be `{name}`'s child: a tracker's own name in its \
                 `.newgit/trackers/` is its own definition"
            )));
        }
        if placed.name.len() > crate::tracker::MAX_ID_LEN {
            return Err(NewgitError::Unsupported(format!(
                "`{}` is too deep a name: a tracker's whole path has to fit in {} characters",
                crate::tracker::tracker_path(&placed.name),
                crate::tracker::MAX_ID_LEN
            )));
        }
        // Names are unique within their parent, as in a directory.
        if self
            .all_definitions()
            .iter()
            .any(|other| other.name == placed.name)
        {
            return Err(NewgitError::Unsupported(format!(
                "a tracker named `{}` already exists",
                crate::tracker::tracker_path(&placed.name)
            )));
        }
        let mut all: Vec<TrackerDefinition> =
            self.trackers.iter().chain(&self.carved).cloned().collect();
        all.push(self.root.clone());
        all.push(placed.clone());
        crate::tracker::resolve_ownership(&mut all)?;

        let root = self.store.paths().project_root.clone();
        let branch = self.project_branch().ok_or_else(|| {
            NewgitError::Unsupported(
                "the project root has no branch of its own checked out, and carving is a commit \
                 on it: check out its branch (`git switch <branch>`) first"
                    .to_owned(),
            )
        })?;
        let checked_out =
            crate::source::run_git_env(&["-C", root.as_str(), "symbolic-ref", "-q", "HEAD"], &[])
                .is_ok_and(|head| head.trim() == format!("refs/heads/{branch}"));
        if !checked_out {
            return Err(NewgitError::Unsupported(format!(
                "carving is a commit on the project root's branch, `{branch}`, which is not \
                 checked out there: `git switch {branch}` first"
            )));
        }
        let path = match &parent {
            Some(parent) => self
                .store
                .create_nested_tracker_definition(&parent.mount, &definition)?,
            None => self.store.create_tracker_definition(&definition)?,
        };
        let relative = path
            .strip_prefix(&root)
            .map(Utf8Path::to_path_buf)
            .unwrap_or_else(|_| path.clone());
        let message = format!("Create tracker `{name}` at {}", placed.mount);
        // Forced: inside an imported tracker, its `.gitignore` is upstream's.
        let committed = crate::source::run_git_env(
            &[
                "-C",
                root.as_str(),
                "add",
                "--force",
                "--",
                relative.as_str(),
            ],
            &[],
        )
        .and_then(|_| {
            crate::source::run_git_env(
                &[
                    "-C",
                    root.as_str(),
                    "commit",
                    "-q",
                    "--no-verify",
                    "-m",
                    &message,
                    "--only",
                    "--",
                    relative.as_str(),
                ],
                &[],
            )
        });
        if let Err(error) = committed {
            let _ = std::fs::remove_file(&path);
            return Err(error);
        }
        let tip = self.source.rev_parse(&format!("refs/heads/{branch}"))?;
        self.prepare_projection()?;
        let outcome = self.split_view_made(&tip, &BTreeSet::new(), Some(&tip))?;
        let instance_branch = format!("instances/{PROJECT_ROOT_INSTANCE}");
        self.land_tracker_branches(
            outcome
                .index
                .iter()
                .map(|(tracker, commit)| (tracker.as_str(), commit.as_str())),
            &instance_branch,
        )?;
        let pinned = self
            .source
            .rev_parse(&local_tracker_ref(
                &placed.name,
                &format!("instances/{PROJECT_ROOT_INSTANCE}"),
            ))
            .ok();
        Ok(CreateCodeTrackerOutcome {
            path,
            source: parent.map_or_else(|| self.root.name.clone(), |parent| parent.name),
            commits: u32::from(pinned.is_some()),
            inherits_export,
        })
    }

    /// Create a tracker in Git mounted at `mount` from another repository's
    /// history (docs/design/trackers.md, *The t3code milestone*, #140):
    /// branch `branch` of `from` (its `HEAD` when `None`) becomes the
    /// tracker's `main` unchanged — every id, signature, and merge as
    /// upstream has them, since a tracker is stored relative to its own root.
    /// Then one commit in the project root adds the definition (in `access`),
    /// the mount, and the pin: one ordinary view commit holding the files.
    /// The history stays in the tracker. The project root fast-forwards to it;
    /// `newgit merge main` publishes it, as for any new tracker.
    ///
    /// Refuses, leaving nothing behind, when anything is at `mount` already
    /// (committed or on disk) and when the history adds a file that, under
    /// the mount, a tracker outside Git owns.
    pub fn import_git_tracker(
        &self,
        name: &str,
        audience: &str,
        mount: &Utf8Path,
        from: &str,
        branch: Option<&str>,
    ) -> Result<ImportGitTrackerOutcome> {
        self.import_git_tracker_from(name, audience, mount, from, branch, None, None)
    }

    /// Bind tracker `home` (`owner/project[/path]`, in Git on the remote)
    /// into this project at `mount`, as `name`: one tracker in two roots, the
    /// second mount a symlink (docs/design/trackers.md, *One tracker, two
    /// roots*). Its `main` comes from its home's repo with a read password
    /// from its home project, and the definition says `link`, so its
    /// history, heads, and repo stay its home's: nothing is copied anywhere
    /// new. Then as for an import: one commit in the project root adds the
    /// definition, the mount, and the pin.
    pub fn link_git_tracker(
        &self,
        name: &str,
        mount: &Utf8Path,
        home: &str,
    ) -> Result<ImportGitTrackerOutcome> {
        let link = self.remote.as_ref().ok_or_else(|| {
            NewgitError::Unsupported(
                "a link names a tracker on the remote: this project has none (`newgit remote add`)"
                    .to_owned(),
            )
        })?;
        let parts: Vec<&str> = home.split('/').collect();
        if parts.len() < 2 || parts.iter().any(|part| part.is_empty()) {
            return Err(NewgitError::Unsupported(format!(
                "`{home}` is not a tracker's home: `<owner>/<project>` or `<owner>/<project>/<path>`"
            )));
        }
        let home_project = format!("{}/{}", parts[0], parts[1]);
        let client = link.connect(Acting::Login)?;
        let credential = client.credential(&home_project, &home_repo(home), Scope::Read)?;
        let url = credential.remote.clone().unwrap_or_default();
        let auth = basic_auth_header(&credential);
        self.import_git_tracker_from(
            name,
            "project-devs",
            mount,
            &url,
            Some("main"),
            Some(&auth),
            Some(home),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn import_git_tracker_from(
        &self,
        name: &str,
        audience: &str,
        mount: &Utf8Path,
        from: &str,
        branch: Option<&str>,
        auth: Option<&str>,
        home: Option<&str>,
    ) -> Result<ImportGitTrackerOutcome> {
        validate_name(name)?;
        if !crate::tracker::name_fits_id(name) {
            return Err(NewgitError::InvalidName(name.to_owned()));
        }
        self.refuse_root(name, "it always exists")?;
        let mut definition = TrackerDefinition::in_git(name, audience.to_owned(), mount)?;
        definition.link = home.map(str::to_owned);
        let mount = definition.mount.clone();
        if mount.as_str() == "." {
            return Err(NewgitError::Unsupported(format!(
                "`{name}` would be mounted at `.`, beside root: import it into a directory of its \
                 own (`--mount apps/{name}`)"
            )));
        }
        let root = self.store.paths().project_root.clone();
        let definition_path = self.store.paths().trackers.join(format!("{name}.toml"));
        if self
            .all_definitions()
            .iter()
            .any(|existing| existing.name == name)
            || definition_path.exists()
        {
            return Err(NewgitError::AlreadyExists(definition_path));
        }
        let mut all = self.all_definitions();
        all.push(definition.clone());
        crate::tracker::resolve_ownership(&mut all)?;

        let project_branch = self.project_branch().ok_or_else(|| {
            NewgitError::Unsupported(
                "the project root has no branch of its own checked out, and an import is a \
                 commit on it: check out its branch (`git switch <branch>`) first"
                    .to_owned(),
            )
        })?;
        let branch_ref = format!("refs/heads/{project_branch}");
        let checked_out =
            crate::source::run_git_env(&["-C", root.as_str(), "symbolic-ref", "-q", "HEAD"], &[])
                .is_ok_and(|head| head.trim() == branch_ref);
        if !checked_out {
            return Err(NewgitError::Unsupported(format!(
                "an import is a commit on the project root's branch, `{project_branch}`, which is \
                 not checked out there: `git switch {project_branch}` first"
            )));
        }
        let head = self.source.rev_parse(&branch_ref)?;
        let committed = crate::source::run_git_env(
            &[
                "-C",
                root.as_str(),
                "ls-tree",
                "--name-only",
                &head,
                "--",
                mount.as_str(),
            ],
            &[],
        )?;
        let on_disk = std::fs::read_dir(root.join(&mount))
            .map(|mut entries| entries.next().is_some())
            .unwrap_or_else(|_| root.join(&mount).symlink_metadata().is_ok());
        if !committed.trim().is_empty() || on_disk {
            return Err(NewgitError::Unsupported(format!(
                "`{mount}` already has files, and an imported tracker starts from an empty \
                 directory. To give what is there its own history, carve it instead: `newgit \
                 tracker create {name} --git --path {mount}`"
            )));
        }

        // The project root's commits reach root first, so the import goes on
        // top of the root commit its tip stands for.
        self.sync_project_root()?;
        let base = self.source.rev_parse(&local_tracker_ref(
            &self.root.name,
            &format!("instances/{PROJECT_ROOT_INSTANCE}"),
        ))?;

        let fetched_ref = format!("refs/newgit/importing/{name}");
        let view_ref = format!("refs/newgit/importing/{name}-view");
        let cleanup = || {
            let _ = self.source.delete_ref(&fetched_ref);
            let _ = self.source.delete_ref(&view_ref);
        };
        let result = (|| {
            crate::source::run_git_env(
                &[
                    "-C",
                    root.as_str(),
                    "fetch",
                    "--quiet",
                    "--no-tags",
                    "--no-write-fetch-head",
                    "--",
                    from,
                    &format!("+{}:{fetched_ref}", branch.unwrap_or("HEAD")),
                ],
                &crate::source::auth_env(auth),
            )?;
            let imported = self
                .source
                .rev_parse(&format!("{fetched_ref}^{{commit}}"))?;
            if let Some((commit, path, tracker)) = crate::compose::find_outside_git_under(
                &root,
                &[&imported],
                &[],
                &all,
                Some(&mount),
            )? {
                // All of an import is new to this project, and would be sent
                // to its remote and its targets, so all of it is judged.
                let inside = path
                    .strip_prefix(&format!("{mount}/"))
                    .unwrap_or(path.as_str());
                return Err(NewgitError::SplitRefused(format!(
                    "commit {} of {from} adds `{path}`, which belongs to `{tracker}`, a tracker \
                     outside Git: its files (secrets among them) never come in or leave through \
                     Git, so nothing was imported. Every commit of an import is new here, so \
                     every one is checked. To import it, take `{inside}` out of that history \
                     (in a clone, `git filter-repo --invert-paths --path {inside}`) and import \
                     from the clone; if `{path}` is not a secret, take it out of `{tracker}`'s \
                     paths instead",
                    short(&commit)
                )));
            }
            let commits: usize = crate::source::run_git_env(
                &["-C", root.as_str(), "rev-list", "--count", &imported],
                &[],
            )?
            .trim()
            .parse()
            .unwrap_or(0);
            let submodules = !crate::source::run_git_env(
                &[
                    "-C",
                    root.as_str(),
                    "ls-tree",
                    "--name-only",
                    &imported,
                    "--",
                    ".gitmodules",
                ],
                &[],
            )?
            .trim()
            .is_empty();

            let message = match home {
                Some(home) => format!("Link `{name}` at {mount} to `{home}`\n"),
                None => format!(
                    "Import `{name}` at {mount} from {}\n",
                    recorded_source(from)
                ),
            };
            let text = toml::to_string_pretty(&definition.to_file()).map_err(|source| {
                NewgitError::TomlWrite {
                    label: format!("tracker `{name}`"),
                    source,
                }
            })?;
            let pin = (name.to_owned(), imported.clone());
            let (root_commit, moved) =
                self.commit_definition(&base, name, &text, &message, &pin)?;
            let view = self
                .compose_here(&view_ref, &root_commit)?
                .ok_or_else(|| NewgitError::Unsupported("the import composes to nothing".into()))?;
            if !self.source.is_ancestor(&head, &view)? {
                return Err(NewgitError::Unsupported(format!(
                    "the import would not go on top of `{project_branch}`, so nothing was imported"
                )));
            }
            crate::source::run_git_env(
                &["-C", root.as_str(), "merge", "--ff-only", "-q", &view],
                &[],
            )
            .map_err(|error| {
                NewgitError::Unsupported(format!(
                    "the project root could not take the import (uncommitted changes in the \
                     way?), so nothing was imported: {error}"
                ))
            })?;
            self.land_root_commit(PROJECT_ROOT_INSTANCE, &root_commit, &moved, &view)?;
            self.source
                .update_ref(&local_tracker_ref(name, "main"), &imported)?;
            self.publish_carved_refs(&[(name, "main")])?;
            Ok(ImportGitTrackerOutcome {
                path: definition_path.clone(),
                mount: mount.clone(),
                main: imported,
                commits,
                view,
                submodules,
            })
        })();
        cleanup();
        result
    }

    /// A commit on root commit `base` adding definition `name` (`text`)
    /// where `base` keeps its definitions: in `access`, a commit of its own
    /// with the same author, committer, and message, so it composes inline as
    /// the other half of the same work; before `access` is carved, root's
    /// own tree — and pinning `pin`, `(tracker, commit)`. Returns the root
    /// commit and the children it moved.
    fn commit_definition(
        &self,
        base: &str,
        name: &str,
        text: &str,
        message: &str,
        pin: &(String, String),
    ) -> Result<(String, Vec<(String, String)>)> {
        let root = self.store.paths().project_root.clone();
        let ident = |var: &str| -> Result<Vec<u8>> {
            Ok(
                crate::source::run_git_env(&["-C", root.as_str(), "var", var], &[])?
                    .trim()
                    .as_bytes()
                    .to_vec(),
            )
        };
        let author = ident("GIT_AUTHOR_IDENT")?;
        let committer = ident("GIT_COMMITTER_IDENT")?;
        let blob = {
            use std::io::Write as _;
            let mut child = crate::git::command()
                .arg("-C")
                .arg(root.as_str())
                .args(["hash-object", "-w", "--stdin"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .map_err(|source| NewgitError::io(&root, source))?;
            child
                .stdin
                .take()
                .expect("piped stdin")
                .write_all(text.as_bytes())
                .map_err(|source| NewgitError::io(&root, source))?;
            let output = child
                .wait_with_output()
                .map_err(|source| NewgitError::io(&root, source))?;
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        let file = (b"100644".to_vec(), blob);
        let mut objects = crate::objects::Objects::open(&root)?;
        let commit = objects.commit(base)?;
        let pins = crate::compose::pins_in(&mut objects, &commit.tree)?;
        let access = crate::tracker::ACCESS_TRACKER;
        let mut moved = Vec::new();
        let tree = match pins.get(access) {
            Some(pin) => {
                let access_commit = objects.commit(pin)?;
                let file_name = format!("{name}.toml");
                if objects.entry_at(&access_commit.tree, &file_name)?.is_some() {
                    return Err(NewgitError::AlreadyExists(Utf8PathBuf::from(format!(
                        "{}/{file_name}",
                        crate::tracker::DEFINITIONS_DIR
                    ))));
                }
                let access_tree = objects.set_path(&access_commit.tree, &file_name, Some(file))?;
                let made = objects.make_commit(
                    &access_tree,
                    std::slice::from_ref(pin),
                    &author,
                    &committer,
                    b"",
                    message.as_bytes(),
                );
                moved.push((access.to_owned(), made.clone()));
                objects.set_path(
                    &commit.tree,
                    format!("{}/{access}", crate::compose::PINS_DIR),
                    Some((crate::objects::GITLINK_MODE.to_vec(), made)),
                )?
            }
            None => objects.set_path(
                &commit.tree,
                format!("{}/{name}.toml", crate::tracker::DEFINITIONS_DIR),
                Some(file),
            )?,
        };
        let tree = objects.set_path(
            &tree,
            format!("{}/{}", crate::compose::PINS_DIR, pin.0),
            Some((crate::objects::GITLINK_MODE.to_vec(), pin.1.clone())),
        )?;
        moved.push(pin.clone());
        let made = objects.make_commit(
            &tree,
            &[base.to_owned()],
            &author,
            &committer,
            b"",
            message.as_bytes(),
        );
        objects.flush()?;
        Ok((made, moved))
    }

    /// Root commit `commit`, made on instance `slug`'s root branch with the
    /// children's commits in `children`, becomes that branch here and in the
    /// store; `view` is what it composed to.
    fn land_root_commit(
        &self,
        slug: &str,
        commit: &str,
        children: &[(String, String)],
        view: &str,
    ) -> Result<()> {
        let branch = format!("instances/{slug}");
        self.land_tracker_branches(
            std::iter::once((self.root.name.as_str(), commit)).chain(
                children
                    .iter()
                    .map(|(tracker, child)| (tracker.as_str(), child.as_str())),
            ),
            &branch,
        )?;
        self.source
            .update_ref(&format!("refs/newgit/views/instances/{slug}"), view)?;
        Ok(())
    }

    /// The project root's own branch: the one `newgit init` found checked out.
    fn project_branch(&self) -> Option<String> {
        std::fs::read_to_string(self.store.paths().project_branch_file())
            .ok()
            .map(|branch| branch.trim().to_owned())
            .filter(|branch| !branch.is_empty())
    }

    /// Bring the branches of every tracker in Git from the store into the project
    /// repo (`refs/newgit/trackers/<tracker>/…`), where composing and
    /// splitting run — one ref move when the project repo holds their
    /// history already, one fetch otherwise ([`crate::local_refs::sync`]).
    /// Trackers in Git only: the content of a tracker
    /// outside Git never enters the project repo, which is the one `git push
    /// --mirror` publishes and every workspace clone hardlinks.
    fn fetch_carved_trackers(&self) -> Result<()> {
        let store = self.store.paths().tracker_store.clone();
        crate::tracker_repo::ensure_store(&store)?;
        let refspecs: Vec<String> = self
            .carved_definitions()
            .iter()
            .map(|definition| {
                format!(
                    "+refs/trackers/{0}/*:refs/newgit/trackers/{0}/*",
                    definition.name
                )
            })
            .collect();
        crate::local_refs::sync(&self.store.paths().project_root, &store, &refspecs)
    }

    /// The reverse: branches of trackers in Git, made in the project repo,
    /// copied into the store under each tracker's own refs — every
    /// `(tracker, branch)` in one ref move or one fetch.
    ///
    /// The store is never shallow, so a tracker held as snapshots stays in
    /// the project repo, and [`Self::need_history`] brings its refs across.
    fn publish_carved_refs(&self, branches: &[(&str, &str)]) -> Result<()> {
        if branches.is_empty() {
            return Ok(());
        }
        let project = &self.store.paths().project_root;
        let held = crate::snapshots::held(project)?;
        let refspecs: Vec<String> = branches
            .iter()
            .filter(|(tracker, _)| !held.contains_key(*tracker))
            .map(|(tracker, branch)| {
                format!(
                    "+{}:refs/trackers/{tracker}/{branch}",
                    local_tracker_ref(tracker, branch)
                )
            })
            .collect();
        if refspecs.is_empty() {
            return Ok(());
        }
        let store = self.store.paths().tracker_store.clone();
        crate::tracker_repo::ensure_store(&store)?;
        crate::local_refs::sync(&store, project, &refspecs)
    }

    /// Set each tracker's `branch` in the project repo to its commit, and
    /// publish them all to the store: what landing a split does.
    fn land_tracker_branches<'a>(
        &self,
        commits: impl IntoIterator<Item = (&'a str, &'a str)>,
        branch: &str,
    ) -> Result<()> {
        let commits: Vec<(&str, &str)> = commits.into_iter().collect();
        let updates: Vec<(String, String)> = commits
            .iter()
            .map(|(tracker, commit)| (local_tracker_ref(tracker, branch), (*commit).to_owned()))
            .collect();
        self.source.update_refs(&updates)?;
        let published: Vec<(&str, &str)> = commits
            .iter()
            .map(|(tracker, _)| (*tracker, branch))
            .collect();
        self.publish_carved_refs(&published)
    }

    /// Root and every tracker in Git: what a view composes.
    fn carved_definitions(&self) -> Vec<TrackerDefinition> {
        std::iter::once(self.root.clone())
            .chain(self.carved.iter().cloned())
            .collect()
    }

    /// Where this project sits in the one namespace (#201): a project on a
    /// remote at `/remote/<owner>/<project>`, one only here at
    /// `/user/<project>`.
    pub fn namespace_root(&self) -> String {
        match &self.remote {
            Some(link) => format!("/remote/{}", link.project),
            None => format!("/user/{}", self.config.project.name),
        }
    }

    /// The tracker `cwd` is in, as a filesystem's working directory: the
    /// deepest tracker in Git mounted over it, or root.
    pub fn tracker_at(&self, cwd: &Utf8Path) -> String {
        // The enclosing checkout, the project root's or a workspace's: found
        // on disk, since `cwd` and a configured path may spell one directory
        // differently (a symlink on the way there).
        let Some(top) = cwd.ancestors().find(|dir| dir.join(".git").exists()) else {
            return self.root.name.clone();
        };
        let Ok(relative) = cwd.strip_prefix(top) else {
            return self.root.name.clone();
        };
        self.carved
            .iter()
            .filter(|definition| definition.mounted() && relative.starts_with(&definition.mount))
            .max_by_key(|definition| definition.mount.components().count())
            .map_or_else(
                || self.root.name.clone(),
                |definition| definition.name.clone(),
            )
    }

    /// The id of the tracker `given` names from `cwd`, read as a filesystem
    /// reads a path: from the tracker `cwd` is in, `..` going up, and from the
    /// top of the namespace with a leading `/`. A name is never looked for
    /// further up, so it means one thing wherever it is typed.
    pub fn resolve_tracker(&self, cwd: &Utf8Path, given: &str) -> Result<String> {
        let here = self.tracker_at(cwd);
        let top = self.namespace_root();
        let (mut path, rest): (Vec<String>, &str) = if given.starts_with('/') {
            if given == top {
                (Vec::new(), "")
            } else if let Some(rest) = given.strip_prefix(&format!("{top}/")) {
                (Vec::new(), rest)
            } else {
                return Err(NewgitError::Unsupported(format!(
                    "`{given}` is not in this project, which is `{top}`"
                )));
            }
        } else if here == self.root.name {
            (Vec::new(), given)
        } else {
            (
                here.split(crate::tracker::ID_SEPARATOR)
                    .map(ToOwned::to_owned)
                    .collect(),
                given,
            )
        };
        for part in rest.split('/').filter(|part| !part.is_empty()) {
            match part {
                "." => {}
                ".." => {
                    if path.pop().is_none() {
                        return Err(NewgitError::Unsupported(format!(
                            "`{given}` goes above this project, which is `{top}`"
                        )));
                    }
                }
                name => path.push(name.to_owned()),
            }
        }
        if path.is_empty() {
            return Ok(self.root.name.clone());
        }
        let id = path.join(crate::tracker::ID_SEPARATOR);
        let exists = |id: &str| {
            self.all_definitions()
                .iter()
                .any(|tracker| tracker.name == id)
        };
        if exists(&id) || here == self.root.name {
            return Ok(id);
        }
        let hint = if exists(given) {
            format!(": from anywhere it is `{top}/{given}`")
        } else {
            String::new()
        };
        Err(NewgitError::Unsupported(format!(
            "no tracker `{given}` in `{}`{hint}",
            crate::tracker::tracker_path(&here)
        )))
    }

    /// Every definition, trackers outside Git included: what names the owner of
    /// a path nothing bound owns.
    pub fn all_definitions(&self) -> Vec<TrackerDefinition> {
        self.carved_definitions()
            .into_iter()
            .chain(self.trackers.iter().cloned())
            .collect()
    }

    /// Get the project repo ready to compose or split: the branches of the
    /// trackers in Git are in the project repo.
    fn prepare_projection(&self) -> Result<()> {
        self.fetch_carved_trackers()
    }

    /// Whether `tracker` is fetched as snapshots here: it is held that way
    /// now, or it is new to a project that holds any. A project cloned
    /// `--full`, or from before snapshots, is never shallow, so never this.
    fn snapshots_here(&self, tracker: &str) -> Result<bool> {
        let project = &self.store.paths().project_root;
        let held = crate::snapshots::held(project)?;
        if held.contains_key(tracker) {
            return Ok(true);
        }
        Ok(!held.is_empty()
            && tracker != self.root.name
            && self
                .source
                .refs_under(&format!("refs/newgit/trackers/{tracker}/"))?
                .is_empty())
    }

    /// Bring `tracker`'s whole history here, the first time something needs
    /// it: the one way history arrives on a project cloned with snapshots.
    /// Anything that asks about a child's ancestry calls this first, because
    /// Git answers from a shallow commit as though it had no parents, which
    /// reads as a wrong answer, not a failure. Nothing for a tracker whose
    /// history is here, which is every tracker of a full clone.
    ///
    /// The history lands in `trackers.git`, which is never shallow, so a
    /// fetch the remote drops steps and resumes as any whole fetch does.
    /// `--unshallow` from there deepens only what that store knows, so every
    /// other tracker stays a snapshot.
    pub fn need_history(&self, tracker: &str) -> Result<()> {
        let project = self.store.paths().project_root.clone();
        let snapshot =
            || -> Result<bool> { Ok(crate::snapshots::held(&project)?.contains_key(tracker)) };
        if !snapshot()? {
            return Ok(());
        }
        let Some(link) = &self.remote else {
            return Err(NewgitError::Unsupported(format!(
                "`{tracker}` is here only as pinned snapshots, and this project has no remote \
                 to fetch its history from"
            )));
        };
        let _lock = crate::snapshots::lock(&project)?;
        // Whoever held the lock may have brought it.
        if !snapshot()? {
            return Ok(());
        }
        let store = self.store.paths().tracker_store.clone();
        crate::tracker_repo::ensure_store(&store)?;
        let client = link.connect(Acting::Login)?;
        let repo = self.git_repo(&link.project, tracker);
        let credential = client.credential(&link.project, &repo, Scope::Read)?;
        let host = link
            .url
            .split_once("://")
            .map_or(link.url.as_str(), |(_, host)| host);
        eprintln!("fetching {tracker}'s history from {host}; this happens once");
        GitSource::fetch_refs(
            &[&format!("--git-dir={store}")],
            credential.remote.as_deref().unwrap_or_default(),
            &[format!("+refs/heads/*:refs/history/{tracker}/*")],
            Some(&basic_auth_header(&credential)),
        )?;
        crate::source::run_fetch(
            &[
                "-C",
                project.as_str(),
                "fetch",
                "--quiet",
                "--no-write-fetch-head",
                "--no-tags",
                "--unshallow",
                "--",
                store.as_str(),
                &format!("+refs/history/{tracker}/*:refs/newgit/remote/{tracker}/*"),
            ],
            &[],
        )?;
        if snapshot()? {
            return Err(NewgitError::Unsupported(format!(
                "`{tracker}`'s repo does not hold the commits root pins, so its history stops \
                 at them here"
            )));
        }
        // Everything made here while it was snapshots: the store has it from
        // now on, as for any tracker.
        GitSource::fetch_refs(
            &[&format!("--git-dir={store}")],
            project.as_str(),
            &[format!(
                "+refs/newgit/trackers/{tracker}/*:refs/trackers/{tracker}/*"
            )],
            None,
        )
    }

    /// Run `push`, a push from the project repo to a tracker's repo. A
    /// shallow repo's push names every shallow commit, and a remote may
    /// refuse those lines outright. So when one that looks like that fails
    /// here, every tracker held as snapshots gets its history, which leaves
    /// nothing to name, and the push runs once more. Pushing from anywhere
    /// else instead is no way round it: the outbox borrows these objects
    /// through alternates without the `shallow` file.
    fn pushing(&self, push: impl Fn() -> Result<()>) -> Result<()> {
        let error = match push() {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        let held = crate::snapshots::held(&self.store.paths().project_root)?;
        if held.is_empty() || !crate::source::refused_shallow(&error) {
            return Err(error);
        }
        eprintln!(
            "the remote refused a push from this snapshot clone ({error}); fetching every \
             mounted tracker's history and pushing again"
        );
        for tracker in held.keys() {
            self.need_history(tracker)?;
        }
        push()
    }

    /// Bring what composing root commit `commit` needs and this project does
    /// not hold yet: every commit its history pins of the trackers held as
    /// snapshots, and of `also` (tracker → a commit a list names). Composing
    /// leaves out a pin it cannot find, so without this a commit brought
    /// from the remote would compose to a view missing a child. Nothing, not
    /// even a walk, in a project that holds no snapshots.
    fn bring_pins(&self, root: &str, commit: &str, also: &BTreeMap<String, String>) -> Result<()> {
        let project = self.store.paths().project_root.clone();
        let held = crate::snapshots::held(&project)?;
        if held.is_empty() && also.is_empty() {
            return Ok(());
        }
        let tips = [commit.to_owned()];
        for tracker in crate::snapshots::cutting_root(&project, &tips, &held)? {
            self.need_history(&tracker)?;
        }
        let Some(link) = &self.remote else {
            return Ok(());
        };
        let wanted: BTreeSet<&String> = held.keys().chain(also.keys()).collect();
        let mut client = None;
        let absent = crate::snapshots::fetch_pins(&project, root, &tips, also, &mut |tracker| {
            if !wanted.contains(&tracker.to_owned()) {
                return Ok(None);
            }
            if client.is_none() {
                client = Some(link.connect(Acting::Login)?);
            }
            let client = client.as_ref().expect("connected just now");
            let repo = self.git_repo(&link.project, tracker);
            let credential = client.credential(&link.project, &repo, Scope::Read)?;
            Ok(Some(crate::snapshots::Source {
                url: credential.remote.clone().unwrap_or_default(),
                auth: basic_auth_header(&credential),
            }))
        })?;
        for (tracker, commit) in absent {
            eprintln!("newgit: `{tracker}`'s repo does not have pinned commit {commit}");
        }
        Ok(())
    }

    /// Compose root commit `commit` into the view at `view_ref` here, for a
    /// reader of every tracker this machine has: the view commit.
    fn compose_here(&self, view_ref: &str, commit: &str) -> Result<Option<String>> {
        self.bring_pins(&self.root.name, commit, &BTreeMap::new())?;
        let project = self.store.paths().project_root.clone();
        let everything = |_: &str| true;
        let views = crate::compose::compose(
            &project,
            &self.root.name,
            &[(view_ref.to_owned(), commit.to_owned())],
            &crate::compose::ComposeOptions {
                readable: &everything,
                admit: None,
            },
        )?;
        Ok(views.into_iter().next().and_then(|view| view.tip))
    }

    /// Split view commit `tip` into root and the trackers it changed, for
    /// an instance that drops `dropped`: the root commit it becomes, and
    /// what it holds.
    fn split_view(
        &self,
        tip: &str,
        dropped: &BTreeSet<String>,
    ) -> Result<crate::compose::SplitOutcome> {
        self.split_view_made(tip, dropped, None)
    }

    fn split_view_made(
        &self,
        tip: &str,
        dropped: &BTreeSet<String>,
        newgit_made: Option<&str>,
    ) -> Result<crate::compose::SplitOutcome> {
        let project = self.store.paths().project_root.clone();
        let bound = |tracker: &str| !dropped.contains(tracker);
        let definitions = self.carved_definitions();
        let audience = |tracker: &str| {
            definitions
                .iter()
                .find(|definition| definition.name == tracker)
                .map(|definition| definition.audience.clone())
        };
        Ok(crate::compose::split(
            &project,
            tip,
            &crate::compose::SplitOptions {
                root: &self.root.name,
                bound: &bound,
                audience: &audience,
                newgit_made,
                need_history: &|tracker| self.need_history(tracker),
                forks_before: &self.fork_records(),
                settled: &self.settled_roots(),
            },
        )?)
    }

    /// Root's `main` wherever this machine has it: its own, and the remote's
    /// as last fetched and as last composed. What a split takes as the
    /// project's history, never to be made again.
    fn settled_roots(&self) -> Vec<String> {
        let root = &self.root.name;
        let listed = crate::source::run_git_env(
            &[
                "-C",
                self.store.paths().project_root.as_str(),
                "for-each-ref",
                "--format=%(objectname)",
                &local_tracker_ref(root, "main"),
                &format!("refs/newgit/remote/{root}/main"),
                ROOT_MAIN_ON_REMOTE,
            ],
            &[],
        )
        .unwrap_or_default();
        let mut roots: Vec<String> = listed.lines().map(ToOwned::to_owned).collect();
        roots.sort();
        roots.dedup();
        roots
    }

    /// Split instance `slug`'s commits up to `tip` into its tracker
    /// branches (`instances/<slug>`), in the project repo and the store:
    /// root's branch is the root commit `tip` became, and every tracker it
    /// pins gets its pin. The branch is the instance's state, so a reset
    /// moves it back.
    ///
    /// A path whose tracker this instance has not bound refuses the whole
    /// split, naming it. Secrets are checked where work leaves, by
    /// [`Self::refuse_outside_git`], against exactly what is sent.
    fn split_instance(&self, slug: &str, tip: &str) -> Result<usize> {
        Ok(self.split_instance_outcome(slug, tip)?.made.len())
    }

    /// [`Self::split_instance`], with what the split made of `tip`: a sync
    /// publishes that index, rather than splitting `tip` again (#325).
    fn split_instance_outcome(
        &self,
        slug: &str,
        tip: &str,
    ) -> Result<crate::compose::SplitOutcome> {
        self.prepare_projection()?;
        let dropped = if slug == PROJECT_ROOT_INSTANCE {
            BTreeSet::new()
        } else {
            let branch = self.store.find_branch(slug).ok();
            if let Some(branch) = &branch {
                self.learn_before_split(branch, tip);
            }
            branch.map(|branch| branch.dropped).unwrap_or_default()
        };
        let outcome = self.split_view(tip, &dropped)?;
        let branch = format!("instances/{slug}");
        self.land_tracker_branches(
            outcome
                .index
                .iter()
                .map(|(tracker, commit)| (tracker.as_str(), commit.as_str())),
            &branch,
        )?;
        Ok(outcome)
    }

    /// [`Self::learn_view_from`] before `branch`'s commits up to `tip` are
    /// split. Failing leaves the split to make root commits of its own for
    /// what the remote has split already, so a mirror sees those commits as
    /// new, until a later split learns of the remote's and splits this
    /// instance's again, onto them.
    fn learn_before_split(&self, branch: &BranchInstance, tip: &str) {
        if let Err(error) = self.learn_view_from(&branch.workspace_path, tip) {
            eprintln!(
                "newgit: could not read what the remote made of `main`, so commits exported \
                 from `{}` may not match a mirror's until it can: {error}",
                branch.slug
            );
        }
    }

    /// Refuse when any commit `rev_list` selects (in `repo`) adds or changes
    /// a file a tracker outside Git owns — every commit, every parent of a merge.
    /// The one gate for what trackers outside Git own: a push runs it over everything it sends,
    /// a sync over everything it uploads.
    fn refuse_outside_git(
        &self,
        repo: &Utf8Path,
        rev_list: &[&str],
        env: &[(String, String)],
    ) -> Result<()> {
        let all = self.all_definitions();
        let held = self.held_sealed_paths()?;
        let found = crate::compose::scan_outgoing(repo, rev_list, env, &all, &held, None)?;
        if let Some((commit, path, key)) = found.held_sealed {
            return Err(self.held_sealed_refusal(&commit, &path, &key));
        }
        match found.outside_git {
            None => Ok(()),
            Some((commit, path, tracker)) => Err(NewgitError::SplitRefused(format!(
                "commit {} changes `{path}`, which belongs to `{tracker}`, a tracker outside \
                 Git: its files (secrets among them) never leave this machine through Git. Take it out of that commit \
                 (`git rm --cached {path}` then `git commit --amend`, or an interactive rebase \
                 if the commit is older) and try again",
                &commit[..commit.len().min(12)]
            ))),
        }
    }

    /// The refusal when a commit about to be pushed through Git adds or changes
    /// a path this machine has held encrypted content at, whatever tracker
    /// claims it now (a definition turned `git = true`, or a tracker in Git
    /// claiming the path, #338): the same confirmation a capture in
    /// plaintext waits for, `newgit tracker allow-plaintext <key>`, `key`
    /// being what it is held as ([`crate::tracker_repo::HeldSealed::held_as`]).
    fn held_sealed_refusal(&self, commit: &str, path: &str, key: &str) -> NewgitError {
        let owner = crate::tracker::owner_of(&self.all_definitions(), Utf8Path::new(path))
            .map_or_else(|| "root".to_owned(), |owner| owner.name.clone());
        let quoted = encryption::shell_quote(path);
        let release = encryption::shell_quote(key);
        NewgitError::PlaintextRefused(format!(
            "commit {} changes `{path}`, which held content encrypted to its audience on this \
             machine (captured encrypted here, or decrypted into a workspace here). It belongs \
             to `{owner}` now, a tracker in Git, so it would be pushed as it is. Definitions \
             arrive through `access`, `newgit merge main`, and `pull`, so it is not pushed until \
             you release the path on this machine: `newgit tracker allow-plaintext {release}`. \
             Or take it out of that commit (`git rm --cached {quoted}` then `git commit \
             --amend`, or an interactive rebase if the commit is older) and try again. Who \
             changed the definitions: `git log -p -- .newgit/trackers/`",
            &commit[..commit.len().min(12)]
        ))
    }

    /// Put branch `branch` here, composed from root's `main` in the tracker
    /// store: the project repo's `refs/heads/<branch>` and its working tree
    /// become the composed view, and that branch is the project root's own.
    /// What `newgit clone` ends with. Returns the view's commit.
    pub fn check_out_composed(&self, branch: &str) -> Result<String> {
        self.prepare_projection()?;
        let main = self
            .source
            .rev_parse(&local_tracker_ref(&self.root.name, "main"))?;
        let view = self
            .compose_here(
                &format!("refs/newgit/views/instances/{PROJECT_ROOT_INSTANCE}"),
                &main,
            )?
            .ok_or_else(|| NewgitError::Unsupported("`main` composes to nothing".to_owned()))?;
        let root = self.store.paths().project_root.clone();
        let git = |args: &[&str]| {
            let mut full = vec!["-C", root.as_str()];
            full.extend_from_slice(args);
            crate::source::run_git_env(&full, &[])
        };
        git(&["update-ref", &format!("refs/heads/{branch}"), &view])?;
        git(&["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")])?;
        git(&["reset", "-q", "--hard", &view])?;
        git(&["update-ref", ADOPTED_REF, &view])?;
        let file = self.store.paths().project_branch_file();
        std::fs::write(&file, format!("{branch}\n"))
            .map_err(|source| NewgitError::io(&file, source))?;
        Ok(view)
    }

    /// Refuse when anything about to be published from `rev` — every commit
    /// behind it, every parent of every merge, back to the history newgit
    /// adopted (as `newgit init` found it, or a clone received it) — adds or
    /// changes a file of a tracker outside Git. Every commit pushed is checked, view
    /// commits and tracker commits alike: a tracker's `main` can hold work
    /// merged here that no branch of the project root has. The
    /// one gate every path that sends work to the remote passes: sync, push,
    /// merge, and a project's first publication.
    fn refuse_unpublished(&self, revs: &[&str]) -> Result<()> {
        if revs.is_empty() {
            return Ok(());
        }
        let root = self.store.paths().project_root.clone();
        let adopted = self.source.rev_parse(ADOPTED_REF).ok();
        let mut args = revs.to_vec();
        args.push("--not");
        args.extend(adopted.as_deref());
        self.refuse_outside_git(&root, &args, &[])
    }

    /// [`Self::refuse_unpublished`] over tracker commits, each named with its
    /// tracker. A mounted tracker's commits hold its files at its own root,
    /// so they are judged where the view has them, under its mount: t3code's
    /// `AGENTS.md` is `apps/t3code/AGENTS.md`, not the `AGENTS.md` a tracker
    /// outside Git owns at the top. Everything else is judged as it is.
    fn refuse_unpublished_trackers(&self, commits: &[(&str, &str)]) -> Result<()> {
        self.refuse_dropped(commits, "sending them to the remote")?;
        let all = self.all_definitions();
        let root = self.store.paths().project_root.clone();
        let mut plain = Vec::new();
        for (tracker, commit) in commits {
            let mount = all
                .iter()
                .find(|definition| definition.name == *tracker)
                .filter(|definition| definition.mounted())
                .map(|definition| definition.mount.clone());
            let Some(mount) = mount else {
                plain.push(*commit);
                continue;
            };
            let held = self.held_sealed_paths()?;
            let outgoing =
                crate::compose::scan_outgoing(&root, &[commit], &[], &all, &held, Some(&mount))?;
            if let Some((found, path, key)) = outgoing.held_sealed {
                return Err(self.held_sealed_refusal(&found, &path, &key));
            }
            if let Some((found, path, owner)) = outgoing.outside_git {
                return Err(NewgitError::SplitRefused(format!(
                    "commit {} of `{tracker}` changes `{path}`, which belongs to `{owner}`, a \
                     tracker outside Git: its files (secrets among them) never leave this \
                     machine through Git. Take it out of `{tracker}`'s history and try again",
                    &found[..found.len().min(12)]
                )));
            }
        }
        self.refuse_unpublished(&plain)
    }

    /// The project root is the instance `main` (docs/design/trackers.md): bring
    /// its tracker branches up to its own branch — the one `newgit init`
    /// found checked out — not whatever it has checked out now.
    pub fn sync_project_root(&self) -> Result<usize> {
        self.route_project_root()?;
        let file = self.store.paths().project_branch_file();
        let branch = match std::fs::read_to_string(&file) {
            Ok(branch) => branch.trim().to_owned(),
            Err(_) => {
                let Ok(branch) = crate::source::run_git_env(
                    &[
                        "-C",
                        self.store.paths().project_root.as_str(),
                        "symbolic-ref",
                        "--short",
                        "-q",
                        "HEAD",
                    ],
                    &[],
                ) else {
                    return Ok(0);
                };
                let branch = branch.trim().to_owned();
                std::fs::write(&file, format!("{branch}\n"))
                    .map_err(|source| NewgitError::io(&file, source))?;
                branch
            }
        };
        let Ok(tip) = self.source.rev_parse(&format!("refs/heads/{branch}")) else {
            return Ok(0);
        };
        // Failing leaves the split to make commits of its own, which merge.
        let _ = self.learn_pulled_view(&tip);
        self.split_instance(PROJECT_ROOT_INSTANCE, &tip)
    }

    /// `git pull` in the project root brings view commits this machine did
    /// not make. Most split back to the very root commit the remote has, but
    /// one that landed through a mirror names the mirror's commit, which only
    /// the remote's root commit records. So when the commit `tip` shares with
    /// `origin/main` has no note yet, compose the remote's `main` here, which
    /// notes every view commit of it.
    fn learn_pulled_view(&self, tip: &str) -> Result<()> {
        let Some(link) = &self.remote else {
            return Ok(());
        };
        let project = self.store.paths().project_root.clone();
        let Ok(fetched) = self.source.rev_parse(&format!(
            "refs/remotes/{PUBLISH_REMOTE}/{PROJECT_ROOT_INSTANCE}"
        )) else {
            return Ok(());
        };
        self.learn_view(link, Acting::Login, &project, tip, &fetched)
    }

    /// [`Self::learn_pulled_view`] for an instance, against what its workspace
    /// fetched: a workspace's `git pull` brings view commits this repo's own
    /// `origin` has not heard of, and without their notes a split would make
    /// root commits of its own that have lost what a mirror merged.
    fn learn_view_from(&self, workspace: &Utf8Path, tip: &str) -> Result<()> {
        let Some(link) = &self.remote else {
            return Ok(());
        };
        let main = format!("refs/remotes/{PUBLISH_REMOTE}/{PROJECT_ROOT_INSTANCE}");
        // The remote's `main` as the workspace fetched it, and as the project
        // root did: an instance spawned on a `main` the project root fetched
        // and never pulled (a Claude Code worktree's fresh base) starts there,
        // in a workspace whose own `origin/main` is the project root's branch.
        let mut fetched: Vec<String> = Vec::new();
        if let Ok(commit) = crate::source::run_git_env(
            &[
                "-C",
                workspace.as_str(),
                "rev-parse",
                "--verify",
                "--quiet",
                &main,
            ],
            &[],
        ) {
            fetched.push(commit.trim().to_owned());
        }
        fetched.extend(self.source.rev_parse(&main).ok());
        fetched.dedup();
        let project = self.store.paths().project_root.clone();
        for fetched in &fetched {
            // Not merged yet, so not in anything being split.
            if self
                .source
                .rev_parse(&format!("{fetched}^{{commit}}"))
                .is_err()
            {
                continue;
            }
            // As the workspace: a push from it may have no login behind it.
            self.learn_view(link, Acting::Workspace(workspace), &project, tip, fetched)?;
        }
        Ok(())
    }

    /// Note the view commits `tip` shares with `fetched`, the remote's `main`,
    /// by composing that `main` here, unless the commit they share is noted.
    fn learn_view(
        &self,
        link: &RemoteLink,
        acting: Acting<'_>,
        project: &Utf8Path,
        tip: &str,
        fetched: &str,
    ) -> Result<()> {
        let shared = self.source.merge_base(tip, fetched)?;
        // A note is only as good as its root commit: one this repo split for
        // itself is not the one the remote made, and has lost what a mirror
        // merged. Composing `main` below writes the right one over it.
        let remote_root = self.source.rev_parse(ROOT_MAIN_ON_REMOTE).ok();
        if let Some((_, root)) = crate::compose::read_root(project, &shared)?
            && remote_root
                .is_some_and(|remote| self.source.is_ancestor(&root, &remote).unwrap_or(true))
        {
            return Ok(());
        }
        let client = link.connect(acting)?;
        // Composed at this root already, its notes intact: composing it again
        // writes the same notes. Without this, a project root ahead of the
        // remote's `main` (whose shared commit is noted with a root the remote
        // never made) recomposed all of `main` on every push, twice: once in
        // the checkpoint's sync, once in the push. The project's own record
        // says where `main` is; its trackers are fetched only to compose it.
        //
        // With every pin this machine has now, too: composing leaves out a
        // pin that is not here, so a `main` composed before one of its
        // trackers arrived noted views the remote never served, and the
        // commits the remote did serve were split again.
        let view = "refs/newgit/views/branches/main";
        let composed = |root: &str| {
            self.source.rev_parse(ROOT_MAIN_ON_REMOTE).ok().as_deref() == Some(root)
                && self.source.rev_parse(view).ok().is_some_and(|commit| {
                    crate::compose::read_root(project, &commit)
                        .ok()
                        .flatten()
                        .is_some_and(|(_, noted)| noted == root)
                        && self.composed_with_every_pin(project, &commit, root)
                })
        };
        let recorded = client.project(link.project.as_str())?;
        let main_root = recorded
            .branches
            .iter()
            .find(|branch| branch.name == PROJECT_ROOT_INSTANCE)
            .and_then(|branch| branch.list.get(&self.root.name));
        if main_root.is_some_and(|root| composed(root)) {
            return Ok(());
        }
        let list = self.branch_list(
            Some((client.as_ref(), link.project.as_str())),
            PROJECT_ROOT_INSTANCE,
        )?;
        if let Some(root) = list.get(&self.root.name)
            && !composed(root)
        {
            // A tracker whose commit did not come would be left out of the
            // view composed, which is then not the one the remote serves:
            // said, and tried again at the next split rather than composed
            // and taken as done.
            let lacking: Vec<String> = list
                .iter()
                .filter(|(_, commit)| {
                    self.source
                        .rev_parse(&format!("{commit}^{{commit}}"))
                        .is_err()
                })
                .map(|(tracker, commit)| {
                    format!(
                        "`{}` at {}",
                        crate::tracker::tracker_path(tracker),
                        &commit[..commit.len().min(12)]
                    )
                })
                .collect();
            if !lacking.is_empty() {
                return Err(NewgitError::Unsupported(format!(
                    "the remote's `main` pins {}, which its repo did not send",
                    lacking.join(", ")
                )));
            }
            self.compose_here(view, root)?;
            self.source.update_ref(ROOT_MAIN_ON_REMOTE, root)?;
        }
        Ok(())
    }

    /// Whether `view`, composed from root commit `root`, holds what `root`
    /// composes to with every pin this machine has now.
    fn composed_with_every_pin(&self, project: &Utf8Path, view: &str, root: &str) -> bool {
        let trees = || -> Result<(String, String)> {
            let mut objects = crate::objects::Objects::open(project)?;
            let composed = objects.commit(view)?.tree;
            Ok((composed, crate::compose::view_tree(&mut objects, root)?))
        };
        trees().is_ok_and(|(composed, now)| composed == now)
    }

    /// On a linked project, make the project root's `origin` the remote's
    /// Git endpoint, as a workspace's is. A mirror withholding a tracker has
    /// ids of its own, so `git pull` from it would bring in commits that are
    /// not the project's; the endpoint serves the project's own. `git push`
    /// goes to the outbox, as a workspace's does, and
    /// [`Self::receive_project_push`] merges and exports what it brings. Each
    /// `branches = true` target is a remote too, for `gh`, and pushing to it
    /// straight is refused, as in a workspace.
    ///
    /// Run by `newgit remote add` and whenever the project root is synced,
    /// which moves a project linked before this; a repeat costs one read of
    /// the config.
    pub fn route_project_root(&self) -> Result<()> {
        let Some(link) = &self.remote else {
            return Ok(());
        };
        let root = self.store.paths().project_root.clone();
        let endpoint = format!("{}/{}.git", link.url.trim_end_matches('/'), link.project);
        let targets = self.export_targets().unwrap_or_default();
        let targets: Vec<&ExportTarget> = targets.iter().filter(|target| target.branches).collect();
        let set = crate::source::run_git_env(
            &["-C", root.as_str(), "config", "--get-regexp", "^remote\\."],
            &[],
        )
        .unwrap_or_default();
        let has = |key: &str, value: &str| {
            set.lines().any(|line| {
                line.split_once(' ')
                    .is_some_and(|(found, text)| found == key && text == value)
            })
        };
        let outbox = self.outbox();
        let receive_pack = self.receive_pack_command(PROJECT_ROOT_INSTANCE);
        if has("remote.origin.url", &endpoint)
            && has("remote.origin.pushurl", outbox.as_str())
            && has("remote.origin.receivepack", &receive_pack)
            && targets
                .iter()
                .all(|target| has(&format!("remote.{}.url", target.name), &target.push_url()))
            && set.lines().all(|line| {
                let Some((key, command)) = line.split_once(' ') else {
                    return true;
                };
                let remote = key
                    .strip_prefix("remote.")
                    .and_then(|rest| rest.strip_suffix(".receivepack"));
                remote.is_none_or(|remote| {
                    !command.contains(" --export-target ")
                        || targets.iter().any(|target| target.name == remote)
                })
            })
        {
            return Ok(());
        }
        let config = |key: &str, value: &str| {
            crate::source::run_git_env(&["-C", root.as_str(), "config", key, value], &[]).map(drop)
        };
        self.ensure_push_route(&outbox)?;
        GitSource::workspace_route_origin(&root, Some(&endpoint), &outbox, &receive_pack)?;
        if !set.contains("remote.origin.fetch") {
            config("remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*")?;
        }
        GitSource::workspace_use_credential_helper(
            &root,
            &[&endpoint],
            &format!("!{} credential", sh_quote(&newgit_program())),
        )?;
        if let Some(branch) = self.project_branch()
            && branch == PROJECT_ROOT_INSTANCE
            && !crate::source::run_git_env(
                &[
                    "-C",
                    root.as_str(),
                    "config",
                    "--get",
                    &format!("branch.{branch}.remote"),
                ],
                &[],
            )
            .is_ok_and(|remote| !remote.is_empty())
        {
            config(&format!("branch.{branch}.remote"), "origin")?;
            config(
                &format!("branch.{branch}.merge"),
                &format!("refs/heads/{branch}"),
            )?;
        }
        let owned: Vec<ExportTarget> = targets.into_iter().cloned().collect();
        self.route_export_remotes(
            &root,
            PROJECT_ROOT_INSTANCE,
            &owned,
            &outbox,
            &BTreeSet::new(),
        )?;
        if owned.is_empty() {
            return Ok(());
        }
        let definitions = self.carved_definitions();
        let resolved = route_to_targets(
            &owned,
            std::slice::from_ref(&self.root.name),
            |target, tracker| {
                definitions
                    .iter()
                    .find(|definition| definition.name == tracker)
                    .is_some_and(|definition| {
                        export_reason(target, definition) != ExportReason::Withheld
                    })
            },
        )
        .resolved;
        if let Some(target) = resolved {
            config(&format!("remote.{target}.gh-resolved"), "base")?;
        }
        Ok(())
    }

    /// Where `tracker`'s history is for `instance` (its branch, once its
    /// work has been split), or its `main`: the store and the ref, for `git
    /// log`. An instance's branch is brought up to its last checkpoint
    /// first.
    pub fn tracker_log_target(
        &self,
        tracker: &str,
        instance: Option<&str>,
    ) -> Result<(Utf8PathBuf, String)> {
        let store = self.store.paths().tracker_store.clone();
        let known = tracker == self.root.name
            || self
                .carved
                .iter()
                .any(|definition| definition.name == tracker)
            || self
                .trackers
                .iter()
                .any(|definition| definition.name == tracker);
        if !known {
            return Err(NewgitError::UnknownTracker(tracker.to_owned()));
        }
        let in_git = tracker == self.root.name
            || self
                .carved
                .iter()
                .any(|definition| definition.name == tracker);
        if in_git {
            self.need_history(tracker)?;
        }
        let reference = match instance {
            Some(instance) => {
                let branch = self.store.find_branch(instance)?;
                if in_git {
                    let tip = self
                        .source
                        .rev_parse(&format!("refs/heads/{}", branch.source_ref))?;
                    self.split_instance(&branch.slug, &tip)?;
                }
                format!("refs/trackers/{tracker}/instances/{}", branch.slug)
            }
            None => {
                if in_git {
                    self.sync_project_root()?;
                    format!("refs/trackers/{tracker}/instances/main")
                } else {
                    format!("refs/trackers/{tracker}/main")
                }
            }
        };
        Ok((store, reference))
    }

    /// Refuse a tracker command aimed at root or a tracker in Git, saying what
    /// to do instead: both are committed with Git.
    fn refuse_root(&self, tracker: &str, action: &str) -> Result<()> {
        let shown = crate::tracker::tracker_path(tracker);
        if self
            .carved
            .iter()
            .any(|definition| definition.name == tracker)
        {
            return Err(NewgitError::Unsupported(format!(
                "`{shown}` is a tracker in Git: its content is committed, and newgit splits your \
                 commits into it — {action}"
            )));
        }
        if tracker == self.root.name {
            return Err(NewgitError::Unsupported(format!(
                "`{tracker}` owns everything no other tracker claims, and its history is this \
                 project's own Git history: {action}"
            )));
        }
        Ok(())
    }

    /// Check that `branch` works right now (see [`Readiness`]).
    pub fn readiness(&self, branch: &BranchInstance) -> Readiness {
        let mut problems = Vec::new();
        if !branch.workspace_path.is_dir() {
            problems.push(format!(
                "its workspace is missing ({}); `newgit start {}` rebuilds it",
                branch.workspace_path, branch.name
            ));
            return Readiness {
                problems,
                starting: Vec::new(),
            };
        }
        let mut starting = Vec::new();
        let supervisor = self.supervisor(branch);
        let suspended = self.suspended(branch);
        // Every check up front, each on a thread of its own: a `[ready]
        // command` may take seconds waiting on something else, and an
        // instance's resources do not wait on each other to be asked (#276).
        // Used below only where the resource gets that far.
        let mut checked: BTreeMap<String, Option<Starting>> = std::thread::scope(|scope| {
            let asked: Vec<_> = branch
                .resources
                .iter()
                .filter_map(|(name, binding)| {
                    let definition = self.resource_definition(name).ok()?;
                    self.ready_to_check(branch, definition, &supervisor, &suspended)
                        .then(|| {
                            let check =
                                scope.spawn(|| self.not_up_yet(branch, definition, binding));
                            (name.clone(), check)
                        })
                })
                .collect();
            asked
                .into_iter()
                .map(|(name, check)| {
                    let not_yet = check
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                    (name, not_yet)
                })
                .collect()
        });
        for (name, binding) in &branch.resources {
            let Ok(definition) = self.resource_definition(name) else {
                continue;
            };
            let logs = self.store.paths().logs.join(&branch.slug);
            match binding.status {
                ResourceStatus::Ready => {}
                // The retry follows from what failed (#262). A render or an
                // export is fixed in a file or the definition and then bound
                // again; no action of the resource would redo it.
                ResourceStatus::Failed if binding.export_error.is_some() => {
                    problems.push(format!(
                        "`{name}` failed to bind: {} — fix `[exports]` in \
                         .newgit/resources/{name}.toml, then `newgit resource rebind {name}`",
                        binding.export_error.as_deref().unwrap_or_default()
                    ));
                    continue;
                }
                ResourceStatus::Failed if binding.render_error.is_some() => {
                    problems.push(format!(
                        "`{name}` failed to render: {} — fix that file's committed content or \
                         the `[[render]]` in .newgit/resources/{name}.toml, then \
                         `newgit resource rebind {name}`",
                        binding.render_error.as_deref().unwrap_or_default()
                    ));
                    continue;
                }
                ResourceStatus::Failed if binding.restore_error.is_some() => {
                    problems.push(format!(
                        "`{name}` failed to restore: {} — repair it, then `newgit undo` again; \
                         its logs are under {logs}",
                        binding.restore_error.as_deref().unwrap_or_default()
                    ));
                    continue;
                }
                ResourceStatus::Failed => {
                    let log = last_log_line(
                        last_action_log(&logs, name, definition.producing_action()),
                        &logs,
                    );
                    problems.push(match retry_command(definition) {
                        Some(retry) => format!("`{name}` failed — retry with `{retry}`; {log}"),
                        None => {
                            format!("`{name}` failed, and defines no action that retries it; {log}")
                        }
                    });
                    continue;
                }
                // Not always a dependency's doing: ports are claimed in the
                // record before `prepare` runs, so a resource is `Pending`
                // while that runs and after a spawn that died during it, and
                // it stays so once a dependency that failed comes up.
                ResourceStatus::Pending
                    if self.blocked_dependencies(branch, definition).is_empty() =>
                {
                    problems.push(format!(
                        "`{name}` has not been prepared — unless newgit is still preparing it, \
                         run `{}`",
                        retry_command(definition)
                            .unwrap_or_else(|| format!("newgit resource rebind {name}"))
                    ));
                    continue;
                }
                ResourceStatus::Pending => {
                    problems.push(format!(
                        "`{name}` never came up (a dependency of it did not)"
                    ));
                    continue;
                }
            }
            // Bound before its definition changed: a port, an export, a
            // render, a `prepare` or the running command it no longer
            // matches, with what applies it (#85).
            problems.extend(self.definition_drift(branch, definition, binding, &supervisor));
            for path in definition.identity_produces() {
                if !branch.workspace_path.join(path).exists() {
                    problems.push(format!(
                        "`{name}`'s {path} is missing — rebuild with `{}`",
                        retry_command(definition)
                            .unwrap_or_else(|| format!("newgit resource rebind {name}"))
                    ));
                }
            }
            // What spawn starts is part of the instance being up. One that
            // ended without newgit stopping it is down, whatever its record
            // says (#261). One newgit stopped is not a problem: that is what
            // `newgit stop` is for.
            if let Some((action_name, _)) = definition.autostart_action()
                && let ProcessState::Died(death) = supervisor.state(name)
            {
                problems.push(format!(
                    "`{name}.{action_name}` {} without being stopped — restart it with \
                     `newgit action {name}.{action_name}` or `newgit start`; {}",
                    death.describe(),
                    last_log_line(supervisor.last_log(name), &logs)
                ));
                continue;
            }
            // Never started, though its resource is ready: a spawn or a
            // `start` held it back behind a dependency that was not up
            // (#54). It is as down as one that died.
            if let Some((action_name, _)) = definition.autostart_action()
                && supervisor.state(name) == ProcessState::NeverStarted
            {
                problems.push(format!(
                    "`{name}.{action_name}` was not started — start it with `newgit start` or \
                     `newgit action {name}.{action_name}`"
                ));
                continue;
            }
            if let Some(Some(not_yet)) = checked.remove(name) {
                // Starting only within its `[ready] timeout_seconds` of being
                // started, or, with no process to watch, of being brought up
                // (#276). Past that, still starting and down look the same
                // from here, and the definition said how long up takes.
                //
                // A deadline only where one was declared: a `[ready]` said
                // what up means and how long it takes, or there is no process
                // whose being alive says anything. A supervised process with
                // no `[ready]` is starting for as long as it runs.
                let mut not_yet = not_yet;
                let running = supervisor.running_pid(name).is_some();
                if running {
                    not_yet.log = supervisor.log_path(name);
                }
                let since = if running {
                    supervisor.started_at(name)
                } else {
                    supervisor.came_up_at(name)
                };
                let timeout = definition.ready_timeout();
                let deadline = definition.ready.is_some() || !running;
                if !deadline
                    || since
                        .and_then(|since| since.elapsed().ok())
                        .is_some_and(|age| age < timeout)
                {
                    starting.push(not_yet);
                } else {
                    problems.push(not_yet.overdue(definition, timeout, &logs));
                }
            }
        }
        // A claimed port somebody else holds: what answers there is not this
        // instance, so it is not up and not starting either.
        let held = self.ports_held_elsewhere(branch, &supervisor, &suspended);
        starting.retain(|not_yet| !held.contains_key(&not_yet.resource));
        problems.extend(held.into_values().flatten());
        problems.extend(self.undefined_binding_problems(branch, &supervisor));
        problems.extend(self.unbound_definition_problems(branch));
        problems.extend(self.bound_definition_problems(branch));
        Readiness { problems, starting }
    }

    /// The resources `newgit stop` suspended and `start` has not resumed:
    /// down on purpose, so not checked for being up.
    fn suspended(&self, branch: &BranchInstance) -> BTreeSet<String> {
        self.load_stopped_record(branch)
            .map(|record| {
                record
                    .resources
                    .iter()
                    .filter(|entry| entry.is_resume())
                    .map(|entry| entry.name.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether `definition` is something to check for being up right now:
    /// its supervised process is running, or it has none to run and its
    /// `[ready]` names a check of its own (a stack its `prepare` started),
    /// and it is not suspended. A resource that is ready once its `prepare`
    /// exits, with nothing declared, has nothing to check.
    fn ready_to_check(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
        supervisor: &Supervisor,
        suspended: &BTreeSet<String>,
    ) -> bool {
        if supervisor.running_pid(&definition.name).is_some() {
            return true;
        }
        definition.has_ready_check()
            && !definition.has_long_running_action()
            && !suspended.contains(&definition.name)
            && branch
                .resources
                .get(&definition.name)
                .is_some_and(|binding| binding.status == ResourceStatus::Ready)
    }

    /// `None` when `definition` is up now; otherwise what it is waiting on.
    /// Up means its `[ready]` check passes, or, with none, every port it
    /// claims answers (#276).
    fn not_up_yet(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
        binding: &crate::branch::ResourceBinding,
    ) -> Option<Starting> {
        let name = &definition.name;
        let ready = definition.ready.as_ref();
        if let Some(url) = ready.and_then(|ready| ready.http.as_deref()) {
            let url = self.render_as_action_command(branch, definition, url);
            return http_answers(&url).err().map(|check| Starting {
                resource: name.clone(),
                ports: BTreeMap::new(),
                check: Some(check),
                log: None,
            });
        }
        if let Some(command) = ready.and_then(|ready| ready.command.as_deref()) {
            return self
                .ready_command_passes(branch, definition, command)
                .err()
                .map(|check| Starting {
                    resource: name.clone(),
                    ports: BTreeMap::new(),
                    check: Some(check),
                    log: None,
                });
        }
        let ports: BTreeMap<String, u16> = binding
            .resolved_ports
            .iter()
            .filter(|(_, port)| !port_answers(**port))
            .map(|(port_name, port)| (port_name.clone(), *port))
            .collect();
        (!ports.is_empty()).then(|| Starting {
            resource: name.clone(),
            ports,
            check: None,
            log: None,
        })
    }

    /// Run `[ready] command` once, as an action would run, with up to
    /// [`READY_CHECK_LIMIT`] to finish. `Err` says how it failed.
    fn ready_command_passes(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
        command: &str,
    ) -> std::result::Result<(), String> {
        // It may run any Git: what was read before it is read again after.
        let _foreign = crate::git::reads::foreign();
        let action = crate::resource::ActionSpec {
            command: Some(command.to_owned()),
            workdir: None,
            long_running: false,
            autostart: false,
            signal: None,
            captures: Vec::new(),
        };
        let (rendered, cwd) = self
            .action_invocation(branch, definition, &action, "ready")
            .map_err(|error| error.to_string())?;
        let env = self
            .assemble_env(branch)
            .map_err(|error| error.to_string())?;
        let mut check = std::process::Command::new("sh");
        check
            .arg("-c")
            .arg(&rendered)
            .current_dir(&cwd)
            .envs(env.iter().map(|(key, value)| (key, value)))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            // Its own group, so a check that hangs is killed with whatever
            // it started.
            check.process_group(0);
        }
        let mut child = check
            .spawn()
            .map_err(|error| format!("`{rendered}` could not run: {error}"))?;
        let deadline = std::time::Instant::now() + READY_CHECK_LIMIT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(status)) => {
                    return Err(match status.code() {
                        Some(code) => format!("`{rendered}` exited {code}"),
                        None => format!("`{rendered}` was killed"),
                    });
                }
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Ok(None) => {
                    #[cfg(unix)]
                    let _ = nix::sys::signal::killpg(
                        nix::unistd::Pid::from_raw(child.id() as i32),
                        nix::sys::signal::Signal::SIGKILL,
                    );
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "`{rendered}` did not finish within {}s",
                        READY_CHECK_LIMIT.as_secs()
                    ));
                }
                Err(error) => return Err(format!("`{rendered}`: {error}")),
            }
        }
    }

    /// How long the end of `spawn` waits for what it started to come up:
    /// the longest `[ready] timeout_seconds` among the bound resources,
    /// five seconds when none says.
    pub fn ready_wait(&self, branch: &BranchInstance) -> std::time::Duration {
        branch
            .resources
            .keys()
            .filter_map(|name| self.resource_definition(name).ok())
            .map(ResourceDefinition::ready_timeout)
            .max()
            .unwrap_or(DEFAULT_READY_WAIT)
    }

    /// [`Self::readiness`], after giving what is still starting up to `wait`
    /// to answer. Returns as soon as nothing is starting, so a spawn that
    /// started nothing, or whose servers are already up, waits not at all.
    pub fn readiness_after(&self, branch: &BranchInstance, wait: std::time::Duration) -> Readiness {
        let deadline = std::time::Instant::now() + wait;
        loop {
            let readiness = self.readiness(branch);
            if !readiness.is_starting() || std::time::Instant::now() >= deadline {
                return readiness;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }

    /// Whether every tree `definition` builds is in the workspace.
    fn produced_present(&self, branch: &BranchInstance, definition: &ResourceDefinition) -> bool {
        definition
            .identity_produces()
            .iter()
            .all(|path| branch.workspace_path.join(path).exists())
    }

    /// The tracker-path invariant, checked loudly: non-source tracker paths
    /// must be gitignored unless deliberately dual-tracked with source.
    pub fn gitignore_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        let paths: Vec<&str> = self
            .trackers
            .iter()
            .flat_map(|definition| definition.paths.iter().map(|path| path.as_str()))
            .collect();
        // Asked of Git once for every path, not once per path: this runs
        // ahead of most commands. A question Git could not answer warns of
        // nothing, as before.
        let tracked = self.source.tracked_among(&paths).ok();
        let ignored = self.source.ignored_among(&paths).ok();
        for definition in &self.trackers {
            for path in &definition.paths {
                let path = path.as_str();
                if tracked
                    .as_ref()
                    .is_some_and(|tracked| tracked.contains(path))
                {
                    warnings.push(format!(
                        "tracker `{}` owns `{path}`, which Git also tracks (dual-tracked): \
                         branch-local content will show as modifications and can be committed \
                         into source history — untrack it with `git rm --cached {path}` unless \
                         this is deliberate",
                        definition.name
                    ));
                } else if ignored
                    .as_ref()
                    .is_some_and(|ignored| !ignored.contains(path))
                {
                    warnings.push(format!(
                        "tracker `{}` owns `{path}` but the store repo does not gitignore it; \
                         agents may commit it into source history (fine only if deliberately \
                         dual-tracked)",
                        definition.name
                    ));
                }
            }
        }
        warnings
    }

    pub fn spawn(&self, name: &str, from: Option<&str>) -> Result<SpawnOutcome> {
        self.spawn_binding(name, from, &BindingChoice::default())
    }

    /// Spawn, binding what `choice` asks on top of the defaults (see
    /// [`Self::choose_binding`]).
    pub fn spawn_binding(
        &self,
        name: &str,
        from: Option<&str>,
        choice: &BindingChoice,
    ) -> Result<SpawnOutcome> {
        self.spawn_inner(name, from, choice, true)
    }

    /// The spawn itself. `autostart` false leaves the `autostart` actions to
    /// the caller: a spawn from a checkpoint starts them after its restore.
    fn spawn_inner(
        &self,
        name: &str,
        from: Option<&str>,
        choice: &BindingChoice,
        autostart: bool,
    ) -> Result<SpawnOutcome> {
        self.require_resolvable_graph()?;
        if choice.private && self.remote.is_none() {
            return Err(NewgitError::Unsupported(
                "a private instance is private on the project's newgit remote, and this project \
                 has none: nothing here could keep it private, and a `git push` would publish \
                 it. `newgit remote add` first"
                    .to_owned(),
            ));
        }
        let dropped = self.choose_binding(choice)?;
        validate_name(name)?;
        if branch_slug(name) == PROJECT_ROOT_INSTANCE {
            return Err(NewgitError::Unsupported(format!(
                "`{name}` is the project root's own instance — its tracker branches are \
                 `instances/{PROJECT_ROOT_INSTANCE}`; pick another name"
            )));
        }

        let slug = branch_slug(name);
        let _lock = self.lock_instance(&slug, name)?;
        let record_path = self.store.branch_record_path(&slug);
        if record_path.exists() {
            return Err(NewgitError::BranchInstanceExists {
                name: name.to_owned(),
                path: record_path,
            });
        }
        // The project root is the instance `main`; what it has committed
        // reaches its tracker branches before anything is composed from them.
        let projection_warning = self
            .sync_project_root()
            .err()
            .map(|error| error.to_string());

        let mut base = None;
        let created_source_branch = if self.source.branch_exists(name)? {
            if let Some(base) = from {
                return Err(NewgitError::Unsupported(format!(
                    "source branch `{name}` already exists; `--from {base}` only applies when \
                     creating a new branch"
                )));
            }
            false
        } else {
            let requested = from.unwrap_or("HEAD");
            let base_rev = self.source.rev_parse(requested)?;
            self.source.create_branch(name, &base_rev)?;
            // Prefer a branch name over the literal request ("HEAD") so
            // `status` has something readable to report drift against; a
            // bare SHA or tag names a fixed point, so there is nothing to
            // compare a moving base to and `resolve_branch_name` says so.
            if let Some(base_ref) = self.source.resolve_branch_name(requested)? {
                base = Some((base_ref, base_rev));
            }
            true
        };

        let source_rev = self.source.rev_parse(&format!("refs/heads/{name}"))?;
        let branch_source_rev = source_rev.clone();
        let workspace_path = self
            .config
            .workspace_root(&self.store.paths().project_root)
            .join(&slug);
        let mut branch = BranchInstance::new(name, name, source_rev, workspace_path)?;
        branch.private = choice.private;
        branch.created_source_branch = created_source_branch;
        if let Some((base_ref, base_rev)) = base {
            branch = branch.with_base(base_ref, base_rev);
        }

        branch.dropped = dropped;
        let template_warning = self.materializer().materialize_reporting(
            &self.source,
            &branch,
            &self.sparse_patterns(&branch.dropped),
            &self.export_mains_to_carry(&branch.dropped),
        )?;
        if !branch.dropped.is_empty() {
            self.apply_sparse_to(&branch, true)?;
        }

        // Before any lane content lands, make the clone's Git ignore the
        // paths trackers own and the trees resources build — otherwise both
        // arrive as untracked files an agent, or a checkpoint's `git add
        // -A`, can commit into source history.
        self.ensure_workspace_excludes(&branch)?;
        self.ensure_workspace_push(&branch)?;

        let mut tracker_outcomes = Vec::new();
        for definition in &self.trackers {
            if branch.dropped.contains(&definition.name) {
                continue;
            }
            let outcome = self.bind_tracker(&mut branch, definition, false)?;
            tracker_outcomes.push(outcome);
        }

        // Read before the record is written, so this reflects what was on
        // disk *before* this instance existed: anything found here was left
        // by a previous instance of the same name.
        let log = CheckpointLog::new(self.store.checkpoint_dir(&branch.slug), &branch.name);
        let existing = log.list()?.len();
        let inherited_checkpoints = if existing > 0 {
            Some(InheritedCheckpoints {
                existing,
                next_id: log.next_id()?,
            })
        } else {
            None
        };

        // Written before the resources bind, not after: the ports they are
        // given are claimed by writing them into this record, before their
        // `prepare` runs (see `claim_ports`).
        let record_path = self.store.create_branch_record(&branch)?;
        // After the record, so a cache moved out of the store sits in a
        // workspace newgit knows of, whatever happens next; before any
        // `prepare` or autostart runs in it.
        let caches = self.seed_caches(&branch);
        let resource_outcomes = self.bind_resources(&mut branch)?;
        self.store.save_branch_record(&branch)?;
        let started = if autostart {
            self.autostart(&branch, None)
        } else {
            Vec::new()
        };
        let left_behind = self.left_behind(&branch.workspace_path);

        // The instance exists locally whatever the remote says: a failure to
        // register is reported, not fatal, and retried at the next checkpoint.
        let remote_warning = self
            .register_remote(&mut branch)
            .err()
            .map(|error| error.to_string());

        let unfetched: Vec<(&str, &str)> = tracker_outcomes
            .iter()
            .filter_map(|outcome| Some((outcome.name.as_str(), outcome.unfetched.as_deref()?)))
            .collect();
        let unfetched_warning = unfetched.first().map(|(_, why)| {
            format!(
                "could not bring the remote's `main` of {} ({why}); `newgit tracker pull \
                 <tracker>` brings it later",
                unfetched
                    .iter()
                    .map(|(name, _)| format!("`{}`", crate::tracker::tracker_path(name)))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        });

        Ok(SpawnOutcome {
            unfetched_warning,
            branch,
            record_path,
            caches,
            created_source_branch,
            trackers: tracker_outcomes,
            resources: resource_outcomes,
            started,
            inherited_checkpoints,
            remote_warning,
            projection_warning,
            template_warning,
            behind: self.behind(&branch_source_rev).unwrap_or_default(),
            left_behind,
        })
    }

    /// The files [`SpawnOutcome::left_behind`] names: ignored in the
    /// project root, there, named like a secret, and missing from
    /// `workspace` once its trackers are bound. Missing is the test of "no
    /// tracker carries it", so a render or a resource that writes the file
    /// counts as carrying it too. A file a tracker other than `root` already
    /// owns is not named either: that tracker has no content for it yet, or
    /// this instance does not bind it, and the advice to make a tracker for
    /// it would be wrong. Only files: a wholly ignored directory is not
    /// looked into, so a `secrets/` ignored whole is not named. Best
    /// effort: a root Git cannot list names nothing.
    fn left_behind(&self, workspace: &Utf8Path) -> Vec<Utf8PathBuf> {
        let root = &self.store.paths().project_root;
        let Ok(entries) = crate::evict::ignored_entries(root) else {
            return Vec::new();
        };
        let definitions = self.all_definitions();
        entries
            .into_iter()
            .filter(|(path, dir)| {
                !dir && !path.starts_with(".newgit")
                    && looks_like_local_secret(path)
                    && !workspace.join(path).exists()
                    && crate::tracker::owner_of(&definitions, path)
                        .is_none_or(|owner| owner.name == self.root.name)
            })
            .map(|(path, _)| path)
            .collect()
    }

    /// Put an instance on the project's remote, if it has one and the instance
    /// is not there yet: register it (which forks nothing — an instance forks
    /// a tracker in Git the first time it changes it — and mints the
    /// workspace's own token), keep the token in the workspace's `.git/`, and
    /// point the workspace's `origin` at the project's Git endpoint.
    ///
    /// Idempotent: a registered instance is left alone, so callers retry it
    /// freely.
    fn register_remote(&self, branch: &mut BranchInstance) -> Result<()> {
        let Some(link) = &self.remote else {
            return Ok(());
        };
        // Bound here, yet with no token of this remote's (a move back over
        // a move cut short, which took the token and left the binding):
        // registered again, taking back the same instance for a token
        // scoped to it, rather than going on as the login.
        let mut tokenless = false;
        if let Some(bound) = &branch.remote {
            if link.holds(bound) {
                if !branch.workspace_path.join(".git").is_dir()
                    || crate::remote::workspace_has_token_from(&branch.workspace_path, &link.url)?
                {
                    return Ok(());
                }
                tokenless = true;
            } else {
                // `[remote]` names another remote than the one this instance is
                // registered on (a teammate's commit, an edit, a `checkout` of
                // an older config): nothing of it, its token least of all, goes
                // to either until `remote add` moves it.
                return Err(NewgitError::Unsupported(format!(
                    "`{}` is registered on {}, but [remote] names {}/{}: run `newgit remote \
                     add` in the project's store to move it there",
                    branch.name,
                    bound.url.as_deref().unwrap_or(&bound.endpoint),
                    link.url.trim_end_matches('/'),
                    link.project
                )));
            }
        }
        // Registered there before the project moved away and back: the
        // instance there is this one, taken back rather than refused, judged
        // by the URL it was registered under, as `[remote]` names it. A
        // binding the one-time update cleared (it recorded no URL, and its
        // endpoint was not `<url>/<project>.git`) asks to take back the
        // instance of its name in the same project wherever it registers
        // next: the remote hands it back only to its owner, as registered.
        let adopt = tokenless
            || branch
                .moved_off
                .iter()
                .any(|left| link.holds(left) || cleared_for(left, &link.project));
        let remote = link.connect(Acting::Login)?;
        // An earlier instance of the name that `cleanup` finished while the
        // remote could not be reached is still registered there: taken off
        // first, or registering this one is refused (409).
        self.finish_remote_removal(remote.as_ref(), link, branch)?;
        let registered = match remote.register_instance(
            &link.project,
            &branch.slug,
            &branch.source_rev,
            branch.private,
            adopt,
        ) {
            Ok(registered) => registered,
            // A binding the update cleared, and the remote will not hand the
            // instance back: the Worker does not know `adopt`, or the
            // instance there is not this one's.
            Err(NewgitError::Remote { status: 409, .. })
                if branch
                    .moved_off
                    .iter()
                    .any(|left| cleared_for(left, &link.project)) =>
            {
                return Err(NewgitError::Unsupported(format!(
                    "`{name}` is already registered on {url} in {project}, and {url} will not \
                     hand it back to this instance: it was registered before newgit recorded \
                     remotes' URLs, so newgit cleared its binding rather than guess which \
                     remote it was on. Spawn this work again under another name (`newgit \
                     spawn <name> --from-checkpoint {name}/<id>` brings a checkpoint of it)",
                    name = branch.name,
                    url = link.url.trim_end_matches('/'),
                    project = link.project,
                )));
            }
            Err(error) => return Err(error),
        };
        // Never assume it: a remote that does not know private instances
        // registers a public one. Stopping here keeps every sync of this
        // instance from running, so nothing of it leaves.
        if branch.private && !registered.instance.private {
            return Err(NewgitError::Unsupported(format!(
                "{} registered `{}` as an ordinary instance, not a private one (it predates \
                 private instances), so nothing of it will be synced there",
                link.project, branch.name
            )));
        }
        crate::remote::write_workspace_token(&branch.workspace_path, &link.url, &registered.token)?;
        branch.remote = Some(RemoteBinding {
            project: link.project.clone(),
            endpoint: registered.endpoint.clone(),
            url: Some(link.url.trim_end_matches('/').to_owned()),
        });
        branch
            .moved_off
            .retain(|left| !link.holds(left) && !cleared_for(left, &link.project));
        branch.updated_at = Utc::now();
        self.store.save_branch_record(branch)?;
        // `origin` now fetches the endpoint, and Git asks newgit for the
        // password — the workspace's own token.
        self.ensure_workspace_push(branch)?;
        GitSource::workspace_use_credential_helper(
            &branch.workspace_path,
            &[&registered.endpoint],
            &format!("!{} credential", sh_quote(&newgit_program())),
        )
    }

    /// Spawn a checkpoint here: a new instance named `name` that comes up as
    /// the checkpoint was — source (uncommitted work included), tracker
    /// content, and resource state such as a database restored from its dump.
    ///
    /// A checkpoint this machine has (`newgit checkpoints` lists it, even of
    /// an instance since removed) is spawned from here, as it is, with no
    /// remote involved. Any other comes from the project's remote, where
    /// trackers resolve for the person spawning, not the author: a per-user
    /// tracker gets *their own* content, a shared one the checkpoint's exact
    /// rev, and one they may not read nothing — each said in `warnings`.
    ///
    /// Built from parts that already exist: (fetch,) `spawn` at the
    /// checkpoint's head, copy the record into the new instance's own
    /// history, `undo` to it.
    pub fn spawn_from_checkpoint(
        &self,
        name: &str,
        from_instance: &str,
        checkpoint_id: &str,
    ) -> Result<SpawnFromCheckpointOutcome> {
        validate_name(name)?;
        let from_slug = branch_slug(from_instance);
        // Whether a failure below left an instance behind, or failed before
        // making one (or refused because one by the name exists).
        let existed = self.store.branch_record_path(&branch_slug(name)).exists();
        let local = CheckpointLog::new(self.store.checkpoint_dir(&from_slug), from_instance);
        let spawned = if local
            .list()?
            .iter()
            .any(|record| record.id == checkpoint_id)
        {
            self.spawn_from_local_checkpoint(name, &from_slug, local.load(checkpoint_id)?)
        } else if self.remote.is_none() {
            return Err(NewgitError::UnknownCheckpoint {
                instance: from_instance.to_owned(),
                id: checkpoint_id.to_owned(),
            });
        } else {
            self.spawn_from_remote_checkpoint(name, &from_slug, checkpoint_id)
        };
        spawned.map_err(|error| {
            if existed {
                return error;
            }
            self.half_built(name, &format!("{from_slug}/{checkpoint_id}"), error)
        })
    }

    /// A spawn from a checkpoint that failed after the instance was made:
    /// kept as far as it got, for inspection, as a plain spawn that fails
    /// midway is, and `error` extended with the commands that finish it
    /// (the undo to the checkpoint's copy in its own history) or remove
    /// it, so the spawn can be run again. `error` as it is when no instance
    /// was made.
    fn half_built(&self, name: &str, from: &str, error: NewgitError) -> NewgitError {
        let Ok(branch) = self.store.find_branch(name) else {
            return error;
        };
        let copy = self
            .checkpoint_log(&branch)
            .list()
            .ok()
            .and_then(|records| {
                records
                    .into_iter()
                    .find(|record| record.instance.as_deref() == Some(branch.id.as_str()))
                    .map(|record| record.id)
            });
        let finish = match copy {
            Some(id) => format!(
                "Fix what failed, then `newgit undo {} --to {id}` restores it to {from}; or ",
                branch.name
            ),
            None => String::new(),
        };
        NewgitError::Unsupported(format!(
            "{error}\n`{}` was spawned but not restored to {from}, and is kept as it is for \
             inspection (its workspace is {}). {finish}`newgit remove {} --purge` removes it, \
             so `newgit spawn {} --from-checkpoint {from}` can run again",
            branch.name, branch.workspace_path, branch.name, branch.name
        ))
    }

    /// [`Self::spawn_from_checkpoint`] of a checkpoint on this machine: its
    /// commits are in the store under its own ref, and its tracker revs in
    /// the lanes, so the record is used as it stands.
    fn spawn_from_local_checkpoint(
        &self,
        name: &str,
        from_slug: &str,
        mut record: CheckpointRecord,
    ) -> Result<SpawnFromCheckpointOutcome> {
        let _lock = self.lock_instance(&branch_slug(name), name)?;
        let checkpoint_id = record.id.clone();
        let tip = self.source.rev_parse(&record.source.store_ref)?;
        // The tracker branches start where the checkpoint's committed work
        // split, as they did for the instance that took it.
        self.prepare_projection()?;
        let trackers: Vec<(String, String)> = self
            .split_view(&record.source.head_rev, &record.dropped)?
            .index
            .into_iter()
            .collect();
        let mut warnings = Vec::new();
        for state in &mut record.tracker_states {
            if let Some(rev) = &state.content_rev
                && self
                    .trackers
                    .iter()
                    .any(|definition| definition.name == state.name)
                && !self.lane(&state.name).has_rev(rev)
            {
                warnings.push(format!(
                    "tracker `{}`: its rev {rev} is no longer on this machine",
                    state.name
                ));
                state.content_rev = None;
            }
        }
        record.message = Some(format!("spawned from {from_slug}/{checkpoint_id}"));
        self.finish_spawn_from_checkpoint(name, record, &tip, &trackers, None, None, warnings)
    }

    /// [`Self::spawn_from_checkpoint`] of a checkpoint on the project's
    /// remote.
    fn spawn_from_remote_checkpoint(
        &self,
        name: &str,
        from_slug: &str,
        checkpoint_id: &str,
    ) -> Result<SpawnFromCheckpointOutcome> {
        let link = self.remote.as_ref().ok_or(NewgitError::NoRemote)?;
        // Held across the spawn and the undo that finishes it: nothing else
        // gets to see the instance half-built.
        let _lock = self.lock_instance(&branch_slug(name), name)?;
        let remote = link.connect(Acting::Login)?;
        let project = link.project.clone();
        let found = remote.checkpoint(&project, from_slug, checkpoint_id)?;
        let mut record: CheckpointRecord =
            serde_json::from_value(found.record.clone()).map_err(|error| NewgitError::Remote {
                status: 0,
                message: format!("checkpoint {from_slug}/{checkpoint_id} is not one this newgit can read: {error}"),
            })?;
        let mut warnings = Vec::new();
        // Kept out of the copy by its author's sync: said, not silently
        // left as whatever this machine has.
        for tracker in std::mem::take(&mut record.not_synced) {
            if self
                .trackers
                .iter()
                .any(|definition| definition.name == tracker)
            {
                warnings.push(format!(
                    "tracker `{tracker}`: the author's checkpoint did not sync it (it could not \
                     be encrypted to its audience then, or sending it was refused), so it is \
                     not here"
                ));
            }
        }

        // Source: the checkpoint's list, composed here from the trackers in Git
        // this person may read — the author's exact commits when they read
        // everything the author did.
        let imported = self.import_code(
            remote.as_ref(),
            &project,
            from_slug,
            checkpoint_id,
            &record.code,
            &mut warnings,
        )?;
        record.source.head_rev = imported.head.clone();
        record.source.dirty_rev = (imported.tip != imported.head).then(|| imported.tip.clone());

        // Trackers, resolved for whoever is spawning, once the source came:
        // a spawn that fails there leaves this machine's own tracker refs as
        // they were. Every password one request, then each its own fetch
        // into the tracker store, all at once.
        let me = remote.me()?.login;
        let _ = crate::tracker_repo::ensure_store(&self.store.paths().tracker_store);
        let mut states = Vec::new();
        let mut repos = Vec::new();
        for (index, state) in record.tracker_states.iter().enumerate() {
            let Some(definition) = self
                .trackers
                .iter()
                .find(|definition| definition.name == state.name)
            else {
                continue;
            };
            let asks =
                self.imported_tracker_repo(definition, &project, &me, state.content_rev.as_deref());
            let at = asks.map(|repo| {
                repos.push(repo);
                repos.len() - 1
            });
            states.push((index, definition, at));
        }
        // A request that failed whole is each tracker's failure, said as a
        // warning for each, as one tracker's refusal always was.
        let answers = credentials_for(remote.as_ref(), &project, &repos, Scope::Read)
            .unwrap_or_else(|error| {
                let said = error.to_string();
                repos
                    .iter()
                    .map(|_| Err(NewgitError::Unsupported(said.clone())))
                    .collect()
            });
        let mut credentials: Vec<Option<Result<crate::remote::RepoCredential>>> =
            answers.into_iter().map(Some).collect();
        let states: Vec<_> = states
            .into_iter()
            .map(|(index, definition, at)| {
                let credential = at.and_then(|at| credentials[at].take());
                (index, definition, credential)
            })
            .collect();
        let resolved = crate::concurrent::each(&states, |(index, definition, credential)| {
            self.resolve_imported_tracker(
                definition,
                credential.as_ref(),
                record.tracker_states[*index].content_rev.as_deref(),
            )
        });
        let resolved: Vec<(usize, _)> = states
            .iter()
            .map(|(index, _, _)| *index)
            .zip(resolved)
            .collect();
        for (index, resolved) in resolved {
            let state = &mut record.tracker_states[index];
            match resolved {
                Ok(rev) => state.content_rev = rev,
                Err(reason) => {
                    warnings.push(format!("tracker `{}`: {reason}", state.name));
                    state.content_rev = None;
                }
            }
        }

        record.message = Some(format!(
            "spawned from {from_slug}/{checkpoint_id} (by {}{})",
            found.created_by,
            found
                .agent
                .as_deref()
                .map(|agent| format!(", agent {agent}"))
                .unwrap_or_default()
        ));
        for state in &mut record.resource_states {
            // A deposit's recorded path was on the author's machine; it is the
            // same rev's file here, in this machine's lane checkout cache.
            if let (Some(state_ref), Some(path)) =
                (state.state_ref.as_deref(), state.state_path.as_ref())
                && let Some((tracker, rev)) = parse_tracker_state_ref(state_ref)
            {
                let marker = format!("/{tracker}/{rev}");
                let relative = path
                    .as_str()
                    .split_once(&marker)
                    .map(|(_, rest)| rest.trim_start_matches('/').to_owned())
                    .unwrap_or_default();
                let local = self.store.paths().tracker_checkouts.join(tracker).join(rev);
                state.state_path = Some(if relative.is_empty() {
                    local
                } else {
                    local.join(relative)
                });
            }
        }
        self.finish_spawn_from_checkpoint(
            name,
            record,
            &imported.tip,
            &imported.trackers,
            Some(found.created_by),
            found.agent,
            warnings,
        )
    }

    /// What both spawns from a checkpoint end in, once `record` names
    /// commits and revs that are on this machine: spawn at its head, land
    /// its tracker branches, copy it into the new instance's history (`tip`
    /// kept alive by its ref), undo to it, then autostart.
    #[allow(clippy::too_many_arguments)]
    fn finish_spawn_from_checkpoint(
        &self,
        name: &str,
        mut record: CheckpointRecord,
        tip: &str,
        trackers: &[(String, String)],
        author: Option<String>,
        agent: Option<String>,
        mut warnings: Vec<String>,
    ) -> Result<SpawnFromCheckpointOutcome> {
        let spawned = self.spawn_inner(
            name,
            Some(&record.source.head_rev),
            &BindingChoice::default(),
            false,
        )?;
        let mut branch = spawned.branch.clone();
        // `spawn_inner` released the slug's lock; take it again before the
        // record lands, so `newgit cleanup` never sees the ref without its
        // record (an orphan it would delete) or the record before the undo
        // stamps what it restored. Re-entrant: the undo takes it too.
        let _lock = self.lock_instance(&branch.slug, &branch.name)?;
        // Its tracker branches start where the checkpoint's committed work is.
        self.land_tracker_branches(
            trackers
                .iter()
                .map(|(tracker, commit)| (tracker.as_str(), commit.as_str())),
            &format!("instances/{}", branch.slug),
        )?;

        // The record joins the new instance's own history, rewritten to
        // point at what is on this machine.
        let log = self.checkpoint_log(&branch);
        record.id = log.next_id()?;
        record.branch = branch.name.clone();
        record.instance = Some(branch.id.clone());
        // Taken on the new instance's own branch, which `spawn_inner` made at
        // the checkpoint's head. The branch the author's workspace was on, or
        // its detached HEAD, is the author's: the undo below would put this
        // workspace there (#315).
        record.source.checked_out = Some(branch.source_ref.clone());
        record.source.detached = false;
        let store_ref = format!("refs/newgit/checkpoints/{}/{}", branch.slug, record.id);
        self.source.update_ref(&store_ref, tip)?;
        record.source.store_ref = store_ref;
        log.save(&record)?;

        // Its safety checkpoint is of an instance spawned a moment ago,
        // under this lock, holding nothing anyone made: kept here for redo,
        // never sent to the remote, which would push every tracker it binds
        // (a pin of `site`, of `agent-notes`) for a state nobody can want.
        let undo = self.undo_syncing(
            &branch.name,
            &UndoOptions {
                to: Some(record.id.clone()),
                ..UndoOptions::default()
            },
            CheckpointSync::Local,
        )?;
        warnings.extend(undo.warnings.iter().cloned());
        branch = self.store.find_branch(&branch.name)?;
        // After the restore, which leaves running what the checkpoint had
        // running; anything already up is skipped.
        let started = self.autostart(&branch, None);

        Ok(SpawnFromCheckpointOutcome {
            branch,
            spawned,
            undo,
            started,
            author,
            agent,
            warnings,
        })
    }

    /// The repo [`Self::resolve_imported_tracker`] needs a read password for,
    /// or `None` when it needs none: one whose checkpoint rev this machine
    /// has. Every tracker outside Git syncs, so every other one needs one.
    fn imported_tracker_repo(
        &self,
        definition: &TrackerDefinition,
        project: &str,
        me: &str,
        checkpoint_rev: Option<&str>,
    ) -> Option<String> {
        if definition.audience != "user" {
            let rev = checkpoint_rev?;
            if self.lane(&definition.name).has_rev(rev) {
                return None;
            }
        }
        Some(tracker_repo(project, definition, me))
    }

    /// Which rev of `definition` someone importing a checkpoint gets, after
    /// fetching it into the local lane with `credential`, the remote's
    /// answer for [`Self::imported_tracker_repo`]; `Err` says why they get
    /// none.
    fn resolve_imported_tracker(
        &self,
        definition: &TrackerDefinition,
        credential: Option<&Result<crate::remote::RepoCredential>>,
        checkpoint_rev: Option<&str>,
    ) -> std::result::Result<Option<String>, String> {
        let lane = self.lane(&definition.name);
        let lanes = format!("--git-dir={}", self.store.paths().tracker_store);
        crate::tracker_repo::ensure_store(&self.store.paths().tracker_store)
            .map_err(|error| error.to_string())?;
        let unasked = || format!("no read password was asked for `{}`", definition.name);
        if definition.audience == "user" {
            // Your own content, never the author's.
            let credential = match credential {
                Some(Ok(credential)) => credential,
                Some(Err(NewgitError::Remote { status: 404, .. })) => {
                    return match lane.main() {
                        Some(rev) => Ok(Some(rev)),
                        None => Err(no_own_content(&definition.name)),
                    };
                }
                Some(Err(error)) => return Err(error.to_string()),
                None => return Err(unasked()),
            };
            let pattern = format!("refs/trackers/{}/*", definition.name);
            let url = credential.remote.as_deref().unwrap_or_default();
            let auth = basic_auth_header(credential);
            // What the remote's `main` is, asked on its own: after the
            // fetch, `main` here may be this machine's own, never sent, when
            // the remote has none. Only a commit the remote named is noted
            // as one it has.
            let main = format!("refs/trackers/{}/main", definition.name);
            let theirs = GitSource::remote_refs(url, &[main.as_str()], Some(&auth))
                .map_err(|error| error.to_string())?
                .remove(&main);
            GitSource::fetch_refs(
                &[&lanes],
                url,
                &[format!("+{pattern}:{pattern}")],
                Some(&auth),
            )
            .map_err(|error| error.to_string())?;
            // Noted only when it is here now (`note_remote_has` checks):
            // the remote named it, and the fetch brought it.
            if let Some(theirs) = theirs {
                self.note_remote_has(&definition.name, &theirs);
            }
            return match lane.main() {
                Some(rev) => Ok(Some(rev)),
                None => Err(no_own_content(&definition.name)),
            };
        }
        let Some(rev) = checkpoint_rev else {
            return Ok(None);
        };
        if lane.has_rev(rev) {
            return Ok(Some(rev.to_owned()));
        }
        let credential = match credential {
            Some(Ok(credential)) => credential,
            // No repo for it at all: nobody ever sent it, and the author's
            // checkpoint names a rev only their machine has.
            Some(Err(NewgitError::Remote { status: 404, .. })) => {
                return Err(format!(
                    "its rev {} is not on the remote: the author never synced this tracker \
                     (most likely an older newgit, which kept it on their machine unless it \
                     said `storage = \"remote\"`), so it is not here",
                    rev.get(..12).unwrap_or(rev)
                ));
            }
            Some(Err(NewgitError::Remote { message, .. })) => {
                return Err(format!("refused: {message}"));
            }
            Some(Err(error)) => return Err(error.to_string()),
            None => return Err(unasked()),
        };
        let rev_ref = format!("refs/trackers/{}/pins/{rev}", definition.name);
        GitSource::fetch_refs(
            &[&lanes],
            credential.remote.as_deref().unwrap_or_default(),
            &[format!("+{rev_ref}:{rev_ref}")],
            Some(&basic_auth_header(credential)),
        )
        .map_err(|error| error.to_string())?;
        self.note_remote_has(&definition.name, &rev_ref);
        Ok(Some(rev.to_owned()))
    }

    /// Allocate ports, render exports, and run `prepare` hooks in dependency
    /// order. Prepare failures are loud but leave the instance spawned —
    /// re-run with `newgit action <resource>.prepare`.
    fn bind_resources(&self, branch: &mut BranchInstance) -> Result<Vec<ResourceBindOutcome>> {
        self.bind_resources_keeping(branch, None)
    }

    /// [`Self::bind_resources`], with `rebinding` naming a resource bound
    /// again and the ports its binding held: each one its definition still
    /// declares is kept, as a parked binding's are, and only a port declared
    /// since is allocated. Allocation is for the life of the instance; a
    /// rebind that moved a port nobody asked to move would be a bug.
    fn bind_resources_keeping(
        &self,
        branch: &mut BranchInstance,
        rebinding: Option<(&str, &BTreeMap<String, u16>)>,
    ) -> Result<Vec<ResourceBindOutcome>> {
        let mut outcomes = Vec::new();

        for name in &self.graph.bind_order {
            // A resource a tracker brings binds only while that tracker does;
            // one bound already (a `tracker use` adding to a live instance)
            // is left as it is.
            if !self.resource_active(branch, name) || branch.resources.contains_key(name) {
                continue;
            }
            let definition = self.resource_definition(name)?;

            // One a drop parked comes back on the ports it had (#255): the
            // files it renders and whatever its `suspend` left on disk or
            // still running agree on them. So does one bound again. Only a
            // port its definition has declared since is allocated.
            let parked = branch.parked.remove(name);
            let held = match (&parked, rebinding) {
                (Some(parked), _) => Some(&parked.binding.resolved_ports),
                (None, Some((rebound, ports))) if rebound == name => Some(ports),
                _ => None,
            };
            let keep: BTreeMap<String, u16> = held
                .into_iter()
                .flatten()
                .filter(|(port, _)| definition.ports.contains_key(*port))
                .map(|(port, number)| (port.clone(), *number))
                .collect();
            let resolved_ports = self.claim_ports(branch, definition, &keep)?;

            // An export may compose a dependency's export, the same way a
            // `[[render]]` already can. Bindings happen in dependency order,
            // so everything upstream is resolved by the time this runs —
            // without it a *file* could carry another resource's URL while
            // the resource itself could not publish one, which is the wrong
            // way round: `[exports]` is what produces those values.
            let bound = self.bound_exports(branch);

            // Everywhere else an unknown `{{...}}` renders verbatim, so the
            // mistake is visible to whoever typed it. An export is the
            // exception for the same reason `[cleanup]` and `[[render]]` are:
            // it is written into the binding record once and handed to every
            // later action and `newgit run` as an environment variable, so
            // the mistake surfaces in a different process, hours later, as a
            // malformed URL. The unresolved value is dropped rather than
            // stored — an absent variable is a failure something downstream
            // can detect; `http://127.0.0.1:{{ports.db.api}}` is not.
            let (resolved_exports, unresolved) =
                self.resolve_exports(branch, definition, &resolved_ports, &bound);

            // Nothing this resource exports is stored when any of it fails.
            // A binding that publishes half an environment is the case the
            // refusal exists to prevent: `assemble_env` hands bindings to
            // `newgit run` and to every dependent's actions without asking
            // what status they hold, so a surviving `BASE_URL` beside a
            // dropped `HEALTH_URL` is exactly the malformed-environment
            // failure, one variable further down.
            let export_error = (!unresolved.is_empty()).then(|| {
                NewgitError::ExportUnresolved {
                    resource: definition.name.clone(),
                    exports: unresolved
                        .iter()
                        .map(|(export, placeholder)| format!("`{export}` ({placeholder})"))
                        .collect::<Vec<_>>()
                        .join(", "),
                }
                .to_string()
            });
            let resolved_exports = match export_error {
                Some(_) => BTreeMap::new(),
                // What a parked binding captured stays, under what resolves
                // now: a `resume` prints no captures, and the stack it
                // brings back still has the keys its `prepare` printed.
                None => match &parked {
                    Some(parked) => {
                        let mut kept = parked.binding.resolved_exports.clone();
                        kept.extend(resolved_exports);
                        kept
                    }
                    None => resolved_exports,
                },
            };
            let resume = parked
                .as_ref()
                .is_some_and(|parked| parked.state == ParkedState::Suspended)
                && definition.actions.contains_key("resume");

            branch.resources.insert(
                definition.name.clone(),
                ResourceBinding {
                    definition_rev: definition.definition_rev.clone(),
                    resolved_ports: resolved_ports.clone(),
                    resolved_exports,
                    rendered: Vec::new(),
                    status: ResourceStatus::Pending,
                    restore_proven: parked
                        .as_ref()
                        .is_some_and(|parked| parked.binding.restore_proven),
                    render_error: None,
                    export_error: None,
                    restore_error: None,
                    // `resume` brings it back without running `prepare`, so
                    // what last ran is still what the parked binding ran.
                    prepare_rev: if resume {
                        parked
                            .as_ref()
                            .and_then(|parked| parked.binding.prepare_rev.clone())
                    } else {
                        Some(definition.prepare_rev())
                    },
                },
            );

            // Render before prepare, with ports allocated and every
            // dependency's exports already bound: the file a tool reads its
            // port from has to be right before the tool is started.
            let (rendered, render_error) = if export_error.is_some() {
                (Vec::new(), None)
            } else {
                match self.render_resource(branch, definition) {
                    Ok(rendered) => (rendered, None),
                    Err(error) => (Vec::new(), Some(error.to_string())),
                }
            };

            let mut blocked_by = self.blocked_dependencies(branch, definition);
            if render_error.is_some() || export_error.is_some() {
                if let Some(binding) = branch.resources.get_mut(&definition.name) {
                    binding.status = ResourceStatus::Failed;
                    binding.render_error.clone_from(&render_error);
                    binding.export_error.clone_from(&export_error);
                }
                outcomes.push(ResourceBindOutcome {
                    name: definition.name.clone(),
                    ports: resolved_ports,
                    status: ResourceStatus::Failed,
                    prepare: None,
                    blocked_by: std::mem::take(&mut blocked_by),
                    prepare_withheld: false,
                    captured: Vec::new(),
                    missing_captures: Vec::new(),
                    rendered: Vec::new(),
                    render_error,
                    export_error,
                    install: None,
                    resumed: false,
                });
                continue;
            }

            // A parked resource whose drop ran its `suspend` comes back
            // through `resume`, as `newgit start` brings it back, not through
            // `prepare`: it was never torn down, only taken down. A blocked
            // one is withheld below like any `prepare`, which brings it back
            // when its dependency does.
            if resume && blocked_by.is_empty() {
                self.store.save_branch_record(branch)?;
                let (code, log, _) = self.run_lifecycle_action(branch, definition, "resume")?;
                let status = if code == 0 {
                    ResourceStatus::Ready
                } else {
                    ResourceStatus::Failed
                };
                if let Some(binding) = branch.resources.get_mut(&definition.name) {
                    binding.status = status;
                }
                outcomes.push(ResourceBindOutcome {
                    name: definition.name.clone(),
                    ports: resolved_ports,
                    status,
                    prepare: Some((code == 0, log)),
                    blocked_by,
                    prepare_withheld: false,
                    captured: Vec::new(),
                    missing_captures: Vec::new(),
                    rendered,
                    render_error: None,
                    export_error: None,
                    install: None,
                    resumed: true,
                });
                continue;
            }

            // Save the binding as it stands, exports and rendered files
            // included and still `Pending`, before anything long runs. The
            // claim `claim_ports` saved holds this resource's ports and
            // nothing else, and there is none for a resource without ports,
            // so a spawn that died in `prepare` would leave a record whose
            // `newgit action <resource>.prepare` runs without the exports and
            // marks it ready, or one without the resource at all, which
            // `status` calls ready.
            self.store.save_branch_record(branch)?;

            // Prepare runs with the bindings made so far, so dependents see
            // their dependencies' exports. Failed dependencies block
            // dependents; the instance still spawns so logs can be inspected.
            //
            // A blocker only ever withholds a *command that would otherwise
            // run*. A resource with no runnable `prepare` has nothing to
            // withhold — there was never going to be a command here, blocked
            // dependency or not — so it is `Ready` as soon as it is bound,
            // exactly as it would be if nothing upstream had failed. Skipping
            // straight to that determination (instead of parking such a
            // resource at `Pending` because *something* in its graph is
            // unready) is what keeps `admin`/`mobile`-style dependents from
            // getting stuck the moment their one blocker clears: nothing
            // ever reruns to move them off `Pending`, but nothing needs to.
            //
            // That `Ready` is the record's own fact about this resource, not
            // the last word on it: `blocked_by` is derived from the graph at
            // read time by every surface that reports on the resource, so
            // `status`, `action`, `spawn` and `spawn --json` all call it
            // blocked while a dependency is down (#209).
            let runnable_prepare = definition.runnable_prepare();
            let mut captured_names = Vec::new();
            let mut missing_captures = Vec::new();
            let mut install = None;

            // The install store stands in front of the producing action, and
            // only here. `newgit spawn` asks for an instance, so how its tree
            // comes to exist is newgit's business; `newgit action deps.prepare`
            // asks for a *command*, and quietly not running it would be a lie
            // about what just happened.
            //
            // Computed once and reused by the publish below, because deriving
            // it runs the resource's `key_command`.
            let install_key = match runnable_prepare {
                Some(_) if blocked_by.is_empty() => match self.install_key(branch, definition) {
                    Some(Ok(key)) => Some(key),
                    Some(Err(report)) => {
                        install = Some(report);
                        None
                    }
                    None => None,
                },
                _ => None,
            };
            let filled = match &install_key {
                Some(key) => {
                    install = self.fill_from_install_store(branch, definition, key);
                    matches!(install, Some(InstallReport::Filled { .. }))
                }
                None => false,
            };
            if filled && let Some(binding) = branch.resources.get_mut(&definition.name) {
                binding.status = ResourceStatus::Ready;
            }

            let (status, prepare) = match runnable_prepare {
                _ if filled => (ResourceStatus::Ready, None),
                None => {
                    if let Some(binding) = branch.resources.get_mut(&definition.name) {
                        binding.status = ResourceStatus::Ready;
                    }
                    (ResourceStatus::Ready, None)
                }
                Some(_) if !blocked_by.is_empty() => {
                    // Left at the `Pending` it was bound with: nothing was
                    // withheld from this resource specifically, its
                    // dependency just is not ready yet. Whether that is
                    // still true is a question for read time
                    // (`blocked_dependencies`), not a fact to freeze into
                    // the record now.
                    (ResourceStatus::Pending, None)
                }
                Some(action) => {
                    let log = self
                        .store
                        .action_log_path(&branch.slug, &format!("{}.prepare", definition.name));
                    let (code, captured) = self.run_one_shot(
                        branch,
                        definition,
                        action,
                        "prepare",
                        &log,
                        OneShot::Hook,
                    )?;
                    captured_names = captured.found.keys().cloned().collect();
                    missing_captures = Self::missing_capture_warnings(
                        &definition.name,
                        "prepare",
                        &captured,
                        &log,
                    );
                    Self::apply_captures(branch, &definition.name, captured.found);
                    let status = if code == 0 {
                        ResourceStatus::Ready
                    } else {
                        ResourceStatus::Failed
                    };
                    if let Some(binding) = branch.resources.get_mut(&definition.name) {
                        binding.status = status;
                    }
                    if code == 0
                        && let Some(key) = &install_key
                    {
                        install = self.admit_to_install_store(branch, definition, key);
                    }
                    (status, Some((code == 0, log)))
                }
            };
            // Bound with nothing to run, or filled from the install store:
            // up from now, as far as its `[ready]` timeout is counted.
            if status == ResourceStatus::Ready && prepare.is_none() {
                self.supervisor(branch).mark_came_up(&definition.name);
            }

            outcomes.push(ResourceBindOutcome {
                name: definition.name.clone(),
                ports: resolved_ports,
                status,
                prepare,
                prepare_withheld: runnable_prepare.is_some() && !blocked_by.is_empty(),
                blocked_by,
                captured: captured_names,
                missing_captures,
                rendered,
                render_error: None,
                export_error: None,
                install,
                resumed: false,
            });
        }
        branch.updated_at = Utc::now();
        Ok(outcomes)
    }

    /// Allocate `definition`'s ports for `branch`, and write them into its
    /// binding record before anyone else can allocate.
    ///
    /// The records are the only claim on a port ([`ports::used_ports`]), and
    /// `prepare` runs long before the caller saves the finished binding. Two
    /// spawns overlapping there, the ordinary case with one per agent, would
    /// each read records the other had not written yet, and the bind probe
    /// finds nothing listening on a port whose service is not up yet, so
    /// both would be handed it. So the claim is written here, before
    /// `prepare`, and reading the records, allocating and writing it are one
    /// step under the store's port lock ([`MetadataStore::lock_ports`]). The
    /// lock is let go before `prepare` runs: a spawn waits while another
    /// chooses its ports, never for its install.
    ///
    /// The record is saved as the instance stands, plus this resource bound
    /// `Pending` on the ports just chosen. The caller's own save replaces it
    /// with the finished binding.
    ///
    /// `keep` holds ports this instance already claims for the resource
    /// (a parked or rebound binding's): they are taken as they are, without
    /// a probe — what holds one may well be this instance's own stack — and
    /// only the rest are allocated.
    fn claim_ports(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
        keep: &BTreeMap<String, u16>,
    ) -> Result<BTreeMap<String, u16>> {
        if definition.ports.keys().all(|port| keep.contains_key(port)) {
            return Ok(keep.clone());
        }
        let _lock = self.store.lock_ports()?;
        let mut used = ports::used_ports(&self.store.load_branches()?);
        used.extend(keep.values().copied());
        let mut resolved_ports = keep.clone();
        for (port_name, request) in &definition.ports {
            if keep.contains_key(port_name) {
                continue;
            }
            resolved_ports.insert(
                port_name.clone(),
                ports::allocate(request.start, &mut used)?,
            );
        }
        let mut claim = branch.clone();
        claim.resources.insert(
            definition.name.clone(),
            ResourceBinding {
                definition_rev: definition.definition_rev.clone(),
                resolved_ports: resolved_ports.clone(),
                resolved_exports: BTreeMap::new(),
                rendered: Vec::new(),
                status: ResourceStatus::Pending,
                restore_proven: false,
                render_error: None,
                export_error: None,
                restore_error: None,
                prepare_rev: None,
            },
        );
        claim.updated_at = Utc::now();
        self.store.save_branch_record(&claim)?;
        Ok(resolved_ports)
    }

    /// Write this workspace's local-ignore rules: tracker-owned paths and
    /// the trees resources declare they produce. Idempotent, so it doubles as
    /// the re-sync for a workspace that predates a definition change.
    fn ensure_workspace_excludes(&self, branch: &BranchInstance) -> Result<()> {
        let owned: Vec<Utf8PathBuf> = self
            .trackers
            .iter()
            .flat_map(|definition| definition.paths.iter().cloned())
            .collect();
        exclude_tracker_paths(&branch.workspace_path, &owned)?;

        let produced: Vec<Utf8PathBuf> = self
            .resources
            .iter()
            .flat_map(|definition| definition.identity_produces().iter().cloned())
            .collect();
        exclude_produced_paths(&branch.workspace_path, &produced)
    }

    /// How workspaces are materialized here. On macOS they are cloned from
    /// a template checkout beside them (see
    /// [`GitSource::clone_via_template`]); elsewhere there is no
    /// whole-tree clone to make that faster than `git clone`.
    fn materializer(&self) -> RealDirMaterializer {
        let workspace_root = self.config.workspace_root(&self.store.paths().project_root);
        RealDirMaterializer {
            source_template: cfg!(target_os = "macos")
                .then(|| workspace_root.join(SOURCE_TEMPLATE_DIR)),
            root_is_newgits: self.config.workspace_root_is_default(),
        }
    }

    /// Make this workspace's `origin` behave like the project's real remote.
    ///
    /// A workspace is cloned from the store, so its `origin` starts as a
    /// local path: `gh` cannot map it to a repository, `git pull` reads the
    /// store rather than the remote, and a push lands silently in the store.
    /// Instead `origin` fetches from the store's own `origin` directly, and
    /// pushes to newgit's outbox (see [`Self::serve_push`]), whose hook
    /// checkpoints and forwards (see [`Self::receive_push`]). To the agent,
    /// and to `gh`, it is an ordinary clone of the real repository.
    ///
    /// The hook is selected per push with `-c core.hooksPath`, so a global
    /// `core.hooksPath` (husky, lefthook) cannot switch it off. Idempotent,
    /// like the excludes, so it doubles as the re-sync — and follows the
    /// store if its `origin` changes.
    fn ensure_workspace_push(&self, branch: &BranchInstance) -> Result<()> {
        let outbox = self.outbox();
        self.ensure_push_route(&outbox)?;
        let receive_pack = self.receive_pack_command(&branch.name);
        // On a remote, `origin` is the project's Git endpoint; otherwise the
        // store's own origin.
        let fetch_url = match &branch.remote {
            Some(remote) => Some(remote.endpoint.clone()),
            None => self.source.remote_url(PUBLISH_REMOTE, false)?,
        };
        GitSource::workspace_route_origin(
            &branch.workspace_path,
            fetch_url.as_deref(),
            &outbox,
            &receive_pack,
        )?;
        if branch.remote.is_some() {
            let targets = self.export_targets()?;
            self.route_export_remotes(
                &branch.workspace_path,
                &branch.name,
                &targets,
                &outbox,
                &branch.dropped,
            )?;
            self.resolve_gh(branch, &targets)?;
        }
        Ok(())
    }

    /// The outbox, with the hook a push arrives through.
    fn ensure_push_route(&self, outbox: &Utf8Path) -> Result<()> {
        self.source.ensure_outbox(outbox)?;
        let hook = outbox.join("hooks/pre-receive");
        let script = pre_receive_script(&self.store.paths().project_root, &newgit_program());
        if std::fs::read_to_string(&hook).ok().as_deref() != Some(script.as_str()) {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&hook, &script).map_err(|error| NewgitError::io(&hook, error))?;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
                .map_err(|error| NewgitError::io(&hook, error))?;
        }
        Ok(())
    }

    /// What Git runs to receive a push from `instance`, the outbox's path
    /// appended.
    fn receive_pack_command(&self, instance: &str) -> String {
        format!(
            "{} push-receive-pack --store {} -- {}",
            sh_quote(&newgit_program()),
            sh_quote(self.store.paths().project_root.as_str()),
            sh_quote(instance),
        )
    }

    /// On a newgit remote, `origin` is the project's Git endpoint, which
    /// `gh` cannot map to a GitHub repository. So each `branches = true`
    /// target is a remote in the workspace too, named after it, and `gh`
    /// resolves (`gh-resolved = base`) the one the instance's work belongs to
    /// (see [`Self::route_branch`]): `gh pr create` opens a pull request
    /// there, against the branch newgit exported. When the work belongs to
    /// more than one, `gh` resolves none and `-R` picks.
    ///
    /// Pushing to it directly is refused, naming `origin`: a direct push
    /// would carry trackers the target withholds, and skip the checkpoint.
    fn route_export_remotes(
        &self,
        workspace: &Utf8Path,
        instance: &str,
        targets: &[ExportTarget],
        outbox: &Utf8Path,
        dropped: &BTreeSet<String>,
    ) -> Result<()> {
        let known = GitSource::remote_config(workspace);
        let config =
            |key: &str, value: &str| GitSource::set_remote_config(workspace, &known, key, value);
        let workspace = workspace.as_str();
        // A remote this made for a target no definition declares any more
        // (renamed, or taken out of `export`): pushing to it could only fail.
        for (key, commands) in &known {
            let Some(command) = commands.first() else {
                continue;
            };
            let Some(remote) = key
                .strip_prefix("remote.")
                .and_then(|rest| rest.strip_suffix(".receivepack"))
            else {
                continue;
            };
            if command.contains(" --export-target ")
                && !targets
                    .iter()
                    .any(|target| target.branches && target.name == remote)
            {
                crate::source::run_git_env(&["-C", workspace, "remote", "remove", remote], &[])?;
            }
        }
        for target in targets.iter().filter(|target| target.branches) {
            let remote = &target.name;
            config(&format!("remote.{remote}.url"), &target.push_url())?;
            config(
                &format!("remote.{remote}.fetch"),
                &format!("+refs/heads/*:refs/remotes/{remote}/*"),
            )?;
            config(&format!("remote.{remote}.pushurl"), outbox.as_str())?;
            config(
                &format!("remote.{remote}.receivepack"),
                &format!(
                    "{} push-receive-pack --store {} --export-target {} -- {}",
                    sh_quote(&newgit_program()),
                    sh_quote(self.store.paths().project_root.as_str()),
                    sh_quote(remote),
                    sh_quote(instance),
                ),
            )?;
            // What the target's own branch holds, as of the last export from
            // here, so `gh pr create --fill` can list the PR's commits. A
            // spawn's workspace already has its objects, carried by the
            // source template, so this fetch transfers nothing; elsewhere
            // (a `tracker use`, a clone without the template) it does.
            if workspace != self.store.paths().project_root.as_str()
                && let Some(main) = self.routed_export_main(target, dropped)
            {
                crate::source::run_git_env(
                    &[
                        "-C",
                        workspace,
                        "fetch",
                        "--quiet",
                        "--no-tags",
                        self.store.paths().project_root.as_str(),
                        &format!("+{main}:refs/remotes/{remote}/{}", target.branch),
                    ],
                    &[],
                )?;
            }
        }
        Ok(())
    }

    /// The store ref holding `target`'s own branch, when a workspace with
    /// `dropped` left out gets it as `refs/remotes/<target>/<branch>`. Not
    /// for a target that exports no instance branches, or one rooted at a
    /// tracker the instance leaves out: no work of its can go there, and
    /// that branch is the tracker's whole history as exported, with ids of
    /// its own (236,000 objects for t3code). A `tracker use` routes again,
    /// at the checkpoint that follows.
    fn routed_export_main(
        &self,
        target: &ExportTarget,
        dropped: &BTreeSet<String>,
    ) -> Option<String> {
        let left_out = target
            .root
            .as_ref()
            .is_some_and(|root| dropped.contains(root));
        let main = export_ref(&target.name, PROJECT_ROOT_INSTANCE);
        (target.branches && !left_out && self.source.rev_parse(&main).is_ok()).then_some(main)
    }

    /// The export branches a new workspace's source template carries for
    /// it: what [`Self::route_export_remotes`] will fetch once the instance
    /// is on the remote. None without one, since nothing is routed then.
    fn export_mains_to_carry(&self, dropped: &BTreeSet<String>) -> Vec<String> {
        if self.remote.is_none() {
            return Vec::new();
        }
        self.export_targets()
            .unwrap_or_default()
            .iter()
            .filter_map(|target| self.routed_export_main(target, dropped))
            .collect()
    }

    /// The trackers in Git the instance's work touched: those whose
    /// `instances/<slug>` has commits their `main` does not. The root makes a
    /// commit for every view commit, moving its pins when the work was in a
    /// child, so it counts only when its own files changed.
    ///
    /// A tracker the instance dropped is untouched while its branch is
    /// something root's `main` already pins, here or on the remote as last
    /// fetched, or the root commit the instance was spawned on pins: its
    /// workspace has none of its files, so a pin it was given is all its
    /// branch can be. Pins only move forward on `main`, so whatever pin the
    /// instance got from `main` (at spawn, from any base, or by a `git pull`
    /// since) is at or behind `main`'s; the spawn's own base covers a
    /// `--from` branch `main` has not merged. That pin can be ahead of this
    /// machine's `main` of the tracker (root's `main` moved it on the remote,
    /// a mirror pull), which read as work and exported a branch of nothing to
    /// its target (#495). Past every such pin it is work the instance did
    /// before dropping it (commit, then checkpoint, then `tracker drop`), and
    /// it is judged as any other tracker's, so that work still reaches its
    /// mirrors. For the same reason, a branch the remote's `main` already has
    /// is not work either.
    fn touched_trackers(&self, branch: &BranchInstance) -> Vec<String> {
        let instance = format!("instances/{}", branch.slug);
        let definitions = self.carved_definitions();
        // Every tip, `main` and remote `main` in one read, root's among them:
        // most trackers an instance binds it never touched, and those are
        // answered by the ids alone (#325).
        let mut names: Vec<String> = definitions
            .iter()
            .flat_map(|definition| {
                [
                    local_tracker_ref(&definition.name, &instance),
                    local_tracker_ref(&definition.name, "main"),
                    remote_tracker_main(&definition.name),
                ]
            })
            .collect();
        names.extend([
            local_tracker_ref(&self.root.name, "main"),
            remote_tracker_main(&self.root.name),
        ]);
        let resolved = self.source.ref_revs(&names).ok();
        let rev = |name: &str| match &resolved {
            Some(resolved) => resolved
                .get(name)
                .cloned()
                .ok_or_else(|| NewgitError::Unsupported(format!("no ref `{name}`"))),
            None => self.source.rev_parse(name),
        };
        let remote_main = |tracker: &str| {
            if self.remote.is_none() || remote_mains_hidden() {
                return None;
            }
            rev(&remote_tracker_main(tracker)).ok()
        };
        // The root commits whose pins a dropped tracker may be at, read once
        // and only when one is asked about.
        let mut pinning: Option<Option<(crate::objects::Objects, Vec<String>)>> = None;
        let mut spawned_on: Option<Option<String>> = None;
        definitions
            .into_iter()
            .filter(|definition| {
                let Ok(tip) = rev(&local_tracker_ref(&definition.name, &instance)) else {
                    return false;
                };
                // In front of the memo, whose key holds no root commit.
                if branch.dropped.contains(&definition.name) {
                    let roots = pinning.get_or_insert_with(|| {
                        let project = self.store.paths().project_root.clone();
                        let objects = crate::objects::Objects::open(&project).ok()?;
                        let mut roots: Vec<String> = Vec::new();
                        let candidates = [
                            rev(&local_tracker_ref(&self.root.name, "main")).ok(),
                            remote_main(&self.root.name),
                        ];
                        for root in candidates.into_iter().flatten() {
                            if !roots.contains(&root) {
                                roots.push(root);
                            }
                        }
                        Some((objects, roots))
                    });
                    if let Some((objects, roots)) = roots {
                        let at_or_behind = |pin: &String| {
                            *pin == tip || self.source.is_ancestor(&tip, pin).unwrap_or(false)
                        };
                        let pins: Vec<String> = roots
                            .iter()
                            .filter_map(|root| {
                                crate::compose::pin_at(objects, root, &definition.name)
                            })
                            .collect();
                        if pins.iter().any(at_or_behind) {
                            return false;
                        }
                        // The base, which `--from` a branch `main` has not
                        // merged can pin past `main`: read only when `main`
                        // does not answer.
                        let base = spawned_on.get_or_insert_with(|| self.base_root(branch));
                        if let Some(base) = base
                            && let Some(pin) =
                                crate::compose::pin_at(objects, base, &definition.name)
                            && at_or_behind(&pin)
                        {
                            return false;
                        }
                    }
                }
                let Ok(main) = rev(&local_tracker_ref(&definition.name, "main")) else {
                    return true;
                };
                if tip == main {
                    return false;
                }
                let remote = remote_main(&definition.name);
                let key = (
                    definition.name.clone(),
                    tip.clone(),
                    main.clone(),
                    remote.clone(),
                );
                if let Some(known) = self
                    .touched
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&key)
                {
                    return *known;
                }
                let touched = self.touched_between(definition, &tip, &main, remote.as_deref());
                self.touched
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(key, touched);
                touched
            })
            .map(|definition| definition.name)
            .collect()
    }

    /// The root commit `branch` was spawned on: its base view's, by the note
    /// composing it left. `None` when it cannot be told: an instance on a
    /// branch that already existed, or spawned `--from` a commit, has no
    /// base.
    fn base_root(&self, branch: &BranchInstance) -> Option<String> {
        let base = branch.base_rev.as_deref()?;
        let project = self.store.paths().project_root.clone();
        let (tracker, root) = crate::compose::read_root(&project, base).ok()??;
        (tracker == self.root.name).then_some(root)
    }

    /// Whether `tip`, a tracker's instance branch, has work its `main`
    /// (and the remote's `main`, `remote`) does not: [`Self::touched_trackers`]
    /// for one tracker.
    fn touched_between(
        &self,
        definition: &TrackerDefinition,
        tip: &str,
        main: &str,
        remote: Option<&str>,
    ) -> bool {
        // Neither way round means nothing across a shallow cut, and
        // this answer decides where the branch is exported. Their merge
        // base answers both ways round in one ask: `tip` is behind `main`
        // exactly when it is that base, and `main` behind `tip` when
        // `main` is.
        let base = self.source.merge_base(main, tip).ok();
        let mut behind = match &base {
            Some(base) => base == tip,
            None => self.source.is_ancestor(tip, main).unwrap_or(true),
        };
        let main_behind = match &base {
            Some(base) => base == main,
            None => !behind && self.source.is_ancestor(main, tip).unwrap_or(true),
        };
        if !behind && !main_behind {
            if let Err(error) = self.need_history(&definition.name) {
                eprintln!(
                    "newgit: could not fetch `{}`'s history: {error}",
                    definition.name
                );
            }
            behind = self.source.is_ancestor(tip, main).unwrap_or(true);
        }
        if behind {
            return false;
        }
        // This machine's `main` can lag the remote's, which has it.
        if let Some(remote) = remote
            && (remote == tip || self.source.is_ancestor(tip, remote).unwrap_or(false))
        {
            return false;
        }
        if !definition.owns_everything() {
            return true;
        }
        let Ok(base) = self.source.merge_base(main, tip) else {
            return true;
        };
        self.source
            .changes_outside(&base, tip, crate::compose::PINS_DIR)
            .unwrap_or(true)
    }

    /// Which `branches = true` targets this instance's work belongs to: the
    /// ones that ship a tracker it touched. `gh` resolves to the target when
    /// there is exactly one.
    fn route_branch<'a>(
        &self,
        branch: &BranchInstance,
        targets: &'a [ExportTarget],
    ) -> ExportRouting<'a> {
        // Nothing takes branches: nothing to route, and no need to work out
        // what the instance touched, which diffs every tracker it binds.
        if !targets.iter().any(|target| target.branches) {
            return ExportRouting {
                exporting: Vec::new(),
                resolved: None,
            };
        }
        let definitions = self.carved_definitions();
        route_to_targets(
            targets,
            &self.touched_trackers(branch),
            |target, tracker| {
                definitions
                    .iter()
                    .find(|definition| definition.name == tracker)
                    .is_some_and(|definition| {
                        export_reason(target, definition) != ExportReason::Withheld
                    })
            },
        )
    }

    /// Point `gh` in the workspace at the target the work belongs to, and at
    /// none of the others.
    fn resolve_gh(&self, branch: &BranchInstance, targets: &[ExportTarget]) -> Result<()> {
        let resolved = self.route_branch(branch, targets).resolved;
        self.point_gh(branch, targets, resolved)
    }

    /// [`Self::resolve_gh`], with the routing already worked out.
    fn point_gh(
        &self,
        branch: &BranchInstance,
        targets: &[ExportTarget],
        resolved: Option<&str>,
    ) -> Result<()> {
        let known = GitSource::remote_config(&branch.workspace_path);
        let workspace = branch.workspace_path.as_str();
        for target in targets.iter().filter(|target| target.branches) {
            let key = format!("remote.{}.gh-resolved", target.name);
            if resolved == Some(target.name.as_str()) {
                GitSource::set_remote_config(&branch.workspace_path, &known, &key, "base")?;
            } else if known.contains_key(&key) {
                // Exit 5 is "was not set", which is the state wanted.
                let _ = crate::source::run_git_env(
                    &["-C", workspace, "config", "--unset-all", &key],
                    &[],
                );
            }
        }
        Ok(())
    }

    /// Where workspace pushes land: a bare repository in newgit's local
    /// state, never the store itself. The store's branch refs belong to
    /// checkpoint and undo; the outbox's belong to the real remote.
    fn outbox(&self) -> Utf8PathBuf {
        self.store.paths().local.join("publish/outbox.git")
    }

    /// The key this instance's tree would be stored under, and the paths that
    /// tree covers. `None` means the resource declares no `[identity]
    /// produces` and is simply not a store participant.
    ///
    /// Every failure below returns [`InstallReport::Unavailable`] rather than
    /// an error, and that is deliberate: the store sits in front of a command
    /// that still works. A broken `key_command` or an unreadable lockfile
    /// must cost an install, never a spawn.
    fn install_key(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
    ) -> Option<std::result::Result<String, InstallReport>> {
        if definition.identity_produces().is_empty() {
            return None;
        }
        let inputs = match collect_files(&branch.workspace_path, definition.identity_paths()) {
            Ok(inputs) => inputs,
            Err(error) => {
                return Some(Err(InstallReport::Unavailable {
                    reason: format!("identity paths could not be read: {error}"),
                }));
            }
        };
        // No inputs on disk is not an empty key, it is no key: the lockfile
        // has not been written yet, and every instance in that state would
        // otherwise hash the same and share a tree built from nothing.
        if inputs.is_empty() {
            return Some(Err(InstallReport::Unavailable {
                reason: "no `[identity] paths` are present in the workspace yet".to_owned(),
            }));
        }
        let rev = match content_rev(&inputs) {
            Ok(rev) => rev,
            Err(error) => {
                return Some(Err(InstallReport::Unavailable {
                    reason: format!("identity paths could not be hashed: {error}"),
                }));
            }
        };

        let material = match definition.identity_key_command() {
            None => None,
            Some(command) => {
                let log = self
                    .store
                    .action_log_path(&branch.slug, &format!("{}.key", definition.name));
                let env = match self.assemble_env(branch) {
                    Ok(env) => env,
                    Err(error) => {
                        return Some(Err(InstallReport::Unavailable {
                            reason: format!("environment could not be assembled: {error}"),
                        }));
                    }
                };
                let command = self.render_as_action_command(branch, definition, command);
                match run_captured(&command, &branch.workspace_path, &env, &log) {
                    Ok((0, stdout)) => Some(stdout),
                    Ok((code, _)) => {
                        return Some(Err(InstallReport::Unavailable {
                            reason: format!("`key_command` exited with {code} (see {log})"),
                        }));
                    }
                    Err(error) => {
                        return Some(Err(InstallReport::Unavailable {
                            reason: format!("`key_command` could not be run: {error}"),
                        }));
                    }
                }
            }
        };
        Some(Ok(crate::installs::identity_key(
            &rev,
            material.as_deref(),
            &self.install_binding(&branch.dropped, definition),
            &definition.definition_rev,
        )))
    }

    /// What of an instance's binding can reach `definition`'s install, for
    /// its store key: the part of the binding that changes the tree it
    /// builds. See [`crate::installs::identity_key`] for why each part is
    /// there and why nothing else is.
    ///
    /// - Which paths the install can see: the sparse checkout the dropped
    ///   trackers in Git leave, which is what an unfiltered `npm ci` reads
    ///   when it finds workspace members on disk. Empty when no tracker
    ///   in Git is dropped, so binding a tracker outside Git, or one that owns
    ///   no paths, or creating or renaming a tracker that is bound, leaves
    ///   it alone.
    /// - What `{{bound.trackers}}` and `{{bound.paths}}` render to, only
    ///   when the install can be told them: its own commands, `key_command`,
    ///   exports or renders name one, or any resource's export or render
    ///   does (every command's environment carries every export, and a
    ///   render writes into the workspace).
    fn install_binding(
        &self,
        dropped: &BTreeSet<String>,
        definition: &ResourceDefinition,
    ) -> String {
        let mut material = self.sparse_patterns(dropped).join("\n");
        let told = definition.mentions_bound()
            || self.resources.iter().any(ResourceDefinition::spreads_bound);
        if told {
            let bound = self.bound_vars_for(dropped);
            material.push('\0');
            material.push_str(&bound.trackers);
            material.push('\0');
            material.push_str(&bound.paths);
        }
        material
    }

    /// Clone a stored tree in instead of building one, when the key hits.
    ///
    /// `key` is passed in rather than recomputed: the caller needs it again
    /// to publish on a miss, and deriving it runs the resource's
    /// `key_command`. Once per operation, not once per lookup.
    fn fill_from_install_store(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
        key: &str,
    ) -> Option<InstallReport> {
        let key = key.to_owned();
        let store = self.installs();
        let entry = store.lookup(&definition.name, &key)?;
        let renders = match self.tree_renders(branch, definition) {
            Ok(renders) => renders,
            Err(error) => {
                return Some(InstallReport::Unavailable {
                    reason: format!("entry {key} could not be rendered for this instance: {error}"),
                });
            }
        };
        match store.fill(
            &entry,
            &branch.workspace_path,
            definition.identity_produces(),
            &renders,
        ) {
            Ok(Some(method)) => Some(InstallReport::Filled { key, method }),
            // The workspace already has the tree, so there is nothing to
            // fill and the real install is the right answer.
            Ok(None) => None,
            Err(error) => Some(InstallReport::Unavailable {
                reason: format!("entry {key} could not be cloned in: {error}"),
            }),
        }
    }

    /// Clone a stored tree over the one an undo is rewinding away from.
    ///
    /// Distinct from [`Self::fill_from_install_store`] only in that the
    /// workspace already has a tree: at spawn there is nothing to replace,
    /// and here there always is. It is the same guarantee either way — the
    /// entry was built from inputs that hash to what the workspace now
    /// holds, which after a source restore is the checkpoint's lockfile.
    fn refill_from_install_store(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
        key: &str,
    ) -> Option<InstallReport> {
        let key = key.to_owned();
        let store = self.installs();
        let entry = store.lookup(&definition.name, &key)?;
        let renders = match self.tree_renders(branch, definition) {
            Ok(renders) => renders,
            Err(error) => {
                return Some(InstallReport::Unavailable {
                    reason: format!("entry {key} could not be rendered for this instance: {error}"),
                });
            }
        };
        match store.replace(
            &entry,
            &branch.workspace_path,
            definition.identity_produces(),
            &renders,
        ) {
            Ok(method) => Some(InstallReport::Filled { key, method }),
            Err(error) => Some(InstallReport::Unavailable {
                reason: format!("entry {key} could not be cloned in: {error}"),
            }),
        }
    }

    /// Drop this resource's entry for the identity the workspace now holds.
    ///
    /// `--force-recompute` means "do not trust that identity describes the
    /// tree" — usually because the tree is damaged in a way the lockfile
    /// cannot show. A cache keyed on that identity is under exactly the same
    /// suspicion, so the flag drops the entry too and the rebuild republishes
    /// it. Without this, the one failure the store can have — a bad entry —
    /// would have no way out but deleting the directory by hand.
    fn forget_install_entry(&self, definition: &ResourceDefinition, key: &str) {
        let _ = self.installs().remove(&definition.name, key);
    }

    /// Publish what the producing action just built, for the next instance.
    fn admit_to_install_store(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
        key: &str,
    ) -> Option<InstallReport> {
        let key = key.to_owned();
        let store = self.installs();
        let renders = match self.tree_renders(branch, definition) {
            Ok(renders) => renders,
            Err(error) => {
                return Some(InstallReport::Unavailable {
                    reason: format!("the built tree could not be reversed for storing: {error}"),
                });
            }
        };
        match store.admit(
            &definition.name,
            &key,
            &branch.workspace_path,
            definition.identity_produces(),
            &renders,
        ) {
            Ok(Admission::Stored { method, unrendered }) => Some(InstallReport::Stored {
                key,
                method,
                unrendered,
            }),
            Ok(Admission::AlreadyStored) => Some(InstallReport::AlreadyStored { key }),
            Ok(Admission::Declined { path }) => Some(InstallReport::Declined { key, path }),
            // The action reported success without building what it declared.
            // Worth saying, because the declaration and the command disagree.
            Ok(Admission::Incomplete { path }) => Some(InstallReport::Unavailable {
                reason: format!("`{path}` was not built, so there was nothing to store"),
            }),
            Err(error) => Some(InstallReport::Unavailable {
                reason: format!("entry {key} could not be stored: {error}"),
            }),
        }
    }

    /// The `[[render]]`s a resource declares into its own built tree,
    /// resolved for this instance. Same values a committed-file render sees,
    /// so `{{workspace}}` means the same thing in both.
    fn tree_renders(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
    ) -> Result<Vec<TreeRender>> {
        let specs: Vec<&render::RenderSpec> = definition
            .render
            .iter()
            .filter(|spec| definition.renders_into_produced(spec))
            .collect();
        if specs.is_empty() {
            return Ok(Vec::new());
        }
        let ports = branch
            .resources
            .get(&definition.name)
            .map(|binding| binding.resolved_ports.clone())
            .unwrap_or_default();
        let exports = self.bound_exports(branch);
        let bound = self.bound_vars(branch);
        let context = RenderContext {
            branch_name: &branch.name,
            branch_slug: &branch.slug,
            workspace: branch.workspace_path.as_str(),
            scripts: self.scripts_dir(),
            ports: Some(&ports),
            exports: Some(&exports),
            bound: Some(&bound),
            ..RenderContext::default()
        };
        specs
            .into_iter()
            .map(|spec| {
                Ok(TreeRender {
                    path: spec.path.clone(),
                    applied: render::resolve(&definition.name, spec, &context)?,
                })
            })
            .collect()
    }

    /// Substitute this instance's values into the files a resource declares,
    /// and record what was done on the binding.
    ///
    /// Committed content is the input, never the working file — so this is
    /// idempotent and safe to re-run after an undo or a tracker pull.
    fn render_resource(
        &self,
        branch: &mut BranchInstance,
        definition: &ResourceDefinition,
    ) -> Result<Vec<RenderOutcome>> {
        if definition.render.is_empty() {
            return Ok(Vec::new());
        }

        let context_ports = branch
            .resources
            .get(&definition.name)
            .map(|binding| binding.resolved_ports.clone())
            .unwrap_or_default();
        // A template sees what a command in this instance would see: its own
        // ports plus every export bound so far, in dependency order. Anything
        // narrower and an Expo `.env` needing the database's URL would want a
        // second mechanism.
        let context_exports = self.bound_exports(branch);

        let mut records = Vec::new();
        let mut outcomes = Vec::new();
        let mut source_owned = Vec::new();

        // A render into the resource's own built tree is the install
        // store's: it has no committed content, and it runs when the store
        // fills the tree (see `tree_renders`).
        let specs: Vec<&render::RenderSpec> = definition
            .render
            .iter()
            .filter(|spec| !definition.renders_into_produced(spec))
            .collect();
        let mut paths: Vec<&Utf8PathBuf> = Vec::new();
        for spec in &specs {
            if !paths.contains(&&spec.path) {
                paths.push(&spec.path);
            }
        }
        // Every target is judged before any is written, so a refused render
        // leaves all of this resource's files as they were.
        for path in &paths {
            refuse_render_through_link(&branch.workspace_path, &definition.name, path)?;
        }

        let bound = self.bound_vars(branch);
        let context = RenderContext {
            branch_name: &branch.name,
            branch_slug: &branch.slug,
            workspace: branch.workspace_path.as_str(),
            scripts: self.scripts_dir(),
            ports: Some(&context_ports),
            exports: Some(&context_exports),
            bound: Some(&bound),
            ..RenderContext::default()
        };

        for path in paths {
            let owner = self.tracker_owning(path);
            let committed = self.committed_content(branch, path, owner.as_deref())?;
            let Some(committed) = committed else {
                return Err(NewgitError::RenderPathNotCommitted {
                    resource: definition.name.clone(),
                    path: path.clone(),
                });
            };

            let mut mine = Vec::new();
            for spec in specs.iter().filter(|spec| &spec.path == path) {
                mine.push(render::resolve(&definition.name, spec, &context)?);
            }
            // Every other resource rendering this file keeps its values in
            // it: the file is one batch over all of their claims, located in
            // the committed content, so it is the same whichever bound first.
            // A claim that no longer locates in the committed content (the
            // file moved under its `find`) is left out rather than failing
            // this resource's render too: that resource reports its own
            // error when it renders, and this one is not collateral damage.
            let mut claims: Vec<render::Claim> = claims_on(branch, path)
                .into_iter()
                .filter(|claim| claim.resource != definition.name)
                .filter(|claim| render::substitute(path, &committed, &[*claim]).is_ok())
                .collect();
            claims.extend(mine.iter().map(|applied| render::Claim {
                resource: &definition.name,
                applied,
            }));
            let contents = render::compose(path, &committed, &claims)?;

            let target = branch.workspace_path.join(path);
            if let Some(parent) = target.parent() {
                crate::materializer::create_dir_all(parent)?;
            }
            write_rendered(&target, &contents)?;

            if owner.is_none() {
                source_owned.push(path.clone());
            }
            for applied in mine {
                outcomes.push(RenderOutcome {
                    path: path.clone(),
                    replacements: applied.len(),
                    tracker: owner.clone(),
                });
                records.push(RenderRecord {
                    path: path.clone(),
                    tracker: owner.clone(),
                    applied,
                });
            }
        }

        // Source-owned targets only: tracker-owned paths are already in
        // `.git/info/exclude`, and marking an untracked path skip-worktree is
        // an error rather than a no-op.
        GitSource::workspace_skip_worktree(&branch.workspace_path, &source_owned)?;

        if let Some(binding) = branch.resources.get_mut(&definition.name) {
            binding.rendered = records;
        }
        // While the workspace is a sparse checkout, its patterns decide
        // those marks (see `apply_sparse`), so they take these in.
        if !source_owned.is_empty() && !self.sparse_patterns(&branch.dropped).is_empty() {
            self.apply_sparse(branch)?;
        }
        Ok(outcomes)
    }

    /// Put a tracker's rendered files back to their committed values for the
    /// duration of a capture, so the lane records what every instance should
    /// see rather than what this one is running on.
    ///
    /// The workspace file is written in place and restored afterwards rather
    /// than captured from a copy, because capture walks the workspace: a
    /// second tree would be a second thing to keep honest.
    fn unrender_for_capture(
        &self,
        branch: &BranchInstance,
        tracker: &TrackerDefinition,
    ) -> Result<RenderedRestore> {
        let mut restore = RenderedRestore::default();
        // Per file, not per record: a file several resources render is
        // reversed once, over every claim on it, so what is put back after
        // the capture is the file as it was rather than half of it.
        for relative in rendered_paths(branch, |record| {
            record.tracker.as_deref() == Some(tracker.name.as_str())
        }) {
            let path = branch.workspace_path.join(&relative);
            // Only a regular file reached without a symlink is un-rendered:
            // through one, this would read wherever the link leads, and
            // capture keeps or refuses the link itself.
            if !rewritable(&branch.workspace_path, &relative) {
                continue;
            }
            let Ok(current) = std::fs::read_to_string(&path) else {
                continue;
            };
            let claims = claims_on(branch, &relative);
            // Against what the render wrote, not every occurrence of the
            // value: a user's line that happens to hold the same text stays
            // theirs.
            let committed = self
                .committed_content(branch, &relative, Some(tracker.name.as_str()))
                .ok()
                .flatten()
                .unwrap_or_default();
            let render::Reversed {
                content: reversed,
                unplaced,
            } = render::reverse_rendered(&current, &relative, &committed, &claims);
            if restore.refusal.is_none() {
                let problem = if !unplaced.is_empty() {
                    Some(format!(
                        "still holds this instance's values where newgit could not tell what \
                         the render wrote from text beside it: {}",
                        unplaced.join("; ")
                    ))
                } else {
                    render::unrenderable(&relative, &reversed, &claims)
                        .map(|why| format!("would no longer render: {why}"))
                };
                restore.refusal = problem.map(|problem| NewgitError::RenderCaptureRefused {
                    tracker: tracker.name.clone(),
                    path: relative.clone(),
                    problem,
                });
            }
            if reversed == current {
                continue;
            }
            write_rendered(&path, &reversed)?;
            restore.files.push((path, current));
        }
        Ok(restore)
    }

    /// Render one resource's `[exports]` against its ports, its dependencies'
    /// exports, and each other. Returns what resolved, and every export that
    /// did not with the placeholder that stopped it.
    ///
    /// Composing a sibling is the obvious thing to write — `HEALTH_URL =
    /// "{{exports.BASE_URL}}/health"` two lines under `BASE_URL` — and
    /// refusing it while accepting the same line pointed at a *dependency*
    /// would be a rule nobody could guess. There is no declaration order to
    /// lean on, though: the table is a map, sorted by key, so `HEALTH_URL`
    /// renders before `BASE_URL` exists no matter how the file is written.
    /// So this resolves to a fixed point instead — each pass renders what it
    /// can, and a pass that resolves nothing new is the end. A definition's
    /// exports are a handful of short strings; the passes are not a cost.
    ///
    /// What survives that is unresolvable by construction: a typo, or a cycle
    /// (`A = "{{exports.B}}"`, `B = "{{exports.A}}"`), which stalls rather
    /// than looping forever and is reported like any other unresolved
    /// placeholder.
    fn resolve_exports(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
        resolved_ports: &BTreeMap<String, u16>,
        bound: &BTreeMap<String, String>,
    ) -> (BTreeMap<String, String>, Vec<(String, String)>) {
        let mut resolved: BTreeMap<String, String> = BTreeMap::new();
        let mut pending: Vec<(&String, &String)> = definition.exports.iter().collect();

        loop {
            // This resource's own exports layer over its dependencies', the
            // same way a dependent's binding wins in `assemble_env`.
            let mut visible = bound.clone();
            visible.extend(
                resolved
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
            let bound = self.bound_vars(branch);
            let context = RenderContext {
                branch_name: &branch.name,
                branch_slug: &branch.slug,
                workspace: branch.workspace_path.as_str(),
                scripts: self.scripts_dir(),
                ports: Some(resolved_ports),
                exports: Some(&visible),
                bound: Some(&bound),
                ..RenderContext::default()
            };

            let mut still_pending = Vec::new();
            let mut progressed = false;
            for (key, template) in pending {
                let rendered = render(template, &context);
                if unresolved_placeholder(&rendered).is_some() {
                    still_pending.push((key, template));
                } else {
                    resolved.insert(key.clone(), rendered);
                    progressed = true;
                }
            }
            pending = still_pending;
            if pending.is_empty() || !progressed {
                break;
            }
        }

        // Reported all at once, and against everything that did resolve, so
        // each one names what actually stopped it — a typo'd port, or the
        // sibling that stalled first. Reporting only the first would mean
        // fixing it, re-spawning, and meeting the next.
        let mut visible = bound.clone();
        visible.extend(
            resolved
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
        let bound = self.bound_vars(branch);
        let context = RenderContext {
            branch_name: &branch.name,
            branch_slug: &branch.slug,
            workspace: branch.workspace_path.as_str(),
            scripts: self.scripts_dir(),
            ports: Some(resolved_ports),
            exports: Some(&visible),
            bound: Some(&bound),
            ..RenderContext::default()
        };
        let unresolved = pending
            .into_iter()
            .map(|(key, template)| {
                let rendered = render(template, &context);
                let placeholder = unresolved_placeholder(&rendered)
                    .unwrap_or(template.as_str())
                    .to_owned();
                (key.clone(), placeholder)
            })
            .collect();
        (resolved, unresolved)
    }

    /// Every export bound so far, in dependency order — dependents win, the
    /// same layering [`Self::assemble_env`] applies.
    fn bound_exports(&self, branch: &BranchInstance) -> BTreeMap<String, String> {
        let mut exports = BTreeMap::new();
        for name in &self.graph.bind_order {
            if let Some(binding) = branch.resources.get(name) {
                for (key, value) in &binding.resolved_exports {
                    exports.insert(key.clone(), value.clone());
                }
            }
        }
        exports
    }

    /// The tracker owning a path, if any. Decides where committed content
    /// comes from and whether `capture` has to reverse the render.
    fn tracker_owning(&self, path: &Utf8Path) -> Option<String> {
        self.trackers
            .iter()
            .find(|definition| {
                definition
                    .paths
                    .iter()
                    .any(|owned| path == owned || path.starts_with(owned))
            })
            .map(|definition| definition.name.clone())
    }

    /// What a render substitutes into: the bound lane rev for a tracker-owned
    /// path, HEAD for a source-owned one. Never the working file.
    fn committed_content(
        &self,
        branch: &BranchInstance,
        path: &Utf8Path,
        tracker: Option<&str>,
    ) -> Result<Option<String>> {
        let Some(tracker) = tracker else {
            return GitSource::workspace_show_head(&branch.workspace_path, path);
        };
        let Some(rev) = branch
            .trackers
            .get(tracker)
            .and_then(|binding| binding.content_rev.clone())
        else {
            return Ok(None);
        };
        let lane = self.lane(tracker);
        if !lane.has_rev(&rev) {
            return Ok(None);
        }
        lane.read_file(&rev, path)
    }

    /// Take a resource's binding out of an instance, and its values out of
    /// every file it rendered that is still there.
    ///
    /// Reversed rather than re-rendered: a file another resource also
    /// renders keeps that resource's values and any edit beside them, and a
    /// file only this one rendered goes back to its committed defaults. Left
    /// alone, it would go on naming ports this instance no longer holds, and
    /// a capture — which reverses only the claims still bound — would carry
    /// them into a shared lane.
    fn unbind_resource(&self, branch: &mut BranchInstance, name: &str) -> Result<()> {
        let Some(binding) = branch.resources.remove(name) else {
            return Ok(());
        };
        self.unrender_binding(branch, name, &binding)
    }

    /// Take a binding's values out of every file it rendered that is still
    /// there. Reversed rather than re-rendered: a file another resource also
    /// renders keeps that resource's values and any edit beside them, and a
    /// file only this one rendered goes back to its committed defaults.
    fn unrender_binding(
        &self,
        branch: &BranchInstance,
        name: &str,
        binding: &ResourceBinding,
    ) -> Result<()> {
        for record in &binding.rendered {
            let path = branch.workspace_path.join(&record.path);
            if !rewritable(&branch.workspace_path, &record.path) {
                continue;
            }
            let Ok(current) = std::fs::read_to_string(&path) else {
                continue;
            };
            // Only the spans this resource wrote (#260); a value it cannot
            // place is left for the drift report rather than guessed at.
            let committed = self
                .committed_content(branch, &record.path, record.tracker.as_deref())
                .ok()
                .flatten()
                .unwrap_or_default();
            let claim = [render::Claim {
                resource: name,
                applied: &record.applied,
            }];
            let reversed =
                render::reverse_rendered(&current, &record.path, &committed, &claim).content;
            if reversed != current {
                write_rendered(&path, &reversed)?;
            }
        }
        Ok(())
    }

    /// Rendered paths across every resource — what export must take from HEAD
    /// and what a checkpoint's dirty commit must leave alone.
    fn rendered_source_paths(&self, branch: &BranchInstance) -> Vec<Utf8PathBuf> {
        rendered_paths(branch, |record| record.tracker.is_none())
    }

    /// Re-render every resource's targets, in dependency order.
    ///
    /// Undo restores source and tracker content underneath the rendered
    /// files, so the values have to be put back. That costs nothing, because
    /// a render is a pure function of committed content and the binding
    /// record — both of which undo has just settled.
    /// Rendered files whose content on disk is not what this instance's
    /// render produces — that is, hand edits a re-render will discard.
    ///
    /// A render is a pure function of committed content and the binding
    /// record, so the expected bytes are recomputable at any time. Comparing
    /// against them turns the generic caveat "edits to a rendered file do not
    /// survive" into the specific one: *this file has changes, and this is
    /// the moment they are about to go.* It is silent when there is nothing
    /// to say, which a bind-time warning cannot be — at bind the edit does
    /// not exist yet.
    ///
    /// A recompute that fails (the committed content moved under the
    /// definition) is not drift and is not reported here; the re-render that
    /// follows reports it.
    ///
    /// Nor is a file holding exactly its committed content: a re-render
    /// loses none of it. That is what a tracker restore leaves — undo,
    /// `tracker checkout` and `tracker pull` write lane content, then
    /// re-render — so counting it would name an edit nobody made.
    fn render_drift(&self, branch: &BranchInstance) -> Vec<String> {
        let mut drifted = Vec::new();
        for path in rendered_paths(branch, |_| true) {
            // Through a link the render refuses rather than rewrites (#283),
            // so nothing there is about to be discarded.
            if !rewritable(&branch.workspace_path, &path) {
                continue;
            }
            let tracker = branch
                .resources
                .values()
                .flat_map(|binding| binding.rendered.iter())
                .find(|record| record.path == path)
                .and_then(|record| record.tracker.clone());
            let Ok(Some(committed)) = self.committed_content(branch, &path, tracker.as_deref())
            else {
                continue;
            };
            let claims = claims_on(branch, &path);
            let Ok(expected) = render::substitute(&path, &committed, &claims) else {
                continue;
            };
            let Ok(actual) = std::fs::read_to_string(branch.workspace_path.join(&path)) else {
                continue;
            };
            if actual != expected && actual != committed {
                let mut owners: Vec<String> = claims
                    .iter()
                    .map(|claim| format!("`{}`", claim.resource))
                    .collect();
                owners.dedup();
                drifted.push(format!(
                    "`{path}` has changes that render will discard: it is rendered by {} {}, so \
                     newgit rewrites it from committed content and this instance's values ({} \
                     line(s) differ). Move the edit into the committed file in the store repo \
                     to keep it.",
                    if owners.len() == 1 {
                        "resource"
                    } else {
                        "resources"
                    },
                    owners.join(" and "),
                    differing_lines(&expected, &actual)
                ));
            }
        }
        drifted
    }

    /// What the working tree has under what the binding leaves out of it
    /// (`sparse_paths`), by the dropped tracker owning each path. A
    /// checkpoint taken while those trackers are dropped holds none of it.
    ///
    /// Rendered files aside: they are kept out of snapshots by design, undo
    /// renders them again, and `render_drift` names an edit to one.
    /// `workspace_changes` looks past the skip-worktree bit of a file on
    /// disk, which is how it sees a dropped tracker's file written again,
    /// so it would report one under a dropped tracker's paths as changed
    /// all the same.
    fn changes_left_out(
        &self,
        branch: &BranchInstance,
    ) -> Result<BTreeMap<String, Vec<Utf8PathBuf>>> {
        let mut changes: BTreeMap<String, Vec<Utf8PathBuf>> = BTreeMap::new();
        let (left_out, put_back) = self.sparse_paths(&branch.dropped);
        if left_out.is_empty() {
            return Ok(changes);
        }
        let rendered = self.rendered_source_paths(branch);
        let except: Vec<&Utf8Path> = put_back
            .iter()
            .copied()
            .chain(rendered.iter().map(Utf8PathBuf::as_path))
            .collect();
        for path in GitSource::workspace_changes(&branch.workspace_path, &left_out, &except)? {
            // Its most specific claimant, as ownership goes.
            let owner = self
                .carved
                .iter()
                .filter(|definition| branch.dropped.contains(&definition.name))
                .flat_map(|definition| {
                    definition
                        .paths
                        .iter()
                        .filter(|owned| path.starts_with(owned))
                        .map(move |owned| (owned.components().count(), &definition.name))
                })
                .max();
            if let Some((_, owner)) = owner {
                changes.entry(owner.clone()).or_default().push(path);
            }
        }
        Ok(changes)
    }

    fn rerender_all(&self, branch: &mut BranchInstance) -> Vec<String> {
        // Checked before the re-render, not after: afterwards the edit is
        // already gone and there is nothing left to name.
        let mut warnings = self.render_drift(branch);
        for name in self.graph.bind_order.clone() {
            let Ok(definition) = self.resource_definition(&name) else {
                continue;
            };
            if definition.render.is_empty() {
                continue;
            }
            let definition = definition.clone();
            if let Err(error) = self.render_resource(branch, &definition) {
                warnings.push(format!("re-render for resource `{name}` failed: {error}"));
            }
        }
        warnings
    }

    /// `newgit resource rebind`: bind `resource` again in `instance`, as
    /// spawn bound it: keep the ports it holds that its definition still
    /// declares and claim any declared since, resolve its exports, render
    /// its files, run its `prepare`, then start its `autostart` action. The
    /// retry for a bind that failed where no action reaches, a render or an
    /// export, once the file or the definition is fixed (#262), and how a
    /// live instance takes up an edited definition (#85).
    ///
    /// Refused while its process runs: binding again moves the values that
    /// process was started with.
    pub fn rebind_resource(&self, instance: &str, resource: &str) -> Result<RebindOutcome> {
        self.require_resolvable_graph()?;
        let (_lock, mut branch) = self.locked_branch(instance)?;
        self.require_workspace(&branch)?;
        let definition = self.resource_definition(resource)?;
        if !self.resource_active(&branch, resource) {
            return Err(NewgitError::Unsupported(format!(
                "resource `{resource}` is not bound in `{}`: the tracker that brings it is dropped",
                branch.name
            )));
        }
        if let Some(pid) = self.supervisor(&branch).running_pid(resource) {
            return Err(NewgitError::Unsupported(format!(
                "resource `{resource}` is running (pid {pid}); stop it first with \
                 `newgit stop` or its stop action"
            )));
        }
        let autostart = definition.autostart_action().is_some();
        // Not saved without it: the record on disk goes on claiming its
        // ports until the bind writes the new claim, so no other spawn can
        // take one of the ports it keeps in between.
        let previous = branch.resources.remove(resource);
        let held = previous
            .as_ref()
            .map(|binding| binding.resolved_ports.clone())
            .unwrap_or_default();
        let bound = match self.bind_resources_keeping(&mut branch, Some((resource, &held))) {
            Ok(bound) => bound,
            Err(error) => {
                // Put the old binding back, so a bind that fails before it
                // records anything leaves the resource as it was (failed,
                // and named in `status`) rather than silently unbound.
                if let Some(previous) = previous
                    && !branch.resources.contains_key(resource)
                {
                    branch.resources.insert(resource.to_owned(), previous);
                    self.store.save_branch_record(&branch)?;
                }
                return Err(error);
            }
        };
        let outcome = bound
            .into_iter()
            .find(|outcome| outcome.name == resource)
            .ok_or_else(|| {
                NewgitError::Unsupported(format!("resource `{resource}` did not bind"))
            })?;
        self.store.save_branch_record(&branch)?;
        let only = BTreeSet::from([resource]);
        let started = if autostart && outcome.status == ResourceStatus::Ready {
            self.autostart(&branch, Some(&only))
        } else {
            Vec::new()
        };
        Ok(RebindOutcome {
            instance: branch.name,
            bound: outcome,
            started,
        })
    }

    /// Run `<resource>.<action>` for an instance.
    pub fn run_action(&self, instance: &str, spec: &str) -> Result<ActionOutcome> {
        self.run_action_with(instance, spec, false)
    }

    /// [`Self::run_action`], with a one-shot command's output going to its
    /// log only rather than to the terminal as well (#89): the caller says
    /// how it went, as spawn does for a `prepare`.
    pub fn run_action_quiet(&self, instance: &str, spec: &str) -> Result<ActionOutcome> {
        self.run_action_with(instance, spec, true)
    }

    fn run_action_with(&self, instance: &str, spec: &str, quiet: bool) -> Result<ActionOutcome> {
        let (_lock, _) = self.locked_branch(instance)?;
        let (mut branch, definition, action, action_name) = self.resolve_action(instance, spec)?;
        let supervisor = self.supervisor(&branch);

        // Signal-only action (e.g. stop): signal the supervised process.
        if action.command.is_none() {
            let signal = action_signal(definition, action);
            return Ok(ActionOutcome::Stopped(
                supervisor.stop(&definition.name, &signal)?,
            ));
        }
        self.refuse_if_blocked(&branch, definition)?;

        let log = self
            .store
            .action_log_path(&branch.slug, &format!("{}.{action_name}", definition.name));

        if action.long_running {
            // By hand as at spawn: not against a dependency that is down or
            // not answering yet (#54).
            self.await_dependencies(
                &branch,
                definition,
                action_name,
                &supervisor,
                &mut BTreeSet::new(),
            )
            .map_err(NewgitError::Unsupported)?;
            let (command, cwd) =
                self.action_invocation(&branch, definition, action, action_name)?;
            let env = self.assemble_env(&branch)?;
            let pid = supervisor.start(&definition.name, &command, &cwd, &env, &log)?;
            return Ok(ActionOutcome::Started { pid, log });
        }

        let (code, captured) = self.run_one_shot(
            &branch,
            definition,
            action,
            action_name,
            &log,
            OneShot::Asked { quiet },
        )?;
        let missing_captures =
            Self::missing_capture_warnings(&definition.name, action_name, &captured, &log);
        let mut dirty = Self::apply_captures(&mut branch, &definition.name, captured.found);
        if action_name == "prepare"
            && let Some(binding) = branch.resources.get_mut(&definition.name)
        {
            binding.status = if code == 0 {
                ResourceStatus::Ready
            } else {
                ResourceStatus::Failed
            };
            if code == 0 {
                binding.prepare_rev = Some(definition.prepare_rev());
                binding.restore_error = None;
            }
            dirty = true;
        }
        if dirty {
            branch.updated_at = Utc::now();
            self.store.save_branch_record(&branch)?;
        }
        // An explicit run of the producing action always runs — the store
        // never stands in for a command someone asked for by name — but what
        // it built is worth publishing for the next instance.
        let install = (code == 0 && action_name == definition.producing_action())
            .then(|| match self.install_key(&branch, definition) {
                Some(Ok(key)) => self.admit_to_install_store(&branch, definition, &key),
                Some(Err(report)) => Some(report),
                None => None,
            })
            .flatten();
        Ok(ActionOutcome::Ran {
            code,
            log,
            missing_captures,
            install,
        })
    }

    /// What [`Self::run_action`] would do, refusing for exactly the reasons
    /// it would refuse, and running nothing. The command is rendered by the
    /// same code that renders it for a real run; the environment it gets is
    /// [`Self::command_env`].
    pub fn plan_action(&self, instance: &str, spec: &str) -> Result<ActionPlan> {
        let (branch, definition, action, action_name) = self.resolve_action(instance, spec)?;
        if action.command.is_none() {
            return Ok(ActionPlan::Signal {
                signal: action_signal(definition, action),
            });
        }
        self.refuse_if_blocked(&branch, definition)?;
        let (command, cwd) = self.action_invocation(&branch, definition, action, action_name)?;
        Ok(ActionPlan::Command {
            command,
            cwd,
            long_running: action.long_running,
            captures: action.captures.clone(),
        })
    }

    /// Look up `<resource>.<action>` for an instance, with every refusal a
    /// run makes before it reaches the command.
    fn resolve_action<'s>(
        &self,
        instance: &str,
        spec: &'s str,
    ) -> Result<(
        BranchInstance,
        &ResourceDefinition,
        &crate::resource::ActionSpec,
        &'s str,
    )> {
        self.require_resolvable_graph()?;
        let (resource_name, action_name) = spec.split_once('.').ok_or_else(|| {
            NewgitError::Unsupported(format!("`{spec}` is not of the form <resource>.<action>"))
        })?;
        let branch = self.store.find_branch(instance)?;
        self.require_workspace(&branch)?;
        let definition = self.resource_definition(resource_name)?;
        let action =
            definition
                .actions
                .get(action_name)
                .ok_or_else(|| NewgitError::UnknownAction {
                    resource: resource_name.to_owned(),
                    action: action_name.to_owned(),
                })?;
        Ok((branch, definition, action, action_name))
    }

    /// Refusing to run is the right call, but it is not this resource's own
    /// outcome — it is derived from a dependency, and re-derivable the
    /// moment that dependency changes. Nothing is written to the record.
    fn refuse_if_blocked(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
    ) -> Result<()> {
        let blocked_by = self.blocked_dependencies(branch, definition);
        if blocked_by.is_empty() {
            return Ok(());
        }
        Err(NewgitError::Unsupported(format!(
            "resource `{}` is blocked by failed dependency/dependencies: {}",
            definition.name,
            blocked_by.join(", ")
        )))
    }

    /// The rendered command an action runs and the directory it runs in —
    /// shared by real runs and [`Self::plan_action`], so a dry run cannot
    /// describe a different command than the one that would run.
    fn action_invocation(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
        action: &crate::resource::ActionSpec,
        action_name: &str,
    ) -> Result<(String, Utf8PathBuf)> {
        let command = self.rendered_command(branch, definition, action)?;
        let cwd = resource_cwd(
            &branch.workspace_path,
            &definition.name,
            action_name,
            definition.workdir_for(Some(action)),
        )?;
        Ok((command, cwd))
    }

    /// Run an arbitrary command inside the instance with the full export
    /// environment loaded. Returns the exit code.
    pub fn run_command(
        &self,
        instance: &str,
        command_line: &[String],
    ) -> Result<(i32, Utf8PathBuf)> {
        let branch = self.store.find_branch(instance)?;
        self.require_workspace(&branch)?;
        let env = self.assemble_env(&branch)?;
        let log = self.store.action_log_path(&branch.slug, "run");
        let code = run_foreground(command_line, &branch.workspace_path, &env, &log)?;
        Ok((code, log))
    }

    /// Run a one-shot action, returning its exit code and whatever values it
    /// declared in `captures`. An action with captures runs captured (its
    /// output reaches the log but not the terminal), because newgit has to
    /// read stdout to find the handle the command just minted.
    fn run_one_shot(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
        action: &crate::resource::ActionSpec,
        action_name: &str,
        log: &Utf8Path,
        run: OneShot,
    ) -> Result<(i32, Captures)> {
        let (command, cwd) = self.action_invocation(branch, definition, action, action_name)?;
        let env = self.assemble_env(branch)?;
        let input = match run {
            OneShot::Hook => crate::supervisor::Input::Closed,
            OneShot::Asked { .. } => crate::supervisor::Input::Inherit,
        };

        let (code, captures) = if action.captures.is_empty() {
            let command_line = ["sh".to_owned(), "-c".to_owned(), command];
            let code = if run == (OneShot::Asked { quiet: false }) {
                run_foreground(&command_line, &cwd, &env, log)?
            } else {
                crate::supervisor::run_quiet(&command_line, &cwd, &env, log, input)?
            };
            (code, Captures::default())
        } else {
            let (code, stdout) =
                crate::supervisor::run_captured_with(&command, &cwd, &env, log, input)?;
            (code, parse_captures(&stdout, &action.captures))
        };
        // What brings up a resource newgit does not supervise: its
        // `[ready]` timeout is counted from here (#276).
        if code == 0 && matches!(action_name, "prepare" | "resume") {
            self.supervisor(branch).mark_came_up(&definition.name);
        }
        Ok((code, captures))
    }

    /// One warning per declared capture the command never emitted. The log
    /// path is included because the answer is nearly always in the command's
    /// own output — typically its stdout carrying something other than the
    /// captures.
    fn missing_capture_warnings(
        resource: &str,
        action: &str,
        captures: &Captures,
        log: &Utf8Path,
    ) -> Vec<String> {
        captures
            .missing
            .iter()
            .map(|name| {
                format!(
                    "resource `{resource}` declared capture `{name}` on `{action}`, not found \
                     in stdout (log: {log}); when `captures` is set, stdout belongs to newgit — \
                     send everything else to stderr"
                )
            })
            .collect()
    }

    /// Merge values an action captured into the resource's binding exports,
    /// so later commands, hooks, and `newgit run` all see the handle. The
    /// binding record is the single source of truth for a resource instance,
    /// including the parts another system named.
    fn apply_captures(
        branch: &mut BranchInstance,
        resource: &str,
        captured: BTreeMap<String, String>,
    ) -> bool {
        if captured.is_empty() {
            return false;
        }
        let Some(binding) = branch.resources.get_mut(resource) else {
            return false;
        };
        binding.resolved_exports.extend(captured);
        true
    }

    fn rendered_command(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
        action: &crate::resource::ActionSpec,
    ) -> Result<String> {
        let command = action.command.clone().ok_or_else(|| {
            NewgitError::Unsupported(format!(
                "resource `{}` action has no command",
                definition.name
            ))
        })?;
        Ok(self.render_as_action_command(branch, definition, &command))
    }

    /// Render `template` in an action command's scope: branch, workspace,
    /// scripts, this resource's ports, and what the instance binds. No
    /// `{{exports.*}}` — a command reads those from its environment.
    ///
    /// Shared with `[identity] key_command`, which is a command like any
    /// other. The binding is already mixed into every key
    /// (`installs::identity_key`); `{{bound.paths}}` lets the command pass it
    /// to what it inspects. Its output should not carry per-instance values
    /// such as `{{workspace}}`, or no two instances share an entry.
    fn render_as_action_command(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
        template: &str,
    ) -> String {
        let bound = self.bound_vars(branch);
        let context = RenderContext {
            branch_name: &branch.name,
            branch_slug: &branch.slug,
            workspace: branch.workspace_path.as_str(),
            scripts: self.scripts_dir(),
            ports: branch
                .resources
                .get(&definition.name)
                .map(|binding| &binding.resolved_ports),
            bound: Some(&bound),
            ..RenderContext::default()
        };
        render(template, &context)
    }

    /// The layered environment `newgit run` and every hook see: actions,
    /// `key_command`, checkpoint, restore, and cleanup alike. Later layers
    /// win: resource exports in dependency order → port env vars → newgit
    /// context vars. Trackers own content; command environment wiring lives
    /// outside the tracker primitive. The variables are added on top of the
    /// environment of whoever ran newgit; nothing inherited is removed.
    pub fn assemble_env(&self, branch: &BranchInstance) -> Result<Vec<(String, String)>> {
        Ok(self
            .command_env(branch)?
            .into_iter()
            .map(|var| (var.name, var.value))
            .collect())
    }

    /// [`Self::assemble_env`] with each variable's origin attached — what
    /// `newgit env` prints. This *is* the assembly; `assemble_env` only drops
    /// the origins, so what is printed cannot drift from what a hook gets.
    pub fn command_env(&self, branch: &BranchInstance) -> Result<Vec<EnvVar>> {
        // Layering depends on dependency order, so the order has to be real.
        self.require_resolvable_graph()?;
        Ok(self.layered_env(branch).0)
    }

    /// [`Self::command_env`] without the gate: the same layers, in whatever
    /// order the graph has, and the names a layer gave a different value
    /// than one before it did. Only teardown may skip the gate — see
    /// [`Self::run_cleanup_hooks`].
    fn layered_env(&self, branch: &BranchInstance) -> (Vec<EnvVar>, BTreeSet<String>) {
        let mut env: BTreeMap<String, (String, EnvSource)> = BTreeMap::new();
        // Where one declaration overwrote another's different value, the
        // order chose what a command sees. newgit's own context vars are not
        // counted: they win by design, not by order.
        let mut clashing = BTreeSet::new();

        // Layer 1: resource exports, dependency order (dependents win).
        for name in &self.graph.bind_order {
            if let Some(binding) = branch.resources.get(name) {
                let definition = self.resource_definition(name).ok();
                for (key, value) in &binding.resolved_exports {
                    let source = export_source(name, definition, key);
                    if let Some((previous, _)) = env.insert(key.clone(), (value.clone(), source))
                        && previous != *value
                    {
                        clashing.insert(key.clone());
                    }
                }
            }
        }

        // Layer 2: port env vars.
        for name in &self.graph.bind_order {
            let Some(binding) = branch.resources.get(name) else {
                continue;
            };
            let Ok(definition) = self.resource_definition(name) else {
                continue;
            };
            for (port_name, request) in &definition.ports {
                if let (Some(env_name), Some(port)) =
                    (&request.env, binding.resolved_ports.get(port_name))
                {
                    let source = EnvSource::Port {
                        resource: name.clone(),
                        port: port_name.clone(),
                    };
                    let port = port.to_string();
                    if let Some((previous, _)) =
                        env.insert(env_name.clone(), (port.clone(), source))
                        && previous != port
                    {
                        clashing.insert(env_name.clone());
                    }
                }
            }
        }

        // Layer 3: context vars.
        env.insert(
            "NEWGIT_BRANCH".to_owned(),
            (branch.name.clone(), EnvSource::Newgit),
        );
        env.insert(
            "NEWGIT_WORKSPACE".to_owned(),
            (branch.workspace_path.to_string(), EnvSource::Newgit),
        );
        // A hook run under the instance's lock is told which locks it runs
        // under, so a `newgit` it starts that needs one of them can refuse
        // instead of waiting for its own ancestor (see `crate::lock`).
        if self.held_lock(&branch.slug).is_some() {
            let held = self.held_locks();
            env.insert(
                LOCKED_ENV.to_owned(),
                (
                    locked_env_value(held.iter().map(|lock| (lock.slug(), lock.token()))),
                    EnvSource::Newgit,
                ),
            );
        }

        let vars = env
            .into_iter()
            .map(|(name, (value, source))| EnvVar {
                name,
                value,
                source,
            })
            .collect();
        (vars, clashing)
    }

    pub fn add_resource(&self, name: &str, template_name: &str) -> Result<AddResourceOutcome> {
        validate_name(name)?;
        let template = resource_template(template_name)
            .ok_or_else(|| NewgitError::UnknownTemplate(template_name.to_owned()))?;
        let path = self
            .store
            .write_resource_file(name, &instantiate(template.contents, name))?;

        // Companions the template depends on, created only when absent so an
        // existing definition is never overwritten.
        let mut companions_created = Vec::new();
        for companion in template.companions {
            let companion_path = self
                .store
                .paths()
                .resources
                .join(format!("{}.toml", companion.name));
            if !companion_path.exists() {
                companions_created.push(self.store.write_resource_file(
                    companion.name,
                    &instantiate(companion.contents, companion.name),
                )?);
            }
        }

        // Lanes the template deposits into. A checkpoint whose `into_tracker`
        // names a tracker that does not exist fails at checkpoint time, so a
        // template that deposits has to bring its lane with it.
        let mut trackers_created = Vec::new();
        for companion in template.companion_trackers {
            let tracker_path = self
                .store
                .paths()
                .trackers
                .join(format!("{}.toml", companion.name));
            if !tracker_path.exists() {
                trackers_created.push(
                    self.create_tracker(companion.name, companion.audience)?
                        .path,
                );
            }
        }

        Ok(AddResourceOutcome {
            path,
            companions_created,
            trackers_created,
        })
    }

    pub fn resource_definitions(&self) -> &[ResourceDefinition] {
        &self.resources
    }

    /// Resolve every `[[render]]` against the project's *working tree*
    /// instead of committed content — the dry run `render --check` is built
    /// for.
    ///
    /// Every other render reads `HEAD`, or a tracker's bound rev, on
    /// purpose: that is what makes `undo`, `tracker pull`, and re-renders
    /// idempotent, and it must not change. But it also means a `find` you
    /// just wrote is invisible to the tool that would validate it until you
    /// commit it — the adoption loop was edit, commit, spawn, read the
    /// failure, edit again. This is the one place that deliberately reads
    /// whatever is on disk, because it exists only to shorten that loop and
    /// never substitutes or writes anything.
    pub fn render_check(&self) -> Vec<RenderCheckTarget> {
        let root = &self.store().paths().project_root;
        let mut targets = Vec::new();
        for definition in &self.resources {
            for spec in &definition.render {
                let tracker = self.tracker_owning(&spec.path);
                let in_built_tree = definition.renders_into_produced(spec);
                let full = root.join(&spec.path);
                let checks = match std::fs::read_to_string(&full) {
                    Ok(content) if !in_built_tree => Some(render::check(spec, &content)),
                    _ => None,
                };
                targets.push(RenderCheckTarget {
                    resource: definition.name.clone(),
                    path: spec.path.clone(),
                    tracker,
                    checks,
                    in_built_tree,
                });
            }
        }
        targets
    }

    /// The inverse of `resource add`: delete a resource definition.
    ///
    /// Refuses rather than leaving a broken graph or an orphaned binding
    /// behind — `rm .newgit/resources/<name>.toml` already does the deletion;
    /// what it cannot do is notice a dependent or a live instance.
    pub fn remove_resource(&self, name: &str, force: bool) -> Result<RemoveResourceOutcome> {
        let definition = self
            .resources
            .iter()
            .find(|r| r.name == name)
            .ok_or_else(|| {
                NewgitError::Unsupported(format!(
                    "no resource named `{name}`; defined resources: {}",
                    self.resource_names_label()
                ))
            })?;

        // Refused unconditionally: `--force` answers "what about a bound
        // instance", not "what about the rest of the graph". Removing a
        // dependency out from under a resource that still names it leaves
        // `depends_on` pointing at nothing, which is exactly the graph damage
        // this command exists to prevent.
        let dependents: Vec<&str> = self
            .resources
            .iter()
            .filter(|other| other.depends_on.iter().any(|dep| dep == name))
            .map(|other| other.name.as_str())
            .collect();
        if !dependents.is_empty() {
            return Err(NewgitError::Unsupported(format!(
                "resource `{name}` is still depended on by {}; remove {} first, or edit its \
                 `depends_on`",
                dependents.join(", "),
                if dependents.len() == 1 { "it" } else { "them" }
            )));
        }

        let branches = self.store.load_branches()?;
        let bound: Vec<BranchInstance> = branches
            .into_iter()
            .filter(|branch| {
                branch.resources.contains_key(name) || branch.parked.contains_key(name)
            })
            .collect();

        if !bound.is_empty() && !force {
            return Err(NewgitError::Unsupported(format!(
                "resource `{name}` is bound to {}; remove {} first with `newgit remove \
                 <instance>`, or pass --force to drop the binding and release its ports",
                bound
                    .iter()
                    .map(|branch| branch.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                if bound.len() == 1 { "it" } else { "them" }
            )));
        }

        let mut unbound_instances = Vec::new();
        for branch in bound {
            let (_lock, mut branch) = self.locked_branch(&branch.slug)?;
            if branch.parked.remove(name).is_some() && !branch.resources.contains_key(name) {
                branch.updated_at = Utc::now();
                self.store.save_branch_record(&branch)?;
                unbound_instances.push(branch.name);
                continue;
            }
            if !branch.resources.contains_key(name) {
                continue;
            }
            let supervisor = self.supervisor(&branch);
            if supervisor.running_pid(name).is_some() {
                // Best-effort: a `--force` remove should not leave a process
                // running that nothing can reach any more (its definition is
                // about to disappear too), but a failed stop must not block
                // the removal — the definition file going away is the part
                // the caller actually asked for.
                let _ = supervisor.stop(name, &definition.stop_signal());
            }
            self.unbind_resource(&mut branch, name)?;
            branch.updated_at = Utc::now();
            self.store.save_branch_record(&branch)?;
            unbound_instances.push(branch.name);
        }

        let path = self.store.delete_resource_definition(name)?;
        Ok(RemoveResourceOutcome {
            path,
            unbound_instances,
        })
    }

    fn resource_names_label(&self) -> String {
        if self.resources.is_empty() {
            "none defined".to_owned()
        } else {
            self.resources
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        }
    }

    fn resource_definition(&self, name: &str) -> Result<&ResourceDefinition> {
        self.resources
            .iter()
            .find(|definition| definition.name == name)
            .ok_or_else(|| NewgitError::UnknownResource(name.to_owned()))
    }

    fn supervisor(&self, branch: &BranchInstance) -> Supervisor {
        Supervisor::new(self.store.instance_state_dir(&branch.slug))
    }

    /// The dependencies of `definition` that are not `Ready` in `branch`'s
    /// record as it stands. Worked out on every call rather than stored, so
    /// it cannot go stale (see `ResourceStatus::Pending`).
    pub fn blocked_dependencies(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
    ) -> Vec<String> {
        definition
            .depends_on
            .iter()
            .filter_map(|dependency| {
                branch.resources.get(dependency).and_then(|binding| {
                    (binding.status != ResourceStatus::Ready).then(|| dependency.clone())
                })
            })
            .collect()
    }

    /// Bind a tracker into an instance workspace. If the lane has captured
    /// content, project the lane head; otherwise the tracker starts empty.
    /// `refresh` allows rebinding an already-bound tracker.
    fn bind_tracker(
        &self,
        branch: &mut BranchInstance,
        definition: &TrackerDefinition,
        refresh: bool,
    ) -> Result<TrackerBindOutcome> {
        let lane = self.lane(&definition.name);
        let workspace = branch.workspace_path.clone();

        // Safety net when re-materializing over existing content — with
        // renders reversed, as in `checkout_tracker`, so the safety rev is a
        // lane rev like any other rather than one instance's ports.
        if refresh && !definition.paths.is_empty() {
            let existing = collect_owned_files(&workspace, definition)?;
            if !existing.is_empty() {
                let bound = branch
                    .trackers
                    .get(&definition.name)
                    .and_then(|binding| binding.content_rev.clone());
                let reversed = self.unrender_for_capture(branch, definition)?;
                let seal = self.seal_for(definition, Some(branch))?;
                let safety = lane.capture(
                    &workspace,
                    definition,
                    CaptureAt {
                        parent: bound.as_deref(),
                        branch: Branch::Instance(&branch.slug),
                        message: &format!(
                            "{} in `{}`, before re-binding",
                            definition.name, branch.name
                        ),
                        seal: seal.as_ref(),
                        private: definition.encrypted_to_audience(),
                    },
                );
                reversed.restore()?;
                safety?;
            }
        }

        // Nothing merged here yet (a clone): the remote's `main`, if it has
        // one. A spawn with no network still binds, with nothing.
        let warnings = Vec::new();
        let mut unfetched = None;
        if !refresh
            && lane.main().is_none()
            && let Err(error) = self.bring_remote_main(definition, Acting::Workspace(&workspace))
        {
            unfetched = Some(encryption::one_line(&error.to_string()));
        }
        let (origin, content_rev, files) = match lane.main() {
            Some(rev) => {
                let files = lane.restore(&workspace, definition, &rev)?;
                (BindOrigin::LaneHead, Some(rev), files)
            }
            None => (BindOrigin::Nothing, None, 0),
        };

        branch.trackers.insert(
            definition.name.clone(),
            TrackerBinding {
                definition_rev: definition.definition_rev.clone(),
                content_rev: content_rev.clone(),
            },
        );
        branch.updated_at = Utc::now();

        Ok(TrackerBindOutcome {
            warnings,
            unfetched,
            name: definition.name.clone(),
            content_rev,
            files,
            origin,
        })
    }

    /// `{{bound.trackers}}` and `{{bound.paths}}` for `branch`.
    fn bound_vars(&self, branch: &BranchInstance) -> crate::exports::Bound {
        self.bound_vars_for(&branch.dropped)
    }

    /// [`Self::bound_vars`] for an instance that drops `dropped`.
    fn bound_vars_for(&self, dropped: &BTreeSet<String>) -> crate::exports::Bound {
        let bound: Vec<&TrackerDefinition> = self
            .selectable()
            .into_iter()
            .filter(|definition| !dropped.contains(&definition.name))
            .collect();
        crate::exports::Bound {
            trackers: bound
                .iter()
                .map(|definition| definition.name.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            paths: bound
                .iter()
                .filter(|definition| definition.git)
                .flat_map(|definition| definition.paths.iter().map(|path| path.as_str()))
                .collect::<Vec<_>>()
                .join(" "),
        }
    }

    /// Trackers an instance may bind or drop: every tracker, in Git or not,
    /// but `root` and `access`, which are always bound.
    fn selectable(&self) -> Vec<&TrackerDefinition> {
        self.carved
            .iter()
            .filter(|definition| definition.name != crate::tracker::ACCESS_TRACKER)
            .chain(self.trackers.iter())
            .collect()
    }

    /// What a new instance binds — returned as what it drops. One tracker per
    /// role: the one `choice` names, else this person's own default for the
    /// role (`~/.newgit/config.toml`), else the highest `priority` (negative
    /// means only when asked). A role-less tracker is bound unless its
    /// priority is negative or `choice` drops it. Then everything a bound
    /// tracker `requires` is bound too.
    pub fn choose_binding(&self, choice: &BindingChoice) -> Result<BTreeSet<String>> {
        let selectable = self.selectable();
        let known = |name: &String| selectable.iter().any(|definition| &definition.name == name);
        for name in choice.uses.iter().chain(&choice.drops) {
            if !known(name) {
                return Err(NewgitError::UnknownTracker(name.clone()));
            }
        }
        if let Some(both) = choice.uses.iter().find(|name| choice.drops.contains(name)) {
            return Err(NewgitError::Unsupported(format!(
                "`{both}` is both used and dropped"
            )));
        }
        let defaults = crate::config::personal_role_defaults(&self.config.project.name);
        let mut bound: BTreeSet<String> = BTreeSet::new();
        let mut roles: BTreeMap<&str, Vec<&TrackerDefinition>> = BTreeMap::new();
        for definition in &selectable {
            match &definition.role {
                Some(role) => roles.entry(role.as_str()).or_default().push(definition),
                None => {
                    let wanted = choice.uses.contains(&definition.name)
                        || (definition.priority >= 0 && !choice.drops.contains(&definition.name));
                    if wanted {
                        bound.insert(definition.name.clone());
                    }
                }
            }
        }
        for (role, members) in &roles {
            if let Some(chosen) = self.fill_role(role, members, choice, &defaults)? {
                bound.insert(chosen);
            }
        }
        // A child exists only in its parent, so one whose parent is not bound
        // is not either, unless it was asked for by name: then its parent
        // comes with it, below.
        loop {
            let orphans: Vec<String> = bound
                .iter()
                .filter(|name| !choice.uses.contains(*name))
                .filter(|name| {
                    selectable
                        .iter()
                        .find(|definition| &definition.name == *name)
                        .and_then(|definition| definition.parent.as_ref())
                        .is_some_and(|parent| !bound.contains(parent))
                })
                .cloned()
                .collect();
            if orphans.is_empty() {
                break;
            }
            for orphan in orphans {
                bound.remove(&orphan);
            }
        }
        // What they require, transitively, and each one's parent.
        let mut queue: Vec<String> = bound.iter().cloned().collect();
        while let Some(name) = queue.pop() {
            let Some(definition) = selectable.iter().find(|definition| definition.name == name)
            else {
                continue;
            };
            for needed in definition.requires.iter().chain(&definition.parent) {
                let target = if known(needed) {
                    if choice.drops.contains(needed) {
                        return Err(NewgitError::Unsupported(format!(
                            "`{}` requires `{}`, so it cannot be dropped",
                            crate::tracker::tracker_path(&name),
                            crate::tracker::tracker_path(needed)
                        )));
                    }
                    Some(needed.clone())
                } else if let Some(members) = roles.get(needed.as_str()) {
                    if members.iter().any(|member| bound.contains(&member.name)) {
                        None
                    } else {
                        Some(self.fill_role(needed, members, choice, &defaults)?.ok_or_else(|| {
                            NewgitError::Unsupported(format!(
                                "`{name}` requires a `{needed}`, and none is chosen by default: \
                                 `--use` one of {}",
                                members
                                    .iter()
                                    .map(|member| format!("`{}`", member.name))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ))
                        })?)
                    }
                } else {
                    return Err(NewgitError::Unsupported(format!(
                        "`{name}` requires `{needed}`, which is neither a tracker nor a role"
                    )));
                };
                if let Some(target) = target
                    && bound.insert(target.clone())
                {
                    queue.push(target);
                }
            }
        }
        Ok(selectable
            .iter()
            .filter(|definition| !bound.contains(&definition.name))
            .map(|definition| definition.name.clone())
            .collect())
    }

    /// The tracker a role gets: the one asked for, else this person's
    /// default, else the highest priority that is not negative.
    fn fill_role(
        &self,
        role: &str,
        members: &[&TrackerDefinition],
        choice: &BindingChoice,
        defaults: &BTreeMap<String, String>,
    ) -> Result<Option<String>> {
        let asked: Vec<&&TrackerDefinition> = members
            .iter()
            .filter(|member| choice.uses.contains(&member.name))
            .collect();
        if asked.len() > 1 {
            return Err(NewgitError::Unsupported(format!(
                "{} all fill the role `{role}`; use one",
                asked
                    .iter()
                    .map(|member| format!("`{}`", member.name))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        if let Some(asked) = asked.first() {
            return Ok(Some(asked.name.clone()));
        }
        if let Some(default) = defaults.get(role)
            && members.iter().any(|member| &member.name == default)
            && !choice.drops.contains(default)
        {
            return Ok(Some(default.clone()));
        }
        let mut candidates: Vec<&&TrackerDefinition> = members
            .iter()
            .filter(|member| member.priority >= 0 && !choice.drops.contains(&member.name))
            .collect();
        candidates.sort_by(|left, right| {
            right
                .priority
                .cmp(&left.priority)
                .then_with(|| left.name.cmp(&right.name))
        });
        Ok(candidates.first().map(|member| member.name.clone()))
    }

    /// Whether `resource` binds in `branch`: not brought by any tracker, or
    /// brought by one the instance binds.
    fn resource_active(&self, branch: &BranchInstance, resource: &str) -> bool {
        let bringers: Vec<&TrackerDefinition> = self
            .selectable()
            .into_iter()
            .filter(|definition| definition.resources.iter().any(|name| name == resource))
            .collect();
        bringers.is_empty()
            || bringers
                .iter()
                .any(|definition| !branch.dropped.contains(&definition.name))
    }

    /// Stop binding `tracker` in `instance` (`newgit tracker drop`). A tracker
    /// in Git leaves the working tree (sparse checkout) but not the history;
    /// uncommitted work in it refuses the drop unless `uncommitted` says to
    /// stash it (`use` brings it back) or discard it (after a checkpoint, so
    /// it can be undone). The content of a tracker outside Git is captured first, then
    /// its files removed; `use` projects that content back.
    pub fn drop_tracker(
        &self,
        instance: &str,
        tracker: &str,
        uncommitted: Uncommitted,
    ) -> Result<BindingChange> {
        // Held through the rebuild too, which saves the record it loads;
        // the inner change takes the same lock again.
        let (_lock, _) = self.locked_branch(instance)?;
        let before = self.binding_before(instance)?;
        let rendered = self.render_before(instance)?;
        let mut change = self.drop_tracker_inner(instance, tracker, uncommitted)?;
        change.rebuilt = self.rebuild_for_binding(instance, &before)?;
        change.stale = self.settle_stale_render(instance, &rendered)?;
        Ok(change)
    }

    /// The drop itself, without the rebuild: `use` drops whatever filled the
    /// role it is taking, and rebuilds once for the binding it ends with.
    fn drop_tracker_inner(
        &self,
        instance: &str,
        tracker: &str,
        uncommitted: Uncommitted,
    ) -> Result<BindingChange> {
        let (_lock, mut branch) = self.locked_branch(instance)?;
        self.require_workspace(&branch)?;
        let mut change = BindingChange {
            tracker: tracker.to_owned(),
            ..BindingChange::default()
        };
        if [self.root.name.as_str(), crate::tracker::ACCESS_TRACKER].contains(&tracker) {
            return Err(NewgitError::Unsupported(format!(
                "`{tracker}` cannot be dropped: it holds {}",
                if tracker == self.root.name {
                    "everything no other tracker claims"
                } else {
                    "the project's definitions"
                }
            )));
        }
        if branch.dropped.contains(tracker) {
            change.already = true;
            return Ok(change);
        }
        // A child exists only in its parent, so it goes first.
        let children: Vec<String> = self
            .carved
            .iter()
            .filter(|child| child.parent.as_deref() == Some(tracker))
            .filter(|child| !branch.dropped.contains(&child.name))
            .map(|child| child.name.clone())
            .collect();
        for child in children {
            let dropped = self.drop_tracker_inner(instance, &child, uncommitted)?;
            change.parked.extend(dropped.parked);
            change.children.extend(dropped.children);
            change.children.push(child);
        }
        branch = self.store.find_branch(instance)?;
        // Nothing bound may be left without what it requires.
        let role = self
            .selectable()
            .into_iter()
            .find(|definition| definition.name == tracker)
            .and_then(|definition| definition.role.clone());
        let others_in_role = |role: &str| {
            self.selectable().into_iter().any(|definition| {
                definition.name != tracker
                    && definition.role.as_deref() == Some(role)
                    && !branch.dropped.contains(&definition.name)
            })
        };
        for definition in self.selectable() {
            if branch.dropped.contains(&definition.name) || definition.name == tracker {
                continue;
            }
            let needs = definition.requires.iter().any(|needed| {
                needed == tracker
                    || (role.as_deref() == Some(needed.as_str()) && !others_in_role(needed))
            });
            if needs {
                return Err(NewgitError::Unsupported(format!(
                    "`{name}` requires `{}`, so it cannot be dropped while `{name}` is bound",
                    crate::tracker::tracker_path(tracker),
                    name = crate::tracker::tracker_path(&definition.name)
                )));
            }
        }
        let workspace = branch.workspace_path.clone();
        if let Some(definition) = self
            .carved
            .iter()
            .find(|definition| definition.name == tracker)
        {
            let paths: Vec<&str> = definition.paths.iter().map(|path| path.as_str()).collect();
            let mut status_args = vec![
                "-C",
                workspace.as_str(),
                "status",
                "--porcelain",
                "--untracked-files=all",
                "--",
            ];
            status_args.extend(&paths);
            let dirty = !crate::source::run_git_env(&status_args, &[])?
                .trim()
                .is_empty();
            if dirty {
                match uncommitted {
                    Uncommitted::Refuse => {
                        return Err(NewgitError::Unsupported(format!(
                            "`{tracker}` has uncommitted changes in this workspace: commit them, \
                             or drop it with `--stash` (kept for when you use it again) or \
                             `--discard` (after a checkpoint, so `newgit undo` gets them back)"
                        )));
                    }
                    Uncommitted::Stash => {
                        let message = stash_message(tracker);
                        let mut args = vec![
                            "-C",
                            workspace.as_str(),
                            "stash",
                            "push",
                            "--include-untracked",
                            "-m",
                            message.as_str(),
                            "--",
                        ];
                        args.extend(&paths);
                        crate::source::run_git_env(&args, &[])?;
                        change.stashed = true;
                    }
                    Uncommitted::Discard => {
                        let checkpoint = self.checkpoint_branch(
                            &mut branch,
                            Some(&format!("before dropping `{tracker}`")),
                            CheckpointReason::Explicit,
                        )?;
                        change.checkpoint = Some(checkpoint.record.id);
                        let mut restore = vec!["-C", workspace.as_str(), "checkout", "HEAD", "--"];
                        restore.extend(&paths);
                        let _ = crate::source::run_git_env(&restore, &[]);
                        let mut clean = vec!["-C", workspace.as_str(), "clean", "-fdq", "--"];
                        clean.extend(&paths);
                        crate::source::run_git_env(&clean, &[])?;
                    }
                }
            }
            branch.dropped.insert(tracker.to_owned());
            self.apply_sparse(&branch)?;
        } else {
            let definition = self.definition(tracker)?.clone();
            // A tracker with no paths has nothing in the workspace: its
            // deposits are already in its lane, and a checkpoint covers them.
            if !definition.paths.is_empty() {
                let report = self.capture_tracker(instance, tracker)?;
                branch = self.store.find_branch(instance)?;
                change.captured = Some(report.rev);
                crate::tracker_repo::clear_owned_paths(&workspace, &definition)?;
            }
            branch.dropped.insert(tracker.to_owned());
        }
        // The resources it brought are taken down and parked with it: using
        // it again brings them back on the same ports.
        change.parked = self.park_unbrought(&mut branch)?;
        branch.updated_at = Utc::now();
        self.store.save_branch_record(&branch)?;
        Ok(change)
    }

    /// Bind `tracker` in `instance` again (`newgit tracker use`): a tracker
    /// in Git has its files come back into the working tree, with whatever a drop
    /// stashed; the last content of a tracker outside Git in this instance is
    /// projected back.
    pub fn use_tracker(&self, instance: &str, tracker: &str) -> Result<BindingChange> {
        // Held through the rebuild too, which saves the record it loads;
        // the inner change takes the same lock again.
        let (_lock, _) = self.locked_branch(instance)?;
        let before = self.binding_before(instance)?;
        let rendered = self.render_before(instance)?;
        let mut change = self.use_tracker_inner(instance, tracker, true)?;
        change.rebuilt = self.rebuild_for_binding(instance, &before)?;
        // A drop stopped what the tracker brings; using it again starts
        // them, after the rebuild, so they start on the binding they now
        // have. Only those: what this instance runs otherwise is left as
        // it is, stopped or not.
        if !change.started.is_empty() {
            let branch = self.store.find_branch(instance)?;
            let only: BTreeSet<&str> = change.started.iter().map(String::as_str).collect();
            change.autostarted = self.autostart(&branch, Some(&only));
        }
        // Last, so what the use started is not mistaken for something left
        // running on the old values.
        change.stale = self.settle_stale_render(instance, &rendered)?;
        Ok(change)
    }

    /// The use itself, without the rebuild: a tracker's `requires` are
    /// bound through here, so one `use` rebuilds once, for the binding it
    /// ends with, rather than once per tracker it brought.
    ///
    /// `outermost` binds the resources the change brings; a nested call for a
    /// requirement leaves that to the `use` that asked for it. A resource is
    /// prepared under the binding at the moment it binds, and with
    /// `requires = ["b", "c"]` the one `b` brings would otherwise be built
    /// while `c` is still dropped — and, being new to the instance, not
    /// rebuilt afterwards either.
    fn use_tracker_inner(
        &self,
        instance: &str,
        tracker: &str,
        outermost: bool,
    ) -> Result<BindingChange> {
        let (_lock, mut branch) = self.locked_branch(instance)?;
        self.require_workspace(&branch)?;
        let mut change = BindingChange {
            tracker: tracker.to_owned(),
            ..BindingChange::default()
        };
        let definition = if let Some(code) = self.carved.iter().find(|d| d.name == tracker) {
            code.clone()
        } else {
            self.definition(tracker)?.clone()
        };
        if !branch.dropped.contains(tracker) {
            change.already = true;
            return Ok(change);
        }
        // One tracker per role: another bound in it makes way.
        if let Some(role) = definition.role.clone() {
            let swapped: Vec<String> = self
                .selectable()
                .into_iter()
                .filter(|other| {
                    other.name != tracker
                        && other.role.as_deref() == Some(role.as_str())
                        && !branch.dropped.contains(&other.name)
                })
                .map(|other| other.name.clone())
                .collect();
            // The incoming tracker counts as bound while the others go, so a
            // tracker that requires this role is not left without it.
            branch.dropped.remove(tracker);
            self.store.save_branch_record(&branch)?;
            for other in swapped {
                match self.drop_tracker_inner(instance, &other, Uncommitted::Refuse) {
                    Ok(dropped) => change.parked.extend(dropped.parked),
                    Err(error) => {
                        let mut branch = self.store.find_branch(instance)?;
                        branch.dropped.insert(tracker.to_owned());
                        self.store.save_branch_record(&branch)?;
                        return Err(error);
                    }
                }
                change.replaced.push(other);
            }
            branch = self.store.find_branch(instance)?;
        }
        branch.dropped.remove(tracker);
        let workspace = branch.workspace_path.clone();
        if definition.git {
            self.apply_sparse(&branch)?;
            let listing = crate::source::run_git_env(
                &[
                    "-C",
                    workspace.as_str(),
                    "stash",
                    "list",
                    "--format=%gd%x09%s",
                ],
                &[],
            )
            .unwrap_or_default();
            let wanted = stash_message(tracker);
            if let Some(stash) = listing.lines().find_map(|line| {
                let (reference, subject) = line.split_once('\t')?;
                subject.ends_with(&wanted).then(|| reference.to_owned())
            }) {
                crate::source::run_git_env(
                    &["-C", workspace.as_str(), "stash", "pop", "-q", &stash],
                    &[],
                )?;
                change.restored_stash = true;
            }
        } else if let Some(rev) = branch
            .trackers
            .get(tracker)
            .and_then(|binding| binding.content_rev.clone())
        {
            change.files = self.lane(tracker).restore(&workspace, &definition, &rev)?;
        } else {
            // No content of its own here — never bound, dropped at spawn for
            // another in its role — so it comes in as a spawn would bind it:
            // from its main, recorded as the binding's rev. Before the
            // resources it brings bind, so their renders have a file to land
            // in. A main with nothing in it yet binds empty, as at spawn.
            // Anything already at its paths (written by hand while it was
            // unbound) is captured to its instance branch first, not lost.
            let outcome = self.bind_tracker(&mut branch, &definition, true)?;
            change.files = outcome.files;
            change.seeded = outcome.content_rev.is_some();
        }
        branch.updated_at = Utc::now();
        self.store.save_branch_record(&branch)?;

        // What it requires comes with it, and its parent, which holds it.
        for needed in definition.requires.iter().chain(&definition.parent) {
            let branch = self.store.find_branch(instance)?;
            let selectable = self.selectable();
            let target = if selectable.iter().any(|d| &d.name == needed) {
                Some(needed.clone())
            } else {
                let members: Vec<&TrackerDefinition> = selectable
                    .into_iter()
                    .filter(|d| d.role.as_deref() == Some(needed.as_str()))
                    .collect();
                if members.iter().any(|m| !branch.dropped.contains(&m.name)) {
                    None
                } else {
                    let defaults = crate::config::personal_role_defaults(&self.config.project.name);
                    self.fill_role(needed, &members, &BindingChoice::default(), &defaults)?
                }
            };
            if let Some(target) = target
                && branch.dropped.contains(&target)
            {
                self.use_tracker_inner(instance, &target, false)?;
                change.brought.push(target);
            }
        }
        // So do its children, as a spawn would bind them: a negative
        // priority still waits to be asked for.
        let children: Vec<String> = self
            .carved
            .iter()
            .filter(|child| child.parent.as_deref() == Some(tracker))
            .filter(|child| child.priority >= 0 && child.role.is_none())
            .map(|child| child.name.clone())
            .collect();
        for child in children {
            if self.store.find_branch(instance)?.dropped.contains(&child) {
                self.use_tracker_inner(instance, &child, false)?;
                change.brought.push(child);
            }
        }
        // And the resources it brings start, once everything it brings is
        // bound.
        if !outermost {
            return Ok(change);
        }
        let mut branch = self.store.find_branch(instance)?;
        let outcomes = self.bind_resources(&mut branch)?;
        self.store.save_branch_record(&branch)?;
        change.resumed = outcomes
            .iter()
            .filter(|outcome| outcome.resumed)
            .map(|outcome| {
                let ok = outcome.prepare.as_ref().is_some_and(|(ok, _)| *ok);
                (outcome.name.clone(), ok)
            })
            .collect();
        change.started = outcomes.into_iter().map(|outcome| outcome.name).collect();
        Ok(change)
    }

    /// What a `use` or `drop` starts from, for [`Self::rebuild_for_binding`]
    /// to compare against afterwards.
    fn binding_before(&self, instance: &str) -> Result<BindingBefore> {
        let branch = self.store.find_branch(instance)?;
        Ok(BindingBefore {
            dropped: branch.dropped.clone(),
            resources: branch.resources.keys().cloned().collect(),
        })
    }

    /// Rebuild every bound install whose tree the binding keys, after a
    /// `use` or `drop` moved the binding from `before`.
    ///
    /// The install store keys a tree on the part of the binding that can
    /// reach it ([`Self::install_binding`]): a shared lockfile lists every
    /// member, bound or not, and the install builds the ones it can see,
    /// found on disk or named by `{{bound.paths}}`. So when that part moves,
    /// the tree an instance holds is the tree of some other binding —
    /// whatever the lockfile says. Starting and stopping what the tracker
    /// *brings* does not reach it, because a shared install is brought by
    /// `root`, which is always bound.
    ///
    /// When that part has not moved, the install is left alone and not
    /// reported: binding a tracker outside Git, or one that owns no paths,
    /// cannot change what `npm ci` sees, and rebuilding for it was a full
    /// install for an identical tree (#248).
    ///
    /// This is the same job a spawn does for the same tree, so it goes the
    /// same way: filled from the store when another instance built this
    /// binding already, else the producing action runs and publishes what it
    /// built. Only a tree that is there is rebuilt: a resource whose install
    /// never ran holds nothing the binding made stale, and one the change
    /// itself just bound was prepared under the new binding.
    ///
    /// The binding has moved by the time this runs, so nothing here fails
    /// the command; each install says how it went. One that fails — its
    /// action exits non-zero, or newgit cannot run it at all — is left
    /// `failed`, as a failed `prepare` at spawn is, with
    /// `newgit action <resource>.prepare` as the retry. One whose dependency
    /// is not ready is not rebuilt: it is reported as blocked and left
    /// `pending` behind it, its tree still the old binding's. The record is
    /// saved after each, so what finished is kept whatever comes next.
    ///
    /// Processes are left running: rebuilding beneath a live dev server is
    /// what `newgit action deps.prepare` does too.
    fn rebuild_for_binding(
        &self,
        instance: &str,
        before: &BindingBefore,
    ) -> Result<Vec<RebuiltInstall>> {
        let mut branch = self.store.find_branch(instance)?;
        if branch.dropped == before.dropped {
            return Ok(Vec::new());
        }
        let mut rebuilt = Vec::new();
        for name in &self.graph.bind_order {
            if !branch.resources.contains_key(name) || !before.resources.contains(name) {
                continue;
            }
            let mut report = RebuiltInstall {
                name: name.clone(),
                ok: false,
                install: None,
                log: None,
                error: None,
                blocked_by: Vec::new(),
            };
            let definition = match self.resource_definition(name) {
                Ok(definition) => definition,
                Err(error) => {
                    report.error = Some(error.to_string());
                    rebuilt.push(report);
                    continue;
                }
            };
            if definition.identity_produces().is_empty()
                || !self.produced_present(&branch, definition)
                || self.install_binding(&before.dropped, definition)
                    == self.install_binding(&branch.dropped, definition)
            {
                continue;
            }
            let action_name = definition.producing_action();
            let Some(action) = definition.actions.get(action_name) else {
                continue;
            };
            report.blocked_by = self.blocked_dependencies(&branch, definition);
            let status = if !report.blocked_by.is_empty() {
                ResourceStatus::Pending
            } else {
                match self.rebuild_install(&mut branch, definition, action, action_name) {
                    Ok((ok, install, log)) => {
                        report.ok = ok;
                        report.install = install;
                        report.log = log;
                    }
                    Err(error) => report.error = Some(error.to_string()),
                }
                if report.ok {
                    ResourceStatus::Ready
                } else {
                    ResourceStatus::Failed
                }
            };
            if let Some(binding) = branch.resources.get_mut(name) {
                binding.status = status;
                // Its state is now what this rebuild made, whatever an
                // earlier restore failed to make.
                binding.restore_error = None;
            }
            branch.updated_at = Utc::now();
            self.store.save_branch_record(&branch)?;
            rebuilt.push(report);
        }
        Ok(rebuilt)
    }

    /// One install's rebuild for [`Self::rebuild_for_binding`]: filled from
    /// the store, else the producing action run and its tree stored. Whether
    /// it succeeded, what the store did, and the log if the action ran.
    fn rebuild_install(
        &self,
        branch: &mut BranchInstance,
        definition: &ResourceDefinition,
        action: &crate::resource::ActionSpec,
        action_name: &str,
    ) -> Result<(bool, Option<InstallReport>, Option<Utf8PathBuf>)> {
        let install_key = match self.install_key(branch, definition) {
            Some(Ok(key)) => Ok(key),
            Some(Err(report)) => Err(Some(report)),
            None => Err(None),
        };
        let filled = install_key
            .as_deref()
            .ok()
            .and_then(|key| self.refill_from_install_store(branch, definition, key));
        if let Some(InstallReport::Filled { key, method }) = filled {
            return Ok((true, Some(InstallReport::Filled { key, method }), None));
        }
        let log = self
            .store
            .action_log_path(&branch.slug, &format!("{}.{action_name}", definition.name));
        let (code, captured) =
            self.run_one_shot(branch, definition, action, action_name, &log, OneShot::Hook)?;
        Self::apply_captures(branch, &definition.name, captured.found);
        let ok = code == 0;
        let install = match (&install_key, filled) {
            (Ok(key), _) if ok => self.admit_to_install_store(branch, definition, key),
            (Ok(_), unavailable) => unavailable,
            (Err(report), _) => report.clone(),
        };
        Ok((ok, install, Some(log)))
    }

    /// The working tree follows the binding: the paths of every dropped tracker in
    /// Git left out (Git's sparse checkout), with any bound tracker nested
    /// inside one put back.
    ///
    /// The sparse checkout also decides the skip-worktree bit that keeps a
    /// rendered file out of `git status` and `git add -A`: `set` and
    /// `disable` work every file's bit out again from the patterns, and so
    /// do Git commands that update the working tree (`reset --hard`,
    /// `stash`, `checkout`). So the patterns leave the rendered files out
    /// too, after everything else, and `disable` is followed by marking them
    /// again. Git clears the bit of a marked file on disk that the patterns
    /// leave out whenever it reads the index, unless
    /// `sparse.expectFilesOutsideOfPatterns` says such files are expected.
    /// The marks go on before `set`, which deletes a file it newly leaves
    /// out if the file holds what the index does.
    fn apply_sparse(&self, branch: &BranchInstance) -> Result<()> {
        self.apply_sparse_to(branch, false)
    }

    /// [`Self::apply_sparse`]. `fresh`: the workspace was cloned with these
    /// patterns a moment ago, so setting the same ones again has nothing to
    /// do but read the whole index. Only a fresh one can skip it: elsewhere
    /// the set is also what puts a stray file back in line.
    fn apply_sparse_to(&self, branch: &BranchInstance, fresh: bool) -> Result<()> {
        let workspace = branch.workspace_path.as_str();
        let rendered = GitSource::workspace_indexed(
            &branch.workspace_path,
            &self.rendered_source_paths(branch),
        )?;
        let mut patterns = self.sparse_patterns(&branch.dropped);
        if patterns.is_empty() {
            crate::source::run_git_env(&["-C", workspace, "sparse-checkout", "disable"], &[])?;
            return GitSource::workspace_skip_worktree(&branch.workspace_path, &rendered);
        }
        crate::source::run_git_env(
            &[
                "-C",
                workspace,
                "config",
                "sparse.expectFilesOutsideOfPatterns",
                "true",
            ],
            &[],
        )?;
        GitSource::workspace_skip_worktree(&branch.workspace_path, &rendered)?;
        // Here rather than in `sparse_patterns`, which also keys installs
        // (`install_binding`): a rendered file stays on disk either way, so
        // what an install reads is the same.
        for path in &rendered {
            patterns.push(format!("!/{path}"));
        }
        let current =
            std::fs::read_to_string(branch.workspace_path.join(".git/info/sparse-checkout"))
                .unwrap_or_default();
        if fresh && current.lines().eq(patterns.iter().map(String::as_str)) {
            return Ok(());
        }
        let mut args = vec!["-C", workspace, "sparse-checkout", "set", "--no-cone"];
        args.extend(patterns.iter().map(String::as_str));
        crate::source::run_git_env(&args, &[])?;
        Ok(())
    }

    /// The sparse-checkout patterns for an instance that drops `dropped`:
    /// the paths of every dropped tracker in Git left out, with any bound tracker
    /// nested inside one put back. Empty when nothing is left out.
    fn sparse_patterns(&self, dropped_names: &BTreeSet<String>) -> Vec<String> {
        let (left_out, put_back) = self.sparse_paths(dropped_names);
        if left_out.is_empty() {
            return Vec::new();
        }
        let mut patterns = vec!["/*".to_owned()];
        for path in left_out {
            patterns.push(format!("!/{path}/"));
            patterns.push(format!("!/{path}"));
        }
        for path in put_back {
            patterns.push(format!("/{path}/"));
            patterns.push(format!("/{path}"));
        }
        patterns
    }

    /// The paths behind [`Self::sparse_patterns`]: what an instance that
    /// drops `dropped_names` leaves out of its working tree — every dropped
    /// tracker in Git's paths — and what it puts back inside them, the paths
    /// of any bound tracker nested there.
    fn sparse_paths(&self, dropped_names: &BTreeSet<String>) -> (Vec<&Utf8Path>, Vec<&Utf8Path>) {
        let dropped: Vec<&TrackerDefinition> = self
            .carved
            .iter()
            .filter(|definition| dropped_names.contains(&definition.name))
            .collect();
        let left_out = dropped
            .iter()
            .flat_map(|definition| &definition.paths)
            .map(Utf8PathBuf::as_path)
            .collect();
        let mut put_back = Vec::new();
        for definition in &self.carved {
            if dropped_names.contains(&definition.name) {
                continue;
            }
            for path in &definition.paths {
                let inside = dropped.iter().any(|outer| {
                    outer
                        .paths
                        .iter()
                        .any(|outer| path != outer && path.starts_with(outer))
                });
                if inside {
                    put_back.push(path.as_path());
                }
            }
        }
        (left_out, put_back)
    }

    pub fn capture_tracker(&self, instance: &str, tracker: &str) -> Result<CaptureReport> {
        let (_lock, mut branch) = self.locked_branch(instance)?;
        let definition = self.definition(tracker)?;
        self.require_workspace(&branch)?;

        // A lane is shared by every instance, so this instance's rendered
        // values must not enter it — but the file cannot simply be skipped
        // either, or a key added beside them would never reach the lane.
        // Reversing the substitution keeps the edits and drops the values.
        let mut reversed = self.unrender_for_capture(&branch, definition)?;
        if let Some(refusal) = reversed.refusal.take() {
            reversed.restore()?;
            return Err(refusal);
        }

        let previous = branch
            .trackers
            .get(&definition.name)
            .and_then(|binding| binding.content_rev.clone());
        let lane = self.lane(&definition.name);
        let seal = match self.seal_for(definition, Some(&branch)) {
            Ok(seal) => seal,
            Err(error) => {
                reversed.restore()?;
                return Err(error);
            }
        };
        let capture = lane.capture(
            &branch.workspace_path,
            definition,
            CaptureAt {
                parent: previous.as_deref(),
                branch: Branch::Instance(&branch.slug),
                message: &format!("{} in `{}`", definition.name, branch.name),
                seal: seal.as_ref(),
                private: definition.encrypted_to_audience(),
            },
        );
        reversed.restore()?;
        let capture = capture?;

        let changed = previous.as_deref() != Some(capture.rev.as_str());
        branch.trackers.insert(
            definition.name.clone(),
            TrackerBinding {
                definition_rev: definition.definition_rev.clone(),
                content_rev: Some(capture.rev.clone()),
            },
        );
        branch.updated_at = Utc::now();
        self.store.save_branch_record(&branch)?;

        Ok(CaptureReport {
            rev: capture.rev,
            files: capture.files,
            changed,
        })
    }

    /// Seed a lane from the store repo's working tree and make it the lane
    /// head.
    ///
    /// A lane starts empty and [`Self::capture_tracker`] reads from an instance
    /// workspace, so the first instance of an env-carrying tracker is
    /// guaranteed to come up without its files. In a project adopting newgit
    /// that content already exists in the store repo at the same relative
    /// paths, so read it from there rather than round-tripping it through an
    /// instance. Seeding sets the lane head directly: there is no binding
    /// record to promote from, and the point is that the next `spawn` works.
    pub fn seed_tracker_from_store(&self, tracker: &str) -> Result<SeedReport> {
        // `definition_or_load`, like `track_paths`: seeding usually follows
        // `tracker track` closely enough to beat a reopened manager.
        let definition = &self.definition_or_load(tracker)?;
        if definition.paths.is_empty() {
            return Err(NewgitError::TrackerHasNoPaths(definition.name.clone()));
        }

        let root = self.store.paths().project_root.clone();
        let (present, missing): (Vec<_>, Vec<_>) = definition
            .paths
            .iter()
            .cloned()
            .partition(|path| root.join(path).exists());
        if present.is_empty() {
            return Err(NewgitError::NothingToSeed {
                tracker: definition.name.clone(),
                paths: missing
                    .iter()
                    .map(|path| path.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            });
        }

        let lane = self.lane(&definition.name);
        let main = lane.main();
        let seal = self.seal_for(definition, None)?;
        let capture = lane.capture(
            &root,
            definition,
            CaptureAt {
                parent: main.as_deref(),
                branch: Branch::Main,
                message: &format!("{} seeded from the project", definition.name),
                seal: seal.as_ref(),
                private: definition.encrypted_to_audience(),
            },
        )?;
        let changed = capture.committed;

        Ok(SeedReport {
            rev: capture.rev,
            files: capture.files,
            changed,
            missing_paths: missing,
        })
    }

    pub fn checkout_tracker(
        &self,
        instance: &str,
        tracker: &str,
        rev: Option<&str>,
    ) -> Result<RestoreReport> {
        let (_lock, mut branch) = self.locked_branch(instance)?;
        let definition = self.definition(tracker)?;
        self.require_workspace(&branch)?;
        let lane = self.lane(&definition.name);

        let target_rev = match rev {
            Some(rev) => rev.to_owned(),
            None => branch
                .trackers
                .get(&definition.name)
                .and_then(|binding| binding.content_rev.clone())
                .ok_or_else(|| {
                    NewgitError::Unsupported(format!(
                        "tracker `{}` has no bound content for `{}`; pass --rev",
                        definition.name, branch.name
                    ))
                })?,
        };
        if !lane.has_rev(&target_rev) {
            return Err(NewgitError::NoSnapshot {
                tracker: definition.name.clone(),
                rev: target_rev,
            });
        }

        // Restoring never loses state: current content is captured first —
        // with renders reversed, so the safety rev is a lane rev like any
        // other rather than one instance's ports.
        let reversed = self.unrender_for_capture(&branch, definition)?;
        let bound = branch
            .trackers
            .get(&definition.name)
            .and_then(|binding| binding.content_rev.clone());
        let seal = match self.seal_for(definition, Some(&branch)) {
            Ok(seal) => seal,
            Err(error) => {
                reversed.restore()?;
                return Err(error);
            }
        };
        let safety = lane.capture(
            &branch.workspace_path,
            definition,
            CaptureAt {
                parent: bound.as_deref(),
                branch: Branch::Instance(&branch.slug),
                message: &format!(
                    "{} in `{}`, before checking out {target_rev}",
                    definition.name, branch.name
                ),
                seal: seal.as_ref(),
                private: definition.encrypted_to_audience(),
            },
        );
        reversed.restore()?;
        let safety = safety?;
        let safety_rev = (safety.rev != target_rev).then_some(safety.rev);

        let files = lane.restore(&branch.workspace_path, definition, &target_rev)?;

        branch.trackers.insert(
            definition.name.clone(),
            TrackerBinding {
                definition_rev: definition.definition_rev.clone(),
                content_rev: Some(target_rev.clone()),
            },
        );
        // The checked-out content is committed content; this instance's
        // values go back on top of it.
        let warnings = self.rerender_all(&mut branch);
        branch.updated_at = Utc::now();
        self.store.save_branch_record(&branch)?;

        Ok(RestoreReport {
            rev: target_rev,
            files,
            safety_rev,
            warnings,
        })
    }

    /// Pull a tracker's lane head into an existing instance.
    pub fn pull_tracker(&self, instance: &str, tracker: &str) -> Result<TrackerBindOutcome> {
        let (_lock, mut branch) = self.locked_branch(instance)?;
        let definition = self.definition(tracker)?;
        self.require_workspace(&branch)?;

        // The remote's `main` first, for a shared tracker: a clone, or a
        // machine that has not seen the latest merge, pulls what is there.
        self.bring_remote_main(definition, Acting::Workspace(&branch.workspace_path))?;
        if self.lane(&definition.name).main().is_none() {
            return Err(NewgitError::Unsupported(format!(
                "tracker `{}` has no merged content to pull",
                definition.name
            )));
        }

        let mut outcome = self.bind_tracker(&mut branch, definition, true)?;
        outcome.warnings = self.rerender_all(&mut branch);
        self.store.save_branch_record(&branch)?;
        Ok(outcome)
    }

    /// Take mine, on top of theirs: what `newgit tracker pull --keep-mine`
    /// does when a merge was refused because the remote's `main` moved on.
    /// This instance's files are captured, `main` (the remote's, for a
    /// shared tracker) is pulled, and the captured version is put back over it
    /// and captured again, on top of `main`, so `newgit tracker merge` is a
    /// fast forward of it. There is no content merge: "mine" is this
    /// instance's whole version of the tracker's files. Every file it has
    /// replaces `main`'s, and a file it deleted since the rev it started
    /// from (the newest rev its capture and `main` share) is deleted again,
    /// even where `main` changed it. Files only `main` added stay. When the
    /// two share no rev, deletions cannot be told apart from files `main`
    /// added, so every file only `main` has stays, and [`KeptMine::base`]
    /// is `None` to say so.
    pub fn pull_tracker_keep_mine(&self, instance: &str, tracker: &str) -> Result<KeptMine> {
        let mine = self.capture_tracker(instance, tracker)?.rev;
        let definition = self.definition(tracker)?;
        let name = definition.name.clone();
        let mine_kept = |error: NewgitError| {
            NewgitError::Unsupported(format!(
                "{error}. Your version of `{name}` is captured at {mine}: `newgit tracker \
                 checkout {name} --rev {mine}` puts it back in the workspace"
            ))
        };
        self.pull_tracker(instance, tracker).map_err(mine_kept)?;
        self.keep_mine_over_main(instance, definition, &mine)
            .map_err(mine_kept)
    }

    fn keep_mine_over_main(
        &self,
        instance: &str,
        definition: &TrackerDefinition,
        mine: &str,
    ) -> Result<KeptMine> {
        let lane = self.lane(&definition.name);
        let main = lane.main();
        let base = main.as_deref().and_then(|main| lane.merge_base(mine, main));
        let mut replaced = 0;
        let mut deleted = Vec::new();
        {
            let (_lock, mut branch) = self.locked_branch(instance)?;
            let dir = lane.checkout_dir(mine)?;
            let mut have = BTreeSet::new();
            for (relative, absolute) in crate::tracker::collect_all_files(&dir)? {
                if !definition.owns(&relative) {
                    continue;
                }
                have.insert(relative.to_string());
                let target = branch.workspace_path.join(&relative);
                let same = match (std::fs::read(&absolute), std::fs::read(&target)) {
                    (Ok(ours), Ok(theirs)) => ours == theirs,
                    _ => false,
                };
                if same {
                    continue;
                }
                if std::fs::symlink_metadata(&target).is_ok() {
                    std::fs::remove_file(&target)
                        .map_err(|source| NewgitError::io(&target, source))?;
                }
                crate::tracker_repo::copy_file(&absolute, &target)?;
                replaced += 1;
            }
            // What this instance deleted since the rev it started from is
            // part of its version: deleted again, whatever `main` did to it.
            if let Some(base) = &base {
                for relative in lane.files_at(base)? {
                    if have.contains(&relative) || !definition.owns(Utf8Path::new(&relative)) {
                        continue;
                    }
                    let target = branch.workspace_path.join(&relative);
                    if std::fs::symlink_metadata(&target).is_ok() {
                        std::fs::remove_file(&target)
                            .map_err(|source| NewgitError::io(&target, source))?;
                        deleted.push(relative);
                    }
                }
            }
            // Committed content again; this instance's values go back on
            // top, and the capture below takes them off.
            self.rerender_all(&mut branch);
            self.store.save_branch_record(&branch)?;
        }
        let rev = self.capture_tracker(instance, &definition.name)?.rev;
        Ok(KeptMine {
            mine: mine.to_owned(),
            main,
            base,
            rev,
            files: replaced,
            deleted,
        })
    }

    /// Promote this branch instance's bound tracker revision to the lane head.
    pub fn merge_tracker(&self, instance: &str, tracker: &str) -> Result<MergeTrackerOutcome> {
        let branch = self.store.find_branch(instance)?;
        let definition = self.definition(tracker)?;
        let rev = branch
            .trackers
            .get(&definition.name)
            .and_then(|binding| binding.content_rev.clone())
            .ok_or_else(|| {
                NewgitError::Unsupported(format!(
                    "tracker `{}` has no captured content for `{}`; run `newgit tracker capture {}` first",
                    definition.name, branch.name, definition.name
                ))
            })?;
        let lane = self.lane(&definition.name);
        if !lane.has_rev(&rev) {
            return Err(NewgitError::NoSnapshot {
                tracker: definition.name.clone(),
                rev,
            });
        }
        // A per-user `main` never leaves with the merge: it rides the next
        // checkpoint, which encrypts it first (#493). So a merge with no
        // network or no key still moves it here.
        let unavailable = if definition.audience == "user"
            && definition.encrypted_to_audience()
            && self.remote.is_some()
        {
            match self.audience_of(definition, Some(&branch), encryption::Fresh::Required) {
                Err(error) if !matches!(error, NewgitError::WrongIdentity { .. }) => Some(error),
                _ => None,
            }
        } else {
            None
        };
        let rev = if let Some(error) = unavailable {
            eprintln!(
                "warning: `{}`'s `main` is kept on this machine as it is for now, since it \
                 cannot be encrypted to its audience ({}); the next checkpoint that can \
                 encrypts it before sending it",
                definition.name,
                encryption::one_line(&error.to_string())
            );
            rev
        } else {
            // Encrypted to its audience: `main` is encrypted to who reads
            // it now, as the remote lists them, which may have changed
            // since the capture (#338).
            self.sealed_to_current(
                definition,
                &rev,
                Some(&branch),
                Branch::Instance(&branch.slug),
                &format!(
                    "{} in `{}`, encrypted to its audience",
                    definition.name, branch.name
                ),
            )?
        };
        // The remote first: a merge that did not reach it fails whole,
        // rather than leaving `main` moved on this machine only.
        let published =
            self.publish_main(definition, &rev, Acting::Workspace(&branch.workspace_path))?;
        lane.set_main(&rev)?;
        let (published, capped) = match published {
            Some((project, capped)) => (Some(project), capped),
            None => (None, None),
        };
        Ok(MergeTrackerOutcome {
            tracker: definition.name.clone(),
            rev,
            published,
            capped,
        })
    }

    pub fn create_tracker(&self, name: &str, audience: &str) -> Result<AddTrackerOutcome> {
        self.create_tracker_in_role(name, audience, None)
    }

    /// [`Self::create_tracker`], filling `role` when one is given.
    pub fn create_tracker_in_role(
        &self,
        name: &str,
        audience: &str,
        role: Option<&str>,
    ) -> Result<AddTrackerOutcome> {
        validate_name(name)?;
        if !crate::tracker::name_fits_id(name) {
            return Err(NewgitError::InvalidName(name.to_owned()));
        }
        self.refuse_root(name, "it always exists")?;
        let definition = TrackerDefinition::new(name, audience.to_owned(), Vec::new())?;
        let definition = match role {
            Some(role) => definition.with_role(role)?,
            None => definition,
        };
        let path = self.store.create_tracker_definition(&definition)?;
        Ok(AddTrackerOutcome {
            path,
            ignored_patterns: Vec::new(),
        })
    }

    /// A tracker outside Git whose history starts at `upstream`'s: a fork,
    /// so the members of a role share history and can merge with each other
    /// (docs/design/trackers.md, *Roles are forks*). It claims what
    /// `upstream` claims and fills its role, and its definition says `from`.
    /// Locally every tracker is in one store, so its `main` and a pin are
    /// two refs at `upstream`'s `main`: nothing is copied.
    ///
    /// Its audience defaults to `upstream`'s and may be narrower, never
    /// wider: refused, naming both.
    /// With no role on `upstream`, `role` is required and is written to
    /// `upstream` as well, so the two are alternatives.
    pub fn fork_tracker(
        &self,
        name: &str,
        upstream: &str,
        audience: Option<&str>,
        role: Option<&str>,
    ) -> Result<ForkTrackerOutcome> {
        validate_name(name)?;
        if !crate::tracker::name_fits_id(name) {
            return Err(NewgitError::InvalidName(name.to_owned()));
        }
        self.refuse_root(name, "it always exists")?;
        let path = self.store.paths().trackers.join(format!("{name}.toml"));
        if path.exists() || self.all_definitions().iter().any(|d| d.name == name) {
            return Err(NewgitError::AlreadyExists(path));
        }
        let from = match self
            .all_definitions()
            .into_iter()
            .find(|d| d.name == upstream)
        {
            Some(from) => from,
            None => return Err(NewgitError::UnknownTracker(upstream.to_owned())),
        };
        let shown = tracker_path(&from.name);
        if from.git {
            return Err(NewgitError::Unsupported(format!(
                "`{shown}` is a tracker in Git, and only a tracker outside Git can be forked yet: \
                 members of a role are alternatives, and every instance holds every tracker in \
                 Git, so two at one mount would both be in its view"
            )));
        }
        let audience = audience.unwrap_or(&from.audience).to_owned();
        if !crate::tracker::audience_within(&audience, &from.audience) {
            return Err(NewgitError::Unsupported(format!(
                "a fork can't be readable by anyone its upstream isn't: `{name}` would be \
                 `{audience}`, wider than `{shown}`'s `{}`, and its history would hold all of \
                 `{shown}`'s. Give it `--audience {}` or a narrower one",
                from.audience, from.audience
            )));
        }
        let role = match (role, from.role.as_deref()) {
            (Some(asked), Some(theirs)) if asked != theirs => {
                return Err(NewgitError::Unsupported(format!(
                    "`{shown}` fills role `{theirs}`, and a fork fills its upstream's role (it \
                     claims the same paths): `--role {theirs}`, or leave `--role` out"
                )));
            }
            (_, Some(theirs)) => theirs.to_owned(),
            (Some(asked), None) => asked.to_owned(),
            (None, None) => {
                return Err(NewgitError::Unsupported(format!(
                    "`{shown}` fills no role, and a fork claims the same paths as its upstream, \
                     which only members of one role may: name the role they both fill, \
                     `newgit tracker create {name} --from {shown} --role <role>`"
                )));
            }
        };
        let lane = self.lane(&from.name);
        if lane.main().is_none() {
            return Err(NewgitError::Unsupported(format!(
                "`{shown}` has no history yet (nothing merged to its `main`), so a fork would \
                 share nothing with it: capture and merge it first (`newgit tracker capture \
                 {shown}`, then `newgit tracker merge {shown}`)"
            )));
        }
        let fork = from.fork_as(name, audience, role.clone())?;
        let upstream_role_added = from.role.is_none();
        let upstream_updated = if upstream_role_added {
            Some(from.with_role(&role)?)
        } else {
            None
        };
        let mut all: Vec<TrackerDefinition> = self
            .all_definitions()
            .into_iter()
            .map(|existing| match &upstream_updated {
                Some(updated) if updated.name == existing.name => updated.clone(),
                _ => existing,
            })
            .collect();
        all.push(fork.clone());
        crate::tracker::resolve_ownership(&mut all)?;

        let path = self.store.create_tracker_definition(&fork)?;
        if let Some(updated) = &upstream_updated {
            self.store.save_tracker_definition(updated)?;
        }
        crate::tracker_repo::record_fork(&self.store.paths().tracker_store, name, &from.name)?;
        self.forks_changed();
        let forked = self.lane(name);
        let main = forked.fork_from(&lane)?.ok_or_else(|| {
            NewgitError::Unsupported(format!("`{shown}`'s `main` went away while forking it"))
        })?;
        Ok(ForkTrackerOutcome {
            path,
            upstream: from.name.clone(),
            audience: fork.audience.clone(),
            role,
            upstream_role_added,
            priority: fork.priority,
            main,
            commits: forked.main_commits(),
            paths: fork.paths.clone(),
        })
    }

    pub fn track_paths(&self, tracker: &str, paths: &[Utf8PathBuf]) -> Result<TrackPathsOutcome> {
        // As the definition spells them: Git reads the ignore line `/./.env`
        // as no file at all, so `./.env` has to become `/.env`.
        let paths: Vec<Utf8PathBuf> = paths.iter().map(|path| normalize_path(path)).collect();
        let definition = self.definition_or_load(tracker)?;
        let updated = definition.with_added_paths(&paths)?;
        let mut all = self.trackers.clone();
        all.push(self.root.clone());
        validate_ownership_with_replacement(&all, &updated)?;
        let path = self.store.save_tracker_definition(&updated)?;

        let mut patterns = Vec::new();
        for owned in &paths {
            if !self.source.is_ignored(owned.as_str())? {
                patterns.push(format!("/{owned}"));
            }
        }
        self.store.append_gitignore(tracker, &patterns)?;

        // If the content is already sitting in the store repo, seeding the lane
        // from it is the next thing you want; the caller says so.
        let root = &self.store.paths().project_root;
        let seedable = paths.iter().any(|owned| root.join(owned).exists());

        Ok(TrackPathsOutcome {
            path,
            added_paths: paths,
            ignored_patterns: patterns,
            seedable,
        })
    }

    /// The inverse of `tracker create` — undoes exactly what `tracker
    /// create`/`tracker track` did: the definition file, the store
    /// `.gitignore` block, and each live workspace's `.git/info/exclude`
    /// entries. The lane's captured revs in the lanes repo are
    /// left in place; see the caller for why that is safe to leave to
    /// `newgit cleanup`.
    pub fn remove_tracker(&self, name: &str) -> Result<RemoveTrackerOutcome> {
        self.refuse_root(name, "it cannot be removed")?;

        let definition = self
            .trackers
            .iter()
            .find(|t| t.name == name)
            .ok_or_else(|| {
                NewgitError::Unsupported(format!(
                    "no tracker named `{name}`; defined trackers: {}",
                    if self.trackers.is_empty() {
                        "none defined".to_owned()
                    } else {
                        self.trackers
                            .iter()
                            .map(|t| t.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    }
                ))
            })?;

        // Named by `from`, or recorded as having started at it: either way
        // its audience is a ceiling on theirs.
        let records = self.recorded_forks();
        let forks: Vec<String> = self
            .all_definitions()
            .iter()
            .filter(|other| {
                other.from.as_deref() == Some(name)
                    || records
                        .iter()
                        .any(|(fork, upstream)| fork == &other.name && upstream == name)
            })
            .map(|other| format!("`{}`", tracker_path(&other.name)))
            .collect();
        if !forks.is_empty() {
            return Err(NewgitError::Unsupported(format!(
                "{} {} a fork of `{name}`, whose audience is the ceiling on {}: remove {} first",
                forks.join(", "),
                if forks.len() == 1 { "is" } else { "are" },
                if forks.len() == 1 { "its" } else { "theirs" },
                if forks.len() == 1 { "it" } else { "them" },
            )));
        }

        let branches = self.store.load_branches()?;
        let bound: Vec<&str> = branches
            .iter()
            .filter(|branch| branch.trackers.contains_key(name))
            .map(|branch| branch.name.as_str())
            .collect();
        if !bound.is_empty() {
            return Err(NewgitError::Unsupported(format!(
                "tracker `{name}` is bound to {}; remove {} first with `newgit remove <instance>`",
                bound.join(", "),
                if bound.len() == 1 { "it" } else { "them" }
            )));
        }

        // Reverse `tracker track` in every live workspace, not just the ones
        // currently bound to this tracker: a tracker created after a
        // workspace was spawned never reached that workspace's
        // `.git/info/exclude`, so this is a no-op there, but it is the
        // mechanical inverse of what `spawn` writes rather than a guess at
        // which workspaces need it.
        let mut workspaces_cleared = Vec::new();
        for branch in &branches {
            if branch.workspace_path.is_dir()
                && unexclude_tracker_paths(&branch.workspace_path, &definition.paths)?
            {
                workspaces_cleared.push(branch.name.clone());
            }
        }
        let gitignore_removed = self.store.remove_gitignore_block(name)?;

        let path = self.store.delete_tracker_definition(name)?;
        crate::tracker_repo::forget_fork(&self.store.paths().tracker_store, name)?;
        self.forks_changed();
        Ok(RemoveTrackerOutcome {
            path,
            gitignore_removed,
            workspaces_cleared,
        })
    }

    /// How far `branch`'s recorded base has moved, read fresh from the
    /// store repo's own refs — never cached, so the answer is exactly as
    /// current as the store's last fetch of upstream. `None` when the
    /// instance has no recorded base (its source branch already existed at
    /// spawn time) or the base branch has since been deleted in the store —
    /// in either case there is nothing left to compare against, so `status`
    /// says nothing rather than guess.
    fn base_report(&self, branch: &BranchInstance) -> Option<BaseReport> {
        let base_ref = branch.base_ref.as_ref()?;
        let base_rev = branch.base_rev.as_ref()?;
        let current_tip = self.source.ref_rev(&format!("refs/heads/{base_ref}"))?;
        let ahead = self
            .source
            .commit_count(&format!("{base_rev}..{current_tip}"))
            .ok()?;
        Some(BaseReport {
            base_ref: base_ref.clone(),
            ahead,
        })
    }

    pub fn statuses(&self) -> Result<Vec<InstanceReport>> {
        self.statuses_of(None)
    }

    /// [`Self::statuses`] of the instance named `name` (by name or slug)
    /// alone, when given: only its `[ready]` checks run, not every
    /// instance's (#276).
    pub fn statuses_of(&self, name: Option<&str>) -> Result<Vec<InstanceReport>> {
        let lane_heads: Vec<(String, Option<String>)> = self
            .trackers
            .iter()
            .map(|definition| (definition.name.clone(), self.lane(&definition.name).main()))
            .collect();

        // Each instance is a handful of `git` spawns and file reads, all
        // independent of every other instance's: done side by side, a project
        // with a hundred instances answers in the time of a few.
        use rayon::prelude::*;
        let mut branches = self.store.load_branches()?;
        if let Some(name) = name {
            branches.retain(|branch| branch.name == name || branch.slug == name);
        }
        branches
            .into_par_iter()
            .map(|branch| {
                let workspace_exists = branch.workspace_path.is_dir() && branch.evicted.is_none();
                let live_rev = workspace_exists
                    .then(|| GitSource::workspace_short_head(&branch.workspace_path).ok())
                    .flatten();
                let off_branch = workspace_exists
                    .then(|| GitSource::workspace_branch(&branch.workspace_path).ok())
                    .flatten()
                    .and_then(|head| OffBranch::of(head.as_deref(), &branch.source_ref));
                // What the record binds, not every tracker defined: of a
                // role's alternatives only the one bound shows.
                let trackers = self
                    .trackers
                    .iter()
                    .filter(|definition| !branch.dropped.contains(&definition.name))
                    .map(|definition| {
                        let content_rev = branch
                            .trackers
                            .get(&definition.name)
                            .and_then(|binding| binding.content_rev.clone());
                        let head = lane_heads
                            .iter()
                            .find(|(name, _)| name == &definition.name)
                            .and_then(|(_, head)| head.clone());
                        // Re-encrypted to another set of recipients is still
                        // the same content; not knowing (no key) is not.
                        let same_content = match (&content_rev, &head) {
                            (Some(bound), Some(head)) if bound != head => self
                                .lane(&definition.name)
                                .same_content(bound, head)
                                .unwrap_or(false),
                            _ => false,
                        };
                        TrackerReport {
                            name: definition.name.clone(),
                            content_rev,
                            lane_head: head,
                            same_content,
                        }
                    })
                    .collect();
                let supervisor = self.supervisor(&branch);
                let resources = self
                    .resources
                    .iter()
                    .map(|definition| {
                        let state = match branch.resources.get(&definition.name) {
                            None => "—".to_owned(),
                            Some(binding) => {
                                let process = supervisor.state(&definition.name);
                                if let ProcessState::Running(_) = process {
                                    // Something newgit started is alive right now:
                                    // the one signal worth trusting over anything
                                    // in the record.
                                    "running".to_owned()
                                } else if process == ProcessState::Stopped {
                                    // newgit stopped it. Which of possibly
                                    // several `long_running` actions it was is
                                    // not something the supervisor records (it
                                    // tracks one process per resource, not per
                                    // action).
                                    "stopped".to_owned()
                                } else if let ProcessState::Died(death) = process {
                                    // It ended without newgit asking: shown
                                    // apart from a stop, with how (#261).
                                    death.label()
                                } else if binding.status == ResourceStatus::Failed {
                                    // Its own failure (export, render or
                                    // prepare) comes first, as it does in
                                    // `spawn` and `spawn --json`: repairing a
                                    // dependency would not fix it.
                                    "failed".to_owned()
                                } else {
                                    let blocked_by = self.blocked_dependencies(&branch, definition);
                                    if !blocked_by.is_empty() {
                                        format!("blocked({})", blocked_by.join(","))
                                    } else if binding.status == ResourceStatus::Pending {
                                        "pending".to_owned()
                                    } else if definition.autostart_action().is_some() {
                                        // Ready, and what spawn starts for it
                                        // never started (#54): not `ready`.
                                        "not started".to_owned()
                                    } else {
                                        "ready".to_owned()
                                    }
                                }
                            }
                        };
                        ResourceReport {
                            name: definition.name.clone(),
                            state,
                        }
                    })
                    .collect();
                let base = self.base_report(&branch);
                let readiness = self.readiness(&branch);
                Ok(InstanceReport {
                    branch,
                    workspace_exists,
                    live_rev,
                    off_branch,
                    trackers,
                    resources,
                    base,
                    readiness,
                })
            })
            .collect()
    }

    /// Deletes the workspace (plain `rm -rf`; clones have no registration)
    /// and archives the binding record. The source branch in the store is
    /// kept — removal disposes of the workspace, not the history.
    ///
    /// Resource cleanup hooks run first, dependents before dependencies and
    /// while the workspace still exists. Without that, a resource newgit
    /// does not own — a cloud preview, a database — would outlive every
    /// trace of the instance that asked for it.
    /// Deliberately not gated on [`Self::require_resolvable_graph`]: teardown
    /// must stay reachable from a broken graph, and cleanup hooks run for every
    /// bound resource regardless of how they are ordered relative to each other.
    /// The one graph problem it refuses is a name declared twice that reaches
    /// this instance's environment with two values, which a hook could act
    /// on either of — see `run_cleanup_hooks`.
    ///
    /// Checkpoints outlive removal by default — they pin the lane revs their
    /// undo would need, and the instance may be re-created. `checkpoints =
    /// Purge` says that undo will never be wanted, and drops them so the next
    /// `cleanup` can reclaim what they held.
    ///
    /// The source branch goes too when it holds nothing unique (see
    /// [`SourceBranchPolicy::Auto`]); the decision is made before anything
    /// is torn down, so a `Delete` that cannot be honoured refuses the whole
    /// removal rather than half of it.
    pub fn remove(
        &self,
        name: &str,
        cwd: &Utf8Path,
        checkpoints: ArchivedCheckpoints,
        source_branch: SourceBranchPolicy,
    ) -> Result<RemoveOutcome> {
        self.remove_forced(name, cwd, checkpoints, source_branch, false)
    }

    /// [`Self::remove`]; `force` also deletes what was written at an
    /// evicted instance's workspace path since, which no checkpoint holds
    /// and which `remove` otherwise refuses to delete, and removes the
    /// instance when the checkpoint taken first fails.
    pub fn remove_forced(
        &self,
        name: &str,
        cwd: &Utf8Path,
        checkpoints: ArchivedCheckpoints,
        source_branch: SourceBranchPolicy,
        force: bool,
    ) -> Result<RemoveOutcome> {
        let (_lock, mut branch) = self.locked_branch(name)?;

        if cwd.starts_with(&branch.workspace_path) {
            return Err(NewgitError::Unsupported(format!(
                "the current directory is inside the workspace of `{}`; step out of it before \
                 removing",
                branch.name
            )));
        }
        // What an earlier eviction or remove moved aside and could not
        // delete, its caches put away first: before anything is stopped or
        // changed, so the error it gives ("Nothing was changed") is true.
        let mut caches = self.clear_trash(&branch)?;
        // An evicted instance's workspace path holds only its marker, unless
        // something was written there after a restore failed or was cut
        // short; no checkpoint holds that.
        if branch.evicted.is_some()
            && branch.workspace_path.exists()
            && !crate::materializer::is_evicted_stub(&branch.workspace_path)
            && !force
        {
            let mut held: Vec<String> = std::fs::read_dir(&branch.workspace_path)
                .map(|entries| {
                    entries
                        .flatten()
                        .map(|entry| entry.file_name().to_string_lossy().into_owned())
                        .filter(|name| name != ".newgit")
                        .collect()
                })
                .unwrap_or_default();
            held.sort();
            return Err(NewgitError::Unsupported(format!(
                "not removing `{}`: it is evicted, and {} holds more than its marker ({}), \
                 written since and in no checkpoint, which `remove` would delete. Move what you \
                 want to keep out of it, or `newgit remove {} --force` deletes it",
                branch.name,
                branch.workspace_path,
                if held.is_empty() {
                    "under `.newgit/`".to_owned()
                } else {
                    held.iter()
                        .take(8)
                        .map(|name| format!("`{name}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                },
                branch.name
            )));
        }
        // Whatever would make the cleanup hooks refuse refuses here, before
        // anything is stopped or deleted: a dry run checks each hook and runs
        // none.
        self.run_cleanup_hooks(&branch, true, &BTreeMap::new())?;

        // Before anything is stopped: a checkpoint of everything a
        // checkpoint holds, with what is running still running, so that
        // removing never deletes work no checkpoint holds. It takes the
        // workspace's commits into the store, so the branch decision below
        // sees them.
        let keeping = checkpoints == ArchivedCheckpoints::Keep;
        let keep = self.checkpoint_before_remove(&mut branch, keeping, force)?;

        let policy = source_branch;
        let (mut source_branch, via_outbox) = self.decide_source_branch(&branch, policy)?;
        let unsaved_workspace_head = self.unsaved_workspace_head(&branch);

        // Stop anything still running before the workspace disappears.
        let supervisor = self.supervisor(&branch);
        for definition in self.running_resources(&branch) {
            supervisor.stop(&definition.name, &definition.stop_signal())?;
        }
        // And one whose definition was deleted by hand: nothing else will
        // ever stop it, and it holds its ports after the record is gone.
        for orphan in self.stop_undefined(&branch) {
            if let Some(error) = orphan.error {
                return Err(NewgitError::Unsupported(format!(
                    "`{}`'s process, whose definition is gone, did not stop: {error}",
                    orphan.name
                )));
            }
        }

        // Never the cleanup of a resource the checkpoint could not capture:
        // its state is in no checkpoint, and its `[cleanup]` (a `dropdb`)
        // would delete it. It stays where it is, and the outcome says so.
        let hooks = self.run_cleanup_hooks(&branch, false, &keep.uncaptured)?;
        let left = left_state(&hooks, &keep.uncaptured);

        let state_dir = self.store.instance_state_dir(&branch.slug);
        if state_dir.exists() {
            std::fs::remove_dir_all(&state_dir)
                .map_err(|source| NewgitError::io(state_dir, source))?;
        }

        // Off the remote first, while the record still says where it is: this
        // deletes the fork and revokes the workspace's token and the Git
        // passwords it holds.
        let remote_warning = match (&self.remote, &branch.remote) {
            // Only on the remote it is registered on: one bound to another
            // remote (a move that did not reach it) is not this remote's to
            // remove, whatever instance of that name is there.
            (Some(link), Some(binding)) if link.holds(binding) => link
                .connect(Acting::Login)
                .and_then(|remote| remote.remove_instance(&binding.project, &branch.slug))
                .err()
                .map(|error| error.to_string()),
            _ => None,
        };

        // Moved aside first, as an eviction does: whether a cache is the
        // project's last copy is decided once this workspace no longer holds
        // it, so a remove beside it does not count on this one's.
        let trash = self.evict_trash(&branch);
        if std::fs::symlink_metadata(&branch.workspace_path).is_ok() {
            std::fs::rename(&branch.workspace_path, &trash)
                .map_err(|source| NewgitError::io(&branch.workspace_path, source))?;
            caches.extend(self.put_away_caches(&trash, &keep.caches));
        }
        self.materializer().remove(&branch)?;
        // What an eviction kept of its Git, and a workspace it left half
        // deleted.
        crate::evict::clear_saved(self.source.root(), &branch.slug)?;
        if std::fs::symlink_metadata(&trash).is_ok() {
            crate::evict::delete_tree(&trash).map_err(|source| NewgitError::io(trash, source))?;
        }
        // Saved copies are the user's work, in no checkpoint: kept, and
        // named, since the record that listed them is archived.
        let saved_copies: Vec<Utf8PathBuf> = branch
            .saved_copies
            .iter()
            .filter(|copy| std::fs::symlink_metadata(copy).is_ok())
            .cloned()
            .collect();
        // Its branches go with it; pins keep whatever its archived
        // checkpoints still name.
        for definition in &self.trackers {
            self.lane(&definition.name).drop_instance(&branch.slug)?;
        }
        for definition in self.carved_definitions() {
            self.lane(&definition.name).drop_instance(&branch.slug)?;
            let _ = self.source.delete_ref(&local_tracker_ref(
                &definition.name,
                &format!("instances/{}", branch.slug),
            ));
        }
        // And newgit's record of what it last pushed of its branch to each
        // export target: an instance spawned again under the name is another
        // instance, and may not replace what this one left there.
        let pushed = format!("pushed-branches/{}", branch.slug);
        for name in self.source.refs_under(EXPORTS_REFS)? {
            let ours = name
                .strip_prefix(EXPORTS_REFS)
                .and_then(|rest| rest.split_once('/'))
                .is_some_and(|(_, rest)| rest == pushed);
            if ours {
                let _ = self.source.delete_ref(&name);
            }
        }
        // And where its forks were: the remote deleted them above (#500).
        let forks = forks_dir(&self.store.paths().project_root, &branch.slug);
        if forks.exists() {
            let _ = std::fs::remove_dir_all(&forks);
        }
        if let Some(id) = &keep.checkpoint {
            branch.removed_to = Some(id.clone());
            branch.updated_at = Utc::now();
            self.store.save_branch_record(&branch)?;
        }
        let archived_record = self.store.archive_branch_record(&branch)?;
        // Either way, count what the instance leaves behind: checkpoints kept
        // for an unreachable instance are disk nobody will reclaim by accident.
        let found = self.purge_checkpoints(&branch.slug, Some(&branch.id), keeping)?;
        let (purged_checkpoints, kept_checkpoints) = match (keeping, found) {
            (true, found) => (None, found.map_or(0, |plan| plan.checkpoints)),
            (false, purged) => (purged, 0),
        };
        // And the plaintext this machine kept of what it decrypted for it
        // (#338): only what a live instance or `main` holds stays cached.
        // Its archived checkpoints still decrypt, with a key, if restored.
        crate::tracker_repo::prune_plain_cache(&self.store.paths().tracker_store)?;

        // Last, so an error anywhere above leaves the branch untouched. By
        // now the record is archived and the removal has happened, so
        // nothing below may fail it: every way the deletion can go wrong
        // becomes a kept branch with the reason, never an error.
        if let SourceBranchOutcome::Deleted { tip, .. } = &source_branch {
            let tip = tip.clone();
            source_branch = self.delete_source_branch(&branch, policy, tip, via_outbox);
        }

        Ok(RemoveOutcome {
            branch,
            archived_record,
            hooks,
            purged_checkpoints,
            kept_checkpoints,
            checkpoint: keep.checkpoint,
            disposed: keep.disposed,
            caches,
            lost: keep.lost,
            left,
            warnings: keep.warnings,
            remote_warning,
            source_branch,
            unsaved_workspace_head,
            saved_copies,
        })
    }

    /// Carry out a decided deletion. Cleanup hooks ran between the decision
    /// and here, and may have taken long enough for the ref that held the
    /// tip to move or go — two parallel removals of branches sharing a tip
    /// would otherwise each count the other and both delete. So `Auto`
    /// asks again, and keeps the branch if the answer changed.
    fn delete_source_branch(
        &self,
        branch: &BranchInstance,
        policy: SourceBranchPolicy,
        tip: String,
        via_outbox: bool,
    ) -> SourceBranchOutcome {
        let own = format!("refs/heads/{}", branch.source_ref);
        let mut found_on = None;
        if policy == SourceBranchPolicy::Auto {
            // Re-read the outbox only if the decision came from a fresh
            // read of it; otherwise it may be as old as the last push.
            let outbox = if via_outbox {
                OutboxRead::AsIs
            } else {
                OutboxRead::Skip
            };
            match self.ref_holding(&tip, &own, outbox) {
                Ok(Holding {
                    found_on: Some(name),
                    ..
                }) => found_on = Some(name),
                _ => return SourceBranchOutcome::Kept(KeptBranch::Unique { tip }),
            }
        } else if let Ok(holding) = self.ref_holding(&tip, &own, OutboxRead::Skip) {
            found_on = holding.found_on;
        }

        if self.source.delete_branch(&branch.source_ref, &tip).is_err() {
            return SourceBranchOutcome::Kept(KeptBranch::Moved {
                expected: tip,
                now: self.source.ref_rev(&own),
            });
        }
        let pinned_by_checkpoint = crate::source::refs_containing_in(
            self.source.root(),
            &tip,
            &["refs/newgit/checkpoints"],
        )
        .is_ok_and(|refs| !refs.is_empty());
        SourceBranchOutcome::Deleted {
            tip,
            found_on,
            pinned_by_checkpoint,
        }
    }

    /// The workspace's HEAD, when no ref in the store contains it — work
    /// since the last checkpoint that removing the workspace destroys.
    fn unsaved_workspace_head(&self, branch: &BranchInstance) -> Option<String> {
        if !branch.workspace_path.is_dir() {
            return None;
        }
        let head = GitSource::workspace_head(&branch.workspace_path).ok()?;
        // An object the store never received is an error here, which is
        // the same answer as "no ref contains it".
        let saved = crate::source::refs_containing_in(self.source.root(), &head, &["refs"])
            .is_ok_and(|refs| !refs.is_empty());
        (!saved).then_some(head)
    }

    /// Decide what `remove` does with the source branch, without doing it.
    ///
    /// "Nothing unique" means the tip is in the history of some other
    /// branch, tag, or remote-tracking ref in the store, or of a branch the
    /// publish remote has right now — read by refreshing the outbox, since
    /// that is where a workspace's pushes land and the store's own
    /// `refs/remotes` never hears about them. newgit's checkpoint refs do
    /// not count: they are undo history, not a place a person would look
    /// for their work.
    ///
    /// Also returns whether the answer came from the outbox, so the
    /// re-check before deleting knows whether it may read it again.
    fn decide_source_branch(
        &self,
        branch: &BranchInstance,
        policy: SourceBranchPolicy,
    ) -> Result<(SourceBranchOutcome, bool)> {
        let own = format!("refs/heads/{}", branch.source_ref);
        let Some(tip) = self.source.ref_rev(&own) else {
            return Ok((SourceBranchOutcome::Missing, false));
        };
        if policy == SourceBranchPolicy::Keep {
            return Ok((SourceBranchOutcome::Kept(KeptBranch::Asked), false));
        }
        if let Some(path) = self.source.checked_out_at(&branch.source_ref)? {
            if policy == SourceBranchPolicy::Delete {
                return Err(NewgitError::Unsupported(format!(
                    "cannot delete source branch `{}`: it is checked out in the store at {path}. \
                     Switch that checkout to another branch first, or remove with \
                     `--keep-branch`",
                    branch.source_ref
                )));
            }
            return Ok((
                SourceBranchOutcome::Kept(KeptBranch::CheckedOut(path)),
                false,
            ));
        }
        if policy == SourceBranchPolicy::Auto && !branch.created_source_branch {
            return Ok((SourceBranchOutcome::Kept(KeptBranch::Adopted), false));
        }
        if policy == SourceBranchPolicy::Delete {
            // Deleting regardless: where else the tip lives is reported
            // after the fact, from local refs, with no network.
            return Ok((
                SourceBranchOutcome::Deleted {
                    tip,
                    found_on: None,
                    pinned_by_checkpoint: false,
                },
                false,
            ));
        }

        let holding = self.ref_holding(&tip, &own, OutboxRead::Refresh)?;
        let outcome = match (holding.found_on, holding.remote_error) {
            (Some(found_on), _) => SourceBranchOutcome::Deleted {
                tip,
                found_on: Some(found_on),
                pinned_by_checkpoint: false,
            },
            (None, Some(error)) => {
                SourceBranchOutcome::Kept(KeptBranch::RemoteUnconfirmed { tip, error })
            }
            (None, None) => SourceBranchOutcome::Kept(KeptBranch::Unique { tip }),
        };
        Ok((outcome, holding.via_outbox))
    }

    /// One ref other than `own` whose history contains `tip`, named for a
    /// reader: local branches first, then remote-tracking refs, then tags,
    /// then the publish remote itself. The remote is asked only when no
    /// local ref answers, since asking costs a fetch.
    fn ref_holding(&self, tip: &str, own: &str, outbox: OutboxRead) -> Result<Holding> {
        let mut store = self.source.refs_containing(tip)?;
        store.retain(|name| name != own);
        let named = |prefix: &str| {
            store
                .iter()
                .find_map(|name| name.strip_prefix(prefix))
                .map(ToOwned::to_owned)
        };
        let local = named("refs/heads/")
            .map(|name| format!("`{name}`"))
            .or_else(|| named("refs/remotes/").map(|name| format!("`{name}`")))
            .or_else(|| named("refs/tags/").map(|name| format!("tag `{name}`")));
        if local.is_some() {
            return Ok(Holding {
                found_on: local,
                via_outbox: false,
                remote_error: None,
            });
        }

        // The outbox mirrors the publish remote only as of its last sync,
        // and a branch can vanish from the remote after it — a PR closed
        // unmerged, a force-push. Counting a stale mirror would delete the
        // only copy, so it is refreshed first, and a refresh that fails
        // means the remote is not counted at all.
        let outbox_dir = self.outbox();
        let mut remote_error = None;
        let readable = match outbox {
            OutboxRead::Skip => false,
            OutboxRead::AsIs => outbox_dir.join("HEAD").is_file(),
            OutboxRead::Refresh => match self.publish_url()? {
                None => false,
                Some(url) => match self
                    .source
                    .ensure_outbox(&outbox_dir)
                    .and_then(|()| GitSource::sync_outbox(&outbox_dir, &url, None))
                {
                    Ok(()) => true,
                    Err(error) => {
                        // Git's own reason, not the whole fetch command line.
                        let text = error.to_string();
                        let reason = text
                            .split_once("fatal: ")
                            .map_or(text.as_str(), |(_, reason)| reason);
                        remote_error = Some(reason.lines().next().unwrap_or("").trim().to_owned());
                        false
                    }
                },
            },
        };
        // The outbox borrows the store's objects, so `tip` resolves there;
        // a read that fails anyway only means one fewer place to find it.
        let pushed = if readable {
            crate::source::refs_containing_in(&outbox_dir, tip, &["refs/heads"])
                .unwrap_or_default()
                .iter()
                .find_map(|name| name.strip_prefix("refs/heads/"))
                .map(|name| format!("`{PUBLISH_REMOTE}/{name}`"))
        } else {
            None
        };
        Ok(Holding {
            via_outbox: pushed.is_some(),
            found_on: pushed,
            remote_error,
        })
    }

    /// Drop a name's checkpoint log and the store refs it held: all of it
    /// (`cleanup --purge-archived`, for a name no live instance has), or
    /// with `instance`, only the checkpoints that instance took
    /// ([`CheckpointRecord::instance`]) — `remove --purge`, which must not
    /// reach the checkpoints of an earlier instance spawned under the same
    /// name. Even then, never one another archived record names
    /// (`removed_to`, `evicted`): that is where an earlier instance's work
    /// was kept.
    ///
    /// This is the only operation that can break an undo, so nothing calls it
    /// implicitly: a checkpoint is what `newgit undo` restores, and the lane
    /// revs it names are pinned for exactly that reason. Once the binding
    /// record is archived the undo is unreachable anyway — but "unreachable"
    /// is still the user's call to make, not a garbage collector's.
    ///
    /// Returns `None` when there are no checkpoints to purge.
    fn purge_checkpoints(
        &self,
        slug: &str,
        instance: Option<&str>,
        dry_run: bool,
    ) -> Result<Option<PurgedCheckpoints>> {
        let dir = self.store.checkpoint_dir(slug);
        if !dir.is_dir() {
            return Ok(None);
        }
        let log = CheckpointLog::new(dir.clone(), slug);
        let Some(instance) = instance else {
            let checkpoints = log.list()?.len();
            let refs = self
                .source
                .refs_under(&format!("refs/newgit/checkpoints/{slug}"))?;
            if !dry_run {
                for name in &refs {
                    self.source.delete_ref(name)?;
                }
                std::fs::remove_dir_all(&dir).map_err(|source| NewgitError::io(&dir, source))?;
            }
            return Ok(Some(PurgedCheckpoints {
                slug: slug.to_owned(),
                checkpoints,
                source_refs: refs.len(),
                dir,
            }));
        };
        // What other instances' archived records name. One that cannot be
        // read could name anything, so nothing of this name is purged.
        let mut named = BTreeSet::new();
        for (archived_slug, record) in self.store.archived_branches()? {
            match record {
                Ok(record) if record.slug == slug && record.id != instance => {
                    named.extend(record.removed_to);
                    named.extend(record.evicted);
                }
                Ok(_) => {}
                Err(_) if archived_slug == slug => return Ok(None),
                Err(_) => {}
            }
        }
        let records = log.list()?;
        let ours: Vec<&CheckpointRecord> = records
            .iter()
            .filter(|record| record.instance.as_deref() == Some(instance))
            .filter(|record| !named.contains(&record.id))
            .collect();
        if ours.is_empty() {
            return Ok(None);
        }
        let mut source_refs = 0;
        for record in &ours {
            let held = self.source.ref_rev(&record.source.store_ref).is_some();
            if held {
                source_refs += 1;
            }
            if !dry_run {
                if held {
                    self.source.delete_ref(&record.source.store_ref)?;
                }
                log.delete(&record.id)?;
            }
        }
        if !dry_run && ours.len() == records.len() {
            // Nothing of the name's history left: the log goes too, as the
            // whole-name purge does.
            std::fs::remove_dir_all(&dir).map_err(|source| NewgitError::io(&dir, source))?;
        }
        Ok(Some(PurgedCheckpoints {
            slug: slug.to_owned(),
            checkpoints: ours.len(),
            source_refs,
            dir,
        }))
    }

    /// Run each bound resource's `[cleanup] command`, dependents before
    /// dependencies. Ownership decides whether a hook may run at all —
    /// `project` and `user` resources are shared beyond this instance, so
    /// per-branch teardown leaves them alone even when they define a hook.
    ///
    /// Reverses the *lifecycle* order, not the bind order: reading one string
    /// out of a resource says nothing about what has to be torn down first
    /// (#43). Only `depends_on` claims that.
    ///
    /// A binding a tracker drop parked counts too, unless the drop already
    /// ran its `[cleanup]` (#254): it was this instance's, and nothing else
    /// will ever tear it down.
    ///
    /// The resources in `uncaptured` (a capture that failed) are not torn
    /// down: their hook is rendered, not run, and named
    /// [`HookDetail::SkippedUncaptured`].
    fn run_cleanup_hooks(
        &self,
        branch: &BranchInstance,
        dry_run: bool,
        uncaptured: &BTreeMap<String, String>,
    ) -> Result<Vec<HookOutcome>> {
        let mut outcomes = Vec::new();
        for name in self.graph.lifecycle_order.iter().rev() {
            let binding = match (branch.resources.get(name), branch.parked.get(name)) {
                (Some(binding), _) => binding,
                (None, Some(parked)) if parked.state != ParkedState::CleanedUp => &parked.binding,
                _ => continue,
            };
            let definition = self.resource_definition(name)?;
            let skip = uncaptured.contains_key(name);
            let mut outcome =
                self.run_cleanup_hook(branch, definition, binding, dry_run || skip)?;
            if skip && let HookDetail::WouldRun(command) = outcome.detail {
                outcome.detail = HookDetail::SkippedUncaptured(command);
            }
            outcomes.push(outcome);
        }
        Ok(outcomes)
    }

    /// One resource's `[cleanup] command`, for [`Self::run_cleanup_hooks`]
    /// and for a tracker drop parking what it brought, rendered against
    /// `binding`: the resource's ports and exports, wherever it is held.
    fn run_cleanup_hook(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
        binding: &ResourceBinding,
        dry_run: bool,
    ) -> Result<HookOutcome> {
        let name = &definition.name;
        let ownership = definition.ownership;
        if !may_tear_down(ownership) {
            return Ok(HookOutcome {
                resource: name.clone(),
                ownership,
                detail: HookDetail::SkippedOwnership,
            });
        }

        let Some(template) = definition
            .cleanup
            .as_ref()
            .and_then(|spec| spec.command.as_deref())
        else {
            return Ok(HookOutcome {
                resource: name.clone(),
                ownership,
                detail: HookDetail::NoHook,
            });
        };

        let binding = Some(binding);
        let state_ref = self.checkpointed_state_ref(branch, name)?;
        let bound = self.bound_vars(branch);
        let context = RenderContext {
            branch_name: &branch.name,
            branch_slug: &branch.slug,
            workspace: branch.workspace_path.as_str(),
            scripts: self.scripts_dir(),
            ports: binding.map(|binding| &binding.resolved_ports),
            exports: binding.map(|binding| &binding.resolved_exports),
            snapshot_path: None,
            state_ref: state_ref.as_deref(),
            bound: Some(&bound),
        };
        let command = render(template, &context);

        if let Some(placeholder) = unresolved_placeholder(&command) {
            return Ok(HookOutcome {
                resource: name.clone(),
                ownership,
                detail: HookDetail::SkippedUnresolved {
                    command: command.clone(),
                    placeholder: placeholder.to_owned(),
                },
            });
        }

        // Not `assemble_env`: it refuses a graph that does not resolve,
        // and teardown is the way out of one. An edge that does not is
        // skipped rather than fatal, so every bound resource is still
        // layered and the hook gets every variable. The order decides
        // only a name two declarations claim, which a resolvable graph
        // refuses. Where both reach this instance with different values,
        // the hook would get whichever is layered last and could tear
        // down the wrong thing with it, so it is refused, in a dry run
        // too. Every hook gets the same environment, so the first one to
        // get here refuses before any has run.
        let (env, clashing) = self.layered_env(branch);
        let collision = self
            .graph
            .problems
            .iter()
            .find_map(|problem| match problem {
                GraphProblem::EnvNameCollision { name: variable, .. }
                    if clashing.contains(variable) =>
                {
                    Some((variable, problem))
                }
                _ => None,
            });
        if let Some((variable, problem)) = collision {
            return Err(NewgitError::Unsupported(format!(
                "refusing to tear down `{}`, whose `[cleanup]` hooks would get either of two \
                     values for `{variable}`: {problem}",
                branch.name
            )));
        }

        if dry_run {
            return Ok(HookOutcome {
                resource: name.clone(),
                ownership,
                detail: HookDetail::WouldRun(command),
            });
        }

        // The workspace is usually still here; when cleanup is finishing
        // an instance whose workspace is already gone, the hook still
        // runs, so an external teardown can reach its own API, but from
        // an empty directory of its own. Never the project root: a hook
        // written for the workspace (`rm -rf postgres-data`) would then
        // delete the project's own files of that name. `workdir` is
        // workspace-relative, so it has nothing to resolve against once
        // the workspace itself is gone.
        let nowhere;
        let cwd = if branch.workspace_path.is_dir() {
            resource_cwd(
                &branch.workspace_path,
                name,
                "cleanup",
                definition.workdir_for(None),
            )?
        } else {
            nowhere = tempfile::tempdir().map_err(|source| NewgitError::Io {
                path: std::env::temp_dir().to_string_lossy().into_owned().into(),
                source,
            })?;
            Utf8PathBuf::from_path_buf(nowhere.path().to_path_buf()).map_err(|path| {
                NewgitError::Unsupported(format!(
                    "the temporary directory {} is not UTF-8",
                    path.display()
                ))
            })?
        };

        let log = self
            .store
            .action_log_path(&branch.slug, &format!("{name}.cleanup"));
        let env: Vec<(String, String)> = env.into_iter().map(|var| (var.name, var.value)).collect();
        let (code, _) = run_captured(&command, &cwd, &env, &log)?;
        Ok(HookOutcome {
            resource: name.clone(),
            ownership,
            detail: HookDetail::Ran {
                command,
                ok: code == 0,
                log,
            },
        })
    }

    /// Take `branch`, finished with no workspace, off `project` on the
    /// remote, as `remove` does: its forks deleted, its token revoked, its
    /// name free there. Gone already is removed.
    ///
    /// `remove` checkpoints the workspace first, so nothing it deletes on
    /// the remote is held only there. With the workspace gone nothing can
    /// be checkpointed, so this asks instead: when the remote's head for
    /// the instance is in no checkpoint, branch, or tag here (purged, or
    /// deleted by hand), the remote holds the only copy, and it is left
    /// there ([`OffRemote::Unheld`], saying how to bring it here).
    fn remove_finished_from_remote(
        &self,
        remote: &dyn Remote,
        project: &str,
        branch: &BranchInstance,
    ) -> Result<OffRemote> {
        let slug = &branch.slug;
        let instance = match remote.instance(project, slug) {
            Ok(instance) => instance,
            Err(NewgitError::Remote { status: 404, .. }) => return Ok(OffRemote::Removed),
            Err(error) => return Err(error),
        };
        if let Some(head) = instance.head_rev.as_deref().filter(|head| !head.is_empty()) {
            let held = crate::source::refs_containing_in(
                self.source.root(),
                head,
                &["refs/heads", "refs/tags", "refs/newgit/checkpoints"],
            )
            .is_ok_and(|refs| !refs.is_empty());
            if !held {
                let id = remote
                    .checkpoints(project, Some(slug))
                    .ok()
                    .and_then(|list| {
                        list.into_iter()
                            .rev()
                            .find(|found| found.record["source"]["head_rev"].as_str() == Some(head))
                            .map(|found| found.id)
                    });
                let bring = match id {
                    Some(id) => format!(
                        "`newgit spawn <new-name> --from-checkpoint {slug}/{id}` brings it here"
                    ),
                    None => "spawning one of its checkpoints there brings it here".to_owned(),
                };
                return Ok(OffRemote::Unheld(format!(
                    "{project} holds work of the earlier `{}` at {}, which no checkpoint, \
                     branch, or tag here holds, so taking it off the remote would delete the \
                     only copy. {bring}",
                    branch.name,
                    &head[..head.len().min(8)],
                )));
            }
        }
        match remote.remove_instance(project, slug) {
            Ok(()) | Err(NewgitError::Remote { status: 404, .. }) => Ok(OffRemote::Removed),
            Err(error) => Err(error),
        }
    }

    /// Take off the remote an earlier instance of `branch`'s name that
    /// `cleanup` finished while the remote could not be reached, if there
    /// is one: what `cleanup` would have done, its refusal included.
    fn finish_remote_removal(
        &self,
        remote: &dyn Remote,
        link: &RemoteLink,
        branch: &BranchInstance,
    ) -> Result<()> {
        let path = remote_removal_path(&self.store.paths().project_root, &branch.slug);
        let Some(pending) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<PendingRemoval>(&text).ok())
        else {
            return Ok(());
        };
        // Left on a remote this project no longer uses: no name to free here.
        if pending.project != link.project
            || pending.url.trim_end_matches('/') != link.url.trim_end_matches('/')
        {
            return Ok(());
        }
        match self.remove_finished_from_remote(remote, &pending.project, branch)? {
            OffRemote::Removed => {
                let _ = std::fs::remove_file(&path);
                Ok(())
            }
            OffRemote::Unheld(why) => Err(NewgitError::Unsupported(format!(
                "the name is still registered there: {why}, and the next checkpoint registers \
                 this one"
            ))),
        }
    }

    /// The most recent checkpointed state reference for one resource, which
    /// is what a cleanup hook's `{{state_ref}}` means: the handle newgit last
    /// recorded. Deposited content resolves to its path, like restore, and a
    /// `hash:` ref resolves to nothing — see
    /// [`ResourceState::consumable_state_ref`].
    fn checkpointed_state_ref(
        &self,
        branch: &BranchInstance,
        resource: &str,
    ) -> Result<Option<String>> {
        let records = self.checkpoint_log(branch).list()?;
        for record in records.iter().rev() {
            if let Some(state) = record
                .resource_states
                .iter()
                .find(|state| state.name == resource)
                && let Some(resolved) = self.consumable_state_ref(state)?
            {
                return Ok(Some(resolved));
            }
        }
        Ok(None)
    }

    /// Garbage collection across everything: finish instances whose
    /// workspace is gone, delete unclaimed workspaces and dead process
    /// state, and prune lane revs nothing references.
    ///
    /// `remove` targets one instance; this is the sweep. It never deletes a
    /// checkpoint record, and never a lane rev a checkpoint still points at —
    /// unless `archived = Purge`, which discards the checkpoint logs of
    /// instances whose binding record is already gone, and so releases the
    /// revs those logs were the only claim on.
    pub fn cleanup(&self, dry_run: bool, archived: ArchivedCheckpoints) -> Result<CleanupOutcome> {
        let mut outcome = CleanupOutcome {
            dry_run,
            ..CleanupOutcome::default()
        };
        let branches = self.store.load_branches()?;

        // An instance with no workspace cannot run, checkpoint, or undo, and
        // its name stays taken — so finishing the teardown is the only move
        // that helps. Its binding record is archived, not deleted.
        let (live, stale): (Vec<_>, Vec<_>) = branches
            .iter()
            .partition(|branch| branch.workspace_path.is_dir() || branch.evicted.is_some());

        // Stale when listed, live again by the time this got its lock.
        let mut revived = Vec::new();
        for branch in &stale {
            let _lock = self.lock_instance(&branch.slug, &branch.name)?;
            // Read again under the lock: a `remove` that finished while this
            // waited has already torn it down and archived the record, and a
            // `spawn` may have brought the name back with a new workspace.
            let branch = match self.store.find_branch(&branch.slug) {
                Ok(branch) if branch.workspace_path.is_dir() || branch.evicted.is_some() => {
                    revived.push(branch);
                    continue;
                }
                Ok(branch) => branch,
                Err(NewgitError::UnknownBranchInstance(_)) => continue,
                Err(error) => return Err(error),
            };
            let branch = &branch;
            // Off the remote too, as `remove` does, so the name is free there
            // as well as here (#529). First, while nothing is torn down: the
            // one refusal (the remote holds work nothing here does) leaves
            // the instance as it is.
            let remote = match (&self.remote, &branch.remote) {
                // Only on the remote it is registered on, as `remove`.
                (Some(link), Some(binding)) if !link.holds(binding) => None,
                (Some(_), Some(binding)) if dry_run => Some(FinalizedRemote::WouldRemove {
                    project: binding.project.clone(),
                }),
                (Some(link), Some(binding)) => {
                    let off = link.connect(Acting::Login).and_then(|remote| {
                        self.remove_finished_from_remote(remote.as_ref(), &binding.project, branch)
                    });
                    let pending =
                        remote_removal_path(&self.store.paths().project_root, &branch.slug);
                    match off {
                        Ok(OffRemote::Removed) => {
                            let _ = std::fs::remove_file(&pending);
                            Some(FinalizedRemote::Removed {
                                project: binding.project.clone(),
                            })
                        }
                        Ok(OffRemote::Unheld(why)) => {
                            outcome.warnings.push(format!(
                                "not finishing `{}`, whose workspace is gone: {why}, and \
                                 `newgit cleanup` then finishes it",
                                branch.name
                            ));
                            continue;
                        }
                        // Finished here all the same; the next `spawn` of
                        // the name takes it off before it registers.
                        Err(error) => {
                            write_remote_removal(&pending, &link.url, &binding.project)?;
                            Some(FinalizedRemote::Left {
                                project: binding.project.clone(),
                                error: error.to_string(),
                            })
                        }
                    }
                }
                _ => None,
            };
            let hooks = self.run_cleanup_hooks(branch, dry_run, &BTreeMap::new())?;
            let archived_record = if dry_run {
                None
            } else {
                let state_dir = self.store.instance_state_dir(&branch.slug);
                if state_dir.exists() {
                    std::fs::remove_dir_all(&state_dir)
                        .map_err(|source| NewgitError::io(state_dir, source))?;
                }
                // Where its forks were, as `remove` forgets them.
                let forks = forks_dir(&self.store.paths().project_root, &branch.slug);
                if forks.exists() {
                    let _ = std::fs::remove_dir_all(&forks);
                }
                Some(self.store.archive_branch_record(branch)?)
            };
            outcome.finalized.push(FinalizedInstance {
                name: branch.name.clone(),
                workspace: branch.workspace_path.clone(),
                hooks,
                archived_record,
                remote,
            });
        }

        let live: Vec<&BranchInstance> = live.into_iter().chain(&revived).collect();

        // Unclaimed workspace directories: a failed spawn, or a record
        // archived while its directory survived.
        let workspace_root = self.config.workspace_root(&self.store.paths().project_root);
        let claimed = [branches.as_slice(), revived.as_slice()].concat();
        // A template stays for as long as a live binding would use it, and
        // the next spawn rebuilds one that went.
        let in_use: BTreeSet<Utf8PathBuf> = match self.materializer().source_template {
            Some(template) => live
                .iter()
                .map(|branch| template_for(&template, &self.sparse_patterns(&branch.dropped)))
                .collect(),
            None => BTreeSet::new(),
        };
        let (orphans, unrecognized) = orphan_workspaces(&workspace_root, &claimed, &in_use)?;
        outcome.warnings.extend(unrecognized);
        outcome
            .warnings
            .extend(self.saved_copy_warnings(&workspace_root, &branches));
        for orphan in orphans {
            if !dry_run {
                // A template a spawn is cloning from holds its lock, and
                // stays until the next cleanup.
                let template = orphan
                    .file_name()
                    .is_some_and(crate::materializer::is_template_name);
                let lock = template
                    .then(|| {
                        std::fs::File::open(crate::materializer::template_lock(
                            &self.store.paths().project_root,
                            &orphan,
                        ))
                        .ok()
                    })
                    .flatten();
                if lock.as_ref().is_some_and(|lock| lock.try_lock().is_err()) {
                    continue;
                }
                // newgit never deletes the last copy of a build cache: any
                // workspace it deletes (a spawn that failed, an eviction or
                // a remove cut short after its move aside) has its caches
                // put away first, and so does a seeding's clone.
                if orphan
                    .file_name()
                    .is_some_and(|name| name.ends_with(".seeding"))
                {
                    self.recover_seeding_clone(&orphan);
                } else if !template {
                    self.recover_caches(&orphan);
                }
                std::fs::remove_dir_all(&orphan)
                    .map_err(|source| NewgitError::io(&orphan, source))?;
            }
            outcome.orphan_workspaces.push(orphan);
        }
        for stray in crate::cleanup::stray_files(&workspace_root)? {
            if !dry_run {
                std::fs::remove_file(&stray).map_err(|source| NewgitError::io(&stray, source))?;
            }
            outcome.stray_files.push(stray);
        }
        // The last copies of build caches go with the archived checkpoints,
        // or once no instance is left to want them.
        if !dry_run && (archived == ArchivedCheckpoints::Purge || live.is_empty()) {
            let _ = self.cache_store().empty();
        }

        // Stale pid numbers: retired to `stopped` in place, not removed —
        // `status` reads a pid file's mere presence as "newgit started this
        // once," and deleting it here would erase that the moment gc ran.
        for branch in &live {
            outcome
                .retired_pids
                .extend(self.supervisor(branch).retire_dead_pids(dry_run)?);
        }
        // State directories belonging to no live instance at all: these are
        // actually removed, unlike the pid retirement above — there is no
        // instance left for a `status` to ask.
        let live_state_dirs: BTreeSet<Utf8PathBuf> = live
            .iter()
            .map(|branch| self.store.instance_state_dir(&branch.slug))
            .collect();
        for state_dir in self.store.state_dirs()? {
            if live_state_dirs.contains(&state_dir) {
                continue;
            }
            if !dry_run {
                std::fs::remove_dir_all(&state_dir)
                    .map_err(|source| NewgitError::io(&state_dir, source))?;
            }
            outcome.dead_state.push(state_dir);
        }

        let surviving: Vec<BranchInstance> = live.into_iter().cloned().collect();

        // Checkpoint logs of instances that no longer have a binding record —
        // including any this pass just finalized. Only when asked: these are
        // undo history, not garbage.
        if archived == ArchivedCheckpoints::Purge {
            let live_slugs: BTreeSet<&str> = surviving
                .iter()
                .map(|branch| branch.slug.as_str())
                .collect();
            for slug in self.store.checkpointed_slugs()? {
                if live_slugs.contains(slug.as_str()) {
                    continue;
                }
                if let Some(purged) = self.purge_checkpoints(&slug, None, dry_run)? {
                    outcome.purged_checkpoints.push(purged);
                }
            }
        }

        // Retention (#446): evict checkpoints a later eviction superseded,
        // and what a restore that succeeded took on its way. Collected
        // before the lane roots are read, so the revs only they held go too.
        let (superseded, orphans) = self.superseded_checkpoints(&surviving, archived)?;
        let (collected, collected_bytes) =
            self.collect_checkpoints(&superseded, &orphans, dry_run)?;
        let skipped: BTreeSet<(String, String)> = collected
            .iter()
            .map(|collected| (collected.slug.clone(), collected.id.clone()))
            .collect();
        outcome.collected_checkpoints = collected;
        outcome.collected_bytes = collected_bytes;

        // Lane pruning. Roots come from the records that survive this pass,
        // so a dry run reports exactly what a real run would remove.
        let roots = SnapshotRoots::collect_except(&self.store, &surviving, archived, &skipped)?;
        let lanes = self.store.paths().tracker_store.clone();
        for lane_rev in pinned_revs(&lanes)? {
            if roots.contains(&lane_rev.tracker, &lane_rev.rev) {
                continue;
            }
            if !dry_run {
                self.lane(&lane_rev.tracker).forget(&lane_rev.rev)?;
            }
            outcome.pruned.push(PrunedRev {
                tracker: lane_rev.tracker,
                rev: lane_rev.rev,
            });
        }
        if !dry_run && !outcome.pruned.is_empty() {
            prune_unreferenced(&lanes)?;
        }
        outcome.pinned_by_checkpoints = roots.pinned_only_by_checkpoints().count();
        outcome.pinned_by_archived = roots.pinned_only_by_archived_checkpoints().count();

        self.prune_install_store(&surviving, dry_run, &mut outcome)?;

        // Lock files of instances with no record any more. Bookkeeping, not
        // something a person would look for, so not reported; one held right
        // now is skipped, and one whose instance is spawned meanwhile is
        // simply made again (see `crate::lock`).
        if !dry_run {
            crate::lock::prune(&self.store.locks_dir(), |slug| {
                self.store.branch_record_path(slug).exists()
            })?;
        }

        Ok(outcome)
    }

    /// Drop install-store entries no surviving instance keys to.
    ///
    /// Reachability is recomputed rather than recorded: an entry is live if
    /// some instance's identity hashes to it *right now*. A recorded
    /// reference would be one more thing to keep in sync, and this is the
    /// same computation a spawn already does — so an entry is kept exactly
    /// when a spawn of that instance would have found it.
    ///
    /// The cost is real: one `key_command` per store-eligible resource per
    /// surviving instance. That is why it runs here, in the command whose
    /// whole job is to be thorough, and nowhere else.
    ///
    /// `--dry-run` will not run a `key_command`. A dry run is the thing
    /// people reach for precisely because it observes without acting, and
    /// spawning a user-supplied shell command is acting. Resources that need
    /// one are reported as unevaluated instead; resources keyed on file
    /// content alone are still reported exactly.
    fn prune_install_store(
        &self,
        surviving: &[BranchInstance],
        dry_run: bool,
        outcome: &mut CleanupOutcome,
    ) -> Result<()> {
        let store = self.installs();

        // A staging directory is a tree an interrupted `admit` was still
        // copying. Nothing will ever adopt it — the publish it belonged to is
        // gone — and at several gigabytes it is the single largest thing gc
        // can reclaim, so it is garbage unconditionally rather than by
        // reachability.
        for (resource, name, path) in store.staging_entries()? {
            if !dry_run {
                store.remove(&resource, &name)?;
            }
            outcome.pruned_installs.push(PrunedInstall {
                resource,
                key: format!("{name} (interrupted publish)"),
                path,
            });
        }

        let entries = store.entries()?;
        if entries.is_empty() {
            return Ok(());
        }

        // Reachability is per (resource, instance): a key that cannot be
        // computed for one resource says nothing about any other, so it
        // withholds that resource's entries and nothing else. Making one
        // unkeyable instance disable pruning for the whole project would turn
        // a cache into an unbounded disk leak with no way out.
        let mut reachable: BTreeSet<(String, String)> = BTreeSet::new();
        let mut unkeyed: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for branch in surviving {
            for definition in &self.resources {
                if definition.identity_produces().is_empty() {
                    continue;
                }
                if dry_run && definition.identity_key_command().is_some() {
                    unkeyed
                        .entry(definition.name.clone())
                        .or_default()
                        .push(format!("`{}` (--dry-run runs no key_command)", branch.name));
                    continue;
                }
                // An evicted instance has no workspace to key from: the keys
                // its trees had when it was evicted are what its restore
                // refills.
                if branch.evicted.is_some() {
                    if let Some(key) = self.evicted_install_keys(branch).remove(&definition.name) {
                        reachable.insert((definition.name.clone(), key));
                    }
                    continue;
                }
                match self.install_key(branch, definition) {
                    None => {}
                    Some(Ok(key)) => {
                        reachable.insert((definition.name.clone(), key));
                    }
                    Some(Err(report)) => unkeyed
                        .entry(definition.name.clone())
                        .or_default()
                        .push(format!("`{}`: {}", branch.name, report.summary())),
                }
            }
        }

        for (resource, reasons) in &unkeyed {
            outcome.warnings.push(format!(
                "install store entries for `{resource}` left alone — {}",
                reasons.join("; ")
            ));
        }

        for (resource, key) in entries {
            if unkeyed.contains_key(&resource)
                || reachable.contains(&(resource.clone(), key.clone()))
            {
                continue;
            }
            let path = store.root().join(&resource).join(&key);
            if !dry_run {
                store.remove(&resource, &key)?;
            }
            outcome.pruned_installs.push(PrunedInstall {
                resource,
                key,
                path,
            });
        }
        Ok(())
    }

    /// Write a branch instance's content out as an ordinary Git repository.
    ///
    /// Tracker audience is the default filter and it fails closed: only
    /// `public` lanes ship unless `--include` names a path. This is
    /// path-level filtering and nothing more — no hunk privacy, no
    /// concealment claim.
    pub fn export(
        &self,
        instance: &str,
        destination: &Utf8Path,
        filter: &ExportFilter,
    ) -> Result<ExportOutcome> {
        let branch = self.store.find_branch(instance)?;
        self.require_workspace(&branch)?;
        prepare_destination(destination)?;

        let workspace = branch.workspace_path.clone();
        let source_files = GitSource::workspace_tracked_files(&workspace)?;
        let plan = export::plan(&workspace, &source_files, &self.trackers, filter)?;

        if plan.files.is_empty() {
            return Err(NewgitError::Unsupported(format!(
                "nothing to export from `{}`: every candidate path was withheld by audience or \
                 excluded",
                branch.name
            )));
        }

        // Rendered source paths come from HEAD, not from disk. `--skip-worktree`
        // does not remove a path from `git ls-files`, and export otherwise
        // copies tracked files as they stand — which would ship this
        // instance's ports in a repo whose whole point is being clean.
        let rendered = self.rendered_source_paths(&branch);
        for file in &plan.files {
            let target = destination.join(&file.path);
            if rendered.contains(&file.path) {
                let committed =
                    GitSource::workspace_show_head(&workspace, &file.path)?.unwrap_or_default();
                if let Some(parent) = target.parent() {
                    crate::materializer::create_dir_all(parent)?;
                }
                std::fs::write(&target, committed)
                    .map_err(|source| NewgitError::io(target, source))?;
                continue;
            }
            copy_file(&workspace.join(&file.path), &target)?;
        }

        let head_rev = GitSource::workspace_head(&workspace)?;
        let commit = GitSource::init_export_repo(
            destination,
            &branch.source_ref,
            &format!(
                "Export of `{}` at {}",
                branch.name,
                &head_rev[..8.min(head_rev.len())]
            ),
        )?;
        let still_gitignored = GitSource::export_ignored_but_committed(destination)?;

        Ok(ExportOutcome {
            destination: destination.to_path_buf(),
            branch: branch.source_ref.clone(),
            instance: branch.name.clone(),
            source_head: head_rev,
            commit,
            plan,
            still_gitignored,
        })
    }

    /// Push a composed projection of the trackers' `main`s to export target
    /// `name` (declared by a tracker's `export`), history and all.
    ///
    /// Fails closed: only the tracker declaring the target and those that
    /// inherit its export ship, a tracker outside Git has no `export`, and a composed history
    /// that ever adds a path a tracker outside Git owns is refused before anything
    /// is pushed. Composing is deterministic, so exporting again
    /// fast-forwards the target; a different tracker set is a different
    /// history, which needs `force`.
    pub fn export_to_remote(
        &self,
        name: &str,
        options: RemoteExportOptions,
    ) -> Result<RemoteExportOutcome> {
        self.refuse_unlinked()?;
        let target = self.export_target(name)?;

        self.prepare_projection()?;
        // Only to say what the export leaves behind, so its failing is said,
        // not mistaken for the export failing.
        let project_root_error = self
            .sync_project_root()
            .err()
            .map(|error| error.to_string());
        let client = match &self.remote {
            Some(link) => Some((link.connect(Acting::Login)?, link.project.clone())),
            None => None,
        };
        // Rooted at a tracker, `main` is that tracker's own `main`: a branch
        // is a ref of the root a view is rooted at.
        let list = match &target.root {
            Some(tracker) => match self.tracker_branch_commit(tracker, PROJECT_ROOT_INSTANCE)? {
                Some(commit) => {
                    crate::compose::index(&self.store.paths().project_root, tracker, &commit)?
                }
                None => BTreeMap::new(),
            },
            None => self.branch_list(
                client
                    .as_ref()
                    .map(|(client, project)| (client.as_ref(), project.as_str())),
                PROJECT_ROOT_INSTANCE,
            )?,
        };

        let (mut trackers, mut view) =
            self.compose_export(&target, &list, PROJECT_ROOT_INSTANCE)?;
        let pushed_ref = export_ref(&target.name, "pushed");
        if options.from_push {
            // Nothing new for this target: not even a fetch, so a pull
            // request waiting there does not fail a push it has no part in.
            if self.source.rev_parse(&pushed_ref).ok().as_deref() == Some(view.tip.as_str()) {
                return Ok(RemoteExportOutcome {
                    target: target.clone(),
                    url: target.push_url(),
                    trackers,
                    tip: view.tip,
                    commits: view.commits,
                    pushed: false,
                    project_root_error,
                    pulled: 0,
                    restored: 0,
                });
            }
            self.refuse_target_ahead(&target, &view.tip)?;
        }
        let pulled = if options.force || options.from_push {
            0
        } else {
            self.pull_export_target(&target, &view.tip, options.dry_run)?
        };
        if pulled > 0 && !options.dry_run {
            let list = self.branch_list(
                client
                    .as_ref()
                    .map(|(client, project)| (client.as_ref(), project.as_str())),
                PROJECT_ROOT_INSTANCE,
            )?;
            (trackers, view) = self.compose_export(&target, &list, PROJECT_ROOT_INSTANCE)?;
            // Composing is deterministic, so `main` recomposed is the target's
            // commits, plus whatever `main` had besides; anything else would
            // be refused by the push for a reason it could not name.
            let theirs = self
                .source
                .rev_parse(&export_ref(&target.name, "upstream"))?;
            if !self.source.is_ancestor(&theirs, &view.tip)? {
                return Err(NewgitError::Unsupported(format!(
                    "brought `{}` on `{}` into `main`, but `main` composed for it does not \
                     descend from {}, so it was not pushed. `newgit export --remote {} --dry-run` \
                     shows what would be",
                    target.branch,
                    target.name,
                    &theirs[..theirs.len().min(12)],
                    target.name
                )));
            }
        }
        for tracker in &mut trackers {
            tracker.unmerged = self
                .source
                .rev_parse(&local_tracker_ref(
                    &tracker.name,
                    &format!("instances/{PROJECT_ROOT_INSTANCE}"),
                ))
                .ok()
                .is_some_and(|ours| match &tracker.commit {
                    Some(main) => !self.source.is_ancestor(&ours, main).unwrap_or(true),
                    None => true,
                });
        }

        let url = target.push_url();
        // Every push to a target is cleared first, a dry run's too, which
        // says what would be refused, and counts what `--force` puts back.
        let put_back = if options.dry_run {
            PutBack::Count
        } else if options.republish {
            PutBack::Republish
        } else {
            PutBack::Never
        };
        let how = if options.force {
            PushExport::Force
        } else {
            PushExport::Onto
        };
        let cleared = self.clear_push(
            &target,
            &view.tip,
            Pushing::Main {
                from_push: options.from_push,
            },
            how,
            put_back,
        )?;
        let restored = cleared.restored;
        let theirs = cleared.theirs.clone();
        if !options.dry_run {
            self.push_cleared(cleared).map_err(|error| match error {
                NewgitError::SourceCommand { stderr, .. } if rejected(&stderr) => {
                    match self.push_rejected(&target, theirs.as_deref(), &view.tip) {
                        Ok(why) => NewgitError::Unsupported(format!("{why}:\n{stderr}")),
                        Err(error) => error,
                    }
                }
                other => other,
            })?;
            self.source.update_ref(&pushed_ref, &view.tip)?;
        }

        Ok(RemoteExportOutcome {
            target,
            url,
            trackers,
            tip: view.tip,
            commits: view.commits,
            pushed: !options.dry_run,
            project_root_error,
            pulled,
            restored,
        })
    }

    /// Refuse `tip`, about to be pushed to `target`, when `target`'s branch,
    /// at `theirs` (none: gone), was rewritten since this machine last
    /// exported to it and `tip` still holds what the rewrite removed. Asked
    /// ahead of [`Self::clear_push`], which refuses it anyway, only where
    /// another refusal would otherwise come first with worse advice.
    fn refuse_rewritten_at(
        &self,
        target: &ExportTarget,
        theirs: Option<&str>,
        tip: &str,
        refused: &str,
    ) -> Result<()> {
        let Some(pushed) = self.target_rewritten(target, theirs)? else {
            return Ok(());
        };
        let held = self.removed_held(&pushed, theirs, tip)?;
        if held == 0 {
            return Ok(());
        }
        Err(self.rewritten_error(target, &pushed, theirs, Some(held), refused)?)
    }

    /// How to follow a rewrite of `target`, or why it cannot be followed.
    fn follow_way(&self, target: &ExportTarget) -> String {
        match &target.root {
            Some(tracker) => format!(
                "To follow it, `newgit pull --remote {name} --force --dry-run` says what \
                 following drops and which instances still hold it, and without `--dry-run` \
                 resets `{}`'s line to the target's; `newgit merge main` then publishes the \
                 reset, and exporting again puts nothing it removed back",
                crate::tracker::tracker_path(tracker),
                name = target.name,
            ),
            None => format!(
                "`{name}` is the project's own view (root declares it), and following a \
                 rewrite of it means rewriting the project's history, which newgit cannot do \
                 yet (`pull --remote --force` follows a target rooted at a tracker). Until it \
                 can, this line cannot be exported to `{name}` without what the rewrite \
                 removed: export the trackers to targets rooted at them instead, or point \
                 `{name}` at a branch of its own; and a secret that was published there is \
                 public, so rotate it whatever happens to the history",
                name = target.name,
            ),
        }
    }

    /// Why a push of `tip` to `target`, at `theirs` (none: no such
    /// branch), was rejected as not a fast-forward, with the way on. A
    /// target rewritten since this machine's last export is refused before
    /// the push; this is the rest: the target moved beside the export, or
    /// this machine has no record of exporting there, so a rewrite cannot be
    /// told from a target with history of its own.
    fn push_rejected(
        &self,
        target: &ExportTarget,
        theirs: Option<&str>,
        tip: &str,
    ) -> Result<String> {
        let lacks = match theirs {
            Some(theirs) => self.source.commit_count(&format!("{theirs}..{tip}"))?,
            None => self.source.commit_count(tip)?,
        };
        let pushed = self
            .source
            .rev_parse(&export_ref(&target.name, "pushed"))
            .ok();
        let name = &target.name;
        // Still on a line a reset here dropped (a second target, never
        // purged): pulling it in is refused, and replacing it purges it.
        if let (Some(tracker), Some(theirs)) = (&target.root, theirs)
            && self.has_resets()
            && let Err(dropped) = self.refuse_pulling_dropped(target, &[(tracker, theirs)])
        {
            return Ok(format!(
                "`{branch}` on `{name}` is still on the line of `{}` a reset here dropped, and \
                 `main` is not, so the push was refused. {dropped}. Or replace its branch with \
                 this line, purging them there: `newgit export --remote {name} --force`",
                crate::tracker::tracker_path(tracker),
                branch = target.branch,
            ));
        }
        let follow = match &target.root {
            Some(_) => format!(
                "`newgit pull --remote {name} --force --dry-run` says what following the \
                 target's history would drop here"
            ),
            None => "following a rewrite of the project's own view is something newgit cannot \
                     do yet"
                .to_owned(),
        };
        if let (Some(pushed), Some(theirs)) = (pushed.as_deref(), theirs)
            && (pushed == theirs || self.source.is_ancestor(pushed, theirs)?)
        {
            // This machine's record is the only one (#473): another
            // machine's later export, then a rewrite of it, looks the same.
            return Ok(format!(
                "`{branch}` on `{name}` has commits of its own since this machine last exported \
                 to it (merged there?), and `main` has {} it lacks, so the push was refused. \
                 `newgit pull --remote {name}` merges them in, then export again; `--force` \
                 would discard the target's. But if another machine exported to `{name}` after \
                 this one, a rewrite of that export (a force-push, perhaps to purge a secret) \
                 looks exactly like this here, and merging it in keeps what the rewrite removed \
                 for the next export to put back. Check first: {check}",
                plural_commits(lacks as usize),
                branch = target.branch,
                check = match &target.root {
                    Some(_) => follow.clone(),
                    None => format!(
                        "look at what `{}` there holds before pulling it in",
                        target.branch
                    ),
                },
            ));
        }
        Ok(format!(
            "`{branch}` on `{name}` holds commits the export does not descend from, so the push \
             was refused. That is expected the first time, when the target has history of its \
             own, or after the target's tracker set changed (a different set composes a \
             different history). It is also what a rewrite there looks like (a force-push, \
             perhaps to purge a secret), and this machine has no record of exporting to \
             `{name}` to tell them apart. Check before replacing it: {follow}. `--force` \
             replaces the branch, publishing the {} the export has that the target lacks, \
             which puts back anything such a rewrite removed",
            plural_commits(lacks as usize),
            branch = target.branch,
        ))
    }

    /// Refuse when `target`'s branch has commits `tip` does not: a push does
    /// not pull, so it names the command that does. A branch rewritten
    /// since this machine last exported there is refused first, even when
    /// it is behind `tip` (a rewind), since pushing would put back what the
    /// rewrite removed.
    fn refuse_target_ahead(&self, target: &ExportTarget, tip: &str) -> Result<()> {
        let theirs = self.fetch_target(target)?;
        self.refuse_rewritten_at(
            target,
            theirs.as_deref(),
            tip,
            "This push would put them back",
        )?;
        let Some(theirs) = theirs else {
            return Ok(());
        };
        if theirs == tip || self.source.is_ancestor(&theirs, tip)? {
            return Ok(());
        }
        Err(NewgitError::Unsupported(format!(
            "`{}` on `{}` has commits `main` does not (merged there?), and a push does not pull \
             them in: `newgit pull --remote {}`, then `newgit export --remote {}`",
            target.branch, target.name, target.name, target.name
        )))
    }

    /// When `target`'s branch is ahead of `tip`, the export about to be
    /// pushed — a pull request merged there — bring its commits into `main`
    /// first, as `git pull` then `newgit merge main` in the project root
    /// would: the project root's branch fast-forwards to them, and they
    /// merge. Returns how many commits that is (counted, not merged, on a
    /// dry run); zero when the target is not ahead.
    ///
    /// Only a fast-forward of the project root's own branch: when the
    /// target's commits are not ones it can move to — it has work of its
    /// own, or the target withholds a tracker, so its commits are not the
    /// project's — this refuses, saying how to bring them in by hand. A
    /// target that diverged from the export is left to the push to refuse.
    fn pull_export_target(&self, target: &ExportTarget, tip: &str, dry_run: bool) -> Result<u32> {
        let root = self.store.paths().project_root.clone();
        // Not exported yet: nothing there to bring in.
        let Some(theirs) = self.fetch_target(target)? else {
            return Ok(0);
        };
        if theirs == tip
            || self.source.is_ancestor(&theirs, tip)?
            || !self.source.is_ancestor(tip, &theirs)?
        {
            return Ok(0);
        }
        let commits = self.source.commit_count(&format!("{tip}..{theirs}"))?;
        // A rooted target's commits are its tracker's own: bringing them in
        // moves that tracker's `main` and then its pin, which is a commit of
        // its own, asked for by name.
        if let Some(tracker) = &target.root {
            if self.local_main_has(tracker, &theirs)? {
                return Err(NewgitError::Unsupported(format!(
                    "`{}` on `{}` has {commits} commit(s) `{tracker}`'s published `main` does \
                     not, but `main` here already has them (pulled back, not published yet): \
                     `newgit merge main`, then export again",
                    target.branch, target.name
                )));
            }
            // Plain `newgit pull` in the project root took them in on its
            // own branch; `main` takes them when that merges.
            if self.local_branch_has(
                tracker,
                &format!("instances/{PROJECT_ROOT_INSTANCE}"),
                &theirs,
            )? {
                return Err(NewgitError::Unsupported(format!(
                    "`{}` on `{}` has {commits} commit(s) `{tracker}`'s `main` does not, but \
                     the project root already has them (`newgit pull` took them in, not merged \
                     yet): `newgit merge main`, then export again",
                    target.branch, target.name
                )));
            }
            return Err(NewgitError::Unsupported(format!(
                "`{}` on `{}` has {commits} commit(s) `{tracker}`'s `main` does not (merged \
                 there?): `newgit pull --remote {}` brings them in, then export again",
                target.branch, target.name, target.name
            )));
        }

        let branch = std::fs::read_to_string(self.store.paths().project_branch_file())
            .map(|branch| branch.trim().to_owned())
            .unwrap_or_else(|_| PROJECT_ROOT_INSTANCE.to_owned());
        let ours = self.source.rev_parse(&format!("refs/heads/{branch}"))?;
        if !self.source.is_ancestor(&ours, &theirs)? {
            return Err(NewgitError::Unsupported(format!(
                "`{}` on `{}` has {commits} commit(s) `main` does not (merged there?), and the \
                 project root's `{branch}` cannot fast-forward to them: it has commits of its \
                 own, or the target withholds a tracker, so its commits are not the project's. \
                 `newgit pull --remote {}` brings them in as work in the project root, then \
                 `newgit merge main` publishes them",
                target.branch, target.name, target.name
            )));
        }
        if dry_run {
            return Ok(commits);
        }

        let checked_out =
            crate::source::run_git_env(&["-C", root.as_str(), "symbolic-ref", "-q", "HEAD"], &[])
                .is_ok_and(|head| head.trim() == format!("refs/heads/{branch}"));
        if checked_out {
            crate::source::run_git_env(
                &["-C", root.as_str(), "merge", "--ff-only", "-q", &theirs],
                &[],
            )
            .map_err(|error| {
                NewgitError::Unsupported(format!(
                    "`{}` on `{}` has {commits} commit(s) `main` does not, but the project \
                     root's `{branch}` could not fast-forward to them (uncommitted changes in \
                     the way?): {error}",
                    target.branch, target.name
                ))
            })?;
        } else {
            self.source
                .update_ref(&format!("refs/heads/{branch}"), &theirs)?;
        }
        self.merge(PROJECT_ROOT_INSTANCE, "main")?;
        Ok(commits)
    }

    /// Fetch `target`'s branch into `refs/newgit/exports/<target>/upstream`:
    /// the commit it is at, or `None` when the target has no such branch.
    fn fetch_target(&self, target: &ExportTarget) -> Result<Option<String>> {
        let root = self.store.paths().project_root.clone();
        let upstream = export_ref(&target.name, "upstream");
        let fetched = crate::source::run_git_env(
            &[
                "-C",
                root.as_str(),
                "fetch",
                "--quiet",
                "--no-tags",
                &target.push_url(),
                &format!("+refs/heads/{}:{upstream}", target.branch),
            ],
            &[],
        );
        match fetched {
            Ok(_) => Ok(Some(self.source.rev_parse(&upstream)?)),
            Err(NewgitError::SourceCommand { stderr, .. })
                if stderr.contains("couldn't find remote ref") =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Export target `name`, or an error listing the ones there are.
    fn export_target(&self, name: &str) -> Result<ExportTarget> {
        let targets = self.export_targets()?;
        targets
            .iter()
            .find(|target| target.name == name)
            .cloned()
            .ok_or_else(|| {
                let known: Vec<&str> = targets.iter().map(|target| target.name.as_str()).collect();
                NewgitError::Unsupported(if known.is_empty() {
                    format!(
                        "no export target `{name}`: no tracker declares one. Give the tracker to \
                         ship an `export` in its definition, `export = \"github.com/<owner>/{name}\"` \
                         in .newgit/trackers/root.toml for the project (`newgit reference export`)"
                    )
                } else {
                    format!(
                        "no export target `{name}` (declared: {}); a target is declared by a \
                         tracker's `export`",
                        known.join(", ")
                    )
                })
            })
    }

    /// `newgit pull --remote <target>` (#142): bring the commits on export
    /// target `name`'s branch that are not here into its trackers.
    ///
    /// - **Rooted at a tracker** (`root`), they are that tracker's own
    ///   history: its `main` fast-forwards to them, or really merges them as
    ///   `newgit merge` would, and then its pin in the project root moves to
    ///   that `main` as `newgit pull <tracker>` moves it, in one commit.
    /// - **Otherwise** they are view commits. The ones that came from here
    ///   are recognised — by id, by the note naming the root commit an
    ///   exported commit stands for, or by a canonical id — and the rest
    ///   come into the project root as ordinary work, with the files of every
    ///   tracker the target withholds put back as their parent had them, to
    ///   be split like any other work.
    ///
    /// Either way, a history adding a file a tracker outside Git owns is
    /// refused before anything moves, and nothing is published: `newgit
    /// merge main` does that.
    pub fn pull_remote(&self, name: &str) -> Result<PullRemoteOutcome> {
        let target = self.export_target(name)?;
        self.prepare_projection()?;
        self.sync_project_root()?;
        if let Some(tracker) = &target.root {
            self.need_history(tracker)?;
        }
        let theirs = self.fetch_target(&target)?.ok_or_else(|| {
            NewgitError::Unsupported(format!(
                "`{}` has no branch `{}` to pull from yet",
                target.name, target.branch
            ))
        })?;
        if let Some(pushed) = self.target_rewritten(&target, Some(&theirs))? {
            // Followed already (a reset, or a pull since), nothing is refused.
            let holds = match &target.root {
                Some(tracker) => {
                    let stands_for =
                        crate::compose::read_root(&self.store.paths().project_root, &pushed)?
                            .filter(|(root, _)| root == tracker)
                            .map_or_else(|| pushed.clone(), |(_, commit)| commit);
                    match self.rooted_ours(tracker)? {
                        Some(ours) => {
                            ours == stands_for || self.source.is_ancestor(&stands_for, &ours)?
                        }
                        None => false,
                    }
                }
                None => true,
            };
            if holds {
                return Err(self.rewritten_error(
                    &target,
                    &pushed,
                    Some(&theirs),
                    None,
                    "Merging it in, as plain `pull --remote` does, would keep them here for \
                     the next export to put back",
                )?);
            }
        }
        match target.root.clone() {
            Some(tracker) => self.pull_rooted(&target, &tracker, &theirs),
            None => self.pull_view(&target, &theirs),
        }
    }

    /// `commit` of `tracker` composed rooted at it, every child included: the
    /// view an export of it sent, which notes each of its commits so a split
    /// finds them again.
    fn compose_rooted(&self, target: &ExportTarget, tracker: &str, commit: &str) -> Result<String> {
        self.compose_rooted_at(&export_ref(&target.name, "pull-base"), tracker, commit)
    }

    /// [`Self::compose_rooted`], composed to ref `at`.
    fn compose_rooted_at(&self, at: &str, tracker: &str, commit: &str) -> Result<String> {
        self.bring_pins(tracker, commit, &BTreeMap::new())?;
        let project = self.store.paths().project_root.clone();
        let everything = |_: &str| true;
        crate::compose::compose(
            &project,
            tracker,
            &[(at.to_owned(), commit.to_owned())],
            &crate::compose::ComposeOptions {
                readable: &everything,
                admit: None,
            },
        )?
        .into_iter()
        .next()
        .and_then(|view| view.tip)
        .ok_or_else(|| {
            NewgitError::Unsupported(format!(
                "`{tracker}` at {} composes to nothing",
                short(commit)
            ))
        })
    }

    /// Split view commit `tip` rooted at `tracker`, as
    /// [`Self::split_view_made`] does rooted at the project's root.
    fn split_rooted(&self, tracker: &str, tip: &str) -> Result<crate::compose::SplitOutcome> {
        let project = self.store.paths().project_root.clone();
        let definitions = self.carved_definitions();
        let audience = |name: &str| {
            definitions
                .iter()
                .find(|definition| definition.name == name)
                .map(|definition| definition.audience.clone())
        };
        Ok(crate::compose::split(
            &project,
            tip,
            &crate::compose::SplitOptions {
                root: tracker,
                bound: &|_| true,
                audience: &audience,
                newgit_made: None,
                need_history: &|tracker| self.need_history(tracker),
                forks_before: &self.fork_records(),
                settled: &[],
            },
        )?)
    }

    fn pull_rooted(
        &self,
        target: &ExportTarget,
        tracker: &str,
        theirs: &str,
    ) -> Result<PullRemoteOutcome> {
        let definition = self
            .carved
            .iter()
            .find(|definition| definition.name == tracker)
            .cloned()
            .ok_or_else(|| {
                NewgitError::Unsupported(format!("`{tracker}` is not a tracker in Git here"))
            })?;
        let ours = self.rooted_ours(tracker)?;
        let rooted = self.rooted_merge(target, tracker, theirs, ours.as_deref())?;
        // A second target, never purged, still has what a reset dropped.
        let mut lines = vec![(tracker, rooted.main.as_str())];
        lines.extend(
            rooted
                .children
                .iter()
                .map(|(child, commit)| (child.as_str(), commit.as_str())),
        );
        self.refuse_pulling_dropped(target, &lines)?;
        // `main` moves with the pin, after the project root has taken it.
        let mut mains: Vec<(String, String)> = if ours.as_deref() != Some(rooted.main.as_str()) {
            vec![(tracker.to_owned(), rooted.main.clone())]
        } else {
            Vec::new()
        };
        mains.extend(rooted.children.iter().cloned());
        let (pinned, view) =
            self.move_pin(None, &definition, &rooted.main, &rooted.from, &mains)?;
        Ok(PullRemoteOutcome {
            target: target.name.clone(),
            url: target.push_url(),
            branch: target.branch.clone(),
            root: Some(tracker.to_owned()),
            commits: rooted.commits,
            merged: rooted.merged,
            pinned,
            view,
        })
    }

    /// Tracker `tracker`'s `main` as published, or as it is here when that
    /// is ahead of it (pulled back before, not merged yet): what a pull from
    /// its rooted target starts from, so a pull again finds nothing.
    fn rooted_ours(&self, tracker: &str) -> Result<Option<String>> {
        let published = self.tracker_branch_commit(tracker, "main")?;
        let here = self
            .source
            .rev_parse(&local_tracker_ref(tracker, "main"))
            .ok();
        Ok(match (&published, &here) {
            (Some(published), Some(here))
                if published != here
                    && (self.source.is_ancestor(published, here)?
                        || self.reset_replaces(tracker, published, here)?) =>
            {
                Some(here.clone())
            }
            (None, Some(here)) => Some(here.clone()),
            _ => published,
        })
    }

    /// What export target `target`, rooted at `tracker`, at `theirs`, makes
    /// of `ours` (the tracker's commit it is pulled into): `ours` fast-
    /// forwarded to the target's commits, or really merged with them as
    /// `newgit merge` would. Moves nothing: the caller decides where the
    /// result lands. Fails, moving nothing, on a real conflict and on a
    /// history adding a file a tracker outside Git owns.
    fn rooted_merge(
        &self,
        target: &ExportTarget,
        tracker: &str,
        theirs: &str,
        ours: Option<&str>,
    ) -> Result<RootedPull> {
        let source = RootedSource::target(target);
        self.rooted_merge_from(&source, tracker, theirs, ours)?
            .map_err(|conflict| {
                NewgitError::Unsupported(format!(
                    "`{tracker}`'s `main` and `{}` on `{}` both moved, and merging them \
                     conflicts ({}), so nothing moved: merge them on the target and pull again",
                    target.branch,
                    target.name,
                    conflict.files.join(", ")
                ))
            })
    }

    /// [`Self::rooted_merge`] from `source`, an export target or an
    /// upstream (#489): a real conflict is returned, not an error, for the
    /// caller to say what to do, or to leave the merge in a workspace.
    pub(crate) fn rooted_merge_from(
        &self,
        source: &RootedSource,
        tracker: &str,
        theirs: &str,
        ours: Option<&str>,
    ) -> Result<std::result::Result<RootedPull, RootedConflict>> {
        let project = self.store.paths().project_root.clone();
        let definition = self
            .carved
            .iter()
            .find(|definition| definition.name == tracker)
            .cloned()
            .ok_or_else(|| {
                NewgitError::Unsupported(format!("`{tracker}` is not a tracker in Git here"))
            })?;
        // A root that mounts trackers in Git is exported as a view, so what
        // comes back is view commits: split, each file goes to the tracker
        // that owns it. Adopted as they are, a change under a child's mount
        // would sit in the parent, hidden by the child.
        let children: Vec<&TrackerDefinition> = self
            .carved
            .iter()
            .filter(|child| child.parent.as_deref() == Some(tracker))
            .collect();
        let exported = match (ours, children.is_empty()) {
            (Some(ours), false) => {
                Some(self.compose_rooted_at(&source.compose_ref, tracker, ours)?)
            }
            _ => None,
        };
        let mut new_args = vec![theirs];
        if let Some(seen) = exported.as_deref().or(ours) {
            new_args.extend(["--not", seen]);
        }
        let all = self.all_definitions();
        if let Some((commit, path, owner)) = crate::compose::find_outside_git_under(
            &project,
            &new_args,
            &[],
            &all,
            Some(&definition.mount),
        )? {
            return Err(outside_git_on_target(&commit, &source.name, &path, &owner));
        }
        let mut count_args = vec!["-C", project.as_str(), "rev-list", "--count"];
        count_args.extend(&new_args);
        let commits: usize = crate::source::run_git_env(&count_args, &[])?
            .trim()
            .parse()
            .unwrap_or(0);
        let from = source.from.clone();
        let mut moved_children: Vec<(String, String)> = Vec::new();
        let split_tip = if children.is_empty() {
            None
        } else {
            let outcome = self.split_rooted(tracker, theirs)?;
            for child in self.carved.iter().filter(|child| child.name != tracker) {
                if let Some(commit) = outcome.index.get(&child.name)
                    && !self.local_main_has(&child.name, commit)?
                {
                    moved_children.push((child.name.clone(), commit.clone()));
                }
            }
            Some(outcome.root)
        };
        let theirs = split_tip.as_deref().unwrap_or(theirs);
        let (main, merged) = match ours {
            None => (theirs.to_owned(), false),
            Some(ours) if ours == theirs || self.source.is_ancestor(theirs, ours)? => {
                (ours.to_owned(), false)
            }
            Some(ours) if self.source.is_ancestor(ours, theirs)? => (theirs.to_owned(), false),
            Some(ours) => match self.merge_pulled(ours, theirs, &format!("Merge {from}"))? {
                Ok(merged) => (merged, true),
                Err(files) => {
                    return Ok(Err(RootedConflict {
                        files,
                        tip: theirs.to_owned(),
                        commits,
                        children: moved_children,
                    }));
                }
            },
        };
        Ok(Ok(RootedPull {
            tip: theirs.to_owned(),
            main,
            merged,
            commits,
            children: moved_children,
            from,
        }))
    }

    fn pull_view(&self, target: &ExportTarget, theirs: &str) -> Result<PullRemoteOutcome> {
        let project = self.store.paths().project_root.clone();
        let branch = self.project_branch().ok_or_else(|| {
            NewgitError::Unsupported("the project root has no branch of its own".to_owned())
        })?;
        let branch_ref = format!("refs/heads/{branch}");
        let head = self.source.rev_parse(&branch_ref)?;
        let outcome = |commits: usize, merged: bool, view: Option<String>| PullRemoteOutcome {
            target: target.name.clone(),
            url: target.push_url(),
            branch: target.branch.clone(),
            root: None,
            commits,
            merged,
            pinned: 0,
            view,
        };
        if theirs == head || self.source.is_ancestor(theirs, &head)? {
            return Ok(outcome(0, false, None));
        }

        // What the target has that no ref of ours reaches, oldest first.
        let upstream = export_ref(&target.name, "upstream");
        let walk: Vec<String> = crate::source::run_git_env(
            &[
                "-C",
                project.as_str(),
                "rev-list",
                "--topo-order",
                "--reverse",
                theirs,
                "--not",
                &format!("--exclude={upstream}"),
                "--all",
            ],
            &[],
        )?
        .lines()
        .map(ToOwned::to_owned)
        .collect();
        let mut recognise = Recognise::new(&project, &self.root.name)?;
        let withheld: Vec<TrackerDefinition> = self
            .carved
            .iter()
            .filter(|definition| export_reason(target, definition) == ExportReason::Withheld)
            .cloned()
            .collect();
        let mapped =
            crate::compose::bring_in(&project, &target.name, &walk, &withheld, &mut |id| {
                recognise.view_of(self, id)
            })?;
        let tip = match mapped.get(theirs) {
            Some(tip) => tip.clone(),
            None => recognise
                .view_of(self, theirs)?
                .unwrap_or_else(|| theirs.to_owned()),
        };
        if tip == head || self.source.is_ancestor(&tip, &head)? {
            return Ok(outcome(0, false, None));
        }
        let all = self.all_definitions();
        if let Some((commit, path, owner)) =
            crate::compose::find_outside_git(&project, &[&tip, "--not", &head], &[], &all)?
        {
            return Err(outside_git_on_target(&commit, &target.name, &path, &owner));
        }
        let commits: usize = crate::source::run_git_env(
            &[
                "-C",
                project.as_str(),
                "rev-list",
                "--count",
                &tip,
                "--not",
                &head,
            ],
            &[],
        )?
        .trim()
        .parse()
        .unwrap_or(0);
        let (new_head, merged) = if self.source.is_ancestor(&head, &tip)? {
            (tip, false)
        } else {
            match self.merge_commits(
                &head,
                &tip,
                &format!("Merge {} {}", recorded_source(&target.url), target.branch),
            )? {
                Ok(merged) => (merged, true),
                Err(files) => {
                    return Err(NewgitError::Unsupported(format!(
                        "the project root and `{}` on `{}` both moved, and merging them conflicts \
                         ({}), so nothing moved: `git pull {} {}` in the project root resolves \
                         it by hand",
                        target.branch,
                        target.name,
                        files.join(", "),
                        target.push_url(),
                        target.branch
                    )));
                }
            }
        };
        // The target's view may pin a line a reset dropped (a second
        // target, never purged): judged by every pin the pull moves.
        if self.has_resets() {
            let before = crate::compose::index(&project, &self.root.name, &head)?;
            let after = crate::compose::index(&project, &self.root.name, &new_head)?;
            let moved: Vec<(&str, &str)> = after
                .iter()
                .filter(|(tracker, commit)| before.get(*tracker) != Some(*commit))
                .map(|(tracker, commit)| (tracker.as_str(), commit.as_str()))
                .collect();
            self.refuse_pulling_dropped(target, &moved)?;
        }
        let checked_out = crate::source::run_git_env(
            &["-C", project.as_str(), "symbolic-ref", "-q", "HEAD"],
            &[],
        )
        .is_ok_and(|current| current.trim() == branch_ref);
        if checked_out {
            crate::source::run_git_env(
                &[
                    "-C",
                    project.as_str(),
                    "merge",
                    "--ff-only",
                    "-q",
                    &new_head,
                ],
                &[],
            )
            .map_err(|error| {
                NewgitError::Unsupported(format!(
                    "the project root could not take what `{}` has (uncommitted changes in the \
                     way?): {error}",
                    target.name
                ))
            })?;
        } else {
            self.source.update_ref(&branch_ref, &new_head)?;
        }
        Ok(outcome(commits, merged, Some(new_head)))
    }

    /// Whether tracker `tracker`'s `main` here already holds `commit`.
    fn local_main_has(&self, tracker: &str, commit: &str) -> Result<bool> {
        self.local_branch_has(tracker, "main", commit)
    }

    /// Whether tracker `tracker`'s branch `branch` here has `commit`.
    fn local_branch_has(&self, tracker: &str, branch: &str, commit: &str) -> Result<bool> {
        match self.source.rev_parse(&local_tracker_ref(tracker, branch)) {
            Ok(here) => Ok(here == commit || self.source.is_ancestor(commit, &here)?),
            Err(_) => Ok(false),
        }
    }

    /// Every export target, as the trackers' definitions declare them.
    fn export_targets(&self) -> Result<Vec<ExportTarget>> {
        if self
            .root
            .export
            .contains(&crate::export_target::ExportEntry::Inherit)
        {
            return Err(NewgitError::InvalidDefinition {
                kind: "tracker",
                name: self.root.name.clone(),
                reason: "`export = \"inherit\"` takes the parent's export, and root has no \
                         parent: give it a URL, or leave `export` out"
                    .to_owned(),
            });
        }
        let targets = crate::export_target::resolve_targets(&self.all_definitions())?;
        if let Some((target, origin)) = self.target_at_origin(&targets)? {
            return Err(self.target_at_origin_error(target, &origin));
        }
        Ok(targets)
    }

    /// Why export target `target` may not be the store's `origin` (at
    /// `origin`), and what to do instead.
    fn target_at_origin_error(&self, target: &ExportTarget, origin: &str) -> NewgitError {
        NewgitError::InvalidDefinition {
            kind: "tracker",
            name: crate::tracker::tracker_path(target.declared_by()),
            reason: format!(
                "`export` pushes to {}, which is the project's own `{PUBLISH_REMOTE}` \
                 ({origin}). A push from a workspace goes to `{PUBLISH_REMOTE}` as it is, \
                 uncomposed and unchecked, so the target would get commits an export never \
                 sends there (a tracker withheld from it, a commit purged from it by a \
                 force-push); nothing was pushed. Export to a repository of its own, or point \
                 `{PUBLISH_REMOTE}` elsewhere (`git -C {} remote set-url {PUBLISH_REMOTE} \
                 <url>`)",
                target.url,
                self.store.paths().project_root,
            ),
        }
    }

    /// The first of `targets` that is the same repository as the store's
    /// `origin` (fetched from or pushed to), with that `origin` URL. Each
    /// is compared as written and as Git would use it (`insteadOf`
    /// applied), so a rewrite of one to the other is seen too.
    fn target_at_origin<'a>(
        &self,
        targets: &'a [ExportTarget],
    ) -> Result<Option<(&'a ExportTarget, String)>> {
        let root = self.store.paths().project_root.clone();
        let git = |args: &[&str]| {
            let mut full = vec!["-C", root.as_str()];
            full.extend_from_slice(args);
            crate::source::run_git_env(&full, &[])
                .ok()
                .map(|out| out.trim().to_owned())
                .filter(|out| !out.is_empty())
        };
        let mut known = self
            .origin_spellings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if known.is_none() {
            let mut origins: Vec<String> = git(&["config", "--get", "remote.origin.url"])
                .into_iter()
                .collect();
            for push in [false, true] {
                origins.extend(self.source.remote_url(PUBLISH_REMOTE, push)?);
            }
            *known = Some(OriginSpellings {
                origins,
                urls: BTreeMap::new(),
            });
        }
        let Some(known) = known.as_mut() else {
            return Ok(None);
        };
        if known.origins.is_empty() {
            return Ok(None);
        }
        for target in targets {
            let url = target.push_url();
            known
                .urls
                .entry(url)
                .or_insert_with_key(|url| git(&["ls-remote", "--get-url", "--", url]));
        }
        let origins = &known.origins;
        Ok(targets.iter().find_map(|target| {
            let spellings: Vec<String> = [
                Some(target.url.clone()),
                known.urls.get(&target.push_url()).cloned().flatten(),
            ]
            .into_iter()
            .flatten()
            .collect();
            origins
                .iter()
                .find(|origin| {
                    spellings
                        .iter()
                        .any(|spelling| crate::export_target::same_repository(spelling, origin))
                })
                .map(|origin| (target, origin.clone()))
        }))
    }

    /// `"inherit"` follows the parent wherever it ships, whoever reads it
    /// there, so it reaches no further than the parent's audience: a child
    /// whose audience is narrower than the tracker declaring the target would
    /// be sent past it. So: refused, naming the child. And a view rooted at a
    /// tracker lacks the files of a tracker mounted inside it that another
    /// tracker defines, which could never inherit its export: refused too,
    /// rather than losing them without a word.
    fn refuse_narrower_children(
        &self,
        target: &ExportTarget,
        trackers: &[ExportedTracker],
    ) -> Result<()> {
        let root = target.declared_by();
        if target.root.is_some()
            && let Some(at) = self
                .carved
                .iter()
                .find(|definition| definition.name == root)
                .map(|definition| definition.mount.clone())
            && let Some(inside) = trackers.iter().find(|tracker| {
                tracker.reason == ExportReason::Withheld
                    && !descends_from(&tracker.name, root)
                    && self.carved.iter().any(|definition| {
                        definition.name == tracker.name
                            && definition.mount != at
                            && definition.mount.starts_with(&at)
                    })
            })
        {
            return Err(NewgitError::Unsupported(format!(
                "`{}` is rooted at `{root}`, and `{}` is mounted inside it but belongs to another \
                 tracker, so exporting would lose its files. Nothing was exported",
                target.name,
                crate::tracker::tracker_path(&inside.name)
            )));
        }
        let Some(root_audience) = trackers
            .iter()
            .find(|tracker| tracker.name == root)
            .map(|tracker| tracker.audience.as_str())
        else {
            return Ok(());
        };
        for child in trackers
            .iter()
            .filter(|tracker| tracker.reason == ExportReason::Inherited)
        {
            if child.audience != root_audience && child.audience != "public" {
                let child = crate::tracker::tracker_path(&child.name);
                return Err(NewgitError::Unsupported(format!(
                    "`{}` is declared by `{}` (audience {root_audience}), and `{child}` (audience \
                     {}) inherits it, so exporting would send `{child}` past its audience. Nothing \
                     was exported. Give `{child}` the audience `{root_audience}`, or drop its \
                     `export = \"inherit\"`",
                    target.name,
                    crate::tracker::tracker_path(root),
                    trackers
                        .iter()
                        .find(|tracker| crate::tracker::tracker_path(&tracker.name) == child)
                        .map_or("", |tracker| tracker.audience.as_str()),
                )));
            }
        }
        Ok(())
    }

    /// Compose `list` (tracker → commit) as `target` sees it — its trackers
    /// only — at `refs/newgit/exports/<target>/<branch>`. Nothing is pushed:
    /// [`Self::refuse_new_outside_git`] judges what a push would send, a
    /// file a tracker outside Git owns and a commit a reset dropped alike.
    fn compose_export(
        &self,
        target: &ExportTarget,
        list: &BTreeMap<String, String>,
        branch: &str,
    ) -> Result<(Vec<ExportedTracker>, ComposedExport)> {
        let code = self.carved_definitions();
        let trackers: Vec<ExportedTracker> = code
            .iter()
            .map(|definition| ExportedTracker {
                name: definition.name.clone(),
                audience: definition.audience.clone(),
                reason: export_reason(target, definition),
                commit: list.get(&definition.name).cloned(),
                unmerged: false,
            })
            .collect();
        let shipped: BTreeSet<String> = trackers
            .iter()
            .filter(|tracker| tracker.reason != ExportReason::Withheld)
            .map(|tracker| tracker.name.clone())
            .collect();
        let root_name = target.declared_by().to_owned();
        let Some(root_commit) = list.get(&root_name) else {
            return Err(NewgitError::Unsupported(format!(
                "nothing to export to `{}`: `{}` has no history on `{branch}` yet",
                target.name,
                crate::tracker::tracker_path(&root_name)
            )));
        };
        if target.root.is_some() {
            // Rooted there, its history is the view's shape.
            self.need_history(&root_name)?;
        }
        self.refuse_narrower_children(target, &trackers)?;

        self.bring_pins(&root_name, root_commit, &BTreeMap::new())?;
        let root = self.store.paths().project_root.clone();
        let may_ship = |tracker: &str| shipped.contains(tracker);
        let view = crate::compose::compose(
            &root,
            &root_name,
            &[(export_ref(&target.name, branch), root_commit.clone())],
            &crate::compose::ComposeOptions {
                readable: &may_ship,
                admit: None,
            },
        )?
        .into_iter()
        .next()
        .unwrap_or(crate::compose::View {
            tip: None,
            commits: 0,
        });
        let tip = view.tip.ok_or_else(|| {
            NewgitError::Unsupported(format!(
                "nothing to export to `{}`: its trackers' histories are empty",
                target.name
            ))
        })?;
        Ok((
            trackers,
            ComposedExport {
                tip,
                commits: view.commits,
            },
        ))
    }

    /// An instance's branch pushed to `target`, cleared first as every push
    /// to a target is ([`Self::clear_push`]), and whether it replaced what
    /// was there. A lease fails when the target no longer has
    /// the branch at all (a pull request closed with its branch deleted): it
    /// is then pushed as new, which fails in turn if someone made it again
    /// meanwhile. A push the target refused is [`branch_refused`], which
    /// `recorded` (newgit has a record of its last push there) words.
    fn push_branch_export(
        &self,
        target: &ExportTarget,
        tip: &str,
        branch: &BranchInstance,
        how: PushExport<'_>,
        recorded: bool,
    ) -> Result<bool> {
        let name = branch.source_ref.as_str();
        let refused = |unchecked: Option<String>| {
            branch_refused(branch, &target.name, recorded, unchecked.as_deref())
        };
        let push = |how: PushExport<'_>| {
            let cleared =
                self.clear_push(target, tip, Pushing::Branch(branch), how, PutBack::Never)?;
            self.push_cleared(cleared)
        };
        match push(how) {
            Ok(()) => return Ok(matches!(how, PushExport::Replacing(_))),
            Err(error) if !is_rejected(&error) => return Err(error),
            Err(_) if !matches!(how, PushExport::Replacing(_)) => return Err(refused(None)),
            Err(_) => {}
        }
        let head = format!("refs/heads/{name}");
        let listed = match crate::source::run_git_env(
            &[
                "-C",
                self.store.paths().project_root.as_str(),
                "ls-remote",
                "--",
                &target.push_url(),
                &head,
            ],
            &[],
        ) {
            Ok(listed) => listed,
            Err(error) => return Err(refused(Some(error.to_string()))),
        };
        if listed
            .lines()
            .any(|line| line.split_once('\t').is_some_and(|(_, name)| name == head))
        {
            return Err(refused(None));
        }
        match push(PushExport::Onto) {
            Ok(()) => Ok(false),
            Err(error) if is_rejected(&error) => Err(refused(None)),
            Err(error) => Err(error),
        }
    }

    /// Refuse to replace `recorded`, what newgit last put on `target` for
    /// `branch`, when composing its root commit for `target` now gives
    /// another commit: the target's tracker set changed, so every commit of
    /// the branch there would change with it, and `main`'s export needs
    /// `--force` for that. Refused too when that cannot be told.
    fn refuse_recomposed(
        &self,
        target: &ExportTarget,
        branch: &BranchInstance,
        recorded: &str,
    ) -> Result<()> {
        let project = self.store.paths().project_root.clone();
        // One per instance: two instances may heal on one target at once.
        let scratch = format!("replacing/{}", branch.slug);
        let again = crate::compose::read_root(&project, recorded)?
            .filter(|(tracker, _)| tracker == target.declared_by())
            .map(|(tracker, root)| {
                let composed =
                    self.compose_export(target, &BTreeMap::from([(tracker, root)]), &scratch);
                let _ = self.source.delete_ref(&export_ref(&target.name, &scratch));
                composed
            })
            .transpose()?;
        if again.is_some_and(|(_, view)| view.tip == recorded) {
            return Ok(());
        }
        Err(NewgitError::Unsupported(format!(
            "`{}` on `{}` no longer descends from what newgit last put there, and its \
             trackers are not the ones that composed that, so every commit there would change. \
             It was left as it is: `newgit export {} --remote {} --force` replaces it",
            branch.source_ref, target.name, branch.name, target.name
        )))
    }

    /// After a push from instance `branch` reached its remote: its branch,
    /// composed as each `branches = true` target sees it, pushed there too,
    /// and recorded in the workspace as `refs/remotes/<target>/<branch>` —
    /// the commit the target now really holds, so `gh` can tell whether the
    /// agent's `HEAD` is on it. A failure is reported per target; the push
    /// itself already succeeded.
    ///
    /// When what goes there now does not descend from what newgit last put
    /// there (`refs/newgit/exports/<target>/pushed-branches/<slug>`, written
    /// only once a push succeeded) — the instance's commits were split again,
    /// onto the root commits the remote made (*One commit, one root commit*) —
    /// the branch is replaced, with that record as the lease: only while the
    /// target still holds exactly it, so a commit anyone else pushed there is
    /// never thrown away. Not when the target's tracker set changed since,
    /// which `--force` is for, as it is for `main`. A branch the target no
    /// longer has is pushed again. A force-push from the workspace replaces
    /// it over the record too, whatever composes there, and never without
    /// one: only [`BranchOver::Force`] replaces it whatever it holds.
    fn export_instance(
        &self,
        branch: &BranchInstance,
        head: &str,
        over: BranchOver,
        split: Option<BTreeMap<String, String>>,
    ) -> Vec<BranchExport> {
        let targets = match self.export_targets() {
            Ok(targets) => targets,
            Err(error) => {
                return vec![BranchExport {
                    target: String::new(),
                    url: String::new(),
                    repo: String::new(),
                    gh_resolved: false,
                    holds_work: false,
                    branch: branch.source_ref.clone(),
                    result: Err(error.to_string()),
                }];
            }
        };
        let routing = self.route_branch(branch, &targets);
        // Where the work goes, and wherever newgit has put this branch
        // before: a reset (and force-push) that took the work away still has
        // to reach a target holding the old branch, or a pull request there
        // could merge what was discarded. A target never exported to has no
        // record, so a branch of nothing still goes nowhere (#495).
        let mut exporting = routing.exporting.clone();
        let mut by_record: Vec<(&ExportTarget, String)> = Vec::new();
        for target in targets.iter().filter(|target| target.branches) {
            if !exporting.iter().any(|known| known.name == target.name)
                && let Ok(record) = self
                    .source
                    .rev_parse(&pushed_branch_ref(&target.name, &branch.slug))
            {
                by_record.push((target, record));
            }
        }
        // What `head` was split into when the caller says, the instance's
        // tracker branches otherwise.
        let from_branches = split.is_none();
        let mut list = split.unwrap_or_default();
        for definition in self
            .carved_definitions()
            .into_iter()
            .filter(|_| from_branches && !(exporting.is_empty() && by_record.is_empty()))
        {
            let commit = [format!("instances/{}", branch.slug), "main".to_owned()]
                .iter()
                .find_map(|name| {
                    self.source
                        .rev_parse(&local_tracker_ref(&definition.name, name))
                        .ok()
                });
            if let Some(commit) = commit {
                list.insert(definition.name.clone(), commit);
            }
        }
        // A target here only by its record goes on getting the branch while
        // what newgit put there is not inside the view about to go there: a
        // reset took commits out of it. Merged, or a branch of nothing from
        // before #495, it is inside, and the instance stops exporting there.
        // Told by the record's compose note when it has one, which costs no
        // compose; otherwise by composing (below).
        let mut undecided = BTreeSet::new();
        for (target, record) in &by_record {
            match self.record_inside_view(target, record, &list) {
                Some(true) => {}
                Some(false) => exporting.push(target),
                None => {
                    undecided.insert(target.name.clone());
                    exporting.push(target);
                }
            }
        }
        let exports: Vec<BranchExport> = exporting
            .iter()
            .filter_map(|target| {
                // `Ok(None)`: the record is inside the view, nothing to push.
                let result = (|| {
                    // What newgit last put there, by its own record. Never
                    // what a fetch of the target says it holds: that is
                    // anyone's, and a lease on it protects nothing.
                    let pushed_ref = pushed_branch_ref(&target.name, &branch.slug);
                    let recorded = self.source.rev_parse(&pushed_ref).ok();
                    let (trackers, view) =
                        self.compose_export(target, &list, &format!("instances/{}", branch.slug))?;
                    if undecided.contains(&target.name)
                        && let Some(recorded) = &recorded
                        && (*recorded == view.tip
                            || self.source.is_ancestor(recorded, &view.tip)?)
                    {
                        // The very view: composed for today's set, so it is
                        // noted, and the next push needs no compose to tell.
                        if *recorded == view.tip {
                            let _ = self.note_shipped(target, recorded);
                        }
                        return Ok(None);
                    }
                    let behind = match &recorded {
                        Some(recorded) => {
                            *recorded != view.tip
                                && !self.source.is_ancestor(recorded, &view.tip)?
                        }
                        None => false,
                    };
                    let how = match (over, recorded.as_deref()) {
                        (BranchOver::Force, _) => PushExport::Force,
                        (_, Some(recorded)) if behind => {
                            // A force-push here rewrote the branch on purpose,
                            // so a changed tracker set changes it too.
                            if over == BranchOver::Push {
                                self.refuse_recomposed(target, branch, recorded)?;
                            }
                            PushExport::Replacing(recorded)
                        }
                        _ => PushExport::Onto,
                    };
                    let replaced = self.push_branch_export(
                        target,
                        &view.tip,
                        branch,
                        how,
                        recorded.is_some(),
                    )?;
                    self.source.update_ref(&pushed_ref, &view.tip)?;
                    // Without it, composing decides next time: never fatal.
                    let _ = self.note_shipped(target, &view.tip);
                    self.record_branch_export(branch, target, &view.tip, view.tip == head)?;
                    Ok::<_, NewgitError>(Some(BranchExported {
                        replaced,
                        same_commits: view.tip == head,
                        withheld: trackers
                            .into_iter()
                            .filter(|tracker| tracker.reason == ExportReason::Withheld)
                            .map(|tracker| tracker.name)
                            .collect(),
                    }))
                })();
                let result = match result {
                    Ok(None) => return None,
                    Ok(Some(exported)) => Ok(exported),
                    Err(error) => Err(error),
                };
                Some(BranchExport {
                    target: target.name.clone(),
                    url: target.push_url(),
                    repo: target.url.clone(),
                    gh_resolved: routing.resolved == Some(target.name.as_str()),
                    holds_work: routing
                        .exporting
                        .iter()
                        .any(|known| known.name == target.name),
                    branch: branch.source_ref.clone(),
                    result: result.map_err(|error| error.to_string()),
                })
            })
            .collect();
        // The work is split into trackers by now, so this is where `gh`
        // learns which target it belongs to.
        if branch.remote.is_some() {
            let _ = self.point_gh(branch, &targets, routing.resolved);
        }
        exports
    }

    /// Whether `record`, what newgit last put on `target` as an instance's
    /// branch, is inside the view of it `list` composes to, told without
    /// composing: by the root commit the record was composed from (its
    /// compose note), which is inside exactly when it is an ancestor of the
    /// root commit `list` has for the target. Composing is deterministic,
    /// one root commit to one view commit, so that is the record being an
    /// ancestor of the view, but only while the target ships the trackers it
    /// shipped when the record was made ([`Self::note_shipped`]): with
    /// another set, every commit of the view changes (`refuse_recomposed`).
    /// None when the record has no note here of either kind, names another
    /// root, or was composed for another set: composing decides then.
    fn record_inside_view(
        &self,
        target: &ExportTarget,
        record: &str,
        list: &BTreeMap<String, String>,
    ) -> Option<bool> {
        let root_name = target.declared_by();
        let now = list.get(root_name)?;
        if self.noted_shipped(record)? != self.shipped_set(target) {
            return None;
        }
        let project = &self.store.paths().project_root;
        let (noted_by, noted) = crate::compose::read_root(project, record).ok()??;
        if noted_by != root_name {
            return None;
        }
        Some(noted == *now || self.source.is_ancestor(&noted, now).ok()?)
    }

    /// What `target` ships now, as [`Self::compose_export`] decides it: each
    /// tracker in Git and why it is or is not shipped, one per line, sorted.
    fn shipped_set(&self, target: &ExportTarget) -> String {
        let mut lines: Vec<String> = self
            .carved_definitions()
            .iter()
            .map(|definition| {
                format!(
                    "{} {:?}",
                    definition.name,
                    export_reason(target, definition)
                )
            })
            .collect();
        lines.sort();
        lines.join("\n")
    }

    /// Note on `record`, an instance's branch as just exported to `target`,
    /// the set of trackers it was composed for ([`Self::shipped_set`]), so
    /// [`Self::record_inside_view`] can tell when that set changed.
    fn note_shipped(&self, target: &ExportTarget, record: &str) -> Result<()> {
        let project = self.store.paths().project_root.clone();
        crate::source::run_git_env(
            &[
                "-C",
                project.as_str(),
                "notes",
                "--ref",
                SHIPPED_NOTES_REF,
                "add",
                "-f",
                "-m",
                &self.shipped_set(target),
                record,
            ],
            &[],
        )
        .map(drop)
    }

    /// The set [`Self::note_shipped`] noted on `record`; None without one.
    fn noted_shipped(&self, record: &str) -> Option<String> {
        let project = self.store.paths().project_root.clone();
        crate::source::run_git_env(
            &[
                "-C",
                project.as_str(),
                "notes",
                "--ref",
                SHIPPED_NOTES_REF,
                "show",
                record,
            ],
            &[],
        )
        .ok()
        .map(|text| text.trim().to_owned())
    }

    /// Record in `branch`'s workspace, as `refs/remotes/<target>/<branch>`,
    /// that `target` holds `tip` there, for `gh`. When `tip` is the
    /// workspace's own commit (`same`), a ref move. Otherwise its commits are
    /// the target's own, fetched on top of the target's `main`, which every
    /// checkpoint brings into the workspace ([`Self::route_export_remotes`]),
    /// so the fetch is the export's new commits. Never into a workspace that
    /// left out the tracker the target is rooted at: that `main` is not
    /// there, and the fetch would be the tracker's whole history as exported
    /// (281,000 objects for t3code). Routing sends no branch there now
    /// ([`Self::touched_trackers`]); this holds even if it did.
    fn record_branch_export(
        &self,
        branch: &BranchInstance,
        target: &ExportTarget,
        tip: &str,
        same: bool,
    ) -> Result<()> {
        let workspace = branch.workspace_path.as_str();
        let remote_ref = format!("refs/remotes/{}/{}", target.name, branch.source_ref);
        if same {
            return crate::source::run_git_env(
                &["-C", workspace, "update-ref", &remote_ref, tip],
                &[],
            )
            .map(drop);
        }
        if target
            .root
            .as_ref()
            .is_some_and(|root| branch.dropped.contains(root))
        {
            return Ok(());
        }
        crate::source::run_git_env(
            &[
                "-C",
                workspace,
                "fetch",
                "--quiet",
                "--no-tags",
                self.store.paths().project_root.as_str(),
                &format!(
                    "+{}:{remote_ref}",
                    export_ref(&target.name, &format!("instances/{}", branch.slug)),
                ),
            ],
            &[],
        )
        .map(drop)
    }

    /// Export instance `instance`'s branch to target `name` again, as its
    /// `git push` does once the push has reached the remote: the branch as
    /// last pushed, not whatever the workspace has since, because a mirror
    /// holds what `git push` sent. For an export that failed, and for a branch
    /// whose commits there were built on a copy of what the target's `main`
    /// already has (*One commit, one root commit*), whose tracker branches
    /// here heal with it. Nothing in the workspace moves but its record of
    /// what the target holds. `force` replaces whatever the target's branch
    /// holds, as `main`'s `--force` does.
    pub fn export_branch_to_remote(
        &self,
        instance: &str,
        name: &str,
        force: bool,
    ) -> Result<BranchExport> {
        self.refuse_unlinked()?;
        self.require_resolvable_graph()?;
        let (_lock, branch) = self.locked_branch(instance)?;
        let target = self.export_target(name)?;
        if !target.branches {
            return Err(NewgitError::Unsupported(format!(
                "`{name}` takes no branches, only `main` (`newgit export --remote {name}`): \
                 `branches = true` in the `export` that declares it sends each instance's \
                 branch there too"
            )));
        }
        let outbox = self.outbox();
        let pushed = crate::source::run_git_env(
            &[
                "-C",
                outbox.as_str(),
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{}^{{commit}}", branch.source_ref),
            ],
            &[],
        )
        .map(|pushed| pushed.trim().to_owned())
        .map_err(|_| {
            NewgitError::Unsupported(format!(
                "`{}` has not been pushed yet, so there is nothing of it to export: `git push \
                 origin {}` in its workspace pushes and exports it",
                branch.name, branch.source_ref
            ))
        })?;
        self.prepare_projection()?;
        // The instance's own tracker branches first, split again where they
        // stand (its last checkpoint, which may be ahead of the push), so they
        // heal as the branch there does, and a merge of it brings no copy.
        let root_ref = local_tracker_ref(&self.root.name, &format!("instances/{}", branch.slug));
        let standing = self.source.rev_parse(&root_ref).ok().and_then(|root| {
            let mut objects =
                crate::objects::Objects::open(&self.store.paths().project_root).ok()?;
            crate::compose::parse_split(&objects.commit(&root).ok()?.message)
                .map(|split| split.source)
        });
        if let Some(standing) = standing {
            self.split_instance(&branch.slug, &standing)?;
        }
        self.learn_before_split(&branch, &pushed);
        let split = self.split_view(&pushed, &branch.dropped)?.index;
        let over = if force {
            BranchOver::Force
        } else {
            BranchOver::Push
        };
        self.export_instance(&branch, &pushed, over, Some(split))
            .into_iter()
            .find(|export| export.target == name)
            .ok_or_else(|| {
                NewgitError::Unsupported(format!(
                    "`{}` holds nothing `{name}` ships, so it is not exported there",
                    branch.source_ref
                ))
            })
    }

    /// Record one coherent snapshot across source, trackers, and resources.
    pub fn checkpoint(&self, instance: &str, message: Option<&str>) -> Result<CheckpointOutcome> {
        self.require_resolvable_graph()?;
        let (_lock, mut branch) = self.locked_branch(instance)?;
        self.checkpoint_branch(&mut branch, message, CheckpointReason::Explicit)
    }

    /// Where a `git push` from a workspace publishes: the store's own
    /// `origin`, the project's real remote. `None` when there is none.
    pub fn publish_url(&self) -> Result<Option<String>> {
        self.source.remote_url(PUBLISH_REMOTE, true)
    }

    /// An unlinked copy acts as a project with no remote, but it may not
    /// export: its root is the mirror's own history, so a forced export
    /// would rewrite the mirror's ids.
    fn refuse_unlinked(&self) -> Result<()> {
        match &self.unlinked {
            Some(project) => Err(NewgitError::Unsupported(format!(
                "this copy is not linked to `{project}`, so it may not export to that project's \
                 targets: once you are logged in and a member, `newgit init` joins it"
            ))),
            None => Ok(()),
        }
    }

    /// The export target a mirror at `url` is: the one pushing there, or
    /// failing that the first that is not rooted. What to name when saying
    /// how its commits land.
    pub fn mirror_target(&self, url: &str) -> Option<String> {
        let targets = self.export_targets().ok()?;
        let bare = |text: &str| {
            text.trim_end_matches('/')
                .trim_end_matches(".git")
                .to_owned()
        };
        targets
            .iter()
            .find(|target| bare(&target.push_url()) == bare(url))
            .or_else(|| targets.iter().find(|target| target.root.is_none()))
            .map(|target| target.name.clone())
    }

    /// The commits of `repo`'s `HEAD` and its branch `branch` that this
    /// project's `branch` does not contain, as [`Self::pull_view`] tells:
    /// a commit counts as contained when its id is here, or it is what an
    /// export target's view of a commit here is, or notes or a
    /// `Newgit-Split` trailer say it came from here. A clone of a mirror
    /// withholding a tracker has other ids than the view, and all of them
    /// are the project's. Returns their ids.
    pub fn commits_not_in(&self, repo: &Utf8Path, branch: &str) -> Result<Vec<String>> {
        let project = self.store.paths().project_root.clone();
        let git = |args: &[&str]| {
            let mut full = vec!["-C", project.as_str()];
            full.extend_from_slice(args);
            crate::source::run_git_env(&full, &[])
        };
        const LOCAL: &str = "refs/newgit/join";
        let mut refspecs = vec![format!("+HEAD:{LOCAL}/head")];
        if crate::source::run_git_env(
            &[
                "-C",
                repo.as_str(),
                "rev-parse",
                "-q",
                "--verify",
                &format!("refs/heads/{branch}"),
            ],
            &[],
        )
        .is_ok()
        {
            refspecs.push(format!("+refs/heads/{branch}:{LOCAL}/branch"));
        }
        let mut fetch = vec!["fetch", "--quiet", "--no-tags", "--", repo.as_str()];
        fetch.extend(refspecs.iter().map(String::as_str));
        git(&fetch)?;

        // A target's view of each commit, and the notes that say what it is.
        let main = self
            .source
            .rev_parse(&local_tracker_ref(&self.root.name, "main"))?;
        let list = crate::compose::index(&project, &self.root.name, &main)?;
        for target in self.export_targets().unwrap_or_default() {
            if target.root.is_none() {
                // One that cannot compose has no commits to recognise.
                let _ = self.compose_export(&target, &list, PROJECT_ROOT_INSTANCE);
            }
        }

        let walk = git(&[
            "rev-list",
            &format!("--glob={LOCAL}/*"),
            "--not",
            &format!("--exclude={LOCAL}/*"),
            "--all",
        ])?;
        let mut recognise = Recognise::new(&project, &self.root.name)?;
        let mut foreign = Vec::new();
        for commit in walk.lines().map(str::trim).filter(|line| !line.is_empty()) {
            if recognise.view_of(self, commit)?.is_none() {
                foreign.push(commit.to_owned());
            }
        }
        for name in ["head", "branch"] {
            let _ = self.source.delete_ref(&format!("{LOCAL}/{name}"));
        }
        Ok(foreign)
    }

    /// The first half of a `git push` from a workspace, run before Git
    /// advertises anything to the pusher: bring the outbox up to date with
    /// the real remote, so the pushing Git decides fast-forward, and checks
    /// `--force-with-lease`, against what that remote has right now.
    /// Returns the outbox, for `git receive-pack` to serve.
    ///
    /// On a newgit remote there is nothing to mirror: a push publishes the
    /// instance's work into its trackers' forks, not one history somewhere.
    pub fn serve_push(&self, instance: &str) -> Result<Utf8PathBuf> {
        if instance == PROJECT_ROOT_INSTANCE {
            return self.serve_project_push();
        }
        let branch = self.store.find_branch(instance)?;
        let outbox = self.outbox();
        self.source.ensure_outbox(&outbox)?;
        if branch.remote.is_none() || self.remote.is_none() {
            GitSource::sync_outbox(&outbox, &self.require_publish_url()?, None)?;
        }
        Ok(outbox)
    }

    /// A push from the project root. The outbox holds no `main`, so Git
    /// always hands the push over: `Everything up-to-date` would end a retry
    /// after a failed export before it reached newgit.
    fn serve_project_push(&self) -> Result<Utf8PathBuf> {
        let outbox = self.outbox();
        self.ensure_push_route(&outbox)?;
        // Nor any tag: a tag pushed before, again after a target refused it,
        // would be `up-to-date` and never reach the hook.
        if let Ok(tags) = crate::source::run_git_env(
            &[
                "-C",
                outbox.as_str(),
                "for-each-ref",
                "--format=delete %(refname)",
                "refs/tags/",
            ],
            &[],
        ) && !tags.is_empty()
        {
            let _ = crate::source::run_git_stdin(
                &["-C", outbox.as_str(), "update-ref", "--stdin"],
                format!("{tags}\n").as_bytes(),
            );
        }
        if let Some(branch) = self.project_branch() {
            let _ = crate::source::run_git_env(
                &[
                    "-C",
                    outbox.as_str(),
                    "update-ref",
                    "-d",
                    &format!("refs/heads/{branch}"),
                ],
                &[],
            );
        }
        Ok(outbox)
    }

    /// A `git push` of the project root's branch: what `newgit merge main`
    /// and then `newgit export --remote <target>` do by hand, for each
    /// target whose view of `main` is not what was last pushed there, each
    /// getting only its own trackers.
    ///
    /// A refused merge fails the push and nothing is exported. Once the
    /// merge has landed it stays: an export that fails is reported in the
    /// outcome, and the others still run. Nothing here pulls: a target that
    /// is ahead is a failed export, naming `newgit pull --remote`.
    pub fn receive_project_push(&self, updates: &[RefUpdate]) -> Result<ProjectPushOutcome> {
        let branch = self
            .project_branch()
            .unwrap_or_else(|| PROJECT_ROOT_INSTANCE.to_owned());
        let own_ref = format!("refs/heads/{branch}");
        let spawn = "`newgit spawn <name>` makes an instance, whose branch can be pushed";
        let (tags, updates): (Vec<&RefUpdate>, Vec<&RefUpdate>) = updates
            .iter()
            .partition(|update| update.name.starts_with("refs/tags/"));
        for update in &updates {
            if update.name != own_ref {
                return Err(NewgitError::Unsupported(format!(
                    "the project root pushes only `{branch}` and tags, so `{}` was refused: {spawn}",
                    update.name
                )));
            }
            let Some(new) = &update.new else {
                return Err(NewgitError::Unsupported(format!(
                    "refusing to delete `{branch}`: it is the project's own branch"
                )));
            };
            if *new != self.source.rev_parse(&own_ref)? {
                return Err(NewgitError::Unsupported(format!(
                    "this pushes {} to `{branch}`, which is not the project root's `{branch}`: \
                     {spawn}",
                    short(new)
                )));
            }
        }
        // Every tag is read before anything moves, so one that cannot be
        // pushed stops the push with nothing landed.
        let tags: Vec<(String, PushedTag)> = tags
            .iter()
            .map(|update| {
                let name = update.name["refs/tags/".len()..].to_owned();
                match &update.new {
                    // Not reached by Git, which deletes only what the outbox
                    // advertises, and it advertises no tag.
                    None => Err(NewgitError::Unsupported(format!(
                        "tag `{name}` is not deleted by a push: a tag names a release others \
                         may already have"
                    ))),
                    Some(new) => self.pushed_tag(&name, new).map(|tag| (name, tag)),
                }
            })
            .collect::<Result<_>>()?;
        if !tags.is_empty() && self.remote.is_none() {
            return Err(NewgitError::Unsupported(
                "tags from the project root go to the project's newgit remote, and this project \
                 has none: `newgit remote add` links one"
                    .to_owned(),
            ));
        }
        // Before the merge, so a target that cannot be read stops the push
        // with nothing landed.
        let targets = self.export_targets()?;
        if updates.is_empty() {
            let tags = self.push_tags(&targets, tags, &BTreeSet::new())?;
            return Ok(ProjectPushOutcome {
                merge: None,
                exports: Vec::new(),
                tags,
            });
        }
        let merge = self.merge(PROJECT_ROOT_INSTANCE, PROJECT_ROOT_INSTANCE)?;
        let exports: Vec<ProjectPushExport> = targets
            .iter()
            .map(|target| ProjectPushExport {
                target: target.name.clone(),
                result: self
                    .export_to_remote(
                        &target.name,
                        RemoteExportOptions {
                            from_push: true,
                            ..RemoteExportOptions::default()
                        },
                    )
                    .map_err(|error| error.to_string()),
            })
            .filter(|export| !matches!(&export.result, Ok(outcome) if !outcome.pushed))
            .collect();
        // After the merge: a tag names a commit on `main`, which the merge
        // may just have put there.
        let refused: BTreeSet<String> = exports
            .iter()
            .filter(|export| export.result.is_err())
            .map(|export| export.target.clone())
            .collect();
        let tags = self.push_tags(&targets, tags, &refused)?;
        Ok(ProjectPushOutcome {
            merge: Some(merge),
            exports,
            tags,
        })
    }

    /// Tag `name`, which the push says is `new`: the root commit its commit
    /// stands for, and what an annotated tag says. Refused when the commit
    /// is not the project's: a commit this machine split, or adopted.
    fn pushed_tag(&self, name: &str, new: &str) -> Result<PushedTag> {
        let project = self.store.paths().project_root.clone();
        let git = |args: &[&str]| {
            let mut full = vec!["-C", project.as_str()];
            full.extend_from_slice(args);
            crate::source::run_git_env(&full, &[])
        };
        let view =
            git(&["rev-parse", "--verify", "-q", &format!("{new}^{{commit}}")]).map_err(|_| {
                NewgitError::Unsupported(format!("tag `{name}` names no commit, so it was refused"))
            })?;
        let annotation = match git(&["cat-file", "-t", new])?.as_str() {
            "tag" => Some(crate::endpoint::parse_annotation(
                &git(&["cat-file", "tag", new])?,
                name,
            )?),
            _ => None,
        };
        let root = self.root_commit_of_view(&view)?.ok_or_else(|| {
            NewgitError::Unsupported(format!(
                "tag `{name}` names {}, which is not on `main` here: a tag names the project's \
                 history, so push the commit to `main` first (`git push origin main {name}`, or \
                 `git push --follow-tags`)",
                short(&view)
            ))
        })?;
        Ok(PushedTag { root, annotation })
    }

    /// The root commit view commit `view` stands for: the note splitting or
    /// composing left on it, or `view` itself in the history newgit adopted.
    fn root_commit_of_view(&self, view: &str) -> Result<Option<String>> {
        let project = self.store.paths().project_root.clone();
        if let Some((tracker, root)) = crate::compose::read_root(&project, view)?
            && tracker == self.root.name
        {
            return Ok(Some(root));
        }
        let _ = self.sync_project_root();
        if let Some((tracker, root)) = crate::compose::read_root(&project, view)?
            && tracker == self.root.name
        {
            return Ok(Some(root));
        }
        match self.source.rev_parse(ADOPTED_REF) {
            Ok(adopted) if self.source.is_ancestor(view, &adopted)? => Ok(Some(view.to_owned())),
            _ => Ok(None),
        }
    }

    /// Make each of `tags` on the remote, then on each export target that
    /// carries root's history: one root declares, which every tracker
    /// inheriting it ships inside. A target rooted at another tracker is
    /// that tracker's own history, with versions of its own (t3code's
    /// `v0.1.x`), and a tag never moves, so the project's `v0.9.0` there
    /// would take that name from it for good. Tags from such a target are
    /// refused coming in for the same reason.
    ///
    /// `refused`: targets this same push's export of `main` failed on. A tag
    /// is not pushed to one: it names a commit of `main`, which that target
    /// was just refused (a rewrite there removed what it holds, perhaps).
    fn push_tags(
        &self,
        targets: &[ExportTarget],
        tags: Vec<(String, PushedTag)>,
        refused: &BTreeSet<String>,
    ) -> Result<Vec<ProjectPushTag>> {
        if tags.is_empty() {
            return Ok(Vec::new());
        }
        let targets: Vec<&ExportTarget> = targets
            .iter()
            .filter(|target| target.root.is_none())
            .collect();
        let link = self.remote.as_ref().ok_or_else(|| {
            NewgitError::Unsupported("this project has no newgit remote".to_owned())
        })?;
        let client = link.connect(Acting::Login)?;
        let mut outcomes = Vec::new();
        for (name, tag) in tags {
            let made = client.create_tag(&link.project, &name, &tag.root, tag.annotation.as_ref());
            let (remote, list) = match made {
                Ok(made) => (Ok(()), Some(made.list)),
                Err(error) => (Err(error.to_string()), None),
            };
            let targets = match &list {
                Some(list) => targets
                    .iter()
                    .map(|target| {
                        let result = if refused.contains(&target.name) {
                            Err(format!(
                                "the export of `{}` to `{}` failed in this push, so the tag \
                                 naming it was not pushed there either",
                                target.branch, target.name
                            ))
                        } else {
                            self.export_tag(target, &name, list, tag.annotation.as_ref())
                                .map_err(|error| error.to_string())
                        };
                        (target.name.clone(), result)
                    })
                    .collect(),
                None => Vec::new(),
            };
            outcomes.push(ProjectPushTag {
                name,
                remote,
                targets,
            });
        }
        Ok(outcomes)
    }

    /// Tag `name` on `target`: the tagged index composed as the target sees
    /// it, pushed to `refs/tags/<name>`. A tag the target has already at the
    /// same commit is left as it is (one made there, signature and all,
    /// comes back the same); one at another commit is refused, not moved.
    fn export_tag(
        &self,
        target: &ExportTarget,
        name: &str,
        list: &BTreeMap<String, String>,
        annotation: Option<&crate::endpoint::TagAnnotation>,
    ) -> Result<bool> {
        let (_, view) = self.compose_export(target, list, &format!("tags/{name}"))?;
        let project = self.store.paths().project_root.clone();
        let tag_ref = format!("refs/tags/{name}");
        let theirs = crate::source::run_git_env(
            &[
                "-C",
                project.as_str(),
                "ls-remote",
                &target.push_url(),
                &tag_ref,
                &format!("{tag_ref}^{{}}"),
            ],
            &[],
        )?;
        let mut there = None;
        for line in theirs.lines() {
            if let Some((id, refname)) = line.split_once('\t') {
                // The peeled line wins: it is the commit an annotated tag names.
                if refname.ends_with("^{}") || there.is_none() {
                    there = Some(id.to_owned());
                }
            }
        }
        if let Some(there) = there {
            if there == view.tip {
                return Ok(false);
            }
            return Err(NewgitError::Unsupported(format!(
                "`{}` has tag `{name}` at {} already, not at {}, which `{name}` is as it sees \
                 it; a tag never moves, so it was left as it is",
                target.name,
                short(&there),
                short(&view.tip)
            )));
        }
        let object = match annotation {
            Some(annotation) => crate::endpoint::make_tag_object(
                &project.join(".git"),
                &view.tip,
                name,
                annotation,
            )?,
            None => view.tip.clone(),
        };
        let cleared = self.clear_push(
            target,
            &view.tip,
            Pushing::Tag {
                name,
                object: &object,
            },
            PushExport::Onto,
            PutBack::Never,
        )?;
        self.push_cleared(cleared)?;
        Ok(true)
    }

    /// The second half, run from the outbox's `pre-receive` hook while the
    /// push waits.
    ///
    /// Checkpoint first, so what reaches the real remote is always something
    /// `undo` can return to — `undo` cannot take back a push, so the push is
    /// the one moment a checkpoint has to exist. Then forward to the store's
    /// `origin`. Any error refuses the push, and the pusher sees why: a push
    /// succeeds exactly when it reached the real remote.
    ///
    /// `admitting` is the directory Git is holding the push's objects in
    /// until this returns; see [`GitSource::forward_push`].
    pub fn receive_push(
        &self,
        instance: &str,
        updates: &[RefUpdate],
        admitting: Option<&Utf8Path>,
    ) -> Result<PushOutcome> {
        self.require_resolvable_graph()?;
        let (_lock, mut branch) = self.locked_branch(instance)?;
        let on_remote = self.remote.is_some() && branch.remote.is_some();
        let url = match &branch.remote {
            Some(binding) if on_remote => binding.endpoint.clone(),
            _ => self.require_publish_url()?,
        };

        let own_ref = format!("refs/heads/{}", branch.source_ref);
        // On a newgit remote an instance's push is its checkpoint's sync,
        // which carries no tag: one would vanish without a word.
        if on_remote
            && let Some(tag) = updates
                .iter()
                .find(|update| update.name.starts_with("refs/tags/"))
        {
            return Err(NewgitError::Unsupported(format!(
                "`{}` was not pushed: a tag names the project's history, so it is made from the \
                 project root once the work is on `main` (`newgit merge {}`, then `git tag` and \
                 `git push origin <tag>` there)",
                tag.name, branch.name
            )));
        }
        if updates
            .iter()
            .any(|update| update.name == own_ref && update.new.is_none())
        {
            return Err(NewgitError::Unsupported(format!(
                "refusing to delete `{}`: it is the source branch instance `{}` is bound to. \
                 Remove the instance with `newgit remove {}`",
                branch.source_ref, branch.name, branch.name
            )));
        }

        // Every ref this push sends, whatever branch it is: the commits the
        // real remote (mirrored in the outbox) does not have yet. Checked
        // before the checkpoint, so a refused push leaves nothing behind.
        //
        // New work only: root's `main` — the project's history from before
        // newgit (merges will move it, in step 5) — is exempt. A `.env`
        // committed years ago is already in that history, and removing it
        // is a history rewrite (`git filter-repo`), not something to block
        // every first push to a fresh remote over.
        let outbox = self.outbox();
        let quarantine: Vec<(String, String)> = admitting
            .map(|dir| {
                vec![(
                    "GIT_ALTERNATE_OBJECT_DIRECTORIES".to_owned(),
                    dir.to_string(),
                )]
            })
            .unwrap_or_default();
        let mut rev_list: Vec<&str> = updates
            .iter()
            .filter_map(|update| update.new.as_deref())
            .collect();
        let history = self.source.rev_parse(ADOPTED_REF).ok();
        if !rev_list.is_empty() {
            rev_list.extend(["--not", "--all"]);
            rev_list.extend(history.as_deref());
            self.refuse_outside_git(&outbox, &rev_list, &quarantine)?;
        }
        if !on_remote {
            // The forward to `origin` is a raw push, with nothing an export
            // checks: so never to a target's own repository (refused when
            // the targets are read; this is the backstop, so it reads them
            // without that check), and nothing a reset dropped that
            // `origin` lacks.
            let targets = crate::export_target::resolve_targets(&self.all_definitions())?;
            if let Some((target, origin)) = self.target_at_origin(&targets)? {
                return Err(self.target_at_origin_error(target, &origin));
            }
            self.refuse_forwarding_dropped(&outbox, &rev_list, &quarantine)?;
        }

        let mut checkpoint = self.checkpoint_branch(
            &mut branch,
            Some(&format!("before `git push` to {PUBLISH_REMOTE}")),
            CheckpointReason::Push,
        )?;
        // The work leaves the machine here, so it is split into its trackers
        // here (a no-op when the checkpoint's sync already did it). A refusal
        // (a path whose tracker is not bound) stops the push; any other
        // failure to split is reported and retried at the next push.
        match self.split_instance(&branch.slug, &checkpoint.record.source.head_rev) {
            Ok(_) => {}
            Err(refused @ NewgitError::SplitRefused(_)) => return Err(refused),
            Err(error) => checkpoint.warnings.push(format!(
                "this push's commits were not split into their trackers: {error}"
            )),
        }
        if on_remote {
            // On a newgit remote, the checkpoint's sync *is* the push: the
            // instance's work went to its trackers' forks. It succeeds only
            // if that reached the remote.
            if let Some(error) = &checkpoint.sync_error {
                return Err(NewgitError::Unsupported(format!(
                    "the push did not reach {url}: {error}"
                )));
            }
        } else {
            GitSource::forward_push(&outbox, &url, None, updates, admitting)?;
        }

        // The instance's own branch goes on to each target that takes
        // branches. A force-push there follows a force-push here.
        let exports = match updates
            .iter()
            .find(|update| update.name == own_ref)
            .and_then(|update| {
                update
                    .new
                    .as_deref()
                    .map(|new| (update.old.as_deref(), new))
            }) {
            Some((old, new)) => {
                let forced =
                    old.is_some_and(|old| !self.source.is_ancestor(old, new).unwrap_or(true));
                let over = if forced {
                    BranchOver::ForcePush
                } else {
                    BranchOver::Push
                };
                self.export_instance(&branch, new, over, None)
            }
            None => Vec::new(),
        };

        Ok(PushOutcome {
            checkpoint,
            remote: PUBLISH_REMOTE.to_owned(),
            url,
            exports,
        })
    }

    fn require_publish_url(&self) -> Result<String> {
        self.publish_url()?.ok_or_else(|| {
            NewgitError::Unsupported(format!(
                "the store has no `{PUBLISH_REMOTE}` remote, so this push has nowhere to go: a \
                 push from a workspace publishes to the store's `{PUBLISH_REMOTE}`. Add one \
                 with `git -C {} remote add {PUBLISH_REMOTE} <url>`",
                self.store.paths().project_root
            ))
        })
    }

    pub fn list_checkpoints(&self, instance: &str) -> Result<Vec<CheckpointRecord>> {
        let branch = self.store.find_branch(instance)?;
        self.checkpoint_log(&branch).list()
    }

    /// The checkpoints a removed instance named `instance` left, which
    /// `spawn --from-checkpoint <slug>/<id>` still brings back: its name's
    /// history, kept past the removal. Errors as an unknown instance would
    /// when there is neither a live instance nor any checkpoint by the name.
    pub fn removed_checkpoints(&self, instance: &str) -> Result<Vec<CheckpointRecord>> {
        let slug = branch_slug(instance);
        let records = CheckpointLog::new(self.store.checkpoint_dir(&slug), instance).list()?;
        if records.is_empty() {
            return Err(NewgitError::UnknownBranchInstance(instance.to_owned()));
        }
        Ok(records)
    }

    /// Prove a restore actually works instead of trusting it: checkpoint the
    /// current state, restore it with a real `undo`, checkpoint again, and
    /// compare the two checkpoints' resource state refs. Agreement across
    /// every exercised resource is the difference between a checkpoint that
    /// looks like a backup and one that has actually been one.
    ///
    /// Destructive and expensive on purpose, which is why it is a separate,
    /// explicitly named entry point rather than something `checkpoint` does
    /// on its own: the middle step is a real `undo`, stopping and
    /// restarting whatever each resource runs, and if `[restore]` really is
    /// broken, this is where that gets discovered — on an instance someone
    /// chose to spend, not the one they actually needed to roll back.
    pub fn checkpoint_verify(
        &self,
        instance: &str,
        message: Option<&str>,
    ) -> Result<VerifyOutcome> {
        self.require_resolvable_graph()?;
        let (_lock, mut branch) = self.locked_branch(instance)?;
        let before = self.checkpoint_branch(&mut branch, message, CheckpointReason::Explicit)?;

        let undo = self.undo(
            instance,
            &UndoOptions {
                to: Some(before.record.id.clone()),
                ..UndoOptions::default()
            },
        )?;

        // `undo` reloaded and saved its own copy of the branch record;
        // `branch` above is stale past this point.
        let mut branch = self.store.find_branch(instance)?;
        let after = self.checkpoint_branch(
            &mut branch,
            Some(&format!("verify: restored from {}", before.record.id)),
            CheckpointReason::Explicit,
        )?;

        let failed_restores = undo.failed_resources();
        let mut resources = Vec::new();
        for before_state in &before.record.resource_states {
            let after_ref = after
                .record
                .resource_states
                .iter()
                .find(|state| state.name == before_state.name)
                .and_then(|state| state.state_ref.clone());
            let agree = before_state.state_ref == after_ref;
            // `before` went ahead without it, so there is no state to compare
            // `after` against, and two empty refs agreeing is not a proof.
            let degraded = before.degraded.contains(&before_state.name);
            let mismatch = before_state.restore_exercisable && !degraded && !agree;
            let cause = mismatch.then(|| {
                if failed_restores.contains(&before_state.name.as_str()) {
                    MismatchCause::RestoreFailed
                } else {
                    self.control_checkpoint(&branch, &before_state.name, after_ref.as_deref())
                }
            });
            let diff = match &cause {
                None => None,
                Some(MismatchCause::CheckpointUnstable { control_state_ref }) => self.deposit_diff(
                    DiffPair::AfterControl,
                    after_ref.as_deref(),
                    control_state_ref.as_deref(),
                ),
                Some(_) => self.deposit_diff(
                    DiffPair::BeforeAfter,
                    before_state.state_ref.as_deref(),
                    after_ref.as_deref(),
                ),
            };
            resources.push(VerifyResource {
                name: before_state.name.clone(),
                exercised: before_state.restore_exercisable,
                degraded,
                before_state_ref: before_state.state_ref.clone(),
                after_state_ref: after_ref,
                agree,
                cause,
                diff,
            });
        }

        Ok(VerifyOutcome {
            before: before.record,
            undo,
            after: after.record,
            resources,
        })
    }

    /// Checkpoint one resource again, right after verify's `after`, and say
    /// whether it reproduced `after`. Only this resource, and only on a
    /// mismatch: a verify that agrees never pays for it, and a mismatch is
    /// already a failure worth one more `pg_dump` to explain. Not recorded as
    /// a checkpoint — it is a measurement, and a third record in the log
    /// would be one nobody asked to return to. A deposit it makes is left
    /// unreferenced for `cleanup` to reclaim.
    fn control_checkpoint(
        &self,
        branch: &BranchInstance,
        name: &str,
        after_ref: Option<&str>,
    ) -> MismatchCause {
        let control = self.resource_definition(name).and_then(|definition| {
            self.checkpoint_resource(branch, definition, "checkpoint-control")
        });
        match control {
            Ok(control) if control.state_ref.as_deref() == after_ref => {
                MismatchCause::RestoreLandedElsewhere
            }
            Ok(control) => MismatchCause::CheckpointUnstable {
                control_state_ref: control.state_ref,
            },
            Err(error) => MismatchCause::ControlFailed(error.to_string()),
        }
    }

    /// The line-level difference between two `tracker:<name>@<rev>` deposits,
    /// or `None` when either ref is not a deposit (an opaque command ref or a
    /// hash is all the content there is).
    fn deposit_diff(
        &self,
        pair: DiffPair,
        old_ref: Option<&str>,
        new_ref: Option<&str>,
    ) -> Option<VerifyDiff> {
        let (old_lane, old_rev) = parse_tracker_state_ref(old_ref?)?;
        let (new_lane, new_rev) = parse_tracker_state_ref(new_ref?)?;
        Some(VerifyDiff {
            pair,
            result: self
                .lane(old_lane)
                .checkout_dir(old_rev)
                .and_then(|before| {
                    let after = self.lane(new_lane).checkout_dir(new_rev)?;
                    diff_deposits(&before, &after)
                })
                .map_err(|error| error.to_string()),
        })
    }

    fn checkpoint_branch(
        &self,
        branch: &mut BranchInstance,
        message: Option<&str>,
        reason: CheckpointReason,
    ) -> Result<CheckpointOutcome> {
        self.checkpoint_branch_syncing(branch, message, reason, CheckpointSync::Remote)
    }

    /// [`Self::checkpoint_branch`], kept on this machine with
    /// [`CheckpointSync::Local`].
    fn checkpoint_branch_syncing(
        &self,
        branch: &mut BranchInstance,
        message: Option<&str>,
        reason: CheckpointReason,
        sync: CheckpointSync,
    ) -> Result<CheckpointOutcome> {
        // A checkpoint writes its store ref before its record. One that
        // fails between the two leaves a ref no record names, holding the
        // workspace's objects: deleted here, so a retry does not pile them up.
        let log = self.checkpoint_log(branch);
        let id = log.next_id()?;
        let taken = self.take_checkpoint(branch, message, reason, sync);
        if taken.is_err() {
            let store_ref = format!("refs/newgit/checkpoints/{}/{id}", branch.slug);
            let recorded = log
                .list()
                .map(|records| records.iter().any(|record| record.id == id))
                .unwrap_or(true);
            if !recorded && self.source.ref_rev(&store_ref).is_some() {
                let _ = self.source.delete_ref(&store_ref);
            }
        }
        taken
    }

    fn take_checkpoint(
        &self,
        branch: &mut BranchInstance,
        message: Option<&str>,
        reason: CheckpointReason,
        sync: CheckpointSync,
    ) -> Result<CheckpointOutcome> {
        debug_assert!(
            self.held_lock(&branch.slug).is_some(),
            "a checkpoint is taken under the instance's lock"
        );
        self.require_workspace(branch)?;
        // A checkpoint is the promise that this state can be returned to.
        // Hand edits to a rendered file are the one thing it cannot carry —
        // they are excluded from the capture by design — so this is exactly
        // the moment to name them, while they still exist.
        let mut warnings = self.render_drift(branch);
        let checkpoint_log = self.checkpoint_log(branch);
        let id = checkpoint_log.next_id()?;
        let workspace = branch.workspace_path.clone();

        // Source: the committed state plus a dangling commit for anything
        // uncommitted, fetched into the store. The store learns about
        // workspace commits only here — checkpoint is the blessing boundary,
        // and a checkpoint protects the worktree as it stands, not just what
        // the agent remembered to commit.
        // Re-sync the workspace's local-ignore rules first. `spawn` writes
        // them, but a definition that gains a tracker path or an `[identity]
        // produces` afterwards leaves every instance that already exists
        // without the rule — and the `git add -A` below is exactly where
        // that costs something, sweeping a whole install into source. Cheap
        // and idempotent, so the re-sync belongs on the path that depends
        // on it rather than only at spawn.
        self.ensure_workspace_excludes(branch)?;
        // Same reasoning for the push route: a workspace spawned before it
        // existed would otherwise push silently into the store forever.
        self.ensure_workspace_push(branch)?;

        let head_rev = GitSource::workspace_head(&workspace)?;
        // What the binding leaves out of the working tree is not this
        // instance's work, so the snapshot leaves it out too. Whatever is
        // there anyway is named, like a rendered file's edit above.
        let (left_out, put_back) = self.sparse_paths(&branch.dropped);
        let dirty_rev = GitSource::workspace_dirty_commit(
            &workspace,
            &format!("newgit {id}: uncommitted state of `{}`", branch.name),
            &self.rendered_source_paths(branch),
            &left_out,
            &put_back,
        )?;
        let outside = self.changes_left_out(branch)?;
        if !outside.is_empty() {
            warnings.push(format!(
                "{}, and this checkpoint leaves them out: {} to keep them",
                describe_left_out(&branch.name, &outside),
                rebind_hint(&outside)
            ));
        }
        let tip = dirty_rev.clone().unwrap_or_else(|| head_rev.clone());
        let workspace_ref = format!("refs/newgit/checkpoints/{id}");
        let store_ref = format!("refs/newgit/checkpoints/{}/{id}", branch.slug);
        if self.source.holds_complete(&tip) {
            // Nothing new since the store last took this workspace's work.
            self.source.update_ref(&store_ref, &tip)?;
        } else {
            GitSource::workspace_update_ref(&workspace, &workspace_ref, &tip)?;
            let fetched = self
                .source
                .fetch_ref(&workspace, &workspace_ref, &store_ref);
            GitSource::workspace_delete_ref(&workspace, &workspace_ref)?;
            fetched?;
        }
        // The instance's branch moves only when the workspace is on it. An
        // agent that ran `git checkout -b try-x` is working on `try-x`, and
        // the store's `base` taking try-x's commits would be newgit making
        // up a merge nobody asked for. The checkpoint still holds the
        // workspace exactly as it stands — which branch included — so undo
        // returns to it; it just does not rename it.
        let checked_out = GitSource::workspace_branch(&workspace)?;
        match OffBranch::of(checked_out.as_deref(), &branch.source_ref) {
            None => self.bless_store_branch(branch, &head_rev, None, &mut warnings)?,
            Some(off) => warnings.push(off_branch_warning(&off, branch, &head_rev, &id)),
        }

        // Resources, dependents first: a dependent's state may be derived
        // from its dependency, so it is captured before the dependency moves.
        // Lifecycle order, for the same reason cleanup uses it — a template
        // that reads an export is not a claim about capture order (#43).
        let mut resource_states = Vec::new();
        let mut degraded = Vec::new();
        let mut capture_failures = BTreeMap::new();
        let mut deposits: Vec<(String, String)> = Vec::new();
        for name in self.graph.lifecycle_order.iter().rev() {
            let Some(binding) = branch.resources.get(name) else {
                continue;
            };
            let definition = self.resource_definition(name)?;
            let was_running = self.supervisor(branch).running_pid(name).is_some();
            // A safety checkpoint minted ahead of an undo captures whatever
            // is there so redo has something to restore to. But a resource
            // that is already failed — its last prepare or restore did not
            // succeed — is known-broken, not merely unobserved: running its
            // checkpoint command (a `pg_dump`, say) against it spends real
            // time and I/O dumping rubble nobody is likely to ask to go back
            // to. Explicit checkpoints still run it: a person asked for that
            // one on purpose (#58).
            //
            // But a resource that is not up — its prepare or last restore
            // failed, or a dependency of it did — must not take the whole
            // checkpoint down with it when its capture fails: the checkpoint
            // goes ahead without it, degraded, and says so. An undo to it
            // leaves that resource as it finds it. A resource that *was* up
            // and fails to capture still aborts: that is unexpected.
            let captured = if reason == CheckpointReason::BeforeUndo
                && binding.status == ResourceStatus::Failed
            {
                warnings.push(format!(
                    "resource `{name}` is in a failed state (its last prepare or restore did not \
                     succeed); skipped its checkpoint capture rather than run an expensive \
                     command against known-broken state"
                ));
                degraded.push(name.clone());
                CapturedResource::none()
            } else if binding.status != ResourceStatus::Ready || reason == CheckpointReason::Remove
            {
                // And the one `remove` takes: an unattended removal must not
                // be refused by a database that is down. What it cannot
                // capture is named as lost instead.
                match self.checkpoint_resource(branch, definition, "checkpoint") {
                    Ok(captured) => captured,
                    Err(error) => {
                        let why = capture_failure(&error);
                        // `remove` says it itself, with what it did about
                        // the state (`RemoveOutcome::left`).
                        if reason != CheckpointReason::Remove {
                            warnings.push(format!(
                                "resource `{name}` is not up and its capture failed ({why}), \
                                 so this checkpoint is degraded — undoing to it leaves `{name}` \
                                 as it is"
                            ));
                        }
                        degraded.push(name.clone());
                        capture_failures.insert(name.clone(), why);
                        CapturedResource::none()
                    }
                }
            } else {
                self.checkpoint_resource(branch, definition, "checkpoint")?
            };
            if let Some(deposit) = captured.deposit {
                deposits.push(deposit);
            }
            let restore_exercisable = matches!(
                definition.restore.as_ref().map(|spec| spec.mode),
                Some(RestoreMode::Command | RestoreMode::Recompute)
            );
            resource_states.push(ResourceState {
                name: name.clone(),
                definition_rev: definition.definition_rev.clone(),
                mode: captured.mode,
                state_ref: captured.state_ref,
                state_path: captured.state_path,
                was_running,
                resolved_ports: binding.resolved_ports.clone(),
                resolved_exports: binding.resolved_exports.clone(),
                restore_exercisable,
                restore_proven: binding.restore_proven,
            });
        }
        // Recorded in dependency order for readability.
        resource_states.reverse();
        for (tracker, rev) in deposits {
            let definition = self.definition(&tracker)?;
            branch.trackers.insert(
                tracker,
                TrackerBinding {
                    definition_rev: definition.definition_rev.clone(),
                    content_rev: Some(rev),
                },
            );
        }

        // Trackers: capture every owned path (dedupes in the lane).
        // Deposit-only lanes record whatever rev the deposit or an earlier
        // capture bound.
        let mut tracker_states = Vec::new();
        for definition in &self.trackers {
            // A dropped tracker's files are gone from the workspace on
            // purpose: its binding's content stands, uncaptured.
            let content_rev =
                if definition.paths.is_empty() || branch.dropped.contains(&definition.name) {
                    branch
                        .trackers
                        .get(&definition.name)
                        .and_then(|binding| binding.content_rev.clone())
                } else {
                    let bound = branch
                        .trackers
                        .get(&definition.name)
                        .and_then(|binding| binding.content_rev.clone());
                    // Renders reversed, as in `capture_tracker`: the lane is
                    // shared, and the rev recorded here is what an undo
                    // re-renders on top of, so it has to hold the committed
                    // values a render's `find` matches.
                    let seal = self.seal_for(definition, Some(branch))?;
                    let reversed = self.unrender_for_capture(branch, definition)?;
                    let capture = self.lane(&definition.name).capture(
                        &workspace,
                        definition,
                        CaptureAt {
                            parent: bound.as_deref(),
                            branch: Branch::Instance(&branch.slug),
                            message: &format!("{} in `{}` at {id}", definition.name, branch.name),
                            seal: seal.as_ref(),
                            private: definition.encrypted_to_audience(),
                        },
                    );
                    reversed.restore()?;
                    Some(capture?.rev)
                };
            // About to be synced: a rev of an encrypted tracker this
            // capture did not make (a dropped one, a deposit's), or made
            // offline, is encrypted again if the audience changed since
            // (#338). Without the remote it stays as it is, and the sync,
            // which checks again, does not send it.
            let content_rev = match content_rev {
                // Not for `remove`'s checkpoint, which is never synced: a
                // removal never waits on the network.
                Some(rev)
                    if definition.encrypted_to_audience()
                        && self.remote.is_some()
                        && reason != CheckpointReason::Remove =>
                {
                    // Who it is for, read now: when that cannot be said (no
                    // key, no network), it is kept here and the sync leaves
                    // it out, saying why, rather than refusing everything.
                    match self.audience_of(definition, Some(branch), encryption::Fresh::Required) {
                        Err(error) => {
                            self.note_reseal_failure(&definition.name, error.to_string());
                            self.note_unsealed(&definition.name, &error);
                            Some(rev)
                        }
                        Ok(_) => {
                            self.forget_unsealed(&definition.name);
                            match self.sealed_to_current(
                                definition,
                                &rev,
                                Some(branch),
                                Branch::Instance(&branch.slug),
                                &format!(
                                    "{} in `{}` at {id}, encrypted to its audience",
                                    definition.name, branch.name
                                ),
                            ) {
                                Ok(current) => Some(current),
                                // Kept for the sync's refusal to say.
                                Err(error) => {
                                    self.note_reseal_failure(&definition.name, error.to_string());
                                    Some(rev)
                                }
                            }
                        }
                    }
                }
                other => other,
            };
            branch.trackers.insert(
                definition.name.clone(),
                TrackerBinding {
                    definition_rev: definition.definition_rev.clone(),
                    content_rev: content_rev.clone(),
                },
            );
            tracker_states.push(TrackerState {
                name: definition.name.clone(),
                definition_rev: definition.definition_rev.clone(),
                content_rev,
            });
        }

        let record = CheckpointRecord {
            id,
            branch: branch.name.clone(),
            instance: Some(branch.id.clone()),
            created_at: Utc::now(),
            message: message.map(ToOwned::to_owned),
            reason,
            undo_completed: None,
            restore_of: None,
            restored: false,
            source: SourceState {
                head_rev,
                dirty_rev,
                store_ref,
                detached: checked_out.is_none(),
                checked_out,
            },
            tracker_states,
            resource_states,
            code: Default::default(),
            dropped: branch.dropped.clone(),
            not_synced: Default::default(),
        };
        let record_path = checkpoint_log.save(&record)?;
        branch.updated_at = Utc::now();
        self.store.save_branch_record(branch)?;

        // The checkpoint exists locally now, whatever happens next; syncing
        // it is what lets another machine spawn it.
        let mut left_out = Vec::new();
        let mut sync_refused = false;
        // Except the one `remove` takes: the instance leaves the remote
        // right after, and a removal must not wait on the network. And one
        // kept local on purpose (a spawn's own restore, see `CheckpointSync`).
        let synced = if reason == CheckpointReason::Remove || sync == CheckpointSync::Local {
            Ok(Synced::default())
        } else {
            self.sync_checkpoint(branch, &record)
        };
        let sync_error = match synced {
            Ok(Synced {
                left_out: refused,
                unsealed,
            }) => {
                for (tracker, why) in unsealed {
                    warnings.push(format!(
                        "`{tracker}` is not in checkpoint {} on the remote: it could not be \
                         encrypted to its audience ({why}). It is kept on this machine, and \
                         the first checkpoint that can encrypt it sends it",
                        record.id
                    ));
                    left_out.push(tracker);
                }
                for (tracker, reason) in refused {
                    warnings.push(format!(
                        "`{tracker}` is not in checkpoint {} on the remote, which has no \
                         definition for it yet: {reason}. The rest synced, and the first \
                         checkpoint after its definition reaches the default branch brings \
                         `{tracker}`",
                        record.id
                    ));
                    left_out.push(tracker);
                }
                None
            }
            Err(error) => {
                sync_refused = matches!(
                    error,
                    NewgitError::Encryption { .. }
                        | NewgitError::WrongIdentity { .. }
                        | NewgitError::PlaintextRefused(_)
                        | NewgitError::SplitRefused(_)
                );
                warnings.push(format!(
                    "checkpoint {} is saved here but not on the remote: {error}",
                    record.id
                ));
                Some(error.to_string())
            }
        };

        Ok(CheckpointOutcome {
            record,
            record_path,
            warnings,
            sync_error,
            sync_refused,
            left_out,
            degraded,
            capture_failures,
        })
    }

    /// Create this project on a remote as `<you>/<name>`: one repo per
    /// tracker in Git, each seeded with its history, and branch `main`: a ref
    /// on root's repo, indexed by the commit of every tracker it pins. Its
    /// first publication, so it publishes the project root's work as it
    /// stands — split first — and root's `main` here becomes what was pushed.
    /// After this, `main` moves only through `newgit merge`.
    pub fn create_on_remote(&self, client: &dyn Remote, name: &str) -> Result<PublishedProject> {
        // Here first: the project root merged into `main` — work already
        // merged locally stays, and the project root's commits join it.
        if self.source.rev_parse("HEAD").is_err() {
            return Err(NewgitError::Unsupported(
                "commit something first: a project reaches the remote as its history".to_owned(),
            ));
        }
        self.merge(PROJECT_ROOT_INSTANCE, "main")?;
        let root = self.store.paths().project_root.clone();
        let list = self.branch_list(None, "main")?;
        if !list.contains_key(crate::tracker::ACCESS_TRACKER) {
            return Err(NewgitError::Unsupported(
                "commit `.newgit/` first: the remote reads every tracker's audience from the \
                 `access` tracker (`.newgit/trackers/`), so it has to be in the history it \
                 publishes"
                    .to_owned(),
            ));
        }
        // Exactly what will be pushed: root's `main` and every tracker's
        // `main`, which may hold work merged here that root does not pin yet.
        let mut mains: BTreeMap<String, String> = list.clone();
        for tracker in list.keys() {
            if let Ok(main) = self.source.rev_parse(&local_tracker_ref(tracker, "main")) {
                mains.insert(tracker.clone(), main);
            }
        }
        let commits: Vec<(&str, &str)> = mains
            .iter()
            .map(|(tracker, commit)| (tracker.as_str(), commit.as_str()))
            .collect();
        self.refuse_unpublished_trackers(&commits)?;
        let trackers: Vec<String> = list.keys().cloned().collect();
        let (key, endpoint, seeds) = match client.create_project(name, &trackers) {
            Ok(created) => (created.key, created.endpoint, created.seeds),
            // Made before but never finished (a seed push or `main` failed):
            // pick up where it stopped. A project that has `main` is joined.
            Err(NewgitError::Remote {
                status: 409,
                message,
            }) => {
                let key = format!("{}/{name}", client.me()?.login);
                let view = client.project(&key)?;
                if view.default_list().is_some() {
                    return Err(NewgitError::Remote {
                        status: 409,
                        message,
                    });
                }
                let mut seeds = Vec::new();
                for tracker in &trackers {
                    seeds.push(client.create_tracker_repo(&key, tracker)?);
                }
                (key, view.endpoint, seeds)
            }
            Err(error) => return Err(error),
        };
        for seed in &seeds {
            let Some(commit) = mains.get(&seed.tracker) else {
                continue;
            };
            GitSource::push_refs(
                &["-C", root.as_str()],
                seed.credential.remote.as_deref().unwrap_or_default(),
                &[format!("+{commit}:refs/heads/main")],
                &Some(basic_auth_header(&seed.credential).as_str()),
            )?;
        }
        client.create_branch(&key, "main", &list)?;
        Ok(PublishedProject {
            key,
            endpoint,
            list,
        })
    }

    /// Branch `branch`'s index — root's commit, and every tracker it pins —
    /// with every commit in the project repo: on the remote, its list there
    /// (commits fetched from each tracker's repo); otherwise root's branch
    /// here, indexed.
    fn branch_list(
        &self,
        client: Option<(&dyn Remote, &str)>,
        branch: &str,
    ) -> Result<BTreeMap<String, String>> {
        let root = self.store.paths().project_root.clone();
        let Some((client, project)) = client else {
            self.fetch_carved_trackers()?;
            let Ok(tip) = self
                .source
                .rev_parse(&local_tracker_ref(&self.root.name, branch))
            else {
                return Ok(BTreeMap::new());
            };
            return crate::compose::index(&root, &self.root.name, &tip);
        };
        let view = client.project(project)?;
        let list = view
            .branches
            .iter()
            .find(|candidate| candidate.name == branch)
            .map(|candidate| candidate.list.clone())
            .ok_or_else(|| {
                NewgitError::Unsupported(format!("{project} has no branch `{branch}`"))
            })?;
        let mut snapshots = BTreeMap::new();
        // Every tracker's read password in one request.
        let repos: Vec<String> = list
            .keys()
            .map(|tracker| self.git_repo(project, tracker))
            .collect();
        let credentials = credentials_for(client, project, &repos, Scope::Read)?;
        let mut fetches = Vec::new();
        for ((tracker, commit), credential) in list.iter().zip(credentials) {
            let credential = credential?;
            let snapshot = self.snapshots_here(tracker)?;
            if snapshot {
                snapshots.insert(tracker.clone(), commit.clone());
            }
            fetches.push((tracker, snapshot, credential));
        }
        // Every tracker's at once, and its refs moved only once all came.
        GitSource::fetch_planned(
            &["-C", root.as_str()],
            &fetches,
            |(tracker, snapshot, credential)| {
                let url = credential.remote.clone().unwrap_or_default();
                let auth = basic_auth_header(credential);
                let mut refspecs = vec![format!("+refs/heads/*:refs/newgit/remote/{tracker}/*")];
                if *snapshot {
                    // Only the branches this asks about. A shallow commit
                    // ends what the remote sends, so a branch on top of a
                    // pin costs its new commits; every other branch would
                    // cost its whole history. Both asked after at once.
                    let heads: Vec<String> = BTreeSet::from(["main", branch])
                        .into_iter()
                        .map(|name| format!("refs/heads/{name}"))
                        .collect();
                    let asked: Vec<&str> = heads.iter().map(String::as_str).collect();
                    let there = GitSource::remote_refs(&url, &asked, Some(&auth))?;
                    refspecs = heads
                        .iter()
                        .filter(|head| there.contains_key(head.as_str()))
                        .map(|head| {
                            let name = head.trim_start_matches("refs/heads/");
                            format!("+{head}:refs/newgit/remote/{tracker}/{name}")
                        })
                        .collect();
                }
                Ok((!refspecs.is_empty()).then_some(crate::source::Fetch {
                    url,
                    refspecs,
                    auth: Some(auth),
                }))
            },
        )?;
        if let Some(commit) = list.get(&self.root.name) {
            self.bring_pins(&self.root.name, commit, &snapshots)?;
        }
        Ok(list)
    }

    /// Merge an instance's committed work into branch `into`
    /// (docs/design/trackers.md, *Merges and pull*). A merge is a view commit,
    /// split like any other: when `into` has moved on, the merge commit is
    /// made in the merger's view (each tracker's files merged by `git
    /// merge-tree`; a conflict moves nothing) and split, so a commit touching
    /// two trackers stays one commit, and a merger's signed merge commit
    /// comes back as itself. The commit point is root's ref, moved by one
    /// compare-and-swap; each child's `main` then catches up with what root
    /// pins, merging when it moved meanwhile.
    ///
    /// What is committed in the workspace now is what merges: a checkpoint is
    /// taken first. `newgit merge main` merges the project root — the
    /// instance `main` — so its own commits reach the shared branch the same
    /// way.
    pub fn merge(&self, instance: &str, into: &str) -> Result<MergeOutcome> {
        self.require_resolvable_graph()?;
        // The instance's lock, held to the end; the project root has none.
        let mut _lock = None;
        let mut dropped = BTreeSet::new();
        let mut warnings = Vec::new();
        let (name, checkpoint, head) = if instance == PROJECT_ROOT_INSTANCE {
            self.sync_project_root()?;
            let branch = self
                .project_branch()
                .unwrap_or_else(|| PROJECT_ROOT_INSTANCE.to_owned());
            let head = self.source.rev_parse(&format!("refs/heads/{branch}"))?;
            (PROJECT_ROOT_INSTANCE.to_owned(), String::new(), head)
        } else {
            let (lock, mut branch) = self.locked_branch(instance)?;
            _lock = Some(lock);
            let checkpoint = self.checkpoint_branch(
                &mut branch,
                Some(&format!("before `newgit merge` into {into}")),
                CheckpointReason::Explicit,
            )?;
            if self.remote.is_some()
                && let Some(error) = &checkpoint.sync_error
            {
                return Err(NewgitError::Unsupported(format!(
                    "`{instance}`'s work did not reach the remote, so it cannot merge there: {error}"
                )));
            }
            // What merges is what the checkpoint holds: the workspace as it
            // stands, on whatever branch it is. Off the instance's branch,
            // the checkpoint's warning says so, and that rides along.
            warnings = checkpoint.warnings.clone();
            let head = checkpoint.record.source.head_rev.clone();
            self.split_instance(&branch.slug, &head)?;
            dropped = branch.dropped;
            (branch.name, checkpoint.record.id, head)
        };
        if self.remote.is_some() {
            self.refuse_unpublished(&[&head])?;
        }
        let project = self.store.paths().project_root.clone();
        let theirs = self.split_view(&head, &dropped)?.root;

        // What `into` is now: on the remote, its index (its commits brought
        // here); otherwise root's branch here.
        let client = match &self.remote {
            Some(link) => Some((link.connect(Acting::Login)?, link.project.clone())),
            None => None,
        };
        let base = self.branch_list(
            client
                .as_ref()
                .map(|(client, project)| (client.as_ref(), project.as_str())),
            into,
        )?;
        let base_root = base.get(&self.root.name).cloned();

        let merged_root = match &base_root {
            None => theirs.clone(),
            Some(ours) if ours == &theirs || self.source.is_ancestor(&theirs, ours)? => {
                ours.clone()
            }
            Some(ours) if self.source.is_ancestor(ours, &theirs)? => theirs.clone(),
            Some(ours) => {
                match self.merge_by_pins(ours, &theirs, &format!("Merge `{name}` into {into}"))? {
                    // Root's own files untouched by the instance: each tracker merged
                    // in its own history, root only moving pins.
                    Some(merged) => merged,
                    None => {
                        // Both moved: the merge commit, made in this view and split.
                        let ours_view = self
                            .compose_here(&format!("refs/newgit/views/branches/{into}"), ours)?
                            .ok_or_else(|| {
                                NewgitError::Unsupported(format!("`{into}` composes to nothing"))
                            })?;
                        let view_merge = match self.merge_commits(
                            &ours_view,
                            &head,
                            &format!("Merge `{name}` into {into}"),
                        )? {
                            Ok(merged) => merged,
                            Err(files) => {
                                let all = self.all_definitions();
                                let mut by_tracker: BTreeMap<String, Vec<String>> = BTreeMap::new();
                                for file in files {
                                    let owner =
                                        crate::tracker::owner_of(&all, Utf8Path::new(&file))
                                            .map_or_else(
                                                || self.root.name.clone(),
                                                |owner| owner.name.clone(),
                                            );
                                    by_tracker.entry(owner).or_default().push(file);
                                }
                                let listed: Vec<String> = by_tracker
                                    .iter()
                                    .map(|(tracker, files)| {
                                        format!("`{tracker}`: {}", files.join(", "))
                                    })
                                    .collect();
                                return Err(NewgitError::Unsupported(format!(
                                    "`{instance}` conflicts with `{into}`, so nothing moved — {}. Bring \
                             `{into}` into the instance's workspace, resolve there, and merge again",
                                    listed.join("; ")
                                )));
                            }
                        };
                        self.split_view(&view_merge, &dropped)?.root
                    }
                }
            }
        };
        let list = crate::compose::index(&project, &self.root.name, &merged_root)?;
        let incoming = crate::compose::index(&project, &self.root.name, &theirs)?;
        let pairs: Vec<(&str, &str)> = list
            .iter()
            .map(|(tracker, commit)| (tracker.as_str(), commit.as_str()))
            .collect();
        self.refuse_dropped(&pairs, &format!("merging `{name}` into `{into}`"))?;

        // Each tracker: what happened to it.
        let mut trackers = Vec::new();
        for (tracker, commit) in &list {
            let action = match base.get(tracker) {
                None => TrackerMergeAction::New,
                Some(before) if before == commit => TrackerMergeAction::Unchanged,
                Some(_) if incoming.get(tracker) == Some(commit) => TrackerMergeAction::FastForward,
                Some(_) => TrackerMergeAction::Merged,
            };
            trackers.push(TrackerMerge {
                tracker: tracker.clone(),
                action,
                commit: commit.clone(),
            });
        }
        let moved: Vec<&TrackerMerge> = trackers
            .iter()
            .filter(|merge| merge.action != TrackerMergeAction::Unchanged)
            .collect();

        // Each child's `main` catches up with what root now pins: the pin
        // itself when `main` is behind it, a merge of the two when `main`
        // moved on meanwhile (an upstream sync), nothing when `main` has it.
        let remote_main = |tracker: &str| {
            self.source
                .rev_parse(&format!("refs/newgit/remote/{tracker}/main"))
                .ok()
        };
        // Only a merge into `main` moves them: another branch pins what it
        // pins, and a child's own `main` is the one `main` follows.
        let mut mains: Vec<(String, Option<String>, String)> = Vec::new();
        for merge in &moved {
            // A link new to the branch: its commit is its home's `main`
            // already, and nothing here may move that.
            if merge.tracker == self.root.name
                || into != "main"
                || (merge.action == TrackerMergeAction::New
                    && self.link_of(&merge.tracker).is_some())
            {
                continue;
            }
            let current = if client.is_some() {
                remote_main(&merge.tracker)
            } else {
                self.source
                    .rev_parse(&local_tracker_ref(&merge.tracker, "main"))
                    .ok()
            };
            // Git's "yes" holds on a snapshot; only its "no" means nothing.
            // Neither way round is a real merge, and a merge needs a base.
            // Each asked once, and again only after the history came.
            let ancestry = |main: &str| -> Result<(bool, bool)> {
                let behind = self.source.is_ancestor(&merge.commit, main)?;
                let ahead = !behind && self.source.is_ancestor(main, &merge.commit)?;
                Ok((behind, ahead))
            };
            let mut known = match &current {
                Some(main) => Some(ancestry(main)?),
                None => None,
            };
            if let (Some(main), Some((false, false))) = (&current, known) {
                self.need_history(&merge.tracker)?;
                known = Some(ancestry(main)?);
            }
            let caught_up = match (&current, known) {
                (None, _) | (_, None) => merge.commit.clone(),
                (Some(_), Some((true, _))) => continue,
                (Some(_), Some((_, true))) => merge.commit.clone(),
                // Its line was reset here (`pull --remote --force`, #442):
                // `main` is the old line, replaced, never merged back in.
                (Some(main), _) if self.reset_replaces(&merge.tracker, main, &merge.commit)? => {
                    merge.commit.clone()
                }
                (Some(main), _) => match self.merge_commits(
                    main,
                    &merge.commit,
                    &format!("Merge `{name}` into {into}"),
                )? {
                    Ok(merged) => merged,
                    Err(files) => {
                        return Err(NewgitError::Unsupported(format!(
                            "`{}`'s `main` moved since root last pinned it, and merging the two \
                             conflicts ({}): `newgit pull {}` in an instance, resolve, and merge \
                             that first",
                            merge.tracker,
                            files.join(", "),
                            merge.tracker
                        )));
                    }
                },
            };
            mains.push((merge.tracker.clone(), current, caught_up));
        }

        // What root is once this merge is in: its own commit, unless it
        // landed below root and root rolled up to something more.
        let mut landed_root = merged_root.clone();
        // What landed in each tracker, when the remote merged it.
        let mut landed_list: Option<BTreeMap<String, String>> = None;
        if !moved.is_empty()
            && let Some((client, project_key)) = &client
        {
            let mut pushed: Vec<(&str, &str)> = moved
                .iter()
                .map(|merge| (merge.tracker.as_str(), merge.commit.as_str()))
                .collect();
            pushed.extend(
                mains
                    .iter()
                    .map(|(tracker, _, commit)| (tracker.as_str(), commit.as_str())),
            );
            self.refuse_unpublished_trackers(&pushed)?;
            let push = |auth: &crate::remote::RepoCredential,
                        commit: &str,
                        target: &str,
                        lease: Option<&str>| {
                self.pushing(|| {
                    GitSource::push_leased(
                        &["-C", project.as_str()],
                        auth.remote.as_deref().unwrap_or_default(),
                        commit,
                        target,
                        lease,
                        &Some(basic_auth_header(auth).as_str()),
                    )
                })
            };
            // A tracker new to the branch comes in through a repo seeded
            // for it.
            for merge in moved
                .iter()
                .filter(|merge| merge.action == TrackerMergeAction::New)
            {
                // A link has its home's repo, and its commit is there
                // already: the remote is told where its home is.
                if let Some(home) = self.link_of(&merge.tracker) {
                    client.link_tracker(project_key, &merge.tracker, &home)?;
                    continue;
                }
                let seed = client.create_tracker_repo(project_key, &merge.tracker)?;
                push(&seed.credential, &merge.commit, "refs/heads/main", None)?;
            }
            // Objects first, sent before the merge begins: the remote pushes
            // each to its landing ref itself, so `begin` can read them (and
            // say where the merge lands, and who approves it) and hands out
            // no write password. Each commit this merge may land is sent;
            // the remote says which it may move.
            let mut sends: Vec<(&str, &str)> =
                vec![(self.root.name.as_str(), merged_root.as_str())];
            // A tracker new to the branch is not sent: its repo was seeded
            // with its commit just above, and the remote reads definitions
            // from `access`'s `main`, which has no definition for it until
            // this very merge lands, so it refuses the upload.
            let seeded: BTreeSet<&str> = moved
                .iter()
                .filter(|merge| merge.action == TrackerMergeAction::New)
                .map(|merge| merge.tracker.as_str())
                .collect();
            sends.extend(
                mains
                    .iter()
                    .filter(|(tracker, _, _)| !seeded.contains(tracker.as_str()))
                    .map(|(tracker, _, caught_up)| (tracker.as_str(), caught_up.as_str())),
            );
            if into != "main" {
                sends.extend(
                    moved
                        .iter()
                        .filter(|merge| {
                            merge.tracker != self.root.name
                                && merge.action != TrackerMergeAction::New
                        })
                        .map(|merge| (merge.tracker.as_str(), merge.commit.as_str())),
                );
            }
            let uploaded = self.upload_merge_objects(client.as_ref(), project_key, &sends)?;
            // The remote asks Git how each pin moves; whether this merge may
            // make each move is its call, not ours. Without the upload it
            // hands a write password for each tracker it may move.
            let begun = client.begin_merge(project_key, into, &base, &list, uploaded)?;
            let anchor = begun.anchor.clone();
            let credentials = begun.credentials;
            let writes = begun.writes;
            // What this merge may move: its password, or (sent already) none.
            enum Lands<'a> {
                Sent,
                With(&'a crate::remote::RepoCredential),
            }
            let credential_for = |tracker: &str| {
                if uploaded {
                    return writes
                        .iter()
                        .any(|write| write == tracker)
                        .then_some(Lands::Sent);
                }
                credentials
                    .iter()
                    .find(|credential| credential.tracker == tracker)
                    .map(|credential| Lands::With(&credential.credential))
            };
            // Objects first: each commit waits at a landing ref no one reads,
            // so nothing is held and another merge may run beside this one.
            // Pushing again after a run that stopped is harmless.
            let land_at = |lands: Lands, commit: &str| match lands {
                Lands::Sent => Ok(()),
                Lands::With(auth) => push(auth, commit, &crate::remote::landing_ref(commit), None),
            };
            if let Some(lands) = credential_for(&self.root.name) {
                land_at(lands, &merged_root)?;
            }
            let mut ref_moves = Vec::new();
            // On a branch other than `main`, a child's commit is kept on the
            // child's branch of the same name: its `main` is `main`'s to move.
            if into != "main" {
                for merge in moved.iter().filter(|merge| {
                    merge.tracker != self.root.name && merge.action != TrackerMergeAction::New
                }) {
                    let Some(lands) = credential_for(&merge.tracker) else {
                        continue;
                    };
                    land_at(lands, &merge.commit)?;
                    ref_moves.push(crate::remote::RefMove {
                        tracker: merge.tracker.clone(),
                        branch: into.to_owned(),
                        old: self
                            .source
                            .rev_parse(&format!("refs/newgit/remote/{}/{into}", merge.tracker))
                            .ok(),
                        new: merge.commit.clone(),
                    });
                }
            }
            for (tracker, before, caught_up) in &mains {
                let Some(lands) = credential_for(tracker) else {
                    continue;
                };
                land_at(lands, caught_up)?;
                ref_moves.push(crate::remote::RefMove {
                    tracker: tracker.clone(),
                    branch: "main".to_owned(),
                    old: before.clone(),
                    new: caught_up.clone(),
                });
            }
            // The commit point, and the only one: the remote moves the list
            // by compare-and-swap, then root's branch and each move follow.
            let landed = client.finish_merge(project_key, into, &base, &list, &ref_moves)?;
            warnings.extend(landed.behind);
            // Where it landed is the finish's to say: `begin` cannot read
            // the merge's commits yet, which arrive after it.
            let anchor = landed.anchor.or(anchor);
            // Merged on the remote onto what landed since this merge's base,
            // or landed below root and rolled up to (the Worker): root is
            // now the remote's, not this merge's own commit. Bring that
            // here, and everything it pins, so the next spawn starts from
            // what landed: two merges at once would otherwise each leave
            // only their own.
            // The merge has landed whatever happens here, so a failure is
            // said, not taken for the merge failing.
            if landed.merged
                || anchor
                    .as_deref()
                    .is_some_and(|anchor| anchor != self.root.name)
            {
                match self.branch_list(Some((client.as_ref(), project_key.as_str())), into) {
                    Ok(after) => {
                        if let Some(root) = after.get(&self.root.name) {
                            landed_root = root.clone();
                        }
                        if landed.merged {
                            landed_list = Some(after);
                        }
                    }
                    Err(error) => warnings.push(format!(
                        "landed, but root's new `{into}` was not brought here ({error}); the \
                         next `newgit merge` or spawn brings it"
                    )),
                }
            }
        }
        // Here: root's branch by compare-and-swap, then the children's.
        let root_ref = local_tracker_ref(&self.root.name, into);
        match &base_root {
            Some(before) if client.is_none() => crate::source::run_git_env(
                &[
                    "-C",
                    project.as_str(),
                    "update-ref",
                    &root_ref,
                    &merged_root,
                    before,
                ],
                &[],
            )
            .map(drop)
            .map_err(|_| {
                NewgitError::Unsupported(format!(
                    "`{into}` moved while this merge ran: merge again onto what it is now"
                ))
            })?,
            _ => self.source.update_ref(&root_ref, &landed_root)?,
        }
        let mut children: Vec<(&str, &str)> = Vec::new();
        if into == "main" {
            children.extend(
                mains
                    .iter()
                    .map(|(tracker, _, caught_up)| (tracker.as_str(), caught_up.as_str())),
            );
        } else {
            children.extend(
                moved
                    .iter()
                    .filter(|merge| merge.tracker != self.root.name)
                    .map(|merge| (merge.tracker.as_str(), merge.commit.as_str())),
            );
        }
        let updates: Vec<(String, String)> = children
            .iter()
            .map(|(tracker, commit)| {
                let commit = landed_list
                    .as_ref()
                    .and_then(|landed| landed.get(*tracker))
                    .map_or(*commit, String::as_str);
                (local_tracker_ref(tracker, into), commit.to_owned())
            })
            .collect();
        self.source.update_refs(&updates)?;
        let published: Vec<(&str, &str)> = std::iter::once(self.root.name.as_str())
            .chain(children.iter().map(|(tracker, _)| *tracker))
            .map(|tracker| (tracker, into))
            .collect();
        self.publish_carved_refs(&published)?;
        // The merge is done; bringing the project root along is a courtesy,
        // and its failing is said, not mistaken for the merge failing.
        let project_root = if name != PROJECT_ROOT_INSTANCE && into == PROJECT_ROOT_INSTANCE {
            match self.catch_up_project_root(&landed_root) {
                Ok(note) => note,
                Err(error) => Some(format!(
                    "the project root was not brought along to the merge: {error}"
                )),
            }
        } else {
            None
        };
        // Merged on the remote: what landed in each tracker is the remote's
        // to say, not this merge's own commits.
        let server_merged = landed_list.is_some();
        if let Some(landed) = &landed_list {
            trackers = landed
                .iter()
                .filter(|(tracker, commit)| {
                    base.get(*tracker) != Some(*commit)
                        && (list.get(*tracker) == Some(*commit)
                            || list.get(*tracker) != base.get(*tracker))
                })
                .map(|(tracker, commit)| TrackerMerge {
                    tracker: tracker.clone(),
                    action: if !base.contains_key(tracker) {
                        TrackerMergeAction::New
                    } else if list.get(tracker) == Some(commit) {
                        TrackerMergeAction::FastForward
                    } else {
                        TrackerMergeAction::Merged
                    },
                    commit: commit.clone(),
                })
                .collect();
        }
        Ok(MergeOutcome {
            instance: name,
            into: into.to_owned(),
            checkpoint,
            warnings,
            project_root,
            trackers,
            remote: client.map(|(_, project)| project),
            server_merged,
        })
    }

    /// The repo holding tracker `tracker`'s history for `project`: its own,
    /// or, for a tracker linked from elsewhere (`link`), its home's.
    /// Where tracker in Git `tracker` lives when it is linked from another
    /// project: its home, `<owner>/<project>[/<path>]`.
    fn link_of(&self, tracker: &str) -> Option<String> {
        self.carved
            .iter()
            .find(|definition| definition.name == tracker)
            .and_then(|definition| definition.link.clone())
    }

    fn git_repo(&self, project: &str, tracker: &str) -> String {
        match self.link_of(tracker) {
            Some(home) => home_repo(&home),
            None => format!("{}.t.{tracker}", project.replace('/', ".")),
        }
    }

    /// Send each of `sends` (a tracker, and its commit this merge lands) to
    /// the remote before the merge begins: one thin pack each, of what the
    /// tracker's repo lacks, judged by what was fetched from it. Whether all
    /// went; false (and nothing lost) when the remote would not take one,
    /// too large or from before uploads, and the merge pushes with a
    /// password as it did.
    fn upload_merge_objects(
        &self,
        client: &dyn Remote,
        project: &str,
        sends: &[(&str, &str)],
    ) -> Result<bool> {
        let repo = self.store.paths().project_root.clone();
        // Each pack made here, then all sent at once: each upload is a
        // round trip to Artifacts through the Worker, a second or more.
        let mut packs = Vec::new();
        for (tracker, commit) in sends {
            let mut wants = format!("{commit}\n");
            for have in crate::source::run_git_env(
                &[
                    "-C",
                    repo.as_str(),
                    "for-each-ref",
                    "--format=%(objectname)",
                    &format!("refs/newgit/remote/{tracker}/"),
                ],
                &[],
            )?
            .lines()
            {
                wants.push_str(&format!("^{have}\n"));
            }
            let pack = crate::objects::run(
                crate::git::command().arg("-C").arg(repo.as_str()).args([
                    "pack-objects",
                    "--revs",
                    "--thin",
                    "--stdout",
                    "-q",
                ]),
                "git pack-objects",
                Some(wants.as_bytes()),
            )?;
            if pack.len() > MERGE_UPLOAD_MAX_BYTES {
                return Ok(false);
            }
            packs.push((*tracker, *commit, pack));
        }
        let sent: Vec<Result<()>> = std::thread::scope(|scope| {
            let running: Vec<_> = packs
                .iter()
                .map(|(tracker, commit, pack)| {
                    scope.spawn(move || client.upload_objects(project, tracker, commit, pack))
                })
                .collect();
            running
                .into_iter()
                .map(|thread| thread.join().expect("an upload does not panic"))
                .collect()
        });
        let mut all = true;
        for result in sent {
            match result {
                Ok(()) => {}
                Err(NewgitError::UploadRefused(_)) => all = false,
                Err(error) => return Err(error),
            }
        }
        Ok(all)
    }

    /// After a merge into `main`, bring the project root along when it can be
    /// — a fast-forward to `main` composed — so the next spawn starts from
    /// the merged work, as `git pull` would. A project root with commits of
    /// its own is left alone. Says what happened.
    fn catch_up_project_root(&self, main: &str) -> Result<Option<String>> {
        let root = self.store.paths().project_root.clone();
        let Some(view) = self.compose_here("refs/newgit/views/branches/main", main)? else {
            return Ok(None);
        };
        let branch = self
            .project_branch()
            .unwrap_or_else(|| PROJECT_ROOT_INSTANCE.to_owned());
        let Ok(tip) = self.source.rev_parse(&format!("refs/heads/{branch}")) else {
            return Ok(None);
        };
        if tip == view {
            return Ok(None);
        }
        if !self.source.is_ancestor(&tip, &view)? {
            return Ok(Some(format!(
                "the project root's own branch, `{branch}` (checked out at `newgit init`), has \
                 commits `main` does not, so it was left as it is: `git merge {}` there brings \
                 the merge in, and `newgit merge main` publishes those commits",
                &view[..view.len().min(12)]
            )));
        }
        let checked_out =
            crate::source::run_git_env(&["-C", root.as_str(), "symbolic-ref", "-q", "HEAD"], &[])
                .is_ok_and(|head| head.trim() == format!("refs/heads/{branch}"));
        if checked_out {
            if crate::source::run_git_env(
                &["-C", root.as_str(), "merge", "--ff-only", "-q", &view],
                &[],
            )
            .is_err()
            {
                return Ok(Some(format!(
                    "the project root could not fast-forward to the merge (uncommitted changes in \
                     the way?): `git merge --ff-only {}` there when ready",
                    &view[..view.len().min(12)]
                )));
            }
        } else {
            self.source
                .update_ref(&format!("refs/heads/{branch}"), &view)?;
        }
        Ok(Some(format!(
            "the project root's `{branch}` fast-forwarded to the merge"
        )))
    }

    /// A real merge of two commits — two views, or two commits of one
    /// tracker: the merge commit, by whoever runs this (signed when they
    /// sign), or the files that conflict.
    /// Merge root commit `theirs` into `ours` tracker by tracker, when that
    /// is all it takes: since they parted, `theirs` changed nothing of root's
    /// own but pins, and each pin it moved either `ours` left alone or one
    /// side's commit descends from the other's in that tracker's own history.
    /// Root is then `ours` with those pins, a merge of the two. None when it
    /// takes more (root's own files, or a tracker both sides moved apart):
    /// the merge is made in the composed view.
    ///
    /// The view merge is three-way over composed history, which holds a
    /// tracker's commits only where root kept them. A roll-up that could not
    /// keep the merge's own commit (another landing moved root's head first)
    /// writes one of its own, so the instance's last merge was never
    /// `main`'s view's ancestor, and its next one met an old base and
    /// "conflicted" on files only it had changed (seen on the dev remote).
    fn merge_by_pins(&self, ours: &str, theirs: &str, message: &str) -> Result<Option<String>> {
        let repo = self.store.paths().project_root.clone();
        let git = |args: &[&str]| -> Result<String> {
            let mut full = vec!["-C", repo.as_str()];
            full.extend_from_slice(args);
            Ok(crate::source::run_git_env(&full, &[])?.trim().to_owned())
        };
        let Ok(base) = git(&["merge-base", ours, theirs]) else {
            return Ok(None);
        };
        let changed = git(&["diff-tree", "-r", "--name-only", &base, theirs])?;
        if changed.is_empty() {
            return Ok(Some(ours.to_owned()));
        }
        let pins_dir = format!("{}/", crate::compose::PINS_DIR);
        if !changed.lines().all(|path| path.starts_with(&pins_dir)) {
            return Ok(None);
        }
        let pin_at = |commit: &str, path: &str| -> Result<Option<String>> {
            let line = git(&["ls-tree", commit, "--", path])?;
            Ok(line
                .split_whitespace()
                .nth(2)
                .filter(|_| line.starts_with("160000"))
                .map(str::to_owned))
        };
        let mut pins = Vec::new();
        for path in changed.lines() {
            let Some(their_pin) = pin_at(theirs, path)? else {
                return Ok(None);
            };
            let base_pin = pin_at(&base, path)?;
            let our_pin = pin_at(ours, path)?;
            let pin = match &our_pin {
                None => return Ok(None),
                Some(our_pin) if base_pin.as_deref() == Some(our_pin.as_str()) => their_pin,
                Some(our_pin) if our_pin == &their_pin => continue,
                Some(our_pin) if self.source.is_ancestor(our_pin, &their_pin)? => their_pin,
                Some(our_pin) if self.source.is_ancestor(&their_pin, our_pin)? => continue,
                Some(_) => return Ok(None),
            };
            pins.push((path.to_owned(), pin));
        }
        // `ours` with those pins: a tree of its own, in a scratch index.
        let index =
            tempfile::NamedTempFile::new().map_err(|source| NewgitError::io(&repo, source))?;
        let index_path = index.path().to_string_lossy().into_owned();
        let env = [("GIT_INDEX_FILE".to_owned(), index_path)];
        let with_index = |args: &[&str]| -> Result<String> {
            let mut full = vec!["-C", repo.as_str()];
            full.extend_from_slice(args);
            Ok(crate::source::run_git_env(&full, &env)?.trim().to_owned())
        };
        with_index(&["read-tree", ours])?;
        for (path, pin) in &pins {
            with_index(&[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{pin},{path}"),
            ])?;
        }
        let tree = with_index(&["write-tree"])?;
        let merged = git(&[
            "commit-tree",
            &tree,
            "-p",
            ours,
            "-p",
            theirs,
            "-m",
            message,
        ])?;
        Ok(Some(merged))
    }

    /// [`Self::merge_commits`] for a pull: the merge of `ours` with an export
    /// target's `theirs` is the same commit wherever it is made. It is
    /// newgit's, made on nobody's behalf ([`crate::source::NEWGIT_NAME`], as
    /// an endpoint's `Merge main from github` is), dated as the parent
    /// committed last (`theirs` on a tie), and never signed. So two
    /// instances pulling the same two tips make one commit, and merging both
    /// lands one merge, not three. Unsigned, it is refused by a target that
    /// requires signed commits (docs/design/trackers.md).
    fn merge_pulled(
        &self,
        ours: &str,
        theirs: &str,
        message: &str,
    ) -> Result<std::result::Result<String, Vec<String>>> {
        let project = self.store.paths().project_root.clone();
        let dated = |commit: &str| -> Result<(i64, String)> {
            let line = crate::source::run_git_env(
                &[
                    "-C",
                    project.as_str(),
                    "log",
                    "-1",
                    "--format=%ct%x00%cd",
                    "--date=raw",
                    commit,
                ],
                &[],
            )?;
            let (time, date) = line.trim().split_once('\0').unwrap_or_default();
            Ok((time.parse().unwrap_or(0), date.to_owned()))
        };
        let ours_at = dated(ours)?;
        let theirs_at = dated(theirs)?;
        let (_, date) = if ours_at.0 > theirs_at.0 {
            ours_at
        } else {
            theirs_at
        };
        let mut env: Vec<(String, String)> = [
            ("GIT_AUTHOR_NAME", crate::source::NEWGIT_NAME),
            ("GIT_AUTHOR_EMAIL", crate::source::NEWGIT_EMAIL),
            ("GIT_AUTHOR_DATE", date.as_str()),
            ("GIT_COMMITTER_NAME", crate::source::NEWGIT_NAME),
            ("GIT_COMMITTER_EMAIL", crate::source::NEWGIT_EMAIL),
            ("GIT_COMMITTER_DATE", date.as_str()),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
        env.extend(crate::source::config_env(&[("commit.gpgSign", "false")]));
        crate::source::merge_commits(&project, ours, theirs, message, &env)
    }

    fn merge_commits(
        &self,
        ours: &str,
        theirs: &str,
        message: &str,
    ) -> Result<std::result::Result<String, Vec<String>>> {
        crate::source::merge_commits(&self.store.paths().project_root, ours, theirs, message, &[])
    }

    /// Publish an instance's work for checkpoint `record`: its committed work
    /// (split already) and its uncommitted work (split here, off the branch),
    /// as a root commit each, indexed. A tracker the instance changed — its
    /// commit is neither the default branch's nor the one it last shared
    /// with it (`pins_shared_with_main`) — is returned with its head and tip
    /// commits, for [`Self::fork_sends`] to fork the first time and push its
    /// branch (`refs/heads/<instance>`) and the checkpoint's commit to.
    /// Returns the checkpoint as indexes, too.
    ///
    /// `head` is what splitting the record's head made (the sync split it
    /// into the instance's branches just before).
    fn publish_code(
        &self,
        remote: &dyn Remote,
        project: &str,
        branch: &BranchInstance,
        record: &CheckpointRecord,
        head: crate::compose::State,
    ) -> Result<(crate::checkpoint::CodeState, Vec<Changed>)> {
        let tip = match &record.source.dirty_rev {
            None => head.clone(),
            Some(dirty) => self.split_view(dirty, &branch.dropped)?.index,
        };

        let view = remote.project(project)?;
        let main = view.default_list().cloned().unwrap_or_default();
        // Nothing the remote's `main` lacks that a reset dropped (#442): an
        // instance still on the old line keeps it here, never sends it.
        let sending: Vec<(&str, &str)> = tip
            .iter()
            .flat_map(|(tracker, tip_commit)| {
                [Some(tip_commit), head.get(tracker)]
                    .into_iter()
                    .flatten()
                    .filter(|commit| main.get(tracker) != Some(*commit))
                    .map(move |commit| (tracker.as_str(), commit.as_str()))
            })
            .collect();
        self.refuse_dropped(&sending, "sending this checkpoint to the remote")?;
        let mut shared = None;
        let mut changed = Vec::new();
        for (tracker, tip_commit) in &tip {
            let head_commit = head.get(tracker).unwrap_or(tip_commit);
            if main.get(tracker) == Some(head_commit) && head_commit == tip_commit {
                continue;
            }
            if !main.contains_key(tracker) {
                return Err(NewgitError::Unsupported(format!(
                    "`{tracker}` is not on {project}'s `{}` yet, so this instance has no fork of \
                     it to push to: a tracker in Git made after the project reached the remote \
                     joins it through `newgit merge`",
                    view.default_branch
                )));
            }
            // Behind `main` is not changed: `main` moved, not this instance.
            if head_commit == tip_commit {
                let pins = shared.get_or_insert_with(|| {
                    self.pins_shared_with_main(remote, project, &head, &main)
                });
                if pins.get(tracker) == Some(head_commit) {
                    continue;
                }
            }
            changed.push((tracker.clone(), head_commit.clone(), tip_commit.clone()));
        }
        Ok((crate::checkpoint::CodeState { head, tip }, changed))
    }

    /// What `changed` (a tracker in Git, and its head and tip commits, from
    /// [`Self::publish_code`]) sends to each fork, each fork asked for at once
    /// (one made already costs nothing: it is remembered).
    fn fork_sends(
        &self,
        remote: &dyn Remote,
        project: &str,
        branch: &BranchInstance,
        checkpoint_id: &str,
        changed: Vec<Changed>,
    ) -> Result<Vec<Outgoing>> {
        let root = self.store.paths().project_root.clone();
        let forks = crate::concurrent::each(&changed, |(tracker, _, _)| {
            self.fork_of(remote, project, branch, tracker)
        });
        let mut sends = Vec::new();
        for ((tracker, head_commit, tip_commit), fork) in changed.into_iter().zip(forks) {
            let fork = fork?;
            sends.push(Outgoing {
                tracker,
                repo: fork.repo,
                url: fork.remote,
                location: vec!["-C".to_owned(), root.to_string()],
                refspecs: vec![
                    format!("+{head_commit}:refs/heads/{}", branch.slug),
                    format!("+{tip_commit}:{}", fork_checkpoint_ref(checkpoint_id)),
                ],
                fork: true,
            });
        }
        Ok(sends)
    }

    /// Push every one of `sends`, at once, each with its credential (one
    /// request for all of them). Each tracker that went is remembered as
    /// sent, even when another failed; the first failure, in `sends`'
    /// order, is returned. A tracker outside Git the remote has no
    /// credential for yet (404: its definition is not on the default branch)
    /// is not pushed, and returned with the remote's reason.
    fn push_outgoing(
        &self,
        remote: &dyn Remote,
        project: &str,
        branch: &BranchInstance,
        sends: Vec<Outgoing>,
    ) -> Result<Vec<(String, String)>> {
        // The invariant, whatever path got here: nothing a push would send
        // of a tracker whose audience is not `public` is plaintext. Checked
        // for every send before any credential is asked for or anything
        // goes, so a refusal sends nothing of any tracker.
        for send in sends.iter().filter(|send| !send.fork) {
            let definition = self.definition(&send.tracker)?;
            let tips: Vec<&str> = send
                .refspecs
                .iter()
                .filter_map(|refspec| refspec.trim_start_matches('+').split_once(':'))
                .map(|(source, _)| source)
                .collect();
            self.refuse_plaintext_push(definition, &tips, Some(branch))?;
        }
        let repos: Vec<String> = sends.iter().map(|send| send.repo.clone()).collect();
        let credentials = credentials_for(remote, project, &repos, Scope::Write)?;
        let mut left_out = Vec::new();
        let mut going = Vec::new();
        for (send, credential) in sends.into_iter().zip(credentials) {
            match credential {
                Ok(credential) => going.push((send, credential)),
                // 404 is a tracker whose definition is not on the default
                // branch yet, which a later checkpoint can still bring. A 403
                // is a real refusal (not a member, not in the audience):
                // waiting will not change it, so it fails the sync. A fork
                // the remote just made has no such excuse.
                Err(NewgitError::Remote {
                    status: 404,
                    message,
                }) if !send.fork => left_out.push((send.tracker, message)),
                Err(error) => return Err(error),
            }
        }
        let push = |(send, credential): &(Outgoing, crate::remote::RepoCredential)| {
            let location: Vec<&str> = send.location.iter().map(String::as_str).collect();
            let url = send
                .url
                .clone()
                .or_else(|| credential.remote.clone())
                .unwrap_or_default();
            // Asked for again part way when it is about to lapse: a fork's
            // first push can carry a whole history, in steps, for longer
            // than one credential lasts.
            let auth = crate::remote::RenewedCredential::new(credential.clone(), || {
                remote.credential(project, &send.repo, Scope::Write)
            });
            GitSource::push_refs(&location, &url, &send.refspecs, &auth)
        };
        let mut pushed = crate::concurrent::each(&going, push);
        // A snapshot clone's push the remote refused for its shallow history:
        // every mounted tracker's history fetched, once, then those again.
        let refused: Vec<usize> = pushed
            .iter()
            .enumerate()
            .filter(|(index, result)| {
                going[*index].0.fork && result.as_ref().is_err_and(crate::source::refused_shallow)
            })
            .map(|(index, _)| index)
            .collect();
        // Whatever fails here is the push's failure, said first; the pushes
        // that landed are still recorded below.
        let mut failed = None;
        if !refused.is_empty() {
            let history = || -> Result<bool> {
                let held = crate::snapshots::held(&self.store.paths().project_root)?;
                if held.is_empty() {
                    return Ok(false);
                }
                if let Some(Err(error)) = pushed.get(refused[0]) {
                    eprintln!(
                        "the remote refused a push from this snapshot clone ({error}); fetching \
                         every mounted tracker's history and pushing again"
                    );
                }
                for tracker in held.keys() {
                    self.need_history(tracker)?;
                }
                Ok(true)
            };
            match history() {
                Ok(true) => {
                    let again: Vec<&(Outgoing, crate::remote::RepoCredential)> =
                        refused.iter().map(|index| &going[*index]).collect();
                    let retried = crate::concurrent::each(&again, |send| push(send));
                    for (index, result) in refused.into_iter().zip(retried) {
                        pushed[index] = result;
                    }
                }
                Ok(false) => {}
                Err(error) => failed = Some(error),
            }
        }
        for ((send, _), result) in going.iter().zip(pushed) {
            match result {
                Ok(()) if !send.fork => self.record_pushed(&send.repo, &send.refspecs),
                Ok(()) => {}
                Err(error) => {
                    failed.get_or_insert(error);
                }
            }
        }
        match failed {
            Some(error) => Err(error),
            None => Ok(left_out),
        }
    }

    /// What the root commit an instance last shared with `main` pins. Those
    /// commits are on the remote already, so a tracker still at one has
    /// nothing to send, and no fork to make: a large tracker's costs minutes.
    /// Empty when it cannot be told, which only means forking as before.
    fn pins_shared_with_main(
        &self,
        remote: &dyn Remote,
        project: &str,
        head: &BTreeMap<String, String>,
        main: &BTreeMap<String, String>,
    ) -> BTreeMap<String, String> {
        let pins = || -> Result<BTreeMap<String, String>> {
            let (Some(ours), Some(theirs)) = (head.get(&self.root.name), main.get(&self.root.name))
            else {
                return Ok(BTreeMap::new());
            };
            let root = self.store.paths().project_root.clone();
            let holds = |commit: &str| {
                let object = format!("{commit}^{{commit}}");
                crate::source::run_git_env(&["-C", root.as_str(), "cat-file", "-e", &object], &[])
                    .is_ok()
            };
            if !holds(theirs) {
                let repo = format!("{}.t.{}", project.replace('/', "."), self.root.name);
                let credential = remote.credential(project, &repo, Scope::Read)?;
                GitSource::fetch_refs(
                    &["-C", root.as_str()],
                    credential.remote.as_deref().unwrap_or_default(),
                    &[format!("+refs/heads/main:{ROOT_MAIN_ON_REMOTE}")],
                    Some(&basic_auth_header(&credential)),
                )?;
            }
            let base = crate::source::run_git_env(
                &["-C", root.as_str(), "merge-base", ours, theirs],
                &[],
            )?;
            let mut objects = crate::objects::Objects::open(&root)?;
            let tree = objects.commit(base.trim())?.tree;
            crate::compose::pins_in(&mut objects, &tree)
        };
        pins().unwrap_or_else(|error| {
            eprintln!("newgit: could not tell what this instance shares with `main`: {error}");
            BTreeMap::new()
        })
    }

    /// Bring a checkpoint's code here and compose it: each tracker in Git
    /// its index names that this person may read is fetched — from the
    /// author's fork when the author changed it, from the tracker's own repo
    /// otherwise — and root's two commits composed into two views, the
    /// committed work and the checkpoint's tip. A tracker this person may not
    /// read is left out, and said so.
    fn import_code(
        &self,
        remote: &dyn Remote,
        project: &str,
        from_slug: &str,
        checkpoint_id: &str,
        code: &crate::checkpoint::CodeState,
        warnings: &mut Vec<String>,
    ) -> Result<ImportedCode> {
        let root_name = self.root.name.clone();
        let (Some(head_root), Some(tip_root)) =
            (code.head.get(&root_name), code.tip.get(&root_name))
        else {
            return Err(NewgitError::Unsupported(format!(
                "checkpoint {from_slug}/{checkpoint_id} names no commit of `{root_name}`, so it \
                 cannot be composed here; checkpoint it again with this newgit"
            )));
        };
        let root = self.store.paths().project_root.clone();
        let forks = remote.instance(project, from_slug)?.forks;
        // Which repo each tracker comes from, and, for a snapshot from the
        // author's fork, its own repo too: every password in one request.
        let names: BTreeSet<&String> = code.head.keys().chain(code.tip.keys()).collect();
        let mut imports = Vec::new();
        let mut repos = Vec::new();
        for tracker in names {
            let forked = forks.contains(tracker);
            let snapshot = self.snapshots_here(tracker)?;
            repos.push(if forked {
                fork_repo(project, from_slug, tracker)
            } else {
                self.git_repo(project, tracker)
            });
            let at = repos.len() - 1;
            let own = (forked && snapshot).then(|| {
                repos.push(self.git_repo(project, tracker));
                repos.len() - 1
            });
            imports.push((tracker.clone(), forked, snapshot, at, own));
        }
        let mut credentials: Vec<Option<Result<crate::remote::RepoCredential>>> =
            credentials_for(remote, project, &repos, Scope::Read)?
                .into_iter()
                .map(Some)
                .collect();
        let mut take = |index: usize| {
            credentials
                .get_mut(index)
                .and_then(Option::take)
                .unwrap_or_else(|| {
                    Err(NewgitError::Remote {
                        status: 0,
                        message: format!("the remote sent no credential for {}", repos[index]),
                    })
                })
        };
        let mut taken = Vec::new();
        for (tracker, forked, snapshot, at, own) in imports {
            let credential = take(at);
            // A snapshot's own repo matters only once its fork is readable.
            let own = match own.map(&mut take) {
                Some(Err(error)) if credential.is_ok() => return Err(error),
                own => own.and_then(Result::ok),
            };
            taken.push((tracker, forked, snapshot, credential, own));
        }
        let imports = taken;
        // Each tracker brought at once: each fetches into refs of its own.
        let brought =
            crate::concurrent::each(&imports, |(tracker, forked, snapshot, credential, own)| {
                self.import_tracker(
                    code,
                    from_slug,
                    checkpoint_id,
                    tracker,
                    *forked,
                    *snapshot,
                    credential,
                    own.as_ref(),
                )
            });
        let mut readable: BTreeSet<String> = BTreeSet::new();
        // Where whatever the author's fork did not bring is fetched from.
        let mut snapshot_sources: BTreeMap<String, crate::snapshots::Source> = BTreeMap::new();
        for ((tracker, ..), outcome) in imports.iter().zip(brought) {
            match outcome? {
                Imported::LeftOut(warning) => warnings.push(warning),
                Imported::Readable(source) => {
                    if let Some(source) = source {
                        snapshot_sources.insert(tracker.clone(), source);
                    }
                    readable.insert(tracker.clone());
                }
            }
        }
        if !readable.contains(&root_name) {
            return Err(NewgitError::Unsupported(format!(
                "checkpoint {from_slug}/{checkpoint_id} composes to nothing you may read"
            )));
        }
        if !snapshot_sources.is_empty() {
            let tips = [head_root.clone(), tip_root.clone()];
            let held = crate::snapshots::held(&root)?;
            for tracker in crate::snapshots::cutting_root(&root, &tips, &held)? {
                self.need_history(&tracker)?;
            }
            for commits in [&code.head, &code.tip] {
                let named: BTreeMap<String, String> = commits
                    .iter()
                    .filter(|(tracker, _)| snapshot_sources.contains_key(*tracker))
                    .map(|(tracker, commit)| (tracker.clone(), commit.clone()))
                    .collect();
                let absent = crate::snapshots::fetch_pins(
                    &root,
                    &self.root.name,
                    &tips,
                    &named,
                    &mut |tracker| Ok(snapshot_sources.get(tracker).cloned()),
                )?;
                if let Some((tracker, commit)) = absent.iter().find(|(_, commit)| {
                    code.head
                        .values()
                        .chain(code.tip.values())
                        .any(|named| named == commit)
                }) {
                    return Err(NewgitError::Unsupported(format!(
                        "`{tracker}`'s commit {commit} for checkpoint {from_slug}/{checkpoint_id} \
                         is not on the remote"
                    )));
                }
            }
        }
        let may_read = |tracker: &str| readable.contains(tracker);
        let base = format!("refs/newgit/views/imported/{from_slug}/{checkpoint_id}");
        let mut tips = vec![(format!("{base}/head"), head_root.clone())];
        if tip_root != head_root {
            tips.push((format!("{base}/tip"), tip_root.clone()));
        }
        let views = crate::compose::compose(
            &root,
            &root_name,
            &tips,
            &crate::compose::ComposeOptions {
                readable: &may_read,
                admit: None,
            },
        )?;
        let composed = |index: usize| {
            views
                .get(index)
                .and_then(|view| view.tip.clone())
                .ok_or_else(|| {
                    NewgitError::Unsupported(format!(
                        "checkpoint {from_slug}/{checkpoint_id} composes to nothing you may read"
                    ))
                })
        };
        let head = composed(0)?;
        let tip = if tip_root == head_root {
            head.clone()
        } else {
            composed(1)?
        };
        let trackers = code
            .head
            .iter()
            .filter(|(tracker, _)| readable.contains(*tracker))
            .map(|(tracker, commit)| (tracker.clone(), commit.clone()))
            .collect();
        Ok(ImportedCode {
            head,
            tip,
            trackers,
        })
    }

    /// Bring one tracker in Git of a checkpoint here, for
    /// [`Self::import_code`], with the credential the remote gave for its
    /// repo (`own`: for its own repo too, when it is a snapshot from the
    /// author's fork). Only its own refs are written, so trackers are
    /// brought at once.
    #[allow(clippy::too_many_arguments)]
    fn import_tracker(
        &self,
        code: &crate::checkpoint::CodeState,
        from_slug: &str,
        checkpoint_id: &str,
        tracker: &str,
        forked: bool,
        snapshot: bool,
        credential: &Result<crate::remote::RepoCredential>,
        own: Option<&crate::remote::RepoCredential>,
    ) -> Result<Imported> {
        let root = self.store.paths().project_root.clone();
        let credential = match credential {
            Ok(credential) => credential,
            Err(error) => {
                return Ok(Imported::LeftOut(format!(
                    "the tracker in Git `{tracker}` is left out: {error}"
                )));
            }
        };
        let url = credential.remote.as_deref().unwrap_or_default();
        let auth = basic_auth_header(credential);
        if snapshot {
            let source = if forked {
                // Not one commit deep: this instance's own checkpoint
                // pushes these commits on to its fork, which has none of
                // them, and a remote refuses a commit with its parents
                // cut. A plain fetch stops at the pin they are built on.
                let imported = format!("refs/newgit/imported-trackers/{tracker}");
                let refspecs = [
                    format!("+refs/heads/{from_slug}:{imported}/heads/{from_slug}"),
                    format!(
                        "+{}:{imported}/checkpoint",
                        fork_checkpoint_ref(checkpoint_id)
                    ),
                ];
                // Both in one fetch; one at a time only when one of them
                // is not on the fork, which fails a fetch of both.
                if GitSource::fetch_refs(&["-C", root.as_str()], url, &refspecs, Some(&auth))
                    .is_err()
                {
                    for refspec in refspecs {
                        let _ = GitSource::fetch_refs(
                            &["-C", root.as_str()],
                            url,
                            &[refspec],
                            Some(&auth),
                        );
                    }
                }
                let credential = match own {
                    Some(credential) => credential,
                    None => {
                        return Err(NewgitError::Unsupported(format!(
                            "no credential was asked for `{tracker}`'s own repo"
                        )));
                    }
                };
                crate::snapshots::Source {
                    url: credential.remote.clone().unwrap_or_default(),
                    auth: basic_auth_header(credential),
                }
            } else {
                crate::snapshots::Source {
                    url: url.to_owned(),
                    auth,
                }
            };
            return Ok(Imported::Readable(Some(source)));
        }
        // Every commit the checkpoint names of it is here already (a
        // tracker it did not change, which this machine has as far as
        // that): nothing to fetch. The credential above is still asked
        // for, since it says whether this person may read the tracker.
        let named: Vec<&String> = [code.head.get(tracker), code.tip.get(tracker)]
            .into_iter()
            .flatten()
            .collect();
        if !named.is_empty()
            && named.iter().all(|commit| {
                self.source
                    .rev_parse(&format!("{commit}^{{commit}}"))
                    .is_ok()
            })
        {
            return Ok(Imported::Readable(None));
        }
        let heads = format!("+refs/heads/*:refs/newgit/imported-trackers/{tracker}/heads/*");
        // A fork holds the checkpoint's own commit only when the tracker
        // had moved at that checkpoint; otherwise its heads have it. Both
        // in one fetch, and apart only when the checkpoint's is not there.
        let checkpoint = format!(
            "+{}:refs/newgit/imported-trackers/{tracker}/checkpoint",
            fork_checkpoint_ref(checkpoint_id)
        );
        let together = forked
            && GitSource::fetch_refs(
                &["-C", root.as_str()],
                url,
                &[heads.clone(), checkpoint],
                Some(&auth),
            )
            .is_ok();
        if !together {
            GitSource::fetch_refs(&["-C", root.as_str()], url, &[heads], Some(&auth))?;
        }
        for commit in named {
            if self
                .source
                .rev_parse(&format!("{commit}^{{commit}}"))
                .is_err()
            {
                return Err(NewgitError::Unsupported(format!(
                    "`{tracker}`'s commit {commit} for checkpoint {from_slug}/{checkpoint_id} \
                     is not on the remote"
                )));
            }
        }
        Ok(Imported::Readable(None))
    }

    /// Move `definition`'s pin in `instance` (the project root when `None`)
    /// to `new`, which came from `from` (a ref, or a target): one view
    /// commit, `Pull <tracker>: N commits from <from>`, authored by whoever
    /// runs it, holding the tracker's files at `new`, after which `mains`
    /// land on the trackers' `main`. Nothing when the pin already has `new`.
    /// How many commits came in, and the view commit.
    fn move_pin(
        &self,
        instance: Option<&str>,
        definition: &TrackerDefinition,
        new: &str,
        from: &str,
        mains: &[(String, String)],
    ) -> Result<(usize, Option<String>)> {
        let tracker = definition.name.as_str();
        let (slug, workspace, base) = self.pull_base(instance)?;
        let (pins, index) = self.base_pins(&base)?;
        let Some(old) = pins.get(tracker).cloned() else {
            let path = crate::tracker::tracker_path(tracker);
            return Err(NewgitError::Unsupported(match &definition.parent {
                // Its pin is its parent's commit, which plain pull makes.
                Some(parent) if index.contains_key(tracker) => format!(
                    "`{path}` is mounted inside `{}`, so its pin moves in a commit of that \
                     tracker, not of root: `newgit pull {path}` takes what is new on its export \
                     target",
                    crate::tracker::tracker_path(parent)
                ),
                _ => format!(
                    "root does not mount `{path}` at {}: commit its definition first",
                    &base[..12]
                ),
            }));
        };
        if self.pin_move(tracker, &old, new)? == PinMove::UpToDate {
            self.land_tracker_branches(
                mains
                    .iter()
                    .map(|(tracker, main)| (tracker.as_str(), main.as_str())),
                "main",
            )?;
            return Ok((0, None));
        }
        let commits = self.commits_between(&old, new)?;
        let message = format!(
            "Pull {tracker}: {commits} commit{} from {from}",
            if commits == 1 { "" } else { "s" },
        );
        let moved = [(tracker.to_owned(), new.to_owned())];
        let view = self.commit_pins(
            &slug,
            workspace.as_deref(),
            &base,
            &moved,
            &message,
            definition.mount.as_str(),
            mains,
            &moved,
        )?;
        Ok((commits, Some(view)))
    }

    /// Where a pull in `instance` (the project root when `None`) starts: the
    /// instance's slug, its workspace (none for the project root), and the
    /// root commit its work splits to, which the pull's commit goes on.
    fn pull_base(&self, instance: Option<&str>) -> Result<(String, Option<Utf8PathBuf>, String)> {
        let project = self.store.paths().project_root.clone();
        let (slug, workspace, head) = match instance {
            Some(instance) if instance != PROJECT_ROOT_INSTANCE => {
                let branch = self.store.find_branch(instance)?;
                self.require_workspace(&branch)?;
                let head = crate::source::run_git_env(
                    &["-C", branch.workspace_path.as_str(), "rev-parse", "HEAD"],
                    &[],
                )?
                .trim()
                .to_owned();
                // The workspace's commits reach the project repo first.
                GitSource::fetch_refs(
                    &["-C", project.as_str()],
                    branch.workspace_path.as_str(),
                    &[format!("+HEAD:refs/newgit/pull/{}", branch.slug)],
                    None,
                )?;
                (
                    branch.slug.clone(),
                    Some(branch.workspace_path.clone()),
                    head,
                )
            }
            _ => {
                let branch = self.project_branch().ok_or_else(|| {
                    NewgitError::Unsupported("the project root has no branch of its own".to_owned())
                })?;
                let head = self.source.rev_parse(&format!("refs/heads/{branch}"))?;
                (PROJECT_ROOT_INSTANCE.to_owned(), None, head)
            }
        };
        self.split_instance(&slug, &head)?;
        let base = self.source.rev_parse(&local_tracker_ref(
            &self.root.name,
            &format!("instances/{slug}"),
        ))?;
        Ok((slug, workspace, base))
    }

    /// The pins root commit `base` holds itself, and every tracker it holds
    /// at any depth.
    fn base_pins(&self, base: &str) -> Result<(BTreeMap<String, String>, crate::compose::State)> {
        let project = self.store.paths().project_root.clone();
        let index = crate::compose::index(&project, &self.root.name, base)?;
        let mut objects = crate::objects::Objects::open(&project)?;
        let commit = objects.commit(base)?;
        let pins = crate::compose::pins_in(&mut objects, &commit.tree)?;
        Ok((pins, index))
    }

    /// How `tracker`'s pin would move from `old` to `new`. A fast-forward
    /// lands on the pin, so it can be told from here. Anything else could
    /// be a pin moving backwards, which only the history can tell.
    fn pin_move(&self, tracker: &str, old: &str, new: &str) -> Result<PinMove> {
        if new == old {
            return Ok(PinMove::UpToDate);
        }
        if self.source.is_ancestor(old, new)? {
            return Ok(PinMove::Forward);
        }
        self.need_history(tracker)?;
        Ok(if self.source.is_ancestor(new, old)? {
            PinMove::UpToDate
        } else if self.source.is_ancestor(old, new)? {
            PinMove::Forward
        } else {
            PinMove::Diverged
        })
    }

    /// How many commits `new` has that `old` does not.
    fn commits_between(&self, old: &str, new: &str) -> Result<usize> {
        let project = self.store.paths().project_root.clone();
        Ok(crate::source::run_git_env(
            &[
                "-C",
                project.as_str(),
                "rev-list",
                "--count",
                new,
                "--not",
                old,
            ],
            &[],
        )?
        .trim()
        .parse()
        .unwrap_or(0))
    }

    /// One view commit on root commit `base` of instance `slug` that moves
    /// each pin in `moved` (`(tracker, new)`), with `message`, authored by
    /// whoever runs it. The workspace (the project root when `None`) takes
    /// it before any branch moves, then `mains` land on the trackers'
    /// `main`, and `land` (every tracker's new commit, at any depth) on
    /// their branch for this instance. `mounts` names where the moved
    /// trackers sit, for the error when the workspace cannot take it.
    /// Returns the view commit.
    #[allow(clippy::too_many_arguments)]
    fn commit_pins(
        &self,
        slug: &str,
        workspace: Option<&Utf8Path>,
        base: &str,
        moved: &[(String, String)],
        message: &str,
        mounts: &str,
        mains: &[(String, String)],
        land: &[(String, String)],
    ) -> Result<String> {
        let pulled = self.pin_commit(base, moved, message)?;
        // Composed to a ref of its own, and taken by the workspace, before
        // any branch moves: a working tree that cannot take it leaves every
        // ref as it was, so the pull can simply run again.
        let view_ref = format!("refs/newgit/pull/view-{slug}");
        let view = self
            .compose_here(&view_ref, &pulled)?
            .ok_or_else(|| NewgitError::Unsupported("the pull composes to nothing".to_owned()))?;
        let taken = self.take_pull(workspace, mounts, &view_ref, &view);
        let _ = self.source.delete_ref(&view_ref);
        taken?;
        self.land_tracker_branches(
            mains
                .iter()
                .map(|(tracker, main)| (tracker.as_str(), main.as_str())),
            "main",
        )?;
        self.land_root_commit(slug, &pulled, land, &view)?;
        Ok(view)
    }

    /// A commit on `parent`, a commit of any tracker in Git, moving each of
    /// its pins in `moved` (`(name in its tree, new)`), with `message`,
    /// authored by whoever runs it.
    fn pin_commit(
        &self,
        parent: &str,
        moved: &[(String, String)],
        message: &str,
    ) -> Result<String> {
        let project = self.store.paths().project_root.clone();
        let tree = {
            let mut objects = crate::objects::Objects::open(&project)?;
            let commit = objects.commit(parent)?;
            let mut tree = commit.tree.clone();
            for (name, new) in moved {
                tree = objects.set_path(
                    &tree,
                    format!("{}/{name}", crate::compose::PINS_DIR),
                    Some((crate::objects::GITLINK_MODE.to_vec(), new.clone())),
                )?;
            }
            objects.flush()?;
            tree
        };
        Ok(crate::source::run_git_env(
            &[
                "-C",
                project.as_str(),
                "commit-tree",
                &tree,
                "-p",
                parent,
                "-m",
                message,
            ],
            &[],
        )?
        .trim()
        .to_owned())
    }

    /// Fast-forward `workspace` (the project root when `None`) to the pull's
    /// view commit `view`, composed at `view_ref`.
    fn take_pull(
        &self,
        workspace: Option<&Utf8Path>,
        mounts: &str,
        view_ref: &str,
        view: &str,
    ) -> Result<()> {
        let project = self.store.paths().project_root.clone();
        match workspace {
            Some(workspace) => {
                GitSource::fetch_refs(
                    &["-C", workspace.as_str()],
                    project.as_str(),
                    &[format!("+{view_ref}:refs/newgit/pulled")],
                    None,
                )?;
                crate::source::run_git_env(
                    &[
                        "-C",
                        workspace.as_str(),
                        "merge",
                        "--ff-only",
                        "-q",
                        "refs/newgit/pulled",
                    ],
                    &[],
                )
                .map_err(|error| {
                    NewgitError::Unsupported(format!(
                        "the workspace could not take the pull (uncommitted changes under \
                         `{mounts}`?), so nothing moved: commit or stash them and pull again: \
                         {error}"
                    ))
                })?;
            }
            None => {
                let branch = self.project_branch().unwrap_or_default();
                let checked_out = crate::source::run_git_env(
                    &["-C", project.as_str(), "symbolic-ref", "-q", "HEAD"],
                    &[],
                )
                .is_ok_and(|head| head.trim() == format!("refs/heads/{branch}"));
                if checked_out {
                    crate::source::run_git_env(
                        &["-C", project.as_str(), "merge", "--ff-only", "-q", view],
                        &[],
                    )
                    .map_err(|error| {
                        NewgitError::Unsupported(format!(
                            "the project root could not take the pull (uncommitted changes in \
                             the way?), so nothing moved: commit or stash them and pull again: \
                             {error}"
                        ))
                    })?;
                } else {
                    self.source
                        .update_ref(&format!("refs/heads/{branch}"), view)?;
                }
            }
        }
        Ok(())
    }

    /// The commit `definition`'s `follow` ref names: on the remote, that
    /// branch of its repo; here, its branch in the tracker store.
    fn follow_commit(&self, definition: &TrackerDefinition) -> Result<Option<String>> {
        self.tracker_branch_commit(&definition.name, &definition.follow)
    }

    /// The commit branch `branch` of tracker `tracker` is at: on the remote,
    /// that branch of its repo; here, its branch in the tracker store. The
    /// store answers only when the remote says it has no such repo (404) or
    /// no such branch: any other failure is the remote's, and returned, so
    /// nothing is ever decided on refs that may be stale.
    fn tracker_branch_commit(&self, tracker: &str, branch: &str) -> Result<Option<String>> {
        let project = self.store.paths().project_root.clone();
        if let Some(link) = &self.remote {
            let client = link.connect(Acting::Login)?;
            let repo = self.git_repo(&link.project, tracker);
            match client.credential(&link.project, &repo, Scope::Read) {
                Ok(credential) => {
                    let target = format!("refs/newgit/remote/{tracker}/{branch}");
                    match GitSource::fetch_refs(
                        &["-C", project.as_str()],
                        credential.remote.as_deref().unwrap_or_default(),
                        &[format!("+refs/heads/{branch}:{target}")],
                        Some(&basic_auth_header(&credential)),
                    ) {
                        Ok(()) => return Ok(Some(self.source.rev_parse(&target)?)),
                        Err(NewgitError::SourceCommand { stderr, .. })
                            if stderr.contains("couldn't find remote ref") => {}
                        Err(error) => return Err(error),
                    }
                }
                Err(NewgitError::Remote { status: 404, .. }) => {}
                Err(error) => return Err(error),
            }
        }
        self.fetch_carved_trackers()?;
        Ok(self
            .source
            .rev_parse(&local_tracker_ref(tracker, branch))
            .ok())
    }

    /// The mounted trackers view commit `view` holds behind their `follow`
    /// ref: `(tracker, commits behind, follow)`. What a spawn says, so
    /// nobody is surprised by an old pin; it never writes a commit.
    pub fn behind(&self, view: &str) -> Result<Vec<(String, usize, String)>> {
        let project = self.store.paths().project_root.clone();
        let Some((_, root_commit)) = crate::compose::read_root(&project, view)? else {
            return Ok(Vec::new());
        };
        let pins = {
            let mut objects = crate::objects::Objects::open(&project)?;
            let Some(commit) = objects.try_commit(&root_commit)? else {
                return Ok(Vec::new());
            };
            crate::compose::pins_in(&mut objects, &commit.tree)?
        };
        let mut behind = Vec::new();
        for (tracker, pin) in pins {
            let Some(definition) = self
                .carved
                .iter()
                .find(|definition| definition.name == tracker)
            else {
                continue;
            };
            let Ok(follow) = self
                .source
                .rev_parse(&local_tracker_ref(&tracker, &definition.follow))
            else {
                continue;
            };
            if follow == pin || !self.source.is_ancestor(&pin, &follow)? {
                continue;
            }
            let count: usize = crate::source::run_git_env(
                &[
                    "-C",
                    project.as_str(),
                    "rev-list",
                    "--count",
                    &follow,
                    "--not",
                    &pin,
                ],
                &[],
            )?
            .trim()
            .parse()
            .unwrap_or(0);
            behind.push((tracker, count, definition.follow.clone()));
        }
        Ok(behind)
    }

    /// Put a checkpoint on the remote so any member can spawn it: its source
    /// commits to the instance's fork, each remote-stored tracker's rev to
    /// that tracker's repo, and then — last, so it never names a ref that
    /// is not there — the record itself.
    ///
    /// Registers the instance first if an earlier attempt failed. Runs on
    /// the workspace's own token, so it works where only that token exists.
    ///
    /// A tracker outside Git the remote will not take a credential for is left
    /// out, and returned with the remote's reason, rather than failing the
    /// sync: most often it is new, and the remote reads its audience from
    /// its definition on the default branch, which only this very push or
    /// merge would put there. The record that goes up leaves it out too, so
    /// it never names a rev the remote does not have. Any other failure
    /// still fails the sync.
    /// Where `branch`'s fork of `tracker` is, remembered once the remote has
    /// made it: asking again costs a round trip on every checkpoint.
    ///
    /// Remembered for this instance, not its name (#500): `remove` deletes
    /// the forks on the remote, so an instance spawned again under the name
    /// has none until it asks. A record without the instance's id, written
    /// before it was kept, may be an earlier instance's and is asked again.
    fn fork_of(
        &self,
        remote: &dyn Remote,
        project: &str,
        branch: &BranchInstance,
        tracker: &str,
    ) -> Result<crate::remote::RepoLocation> {
        let path = forks_dir(&self.store.paths().project_root, &branch.slug)
            .join(format!("{tracker}.json"));
        if let Some(known) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<KnownFork>(&text).ok())
            && known.instance.as_deref() == Some(branch.id.as_str())
        {
            return Ok(known.fork);
        }
        let fork = remote.fork(project, &branch.slug, tracker)?;
        // Only a fork that exists: one still being made is asked about again.
        if fork.remote.is_some()
            && let Some(parent) = path.parent()
            && std::fs::create_dir_all(parent).is_ok()
            && let Ok(text) = serde_json::to_string(&KnownFork {
                instance: Some(branch.id.clone()),
                fork: fork.clone(),
            })
        {
            let _ = std::fs::write(&path, text);
        }
        Ok(fork)
    }

    /// Whether every ref `refspecs` sends to `repo` is, as it stands, what
    /// was last sent there: a tracker this checkpoint did not change.
    fn pushed_already(&self, repo: &str, refspecs: &[String]) -> bool {
        let mut pairs = Vec::with_capacity(refspecs.len());
        for refspec in refspecs {
            let Some((source, destination)) = refspec.trim_start_matches('+').split_once(':')
            else {
                return false;
            };
            // Full ref names, so one `for-each-ref` reads both sides of
            // every refspec; or a full commit id, compared as it is.
            let commit = matches!(source.len(), 40 | 64)
                && source.bytes().all(|byte| byte.is_ascii_hexdigit());
            if !source.starts_with("refs/") && !commit {
                return false;
            }
            pairs.push((source.to_owned(), self.sent_ref(repo, destination)));
        }
        let store = format!("--git-dir={}", self.store.paths().tracker_store);
        let mut args = vec![
            store.as_str(),
            "for-each-ref",
            "--format=%(objectname) %(refname)",
        ];
        args.extend(
            pairs
                .iter()
                .flat_map(|(source, sent)| [source.as_str(), sent.as_str()]),
        );
        let Ok(listing) = crate::source::run_git_env(&args, &[]) else {
            return false;
        };
        let refs: BTreeMap<&str, &str> = listing
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(oid, name)| (name, oid))
            .collect();
        pairs.iter().all(|(source, sent)| {
            let now = if source.starts_with("refs/") {
                refs.get(source.as_str()).copied()
            } else {
                Some(source.as_str())
            };
            matches!(
                (now, refs.get(sent.as_str())),
                (Some(now), Some(sent)) if now == *sent
            )
        })
    }

    /// Remember what `refspecs` just sent to `repo` (see [`Self::pushed_already`]).
    fn record_pushed(&self, repo: &str, refspecs: &[String]) {
        let store = format!("--git-dir={}", self.store.paths().tracker_store);
        // One transaction for them all; one at a time, each on its own, if
        // that fails (a source that is not there leaves the rest recorded).
        let mut transaction = String::new();
        for refspec in refspecs {
            if let Some((source, destination)) = refspec.trim_start_matches('+').split_once(':') {
                transaction.push_str(&format!(
                    "update {} {source}\n",
                    self.sent_ref(repo, destination)
                ));
            }
        }
        let together = !transaction.is_empty()
            && crate::source::run_git_stdin(
                &[&store, "update-ref", "--stdin"],
                transaction.as_bytes(),
            )
            .is_ok();
        for refspec in refspecs.iter().filter(|_| !together) {
            let Some((source, destination)) = refspec.trim_start_matches('+').split_once(':')
            else {
                continue;
            };
            let _ = crate::source::run_git_env(
                &[
                    &store,
                    "update-ref",
                    &self.sent_ref(repo, destination),
                    source,
                ],
                &[],
            );
        }
        // What the remote has changed: what a send would carry with it.
        self.forget_unsent();
    }

    fn sync_checkpoint(
        &self,
        branch: &mut BranchInstance,
        record: &CheckpointRecord,
    ) -> Result<Synced> {
        let Some(link) = &self.remote else {
            return Ok(Synced::default());
        };
        self.register_remote(branch)?;
        let Some(binding) = branch.remote.clone() else {
            return Ok(Synced::default());
        };
        // Nothing is uploaded until everything it would carry is checked:
        // the checkpoint ref — the uncommitted-work commit included — and
        // every commit behind it, every parent of every merge, back to the
        // history newgit adopted (root's `main`). A secret committed after
        // that never reaches newgit's remote, even one already pushed
        // somewhere else by plain Git: it has to come out of the history.
        self.refuse_unpublished(&[&record.source.store_ref])?;
        let head = self
            .split_instance_outcome(&branch.slug, &record.source.head_rev)?
            .index;

        let remote = link.connect(Acting::Workspace(&branch.workspace_path))?;
        let (code, changed) =
            self.publish_code(remote.as_ref(), &binding.project, branch, record, head)?;
        let mut record = record.clone();
        record.code = code;

        let mut login = None;
        // What each tracker would send, and where, every one checked before
        // any fork is asked for, so a refusal leaves nothing on the remote:
        // then each fork, every password in one request, every push at once.
        let mut outside = Vec::new();
        let mut unsealed = Vec::new();
        let mut first_public = Vec::new();
        for state in &record.tracker_states {
            let Some(rev) = &state.content_rev else {
                continue;
            };
            let definition = self.definition(&state.name)?;
            // Not encrypted to its audience in this command (no key, or the
            // remote out of reach when it was captured): kept here, left out,
            // and sent by the first checkpoint that can encrypt it.
            if let Some(found) = self.unsealed(&state.name) {
                if found.refused {
                    return Err(NewgitError::WrongIdentity {
                        tracker: state.name.clone(),
                        message: format!("{}; so it was not sent", found.why),
                    });
                }
                unsealed.push((state.name.clone(), found.why));
                continue;
            }
            if !definition.encrypted_to_audience() && self.remote_has_own(&state.name).is_empty() {
                first_public.push(state.name.clone());
            }
            // Nothing in plaintext, and nothing to a stale audience (#338).
            self.refuse_plaintext(definition, rev)?;
            // A per-user `main` rides along. Merged while no remote was
            // linked, or before newgit encrypted anything, it is plaintext:
            // encrypted here, since nothing else moves it (#493), then
            // checked like everything else sent.
            let user_main = if definition.audience == "user"
                && let Some(main) = self.lane(&state.name).main()
            {
                let main = self.sealed_user_main(definition, &main, branch)?;
                self.refuse_plaintext_main(definition, &main)?;
                // Encrypted, but perhaps to keys the owner no longer has,
                // when encrypting it again failed for another reason.
                self.refuse_stale(definition, &main, Some(branch))?;
                Some(self.lane(&state.name).full(&main)?)
            } else {
                None
            };
            self.refuse_stale(definition, rev, Some(branch))?;
            if login.is_none() {
                login = Some(remote.me()?.login);
            }
            let repo = tracker_repo(
                &binding.project,
                definition,
                login.as_deref().unwrap_or_default(),
            );
            let prefix = format!("refs/trackers/{}", state.name);
            let pin = format!("{prefix}/pins/{rev}");
            let instance = format!("{prefix}/instances/{}", branch.slug);
            // What was checked, by the refs that name it: never the
            // instance branch or `main` as they stand, which may have moved
            // past it (a tracker this checkpoint did not capture, whose
            // branch is at a commit made offline).
            let mut refspecs = vec![format!("{pin}:{pin}"), format!("+{pin}:{instance}")];
            if let Some(main) = user_main {
                refspecs.push(format!("+{main}:{prefix}/main"));
            }
            // Sent already, every ref as it is now: no credential and no push.
            if self.pushed_already(&repo, &refspecs) {
                continue;
            }
            let location = format!("--git-dir={}", self.store.paths().tracker_store);
            outside.push(Outgoing {
                tracker: state.name.clone(),
                repo,
                url: None,
                location: tracker_push_location(&location, definition)
                    .into_iter()
                    .map(ToOwned::to_owned)
                    .collect(),
                refspecs,
                fork: false,
            });
        }
        let mut sends = self.fork_sends(
            remote.as_ref(),
            &binding.project,
            branch,
            &record.id,
            changed,
        )?;
        sends.extend(outside);
        let left_out = self.push_outgoing(remote.as_ref(), &binding.project, branch, sends)?;

        record.not_synced = left_out
            .iter()
            .chain(&unsealed)
            .map(|(name, _)| name.clone())
            .collect();
        record
            .tracker_states
            .retain(|state| !record.not_synced.contains(&state.name));
        let value = serde_json::to_value(&record).map_err(|error| NewgitError::Remote {
            status: 0,
            message: format!("could not encode checkpoint {}: {error}", record.id),
        })?;
        remote.put_checkpoint(
            &binding.project,
            &branch.slug,
            &record.id,
            &value,
            Some(&record.source.head_rev),
        )?;
        for tracker in first_public {
            if !left_out.iter().any(|(name, _)| *name == tracker) {
                encryption::announce_public(&tracker, &binding.project);
            }
        }
        Ok(Synced { left_out, unsealed })
    }

    /// `log_name` labels the action log: `checkpoint` for a real checkpoint,
    /// `checkpoint-control` for verify's control run, so the log of the run
    /// that settled a MISMATCH can be told apart from the checkpoints it was
    /// compared against.
    fn checkpoint_resource(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
        log_name: &str,
    ) -> Result<CapturedResource> {
        let Some(spec) = &definition.checkpoint else {
            return Ok(CapturedResource::none());
        };
        let binding = branch.resources.get(&definition.name);

        match spec.mode {
            CheckpointMode::None => Ok(CapturedResource::none()),
            CheckpointMode::Hash => {
                let files = collect_files(&branch.workspace_path, definition.identity_paths())?;
                let rev = content_rev(&files)?;
                Ok(CapturedResource {
                    mode: "hash".to_owned(),
                    state_ref: Some(format!("{HASH_STATE_REF_PREFIX}{rev}")),
                    state_path: None,
                    deposit: None,
                })
            }
            CheckpointMode::Command => {
                let template = spec.command.as_deref().expect("validated at parse time");

                // Checked here, not at manager open: erroring at open would
                // make `newgit tracker create <missing>` — the fix — fail too.
                if let Some(tracker) = &spec.into_tracker
                    && !self.trackers.iter().any(|t| &t.name == tracker)
                {
                    return Err(definition.invalid(format!(
                        "checkpoint `into_tracker = \"{tracker}\"` names a tracker that is \
                         not defined; create it with `newgit tracker create {tracker}`"
                    )));
                }

                // `into_tracker` commands write into a staging dir that is
                // deposited into the lane afterwards — the one seam between
                // resources and trackers.
                let staging = spec
                    .into_tracker
                    .as_ref()
                    .map(|_| {
                        tempfile::tempdir()
                            .map_err(|source| NewgitError::io(&branch.workspace_path, source))
                    })
                    .transpose()?;
                let staging_path = staging
                    .as_ref()
                    .map(|dir| {
                        Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
                            .map_err(|path| NewgitError::NonUtf8Path(path.display().to_string()))
                    })
                    .transpose()?;

                let bound = self.bound_vars(branch);
                let context = RenderContext {
                    branch_name: &branch.name,
                    branch_slug: &branch.slug,
                    workspace: branch.workspace_path.as_str(),
                    scripts: self.scripts_dir(),
                    ports: binding.map(|binding| &binding.resolved_ports),
                    exports: binding.map(|binding| &binding.resolved_exports),
                    snapshot_path: staging_path.as_deref().map(Utf8Path::as_str),
                    state_ref: None,
                    bound: Some(&bound),
                };
                let command = render(template, &context);
                let log = self
                    .store
                    .action_log_path(&branch.slug, &format!("{}.{log_name}", definition.name));
                let env = self.assemble_env(branch)?;
                let cwd = resource_cwd(
                    &branch.workspace_path,
                    &definition.name,
                    "checkpoint",
                    definition.workdir_for(None),
                )?;
                let (code, stdout) = run_captured(&command, &cwd, &env, &log)?;
                if code != 0 {
                    return Err(NewgitError::CheckpointCommandFailed {
                        resource: definition.name.clone(),
                        code,
                        log,
                    });
                }

                match (&spec.into_tracker, &staging_path) {
                    (Some(tracker), Some(staging_path)) => {
                        let lane = self.lane(tracker);
                        let bound = branch
                            .trackers
                            .get(tracker)
                            .and_then(|binding| binding.content_rev.clone());
                        let into = self.definition(tracker)?;
                        let seal = self.seal_for(into, Some(branch))?;
                        let deposit = lane.deposit(
                            staging_path,
                            CaptureAt {
                                parent: bound.as_deref(),
                                branch: Branch::Instance(&branch.slug),
                                message: &format!(
                                    "{} checkpoint of `{}`",
                                    definition.name, branch.name
                                ),
                                seal: seal.as_ref(),
                                private: into.encrypted_to_audience(),
                            },
                        )?;
                        // A path the command echoed under {{snapshot.path}}
                        // maps to the same relative location inside the lane.
                        let checkout = lane.checkout_dir(&deposit.rev)?;
                        let state_path = Utf8Path::new(&stdout)
                            .strip_prefix(staging_path)
                            .map(|relative| checkout.join(relative))
                            .unwrap_or(checkout);
                        Ok(CapturedResource {
                            mode: "command".to_owned(),
                            state_ref: Some(format!("tracker:{tracker}@{}", deposit.rev)),
                            state_path: Some(state_path),
                            deposit: Some((tracker.clone(), deposit.rev)),
                        })
                    }
                    _ => Ok(CapturedResource {
                        mode: "command".to_owned(),
                        state_ref: (!stdout.is_empty()).then_some(stdout),
                        state_path: None,
                        deposit: None,
                    }),
                }
            }
            CheckpointMode::External => {
                let template = spec.state_ref.as_deref().expect("validated at parse time");
                let bound = self.bound_vars(branch);
                let context = RenderContext {
                    branch_name: &branch.name,
                    branch_slug: &branch.slug,
                    workspace: branch.workspace_path.as_str(),
                    scripts: self.scripts_dir(),
                    ports: binding.map(|binding| &binding.resolved_ports),
                    exports: binding.map(|binding| &binding.resolved_exports),
                    bound: Some(&bound),
                    ..RenderContext::default()
                };
                Ok(CapturedResource {
                    mode: "external".to_owned(),
                    state_ref: Some(render(template, &context)),
                    state_path: None,
                    deposit: None,
                })
            }
        }
    }

    /// Restore the branch instance to a checkpoint — the latest, unless
    /// `to` names one. The current state is checkpointed first, so undo is
    /// always undoable and running it twice is redo.
    pub fn undo(&self, instance: &str, options: &UndoOptions) -> Result<UndoOutcome> {
        self.undo_syncing(instance, options, CheckpointSync::Remote)
    }

    /// [`Self::undo`], saying whether its safety checkpoint goes to the
    /// remote as every other checkpoint does.
    fn undo_syncing(
        &self,
        instance: &str,
        options: &UndoOptions,
        safety_sync: CheckpointSync,
    ) -> Result<UndoOutcome> {
        self.require_resolvable_graph()?;
        let (_lock, mut branch) = self.locked_branch(instance)?;
        self.require_workspace(&branch)?;
        let checkpoint_log = self.checkpoint_log(&branch);
        let restored = match options.to.as_deref() {
            Some(id) => checkpoint_log.load(id)?,
            None => checkpoint_log.latest()?,
        };

        // `--only` names resources that must exist, or the undo silently does
        // nothing at all — the worst possible answer for a command someone
        // reaches for while already debugging.
        for name in &options.only {
            self.resource_definition(name)?;
        }
        let partial = !options.only.is_empty();
        let wanted = |name: &String| !partial || options.only.contains(name);
        let mut dropped_before: Option<BTreeSet<String>> = None;

        // The source restore below removes whatever is in a dropped tracker's
        // paths, and the safety checkpoint leaves it out, so that would be
        // gone for good. Refused before anything changes, as `tracker drop`
        // refuses uncommitted work.
        if !partial {
            let outside = self.changes_left_out(&branch)?;
            if !outside.is_empty() {
                return Err(NewgitError::Unsupported(format!(
                    "{}: a checkpoint leaves them out, and undo would remove them; {} to keep \
                     them, or remove them",
                    describe_left_out(&branch.name, &outside),
                    rebind_hint(&outside)
                )));
            }
        }

        // The message describes *when* this checkpoint was taken, and a
        // reader takes that as a description of *what is in it*. Those come
        // apart precisely when the last thing that happened to this instance
        // was an undo that did not finish — the workspace it is about to
        // capture is whatever that failed restore left behind, not a state
        // anyone chose to be in. Say so, rather than let the timestamp imply
        // otherwise (#58).
        let last_operation_was_incomplete_undo = checkpoint_log
            .latest()
            .map(|record| {
                record.reason == CheckpointReason::BeforeUndo
                    && record.undo_completed == Some(false)
            })
            .unwrap_or(false);
        let mut safety_message = format!("state before undo to {}", restored.id);
        if last_operation_was_incomplete_undo {
            safety_message
                .push_str(" (captured after an incomplete undo; contents may be partial)");
        }

        let safety = self.checkpoint_branch_syncing(
            &mut branch,
            Some(&safety_message),
            CheckpointReason::BeforeUndo,
            safety_sync,
        )?;
        let mut warnings = safety.warnings.clone();

        // A checkpoint that went ahead without a resource that was not up —
        // degraded, see `checkpoint_branch` — records `mode = "none"` for it
        // and says an undo to it leaves that resource as it finds it. For a
        // resource whose restore reads what its checkpoint records, `none`
        // holds nothing to restore it from, whether it was left out or the
        // definition captured nothing yet when the checkpoint was taken.
        // Running that restore anyway can lose the database: it is handed a
        // literal `{{state_ref}}`, and the bundled templates drop or reset
        // the database before they read the dump. So the undo does not run
        // it, and the resource keeps its state and status. Any other restore
        // loses nothing by the ref's absence and runs as usual: a `recompute`
        // rebuilds from the inputs put back below.
        let left_alone: BTreeSet<&str> = restored
            .resource_states
            .iter()
            .filter(|state| {
                state.mode == "none"
                    && self
                        .resource_definition(&state.name)
                        .is_ok_and(ResourceDefinition::restore_reads_checkpoint)
            })
            .map(|state| state.name.as_str())
            .collect();

        // Nothing may keep running while content changes underneath it. A
        // partial undo leaves every other resource alone, so it must not stop
        // them either.
        let supervisor = self.supervisor(&branch);
        let mut stopped = BTreeSet::new();
        for definition in &self.resources {
            if wanted(&definition.name) && supervisor.running_pid(&definition.name).is_some() {
                supervisor.stop(&definition.name, &definition.stop_signal())?;
                stopped.insert(definition.name.as_str());
            }
        }

        // Source: content back exactly, uncommitted state uncommitted again.
        //
        // A partial undo does not touch it. `--only` exists for iterating on
        // one resource's restore command, where rewinding the working tree is
        // the cost being avoided — and a source rewind paired with a
        // restore of one resource is not a state this instance was ever in.
        let workspace = branch.workspace_path.clone();
        if !partial {
            // Fetched first: it only touches the object store, so a
            // checkpoint whose ref is gone fails here with nothing changed.
            GitSource::workspace_fetch_ref(
                &workspace,
                self.source.root(),
                &restored.source.store_ref,
            )?;

            // The binding before the source, as it was: what the checkpoint
            // did not bind is dropped again, and what it bound comes back —
            // its content with the source and trackers below, its resources
            // once the source is back. Nothing is lost: the safety checkpoint
            // above holds what was here.
            //
            // Before the source restore, not after: the paths of a dropped tracker in
            // Git are skip-worktree entries, which the restore leaves alone
            // — so a file the checkpoint had deleted would stay in the index
            // and come back when the tracker is bound again (#210).
            let rebound = restored.dropped != branch.dropped;
            if rebound {
                dropped_before = Some(branch.dropped.clone());
                for tracker in restored.dropped.difference(&branch.dropped) {
                    if let Some(definition) = self.trackers.iter().find(|d| &d.name == tracker) {
                        crate::tracker_repo::clear_owned_paths(&workspace, definition)?;
                    }
                    // The paths of a tracker in Git go back to HEAD, as a discarding
                    // drop leaves them, so the sparse checkout below takes
                    // its files and their directories out of the tree.
                    if let Some(definition) = self.carved.iter().find(|d| &d.name == tracker) {
                        let paths: Vec<&str> =
                            definition.paths.iter().map(|path| path.as_str()).collect();
                        let mut restore = vec!["-C", workspace.as_str(), "checkout", "HEAD", "--"];
                        restore.extend(&paths);
                        let _ = crate::source::run_git_env(&restore, &[]);
                        let mut clean = vec!["-C", workspace.as_str(), "clean", "-fdq", "--"];
                        clean.extend(&paths);
                        crate::source::run_git_env(&clean, &[])?;
                    }
                }
                branch.dropped = restored.dropped.clone();
                self.apply_sparse(&branch)?;
                // As a drop does: parked, so the bind below hands back the
                // ports of what the checkpoint bound and this did not.
                for parked in self.park_unbrought(&mut branch)? {
                    if let Some(note) = parked.problem() {
                        warnings.push(note);
                    }
                }
                // The workspace now has the checkpoint's binding, so the
                // record says so too, before anything below can fail.
                self.store.save_branch_record(&branch)?;
            }

            // On the branch the checkpoint was on — the instance's own, or
            // the `try-x` an agent checked out — not whichever one the
            // workspace happens to be on now: undo moves the branch it
            // restores, never a bystander.
            self.point_workspace_head(&branch, &restored.source, &mut warnings)?;
            // The uncommitted state is not reapplied to what that binding
            // leaves out of the working tree — a dropped tracker's paths, as
            // its current definition names them — so none of it is written
            // there (#225).
            let (left_out, put_back) = self.sparse_paths(&branch.dropped);
            GitSource::workspace_restore_to(
                &workspace,
                &restored.source.head_rev,
                restored.source.dirty_rev.as_deref(),
                &left_out,
                &put_back,
            )?;
            // The instance's branch follows only a checkpoint taken on it. Its
            // pre-undo tip is what it was last blessed to — the safety
            // checkpoint's, when that was taken on it — and stays reachable
            // from that checkpoint's ref, so moving it back is expected, not
            // divergence.
            if restored.source.off_branch(&branch.source_ref).is_none() {
                let blessed = branch.source_rev.clone();
                self.bless_store_branch(
                    &mut branch,
                    &restored.source.head_rev,
                    Some(&blessed),
                    &mut warnings,
                )?;
            }

            // After the source: `prepare`, install keys and renders read
            // the restored content, not what was here before the undo.
            if rebound {
                self.bind_resources(&mut branch)?;
            }
        }

        // Trackers: plain content, restored exactly; should not partially
        // fail in interesting ways, so failures here are hard errors.
        let mut trackers = Vec::new();
        for state in restored
            .tracker_states
            .iter()
            .filter(|_| !partial)
            .filter(|state| !branch.dropped.contains(&state.name))
        {
            let Some(definition) = self
                .trackers
                .iter()
                .find(|definition| definition.name == state.name)
            else {
                warnings.push(format!(
                    "tracker `{}` from the checkpoint is no longer defined; its content was \
                     not restored",
                    state.name
                ));
                continue;
            };
            if definition.definition_rev != state.definition_rev {
                warnings.push(format!(
                    "tracker `{}` definition changed since the checkpoint; content was \
                     restored against the current definition",
                    state.name
                ));
            }
            let files = match &state.content_rev {
                Some(rev) => self
                    .lane(&definition.name)
                    .restore(&workspace, definition, rev)?,
                None => {
                    clear_owned_paths(&workspace, definition)?;
                    0
                }
            };
            branch.trackers.insert(
                state.name.clone(),
                TrackerBinding {
                    definition_rev: definition.definition_rev.clone(),
                    content_rev: state.content_rev.clone(),
                },
            );
            trackers.push(UndoTrackerOutcome {
                name: state.name.clone(),
                rev: state.content_rev.clone(),
                files,
            });
        }

        // Source and tracker content have both moved underneath the rendered
        // files, so the instance's values go back on top before any resource
        // is restored or restarted — a service must not come back up reading
        // the committed default port. Cheap, because a render is a pure
        // function of committed content and the binding record, and undo has
        // just settled both.
        if !partial {
            warnings.extend(self.rerender_all(&mut branch));
        }

        // Resources: dependencies before dependents, restarting what was
        // running. Failures are collected into a recovery record, not fatal.
        let mut resources = Vec::new();
        let mut failures: Vec<RestoreFailure> = Vec::new();
        let mut down_dependencies = BTreeSet::new();
        // What a recompute rebuilt or refilled in this undo: its dependents
        // recompute too (see `RestoreContext::rebuilt_dependency`).
        let mut rebuilt: BTreeSet<String> = BTreeSet::new();
        // What this undo started again, which a dependent's restore waits
        // for; and what it did not bring back — a restore that failed, and
        // what depends on one — which stays down.
        let mut restarted: BTreeSet<String> = BTreeSet::new();
        let mut not_restored: BTreeSet<String> = BTreeSet::new();
        for name in &self.graph.bind_order {
            let Some(state) = restored
                .resource_states
                .iter()
                .find(|state| &state.name == name)
            else {
                continue;
            };
            if !branch.resources.contains_key(name) || !wanted(name) {
                continue;
            }
            let definition = self.resource_definition(name)?;
            let was_left_alone = left_alone.contains(name.as_str());
            let (mut action_label, ok, exercised) = if was_left_alone {
                warnings.push(format!(
                    "checkpoint {} holds no state for resource `{name}`, so this undo left it as \
                     it is",
                    restored.id
                ));
                // Its process, though, was stopped above with everything
                // else, and comes back as it was found: below, after its
                // dependencies, so it starts on the config just re-rendered
                // and against their restored state. One this undo did not
                // stop, it did not touch, and does not report.
                if !stopped.contains(name.as_str()) {
                    continue;
                }
                ("not restored".to_owned(), true, false)
            } else {
                if definition.definition_rev != state.definition_rev {
                    warnings.push(format!(
                        "resource `{name}` definition changed since the checkpoint; restored \
                         with the current definition"
                    ));
                }

                let pre_undo = safety
                    .record
                    .resource_states
                    .iter()
                    .find(|pre| &pre.name == name)
                    .and_then(|pre| pre.state_ref.as_deref());
                let rebuilt_dependency = definition
                    .depends_on
                    .iter()
                    .find(|dependency| rebuilt.contains(*dependency))
                    .map(String::as_str);
                // A restore that runs something may talk to what it depends
                // on — a seed loading rows into the database — and that was
                // just started again, not yet up. So it waits as a
                // dependent's process does (#54), for what this undo
                // restarted only: one that was not running before the undo
                // is not running for its restore either, as it never was.
                let runs_something = definition.restore.as_ref().is_some_and(|spec| {
                    matches!(spec.mode, RestoreMode::Command | RestoreMode::Recompute)
                });
                let mut waits_for = definition.clone();
                waits_for
                    .depends_on
                    .retain(|dependency| restarted.contains(dependency));
                let dependencies_up = if runs_something && !waits_for.depends_on.is_empty() {
                    self.await_dependencies(
                        &branch,
                        &waits_for,
                        "restore",
                        &supervisor,
                        &mut down_dependencies,
                    )
                } else {
                    Ok(())
                };
                let outcome = match dependencies_up {
                    Err(why) => {
                        failures.push(RestoreFailure {
                            resource: name.clone(),
                            detail: why,
                            log: None,
                            retry_with: format!(
                                "`newgit undo {}` again once what it depends on is up",
                                branch.name
                            ),
                        });
                        ("not run: a dependency is not up".to_owned(), false, false)
                    }
                    Ok(()) => self.restore_resource(
                        &mut branch,
                        definition,
                        state,
                        RestoreContext {
                            pre_undo_state_ref: pre_undo,
                            dropped_before: dropped_before.as_ref(),
                            rebuilt_dependency,
                            force_recompute: options.force_recompute,
                        },
                        &mut failures,
                        &mut warnings,
                    )?,
                };
                let recompute = definition
                    .restore
                    .as_ref()
                    .is_some_and(|spec| spec.mode == RestoreMode::Recompute);
                if recompute && outcome.2 {
                    rebuilt.insert(name.clone());
                }
                outcome
            };
            if let Some(binding) = branch.resources.get_mut(name) {
                // Only a restore that ran something can have brought the
                // resource up. One that ran nothing — `none`, `external`, no
                // `[restore]`, a recompute skipped on unchanged identity —
                // left it as it found it, so it keeps the status it came in
                // with: a `prepare` that failed, or never ran behind a failed
                // dependency, has still not succeeded.
                // A failed restore says so in the record, so `status` can tell
                // it from a failed `prepare` and name its retry: not the
                // action that starts the process, which would serve whatever
                // the restore left half done, but another undo.
                if !ok {
                    binding.status = ResourceStatus::Failed;
                    binding.restore_error = failures
                        .iter()
                        .rev()
                        .find(|failure| &failure.resource == name)
                        .map(|failure| failure.detail.clone())
                        .or_else(|| Some("its restore failed".to_owned()));
                } else if exercised {
                    binding.status = ResourceStatus::Ready;
                    binding.restore_error = None;
                }
                // Sticky once true: this answers "has restore ever
                // completed", not "would it complete right now". A skip (no
                // command ran) or a later failure must not erase a proof
                // that already happened.
                if ok && exercised {
                    binding.restore_proven = true;
                }
            }

            let mut restart_failed = false;
            // What an undo leaves when a restore fails: that resource down,
            // and everything that depends on it down too, on purpose. A
            // server started over state its restore left half done serves
            // it as if it were fine, and a dependent started against it
            // reads as up while it serves the wrong data. Each reads as not
            // started, so `status` says so, and the next undo that restores
            // them brings both back.
            let held_by = definition
                .depends_on
                .iter()
                .find(|dependency| not_restored.contains(*dependency))
                .cloned();
            if !ok {
                not_restored.insert(name.clone());
                if state.was_running {
                    supervisor.mark_not_restarted(name)?;
                }
            } else if let Some(dependency) = held_by.filter(|_| was_left_alone || state.was_running)
            {
                restart_failed = true;
                not_restored.insert(name.clone());
                supervisor.mark_not_restarted(name)?;
                failures.push(RestoreFailure {
                    resource: name.clone(),
                    detail: format!(
                        "not restarted: `{dependency}`, which it depends on, was not restored"
                    ),
                    log: None,
                    retry_with: format!(
                        "repair `{dependency}`, then `newgit undo {}` again",
                        branch.name
                    ),
                });
            } else if was_left_alone || (ok && state.was_running) {
                let when = if was_left_alone {
                    "before this undo"
                } else {
                    "at checkpoint time"
                };
                match self.restart_long_running(&branch, definition, &mut down_dependencies) {
                    Ok(true) => {
                        restarted.insert(name.clone());
                        action_label.push_str(" + restarted");
                    }
                    Ok(false) => warnings.push(format!(
                        "resource `{name}` was running {when} but has no long-running action to \
                         restart"
                    )),
                    // The process did not come back; the resource did. Its
                    // binding says whether `prepare` or its restore succeeded,
                    // and marking it failed for this is a failure no start
                    // ever clears: `status` went on calling it failed while
                    // its retried process served. So the process reads as one
                    // never started, which `status` names and `start` owes,
                    // until a start succeeds.
                    Err(error) => {
                        restart_failed = true;
                        self.supervisor(&branch).mark_not_restarted(name)?;
                        let retry_with = match long_running_action(definition) {
                            Some((action, _))
                                if definition
                                    .autostart_action()
                                    .is_some_and(|(autostart, _)| autostart == action) =>
                            {
                                format!("newgit start {}", branch.name)
                            }
                            Some((action, _)) => {
                                format!("newgit action {name}.{action} {}", branch.name)
                            }
                            None => format!("newgit start {}", branch.name),
                        };
                        failures.push(RestoreFailure {
                            resource: name.clone(),
                            detail: format!("restart failed: {error}"),
                            log: None,
                            retry_with,
                        });
                    }
                }
            }
            // Read only now, after a failed restore has marked the resource
            // failed, so the outcome says what the record is saved with. Dependencies come first in bind order, so theirs are
            // already final too.
            resources.push(UndoResourceOutcome {
                status: branch.resources[name].status,
                blocked_by: self.blocked_dependencies(&branch, definition),
                name: name.clone(),
                action: action_label,
                ok,
                restart_failed,
            });
        }

        let recovery_record = if failures.is_empty() {
            None
        } else {
            Some(checkpoint_log.save_recovery(&RecoveryRecord {
                checkpoint: restored.id.clone(),
                branch: branch.name.clone(),
                created_at: Utc::now(),
                failures,
            })?)
        };

        branch.updated_at = Utc::now();
        self.store.save_branch_record(&branch)?;

        // Now that the undo has finished, the safety checkpoint can say
        // whether it is a redo point. A pre-undo snapshot taken before an
        // undo that failed captures a state the instance never cleanly left,
        // and three failed attempts otherwise leave three of them looking
        // exactly like states a human chose to keep.
        let mut safety_record = safety.record;
        safety_record.undo_completed = Some(recovery_record.is_none());
        checkpoint_log.save(&safety_record)?;

        Ok(UndoOutcome {
            partial,
            restored,
            safety: safety_record,
            trackers,
            resources,
            recovery_record,
            warnings,
        })
    }

    /// `branch` is mutable because a recompute restore re-runs `prepare`,
    /// which may `capture` a fresh handle — a restored resource must not
    /// keep publishing the pre-undo one.
    ///
    /// Returns `(label, ok, exercised)`. `exercised` is true only when a
    /// command actually ran and could have failed — `none`/`external` never
    /// run anything, and a `recompute` skipped because identity is
    /// unchanged never touched the tree either, so neither proves the
    /// restore path works. `ok` without `exercised` is not proof.
    fn restore_resource(
        &self,
        branch: &mut BranchInstance,
        definition: &ResourceDefinition,
        state: &ResourceState,
        undo: RestoreContext<'_>,
        failures: &mut Vec<RestoreFailure>,
        warnings: &mut Vec<String>,
    ) -> Result<(String, bool, bool)> {
        let Some(spec) = &definition.restore else {
            return Ok(("none".to_owned(), true, false));
        };
        match spec.mode {
            RestoreMode::None => Ok(("none".to_owned(), true, false)),
            RestoreMode::Recompute => {
                let action_name = spec.recompute_action();
                let action = definition.actions.get(action_name).ok_or_else(|| {
                    NewgitError::UnknownAction {
                        resource: definition.name.clone(),
                        action: action_name.to_owned(),
                    }
                })?;

                // The whole premise of pointing `[identity]` at a lockfile is
                // that the same inputs rebuild the same tree. So when the
                // inputs have not moved between the checkpoint and now, the
                // tree already is what the checkpoint describes and the
                // rebuild is a no-op by construction — an expensive one,
                // since this is where a full dependency install lives.
                //
                // Both hashes are read from records rather than computed
                // here, and that is load-bearing: undo restores source before
                // resources, so hashing the workspace at this point would
                // compare the checkpoint against itself and skip every time,
                // including the case that matters — a lockfile that moved
                // after the checkpoint and has just been rewound under a
                // `node_modules` built from the newer one.
                //
                // The binding is an input too, and one the hash does not
                // record: the install store keys a tree on what of the
                // binding can reach it, because a shared lockfile lists every
                // member and the install builds the ones it can see. An undo
                // that restored a binding that moves that has changed what
                // the tree is built from, whether or not the lockfile moved,
                // so the skip compares the same inputs the store key does.
                // Only for a resource the store keys at all, one that
                // declares `[identity] produces`: a codegen step keyed on its
                // inputs alone skips on them alone, as it did.
                //
                // Identity describes the inputs, not the tree: someone can
                // delete half of `node_modules` without touching the lockfile,
                // and then the skip is wrong. That is what `--force-recompute`
                // is for, and why the skip says so on the line rather than
                // passing silently.
                // And only while the tree is there at all: a lockfile that did
                // not move says nothing about a `node_modules` someone deleted.
                let key_moved = !definition.identity_produces().is_empty()
                    && undo.dropped_before.is_some_and(|before| {
                        self.install_binding(before, definition)
                            != self.install_binding(&branch.dropped, definition)
                    });
                if !undo.force_recompute
                    && !key_moved
                    && undo.rebuilt_dependency.is_none()
                    && self.produced_present(branch, definition)
                    && let Some(recorded) = state.state_ref.as_deref()
                    && recorded.starts_with(HASH_STATE_REF_PREFIX)
                    && undo
                        .pre_undo_state_ref
                        .is_some_and(|current| current == recorded)
                {
                    return Ok((
                        format!("recompute({action_name}) skipped: identity unchanged"),
                        true,
                        false,
                    ));
                }

                // Past the skip, the rebuild is really needed — source has
                // been restored, so the workspace holds the checkpoint's
                // inputs and anything the store has under that key is the
                // tree this rebuild would produce. Cloning it is the same
                // trade as at spawn, one step further along: the rebuild
                // here is the expensive one, a full reinstall in the middle
                // of an undo somebody is waiting on.
                let install_key = match self.install_key(branch, definition) {
                    Some(Ok(key)) => Some(key),
                    Some(Err(report)) => {
                        warnings.push(format!(
                            "resource `{}`: {}; rebuilding instead",
                            definition.name,
                            report.summary()
                        ));
                        None
                    }
                    None => None,
                };
                if undo.force_recompute {
                    if let Some(key) = &install_key {
                        self.forget_install_entry(definition, key);
                    }
                } else if let Some(report) = install_key
                    .as_deref()
                    .and_then(|key| self.refill_from_install_store(branch, definition, key))
                {
                    if let InstallReport::Filled { key, method } = &report {
                        // Phrased like the `skipped:` case above, because it
                        // is the same fact: the rebuild did not run, and here
                        // is why it did not need to.
                        return Ok((
                            format!(
                                "recompute({action_name}) filled from install store {key} ({})",
                                method.label()
                            ),
                            true,
                            true,
                        ));
                    }
                    if let InstallReport::Unavailable { reason } = &report {
                        warnings.push(format!(
                            "resource `{}`: {reason}; rebuilding instead",
                            definition.name
                        ));
                    }
                }

                let log = self
                    .store
                    .action_log_path(&branch.slug, &format!("{}.restore", definition.name));
                let (code, captured) = self.run_one_shot(
                    branch,
                    definition,
                    action,
                    action_name,
                    &log,
                    OneShot::Hook,
                )?;
                warnings.extend(Self::missing_capture_warnings(
                    &definition.name,
                    action_name,
                    &captured,
                    &log,
                ));
                Self::apply_captures(branch, &definition.name, captured.found);
                let ok = code == 0;
                if !ok {
                    failures.push(RestoreFailure {
                        resource: definition.name.clone(),
                        detail: format!("recompute action `{action_name}` exited with {code}"),
                        log: Some(log),
                        retry_with: format!(
                            "newgit action {}.{action_name} {}",
                            definition.name, branch.name
                        ),
                    });
                }
                // A rebuild during an undo produces the same tree a spawn
                // would have, so it is worth the same to the next instance.
                let mut label = format!("recompute({action_name})");
                if let Some(dependency) = undo.rebuilt_dependency {
                    label.push_str(&format!(" after `{dependency}` was recomputed"));
                }
                if ok && let Some(key) = &install_key {
                    match self.admit_to_install_store(branch, definition, key) {
                        Some(report @ InstallReport::Stored { .. }) => {
                            label.push_str(&format!("; {}", report.summary()));
                        }
                        Some(InstallReport::Unavailable { .. }) | None => {}
                        Some(report) => warnings.push(format!(
                            "resource `{}`: {}",
                            definition.name,
                            report.summary()
                        )),
                    }
                }
                Ok((label, ok, true))
            }
            RestoreMode::Command => {
                let template = spec.command.as_deref().expect("validated at parse time");
                let binding = branch.resources.get(&definition.name);
                let state_ref = self.consumable_state_ref(state)?;
                // A record can hold no state ref for a resource it did
                // capture: a `command` checkpoint that printed nothing, or
                // one taken while the definition checkpointed a `hash`.
                // Rendered anyway, the literal `{{state_ref}}` would show
                // only once the command had run, and the bundled restores
                // drop or reset the database before they read the dump. So
                // it is refused, like a cleanup hook in the same state, and
                // the resource counts as not restored.
                if state_ref.is_none() && template.contains(STATE_REF_PLACEHOLDER) {
                    warnings.push(format!(
                        "resource `{}`: the checkpoint recorded no state ref for it, so its \
                         restore command, which uses {STATE_REF_PLACEHOLDER}, was not run",
                        definition.name
                    ));
                    failures.push(RestoreFailure {
                        resource: definition.name.clone(),
                        detail: format!(
                            "restore command not run: {STATE_REF_PLACEHOLDER} has no value in \
                             this checkpoint"
                        ),
                        log: None,
                        retry_with: "undo to a checkpoint that recorded a state ref for it"
                            .to_owned(),
                    });
                    return Ok(("command not run: no state ref".to_owned(), false, false));
                }
                let bound = self.bound_vars(branch);
                let context = RenderContext {
                    branch_name: &branch.name,
                    branch_slug: &branch.slug,
                    workspace: branch.workspace_path.as_str(),
                    scripts: self.scripts_dir(),
                    ports: binding.map(|binding| &binding.resolved_ports),
                    exports: binding.map(|binding| &binding.resolved_exports),
                    snapshot_path: None,
                    state_ref: state_ref.as_deref(),
                    bound: Some(&bound),
                };
                let command = render(template, &context);
                let log = self
                    .store
                    .action_log_path(&branch.slug, &format!("{}.restore", definition.name));
                let env = self.assemble_env(branch)?;
                let cwd = resource_cwd(
                    &branch.workspace_path,
                    &definition.name,
                    "restore",
                    definition.workdir_for(None),
                )?;
                let (code, _) = run_captured(&command, &cwd, &env, &log)?;
                let ok = code == 0;
                if ok {
                    self.supervisor(branch).mark_came_up(&definition.name);
                }
                if !ok {
                    failures.push(RestoreFailure {
                        resource: definition.name.clone(),
                        detail: format!("restore command exited with {code}"),
                        log: Some(log),
                        retry_with: "repair the resource, then `newgit undo` again".to_owned(),
                    });
                }
                Ok(("command".to_owned(), ok, true))
            }
        }
    }

    /// Start the definition's long-running action again after an undo.
    /// `Ok(false)` when the definition has none.
    ///
    /// Invoked exactly as `newgit action <resource>.<action>` would invoke
    /// it, `workdir` included: the same process must not come back in a
    /// different directory depending on which path started it (#109).
    ///
    /// Once what it depends on answers, as at spawn (#54): undo restarts in
    /// bind order, dependencies first, and a restored database that is still
    /// coming up is not one to start a server against.
    fn restart_long_running(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
        down: &mut BTreeSet<String>,
    ) -> Result<bool> {
        let Some((action_name, action)) = long_running_action(definition) else {
            return Ok(false);
        };
        self.await_dependencies(
            branch,
            definition,
            action_name,
            &self.supervisor(branch),
            down,
        )
        .map_err(NewgitError::Unsupported)?;
        self.start_supervised(branch, definition, action, action_name)?;
        Ok(true)
    }

    /// Start one long-running action under supervision, invoked exactly as
    /// `newgit action <resource>.<action>` invokes it.
    fn start_supervised(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
        action: &crate::resource::ActionSpec,
        action_name: &str,
    ) -> Result<u32> {
        let log = self
            .store
            .action_log_path(&branch.slug, &format!("{}.{action_name}", definition.name));
        let (command, cwd) = self.action_invocation(branch, definition, action, action_name)?;
        let env = self.assemble_env(branch)?;
        self.supervisor(branch)
            .start(&definition.name, &command, &cwd, &env, &log)
    }

    /// Wait for what `definition` depends on to be up before its process
    /// starts (#54): each dependency that is up once its check passes — its
    /// `[ready]` check, or every port its running process claims answering
    /// (#276) — has its `[ready] timeout_seconds` (five by default) to pass
    /// it. A started process is not a serving one, and a dependent started
    /// against a server still compiling only moves the race into the
    /// dependent.
    ///
    /// A dependency whose `autostart` action is not running is down — that
    /// action is part of it being up — so the dependent is not started
    /// against it. One with nothing to check is up when its `prepare`
    /// succeeded, which the caller has checked. `Err` says which dependency
    /// is not up, and is the reason the dependent is not started.
    fn await_dependencies(
        &self,
        branch: &BranchInstance,
        definition: &ResourceDefinition,
        action_name: &str,
        supervisor: &Supervisor,
        down: &mut BTreeSet<String>,
    ) -> std::result::Result<(), String> {
        for dependency in &definition.depends_on {
            let Some(binding) = branch.resources.get(dependency) else {
                continue;
            };
            // Waited for once per command, not once per dependent: one that
            // did not come up for an earlier dependent is not given its
            // timeout again.
            if down.contains(dependency) {
                return Err(format!(
                    "resource `{}` depends on `{dependency}`, which did not come up, so \
                     `{action_name}` was not started",
                    definition.name
                ));
            }
            let Ok(dependency_definition) = self.resource_definition(dependency) else {
                continue;
            };
            let running = supervisor.running_pid(dependency).is_some();
            if !running
                && let Some((dependency_action, _)) = dependency_definition.autostart_action()
            {
                return Err(format!(
                    "resource `{}` depends on `{dependency}`, whose `{dependency_action}` is \
                     not running, so `{action_name}` was not started — start it first with \
                     `newgit start` or `newgit action {dependency}.{dependency_action}`",
                    definition.name
                ));
            }
            // Suspended or not, started by newgit or by hand, a dependency
            // the dependent needs must be up: a `[ready]` check it declares
            // is run whether or not a process of newgit's is behind it.
            if !running && !dependency_definition.has_ready_check() {
                continue;
            }
            let wait = dependency_definition.ready_timeout();
            let deadline = std::time::Instant::now() + wait;
            loop {
                if running && supervisor.running_pid(dependency).is_none() {
                    down.insert(dependency.clone());
                    return Err(format!(
                        "resource `{}` depends on `{dependency}`, whose process ended before it \
                         was up, so `{action_name}` was not started",
                        definition.name
                    ));
                }
                let Some(not_yet) = self.not_up_yet(branch, dependency_definition, binding) else {
                    break;
                };
                if std::time::Instant::now() >= deadline {
                    let what = not_yet.check.unwrap_or_else(|| {
                        format!(
                            "not answering on {}",
                            not_yet
                                .ports
                                .iter()
                                .map(|(name, port)| format!("{name} ({port})"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    });
                    down.insert(dependency.clone());
                    return Err(format!(
                        "resource `{}` depends on `{dependency}`, which is not up after {}s \
                         ({what}), so `{action_name}` was not started — `newgit start` once it \
                         is, or give `{dependency}` a longer `[ready] timeout_seconds`",
                        definition.name,
                        wait.as_secs()
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        Ok(())
    }

    /// Start each bound resource's `autostart` action, dependencies first,
    /// as `newgit action <resource>.<action>` would. One already running is
    /// left alone and not reported. One that is not ready, is blocked, or
    /// depends on a resource whose start failed here is not started, and is
    /// reported failed with the reason: it did not come up.
    ///
    /// A dependent starts once its dependencies answer, not merely once their
    /// processes exist (see [`Self::await_dependencies`]).
    ///
    /// `only`, when given, limits it to those resources.
    fn autostart(
        &self,
        branch: &BranchInstance,
        only: Option<&BTreeSet<&str>>,
    ) -> Vec<StopStartResource> {
        let supervisor = self.supervisor(branch);
        let mut failed_here = BTreeSet::new();
        let mut down_dependencies = BTreeSet::new();
        let mut started = Vec::new();
        for definition in self.lifecycle_definitions() {
            let name = &definition.name;
            if only.is_some_and(|only| !only.contains(name.as_str())) {
                continue;
            }
            let Some((action_name, action)) = definition.autostart_action() else {
                continue;
            };
            let Some(binding) = branch.resources.get(name) else {
                continue;
            };
            if supervisor.running_pid(name).is_some() {
                continue;
            }
            let down: Vec<String> = definition
                .depends_on
                .iter()
                .filter(|dependency| failed_here.contains(*dependency))
                .map(|dependency| format!("`{dependency}`"))
                .collect();
            // The reason nearest the cause first: a dependency that did not
            // start here, then one that is down, then this resource's own
            // `prepare`.
            let result = if !down.is_empty() {
                Err(format!(
                    "resource `{name}` depends on {}, which did not start",
                    down.join(", ")
                ))
            } else if let Err(error) = self.refuse_if_blocked(branch, definition) {
                Err(error.to_string())
            } else if binding.status != ResourceStatus::Ready {
                let why = match binding.status {
                    ResourceStatus::Failed => "failed",
                    _ => "is not ready",
                };
                Err(format!(
                    "resource `{name}` {why}, so `{action_name}` was not started"
                ))
            } else {
                self.await_dependencies(
                    branch,
                    definition,
                    action_name,
                    &supervisor,
                    &mut down_dependencies,
                )
                .and_then(|()| {
                    self.start_supervised(branch, definition, action, action_name)
                        .map(|_| ())
                        .map_err(|error| error.to_string())
                })
            };
            let (status, error) = match result {
                Ok(()) => (StopStartStatus::Started, None),
                Err(error) => {
                    failed_here.insert(name.clone());
                    (StopStartStatus::Failed, Some(error))
                }
            };
            started.push(StopStartResource {
                name: name.clone(),
                action: action_name.to_owned(),
                status,
                error,
            });
        }
        started
    }

    /// Every defined resource in lifecycle order: dependencies before
    /// dependents over `depends_on`. A resource the order leaves out — a
    /// graph with problems skips what it cannot place — follows, in
    /// declaration order, so nothing is missed.
    fn lifecycle_definitions(&self) -> Vec<&ResourceDefinition> {
        let mut ordered: Vec<&ResourceDefinition> = self
            .graph
            .lifecycle_order
            .iter()
            .filter_map(|name| {
                self.resources
                    .iter()
                    .find(|definition| &definition.name == name)
            })
            .collect();
        for definition in &self.resources {
            if !ordered.iter().any(|placed| placed.name == definition.name) {
                ordered.push(definition);
            }
        }
        ordered
    }

    /// The resources with a supervised process alive right now, dependents
    /// first: the order to stop them in. `remove` and `stop` share it.
    fn running_resources(&self, branch: &BranchInstance) -> Vec<&ResourceDefinition> {
        let supervisor = self.supervisor(branch);
        let mut running: Vec<&ResourceDefinition> = self
            .lifecycle_definitions()
            .into_iter()
            .filter(|definition| supervisor.running_pid(&definition.name).is_some())
            .collect();
        running.reverse();
        running
    }

    fn stopped_record_path(&self, branch: &BranchInstance) -> Utf8PathBuf {
        self.store
            .instance_state_dir(&branch.slug)
            .join("stopped.toml")
    }

    fn load_stopped_record(&self, branch: &BranchInstance) -> Result<StoppedRecord> {
        let path = self.stopped_record_path(branch);
        if !path.is_file() {
            return Ok(StoppedRecord::default());
        }
        crate::store::read_toml_at(&path)
    }

    /// Write the record, or delete it once nothing is left in it.
    fn save_stopped_record(&self, branch: &BranchInstance, record: &StoppedRecord) -> Result<()> {
        let path = self.stopped_record_path(branch);
        if record.resources.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    Err(NewgitError::io(path, error))
                }
                _ => Ok(()),
            };
        }
        crate::materializer::create_dir_all(&self.store.instance_state_dir(&branch.slug))?;
        crate::store::write_toml_at(&path, "stopped resources", record)
    }

    /// `newgit stop`: take the instance's resources down, dependents first,
    /// and add what it took down to the instance's stopped record for
    /// [`Self::start_instance`]. Each running long-running action is
    /// signalled, and each resource defining `suspend` runs it. The
    /// workspace, trackers, port claims, and installs are left as they are.
    ///
    /// Every resource is attempted even when one fails. One whose process
    /// ignored the signal is reported failed but still recorded: it was
    /// running, so `start` should bring it back once it is gone. A second
    /// `stop` adds to the record rather than replacing it, so starting
    /// something by hand between two stops does not make `start` forget what
    /// the first one stopped.
    ///
    /// `suspend` runs only for a resource that is `ready` and that
    /// per-instance teardown may touch: a `project` or `user` resource is
    /// shared with other instances, and stopping this one must not take it
    /// down under them. A failed `suspend` is not recorded; the resource is
    /// taken to be still up, and the next `stop` tries again.
    pub fn stop_instance(&self, instance: &str) -> Result<StopStartOutcome> {
        let (_lock, mut branch) = self.locked_branch(instance)?;
        let supervisor = self.supervisor(&branch);
        let mut record = self.load_stopped_record(&branch)?;
        let mut resources = Vec::new();
        let mut captured = false;
        let mut teardown = self.lifecycle_definitions();
        teardown.reverse();
        for definition in teardown {
            let name = &definition.name;
            // The process first: it is the part of a resource that talks to
            // what `suspend` takes down.
            if supervisor.running_pid(name).is_some() {
                // The action `start` will run again. A process whose
                // definition no longer has one is still stopped; there is
                // just nothing to record for it.
                let restartable = long_running_action(definition).map(|(name, _)| name.to_owned());
                let action = restartable.clone().unwrap_or_else(|| "stop".to_owned());
                let signal = definition.stop_signal();
                let stopped = match supervisor.stop(name, &signal) {
                    Ok(StopOutcome::Stopped(_)) => Some((StopStartStatus::Stopped, None)),
                    // Exited on its own between the check and the signal:
                    // not something this stop did, and not running to bring
                    // back.
                    Ok(StopOutcome::NotRunning) => None,
                    Ok(StopOutcome::StillRunning(pid)) => Some((
                        StopStartStatus::Failed,
                        Some(format!(
                            "pid {pid} ignored `{signal}`; escalate with `kill -9 -- -{pid}` if \
                             needed"
                        )),
                    )),
                    Err(error) => Some((StopStartStatus::Failed, Some(error.to_string()))),
                };
                if let Some((status, error)) = stopped {
                    if let Some(action) = restartable {
                        record
                            .resources
                            .retain(|entry| &entry.name != name || entry.is_resume());
                        record.resources.push(StoppedResource {
                            name: name.clone(),
                            action,
                        });
                    }
                    resources.push(StopStartResource {
                        name: name.clone(),
                        action,
                        status,
                        error,
                    });
                }
            }

            let suspendable = definition.actions.contains_key("suspend")
                && may_tear_down(definition.ownership)
                && !record
                    .resources
                    .iter()
                    .any(|entry| &entry.name == name && entry.is_resume())
                && branch
                    .resources
                    .get(name)
                    .is_some_and(|binding| binding.status == ResourceStatus::Ready);
            if suspendable {
                let result = self.run_lifecycle_action(&mut branch, definition, "suspend");
                captured |= result.as_ref().is_ok_and(|&(_, _, changed)| changed);
                let (status, error) = match result {
                    Ok((0, _, _)) => {
                        record.resources.push(StoppedResource {
                            name: name.clone(),
                            action: "resume".to_owned(),
                        });
                        (StopStartStatus::Stopped, None)
                    }
                    Ok((code, log, _)) => (
                        StopStartStatus::Failed,
                        Some(format!("`suspend` exited {code}; log: {log}")),
                    ),
                    Err(error) => (StopStartStatus::Failed, Some(error.to_string())),
                };
                resources.push(StopStartResource {
                    name: name.clone(),
                    action: "suspend".to_owned(),
                    status,
                    error,
                });
            }
        }
        // A process whose definition was deleted by hand: stopped all the
        // same, never to be started again.
        resources.extend(self.stop_undefined(&branch));
        self.save_stopped_record(&branch, &record)?;
        if captured {
            branch.updated_at = Utc::now();
            self.store.save_branch_record(&branch)?;
        }
        Ok(StopStartOutcome {
            instance: branch.name,
            resources,
            moved_ports: Vec::new(),
            workspace: None,
            warnings: Vec::new(),
            caches: Vec::new(),
        })
    }

    /// `newgit start`: bring back what the instance's stopped record names,
    /// dependencies first, and drop each from the record once it is up, with
    /// any `autostart` action that died on its own since (#261). A resource
    /// nobody had started stays stopped. A resource's `resume` runs
    /// before its long-running action starts again.
    ///
    /// One that fails stays in the record, so the next `start` tries it
    /// again, and what depends on it is not started against it: it fails
    /// too, naming the dependency, and stays owed in the same way. A process
    /// already running — started by hand since — or no longer defined is
    /// dropped without being reported: there is nothing to do for it.
    pub fn start_instance(&self, instance: &str) -> Result<StopStartOutcome> {
        let (lock, branch) = self.locked_branch(instance)?;
        let branch = self.recover_unmoved(branch)?;
        // Saved copies from before this `start`; one it makes itself is
        // said the moment it is made.
        let mut earlier = branch.clone();
        earlier
            .saved_copies
            .retain(|copy| std::fs::symlink_metadata(copy).is_ok());
        let notices = self.saved_copy_notices(&earlier);
        // Deleted by hand: made again, from the latest checkpoint or the
        // source branch, before anything is started in it.
        if branch.evicted.is_none() && std::fs::symlink_metadata(&branch.workspace_path).is_err() {
            let (checkpoint, warnings, caches) = self.rebuild_deleted(branch)?;
            let branch = self.store.find_branch(instance)?;
            let mut outcome = self.start_resources(lock, branch)?;
            outcome.workspace = Some(WorkspaceChange::Rebuilt { checkpoint });
            outcome.caches = caches;
            outcome.warnings.splice(0..0, warnings);
            outcome.warnings.extend(notices);
            return Ok(outcome);
        }
        let Some(checkpoint) = branch.evicted.clone() else {
            let mut outcome = self.start_resources(lock, branch)?;
            outcome.warnings.extend(notices);
            return Ok(outcome);
        };
        let (warnings, caches) = self.restore_evicted(branch, &checkpoint)?;
        let branch = self.store.find_branch(instance)?;
        let mut outcome = self.start_resources(lock, branch)?;
        outcome.workspace = Some(WorkspaceChange::Restored { checkpoint });
        outcome.caches = caches;
        outcome.warnings.splice(0..0, warnings);
        outcome.warnings.extend(notices);
        Ok(outcome)
    }

    /// `start` proper, once the workspace is there.
    fn start_resources(
        &self,
        _lock: HeldLock,
        mut branch: BranchInstance,
    ) -> Result<StopStartOutcome> {
        let mut record = self.load_stopped_record(&branch)?;
        // What spawn started and that has since died on its own is owed as
        // much as what `newgit stop` stopped (#261). Owed from here on like
        // anything in the record: one that fails to come back stays in it
        // for the next `start`.
        {
            let supervisor = self.supervisor(&branch);
            for definition in &self.resources {
                let Some((action, _)) = definition.autostart_action() else {
                    continue;
                };
                let owed = record
                    .resources
                    .iter()
                    .any(|entry| entry.name == definition.name && !entry.is_resume());
                // Never started, too, once its resource is up: a spawn that
                // withheld it because a dependency was not answering yet
                // leaves it owed to the next `start` (#54).
                let owed_by_spawn = match supervisor.state(&definition.name) {
                    ProcessState::Died(_) => true,
                    ProcessState::NeverStarted => branch
                        .resources
                        .get(&definition.name)
                        .is_some_and(|binding| binding.status == ResourceStatus::Ready),
                    ProcessState::Running(_) | ProcessState::Stopped => false,
                };
                if !owed && branch.resources.contains_key(&definition.name) && owed_by_spawn {
                    record.resources.push(StoppedResource {
                        name: definition.name.clone(),
                        action: action.to_owned(),
                    });
                }
            }
        }
        if record.resources.is_empty() {
            return Ok(StopStartOutcome {
                instance: branch.name,
                resources: Vec::new(),
                moved_ports: Vec::new(),
                workspace: None,
                warnings: Vec::new(),
                caches: Vec::new(),
            });
        }
        self.require_resolvable_graph()?;
        self.require_workspace(&branch)?;
        let supervisor = self.supervisor(&branch);

        let mut resources = Vec::new();
        let mut still_stopped = Vec::new();
        let mut failed_here = BTreeSet::new();
        let mut down_dependencies = BTreeSet::new();
        let mut captured = false;
        let mut probed = BTreeSet::new();
        let mut report = StartReport::default();
        for definition in self.lifecycle_definitions() {
            let name = &definition.name;
            // Copies: a port moved below may add a running dependent to the
            // record, to be restarted when the walk reaches it.
            let mut owed: Vec<StoppedResource> = record
                .resources
                .iter()
                .filter(|entry| &entry.name == name)
                .cloned()
                .collect();
            owed.sort_by_key(|entry| !entry.is_resume());
            for entry in owed {
                // What `refuse_if_blocked` cannot see: a dependency that did
                // not come back in this start is still recorded `ready`.
                let down: Vec<&str> = definition
                    .depends_on
                    .iter()
                    .filter(|dependency| failed_here.contains(*dependency))
                    .map(String::as_str)
                    .collect();
                let blocked = || -> Result<()> {
                    // Its own `resume` ran first and failed: its process
                    // would come up against the half it talks to.
                    if failed_here.contains(name) {
                        return Err(NewgitError::Unsupported(format!(
                            "resource `{name}` did not resume, so its process is not started"
                        )));
                    }
                    if down.is_empty() {
                        return self.refuse_if_blocked(&branch, definition);
                    }
                    Err(NewgitError::Unsupported(format!(
                        "resource `{name}` depends on {}, which did not come back",
                        down.iter()
                            .map(|dependency| format!("`{dependency}`"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )))
                };

                let (action, result) = if entry.is_resume() {
                    let result = blocked()
                        .and_then(|()| {
                            self.probe_claimed_ports(
                                &mut branch,
                                definition,
                                &supervisor,
                                &mut probed,
                                &mut report,
                            )
                        })
                        .and_then(|()| self.run_lifecycle_action(&mut branch, definition, "resume"))
                        .map_err(|error| error.to_string())
                        .and_then(|(code, log, changed)| {
                            captured |= changed;
                            match code {
                                0 => Ok(()),
                                code => Err(format!("`resume` exited {code}; log: {log}")),
                            }
                        });
                    (entry.action.clone(), result)
                } else {
                    if supervisor.running_pid(name).is_some() {
                        continue;
                    }
                    // The action the stop recorded, unless the definition has
                    // since dropped it; then whichever long-running action it
                    // has now.
                    let action = definition
                        .actions
                        .get_key_value(entry.action.as_str())
                        .filter(|(_, action)| action.long_running)
                        .map(|(name, action)| (name.as_str(), action))
                        .or_else(|| long_running_action(definition));
                    let result = match action {
                        None => Err(format!(
                            "resource `{name}` no longer has a long-running action to start"
                        )),
                        Some((action_name, action)) => blocked()
                            .and_then(|()| {
                                self.probe_claimed_ports(
                                    &mut branch,
                                    definition,
                                    &supervisor,
                                    &mut probed,
                                    &mut report,
                                )
                            })
                            .and_then(|()| {
                                self.await_dependencies(
                                    &branch,
                                    definition,
                                    action_name,
                                    &supervisor,
                                    &mut down_dependencies,
                                )
                                .map_err(NewgitError::Unsupported)
                            })
                            .and_then(|()| {
                                self.start_supervised(&branch, definition, action, action_name)
                            })
                            .map(|_| ())
                            .map_err(|error| error.to_string()),
                    };
                    let action =
                        action.map_or_else(|| entry.action.clone(), |(name, _)| name.to_owned());
                    (action, result)
                };

                record.resources.append(&mut report.restarts);
                let (status, error) = match result {
                    Ok(()) => (StopStartStatus::Started, None),
                    Err(error) => {
                        still_stopped.push(entry);
                        failed_here.insert(name.clone());
                        (StopStartStatus::Failed, Some(error))
                    }
                };
                resources.push(StopStartResource {
                    name: name.clone(),
                    action,
                    status,
                    error,
                });
            }
        }
        record.resources = still_stopped;
        self.save_stopped_record(&branch, &record)?;
        if captured {
            branch.updated_at = Utc::now();
            self.store.save_branch_record(&branch)?;
        }
        Ok(StopStartOutcome {
            instance: branch.name,
            resources,
            moved_ports: report.moved_ports,
            workspace: None,
            warnings: report.warnings,
            caches: Vec::new(),
        })
    }

    /// Before `start` runs the first thing it owes `definition` — its
    /// `resume`, or its long-running action when it has none — check the
    /// ports its binding claimed, once (#441). Nothing has checked them
    /// since spawn claimed them, and only newgit respects a claim: another
    /// program may hold one now. One that is held moves to a free port (see
    /// [`Self::reclaim_busy_ports`]), and what depends on the resource and
    /// is still running is restarted to pick the new one up (see
    /// [`Self::restart_dependents`]).
    ///
    /// Probed before the `resume` rather than before the process, so a
    /// `resume` that brings up the resource's own containers on the claimed
    /// port is not then taken for another program. Skipped while the
    /// resource's own process runs: the port it holds is its own.
    ///
    /// Fails, so the resource is not started, when a held port cannot move
    /// or the files that name it cannot be rendered again.
    fn probe_claimed_ports(
        &self,
        branch: &mut BranchInstance,
        definition: &ResourceDefinition,
        supervisor: &Supervisor,
        probed: &mut BTreeSet<String>,
        report: &mut StartReport,
    ) -> Result<()> {
        if !probed.insert(definition.name.clone())
            || supervisor.running_pid(&definition.name).is_some()
        {
            return Ok(());
        }
        let reclaim = self.reclaim_busy_ports(branch, definition);
        report.warnings.extend(reclaim.warnings);
        if !reclaim.moved.is_empty() {
            self.restart_dependents(definition, supervisor, &reclaim.moved, report);
        }
        report.moved_ports.extend(reclaim.moved);
        reclaim
            .error
            .map_or(Ok(()), |error| Err(NewgitError::Unsupported(error)))
    }

    /// Move each port `definition`'s binding in `branch` claims that
    /// something is listening on to a free one: written to the binding
    /// record, with the exports that name it and the files that render it
    /// made again, so none points at a port whose service is somebody
    /// else's. A resource whose ports are all free is left alone.
    ///
    /// Only for a resource whose process is not running (the caller has
    /// checked), so the listener is not its own. Asks [`ports::listening`],
    /// not the stricter [`ports::bindable`]: a port in TIME_WAIT from the
    /// resource's own server, stopped a moment ago, is not held by anyone.
    ///
    /// The ports move all together or not at all, claimed and saved under
    /// the store's port lock like [`Self::claim_ports`]: when one cannot
    /// move, `branch` is left as it was. Once they have moved, the move is
    /// reported even when a re-render then fails.
    fn reclaim_busy_ports(
        &self,
        branch: &mut BranchInstance,
        definition: &ResourceDefinition,
    ) -> Reclaim {
        let mut reclaim = Reclaim::default();
        let busy: Vec<(String, u16)> = branch
            .resources
            .get(&definition.name)
            .map(|binding| {
                binding
                    .resolved_ports
                    .iter()
                    .filter(|(_, port)| ports::listening(**port))
                    .map(|(name, port)| (name.clone(), *port))
                    .collect()
            })
            .unwrap_or_default();
        if busy.is_empty() {
            return reclaim;
        }
        match self.claim_free_ports(branch, definition, busy) {
            Ok(moved) => reclaim.moved = moved,
            Err(error) => {
                reclaim.error = Some(error.to_string());
                return reclaim;
            }
        }

        // What the ports reach: every export and rendered file, this
        // resource's and its dependents', in dependency order.
        let mut problems = Vec::new();
        for name in self.graph.bind_order.clone() {
            let Ok(bound_definition) = self.resource_definition(&name) else {
                continue;
            };
            let Some(ports) = branch
                .resources
                .get(&name)
                .map(|binding| binding.resolved_ports.clone())
            else {
                continue;
            };
            let bound_definition = bound_definition.clone();
            let bound = self.bound_exports(branch);
            let (exports, unresolved) =
                self.resolve_exports(branch, &bound_definition, &ports, &bound);
            if let Some(binding) = branch.resources.get_mut(&name) {
                binding.resolved_exports.extend(exports);
            }
            if !unresolved.is_empty() {
                reclaim.warnings.push(format!(
                    "resource `{name}` keeps its old {}, which did not resolve after the port \
                     moved: {}",
                    if unresolved.len() == 1 {
                        "export"
                    } else {
                        "exports"
                    },
                    unresolved
                        .iter()
                        .map(|(key, placeholder)| format!("`{key}` (`{placeholder}`)"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if !bound_definition.render.is_empty()
                && let Err(error) = self.render_resource(branch, &bound_definition)
            {
                problems.push(format!("re-rendering resource `{name}` failed: {error}"));
            }
        }
        branch.updated_at = Utc::now();
        if let Err(error) = self.store.save_branch_record(branch) {
            problems.push(format!("saving the new exports failed: {error}"));
        }
        if !problems.is_empty() {
            reclaim.error = Some(format!(
                "{} moved, but {}",
                reclaim
                    .moved
                    .iter()
                    .map(MovedPort::describe)
                    .collect::<Vec<_>>()
                    .join(", "),
                problems.join("; ")
            ));
        }
        reclaim
    }

    /// Claim a free port for each of `busy` and save the binding, under the
    /// port lock, all or nothing: on an error `branch` is unchanged and
    /// nothing was saved.
    fn claim_free_ports(
        &self,
        branch: &mut BranchInstance,
        definition: &ResourceDefinition,
        busy: Vec<(String, u16)>,
    ) -> Result<Vec<MovedPort>> {
        let _lock = self.store.lock_ports()?;
        let mut used = ports::used_ports(&self.store.load_branches()?);
        let mut claim = branch.clone();
        let mut moved = Vec::new();
        for (port_name, from) in busy {
            let start = definition
                .ports
                .get(&port_name)
                .map_or(from, |request| request.start);
            let to = ports::allocate(start, &mut used).map_err(|error| {
                NewgitError::Unsupported(format!(
                    "port {from} (`{port_name}` of resource `{}`) is held by another \
                     program, and no other could be claimed: {error}",
                    definition.name
                ))
            })?;
            if let Some(binding) = claim.resources.get_mut(&definition.name) {
                binding.resolved_ports.insert(port_name.clone(), to);
            }
            moved.push(MovedPort {
                resource: definition.name.clone(),
                port: port_name,
                from,
                to,
            });
        }
        claim.updated_at = Utc::now();
        self.store.save_branch_record(&claim)?;
        *branch = claim;
        Ok(moved)
    }

    /// `definition`'s ports moved: stop what depends on it and is still
    /// running, and owe it a start, so the walk restarts it after
    /// `definition` with the new exports and files. A running process kept
    /// the old port in its environment, and that port is now another
    /// program's. Restarting is what makes the instance agree with itself
    /// again, the way `docker compose up` recreates a service whose
    /// configuration changed; a warning would leave it talking to a
    /// stranger until somebody noticed.
    ///
    /// What depends on it is what `depends_on` reaches, as for the rest of
    /// `start`, and those come after it in the walk. A running resource that
    /// only reads its exports, with no `depends_on`, is named in a warning
    /// instead: the walk may already have passed it.
    fn restart_dependents(
        &self,
        definition: &ResourceDefinition,
        supervisor: &Supervisor,
        moved: &[MovedPort],
        report: &mut StartReport,
    ) {
        let ports = moved
            .iter()
            .map(MovedPort::describe)
            .collect::<Vec<_>>()
            .join(", ");
        // Dependency order, so one pass reaches dependents of dependents.
        let mut depending = BTreeSet::from([definition.name.as_str()]);
        for dependent in self.lifecycle_definitions() {
            if dependent
                .depends_on
                .iter()
                .any(|dependency| depending.contains(dependency.as_str()))
            {
                depending.insert(&dependent.name);
            }
        }
        let mut reading = depending.clone();
        for name in &self.graph.bind_order {
            if self.graph.data_edges.get(name).is_some_and(|reads| {
                reads
                    .keys()
                    .any(|dependency| reading.contains(dependency.as_str()))
            }) {
                reading.insert(name);
            }
        }

        for dependent in self.lifecycle_definitions() {
            let name = &dependent.name;
            if name == &definition.name || supervisor.running_pid(name).is_none() {
                continue;
            }
            if !depending.contains(name.as_str()) {
                if reading.contains(name.as_str()) {
                    report.warnings.push(format!(
                        "`{name}` reads `{}`'s exports and is still running with the old port \
                         ({ports}); restart it to pick up the new one",
                        definition.name
                    ));
                }
                continue;
            }
            let Some((action, _)) = long_running_action(dependent) else {
                report.warnings.push(format!(
                    "`{name}` depends on `{}` and is still running with the old port \
                     ({ports}), but it has no long-running action to restart it with",
                    definition.name
                ));
                continue;
            };
            let signal = dependent.stop_signal();
            let why = match supervisor.stop(name, &signal) {
                Ok(StopOutcome::Stopped(_) | StopOutcome::NotRunning) => None,
                Ok(StopOutcome::StillRunning(pid)) => Some(format!("pid {pid} ignored `{signal}`")),
                Err(error) => Some(error.to_string()),
            };
            match why {
                None => {
                    report.warnings.push(format!(
                        "`{name}` depends on `{}`, whose port moved ({ports}), so it is \
                         restarted with the new one",
                        definition.name
                    ));
                    report.restarts.push(StoppedResource {
                        name: name.clone(),
                        action: action.to_owned(),
                    });
                }
                Some(why) => report.warnings.push(format!(
                    "`{name}` depends on `{}`, whose port moved ({ports}), and is still running \
                     with the old one: it could not be stopped ({why})",
                    definition.name
                )),
            }
        }
    }

    /// Run `suspend` or `resume` quietly, so `--json` keeps stdout to
    /// itself, and merge what it captured into the binding: a `resume` that
    /// brings a tunnel back may hand out a new URL. Returns the exit code,
    /// the log, and whether the binding changed.
    fn run_lifecycle_action(
        &self,
        branch: &mut BranchInstance,
        definition: &ResourceDefinition,
        action_name: &str,
    ) -> Result<(i32, Utf8PathBuf, bool)> {
        let action =
            definition
                .actions
                .get(action_name)
                .ok_or_else(|| NewgitError::UnknownAction {
                    resource: definition.name.clone(),
                    action: action_name.to_owned(),
                })?;
        let log = self
            .store
            .action_log_path(&branch.slug, &format!("{}.{action_name}", definition.name));
        let (code, found) =
            self.run_one_shot(branch, definition, action, action_name, &log, OneShot::Hook)?;
        let changed = code == 0 && Self::apply_captures(branch, &definition.name, found.found);
        Ok((code, log, changed))
    }

    /// Take down and park every bound resource no bound tracker brings any
    /// more, dependents first (#254): what a tracker drop, or an undo to a
    /// checkpoint that bound less, leaves the instance without.
    ///
    /// Parked, not released (#255): its binding moves to
    /// [`BranchInstance::parked`] with its ports still claimed, and
    /// [`Self::bind_resources`] hands them back when a `use` brings the
    /// tracker back. The teardown is `newgit stop`'s, so a role switch is a
    /// stop of the resources the role brought: the supervised process is
    /// signalled, and `suspend` runs, so `resume` brings the resource back
    /// with its data. One with no `suspend` (or one that never came up) runs
    /// its `[cleanup]` instead, as `remove` would, and `prepare` builds it
    /// again on `use`. Ownership gates both, as it does for `stop` and
    /// `remove`: a `project` or `user` resource is shared, and is left up.
    ///
    /// Nothing here fails the drop, which has already happened by the time
    /// this runs: a hook that fails is reported, the resource is parked
    /// `untouched`, and `remove` runs its `[cleanup]` later.
    fn park_unbrought(&self, branch: &mut BranchInstance) -> Result<Vec<ParkedResource>> {
        let supervisor = self.supervisor(branch);
        let mut stopped = self.load_stopped_record(branch)?;
        let mut teardown = self.lifecycle_definitions();
        teardown.reverse();
        let mut parked = Vec::new();
        for definition in teardown {
            let name = &definition.name;
            if !branch.resources.contains_key(name) || self.resource_active(branch, name) {
                continue;
            }
            let mut report = ParkedResource {
                name: name.clone(),
                stopped: None,
                hook: None,
                state: ParkedState::Untouched,
                note: None,
            };
            if supervisor.running_pid(name).is_some() {
                let action = long_running_action(definition)
                    .map_or_else(|| "process".to_owned(), |(action, _)| action.to_owned());
                let signal = definition.stop_signal();
                match supervisor.stop(name, &signal) {
                    Ok(StopOutcome::Stopped(_)) => report.stopped = Some(action),
                    Ok(StopOutcome::NotRunning) => {}
                    Ok(StopOutcome::StillRunning(pid)) => {
                        report.note = Some(format!(
                            "its `{action}` (pid {pid}) ignored `{signal}`; escalate with \
                             `kill -9 -- -{pid}` if needed"
                        ));
                    }
                    Err(error) => report.note = Some(error.to_string()),
                }
            }
            // What `newgit stop` took down, it no longer owes `start`: the
            // resource is parked now, and `use` brings it back.
            let suspended_by_stop = stopped
                .resources
                .iter()
                .any(|entry| &entry.name == name && entry.is_resume());
            stopped.resources.retain(|entry| &entry.name != name);

            let binding = branch.resources.get(name).cloned();
            let ready = binding
                .as_ref()
                .is_some_and(|binding| binding.status == ResourceStatus::Ready);
            if !may_tear_down(definition.ownership) {
                report.note = Some(format!(
                    "left up: ownership `{}` is shared beyond this instance",
                    definition.ownership.label()
                ));
            } else if suspended_by_stop {
                report.state = ParkedState::Suspended;
                report.note = Some("already suspended by `newgit stop`".to_owned());
            } else if ready && definition.actions.contains_key("suspend") {
                match self.run_lifecycle_action(branch, definition, "suspend") {
                    Ok((code, log, _)) => {
                        if code == 0 {
                            report.state = ParkedState::Suspended;
                        }
                        report.hook = Some(ParkHook {
                            hook: "suspend".to_owned(),
                            ok: code == 0,
                            log: Some(log),
                        });
                    }
                    Err(error) => report.note = Some(format!("`suspend` did not run: {error}")),
                }
            } else if let Some(binding) = &binding {
                match self.run_cleanup_hook(branch, definition, binding, false) {
                    Ok(HookOutcome {
                        detail: HookDetail::Ran { ok, log, .. },
                        ..
                    }) => {
                        if ok {
                            report.state = ParkedState::CleanedUp;
                        }
                        report.hook = Some(ParkHook {
                            hook: "cleanup".to_owned(),
                            ok,
                            log: Some(log),
                        });
                    }
                    Ok(HookOutcome {
                        detail: HookDetail::SkippedUnresolved { placeholder, .. },
                        ..
                    }) => {
                        report.note = Some(format!(
                            "its `[cleanup]` did not run: `{placeholder}` does not resolve"
                        ));
                    }
                    Ok(_)
                        if report.stopped.is_none()
                            && ready
                            && definition.runnable_prepare().is_some() =>
                    {
                        report.note =
                            Some("it has no `suspend` or `[cleanup]` to take it down".to_owned());
                    }
                    Ok(_) => {}
                    Err(error) => report.note = Some(format!("`[cleanup]` did not run: {error}")),
                }
            }

            if let Some(binding) = branch.resources.remove(name) {
                // Its values come out of the files it rendered, as an unbind
                // takes them: a capture reverses only bound claims, so left
                // in they would reach a shared lane. `use` renders them again.
                if let Err(error) = self.unrender_binding(branch, name, &binding) {
                    report.note = Some(format!("its rendered values were left in: {error}"));
                }
                branch.parked.insert(
                    name.clone(),
                    ParkedBinding {
                        binding,
                        state: report.state,
                    },
                );
            }
            parked.push(report);
        }
        self.save_stopped_record(branch, &stopped)?;
        Ok(parked)
    }

    /// Point the store's branch ref at the checkpointed head. The branch is
    /// owned by this instance — divergence is policy, not mechanism — so a
    /// store-side advance is warned about loudly, never hard-refused.
    /// `expected_old` silences the warning when the ref is knowingly moved
    /// backwards from a rev a checkpoint ref keeps alive (undo).
    fn bless_store_branch(
        &self,
        branch: &mut BranchInstance,
        head_rev: &str,
        expected_old: Option<&str>,
        warnings: &mut Vec<String>,
    ) -> Result<()> {
        let branch_ref = format!("refs/heads/{}", branch.source_ref);
        if let Some(old) = self.source.ref_rev(&branch_ref)
            && old != head_rev
            && expected_old != Some(old.as_str())
            && !self.source.is_ancestor(&old, head_rev)?
        {
            warnings.push(format!(
                "store branch `{}` had commits this workspace does not (was at {}); it now \
                 points at {} — the old commits remain in the store repository but no branch \
                 ref reaches them",
                branch.source_ref,
                &old[..8.min(old.len())],
                &head_rev[..8.min(head_rev.len())]
            ));
        }
        self.source.update_ref(&branch_ref, head_rev)?;
        branch.source_rev = head_rev.to_owned();
        Ok(())
    }

    /// Put the workspace's HEAD where checkpoint `restored` had it — on its
    /// branch, or detached — at the checkpoint's commit, ready for
    /// [`GitSource::workspace_restore_to`]. The branch HEAD is on now moves
    /// with a plain reset, as it always has: the safety checkpoint holds its
    /// tip. Any other branch moved here may hold commits nothing else does,
    /// so that is said, with the tip to recover them from.
    fn point_workspace_head(
        &self,
        branch: &BranchInstance,
        restored: &SourceState,
        warnings: &mut Vec<String>,
    ) -> Result<()> {
        let workspace = &branch.workspace_path;
        let target = restored.head_branch(&branch.source_ref);
        let current = GitSource::workspace_branch(workspace)?;
        let rev = &restored.head_rev;
        if let Some(target) = target
            && current.as_deref() != Some(target)
            && let Some(old) = GitSource::workspace_branch_rev(workspace, target)
            && &old != rev
            && crate::source::run_git_env(
                &[
                    "-C",
                    workspace.as_str(),
                    "merge-base",
                    "--is-ancestor",
                    &old,
                    rev,
                ],
                &[],
            )
            .is_err()
        {
            warnings.push(format!(
                "undo moved the workspace's `{target}` back from {} to {}; its later commits \
                 are not lost — `git branch <name> {}` keeps them",
                short(&old),
                short(rev),
                short(&old)
            ));
        }
        if current.as_deref() != target {
            let from = match &current {
                Some(current) => format!("on `{current}`"),
                None => "detached".to_owned(),
            };
            let to = match target {
                Some(target) => format!("on `{target}`"),
                None => format!("detached at {}", short(rev)),
            };
            warnings.push(format!(
                "the workspace was {from}; undo put it back {to}, as the checkpoint had it"
            ));
        }
        GitSource::workspace_point_head(workspace, target, rev)
    }

    fn checkpoint_log(&self, branch: &BranchInstance) -> CheckpointLog {
        CheckpointLog::new(self.store.checkpoint_dir(&branch.slug), &branch.name)
    }

    fn definition(&self, tracker: &str) -> Result<&TrackerDefinition> {
        self.refuse_root(tracker, "commit to it with Git instead")?;
        self.trackers
            .iter()
            .find(|definition| definition.name == tracker)
            .ok_or_else(|| NewgitError::UnknownTracker(tracker.to_owned()))
    }

    fn definition_or_load(&self, tracker: &str) -> Result<TrackerDefinition> {
        self.refuse_root(tracker, "commit to it with Git instead")?;
        if let Some(definition) = self
            .trackers
            .iter()
            .find(|definition| definition.name == tracker)
        {
            return Ok(definition.clone());
        }
        let path = self.store.paths().trackers.join(format!("{tracker}.toml"));
        if path.is_file() {
            return TrackerDefinition::from_file(tracker, &path);
        }
        Err(NewgitError::UnknownTracker(tracker.to_owned()))
    }

    /// [`ResourceState::consumable_state_ref`], with deposited content
    /// materialized first: the recorded path points into the lane checkout
    /// cache, which may have been cleared since the checkpoint wrote it.
    fn consumable_state_ref(&self, state: &ResourceState) -> Result<Option<String>> {
        if state.state_path.is_some()
            && let Some((tracker, rev)) =
                state.state_ref.as_deref().and_then(parse_tracker_state_ref)
        {
            self.lane(tracker).checkout_dir(rev)?;
        }
        Ok(state.consumable_state_ref())
    }

    fn lane(&self, tracker: &str) -> TrackerRepo {
        let paths = self.store.paths();
        let deposit_only = self
            .trackers
            .iter()
            .find(|definition| definition.name == tracker)
            .is_some_and(|definition| !definition.git && definition.paths.is_empty());
        TrackerRepo::new(&paths.tracker_store, &paths.tracker_checkouts, tracker)
            .deposit_only(deposit_only)
    }

    fn require_workspace(&self, branch: &BranchInstance) -> Result<()> {
        if let Some(checkpoint) = &branch.evicted
            && !self
                .restoring
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&branch.slug)
        {
            return Err(NewgitError::Unsupported(format!(
                "the workspace for `{}` was evicted to {checkpoint}; `newgit start {}` brings \
                 it back",
                branch.name, branch.name
            )));
        }
        if branch.workspace_path.is_dir() {
            Ok(())
        } else {
            Err(NewgitError::Unsupported(format!(
                "the workspace for `{}` is missing at {}; `newgit start {}` rebuilds it, \
                 or `newgit remove {}` removes the instance",
                branch.name, branch.workspace_path, branch.name, branch.name
            )))
        }
    }
}

/// What one resource's checkpoint mode produced.
struct CapturedResource {
    mode: String,
    state_ref: Option<String>,
    state_path: Option<Utf8PathBuf>,
    /// Lane deposit made via `into_tracker`: (tracker, rev).
    deposit: Option<(String, String)>,
}

impl CapturedResource {
    fn none() -> Self {
        Self {
            mode: "none".to_owned(),
            state_ref: None,
            state_path: None,
            deposit: None,
        }
    }
}

/// Resolve the working directory one resource command runs in: `workdir`
/// joined onto the workspace root, or the workspace root itself when none is
/// set. Checked here rather than at bind time — a `workdir` may legitimately
/// be created by an earlier action (e.g. `prepare` cloning a submodule into
/// it) — so every command site calls this right before it spawns, and a
/// missing directory names the resource, the action, and the resolved path
/// instead of surfacing as a bare "No such file or directory" from the shell.
fn resource_cwd(
    workspace_root: &Utf8Path,
    resource: &str,
    action: &str,
    workdir: Option<&Utf8Path>,
) -> Result<Utf8PathBuf> {
    let Some(workdir) = workdir else {
        return Ok(workspace_root.to_owned());
    };
    let resolved = workspace_root.join(workdir);
    if !resolved.is_dir() {
        return Err(NewgitError::MissingWorkdir {
            resource: resource.to_owned(),
            action: action.to_owned(),
            path: resolved,
        });
    }
    Ok(resolved)
}

/// The `pre-receive` hook a workspace's pushes run in the outbox.
///
/// It only prepares the environment and hands over. Git runs a receiving
/// hook with `GIT_DIR` and a quarantined object directory set, and every
/// `git` newgit spawns would inherit them: `GIT_DIR` would point every
/// store and workspace command at the outbox, and the quarantine forbids
/// ref updates in any repository — including the ones a checkpoint makes. The quarantine directory is passed on by name
/// instead, for the forwarded push to read. `GIT_CONFIG_PARAMETERS` carries
/// the `-c core.hooksPath` that selected this hook, and must not reach a
/// push to a remote that is itself a local path.
fn pre_receive_script(project_root: &Utf8Path, program: &str) -> String {
    format!(
        "#!/bin/sh\n\
         # Written by newgit; rewritten on spawn and checkpoint, so edits do not last.\n\
         # A `git push` from a branch instance's workspace arrives here: newgit\n\
         # checkpoints the instance, then forwards the push to the real remote.\n\
         NEWGIT_ADMITTING=\"$GIT_OBJECT_DIRECTORY\"\n\
         export NEWGIT_ADMITTING\n\
         instance=\"$NEWGIT_PUSH_INSTANCE\"\n\
         unset GIT_DIR GIT_QUARANTINE_PATH GIT_OBJECT_DIRECTORY\n\
         unset GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_CONFIG_PARAMETERS NEWGIT_PUSH_INSTANCE\n\
         cd {} || exit 1\n\
         exec {} push-pre-receive -- \"$instance\"\n",
        sh_quote(project_root.as_str()),
        sh_quote(program)
    )
}

/// How the push route calls back into newgit: the bare name `newgit`
/// whenever that finds this very binary on `PATH`, and this binary's full
/// path otherwise. See [`hook_program`].
fn newgit_program() -> String {
    hook_program(
        std::env::current_exe().ok().as_deref(),
        std::env::var_os("PATH").as_deref(),
    )
}

/// The bare name survives an upgrade that moves the binary — a new install
/// anywhere on `PATH` is found by the next push, where a baked-in path
/// would break every workspace's push until its next checkpoint rewrote
/// it. The full path is for a build that is not on `PATH` (a `cargo run`,
/// a checkout under test): the hook must call that same build, not
/// whatever older `newgit` happens to be installed. A process that is not
/// newgit at all (a library caller, a test harness) can only name it.
fn hook_program(exe: Option<&std::path::Path>, path_var: Option<&std::ffi::OsStr>) -> String {
    let Some(exe) = exe.filter(|exe| exe.file_stem().is_some_and(|stem| stem == "newgit")) else {
        return "newgit".to_owned();
    };
    let same_file =
        |candidate: &std::path::Path| match (candidate.canonicalize(), exe.canonicalize()) {
            (Ok(candidate), Ok(exe)) => candidate == exe,
            _ => false,
        };
    let on_path = path_var
        .into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join("newgit"))
        .find(|candidate| candidate.is_file());
    match (on_path, exe.to_str()) {
        (Some(found), _) if same_file(&found) => "newgit".to_owned(),
        (_, Some(exe)) => exe.to_owned(),
        (_, None) => "newgit".to_owned(),
    }
}

/// Quote `value` as one POSIX shell word.
fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Every resource's claim on `path` in this instance, in resource-name
/// order. A file several resources render is written, checked for drift,
/// and reversed over all of these at once.
fn claims_on<'a>(branch: &'a BranchInstance, path: &Utf8Path) -> Vec<render::Claim<'a>> {
    branch
        .resources
        .iter()
        .flat_map(|(resource, binding)| {
            binding
                .rendered
                .iter()
                .filter(move |record| record.path == path)
                .map(move |record| render::Claim {
                    resource,
                    applied: &record.applied,
                })
        })
        .collect()
}

/// The distinct paths this instance's resources rendered, among the records
/// `keep` selects. Distinct because several resources may render one file.
fn rendered_paths(
    branch: &BranchInstance,
    keep: impl Fn(&RenderRecord) -> bool,
) -> Vec<Utf8PathBuf> {
    let mut paths: Vec<Utf8PathBuf> = Vec::new();
    for record in branch
        .resources
        .values()
        .flat_map(|binding| binding.rendered.iter())
    {
        if keep(record) && !paths.contains(&record.path) {
            paths.push(record.path.clone());
        }
    }
    paths
}

/// Refuse to render `path` through a symlink, at the path itself or at a
/// directory above it (#283). Under a linked directory the render's write
/// would land wherever the link leads, which can be anywhere the user can
/// write. A link at the path is refused by name, saying where it leads, so
/// whoever put it there decides what belongs at the path. Judged with `lstat`
/// alone: nothing is followed to decide.
fn refuse_render_through_link(workspace: &Utf8Path, resource: &str, path: &Utf8Path) -> Result<()> {
    if let Some((link, target)) = symlinked_parent(workspace, path) {
        return Err(NewgitError::RenderUnderSymlinkedParent {
            resource: resource.to_owned(),
            path: path.to_path_buf(),
            link,
            target,
        });
    }
    let absolute = workspace.join(path);
    if std::fs::symlink_metadata(&absolute).is_ok_and(|meta| meta.is_symlink()) {
        let target =
            std::fs::read_link(&absolute).map_err(|source| NewgitError::io(&absolute, source))?;
        return Err(NewgitError::RenderThroughSymlink {
            resource: resource.to_owned(),
            path: path.to_path_buf(),
            target: Utf8PathBuf::from(target.to_string_lossy().into_owned()),
        });
    }
    Ok(())
}

/// Whether newgit rewrites a rendered file: a regular file, reached without
/// going through a symlink. A render refuses anything else
/// (`refuse_render_through_link`), and taking its values back out, or
/// reporting drift in it, leaves it alone.
fn rewritable(workspace: &Utf8Path, path: &Utf8Path) -> bool {
    symlinked_parent(workspace, path).is_none()
        && std::fs::symlink_metadata(workspace.join(path)).is_ok_and(|meta| meta.is_file())
}

/// Write a rendered file, or one with its values taken back out, without
/// writing through a link (#283).
///
/// The file is opened without following a symlink at the path (`O_NOFOLLOW`)
/// and judged by what was opened, not by the path, so a link swapped in at
/// the path after the render checked it is never written. A file with one
/// name is then rewritten in place, as it always was: a process holding it
/// open, or a container that bind-mounts it alone, sees the new content. A
/// file with more than one name is a hard link, and a write into it would
/// change its other names too, so it is replaced instead (`replace_file`). A
/// missing file is created with `O_EXCL`, which does not follow a link either,
/// and gets the mode `std::fs::write` would give it.
fn write_rendered(path: &Utf8Path, contents: &str) -> Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    let io = |source| NewgitError::io(path, source);
    let opened = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
        .open(path);
    let mut file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map_err(io)?;
            return file.write_all(contents.as_bytes()).map_err(io);
        }
        Err(source) => return Err(io(source)),
    };
    let metadata = file.metadata().map_err(io)?;
    if !metadata.is_file() {
        return Err(io(std::io::Error::other("not a regular file")));
    }
    if metadata.nlink() > 1 {
        drop(file);
        return replace_file(path, contents, metadata.permissions());
    }
    file.set_len(0).map_err(io)?;
    file.write_all(contents.as_bytes()).map_err(io)
}

/// Replace the file at `path` with `contents`, keeping its `mode`: the
/// content goes to a temporary file beside the path, which is renamed over
/// it. The file's other names keep what they held, and the path gets a file
/// of its own.
fn replace_file(path: &Utf8Path, contents: &str, mode: std::fs::Permissions) -> Result<()> {
    use std::io::Write as _;

    let dir = path.parent().unwrap_or_else(|| Utf8Path::new("."));
    let mut temp = tempfile::Builder::new()
        .prefix(".")
        .suffix(".newgit-rendering")
        .tempfile_in(dir)
        .map_err(|source| NewgitError::io(dir, source))?;
    temp.as_file()
        .set_permissions(mode)
        .map_err(|source| NewgitError::io(path, source))?;
    temp.write_all(contents.as_bytes())
        .map_err(|source| NewgitError::io(path, source))?;
    temp.persist(path)
        .map_err(|error| NewgitError::io(path, error.error))?;
    Ok(())
}

/// How many lines differ between the expected render and what is on disk —
/// enough to say how big the discarded edit is without printing a diff.
fn differing_lines(expected: &str, actual: &str) -> usize {
    let expected: Vec<&str> = expected.lines().collect();
    let actual: Vec<&str> = actual.lines().collect();
    let common = expected
        .iter()
        .zip(actual.iter())
        .filter(|(left, right)| left != right)
        .count();
    common + expected.len().abs_diff(actual.len())
}

/// `` `x` has changes in the paths of dropped tracker `b` (`apps/b/new.js`) ``:
/// what `changes_left_out` found, for a warning or a refusal.
fn describe_left_out(instance: &str, changes: &BTreeMap<String, Vec<Utf8PathBuf>>) -> String {
    let trackers: Vec<String> = changes
        .iter()
        .map(|(tracker, paths)| {
            let paths: Vec<String> = paths.iter().map(|path| format!("`{path}`")).collect();
            format!("`{tracker}` ({})", paths.join(", "))
        })
        .collect();
    format!(
        "`{instance}` has changes in the paths of dropped tracker{} {}",
        if changes.len() == 1 { "" } else { "s" },
        trackers.join(", ")
    )
}

/// How the changes `describe_left_out` names come back into the instance's
/// scope, where a checkpoint holds them.
fn rebind_hint(changes: &BTreeMap<String, Vec<Utf8PathBuf>>) -> String {
    match changes.keys().collect::<Vec<_>>().as_slice() {
        [tracker] => format!("bind it again with `newgit tracker use {tracker}`"),
        _ => "bind them again with `newgit tracker use <tracker>`".to_owned(),
    }
}

/// What is wrong with the forks in `definitions`, held to this machine's
/// records of what each fork started at as well as to what the definitions
/// say now. Every fork relation a definition states is recorded as it is
/// read, so dropping or changing `from` later doesn't lift the ceiling here.
/// A record that can't be read or written leaves only the definitions to go
/// by; split and the remote check again.
fn check_fork_records(
    store: &MetadataStore,
    definitions: &[TrackerDefinition],
) -> Vec<(String, String)> {
    let git_dir = &store.paths().tracker_store;
    let records = crate::tracker_repo::fork_records(git_dir).unwrap_or_default();
    for definition in definitions {
        if let Some(from) = &definition.from
            && !records
                .iter()
                .any(|(fork, upstream)| fork == &definition.name && upstream == from)
        {
            let _ = crate::tracker_repo::record_fork(git_dir, &definition.name, from);
        }
    }
    let earlier: Vec<crate::tracker::EarlierFork> = records
        .into_iter()
        .map(|(fork, upstream)| crate::tracker::EarlierFork {
            fork,
            upstream,
            audience: None,
        })
        .collect();
    crate::tracker::fork_problems(definitions, &earlier)
}

fn validate_ownership_with_replacement(
    definitions: &[TrackerDefinition],
    replacement: &TrackerDefinition,
) -> Result<()> {
    let mut updated = Vec::with_capacity(definitions.len());
    let mut replaced = false;
    for definition in definitions {
        if definition.name == replacement.name {
            updated.push(replacement.clone());
            replaced = true;
        } else {
            updated.push(definition.clone());
        }
    }
    if !replaced {
        updated.push(replacement.clone());
    }
    crate::tracker::resolve_ownership(&mut updated)
}

/// Why a per-user tracker came up empty for whoever is spawning: nothing of
/// theirs has reached its `main`, which is what "your own" means.
fn no_own_content(tracker: &str) -> String {
    format!(
        "it starts empty: your own `{tracker}` has nothing on its main yet — capture it in an \
         instance and `newgit tracker merge {tracker}`, or `newgit tracker capture {tracker} \
         --from-store` in the project"
    )
}

/// Where a checkpoint's source lives in its instance's fork.
/// The history newgit adopted — as `newgit init` found it, or as a clone
/// received it: published already, so never held against a push.
pub const ADOPTED_REF: &str = "refs/newgit/adopted";

/// The project root's name as an instance: its tracker branches are
/// `instances/main`, so no spawned instance may take the name.
pub const PROJECT_ROOT_INSTANCE: &str = "main";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackerMergeAction {
    /// The instance did not change it, or the branch has its commit already.
    Unchanged,
    /// The branch had not moved on: it takes the instance's commit.
    FastForward,
    /// Both changed it: a merge commit in its own history.
    Merged,
    /// New to the branch with this merge (a tracker carved since).
    New,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackerMerge {
    pub tracker: String,
    pub action: TrackerMergeAction,
    pub commit: String,
}

/// What a tracker's rooted export target makes of its `main`.
/// Where a rooted pull's commits come from: an export target rooted at the
/// tracker, or the tracker's `upstream` (#489). Either way they are the
/// tracker's rooted view, so they come in through split.
pub(crate) struct RootedSource {
    /// How a refusal names it: the target's name, or the upstream's URL.
    pub(crate) name: String,
    /// How a merge names it: `github.com/acme/ui main`.
    pub(crate) from: String,
    /// The ref the tracker's own commit is composed at, rooted at it, to
    /// tell what is new there.
    pub(crate) compose_ref: String,
}

impl RootedSource {
    fn target(target: &ExportTarget) -> Self {
        Self {
            name: target.name.clone(),
            from: format!("{} {}", recorded_source(&target.url), target.branch),
            compose_ref: export_ref(&target.name, "pull-base"),
        }
    }

    /// `tracker`'s `upstream`.
    pub(crate) fn upstream(tracker: &str, upstream: &crate::export_target::Upstream) -> Self {
        Self {
            name: upstream.url.clone(),
            from: format!("{} {}", recorded_source(&upstream.url), upstream.branch),
            compose_ref: upstream_ref(tracker, "pull-base"),
        }
    }
}

/// Where `tracker`'s upstream's refs live: `tip` (what was fetched), and
/// `pull-base` (its own commit composed rooted at it).
pub(crate) fn upstream_ref(tracker: &str, name: &str) -> String {
    format!("refs/newgit/upstreams/{tracker}/{name}")
}

/// A rooted pull whose merge conflicts: what [`RootedPull`] would have been.
pub(crate) struct RootedConflict {
    /// The files that conflict, in the tracker's own tree.
    pub(crate) files: Vec<String>,
    /// The other side's tip, split into the tracker when it mounts trackers.
    pub(crate) tip: String,
    pub(crate) commits: usize,
    /// Trackers mounted in it whose commits the split made.
    pub(crate) children: Vec<(String, String)>,
}

pub(crate) struct RootedPull {
    /// The target's tip, split into the tracker when it mounts trackers.
    tip: String,
    /// The tracker's commit with the target's commits in.
    main: String,
    /// They came in by a real merge.
    merged: bool,
    /// How many commits on the target were new.
    commits: usize,
    /// Trackers mounted in it whose commits a split made: `(tracker, commit)`.
    children: Vec<(String, String)>,
    /// The target, as a merge names it: `github.com/acme/ui main`.
    from: String,
}

/// A pull from export target `target` meeting `commit`, which adds `path`,
/// a file of `owner`, a tracker outside Git: nothing is taken in.
fn outside_git_on_target(commit: &str, target: &str, path: &str, owner: &str) -> NewgitError {
    NewgitError::Unsupported(format!(
        "commit {} on `{target}` adds `{path}`, which belongs to `{owner}`, a tracker outside \
         Git: it is not taken in, and nothing was pulled from `{target}`. A tracker outside \
         Git's files (secrets among them) never come in or leave through Git; take `{path}` out \
         of that history on `{target}`, then pull again",
        short(commit)
    ))
}

/// How a pin would move to its `follow` ref.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PinMove {
    /// The pin already has it.
    UpToDate,
    /// The ref is ahead of the pin.
    Forward,
    /// Each has commits the other does not.
    Diverged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOutcome {
    pub instance: String,
    pub into: String,
    /// The checkpoint taken first: what merged. Empty for the project root,
    /// whose commits are what merged.
    pub checkpoint: String,
    /// What that checkpoint warned about — among them, a workspace that was
    /// not on the instance's branch, whose checked-out work is what merged.
    pub warnings: Vec<String>,
    pub trackers: Vec<TrackerMerge>,
    /// The project on the remote whose branch moved, when there is one.
    pub remote: Option<String>,
    /// What happened to the project root after a merge into `main`.
    pub project_root: Option<String>,
    /// The branch moved on the remote since this merge's base, and the
    /// remote merged onto what it is now: `trackers` says what landed.
    pub server_merged: bool,
}

/// What a person asks of a spawn beyond the defaults: `--use`, `--drop`,
/// and `--private`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BindingChoice {
    pub uses: Vec<String>,
    pub drops: Vec<String>,
    /// Spawn it private: on the remote, only its owner sees it until merged.
    pub private: bool,
}

/// What to do with uncommitted work in a tracker in Git being dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Uncommitted {
    /// Refuse the drop, saying what to do.
    Refuse,
    /// Stash it; `newgit tracker use` brings it back.
    Stash,
    /// Throw it away, after a checkpoint so `newgit undo` gets it back.
    Discard,
}

/// One resource a tracker drop took down and parked, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParkedResource {
    pub name: String,
    /// The supervised process it stopped, by its long-running action's name.
    pub stopped: Option<String>,
    /// The hook that ran to take the rest down: `suspend`, else `cleanup`.
    pub hook: Option<ParkHook>,
    /// What the parked binding records, which decides what `use` and
    /// `remove` run for it.
    pub state: ParkedState,
    /// Why it was not taken down, or not all the way: shared ownership, a
    /// process that ignored its signal, a hook that could not run.
    pub note: Option<String>,
}

/// A hook a park ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParkHook {
    pub hook: String,
    pub ok: bool,
    pub log: Option<Utf8PathBuf>,
}

impl ParkedResource {
    /// Something a reader should know went wrong: a hook that failed, or a
    /// note other than a shared resource being left up on purpose.
    pub fn problem(&self) -> Option<String> {
        if let Some(hook) = self.hook.as_ref().filter(|hook| !hook.ok) {
            let log = hook
                .log
                .as_ref()
                .map(|log| format!("; log: {log}"))
                .unwrap_or_default();
            return Some(format!(
                "`{}`'s `{}` failed while parking it{log}",
                self.name, hook.hook
            ));
        }
        self.note
            .as_ref()
            .filter(|_| self.state == ParkedState::Untouched && self.hook.is_none())
            .filter(|note| !note.starts_with("left up"))
            .map(|note| format!("`{}`: {note}", self.name))
    }
}

/// What `newgit tracker use` or `drop` did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BindingChange {
    pub tracker: String,
    /// It was already bound (use) or already dropped (drop): nothing done.
    pub already: bool,
    /// Uncommitted work stashed by the drop.
    pub stashed: bool,
    /// A stash from an earlier drop, brought back by the use.
    pub restored_stash: bool,
    /// The checkpoint a discarding drop took first.
    pub checkpoint: Option<String>,
    /// The content of a tracker outside Git, captured before its files were removed.
    pub captured: Option<String>,
    /// Files projected back by using a tracker outside Git.
    pub files: usize,
    /// Those files are the tracker's main, the instance having no content
    /// of its own for it, rather than what it held when it was dropped.
    pub seeded: bool,
    /// Trackers in the same role a use dropped to make way.
    pub replaced: Vec<String>,
    /// Children a drop took with it: a child exists only in its parent.
    pub children: Vec<String>,
    /// Trackers a use bound because it requires them, or holds or is held by
    /// them.
    pub brought: Vec<String>,
    /// Resources a use bound and prepared.
    pub started: Vec<String>,
    /// The `autostart` actions of those resources, started once the use
    /// was done.
    pub autostarted: Vec<StopStartResource>,
    /// Of `started`, the parked ones that came back through `resume`, with
    /// whether it succeeded.
    pub resumed: Vec<(String, bool)>,
    /// Resources the change took down and parked: those of the tracker a
    /// drop dropped, or of those a use replaced.
    pub parked: Vec<ParkedResource>,
    /// Installs rebuilt because the binding is part of their identity: a
    /// tree keyed on what of the binding can reach it was built for the
    /// binding this change replaced. One the change cannot reach is kept
    /// and not listed.
    pub rebuilt: Vec<RebuiltInstall>,
    /// Rendered files the change rewrote under processes already running,
    /// and which of those it restarted or left possibly stale.
    pub stale: StaleRender,
}

/// An instance's binding as a `use` or `drop` found it: the trackers it
/// dropped, and which resources were bound.
struct BindingBefore {
    dropped: BTreeSet<String>,
    resources: BTreeSet<String>,
}

/// One install `tracker use` or `drop` rebuilt for the new binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebuiltInstall {
    pub name: String,
    /// The producing action succeeded, or a stored tree was cloned in.
    pub ok: bool,
    /// What the install store did: filled from an entry built for this
    /// binding before, or stored what the rebuild built.
    pub install: Option<InstallReport>,
    /// The action log, when the producing action ran.
    pub log: Option<Utf8PathBuf>,
    /// Why newgit could not run the rebuild at all, as opposed to the
    /// producing action failing (which `log` holds).
    pub error: Option<String>,
    /// Dependencies not ready, so this install was not rebuilt: its tree is
    /// still the old binding's, and it waits as `pending` behind them.
    pub blocked_by: Vec<String>,
}

fn stash_message(tracker: &str) -> String {
    format!("newgit: uncommitted work in `{tracker}`")
}

/// What `newgit remote add` published when it created the project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedProject {
    /// `<owner>/<name>`.
    pub key: String,
    pub endpoint: String,
    /// Branch `main`: one commit per tracker in Git.
    pub list: BTreeMap<String, String>,
}

/// A checkpoint's code, composed here: its committed work, its tip, and the
/// committed commit of each tracker in Git that was readable.
struct ImportedCode {
    head: String,
    tip: String,
    trackers: Vec<(String, String)>,
}

/// Whether `target` ships a tracker in Git, and why: the one place that is
/// decided, for composing an export and for routing `gh` alike.
fn export_reason(target: &ExportTarget, definition: &TrackerDefinition) -> ExportReason {
    if definition.name == target.declared_by() {
        ExportReason::Root
    } else if target.ships(&definition.name) {
        ExportReason::Inherited
    } else {
        ExportReason::Withheld
    }
}

/// Whether tracker `name` is `ancestor`'s, or below it, by the trackers that
/// define each other.
fn descends_from(name: &str, ancestor: &str) -> bool {
    let mut at = Some(name);
    while let Some(here) = at {
        if here == ancestor {
            return true;
        }
        at = crate::export_target::export_parent(here);
    }
    false
}

/// Whether a checkpoint goes to the project's remote once it is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckpointSync {
    /// As every checkpoint does.
    Remote,
    /// Kept on this machine: the safety checkpoint of the restore that
    /// finishes a spawn from a checkpoint.
    Local,
}

/// Which `branches = true` targets an instance's work belongs to, and which
/// of them `gh` resolves to.
struct ExportRouting<'a> {
    /// Where the branch is exported: the targets that ship a tracker the work
    /// touched, and no other. When none does, nowhere: a branch there would
    /// be the target's `main` again, and a pull request of it empty (#495).
    exporting: Vec<&'a ExportTarget>,
    /// The one target `gh pr create` opens a pull request against — only when
    /// the work belongs to exactly one, or, before any work, when only one
    /// target takes branches.
    resolved: Option<&'a str>,
}

/// Where the work in `touched` belongs among `targets`' `branches = true`
/// ones. `ships` says whether a target ships a tracker.
fn route_to_targets<'a>(
    targets: &'a [ExportTarget],
    touched: &[String],
    ships: impl Fn(&ExportTarget, &str) -> bool,
) -> ExportRouting<'a> {
    let taking: Vec<&ExportTarget> = targets.iter().filter(|target| target.branches).collect();
    let covering: Vec<&ExportTarget> = taking
        .iter()
        .copied()
        .filter(|target| touched.iter().any(|tracker| ships(target, tracker)))
        .collect();
    let candidates = if covering.is_empty() {
        &taking
    } else {
        &covering
    };
    // A target rooted at a tracker the work left alone has nothing to take,
    // and composing it for nothing would fetch that tracker's whole history.
    let exported = |target: &&ExportTarget| {
        target
            .root
            .as_ref()
            .is_none_or(|tracker| touched.contains(tracker))
    };
    let resolved = match candidates.as_slice() {
        [only] if exported(only) => Some(only.name.as_str()),
        _ => None,
    };
    let exporting = covering.iter().copied().filter(exported).collect();
    ExportRouting {
        exporting,
        resolved,
    }
}

/// How a repository a commit names is written into that commit, which may
/// be published: a URL without its userinfo (a token, a password) or query;
/// a local path as the URL its `origin` has, written the same way, or failing
/// that only the directory's name. Never a path on this machine.
pub fn recorded_source(source: &str) -> String {
    if let Some(path) = source.strip_prefix("file://") {
        return recorded_source(path);
    }
    if let Some((scheme, rest)) = source.split_once("://") {
        let (authority, path) = match rest.find('/') {
            Some(at) => rest.split_at(at),
            None => (rest, ""),
        };
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let path = path.split(['?', '#']).next().unwrap_or_default();
        return format!("{scheme}://{host}{path}");
    }
    let local = Utf8Path::new(source);
    let path_like = source.starts_with('/') || source.starts_with('.') || local.exists();
    if !path_like {
        // `owner/repo` or `git@host:owner/repo`: nothing secret in it.
        return source.to_owned();
    }
    let origin =
        crate::source::run_git_env(&["-C", source, "config", "--get", "remote.origin.url"], &[])
            .ok()
            .map(|url| url.trim().to_owned())
            .filter(|url| !url.is_empty());
    if let Some(origin) = origin {
        let path_too =
            origin.starts_with('/') || origin.starts_with('.') || origin.starts_with("file:");
        if !path_too {
            return recorded_source(&origin);
        }
    }
    local
        .canonicalize_utf8()
        .ok()
        .as_deref()
        .unwrap_or(local)
        .file_name()
        .map(|name| name.trim_end_matches(".git").to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "a local repository".to_owned())
}

/// Where an export target's view of `branch` is composed in the project repo.
/// A tag a push from the project root sends.
struct PushedTag {
    /// The root commit the tagged commit stands for.
    root: String,
    annotation: Option<crate::endpoint::TagAnnotation>,
}

/// How an export moves a target's branch.
#[derive(Debug, Clone, Copy)]
enum PushExport<'a> {
    /// Onto what is there: refused when the export does not descend from it.
    Onto,
    /// Over what is there, only while that is this commit: what newgit last
    /// put there.
    Replacing(&'a str),
    /// Over whatever is there when [`BranchManager::clear_push`] checked it,
    /// leased on that: one rewritten again in between is refused.
    Force,
}

/// How far an instance's export may move its branch on a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BranchOver {
    /// A `git push`, or `newgit export <instance> --remote`: onto what is
    /// there, or replacing what newgit last pushed there when its commits
    /// were split again onto the same root commits.
    Push,
    /// A force-push from the workspace: replacing what newgit last pushed
    /// there, never anything else.
    ForcePush,
    /// `newgit export <instance> --remote <target> --force`: over whatever
    /// is there.
    Force,
}

/// The target refused an instance's branch: it holds commits newgit did not
/// put there by its record, or newgit has no record of putting any there.
/// `unchecked`: a lease failed and newgit could not ask the target whether
/// it still has the branch.
fn branch_refused(
    branch: &BranchInstance,
    target: &str,
    recorded: bool,
    unchecked: Option<&str>,
) -> NewgitError {
    let (on, instance) = (&branch.source_ref, &branch.name);
    let force = format!("`newgit export {instance} --remote {target} --force`");
    let mut message = if recorded {
        format!(
            "`{on}` on `{target}` is not what newgit last put there (someone pushed to it \
             directly?), so it was left as it is. {force} replaces it with this branch"
        )
    } else {
        format!(
            "`{on}` on `{target}` holds commits this branch does not, and this project has no \
             record of newgit pushing them (they may have come from another machine, from \
             someone else, or from a newgit older than this one), so it was left as it is. \
             Look at what `{on}` there holds first: if nothing of it is anyone else's, {force} \
             replaces it with this branch"
        )
    };
    if let Some(error) = unchecked {
        message.push_str(&format!(
            " (newgit could not reach `{target}` to check whether it still has `{on}`: {error})"
        ));
    }
    NewgitError::Unsupported(message)
}

/// Where every export target's refs live, `<target>/...` under it.
const EXPORTS_REFS: &str = "refs/newgit/exports/";

fn export_ref(target: &str, branch: &str) -> String {
    format!("{EXPORTS_REFS}{target}/{branch}")
}

/// What newgit last pushed of instance `slug`'s branch to `target`: written
/// once the push succeeded, and the only lease a replacement of it takes.
/// Where [`BranchManager::note_shipped`] notes the tracker set an instance's
/// branch was exported for.
const SHIPPED_NOTES_REF: &str = "refs/notes/newgit-export-shipped";

fn pushed_branch_ref(target: &str, slug: &str) -> String {
    export_ref(target, &format!("pushed-branches/{slug}"))
}

/// A push Git refused because it was not a fast-forward.
fn rejected(stderr: &str) -> bool {
    stderr.contains("non-fast-forward") || stderr.contains("[rejected]")
}

/// [`rejected`], of a failed Git command.
fn is_rejected(error: &NewgitError) -> bool {
    matches!(error, NewgitError::SourceCommand { stderr, .. } if rejected(stderr))
}

/// Where the project repo keeps the `branch` of a tracker in Git (`main`,
/// `instances/<slug>`): its own refs, so what it composes from is never
/// borrowed.
/// A tracker's name, its instance tip, its `main`, and the remote's `main`.
type TouchedKey = (String, String, String, Option<String>);

/// What [`BranchManager::target_at_origin`] compares: the store's `origin`
/// URLs (fetch, push, as configured), and each export URL as Git would use
/// it (`ls-remote --get-url`, so `insteadOf` applied).
#[derive(Debug)]
struct OriginSpellings {
    origins: Vec<String>,
    urls: BTreeMap<String, Option<String>>,
}

/// Whether the remote's `main` of every tracker is to be taken as not
/// fetched: a debug build's test hook (`NEWGIT_TEST_NO_REMOTE_MAIN`), so a
/// test reaches what decides when that ref is missing, stale, or across a
/// shallow cut. Never in a release build.
fn remote_mains_hidden() -> bool {
    cfg!(debug_assertions) && std::env::var_os("NEWGIT_TEST_NO_REMOTE_MAIN").is_some()
}

/// Where the remote's `main` of `tracker` is, as last fetched.
fn remote_tracker_main(tracker: &str) -> String {
    format!("refs/newgit/remote/{tracker}/main")
}

fn local_tracker_ref(tracker: &str, branch: &str) -> String {
    format!("refs/newgit/trackers/{tracker}/{branch}")
}

/// The repo a tracker's content lives in on the remote: one per user for a
/// per-user (`audience = "user"`) tracker, one shared otherwise.
/// The repo of `home`, a tracker by its home path (`owner/project` for a
/// root, `owner/project/a/b` below it): `owner.project.t.<id>`, what every
/// root that links it fetches and pushes.
pub fn home_repo(home: &str) -> String {
    let parts: Vec<&str> = home.split('/').collect();
    let id = if parts.len() <= 2 {
        "root".to_owned()
    } else {
        parts[2..].join(crate::tracker::ID_SEPARATOR)
    };
    format!(
        "{}.{}.t.{id}",
        parts[0].to_lowercase(),
        parts.get(1).copied().unwrap_or_default()
    )
}

pub fn tracker_repo(project: &str, definition: &TrackerDefinition, login: &str) -> String {
    let prefix = project.replace('/', ".");
    if definition.audience == "user" {
        format!("{prefix}.t.{}.{login}", definition.name)
    } else {
        format!("{prefix}.t.{}", definition.name)
    }
}

/// Where a sync keeps root's `main` when it had to fetch it, to find what an
/// instance shares with it.
const ROOT_MAIN_ON_REMOTE: &str = "refs/newgit/remote-root/main";

/// The leading arguments for a push from the tracker store at `location`
/// of `definition`'s content. Age ciphertext neither deltas against
/// anything nor compresses (each encryption is random), so for an encrypted
/// tracker both are turned off: they found nothing, and on large files they
/// were most of a push's time and well over a gigabyte of `pack-objects`
/// memory (eight 40 MB captures: 21 s and 1.4 GB, now 6 s and 130 MB).
pub(crate) fn tracker_push_location<'a>(
    location: &'a str,
    definition: &TrackerDefinition,
) -> Vec<&'a str> {
    if definition.encrypted_to_audience() {
        vec![location, "-c", "pack.window=0", "-c", "pack.compression=0"]
    } else {
        vec![location]
    }
}

/// What [`BranchManager::import_tracker`] made of one tracker: readable
/// (with where its snapshot's pins come from, for a snapshot), or left out
/// with a warning that says why.
enum Imported {
    Readable(Option<crate::snapshots::Source>),
    LeftOut(String),
}

/// [`Remote::credentials`] for `repos`, one answer for each: matched to the
/// repos by position, so an answer list of another length is refused, never
/// zipped short (a send left out, and a record naming what never went).
fn credentials_for(
    remote: &dyn Remote,
    project: &str,
    repos: &[String],
    scope: Scope,
) -> Result<Vec<Result<crate::remote::RepoCredential>>> {
    let answers = remote.credentials(project, repos, scope)?;
    if answers.len() != repos.len() {
        return Err(NewgitError::Remote {
            status: 0,
            message: format!(
                "the remote answered {} credentials for {} repos asked",
                answers.len(),
                repos.len()
            ),
        });
    }
    Ok(answers)
}

/// A tracker in Git a checkpoint changed: its name, head commit and tip
/// commit, for its fork.
type Changed = (String, String, String);

/// What a checkpoint sends one repo on the remote: a fork of a tracker in
/// Git, from the project repo, or a tracker outside Git, from the store.
#[derive(Debug)]
struct Outgoing {
    tracker: String,
    repo: String,
    /// Where to push: a fork says; otherwise the credential does.
    url: Option<String>,
    /// `-C <repo>` or `--git-dir=<store>`, and any `-c` for the push.
    location: Vec<String>,
    refspecs: Vec<String>,
    fork: bool,
}

/// What [`BranchManager::remove_finished_from_remote`] did.
enum OffRemote {
    /// Off the remote, or never there.
    Removed,
    /// Left there: the remote holds work nothing here does. Why, and how
    /// to bring it here, for a reader.
    Unheld(String),
}

/// Where this machine remembers that an instance `slug` was finished by
/// `cleanup` while still registered on the remote, which could not be
/// reached: the next registration of the name takes it off first.
fn remote_removal_path(project_root: &Utf8Path, slug: &str) -> Utf8PathBuf {
    project_root
        .join(".newgit/local/remote-removals")
        .join(format!("{slug}.json"))
}

/// The remote and project a finished instance is still registered on.
#[derive(serde::Serialize, serde::Deserialize)]
struct PendingRemoval {
    url: String,
    project: String,
}

fn write_remote_removal(path: &Utf8Path, url: &str, project: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| NewgitError::io(parent, source))?;
    }
    let text = serde_json::to_string(&PendingRemoval {
        url: url.to_owned(),
        project: project.to_owned(),
    })
    .expect("a string serializes");
    std::fs::write(path, text).map_err(|source| NewgitError::io(path, source))
}

/// Where this machine remembers instance `slug`'s forks on the remote.
fn forks_dir(project_root: &Utf8Path, slug: &str) -> Utf8PathBuf {
    project_root.join(".newgit/local/forks").join(slug)
}

/// A fork the remote made, and the instance (its id) it was made for.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct KnownFork {
    #[serde(default)]
    instance: Option<String>,
    #[serde(flatten)]
    fork: crate::remote::RepoLocation,
}

/// An instance's fork of one tracker in Git on the remote.
pub fn fork_repo(project: &str, instance: &str, tracker: &str) -> String {
    format!("{}.i.{instance}.{tracker}", project.replace('/', "."))
}

/// Where a fork keeps a checkpoint's commit for its tracker.
pub fn fork_checkpoint_ref(id: &str) -> String {
    format!("refs/newgit/checkpoints/{id}")
}

/// `1 commit`, `3 commits`.
fn plural_commits(count: usize) -> String {
    if count == 1 {
        "1 commit".to_owned()
    } else {
        format!("{count} commits")
    }
}

fn short(rev: &str) -> &str {
    &rev[..8.min(rev.len())]
}

/// What a checkpoint says when the workspace was not on the instance's
/// branch: what it holds, and that the instance's branch did not move.
fn off_branch_warning(
    off: &OffBranch,
    branch: &BranchInstance,
    head_rev: &str,
    id: &str,
) -> String {
    let own = &branch.source_ref;
    let (here, what) = match off {
        OffBranch::Branch(name) => (format!("is on `{name}`"), format!("`{name}`")),
        OffBranch::Detached => (
            format!("has HEAD detached at {}", short(head_rev)),
            "that commit".to_owned(),
        ),
    };
    format!(
        "the workspace {here}, not `{own}`: checkpoint {id} holds {what} as it stands, and \
         undo returns to it, but `{own}` stays at {}. `git checkout {own}` to work on the \
         instance's branch again",
        branch.short_rev()
    )
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use super::hook_program;

    fn binary(dir: &Path, name: &str) -> PathBuf {
        std::fs::create_dir_all(dir).expect("mkdir");
        let path = dir.join(name);
        std::fs::write(&path, "").expect("write");
        path
    }

    fn path_var(dirs: &[&Path]) -> OsString {
        std::env::join_paths(dirs).expect("join PATH")
    }

    #[test]
    fn the_installed_binary_is_named_so_an_upgrade_is_found() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bin = temp.path().join("bin");
        let exe = binary(&bin, "newgit");
        let path = path_var(&[&temp.path().join("empty"), &bin]);
        assert_eq!(hook_program(Some(&exe), Some(&path)), "newgit");
    }

    #[test]
    fn a_symlink_on_path_to_this_binary_counts_as_this_binary() {
        let temp = tempfile::tempdir().expect("tempdir");
        let exe = binary(&temp.path().join("cellar/newgit/0.5.0"), "newgit");
        let bin = temp.path().join("bin");
        std::fs::create_dir_all(&bin).expect("mkdir");
        std::os::unix::fs::symlink(&exe, bin.join("newgit")).expect("symlink");
        assert_eq!(hook_program(Some(&exe), Some(&path_var(&[&bin]))), "newgit");
    }

    #[test]
    fn a_build_off_path_is_called_by_its_full_path() {
        let temp = tempfile::tempdir().expect("tempdir");
        let installed = temp.path().join("bin");
        binary(&installed, "newgit");
        let exe = binary(&temp.path().join("target/debug"), "newgit");
        let program = hook_program(Some(&exe), Some(&path_var(&[&installed])));
        assert_eq!(program, exe.to_str().expect("utf8"));
    }

    #[test]
    fn only_the_first_newgit_on_path_is_what_the_bare_name_finds() {
        let temp = tempfile::tempdir().expect("tempdir");
        let shadowing = temp.path().join("shadow");
        binary(&shadowing, "newgit");
        let bin = temp.path().join("bin");
        let exe = binary(&bin, "newgit");
        let program = hook_program(Some(&exe), Some(&path_var(&[&shadowing, &bin])));
        assert_eq!(program, exe.to_str().expect("utf8"));
    }

    #[test]
    fn a_process_that_is_not_newgit_can_only_name_it() {
        let temp = tempfile::tempdir().expect("tempdir");
        let exe = binary(temp.path(), "manager-tests");
        assert_eq!(hook_program(Some(&exe), None), "newgit");
    }

    /// As if the link appeared after the render checked the path (#283).
    #[test]
    fn a_rendered_write_never_follows_a_link_at_the_path() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = camino::Utf8PathBuf::from_path_buf(temp.path().to_path_buf()).expect("utf8");
        let target = dir.join("target.env");
        std::fs::write(&target, "MINE=1\n").expect("write");
        let link = dir.join("app.env");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        super::write_rendered(&link, "API=1\n").expect_err("a link at the path is not opened");
        assert_eq!(std::fs::read_to_string(&target).expect("read"), "MINE=1\n");

        let dangling = dir.join("db.env");
        std::os::unix::fs::symlink(dir.join("new.env"), &dangling).expect("symlink");
        super::write_rendered(&dangling, "DB=1\n").expect_err("nor is a dangling one");
        assert!(
            !dir.join("new.env").exists(),
            "and its target is not created"
        );
    }
}
