use std::collections::BTreeSet;

use camino::{Utf8Path, Utf8PathBuf};

use crate::branch::BranchInstance;
use crate::checkpoint::CheckpointLog;
use crate::error::{NewgitError, Result};
use crate::materializer::{is_template_name, workspace_marker_path};
use crate::resource::Ownership;
use crate::store::{MetadataStore, read_subdirs_sorted};
use crate::tracker_repo::{parse_tracker_state_ref, tracker_names};

/// What one cleanup pass did, or would do under `--dry-run`. Garbage
/// collection has to be reportable to be trustworthy: every list here is
/// something that disappeared (or would).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanupOutcome {
    pub dry_run: bool,
    /// Instances whose workspace was gone, so newgit finished the teardown.
    pub finalized: Vec<FinalizedInstance>,
    /// Workspace directories with no binding record at all.
    pub orphan_workspaces: Vec<Utf8PathBuf>,
    /// Files newgit left under the workspace root that nothing uses
    /// ([`stray_files`]).
    pub stray_files: Vec<Utf8PathBuf>,
    /// Pid files retired to `stopped` because their process group is gone.
    /// Retired, not removed: the file's presence is what `status` uses to
    /// tell "newgit started this once" from "never started," so gc rewrites
    /// the stale number rather than deleting the record of it.
    pub retired_pids: Vec<Utf8PathBuf>,
    /// State directories for instances that are gone entirely — unlike
    /// `retired_pids`, there is no instance left for anything to ask about
    /// these, so they are actually removed.
    pub dead_state: Vec<Utf8PathBuf>,
    /// Checkpoint logs discarded because their instance is archived and the
    /// caller asked for it. Empty unless purging was requested.
    pub purged_checkpoints: Vec<PurgedCheckpoints>,
    /// Checkpoints retention collected (#446): `evict` checkpoints a later
    /// eviction superseded, and those a restore that succeeded took on its
    /// way ([`crate::checkpoint::superseded`]).
    pub collected_checkpoints: Vec<CollectedCheckpoint>,
    /// What the store's objects reached only by `collected_checkpoints` take
    /// on disk, by `git rev-list --disk-usage`: what Git frees once they are
    /// older than its grace period.
    pub collected_bytes: u64,
    pub pruned: Vec<PrunedRev>,
    /// Install-store entries no live instance keys to any more — the trees
    /// of lockfiles that have since moved on.
    pub pruned_installs: Vec<PrunedInstall>,
    /// Lane revs kept alive solely because a checkpoint still points at
    /// them — the constraint pruning must never violate, surfaced so the
    /// retained disk is explained rather than mysterious.
    pub pinned_by_checkpoints: usize,
    /// How many of those belong to instances that are already archived — the
    /// ones `--purge-archived` can release.
    pub pinned_by_archived: usize,
    pub warnings: Vec<String>,
}

impl CleanupOutcome {
    pub fn is_empty(&self) -> bool {
        self.finalized.is_empty()
            && self.orphan_workspaces.is_empty()
            && self.stray_files.is_empty()
            && self.retired_pids.is_empty()
            && self.dead_state.is_empty()
            && self.purged_checkpoints.is_empty()
            && self.collected_checkpoints.is_empty()
            && self.pruned.is_empty()
            && self.pruned_installs.is_empty()
    }
}

/// One dropped install-store entry. Entries are a cache keyed on inputs
/// that are still on disk, so dropping one costs a reinstall, never data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrunedInstall {
    pub resource: String,
    pub key: String,
    pub path: Utf8PathBuf,
}

/// Whether an operation that archives an instance also discards the
/// checkpoints it leaves behind. Keeping them is the default: a checkpoint
/// pins the lane revs its undo would need, and newgit never breaks an undo
/// on its own initiative. Purging says the undo will never be wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchivedCheckpoints {
    Keep,
    Purge,
}

/// One instance's discarded checkpoint history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgedCheckpoints {
    /// The instance's slug — its binding record is already archived, so this
    /// is the only name that still exists on disk.
    pub slug: String,
    pub checkpoints: usize,
    /// Store refs the checkpoints held (`refs/newgit/checkpoints/<slug>/*`).
    pub source_refs: usize,
    pub dir: Utf8PathBuf,
}

/// One checkpoint retention collected: its record and the store ref that
/// held its source are deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectedCheckpoint {
    /// The instance's slug: the name its history is kept under, which
    /// outlives an archived record.
    pub slug: String,
    pub id: String,
    pub reason: crate::checkpoint::CheckpointReason,
    /// For one a restore took: the evict checkpoint that restore brought
    /// back.
    pub restore_of: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizedInstance {
    pub name: String,
    pub workspace: Utf8PathBuf,
    pub hooks: Vec<HookOutcome>,
    /// Where the binding record was archived to; None under `--dry-run`.
    pub archived_record: Option<Utf8PathBuf>,
    /// What became of it on the project's remote, when it was registered
    /// there: taken off, as `remove` does, so the name is free there too.
    pub remote: Option<FinalizedRemote>,
}

/// A finished instance on the project's remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinalizedRemote {
    /// Removed from `project`: its forks deleted, its token revoked.
    Removed { project: String },
    /// `--dry-run`: would be removed from `project`.
    WouldRemove { project: String },
    /// `project` could not be reached or refused (`error`): it is still
    /// registered there, and removed before the name registers again.
    Left { project: String, error: String },
}

/// One resource's cleanup hook, and why it did or did not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookOutcome {
    pub resource: String,
    pub ownership: Ownership,
    pub detail: HookDetail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDetail {
    Ran {
        command: String,
        ok: bool,
        log: Utf8PathBuf,
    },
    /// Would have run, but this was a dry run.
    WouldRun(String),
    /// `project` or `user` ownership: shared beyond this instance.
    SkippedOwnership,
    /// No `[cleanup] command` defined.
    NoHook,
    /// The hook's command still had an unresolved `{{...}}`, so running it
    /// would have passed a literal placeholder to a destructive command.
    SkippedUnresolved {
        command: String,
        placeholder: String,
    },
    /// Not run: the checkpoint `remove` took first could not capture the
    /// resource, so its state is in no checkpoint, and running this (a
    /// `dropdb`, say) would delete it. `remove --force` runs it.
    SkippedUncaptured(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrunedRev {
    pub tracker: String,
    pub rev: String,
}

/// Whether per-branch teardown may run this resource's cleanup hook at all.
/// Ownership decides, not the presence of a command: a `user`-owned pnpm
/// store with a cleanup command must still survive `newgit remove`.
pub fn may_tear_down(ownership: Ownership) -> bool {
    ownership.per_branch_teardown_may_touch()
}

/// Everything that keeps a lane rev alive, kept apart by where the claim
/// came from so cleanup can explain retained disk instead of just retaining
/// it.
///
/// Checkpoints are roots even for instances whose binding record has been
/// archived. A checkpoint pointing at a pruned rev is not a smaller store,
/// it is a broken undo.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotRoots {
    /// Claimed by a surviving instance's tracker binding.
    pub bindings: BTreeSet<(String, String)>,
    /// Claimed by any checkpoint record, live or archived.
    pub checkpoints: BTreeSet<(String, String)>,
    /// The subset of `checkpoints` claimed only by instances whose binding
    /// record is gone. These are the claims a purge can release, so cleanup
    /// can say so instead of reporting retained disk with no way out.
    pub archived_checkpoints: BTreeSet<(String, String)>,
    /// Claimed by a lane's own head, which new instances project.
    pub lane_heads: BTreeSet<(String, String)>,
}

impl SnapshotRoots {
    /// `branches` is the set of instances that survive the cleanup pass, not
    /// everything on disk — a record about to be archived must not keep its
    /// unreferenced captures alive.
    ///
    /// `archived` says what to do with the checkpoint logs of instances that
    /// have no surviving record: `Keep` (the default) treats them as roots
    /// like any other checkpoint, `Purge` ignores them, because the caller is
    /// discarding them in the same pass — which is what makes a purging dry
    /// run report exactly what the real run would remove.
    pub fn collect(
        store: &MetadataStore,
        branches: &[BranchInstance],
        archived: ArchivedCheckpoints,
    ) -> Result<Self> {
        Self::collect_except(store, branches, archived, &BTreeSet::new())
    }

    /// [`Self::collect`], leaving out the checkpoints in `collected` (`(slug,
    /// id)`), which retention drops in the same pass: what makes a dry run
    /// report the revs the real run releases.
    pub fn collect_except(
        store: &MetadataStore,
        branches: &[BranchInstance],
        archived: ArchivedCheckpoints,
        collected: &BTreeSet<(String, String)>,
    ) -> Result<Self> {
        let mut roots = Self::default();

        for branch in branches {
            for (tracker, binding) in &branch.trackers {
                if let Some(rev) = &binding.content_rev {
                    roots.bindings.insert((tracker.clone(), rev.clone()));
                }
            }
        }

        let live_slugs: BTreeSet<&str> =
            branches.iter().map(|branch| branch.slug.as_str()).collect();
        let mut live_claims: BTreeSet<(String, String)> = BTreeSet::new();
        let mut archived_claims: BTreeSet<(String, String)> = BTreeSet::new();
        for slug in store.checkpointed_slugs()? {
            let claims = if live_slugs.contains(slug.as_str()) {
                &mut live_claims
            } else if archived == ArchivedCheckpoints::Purge {
                continue;
            } else {
                &mut archived_claims
            };
            let log = CheckpointLog::new(store.checkpoint_dir(&slug), &slug);
            for record in log.list()? {
                if collected.contains(&(slug.clone(), record.id.clone())) {
                    continue;
                }
                for state in &record.tracker_states {
                    if let Some(rev) = &state.content_rev {
                        claims.insert((state.name.clone(), rev.clone()));
                    }
                }
                for state in &record.resource_states {
                    if let Some((tracker, rev)) =
                        state.state_ref.as_deref().and_then(parse_tracker_state_ref)
                    {
                        claims.insert((tracker.to_owned(), rev.to_owned()));
                    }
                }
            }
        }
        // A rev a live instance's checkpoint also claims is not something a
        // purge could release, so it does not count as archived-held.
        roots.archived_checkpoints = archived_claims.difference(&live_claims).cloned().collect();
        roots.checkpoints = live_claims.union(&archived_claims).cloned().collect();

        // Only a tracker that still has a definition gets to call its head "the
        // thing new instances project" — otherwise `tracker remove` could
        // delete a definition and its lane's head would stay pinned forever,
        // since a lane's refs outlive the file that named it.
        let defined: BTreeSet<String> = store
            .load_tracker_definitions()?
            .into_iter()
            .map(|tracker| tracker.name)
            .collect();
        let paths = store.paths();
        for lane in tracker_names(&paths.tracker_store)? {
            if !defined.contains(&lane) {
                continue;
            }
            if let Some(head) = crate::tracker_repo::TrackerRepo::new(
                &paths.tracker_store,
                &paths.tracker_checkouts,
                &lane,
            )
            .main()
            {
                roots.lane_heads.insert((lane, head));
            }
        }

        Ok(roots)
    }

    pub fn contains(&self, tracker: &str, rev: &str) -> bool {
        let key = (tracker.to_owned(), rev.to_owned());
        self.bindings.contains(&key)
            || self.checkpoints.contains(&key)
            || self.lane_heads.contains(&key)
    }

    /// Revs held only because some checkpoint references them — the disk a
    /// user might otherwise expect cleanup to have reclaimed.
    pub fn pinned_only_by_checkpoints(&self) -> impl Iterator<Item = &(String, String)> {
        self.checkpoints
            .iter()
            .filter(|key| !self.bindings.contains(*key) && !self.lane_heads.contains(*key))
    }

    /// Of those, the ones no live instance's checkpoint also claims: purging
    /// the archived logs would release exactly these.
    pub fn pinned_only_by_archived_checkpoints(&self) -> impl Iterator<Item = &(String, String)> {
        self.pinned_only_by_checkpoints()
            .filter(|key| self.archived_checkpoints.contains(*key))
    }
}

/// Workspace directories under `workspace_root` that no binding record
/// claims. A workspace is a cache, so an unclaimed one is just garbage —
/// but only the records can say which ones are claimed.
///
/// Deletion is deliberately narrower than "unclaimed": a directory is
/// removed only if newgit can prove it made it (it carries a workspace
/// marker) or there is nothing to lose (it is empty). `[workspace] root` is
/// user-configurable and might point somewhere shared, and "newgit deleted a
/// directory it did not create" is not a failure mode worth risking to
/// reclaim disk. Anything else is reported as unrecognized and left alone.
///
/// A template (`templates`: those a live binding uses) has no marker, but
/// its name says newgit made it, and one no binding uses is garbage too,
/// the full one included: the next spawn makes it again. So is a build
/// cache clone left beside a workspace that is gone.
pub fn orphan_workspaces(
    workspace_root: &Utf8Path,
    branches: &[BranchInstance],
    templates: &BTreeSet<Utf8PathBuf>,
) -> Result<(Vec<Utf8PathBuf>, Vec<String>)> {
    let claimed: BTreeSet<&Utf8Path> = branches
        .iter()
        .map(|branch| branch.workspace_path.as_path())
        .collect();

    let mut orphans = Vec::new();
    let mut warnings = Vec::new();
    for dir in read_subdirs_sorted(workspace_root)? {
        if claimed.contains(dir.as_path()) {
            continue;
        }
        if dir.file_name().is_some_and(is_template_name) {
            if !templates.contains(&dir) {
                orphans.push(dir);
            }
            continue;
        }
        // A cache clone a seeding cut short left beside a workspace that is
        // gone; one beside a live workspace is that seeding's own, and the
        // next one replaces it.
        if let Some(owner) = dir
            .file_name()
            .and_then(|name| name.strip_prefix('.')?.strip_suffix(".seeding"))
        {
            if !claimed.contains(dir.with_file_name(owner).as_path()) {
                orphans.push(dir);
            }
            continue;
        }
        // What a restore that was cut short or failed kept of the user's
        // work: never an orphan, whatever is in it.
        if dir.file_name().is_some_and(is_saved_copy_name) {
            continue;
        }
        if workspace_marker_path(&dir).is_file() || is_empty_dir(&dir)? {
            orphans.push(dir);
        } else {
            warnings.push(format!(
                "{dir} sits under the workspace root but has no binding record and no newgit \
                 workspace marker, so newgit did not remove it — delete it yourself if it is junk"
            ));
        }
    }
    Ok((orphans, warnings))
}

/// Files newgit left under the workspace root that nothing uses: a
/// template's lock from before locks moved to `.newgit/local/`, and the
/// probe a seeding beside a workspace that is gone made to see whether the
/// filesystem clones.
pub fn stray_files(
    workspace_root: &Utf8Path,
    branches: &[BranchInstance],
) -> Result<Vec<Utf8PathBuf>> {
    let claimed: BTreeSet<&Utf8Path> = branches
        .iter()
        .map(|branch| branch.workspace_path.as_path())
        .collect();
    let entries = match std::fs::read_dir(workspace_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(NewgitError::io(workspace_root, source)),
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
            continue;
        };
        let path = workspace_root.join(&name);
        let old_lock = name.strip_suffix(".lock").is_some_and(is_template_name);
        let probe = name
            .strip_prefix('.')
            .and_then(|name| name.strip_suffix(".seeding.probe"))
            .is_some_and(|owner| !claimed.contains(workspace_root.join(owner).as_path()));
        if old_lock || probe {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

/// Whether a directory name under the workspace root is a saved copy a
/// restore made (`.<name>.interrupted-restore`, `.<name>.restore-failed`,
/// with `-2`, `-3`, … after a second one).
pub fn is_saved_copy_name(name: &str) -> bool {
    name.starts_with('.')
        && [".interrupted-restore", ".restore-failed"]
            .iter()
            .any(|what| match name.find(what) {
                Some(at) => {
                    let rest = &name[at + what.len()..];
                    rest.is_empty()
                        || rest
                            .strip_prefix('-')
                            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                }
                None => false,
            })
}

fn is_empty_dir(path: &Utf8Path) -> Result<bool> {
    let mut entries = std::fs::read_dir(path).map_err(|source| NewgitError::io(path, source))?;
    Ok(entries.next().is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_state_refs_parse_and_others_are_ignored() {
        assert_eq!(
            parse_tracker_state_ref("tracker:db-snapshots@77e10b2c4451"),
            Some(("db-snapshots", "77e10b2c4451"))
        );
        assert_eq!(parse_tracker_state_ref("hash:9921aa04d2e1"), None);
        assert_eq!(parse_tracker_state_ref("pv_9"), None);
    }

    #[test]
    fn ownership_gates_per_branch_teardown() {
        assert!(may_tear_down(Ownership::Branch));
        assert!(may_tear_down(Ownership::Workspace));
        assert!(may_tear_down(Ownership::External));
        assert!(!may_tear_down(Ownership::Project));
        assert!(!may_tear_down(Ownership::User));
    }
}
