//! `newgit pull [<tracker>...]` (#345, #426): the walk that brings the
//! mounted trackers in Git up to date, from root down, taking what is new on
//! each tracker's rooted export target first, and moving each child's pin by
//! a commit in the tracker that mounts it. `newgit pull --remote`, and the
//! commits and refs both write, stay in the manager.

use std::collections::{BTreeMap, BTreeSet};

use super::{BranchManager, PROJECT_ROOT_INSTANCE, PinMove, RootedPull, descends_from};
use crate::error::{NewgitError, Result};
use crate::export_target::ExportTarget;
use crate::tracker::TrackerDefinition;

impl BranchManager {
    /// `newgit pull [<tracker>...]` (#345, #426): bring the mounted trackers
    /// in Git up to date in `instance` (the project root when `None`): every
    /// one, at any depth, or only those `trackers` names (ids).
    ///
    /// For each: a tracker with a rooted export target first takes what is
    /// new there, as `newgit pull --remote <target>` would (a fast-forward,
    /// or a real merge with its `follow` ref); then its pin moves to that,
    /// or to its `follow` ref, when it fast-forwards the pin. The pin of a
    /// tracker mounted below another lives in that tracker's commits, so
    /// moving it is a commit in that tracker, whose own pin then moves in
    /// its parent, up to root: one commit per tracker whose pins moved, made
    /// bottom-up, each `Update trackers: t3code (14 commits), ui-kit (2
    /// commits)` naming what moved below it. Root's is the view commit, on
    /// this instance's branch. No tracker's `main` moves: every
    /// commit lands on the trackers' branches for this instance, and `newgit
    /// merge` lands them on `main`. Nothing is written when no pin moves.
    ///
    /// Each passed over and named, never half-moved, without stopping the
    /// rest: a pin holding commits its ref lacks (moving it would drop them),
    /// a tracker the remote will not let the caller read (403), one whose
    /// export target cannot be pulled from (unreachable, a conflict, a file
    /// of a tracker outside Git), and one mounted in a tracker this instance
    /// does not bind. Every one read refused is an error: then nothing is
    /// known to be up to date. Trackers outside Git have no pins and are
    /// left alone.
    pub fn pull(&self, instance: Option<&str>, trackers: &[String]) -> Result<PullOutcome> {
        let walked = self.pull_walk(instance, trackers, PullMode::Everything)?;
        self.finish_pull(walked)
    }

    /// The walk of a pull, from root down: every pin that moves, and the
    /// commits each tracker mounting one makes, with nothing landed yet.
    pub(super) fn pull_walk(
        &self,
        instance: Option<&str>,
        trackers: &[String],
        mode: PullMode,
    ) -> Result<PullWalk> {
        let (slug, workspace, base) = self.pull_base(instance)?;
        let (_, index) = self.base_pins(&base)?;
        for tracker in trackers {
            if !index.contains_key(tracker)
                || !self
                    .carved
                    .iter()
                    .any(|definition| &definition.name == tracker)
            {
                let name = crate::tracker::tracker_path(tracker);
                // `newgit pull <tracker> <instance>`, as it was before the
                // instance became `--instance`.
                if self.store.find_branch(&name).is_ok() {
                    let mut command = vec!["newgit pull".to_owned()];
                    command.extend(
                        trackers
                            .iter()
                            .filter(|other| *other != tracker)
                            .map(|other| crate::tracker::tracker_path(other)),
                    );
                    command.push(format!("--instance {name}"));
                    return Err(NewgitError::Unsupported(format!(
                        "`{name}` is an instance: `{}`",
                        command.join(" ")
                    )));
                }
                return Err(NewgitError::Unsupported(format!(
                    "`{name}` is not a tracker in Git mounted here: `newgit pull` moves a mounted \
                     tracker's pin"
                )));
            }
        }
        let dropped = if slug == PROJECT_ROOT_INSTANCE {
            BTreeSet::new()
        } else {
            self.store
                .find_branch(&slug)
                .map(|branch| branch.dropped)
                .unwrap_or_default()
        };
        let targets = match mode {
            PullMode::Everything => self
                .export_targets()?
                .into_iter()
                .filter(|target| target.root.is_some())
                .collect(),
            PullMode::Upstream | PullMode::Force(..) => Vec::new(),
        };
        let mut run = PullRun {
            only: trackers.iter().cloned().collect(),
            dropped,
            targets,
            mode,
            conflict: None,
            land: Vec::new(),
            outcome: PullOutcome {
                outside_git: if trackers.is_empty() {
                    self.trackers
                        .iter()
                        .map(|definition| definition.name.clone())
                        .collect()
                } else {
                    Vec::new()
                },
                ..PullOutcome::default()
            },
        };
        let root = self.root.name.clone();
        let moved = self.pull_below(&mut run, &root, &base)?;
        Ok(PullWalk {
            slug,
            workspace,
            base,
            moved,
            run,
        })
    }

    /// Land what [`Self::pull_walk`] moved: one view commit on the
    /// instance's branch, which its workspace takes.
    pub(super) fn finish_pull(&self, walked: PullWalk) -> Result<PullOutcome> {
        let PullWalk {
            slug,
            workspace,
            base,
            moved,
            run,
        } = walked;
        let mut outcome = run.outcome;
        // Every read refused (a token used in the wrong project, a member
        // removed): whether anything is behind is unknown, so say so
        // instead of reporting success.
        let read = outcome.pulled.len()
            + outcome.up_to_date.len()
            + outcome.diverged.len()
            + outcome.no_follow.len()
            + outcome.target_failed.len();
        if read == 0 && !outcome.unreadable.is_empty() {
            return Err(NewgitError::Remote {
                status: 403,
                message: format!(
                    "no mounted tracker could be read on the remote: {}",
                    outcome
                        .unreadable
                        .iter()
                        .map(|(tracker, reason)| format!("`{tracker}` ({reason})"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            });
        }
        if moved.is_empty() {
            return Ok(outcome);
        }
        let message = pull_message(&outcome.pulled, None);
        let mounts: Vec<String> = outcome
            .pulled
            .iter()
            .filter_map(|pulled| {
                self.carved
                    .iter()
                    .find(|definition| definition.name == pulled.tracker)
                    .map(|definition| definition.mount.to_string())
            })
            .collect();
        let view = self.commit_pins(
            &slug,
            workspace.as_deref(),
            &base,
            &moved,
            &message,
            &mounts.join("`, `"),
            &[],
            &run.land,
        )?;
        outcome.view = Some(view);
        Ok(outcome)
    }

    /// Pull every tracker in Git that `tracker`'s commit `commit` pins, and
    /// those below them: the pins that moved, `(name in commit, new)`.
    fn pull_below(
        &self,
        run: &mut PullRun,
        tracker: &str,
        commit: &str,
    ) -> Result<Vec<(String, String)>> {
        let project = self.store.paths().project_root.clone();
        let pins = {
            let mut objects = crate::objects::Objects::open(&project)?;
            match objects.try_commit(commit)? {
                Some(found) => crate::compose::pins_in(&mut objects, &found.tree)?,
                None => BTreeMap::new(),
            }
        };
        let mut moved = Vec::new();
        for (name, pin) in pins {
            let id = crate::tracker::child_id(tracker, &name);
            let Some(definition) = self
                .carved
                .iter()
                .find(|definition| definition.name == id)
                .cloned()
            else {
                continue;
            };
            let new = self.pull_pinned(run, &definition, &pin)?;
            if new != pin {
                run.land.push((id, new.clone()));
                moved.push((name, new));
            }
        }
        Ok(moved)
    }

    /// Pull `definition`'s tracker, pinned at `pin`, and the trackers below
    /// it: its new commit, `pin` when nothing moved.
    fn pull_pinned(
        &self,
        run: &mut PullRun,
        definition: &TrackerDefinition,
        pin: &str,
    ) -> Result<String> {
        let tracker = definition.name.as_str();
        let mut start = pin.to_owned();
        let below = |run: &PullRun| -> Vec<String> {
            self.carved
                .iter()
                .filter(|child| child.name != tracker && descends_from(&child.name, tracker))
                .map(|child| child.name.clone())
                .filter(|child| run.only.is_empty() || run.only.contains(child))
                .collect()
        };
        if run.only.is_empty() || run.only.contains(tracker) {
            match self.pull_one(run, definition, pin)? {
                PullStep::Move(new) => start = new,
                PullStep::Stay => {}
                // Its export target ships what is under it too: none of
                // it moves, so nothing is half-moved. A tracker under it
                // that was named is listed with it.
                PullStep::Skip => {
                    if !run.only.is_empty() {
                        for child in below(run) {
                            run.outcome.with_parent.push((child, tracker.to_owned()));
                        }
                    }
                    return Ok(start);
                }
            }
        }
        // Its children's pins are its commits, and an instance that does
        // not bind it does not commit to it. Each is named when it was
        // asked for, or when it is behind: when the pull leaves it where it
        // would have moved.
        if run.dropped.contains(tracker) {
            let behind = if run.only.is_empty() {
                let mut behind = BTreeSet::new();
                self.behind_below(tracker, &start, &mut behind)?;
                behind
            } else {
                BTreeSet::new()
            };
            for child in below(run) {
                if run.only.contains(&child) || behind.contains(&child) {
                    run.outcome.unbound.push((child, tracker.to_owned()));
                }
            }
            return Ok(start);
        }
        let first = run.outcome.pulled.len();
        let moved = self.pull_below(run, tracker, &start)?;
        if moved.is_empty() {
            return Ok(start);
        }
        let message = pull_message(&run.outcome.pulled[first..], Some(tracker));
        let made = self.pin_commit(&start, &moved, &message)?;
        run.outcome
            .mounting
            .push((tracker.to_owned(), made.clone()));
        Ok(made)
    }

    /// Every tracker below `tracker`'s commit `commit`, at any depth, whose
    /// pin its `follow` ref would move forward: what a pull leaves behind
    /// when `tracker` is not bound. Its export targets are not fetched, and
    /// a tracker that cannot be read is not counted.
    fn behind_below(
        &self,
        tracker: &str,
        commit: &str,
        behind: &mut BTreeSet<String>,
    ) -> Result<()> {
        let project = self.store.paths().project_root.clone();
        let pins = {
            let mut objects = crate::objects::Objects::open(&project)?;
            match objects.try_commit(commit)? {
                Some(found) => crate::compose::pins_in(&mut objects, &found.tree)?,
                None => BTreeMap::new(),
            }
        };
        for (name, pin) in pins {
            let id = crate::tracker::child_id(tracker, &name);
            let Some(definition) = self.carved.iter().find(|definition| definition.name == id)
            else {
                continue;
            };
            if let Ok(Some(new)) = self.follow_commit(definition)
                && self.pin_move(&id, &pin, &new)? == PinMove::Forward
            {
                behind.insert(id.clone());
            }
            self.behind_below(&id, &pin, behind)?;
        }
        Ok(())
    }

    /// Where `definition`'s own pin, now `pin`, moves: what its rooted export
    /// targets add to its `follow` ref, when that fast-forwards the pin.
    /// Why it stays, or is skipped, is in the outcome.
    fn pull_one(
        &self,
        run: &mut PullRun,
        definition: &TrackerDefinition,
        pin: &str,
    ) -> Result<PullStep> {
        let tracker = definition.name.clone();
        if let PullMode::Force(forced, commit) = &run.mode
            && forced == &tracker
        {
            run.outcome.pulled.push(PulledTracker {
                commits: self.commits_between(pin, commit)?,
                tracker,
                from: String::new(),
            });
            return Ok(PullStep::Move(commit.clone()));
        }
        let upstream_only = matches!(run.mode, PullMode::Upstream);
        // A tracker the remote will not let this caller read is passed
        // over, like a missing ref, so it does not stop the rest.
        let mut new = if upstream_only {
            pin.to_owned()
        } else {
            match self.follow_commit(definition) {
                Ok(Some(new)) => new,
                Ok(None) => {
                    run.outcome
                        .no_follow
                        .push((tracker, definition.follow.clone()));
                    return Ok(PullStep::Stay);
                }
                Err(NewgitError::Remote {
                    status: 403,
                    message,
                }) => {
                    run.outcome.unreadable.push((tracker, message));
                    return Ok(PullStep::Stay);
                }
                Err(error) => return Err(error),
            }
        };
        // A pin on a line a reset dropped (`pull --remote --force`, #442),
        // with nothing of its own on it, follows the reset: it is behind, not
        // diverged, and the target is judged from the new line.
        let reset = !upstream_only && self.only_dropped(&tracker, pin, &new)?;
        let followed = new.clone();
        let pinned = pin;
        let pin = if reset { followed.as_str() } else { pin };
        let mut from: Vec<String> = if upstream_only {
            Vec::new()
        } else {
            vec![definition.follow.clone()]
        };
        let mut children: Vec<(String, String)> = Vec::new();
        let targets: Vec<ExportTarget> = run
            .targets
            .iter()
            .filter(|target| target.root.as_deref() == Some(tracker.as_str()))
            .cloned()
            .collect();
        for target in &targets {
            match self.pull_target(target, &tracker, pin, &new) {
                Ok(None) => {}
                Ok(Some(rooted)) => {
                    from.push(rooted.from);
                    new = rooted.main;
                    children.extend(rooted.children);
                }
                Err(error) => {
                    run.outcome.target_failed.push((
                        tracker,
                        target.name.clone(),
                        error.to_string(),
                    ));
                    return Ok(PullStep::Skip);
                }
            }
        }
        // Its upstream (#489) goes on top of what its targets brought. A
        // conflict passes it over, the rest of the pull still taken; asked
        // for alone (`--upstream`), it is left for a workspace to resolve.
        if let Some(upstream) = &definition.upstream {
            match self.pull_upstream_onto(&tracker, upstream, pin, &new) {
                Ok(None) => {}
                Ok(Some(Ok(rooted))) => {
                    from.push(rooted.from);
                    new = rooted.main;
                    children.extend(rooted.children);
                }
                Ok(Some(Err(conflict))) if upstream_only => {
                    run.conflict = Some(UpstreamConflict {
                        pin: pin.to_owned(),
                        conflict,
                    });
                    return Ok(PullStep::Stay);
                }
                Ok(Some(Err(conflict))) => {
                    run.outcome.upstream_failed.push((
                        tracker.clone(),
                        upstream.describe(),
                        format!(
                            "merging it conflicts ({}): `newgit pull {} --upstream` merges it \
                             here",
                            plural_files(conflict.files.len()),
                            crate::tracker::tracker_path(&tracker)
                        ),
                    ));
                }
                Err(error) if upstream_only => return Err(error),
                Err(error) => {
                    run.outcome.upstream_failed.push((
                        tracker.clone(),
                        upstream.describe(),
                        error.to_string(),
                    ));
                }
            }
        }
        let from = from.join(" and ");
        let moving = match self.pin_move(&tracker, pin, &new)? {
            PinMove::UpToDate if reset => PinMove::Forward,
            moving => moving,
        };
        Ok(match moving {
            PinMove::UpToDate => {
                run.outcome.up_to_date.push(tracker);
                PullStep::Stay
            }
            PinMove::Diverged if upstream_only => {
                return Err(NewgitError::Unsupported(format!(
                    "`{}`'s pin would move back or sideways merging its upstream, so nothing \
                     moved",
                    crate::tracker::tracker_path(&tracker)
                )));
            }
            PinMove::Diverged => {
                run.outcome
                    .diverged
                    .push((tracker, definition.follow.clone()));
                PullStep::Stay
            }
            PinMove::Forward => {
                run.outcome.pulled.push(PulledTracker {
                    commits: self.commits_between(pinned, &new)?,
                    tracker,
                    from: if reset {
                        format!("{from}, following the reset of its line")
                    } else {
                        from
                    },
                });
                run.land.extend(children);
                PullStep::Move(new)
            }
        })
    }

    /// What `tracker`'s rooted export target `target` adds to `ours` (its
    /// `follow` ref here), as `newgit pull --remote` would bring it into
    /// `main`: `None` when the target has nothing the pin or `ours` lack, or
    /// no branch yet. One fetch from the target. Moves nothing.
    fn pull_target(
        &self,
        target: &ExportTarget,
        tracker: &str,
        pin: &str,
        ours: &str,
    ) -> Result<Option<RootedPull>> {
        let Some(theirs) = self.fetch_target(target)? else {
            return Ok(None);
        };
        // Git answers "yes" truly even from a snapshot: only a "no" needs the
        // history.
        let has = |commit: &str, theirs: &str| -> Result<bool> {
            Ok(commit == theirs || self.source.is_ancestor(theirs, commit)?)
        };
        if has(pin, &theirs)? || has(ours, &theirs)? {
            return Ok(None);
        }
        self.need_history(tracker)?;
        let rooted = self.rooted_merge(target, tracker, &theirs, Some(ours))?;
        if rooted.main == ours || has(pin, &rooted.tip)? {
            return Ok(None);
        }
        Ok(Some(rooted))
    }
}

/// A tracker whose pin `newgit pull` moved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledTracker {
    pub tracker: String,
    /// Where its commits came from: its `follow` ref, and its rooted
    /// export targets that had something new (`main and github.com/acme/ui
    /// main`).
    pub from: String,
    /// How many of the tracker's commits came in.
    pub commits: usize,
}

/// What `newgit pull` did (#345, #426).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullOutcome {
    /// The trackers whose pins moved, at any depth, by id, bottom-up.
    pub pulled: Vec<PulledTracker>,
    /// The one view commit moving them all; none when no pin moved.
    pub view: Option<String>,
    /// The commit made in each tracker that mounts one whose pin moved:
    /// `(tracker, commit)`, bottom-up. Root's is `view`.
    pub mounting: Vec<(String, String)>,
    /// Trackers whose pins already have their `follow` ref.
    pub up_to_date: Vec<String>,
    /// Trackers whose pins hold commits their `follow` ref (the second
    /// item) does not, left where they are: moving them would drop those
    /// commits.
    pub diverged: Vec<(String, String)>,
    /// Trackers with no `follow` ref (the second item) to pull.
    pub no_follow: Vec<(String, String)>,
    /// Trackers the remote refused to let this caller read (403), with its
    /// reason: passed over, not pulled.
    pub unreadable: Vec<(String, String)>,
    /// Trackers whose rooted export target (the second item) could not be
    /// pulled from, with why (unreachable, a conflict): their pins stay.
    pub target_failed: Vec<(String, String, String)>,
    /// Trackers mounted in a tracker this instance does not bind (the second
    /// item): their pins are its commits, so they stay. Each is listed when
    /// it was named, or when its `follow` ref is ahead of its pin.
    pub unbound: Vec<(String, String)>,
    /// Trackers whose `upstream` (the second item, `github.com/acme/ui
    /// main`) could not be merged in, with why (a conflict, unreachable):
    /// what else the pull brought them still came in.
    pub upstream_failed: Vec<(String, String, String)>,
    /// Trackers named to pull that sit under one (the second item) whose
    /// export target could not be pulled from: they stay with it.
    pub with_parent: Vec<(String, String)>,
    /// Trackers outside Git: they have no pins, so `newgit pull` leaves
    /// them alone (`newgit tracker pull` updates one). Listed only when no
    /// tracker was named.
    pub outside_git: Vec<String>,
}

/// What a pull brings in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PullMode {
    /// Everything "update" means: each tracker's `follow` ref, its rooted
    /// export targets, and its upstream (`newgit pull`).
    Everything,
    /// Each named tracker's upstream alone (`newgit pull <tracker>
    /// --upstream`): a conflict stops the walk's tracker where it is, in
    /// [`PullRun::conflict`].
    Upstream,
    /// The tracker (the first item) moves to the commit (the second), and
    /// nothing else is fetched: the side of an upstream merge left in a
    /// workspace.
    Force(String, String),
}

/// A pull walked, nothing landed yet.
pub(super) struct PullWalk {
    pub(super) slug: String,
    pub(super) workspace: Option<camino::Utf8PathBuf>,
    /// The root commit the pull goes on.
    pub(super) base: String,
    /// The pins root's commit moves: `(name in its tree, new)`.
    pub(super) moved: Vec<(String, String)>,
    pub(super) run: PullRun,
}

/// An upstream merge that conflicts, met by [`PullMode::Upstream`].
pub(super) struct UpstreamConflict {
    /// The tracker's pin it was merged into.
    pub(super) pin: String,
    pub(super) conflict: super::RootedConflict,
}

/// One `newgit pull` under way.
pub(super) struct PullRun {
    /// The trackers named; every one when empty.
    only: BTreeSet<String>,
    /// The trackers this instance does not bind.
    dropped: BTreeSet<String>,
    /// Every export target rooted at a tracker.
    targets: Vec<ExportTarget>,
    mode: PullMode,
    /// The upstream merge that conflicted, under [`PullMode::Upstream`].
    pub(super) conflict: Option<UpstreamConflict>,
    /// Every tracker's new commit, at any depth: what lands on its branch
    /// for this instance.
    pub(super) land: Vec<(String, String)>,
    pub(super) outcome: PullOutcome,
}

/// What a pull does with one tracker's own pin.
enum PullStep {
    /// It moves here.
    Move(String),
    /// It stays; what is under it may still move.
    Stay,
    /// It, and everything under it, stays.
    Skip,
}

/// The message of a pull's commit in tracker `within` (root when `None`)
/// moving `pulled`, each named from there: `Update trackers: lib (2
/// commits), ui (1 commit)`.
pub(super) fn pull_message(pulled: &[PulledTracker], within: Option<&str>) -> String {
    let name = |tracker: &str| {
        let path = crate::tracker::tracker_path(tracker);
        match within {
            Some(within) => path
                .strip_prefix(&format!("{}/", crate::tracker::tracker_path(within)))
                .map_or_else(|| path.clone(), ToOwned::to_owned),
            None => path,
        }
    };
    format!(
        "Update trackers: {}",
        pulled
            .iter()
            .map(|pulled| format!(
                "{} ({} commit{})",
                name(&pulled.tracker),
                pulled.commits,
                if pulled.commits == 1 { "" } else { "s" }
            ))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// `12 files`, `1 file`.
fn plural_files(count: usize) -> String {
    format!("{count} file{}", if count == 1 { "" } else { "s" })
}
