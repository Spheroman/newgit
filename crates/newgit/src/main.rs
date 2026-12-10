use anyhow::{Context as _, Result, bail};
use camino::{Utf8Path, Utf8PathBuf};
use clap::{Args, Parser, Subcommand};
use newgit_core::branch::{BranchInstance, ResourceBinding, ResourceStatus, branch_slug};
use newgit_core::checkpoint::CheckpointReason;
use newgit_core::cleanup::{ArchivedCheckpoints, FinalizedRemote, HookDetail, HookOutcome};
use newgit_core::deposit_diff::{DepositDiff, FileChange, escape_control};
use newgit_core::export::{ExportFilter, Reason};
use newgit_core::export_target::declared_in;
use newgit_core::exports::unresolved_placeholder;
use newgit_core::installs::InstallReport;
use newgit_core::manager::{
    ActionOutcome, ActionPlan, BaseReport, BindOrigin, BranchManager, DiffPair, ExportReason,
    InstanceReport, KeptBranch, MismatchCause, Readiness, RemoteExportOptions, RemoveOutcome,
    ResourceBindOutcome, SourceBranchOutcome, SourceBranchPolicy, StopStartOutcome,
    StopStartResource, StopStartStatus, TrackerBindOutcome, UndoOptions, UndoResourceOutcome,
    UpstreamPull, VerifyResource, WorkspaceChange,
};
use newgit_core::preflight::Outcome;
use newgit_core::resource::{CheckpointMode, ResourceDefinition};
use newgit_core::source::{RefUpdate, find_repo_root};
use newgit_core::store::Context;
use newgit_core::supervisor::StopOutcome;
use newgit_core::templates::{RESOURCE_TEMPLATES, resource_template, resource_template_names};
use newgit_core::tracker::{ID_SEPARATOR, ROOT_TRACKER, Storage, TrackerDefinition, tracker_path};
use newgit_core::{MetadataStore, ProjectConfig};

mod claude_code;
mod pr_cmd;
mod remote_cmd;

/// `0.1.0 (a1b2c3d4e5f6)` — the release plus the commit it was built from.
const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("NEWGIT_BUILD"), ")");

#[derive(Debug, Parser)]
#[command(name = "newgit")]
#[command(about = "Branch-bound resource orchestration for agentic workflows")]
// An agent asked to "set newgit up" reads `--help` first, and on its own
// would stop at `init`: the guide to a setup worth keeping has to be on the
// path it already takes.
#[command(after_help = "Setting newgit up for someone? Read `newgit reference agents` first.")]
#[command(version = VERSION)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Initialize .newgit/ in the current repository, or adopt one already there (giving `root` its history)
    ///
    /// Where a committed `.newgit/config.toml` names a `[remote]` project (a
    /// clone of its mirror, say), init joins that project when you are logged
    /// in and a member, and otherwise leaves a local copy marked not linked.
    Init(InitArgs),
    /// Create a branch instance: source branch + workspace + binding record
    Spawn(SpawnArgs),
    /// Show branch instances: whether each is ready, starting, or not
    /// ready, and why
    Status {
        /// Instance to show (defaults to all)
        name: Option<String>,
        /// Print only that instance's workspace path, for scripts
        #[arg(long)]
        path: bool,
        /// One JSON document: `{"instances": [{"name", "workspace",
        /// "status", "problems", "starting"}]}`, `status` one of `ready`,
        /// `starting`, `not ready`, `evicted`, `ws-missing`
        #[arg(long, conflicts_with = "path")]
        json: bool,
    },
    /// Checkpoint an instance, then delete its workspace and archive its
    /// binding record
    ///
    /// The checkpoint (reason `remove`) holds everything a checkpoint can,
    /// uncommitted and untracked work included, so `newgit spawn <name>
    /// --from-checkpoint <name>/<id>` brings the workspace back. What no
    /// checkpoint holds (ignored files nothing rebuilds, the stash, a nested
    /// Git repository) is named as lost. An evicted instance is not
    /// checkpointed again: the checkpoint it was evicted to is the one kept.
    /// A checkpoint that fails refuses the removal unless `--force`;
    /// `--purge` takes none. A resource whose capture fails does not stop
    /// it when its state is outside the workspace: that state is left
    /// where it is, its `[cleanup]` not run, and named under `left`. When
    /// its state is in the workspace (`ownership = "workspace"`), deleting
    /// the workspace would delete it, so the removal refuses unless
    /// `--force`. `newgit checkpoints <name>` still lists a removed
    /// instance's checkpoints.
    ///
    /// The source branch goes too when it holds nothing unique: spawn
    /// created it, nothing has it checked out, and its tip is already on
    /// another branch, a tag, or the remote. Otherwise it is kept, and
    /// removal says why.
    Remove {
        /// Instance to remove
        name: String,
        /// Also discard its checkpoints, giving up undo to reclaim what they
        /// pin; the revs come back on the next `newgit cleanup`
        #[arg(long)]
        purge: bool,
        /// Keep the source branch even when it holds nothing unique
        #[arg(long, conflicts_with = "delete_branch")]
        keep_branch: bool,
        /// Delete the source branch even when its commits are on no other
        /// branch; removal prints the tip to recover it from
        #[arg(long)]
        delete_branch: bool,
        /// Remove even when the checkpoint taken first fails, when a
        /// resource whose state is in the workspace could not be captured,
        /// or when an evicted instance's workspace path holds more than its
        /// marker (work written there after a restore failed or was cut
        /// short), deleting what no checkpoint holds; and run the `[cleanup]`
        /// of a resource whose capture failed
        #[arg(long)]
        force: bool,
        /// Print what was removed, kept, and lost as JSON
        #[arg(long)]
        json: bool,
    },
    /// Manage tracker definitions and content
    Tracker {
        #[command(subcommand)]
        command: TrackerCommand,
    },
    /// Manage resource definitions
    Resource {
        #[command(subcommand)]
        command: ResourceCommand,
    },
    /// Run a command inside an instance with exports and ports loaded
    Run(RunArgs),
    /// Print the environment `newgit run` and every resource hook get, and
    /// which declaration each variable comes from
    ///
    /// One environment, the same for every action, checkpoint, restore, and
    /// cleanup command of the instance, layered over the environment of
    /// whoever runs newgit (which is not shown). The output is valid shell.
    ///
    /// Values are printed verbatim. A credential a resource exports — a
    /// password inside a `DATABASE_URL`, a token an action captured — is
    /// printed in plain text, exactly as the hook receives it.
    Env {
        /// Instance (inferred when run inside a workspace)
        instance: Option<String>,
    },
    /// Run a resource action: newgit action <resource>.<action> [instance]
    Action {
        /// <resource>.<action>, e.g. app.start
        spec: String,
        /// Instance (inferred when run inside a workspace)
        instance: Option<String>,
        /// Print the rendered command and the directory it would run in,
        /// and run nothing. Refuses for the same reasons a real run would.
        #[arg(long)]
        dry_run: bool,
        /// Send a one-shot command's output to its log only, and print
        /// whether it worked: on failure, the command that ran and the
        /// log's last lines. For a command whose output is long, or an agent
        /// that should not read all of it.
        #[arg(long, short)]
        quiet: bool,
    },
    /// Stop every running long-running action of an instance, dependents
    /// first, and remember what was running for `newgit start`
    ///
    /// The workspace, trackers, port claims, and installs are left alone:
    /// the instance comes back on the same ports. Exits 0 when nothing was
    /// running, and 1 when anything failed to stop.
    Stop {
        /// Instance (inferred when run inside a workspace)
        instance: Option<String>,
        /// Also checkpoint the instance and delete its workspace, to free
        /// its disk; `newgit start` brings it back from that checkpoint.
        /// Caches (an ignored directory holding a `CACHEDIR.TAG`, such as
        /// Cargo's `target/`) and `disposable` output are dropped, unless
        /// `keep_caches = true` in `~/.newgit/config.toml`. Refuses,
        /// deleting nothing, when the workspace holds what would not come
        /// back: other ignored files no tracker owns and no resource
        /// rebuilds (listed), a merge or rebase in the middle, hand edits to a
        /// rendered file, an untracked repository, an initialized
        /// submodule, a linked worktree, or a process still working in it
        /// (the shell it was run from included: run it from outside)
        #[arg(long)]
        evict: bool,
        /// With `--evict`: evict even though the ignored files it lists
        /// will not come back, and list them
        #[arg(long, requires = "evict")]
        discard_ignored: bool,
        /// Print one JSON document: each resource stopped, and its status
        #[arg(long)]
        json: bool,
    },
    /// Start again what the last `newgit stop` stopped, and any `autostart`
    /// action that died on its own or never started, bringing back an
    /// evicted or deleted workspace first
    ///
    /// A resource nobody had started stays stopped. Exits 0 when there is
    /// nothing to start, and 1 when anything failed to; a failed one is
    /// tried again by the next `newgit start`.
    ///
    /// A workspace deleted by hand is made again: what still runs from the
    /// deleted directory is stopped, then the workspace comes back from the
    /// instance's latest checkpoint, or from its source branch when it has
    /// none (every resource then prepared again on the ports it holds).
    /// What was never checkpointed does not come back, and `start` says so.
    Start {
        /// Instance (inferred when run inside a workspace)
        instance: Option<String>,
        /// Print one JSON document: each resource started, and its status
        #[arg(long)]
        json: bool,
    },
    /// Record one coherent snapshot across source, trackers, and resources
    Checkpoint {
        /// Instance (inferred when run inside a workspace)
        instance: Option<String>,
        /// What this checkpoint is, shown by `newgit checkpoints`
        #[arg(short, long)]
        message: Option<String>,
        /// Prove this checkpoint's restore actually works: checkpoint,
        /// restore it, checkpoint again, and compare. Destructive and
        /// expensive — it runs a real `undo` against this instance,
        /// stopping and restarting whatever its resources run.
        #[arg(long)]
        verify: bool,
    },
    /// Restore an instance to a checkpoint (the latest unless --to is given)
    ///
    /// Waits for what it restarted to come up, as `spawn` and `start` do,
    /// and exits 1 when a restore failed or the instance is not ready.
    Undo {
        /// Instance (inferred when run inside a workspace)
        instance: Option<String>,
        /// Checkpoint id to restore, e.g. ckpt_003
        #[arg(long)]
        to: Option<String>,
        /// Restore only this resource, leaving source, trackers, and every
        /// other resource alone; repeatable
        #[arg(long = "only", value_name = "RESOURCE")]
        only: Vec<String>,
        /// Re-run recompute restores even when identity is unchanged
        #[arg(long)]
        force_recompute: bool,
    },
    /// Show one tracker's history: an instance's branch (as of its last
    /// checkpoint), or with no instance, the project root's. Arguments after
    /// `--` go to `git log`
    Log {
        tracker: String,
        /// Instance (inferred when run inside a workspace)
        instance: Option<String>,
        /// Extra `git log` arguments
        #[arg(last = true)]
        git_args: Vec<String>,
    },
    /// List an instance's checkpoints
    Checkpoints {
        /// Instance (inferred when run inside a workspace)
        instance: Option<String>,
    },
    /// Write an instance out as an ordinary Git repository, or push the
    /// project to an export target (`--remote`)
    Export(ExportArgs),
    /// Garbage-collect across everything: stale workspaces, dead process
    /// state, unreferenced tracker snapshots, and the checkpoints eviction
    /// leaves behind
    ///
    /// Of each instance's history it collects an `evict` checkpoint a
    /// restore brought back, once a later eviction supersedes it; the
    /// checkpoints a restore of an evicted workspace took on its way once
    /// that restore succeeded; and a `remove` checkpoint a retried removal
    /// superseded. Never one a live or archived record names (an evicted
    /// instance's, a removed one's), and never `explicit` or `push`:
    /// `newgit checkpoint` keeps a state for good. It deletes their records
    /// and refs only; the store's own `git gc` frees the objects later
    Cleanup {
        /// Report what would be removed without touching anything
        #[arg(long)]
        dry_run: bool,
        /// Also discard the checkpoints of instances that are already
        /// archived, releasing the snapshot revs they pin
        #[arg(long)]
        purge_archived: bool,
        /// Delete only this saved copy, which a restore that was cut short
        /// or failed kept of what was at a workspace path
        /// (`.<name>.interrupted-restore`, `.<name>.restore-failed`), and
        /// nothing else. No checkpoint holds it: look through it first.
        /// newgit never deletes one otherwise
        #[arg(long, value_name = "PATH", conflicts_with_all = ["dry_run", "purge_archived"])]
        discard_saved: Option<Utf8PathBuf>,
    },
    /// Resolve every `[[render]]` and report the result
    Render {
        /// Check every `find` against the working tree instead of spawning:
        /// no instance, no commit required. Non-zero exit, naming the file
        /// and the string, on any `find` that does not match its declared
        /// count — the adoption dry run and a CI drift detector in one.
        #[arg(long)]
        check: bool,
    },
    /// Show the ports every instance claims, or check who holds them
    Ports {
        /// Judge every claimed port by the process listening on it (`lsof`):
        /// ok when that is the claiming instance's own process, or nothing
        /// listens and its process is not running. FAIL, naming the holder's
        /// pid, directory and instance, when it is anybody else's. A port an
        /// instance's process listens on that nothing claims is a warning;
        /// other listeners on the machine are not judged. Exits 1 on any FAIL
        #[arg(long)]
        check: bool,
        /// One JSON document on stdout; the exit code is the same
        #[arg(long)]
        json: bool,
    },
    /// Print the definition format reference: every key in a tracker or
    /// resource definition, and the template variables each hook may use
    Reference {
        /// Section to print, e.g. `agents`, `tracker`, `resource`, `render`,
        /// `export`. Omit for a table of contents; `all` for the whole document.
        section: Option<String>,
    },
    /// Receiving side of a `git push` from a workspace, run by Git as that
    /// workspace's `remote.origin.receivepack`, never by hand: brings the
    /// outbox up to date with the real remote, then hands over to `git
    /// receive-pack`
    #[command(hide = true)]
    PushReceivePack {
        /// The store the workspace belongs to
        #[arg(long)]
        store: Utf8PathBuf,
        /// The instance whose workspace is pushing
        instance: String,
        /// The repository Git asked to receive into (the outbox)
        repository: Utf8PathBuf,
        /// The push went to this export target's remote, not `origin`
        #[arg(long)]
        export_target: Option<String>,
    },
    /// Log in to a newgit remote with your GitHub account
    Login {
        /// The remote (default: this project's, else https://newgit.dev)
        #[arg(long)]
        url: Option<String>,
    },
    /// Log out of a newgit remote and revoke the saved token
    Logout {
        /// The remote (default: this project's, else https://newgit.dev)
        #[arg(long)]
        url: Option<String>,
    },
    /// Show who you are logged in as
    Whoami {
        /// The remote (default: this project's, else https://newgit.dev)
        #[arg(long)]
        url: Option<String>,
        /// Print it as JSON
        #[arg(long)]
        json: bool,
    },
    /// Merge an instance's committed work into a branch, tracker by tracker:
    /// every tracker moves together, or none does
    Merge {
        /// Instance (inferred when run inside a workspace)
        instance: Option<String>,
        /// The branch to merge into
        #[arg(long, default_value = "main")]
        into: String,
    },
    /// Pull requests: propose an instance's pushed work for a branch, and
    /// spawn one to review it, environment and all
    Pr {
        #[command(subcommand)]
        command: pr_cmd::PrCommand,
    },
    /// Bring mounted trackers up to date: move each pin to its `follow` ref,
    /// after taking what is new on its rooted export target; or bring back
    /// what was merged on an export target (--remote)
    ///
    /// `newgit pull` updates every tracker in Git mounted here, at any depth;
    /// `newgit pull t3code ui-kit` only those. A tracker exported to a
    /// target rooted at it (`export = "github.com/acme/t3code"`) first takes
    /// the commits that are new there, as `--remote` would: one more fetch
    /// per such tracker. Then each pin moves to that, or to its `follow` ref
    /// (default `main`), in one commit: `Update trackers: t3code (14
    /// commits), ui-kit (2 commits)`. A tracker mounted inside another is pinned in that tracker's
    /// commits, so its pull is a commit there too, whose pin moves in turn,
    /// up to root.
    ///
    /// It lands on this instance's branch (the project root's own instance
    /// branch outside one); no tracker's `main` moves until `newgit merge`.
    /// Each of these is skipped and named, and the rest still move: a pin
    /// holding commits its ref does not, a tracker the remote won't let you
    /// read (it fails when it can read none), an export target that can't
    /// be reached or conflicts, and a tracker mounted in one this instance
    /// doesn't bind. Naming a tracker that is skipped exits non-zero.
    /// Trackers outside Git have no pins and are left alone (`newgit
    /// tracker pull`)
    ///
    /// A tracker that declares an `upstream` (the outside project it forks,
    /// `upstream = "github.com/pingdotgg/t3code"`) then merges that branch
    /// too, on top of what its targets brought. When that conflicts it is
    /// passed over and named, and `newgit pull <tracker> --upstream` merges
    /// it alone: cleanly, the same one commit; with conflicts, left in the
    /// workspace as `git merge` leaves one, Git's markers under the mount,
    /// for `git commit` (or `git merge --abort`)
    ///
    /// With --remote <target>, bring the commits on an export target's branch
    /// (a pull request merged there) back instead: into the tracker a rooted
    /// target is rooted at, and its `main`, then its pin in the project root;
    /// otherwise into the project root as work. `newgit merge main` publishes
    /// either
    ///
    /// With --remote <target> --force, follow a force-push there instead of
    /// merging with it: the tracker's line is reset to the target's (as `git
    /// fetch` then `git reset --hard <remote>/<branch>` would), dropping the
    /// commits only the old line had. It lists them, and every instance that
    /// still holds them, and this machine then refuses to carry them onward
    /// (a merge, a send to the remote, a push to a target that lacks them).
    /// --dry-run says all of that and moves nothing
    Pull {
        /// The mounted trackers in Git to bring up to date (every one when
        /// left out)
        trackers: Vec<String>,
        /// The instance to pull in (default: the one whose workspace this
        /// runs in; the project root otherwise)
        #[arg(long, conflicts_with = "remote")]
        instance: Option<String>,
        /// The export target to pull from (declared by a tracker's `export`)
        #[arg(long, value_name = "TARGET", conflicts_with = "trackers")]
        remote: Option<String>,
        /// With --remote: reset the tracker's line to the target's instead of
        /// merging (follow a force-push), dropping what only the old line had
        #[arg(long, requires = "remote")]
        force: bool,
        /// With --remote --force: say what it would drop, and move nothing
        #[arg(long, requires = "force")]
        dry_run: bool,
        /// Merge the one named tracker's `upstream` (the outside project it
        /// forks) alone. A conflict is left in the workspace, as `git merge`
        /// leaves one: resolve it, then `git commit`
        #[arg(long, conflicts_with = "remote")]
        upstream: bool,
    },
    /// Clone a project from a newgit remote: its default branch composed from
    /// the trackers in Git you may read, set up for newgit
    Clone {
        /// The project, `<owner>/<name>`
        project: String,
        /// Where to put it (default: the project's name)
        dir: Option<Utf8PathBuf>,
        /// The remote (default: https://newgit.dev)
        #[arg(long)]
        url: Option<String>,
        /// Fetch every tracker's whole history now, for someone who knows
        /// they will work in a child. By default a mounted tracker comes as
        /// the commits root pins, and its history the first time something
        /// needs it
        #[arg(long)]
        full: bool,
    },
    /// The Git endpoint's composer, run inside its container: reads a plan
    /// (JSON) on stdin, prints the bare repository it composed
    #[command(hide = true)]
    EndpointCompose,
    /// The Git endpoint's check before a merge, run inside its container:
    /// reads a plan (JSON) on stdin, prints how each pin moves
    #[command(hide = true)]
    EndpointAncestry,
    /// The Git endpoint's check before a branch's index is written, run
    /// inside its container: is the index what root's commit pins?
    #[command(hide = true)]
    EndpointIndex,
    /// The Git endpoint's copy of a tracker into an instance's fork, run
    /// inside its container: fetches every branch, pushes them in steps
    #[command(hide = true)]
    EndpointCopy,
    /// The Git endpoint's pull from a mirror a GitHub webhook said moved, run
    /// inside its container: brings the commit in and lands it on `main`
    #[command(hide = true)]
    EndpointPull,
    /// Run a newgit remote: Git repositories on this machine's disk, project
    /// state in SQLite, the same API newgit.dev answers
    Serve(ServeArgs),
    /// Link this project to a newgit remote
    Remote {
        #[command(subcommand)]
        command: remote_cmd::RemoteCommand,
    },
    /// Manage who can use this project on its remote
    Members {
        #[command(subcommand)]
        command: remote_cmd::MembersCommand,
    },
    /// Clone the build caches an instance's workspace lacks from the
    /// project's other workspaces, never run by hand: `spawn` and `start`
    /// leave it running in the background
    #[command(hide = true)]
    SeedCaches {
        /// The project's root, which the store is found from
        project: Utf8PathBuf,
        /// The instance whose workspace is seeded
        instance: String,
    },
    /// Git credential helper for the newgit remote, never run by hand: Git
    /// calls `newgit credential get` and reads a short-lived repo password
    #[command(hide = true)]
    Credential {
        /// get, store, or erase (only get does anything)
        operation: String,
    },
    /// Give Claude Code's worktrees (`claude --worktree`, subagents,
    /// background sessions) newgit instances instead of bare Git worktrees
    ClaudeCode {
        #[command(subcommand)]
        command: claude_code::ClaudeCodeCommand,
    },
    /// The outbox's `pre-receive` hook, never run by hand: reads the ref
    /// updates on stdin, checkpoints the instance, and forwards the push to
    /// the store's `origin`
    #[command(hide = true)]
    PushPreReceive {
        /// The instance whose workspace is pushing
        instance: String,
    },
}

#[derive(Debug, Subcommand)]
enum TrackerCommand {
    /// Mount a tracker in Git that lives in another project on the remote
    ///
    /// One commit on the project root mounts it at --mount, and `newgit merge
    /// main` publishes it. Its history, repo, and policy stay its home's; this
    /// project pins its own commit of it. Needs a linked project and read
    /// access to the home.
    Link {
        /// What this project calls it
        name: String,
        /// Its home: `<owner>/<project>` for a project's root, or `<owner>/<project>/<path>`
        home: String,
        /// Where it is mounted here: an empty directory its files appear under
        #[arg(long)]
        mount: Utf8PathBuf,
    },
    /// Create a tracker: outside Git (captured, never committed) unless --git.
    /// With --from <tracker>, a fork: its history starts at that tracker's `main`
    Create {
        /// Its name. A tracker in Git carved inside another one's mount is
        /// that tracker's child (`t3code/repos`), placed by --path
        name: String,
        /// Who may read this tracker's content: `public`, `project-devs`,
        /// `user` (each user their own copy), or `user:<login>`. Default
        /// `project-devs`; for a fork, its upstream's, and never wider
        #[arg(long)]
        audience: Option<String>,
        /// Where synced state lives: `local`, or `remote` (needs a `[remote]`
        /// in .newgit/config.toml). Default `local`; for a fork, its
        /// upstream's
        #[arg(long)]
        storage: Option<String>,
        /// The role it fills: trackers sharing one are alternatives, and an
        /// instance binds one of them. A fork fills its upstream's; name it
        /// when the upstream has none yet, and both fill it
        #[arg(long, conflicts_with = "git")]
        role: Option<String>,
        /// A tracker in Git: committed content with its own history, carved out
        /// of whichever tracker owns its paths now (usually root), or with
        /// --from, brought in from another repository
        #[arg(long)]
        git: bool,
        /// With --git: the one directory to carve out and mount the new tracker
        /// at. Paths of a tracker outside Git are added with `tracker track`
        #[arg(long = "path", value_name = "PATH", group = "place")]
        path: Vec<Utf8PathBuf>,
        /// Where an imported tracker is mounted (with --git --from): an empty
        /// directory its files appear under
        #[arg(long, value_name = "DIR", requires = "from", group = "place")]
        mount: Option<Utf8PathBuf>,
        /// What its history starts at. Without --git, another tracker outside
        /// Git: a fork, claiming the same paths and filling the same role, so
        /// the two can merge; nothing is copied. With --git, another
        /// repository (a URL, or a path relative to here), imported unchanged
        /// as this tracker's `main`
        #[arg(long, value_name = "TRACKER|REPOSITORY")]
        from: Option<String>,
        /// The branch of --from to import (default: its HEAD)
        #[arg(long, value_name = "BRANCH", requires = "from", requires = "git")]
        from_branch: Option<String>,
    },
    /// Add workspace paths to a tracker outside Git
    Track {
        tracker: String,
        paths: Vec<Utf8PathBuf>,
    },
    /// Delete a tracker definition
    Remove { name: String },
    /// List defined trackers, as a tree by ownership, with what this
    /// instance binds
    List {
        /// Print every tracker as JSON, with what a new instance binds by
        /// default and what this instance binds — for tools that offer the
        /// choice `spawn --use`/`--drop` make
        #[arg(long)]
        json: bool,
    },
    /// Snapshot a tracker's content from an instance workspace
    Capture {
        tracker: String,
        /// Instance (inferred when run inside a workspace)
        instance: Option<String>,
        /// Seed the tracker from the store repo's working tree instead, and
        /// make that its `main` — how you carry existing files into a new
        /// tracker
        #[arg(long, conflicts_with = "instance")]
        from_store: bool,
    },
    /// Promote this instance's tracker revision to the tracker's `main`
    Merge {
        tracker: String,
        /// Instance (inferred when run inside a workspace)
        instance: Option<String>,
    },
    /// Check out captured tracker content into an instance workspace
    Checkout {
        tracker: String,
        /// Instance (inferred when run inside a workspace)
        instance: Option<String>,
        /// Content rev to check out (defaults to the instance's bound rev)
        #[arg(long)]
        rev: Option<String>,
    },
    /// Pull the tracker's `main` into an existing tracker binding
    Pull {
        tracker: String,
        /// Instance (inferred when run inside a workspace)
        instance: Option<String>,
        /// Take mine, on top of theirs: capture this instance's files first,
        /// pull `main`, then put your version back over it and capture that,
        /// so `newgit tracker merge` publishes it. Every file this instance
        /// has REPLACES `main`'s, and a file you deleted since the rev you
        /// started from is deleted again; files only `main` added stay.
        /// When your version and `main` share no rev, a file you deleted
        /// comes back from `main` (the output says so). There is no content
        /// merge
        #[arg(long)]
        keep_mine: bool,
    },
    /// Release workspace paths this machine has held encrypted content at,
    /// so whatever tracker claims them now may store them unencrypted (a
    /// `public` tracker, or a tracker in Git). Until then newgit refuses to
    /// capture or send them unencrypted: definitions arrive from elsewhere
    /// (`access`, `newgit merge main`, `pull`). A confirmation, not a
    /// boundary: anything that can run commands here can run this
    AllowPlaintext {
        /// Workspace-relative paths, as the refusal names them. A directory
        /// releases every held file under it; case does not matter
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Bind a tracker in an instance again: its files come back (a tracker
    /// in Git's history never left), with any work a drop stashed
    Use {
        tracker: String,
        /// Instance (inferred when run inside a workspace)
        instance: Option<String>,
    },
    /// Stop binding a tracker in an instance: its files leave the working
    /// tree and its work leaves the instance's scope. Refused while it has
    /// uncommitted changes, unless told what to do with them
    Drop {
        tracker: String,
        /// Instance (inferred when run inside a workspace)
        instance: Option<String>,
        /// Stash its uncommitted work; `newgit tracker use` brings it back
        #[arg(long, conflicts_with = "discard")]
        stash: bool,
        /// Throw its uncommitted work away, after a checkpoint (`newgit undo`
        /// gets it back)
        #[arg(long)]
        discard: bool,
    },
}

#[derive(Debug, Args)]
struct InitArgs {
    /// Project name (defaults to the repository directory name)
    #[arg(long)]
    name: Option<String>,
}

#[derive(Debug, Args)]
struct SpawnArgs {
    /// Instance name, and the source branch it works on: an existing
    /// branch as it is, or a new one from --from
    name: String,
    /// Base revision when creating a new source branch (defaults to HEAD)
    #[arg(long, conflicts_with = "from_checkpoint")]
    from: Option<String>,
    /// Spawn a checkpoint, `<instance>/<checkpoint>` (the id `newgit
    /// checkpoints` shows where it was made): source, trackers, and resource
    /// state. One on this machine is used as it is; any other comes from the
    /// project's remote, with the trackers you may read and your own per-user
    /// tracker content
    #[arg(long, value_name = "INSTANCE/CHECKPOINT")]
    from_checkpoint: Option<String>,
    /// Bind this tracker (repeatable): over its role's default, or one that
    /// is only bound when asked for
    #[arg(
        long = "use",
        value_name = "TRACKER",
        conflicts_with = "from_checkpoint"
    )]
    uses: Vec<String>,
    /// Do not bind this tracker (repeatable)
    #[arg(
        long = "drop",
        value_name = "TRACKER",
        conflicts_with = "from_checkpoint"
    )]
    drops: Vec<String>,
    /// On the remote, only you see this instance — its checkpoints and its
    /// forks of the trackers in Git — until `newgit merge` publishes its work:
    /// an embargo, for a fix the rest of the project must not see yet
    #[arg(long, conflicts_with = "from_checkpoint")]
    private: bool,
    /// Print what happened as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum ResourceCommand {
    /// Create a resource definition from a starter template
    Add {
        name: String,
        /// The starter template (`newgit resource templates` lists them)
        #[arg(long)]
        template: String,
    },
    /// Delete a resource definition
    Remove {
        name: String,
        /// Drop the binding from any live instance and release its ports,
        /// instead of refusing while one exists
        #[arg(long)]
        force: bool,
    },
    /// List defined resources
    List,
    /// Check that every program a definition's commands start is on this
    /// machine, with no instance and nothing run
    ///
    /// Reads every action, `[identity] key_command`, `[checkpoint]`,
    /// `[restore]`, `[cleanup]`, and `[ready]` command as shell, and looks
    /// up each program it would run: on `PATH`, or (a path with a `/`) from
    /// the directory the command's `workdir` and any `cd` put it in. Each is
    /// `ok`, `FAIL`, or `skip` with why: a word a template or variable
    /// decides, a `cd` newgit cannot follow, or a program the command checks
    /// for itself (`command -v`). Exits 1 when any fails; a skip is not a
    /// failure.
    Check {
        /// One JSON document: `{"programs": [{"resource", "hook", "program",
        /// "status", "found", "reason"}]}`; `status` is `ok`, `fail`, or
        /// `skip`
        #[arg(long)]
        json: bool,
    },
    /// Bind a resource again in an instance, as spawn bound it: ports,
    /// exports, render, `prepare`, then its `autostart` action
    ///
    /// The retry for a resource that failed to render or to resolve an
    /// export, once the file or the definition is fixed, and how a live
    /// instance takes up an edited definition: ports it holds that are
    /// still declared stay, only new ones are allocated. For a resource
    /// whose definition is gone, it releases the binding instead (its
    /// `[cleanup]` cannot run). Refused while its process is running. Waits
    /// as `start` does for what it started, then exits 1 when the instance
    /// it leaves is not ready, saying why.
    Rebind {
        name: String,
        /// Instance (inferred when run inside a workspace)
        instance: Option<String>,
    },
    /// List available resource starter templates
    Templates {
        /// Print one template's TOML in full, instead of instantiating it
        #[arg(long, value_name = "NAME")]
        show: Option<String>,
    },
}

#[derive(Debug, Args)]
#[command(group(clap::ArgGroup::new("destination").required(true).args(["to", "remote"])))]
struct ExportArgs {
    /// Instance (inferred when run inside a workspace)
    instance: Option<String>,
    /// Destination directory; must be empty or nonexistent
    #[arg(long, value_name = "DIR")]
    to: Option<Utf8PathBuf>,
    /// Push the trackers' `main`s, history and all, to target NAME, which a
    /// tracker's `export` declares (a GitHub mirror, say). A target is named
    /// after its repository (`widget` for github.com/acme/widget) unless its
    /// `export` gives a `name`. With an instance: push that instance's
    /// branch there again, as last pushed, which its `git push` already does
    #[arg(long, value_name = "NAME", conflicts_with_all = ["includes", "excludes"])]
    remote: Option<String>,
    /// Include this path regardless of tracker audience; repeatable
    #[arg(long = "include", value_name = "PATH")]
    includes: Vec<Utf8PathBuf>,
    /// Leave this path out whatever its origin; repeatable, and wins over --include
    #[arg(long = "exclude", value_name = "PATH")]
    excludes: Vec<Utf8PathBuf>,
    /// With --remote: replace the target branch even when the export does not
    /// descend from it, rather than bringing in what the target has first.
    /// With an instance too: replace that instance's branch there, whatever
    /// it holds
    #[arg(long, requires = "remote")]
    force: bool,
    /// With --remote: compose and check, but push nothing
    #[arg(long, requires = "remote")]
    dry_run: bool,
    /// With --force: replace the branch even when that puts back commits a
    /// rewrite there removed since this machine last exported to it (a
    /// force-push, perhaps to purge a secret). Without it, --force refuses,
    /// saying how many it would put back
    #[arg(long, requires = "force")]
    republish: bool,
}

#[derive(Debug, Args)]
struct RunArgs {
    /// Instance (inferred when run inside a workspace)
    name: Option<String>,
    /// Command to run, after `--`
    #[arg(last = true)]
    command: Vec<String>,
}

/// `id`'s path from tracker `here`, as `ls` would name it: `.` for `here`
/// itself.
fn relative_to(here: &str, id: &str) -> String {
    if id == here {
        return if here == ROOT_TRACKER { id } else { "." }.to_owned();
    }
    let path = tracker_path(id);
    if here == ROOT_TRACKER {
        return path;
    }
    let above = format!("{}/", tracker_path(here));
    path.strip_prefix(&above).unwrap_or(&path).to_owned()
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    // One maintenance pass per repo, at the end, in place of Git's after
    // every fetch: a push fetched into the project repo eight times and ran
    // it eight times (#325). Not for what runs for long, whose end may be
    // hours away.
    let defers = !matches!(
        cli.command,
        Command::Serve(_)
            | Command::Run(_)
            | Command::Start { .. }
            | Command::Stop { .. }
            | Command::SeedCaches { .. }
    );
    // And its reads: one `cat-file` per repository, and a read repeated
    // with nothing written since answered as before
    // (`newgit_core::git::reads`). Not for what runs for long either: what
    // it reads must be read then. Nor for the `endpoint-*` steps, which
    // `newgit serve` runs in stores other requests write at the same time.
    let answers = defers
        && !matches!(
            cli.command,
            Command::EndpointCompose
                | Command::EndpointAncestry
                | Command::EndpointIndex
                | Command::EndpointCopy
                | Command::EndpointPull
        );
    if defers {
        newgit_core::git::defer_auto_maintenance();
    }
    if answers {
        newgit_core::git::reads::answer_reads();
    }
    let result = dispatch(cli.command);
    if defers {
        newgit_core::git::run_deferred_maintenance();
    }
    result
}

fn dispatch(command: Command) -> Result<()> {
    match command {
        Command::Init(args) => init(args),
        Command::Spawn(args) => spawn(args),
        Command::Status { name, path, json } => status(name.as_deref(), path, json),
        Command::Remove {
            name,
            purge,
            keep_branch,
            delete_branch,
            force,
            json,
        } => {
            let source_branch = if keep_branch {
                SourceBranchPolicy::Keep
            } else if delete_branch {
                SourceBranchPolicy::Delete
            } else {
                SourceBranchPolicy::Auto
            };
            remove(&name, purge, source_branch, force, json)
        }
        Command::Tracker { command } => tracker(command),
        Command::Resource { command } => resource(command),
        Command::Run(args) => run(args),
        Command::Env { instance } => env_command(instance),
        Command::Action {
            spec,
            instance,
            dry_run: false,
            quiet,
        } => action(&spec, instance, quiet),
        Command::Action {
            spec,
            instance,
            dry_run: true,
            ..
        } => action_dry_run(&spec, instance),
        Command::Stop {
            instance,
            evict,
            discard_ignored,
            json,
        } => stop_start(
            instance,
            json,
            if evict {
                StopStart::Evict { discard_ignored }
            } else {
                StopStart::Stop
            },
        ),
        Command::Start { instance, json } => stop_start(instance, json, StopStart::Start),
        Command::Checkpoint {
            instance,
            message,
            verify,
        } => {
            if verify {
                checkpoint_verify(instance, message.as_deref())
            } else {
                checkpoint(instance, message.as_deref())
            }
        }
        Command::Undo {
            instance,
            to,
            only,
            force_recompute,
        } => undo(
            instance,
            UndoOptions {
                to,
                only,
                force_recompute,
            },
        ),
        Command::Log {
            tracker,
            instance,
            git_args,
        } => tracker_log(&tracker_id(&tracker)?, instance, &git_args),
        Command::Checkpoints { instance } => checkpoints(instance),
        Command::Export(args) => export(args),
        Command::Cleanup {
            discard_saved: Some(path),
            ..
        } => {
            let deleted = manager_here()?.discard_saved_copy(&path)?;
            println!("Deleted saved copy {deleted}");
            Ok(())
        }
        Command::Cleanup {
            dry_run,
            purge_archived,
            discard_saved: None,
        } => cleanup(dry_run, purge_archived),
        Command::Render { check } => render_command(check),
        Command::Ports { check, json } => ports_command(check, json),
        Command::Reference { section } => reference(section.as_deref()),
        Command::PushReceivePack {
            store,
            instance,
            repository: _,
            export_target: Some(target),
        } => refuse_export_push(&store, &instance, &target),
        Command::PushReceivePack {
            store,
            instance,
            repository,
            export_target: None,
        } => push_receive_pack(&store, &instance, &repository),
        Command::PushPreReceive { instance } => push_pre_receive(&instance),
        Command::Login { url } => remote_cmd::login(url),
        Command::Logout { url } => remote_cmd::logout(url),
        Command::Whoami { url, json } => remote_cmd::whoami(url, json),
        Command::Remote { command } => remote_cmd::remote_command(command),
        Command::Clone {
            project,
            dir,
            url,
            full,
        } => remote_cmd::clone(&project, dir, url, full),
        Command::Merge { instance, into } => merge(instance, &into),
        Command::Pr { command } => pr_cmd::pr_command(command),
        Command::Pull {
            remote: Some(target),
            force: true,
            dry_run,
            ..
        } => reset_to_remote(&target, dry_run),
        Command::Pull {
            remote: Some(target),
            ..
        } => pull_remote(&target),
        Command::Pull {
            trackers,
            instance,
            upstream: true,
            ..
        } => pull_upstream(instance, &trackers),
        Command::Pull {
            trackers, instance, ..
        } => pull(instance, &trackers),
        Command::EndpointCompose => {
            let plan: newgit_core::endpoint::Plan = serde_json::from_reader(std::io::stdin())
                .context("the plan on stdin is not JSON newgit can read")?;
            println!("{}", newgit_core::endpoint::compose_view(&plan)?);
            Ok(())
        }
        Command::EndpointAncestry => {
            let plan: newgit_core::endpoint::AncestryPlan =
                serde_json::from_reader(std::io::stdin())
                    .context("the plan on stdin is not JSON newgit can read")?;
            let answers = newgit_core::endpoint::check_ancestry(&plan)?;
            println!("{}", serde_json::to_string(&answers)?);
            Ok(())
        }
        Command::EndpointIndex => {
            let plan: newgit_core::endpoint::IndexPlan = serde_json::from_reader(std::io::stdin())
                .context("the plan on stdin is not JSON newgit can read")?;
            println!(
                "{}",
                serde_json::to_string(&newgit_core::endpoint::check_index(&plan)?)?
            );
            Ok(())
        }
        Command::EndpointCopy => {
            let plan: newgit_core::endpoint::CopyPlan =
                serde_json::from_reader(std::io::stdin())
                    .context("the plan on stdin is not JSON newgit can read")?;
            println!(
                "{}",
                serde_json::to_string(&newgit_core::endpoint::copy_repo(&plan)?)?
            );
            Ok(())
        }
        Command::Serve(args) => serve(args),
        Command::EndpointPull => {
            let plan: newgit_core::endpoint::PullPlan =
                serde_json::from_reader(std::io::stdin())
                    .context("the plan on stdin is not JSON newgit can read")?;
            println!(
                "{}",
                serde_json::to_string(&newgit_core::endpoint::pull_mirror(&plan)?)?
            );
            Ok(())
        }
        Command::Members { command } => remote_cmd::members(command),
        Command::Credential { operation } => remote_cmd::credential(&operation),
        Command::ClaudeCode { command } => claude_code::run(command),
        Command::SeedCaches { project, instance } => seed_caches(&project, &instance),
    }
}

/// Fill the build caches `instance`'s workspace lacks, in a process of its
/// own (`newgit seed-caches`), so `spawn` and `start` return before the
/// clone is made. What it does goes to the instance's `caches.log`.
fn seed_caches_later(manager: &BranchManager, branch: &BranchInstance) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let log = manager.seed_caches_log(branch);
    if let Some(parent) = log.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let output = || {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .map_or_else(|_| std::process::Stdio::null(), std::process::Stdio::from)
    };
    use std::os::unix::process::CommandExt as _;
    // Its own process group, so the terminal's ^C to this command does
    // not reach it, and `/` as its directory, so it never sits in a
    // workspace an eviction would wait on.
    let _ = std::process::Command::new(exe)
        .arg("seed-caches")
        .arg(manager.store().paths().project_root.as_str())
        .arg(&branch.slug)
        .current_dir("/")
        .stdin(std::process::Stdio::null())
        .stdout(output())
        .stderr(output())
        .process_group(0)
        .spawn();
}

fn seed_caches(project: &Utf8Path, instance: &str) -> Result<()> {
    let manager = BranchManager::open(MetadataStore::discover(project)?.store)?;
    for line in manager.seed_caches(instance)? {
        println!("{line}");
    }
    Ok(())
}

/// The definition format, shipped inside the binary. An installed crate has
/// no repository next to it, so the reference has to travel with the thing
/// that reads the definitions — otherwise the only ground truth on disk is
/// the source.
const DEFINITION_REFERENCE: &str = include_str!("../reference/definitions.md");

/// Printed wherever newgit hands someone a definition to hand-edit. That is
/// the moment the space of legal values matters, and the generated comments
/// are examples, not a spec.
const REFERENCE_POINTER: &str =
    "Definition format (every key, and which template variables each hook sees): newgit reference";

/// Newly written definitions live under the project root; printing that
/// absolute prefix on every line just repeats what the user already knows
/// from their shell. Relative to root reads as "a file in your project",
/// which is the point when the file in question is one the user didn't ask
/// for by name.
fn display_path(root: &Utf8Path, path: &Utf8Path) -> String {
    path.strip_prefix(root)
        .map(|relative| relative.to_string())
        .unwrap_or_else(|_| path.to_string())
}

/// One addressable chunk of the reference: a `##` section or one of its
/// `###` subsections, with the line range it covers.
struct ReferenceSection {
    level: usize,
    /// Heading text with Markdown backticks stripped, for display.
    title: String,
    /// What you type to ask for it.
    slug: String,
    start: usize,
    end: usize,
}

/// Split the reference on its own headings.
///
/// Derived rather than listed: a section added to `definitions.md` becomes
/// addressable without touching this file, so the two cannot drift. That is
/// the whole reason the reference is one Markdown document and not a set of
/// string constants.
fn reference_sections() -> Vec<ReferenceSection> {
    let lines: Vec<&str> = DEFINITION_REFERENCE.lines().collect();
    let mut headings: Vec<(usize, usize, String)> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let level = match line {
            _ if line.starts_with("### ") => 3,
            _ if line.starts_with("## ") => 2,
            _ => continue,
        };
        headings.push((index, level, line[level + 1..].trim().replace('`', "")));
    }

    headings
        .iter()
        .enumerate()
        .map(|(position, (start, level, title))| {
            // A section runs until the next heading at the same depth or
            // shallower, so asking for `resource` gets its subsections too.
            let end = headings[position + 1..]
                .iter()
                .find(|(_, other, _)| other <= level)
                .map_or(lines.len(), |(line, _, _)| *line);
            ReferenceSection {
                level: *level,
                title: title.clone(),
                slug: reference_slug(title),
                start: *start,
                end,
            }
        })
        .collect()
}

/// The name a heading answers to. `[ports.<name>]` is `ports`;
/// `Installs: use a content-addressed store` is `installs`.
fn reference_slug(title: &str) -> String {
    let head = title
        .split(" — ")
        .next()
        .unwrap_or(title)
        .split(':')
        .next()
        .unwrap_or(title);
    let bare = head.trim().trim_matches(['[', ']']);
    let bare = bare.split(['.', '<']).next().unwrap_or(bare);
    branch_slug(bare)
}

fn reference(section: Option<&str>) -> Result<()> {
    let sections = reference_sections();
    let Some(wanted) = section else {
        return print_reference_contents(&sections);
    };
    if wanted == "all" {
        print!("{DEFINITION_REFERENCE}");
        return Ok(());
    }

    let asked = branch_slug(wanted);
    // Exact, then singular/plural, then an unambiguous prefix — `newgit
    // reference trackers` and `newgit reference track` should both work
    // rather than teach someone the exact spelling.
    let singular = asked.strip_suffix('s').unwrap_or(&asked);
    let exact = sections
        .iter()
        .find(|entry| entry.slug == asked || entry.slug == singular);

    let prefixed: Vec<&ReferenceSection> = sections
        .iter()
        .filter(|entry| !singular.is_empty() && entry.slug.starts_with(singular))
        .collect();

    let matched = match exact {
        Some(entry) => entry,
        None => {
            match prefixed.as_slice() {
                [only] => only,
                // Ambiguity gets its own message: listing every section here
                // would bury the two that actually matched.
                [_, ..] => bail!(
                    "`{wanted}` matches {} reference sections: {}. Be more specific.",
                    prefixed.len(),
                    prefixed
                        .iter()
                        .map(|entry| entry.slug.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                [] => {
                    let names: Vec<&str> =
                        sections.iter().map(|entry| entry.slug.as_str()).collect();
                    bail!(
                        "no reference section `{wanted}`. Available: {}, all.\nRun `newgit \
                         reference` for the contents.",
                        names.join(", ")
                    );
                }
            }
        }
    };

    let body: Vec<&str> = DEFINITION_REFERENCE.lines().collect();
    // Trim the `---` rules that separate top-level sections: they are
    // document furniture, and a single section printed alone does not need
    // to end in one.
    let mut slice = &body[matched.start..matched.end];
    while slice
        .last()
        .is_some_and(|line| line.trim().is_empty() || line.trim() == "---")
    {
        slice = &slice[..slice.len() - 1];
    }
    for line in slice {
        println!("{line}");
    }
    Ok(())
}

fn print_reference_contents(sections: &[ReferenceSection]) -> Result<()> {
    // The preamble states what the document is; repeating it here would be
    // the only thing a reader sees twice.
    let intro: Vec<&str> = DEFINITION_REFERENCE
        .lines()
        .take_while(|line| !line.starts_with("## "))
        .collect();
    for line in intro.iter().take_while(|line| !line.starts_with("```")) {
        println!("{line}");
    }

    println!("Sections — `newgit reference <name>`, or `all` for the whole document:\n");
    let width = sections
        .iter()
        .map(|entry| entry.slug.len() + if entry.level == 3 { 2 } else { 0 })
        .max()
        .unwrap_or(0);
    for entry in sections {
        let indent = if entry.level == 3 { "  " } else { "" };
        let pad = width - entry.slug.len() - indent.len();
        println!(
            "  {indent}{}{:pad$}  {}",
            entry.slug,
            "",
            entry.title,
            pad = pad
        );
    }
    Ok(())
}

fn init(args: InitArgs) -> Result<()> {
    let cwd = current_dir()?;
    let Some((repo_root, source)) = find_repo_root(&cwd) else {
        bail!(
            "not inside a Git or jj repository; run `git init` (or `jj git init --colocate`) first"
        );
    };

    let project_name = args
        .name
        .or_else(|| repo_root.file_name().map(ToOwned::to_owned))
        .unwrap_or_else(|| "newgit-project".to_owned());
    if repo_root.join(".newgit/local/instance.toml").is_file() {
        bail!("this is a newgit workspace; run `newgit init` in the project's store");
    }
    if repo_root.join(".newgit/config.toml").is_file() {
        let named = MetadataStore::at(&repo_root).load_config()?;
        if let Some(section) = &named.remote
            && let Some(key) = named
                .remote_project()
                .filter(|key| newgit_core::config::is_project_key(key))
        {
            return remote_cmd::init_named_project(&repo_root, &section.url, key);
        }
        let (_, done) = MetadataStore::adopt_in_place(&repo_root)?;
        if done.is_empty() {
            println!("newgit is already set up here: nothing to do");
        } else {
            println!("Adopted the existing .newgit/ at {repo_root}");
            for line in &done {
                println!("  {line}");
            }
            if done.iter().any(|line| line.starts_with("wrote ")) {
                println!("  commit .newgit/trackers/: the remote reads audiences from it");
            }
        }
        return Ok(());
    }
    let store = MetadataStore::init(&repo_root, &project_name, source)?;
    let config = store.load_config()?;

    println!(
        "Initialized newgit metadata at {}",
        store.paths().metadata_root
    );
    println!("  project:    {project_name}");
    println!("  source:     {}", source_label(&config));
    println!("  workspaces: {}/", config.workspace_root(&repo_root));
    println!("              (move them with `[workspace] root` in .newgit/config.toml)");

    // Adopting newgit in a real project means knowing which half of
    // `.newgit/` belongs in Git. Definitions are the control plane and should
    // be shared; concrete state is local and is already gitignored. Guessing
    // wrong in either direction is bad — uncommitted definitions mean
    // teammates and CI see nothing, and committed state means branch
    // bindings and captured content in source history.
    println!("\nCommit these — they describe how the project is orchestrated:");
    println!("  .newgit/config.toml   .newgit/.gitignore");
    println!("  .newgit/trackers/     .newgit/resources/   (as you create them)");
    println!("  .newgit/scripts/      scripts your resources call, as {{{{scripts}}}}/<name>");
    println!(
        "Everything else under .newgit/ is local state and is already ignored: branches/, \
         checkpoints/, logs/, state/, installs/, local/ (tracker history lives in local/trackers.git)."
    );
    println!("\nNext: newgit tracker create <name> [--audience user]");
    println!(
        "      newgit resource add <name> --template <template>   (newgit resource templates)"
    );
    println!("      newgit spawn <branch>");
    println!("\n{REFERENCE_POINTER}");
    println!("Setting this up for someone else: newgit reference agents");
    Ok(())
}

/// One resource of a spawned instance, as `spawn --json` reports it: its
/// status, and the fields that say why a resource is not `ready`, so a
/// script can tell which resource did not come up and why without parsing
/// the human-readable `resource:` line.
///
/// The status, ports and `blocked_by` are read from `branch`, the record;
/// the rest comes from `bound`, the spawn's bind of the resource. After
/// `--from-checkpoint` the two can differ, since the restore runs after the
/// bind, and a resource only the restore bound has no `bound`.
fn resource_json(
    manager: &BranchManager,
    branch: &BranchInstance,
    name: &str,
    binding: &ResourceBinding,
    bound: Option<&ResourceBindOutcome>,
) -> serde_json::Value {
    // Derived from the record, like the status, and not from the bind: the
    // restore after a bind can bring a failed dependency back. Derived for
    // every stored status, `ready` included: a resource with no runnable
    // `prepare` is recorded `ready` because nothing was withheld from it,
    // but `status` and `action` still treat it as blocked while a
    // dependency is down, and a script reading this must see the same
    // instance they do (#209).
    let blocked_by = manager
        .resource_definitions()
        .iter()
        .find(|definition| definition.name == name)
        .map(|definition| manager.blocked_dependencies(branch, definition))
        .unwrap_or_default();
    // `blocked` is not a stored status — it is derived from the dependencies
    // so that it cannot go stale (see `ResourceStatus::Pending`) — but a
    // script should not have to derive it. A resource whose own `prepare`
    // failed stays `failed`: that is its own outcome, and the blocker is
    // still named in `blocked_by`.
    let status = match binding.status {
        ResourceStatus::Failed => "failed",
        ResourceStatus::Ready | ResourceStatus::Pending if !blocked_by.is_empty() => "blocked",
        ResourceStatus::Ready => "ready",
        ResourceStatus::Pending => "pending",
    };
    serde_json::json!({
        "name": name,
        "status": status,
        "ports": binding.resolved_ports,
        "prepare_log": bound.and_then(|bound| bound.prepare.as_ref()).map(|(_, log)| log),
        "blocked_by": blocked_by,
        "render_error": bound
            .and_then(|bound| bound.render_error.as_ref())
            .or(binding.render_error.as_ref()),
        "export_error": bound
            .and_then(|bound| bound.export_error.as_ref())
            .or(binding.export_error.as_ref()),
    })
}

/// What the bind did to `resource`, for the `resource:` line of a spawn
/// report: `prepare: ok`, `prepare: FAILED (...)`, `prepare: BLOCKED by ...`,
/// or the export or render failure that kept `prepare` from running. Empty
/// when nothing ran and nothing stopped it.
fn prepare_label(resource: &ResourceBindOutcome) -> String {
    match (&resource.export_error, &resource.render_error) {
        // Both are reported where prepare would be, because that is what
        // they prevented: a prepare run against unrendered config would
        // start a service on the committed default port, and one against
        // a half-resolved environment would start it pointed at a
        // placeholder. They are named apart because they are different
        // mistakes in different parts of the definition.
        (Some(error), _) => format!(" export: FAILED — {error}"),
        (None, Some(error)) => format!(" render: FAILED — {error}"),
        (None, None) => match &resource.prepare {
            Some((true, _)) => " prepare: ok".to_owned(),
            Some((false, log)) => {
                // The hook ran quietly; its last lines are usually the why,
                // and the command it ran often is (#89).
                let ran = newgit_core::supervisor::log_command(log)
                    .map(|command| format!("\n               ran: {}", hang_indent(&command, 20)))
                    .unwrap_or_default();
                let tail = newgit_core::supervisor::log_tail(log, 8)
                    .into_iter()
                    .map(|line| format!("\n               | {line}"))
                    .collect::<String>();
                format!(
                    " prepare: FAILED (log: {log}; re-run with `newgit action {}.prepare`){ran}{tail}",
                    resource.name
                )
            }
            // Named as what was withheld. A resource with no `prepare`
            // had none withheld, but its command actions are refused
            // until the dependency is repaired, so it is no less blocked
            // — just not at `prepare` (#209).
            None if resource.is_blocked() => {
                let blocked_by = resource.blocked_by.join(", ");
                if resource.prepare_withheld {
                    format!(" prepare: BLOCKED by {blocked_by}")
                } else {
                    format!(
                        " BLOCKED by {blocked_by} (no prepare to run; its actions are \
                         refused until that is repaired)"
                    )
                }
            }
            // Said where prepare's result would be, because it is the
            // answer to the same question — the tree is there. What put
            // it there, and from which key, is on the line below.
            None if matches!(&resource.install, Some(InstallReport::Filled { .. })) => {
                " prepare: not needed".to_owned()
            }
            None => String::new(),
        },
    }
}

fn spawn_from_checkpoint(
    manager: &BranchManager,
    name: &str,
    spec: &str,
    json: bool,
) -> Result<()> {
    let (instance, checkpoint) = spec.split_once('/').with_context(|| {
        format!("`{spec}` is not `<instance>/<checkpoint>`, e.g. `fix-login/ckpt_003`")
    })?;
    let outcome = manager.spawn_from_checkpoint(name, instance, checkpoint)?;
    seed_caches_later(manager, &outcome.branch);
    report_spawned_checkpoint(manager, &outcome, spec, json, None)
}

/// What `spawn --from-checkpoint` and `pr checkout` print: `spec` is the
/// checkpoint spawned, `pull` the pull request it is the head of.
fn report_spawned_checkpoint(
    manager: &BranchManager,
    outcome: &newgit_core::manager::SpawnFromCheckpointOutcome,
    spec: &str,
    json: bool,
    pull: Option<u64>,
) -> Result<()> {
    // As a plain `spawn` waits (#276), and on the same terms.
    let readiness = if outcome.is_complete() {
        manager.readiness_after(&outcome.branch, manager.ready_wait(&outcome.branch))
    } else {
        Readiness::default()
    };
    // A checkpoint from the remote says who took it; one from this machine
    // was taken here.
    let by = match (&outcome.author, &outcome.agent) {
        (Some(author), Some(agent)) => format!("taken by {author} (agent {agent})"),
        (Some(author), None) => format!("taken by {author}"),
        (None, _) => "taken on this machine".to_owned(),
    };
    if json {
        // Each resource the instance ended up with, as `spawn --json` reports
        // it, and what the restore did to it: `action` and `ok` are null for
        // one the checkpoint held no state for.
        let resources = outcome
            .branch
            .resources
            .iter()
            .map(|(name, binding)| {
                let bound = outcome
                    .spawned
                    .resources
                    .iter()
                    .find(|resource| &resource.name == name);
                let restored = outcome
                    .undo
                    .resources
                    .iter()
                    .find(|resource| &resource.name == name);
                let mut resource = resource_json(manager, &outcome.branch, name, binding, bound);
                resource["action"] = serde_json::json!(restored.map(|restored| &restored.action));
                resource["ok"] = serde_json::json!(restored.map(|restored| restored.ok));
                resource
            })
            .collect::<Vec<_>>();
        let mut report = serde_json::json!({
            "name": outcome.branch.name,
            "workspace": outcome.branch.workspace_path,
            "logs": manager.store().paths().logs.join(&outcome.branch.slug),
            "from": spec,
            "author": outcome.author,
            "agent": outcome.agent,
            "trackers": outcome.undo.trackers.iter().map(|tracker| serde_json::json!({
                "name": tracker.name, "rev": tracker.rev, "files": tracker.files,
            })).collect::<Vec<_>>(),
            "resources": resources,
            "started": stop_start_resources_json(&outcome.started),
            "starting": starting_json(&readiness),
            "problems": readiness.problems,
            "recovery_record": outcome.undo.recovery_record,
            "warnings": outcome.warnings,
        });
        if let Some(pull) = pull {
            report["pull"] = serde_json::json!(pull);
        }
        println!("{report}");
        // Exits 1 for the reason `spawn --json` below does, and the same way:
        // after printing, leaving the instance and its record in place.
        if !outcome.is_complete() || !readiness.is_ready() {
            std::process::exit(1);
        }
        return Ok(());
    }
    // Judged by the instance the restore leaves, as `--json` above is: a
    // resource is not up whether its restore failed or its bind did and the
    // checkpoint held nothing to restore it with (#208).
    let mut not_ready = outcome
        .branch
        .resources
        .iter()
        .filter(|(_, binding)| binding.status != ResourceStatus::Ready)
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    for start in &outcome.started {
        if start.status == StopStartStatus::Failed && !not_ready.contains(&start.name.as_str()) {
            not_ready.push(&start.name);
        }
    }
    // Lead with the verdict, as `undo` and a plain `spawn` do: "Spawned"
    // alone reads as a clean spawn, and the lines below only say otherwise
    // if each carries its own verdict.
    if outcome.is_complete() {
        println!("Spawned `{}` from {spec}, {by}", outcome.branch.name);
    } else {
        println!(
            "Spawned `{}` from {spec}, {by} — but {} did not come up (see below)",
            outcome.branch.name,
            not_ready
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    println!("  workspace: {}", outcome.branch.workspace_path);
    println!(
        "  logs:      {}",
        manager.store().paths().logs.join(&outcome.branch.slug)
    );
    for tracker in &outcome.undo.trackers {
        match &tracker.rev {
            Some(rev) => {
                let count = if tracker_is_deposit_only(manager, &tracker.name) {
                    "deposit-only".to_owned()
                } else {
                    files_label(tracker.files)
                };
                println!("  tracker:   {} @ {rev} ({count})", tracker.name);
            }
            None => println!("  tracker:   {} (empty)", tracker.name),
        }
    }
    // Every resource the instance has, as `--json` lists them: one the
    // restore touched gets the restore's verdict, as `undo` prints it; one
    // the checkpoint held no state for keeps what the bind left, so its
    // line is the bind's, as a plain `spawn` prints it.
    for name in outcome.branch.resources.keys() {
        let restored = outcome
            .undo
            .resources
            .iter()
            .find(|resource| &resource.name == name);
        let bound = outcome
            .spawned
            .resources
            .iter()
            .find(|resource| &resource.name == name);
        match (restored, bound) {
            (Some(restored), bound) => {
                let verdict = if restored.ok { "ok" } else { "FAILED" };
                // A restore that ran nothing — `none`, no `[restore]` —
                // succeeds without bringing the resource up,
                // so it is still whatever the bind left it. Say what that
                // was, or the line reads `ok` for a resource that is not.
                let ready = outcome.branch.resources[name].status == ResourceStatus::Ready;
                let left = if restored.ok && !ready {
                    match bound.map(prepare_label).filter(|label| !label.is_empty()) {
                        Some(label) => format!(";{label}"),
                        None => "; not ready".to_owned(),
                    }
                } else {
                    String::new()
                };
                println!("  resource:  {name} {} {verdict}{left}", restored.action);
            }
            (None, Some(bound)) => println!("  resource:  {name}{}", prepare_label(bound)),
            (None, None) => println!("  resource:  {name}"),
        }
    }
    print_started(&outcome.started);
    print_warnings(&outcome.warnings);
    if let Some(recovery) = &outcome.undo.recovery_record {
        eprintln!("warning: some resource restores failed; recovery record at {recovery}");
    }
    if !outcome.undo.is_complete() {
        // A restore that failed is retried by the undo that made it, not by
        // `prepare`, which would start the resource empty.
        println!(
            "  retry:     fix what failed, then `newgit undo {name} --to {id}` restores it again; \
             or `newgit remove {name} --purge` removes it",
            name = outcome.branch.name,
            id = outcome.undo.restored.id
        );
    }
    if !outcome.is_complete() {
        // As a plain `spawn` exits: the instance and its record stay, exactly
        // as printed above, and exit 1 reports that state rather than
        // undoing it.
        exit_spawned_with_failures(
            &outcome.branch.name,
            &format!(
                "{} of {} resources did not come up",
                not_ready.len(),
                outcome.branch.resources.len()
            ),
            &manager.readiness(&outcome.branch),
        );
    }
    print_readiness(&outcome.branch.name, &readiness);
    if !readiness.is_ready() {
        std::process::exit(1);
    }
    Ok(())
}

/// The footer both spawns end on when a resource is not up, and their exit.
/// The instance is not rolled back — it exists, with a record on disk,
/// exactly as printed above. Exit 1 reports that state; it does not undo it.
///
/// The "see below" of the first line is this: what is wrong, each with the
/// error behind it and the command that fixes it, as `status` says it
/// (#262).
fn exit_spawned_with_failures(name: &str, summary: &str, readiness: &Readiness) -> ! {
    println!("spawned with failures: {summary}.");
    if readiness.problems.is_empty() {
        println!("  `{name}` exists but is not ready. See the FAILED/BLOCKED lines above.");
    } else {
        println!("  `{name}` exists but is not ready:");
        for problem in &readiness.problems {
            println!("  - {problem}");
        }
    }
    std::process::exit(1);
}

fn spawn(args: SpawnArgs) -> Result<()> {
    let manager = manager_here()?;
    warn_gitignore(&manager);
    if let Some(spec) = &args.from_checkpoint {
        // No `--use` or `--drop` reach here (clap refuses them with it): the
        // undo that finishes the spawn restores the checkpoint's binding.
        return spawn_from_checkpoint(&manager, &args.name, spec, args.json);
    }
    let outcome = manager.spawn_binding(
        &args.name,
        args.from.as_deref(),
        &newgit_core::manager::BindingChoice {
            uses: args
                .uses
                .iter()
                .map(|tracker| tracker_id(tracker))
                .collect::<Result<_>>()?,
            drops: args
                .drops
                .iter()
                .map(|tracker| tracker_id(tracker))
                .collect::<Result<_>>()?,
            private: args.private,
        },
    )?;
    seed_caches_later(&manager, &outcome.branch);
    // After the autostart, which is the only thing that leaves a process up
    // with its port not yet answering: give it the longest `[ready]
    // timeout_seconds` of what is bound (five seconds unless one says), then
    // say what is still starting. Not worth waiting on a spawn that did not come up.
    let readiness = if outcome.is_complete() {
        manager.readiness_after(&outcome.branch, manager.ready_wait(&outcome.branch))
    } else {
        Readiness::default()
    };
    if args.json {
        let resources = outcome
            .branch
            .resources
            .iter()
            .map(|(name, binding)| {
                let bound = outcome
                    .resources
                    .iter()
                    .find(|resource| &resource.name == name);
                resource_json(&manager, &outcome.branch, name, binding, bound)
            })
            .collect::<Vec<_>>();
        println!(
            "{}",
            serde_json::json!({
                "name": outcome.branch.name,
                "workspace": outcome.branch.workspace_path,
                "logs": manager.store().paths().logs.join(&outcome.branch.slug),
                "source_rev": outcome.branch.source_rev,
                "remote": outcome.branch.remote.as_ref().map(|remote| &remote.project),
                "private": outcome.branch.private,
                "endpoint": outcome.branch.remote.as_ref().map(|remote| &remote.endpoint),
                "remote_warning": outcome.remote_warning,
                "projection_warning": outcome.projection_warning,
                "behind": outcome.behind.iter().map(|(tracker, count, follow)| serde_json::json!({
                    "tracker": tracker, "commits": count, "follow": follow,
                })).collect::<Vec<_>>(),
                "template_warning": outcome.template_warning,
                "left_behind": outcome.left_behind,
                "resources": resources,
                "started": stop_start_resources_json(&outcome.started),
                "starting": starting_json(&readiness),
                "problems": readiness.problems,
            })
        );
        // The exit the human-readable summary below gives, for the same
        // reason (#86): a script is the caller most likely to ask for JSON,
        // and the one that goes by the exit code. As there, exit 1 reports
        // the instance's state rather than undoing it — the instance and its
        // record stay, and the JSON above is all of stdout. Not up once its
        // wait is over is as much a failure as not bound (#276).
        if !outcome.is_complete() || !readiness.is_ready() {
            std::process::exit(1);
        }
        return Ok(());
    }
    let branch = &outcome.branch;

    let branch_note = if outcome.created_source_branch {
        match &args.from {
            Some(base) => format!("(new branch from {base})"),
            None => "(new branch from HEAD)".to_owned(),
        }
    } else {
        "(existing branch)".to_owned()
    };

    let failed = outcome.failed_resources();
    if failed.is_empty() {
        println!("Spawned branch instance `{}`", branch.name);
    } else {
        println!(
            "Spawned branch instance `{}` — but {} did not come up (see below)",
            branch.name,
            failed
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    println!(
        "  source:    {} @ {} {branch_note}",
        branch.source_ref,
        branch.short_rev()
    );
    println!("  workspace: {}", branch.workspace_path);
    if let Some(warning) = &outcome.template_warning {
        println!("             cloned with `git clone`: the source template failed ({warning})");
    }
    println!("  record:    {}", outcome.record_path);
    // Where every hook's and process's output goes, so a server that is not
    // up can be looked into without searching for it.
    println!(
        "  logs:      {}",
        manager.store().paths().logs.join(&branch.slug)
    );
    print_left_behind(&outcome.left_behind);
    if let Some(warning) = &outcome.projection_warning {
        println!("  trackers:  the project root's commits were not split ({warning})");
    }
    for (tracker, count, follow) in &outcome.behind {
        println!(
            "  behind:    `{tracker}` is {count} commit{} behind its `{follow}`: `newgit pull {tracker}`",
            if *count == 1 { "" } else { "s" }
        );
    }
    // The workspace's `origin` is the store, a local path. An agent reaching
    // for `git push` should know before it does where that push will go.
    match (&branch.remote, &outcome.remote_warning) {
        (Some(remote), _) => {
            println!(
                "  remote:    {} (token in the workspace's .git/; `origin` fetches {})",
                remote.project, remote.endpoint
            );
            println!(
                "  push:      nothing leaves this machine until you `git push` or checkpoint; \
                 then each changed tracker goes to this instance's fork of it"
            );
            if branch.private {
                println!(
                    "  private:   only you see this instance on {} until `newgit merge` \
                     publishes its work",
                    remote.project
                );
            }
        }
        (None, Some(warning)) => {
            println!(
                "  remote:    not on the remote yet ({warning}); retried at the next checkpoint"
            );
        }
        (None, None) => match manager.publish_url()? {
            Some(url) => println!(
                "  push:      nothing leaves this machine until you `git push`; that checkpoints, \
                 then publishes to {url}"
            ),
            None => println!(
                "  push:      the store has no `origin` remote, so `git push` from this workspace \
                 will be refused"
            ),
        },
    }
    // Everything else `remove` touched — workspace, containers, volumes — was
    // destroyed and rebuilt, so checkpoint numbering carrying over is the one
    // thing that did not, which is the opposite of what the rest of `remove`
    // implies. Say it here rather than let `ckpt_004` on a brand-new instance
    // explain itself (#84).
    if let Some(inherited) = &outcome.inherited_checkpoints {
        println!(
            "  history:   continuing checkpoint numbering from {} left by a previous \
             instance of this name; the first checkpoint here is `{}` (release them with \
             `newgit cleanup --purge-archived`)",
            plural(inherited.existing, "archived checkpoint"),
            inherited.next_id,
        );
    }
    for tracker in &outcome.trackers {
        let deposit_only = tracker_is_deposit_only(&manager, &tracker.name);
        println!("  tracker:   {}", bind_line(tracker, deposit_only));
    }
    for resource in &outcome.resources {
        print_bound_resource(resource);
    }
    print_started(&outcome.started);
    if !outcome.is_complete() {
        let failed = outcome.failed_resources();
        // A blocked prepare is named alongside a failed one: both mean the
        // resource never came up, and printing only "FAILED" here would let
        // a blocked resource read as fine when its own line above said
        // otherwise.
        exit_spawned_with_failures(
            &branch.name,
            &format!(
                "{} of {} resources did not bind",
                failed.len(),
                outcome.resources.len()
            ),
            &manager.readiness(branch),
        );
    }
    print_readiness(&branch.name, &readiness);
    if !readiness.is_ready() {
        std::process::exit(1);
    }
    Ok(())
}

/// `ready:`, `starting:`, or `not ready:` and why, as the end of `spawn`,
/// of `start` and of `undo` say it.
fn print_readiness(name: &str, readiness: &Readiness) {
    if readiness.is_ready() && !readiness.is_starting() {
        println!("ready: `{name}`");
    } else if readiness.is_ready() {
        println!("starting: `{name}`");
    } else {
        println!("not ready: `{name}`");
        for problem in &readiness.problems {
            println!("  - {problem}");
        }
    }
    for starting in &readiness.starting {
        println!("  - {}", starting.message());
    }
    if readiness.is_starting() {
        println!("  `newgit status` shows when it is up.");
    }
}

/// What a resource does, told from what it declares. Every trait here is
/// recomputed from the TOML, so unlike a stored label it cannot come to
/// disagree with the sections it describes. `newgit resource list` shows it
/// so a reader can tell resources apart without opening each file.
fn resource_profile(definition: &ResourceDefinition) -> String {
    let mut traits = Vec::new();
    if definition.has_long_running_action() {
        traits.push("long-running".to_owned());
    }
    if !definition.ports.is_empty() {
        traits.push("ports".to_owned());
    }
    // A `hash` checkpoint already implies identity — saying both would list
    // one fact twice, in the column that exists to replace a label that could
    // disagree with the sections it described.
    let hashes_identity = definition
        .checkpoint
        .as_ref()
        .is_some_and(|checkpoint| checkpoint.mode == CheckpointMode::Hash);
    if definition.identity.is_some() && !hashes_identity {
        traits.push("identity".to_owned());
    }
    if !definition.render.is_empty() {
        traits.push("render".to_owned());
    }
    if let Some(checkpoint) = &definition.checkpoint {
        let mode = match checkpoint.mode {
            CheckpointMode::None => None,
            CheckpointMode::Hash => Some("hash"),
            CheckpointMode::Command => Some("command"),
            CheckpointMode::External => Some("external"),
        };
        if let Some(mode) = mode {
            traits.push(format!("checkpoint:{mode}"));
        }
    }
    if traits.is_empty() {
        "-".to_owned()
    } else {
        traits.join(", ")
    }
}

fn resource(command: ResourceCommand) -> Result<()> {
    match command {
        ResourceCommand::Add { name, template } => {
            let manager = manager_here()?;
            let root = manager.store().paths().project_root.clone();
            let outcome = manager.add_resource(&name, &template)?;
            println!(
                "Added resource `{name}` from `{template}` at {}",
                display_path(&root, &outcome.path)
            );
            // The path stays on the line: "delete the file" is only
            // actionable if it says which file, and the whole point of these
            // two lines is a definition the user did not ask for by name.
            for companion in &outcome.companions_created {
                let companion_name = companion.file_stem().unwrap_or(companion.as_str());
                println!(
                    "  also created resource `{companion_name}` at {}",
                    display_path(&root, companion)
                );
                println!(
                    "    required by {name}.depends_on — edit it, or delete the file if this project doesn't need it"
                );
                println!(
                    "    `resource remove` refuses out of order — remove `{name}` before `{companion_name}`"
                );
            }
            for tracker in &outcome.trackers_created {
                let tracker_name = tracker.file_stem().unwrap_or(tracker.as_str());
                println!(
                    "  also created tracker `{tracker_name}` at {}",
                    display_path(&root, tracker)
                );
                println!(
                    "    required by {name}.into_tracker — edit it, or delete the file if this project doesn't need it"
                );
            }
            // The template's placeholders, by line: values only this project
            // can give, which `resource check` and `spawn` fail until they
            // are replaced.
            let written = std::fs::read_to_string(&outcome.path).unwrap_or_default();
            let placeholders = newgit_core::definition_check::placeholder_lines(&written);
            if placeholders.is_empty() {
                println!(
                    "  edit the definition; `newgit spawn` binds it (ports, exports, prepare)"
                );
            } else {
                println!(
                    "  edit these lines before spawning — they are the template's placeholders \
                     (`newgit resource check` fails until they are replaced):"
                );
                let path = display_path(&root, &outcome.path);
                for (line, text) in placeholders {
                    println!("    {path}:{line}: {}", text.trim());
                }
                println!(
                    "  then check the rest of it; `newgit spawn` binds it (ports, exports, prepare)"
                );
            }
            println!("  {REFERENCE_POINTER}");
            warn_graph(&manager_here()?);
            Ok(())
        }
        ResourceCommand::Remove { name, force } => {
            let manager = manager_here()?;
            let outcome = manager.remove_resource(&name, force)?;
            println!(
                "Removed resource `{name}`: {} deleted",
                manager.store().relative_to_root(&outcome.path)
            );
            for instance in &outcome.unbound_instances {
                println!("  dropped binding: `{instance}` (its allocated ports are released)");
            }
            Ok(())
        }
        ResourceCommand::Rebind { name, instance } => {
            let (manager, instance) = manager_and_instance(instance)?;
            let defined = manager
                .resource_definitions()
                .iter()
                .any(|definition| definition.name == name);
            if !defined {
                let outcome = manager.unbind_undefined(&instance, &name)?;
                let ports = outcome
                    .ports
                    .iter()
                    .map(|(port, number)| format!("{port}={number}"))
                    .collect::<Vec<_>>();
                println!(
                    "Released `{name}` from `{}`: it is no longer defined, so nothing binds it",
                    outcome.instance
                );
                if !ports.is_empty() {
                    println!("  ports released: {}", ports.join(" "));
                }
                println!(
                    "  its `[cleanup]` went with its definition and did not run: anything it \
                     made outside the workspace is still there"
                );
                return Ok(());
            }
            let outcome = manager.rebind_resource(&instance, &name)?;
            println!("Bound `{name}` again in `{}`", outcome.instance);
            print_bound_resource(&outcome.bound);
            print_started(&outcome.started);
            let failed = outcome.bound.status == ResourceStatus::Failed
                || outcome.bound.is_blocked()
                || outcome
                    .started
                    .iter()
                    .any(|start| start.status == StopStartStatus::Failed);
            if failed {
                std::process::exit(1);
            }
            // As `start` does (#276): what the rebind started has its
            // `[ready] timeout_seconds` to come up, and an instance it leaves
            // not ready is a failure, not a success to find out about later.
            let branch = manager.store().find_branch(&outcome.instance)?;
            let readiness = manager.readiness_after(&branch, manager.ready_wait(&branch));
            print_readiness(&outcome.instance, &readiness);
            if !readiness.is_ready() {
                std::process::exit(1);
            }
            Ok(())
        }
        ResourceCommand::Check { json } => {
            let manager = manager_here()?;
            let path = std::env::var("PATH").unwrap_or_default();
            let checks = newgit_core::preflight::check(
                manager.resource_definitions(),
                &manager.store().paths().project_root,
                &path,
            );
            // What the definitions name that is not there, and placeholders
            // nobody replaced, before which programs exist: a definition
            // that is wrong fails here whatever this machine has installed.
            // (resource or tracker, field, reason); a problem with the
            // graph as a whole (a cycle, a name claimed twice) has neither.
            let mut definitions: Vec<(Option<String>, Option<String>, String)> = manager
                .graph_problems()
                .iter()
                .map(|problem| (None, None, problem.to_string()))
                .collect();
            definitions.extend(
                manager
                    .definition_problems()
                    .into_iter()
                    .map(|problem| (Some(problem.name), Some(problem.field), problem.reason)),
            );
            let missing =
                checks.iter().filter(|check| check.is_missing()).count() + definitions.len();
            let skipped = checks
                .iter()
                .filter(|check| matches!(check.outcome, Outcome::Unchecked(_)))
                .count();
            if json {
                let programs = checks
                    .iter()
                    .map(|check| {
                        let (found, reason) = match &check.outcome {
                            Outcome::Found(found) => (Some(found.as_str()), None),
                            Outcome::Missing(reason) | Outcome::Unchecked(reason) => {
                                (None, Some(reason.as_str()))
                            }
                        };
                        serde_json::json!({
                            "resource": check.resource,
                            "hook": check.hook,
                            "program": check.program,
                            "status": check.outcome.status(),
                            "found": found,
                            "reason": reason,
                        })
                    })
                    .collect::<Vec<_>>();
                let definitions = definitions
                    .iter()
                    .map(|(name, field, reason)| {
                        serde_json::json!({ "name": name, "field": field, "reason": reason })
                    })
                    .collect::<Vec<_>>();
                println!(
                    "{}",
                    serde_json::json!({ "definitions": definitions, "programs": programs })
                );
            } else if checks.is_empty() && definitions.is_empty() {
                println!("No resource definition starts a program newgit can check.");
            } else {
                for (name, field, reason) in &definitions {
                    match (name, field) {
                        (Some(name), Some(field)) => println!("FAIL  {name}: {field} — {reason}"),
                        _ => println!("FAIL  {reason}"),
                    }
                }
                for check in &checks {
                    let program = check
                        .program
                        .as_ref()
                        .map(|program| format!(" `{program}`"))
                        .unwrap_or_default();
                    let at = format!("{}: {}{program}", check.resource, check.hook);
                    match &check.outcome {
                        Outcome::Found(found) => println!("ok    {at} ({found})"),
                        Outcome::Missing(reason) => println!("FAIL  {at} — {reason}"),
                        Outcome::Unchecked(reason) => {
                            println!("skip  {at} — not checked: {reason}")
                        }
                    }
                }
                if missing > 0 {
                    println!("{missing} failed: fix the definition, or install what is missing");
                }
                if skipped > 0 {
                    println!("{skipped} not checked: not failures; only running the hook can tell");
                }
            }
            if missing > 0 {
                std::process::exit(1);
            }
            Ok(())
        }
        ResourceCommand::List => {
            let manager = manager_here()?;
            warn_graph(&manager);
            let definitions = manager.resource_definitions();
            if definitions.is_empty() {
                println!(
                    "No resources defined. Add one with `newgit resource add <name> --template <template>`."
                );
                return Ok(());
            }
            // Widths are computed from every row plus the header, not a
            // hardcoded guess — a long `PROFILE` (or any other column) must
            // not push the columns after it out of alignment.
            let rows: Vec<_> = definitions
                .iter()
                .map(|definition| {
                    let deps = definition.depends_on.join(", ");
                    let actions = definition
                        .actions
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ");
                    (
                        definition.name.clone(),
                        resource_profile(definition),
                        format!("{:?}", definition.ownership).to_lowercase(),
                        if deps.is_empty() {
                            "-".to_owned()
                        } else {
                            deps
                        },
                        if actions.is_empty() {
                            "-".to_owned()
                        } else {
                            actions
                        },
                    )
                })
                .collect();
            let name_width = column_width(rows.iter().map(|r| r.0.len()), "NAME");
            let profile_width = column_width(rows.iter().map(|r| r.1.len()), "PROFILE");
            let ownership_width = column_width(rows.iter().map(|r| r.2.len()), "OWNERSHIP");
            let depends_width = column_width(rows.iter().map(|r| r.3.len()), "DEPENDS_ON");
            println!(
                "{:<name_width$} {:<profile_width$} {:<ownership_width$} {:<depends_width$} ACTIONS",
                "NAME", "PROFILE", "OWNERSHIP", "DEPENDS_ON"
            );
            for (name, profile, ownership, deps, actions) in &rows {
                println!(
                    "{name:<name_width$} {profile:<profile_width$} {ownership:<ownership_width$} {deps:<depends_width$} {actions}"
                );
            }
            // The DEPENDS_ON column is what someone wrote. These edges were
            // read out of the templates instead, so the graph would be a lie
            // by omission without them — and naming the export that caused
            // each one is the difference between a fact and a mystery.
            let inferred = manager.data_edges();
            if !inferred.is_empty() {
                println!("\nReads exports from (inferred from `{{{{exports.*}}}}`):");
                for (resource, sources) in inferred {
                    for (owner, names) in sources {
                        println!(
                            "  {resource} reads {owner} ({})",
                            names.iter().cloned().collect::<Vec<_>>().join(", ")
                        );
                    }
                }
                println!("  these order binding only — they say nothing about teardown");
            }
            Ok(())
        }
        ResourceCommand::Templates { show: None } => {
            for template in RESOURCE_TEMPLATES {
                println!("{:<16} {}", template.name, template.description);
            }
            println!("\nnewgit resource templates --show <name>   print one in full");
            Ok(())
        }
        ResourceCommand::Templates { show: Some(name) } => {
            let template = resource_template(&name).ok_or_else(|| {
                let names = resource_template_names().join(", ");
                anyhow::anyhow!("no template named `{name}`; valid templates are: {names}")
            })?;
            if !template.companions.is_empty() || !template.companion_trackers.is_empty() {
                println!("# instantiating `{name}` also creates:");
                for companion in template.companions {
                    println!(
                        "#   resource `{}` (this template depends on it)",
                        companion.name
                    );
                }
                for tracker in template.companion_trackers {
                    println!(
                        "#   tracker  `{}` (this template deposits into it)",
                        tracker.name
                    );
                }
                println!("#");
            }
            // Shown as stored, so `RESOURCE_` is still a token here. Saying
            // so beats printing a name that no `resource add` would produce.
            if template.contents.contains("RESOURCE_") {
                println!(
                    "# `RESOURCE_` becomes this resource's name on `resource add`:\n\
                     #   newgit resource add web --template {name}   ->  WEB_PORT, WEB_URL\n#"
                );
            }
            print!("{}", template.contents);
            Ok(())
        }
    }
}

fn run(args: RunArgs) -> Result<()> {
    if args.command.is_empty() {
        bail!("provide a command after `--`");
    }
    let (manager, instance) = manager_and_instance(args.name)?;
    let (code, log) = manager.run_command(&instance, &args.command)?;
    eprintln!("[newgit] exit {code}; log: {log}");
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

fn action(spec: &str, instance: Option<String>, quiet: bool) -> Result<()> {
    let (manager, instance) = manager_and_instance(instance)?;
    let outcome = if quiet {
        manager.run_action_quiet(&instance, spec)?
    } else {
        manager.run_action(&instance, spec)?
    };
    match outcome {
        ActionOutcome::Started { pid, log } => {
            println!("Started `{spec}` for `{instance}` (pid {pid})");
            println!("  log: {log}");
            println!(
                "  stop with: newgit action {}.stop",
                spec.split('.').next().unwrap_or(spec)
            );
            Ok(())
        }
        ActionOutcome::Stopped(outcome) => {
            match outcome {
                // The run the signal stopped, as `newgit stop` names it:
                // `web.stop` stops what `web.start` started.
                StopOutcome::Stopped(pid) => {
                    let resource = spec.split('.').next().unwrap_or(spec);
                    match manager.last_started_action(&instance, resource) {
                        Some(action) => {
                            println!("Stopped `{resource}.{action}` for `{instance}` (pid {pid})")
                        }
                        None => {
                            println!("Stopped `{resource}`'s process for `{instance}` (pid {pid})")
                        }
                    }
                }
                StopOutcome::NotRunning => println!("`{spec}`: nothing was running"),
                StopOutcome::StillRunning(pid) => println!(
                    "`{spec}`: pid {pid} ignored the signal; escalate with `kill -9 -- -{pid}` if needed"
                ),
            }
            Ok(())
        }
        ActionOutcome::Ran {
            code,
            log,
            missing_captures,
            install,
        } => {
            print_warnings(&missing_captures);
            if let Some(install) = &install {
                println!("  {}", install.summary());
            }
            // Quiet, or captured: either way the output went to the log
            // only, so the log is where the why is.
            if code != 0 && (quiet || newgit_core::supervisor::log_held_captures(&log)) {
                print_failed_hook(&log, QUIET_TAIL_LINES);
            }
            eprintln!("[newgit] `{spec}` exit {code}; log: {log}");
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
    }
}

/// How much of a failed command's log `action --quiet` shows.
const QUIET_TAIL_LINES: usize = 20;

/// What a quiet command that failed ran, and how its log ends, on stderr.
fn print_failed_hook(log: &Utf8Path, lines: usize) {
    if let Some(command) = newgit_core::supervisor::log_command(log) {
        eprintln!(
            "[newgit] ran: {}",
            hang_indent(&command, "[newgit] ran: ".len())
        );
    }
    for line in newgit_core::supervisor::log_tail(log, lines) {
        eprintln!("  | {line}");
    }
}

/// A multi-line command printed after a label: every line after the first
/// indented `width` columns, under the first, so the whole command reads as
/// the command and none of it as output (#89).
fn hang_indent(command: &str, width: usize) -> String {
    command.replace('\n', &format!("\n{}", " ".repeat(width)))
}

#[derive(Debug, Clone, Copy)]
enum StopStart {
    Stop,
    Evict { discard_ignored: bool },
    Start,
}

/// `newgit stop` / `newgit start`. Exit 1 when any resource failed, after
/// the full report — with `--json`, stdout is still one complete document.
fn stop_start(instance: Option<String>, json: bool, which: StopStart) -> Result<()> {
    let (manager, instance) = manager_and_instance(instance)?;
    let outcome = match which {
        StopStart::Stop => manager.stop_instance(&instance)?,
        StopStart::Evict { discard_ignored } => {
            manager.evict_instance(&instance, discard_ignored)?
        }
        StopStart::Start => {
            let outcome = manager.start_instance(&instance)?;
            if let Ok(branch) = manager.store().find_branch(&outcome.instance) {
                seed_caches_later(&manager, &branch);
            }
            outcome
        }
    };
    // As the end of `spawn` does (#276): what `start` brought up has its
    // `[ready] timeout_seconds` to pass its check, and one that does not is
    // a failure, not a success to find out about later.
    let readiness = match which {
        StopStart::Start => {
            let branch = manager.store().find_branch(&outcome.instance)?;
            Some(manager.readiness_after(&branch, manager.ready_wait(&branch)))
        }
        StopStart::Stop | StopStart::Evict { .. } => None,
    };
    if json {
        let mut json = stop_start_json(&outcome);
        // Only when there is something to say, as for `moved_ports`.
        if let Some(readiness) = &readiness {
            if readiness.is_starting() {
                json["starting"] = starting_json(readiness);
            }
            if !readiness.is_ready() {
                json["problems"] = serde_json::json!(readiness.problems);
            }
        }
        println!("{json}");
    } else {
        print_stop_start(&outcome, which);
        if let Some(readiness) = &readiness {
            print_readiness(&outcome.instance, readiness);
        }
    }
    if !outcome.ok() || readiness.is_some_and(|readiness| !readiness.is_ready()) {
        std::process::exit(1);
    }
    Ok(())
}

fn stop_start_json(outcome: &StopStartOutcome) -> serde_json::Value {
    let mut json = serde_json::json!({
        "instance": outcome.instance,
        "resources": stop_start_resources_json(&outcome.resources),
    });
    // Only when a port moved, so a start that moved none reads as it always did.
    if !outcome.moved_ports.is_empty() {
        json["moved_ports"] = outcome
            .moved_ports
            .iter()
            .map(|moved| {
                serde_json::json!({
                    "resource": moved.resource,
                    "port": moved.port,
                    "from": moved.from,
                    "to": moved.to,
                })
            })
            .collect();
    }
    if !outcome.warnings.is_empty() {
        json["warnings"] = serde_json::json!(outcome.warnings);
    }
    match &outcome.workspace {
        Some(WorkspaceChange::Evicted {
            checkpoint,
            discarded,
            disposed,
            kept,
            not_kept,
        }) => {
            json["evicted"] = serde_json::json!({
                "checkpoint": checkpoint,
                "disposed": disposed
                    .iter()
                    .map(|disposed| serde_json::json!({
                        "path": disposed.path,
                        "resource": disposed.resource,
                        "files": disposed.files,
                    }))
                    .collect::<Vec<_>>(),
                "kept": kept
                    .iter()
                    .map(|kept| kept.path.clone())
                    .collect::<Vec<_>>(),
                "discarded": discarded
                    .iter()
                    .map(|discarded| serde_json::json!({
                        "path": discarded.path,
                        "directory": discarded.dir,
                        "files": discarded.files,
                    }))
                    .collect::<Vec<_>>(),
                "not_kept": not_kept,
            });
        }
        Some(WorkspaceChange::AlreadyEvicted { checkpoint }) => {
            json["evicted"] = serde_json::json!({
                "checkpoint": checkpoint,
                "already": true,
            });
        }
        Some(WorkspaceChange::Restored { checkpoint }) => {
            json["restored"] = serde_json::json!({ "checkpoint": checkpoint });
        }
        Some(WorkspaceChange::Rebuilt { checkpoint }) => {
            json["rebuilt"] = serde_json::json!({ "checkpoint": checkpoint });
        }
        None => {}
    }
    json
}

/// `{"name", "action", "status", "error"}` per resource, as `stop`,
/// `start`, and a spawn's `started` all print it.
fn stop_start_resources_json(resources: &[StopStartResource]) -> serde_json::Value {
    resources
        .iter()
        .map(|resource| {
            let mut entry = serde_json::json!({
                "name": resource.name,
                "action": resource.action,
                "status": resource.status.as_str(),
            });
            if let Some(error) = &resource.error {
                entry["error"] = serde_json::json!(error);
            }
            entry
        })
        .collect()
}

/// `{"resource", "ports", "check", "log"}` per resource not up yet, within
/// the time it has (#276). Not a failure: `spawn` and `start` exit 0 with
/// these, as for `ready`.
fn starting_json(readiness: &Readiness) -> serde_json::Value {
    readiness
        .starting
        .iter()
        .map(|starting| {
            serde_json::json!({
                "resource": starting.resource,
                "ports": starting.ports,
                "check": starting.check,
                "log": starting.log,
            })
        })
        .collect()
}

/// The `left behind:` lines of a spawn (#83): each local-secret-looking
/// file the project root has and the workspace does not, with the commands
/// that carry it from now on.
/// `word` as one word of a shell command: as it is when nothing in it
/// needs quoting, otherwise in single quotes.
fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./+@%:,=".contains(c));
    if plain {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

fn print_left_behind(left_behind: &[Utf8PathBuf]) {
    // Names, not a guess at which tracker: one `local-env` for the lot is
    // the obvious shape, and a project that wants several can split it.
    let Some(first) = left_behind.first() else {
        return;
    };
    for path in left_behind {
        println!(
            "  left behind: {path} — gitignored in the project root, and no tracker carries it, \
             so this workspace does not have it"
        );
    }
    // Pasted into a shell, so a name with a space or a quote in it is
    // quoted.
    let paths = left_behind
        .iter()
        .map(|path| shell_word(path.as_str()))
        .collect::<Vec<_>>()
        .join(" ");
    println!(
        "             to carry {} to every instance, kept out of Git and per user:",
        if left_behind.len() == 1 {
            format!("`{first}`")
        } else {
            "them".to_owned()
        }
    );
    println!("               newgit tracker create local-env --audience user");
    println!("               newgit tracker track local-env {paths}");
    println!("               newgit tracker capture local-env --from-store");
    println!("             and for an instance that exists, this one included:");
    println!("               newgit tracker pull local-env <instance>");
}

/// A resource's `resource:` line in a spawn or rebind report, with its
/// install summary and capture warnings under it.
fn print_bound_resource(resource: &ResourceBindOutcome) {
    let ports = resource
        .ports
        .iter()
        .map(|(name, port)| format!("{name}={port}"))
        .collect::<Vec<_>>()
        .join(" ");
    let ports = if ports.is_empty() {
        String::new()
    } else {
        format!(" ports: {ports}")
    };
    let prepare = prepare_label(resource);
    let captured = if resource.captured.is_empty() {
        String::new()
    } else {
        format!(" captured: {}", resource.captured.join(", "))
    };
    let rendered = if resource.rendered.is_empty() {
        String::new()
    } else {
        format!(
            " rendered: {}",
            resource
                .rendered
                .iter()
                .map(|file| format!("{} ({})", file.path, file.replacements))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    println!(
        "  resource:  `{}`{ports}{prepare}{captured}{rendered}",
        resource.name
    );
    if let Some(install) = &resource.install {
        println!("             {}", install.summary());
    }
    print_warnings(&resource.missing_captures);
}

/// A spawn's line for each `autostart` action it tried.
fn print_started(started: &[StopStartResource]) {
    for resource in started {
        let spec = format!("{}.{}", resource.name, resource.action);
        match &resource.error {
            None => println!("  started:   `{spec}`"),
            Some(error) => println!("  started:   `{spec}` FAILED: {error}"),
        }
    }
}

fn print_stop_start(outcome: &StopStartOutcome, which: StopStart) {
    let instance = &outcome.instance;
    for warning in &outcome.warnings {
        eprintln!("[newgit] warning: {warning}");
    }
    if let Some(WorkspaceChange::Restored { checkpoint }) = &outcome.workspace {
        println!("Restored the workspace for `{instance}` from {checkpoint}");
    }
    // What did not come back is the first warning, above.
    match &outcome.workspace {
        Some(WorkspaceChange::Rebuilt {
            checkpoint: Some(checkpoint),
        }) => println!("Rebuilt the deleted workspace of `{instance}` from {checkpoint}"),
        Some(WorkspaceChange::Rebuilt { checkpoint: None }) => println!(
            "Rebuilt the deleted workspace of `{instance}` from its source branch (it had no \
             checkpoint)"
        ),
        _ => {}
    }
    if let Some(WorkspaceChange::AlreadyEvicted { checkpoint }) = &outcome.workspace {
        println!(
            "`{instance}` is already evicted to {checkpoint}; `newgit start {instance}` brings it \
             back"
        );
        return;
    }
    print_stopped_or_started(outcome, which);
    if let Some(WorkspaceChange::Evicted {
        checkpoint,
        discarded,
        disposed,
        kept,
        not_kept,
    }) = &outcome.workspace
    {
        for what in not_kept {
            eprintln!("[newgit] not kept by the eviction: {what}");
        }
        println!(
            "Evicted the workspace for `{instance}` to {checkpoint}; `newgit start {instance}` \
             brings it back"
        );
        if !disposed.is_empty() {
            println!("Dropped as disposable (its build refills it):");
            for disposed in disposed {
                println!("  {disposed}");
            }
        }
        if !kept.is_empty() {
            println!("Kept in place (`keep_caches = true`):");
            for kept in kept {
                println!("  {kept}");
            }
        }
        if !discarded.is_empty() {
            println!("Discarded (ignored, and nothing rebuilds them):");
            for path in discarded {
                println!("  {path}");
            }
        }
    }
}

fn print_stopped_or_started(outcome: &StopStartOutcome, which: StopStart) {
    let instance = &outcome.instance;
    if outcome.resources.is_empty() {
        match which {
            StopStart::Stop | StopStart::Evict { .. } => {
                println!("Nothing running for `{instance}`")
            }
            // A workspace brought back has said so; the restore restarted
            // what its checkpoint had running.
            StopStart::Start if outcome.workspace.is_some() => {}
            StopStart::Start => println!(
                "Nothing stopped by `newgit stop`, and no `autostart` action down, for \
                 `{instance}`"
            ),
        }
        return;
    }
    for moved in &outcome.moved_ports {
        eprintln!(
            "[newgit] port {} of `{}` moved from {} to {} for `{instance}`: another program \
             holds {}",
            moved.port, moved.resource, moved.from, moved.to, moved.from
        );
    }
    for resource in &outcome.resources {
        let spec = format!("{}.{}", resource.name, resource.action);
        match &resource.error {
            None => println!(
                "{} `{spec}` for `{instance}`",
                match which {
                    StopStart::Stop | StopStart::Evict { .. } => "Stopped",
                    StopStart::Start => "Started",
                }
            ),
            Some(error) => eprintln!(
                "[newgit] could not {} `{spec}` for `{instance}`: {error}",
                match which {
                    StopStart::Stop | StopStart::Evict { .. } => "stop",
                    StopStart::Start => "start",
                }
            ),
        }
    }
}

fn action_dry_run(spec: &str, instance: Option<String>) -> Result<()> {
    let (manager, instance) = manager_and_instance(instance)?;
    match manager.plan_action(&instance, spec)? {
        ActionPlan::Signal { signal } => {
            let resource = spec.split('.').next().unwrap_or(spec);
            println!(
                "`{spec}` for `{instance}` would send `{signal}` to `{resource}`'s supervised \
                 process, if one is running"
            );
        }
        ActionPlan::Command {
            command,
            cwd,
            long_running,
            captures,
        } => {
            let verb = if long_running {
                "would start, supervised"
            } else {
                "would run"
            };
            println!("`{spec}` for `{instance}` {verb}:");
            println!("  in:       {cwd}");
            println!(
                "  command:  {}",
                hang_indent(&command, "  command:  ".len())
            );
            if !captures.is_empty() {
                println!(
                    "  captures: {} (read from stdout into this resource's exports)",
                    captures.join(", ")
                );
            }
            println!("  env:      `newgit env {instance}`, over the caller's environment");
            // Rendering leaves unknown variables verbatim, which is right
            // for `{{.Field}}` meant for another tool and wrong for a typo.
            // Only a person reading the command can tell which.
            if let Some(placeholder) = unresolved_placeholder(&command) {
                println!(
                    "  note:     {placeholder} is not a variable an action can use, so it \
                     reaches the shell verbatim"
                );
            }
        }
    }
    Ok(())
}

fn env_command(instance: Option<String>) -> Result<()> {
    let (manager, instance) = manager_and_instance(instance)?;
    let branch = manager.store().find_branch(&instance)?;
    let vars = manager.command_env(&branch)?;
    // `export`, so `eval "$(newgit env)"` reaches the programs the shell
    // starts — which is what a hook's environment is — not just the shell.
    // A name the shell cannot assign (`NEXT-PUBLIC-URL`) is still set for
    // the hook's `sh`, but whether it reaches the programs that `sh` starts
    // depends on the shell — bash passes it on, dash drops it. So it is
    // shown, commented out, rather than dropped or printed as a line that
    // `eval` would run as a command.
    let assignments: Vec<String> = vars
        .iter()
        .map(|var| {
            let assignment = format!("{}={}", var.name, shell_quote(&var.value));
            if is_shell_name(&var.name) {
                format!("export {assignment}")
            } else {
                format!("# {assignment}")
            }
        })
        .collect();
    let width = column_width(assignments.iter().map(String::len), "");
    for (assignment, var) in assignments.iter().zip(&vars) {
        if is_shell_name(&var.name) {
            println!("{assignment:<width$}  # {}", var.source);
        } else {
            println!(
                "{assignment:<width$}  # {} (not a shell name: set for hooks, but some shells drop it)",
                var.source
            );
        }
    }
    Ok(())
}

/// Whether a POSIX shell can assign `name`: `[A-Za-z_][A-Za-z0-9_]*`.
fn is_shell_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A value as a POSIX shell word: bare when it is plainly safe, otherwise
/// single-quoted, so `newgit env` output can be sourced as printed.
fn shell_quote(value: &str) -> String {
    let safe = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if safe {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', r"'\''"))
    }
}

/// Whether `--from` names a repository (a URL, `host:path`, or a directory
/// here) rather than a tracker.
fn looks_like_repository(from: &str) -> bool {
    from.contains("://")
        || from.ends_with(".git")
        || from.starts_with("git@")
        || std::path::Path::new(from).is_dir()
}

/// `given`, a tracker as typed here, as its id: a path from where this runs.
fn tracker_id(given: &str) -> Result<String> {
    // Opened to repair: naming a tracker is how `tracker remove` starts.
    let manager = BranchManager::open_to_repair(context_here()?.store)?;
    Ok(manager.resolve_tracker(&current_dir()?, given)?)
}

fn tracker(mut command: TrackerCommand) -> Result<()> {
    if let TrackerCommand::Track { tracker, .. }
    | TrackerCommand::Capture { tracker, .. }
    | TrackerCommand::Merge { tracker, .. }
    | TrackerCommand::Checkout { tracker, .. }
    | TrackerCommand::Pull { tracker, .. }
    | TrackerCommand::Use { tracker, .. }
    | TrackerCommand::Drop { tracker, .. }
    | TrackerCommand::Remove { name: tracker } = &mut command
    {
        *tracker = tracker_id(tracker)?;
    }
    match command {
        TrackerCommand::Link { name, home, mount } => {
            let manager = manager_here()?;
            let outcome = manager.link_git_tracker(&name, &mount, &home)?;
            let root = manager.store().paths().project_root.clone();
            println!(
                "Linked `{name}` to `{home}`, at {}",
                display_path(&root, &outcome.path)
            );
            println!(
                "  history:   {}'s own; its `main` is {} ({}), and nothing is copied",
                home,
                short_rev(&outcome.main),
                plural(outcome.commits, "commit")
            );
            println!(
                "  mounted:   {}, joined as one commit ({}) on the project root",
                outcome.mount,
                short_rev(&outcome.view)
            );
            println!("  publish it with: newgit merge main");
            Ok(())
        }
        TrackerCommand::Create {
            name,
            audience,
            git: true,
            path,
            mount,
            from: Some(from),
            from_branch,
            ..
        } => {
            let manager = manager_here()?;
            // Said first: a tracker named here is a fork, whatever else the
            // command lacks for an import.
            if !std::path::Path::new(&from).exists()
                && let Ok(id) = manager.resolve_tracker(&current_dir()?, &from)
                && let Some(named) = manager
                    .tracker_definitions()
                    .iter()
                    .chain(manager.carved_trackers())
                    .find(|d| d.name == id)
            {
                if named.git {
                    bail!(
                        "`{from}` is a tracker here, not a repository: --git --from imports \
                         another repository. `{from}` is a tracker in Git, and only a tracker \
                         outside Git can be forked yet"
                    );
                }
                bail!(
                    "`{from}` is a tracker here, not a repository: --git --from imports another \
                     repository. To fork it, leave out --git: `newgit tracker create {name} \
                     --from {from}`"
                );
            }
            let Some(mount) = mount.filter(|_| path.is_empty()) else {
                bail!(
                    "an imported tracker is placed with --mount, not --path (its files keep their \
                     own root): `newgit tracker create {name} --git --mount <dir> --from {from}`"
                );
            };
            // A local repository named relative to here, not to the project
            // root the fetch runs in.
            let from = match std::fs::canonicalize(&from) {
                Ok(local) => local.to_string_lossy().into_owned(),
                Err(_) => from,
            };
            let audience = audience.unwrap_or_else(|| "project-devs".to_owned());
            let outcome = manager.import_git_tracker(
                &name,
                &audience,
                &mount,
                &from,
                from_branch.as_deref(),
            )?;
            let root = manager.store().paths().project_root.clone();
            println!(
                "Imported `{name}`, a tracker in Git, at {}",
                display_path(&root, &outcome.path)
            );
            println!(
                "  history:   {} from {from}, unchanged (its `main` is {})",
                plural(outcome.commits, "commit"),
                short_rev(&outcome.main)
            );
            println!(
                "  mounted:   {}, joined as one commit ({}) on the project root",
                outcome.mount,
                short_rev(&outcome.view)
            );
            if outcome.submodules {
                println!(
                    "  note:      it has a .gitmodules, which Git does not read under a mount, so \
                     its submodules are not checked out"
                );
            }
            println!("  publish it with: newgit merge main");
            Ok(())
        }
        TrackerCommand::Create {
            name,
            audience,
            git: true,
            path,
            ..
        } => {
            // Checked here rather than by the parser, so that `--git --from
            // <tracker>` is told about the tracker first.
            if path.is_empty() {
                bail!(
                    "a tracker in Git is carved out of a directory: `newgit tracker create {name} \
                     --git --path <dir>`, or imported with `--git --mount <dir> --from \
                     <repository>`"
                );
            }
            let manager = manager_here()?;
            let audience = audience.unwrap_or_else(|| "project-devs".to_owned());
            let outcome = manager.create_git_tracker(&name, &audience, &path)?;
            let root = manager.store().paths().project_root.clone();
            println!(
                "Created `{name}`, a tracker in Git, at {}",
                display_path(&root, &outcome.path)
            );
            println!(
                "  history:   {} carved out of `{}` (each marked with its source, so nothing is rewritten)",
                plural(outcome.commits as usize, "commit"),
                outcome.source
            );
            if outcome.inherits_export {
                println!(
                    "  export:    inherits `{}`'s (`export = \"inherit\"`), so it ships wherever that does",
                    tracker_path(&outcome.source)
                );
            } else {
                println!(
                    "  export:    none: its audience is narrower than `{}`'s, so it ships nowhere until \
                     its definition says where (`newgit reference export`)",
                    tracker_path(&outcome.source)
                );
            }
            println!(
                "  commit to it with Git; newgit splits your commits into it when work leaves the machine"
            );
            Ok(())
        }
        TrackerCommand::Create {
            name,
            audience,
            storage,
            role,
            git: false,
            path,
            mount,
            from: Some(from),
            ..
        } => {
            if !path.is_empty() || mount.is_some() {
                bail!(
                    "a fork claims what its upstream claims, at its mount: leave out --path and \
                     --mount (`newgit tracker create {name} --from {from}`)"
                );
            }
            let manager = manager_here()?;
            let defined = |id: &str| {
                manager
                    .tracker_definitions()
                    .iter()
                    .chain(manager.carved_trackers())
                    .any(|d| d.name == id)
            };
            let upstream = match manager.resolve_tracker(&current_dir()?, &from) {
                Ok(upstream) if defined(&upstream) || !looks_like_repository(&from) => upstream,
                // A repository, not a tracker: that is an import.
                Ok(_) | Err(_) if looks_like_repository(&from) => bail!(
                    "`{from}` is a repository, not a tracker here: without --git, --from names a \
                     tracker to fork. To import a repository, add --git and --mount <dir> \
                     (`newgit tracker create {name} --git --mount <dir> --from {from}`)"
                ),
                Ok(upstream) => upstream,
                Err(error) => return Err(error.into()),
            };
            let root = manager.store().paths().project_root.clone();
            let storage = storage.as_deref().map(parse_storage).transpose()?;
            let outcome = manager.fork_tracker(
                &name,
                &upstream,
                audience.as_deref(),
                storage,
                role.as_deref(),
            )?;
            let upstream = tracker_path(&outcome.upstream);
            println!(
                "Forked `{upstream}` as `{name}`, a tracker outside Git, at {}",
                display_path(&root, &outcome.path)
            );
            println!(
                "  history:   starts at `{upstream}`'s `main`, {} ({}); nothing is copied",
                short_rev(&outcome.main),
                plural(outcome.commits, "commit")
            );
            println!(
                "  claims:    {}, as `{upstream}` does",
                outcome
                    .paths
                    .iter()
                    .map(|path| path.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            if outcome.upstream_role_added {
                println!(
                    "  role:      `{}`, which `{upstream}` now fills too, so an instance binds one of them",
                    outcome.role
                );
            } else {
                println!("  role:      `{}`, beside `{upstream}`", outcome.role);
            }
            println!(
                "  audience:  {}, and never wider than `{upstream}`'s, even if `from` is later \
                 dropped or changed: this client refuses it on every command and push, and \
                 `newgit serve` holds the fork to `{upstream}`'s audience",
                outcome.audience
            );
            println!(
                "  binding:   priority {}, so new instances keep binding what they did; \
                 bind it with `newgit tracker use {name}` or `spawn --use {name}`",
                outcome.priority
            );
            if outcome.storage == Storage::Remote {
                println!(
                    "  remote:    `newgit serve` starts its repo at `{upstream}`'s on its first \
                     sync; newgit.dev's Worker takes its history as uploaded, and only this \
                     client checks its audience there"
                );
            }
            println!("  commit the definition with Git; it is `access`'s, so an owner merges it");
            warn_graph(&manager_here()?);
            Ok(())
        }
        TrackerCommand::Create {
            name,
            audience,
            storage,
            role,
            git: false,
            ..
        } => {
            let manager = manager_here()?;
            let root = manager.store().paths().project_root.clone();
            let storage = parse_storage(storage.as_deref().unwrap_or("local"))?;
            let audience = audience.unwrap_or_else(|| "project-devs".to_owned());
            let outcome = match manager.create_tracker_in_role(
                &name,
                &audience,
                storage,
                role.as_deref(),
            ) {
                Ok(outcome) => outcome,
                Err(newgit_core::NewgitError::AlreadyExists(path)) => {
                    bail!(
                        "already exists at {} (resource templates can create the trackers they deposit into)",
                        display_path(&root, &path)
                    );
                }
                Err(err) => return Err(err.into()),
            };
            println!(
                "Created tracker `{name}` at {}",
                display_path(&root, &outcome.path)
            );
            if storage == Storage::Remote && audience != "public" {
                println!(
                    "  encrypted: its content is encrypted to its audience's SSH keys on GitHub \
                     before it leaves this machine, so the remote stores ciphertext (file names, \
                     sizes and commit metadata stay readable)"
                );
            }
            println!("  add paths with: newgit tracker track {name} <path>...");
            println!("  {REFERENCE_POINTER}");
            warn_graph(&manager_here()?);
            Ok(())
        }
        TrackerCommand::Track { tracker, paths } => {
            if paths.is_empty() {
                bail!("provide at least one path to track");
            }
            let manager = manager_here()?;
            let outcome = manager.track_paths(&tracker, &paths)?;
            println!("Updated tracker `{tracker}` at {}", outcome.path);
            println!(
                "  tracking: {}",
                outcome
                    .added_paths
                    .iter()
                    .map(|path| path.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            if outcome.ignored_patterns.is_empty() {
                println!("  .gitignore: paths already ignored");
            } else {
                println!(
                    "  .gitignore: added {} (tracker-owned paths stay out of source history)",
                    outcome.ignored_patterns.join(", ")
                );
            }
            if outcome.seedable {
                println!(
                    "  seed it from what is already here: \
                     newgit tracker capture {tracker} --from-store"
                );
            } else {
                println!("  capture content with: newgit tracker capture {tracker}");
            }
            Ok(())
        }
        TrackerCommand::Remove { name } => {
            // Removing a fork is one way to fix one that needs it.
            let manager = BranchManager::open_to_repair(context_here()?.store)?;
            let outcome = manager.remove_tracker(&name)?;
            println!(
                "Removed tracker `{name}`: {} deleted",
                manager.store().relative_to_root(&outcome.path)
            );
            if outcome.gitignore_removed.is_empty() {
                println!("  .gitignore: nothing to remove (no paths were ever tracked)");
            } else {
                println!(
                    "  .gitignore: removed {}",
                    outcome.gitignore_removed.join(", ")
                );
            }
            if !outcome.workspaces_cleared.is_empty() {
                println!(
                    "  .git/info/exclude: cleared in {}",
                    outcome
                        .workspaces_cleared
                        .iter()
                        .map(|name| format!("`{name}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            println!(
                "  content: its history in .newgit/local/trackers.git is left in place and is \
                 now unreferenced; `newgit cleanup` reclaims it once nothing else (a checkpoint \
                 that captured it) still pins a rev"
            );
            Ok(())
        }
        TrackerCommand::List { json } => {
            let context = context_here()?;
            let current = context.current_branch.clone();
            // Opened to repair: what needs fixing is listed, not refused.
            let manager = BranchManager::open_to_repair(context.store)?;
            if !json {
                warn_gitignore(&manager);
                warn_graph(&manager);
            }
            let dropped = current
                .as_deref()
                .and_then(|name| manager.store().find_branch(name).ok())
                .map(|branch| branch.dropped);
            let definitions: Vec<&TrackerDefinition> = std::iter::once(manager.root_tracker())
                .chain(manager.carved_trackers())
                .chain(manager.tracker_definitions())
                .collect();
            if json {
                // What a spawn with no `--use`/`--drop` would leave out. A
                // project whose defaults cannot be met (a required role no
                // tracker fills by default) reports no defaults.
                let default_dropped = manager
                    .choose_binding(&newgit_core::manager::BindingChoice::default())
                    .ok();
                let root = manager.root_tracker().name.clone();
                let trackers: Vec<_> = definitions
                    .iter()
                    .map(|definition| {
                        // `root` and `access` are always bound.
                        let selectable = definition.name != root
                            && definition.name != newgit_core::tracker::ACCESS_TRACKER;
                        let default_bound = match &default_dropped {
                            _ if !selectable => Some(true),
                            Some(dropped) => Some(!dropped.contains(&definition.name)),
                            None => None,
                        };
                        // Named as `--use`/`--drop` take them: `t3code/repos`.
                        let path = newgit_core::tracker::tracker_path;
                        serde_json::json!({
                            "name": path(&definition.name),
                            "parent": definition.parent.as_deref().map(path),
                            "paths": definition.paths,
                            "git": definition.git,
                            "encrypted": definition.encrypted_to_audience(),
                            "role": definition.role,
                            "priority": definition.priority,
                            "from": definition.from.as_deref().map(path),
                            "requires": definition
                                .requires
                                .iter()
                                .map(|name| path(name))
                                .collect::<Vec<_>>(),
                            "selectable": selectable,
                            "default_bound": default_bound,
                            "bound": dropped
                                .as_ref()
                                .map(|dropped| !dropped.contains(&definition.name)),
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "instance": current,
                        "trackers": trackers,
                        "problems": manager
                            .fork_problems()
                            .iter()
                            .map(|(name, why)| serde_json::json!({
                                "tracker": newgit_core::tracker::tracker_path(name),
                                "problem": why,
                            }))
                            .collect::<Vec<_>>(),
                    }))?
                );
                return Ok(());
            }
            // A tree by ownership: each tracker under the tracker whose paths
            // hold its own — root at the top, carved trackers and those outside Git
            // beneath whatever they were carved from.
            let parent_of = |child: &TrackerDefinition| -> Option<String> {
                if child.owns_everything() {
                    return None;
                }
                let path = child.paths.first()?;
                definitions
                    .iter()
                    .filter(|other| other.name != child.name)
                    .filter_map(|other| {
                        other
                            .paths
                            .iter()
                            .filter(|owned| {
                                owned.as_str() == "."
                                    || (*owned != path && path.starts_with(owned.as_str()))
                            })
                            .map(|owned| {
                                if owned.as_str() == "." {
                                    0
                                } else {
                                    owned.as_str().len()
                                }
                            })
                            .max()
                            .map(|depth| (depth, other.name.clone()))
                    })
                    .max()
                    .map(|(_, name)| name)
                    .or_else(|| Some(manager.root_tracker().name.clone()))
            };
            let mut ordered: Vec<(usize, &TrackerDefinition)> = Vec::new();
            fn walk<'a>(
                name: &str,
                depth: usize,
                definitions: &[&'a TrackerDefinition],
                parent_of: &dyn Fn(&TrackerDefinition) -> Option<String>,
                out: &mut Vec<(usize, &'a TrackerDefinition)>,
            ) {
                let Some(definition) = definitions.iter().find(|d| d.name == name) else {
                    return;
                };
                out.push((depth, definition));
                let mut children: Vec<&&TrackerDefinition> = definitions
                    .iter()
                    .filter(|child| parent_of(child).as_deref() == Some(name))
                    .collect();
                children.sort_by_key(|child| (!child.git, child.name.clone()));
                for child in children {
                    walk(&child.name, depth + 1, definitions, parent_of, out);
                }
            }
            walk(
                &manager.root_tracker().name,
                0,
                &definitions,
                &parent_of,
                &mut ordered,
            );
            // A tracker with no paths sits nowhere in the ownership tree, but
            // it is still a tracker `--use` accepts: list it after the tree.
            let mut pathless: Vec<&TrackerDefinition> = definitions
                .iter()
                .filter(|definition| !ordered.iter().any(|(_, d)| d.name == definition.name))
                .copied()
                .collect();
            pathless.sort_by_key(|definition| (definition.role.clone(), definition.name.clone()));
            ordered.extend(pathless.into_iter().map(|definition| (0, definition)));
            // As `ls` lists a directory: what is here, not the whole tree.
            let here = manager.tracker_at(&current_dir()?);
            if here != manager.root_tracker().name {
                let below = format!("{here}{ID_SEPARATOR}");
                ordered.retain(|(_, definition)| {
                    definition.name == here || definition.name.starts_with(&below)
                });
                let top = ordered.iter().map(|(depth, _)| *depth).min().unwrap_or(0);
                for (depth, _) in &mut ordered {
                    *depth -= top;
                }
            }
            // Whom each claim of a tracker in Git inside a deeper mount
            // loses to: it owns nothing there, and the list says so.
            let every: Vec<TrackerDefinition> = definitions
                .iter()
                .map(|definition| (*definition).clone())
                .collect();
            let rows: Vec<_> = ordered
                .iter()
                .map(|(depth, definition)| {
                    let mark = match &dropped {
                        Some(dropped) if dropped.contains(&definition.name) => "- ",
                        Some(_) => "* ",
                        None => "",
                    };
                    let name = relative_to(&here, &definition.name);
                    let name = format!("{mark}{}{name}", "  ".repeat(*depth));
                    let in_git = if definition.git { "yes" } else { "no" };
                    let mut role = definition.role.clone().unwrap_or_else(|| "-".to_owned());
                    if definition.priority != 0 {
                        role.push_str(&format!(" ({})", definition.priority));
                    }
                    let mut audience = match &definition.maintainers {
                        Some(maintainers) if maintainers != &definition.audience => {
                            format!("{} (maintained by {maintainers})", definition.audience)
                        }
                        _ => definition.audience.clone(),
                    };
                    // Said for every tracker whose content is encrypted
                    // before it leaves this machine (#338).
                    if definition.encrypted_to_audience() {
                        audience.push_str(", encrypted");
                    }
                    let mut paths = if definition.owns_everything() {
                        "(everything no other tracker claims)".to_owned()
                    } else if definition.paths.is_empty() {
                        pathless_summary(&manager, definition)
                    } else {
                        let unreached = newgit_core::tracker::unreached_claims(&every, definition);
                        definition
                            .paths
                            .iter()
                            .map(
                                |path| match unreached.iter().find(|(claim, _)| *claim == path) {
                                    Some((_, mount)) => format!(
                                        "{path} (inside `{}`'s mount: not this tracker's)",
                                        newgit_core::tracker::tracker_path(&mount.name)
                                    ),
                                    None => path.to_string(),
                                },
                            )
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    if let Some(from) = &definition.from {
                        paths.push_str(&format!(
                            " (a fork of `{}`)",
                            newgit_core::tracker::tracker_path(from)
                        ));
                    }
                    (
                        name,
                        in_git.to_owned(),
                        role,
                        format!("{:?}", definition.storage).to_lowercase(),
                        audience,
                        paths,
                    )
                })
                .collect();
            let name_width = column_width(rows.iter().map(|r| r.0.len()), "NAME");
            let git_width = column_width(rows.iter().map(|r| r.1.len()), "GIT");
            let role_width = column_width(rows.iter().map(|r| r.2.len()), "ROLE");
            let storage_width = column_width(rows.iter().map(|r| r.3.len()), "STORAGE");
            let audience_width = column_width(rows.iter().map(|r| r.4.len()), "AUDIENCE");
            println!(
                "{:<name_width$} {:<git_width$} {:<role_width$} {:<storage_width$} {:<audience_width$} PATHS",
                "NAME", "GIT", "ROLE", "STORAGE", "AUDIENCE"
            );
            for (name, in_git, role, storage, audience, paths) in &rows {
                println!(
                    "{name:<name_width$} {in_git:<git_width$} {role:<role_width$} {storage:<storage_width$} {audience:<audience_width$} {paths}"
                );
            }
            if let Some(current) = &current {
                println!(
                    "\n* = bound in `{current}`, - = dropped (`newgit tracker use|drop <tracker>`)"
                );
            }
            // What stops every other command until it is fixed.
            for (name, why) in manager.fork_problems() {
                eprintln!(
                    "\nnewgit: `{}` needs fixing: {why}",
                    newgit_core::tracker::tracker_path(name)
                );
            }
            Ok(())
        }
        // `conflicts_with` guarantees no instance was given here.
        TrackerCommand::Capture {
            tracker,
            from_store: true,
            ..
        } => {
            let manager = manager_here()?;
            let report = manager.seed_tracker_from_store(&tracker)?;
            let note = if report.changed {
                ""
            } else {
                " (its `main` unchanged)"
            };
            println!(
                "Seeded `{tracker}` @ {} ({}) from the store repo{note}",
                report.rev,
                files_label(report.files)
            );
            for path in &report.missing_paths {
                eprintln!("warning: tracker `{tracker}` owns `{path}`, which is not on disk here");
            }
            println!("  new instances get this content: newgit spawn <name>");
            Ok(())
        }
        TrackerCommand::Capture {
            tracker, instance, ..
        } => {
            let (manager, instance) = manager_and_instance(instance)?;
            let report = manager.capture_tracker(&instance, &tracker)?;
            let note = if report.changed { "" } else { " (unchanged)" };
            println!(
                "Captured `{tracker}` @ {} ({}){note} for `{instance}`",
                report.rev,
                files_label(report.files)
            );
            println!("  merge with: newgit tracker merge {tracker}");
            Ok(())
        }
        TrackerCommand::Merge { tracker, instance } => {
            let (manager, instance) = manager_and_instance(instance)?;
            let outcome = manager.merge_tracker(&instance, &tracker)?;
            println!(
                "Merged `{}` @ {} from `{instance}` into its `main`",
                outcome.tracker, outcome.rev
            );
            if let Some(project) = &outcome.published {
                println!("  remote:   `main` moved on {project} too");
            }
            if let Some(capped) = &outcome.capped {
                println!("  served narrower than defined: {capped}");
            }
            Ok(())
        }
        TrackerCommand::Checkout {
            tracker,
            instance,
            rev,
        } => {
            let (manager, instance) = manager_and_instance(instance)?;
            let report = manager.checkout_tracker(&instance, &tracker, rev.as_deref())?;
            println!(
                "Checked out `{tracker}` @ {} ({}) for `{instance}`",
                report.rev,
                files_label(report.files)
            );
            if let Some(safety) = report.safety_rev {
                println!("  previous content saved @ {safety}; check it out with --rev");
            }
            Ok(())
        }
        TrackerCommand::Use { tracker, instance } => {
            let (manager, instance) = manager_and_instance(instance)?;
            let change = manager.use_tracker(&instance, &tracker)?;
            let tracker = tracker_path(&tracker);
            if change.already {
                println!("`{tracker}` is already bound in `{instance}`");
                return Ok(());
            }
            println!("Bound `{tracker}` in `{instance}`");
            for other in &change.replaced {
                println!("  dropped `{other}`, which filled the same role");
            }
            print_parked(&change.parked);
            for other in &change.brought {
                let other = tracker_path(other);
                println!("  bound `{other}` too: it goes with `{tracker}`");
            }
            if !change.started.is_empty() {
                println!("  bound what it brings: {}", change.started.join(", "));
            }
            print_resumed(&change.resumed);
            print_rebuilt(&change.rebuilt);
            print_started(&change.autostarted);
            if change.restored_stash {
                println!("  its uncommitted work, stashed when it was dropped, is back");
            }
            if change.files > 0 && change.seeded {
                println!(
                    "  {} put in place from its main",
                    plural(change.files, "file")
                );
            } else if change.files > 0 {
                println!("  {} restored", plural(change.files, "file"));
            }
            print_stale_render(&change.stale);
            Ok(())
        }
        TrackerCommand::Drop {
            tracker,
            instance,
            stash,
            discard,
        } => {
            use newgit_core::manager::Uncommitted;
            let (manager, instance) = manager_and_instance(instance)?;
            let how = match (stash, discard) {
                (true, _) => Uncommitted::Stash,
                (_, true) => Uncommitted::Discard,
                _ => Uncommitted::Refuse,
            };
            let change = manager.drop_tracker(&instance, &tracker, how)?;
            let tracker = tracker_path(&tracker);
            if change.already {
                println!("`{tracker}` is already dropped from `{instance}`");
                return Ok(());
            }
            println!("Dropped `{tracker}` from `{instance}`");
            for child in &change.children {
                let child = tracker_path(child);
                println!("  dropped `{child}` too: it exists only in `{tracker}`");
            }
            print_parked(&change.parked);
            print_rebuilt(&change.rebuilt);
            if change.stashed {
                println!(
                    "  its uncommitted work is stashed; `newgit tracker use {tracker}` brings it back"
                );
            }
            if let Some(checkpoint) = &change.checkpoint {
                println!(
                    "  its uncommitted work was discarded after checkpoint {checkpoint} (`newgit undo` gets it back)"
                );
            }
            if let Some(rev) = &change.captured {
                println!(
                    "  its content was captured first ({rev}); `newgit tracker use {tracker}` brings it back"
                );
            }
            print_stale_render(&change.stale);
            Ok(())
        }
        TrackerCommand::Pull {
            tracker,
            instance,
            keep_mine,
        } => {
            let (manager, instance) = manager_and_instance(instance)?;
            if keep_mine {
                let kept = manager.pull_tracker_keep_mine(&instance, &tracker)?;
                match &kept.main {
                    Some(main) => println!("Pulled `{tracker}`'s `main` ({main}) for `{instance}`"),
                    None => println!("`{tracker}` has no `main` yet, so there was nothing to pull"),
                }
                if kept.rev == kept.main.clone().unwrap_or_default() {
                    println!(
                        "  your files ({}) were already what `main` has; nothing to put back",
                        kept.mine
                    );
                } else {
                    println!(
                        "  put your version ({}) back on top as {}: {} REPLACED `main`'s, and \
                         files only `main` added stay",
                        kept.mine,
                        kept.rev,
                        plural(kept.files, "file")
                    );
                    for path in &kept.deleted {
                        println!(
                            "  deleted `{path}` again: you deleted it since {}",
                            kept.mine
                        );
                    }
                    if kept.base.is_none() && kept.main.is_some() {
                        println!(
                            "  your version and `main` share no rev, so newgit cannot tell a \
                             file you deleted from one `main` added: any file you deleted is \
                             BACK from `main`. Delete it again and capture before merging"
                        );
                    }
                    println!("  `newgit tracker merge {tracker}` publishes it");
                }
                return Ok(());
            }
            let outcome = manager.pull_tracker(&instance, &tracker)?;
            let deposit_only = tracker_is_deposit_only(&manager, &outcome.name);
            println!(
                "Pulled {} for `{instance}`",
                bind_line(&outcome, deposit_only)
            );
            Ok(())
        }
        TrackerCommand::AllowPlaintext { paths } => {
            let manager = manager_here()?;
            let released = manager.allow_plaintext(&paths)?;
            for path in &released {
                println!("Released `{path}` on this machine");
            }
            for path in &paths {
                let folded = newgit_core::tracker_repo::fold_path(
                    path.trim_start_matches("./").trim_end_matches('/'),
                );
                let matched = released.iter().any(|held| {
                    let held = newgit_core::tracker_repo::fold_path(held);
                    folded.is_empty()
                        || folded == "."
                        || held == folded
                        || held
                            .strip_prefix(folded.as_str())
                            .is_some_and(|rest| rest.starts_with('/'))
                });
                if !matched {
                    println!(
                        "`{path}` was not held back on this machine, nor any file under it (it \
                         never held encrypted content here, or was released already)"
                    );
                }
            }
            if !released.is_empty() {
                println!(
                    "  Whatever tracker claims it now may capture, commit, and send it \
                     unencrypted. What was encrypted before stays encrypted on the remote; what \
                     goes there from now on, anyone who can read where it goes reads, and so does \
                     whoever runs the remote. Capturing it encrypted again holds it back again"
                );
            }
            Ok(())
        }
    }
}

fn status(name: Option<&str>, path_only: bool, json: bool) -> Result<()> {
    let context = context_here()?;
    if path_only {
        return workspace_path(context, name);
    }
    let manager = BranchManager::open(context.store)?;
    if json {
        return status_json(&manager, name);
    }
    let current_branch = context.current_branch.as_deref();
    // The remote is asked first and answered last: its round trip runs
    // alongside the local work instead of after it.
    std::thread::scope(|scope| {
        let asked = scope.spawn(|| ask_remote_state(&manager));
        let shown = status_table(&manager, name, current_branch)?;
        let asked = asked
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        if shown {
            remote_state_notes(asked);
        }
        Ok(())
    })
}

/// `status`'s table and what follows it. Whether it showed any instance:
/// with none, nothing more is said.
fn status_table(
    manager: &BranchManager,
    name: Option<&str>,
    current_branch: Option<&str>,
) -> Result<bool> {
    warn_gitignore(manager);
    warn_graph(manager);
    // Only the instance asked about is checked, not every one (#276).
    let reports = manager.statuses_of(name)?;
    if let Some(name) = name
        && reports.is_empty()
    {
        bail!("no branch instance named `{name}`");
    }

    if reports.is_empty() {
        println!("No branch instances yet. Create one with `newgit spawn <name>`.");
        return Ok(false);
    }

    let name_width = column_width(reports.iter().map(|r| r.branch.name.len() + 2), "NAME");
    let source_width = column_width(reports.iter().map(|r| source_column(r).len()), "SOURCE");
    let statuses_col: Vec<String> = reports.iter().map(status_column).collect();
    let status_width = column_width(statuses_col.iter().map(String::len), "STATUS");
    let tracker_width = column_width(reports.iter().map(|r| tracker_column(r).len()), "TRACKERS");
    let resource_width = column_width(
        reports.iter().map(|r| resource_column(r).len()),
        "RESOURCES",
    );

    println!(
        "{:<name_width$} {:<source_width$} {:<status_width$} {:<tracker_width$} {:<resource_width$} WORKSPACE",
        "NAME", "SOURCE", "STATUS", "TRACKERS", "RESOURCES"
    );
    let (mut any_never_pulled, mut any_diverged, mut any_base_drift) = (false, false, false);
    for (report, workspace_status) in reports.iter().zip(&statuses_col) {
        let marker = if current_branch == Some(report.branch.name.as_str()) {
            "* "
        } else {
            "  "
        };
        any_never_pulled |= report.trackers.iter().any(|tracker| tracker.never_pulled());
        any_diverged |= report.trackers.iter().any(|tracker| tracker.diverged());
        any_base_drift |= report.base.as_ref().is_some_and(|base| base.ahead > 0);
        println!(
            "{marker}{:<width$} {:<source_width$} {workspace_status:<status_width$} {:<tracker_width$} {:<resource_width$} {}",
            report.branch.name,
            source_column(report),
            tracker_column(report),
            resource_column(report),
            report.branch.workspace_path,
            width = name_width - 2,
        );
    }
    for report in reports
        .iter()
        .filter(|report| report.workspace_exists && !report.readiness.is_ready())
    {
        println!("\n`{}` is not ready:", report.branch.name);
        for problem in &report.readiness.problems {
            println!("  - {problem}");
        }
    }
    for report in reports
        .iter()
        .filter(|report| !report.workspace_exists && report.branch.evicted.is_none())
    {
        let name = &report.branch.name;
        let from = match manager.rebuild_checkpoint(&report.branch) {
            Some(checkpoint) => format!(
                "from {}, its latest checkpoint ({}); what was written after it does not \
                 come back",
                checkpoint.id,
                checkpoint.created_at.format("%Y-%m-%d %H:%M UTC")
            ),
            None => format!(
                "from branch `{}`, since it has no checkpoint; what was never committed into \
                 the store does not come back",
                report.branch.source_ref
            ),
        };
        println!(
            "\n`{name}`'s workspace was deleted. `newgit start {name}` stops whatever still runs \
             from the deleted directory and rebuilds it {from}. `newgit remove {name}` removes \
             the instance instead."
        );
    }
    for report in &reports {
        let disposed = manager.evicted_disposed(&report.branch);
        if !disposed.is_empty() {
            println!(
                "\n`{}` is evicted; dropped as disposable, for its build to refill: {}",
                report.branch.name,
                disposed
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    for report in &reports {
        let notices = manager.saved_copy_notices(&report.branch);
        if !notices.is_empty() {
            println!(
                "\n`{}` has work kept aside, in no checkpoint:",
                report.branch.name
            );
            for notice in notices {
                println!("  - {notice}");
            }
        }
    }
    for report in reports
        .iter()
        .filter(|report| report.workspace_exists && report.readiness.is_starting())
    {
        println!("\n`{}` is still starting:", report.branch.name);
        for starting in &report.readiness.starting {
            println!("  - {}", starting.message());
        }
    }
    if any_never_pulled {
        println!(
            "\n^ = its `main` has content this instance never pulled; catch up with `newgit tracker pull <tracker> [instance]`"
        );
    }
    if any_diverged {
        println!(
            "\n~ = differs from its `main`; `newgit tracker pull` takes `main` (auto-saves current), `newgit tracker merge` makes this instance's content `main`"
        );
    }
    if any_base_drift {
        println!(
            "\n`main +N` = the base has N commits this instance branched before; read fresh \
             from the store's own branches on every `status`, so it is only as current as the \
             store's last `git -C {} fetch` of upstream",
            manager.store().paths().project_root
        );
    }
    Ok(true)
}

/// Which project was asked, and what it answered.
type AskedState = Option<(
    String,
    newgit_core::Result<newgit_core::remote::RemoteState>,
)>;

/// What the project's remote has not written down yet, as `status` asks it:
/// within seconds, and `None` with no remote to ask.
fn ask_remote_state(manager: &BranchManager) -> AskedState {
    let link = manager.remote_link()?;
    let asked = link
        .connect(newgit_core::remote::Acting::Login)
        .and_then(|client| client.state(&link.project, true));
    Some((link.project.clone(), asked))
}

/// What the project's remote has not written down yet, and webhook pulls
/// waiting, failing, or refused: said only when there is something, so
/// "not written yet" never reads as "out of date" (docs/design/anchoring.md).
/// Not logged in, it says nothing.
fn remote_state_notes(asked: AskedState) {
    let Some((project, asked)) = asked else {
        return;
    };
    match asked {
        Ok(state) => {
            let notes = state.notes();
            if !notes.is_empty() {
                println!("\nOn {project}:");
                for note in notes {
                    println!("  {note}");
                }
            }
        }
        Err(newgit_core::NewgitError::NotLoggedIn(_)) => {}
        Err(error) => println!(
            "\nOn {project}: the remote did not say what it has not written down yet ({error})"
        ),
    }
}

/// `status --json`: each instance's health and the lines `status` prints
/// under it, without the table's decoration or the remote's notes.
fn status_json(manager: &BranchManager, name: Option<&str>) -> Result<()> {
    let mut reports = manager.statuses()?;
    if let Some(name) = name {
        reports.retain(|report| report.branch.name == name || report.branch.slug == name);
        if reports.is_empty() {
            bail!("no branch instance named `{name}`");
        }
    }
    let instances = reports
        .iter()
        .map(|report| {
            serde_json::json!({
                "name": report.branch.name,
                "workspace": report.branch.workspace_path,
                "status": health(report),
                // A deleted workspace's one problem names the command that
                // rebuilds it; an evicted one is not a problem.
                "problems": if report.workspace_exists || report.branch.evicted.is_none() {
                    report.readiness.problems.clone()
                } else {
                    Vec::new()
                },
                "starting": if report.workspace_exists {
                    starting_json(&report.readiness)
                } else {
                    serde_json::json!([])
                },
            })
        })
        .collect::<Vec<_>>();
    println!("{}", serde_json::json!({ "instances": instances }));
    Ok(())
}

/// An instance's state in one word or two, as the STATUS column starts.
fn health(report: &InstanceReport) -> &'static str {
    if report.branch.evicted.is_some() {
        "evicted"
    } else if !report.workspace_exists {
        "ws-missing"
    } else if !report.readiness.is_ready() {
        "not ready"
    } else if report.readiness.is_starting() {
        "starting"
    } else {
        "ready"
    }
}

fn status_column(report: &InstanceReport) -> String {
    let health = health(report);
    if report.branch.evicted.is_some() || !report.workspace_exists {
        return health.to_owned();
    }
    let health = if report.branch.private {
        format!("{health}, private")
    } else {
        health.to_owned()
    };
    match &report.base {
        Some(BaseReport { base_ref, ahead }) if *ahead > 0 => {
            format!("{health}, {base_ref} +{ahead}")
        }
        _ => health,
    }
}

/// One instance's workspace path on stdout and nothing else, so a script can
/// say `W=$(newgit status auth-refactor --path)` instead of parsing a table
/// or reading the binding record. Warnings still go to stderr.
fn workspace_path(context: Context, name: Option<&str>) -> Result<()> {
    let name = name
        .map(ToOwned::to_owned)
        .or_else(|| context.current_branch.clone())
        .context("--path needs an instance: name one, or run from inside a workspace")?;
    let branch = context.store.find_branch(&name)?;
    if !branch.workspace_path.is_dir() {
        eprintln!(
            "warning: `{}` has no workspace at {}; re-create it with `newgit spawn {}` after \
             `newgit cleanup`",
            branch.name, branch.workspace_path, branch.name
        );
    }
    println!("{}", branch.workspace_path);
    Ok(())
}

fn checkpoint(instance: Option<String>, message: Option<&str>) -> Result<()> {
    let (manager, instance) = manager_and_instance(instance)?;
    let outcome = manager.checkpoint(&instance, message)?;
    print_warnings(&outcome.warnings);

    let record = &outcome.record;
    let quoted = record
        .message
        .as_deref()
        .map(|message| format!(" (\"{message}\")"))
        .unwrap_or_default();
    println!("Checkpoint {} for `{instance}`{quoted}", record.id);
    let dirty = if record.source.dirty_rev.is_some() {
        " + uncommitted changes"
    } else {
        ""
    };
    println!("  source:   {}{dirty}", short_rev(&record.source.head_rev));
    for tracker in &record.tracker_states {
        println!(
            "  tracker:  {} @ {}",
            tracker.name,
            tracker.content_rev.as_deref().unwrap_or("—")
        );
    }
    for resource in &record.resource_states {
        let state = resource.state_ref.as_deref().unwrap_or("—");
        let running = if resource.was_running {
            " (running)"
        } else {
            ""
        };
        // The checkpoint half of this pair just ran; the restore half has
        // not, and won't until someone needs it or asks `--verify` to prove
        // it early. Say so on the line it would otherwise look identical to
        // a proven one.
        let unproven = if resource.restore_exercisable && !resource.restore_proven {
            " — restore never exercised"
        } else {
            ""
        };
        println!(
            "  resource: {} [{}] {state}{running}{unproven}",
            resource.name, resource.mode
        );
    }
    if !outcome.degraded.is_empty() {
        println!(
            "  degraded: {} not captured (not up); an undo to this checkpoint leaves them as they are",
            outcome
                .degraded
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if let Some(link) = manager.remote_link() {
        match &outcome.sync_error {
            None if outcome.left_out.is_empty() => {
                println!("  remote:   synced to {}", link.project)
            }
            None => println!(
                "  remote:   synced to {}, without {} (the warning above says why)",
                link.project,
                outcome
                    .left_out
                    .iter()
                    .map(|name| format!("`{name}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Some(_) if outcome.sync_refused => {
                println!("  remote:   not synced: refused (the warning above says why)")
            }
            Some(_) => println!("  remote:   not synced (the warning above says why)"),
        }
    }
    println!("  undo with: newgit undo {instance}");
    // Saved here, and kept; but what was asked (a checkpoint the remote
    // has) was refused for a reason only the developer can settle, and an
    // agent reads the exit code, not the warning.
    if outcome.sync_refused {
        bail!(
            "checkpoint {} is saved on this machine, but newgit refused to send it to the \
             remote (the warning above says why)",
            record.id
        );
    }
    Ok(())
}

/// Whatever this prints to stdout would reach the pushing Git as protocol,
/// so everything here goes to stderr, which Git shows the pusher as is.
fn push_receive_pack(store: &Utf8Path, instance: &str, repository: &Utf8Path) -> Result<()> {
    use std::os::unix::process::CommandExt as _;

    let manager = BranchManager::open(MetadataStore::at(store))?;
    let outbox = manager.serve_push(instance)?;
    if outbox != repository {
        bail!("asked to receive into {repository}, but this workspace's outbox is {outbox}");
    }
    let hooks = outbox.join("hooks");
    // git-locale: the pusher reads this Git's messages, so it keeps the
    // pusher's locale: a developer's `git push` gets their language, and a
    // push newgit makes already carries `LC_ALL=C` from `git::command()`.
    // newgit reads nothing of it here (it replaces this process).
    let error = std::process::Command::new("git")
        .args(["-c", &format!("core.hooksPath={hooks}"), "receive-pack"])
        .arg(outbox.as_str())
        .env("NEWGIT_PUSH_INSTANCE", instance)
        .exec();
    Err(error).context("could not run `git receive-pack`")
}

/// A push to an export target's remote in a workspace. Advise, don't
/// redirect: say where the push goes instead, since newgit exports the
/// branch there itself.
fn refuse_export_push(store: &Utf8Path, instance: &str, target: &str) -> Result<()> {
    let manager = BranchManager::open(MetadataStore::at(store))?;
    if instance == newgit_core::manager::PROJECT_ROOT_INSTANCE {
        bail!(
            "newgit: `{target}` is an export target: newgit pushes there itself, composed from \
             the trackers `{target}` ships. A push straight to it could carry trackers it \
             withholds.\n\
             newgit: `git push origin main` merges and exports."
        );
    }
    let branch = manager.store().find_branch(instance)?.source_ref;
    bail!(
        "newgit: `{target}` is an export target: newgit pushes this branch there itself, \
         composed from the trackers `{target}` ships. A push straight to it would skip the \
         checkpoint and could carry trackers it withholds.\n\
         newgit: push with `git push origin {branch}`, then open a pull request with `gh pr \
         create`."
    )
}

/// A push from the project root: a refused merge fails it with its own
/// message. Once the merge has landed, an export that failed still fails the
/// push, because it did not do all it was asked to, and says what to rerun.
fn push_project_root(manager: &BranchManager, updates: &[RefUpdate]) -> Result<()> {
    use newgit_core::manager::TrackerMergeAction;
    let outcome = manager.receive_project_push(updates)?;
    if let Some(merge) = &outcome.merge {
        print_warnings(&merge.warnings);
        let moved: Vec<String> = merge
            .trackers
            .iter()
            .filter(|merge| merge.action != TrackerMergeAction::Unchanged)
            .map(|merge| tracker_path(&merge.tracker))
            .collect();
        if moved.is_empty() {
            println!("newgit: `main` already has this");
        } else {
            println!("newgit: merged into `main` ({})", moved.join(", "));
        }
        if let Some(note) = &merge.project_root {
            println!("newgit: {note}");
        }
    }
    let mut failed = Vec::new();
    for export in &outcome.exports {
        match &export.result {
            Ok(exported) => println!(
                "newgit: exported to `{}` ({}, branch {})",
                export.target, exported.url, exported.target.branch
            ),
            Err(error) => {
                eprintln!("newgit: the export to `{}` failed: {error}", export.target);
                failed.push(export.target.as_str());
            }
        }
    }
    let mut tags_failed = Vec::new();
    for tag in &outcome.tags {
        let done = "tagged";
        match &tag.remote {
            Ok(()) => println!("newgit: {done} `{}` on the remote", tag.name),
            Err(error) => {
                eprintln!("newgit: tag `{}` was refused: {error}", tag.name);
                tags_failed.push(tag.name.as_str());
                continue;
            }
        }
        for (target, result) in &tag.targets {
            match result {
                Ok(true) => println!("newgit: {done} `{}` on `{target}`", tag.name),
                Ok(false) => {}
                Err(error) => {
                    eprintln!(
                        "newgit: tag `{}` did not reach `{target}`: {error}",
                        tag.name
                    );
                    tags_failed.push(tag.name.as_str());
                }
            }
        }
    }
    if !tags_failed.is_empty() {
        tags_failed.dedup();
        bail!(
            "newgit: the push is not finished: {} did not go everywhere. What did go stays; \
             `git push` the tag again once the reason above is dealt with.",
            tags_failed
                .iter()
                .map(|tag| format!("tag `{tag}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
    if failed.is_empty() {
        return Ok(());
    }
    let rerun: Vec<String> = failed
        .iter()
        .map(|target| format!("`newgit export --remote {target}`"))
        .collect();
    bail!(
        "newgit: the push is not finished: `main` has the merge, and it stays, but {} did not \
         get it. Rerun {}, or `git push` again.",
        failed
            .iter()
            .map(|target| format!("`{target}`"))
            .collect::<Vec<_>>()
            .join(", "),
        rerun.join(" and ")
    )
}

fn push_pre_receive(instance: &str) -> Result<()> {
    let mut updates = Vec::new();
    for line in std::io::stdin().lines() {
        let line = line.context("could not read the pushed refs")?;
        if let Some(update) = RefUpdate::parse(&line) {
            updates.push(update);
        }
    }
    let admitting = std::env::var("NEWGIT_ADMITTING")
        .ok()
        .filter(|dir| !dir.is_empty())
        .map(Utf8PathBuf::from);

    let manager = manager_here()?;
    if instance == newgit_core::manager::PROJECT_ROOT_INSTANCE {
        return push_project_root(&manager, &updates);
    }
    println!("newgit: checkpointing `{instance}` before publishing this push");
    let outcome = manager.receive_push(instance, &updates, admitting.as_deref())?;
    print_warnings(&outcome.checkpoint.warnings);
    println!(
        "newgit: checkpoint {} taken; published to {} ({})",
        outcome.checkpoint.record.id, outcome.remote, outcome.url
    );
    println!("newgit: undo the workspace with `newgit undo {instance}` (a push cannot be undone)");
    for export in &outcome.exports {
        match &export.result {
            Ok(exported) => {
                let without = if exported.withheld.is_empty() || exported.same_commits {
                    String::new()
                } else {
                    format!(
                        " without {}, so its commits there are not these ones",
                        exported.withheld.join(", ")
                    )
                };
                let next = if !export.holds_work {
                    // Only here from an earlier push: brought up to date with
                    // a branch whose work there was taken away.
                    "nothing of this push ships there now, so it is no place for a pull \
                     request"
                        .to_owned()
                } else if !export.gh_resolved {
                    // `gh` resolves no target here: the work belongs to
                    // several, so each is named.
                    format!(
                        "open a pull request there with `gh pr create -R {} --head {}`",
                        export.repo, export.branch
                    )
                } else if exported.same_commits {
                    "`gh pr create` opens a pull request there".to_owned()
                } else {
                    format!(
                        "open a pull request with `gh pr create --head {}`",
                        export.branch
                    )
                };
                let replaced = if exported.replaced { REPLACED } else { "" };
                println!(
                    "newgit: exported `{}` to `{}` ({}){without}{replaced}; {next}",
                    export.branch, export.target, export.url
                );
            }
            Err(error) if export.target.is_empty() => {
                println!("newgit: warning: this branch was not exported: {error}");
            }
            Err(error) => println!(
                "newgit: warning: `{}` was not exported to `{}`: {error}",
                export.branch, export.target
            ),
        }
    }
    Ok(())
}

fn checkpoint_verify(instance: Option<String>, message: Option<&str>) -> Result<()> {
    let (manager, instance) = manager_and_instance(instance)?;
    println!(
        "Verifying restore for `{instance}`: this checkpoints, restores that checkpoint with a \
         real `newgit undo` (stopping and restarting whatever its resources run), checkpoints \
         again, and compares. Destructive and expensive — run it on an instance you can spend."
    );
    let outcome = manager.checkpoint_verify(&instance, message)?;
    print_warnings(&outcome.undo.warnings);

    println!(
        "  before: {} → restored → after: {}",
        outcome.before.id, outcome.after.id
    );
    for resource in &outcome.resources {
        if !resource.exercised {
            println!(
                "  resource: {} — not exercised (no restore to prove)",
                resource.name
            );
            continue;
        }
        if resource.degraded {
            println!(
                "  resource: {} NOT CAPTURED — it was not up when {} was taken, so there is no \
                 state to compare",
                resource.name, outcome.before.id
            );
            continue;
        }
        let verdict = if resource.agree { "MATCH" } else { "MISMATCH" };
        println!(
            "  resource: {} {verdict}  before: {}  after: {}",
            resource.name,
            resource.before_state_ref.as_deref().unwrap_or("—"),
            resource.after_state_ref.as_deref().unwrap_or("—"),
        );
        print_mismatch_evidence(resource);
    }
    if outcome.is_proven() {
        println!("Verified: `{instance}`'s restore ran cleanly and every state ref agreed.");
    } else {
        println!(
            "NOT verified: `{instance}`'s restore was not shown to land on the state it started \
             from. Each MISMATCH above says whether to fix `[restore]` or `[checkpoint]`; see \
             also the recovery record if one was written."
        );
        std::process::exit(1);
    }
    Ok(())
}

/// Under a MISMATCH line: which half of the round trip to fix, and — for
/// deposited content — what actually differs and where both copies are.
fn print_mismatch_evidence(resource: &VerifyResource) {
    let indent = "            ";
    match &resource.cause {
        None => {}
        Some(MismatchCause::RestoreFailed) => {
            println!("{indent}cause: its [restore] command failed; fix [restore]");
        }
        Some(MismatchCause::RestoreLandedElsewhere) => println!(
            "{indent}cause: [restore] — checkpointed again with nothing restored in between, \
             it reproduced `after`: the checkpoint reproduces itself back to back, so the \
             restore most likely landed on a different state"
        ),
        Some(MismatchCause::CheckpointUnstable { control_state_ref }) => println!(
            "{indent}cause: [checkpoint] is not deterministic — checkpointed again with nothing \
             restored in between, it gave {}, not `after`. This run could not judge [restore]; \
             make [checkpoint] produce the same bytes for the same state, then verify again",
            control_state_ref.as_deref().unwrap_or("no ref")
        ),
        Some(MismatchCause::ControlFailed(error)) => println!(
            "{indent}cause: unknown — the control checkpoint that would tell [restore] from \
             [checkpoint] failed: {error}"
        ),
    }
    let Some(diff) = &resource.diff else {
        return;
    };
    // An unstable checkpoint is shown as after → control: nothing was
    // restored between those two, so every line is the checkpoint's own
    // noise, with none of the restore's changes mixed in.
    let (old, new, note) = match diff.pair {
        DiffPair::BeforeAfter => ("before", "after", ""),
        DiffPair::AfterControl => (
            "after",
            "control",
            " (nothing was restored between these two)",
        ),
    };
    match &diff.result {
        Err(error) => println!("{indent}could not diff {old} against {new}: {error}"),
        Ok(diff) => {
            println!("{indent}{old} → {new}{note}:");
            print_deposit_diff(diff, indent, old, new);
        }
    }
}

fn print_deposit_diff(diff: &DepositDiff, indent: &str, old: &str, new: &str) {
    for file in &diff.files {
        let change = match file.change {
            FileChange::OnlyBefore => format!("only in {old}"),
            FileChange::OnlyAfter => format!("only in {new}"),
            FileChange::Binary => "binary, differs".to_owned(),
            FileChange::Text {
                removed,
                added,
                lines_before,
            } => format!("-{removed} +{added} lines (of {lines_before})"),
        };
        println!("{indent}{}: {change}", escape_control(file.path.as_str()));
    }
    if diff.more_files > 0 {
        println!("{indent}… and {} more files", diff.more_files);
    }
    for line in &diff.excerpt {
        println!("{indent}  {line}");
    }
    if diff.excerpt_omitted > 0 {
        println!("{indent}  … {} more changed lines", diff.excerpt_omitted);
    }
    println!("{indent}full diff: {}", diff.full_diff_command());
}

fn undo(instance: Option<String>, options: UndoOptions) -> Result<()> {
    let (manager, instance) = manager_and_instance(instance)?;
    let outcome = manager.undo(&instance, &options)?;
    print_warnings(&outcome.warnings);

    let restored = &outcome.restored;
    let quoted = restored
        .message
        .as_deref()
        .map(|message| format!(" (\"{message}\")"))
        .unwrap_or_default();
    // Lead with the verdict. A restore command is not transactional, so a
    // half-failed undo leaves its resource in neither the pre-undo state nor
    // the checkpoint state — saying "Restored" and "FAILED" about the same
    // operation sends you looking at your script instead of at the resource.
    // Not `failed_resources()`, which is restores only: a resource whose
    // restore was ok but whose restart failed was not brought back either.
    let failed: Vec<&str> = outcome
        .resources
        .iter()
        .filter(|resource| !resource.ok || resource.restart_failed)
        .map(|resource| resource.name.as_str())
        .collect();
    if outcome.partial && outcome.is_complete() {
        // Never says "Restored `<instance>`": no source and no tracker content
        // moved, so the instance as a whole is not at this checkpoint and
        // must not read as though it is.
        println!(
            "Restored {} of `{instance}` from {}{quoted}",
            outcome
                .resources
                .iter()
                .map(|resource| format!("`{}`", resource.name))
                .collect::<Vec<_>>()
                .join(", "),
            restored.id
        );
        println!("  source and tracker content left as they were (--only)");
    } else if outcome.is_complete() {
        println!("Restored `{instance}` to {}{quoted}", restored.id);
    } else {
        println!(
            "Undo of `{instance}` to {}{quoted} INCOMPLETE: {} of {} resources restored",
            restored.id,
            outcome.resources.len() - failed.len(),
            outcome.resources.len()
        );
        // Two different states: a restore that failed part way, and a
        // process that was not started again over a restore that worked.
        let names = |pick: fn(&UndoResourceOutcome) -> bool| {
            outcome
                .resources
                .iter()
                .filter(|resource| pick(resource))
                .map(|resource| format!("`{}`", resource.name))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let partial = names(|resource| !resource.ok);
        if !partial.is_empty() {
            println!(
                "  {partial} may be in a partial state — a failed restore command is not rolled \
                 back"
            );
        }
        let not_restarted = names(|resource| resource.ok && resource.restart_failed);
        if !not_restarted.is_empty() {
            println!(
                "  {not_restarted} restored, but not running (below); the recovery record \
                 says how to bring it back"
            );
        }
    }
    if !outcome.partial {
        let dirty = if restored.source.dirty_rev.is_some() {
            " + uncommitted changes reapplied"
        } else {
            ""
        };
        println!(
            "  source:   {}{dirty}",
            short_rev(&restored.source.head_rev)
        );
    }
    for tracker in &outcome.trackers {
        match &tracker.rev {
            Some(rev) => {
                let count = if tracker_is_deposit_only(&manager, &tracker.name) {
                    "deposit-only".to_owned()
                } else {
                    files_label(tracker.files)
                };
                println!("  tracker:  {} @ {rev} ({count})", tracker.name);
            }
            None => println!(
                "  tracker:  {} cleared (no content at checkpoint time)",
                tracker.name
            ),
        }
    }
    for resource in &outcome.resources {
        let verdict = if resource.ok { "ok" } else { "FAILED" };
        // The verdict is on the restore action, and a restore that runs
        // nothing (`none`, no `[restore]`) is always ok — it
        // does not bring a resource up. Under "Restored" a bare `ok` reads
        // as the resource being fine, so when it is not, say the status it
        // is left in, the one `newgit status` will show.
        // Not restarted behind a dependency that is not up is what the
        // `left blocked by` below says; a restart that failed on its own is
        // a failure.
        let restart = if !resource.restart_failed {
            ""
        } else if resource.blocked_by.is_empty() {
            ", restart FAILED"
        } else {
            ", not restarted"
        };
        // Derived the way `status` derives it: a resource behind a
        // dependency that is not ready reads as blocked, whatever its own
        // status. A failed restore or restart has already said "failed".
        let left = if !resource.blocked_by.is_empty() {
            format!(", left blocked by {}", resource.blocked_by.join(", "))
        } else if !resource.ok || resource.restart_failed {
            String::new()
        } else {
            match resource.status {
                ResourceStatus::Ready => String::new(),
                ResourceStatus::Failed => ", left failed".to_owned(),
                ResourceStatus::Pending => ", left pending".to_owned(),
            }
        };
        println!(
            "  resource: {} {} {verdict}{restart}{left}",
            resource.name, resource.action
        );
    }
    if let Some(recovery) = &outcome.recovery_record {
        eprintln!("warning: some resource restores failed; recovery record at {recovery}");
    }
    if outcome.is_complete() {
        println!(
            "  pre-undo state saved as {}; redo with: newgit undo {instance}",
            outcome.safety.id
        );
    } else {
        // Redo means "return to the state before this undo", which is only
        // meaningful if the undo actually moved the instance somewhere.
        println!(
            "  pre-undo state saved as {} (marked incomplete-undo; not a redo point)",
            outcome.safety.id
        );
    }
    // As the end of `spawn` and `start` do (#276): what the undo restarted
    // has its `[ready] timeout_seconds` to answer, so a command run straight
    // after it does not meet a database still starting, and an instance
    // that is not up exits 1 like an undo that did not finish. Not worth
    // waiting on an undo that did not finish, as on a spawn that did not
    // come up; what is wrong is said all the same.
    let branch = manager.store().find_branch(&instance)?;
    let readiness = if outcome.is_complete() {
        manager.readiness_after(&branch, manager.ready_wait(&branch))
    } else {
        manager.readiness(&branch)
    };
    print_readiness(&instance, &readiness);
    if !outcome.is_complete() || !readiness.is_ready() {
        std::process::exit(1);
    }
    Ok(())
}

fn checkpoints(instance: Option<String>) -> Result<()> {
    let (manager, instance) = manager_and_instance(instance)?;
    // A removed instance's checkpoints outlive it, and `remove` points at
    // one: listed here as they are for a live one.
    let (records, own, removed) = match manager.store().find_branch(&instance) {
        Ok(branch) => (
            manager.list_checkpoints(&instance)?,
            branch.source_ref,
            None,
        ),
        Err(_) => {
            let records = manager.removed_checkpoints(&instance)?;
            let slug = newgit_core::branch::branch_slug(&instance);
            (records, instance.clone(), Some(slug))
        }
    };
    if records.is_empty() {
        println!(
            "No checkpoints for `{instance}`. Create one with `newgit checkpoint {instance}`."
        );
        return Ok(());
    }
    if let Some(slug) = &removed {
        println!(
            "`{instance}` was removed; its checkpoints are kept. `newgit spawn <name> \
             --from-checkpoint {slug}/<id>` brings one back as an instance.\n"
        );
    }
    println!(
        "{:<10} {:<17} {:<12} {:<10} MESSAGE",
        "ID", "CREATED", "REASON", "SOURCE"
    );
    for record in &records {
        // A before-undo entry nobody chose is worth distinguishing from one a
        // human named, and one whose undo failed is not a state to return to.
        let reason = match (record.reason, record.undo_completed) {
            (CheckpointReason::Explicit, _) => "explicit",
            (CheckpointReason::BeforeUndo, Some(false)) => "failed-undo",
            (CheckpointReason::BeforeUndo, _) => "before-undo",
            (CheckpointReason::Push, _) => "push",
            (CheckpointReason::Evict, _) => "evict",
            (CheckpointReason::Remove, _) => "remove",
        };
        let source = format!(
            "{}{}",
            short_rev(&record.source.head_rev),
            if record.source.dirty_rev.is_some() {
                "+"
            } else {
                ""
            }
        );
        println!(
            "{:<10} {:<17} {:<12} {:<10} {}",
            record.id,
            record.created_at.format("%Y-%m-%d %H:%M"),
            reason,
            source,
            match record.source.off_branch(&own) {
                // Taken with the workspace off the instance's branch: undo
                // to it puts the workspace back there.
                Some(off) => format!("[{off}] {}", record.message.as_deref().unwrap_or_default())
                    .trim_end()
                    .to_owned(),
                None => record.message.as_deref().unwrap_or("-").to_owned(),
            }
        );
    }
    if removed.is_none() {
        println!(
            "\n+ = the checkpoint carries uncommitted changes; restore one with `newgit undo {instance} --to <id>`"
        );
    } else {
        println!("\n+ = the checkpoint carries uncommitted changes");
    }
    Ok(())
}

fn export(args: ExportArgs) -> Result<()> {
    if let (Some(name), Some(instance)) = (&args.remote, &args.instance) {
        if args.dry_run {
            bail!(
                "--dry-run goes with `main`'s export (`newgit export --remote {name} \
                 --dry-run`): an instance's branch there follows its `git push`"
            );
        }
        return export_branch_to_remote(instance, name, args.force);
    }
    if let Some(name) = &args.remote {
        return export_to_remote(
            name,
            RemoteExportOptions {
                from_push: false,
                force: args.force,
                dry_run: args.dry_run,
                republish: args.republish,
            },
        );
    }
    let to = args.to.expect("clap requires --to or --remote");
    let (manager, instance) = manager_and_instance(args.instance)?;
    let filter = ExportFilter {
        includes: args.includes,
        excludes: args.excludes,
    };
    let outcome = manager.export(&instance, &to, &filter)?;
    let plan = &outcome.plan;

    println!(
        "Exported `{}` → {} (branch {})",
        outcome.instance, outcome.destination, outcome.branch
    );
    println!(
        "  source:   {} @ {}",
        files_label(plan.count(Reason::Source)),
        short_rev(&outcome.source_head)
    );

    let width = column_width(plan.trackers.iter().map(|t| t.name.len()), "");
    for tracker in &plan.trackers {
        if tracker.included > 0 {
            // Why a lane shipped matters more than that it did. A non-public
            // lane can only be here because a flag overrode its audience,
            // and printing the bare audience next to "included" reads as if
            // that audience permitted it.
            let why = if tracker.is_public() {
                format!("audience {}", tracker.audience)
            } else {
                format!("--include overrode audience {}", tracker.audience)
            };
            println!(
                "  tracker:  {:<width$}  included ({why}, {})",
                tracker.name,
                files_label(tracker.included),
            );
        }
        if !tracker.withheld.is_empty() {
            println!(
                "  withheld: {:<width$}  (audience {}) {}",
                tracker.name,
                tracker.audience,
                tracker
                    .withheld
                    .iter()
                    .map(|path| path.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    if !plan.excluded.is_empty() {
        println!(
            "  excluded: {} (by --exclude)",
            plan.excluded
                .iter()
                .map(|path| path.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    println!("  commit:   {}", short_rev(&outcome.commit));
    if !outcome.still_gitignored.is_empty() {
        // Committed and tracked, so nothing is hidden — but the export's
        // `.gitignore` (a source file, shipped as it is) still names these,
        // and a new file next to one would not be picked up by `git add`.
        println!(
            "  gitignored but committed: {}",
            outcome
                .still_gitignored
                .iter()
                .map(|path| path.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    // Both of these are load-bearing, not boilerplate: the export is one
    // commit precisely so excluded content cannot ride along in history, and
    // a path filter is not a privacy mechanism.
    println!(
        "\n  One commit, no history: exporting the branch's commits would carry any file they \
         contain, including withheld ones."
    );
    println!(
        "  This is a path-level filter, not concealment. Check the result before publishing it."
    );
    if plan.trackers.iter().any(|t| !t.withheld.is_empty()) {
        println!(
            "  Ship a withheld path with: newgit export {instance} --to <dir> --include <path>"
        );
    }
    Ok(())
}

/// What an export that replaced the target's branch says after where it went.
const REPLACED: &str = ", replacing the branch there, which no longer descended from what \
                        newgit last put there";

/// `newgit export <instance> --remote <name>`: the instance's branch, as last
/// pushed, exported to a `branches = true` target again.
fn export_branch_to_remote(instance: &str, name: &str, force: bool) -> Result<()> {
    let manager = manager_here()?;
    let export = manager.export_branch_to_remote(instance, name, force)?;
    match &export.result {
        Ok(exported) => {
            println!(
                "Exported `{}` to `{}` ({}){}",
                export.branch,
                export.target,
                export.url,
                if exported.replaced { REPLACED } else { "" }
            );
            Ok(())
        }
        Err(error) => bail!(
            "`{}` was not exported to `{}`: {error}",
            export.branch,
            export.target
        ),
    }
}

/// `newgit export --remote <name>`: the trackers' `main`s, composed and
/// pushed to an ordinary Git repository.
fn export_to_remote(name: &str, options: RemoteExportOptions) -> Result<()> {
    let manager = BranchManager::open(context_here()?.store)?;
    warn_gitignore(&manager);
    let outcome = manager.export_to_remote(name, options)?;
    let target = &outcome.target;

    if outcome.pulled > 0 {
        let commits = if outcome.pulled == 1 {
            "1 commit".to_owned()
        } else {
            format!("{} commits", outcome.pulled)
        };
        if outcome.pushed {
            println!(
                "Brought in {commits} from {} (branch {}) first: merged into `main`",
                outcome.url, target.branch
            );
        } else {
            println!(
                "Would bring in {commits} from {} (branch {}) first, merging them into `main` (dry run)",
                outcome.url, target.branch
            );
        }
    }
    if outcome.restored > 0 {
        let commits = plural(outcome.restored, "commit");
        println!(
            "{} {commits} back on {} (branch {}) that a rewrite there removed since the last \
             export (a force-push, perhaps to purge a secret){}",
            if outcome.pushed { "Put" } else { "Would put" },
            outcome.url,
            target.branch,
            if outcome.pushed {
                ""
            } else {
                "; pushing that takes --republish"
            }
        );
    }
    let verb = if outcome.pushed {
        "Exported"
    } else {
        "Would export (dry run)"
    };
    match &target.root {
        Some(root) => println!(
            "{verb} `{root}`'s `main`, as its own root → {} (branch {})",
            outcome.url, target.branch
        ),
        None => println!("{verb} `main` → {} (branch {})", outcome.url, target.branch),
    }
    let width = column_width(
        outcome.trackers.iter().map(|t| tracker_path(&t.name).len()),
        "",
    );
    // Rooted at a tracker, the others are not withheld so much as not in
    // that view at all.
    let shown = outcome
        .trackers
        .iter()
        .filter(|t| target.root.is_none() || t.reason != ExportReason::Withheld);
    for tracker in shown {
        let at = tracker
            .commit
            .as_deref()
            .map_or("no history yet", short_rev);
        match tracker.reason {
            ExportReason::Root => println!(
                "  tracker:  {:<width$}  declares it (`export` in {}), audience {}{} @ {at}",
                tracker_path(&tracker.name),
                declared_in(target),
                tracker.audience,
                if target.root.is_some() {
                    ", its own files at the top"
                } else {
                    ""
                }
            ),
            ExportReason::Inherited => println!(
                "  tracker:  {:<width$}  inherits it (`export = \"inherit\"`), audience {} @ {at}",
                tracker_path(&tracker.name),
                tracker.audience
            ),
            ExportReason::Withheld => println!(
                "  withheld: {:<width$}  (audience {})",
                tracker_path(&tracker.name),
                tracker.audience
            ),
        }
    }
    println!(
        "  history:  {} @ {}",
        if outcome.commits == 1 {
            "1 commit".to_owned()
        } else {
            format!("{} commits", outcome.commits)
        },
        short_rev(&outcome.tip)
    );

    let unmerged: Vec<&str> = outcome
        .trackers
        .iter()
        .filter(|t| t.unmerged && t.reason != ExportReason::Withheld)
        .map(|t| t.name.as_str())
        .collect();
    if !unmerged.is_empty() {
        println!(
            "\n  The project root has work in {} that `main` does not, so it was not exported: \
             `newgit merge main` brings it in.",
            unmerged.join(", ")
        );
    }
    if let Some(error) = &outcome.project_root_error {
        println!("\n  Could not compare the project root's own work with `main`: {error}");
    }
    if target.root.is_none()
        && outcome
            .trackers
            .iter()
            .any(|t| t.reason == ExportReason::Withheld)
    {
        println!("  Ship a withheld tracker by giving its definition `export = \"inherit\"`");
    }
    Ok(())
}

/// `newgit render --check`: every `[[render]]` resolved against the working
/// tree, no instance and no commit required.
///
/// `--check` is not optional yet because there is nothing else for this
/// command to do — a render otherwise only happens as a side effect of
/// `spawn`, `checkpoint`, `undo`, and `tracker pull`, and none of those need
/// a standalone entry point. This exists for the one thing those cannot do:
/// answer "does this `find` match" before there is an instance to spawn or a
/// commit to make.
fn render_command(check: bool) -> Result<()> {
    if !check {
        bail!(
            "render only supports `--check` right now: a render otherwise happens automatically \
             on spawn, checkpoint, undo, and tracker pull. `newgit render --check` resolves every \
             `[[render]]` against the working tree without spawning or committing anything."
        );
    }
    let manager = manager_here()?;
    warn_graph(&manager);
    let targets = manager.render_check();
    if targets.is_empty() {
        println!("No `[[render]]` targets defined.");
        return Ok(());
    }

    let mut failed = 0usize;
    for target in &targets {
        let path = &target.path;
        let owner = match &target.tracker {
            Some(tracker) => format!(" (tracker `{tracker}`)"),
            None => String::new(),
        };
        if target.in_built_tree {
            println!(
                "skip  {}: `{path}`{owner} — inside `[identity] produces`: the install store \
                 renders it when it fills an instance",
                target.resource
            );
            continue;
        }
        let Some(checks) = &target.checks else {
            failed += 1;
            println!(
                "FAIL  {}: `{path}`{owner} — not found in the working tree",
                target.resource
            );
            continue;
        };
        for result in checks {
            if result.ok() {
                println!(
                    "ok    {}: `{path}`{owner} — `{}` ({})",
                    target.resource, result.find, result.found
                );
            } else {
                failed += 1;
                println!(
                    "FAIL  {}: `{path}`{owner} — `{}` expected {}, found {}",
                    target.resource, result.find, result.expected, result.found
                );
            }
        }
    }

    let total: usize = targets
        .iter()
        .filter(|target| !target.in_built_tree)
        .map(|target| target.checks.as_ref().map_or(1, Vec::len))
        .sum();
    if failed == 0 {
        println!("\n{total} check(s) passed.");
        Ok(())
    } else {
        println!("\n{failed} of {total} check(s) failed.");
        std::process::exit(1);
    }
}

/// `newgit ports` / `newgit ports --check`.
///
/// Bare `newgit ports` lists what every binding record claims: the ledger
/// newgit itself keeps, no probing involved.
///
/// `--check` asks the OS who holds each of those ports, and judges each by
/// that listener, never by the claim alone (see `check_ports` in
/// `newgit-core/src/ports.rs`). Exits 1 on any FAIL, with `--json` too.
fn ports_command(check: bool, json: bool) -> Result<()> {
    let manager = manager_here()?;
    if !check {
        let branches = manager.store().load_branches()?;
        return list_claimed_ports(&branches, json);
    }
    let checks = match manager.check_claimed_ports() {
        Ok(checks) => checks,
        Err(err) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "ok": false, "error": err.to_string() })
                );
            } else {
                println!("could not check: {err}");
            }
            std::process::exit(1);
        }
    };
    let failed = checks
        .iter()
        .filter(|check| check.verdict == newgit_core::ports::Verdict::Fail)
        .count();
    if json {
        let ports = checks
            .iter()
            .map(|check| {
                serde_json::json!({
                    "port": check.port,
                    "verdict": check.verdict.as_str(),
                    "instance": check.claim.as_ref().map(|claim| &claim.instance),
                    "resource": check.claim.as_ref().map(|claim| &claim.resource),
                    "name": check.claim.as_ref().map(|claim| &claim.name),
                    "holders": check.holders.iter().map(|(listener, owner)| serde_json::json!({
                        "pid": listener.pid,
                        "command": listener.command,
                        "cwd": listener.cwd,
                        "instance": owner,
                    })).collect::<Vec<_>>(),
                    "reason": check.reason,
                })
            })
            .collect::<Vec<_>>();
        println!(
            "{}",
            serde_json::json!({ "ok": failed == 0, "ports": ports })
        );
    } else if checks.is_empty() {
        println!("No instance claims a port, and none listens on one it did not claim.");
        return Ok(());
    } else {
        for check in &checks {
            let label = match check.verdict {
                newgit_core::ports::Verdict::Ok => "ok   ",
                newgit_core::ports::Verdict::Fail => "FAIL ",
                newgit_core::ports::Verdict::Undecided => "?    ",
                newgit_core::ports::Verdict::Undeclared => "warn ",
            };
            let claim = check
                .claim
                .as_ref()
                .map(|claim| format!(" — `{}` {}.{}", claim.instance, claim.resource, claim.name))
                .unwrap_or_default();
            println!("{label} {}{claim}: {}", check.port, check.reason);
        }
        let count = |verdict| {
            checks
                .iter()
                .filter(|check| check.verdict == verdict)
                .count()
        };
        let undecided = count(newgit_core::ports::Verdict::Undecided);
        let undeclared = count(newgit_core::ports::Verdict::Undeclared);
        let total = checks.len() - undeclared;
        if failed == 0 {
            println!("\n{total} claimed port(s) checked, none failed.");
        } else {
            println!("\n{failed} of {total} claimed port(s) failed.");
        }
        if undeclared > 0 {
            println!(
                "{undeclared} warning(s): a port an instance's process listens on that it never \
                 claimed"
            );
        }
        if undecided > 0 {
            println!(
                "{undecided} undecided: held by something newgit cannot tie to an instance, on a \
                 resource that runs no process newgit supervises"
            );
        }
    }
    if failed > 0 {
        std::process::exit(1);
    }
    Ok(())
}

/// Bare `newgit ports`: every instance's claimed ports, read straight off
/// its binding record. A parked resource's ports are claimed too, and say so.
fn list_claimed_ports(branches: &[newgit_core::BranchInstance], json: bool) -> Result<()> {
    if json {
        let claims = branches
            .iter()
            .flat_map(|branch| {
                branch.port_claims().flat_map(move |(resource, binding)| {
                    binding.resolved_ports.iter().map(move |(name, port)| {
                        serde_json::json!({
                            "instance": branch.name,
                            "resource": resource,
                            "name": name,
                            "port": port,
                            "parked": branch.parked.contains_key(resource),
                        })
                    })
                })
            })
            .collect::<Vec<_>>();
        println!("{}", serde_json::json!({ "ports": claims }));
        return Ok(());
    }
    if branches.is_empty() {
        println!("No branch instances yet. Create one with `newgit spawn <name>`.");
        return Ok(());
    }
    for branch in branches {
        let entries: Vec<String> = branch
            .port_claims()
            .flat_map(|(resource, binding)| {
                let parked = if branch.parked.contains_key(resource) {
                    " (parked)"
                } else {
                    ""
                };
                binding
                    .resolved_ports
                    .iter()
                    .map(move |(port_name, port)| format!("{resource}.{port_name}:{port}{parked}"))
            })
            .collect();
        if entries.is_empty() {
            println!("{}  -", branch.name);
        } else {
            println!("{}  {}", branch.name, entries.join(" "));
        }
    }
    Ok(())
}

fn cleanup(dry_run: bool, purge_archived: bool) -> Result<()> {
    let manager = manager_here()?;
    let archived = if purge_archived {
        ArchivedCheckpoints::Purge
    } else {
        ArchivedCheckpoints::Keep
    };
    let outcome = manager.cleanup(dry_run, archived)?;
    print_warnings(&outcome.warnings);

    let verb = if dry_run { "would remove" } else { "removed" };
    if outcome.is_empty() {
        // "Nothing to clean up." read as a contradiction when a retention
        // report followed it describing eleven kept revs (#84). Nothing was
        // *removed* is the true and narrower claim, and it leaves the
        // retention report below free to explain what was kept and why.
        println!("Nothing to remove.");
    } else if dry_run {
        println!("Cleanup dry run — nothing was touched.");
    }

    for instance in &outcome.finalized {
        println!(
            "Finalized `{}`: workspace {} is gone",
            instance.name, instance.workspace
        );
        for hook in &instance.hooks {
            print_hook(hook);
        }
        match &instance.archived_record {
            Some(path) => println!("  record archived at {path}"),
            None => println!("  record would be archived"),
        }
        match &instance.remote {
            Some(FinalizedRemote::Removed { project }) => println!(
                "  remote:    removed from {project}; its forks deleted and its token revoked"
            ),
            Some(FinalizedRemote::WouldRemove { project }) => {
                println!("  remote:    would be removed from {project}")
            }
            Some(FinalizedRemote::Left { project, error }) => println!(
                "  remote:    could not remove it from {project} ({error}); its forks and token \
                 remain there until the next `newgit spawn {}` removes them",
                instance.name
            ),
            None => {}
        }
    }
    for workspace in &outcome.orphan_workspaces {
        println!("Orphan workspace {verb}: {workspace} (no binding record claims it)");
    }
    let retire_verb = if dry_run { "would retire" } else { "retired" };
    for path in &outcome.retired_pids {
        println!(
            "Stale pid {retire_verb} to `stopped`: {path} (process is gone; \
             `status` still remembers it ran)"
        );
    }
    for path in &outcome.dead_state {
        println!("Dead process state {verb}: {path}");
    }
    let dropped = if dry_run { "Would drop" } else { "Dropped" };
    for purged in &outcome.purged_checkpoints {
        println!(
            "{dropped} `{}`'s checkpoint history: {}, {} — that instance's undo is gone",
            purged.slug,
            plural(purged.checkpoints, "checkpoint"),
            plural(purged.source_refs, "store ref"),
        );
    }
    if !outcome.collected_checkpoints.is_empty() {
        let collect = if dry_run {
            "Would collect"
        } else {
            "Collected"
        };
        println!(
            "{collect} {}: restored and superseded by a later eviction, taken by a restore \
             that finished, or left by a removal retried (an `explicit` checkpoint is never \
             collected)",
            plural(outcome.collected_checkpoints.len(), "checkpoint")
        );
        for collected in &outcome.collected_checkpoints {
            let why = match (&collected.reason, &collected.restore_of) {
                (CheckpointReason::Evict, _) => "evict, restored and superseded".to_owned(),
                (CheckpointReason::Remove, _) => "remove, retried".to_owned(),
                (_, Some(of)) => format!("before-undo of the restore from {of}"),
                _ => "before-undo".to_owned(),
            };
            println!("  {} {} ({why})", collected.slug, collected.id);
        }
        println!(
            "  {} of store objects only they reached {} unreachable; the store's own `git gc` \
             frees it on its schedule (newgit does not prune the store)",
            human_bytes(outcome.collected_bytes),
            if dry_run { "would become" } else { "became" }
        );
    }
    for rev in &outcome.pruned {
        println!("Snapshot {verb}: {} @ {}", rev.tracker, rev.rev);
    }
    for entry in &outcome.pruned_installs {
        println!(
            "Install tree {verb}: {} @ {} — no instance's identity keys to it any more",
            entry.resource, entry.key
        );
    }
    if outcome.pinned_by_checkpoints > 0 {
        println!(
            "\n{} snapshot rev(s) kept: a checkpoint still points at them, and pruning one \
             would break its undo.",
            outcome.pinned_by_checkpoints
        );
        // The conservatism is right for a live instance and pointless for an
        // archived one, whose undo nothing can reach — so name the way out.
        if outcome.pinned_by_archived > 0 {
            println!(
                "{} of them are held only by instances that are already archived; release those \
                 with `newgit cleanup --purge-archived`.",
                outcome.pinned_by_archived
            );
        }
    }
    Ok(())
}

/// One cleanup hook's disposition. Skips are printed, not hidden — the
/// resource newgit declined to touch is exactly what a user needs to know.
fn print_hook(hook: &HookOutcome) {
    let ownership = hook.ownership.label();
    match &hook.detail {
        HookDetail::Ran { command, ok, log } => {
            let verdict = if *ok { "ok" } else { "FAILED" };
            println!("  cleanup:  {} ran `{command}` {verdict}", hook.resource);
            if !ok {
                println!("            log: {log}");
            }
        }
        HookDetail::WouldRun(command) => {
            println!("  cleanup:  {} would run `{command}`", hook.resource);
        }
        HookDetail::SkippedOwnership => println!(
            "  cleanup:  {} skipped (ownership {ownership} — shared beyond this instance, \
             newgit never tears it down)",
            hook.resource
        ),
        HookDetail::NoHook => println!(
            "  cleanup:  {} nothing to do (ownership {ownership}, no [cleanup] command)",
            hook.resource
        ),
        HookDetail::SkippedUnresolved {
            command,
            placeholder,
        } => println!(
            "  cleanup:  {} SKIPPED: `{command}` still has {placeholder}; running it would pass \
             a literal placeholder to a destructive command",
            hook.resource
        ),
        HookDetail::SkippedUncaptured(command) => println!(
            "  cleanup:  {} SKIPPED: did not run `{command}`; its capture failed, so it would \
             delete state no checkpoint holds",
            hook.resource
        ),
    }
}

fn short_rev(rev: &str) -> &str {
    rev.get(..8).unwrap_or(rev)
}

fn print_warnings(warnings: &[String]) {
    for warning in warnings {
        eprintln!("warning: {warning}");
    }
}

fn remove(
    name: &str,
    purge: bool,
    source_branch: SourceBranchPolicy,
    force: bool,
    json: bool,
) -> Result<()> {
    let manager = manager_here()?;
    let checkpoints = if purge {
        ArchivedCheckpoints::Purge
    } else {
        ArchivedCheckpoints::Keep
    };
    let outcome =
        manager.remove_forced(name, &current_dir()?, checkpoints, source_branch, force)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&remove_json(&manager, &outcome))?
        );
        return Ok(());
    }

    for warning in &outcome.warnings {
        eprintln!("[newgit] warning: {warning}");
    }
    println!("Removed branch instance `{}`", outcome.branch.name);
    for hook in &outcome.hooks {
        print_hook(hook);
    }
    println!("  workspace: {} (deleted)", outcome.branch.workspace_path);
    if let Some(id) = &outcome.checkpoint {
        println!(
            "  kept:      checkpoint {id} holds the workspace as it was, uncommitted work \
             included; `newgit spawn {} --from-checkpoint {}/{id}` brings it back",
            outcome.branch.name, outcome.branch.slug
        );
    }
    if !outcome.disposed.is_empty() {
        println!(
            "  dropped:   {}, disposable (its build refills it)",
            outcome
                .disposed
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    for what in &outcome.lost {
        println!("  lost:      {what}");
    }
    for left in &outcome.left {
        println!(
            "  left:      {}",
            left_line(&manager, &outcome.branch.name, left)
        );
    }
    for copy in &outcome.saved_copies {
        println!(
            "  kept:      {copy}, what was at the workspace path when a restore failed or was \
             cut short; no checkpoint holds it. `newgit cleanup --discard-saved {copy}` deletes \
             it once you have looked"
        );
    }
    if let Some(head) = &outcome.unsaved_workspace_head {
        // Whatever the branch line says next is about the store's branch;
        // this is the work that never reached it.
        println!(
            "  lost:      the workspace's HEAD {} was never checkpointed; commits made since \
             the last checkpoint were deleted with it",
            short_rev(head)
        );
    }
    println!("  record:    archived at {}", outcome.archived_record);
    match (&outcome.branch.remote, &outcome.remote_warning) {
        (Some(remote), None) => println!(
            "  remote:    removed from {}; its forks deleted and its token revoked",
            remote.project
        ),
        (Some(remote), Some(warning)) => println!(
            "  remote:    could not remove it from {} ({warning}); its forks and token remain \
             until removed there",
            remote.project
        ),
        (None, _) => {}
    }
    match &outcome.purged_checkpoints {
        Some(purged) => {
            println!(
                "  purged:    {} and {}; the snapshot revs they held come back on the next \
                 `newgit cleanup`",
                plural(purged.checkpoints, "checkpoint"),
                plural(purged.source_refs, "store ref"),
            );
        }
        // Say what the retained history costs, and how to drop it later: an
        // instance you will never undo still pins every rev it captured, and
        // nothing reaches those checkpoints now that the record is archived.
        None if outcome.kept_checkpoints > 0 => println!(
            "  history:   {} kept, still pinning their snapshot revs; drop them with \
             `newgit cleanup --purge-archived`",
            plural(outcome.kept_checkpoints, "checkpoint")
        ),
        None => {}
    }
    println!("  branch:    {}", source_branch_line(&outcome));
    Ok(())
}

/// `1.2 MB`, `512 B`: a size for a reader.
fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut size = bytes as f64 / 1024.0;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    format!("{size:.1} {}", UNITS[unit])
}

/// `newgit remove --json`: what was removed, the checkpoint that keeps it,
/// and what is gone that no checkpoint holds.
fn remove_json(manager: &BranchManager, outcome: &RemoveOutcome) -> serde_json::Value {
    let hooks: Vec<serde_json::Value> = outcome
        .hooks
        .iter()
        .map(|hook| {
            let (status, command, log) = match &hook.detail {
                HookDetail::Ran { command, ok, log } => (
                    if *ok { "ok" } else { "failed" },
                    Some(command.clone()),
                    Some(log.to_string()),
                ),
                HookDetail::WouldRun(command) => ("would-run", Some(command.clone()), None),
                HookDetail::SkippedOwnership => ("skipped-ownership", None, None),
                HookDetail::NoHook => ("no-hook", None, None),
                HookDetail::SkippedUnresolved { command, .. } => {
                    ("skipped-unresolved", Some(command.clone()), None)
                }
                HookDetail::SkippedUncaptured(command) => {
                    ("skipped-uncaptured", Some(command.clone()), None)
                }
            };
            serde_json::json!({
                "resource": hook.resource,
                "status": status,
                "command": command,
                "log": log,
            })
        })
        .collect();
    let source_branch_kept = !matches!(
        outcome.source_branch,
        SourceBranchOutcome::Deleted { .. } | SourceBranchOutcome::Missing
    );
    serde_json::json!({
        "instance": outcome.branch.name,
        "workspace": outcome.branch.workspace_path,
        "archived_record": outcome.archived_record,
        "checkpoint": outcome.checkpoint,
        "lost": outcome.lost,
        "left": outcome
            .left
            .iter()
            .map(|left| serde_json::json!({
                "resource": left.resource,
                "reason": left.reason,
                "cleanup": left.cleanup,
                "explain": left_line(manager, &outcome.branch.name, left),
            }))
            .collect::<Vec<_>>(),
        "disposed": outcome
            .disposed
            .iter()
            .map(|disposed| serde_json::json!({
                "path": disposed.path,
                "resource": disposed.resource,
                "files": disposed.files,
            }))
            .collect::<Vec<_>>(),
        "unsaved_workspace_head": outcome.unsaved_workspace_head,
        "saved_copies": outcome.saved_copies,
        "kept_checkpoints": outcome.kept_checkpoints,
        "purged_checkpoints": outcome.purged_checkpoints.as_ref().map(|purged| purged.checkpoints),
        "source_branch": {
            "name": outcome.branch.source_ref,
            "kept": source_branch_kept,
            "reason": source_branch_line(outcome),
        },
        "remote_warning": outcome.remote_warning,
        "hooks": hooks,
        "warnings": outcome.warnings,
    })
}

/// What `remove` did with a resource it could not capture, where its state
/// is, and how to remove it.
fn left_line(
    manager: &BranchManager,
    instance: &str,
    left: &newgit_core::manager::LeftState,
) -> String {
    // Only a resource whose state is outside the workspace is left: one
    // whose state is in it refuses the removal. Where it is comes from its
    // `ownership`, so say that is what places it.
    let ownership = manager
        .resource_definitions()
        .iter()
        .find(|definition| definition.name == left.resource)
        .map_or("", |definition| definition.ownership.label());
    let what = format!(
        "resource `{}`'s state, left where it is (outside the workspace, as its `ownership = \
         \"{ownership}\"` says): its capture failed ({}), so no checkpoint holds it",
        left.resource, left.reason
    );
    match &left.cleanup {
        Some(command) => format!(
            "{what}, and its `[cleanup]` did not run. That `[cleanup]` is `{command}`: it names \
             where the state is, and running it by hand deletes it once you have looked \
             (`newgit remove {instance} --force` runs it as part of the removal, deleting state \
             no checkpoint holds)"
        ),
        None => format!("{what}; it has no `[cleanup]` newgit runs, so nothing deleted it"),
    }
}

/// One line on what happened to the source branch, and always the reason —
/// the reader should never have to go and look to learn which case applied.
fn source_branch_line(outcome: &RemoveOutcome) -> String {
    let name = &outcome.branch.source_ref;
    let delete_hint = format!("delete with `git branch -D {name}` if unwanted");
    match &outcome.source_branch {
        SourceBranchOutcome::Missing => format!("`{name}` was already gone from the store"),
        SourceBranchOutcome::Deleted {
            tip,
            found_on: Some(found_on),
            ..
        } => format!(
            "`{name}` deleted (was {}; nothing unique — its tip is on {found_on})",
            short_rev(tip)
        ),
        SourceBranchOutcome::Deleted {
            tip,
            found_on: None,
            pinned_by_checkpoint,
        } => {
            // Forced past commits on no other local ref. Say exactly how to
            // get them back, and for how long that works.
            let pinned = if *pinned_by_checkpoint {
                "a newgit checkpoint ref still pins them"
            } else {
                "only until the store's next `git gc` prunes them"
            };
            format!(
                "`{name}` deleted at {} (--delete-branch); its tip was on no other local branch, \
                 tag, or remote-tracking ref. Recover with `git branch {name} {tip}` — {pinned}",
                short_rev(tip)
            )
        }
        SourceBranchOutcome::Kept(KeptBranch::Asked) => format!("`{name}` kept (--keep-branch)"),
        SourceBranchOutcome::Kept(KeptBranch::Adopted) => format!(
            "`{name}` kept: it existed before `newgit spawn`, so it is not newgit's to delete; \
             {delete_hint}"
        ),
        SourceBranchOutcome::Kept(KeptBranch::CheckedOut(path)) => {
            format!("`{name}` kept: it is checked out at {path}")
        }
        SourceBranchOutcome::Kept(KeptBranch::Unique { tip }) => format!(
            "`{name}` kept: its tip {} is on no other branch, tag, or remote, so deleting it \
             could lose work; {delete_hint}",
            short_rev(tip)
        ),
        SourceBranchOutcome::Kept(KeptBranch::RemoteUnconfirmed { tip, error }) => format!(
            "`{name}` kept: its tip {} is on no local ref, and newgit couldn't reach origin to \
             confirm it has this commit ({error}); {delete_hint}",
            short_rev(tip)
        ),
        SourceBranchOutcome::Kept(KeptBranch::Moved { expected, now }) => format!(
            "`{name}` kept: it moved while removal ran (was {}, now {}), so the deletion \
             decided against the old tip did not happen; {delete_hint}",
            short_rev(expected),
            now.as_deref().map_or("gone", short_rev)
        ),
    }
}

fn bind_line(outcome: &TrackerBindOutcome, deposit_only: bool) -> String {
    match &outcome.origin {
        BindOrigin::LaneHead => {
            // A deposit-only tracker (no `paths` of its own) always binds
            // `(0 files)` — that's correct, but next to a real rev it reads
            // like a checkout that silently failed. Naming the reason beats
            // a zero the reader has to double-take on.
            let count = if deposit_only {
                "deposit-only".to_owned()
            } else {
                files_label(outcome.files)
            };
            format!(
                "`{}` @ {} ({count}, from its `main`)",
                outcome.name,
                outcome.content_rev.as_deref().unwrap_or("-"),
            )
        }
        BindOrigin::Nothing => format!("`{}` bound (no captured content)", outcome.name),
    }
}

/// What a tracker with no `paths` is for, since it owns nothing in the
/// workspace: the resources whose checkpoints deposit into it, and the ones it
/// brings when bound.
fn pathless_summary(manager: &BranchManager, definition: &TrackerDefinition) -> String {
    let depositors: Vec<&str> = manager
        .resource_definitions()
        .iter()
        .filter(|resource| {
            resource
                .checkpoint
                .as_ref()
                .and_then(|spec| spec.into_tracker.as_deref())
                == Some(definition.name.as_str())
        })
        .map(|resource| resource.name.as_str())
        .collect();
    let mut parts = Vec::new();
    if !depositors.is_empty() {
        parts.push(format!("deposits from {}", depositors.join(", ")));
    }
    if !definition.resources.is_empty() {
        parts.push(format!("brings {}", definition.resources.join(", ")));
    }
    if parts.is_empty() {
        "(no paths)".to_owned()
    } else {
        format!("(no paths; {})", parts.join("; "))
    }
}

fn tracker_is_deposit_only(manager: &BranchManager, name: &str) -> bool {
    manager
        .tracker_definitions()
        .iter()
        .any(|definition| definition.name == name && definition.paths.is_empty())
}

fn parse_storage(value: &str) -> Result<Storage> {
    match value {
        "local" => Ok(Storage::Local),
        "remote" => Ok(Storage::Remote),
        _ => bail!("invalid storage `{value}`; expected local or remote"),
    }
}

/// The resources a `tracker drop` (or the drop a `use` made) took down and
/// parked, each with what took it down: which hook ran, or why none did.
fn print_parked(parked: &[newgit_core::manager::ParkedResource]) {
    for resource in parked {
        let mut done = Vec::new();
        if let Some(action) = &resource.stopped {
            done.push(format!("stopped `{action}`"));
        }
        if let Some(hook) = &resource.hook {
            let log = hook
                .log
                .as_ref()
                .map(|log| format!(" (log: {log})"))
                .unwrap_or_default();
            done.push(if hook.ok {
                format!("ran `{}`", hook.hook)
            } else {
                format!(
                    "`{}` FAILED{log}; `newgit remove` runs `[cleanup]`",
                    hook.hook
                )
            });
        }
        if let Some(note) = &resource.note {
            done.push(note.clone());
        }
        if done.is_empty() {
            done.push("nothing was running".to_owned());
        }
        println!("  parked `{}`: {}", resource.name, done.join("; "));
    }
    if !parked.is_empty() {
        println!("    its ports stay claimed; `newgit tracker use` brings it back on them");
    }
}

/// The parked resources a `tracker use` brought back through `resume`.
fn print_resumed(resumed: &[(String, bool)]) {
    for (name, ok) in resumed {
        if *ok {
            println!("  resumed `{name}` on the ports it had");
        } else {
            println!(
                "  `{name}`'s `resume` FAILED; retry with `newgit action {name}.resume`, or \
                 `newgit action {name}.prepare`"
            );
        }
    }
}

/// The installs a `tracker use` or `drop` rebuilt, because the binding is
/// part of their identity. The binding has changed either way; a failed or
/// blocked rebuild says what to run once the cause is fixed.
fn print_rebuilt(rebuilt: &[newgit_core::manager::RebuiltInstall]) {
    for install in rebuilt {
        let name = &install.name;
        let retry = format!("`newgit action {name}.prepare`");
        let line = if !install.blocked_by.is_empty() {
            format!(
                "  {name} for the new binding: not rebuilt, waiting on {}; then {retry}",
                install.blocked_by.join(", ")
            )
        } else if let Some(error) = &install.error {
            format!("  {name} for the new binding: rebuild failed: {error}; retry with {retry}")
        } else {
            let verdict = if install.ok {
                "rebuilt"
            } else {
                "rebuild failed"
            };
            let mut line = format!("  {name} for the new binding: {verdict}");
            if let Some(report) = &install.install {
                line.push_str(&format!(", {}", report.summary()));
            }
            if let (false, Some(log)) = (install.ok, &install.log) {
                line.push_str(&format!("; see {log}, then {retry}"));
            }
            line
        };
        println!("{line}");
    }
}

/// What a `tracker use` or `drop` rewrote under processes already running:
/// the files, the processes restarted because they declare `reads` covering
/// one, and a warning for each that declares nothing and may be stale. Silent
/// when no rendered file's bytes changed.
fn print_stale_render(stale: &newgit_core::manager::StaleRender) {
    if stale.is_empty() {
        return;
    }
    let files = stale
        .changed
        .iter()
        .map(|path| escape_control(path.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    println!("  rendered files changed: {files}");
    for resource in &stale.restarted {
        let spec = format!("{}.{}", resource.name, resource.action);
        match &resource.error {
            None => println!("  restarted: `{spec}`, which reads them"),
            Some(error) => println!("  restarted: `{spec}` FAILED: {error}"),
        }
    }
    for process in &stale.may_be_stale {
        eprintln!(
            "warning: `{}.{}` is still running on what it read before {files} changed; \
             restart it with `{}`, or declare `reads` in its resource definition so newgit \
             restarts it when they change",
            process.name, process.action, process.restart_with
        );
    }
}

fn files_label(count: usize) -> String {
    plural(count, "file")
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

fn source_column(report: &InstanceReport) -> String {
    use newgit_core::checkpoint::OffBranch;
    // Off the instance's branch, the live HEAD is not `base`'s, so it is not
    // labelled as `base`'s: the instance's branch shows where it is, and the
    // workspace's own branch beside it.
    match &report.off_branch {
        Some(OffBranch::Branch(name)) => {
            return format!(
                "{}@{} (workspace on `{name}`)",
                report.branch.source_ref,
                report.branch.short_rev()
            );
        }
        Some(OffBranch::Detached) => {
            return format!(
                "{}@{} (workspace detached at {})",
                report.branch.source_ref,
                report.branch.short_rev(),
                report.live_rev.as_deref().unwrap_or("?")
            );
        }
        None => {}
    }
    let rev = report
        .live_rev
        .clone()
        .unwrap_or_else(|| report.branch.short_rev().to_owned());
    format!("{}@{rev}", report.branch.source_ref)
}

fn tracker_column(report: &InstanceReport) -> String {
    if report.trackers.is_empty() {
        return "-".to_owned();
    }
    report
        .trackers
        .iter()
        .map(|tracker| {
            let rev = tracker.content_rev.as_deref().unwrap_or("—");
            let marker = if tracker.never_pulled() {
                "^"
            } else if tracker.diverged() {
                "~"
            } else {
                ""
            };
            format!("{}:{rev}{marker}", tracker.name)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn resource_column(report: &InstanceReport) -> String {
    if report.resources.is_empty() {
        return "-".to_owned();
    }
    report
        .resources
        .iter()
        .map(|resource| format!("{}:{}", resource.name, resource.state))
        .collect::<Vec<_>>()
        .join(" ")
}

fn column_width(lengths: impl Iterator<Item = usize>, header: &str) -> usize {
    lengths.chain([header.len()]).max().unwrap_or(header.len())
}

/// Report an incomplete resource graph without refusing to run. The commands
/// that build the graph are the ones most likely to meet it half-built, so they
/// warn here; `spawn`, `run`, `action`, `checkpoint`, and `undo` still refuse.
fn warn_graph(manager: &BranchManager) {
    let problems = manager.graph_problems();
    if problems.is_empty() {
        return;
    }
    for problem in problems {
        eprintln!("warning: {problem}");
    }
    eprintln!(
        "warning: the resource graph is incomplete; `spawn`, `run`, `action`, `checkpoint`, \
         and `undo` will refuse until it resolves"
    );
}

fn warn_gitignore(manager: &BranchManager) {
    for warning in manager.gitignore_warnings() {
        eprintln!("warning: {warning}");
    }
}

fn source_label(config: &ProjectConfig) -> &'static str {
    match config.project.source {
        newgit_core::SourceSubstrate::Git => "git",
        newgit_core::SourceSubstrate::Jj => "jj (colocated .git required for v1)",
    }
}

fn context_here() -> Result<Context> {
    Ok(MetadataStore::discover(&current_dir()?)?)
}

fn manager_here() -> Result<BranchManager> {
    Ok(BranchManager::open(context_here()?.store)?)
}

fn merge(instance: Option<String>, into: &str) -> Result<()> {
    use newgit_core::manager::TrackerMergeAction;
    let (manager, instance) = manager_and_instance(instance)?;
    let outcome = manager.merge(&instance, into)?;
    print_warnings(&outcome.warnings);
    let moved = outcome
        .trackers
        .iter()
        .filter(|merge| merge.action != TrackerMergeAction::Unchanged)
        .count();
    if moved == 0 {
        println!(
            "Nothing to merge: `{}` has nothing `{into}` does not (checkpoint {})",
            outcome.instance, outcome.checkpoint
        );
        return Ok(());
    }
    let place = outcome
        .remote
        .as_deref()
        .map(|project| format!(" on {project}"))
        .unwrap_or_default();
    let checkpoint = if outcome.checkpoint.is_empty() {
        String::new()
    } else {
        format!(" (checkpoint {})", outcome.checkpoint)
    };
    println!(
        "Merged `{}` into `{into}`{place}{checkpoint}",
        outcome.instance
    );
    if outcome.server_merged {
        println!(
            "  `{into}` had moved since this work began: the remote merged it onto what `{into}` is now"
        );
    }
    for merge in &outcome.trackers {
        let what = match merge.action {
            TrackerMergeAction::Unchanged => "unchanged",
            TrackerMergeAction::FastForward => "fast-forward",
            TrackerMergeAction::Merged if outcome.server_merged => "merged by the remote",
            TrackerMergeAction::Merged => "merged",
            TrackerMergeAction::New => "new",
        };
        println!(
            "  {:<12} {what:<20} {}",
            tracker_path(&merge.tracker),
            &merge.commit[..merge.commit.len().min(12)]
        );
    }
    if let Some(note) = &outcome.project_root {
        println!("  {note}");
    }
    Ok(())
}

fn tracker_log(tracker: &str, instance: Option<String>, git_args: &[String]) -> Result<()> {
    let context = context_here()?;
    let instance = instance.or_else(|| context.current_branch.clone());
    let manager = BranchManager::open(context.store)?;
    let (store, reference) = manager.tracker_log_target(tracker, instance.as_deref())?;
    // git-locale: `newgit log` is Git's log for the developer to read, in
    // their language; newgit reads nothing of it.
    let status = std::process::Command::new("git")
        .arg(format!("--git-dir={store}"))
        .args(["log", &reference])
        .args(git_args)
        .status()
        .context("could not run git log")?;
    if !status.success() {
        bail!("`{tracker}` has no history here yet");
    }
    Ok(())
}

/// `newgit pull [<tracker>...]` (#345, #426): mounted trackers' pins to
/// their `follow` refs, after their rooted export targets, in one commit on
/// the branch this runs on.
fn pull(instance: Option<String>, named: &[String]) -> Result<()> {
    let context = context_here()?;
    let instance = instance.or_else(|| context.current_branch.clone());
    let manager = BranchManager::open(context.store)?;
    // An instance named where a tracker goes passes through as it is, for
    // the pull to say it is one and give the `--instance` form.
    let trackers = named
        .iter()
        .map(|tracker| {
            tracker_id(tracker).or_else(|error| {
                if manager.store().find_branch(tracker).is_ok() {
                    Ok(tracker.clone())
                } else {
                    Err(error)
                }
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let outcome = manager.pull(instance.as_deref(), &trackers)?;
    let place = match instance.as_deref() {
        Some(instance) => format!("`{instance}`"),
        None => "the project root".to_owned(),
    };
    match &outcome.view {
        None if outcome.unreadable.is_empty()
            && outcome.upstream_failed.is_empty()
            && trackers.is_empty() =>
        {
            println!("Nothing to pull: no mounted tracker is behind its `follow` ref in {place}")
        }
        None if outcome.unreadable.is_empty() => {
            if !outcome.up_to_date.is_empty() {
                let names: Vec<String> = outcome
                    .up_to_date
                    .iter()
                    .map(|tracker| format!("`{}`", tracker_path(tracker)))
                    .collect();
                println!(
                    "Nothing to pull in {place}: {} up to date",
                    names.join(", ")
                );
            }
        }
        None => println!(
            "The trackers you can read are up to date in {place}; {} could not be read on the \
             remote:",
            plural(outcome.unreadable.len(), "tracker")
        ),
        Some(view) => {
            println!(
                "Updated {} in {place}, one commit ({}):",
                plural(outcome.pulled.len(), "tracker"),
                short_rev(view)
            );
            for pulled in &outcome.pulled {
                println!(
                    "  {:<12} {} from {}",
                    tracker_path(&pulled.tracker),
                    plural(pulled.commits, "commit"),
                    pulled.from
                );
            }
            for (tracker, commit) in &outcome.mounting {
                println!(
                    "  `{}` mounts {}: its pins moved in commit {} of its own",
                    tracker_path(tracker),
                    if outcome
                        .pulled
                        .iter()
                        .filter(|pulled| pulled.tracker.starts_with(&format!("{tracker}__")))
                        .count()
                        == 1
                    {
                        "one of them"
                    } else {
                        "some of them"
                    },
                    short_rev(commit)
                );
            }
        }
    }
    let mut skipped: Vec<String> = Vec::new();
    let mut skip = |tracker: &str, line: String| {
        println!("{line}");
        if trackers.iter().any(|named| named == tracker) {
            skipped.push(format!("`{}`", tracker_path(tracker)));
        }
    };
    for (tracker, follow) in &outcome.diverged {
        skip(
            tracker,
            format!(
                "  `{}` stays: its pin has commits its `{follow}` does not (`newgit merge` them \
                 first)",
                tracker_path(tracker)
            ),
        );
    }
    for (tracker, follow) in &outcome.no_follow {
        skip(
            tracker,
            format!(
                "  `{}` stays: it has no `{follow}` to pull here",
                tracker_path(tracker)
            ),
        );
    }
    for (tracker, reason) in &outcome.unreadable {
        skip(
            tracker,
            format!(
                "  `{}` skipped: you can't read it on the remote ({reason})",
                tracker_path(tracker)
            ),
        );
    }
    for (tracker, target, reason) in &outcome.target_failed {
        skip(
            tracker,
            format!(
                "  `{}` skipped: its export target `{target}` could not be pulled from, so its \
                 pin stays ({reason})",
                tracker_path(tracker)
            ),
        );
    }
    let mut upstream_failed: Vec<String> = Vec::new();
    for (tracker, upstream, reason) in &outcome.upstream_failed {
        println!(
            "  `{}`: its upstream {upstream} was not merged ({reason})",
            tracker_path(tracker)
        );
        if trackers.iter().any(|named| named == tracker) {
            upstream_failed.push(format!("`{}`", tracker_path(tracker)));
        }
    }
    for (tracker, parent) in &outcome.with_parent {
        skip(
            tracker,
            format!(
                "  `{}` skipped: `{}`, which mounts it, was skipped, and its export target \
                 ships it too, so it stays with it",
                tracker_path(tracker),
                tracker_path(parent)
            ),
        );
    }
    for (tracker, parent) in &outcome.unbound {
        skip(
            tracker,
            format!(
                "  `{}` stays: `{}`, which mounts it, is not bound in {place} (`newgit tracker \
                 use {}` binds it)",
                tracker_path(tracker),
                tracker_path(parent),
                tracker_path(parent)
            ),
        );
    }
    if !outcome.outside_git.is_empty() {
        let names: Vec<String> = outcome
            .outside_git
            .iter()
            .map(|tracker| format!("`{}`", tracker_path(tracker)))
            .collect();
        println!(
            "  trackers outside Git have no pins and were left alone ({}): `newgit tracker pull \
             <tracker>` updates one",
            names.join(", ")
        );
    }
    if !skipped.is_empty() {
        bail!("not pulled: {}", skipped.join(", "));
    }
    if !upstream_failed.is_empty() {
        bail!("upstream not merged: {}", upstream_failed.join(", "));
    }
    Ok(())
}

/// `newgit pull <tracker> --upstream` (#489).
fn pull_upstream(instance: Option<String>, named: &[String]) -> Result<()> {
    let [tracker] = named else {
        bail!("`--upstream` merges one tracker's upstream: `newgit pull <tracker> --upstream`");
    };
    let context = context_here()?;
    let instance = instance.or_else(|| context.current_branch.clone());
    let manager = BranchManager::open(context.store)?;
    let tracker = tracker_id(tracker)?;
    let place = match instance.as_deref() {
        Some(instance) => format!("`{instance}`"),
        None => "the project root".to_owned(),
    };
    match manager.pull_upstream(instance.as_deref(), &tracker)? {
        UpstreamPull::Pulled(outcome) => match &outcome.view {
            None => println!(
                "Nothing to merge: `{}` already has its upstream in {place}",
                tracker_path(&tracker)
            ),
            Some(view) => {
                for pulled in &outcome.pulled {
                    println!(
                        "Merged {} from {} into `{}` in {place}, one commit ({})",
                        plural(pulled.commits, "commit"),
                        pulled.from,
                        tracker_path(&pulled.tracker),
                        short_rev(view)
                    );
                }
            }
        },
        UpstreamPull::Merging(merging) => {
            if let Some(commit) = &merging.committed {
                println!(
                    "Merged {} from {} into `{}` in {place} ({}): Git resolved what newgit's \
                     merge could not",
                    plural(merging.commits, "commit"),
                    merging.upstream,
                    tracker_path(&merging.tracker),
                    short_rev(commit)
                );
                return Ok(());
            }
            println!(
                "Merging {} from {} into `{}` in {}: {} conflict{}",
                plural(merging.commits, "commit"),
                merging.upstream,
                tracker_path(&merging.tracker),
                merging.place,
                merging.files.len(),
                if merging.files.len() == 1 { "" } else { "s" }
            );
            for file in &merging.files {
                println!("  {file}");
            }
            println!(
                "Resolve them, `git add` them, then `git commit` (or `git merge --abort`). The \
                 commit is a merge whose second parent is {}'s tip.",
                merging.upstream
            );
            bail!(
                "the merge of {} into `{}` conflicts: resolve it, then `git commit`",
                merging.upstream,
                tracker_path(&merging.tracker)
            );
        }
    }
    Ok(())
}

fn pull_remote(target: &str) -> Result<()> {
    let manager = BranchManager::open(context_here()?.store)?;
    let outcome = manager.pull_remote(target)?;
    let from = format!("{} (branch {})", outcome.url, outcome.branch);
    let Some(view) = &outcome.view else {
        match &outcome.root {
            Some(tracker) if outcome.commits > 0 => println!(
                "`{tracker}`'s `main` took {} from {from}; its pin here already has them",
                plural(outcome.commits, "commit")
            ),
            _ => println!("Nothing new on {from}"),
        }
        return Ok(());
    };
    let how = if outcome.merged {
        "merged"
    } else {
        "fast-forwarded"
    };
    match &outcome.root {
        Some(tracker) => {
            println!(
                "Pulled {} from {from} into `{tracker}`'s `main` ({how})",
                plural(outcome.commits, "commit")
            );
            println!(
                "  pinned:   the project root now pins it, one commit bringing {} in ({})",
                plural(outcome.pinned, "commit"),
                short_rev(view)
            );
        }
        None => println!(
            "Pulled {} from {from} into the project root ({how}, {})",
            plural(outcome.commits, "commit"),
            short_rev(view)
        ),
    }
    println!("  publish it with: newgit merge main");
    Ok(())
}

fn reset_to_remote(target: &str, dry_run: bool) -> Result<()> {
    let manager = BranchManager::open(context_here()?.store)?;
    let outcome = manager.reset_to_remote(target, dry_run)?;
    let from = format!("{} (branch {})", outcome.url, outcome.branch);
    let dropped: usize = outcome.lines.iter().map(|line| line.dropped.len()).sum();
    let verb = if outcome.dry_run {
        "Would reset"
    } else {
        "Reset"
    };
    println!(
        "{verb} `{}`'s line to {from}: {} dropped",
        outcome.tracker,
        plural(dropped, "commit")
    );
    for line in &outcome.lines {
        let before = line.from.as_deref().map_or("nothing", short_rev);
        println!(
            "  {:<12} {before} -> {} ({} dropped, {} new)",
            line.tracker,
            short_rev(&line.to),
            line.dropped.len(),
            line.added
        );
        for (id, subject) in &line.dropped {
            println!("    drops {} {subject}", short_rev(id));
        }
        for (id, subject) in &line.restored {
            println!(
                "    brings back {} {subject}, which an earlier reset dropped: no longer refused",
                short_rev(id)
            );
        }
    }
    for held in outcome.instances.iter().filter(|held| held.project_root) {
        println!(
            "  the project root has {} of its own on `{}` that the target does not: the reset \
             would discard them, so it refuses until they are merged (`newgit merge main`) or \
             taken off the project root's branch",
            plural(held.own, "commit"),
            held.tracker
        );
    }
    for held in outcome.instances.iter().filter(|held| !held.project_root) {
        let way = if held.own == 0 {
            format!("`newgit pull {}` there follows the reset", held.tracker)
        } else {
            format!(
                "it has {} of its own on the old line; redo them in a new instance",
                plural(held.own, "commit")
            )
        };
        println!(
            "  instance `{}` still holds {} of `{}`'s dropped commits: {way}",
            held.instance, held.dropped, held.tracker
        );
    }
    if dropped > 0 {
        println!(
            "  not undone: the project's own history still pins them (so the remote's copy of \
             it, its Git endpoint, `newgit clone`, and project tags made from it still have \
             them, and a target of the project's view that never had them cannot take it); \
             copies anyone already fetched (clones, other machines' instances, the remote's \
             checkpoints and instance branches) still have them; and another machine merging \
             them back is not refused there"
        );
    }
    if outcome.dry_run {
        println!("  nothing moved (--dry-run)");
        return Ok(());
    }
    if dropped > 0 {
        println!(
            "  this machine now refuses to carry them onward from `{}`'s line: a merge, a \
             send to the remote, or an export of a commit the target lacks that holds them",
            outcome.tracker
        );
    }
    if let Some(view) = &outcome.view {
        println!(
            "  pinned:   the project root now pins it ({})",
            short_rev(view)
        );
    }
    println!("  publish it with: newgit merge main");
    Ok(())
}

fn manager_and_instance(instance: Option<String>) -> Result<(BranchManager, String)> {
    let context = context_here()?;
    let instance = instance
        .or_else(|| context.current_branch.clone())
        .context("specify a branch instance, or run from inside a workspace")?;
    let manager = BranchManager::open(context.store)?;
    warn_gitignore(&manager);
    Ok((manager, instance))
}

fn current_dir() -> Result<Utf8PathBuf> {
    let cwd = std::env::current_dir().context("could not read current directory")?;
    Utf8PathBuf::from_path_buf(cwd).map_err(|path| {
        anyhow::anyhow!(
            "current directory is not valid UTF-8: {}",
            Utf8Path::from_path(&path)
                .map(ToString::to_string)
                .unwrap_or_else(|| path.display().to_string())
        )
    })
}

#[cfg(test)]
mod tests {
    use super::{DEFINITION_REFERENCE, reference_sections, reference_slug};

    #[test]
    fn slugs_drop_the_toml_punctuation_a_heading_carries() {
        assert_eq!(reference_slug("[identity]"), "identity");
        assert_eq!(reference_slug("[[render]]"), "render");
        assert_eq!(reference_slug("[ports.<name>]"), "ports");
        assert_eq!(reference_slug("[actions.<name>]"), "actions");
        assert_eq!(
            reference_slug("Tracker — .newgit/trackers/<name>.toml"),
            "tracker"
        );
        assert_eq!(
            reference_slug("Installs: use a content-addressed store"),
            "installs"
        );
        assert_eq!(reference_slug("Template variables"), "template-variables");
    }

    /// The lookup resolves by slug, so a collision would silently shadow one
    /// section with another — and the sections are derived from headings
    /// someone will add to without thinking about this file.
    #[test]
    fn every_section_has_a_unique_non_empty_slug() {
        let sections = reference_sections();
        assert!(!sections.is_empty());
        for section in &sections {
            assert!(
                !section.slug.is_empty(),
                "empty slug for `{}`",
                section.title
            );
            assert_ne!(
                section.slug, "all",
                "`all` is reserved for the whole document"
            );
        }
        let mut slugs: Vec<&str> = sections.iter().map(|s| s.slug.as_str()).collect();
        slugs.sort_unstable();
        let count = slugs.len();
        slugs.dedup();
        assert_eq!(count, slugs.len(), "duplicate reference slugs: {slugs:?}");
    }

    /// Asking for a `##` section brings its `###` subsections with it —
    /// `newgit reference resource` that stopped at `### [identity]` would be
    /// worse than useless.
    #[test]
    fn a_top_level_section_spans_its_subsections() {
        let sections = reference_sections();
        let resource = sections
            .iter()
            .find(|section| section.slug == "resource")
            .expect("resource section");
        let render = sections
            .iter()
            .find(|section| section.slug == "render")
            .expect("render section");

        assert_eq!(resource.level, 2);
        assert_eq!(render.level, 3);
        assert!(
            render.start > resource.start && render.end <= resource.end,
            "`[[render]]` is not inside the resource section"
        );
    }

    /// The sections tile the document: everything after the preamble belongs
    /// to exactly one of them, so no key is unreachable by section.
    #[test]
    fn sections_cover_the_document_without_gaps() {
        let sections = reference_sections();
        let total = DEFINITION_REFERENCE.lines().count();
        let top: Vec<_> = sections
            .iter()
            .filter(|section| section.level == 2)
            .collect();

        for pair in top.windows(2) {
            assert_eq!(
                pair[0].end, pair[1].start,
                "gap between `{}` and `{}`",
                pair[0].slug, pair[1].slug
            );
        }
        assert_eq!(
            top.last().expect("at least one section").end,
            total,
            "the last section does not reach the end of the document"
        );
    }
}

#[derive(Debug, Args)]
struct ServeArgs {
    /// Where the remote keeps everything (its database, repositories, key)
    #[arg(long, value_name = "DIR")]
    data: Utf8PathBuf,
    /// The address to listen on (port 0 picks one, and says which)
    #[arg(long, default_value = "127.0.0.1:8484")]
    listen: std::net::SocketAddr,
    /// The URL clients reach this remote at, when not the one they ask by
    /// (behind a proxy that terminates TLS, say)
    #[arg(long)]
    url: Option<String>,
    /// Who may log in: GitHub logins, comma-separated, or `*` for anyone.
    /// Empty, the default, admits no one
    #[arg(long, default_value = "")]
    allow: String,
    /// GitHub logins shut out, whatever `--allow` says
    #[arg(long, default_value = "")]
    block: String,
    /// GitHub logins who may delete any project and own any number
    #[arg(long, default_value = "")]
    admin: String,
    /// How many projects one login may own
    #[arg(long, default_value_t = 5)]
    projects_per_login: usize,
    /// The GitHub OAuth app's client id, for `newgit login` (device flow)
    #[arg(long, env = "NEWGIT_SERVE_GITHUB_CLIENT_ID")]
    github_client_id: Option<String>,
    /// Let a caller holding this secret log in as any login `--allow` admits,
    /// without GitHub (`POST /v1/dev/login`): for tests and trying changes
    /// locally
    #[arg(long, env = "NEWGIT_SERVE_DEV_LOGIN_SECRET", hide_env_values = true)]
    dev_login_secret: Option<String>,
    /// How many Git processes may run at once
    #[arg(long, default_value_t = 16)]
    git_slots: usize,
    /// A TOML file saying what GitHub is to this remote: each project's
    /// webhook secret and the token its mirrors are fetched and pushed with
    /// (`[projects."<owner>/<name>"]`, `webhook_secret`, `token`). Only its
    /// owner may read it
    #[arg(long, env = "NEWGIT_SERVE_GITHUB", value_name = "FILE")]
    github: Option<Utf8PathBuf>,
    /// Give up a stuck landing (one written down that could not be put in
    /// place, which its projects' 503s and the server's log name), and every
    /// landing stuck after it in its projects, then exit. Stop the server
    /// first. Restarting the server tries every stuck landing again; this is
    /// for one whose cause cannot be fixed. Appends a compensating landing;
    /// the log is never edited
    #[arg(long, value_name = "STAMP")]
    void_landing: Option<u64>,
}

fn serve(args: ServeArgs) -> Result<()> {
    let config = newgit_serve::Config {
        data: args.data,
        listen: args.listen,
        url: args.url,
        allowed_logins: args.allow,
        blocked_logins: args.block,
        admin_logins: args.admin,
        projects_per_login: args.projects_per_login,
        github_client_id: args.github_client_id,
        dev_login_secret: args.dev_login_secret,
        git_slots: args.git_slots,
        github: args.github,
    };
    if let Some(stamp) = args.void_landing {
        println!("{}", newgit_serve::void_landing(config, stamp)?);
        return Ok(());
    }
    newgit_serve::serve(config)
}
