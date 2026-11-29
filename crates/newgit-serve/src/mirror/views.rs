//! Views of `main` kept between pulls and exports (docs/design/serve.md,
//! decision 11, *What a pull or an export costs*).
//!
//! A pull composes `main` as its target sees it (what the mirror got from
//! here) and as a reader of everything does (what the target's withheld
//! trackers are put back from), and an export of a target that withholds
//! something composes the view it pushes. Composed afresh in a scratch
//! repository each time, each is O(history): t3code's 13k commits took three
//! seconds a view, for a one-line change. So what each root commit composes
//! to, for one readable set, is kept, the way a stored rooted history keeps
//! it (`rooted.rs`, decision 10), and each run composes only the commits that
//! are new since the last.
//!
//! **Where.** In the store of the tracker the view is rooted at, under
//! `refs/newgit/views/<tracker>/<rule>/<set key>`: outside every namespace, so no
//! request can name it. Kept only when every tracker the set reads is in
//! that store or in `public`, so the store holds nothing its readers may not
//! read already (rooted's rule); a set that reads anything else is composed
//! per run in the scratch repository, as before. The ref is a state commit
//! whose tree has `set` (the trackers read), `map/<ab>/<cd>/<rest>` (what each
//! root commit composed to, in rooted's encoding), `back/…` (for each view
//! commit, the root commit that made it: what composing's note on it says),
//! and `tips` (root commits whose every ancestor is in `map`, where the next
//! walk stops). Its parents are the view commits last asked for, so a garbage
//! collection keeps every view the map names that `main` still reaches; an
//! entry naming a view since collected is composed again, the same commit.
//!
//! **By which rule.** Each caller's own, kept apart (`…/checked/<key>` and
//! `…/trusted/<key>`): an export expands a pin only when its commit is in
//! that tracker's own history, a pull trusts every pin. They differ even on
//! `main`, whose pin of a tracker need not be on that tracker's branches.
//! An instance's fork (what a pull checks for work the target withholds) is
//! composed in the scratch repository onto the kept view of `main`, and is
//! not kept.
//!
//! **Concurrency.** The pull and export threads may extend one kept view at
//! once: the ref moves by compare-and-swap, and the loser's composition is
//! used for its own run and not kept. Nothing is lost by losing: the next run
//! composes what is missing.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use camino::{Utf8Path, Utf8PathBuf};
use newgit_core::compose::{self, ComposeOptions, Composition};
use newgit_core::error::NewgitError;
use newgit_core::export_target::ExportTarget;
use newgit_core::objects::{Entry, Objects, TREE_MODE};
use newgit_core::tracker::child_id;

use crate::api::ProjectContext;
use crate::error::{ApiResult, HttpError};
use crate::names::within;
use crate::repos::{self, Store};
use crate::rooted;

use super::{Workbench, core, git_ok};

/// Whose view of `main`.
#[derive(Clone, Copy)]
pub enum Reader<'a> {
    /// An export target's: only the trackers it ships.
    Target(&'a ExportTarget),
    /// A reader of everything: what a pull puts withheld files back from.
    Everything,
}

/// How many root commits a kept view remembers as composed with everything
/// behind them: where the next walk stops.
const TIPS: usize = 16;

/// Where the view rooted at `at` for the readable set `set` is kept, in
/// `at`'s store: `checked` when a pin is expanded only if it is in its
/// tracker's own history, `trusted` when every pin is.
pub fn reference(at: &str, set: &BTreeSet<String>, checked: bool) -> String {
    let rule = if checked { "checked" } else { "trusted" };
    format!("refs/newgit/views/{at}/{rule}/{}", rooted::set_key(set))
}

/// Views rooted at one tracker for one reader, over one pull or export:
/// kept, when they may be, or composed in the scratch repository.
pub struct Views<'a> {
    bench: &'a Workbench,
    at: String,
    reader: Reader<'a>,
    /// Whether a pin is expanded only when it is in its tracker's own
    /// history (an export), or every pin is trusted (a pull).
    checked: bool,
    kept: Option<Kept>,
    /// View commit → the root commit that made it, of what was composed in
    /// the scratch repository onto a kept view (an instance's fork).
    here: HashMap<String, String>,
}

impl<'a> Views<'a> {
    /// The views of `at` as `reader` sees them, in `bench`.
    pub fn open(
        bench: &'a Workbench,
        project: &ProjectContext<'_>,
        at: &str,
        reader: Reader<'a>,
        checked: bool,
    ) -> ApiResult<Self> {
        let set: BTreeSet<String> = bench
            .definitions
            .iter()
            .filter(|definition| {
                definition.git
                    && within(&definition.name, at)
                    && match reader {
                        Reader::Target(target) => bench.ships(target, &definition.name),
                        Reader::Everything => true,
                    }
            })
            .map(|definition| definition.name.clone())
            .collect();
        let kept = Kept::open(project, at, set, checked)?;
        Ok(Self {
            bench,
            at: at.to_owned(),
            reader,
            checked,
            kept,
            here: HashMap::new(),
        })
    }

    /// The view commit of each `(ref, root commit)` of `tips` (commits on
    /// `main`'s history), each set at its ref in the scratch repository.
    pub fn of(&mut self, tips: &[(String, String)]) -> ApiResult<Vec<Option<String>>> {
        let dir = self.bench.dir();
        let Some(kept) = &mut self.kept else {
            return self.composed(tips, self.checked);
        };
        let roots: Vec<String> = tips.iter().map(|(_, root)| root.clone()).collect();
        let Some(found) = kept.compose(dir, &self.at, &roots)? else {
            self.kept = None;
            return self.composed(tips, self.checked);
        };
        let views: Vec<Option<String>> = found.into_iter().map(|found| Some(found.view)).collect();
        set_refs(dir, tips, &views)?;
        Ok(views)
    }

    /// The view commit of each `(ref, root commit)` of `tips`, commits of an
    /// instance's fork off `main` at `onto`: composed in the scratch
    /// repository onto the views of `main`, every pin trusted (the fork's
    /// own commits are in no tracker's history here), and not kept.
    pub fn beside(
        &mut self,
        tips: &[(String, String)],
        onto: &str,
    ) -> ApiResult<Vec<Option<String>>> {
        if tips.is_empty() {
            return Ok(Vec::new());
        }
        let dir = self.bench.dir();
        let Some(kept) = &mut self.kept else {
            return self.composed(tips, false);
        };
        // `main`'s history is kept whole first: every parent the fork's
        // commits stand on is there.
        if kept.compose(dir, &self.at, &[onto.to_owned()])?.is_none() {
            self.kept = None;
            return self.composed(tips, false);
        }
        let heads: Vec<String> = tips.iter().map(|(_, root)| root.clone()).collect();
        let walk = compose::walk_of(dir, &heads, &[onto.to_owned()]).map_err(core)?;
        let set = &kept.set;
        let readable = |name: &str| set.contains(name);
        let options = ComposeOptions {
            readable: &readable,
            admit: None,
        };
        let map = &mut kept.map;
        let mut known = |commit: &str| {
            map.lookup(commit)
                .map_err(|error| NewgitError::Unsupported(error.message))
        };
        let made = compose::extend(dir, &self.at, &walk, &mut known, &options).map_err(core)?;
        let mut by_root: HashMap<String, String> = HashMap::new();
        for (root, found) in made {
            // Oldest first: the first root commit with a view made it. A
            // fork commit that changed only what this reader does not read
            // has `main`'s view, which `main`'s commit made.
            if !self.here.contains_key(&found.view) && kept.map.root_of(&found.view)?.is_none() {
                self.here.insert(found.view.clone(), root.clone());
            }
            by_root.insert(root, found.view);
        }
        let mut views = Vec::with_capacity(tips.len());
        for (_, head) in tips {
            views.push(match by_root.get(head) {
                Some(view) => Some(view.clone()),
                None => kept.map.lookup(head)?.map(|found| found.view),
            });
        }
        set_refs(dir, tips, &views)?;
        Ok(views)
    }

    /// The root commit view commit `view` stands for, when it is one of
    /// these views'.
    pub fn root_of(&mut self, view: &str) -> ApiResult<Option<String>> {
        if let Some(root) = self.here.get(view) {
            return Ok(Some(root.clone()));
        }
        match &mut self.kept {
            Some(kept) => kept.map.root_of(view),
            None => Ok(compose::read_root(self.bench.dir(), view)
                .map_err(core)?
                .filter(|(tracker, _)| *tracker == self.at)
                .map(|(_, root)| root)),
        }
    }

    /// Note `views` (`(view commit, root commit)`) in the scratch repository,
    /// as composing there would have: what a split there reads. Views
    /// composed there are noted already.
    pub fn note(&self, views: &[(String, String)]) -> ApiResult<()> {
        if self.kept.is_none() || views.is_empty() {
            return Ok(());
        }
        compose::note_views(self.bench.dir(), &self.at, views).map_err(core)
    }

    /// Composed in the scratch repository, whole: for a set that may not be
    /// kept. `checked`: a pin is expanded only when it is in its tracker's
    /// own history.
    fn composed(
        &mut self,
        tips: &[(String, String)],
        checked: bool,
    ) -> ApiResult<Vec<Option<String>>> {
        let dir = self.bench.dir();
        let bench = self.bench;
        let reader = self.reader;
        let ships = |name: &str| match reader {
            Reader::Target(target) => bench.ships(target, name),
            Reader::Everything => true,
        };
        let mut histories: BTreeMap<String, HashSet<String>> = BTreeMap::new();
        if checked {
            for name in bench.list.keys() {
                let shipped = match reader {
                    Reader::Target(target) => target.ships(name),
                    Reader::Everything => true,
                };
                if !shipped {
                    continue;
                }
                let listed = git_ok(
                    dir,
                    &["rev-list", &format!("--glob=refs/trackers/{name}/heads/*")],
                )?;
                histories.insert(name.clone(), listed.lines().map(str::to_owned).collect());
            }
        }
        let admit = |name: &str, commit: &str| {
            histories
                .get(name)
                .is_some_and(|history| history.contains(commit))
        };
        let views = compose::compose(
            dir,
            &self.at,
            tips,
            &ComposeOptions {
                readable: &ships,
                admit: checked.then_some(&admit as &compose::Admit<'_>),
            },
        )
        .map_err(core)?;
        Ok(views.into_iter().map(|view| view.tip).collect())
    }
}

/// Set each of `tips`' refs at its view, in `dir`.
fn set_refs(dir: &Utf8Path, tips: &[(String, String)], views: &[Option<String>]) -> ApiResult<()> {
    let mut script = String::from("start\n");
    let mut any = false;
    for ((reference, _), view) in tips.iter().zip(views) {
        if let Some(view) = view {
            script.push_str(&format!("update {reference} {view}\n"));
            any = true;
        }
    }
    if !any {
        return Ok(());
    }
    script.push_str("prepare\ncommit\n");
    if !repos::run_stdin(dir, &["update-ref", "--stdin"], &script)? {
        return Err(HttpError::internal(format!(
            "setting the views' refs in {dir}"
        )));
    }
    Ok(())
}

/// One kept view: its store, and what it has composed.
struct Kept {
    store: Utf8PathBuf,
    reference: String,
    set: BTreeSet<String>,
    /// A pin is expanded only when it is in its tracker's own history.
    checked: bool,
    /// The trackers of `set` in `public`, when the store is another: their
    /// pins are brought into the store before composing (as rooted's).
    publics: BTreeSet<String>,
    public: Utf8PathBuf,
    map: Map,
    /// The state commit read, for the compare-and-swap.
    state: Option<String>,
    tips: Vec<String>,
}

/// What a kept view composed, as read from its state and added to since.
struct Map {
    objects: Objects,
    map: Option<String>,
    back: Option<String>,
    found: HashMap<String, Composition>,
    roots: HashMap<String, String>,
}

impl Map {
    /// What root commit `commit` composed to: `None` when it is not kept,
    /// or names a view commit the store no longer has.
    fn lookup(&mut self, commit: &str) -> ApiResult<Option<Composition>> {
        if let Some(found) = self.found.get(commit) {
            return Ok(Some(found.clone()));
        }
        let Some(map) = &self.map else {
            return Ok(None);
        };
        let Some(entry) = self
            .objects
            .entry_at(map, rooted::fanout(commit))
            .map_err(core)?
        else {
            return Ok(None);
        };
        let Some(found) = rooted::decode(&self.objects.blob(&entry.id).map_err(core)?) else {
            return Ok(None);
        };
        if !self.objects.has_commit(&found.view).map_err(core)? {
            return Ok(None);
        }
        self.found.insert(commit.to_owned(), found.clone());
        Ok(Some(found))
    }

    /// The root commit that made view commit `view`.
    fn root_of(&mut self, view: &str) -> ApiResult<Option<String>> {
        if let Some(root) = self.roots.get(view) {
            return Ok(Some(root.clone()));
        }
        let Some(back) = &self.back else {
            return Ok(None);
        };
        let Some(entry) = self
            .objects
            .entry_at(back, rooted::fanout(view))
            .map_err(core)?
        else {
            return Ok(None);
        };
        let text = String::from_utf8_lossy(&self.objects.blob(&entry.id).map_err(core)?)
            .trim()
            .to_owned();
        if text.len() != 40 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Ok(None);
        }
        self.roots.insert(view.to_owned(), text.clone());
        Ok(Some(text))
    }
}

impl Kept {
    /// The kept view of `at` for `set`, when it may be kept: every tracker
    /// `set` reads is this project's own (no link) and in `at`'s store or
    /// `public`.
    fn open(
        project: &ProjectContext<'_>,
        at: &str,
        set: BTreeSet<String>,
        checked: bool,
    ) -> ApiResult<Option<Self>> {
        if std::env::var("NEWGIT_SERVE_KEPT_VIEWS").is_ok_and(|value| value == "off") {
            return Ok(None);
        }
        if !set.contains(at) || set.iter().any(|name| project.links.contains_key(name)) {
            return Ok(None);
        }
        let own = project.own(at).store;
        if !set.iter().all(|name| {
            let there = project.own(name).store;
            there == own || there == Store::Public
        }) {
            return Ok(None);
        }
        let home = project.home();
        let store = own.dir(&home);
        if !repos::store_exists(&store) {
            return Ok(None);
        }
        let public = Store::Public.dir(&home);
        let publics: BTreeSet<String> = if own == Store::Public {
            BTreeSet::new()
        } else {
            set.iter()
                .filter(|name| project.own(name).store == Store::Public)
                .cloned()
                .collect()
        };
        let reference = reference(at, &set, checked);
        let mut objects = Objects::open(&store).map_err(core)?;
        let read = repos::git(
            &store,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{reference}^{{commit}}"),
            ],
        )?;
        let state = read
            .status
            .success()
            .then(|| String::from_utf8_lossy(&read.stdout).trim().to_owned())
            .filter(|state| !state.is_empty());
        let mut map = None;
        let mut back = None;
        let mut tips = Vec::new();
        if let Some(state) = &state {
            let tree = objects.commit(state).map_err(core)?.tree;
            let names = match objects.entry_at(&tree, "set").map_err(core)? {
                Some(entry) => {
                    String::from_utf8_lossy(&objects.blob(&entry.id).map_err(core)?).into_owned()
                }
                None => String::new(),
            };
            // Another set under the same key would be a hash collision:
            // nothing of it is used.
            if names == set_text(&set) {
                map = objects.subtree(&tree, "map").map_err(core)?;
                back = objects.subtree(&tree, "back").map_err(core)?;
                if let Some(entry) = objects.entry_at(&tree, "tips").map_err(core)? {
                    tips = String::from_utf8_lossy(&objects.blob(&entry.id).map_err(core)?)
                        .lines()
                        .map(str::trim)
                        .filter(|line| line.len() == 40)
                        .map(str::to_owned)
                        .collect();
                }
            }
        }
        Ok(Some(Self {
            store,
            reference,
            set,
            checked,
            publics,
            public,
            map: Map {
                objects,
                map,
                back,
                found: HashMap::new(),
                roots: HashMap::new(),
            },
            state,
            tips,
        }))
    }

    /// What each of `roots` (root commits of `at` in the store) composes
    /// to, composing only what is not kept yet and keeping it. `scratch`
    /// holds every tracker's branches (`refs/trackers/<t>/heads/*`), which
    /// a pin is checked against, and borrows every store. `None` when what
    /// is to be composed pins a commit the store lacks and the scratch
    /// repository has: composed here it would be left out, so it is
    /// composed there, unkept, as it always was.
    fn compose(
        &mut self,
        scratch: &Utf8Path,
        at: &str,
        roots: &[String],
    ) -> ApiResult<Option<Vec<Composition>>> {
        let mut missing = Vec::new();
        for root in roots {
            if self.map.lookup(root)?.is_none() && !missing.contains(root) {
                missing.push(root.clone());
            }
        }
        if !missing.is_empty() && !self.extend(scratch, at, &missing, roots)? {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(roots.len());
        for root in roots {
            out.push(self.map.lookup(root)?.ok_or_else(|| {
                HttpError::internal(format!("{root} of `{at}` was not composed"))
            })?);
        }
        Ok(Some(out))
    }

    /// Compose and keep what `missing` reaches that is not kept: `false`
    /// when it may not be composed in the store ([`Kept::compose`]).
    fn extend(
        &mut self,
        scratch: &Utf8Path,
        at: &str,
        missing: &[String],
        roots: &[String],
    ) -> ApiResult<bool> {
        // From where the last walk stopped; from the start when something
        // the stop stands on is gone (a view collected since).
        let mut walk = Vec::new();
        let mut unknown = Vec::new();
        let mut tips = Vec::new();
        for tip in &self.tips {
            if self.map.objects.has_commit(tip).map_err(core)? {
                tips.push(tip.clone());
            }
        }
        for stops in [tips, Vec::new()] {
            walk = compose::walk_of(&self.store, missing, &stops).map_err(core)?;
            unknown.clear();
            for commit in &walk {
                if self.map.lookup(commit)?.is_none() {
                    unknown.push(commit.clone());
                }
            }
            if stops.is_empty() || self.stands(&walk, &unknown)? {
                break;
            }
        }
        if unknown.is_empty() {
            return Ok(true);
        }
        if !self.publics.is_empty() {
            rooted::bring_public(
                &self.store,
                &self.public,
                at,
                &self.publics,
                &self.set,
                &unknown,
            )?;
        }
        let pins = pins_of(&mut self.map.objects, at, &self.set, &unknown)?;
        let mut there: Option<Objects> = None;
        for pin in pins.values().flatten() {
            if self.map.objects.has_commit(pin).map_err(core)? {
                continue;
            }
            if there.is_none() {
                there = Some(Objects::open(scratch).map_err(core)?);
            }
            if let Some(there) = &mut there
                && there.has_commit(pin).map_err(core)?
            {
                return Ok(false);
            }
        }
        let admitted = if self.checked {
            admitted(&mut self.map.objects, scratch, pins)?
        } else {
            HashSet::new()
        };
        let set = &self.set;
        let readable = |name: &str| set.contains(name);
        let admit =
            |tracker: &str, pin: &str| admitted.contains(&(tracker.to_owned(), pin.to_owned()));
        let options = ComposeOptions {
            readable: &readable,
            admit: self.checked.then_some(&admit as &compose::Admit<'_>),
        };
        let map = &mut self.map;
        let mut known = |commit: &str| {
            map.lookup(commit)
                .map_err(|error| NewgitError::Unsupported(error.message))
        };
        let made = compose::extend(&self.store, at, &walk, &mut known, &options).map_err(core)?;
        let unknown: HashSet<&String> = unknown.iter().collect();
        let fresh: Vec<(String, Composition)> = made
            .into_iter()
            .filter(|(commit, _)| unknown.contains(commit))
            .collect();
        self.record(&fresh, roots)?;
        Ok(true)
    }

    /// Whether every parent of `unknown` that `walk` does not hold is kept.
    fn stands(&mut self, walk: &[String], unknown: &[String]) -> ApiResult<bool> {
        let walked: HashSet<&String> = walk.iter().collect();
        for commit in unknown {
            for parent in self.map.objects.commit(commit).map_err(core)?.parents {
                if !walked.contains(&parent) && self.map.lookup(&parent)?.is_none() {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Keep `fresh` (in walk order, oldest first), with `roots` as the
    /// newest tips: a new state commit, swapped in for the one read.
    fn record(&mut self, fresh: &[(String, Composition)], roots: &[String]) -> ApiResult<()> {
        let mut map_adds = BTreeMap::new();
        let mut back_adds = BTreeMap::new();
        for (commit, found) in fresh {
            let blob = self.map.objects.make_blob(&rooted::encode(found));
            map_adds.insert(commit.clone(), blob);
            self.map.found.insert(commit.clone(), found.clone());
            // A view commit is made by the oldest root commit that has it:
            // later ones changed only what this reader does not read.
            if self.map.root_of(&found.view)?.is_none() {
                self.map.roots.insert(found.view.clone(), commit.clone());
                let blob = self.map.objects.make_blob(format!("{commit}\n").as_bytes());
                back_adds.insert(found.view.clone(), blob);
            }
        }
        let objects = &mut self.map.objects;
        self.map.map = rooted::insert_fanout(objects, self.map.map.as_deref(), &map_adds)?;
        self.map.back = rooted::insert_fanout(objects, self.map.back.as_deref(), &back_adds)?;
        let mut tips: Vec<String> = Vec::new();
        for tip in roots.iter().chain(&self.tips) {
            if !tips.contains(tip) {
                tips.push(tip.clone());
            }
        }
        tips.truncate(TIPS);
        let mut parents: Vec<String> = Vec::new();
        for root in roots {
            if let Some(found) = self.map.lookup(root)?
                && !parents.contains(&found.view)
            {
                parents.push(found.view);
            }
        }
        let objects = &mut self.map.objects;
        let mut entries = vec![Entry {
            mode: rooted::BLOB_MODE.to_vec(),
            name: b"set".to_vec(),
            id: objects.make_blob(set_text(&self.set).as_bytes()),
        }];
        for (name, tree) in [("back", &self.map.back), ("map", &self.map.map)] {
            if let Some(tree) = tree {
                entries.push(Entry {
                    mode: TREE_MODE.to_vec(),
                    name: name.as_bytes().to_vec(),
                    id: tree.clone(),
                });
            }
        }
        let tips_text: String = tips.iter().map(|tip| format!("{tip}\n")).collect();
        entries.push(Entry {
            mode: rooted::BLOB_MODE.to_vec(),
            name: b"tips".to_vec(),
            id: objects.make_blob(tips_text.as_bytes()),
        });
        let tree = objects.make_tree(entries);
        let commit = objects.make_commit(
            &tree,
            &parents,
            rooted::NOBODY,
            rooted::NOBODY,
            b"",
            b"kept view\n",
        );
        objects.flush().map_err(core)?;
        let zero = "0".repeat(40);
        let script = format!(
            "start\nupdate {} {commit} {}\nprepare\ncommit\n",
            self.reference,
            self.state.as_deref().unwrap_or(&zero)
        );
        // Lost to another writer: what this composed is used for this run
        // and not kept; the next composes it again.
        if repos::run_stdin(&self.store, &["update-ref", "--stdin"], &script)? {
            self.state = Some(commit);
            self.tips = tips;
        }
        Ok(())
    }
}

fn set_text(set: &BTreeSet<String>) -> String {
    set.iter().map(|name| format!("{name}\n")).collect()
}

/// Every pin, by tracker, that composing `commits` of `at` may expand, for
/// the trackers in `set`: each commit's, and what those pin in turn.
fn pins_of(
    objects: &mut Objects,
    at: &str,
    set: &BTreeSet<String>,
    commits: &[String],
) -> ApiResult<BTreeMap<String, BTreeSet<String>>> {
    let mut wanted: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut stack: Vec<(String, String)> = commits
        .iter()
        .map(|commit| (at.to_owned(), commit.clone()))
        .collect();
    while let Some((tracker, commit)) = stack.pop() {
        if !seen.insert((tracker.clone(), commit.clone())) {
            continue;
        }
        let Some(found) = objects.try_commit(&commit).map_err(core)? else {
            continue;
        };
        for (child, pin) in compose::pins_in(objects, &found.tree).map_err(core)? {
            let id = child_id(&tracker, &child);
            if !set.contains(&id) {
                continue;
            }
            wanted.entry(id.clone()).or_default().insert(pin.clone());
            stack.push((id, pin));
        }
    }
    Ok(wanted)
}

/// Of `pins`, by tracker, every `(tracker, pin)` whose pin is in that
/// tracker's own history: its branches in `scratch`
/// (`refs/trackers/<t>/heads/*`). One `rev-list` per tracker, which stops
/// where the pins meet its branches: for new commits, a few steps.
fn admitted(
    objects: &mut Objects,
    scratch: &Utf8Path,
    pins: BTreeMap<String, BTreeSet<String>>,
) -> ApiResult<HashSet<(String, String)>> {
    let mut admitted = HashSet::new();
    for (tracker, pins) in pins {
        let mut present = Vec::new();
        for pin in pins {
            if objects.has_commit(&pin).map_err(core)? {
                present.push(pin);
            }
        }
        if present.is_empty() {
            continue;
        }
        let input: String = present.iter().map(|pin| format!("{pin}\n")).collect();
        let listed = repos::git_timed(
            scratch,
            &[
                "rev-list",
                "--not",
                &format!("--glob=refs/trackers/{tracker}/heads/*"),
                "--stdin",
            ],
            Some(input.as_bytes()),
            crate::server_merge::GIT_LIMIT,
        )?;
        if !listed.status.success() {
            return Err(HttpError::internal(format!(
                "checking `{tracker}`'s pins against its history: {}",
                String::from_utf8_lossy(&listed.stderr).trim()
            )));
        }
        let outside: HashSet<String> = String::from_utf8_lossy(&listed.stdout)
            .lines()
            .map(str::to_owned)
            .collect();
        for pin in present {
            if !outside.contains(&pin) {
                admitted.insert((tracker.clone(), pin));
            }
        }
    }
    Ok(admitted)
}
