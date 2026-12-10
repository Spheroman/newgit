//! A tracker's `upstream` (#489): the outside project a tracker in Git is a
//! fork of (`t3code` ← `github.com/pingdotgg/t3code`), merged in from inside
//! newgit. Its commits are read as the tracker's rooted view, as a rooted
//! export target's are, so split maps them into the tracker's own history:
//! a commit seen before (through the export target, say) is recognised, and
//! only new ones get new commits.
//!
//! Plain `newgit pull` merges it on top of what the tracker's targets
//! brought, passing it over when that conflicts. `newgit pull <tracker>
//! --upstream` merges it alone, and on a conflict leaves the merge in the
//! workspace, as `git merge` would: Git's own markers under the mount,
//! `MERGE_HEAD`, and `git commit` or `git merge --abort` to end it. What
//! `MERGE_HEAD` names is newgit's own view commit moving the tracker's pin
//! to the upstream's tip (mapped), never the foreign commit, so committing
//! the merge splits as any merge does: a tracker commit whose second parent
//! is the upstream's tip.

use camino::{Utf8Path, Utf8PathBuf};

use super::pull::{PullMode, PullOutcome, PullWalk, pull_message};
use super::{BranchManager, PROJECT_ROOT_INSTANCE, RootedConflict, RootedPull, RootedSource};
use super::{GitSource, upstream_ref};
use crate::compose::UPSTREAM_MERGE_TRAILER;
use crate::error::{NewgitError, Result};
use crate::export_target::Upstream;
use crate::tracker::tracker_path;

/// What `newgit pull <tracker> --upstream` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpstreamPull {
    /// Brought in as `newgit pull` would, in one commit (none when the pin
    /// already has it): a fast-forward, or newgit's own merge.
    Pulled(PullOutcome),
    /// The merge conflicts: it is left in the workspace to resolve.
    Merging(UpstreamMerging),
}

/// An upstream merge left in a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamMerging {
    pub tracker: String,
    /// `github.com/pingdotgg/t3code main`.
    pub upstream: String,
    /// The workspace (or the project root) holding it.
    pub place: Utf8PathBuf,
    /// The view commit `MERGE_HEAD` names.
    pub merge_head: String,
    /// The files that conflict, workspace-relative. Empty when Git merged
    /// them cleanly after all and the merge was committed.
    pub files: Vec<String>,
    /// The merge commit, when there was nothing to resolve.
    pub committed: Option<String>,
    /// How many of the upstream's commits are new.
    pub commits: usize,
}

impl BranchManager {
    /// `newgit pull <tracker> --upstream` (#489): merge `tracker`'s
    /// `upstream` into its pin in `instance` (the project root when `None`).
    ///
    /// When it fast-forwards or merges cleanly, it is the commit plain
    /// `newgit pull` would make: newgit's merge on the tracker's branch for
    /// this instance, and one `Update trackers` view commit. When it
    /// conflicts, the merge is left in the workspace, with `MERGE_HEAD` a
    /// view commit moving the pin to the upstream's tip, and `git commit`
    /// finishes it.
    ///
    /// Refused while the workspace has an operation in progress, staged
    /// changes, or changes under the mount, and when the instance does not
    /// bind the tracker or a tracker mounting it.
    pub fn pull_upstream(&self, instance: Option<&str>, tracker: &str) -> Result<UpstreamPull> {
        let definition = self
            .carved
            .iter()
            .find(|definition| definition.name == tracker)
            .cloned()
            .ok_or_else(|| {
                NewgitError::Unsupported(format!(
                    "`{}` is not a tracker in Git mounted here",
                    tracker_path(tracker)
                ))
            })?;
        let Some(upstream) = definition.upstream.clone() else {
            return Err(NewgitError::Unsupported(format!(
                "`{}` has no `upstream` to merge: declare one in its definition, `upstream = \
                 \"github.com/<owner>/<repo>\"` (`newgit reference tracker`)",
                tracker_path(tracker)
            )));
        };
        let slug = match instance {
            Some(instance) if instance != PROJECT_ROOT_INSTANCE => {
                self.store.find_branch(instance)?.slug
            }
            _ => PROJECT_ROOT_INSTANCE.to_owned(),
        };
        if slug != PROJECT_ROOT_INSTANCE {
            let dropped = self.store.find_branch(&slug)?.dropped;
            let mut at = Some(tracker.to_owned());
            while let Some(id) = at {
                if dropped.contains(&id) {
                    return Err(NewgitError::Unsupported(format!(
                        "`{}` is not bound in `{slug}`, so its upstream cannot be merged here: \
                         `newgit tracker use {}` binds it",
                        tracker_path(&id),
                        tracker_path(&id)
                    )));
                }
                at = id
                    .rsplit_once(crate::tracker::ID_SEPARATOR)
                    .map(|(parent, _)| parent.to_owned());
            }
        }
        let place = self.merge_place(&slug)?;
        self.require_ready(&place, definition.mount.as_str())?;

        let mut walked = self.pull_walk(instance, &[tracker.to_owned()], PullMode::Upstream)?;
        let Some(conflict) = walked.run.conflict.take() else {
            return Ok(UpstreamPull::Pulled(self.finish_pull(walked)?));
        };
        let PullWalk { base, .. } = walked;

        // The side of the merge: the pin moved to the upstream's tip, up to
        // root, as a pull would move it, landed nowhere.
        let forced = self.pull_walk(
            instance,
            &[tracker.to_owned()],
            PullMode::Force(tracker.to_owned(), conflict.conflict.tip.clone()),
        )?;
        if forced.base != base || forced.moved.is_empty() {
            return Err(NewgitError::Unsupported(format!(
                "`{}` moved while its upstream was being merged: pull again",
                tracker_path(tracker)
            )));
        }
        let message = format!(
            "{} to {}\n\n{UPSTREAM_MERGE_TRAILER}: {tracker}\n",
            pull_message(&forced.run.outcome.pulled, None),
            upstream.describe()
        );
        let side = self.pin_commit(&base, &forced.moved, &message)?;
        self.leave_merge(
            &place,
            &definition.mount,
            tracker,
            &upstream,
            &conflict,
            &side,
            &forced.run.land,
        )
    }

    /// What `tracker`'s `upstream` adds to `ours` (its commit a pull has
    /// got to, on its pin `pin`): `None` when the pin or `ours` has it
    /// already, a conflict when merging it does. One fetch. Moves nothing.
    pub(super) fn pull_upstream_onto(
        &self,
        tracker: &str,
        upstream: &Upstream,
        pin: &str,
        ours: &str,
    ) -> Result<Option<std::result::Result<RootedPull, RootedConflict>>> {
        let theirs = self.fetch_upstream(tracker, upstream)?.ok_or_else(|| {
            NewgitError::Unsupported(format!(
                "{} has no branch `{}`",
                upstream.url, upstream.branch
            ))
        })?;
        let has = |commit: &str, theirs: &str| -> Result<bool> {
            Ok(commit == theirs || self.source.is_ancestor(theirs, commit)?)
        };
        if has(pin, &theirs)? || has(ours, &theirs)? {
            return Ok(None);
        }
        self.need_history(tracker)?;
        let source = RootedSource::upstream(tracker, upstream);
        Ok(
            match self.rooted_merge_from(&source, tracker, &theirs, Some(ours))? {
                Ok(rooted) if rooted.main == ours || has(pin, &rooted.tip)? => None,
                Ok(rooted) => Some(Ok(rooted)),
                Err(conflict) => Some(Err(conflict)),
            },
        )
    }

    /// Fetch `tracker`'s upstream's branch into its `tip` ref: the commit it
    /// is at, or `None` when there is no such branch.
    fn fetch_upstream(&self, tracker: &str, upstream: &Upstream) -> Result<Option<String>> {
        let root = self.store.paths().project_root.clone();
        let tip = upstream_ref(tracker, "tip");
        let fetched = crate::source::run_git_env(
            &[
                "-C",
                root.as_str(),
                "fetch",
                "--quiet",
                "--no-tags",
                &upstream.fetch_url(),
                &format!("+refs/heads/{}:{tip}", upstream.branch),
            ],
            &[],
        );
        match fetched {
            Ok(_) => Ok(Some(self.source.rev_parse(&tip)?)),
            Err(NewgitError::SourceCommand { stderr, .. })
                if stderr.contains("couldn't find remote ref") =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// The working tree a merge in instance `slug` is left in: its
    /// workspace, or the project root while its branch is checked out.
    fn merge_place(&self, slug: &str) -> Result<Utf8PathBuf> {
        if slug != PROJECT_ROOT_INSTANCE {
            let branch = self.store.find_branch(slug)?;
            self.require_workspace(&branch)?;
            return Ok(branch.workspace_path);
        }
        let project = self.store.paths().project_root.clone();
        let branch = self.project_branch().ok_or_else(|| {
            NewgitError::Unsupported("the project root has no branch of its own".to_owned())
        })?;
        let checked_out = crate::source::run_git_env(
            &["-C", project.as_str(), "symbolic-ref", "-q", "HEAD"],
            &[],
        )
        .is_ok_and(|head| head.trim() == format!("refs/heads/{branch}"));
        if !checked_out {
            return Err(NewgitError::Unsupported(format!(
                "the project root is not on its branch `{branch}`, so a merge cannot be left \
                 there: `git switch {branch}` first"
            )));
        }
        Ok(project)
    }

    /// Refuse to start a merge in `place` that Git could not finish: one
    /// already under way, staged changes, or changes under `mount`.
    fn require_ready(&self, place: &Utf8Path, mount: &str) -> Result<()> {
        if let Some(what) = crate::evict::operation_in_progress(place)? {
            return Err(NewgitError::Unsupported(format!(
                "{place} is in the middle of {what}: finish it (`git status`) and pull again"
            )));
        }
        let git = |args: &[&str]| -> Result<String> {
            let mut full = vec!["-C", place.as_str()];
            full.extend(args);
            crate::source::run_git_env(&full, &[])
        };
        let staged = git(&["diff", "--cached", "--name-only"])?;
        if !staged.is_empty() {
            return Err(NewgitError::Unsupported(format!(
                "{place} has staged changes ({}): commit or unstage them, then pull again",
                staged.lines().take(5).collect::<Vec<_>>().join(", ")
            )));
        }
        let dirty = git(&[
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--",
            mount,
        ])?;
        if !dirty.is_empty() {
            return Err(NewgitError::Unsupported(format!(
                "`{mount}` has uncommitted changes, which a merge there would mix with \
                 upstream's: commit or stash them, then pull again"
            )));
        }
        Ok(())
    }

    /// Leave the merge of `conflict` in `place`, as `git merge` leaves one
    /// that conflicts. `side` is the root commit moving `tracker`'s pin to
    /// the upstream's tip; `land` the commits made in the trackers mounting
    /// it, kept by a ref until the merge is committed and split.
    #[allow(clippy::too_many_arguments)]
    fn leave_merge(
        &self,
        place: &Utf8Path,
        mount: &Utf8Path,
        tracker: &str,
        upstream: &Upstream,
        conflict: &super::pull::UpstreamConflict,
        side: &str,
        land: &[(String, String)],
    ) -> Result<UpstreamPull> {
        let project = self.store.paths().project_root.clone();
        let tip = &conflict.conflict.tip;
        // Kept until the merge is split: a pin does not keep what it pins.
        let keep = |name: &str, commit: &str| {
            self.source
                .update_ref(&upstream_ref(tracker, &format!("merging/{name}")), commit)
        };
        for stale in crate::source::run_git_env(
            &[
                "-C",
                project.as_str(),
                "for-each-ref",
                "--format=%(refname)",
                &upstream_ref(tracker, "merging/"),
            ],
            &[],
        )?
        .lines()
        {
            let _ = self.source.delete_ref(stale);
        }
        keep("tip", tip)?;
        keep("root", side)?;
        for (id, commit) in land.iter().chain(&conflict.conflict.children) {
            keep(&format!("trackers/{id}"), commit)?;
        }
        let view_ref = upstream_ref(tracker, "merging/view");
        let view = self.compose_here(&view_ref, side)?.ok_or_else(|| {
            NewgitError::Unsupported("the upstream's side composes to nothing".to_owned())
        })?;

        // The base: the side's view with the mount as the merge base of the
        // pin and the upstream's tip has it, in the tracker's own history.
        let base_commit = {
            let base = crate::source::run_git_env(
                &["-C", project.as_str(), "merge-base", &conflict.pin, tip],
                &[],
            )
            .ok()
            .and_then(|line| line.lines().next().map(ToOwned::to_owned));
            let mut objects = crate::objects::Objects::open(&project)?;
            let side_tree = objects.commit(&view)?.tree;
            let theirs_tree = crate::compose::view_tree(&mut objects, tip)?;
            let at_mount = if mount.as_str() == "." {
                Some(side_tree.clone())
            } else {
                objects.subtree(&side_tree, mount.as_str())?
            };
            if at_mount.as_deref().unwrap_or(crate::objects::EMPTY_TREE) != theirs_tree {
                return Err(NewgitError::Unsupported(format!(
                    "`{}` shares `{mount}` with another tracker, so its upstream's conflicts \
                     cannot be left there alone: merge it on its export target and `newgit \
                     pull` it",
                    tracker_path(tracker)
                )));
            }
            let base_tree = match &base {
                Some(base) => crate::compose::view_tree(&mut objects, base)?,
                None => crate::objects::EMPTY_TREE.to_owned(),
            };
            let entry = (base_tree != crate::objects::EMPTY_TREE)
                .then(|| (crate::objects::TREE_MODE.to_vec(), base_tree.clone()));
            let tree = if mount.as_str() == "." {
                base_tree
            } else {
                objects.set_path(&side_tree, mount.as_str(), entry)?
            };
            objects.flush()?;
            crate::source::run_git_env(
                &[
                    "-C",
                    project.as_str(),
                    "commit-tree",
                    &tree,
                    "-m",
                    "upstream merge base",
                ],
                &[],
            )?
        };
        keep("base", &base_commit)?;

        // A workspace is a clone of its own: both reach it first.
        if place != project {
            GitSource::fetch_refs(
                &["-C", place.as_str()],
                project.as_str(),
                &[
                    format!("+{view_ref}:refs/newgit/upstream-merge/head"),
                    format!(
                        "+{}:refs/newgit/upstream-merge/base",
                        upstream_ref(tracker, "merging/base")
                    ),
                ],
                None,
            )?;
        }
        let (merge_head, base) = (view, base_commit);

        let git = |args: &[&str]| -> Result<String> {
            let mut full = vec!["-C", place.as_str()];
            full.extend(args);
            crate::source::run_git_env(&full, &[])
        };
        let head = git(&["rev-parse", "HEAD"])?;
        let label = upstream.describe();
        let merged = crate::git::command()
            .args([
                "-C",
                place.as_str(),
                "merge-recursive",
                &base,
                "--",
                "HEAD",
                &merge_head,
            ])
            .env(format!("GITHEAD_{merge_head}"), &label)
            .output()
            .map_err(|source| NewgitError::Unsupported(format!("git merge-recursive: {source}")))?;
        let clean = match merged.status.code() {
            Some(0) => true,
            Some(1) => false,
            _ => {
                // Nothing to resolve: whatever it wrote goes back.
                let _ = git(&["reset", "-q", "--merge", "HEAD"]);
                return Err(NewgitError::Unsupported(format!(
                    "Git could not merge {label} into `{mount}`: {}",
                    String::from_utf8_lossy(&merged.stderr).trim()
                )));
            }
        };
        let git_path = |name: &str| -> Result<Utf8PathBuf> {
            let path = Utf8PathBuf::from(git(&["rev-parse", "--git-path", name])?);
            Ok(if path.is_absolute() {
                path
            } else {
                place.join(path)
            })
        };
        let write = |name: &str, text: &str| -> Result<()> {
            let path = git_path(name)?;
            std::fs::write(&path, text).map_err(|source| NewgitError::io(&path, source))
        };
        let message = format!(
            "Merge `{}/{}` into {}",
            upstream.url,
            upstream.branch,
            tracker_path(tracker)
        );
        git(&["update-ref", "ORIG_HEAD", &head])?;
        write("MERGE_HEAD", &format!("{merge_head}\n"))?;
        write("MERGE_MSG", &format!("{message}\n"))?;
        // Exactly this, with no newline: without it `git commit` drops
        // `HEAD`, which the side descends from, and keeps the side alone.
        write("MERGE_MODE", "no-ff")?;

        let files: Vec<String> = git(&["diff", "--name-only", "--diff-filter=U"])?
            .lines()
            .map(ToOwned::to_owned)
            .collect();
        let committed = if clean {
            git(&["commit", "-q", "--no-edit"])
                .ok()
                .and_then(|_| git(&["rev-parse", "HEAD"]).ok())
        } else {
            None
        };
        Ok(UpstreamPull::Merging(UpstreamMerging {
            tracker: tracker.to_owned(),
            upstream: label,
            place: place.to_path_buf(),
            merge_head,
            files,
            committed,
            commits: conflict.conflict.commits,
        }))
    }
}
