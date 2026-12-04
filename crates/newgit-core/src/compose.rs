//! A workspace's Git is a view composed from pinned trackers
//! (docs/design/trackers.md, *Compose* and *Split*).
//!
//! Every tracker in Git is its own history, stored relative to its own root.
//! A parent records the commit of each child it mounts as a gitlink, a
//! *pin*, at `.newgit/pins/<name>`. The root tracker's history is the view's
//! shape: each root commit composes to exactly one view commit, and
//! splitting a view commit makes exactly one root commit.
//!
//! - [`compose`] walks a root's history and expands every readable pin into
//!   files under its mount. That is all a child contributes: its tree at the
//!   pin, and the author, dates, and message of that one commit when it holds
//!   the work. A child's parents are never read, so its own history stays in
//!   its own repo, no view reaches it, and a store holding root's history and
//!   each pinned commit alone composes the very same ids. A commit that adds
//!   a mount or moves a pin, from whatever history, is one ordinary view
//!   commit. Rebuilt commits come back as the originals they were split from,
//!   signatures included, wherever their bytes allow.
//! - [`split`] takes view commits (an agent's work, a merge) and makes one
//!   root commit for each, with a commit in each child the work changed and
//!   every other pin reused.
//!
//! Which root commit a view commit stands for is kept in a note on it
//! (`refs/notes/newgit-composed`): `<tracker> <commit>`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write as _;

use camino::{Utf8Path, Utf8PathBuf};

use crate::error::{NewgitError, Result};
use crate::objects::{Commit, EMPTY_TREE, GITLINK_MODE, Objects, TREE_MODE, run};
use crate::tracker::{
    DEFINITIONS_DIR, ROOT_TRACKER, TrackerDefinition, child_id, leaf_name, name_fits_id, owner_of,
    tracker_path,
};

/// Where a parent keeps the commits of the children it mounts.
pub const PINS_DIR: &str = ".newgit/pins";

/// Where each view commit names the root commit it stands for.
pub const NOTES_REF: &str = "refs/notes/newgit-composed";

/// Where a rebuilt view commit names the commit it stands for — its
/// canonical id, the commit as its author made it — when the two differ (a
/// view without every tracker cannot rebuild the original). Commits given
/// back as their originals need no note: they are the original.
pub const CANONICAL_NOTES_REF: &str = "refs/notes/newgit-canonical";

const SPLIT_TRAILER: &[u8] = b"Newgit-Split: ";

/// One line of the headers of the commit split, kept verbatim: what Git
/// stores after the committer line — a signature (`gpgsig`), a merged tag
/// (`mergetag`), an `encoding`. One trailer per line, continuation lines
/// included: a PGP signature has a line holding only a space, which Git's
/// trailer parser takes for a blank line, so continuation lines left as
/// they are would hide every trailer from `git log --format=%(trailers)`.
const HEADER_TRAILER: &[u8] = b"Newgit-Split-Header: ";

/// `message` with the trailers a root commit split from view commit
/// `source` carries: the view commit's `headers`, and its id. It ends the
/// way `message` did — the same run of newlines, often none (GitHub's merge
/// commits have no final newline) — so composing it back gives the
/// original message byte for byte.
pub(crate) fn with_split_trailers(message: &[u8], source: &str, headers: &[u8]) -> Vec<u8> {
    let body_len = message.len()
        - message
            .iter()
            .rev()
            .take_while(|&&byte| byte == b'\n')
            .count();
    let (body, ending) = message.split_at(body_len);
    let mut out = body.to_vec();
    out.extend_from_slice(b"\n\n");
    for line in headers.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        out.extend_from_slice(HEADER_TRAILER);
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    out.extend_from_slice(SPLIT_TRAILER);
    out.extend_from_slice(source.as_bytes());
    out.extend_from_slice(ending);
    out
}

/// What a root commit's trailers say about the view commit it was split
/// from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SplitFrom {
    pub source: String,
    pub message: Vec<u8>,
    pub headers: Vec<u8>,
}

/// The reverse of [`with_split_trailers`]: `None` when `message` is not a
/// split commit's. The trailers are the last paragraph: none of their lines
/// is blank.
pub(crate) fn parse_split(message: &[u8]) -> Option<SplitFrom> {
    let body_len = message.len()
        - message
            .iter()
            .rev()
            .take_while(|&&byte| byte == b'\n')
            .count();
    let (trimmed, ending) = message.split_at(body_len);
    let (body, block) = match trimmed.windows(2).rposition(|pair| pair == b"\n\n") {
        Some(at) => (&trimmed[..at], &trimmed[at + 2..]),
        None => (&trimmed[..0], trimmed),
    };
    let mut lines: Vec<&[u8]> = block.split(|&byte| byte == b'\n').collect();
    let source = lines.pop()?.strip_prefix(SPLIT_TRAILER)?;
    let source = std::str::from_utf8(source).ok()?.to_owned();
    if source.len() != 40 || !source.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let ours = lines.iter().all(|line| line.starts_with(HEADER_TRAILER));
    let mut restored = body.to_vec();
    let mut headers = Vec::new();
    if ours {
        for line in &lines {
            headers.extend_from_slice(&line[HEADER_TRAILER.len()..]);
            headers.push(b'\n');
        }
    } else {
        // Lines that are not ours belong to the message.
        restored.extend_from_slice(b"\n\n");
        restored.extend_from_slice(&lines.join(&b'\n'));
    }
    restored.extend_from_slice(ending);
    Some(SplitFrom {
        source,
        message: restored,
        headers,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    /// The view's tip; `None` when the root composes to nothing.
    pub tip: Option<String>,
    /// How many view commits it has.
    pub commits: usize,
}

/// Tracker commits by tracker name.
pub type State = BTreeMap<String, String>;

/// Whether a commit may be expanded as a tracker's: `(tracker, commit)`.
pub type Admit<'a> = dyn Fn(&str, &str) -> bool + 'a;

/// Who is composing: which trackers they may read, and how much to trust a
/// pin.
pub struct ComposeOptions<'a> {
    /// The trackers this reader may read. A child they may not read is left
    /// out of every tree, with everything mounted inside it.
    pub readable: &'a dyn Fn(&str) -> bool,
    /// Whether `commit` may be expanded as tracker `name`'s: the endpoint
    /// checks every pin is in that tracker's own history, so a parent cannot
    /// pin another tracker's commit under a name its reader may read. `None`
    /// trusts every pin (a local store holds only your own trackers).
    pub admit: Option<&'a Admit<'a>>,
}

/// The pins in `tree`: child name → commit.
pub fn pins_in(objects: &mut Objects, tree: &str) -> Result<BTreeMap<String, String>> {
    let Some(pins) = objects.subtree(tree, PINS_DIR)? else {
        return Ok(BTreeMap::new());
    };
    Ok(objects
        .tree(&pins)?
        .into_iter()
        .filter(|entry| entry.mode == GITLINK_MODE)
        .map(|entry| (String::from_utf8_lossy(&entry.name).into_owned(), entry.id))
        .collect())
}

/// The commit root commit `root` pins tracker `id` at, through each tracker
/// it is mounted inside: `t3code__repos` is `repos` in the commit `t3code`'s
/// pin names, not a pin of root's own. `None` where any of them pins nothing.
pub fn pin_at(objects: &mut Objects, root: &str, id: &str) -> Option<String> {
    let mut commit = root.to_owned();
    for name in id.split(crate::tracker::ID_SEPARATOR) {
        let tree = objects.commit(&commit).ok()?.tree;
        commit = pins_in(objects, &tree).ok()?.remove(name)?;
    }
    Some(commit)
}

/// The tree holding the definitions of what `tree` mounts: its own
/// `.newgit/trackers/` before `access` is carved, or the root of the pinned
/// child that is mounted there (`access`, which says so in its own
/// `access.toml`).
fn definitions_tree(
    objects: &mut Objects,
    tree: &str,
    pins: &BTreeMap<String, String>,
) -> Result<Option<String>> {
    if let Some(found) = objects.subtree(tree, DEFINITIONS_DIR)? {
        return Ok(Some(found));
    }
    for (name, pin) in pins {
        let Some(commit) = objects.try_commit(pin)? else {
            continue;
        };
        if let Some(entry) = objects.entry_at(&commit.tree, format!("{name}.toml"))?
            && mount_in(&read_blob_text(objects, &entry.id)?).as_deref() == Some(DEFINITIONS_DIR)
        {
            return Ok(Some(commit.tree));
        }
    }
    Ok(None)
}

fn read_blob_text(objects: &mut Objects, id: &str) -> Result<String> {
    Ok(String::from_utf8_lossy(&objects.blob(id)?).into_owned())
}

/// A definition's `mount`, read loosely: compose needs where, not what.
fn mount_in(text: &str) -> Option<String> {
    let value: toml::Table = toml::from_str(text).ok()?;
    let mount = value
        .get("mount")
        .and_then(|mount| mount.as_str())
        .unwrap_or(".");
    Some(crate::tracker::normalize_path(Utf8Path::new(mount)).to_string())
}

/// Where each pinned child of a commit with `tree` is mounted, as that
/// commit's own definitions say.
fn mounts_of(
    objects: &mut Objects,
    commit: &str,
    tree: &str,
    all_pins: &BTreeMap<String, String>,
    wanted: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let mut mounts = BTreeMap::new();
    if wanted.is_empty() {
        return Ok(mounts);
    }
    let definitions = definitions_tree(objects, tree, all_pins)?;
    for name in wanted.keys() {
        let entry = match &definitions {
            Some(definitions) => objects.entry_at(definitions, format!("{name}.toml"))?,
            None => None,
        };
        let Some(entry) = entry else {
            return Err(NewgitError::Unsupported(format!(
                "commit {} pins `{name}` but defines no `{name}` to say where it is mounted",
                short(commit)
            )));
        };
        let text = read_blob_text(objects, &entry.id)?;
        let mount = mount_in(&text).ok_or_else(|| {
            NewgitError::Unsupported(format!(
                "commit {}'s definition of `{name}` is not TOML",
                short(commit)
            ))
        })?;
        mounts.insert(name.clone(), mount);
    }
    Ok(mounts)
}

/// `tree` with `child` put at `mount`: the subtree there, or laid over the
/// whole tree for a tracker mounted at `.`.
fn graft(objects: &mut Objects, tree: &str, mount: &str, child: &str) -> Result<String> {
    if mount == "." {
        return objects.overlay(tree, child);
    }
    // Two trackers mounted at one path (each claiming its own files there)
    // share the directory.
    let merged = match objects.subtree(tree, mount)? {
        Some(existing) => objects.overlay(&existing, child)?,
        None => child.to_owned(),
    };
    let entry = (merged != EMPTY_TREE).then(|| (TREE_MODE.to_vec(), merged));
    objects.set_path(tree, mount, entry)
}

/// A mount as the path components grafting it reads, when it is canonical:
/// what `normalize_path` makes of a workspace-relative path (not empty, not
/// `.`, no `..`, not absolute, no doubled or trailing `/`). `None` for any
/// other: such a mount is grafted one at a time, as it always was.
fn canonical_parts(mount: &str) -> Option<Vec<&[u8]>> {
    let parts = crate::objects::split_path(mount.as_bytes());
    let canonical = !parts.is_empty()
        && parts.iter().all(|part| *part != b"..")
        && parts.join(&b'/') == mount.as_bytes();
    canonical.then_some(parts)
}

/// Whether every mount in `mounts` is canonical and none is the same as
/// another or inside another, compared by path component: then grafting
/// them in any order makes one tree. Anything not provably so (`.`, an
/// absolute or `..` mount, `pkgs/a` beside `/pkgs/a/b`) is not apart.
fn apart(mounts: &[&str]) -> bool {
    let mut paths = Vec::with_capacity(mounts.len());
    for mount in mounts {
        let Some(parts) = canonical_parts(mount) else {
            return false;
        };
        paths.push(parts);
    }
    // Sorted by component, a path inside another (or equal to it) comes
    // right after it or after another path inside it.
    paths.sort();
    paths.windows(2).all(|pair| !pair[1].starts_with(&pair[0]))
}

/// `own` with each `(mount, view)` of `children` grafted in, in that order:
/// one at a time, each graft reading the tree the one before made.
pub fn graft_each(objects: &mut Objects, own: &str, children: &[(&str, &str)]) -> Result<String> {
    let mut tree = own.to_owned();
    for (mount, view) in children {
        tree = graft(objects, &tree, mount, view)?;
    }
    Ok(tree)
}

/// [`graft_each`], in one pass when the mounts are [`apart`]: each graft
/// then reads only its own mount of `own`, so all of them at once make the
/// same tree with each directory written once (a parent of thousands of
/// trackers rewrites `pkgs/` once, not once per tracker). Otherwise, one at
/// a time.
pub fn graft_all(objects: &mut Objects, own: &str, children: &[(&str, &str)]) -> Result<String> {
    let mounts: Vec<&str> = children.iter().map(|(mount, _)| *mount).collect();
    if !apart(&mounts) {
        return graft_each(objects, own, children);
    }
    let mut edits = Vec::with_capacity(children.len());
    for (mount, view) in children {
        let merged = match objects.subtree(own, mount)? {
            Some(existing) => objects.overlay(&existing, view)?,
            None => (*view).to_owned(),
        };
        let entry = (merged != EMPTY_TREE).then(|| (TREE_MODE.to_vec(), merged));
        edits.push((mount.as_bytes().to_vec(), entry));
    }
    objects.set_paths(own, edits)
}

fn depth(mount: &str) -> usize {
    if mount == "." {
        0
    } else {
        mount.split('/').count()
    }
}

/// `mounts` in the order they are grafted: shallowest first.
fn by_depth(mounts: &BTreeMap<String, String>) -> Vec<(&String, &String)> {
    let mut ordered: Vec<(&String, &String)> = mounts.iter().collect();
    ordered.sort_by(|(left_name, left), (right_name, right)| {
        depth(left)
            .cmp(&depth(right))
            .then_with(|| left.cmp(right))
            .then_with(|| left_name.cmp(right_name))
    });
    ordered
}

#[derive(Debug, Clone)]
struct Composed {
    /// The view commit.
    id: String,
    tree: String,
}

/// A root commit with its pins and where each readable one is mounted.
type Shape = (Commit, BTreeMap<String, String>, BTreeMap<String, String>);

struct Composer<'a> {
    objects: Objects,
    options: &'a ComposeOptions<'a>,
    /// Root commit → its view commit.
    views: HashMap<String, Composed>,
    /// Pinned child commit → its tree as this reader sees it.
    children: HashMap<String, String>,
    /// Root commit → the children its view expanded.
    expanded: HashMap<String, BTreeSet<String>>,
    /// Trackers being expanded right now, outermost first: a cycle guard.
    composing: Vec<String>,
    notes: Vec<(String, String)>,
    canonical: Vec<(String, String)>,
    /// View commit made here → its parents and its generation (one more
    /// than its highest parent's). Ancestry among them is answered from
    /// this, without asking Git once per merge (#325).
    made: HashMap<String, (Vec<String>, u32)>,
}

/// Compose the views rooted at tracker `root`, one per `(view ref, root
/// commit)` in `tips`, into `repo`, which must hold root's history and, of
/// every child the reader may read, each commit that history pins (and what
/// those pin): no child's parents are read. Each view ref is set to its
/// view's tip.
pub fn compose(
    repo: &Utf8Path,
    root: &str,
    tips: &[(String, String)],
    options: &ComposeOptions<'_>,
) -> Result<Vec<View>> {
    let mut composer = Composer::new(repo, options)?;
    if !(options.readable)(root) {
        return Ok(tips
            .iter()
            .map(|_| View {
                tip: None,
                commits: 0,
            })
            .collect());
    }
    let commits: Vec<String> = tips.iter().map(|(_, commit)| commit.clone()).collect();
    let walk = walk_of(repo, &commits, &[])?;
    composer.composing.push(root.to_owned());
    composer.compose_walk(root, &walk)?;
    composer.objects.flush()?;
    let mut views = Vec::new();
    for (view_ref, commit) in tips {
        let tip = composer.views.get(commit).map(|view| view.id.clone());
        let commits = match &tip {
            Some(tip) => {
                git(repo, &["update-ref", view_ref, tip])?;
                git(repo, &["rev-list", "--count", tip])?
                    .trim()
                    .parse()
                    .unwrap_or(0)
            }
            None => 0,
        };
        views.push(View { tip, commits });
    }
    write_notes(repo, NOTES_REF, "compose", &composer.notes)?;
    let canonical: Vec<(String, String)> = composer
        .canonical
        .iter()
        .map(|(id, original)| (id.clone(), format!("canonical {original}\n")))
        .collect();
    write_notes(repo, CANONICAL_NOTES_REF, "canonical", &canonical)?;
    Ok(views)
}

/// What one root commit composed to, kept beside a stored rooted history so
/// that extending it composes only what is new: a commit's parents are all a
/// later commit needs of what came before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Composition {
    /// The view commit it stands for (its parent's, when it was dropped as
    /// changing only what this reader may not read).
    pub view: String,
    /// The children its view expanded.
    pub expanded: BTreeSet<String>,
    /// The commit its view commit stands for when the two differ (a view
    /// without every tracker cannot rebuild the original): its canonical
    /// note.
    pub canonical: Option<String>,
}

/// Root commits `tips` reach and `stops` do not, oldest first, parents
/// before children: what [`extend`] composes.
pub fn walk_of(repo: &Utf8Path, tips: &[String], stops: &[String]) -> Result<Vec<String>> {
    if tips.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec![
        "rev-list".to_owned(),
        "--topo-order".to_owned(),
        "--reverse".to_owned(),
    ];
    args.extend(tips.iter().cloned());
    if !stops.is_empty() {
        args.push("--not".to_owned());
        args.extend(stops.iter().cloned());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    Ok(git(repo, &args)?.lines().map(ToOwned::to_owned).collect())
}

/// Compose root commits `walk` (oldest first, as [`walk_of`] gives) of the
/// view rooted at `root` into `repo`, as [`compose`] would compose them as
/// part of the whole history: the same commits, byte for byte. Every parent
/// of a commit in `walk` is in `walk` before it or answered by `known` (what
/// an earlier extension composed it to). A commit `known` answers is not
/// composed again. Nothing is written but objects: no refs, no notes.
/// Returns what each commit of `walk` composed to, in `walk`'s order.
pub fn extend(
    repo: &Utf8Path,
    root: &str,
    walk: &[String],
    known: &mut dyn FnMut(&str) -> Result<Option<Composition>>,
    options: &ComposeOptions<'_>,
) -> Result<Vec<(String, Composition)>> {
    if !(options.readable)(root) {
        return Err(NewgitError::Unsupported(format!(
            "a view rooted at `{root}` cannot leave `{root}` out"
        )));
    }
    let mut composer = Composer::new(repo, options)?;
    composer.composing.push(root.to_owned());
    let mut fresh = Vec::new();
    let mut walked: HashSet<&String> = HashSet::new();
    for id in walk {
        if let Some(found) = known(id)? {
            composer.preload(id, &found)?;
        } else {
            fresh.push(id.clone());
        }
        walked.insert(id);
    }
    for id in &fresh {
        let commit = composer.objects.commit(id)?;
        for parent in &commit.parents {
            if walked.contains(parent) || composer.views.contains_key(parent) {
                continue;
            }
            let found = known(parent)?.ok_or_else(|| {
                NewgitError::Unsupported(format!(
                    "{} is not composed yet, and {} is composed onto it",
                    short(parent),
                    short(id)
                ))
            })?;
            composer.preload(parent, &found)?;
        }
    }
    composer.compose_walk(root, &fresh)?;
    composer.objects.flush()?;
    let canonical: HashMap<&String, &String> = composer
        .canonical
        .iter()
        .map(|(id, original)| (id, original))
        .collect();
    let mut out = Vec::with_capacity(walk.len());
    for id in walk {
        let view = composer.views.get(id).ok_or_else(|| missing(id))?;
        out.push((
            id.clone(),
            Composition {
                view: view.id.clone(),
                expanded: composer.expanded.get(id).cloned().unwrap_or_default(),
                canonical: canonical.get(&view.id).map(|original| (*original).clone()),
            },
        ));
    }
    Ok(out)
}

impl<'a> Composer<'a> {
    fn new(repo: &Utf8Path, options: &'a ComposeOptions<'a>) -> Result<Self> {
        Ok(Composer {
            objects: Objects::open(repo)?,
            options,
            views: HashMap::new(),
            children: HashMap::new(),
            expanded: HashMap::new(),
            composing: Vec::new(),
            notes: Vec::new(),
            canonical: Vec::new(),
            made: HashMap::new(),
        })
    }

    /// What an earlier composition made of root commit `id`, taken as made.
    fn preload(&mut self, id: &str, found: &Composition) -> Result<()> {
        let tree = self.objects.commit(&found.view)?.tree;
        self.views.insert(
            id.to_owned(),
            Composed {
                id: found.view.clone(),
                tree,
            },
        );
        self.expanded.insert(id.to_owned(), found.expanded.clone());
        if let Some(original) = &found.canonical {
            self.canonical.push((found.view.clone(), original.clone()));
        }
        Ok(())
    }
}

impl Composer<'_> {
    /// Compose `walk`, root commits of `name` oldest first, each onto its
    /// parents' views.
    fn compose_walk(&mut self, name: &str, walk: &[String]) -> Result<()> {
        // First every child this history pins, so a commit always mounts a
        // tree that is already expanded.
        let mut shapes: Vec<Shape> = Vec::with_capacity(walk.len());
        for id in walk {
            let commit = self.objects.commit(id)?;
            let all_pins = pins_in(&mut self.objects, &commit.tree)?;
            let mounts = self.expand_children(name, &commit, &all_pins)?;
            shapes.push((commit, all_pins, mounts));
        }

        let mut own_trees: HashMap<String, String> = HashMap::new();
        for (commit, all_pins, mounts) in shapes {
            self.compose_one(name, &commit, &all_pins, &mounts, &mut own_trees)?;
        }
        Ok(())
    }

    /// Expand each child `commit` pins that this reader gets, and say where
    /// each of them is mounted.
    fn expand_children(
        &mut self,
        owner: &str,
        commit: &Commit,
        all_pins: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>> {
        let mut readable = BTreeMap::new();
        for (child, pin) in all_pins {
            let id = child_id(owner, child);
            if !(self.options.readable)(&id) {
                continue;
            }
            // A pin its tracker's own history does not hold (another
            // tracker's commit under this name, or one never pushed) is left
            // out at this commit, as for a reader who may not read it: what
            // the reader gets is never someone else's content.
            let admitted = self.options.admit.is_none_or(|admit| admit(&id, pin));
            if admitted && self.objects.has_commit(pin)? {
                readable.insert(child.clone(), pin.clone());
            }
        }
        let mounts = mounts_of(
            &mut self.objects,
            &commit.id,
            &commit.tree,
            all_pins,
            &readable,
        )?;
        for (child, pin) in &readable {
            self.expand_child(&child_id(owner, child), pin)?;
        }
        Ok(mounts)
    }

    /// `pin`'s tree as this reader sees it, kept in `children`: this one
    /// commit and what it pins, never its parents.
    fn expand_child(&mut self, name: &str, pin: &str) -> Result<()> {
        if self.children.contains_key(pin) {
            return Ok(());
        }
        if self.composing.iter().any(|outer| outer == name) {
            return Err(NewgitError::Unsupported(format!(
                "`{name}` is mounted inside itself ({} → {name})",
                self.composing.join(" → ")
            )));
        }
        self.composing.push(name.to_owned());
        let result = self.child_tree(name, pin);
        self.composing.pop();
        self.children.insert(pin.to_owned(), result?);
        Ok(())
    }

    fn child_tree(&mut self, name: &str, pin: &str) -> Result<String> {
        let commit = self.objects.commit(pin)?;
        let all_pins = pins_in(&mut self.objects, &commit.tree)?;
        let mounts = self.expand_children(name, &commit, &all_pins)?;
        let own = self.objects.set_path(&commit.tree, PINS_DIR, None)?;
        self.with_children(&own, &by_depth(&mounts), &all_pins)
    }

    /// `own` with each child in `ordered` grafted at its mount.
    fn with_children(
        &mut self,
        own: &str,
        ordered: &[(&String, &String)],
        all_pins: &BTreeMap<String, String>,
    ) -> Result<String> {
        let mut views = Vec::with_capacity(ordered.len());
        for (child, mount) in ordered {
            let pin = &all_pins[*child];
            let view = self
                .children
                .get(pin)
                .cloned()
                .ok_or_else(|| missing(pin))?;
            views.push((mount.as_str(), view));
        }
        let children: Vec<(&str, &str)> = views
            .iter()
            .map(|(mount, view)| (*mount, view.as_str()))
            .collect();
        graft_all(&mut self.objects, own, &children)
    }

    fn own_tree(&mut self, commit: &Commit, cache: &mut HashMap<String, String>) -> Result<String> {
        if let Some(tree) = cache.get(&commit.id) {
            return Ok(tree.clone());
        }
        let tree = self.objects.set_path(&commit.tree, PINS_DIR, None)?;
        cache.insert(commit.id.clone(), tree.clone());
        Ok(tree)
    }

    fn compose_one(
        &mut self,
        name: &str,
        commit: &Commit,
        all_pins: &BTreeMap<String, String>,
        mounts: &BTreeMap<String, String>,
        own_trees: &mut HashMap<String, String>,
    ) -> Result<()> {
        let own = self.own_tree(commit, own_trees)?;
        let ordered = by_depth(mounts);
        let tree = self.with_children(&own, &ordered, all_pins)?;

        // A single-parent commit whose only change was to children this
        // reader may not read is dropped: the commit after it moves onto
        // its parent.
        let parent_commits: Vec<Commit> = commit
            .parents
            .iter()
            .map(|parent| self.objects.commit(parent))
            .collect::<Result<_>>()?;
        if let [parent] = parent_commits.as_slice() {
            let parent_pins = pins_in(&mut self.objects, &parent.tree)?;
            let parent_own = self.own_tree(parent, own_trees)?;
            let moved: BTreeSet<&String> = all_pins
                .keys()
                .chain(parent_pins.keys())
                .filter(|child| all_pins.get(*child) != parent_pins.get(*child))
                .collect();
            let parent_expanded = self.expanded.get(&parent.id).cloned().unwrap_or_default();
            if parent_own == own
                && !moved.is_empty()
                && moved
                    .iter()
                    .all(|child| !mounts.contains_key(*child) && !parent_expanded.contains(*child))
                && let Some(view) = self.views.get(&parent.id).cloned()
            {
                self.expanded.insert(commit.id.clone(), parent_expanded);
                self.views.insert(commit.id.clone(), view);
                return Ok(());
            }
        }

        let mut parents: Vec<String> = Vec::new();
        for parent in &commit.parents {
            let view = self.views.get(parent).ok_or_else(|| missing(parent))?;
            if !parents.contains(&view.id) {
                parents.push(view.id.clone());
            }
        }

        let split = parse_split(&commit.message);

        // The metadata: the commit's own, or for one split from a view
        // commit, that view commit's, put back from the trailers — taken
        // from the child commit that holds the work when this one holds
        // none of its own.
        let (author, committer, message, headers, expected) = match &split {
            Some(split) => {
                let own_unchanged = match parent_commits.first() {
                    Some(first) => self.own_tree(first, own_trees)? == own,
                    None => own == EMPTY_TREE,
                };
                let holder = if own_unchanged {
                    self.work_holder(&ordered, all_pins, &parent_commits)?
                } else {
                    None
                };
                match holder {
                    Some(holder) => {
                        let holder = self.objects.commit(&holder)?;
                        let message = parse_split(&holder.message)
                            .map_or(holder.message.clone(), |carried| carried.message);
                        (
                            holder.author,
                            holder.committer,
                            message,
                            split.headers.clone(),
                            split.source.clone(),
                        )
                    }
                    None => (
                        commit.author.clone(),
                        commit.committer.clone(),
                        split.message.clone(),
                        split.headers.clone(),
                        split.source.clone(),
                    ),
                }
            }
            None => (
                commit.author.clone(),
                commit.committer.clone(),
                commit.message.clone(),
                commit.headers.clone(),
                commit.id.clone(),
            ),
        };
        let whole = Objects::commit_id(&tree, &parents, &author, &committer, &headers, &message);

        // A merge left with nothing of its own by what this reader may not
        // read: its sides differ in a withheld pin, and the side that only
        // moved it was dropped, so what is left is one parent, or an
        // ancestor of it, with this tree. Not one that comes back as the
        // very commit it was split from: that is a merge this reader's own
        // history has (a pull request merged on a mirror, whose branch was
        // an instance's with work the mirror does not ship), and dropping
        // it would leave the mirror holding a commit `main` never shows it
        // again, so no export could ever follow (#451).
        if commit.parents.len() > 1
            && !(split.is_some() && whole == expected)
            && self.joins_withheld(all_pins, mounts, &parent_commits)?
            && let Some(parent) = self.empty_merge(&commit.parents, &tree)?
        {
            let view = self.views[&parent].clone();
            let expanded = self.expanded.get(&parent).cloned().unwrap_or_default();
            self.expanded.insert(commit.id.clone(), expanded);
            self.views.insert(commit.id.clone(), view);
            return Ok(());
        }

        let id = if whole == expected {
            self.objects
                .make_commit(&tree, &parents, &author, &committer, &headers, &message)
        } else {
            let id = self.objects.make_commit(
                &tree,
                &parents,
                &author,
                &committer,
                &Commit::unsigned_headers(&headers),
                &message,
            );
            if split.is_some() && id != expected {
                self.canonical.push((id.clone(), expected));
            }
            id
        };
        self.notes
            .push((id.clone(), format!("{name} {}\n", commit.id)));
        self.expanded
            .insert(commit.id.clone(), mounts.keys().cloned().collect());
        self.note_made(&id, parents);
        self.views.insert(commit.id.clone(), Composed { id, tree });
        Ok(())
    }

    /// Remember view commit `id`, made here on `parents`. A parent this
    /// composition did not make (one an extension preloaded) leaves `id`
    /// out, so a question about it goes to Git.
    fn note_made(&mut self, id: &str, parents: Vec<String>) {
        let mut generation = 0;
        for parent in &parents {
            match self.made.get(parent) {
                Some((_, parent_generation)) => {
                    generation = generation.max(parent_generation + 1);
                }
                None => return,
            }
        }
        self.made.insert(id.to_owned(), (parents, generation));
    }

    /// Whether view commit `ancestor` is behind view commit `descendant`,
    /// when both were made here: `None` otherwise. A commit's generation is
    /// above every ancestor's, so the walk never goes below `ancestor`'s.
    fn made_ancestry(&self, ancestor: &str, descendant: &str) -> Option<bool> {
        let (_, floor) = self.made.get(ancestor)?;
        self.made.get(descendant)?;
        let mut stack = vec![descendant];
        let mut seen: HashSet<&str> = HashSet::new();
        while let Some(current) = stack.pop() {
            if current == ancestor {
                return Some(true);
            }
            if !seen.insert(current) {
                continue;
            }
            let (parents, generation) = self.made.get(current)?;
            if generation <= floor {
                continue;
            }
            stack.extend(parents.iter().map(String::as_str));
        }
        Some(false)
    }

    /// The child commit holding the work of a split commit that changed
    /// none of its own files: the first child, by mount, whose pin moved at
    /// this commit. It carries the work's metadata (*Which commit carries the
    /// message* in docs/design/trackers.md), so it is read as it stands.
    fn work_holder(
        &mut self,
        ordered: &[(&String, &String)],
        all_pins: &BTreeMap<String, String>,
        parent_commits: &[Commit],
    ) -> Result<Option<String>> {
        for (child, _) in ordered {
            let tip = &all_pins[*child];
            let mut moved = true;
            for parent in parent_commits {
                let parent_pins = pins_in(&mut self.objects, &parent.tree)?;
                if parent_pins.get(*child) == Some(tip)
                    && self
                        .expanded
                        .get(&parent.id)
                        .is_some_and(|expanded| expanded.contains(*child))
                {
                    moved = false;
                }
            }
            if moved {
                return Ok(Some(tip.clone()));
            }
        }
        Ok(None)
    }

    /// Whether a merge's parents differ in the pin of a child not expanded
    /// here.
    fn joins_withheld(
        &mut self,
        all_pins: &BTreeMap<String, String>,
        mounts: &BTreeMap<String, String>,
        parent_commits: &[Commit],
    ) -> Result<bool> {
        let mut sides = Vec::with_capacity(parent_commits.len());
        for parent in parent_commits {
            sides.push(pins_in(&mut self.objects, &parent.tree)?);
        }
        Ok(all_pins
            .keys()
            .filter(|child| !mounts.contains_key(*child))
            .any(|child| {
                sides
                    .iter()
                    .any(|pins| pins.get(child) != sides[0].get(child))
            }))
    }

    /// The tracker commit among `parents` whose view has `tree` and is ahead
    /// of every other parent's, if there is one: a merge adding nothing to it.
    fn empty_merge(&mut self, parents: &[String], tree: &str) -> Result<Option<String>> {
        for candidate in parents {
            let view = self.views[candidate].clone();
            if view.tree != tree {
                continue;
            }
            let mut ahead = true;
            for other in parents {
                let other = self.views[other].id.clone();
                ahead &= other == view.id
                    || match self.made_ancestry(&other, &view.id) {
                        Some(known) => known,
                        None => {
                            self.objects.flush()?;
                            is_ancestor(self.objects.repo(), &other, &view.id)?
                        }
                    };
            }
            if ahead {
                return Ok(Some(candidate.clone()));
            }
        }
        Ok(None)
    }
}

/// Which side of a merge moved a tracker since the two sides forked.
#[derive(PartialEq, Eq)]
enum Side {
    Ahead,
    Other,
}

/// For two diverged commits whose subtrees at `mount` differ (`there` in
/// `ahead`, `other_there` in `other`): the side that alone changed that
/// subtree since their merge base, or `None` when both did, or when they
/// share no base.
fn one_side_changed(
    repo: &Utf8Path,
    objects: &mut Objects,
    ahead: &str,
    other: &str,
    mount: &str,
    there: &Option<String>,
    other_there: &Option<String>,
) -> Result<Option<Side>> {
    let output = crate::git::command()
        .arg("-C")
        .arg(repo.as_str())
        .args(["merge-base", ahead, other])
        .output()
        .map_err(|source| NewgitError::io(repo, source))?;
    if !output.status.success() {
        return Ok(None);
    }
    let base = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if base.is_empty() {
        return Ok(None);
    }
    let base_tree = objects.commit(&base)?.tree;
    let base_there = objects.subtree(&base_tree, mount)?;
    Ok(if &base_there == other_there {
        Some(Side::Ahead)
    } else if &base_there == there {
        Some(Side::Other)
    } else {
        None
    })
}

/// Whether commit `ancestor` is behind commit `descendant`.
fn is_ancestor(repo: &Utf8Path, ancestor: &str, descendant: &str) -> Result<bool> {
    Ok(crate::git::command()
        .arg("-C")
        .arg(repo.as_str())
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .output()
        .map_err(|source| NewgitError::io(repo, source))?
        .status
        .success())
}

/// The view tree of `commit` (a tracker commit) for a reader of everything
/// present: its own tree with every pin expanded under its mount. What split
/// compares a view's subtree against.
pub fn view_tree(objects: &mut Objects, commit: &str) -> Result<String> {
    view_tree_in(objects, commit, &mut HashMap::new())
}

/// [`view_tree`], reusing the views in `views` (by tracker commit) and
/// keeping each one composed there, for the next view of the same trackers
/// (#440): a view of a commit never changes while every pin under it is
/// present, so only those are kept. Its trees are written by `objects`, so
/// `views` holds for that repository only.
pub fn view_tree_in(
    objects: &mut Objects,
    commit: &str,
    views: &mut HashMap<String, String>,
) -> Result<String> {
    Ok(view_tree_cached(objects, commit, views, &mut HashMap::new(), 0)?.0)
}

/// The view tree of `commit`, and whether every pin under it was present
/// (only then is it kept in `kept`; otherwise in `partial`, for this
/// composing alone).
fn view_tree_cached(
    objects: &mut Objects,
    commit: &str,
    kept: &mut HashMap<String, String>,
    partial: &mut HashMap<String, String>,
    nesting: usize,
) -> Result<(String, bool)> {
    if let Some(tree) = kept.get(commit) {
        return Ok((tree.clone(), true));
    }
    if let Some(tree) = partial.get(commit) {
        return Ok((tree.clone(), false));
    }
    if nesting > 32 {
        return Err(NewgitError::Unsupported(format!(
            "commit {} mounts trackers more than 32 deep: a tracker mounted inside itself?",
            short(commit)
        )));
    }
    let found = objects.commit(commit)?;
    let pins = pins_in(objects, &found.tree)?;
    let mut tree = objects.set_path(&found.tree, PINS_DIR, None)?;
    let mut complete = true;
    if !pins.is_empty() {
        let present: BTreeMap<String, String> = pins
            .iter()
            .filter(|(_, pin)| objects.has_commit(pin).unwrap_or(false))
            .map(|(name, pin)| (name.clone(), pin.clone()))
            .collect();
        complete = present.len() == pins.len();
        let mounts = mounts_of(objects, commit, &found.tree, &pins, &present)?;
        let mut ordered: Vec<(String, String)> = mounts.into_iter().collect();
        ordered
            .sort_by(|(_, left), (_, right)| depth(left).cmp(&depth(right)).then(left.cmp(right)));
        for (child, mount) in ordered {
            let (child_tree, whole) =
                view_tree_cached(objects, &present[&child], kept, partial, nesting + 1)?;
            complete &= whole;
            tree = graft(objects, &tree, &mount, &child_tree)?;
        }
    }
    if complete {
        kept.insert(commit.to_owned(), tree.clone());
    } else {
        partial.insert(commit.to_owned(), tree.clone());
    }
    Ok((tree, complete))
}

/// Where each tracker present sits in [`view_tree`]`(commit)`: the chain of
/// pin names from `commit` down to it (empty for `commit` itself), and the
/// directory its tree is grafted at (`.` for the top). Two trackers can share
/// a directory: each claims its own files there.
pub fn view_mounts(objects: &mut Objects, commit: &str) -> Result<Vec<(Vec<String>, String)>> {
    let mut out = vec![(Vec::new(), ".".to_owned())];
    let mut stack = vec![(commit.to_owned(), Vec::<String>::new(), ".".to_owned(), 0)];
    while let Some((commit, chain, at, nesting)) = stack.pop() {
        if nesting > 32 {
            return Err(NewgitError::Unsupported(format!(
                "commit {} mounts trackers more than 32 deep: a tracker mounted inside itself?",
                short(&commit)
            )));
        }
        let found = objects.commit(&commit)?;
        let pins = pins_in(objects, &found.tree)?;
        let present: BTreeMap<String, String> = pins
            .iter()
            .filter(|(_, pin)| objects.has_commit(pin).unwrap_or(false))
            .map(|(name, pin)| (name.clone(), pin.clone()))
            .collect();
        for (name, mount) in mounts_of(objects, &commit, &found.tree, &pins, &present)? {
            let full = match (at.as_str(), mount.as_str()) {
                (".", mount) => mount.to_owned(),
                (at, ".") => at.to_owned(),
                (at, mount) => format!("{at}/{mount}"),
            };
            let mut below = chain.clone();
            below.push(name.clone());
            out.push((below.clone(), full.clone()));
            stack.push((present[&name].clone(), below, full, nesting + 1));
        }
    }
    Ok(out)
}

/// Whether commit `commit`'s own definitions mount a tracker in Git that it
/// does not pin: a view commit, which only a split makes a root commit of.
/// One that mounts nothing is its own root commit.
pub fn defines_mounts(repo: &Utf8Path, commit: &str) -> Result<bool> {
    let mut objects = Objects::open(repo)?;
    defines_mounts_in(&mut objects, commit)
}

fn defines_mounts_in(objects: &mut Objects, commit: &str) -> Result<bool> {
    let found = objects.commit(commit)?;
    let pins = pins_in(objects, &found.tree)?;
    let Some(directory) = objects.subtree(&found.tree, DEFINITIONS_DIR)? else {
        return Ok(false);
    };
    for entry in objects.tree(&directory)? {
        let name = String::from_utf8_lossy(&entry.name).into_owned();
        let Some(tracker) = name.strip_suffix(".toml") else {
            continue;
        };
        if entry.is_tree() || pins.contains_key(tracker) {
            continue;
        }
        let text = read_blob_text(objects, &entry.id)?;
        let Ok(table) = toml::from_str::<toml::Table>(&text) else {
            continue;
        };
        let git = table.get("git").and_then(toml::Value::as_bool) == Some(true);
        if git && mount_in(&text).is_some_and(|mount| mount != ".") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The commits a root commit holds, by tracker: itself, and every pin,
/// recursively — the list a branch or checkpoint is indexed by. The first
/// copy of a tracker mounted twice is the one listed.
pub fn index(repo: &Utf8Path, root: &str, commit: &str) -> Result<State> {
    let mut objects = Objects::open(repo)?;
    index_with(&mut objects, root, commit)
}

pub(crate) fn index_with(objects: &mut Objects, root: &str, commit: &str) -> Result<State> {
    let mut state = State::new();
    let mut stack = vec![(root.to_owned(), commit.to_owned())];
    while let Some((name, commit)) = stack.pop() {
        if state.contains_key(&name) {
            continue;
        }
        state.insert(name.clone(), commit.clone());
        let Some(found) = objects.try_commit(&commit)? else {
            continue;
        };
        for (child, pin) in pins_in(objects, &found.tree)?.into_iter().rev() {
            stack.push((child_id(&name, &child), pin));
        }
    }
    Ok(state)
}

/// The root commit view commit `view` stands for, by the note composing or
/// splitting left on it.
pub fn read_root(repo: &Utf8Path, view: &str) -> Result<Option<(String, String)>> {
    let note = crate::git::command()
        .arg("-C")
        .arg(repo.as_str())
        .args(["notes", "--ref", NOTES_REF, "show", view])
        .output()
        .map_err(|source| NewgitError::io(repo, source))?;
    if !note.status.success() {
        return Ok(None);
    }
    Ok(String::from_utf8_lossy(&note.stdout)
        .lines()
        .find_map(|line| line.split_once(' '))
        .map(|(tracker, commit)| (tracker.to_owned(), commit.to_owned())))
}

/// Note each of `views`, `(view commit, root commit)`, with the root commit
/// of tracker `root` it stands for, as [`compose`] notes what it makes: for
/// view commits composed earlier and kept (by [`extend`], which writes no
/// notes), so that [`read_root`] and [`split`] in `repo` know them.
pub fn note_views(repo: &Utf8Path, root: &str, views: &[(String, String)]) -> Result<()> {
    let notes: Vec<(String, String)> = views
        .iter()
        .map(|(view, commit)| (view.clone(), format!("{root} {commit}\n")))
        .collect();
    write_notes(repo, NOTES_REF, "compose", &notes)
}

// ── Split ────────────────────────────────────────────────────────────────

/// Every definition in view tree `tree` of a project rooted at `root`: what
/// decides who owns a path.
pub fn view_definitions(repo: &Utf8Path, root: &str, tree: &str) -> Result<Vec<TrackerDefinition>> {
    let bound = |_: &str| true;
    let audience = |_: &str| None;
    let options = SplitOptions {
        root,
        bound: &bound,
        audience: &audience,
        newgit_made: None,
        need_history: &|_| Ok(()),
        forks_before: &[],
        settled: &[],
    };
    Splitter::new(&mut Objects::open(repo)?, &options).flattened(tree, Utf8Path::new("."))
}

/// Bring commits of an export target that did not come from here into this
/// project's view: `walk`, oldest first, is what the target has that this
/// project does not, and `known` says which view commit a commit that came
/// from here stands for. Each comes back as a view commit on those parents,
/// with the files of every `withheld` tracker put back as its parents have
/// them, and a note naming the original, so a split records it and composing
/// for the target gives that very commit back. Parents that differ there
/// give the one ahead: a merge of work already here must not undo it. Two
/// that diverged cannot be told apart, and are refused.
///
/// A commit touching a withheld tracker's mount, or sharing no history with
/// the project, is refused: the mirror holds nothing of a withheld tracker,
/// so there is no telling what it meant.
pub fn bring_in(
    repo: &Utf8Path,
    target: &str,
    walk: &[String],
    withheld: &[TrackerDefinition],
    known: &mut dyn FnMut(&str) -> Result<Option<String>>,
) -> Result<BTreeMap<String, String>> {
    let mut objects = Objects::open(repo)?;
    let mut mapped: BTreeMap<String, String> = BTreeMap::new();
    let mut rebuilt: Vec<(String, String)> = Vec::new();
    for id in walk {
        if let Some(ours) = known(id)? {
            mapped.insert(id.clone(), ours);
            continue;
        }
        let commit = objects.commit(id)?;
        if commit.parents.is_empty() {
            return Err(NewgitError::Unsupported(format!(
                "commit {} on `{target}` shares no history with the project, so it cannot be \
                 brought in as work",
                short(id),
            )));
        }
        let mut parents = Vec::new();
        for parent in &commit.parents {
            let ours = match mapped.get(parent) {
                Some(ours) => ours.clone(),
                None => known(parent)?.unwrap_or_else(|| parent.clone()),
            };
            if !parents.contains(&ours) {
                parents.push(ours);
            }
        }
        let mut tree = commit.tree.clone();
        for definition in withheld {
            let mount = definition.mount.as_str();
            if mount == "." {
                return Err(NewgitError::Unsupported(format!(
                    "`{target}` withholds `{}`, which is mounted at `.`, so its files cannot be \
                     put back into the commits that come from there",
                    definition.name
                )));
            }
            if objects.subtree(&commit.tree, mount)?.is_some()
                || objects.entry_at(&commit.tree, mount)?.is_some()
            {
                return Err(NewgitError::SplitRefused(format!(
                    "commit {} on `{target}` changes `{mount}`, which belongs to `{}`, a tracker \
                     that target does not ship, so nothing was pulled",
                    short(id),
                    definition.name
                )));
            }
            let mut ahead = parents[0].clone();
            let ahead_tree = objects.commit(&ahead)?.tree;
            let mut there = objects.subtree(&ahead_tree, mount)?;
            for other in &parents[1..] {
                let other_tree = objects.commit(other)?.tree;
                let other_there = objects.subtree(&other_tree, mount)?;
                if other_there == there {
                    continue;
                }
                objects.flush()?;
                if is_ancestor(repo, &ahead, other)? {
                    ahead = other.clone();
                    there = other_there;
                } else if is_ancestor(repo, other, &ahead)? {
                    // `other` is behind: `ahead` already has its content.
                } else if let Some(side) = one_side_changed(
                    repo,
                    &mut objects,
                    &ahead,
                    other,
                    mount,
                    &there,
                    &other_there,
                )? {
                    // The two lines diverged, but only one of them moved
                    // this tracker since they forked (a pull request
                    // branched before `main` moved it): that side's content
                    // is the merge, as Git's own three-way merge would say.
                    if side == Side::Other {
                        ahead = other.clone();
                        there = other_there;
                    }
                } else {
                    return Err(NewgitError::SplitRefused(format!(
                        "commit {} on `{target}` merges two lines of `{}`, which that target \
                         does not ship, so nothing was pulled: `newgit merge` the work there",
                        short(id),
                        definition.name
                    )));
                }
            }
            let there = there.map(|tree| (TREE_MODE.to_vec(), tree));
            tree = objects.set_path(&tree, mount, there)?;
        }
        let made = if tree == commit.tree && parents == commit.parents {
            id.clone()
        } else {
            let made = objects.make_commit(
                &tree,
                &parents,
                &commit.author,
                &commit.committer,
                &Commit::unsigned_headers(&commit.headers),
                &commit.message,
            );
            rebuilt.push((made.clone(), format!("canonical {id}\n")));
            made
        };
        mapped.insert(id.clone(), made);
    }
    objects.flush()?;
    write_notes(repo, CANONICAL_NOTES_REF, "canonical", &rebuilt)?;
    Ok(mapped)
}

/// Why a change cannot be split. Each names what to do instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The path's owner is not bound in this view.
    Unbound { path: String, tracker: String },
    /// The path's owner is a tracker outside Git: its files never leave
    /// through Git.
    OutsideGit {
        commit: String,
        path: String,
        tracker: String,
    },
    /// Every claim excludes the path, so nothing owns it.
    Unowned { commit: String, path: String },
    /// A path under `.newgit/pins/`, which only newgit writes.
    Reserved { commit: String, path: String },
    /// One commit's message would be carried by trackers with different
    /// audiences.
    MixedAudience {
        commit: String,
        subject: String,
        /// Each tracker carrying it, with its audience.
        trackers: Vec<(String, String)>,
    },
    /// The definitions it leaves would make a fork readable by someone its
    /// upstream is not, or name an upstream that is not defined.
    Fork { commit: String, reason: String },
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Unbound { path, tracker } => write!(
                f,
                "`{path}` belongs to `{tracker}`, which this instance has not bound: \
                 `newgit tracker use {tracker}`",
                tracker = tracker_path(tracker)
            ),
            Refusal::OutsideGit {
                commit,
                path,
                tracker,
            } => write!(
                f,
                "commit {} changes `{path}`, which belongs to `{tracker}`, a tracker outside \
                 Git: its files (secrets among them) never leave this machine through Git. Take \
                 it out of that commit (`git rm --cached {path}` then `git commit --amend`, or \
                 an interactive rebase if the commit is older) and try again",
                short(commit)
            ),
            Refusal::Unowned { commit, path } => write!(
                f,
                "commit {} changes `{path}`, which no tracker owns: the claims there exclude it \
                 (a `!` in a definition's `paths`). Take it out of that commit (`git rm \
                 --cached {path}`), or claim it",
                short(commit)
            ),
            Refusal::Reserved { commit, path } => write!(
                f,
                "commit {} changes `{path}`: `.newgit/pins/` is where newgit records which \
                 commit of each tracker a commit holds, and only newgit writes it",
                short(commit)
            ),
            Refusal::MixedAudience {
                commit,
                subject,
                trackers,
            } => {
                let listed = trackers
                    .iter()
                    .map(|(tracker, audience)| format!("`{tracker}` ({audience})"))
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    f,
                    "commit {} (\"{subject}\") changes trackers with different audiences: \
                     {listed}. A commit has one message, and every tracker it changes keeps a \
                     copy, so each audience would read a message about work it may not see. \
                     Make one commit per audience (for the last commit, `git reset HEAD~` and \
                     commit each tracker's files on their own), then try again",
                    short(commit)
                )
            }
            Refusal::Fork { commit, reason } => write!(
                f,
                "commit {} changes tracker definitions, and then {reason}. Fix the definition \
                 in that commit and try again",
                short(commit)
            ),
        }
    }
}

#[derive(Debug)]
pub enum SplitError {
    Refused(Refusal),
    Git(NewgitError),
}

impl From<NewgitError> for SplitError {
    fn from(error: NewgitError) -> Self {
        SplitError::Git(error)
    }
}

impl std::fmt::Display for SplitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SplitError::Refused(refusal) => refusal.fmt(f),
            SplitError::Git(error) => error.fmt(f),
        }
    }
}

impl From<SplitError> for NewgitError {
    fn from(error: SplitError) -> Self {
        match error {
            SplitError::Refused(refusal) => NewgitError::SplitRefused(refusal.to_string()),
            SplitError::Git(error) => error,
        }
    }
}

/// What splitting needs to know about the person splitting.
pub struct SplitOptions<'a> {
    /// The root tracker's name.
    pub root: &'a str,
    /// The trackers this instance works on. Work in any other is refused,
    /// naming `newgit tracker use`.
    pub bound: &'a dyn Fn(&str) -> bool,
    /// Each tracker's audience, from policy (`access`'s `main`), when known;
    /// otherwise the definition in the commit is used.
    pub audience: &'a dyn Fn(&str) -> Option<String>,
    /// A view commit newgit made itself whose message may be carried by
    /// trackers of different audiences: a carve, `Create tracker `x``, which
    /// says nothing the definition it adds does not.
    pub newgit_made: Option<&'a str>,
    /// Called before a question about a tracker's ancestry: its history
    /// must be here for the answer to mean anything.
    pub need_history: &'a dyn Fn(&str) -> Result<()>,
    /// Fork relations known from before what is split (this machine's
    /// records of what each fork started at): a commit that drops or changes
    /// `from` is held to them as to its parents' (`fork_problems`).
    pub forks_before: &'a [crate::tracker::EarlierFork],
    /// Root commits whose history is the project's own: root's `main`, here
    /// and as the remote last had it. A view commit that stands for a root
    /// commit behind one of them is taken as it is. Any other is held to its
    /// parents: when its root commit does not descend from the root commits
    /// they stand for now — one of them turned out to be the remote's, where
    /// this machine had made one of its own — it is split again, onto them
    /// (*One commit, one root commit* in docs/design/trackers.md). Empty
    /// takes every root commit as it is.
    pub settled: &'a [String],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitOutcome {
    /// The root commit the tip stands for.
    pub root: String,
    /// Every tracker commit the tip holds, by tracker.
    pub index: State,
    /// Tracker commits made, as `(tracker, commit)` in order.
    pub made: Vec<(String, String)>,
}

struct Splitter<'a> {
    objects: &'a mut Objects,
    options: &'a SplitOptions<'a>,
    /// View commit → root commit.
    mapped: HashMap<String, String>,
    notes: HashMap<String, String>,
    notes_loaded: bool,
    root_history: Option<HashSet<String>>,
    by_trailer: Option<HashMap<String, String>>,
    /// Root commits no settled history has: this instance's own, so far.
    own: HashSet<String>,
    /// Root commits found behind a settled one.
    behind_settled: HashSet<String>,
    /// Every commit behind a settled root commit, when [`Self::root_of`]
    /// has walked them: [`Self::own`] answers from it, where each root
    /// asked was a walk of its own (#325).
    settled_history: Option<HashSet<String>>,
    view_trees: HashMap<String, String>,
    /// View commit → the blob of its canonical note; read once.
    canonical: Option<HashMap<String, String>>,
    made: Vec<(String, String)>,
    noted: Vec<(String, String)>,
    sign: HashMap<Vec<u8>, bool>,
    /// View commit → every fork relation it or a commit behind it states,
    /// as far back as this split (or the first commit before it) reaches:
    /// a fork stays held to an upstream after a commit drops `from`.
    forks: HashMap<String, Vec<crate::tracker::EarlierFork>>,
}

/// One tracker's part of a view commit, split.
struct Piece {
    commit: String,
    /// Whether a new commit was made for it (rather than a pin reused).
    new: bool,
}

/// Split view commit `tip`, and every view commit behind it that is not
/// split yet, into root commits — one each — and commits in the children
/// they changed. Notes each view commit with the root commit it became.
pub fn split(
    repo: &Utf8Path,
    tip: &str,
    options: &SplitOptions<'_>,
) -> std::result::Result<SplitOutcome, SplitError> {
    split_in(&mut Objects::open(repo)?, &HashMap::new(), tip, options)
}

/// [`split`], in the repository `objects` reads (and with what it has read
/// already), each tracker commit's view tree taken from `views` where
/// [`view_tree_in`] kept it: a child whose part of the view is its view on
/// either side reuses that side's commit without composing it again (#440).
pub fn split_in(
    objects: &mut Objects,
    views: &HashMap<String, String>,
    tip: &str,
    options: &SplitOptions<'_>,
) -> std::result::Result<SplitOutcome, SplitError> {
    let repo = objects.repo().to_path_buf();
    let repo = repo.as_path();
    let mut splitter = Splitter::new(objects, options);
    splitter.view_trees.clone_from(views);
    // What is not split yet, oldest first: every parent, not only the first.
    // With it, what is split into a root commit no settled history has: each
    // is held to its parents once they are done.
    let mut order: Vec<(String, bool)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut stack = vec![(tip.to_owned(), None)];
    while let Some((current, split_already)) = stack.pop() {
        if let Some(split_already) = split_already {
            order.push((current, split_already));
            continue;
        }
        if !seen.insert(current.clone()) {
            continue;
        }
        let split_already = match splitter.root_of(&current)? {
            Some(root) if !splitter.own(&root)? => continue,
            Some(_) => true,
            None => false,
        };
        stack.push((current.clone(), Some(split_already)));
        let commit = splitter.objects.commit(&current)?;
        for parent in commit.parents.iter().rev() {
            stack.push((parent.clone(), None));
        }
    }
    for (view, split_already) in &order {
        if *split_already && splitter.stands(view)? {
            continue;
        }
        let root = splitter.split_view(view)?;
        splitter.mapped.insert(view.clone(), root.clone());
        splitter
            .noted
            .push((view.clone(), format!("{} {root}\n", options.root)));
    }
    splitter.objects.flush()?;
    write_notes(repo, NOTES_REF, "split", &splitter.noted)?;
    let root = splitter.root_of(tip)?.ok_or_else(|| {
        SplitError::Git(NewgitError::Unsupported(format!(
            "{} was not split",
            short(tip)
        )))
    })?;
    let index = index_with(splitter.objects, options.root, &root)?;
    Ok(SplitOutcome {
        root,
        index,
        made: splitter.made,
    })
}

impl<'a> Splitter<'a> {
    fn new(objects: &'a mut Objects, options: &'a SplitOptions<'a>) -> Self {
        Splitter {
            objects,
            options,
            mapped: HashMap::new(),
            notes: HashMap::new(),
            notes_loaded: false,
            root_history: None,
            by_trailer: None,
            own: HashSet::new(),
            behind_settled: HashSet::new(),
            settled_history: None,
            view_trees: HashMap::new(),
            canonical: None,
            made: Vec::new(),
            noted: Vec::new(),
            sign: HashMap::new(),
            forks: HashMap::new(),
        }
    }

    /// The commit a view commit's trailers should name, and its headers:
    /// itself, or for a view commit rebuilt from another commit ([`bring_in`]
    /// notes it) that original, so composing the same trackers gives the
    /// original back, signature included.
    fn origin(&mut self, commit: &Commit) -> Result<(String, Vec<u8>)> {
        if self.canonical.is_none() {
            let repo = self.objects.repo().to_path_buf();
            let listing =
                git(&repo, &["notes", "--ref", CANONICAL_NOTES_REF, "list"]).unwrap_or_default();
            self.canonical = Some(
                listing
                    .lines()
                    .filter_map(|line| line.split_once(' '))
                    .map(|(blob, view)| (view.to_owned(), blob.to_owned()))
                    .collect(),
            );
        }
        let note = self
            .canonical
            .as_ref()
            .and_then(|notes| notes.get(&commit.id));
        if let Some(blob) = note.cloned() {
            let text = read_blob_text(self.objects, &blob)?;
            if let Some(original) = text.trim().strip_prefix("canonical ")
                && let Some(found) = self.objects.try_commit(original)?
            {
                return Ok((found.id, found.headers));
            }
        }
        Ok((commit.id.clone(), commit.headers.clone()))
    }

    /// The root commit view commit `view` already stands for: by its note,
    /// by being the root's own history (a project's history before any pin,
    /// which is its own view), or by a root commit naming it.
    fn root_of(&mut self, view: &str) -> Result<Option<String>> {
        if let Some(root) = self.mapped.get(view) {
            return Ok(Some(root.clone()));
        }
        if !self.notes_loaded {
            self.notes_loaded = true;
            let repo = self.objects.repo().to_path_buf();
            for line in git(&repo, &["notes", "--ref", NOTES_REF, "list"])
                .unwrap_or_default()
                .lines()
            {
                if let Some((blob, commit)) = line.split_once(' ') {
                    self.notes.insert(commit.to_owned(), blob.to_owned());
                }
            }
        }
        if let Some(blob) = self.notes.get(view).cloned() {
            let text = read_blob_text(self.objects, &blob)?;
            if let Some((tracker, root)) = text.lines().find_map(|line| line.split_once(' '))
                && tracker == self.options.root
                && self.objects.has_commit(root)?
            {
                self.mapped.insert(view.to_owned(), root.to_owned());
                return Ok(Some(root.to_owned()));
            }
        }
        if self.root_history.is_none() {
            let repo = self.objects.repo().to_path_buf();
            let glob = format!("--glob=refs/newgit/trackers/{}/*", self.options.root);
            let commits: HashSet<String> = git(&repo, &["rev-list", &glob])
                .unwrap_or_default()
                .lines()
                .map(ToOwned::to_owned)
                .collect();
            // Two root commits may name one view commit, when this machine
            // split one the remote had split already: the settled one is it.
            let mut settled: HashSet<String> = HashSet::new();
            if !self.options.settled.is_empty() {
                let mut args = vec!["rev-list"];
                args.extend(self.options.settled.iter().map(String::as_str));
                settled.extend(git(&repo, &args)?.lines().map(ToOwned::to_owned));
            }
            let mut by_trailer = HashMap::new();
            let mut ordered: Vec<&String> = commits.iter().collect();
            ordered.sort_by_key(|commit| (settled.contains(*commit), *commit));
            for commit in ordered {
                let found = self.objects.commit(commit)?;
                if let Some(split) = parse_split(&found.message) {
                    by_trailer.insert(split.source, commit.clone());
                }
            }
            self.root_history = Some(commits);
            self.by_trailer = Some(by_trailer);
            if !self.options.settled.is_empty() {
                self.settled_history = Some(settled);
            }
        }
        if let Some(root) = self
            .by_trailer
            .as_ref()
            .and_then(|map| map.get(view))
            .cloned()
        {
            self.mapped.insert(view.to_owned(), root.clone());
            return Ok(Some(root));
        }
        if (self
            .root_history
            .as_ref()
            .is_some_and(|history| history.contains(view))
            || self.made_before_mounts(view)?)
            && !defines_mounts_in(self.objects, view)?
        {
            self.mapped.insert(view.to_owned(), view.to_owned());
            return Ok(Some(view.to_owned()));
        }
        Ok(None)
    }

    /// Whether root commit `root` is this instance's own: behind no settled
    /// root commit. Never, when none is given.
    fn own(&mut self, root: &str) -> Result<bool> {
        if self.options.settled.is_empty() || self.behind_settled.contains(root) {
            return Ok(false);
        }
        if self.own.contains(root) {
            return Ok(true);
        }
        if self.options.settled.iter().any(|settled| settled == root) {
            self.behind_settled.insert(root.to_owned());
            return Ok(false);
        }
        let repo = self.objects.repo().to_path_buf();
        // `rev-list <root> --not <settled>` lists nothing exactly when
        // `root` is behind a settled commit.
        if let Some(settled) = &self.settled_history {
            let mine = !settled.contains(root);
            if mine {
                self.own.insert(root.to_owned());
            } else {
                self.behind_settled.insert(root.to_owned());
            }
            return Ok(mine);
        }
        // One walk answers for every root commit behind this one.
        let mut args = vec!["rev-list", root, "--not"];
        args.extend(self.options.settled.iter().map(String::as_str));
        let listed = git(&repo, &args)?;
        if listed.trim().is_empty() {
            self.behind_settled.insert(root.to_owned());
            return Ok(false);
        }
        self.own.extend(listed.lines().map(ToOwned::to_owned));
        Ok(true)
    }

    /// Whether the root commit `view` stands for still does: it descends
    /// from the root commit each of `view`'s parents stands for now. One
    /// that does not was split onto a root commit this machine made of a
    /// parent the remote had split already; the parent is the remote's
    /// again, and this one would carry the other lineage along with it.
    fn stands(&mut self, view: &str) -> Result<bool> {
        let Some(root) = self.root_of(view)? else {
            return Ok(false);
        };
        let onto = self.objects.commit(&root)?.parents;
        for parent in self.objects.commit(view)?.parents {
            let Some(parent) = self.root_of(&parent)? else {
                return Ok(false);
            };
            // The usual case first, which costs no walk.
            if parent == root || onto.contains(&parent) {
                continue;
            }
            if !self.is_ancestor(&parent, &root)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// A view commit from before roots and mounts — `project` holds
    /// `.newgit/`, or `access` is not mounted — pins nothing, so it is its
    /// own root commit: the migration's "root's history is the view's
    /// history, commit for commit", for commits it did not see (work still
    /// in a workspace).
    fn made_before_mounts(&mut self, view: &str) -> Result<bool> {
        let commit = self.objects.commit(view)?;
        let project = format!("{DEFINITIONS_DIR}/{}.toml", crate::tracker::PROJECT_TRACKER);
        if self.objects.entry_at(&commit.tree, &project)?.is_some() {
            return Ok(true);
        }
        let access = format!("{DEFINITIONS_DIR}/{}.toml", crate::tracker::ACCESS_TRACKER);
        if let Some(entry) = self.objects.entry_at(&commit.tree, &access)? {
            let text = read_blob_text(self.objects, &entry.id)?;
            return Ok(mount_in(&text).as_deref() == Some("."));
        }
        Ok(false)
    }

    fn view_tree_of(&mut self, commit: &str) -> Result<String> {
        if let Some(tree) = self.view_trees.get(commit) {
            return Ok(tree.clone());
        }
        let tree = view_tree(self.objects, commit)?;
        self.view_trees.insert(commit.to_owned(), tree.clone());
        Ok(tree)
    }

    fn split_view(&mut self, view: &str) -> std::result::Result<String, SplitError> {
        let commit = self.objects.commit(view)?;
        let mut parents: Vec<String> = Vec::new();
        for parent in &commit.parents {
            let root = self.root_of(parent)?.ok_or_else(|| {
                NewgitError::Unsupported(format!("{} was not split", short(parent)))
            })?;
            if !parents.contains(&root) {
                parents.push(root);
            }
        }
        if let [only] = parents.as_slice()
            && commit.parents.len() == 1
            && let Some(tracker) = upstream_merge_side(&self.objects.commit(only)?.message)
        {
            return Err(NewgitError::Unsupported(format!(
                "commit {} stands on {} alone, the upstream's side of a merge `newgit pull {} \
                 --upstream` left: on it alone, `{}` would leave its own line for the \
                 upstream's. Redo the merge so it has both parents (`git reset --hard {}^`, \
                 then pull again)",
                short(view),
                short(&commit.parents[0]),
                tracker_path(&tracker),
                tracker_path(&tracker),
                short(&commit.parents[0]),
            ))
            .into());
        }
        let definitions = self.flattened(&commit.tree, Utf8Path::new("."))?;
        let mut earlier = self.options.forks_before.to_vec();
        for parent in &commit.parents {
            earlier.extend(self.forks_at(parent)?);
        }
        earlier.sort();
        earlier.dedup();
        self.refuse(&commit, &definitions, &earlier)?;
        let mut forks = earlier;
        forks.extend(crate::tracker::forks_in(&definitions));
        forks.sort();
        forks.dedup();
        self.forks.insert(view.to_owned(), forks);

        let mut made_here: Vec<(String, String)> = Vec::new();
        let root = self.options.root.to_owned();
        let (own, pins) =
            self.split_part(&commit, &root, &commit.tree, &parents, &mut made_here)?;
        let tree = self.with_pins(&own, &pins)?;

        // The message goes on the commit that holds the work: the root when
        // it changed its own files or nothing else holds the work, the
        // child commits otherwise.
        let own_changed = match parents.first() {
            Some(first) => {
                let first = self.objects.commit(first)?;
                self.objects.set_path(&first.tree, PINS_DIR, None)? != own
            }
            None => own != EMPTY_TREE,
        };
        let on_root = own_changed || made_here.is_empty();
        let mut carriers: Vec<String> = made_here.iter().map(|(name, _)| name.clone()).collect();
        if on_root {
            carriers.insert(0, root.clone());
        }
        carriers.dedup();
        let stock_merge = commit.parents.len() > 1 && stock_merge_message(&commit.message);
        if !stock_merge && self.options.newgit_made != Some(view) {
            let audiences: Vec<(String, String)> = carriers
                .iter()
                .map(|name| {
                    let audience = (self.options.audience)(name)
                        .or_else(|| {
                            definitions
                                .iter()
                                .find(|definition| &definition.name == name)
                                .map(|definition| definition.audience.clone())
                        })
                        .unwrap_or_else(|| "project-devs".to_owned());
                    (name.clone(), audience)
                })
                .collect();
            let distinct: BTreeSet<&String> =
                audiences.iter().map(|(_, audience)| audience).collect();
            if distinct.len() > 1 {
                return Err(SplitError::Refused(Refusal::MixedAudience {
                    commit: view.to_owned(),
                    subject: commit.subject(),
                    trackers: audiences,
                }));
            }
        }
        let (source, headers) = self.origin(&commit)?;
        let message = if on_root {
            with_split_trailers(&commit.message, &source, &headers)
        } else {
            let names: Vec<&str> = made_here
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            with_split_trailers(
                format!("Update {}\n", names.join(", ")).as_bytes(),
                &source,
                &headers,
            )
        };
        let made = self.make(&tree, &parents, &commit, &message)?;
        self.made.push((root, made.clone()));
        self.made.extend(made_here);
        Ok(made)
    }

    /// Refuse the paths this commit changes that cannot be split: what
    /// nothing owns, what a tracker outside Git owns, and `.newgit/pins/`.
    /// A path counts as changed when it differs from every parent: what a
    /// merge takes whole from one side was checked when that side was.
    fn refuse(
        &mut self,
        commit: &Commit,
        definitions: &[TrackerDefinition],
        earlier: &[crate::tracker::EarlierFork],
    ) -> std::result::Result<(), SplitError> {
        // Paths as the bytes Git stores: a name that is not UTF-8, looked
        // up again by its lossy text, would seem deleted and pass unjudged.
        let mut changed: Option<BTreeSet<Vec<u8>>> = None;
        // What differs from any parent: a merge's result can break a fork
        // that neither side broke alone (one adds it, the other narrows its
        // upstream), so its definitions are checked whole.
        let mut changed_any: BTreeSet<Vec<u8>> = BTreeSet::new();
        if commit.parents.is_empty() {
            changed = Some(self.objects.files(&commit.tree)?.into_keys().collect());
            changed_any.extend(changed.iter().flatten().cloned());
        }
        for parent in &commit.parents {
            let parent_tree = self.objects.commit(parent)?.tree;
            let paths: BTreeSet<Vec<u8>> = self
                .objects
                .changed_paths(Some(&parent_tree), Some(&commit.tree))?
                .into_iter()
                .collect();
            changed_any.extend(paths.iter().cloned());
            changed = Some(match changed {
                None => paths,
                Some(before) => before.intersection(&paths).cloned().collect(),
            });
        }
        let changed = changed.unwrap_or_default();
        // A definition change that widens a fork past its upstream, or drops
        // or changes `from` to get past it, is refused where it becomes a
        // commit, as creating a fork that wide is.
        let defines = changed_any.iter().any(|path| {
            Utf8Path::new(&*String::from_utf8_lossy(path))
                .parent()
                .is_some_and(|dir| dir.ends_with(DEFINITIONS_DIR))
        });
        if defines && let Err(error) = crate::tracker::check_forks(definitions, earlier) {
            let reason = match error {
                NewgitError::InvalidDefinition { name, reason, .. } => {
                    format!("`{}` is refused: {reason}", tracker_path(&name))
                }
                other => other.to_string(),
            };
            return Err(SplitError::Refused(Refusal::Fork {
                commit: commit.id.clone(),
                reason,
            }));
        }
        if changed.is_empty() {
            return Ok(());
        }
        for raw in changed {
            // Shown, and judged by owner, as text: a claim is UTF-8, so a
            // name that is not matches only by the directories above it.
            let path = String::from_utf8_lossy(&raw).into_owned();
            if raw == PINS_DIR.as_bytes() || raw.starts_with(format!("{PINS_DIR}/").as_bytes()) {
                return Err(SplitError::Refused(Refusal::Reserved {
                    commit: commit.id.clone(),
                    path,
                }));
            }
            // Deleting a file is how it comes out: never refused.
            if self.objects.entry_at(&commit.tree, &raw)?.is_none() {
                continue;
            }
            match owner_of(definitions, Utf8Path::new(&path)) {
                None => {
                    return Err(SplitError::Refused(Refusal::Unowned {
                        commit: commit.id.clone(),
                        path,
                    }));
                }
                Some(owner) if !owner.git => {
                    return Err(SplitError::Refused(Refusal::OutsideGit {
                        commit: commit.id.clone(),
                        path,
                        tracker: owner.name.clone(),
                    }));
                }
                Some(_) => {}
            }
        }
        Ok(())
    }

    /// Every fork relation view commit `view` or a commit behind it states:
    /// what this split recorded for a commit it split, or else what the
    /// commit's own definitions say.
    fn forks_at(&mut self, view: &str) -> Result<Vec<crate::tracker::EarlierFork>> {
        if let Some(forks) = self.forks.get(view) {
            return Ok(forks.clone());
        }
        let tree = self.objects.commit(view)?.tree;
        let forks = crate::tracker::forks_in(&self.flattened(&tree, Utf8Path::new("."))?);
        self.forks.insert(view.to_owned(), forks.clone());
        Ok(forks)
    }

    /// Every definition in the view `tree` (the root's), with each mounted
    /// tracker's own definitions brought in under its mount: what decides
    /// who owns a path. The root claims `.` when it has no definition.
    fn flattened(&mut self, tree: &str, at: &Utf8Path) -> Result<Vec<TrackerDefinition>> {
        let mut out = Vec::new();
        let mut stack = vec![(
            tree.to_owned(),
            at.to_path_buf(),
            self.options.root.to_owned(),
        )];
        let mut guard = 0;
        while let Some((tree, at, owner)) = stack.pop() {
            guard += 1;
            if guard > 64 {
                break;
            }
            let definitions = self.definitions_in(&tree, &owner)?;
            if at.as_str() == "."
                && !definitions
                    .iter()
                    .any(|definition| definition.name == leaf_name(&owner))
            {
                let mut root = TrackerDefinition::root();
                root.name = owner.clone();
                out.push(root);
            }
            for mut definition in definitions {
                let itself = definition.name == leaf_name(&owner);
                definition.name = if itself {
                    owner.clone()
                } else {
                    child_id(&owner, &definition.name)
                };
                if at.as_str() != "." {
                    if itself {
                        continue;
                    }
                    let place = |path: &Utf8PathBuf| {
                        if path.as_str() == "." {
                            at.clone()
                        } else {
                            at.join(path)
                        }
                    };
                    definition.paths = definition.paths.iter().map(place).collect();
                    definition.exclusions = definition.exclusions.iter().map(place).collect();
                    definition.mount = place(&definition.mount);
                }
                if definition.git && definition.mounted() && !itself {
                    let relative = definition
                        .mount
                        .strip_prefix(&at)
                        .map(Utf8Path::to_path_buf)
                        .unwrap_or_else(|_| definition.mount.clone());
                    if let Some(subtree) = self.objects.subtree(&tree, relative.as_str())? {
                        stack.push((subtree, definition.mount.clone(), definition.name.clone()));
                    }
                }
                out.push(definition);
            }
        }
        Ok(out)
    }

    /// The definitions `owner`'s `tree` holds in its own `.newgit/trackers/`.
    /// Any tracker but root is held to what makes a child, as the store's
    /// `load_nested_definitions` is: what either skips is nobody's child, so
    /// a split never carves a tracker the project cannot name. A tree with a
    /// `.newgit/config.toml` is another project's, imported whole.
    fn definitions_in(&mut self, tree: &str, owner: &str) -> Result<Vec<TrackerDefinition>> {
        let Some(directory) = self.objects.subtree(tree, DEFINITIONS_DIR)? else {
            return Ok(Vec::new());
        };
        let nested = owner != ROOT_TRACKER;
        if nested
            && self
                .objects
                .entry_at(tree, ".newgit/config.toml")?
                .is_some()
        {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in self.objects.tree(&directory)? {
            let name = String::from_utf8_lossy(&entry.name).into_owned();
            let Some(tracker) = name.strip_suffix(".toml") else {
                continue;
            };
            if entry.is_tree() {
                continue;
            }
            if !name_fits_id(tracker) {
                continue;
            }
            let text = read_blob_text(self.objects, &entry.id)?;
            let path = Utf8PathBuf::from(format!("{DEFINITIONS_DIR}/{name}"));
            let definition = TrackerDefinition::from_text(tracker, &path, &text);
            if !nested {
                out.push(definition?);
            } else if let Ok(definition) = definition
                && definition.git
                && definition.mounted()
            {
                out.push(definition);
            }
        }
        Ok(out)
    }

    /// Split `tracker`'s part of a view commit: `tree` is its view subtree
    /// (its own files, and its children's under their mounts), `parents`
    /// its commits at the view commit's parents. Returns its own tree
    /// (children taken out) and the pin each child gets.
    fn split_part(
        &mut self,
        commit: &Commit,
        tracker: &str,
        tree: &str,
        parents: &[String],
        made: &mut Vec<(String, String)>,
    ) -> std::result::Result<(String, BTreeMap<String, String>), SplitError> {
        let definitions = self.definitions_in(tree, tracker)?;
        let own_name = leaf_name(tracker);
        let mut children: Vec<TrackerDefinition> = definitions
            .iter()
            .filter(|definition| definition.git && definition.name != own_name)
            .cloned()
            .collect();
        children.sort_by(|left, right| {
            depth(right.mount.as_str())
                .cmp(&depth(left.mount.as_str()))
                .then_with(|| left.name.cmp(&right.name))
        });
        let mut parent_pins: Vec<BTreeMap<String, String>> = Vec::new();
        for parent in parents {
            let found = self.objects.commit(parent)?;
            parent_pins.push(pins_in(self.objects, &found.tree)?);
        }
        let mut own = self.objects.set_path(tree, PINS_DIR, None)?;
        let mut pins = BTreeMap::new();
        for child in &children {
            let mount = child.mount.as_str();
            let shares_mount = definitions.iter().any(|other| {
                other.name != child.name && other.name != own_name && other.mount == child.mount
            });
            let whole = mount != "."
                && !shares_mount
                && child.exclusions.is_empty()
                && child.paths == [child.mount.clone()];
            let part = if whole {
                let part = self.objects.subtree(tree, mount)?;
                own = self.objects.set_path(&own, mount, None)?;
                // A sibling mounted deeper inside this mount is its own.
                let mut part = part;
                for other in &children {
                    if other.name != child.name
                        && let Ok(inner) = other.mount.strip_prefix(&child.mount)
                        && !inner.as_str().is_empty()
                        && let Some(current) = part.clone()
                    {
                        let trimmed = self.objects.set_path(&current, inner.as_str(), None)?;
                        part = (trimmed != EMPTY_TREE).then_some(trimmed);
                    }
                }
                part
            } else {
                // What it claims at its mount, beside whatever else is
                // mounted there: the longest claim wins, and its
                // exclusions are nobody's.
                let relative = |path: &Utf8Path| -> String {
                    if mount == "." {
                        return path.to_string();
                    }
                    match path.strip_prefix(&child.mount) {
                        Ok(inner) if inner.as_str().is_empty() => ".".to_owned(),
                        Ok(inner) => inner.to_string(),
                        Err(_) => path.to_string(),
                    }
                };
                let base = if mount == "." {
                    Some(tree.to_owned())
                } else {
                    self.objects.subtree(tree, mount)?
                };
                // Its claims go in, and the claims beside it that beat it
                // come out, shortest first, so each path ends up as its
                // longest claim says: `x/sec` of its own stays inside
                // another's `x`.
                let length = |claim: &Utf8Path| {
                    if claim.as_str() == "." {
                        0
                    } else {
                        claim.as_str().len()
                    }
                };
                let mut steps: Vec<(usize, bool, &Utf8Path)> = child
                    .paths
                    .iter()
                    .map(|claim| (length(claim), false, claim.as_path()))
                    .collect();
                for other in definitions.iter().filter(|other| {
                    other.name != child.name && other.name != own_name && other.mount == child.mount
                }) {
                    for claim in &other.paths {
                        if other.claim_on(claim) > child.claim_on(claim) {
                            steps.push((length(claim), true, claim.as_path()));
                        }
                    }
                }
                steps.sort();
                let mut part = EMPTY_TREE.to_owned();
                if let Some(base) = &base {
                    for (_, beaten, claim) in steps {
                        let at = relative(claim);
                        if beaten {
                            part = if at == "." {
                                EMPTY_TREE.to_owned()
                            } else {
                                self.objects.set_path(&part, &at, None)?
                            };
                        } else if at == "." {
                            part = self.objects.overlay(&part, base)?;
                        } else if let Some(entry) = self.objects.entry_at(base, &at)? {
                            part =
                                self.objects
                                    .set_path(&part, &at, Some((entry.mode, entry.id)))?;
                        }
                    }
                }
                // Its own exclusions, and what is mounted deeper, are never
                // its: removed last.
                let mut out: Vec<String> =
                    child.exclusions.iter().map(|path| relative(path)).collect();
                for other in &children {
                    if other.name != child.name
                        && other.mount != child.mount
                        && (mount == "." || other.mount.starts_with(&child.mount))
                    {
                        out.push(relative(&other.mount));
                    }
                }
                for path in out {
                    if path != "." {
                        part = self.objects.set_path(&part, &path, None)?;
                    }
                }
                for file in self.objects.files(&part)?.into_keys() {
                    let at = if mount == "." {
                        file
                    } else {
                        crate::objects::join_path(mount.as_bytes(), &file)
                    };
                    own = self.objects.set_path(&own, &at, None)?;
                }
                (part != EMPTY_TREE).then_some(part)
            };
            let id = child_id(tracker, &child.name);
            let mut before: Vec<String> = Vec::new();
            for pins_then in &parent_pins {
                if let Some(pin) = pins_then.get(&child.name)
                    && !before.contains(pin)
                {
                    before.push(pin.clone());
                }
            }
            if part.is_none() && before.is_empty() {
                continue;
            }
            // A child whose history is not here (a reader who may not read
            // it): its files are not in the view, so its pin carries over.
            let present = {
                let mut all = true;
                for pin in &before {
                    all &= self.objects.has_commit(pin)?;
                }
                all
            };
            if !present {
                let pin = self.descendant(&before)?.ok_or_else(|| {
                    NewgitError::Unsupported(format!(
                        "commit {} merges two lines of `{}`, which is not here to merge",
                        short(&commit.id),
                        tracker_path(&id)
                    ))
                })?;
                pins.insert(child.name.clone(), pin);
                continue;
            }
            let part_tree = part.clone().unwrap_or_else(|| EMPTY_TREE.to_owned());
            let mut reused = None;
            for pin in &before {
                if self.view_tree_of(pin)? != part_tree {
                    continue;
                }
                let mut descends = true;
                for other in &before {
                    if other != pin && !self.descends_from(&id, other, pin)? {
                        descends = false;
                    }
                }
                if descends {
                    reused = Some(pin.clone());
                    break;
                }
            }
            if let Some(pin) = reused {
                pins.insert(child.name.clone(), pin);
                continue;
            }
            if !(self.options.bound)(&id) {
                let changed = self
                    .first_change(&before, &part_tree, mount)?
                    .unwrap_or_else(|| mount.to_owned());
                return Err(SplitError::Refused(Refusal::Unbound {
                    path: changed,
                    tracker: id,
                }));
            }
            let piece = self.split_child(commit, &id, &part_tree, &before, made)?;
            if piece.new {
                made.push((id, piece.commit.clone()));
            }
            pins.insert(child.name.clone(), piece.commit);
        }
        Ok((own, pins))
    }

    fn split_child(
        &mut self,
        commit: &Commit,
        tracker: &str,
        tree: &str,
        parents: &[String],
        made: &mut Vec<(String, String)>,
    ) -> std::result::Result<Piece, SplitError> {
        let (own, pins) = self.split_part(commit, tracker, tree, parents, made)?;
        let tree = self.with_pins(&own, &pins)?;
        // Every child commit carries the view commit's metadata, without
        // trailers: a tracker's own history stays clean.
        let message = commit.message.clone();
        let made_commit = self.make(&tree, parents, commit, &message)?;
        Ok(Piece {
            commit: made_commit,
            new: true,
        })
    }

    fn with_pins(&mut self, own: &str, pins: &BTreeMap<String, String>) -> Result<String> {
        let mut tree = own.to_owned();
        for (child, pin) in pins {
            tree = self.objects.set_path(
                &tree,
                format!("{PINS_DIR}/{child}"),
                Some((GITLINK_MODE.to_vec(), pin.clone())),
            )?;
        }
        Ok(tree)
    }

    /// A commit of tree `tree` on `parents` with `commit`'s author,
    /// committer, and encoding, and `message`; signed as its author when
    /// this machine signs that author's commits.
    fn make(
        &mut self,
        tree: &str,
        parents: &[String],
        commit: &Commit,
        message: &[u8],
    ) -> Result<String> {
        let encoding = Commit::encoding_header(&commit.headers);
        if self.signs(&commit.author)? {
            self.objects.flush()?;
            return sign_commit(self.objects.repo(), tree, parents, commit, message);
        }
        Ok(self.objects.make_commit(
            tree,
            parents,
            &commit.author,
            &commit.committer,
            &encoding,
            message,
        ))
    }

    fn signs(&mut self, author: &[u8]) -> Result<bool> {
        if let Some(answer) = self.sign.get(author) {
            return Ok(*answer);
        }
        let answer = signs_for(self.objects.repo(), &String::from_utf8_lossy(author));
        self.sign.insert(author.to_vec(), answer);
        Ok(answer)
    }

    fn is_ancestor(&mut self, ancestor: &str, descendant: &str) -> Result<bool> {
        if ancestor == descendant {
            return Ok(true);
        }
        // Git answers for what it has: commits made in this split first.
        self.objects.flush()?;
        let output = crate::git::command()
            .arg("-C")
            .arg(self.objects.repo().as_str())
            .args(["merge-base", "--is-ancestor", ancestor, descendant])
            .output()
            .map_err(|source| NewgitError::io(self.objects.repo(), source))?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(NewgitError::SourceCommand {
                command: format!("git merge-base --is-ancestor {ancestor} {descendant}"),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            }),
        }
    }

    /// Whether `descendant` of `tracker` has `ancestor` behind it. A "yes"
    /// holds on a snapshot; a "no" means nothing until the history is here.
    fn descends_from(&mut self, tracker: &str, ancestor: &str, descendant: &str) -> Result<bool> {
        if self.is_ancestor(ancestor, descendant)? {
            return Ok(true);
        }
        (self.options.need_history)(tracker)?;
        self.is_ancestor(ancestor, descendant)
    }

    /// The one of `commits` every other is an ancestor of.
    fn descendant(&mut self, commits: &[String]) -> Result<Option<String>> {
        'candidates: for candidate in commits {
            for other in commits {
                if other != candidate && !self.is_ancestor(other, candidate)? {
                    continue 'candidates;
                }
            }
            return Ok(Some(candidate.clone()));
        }
        Ok(None)
    }

    /// A path under `mount` that differs from the first of `before`'s views.
    fn first_change(
        &mut self,
        before: &[String],
        part: &str,
        mount: &str,
    ) -> Result<Option<String>> {
        let base = match before.first() {
            Some(pin) => Some(self.view_tree_of(pin)?),
            None => None,
        };
        let changed = self.objects.changed_paths(base.as_deref(), Some(part))?;
        Ok(changed.into_iter().next().map(|path| {
            let path = String::from_utf8_lossy(&path).into_owned();
            if mount == "." {
                path
            } else {
                format!("{mount}/{path}")
            }
        }))
    }
}

/// The trailer on the root commit an upstream merge left in a workspace
/// stands on (#489): `MERGE_HEAD`'s, which moves a tracker's pin to its
/// upstream's tip. Only a merge with it as its second parent may follow it;
/// a commit on it alone would move the tracker sideways, dropping its line.
pub const UPSTREAM_MERGE_TRAILER: &str = "Newgit-Upstream-Merge";

/// Whether a merge's message is one nobody wrote: Git's own (`Merge branch
/// 'x'`, `Merge remote-tracking branch 'origin/x'`, with an optional ` into
/// y`) or newgit's (`Merge `x` into y`), one line. A merge exempt from the
/// one-audience rule says nothing its parents do not; one with words of its
/// own is refused like any commit.
pub fn stock_merge_message(message: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(message) else {
        return false;
    };
    let text = text.trim_end_matches('\n');
    if text.contains('\n') {
        return false;
    }
    // The quoted name, and the `into` target, must be names Git would take
    // for a branch: no room in them for a sentence.
    let quoted = |rest: &str, open: char, close: char| -> bool {
        let Some(rest) = rest.strip_prefix(open) else {
            return false;
        };
        let Some(end) = rest.find(close) else {
            return false;
        };
        let after = &rest[end + close.len_utf8()..];
        ref_name(&rest[..end])
            && (after.is_empty() || after.strip_prefix(" into ").is_some_and(ref_name))
    };
    if let Some(rest) = text.strip_prefix("Merge branch ") {
        return quoted(rest, '\'', '\'');
    }
    if let Some(rest) = text.strip_prefix("Merge remote-tracking branch ") {
        return quoted(rest, '\'', '\'');
    }
    if let Some(rest) = text.strip_prefix("Merge ") {
        return quoted(rest, '`', '`') && rest.contains(" into ");
    }
    false
}

/// The tracker a root commit's [`UPSTREAM_MERGE_TRAILER`] names: it is the
/// upstream's side of a merge left in a workspace.
fn upstream_merge_side(message: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(message).ok()?;
    let prefix = format!("{UPSTREAM_MERGE_TRAILER}: ");
    text.lines()
        .rev()
        .find_map(|line| line.strip_prefix(&prefix))
        .map(|tracker| tracker.trim().to_owned())
}

/// Whether `name` is one `git check-ref-format --branch` accepts: no
/// whitespace or control characters, none of `~ ^ : ? * [ \`, no `..`,
/// `@{`, or `//`, no component starting with `.` or ending in `.lock`, and
/// not starting with `-` or ending with `/` or `.`.
fn ref_name(name: &str) -> bool {
    !name.is_empty()
        && name != "@"
        && !name.starts_with('-')
        && !name.starts_with('/')
        && !name.ends_with('/')
        && !name.ends_with('.')
        && !name.contains("..")
        && !name.contains("@{")
        && !name.contains("//")
        && !name.chars().any(|character| {
            character.is_whitespace()
                || character.is_control()
                || matches!(character, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        })
        && name
            .split('/')
            .all(|component| !component.starts_with('.') && !component.ends_with(".lock"))
}

/// A commit made by `git commit-tree -S`, signed with this machine's key.
fn sign_commit(
    repo: &Utf8Path,
    tree: &str,
    parents: &[String],
    commit: &Commit,
    message: &[u8],
) -> Result<String> {
    let mut args = vec!["commit-tree".to_owned(), tree.to_owned(), "-S".to_owned()];
    for parent in parents {
        args.extend(["-p".to_owned(), parent.clone()]);
    }
    let mut env = Vec::new();
    for (role, line) in [("AUTHOR", &commit.author), ("COMMITTER", &commit.committer)] {
        let line = String::from_utf8_lossy(line);
        if let Some((name, rest)) = line.split_once(" <")
            && let Some((email, date)) = rest.split_once("> ")
        {
            env.push((format!("GIT_{role}_NAME"), name.to_owned()));
            env.push((format!("GIT_{role}_EMAIL"), email.to_owned()));
            env.push((format!("GIT_{role}_DATE"), format!("@{date}")));
        }
    }
    let out = run(
        crate::git::command()
            .arg("-C")
            .arg(repo.as_str())
            .args(&args)
            .envs(env),
        "git commit-tree -S",
        Some(message),
    )?;
    Ok(String::from_utf8_lossy(&out).trim().to_owned())
}

/// Whether a commit by `author` (`Name <email> …`) is signed when newgit
/// makes it here: only when this machine signs its commits
/// (`commit.gpgSign`) and the author is this machine's user — newgit signs
/// with your key, never on someone else's behalf.
fn signs_for(repo: &Utf8Path, author: &str) -> bool {
    let config = |key: &str| {
        git(repo, &["config", "--get", key])
            .ok()
            .map(|value| value.trim().to_owned())
    };
    let signing = git(repo, &["config", "--bool", "--get", "commit.gpgSign"])
        .is_ok_and(|value| value.trim() == "true");
    let email = author
        .split_once(" <")
        .and_then(|(_, rest)| rest.split_once('>'))
        .map(|(email, _)| email);
    signing && email.is_some() && config("user.email").as_deref() == email
}

/// The first commit among `rev_list` (arguments to `git log`, so a caller
/// says what is new: `<tip> --not --all`) that adds or changes a path a
/// tracker outside Git owns, with that path and tracker. Every parent of a
/// merge is diffed, so a secret cannot ride in on one; deleting a secret
/// file is what removing it looks like, so it is never refused. `env` lets
/// the caller see objects Git is still holding in quarantine.
pub fn find_outside_git(
    repo: &Utf8Path,
    rev_list: &[&str],
    env: &[(String, String)],
    all: &[TrackerDefinition],
) -> Result<Option<(String, String, String)>> {
    find_outside_git_under(repo, rev_list, env, all, None)
}

/// [`find_outside_git`] over a tracker's own history, whose files sit at
/// `mount` in the view: each path is judged, and reported, where the view
/// has it. What an import, a rooted export, and a pull from one check.
pub fn find_outside_git_under(
    repo: &Utf8Path,
    rev_list: &[&str],
    env: &[(String, String)],
    all: &[TrackerDefinition],
    mount: Option<&Utf8Path>,
) -> Result<Option<(String, String, String)>> {
    find_outside_git_walk(repo, rev_list, env, all, mount, "-m")
}

/// [`find_outside_git_under`] for a `rev_list` whose excluded side is all
/// published already: what an export target has (#444). A merge is judged
/// against all its parents at once (`-c`): a path it holds as one parent
/// has it is that parent's, which is either among these commits (and judged
/// itself) or published. So a merge bringing a file the target has already
/// beside new work is not refused, and one whose file differs from every
/// parent's (an evil merge) still is.
pub fn find_outside_git_unpublished(
    repo: &Utf8Path,
    rev_list: &[&str],
    all: &[TrackerDefinition],
    mount: Option<&Utf8Path>,
) -> Result<Option<(String, String, String)>> {
    find_outside_git_walk(repo, rev_list, &[], all, mount, "-c")
}

fn find_outside_git_walk(
    repo: &Utf8Path,
    rev_list: &[&str],
    env: &[(String, String)],
    all: &[TrackerDefinition],
    mount: Option<&Utf8Path>,
    merges: &str,
) -> Result<Option<(String, String, String)>> {
    let args = outgoing_walk(merges, rev_list, &[]);
    let output = run(
        crate::git::command()
            .arg("-C")
            .arg(repo.as_str())
            .args(&args)
            .envs(env.iter().map(|(key, value)| (key, value))),
        "git log",
        None,
    )?;
    let output = String::from_utf8_lossy(&output);
    for commit in parse_log(&output)? {
        for path in commit.paths {
            let path = match mount {
                Some(mount) if mount.as_str() != "." => format!("{mount}/{path}"),
                _ => path.to_owned(),
            };
            if let Some(owner) = owner_of(all, Utf8Path::new(&path)).filter(|owner| !owner.git) {
                return Ok(Some((commit.id.to_owned(), path, owner.name.clone())));
            }
        }
    }
    Ok(None)
}

/// The `git log` (its arguments after `git -C <repo>`) of every walk of
/// outgoing commits here: `rev_list`, each merge diffed as `merges` says
/// (`-m` against each parent, `-c` combined), and the commits in `passed`
/// left out. One place, so no walk can drift from the others.
///
/// Nothing in the developer's configuration may change what it lists:
/// - `log.diffMerges=off` (or `none`) has `-m` print nothing for a merge,
///   so a merge adding a secret of its own would pass, and be recorded as
///   passed. Pinned to `separate`, what `-m` means; a Git that predates the
///   key ignores it.
/// - `log.showSignature` prints a signature's status before its commit.
/// - Color, an external diff, and textconv do not belong in a list of names.
/// - `--root`: a root commit's paths are listed whatever `log.showRoot` says.
/// - It ends with `--`, so every argument is a revision: one that names
///   nothing (a ref since deleted) is an error, never a path that limits
///   the walk to one file.
/// - `--no-replace-objects`: the walk judges the objects a push sends.
///   `git log` follows `refs/replace/*` (and `GIT_REPLACE_REF_BASE`), and
///   `git push` packs the originals, so a commit replaced by a copy without
///   its `.env` would pass, and be recorded as passed, while the `.env` went
///   out. (Grafts, which a push honours too, keep a walk from being
///   recorded: [`crate::scanned::key`].)
/// - `i18n.logOutputEncoding=UTF-8`: in UTF-16 or UTF-32 no walk could be
///   read, and nothing could be pushed.
fn outgoing_walk<'a>(merges: &'a str, rev_list: &[&'a str], passed: &'a [String]) -> Vec<&'a str> {
    let mut args = vec![
        "--no-replace-objects",
        "-c",
        "log.diffMerges=separate",
        "-c",
        "i18n.logOutputEncoding=UTF-8",
        "log",
        "--no-show-signature",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--root",
        merges,
        "--no-renames",
        "--name-only",
        "--diff-filter=d",
        "-z",
        LOG_FORMAT,
    ];
    args.extend_from_slice(rev_list);
    if !passed.is_empty() && !rev_list.contains(&"--not") {
        args.push("--not");
    }
    args.extend(passed.iter().map(String::as_str));
    args.push("--");
    args
}

/// How every `git log -z --name-only` here (the walks of outgoing commits,
/// and the remote's reading of a tracker's history) has Git mark each
/// commit: two NULs, then its id and its parents' ids. Under `-z` a path is
/// never empty, so two empty fields in a row only ever come before a
/// commit, whatever bytes a file's name holds: no name can pass for a
/// commit, and so none can be recorded as one that passed
/// (`crate::scanned`), or hide a change from a check of "only pins moved".
/// Read the output with [`parse_log`], the one reader of it.
pub const LOG_FORMAT: &str = "--format=%x00%x00%H %P";

/// One commit of a log in [`LOG_FORMAT`]: its id, its parents, and the
/// paths `--name-only` listed for it.
#[derive(Debug, PartialEq, Eq)]
pub struct Logged<'a> {
    pub id: &'a str,
    pub parents: Vec<&'a str>,
    pub paths: Vec<&'a str>,
}

/// The commits of `git log -z --name-only` output in [`LOG_FORMAT`]. Any
/// output of another shape is an error, never a guess: what is not read
/// is not judged.
pub fn parse_log(output: &str) -> Result<Vec<Logged<'_>>> {
    let unexpected = |why: &str| NewgitError::SourceCommand {
        command: "git log".to_owned(),
        stderr: format!("unexpected output from `git log`: {why}"),
    };
    let mut commits: Vec<Logged<'_>> = Vec::new();
    let mut empty = 0;
    let mut first_path = false;
    for field in output.split('\0') {
        if field.is_empty() {
            empty += 1;
            continue;
        }
        let after = std::mem::replace(&mut empty, 0);
        if after >= 2 {
            let mut ids = field.split(' ').filter(|id| !id.is_empty());
            let id = ids
                .next()
                .ok_or_else(|| unexpected("a commit with no id"))?;
            let parents: Vec<&str> = ids.collect();
            if !is_commit_id(id) || !parents.iter().all(|parent| is_commit_id(parent)) {
                return Err(unexpected("a commit header that is not commit ids"));
            }
            commits.push(Logged {
                id,
                parents,
                paths: Vec::new(),
            });
            first_path = true;
            continue;
        }
        let first = std::mem::take(&mut first_path);
        // Between a commit's header and its paths Git puts one newline, or,
        // for a merge's combined diff (`-c`), one more NUL: that lone empty
        // field, and only there.
        if after == 1 && !first {
            return Err(unexpected("a path after a lone separator"));
        }
        let commit = commits
            .last_mut()
            .ok_or_else(|| unexpected("a path before any commit"))?;
        let path = if first && after == 0 {
            field.strip_prefix('\n').unwrap_or(field)
        } else {
            field
        };
        if !path.is_empty() {
            commit.paths.push(path);
        }
    }
    Ok(commits)
}

/// A full commit id.
fn is_commit_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The version of what [`scan_outgoing`] refuses, in every key of the
/// record of passed walks ([`crate::scanned`]). Raise it with any change to
/// the verdict: what a walk lists, how its output is read, or what a path
/// is judged by. A record made under older rules then stands for nothing.
pub const SCAN_RULES: u32 = 4;

/// What [`scan_outgoing`] found: the first commit, in `git log` order, to
/// add or change a path held encrypted here, and the first to add or change
/// a file a tracker outside Git owns.
#[derive(Debug, Default)]
pub struct Outgoing {
    /// `(commit, path)`.
    pub held_sealed: Option<(String, String)>,
    /// `(commit, path, owner)`, as [`find_outside_git_under`] reports it.
    pub outside_git: Option<(String, String, String)>,
}

/// The first `(commit, path)` among `rev_list`'s commits that adds or
/// changes a path in `held` (each judged where the view has it, under
/// `mount`, and compared case-folded): content this machine has held
/// encrypted, about to be pushed through Git as it is (#338). With it, what
/// [`find_outside_git_under`] finds, from the same walk: two questions, one
/// walk, each answer the one its own walk would give.
///
/// A walk that passes records its heads ([`crate::scanned`]), and a later
/// one with the same rules leaves them out: what is behind them has been
/// judged already, so only new commits are walked. A record naming a
/// commit `repo` no longer has is forgotten, and the walk is a whole one.
pub fn scan_outgoing(
    repo: &Utf8Path,
    rev_list: &[&str],
    env: &[(String, String)],
    all: &[TrackerDefinition],
    held: &crate::tracker_repo::HeldSealed,
    mount: Option<&Utf8Path>,
) -> Result<Outgoing> {
    let key = crate::scanned::key(repo, rev_list, env, all, held, mount);
    let passed = key
        .as_deref()
        .map(|key| crate::scanned::heads(repo, key))
        .unwrap_or_default();
    // The heads of what was walked are the commits no other walked commit
    // names as a parent ([`LOG_FORMAT`] carries the parents).
    let walk = |passed: &[String]| {
        let args = outgoing_walk("-m", rev_list, passed);
        run(
            crate::git::command()
                .arg("-C")
                .arg(repo.as_str())
                .args(&args)
                .envs(env.iter().map(|(key, value)| (key, value))),
            "git log",
            None,
        )
    };
    // A recorded head the repo no longer has fails the walk: walked whole,
    // and the record forgotten, when that is why. A revision of the caller's
    // that names nothing fails either way, and leaves the record as it is.
    let output = match walk(&passed) {
        Err(_) if !passed.is_empty() => {
            let output = walk(&[])?;
            crate::scanned::forget(repo);
            output
        }
        output => output?,
    };
    let output = String::from_utf8_lossy(&output);
    let mut found = Outgoing::default();
    // The verdict: raise `SCAN_RULES` with any change from here down to
    // what is recorded.
    let commits = parse_log(&output)?;
    for commit in &commits {
        for path in &commit.paths {
            let path = match mount {
                Some(mount) if mount.as_str() != "." => format!("{mount}/{path}"),
                _ => (*path).to_owned(),
            };
            if found.held_sealed.is_none() && !held.is_empty() && held.holds(&path) {
                found.held_sealed = Some((commit.id.to_owned(), path.clone()));
            }
            if found.outside_git.is_none()
                && let Some(owner) = owner_of(all, Utf8Path::new(&path)).filter(|owner| !owner.git)
            {
                found.outside_git = Some((commit.id.to_owned(), path, owner.name.clone()));
            }
        }
    }
    if let Some(key) = key
        && found.held_sealed.is_none()
        && found.outside_git.is_none()
    {
        let parents: HashSet<&str> = commits
            .iter()
            .flat_map(|commit| commit.parents.iter().copied())
            .collect();
        let mut heads: Vec<String> = Vec::new();
        for commit in &commits {
            if !parents.contains(commit.id) && !heads.iter().any(|head| head == commit.id) {
                heads.push(commit.id.to_owned());
            }
        }
        crate::scanned::record(repo, &key, &heads);
    }
    Ok(found)
}

/// Note every `(commit, note)` in one notes commit on `notes_ref` — one
/// `git fast-import`, however many commits. (`git notes add` once per
/// commit rewrites the whole notes tree each time.) Fixed identity and
/// date, so the notes are deterministic too.
pub(crate) fn write_notes(
    repo: &Utf8Path,
    notes_ref: &str,
    label: &str,
    notes: &[(String, String)],
) -> Result<()> {
    if notes.is_empty() {
        return Ok(());
    }
    // Another newgit in the same store (two merges at once, from one
    // project root) may write notes between our reading the ref and moving
    // it: Git then refuses a ref that is not a fast-forward. Built again on
    // its notes, ours are added to theirs.
    // Matched without case: some Git versions (2.45.2, for one) print
    // "warning: Not updating", others "not updating".
    let raced = |stderr: &str| {
        let stderr = stderr.to_lowercase();
        stderr.contains("not updating") || stderr.contains("cannot lock ref")
    };
    let mut attempt = 0;
    loop {
        match write_notes_once(repo, notes_ref, label, notes) {
            Err(NewgitError::SourceCommand { stderr, .. }) if attempt < 20 && raced(&stderr) => {
                attempt += 1;
                // Apart, so writers that met do not meet again.
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.subsec_nanos())
                    .unwrap_or_default();
                std::thread::sleep(std::time::Duration::from_millis(5 + u64::from(nanos % 40)));
            }
            other => return other,
        }
    }
}

fn write_notes_once(
    repo: &Utf8Path,
    notes_ref: &str,
    label: &str,
    notes: &[(String, String)],
) -> Result<()> {
    let parent = git(repo, &["rev-parse", "-q", "--verify", notes_ref])
        .ok()
        .map(|parent| parent.trim().to_owned())
        .filter(|parent| !parent.is_empty());
    let mut stream = Vec::new();
    writeln!(stream, "commit {notes_ref}").ok();
    writeln!(
        stream,
        "committer newgit <newgit@localhost> 946684800 +0000"
    )
    .ok();
    writeln!(stream, "data {}\n{label}", label.len()).ok();
    if let Some(parent) = parent {
        writeln!(stream, "from {parent}").ok();
    }
    for (commit, note) in notes {
        writeln!(stream, "N inline {commit}").ok();
        writeln!(stream, "data {}", note.len()).ok();
        stream.extend_from_slice(note.as_bytes());
        stream.push(b'\n');
    }
    stream.push(b'\n');
    run(
        crate::git::command().arg("-C").arg(repo.as_str()).args([
            "fast-import",
            "--quiet",
            "--date-format=raw",
        ]),
        "git fast-import",
        Some(&stream),
    )
    .map(drop)
}

fn short(id: &str) -> &str {
    &id[..id.len().min(12)]
}

fn missing(id: &str) -> NewgitError {
    NewgitError::SourceCommand {
        command: "compose".to_owned(),
        stderr: format!("commit {id} is not composed"),
    }
}

fn git(repo: &Utf8Path, args: &[&str]) -> Result<String> {
    let out = run(
        crate::git::command()
            .arg("-C")
            .arg(repo.as_str())
            .args(args),
        &format!("git {}", args.join(" ")),
        None,
    )?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(message: &[u8], headers: &[u8]) {
        let source = "a".repeat(40);
        let split = with_split_trailers(message, &source, headers);
        let back = parse_split(&split).expect("a split commit's message");
        assert_eq!(back.source, source);
        assert_eq!(back.message, message, "message of {split:?}");
        assert_eq!(back.headers, headers, "headers of {split:?}");
    }

    #[test]
    fn mounts_are_apart_only_when_none_is_inside_another() {
        assert!(apart(&[]));
        assert!(apart(&["pkgs/a", "pkgs/b", "pkgs/a-b", "lib"]));
        assert!(!apart(&["."]));
        assert!(!apart(&[""]));
        assert!(!apart(&["pkgs/a", "pkgs/a/vendor"]));
        assert!(!apart(&["a", "a-b", "a/c"]));
        assert!(!apart(&["lib", "lib"]));
        // Equal or nested by path, not by string: never apart.
        assert!(!apart(&["pkgs/a", "/pkgs/a/b"]));
        assert!(!apart(&["pkgs/a", "/pkgs/a"]));
        assert!(!apart(&["pkgs/a", "pkgs//a"]));
        assert!(!apart(&["pkgs/a/", "pkgs/b"]));
        assert!(!apart(&["pkgs/../a", "b"]));
    }

    #[test]
    fn split_trailers_give_back_the_exact_message_and_headers() {
        for message in [
            &b""[..],
            b"\n",
            b"subject",
            b"subject\n",
            b"subject\n\n",
            b"subject\n\nbody\n\nCo-authored-by: Bo <bo@example.com>",
            b"subject\r\n\r\nbody\r\n",
            b"subject\n\n  indented last paragraph\n",
            b"subject\n\nNewgit-Split: in the body\n",
            b"caf\xe9 in Latin-1\n",
        ] {
            round_trip(message, b"");
            round_trip(
                message,
                b"gpgsig -----BEGIN PGP SIGNATURE-----\n \n wsFc\r\n -----END PGP SIGNATURE-----\n",
            );
            round_trip(
                message,
                b"encoding ISO-8859-1\nmergetag object abc\n type commit\n",
            );
        }
    }

    #[test]
    fn only_a_merge_message_nobody_wrote_is_stock() {
        for stock in [
            &b"Merge branch 'main'"[..],
            b"Merge branch 'feature' into main\n",
            b"Merge remote-tracking branch 'origin/main'\n",
            b"Merge `feature-a` into main",
        ] {
            assert!(
                stock_merge_message(stock),
                "{}",
                String::from_utf8_lossy(stock)
            );
        }
        for written in [
            &b"merge with private details"[..],
            b"Merge branch 'main'\n\nwhy: the refund bypass\n",
            b"Merge branch 'main' into main, fixing the bypass",
            b"Merge pull request #3 from x/y",
            b"Merge `x` because",
        ] {
            assert!(
                !stock_merge_message(written),
                "{}",
                String::from_utf8_lossy(written)
            );
        }
    }

    #[test]
    fn a_message_without_our_trailer_is_not_a_split() {
        assert!(parse_split(b"subject\n\nCo-authored-by: Bo\n").is_none());
        assert!(parse_split(b"subject\n\nNewgit-Split: not-an-id\n").is_none());
    }
}

#[cfg(test)]
#[path = "compose_notes_race_tests.rs"]
mod notes_race_tests;
