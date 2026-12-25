//! Build caches: ignored directories that hold a `CACHEDIR.TAG`
//! (<https://bford.info/cachedir/>), which Cargo writes into `target/`.
//! The tag says only "don't back this up": the directory is rebuilt by the
//! tool that wrote it. So newgit drops one as it drops declared
//! `disposable` output, keeping the project's last copy in its cache store,
//! and fills a new workspace's from that store, or else from the freshest
//! copy it can clone. A path a tracker other than `root` owns is that
//! tracker's content, never a cache.
//!
//! Not every tagged directory may be copied to another path: a Python venv
//! (uv tags `.venv`) has its own absolute path in its scripts, so one with
//! a `pyvenv.cfg` is never seeded. And a tagged directory with a Git
//! repository near its top (`pip install -e git+…` clones into
//! `.venv/src/`) holds work, so it is not a cache at all.

use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

use camino::{Utf8Path, Utf8PathBuf};

use crate::tracker::{ROOT_TRACKER, TrackerDefinition};

mod cargo;

pub use cargo::RECENT;

/// The file that marks a cache directory.
pub const TAG: &str = "CACHEDIR.TAG";

/// What a valid tag starts with, byte for byte.
const SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// How many path components deep a cache may sit, in a workspace and in the
/// cache store alike: `target`, `web/.next/cache`, `crates/foo/target`.
/// Nothing deeper is looked at, so finding them never walks a tree.
pub const DEPTH: usize = 3;

/// Whether `dir` is a cache: a real directory holding a valid
/// `CACHEDIR.TAG`, with no `.git` in it or in the two levels below it.
pub fn is_cache(dir: &Utf8Path) -> bool {
    use std::io::Read as _;
    if !std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return false;
    }
    let mut head = [0u8; SIGNATURE.len()];
    let tagged = std::fs::File::open(dir.join(TAG))
        .and_then(|mut file| file.read_exact(&mut head))
        .is_ok_and(|()| head == SIGNATURE);
    tagged && !holds(dir, ".git")
}

/// Whether `name`, file or directory, is in `dir` or its children or
/// grandchildren.
fn holds(dir: &Utf8Path, name: &str) -> bool {
    let mut level = vec![dir.as_std_path().to_path_buf()];
    for depth in 0..3 {
        let mut next = Vec::new();
        for parent in &level {
            if std::fs::symlink_metadata(parent.join(name)).is_ok() {
                return true;
            }
            if depth == 2 {
                continue;
            }
            for child in std::fs::read_dir(parent).into_iter().flatten().flatten() {
                if child.file_type().is_ok_and(|kind| kind.is_dir()) {
                    next.push(child.path());
                }
            }
        }
        level = next;
    }
    false
}

/// Whether a cache may be cloned to another path: not a Python venv, by the
/// same two levels `.git` is looked for in.
pub(crate) fn seedable(dir: &Utf8Path) -> bool {
    !holds(dir, "pyvenv.cfg")
}

/// What is never a cache, whatever its tag says.
#[derive(Debug, Clone, Copy, Default)]
pub struct NotCaches<'a> {
    /// Trees resources build (`node_modules`): never looked into, since
    /// their own install fills them.
    pub built: &'a [Utf8PathBuf],
    /// The project's trackers: a path any of them but `root` owns is that
    /// tracker's content, as is a directory holding such a claim.
    pub trackers: &'a [TrackerDefinition],
}

impl NotCaches<'_> {
    fn looks_into(&self, path: &Utf8Path) -> bool {
        !self.built.iter().any(|tree| path.starts_with(tree))
    }

    /// Whether `path` may be a cache.
    pub fn allows(&self, path: &Utf8Path) -> bool {
        self.looks_into(path) && !tracker_owned(self.trackers, path)
    }
}

/// Whether a tracker other than `root` owns `path`, or claims something
/// inside it.
pub fn tracker_owned(trackers: &[TrackerDefinition], path: &Utf8Path) -> bool {
    crate::tracker::owners_of(trackers, path)
        .iter()
        .any(|owner| owner.name != ROOT_TRACKER)
        || trackers
            .iter()
            .filter(|definition| definition.name != ROOT_TRACKER)
            .any(|definition| definition.paths.iter().any(|claim| claim.starts_with(path)))
}

/// The file in a `.<workspace>.seeding` directory that says newgit made it,
/// so cleanup deletes only what it provably made. It holds the cache's
/// path in the workspace, so cleanup can keep the clone if it is the last
/// copy.
pub const SEEDING_MARKER: &str = ".newgit-seeding";

/// Why a cache is dropped when another copy of it is kept: deleting it
/// loses nothing.
pub const HELD_ELSEWHERE: &str = "another workspace has one";
pub const ALREADY_STORED: &str = "the store already has one";

/// The caches among the directories in `root`'s top [`DEPTH`] levels, by
/// path in `root`: each directory's name listed and checked for a tag,
/// which costs a directory read per directory above that depth and no Git.
/// A cache is not looked into, nor a nested repository, a symlink, `.git`,
/// or a tree `rules` says resources build.
fn near_top(root: &Utf8Path, rules: &NotCaches<'_>) -> Vec<Utf8PathBuf> {
    let mut out = Vec::new();
    let mut level = vec![Utf8PathBuf::new()];
    for depth in 1..=DEPTH {
        let mut next = Vec::new();
        for parent in &level {
            for child in std::fs::read_dir(root.join(parent))
                .into_iter()
                .flatten()
                .flatten()
            {
                if !child.file_type().is_ok_and(|kind| kind.is_dir()) {
                    continue;
                }
                let Some(name) = child.file_name().to_str().map(ToOwned::to_owned) else {
                    continue;
                };
                if depth == 1 && name == ".git" {
                    continue;
                }
                let path = parent.join(&name);
                if !rules.looks_into(&path) {
                    continue;
                }
                let dir = root.join(&path);
                if is_cache(&dir) {
                    if rules.allows(&path) {
                        out.push(path);
                    }
                } else if depth < DEPTH && std::fs::symlink_metadata(dir.join(".git")).is_err() {
                    next.push(path);
                }
            }
        }
        level = next;
    }
    out.sort();
    out
}

/// The caches in `workspace` an eviction or a remove drops: those within
/// [`DEPTH`] levels that `rules` allows and that hold no work
/// ([`holding_work`]), so everything in them is ignored.
pub fn find(workspace: &Utf8Path, rules: &NotCaches<'_>) -> Vec<Utf8PathBuf> {
    let found = near_top(workspace, rules);
    let work = holding_work(workspace, &found);
    found
        .into_iter()
        .filter(|path| !work.contains(path))
        .collect()
}

/// Which of `paths` in the repository `repo` hold work: a tracked file, or
/// an untracked one Git does not ignore. A tagged directory is a cache only
/// when it holds neither, so whatever ignore rules say of its tag (`notes/*`
/// with `!notes/draft.md`, or `CACHEDIR.TAG` by name), a file that `git add
/// -A` would take keeps it from being one. Asked once; when that fails,
/// each path alone, and one Git cannot be asked about holds work.
fn holding_work(repo: &Utf8Path, paths: &[Utf8PathBuf]) -> BTreeSet<Utf8PathBuf> {
    let ask = |paths: &[Utf8PathBuf]| -> Result<BTreeSet<Utf8PathBuf>, String> {
        let output = crate::git::command()
            .args(["--literal-pathspecs", "-C", repo.as_str()])
            .args([
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
                "--",
            ])
            .args(paths.iter().map(|path| path.as_str()))
            .output()
            .map_err(|error| format!("`git ls-files` did not run ({error})"))?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
        }
        let listed = String::from_utf8_lossy(&output.stdout).into_owned();
        Ok(paths
            .iter()
            .filter(|path| {
                listed
                    .split('\0')
                    .any(|file| !file.is_empty() && Utf8Path::new(file).starts_with(path))
            })
            .cloned()
            .collect())
    };
    if paths.is_empty() {
        return BTreeSet::new();
    }
    ask(paths).unwrap_or_else(|_| {
        paths
            .iter()
            .filter(|path| ask(std::slice::from_ref(path)).map_or(true, |work| !work.is_empty()))
            .cloned()
            .collect()
    })
}

/// The caches in the cache store `store`, by their workspace path.
pub fn in_store(store: &Utf8Path) -> Vec<Utf8PathBuf> {
    near_top(store, &NotCaches::default())
}

/// Whether Git in `workspace` can be asked about `path`: nothing on the way
/// to it (itself included) is a symlink or another repository on disk,
/// either of which makes `git check-ignore` stop at once. A gitlink Git
/// knows only from its index is found by asking ([`ignored_in`]).
fn askable(workspace: &Utf8Path, path: &Utf8Path) -> bool {
    let mut at = workspace.to_path_buf();
    for component in path.components() {
        at.push(component);
        match std::fs::symlink_metadata(&at) {
            Err(_) => return true,
            Ok(meta) if meta.is_symlink() => return false,
            Ok(meta) if meta.is_dir() && std::fs::symlink_metadata(at.join(".git")).is_ok() => {
                return false;
            }
            Ok(_) => {}
        }
    }
    true
}

/// What `workspace`'s Git said of some paths.
#[derive(Debug, Default)]
struct Answer {
    /// The ones it ignores, the directory and not only its tag.
    ignored: BTreeSet<Utf8PathBuf>,
    /// The ones it could not be asked about, with what it said.
    failed: BTreeMap<Utf8PathBuf, String>,
}

/// Which of `paths` `workspace`'s Git ignores: a cache is only ever one
/// where it is ignored, never where `git add -A` would take it. Asked once;
/// when that fails (a path in a submodule only the index knows), each path
/// is asked alone, so a bad one costs only itself. One that is not
/// [`askable`] is not ignored.
fn ignored_in(workspace: &Utf8Path, paths: BTreeSet<&Utf8Path>) -> Answer {
    let paths: Vec<&Utf8Path> = paths
        .into_iter()
        .filter(|path| askable(workspace, path))
        .collect();
    if paths.is_empty() {
        return Answer::default();
    }
    if let Ok(ignored) = check_ignore(workspace, &paths) {
        return Answer {
            ignored,
            failed: BTreeMap::new(),
        };
    }
    let mut answer = Answer::default();
    for path in paths {
        match check_ignore(workspace, &[path]) {
            Ok(ignored) => answer.ignored.extend(ignored),
            Err(why) => {
                answer.failed.insert(path.to_path_buf(), why);
            }
        }
    }
    answer
}

/// One `git check-ignore --stdin` in `workspace`, asking of each of
/// `paths` its tag: the paths it is ignored for, where the directory would
/// be made. That everything in the directory is ignored is asked where it
/// is ([`holding_work`]). An error is what Git said when it failed.
fn check_ignore(
    workspace: &Utf8Path,
    paths: &[&Utf8Path],
) -> Result<BTreeSet<Utf8PathBuf>, String> {
    use std::io::Write as _;
    let mut child = crate::git::command()
        .args(["-C", workspace.as_str(), "check-ignore", "-z", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("`git check-ignore` did not run ({error})"))?;
    // Files in the directory, not the directory, so a rule like `target/`
    // matches before the directory exists here.
    let input: Vec<u8> = paths
        .iter()
        .flat_map(|path| format!("{}\0", path.join(TAG)).into_bytes())
        .collect();
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&input);
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("`git check-ignore` did not finish ({error})"))?;
    // 0: some are ignored; 1: none is. Anything else is Git failing.
    if !matches!(output.status.code(), Some(0 | 1)) {
        return Err(format!(
            "`git check-ignore` in {workspace} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let said: BTreeSet<String> = String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .map(ToOwned::to_owned)
        .collect();
    Ok(paths
        .iter()
        .filter(|path| said.contains(path.join(TAG).as_str()))
        .map(|path| path.to_path_buf())
        .collect())
}

/// When `dir` last changed, as near as two levels of directory times tell
/// without walking it: a build adds files somewhere in `target/debug/*`.
fn last_modified(dir: &Utf8Path) -> SystemTime {
    let time = |path: &std::path::Path| {
        std::fs::symlink_metadata(path)
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH)
    };
    let mut newest = time(dir.as_std_path());
    let mut level = vec![dir.as_std_path().to_path_buf()];
    for _ in 0..2 {
        let mut next = Vec::new();
        for parent in &level {
            for child in std::fs::read_dir(parent).into_iter().flatten().flatten() {
                let path = child.path();
                newest = newest.max(time(&path));
                if child.file_type().is_ok_and(|kind| kind.is_dir()) {
                    next.push(path);
                }
            }
        }
        level = next;
    }
    newest
}

/// Clone the cache `source` to `destination` (which must not exist)
/// copy-on-write, or fail saying why: never a full copy, which is the disk
/// this saves. One `clonefile(2)` on macOS (`cp -c` would fall back to
/// copying); elsewhere `cp --reflink=always` on the tag alone first, so a
/// filesystem that cannot clone is found without walking the tree. A Cargo
/// target leaves out the build units its last week of builds did not use
/// ([`cargo`]); how many is what this returns.
pub fn clone_cache(source: &Utf8Path, destination: &Utf8Path) -> Result<usize, String> {
    let into = destination.parent().unwrap_or(Utf8Path::new("."));
    match crate::source::same_device(source, into) {
        Ok(true) => {}
        Ok(false) => {
            return Err(format!(
                "{source} is on another volume than {into}, and a copy-on-write clone cannot \
                 cross volumes (never a full copy)"
            ));
        }
        Err(error) => return Err(error.to_string()),
    }
    let failed = |error: &dyn std::fmt::Display| {
        format!("the copy-on-write clone failed ({error}); never a full copy")
    };
    if !cfg!(target_os = "macos") {
        let probe = Utf8PathBuf::from(format!("{destination}.probe"));
        let probed = crate::installs::cp_reflink(&source.join(TAG), &probe, false);
        let _ = std::fs::remove_file(&probe);
        probed.map_err(|error| {
            format!("this filesystem cannot clone copy-on-write ({error}); never a full copy")
        })?;
    }
    if let Some(plan) = cargo::plan(source) {
        cargo::clone_pruned(source, destination, &plan).map_err(|error| failed(&error))?;
        return Ok(plan.left_out);
    }
    if cfg!(target_os = "macos") {
        crate::source::clone_dir(source, destination).map_err(|error| failed(&error))?;
    } else {
        crate::installs::cp_reflink(source, destination, true).map_err(|error| failed(&error))?;
    }
    Ok(0)
}

/// The project's cache store: the last copy of each cache no workspace
/// has, at `<dir>/<path in the workspace>`, and the lock every change to
/// it, and every decision whether a copy is the last, is made under.
#[derive(Debug, Clone)]
pub struct CacheStore {
    pub dir: Utf8PathBuf,
    pub lock: Utf8PathBuf,
}

impl CacheStore {
    pub fn new(dir: Utf8PathBuf, lock: Utf8PathBuf) -> Self {
        Self { dir, lock }
    }

    /// Take the store's lock, held until the file is dropped.
    pub fn lock(&self) -> std::io::Result<std::fs::File> {
        if let Some(parent) = self.lock.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&self.lock)?;
        file.lock()?;
        Ok(file)
    }

    /// Move the cache `from` into the store as `path`'s copy. Under the
    /// lock. Never over or beside another copy: a copy of `path`, or of a
    /// path inside or around it, already there is kept, and this one is
    /// not taken, a slightly older copy being as good. An error says why.
    pub fn put(&self, path: &Utf8Path, from: &Utf8Path) -> Result<(), String> {
        for stored in in_store(&self.dir) {
            if stored == path {
                return Err(ALREADY_STORED.to_owned());
            }
            if path.starts_with(&stored) {
                return Err(format!("the store holds `{stored}`, which contains it"));
            }
            if stored.starts_with(path) {
                return Err(format!("the store holds `{stored}`, inside it"));
            }
        }
        let to = self.dir.join(path);
        if std::fs::symlink_metadata(&to).is_ok() {
            return Err(format!("{to} is already there, and is not a cache"));
        }
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("{parent} could not be made ({error})"))?;
        }
        std::fs::rename(from, &to).map_err(|error| {
            if error.kind() == std::io::ErrorKind::CrossesDevices {
                format!(
                    "the cache store, {}, is on another volume, and a cache is moved there, \
                     never copied",
                    self.dir
                )
            } else {
                format!("it could not be moved into the cache store ({error})")
            }
        })
    }

    /// Empty the store: moved aside under the lock, deleted once it is
    /// released, so nothing waits on the lock while gigabytes go.
    pub fn empty(&self) -> std::io::Result<()> {
        let parent = self
            .lock
            .parent()
            .map_or_else(|| Utf8PathBuf::from("."), Utf8Path::to_path_buf);
        let prefix = "caches.deleting-";
        {
            let _lock = self.lock()?;
            if std::fs::symlink_metadata(&self.dir).is_ok() {
                std::fs::rename(
                    &self.dir,
                    parent.join(format!("{prefix}{}", std::process::id())),
                )?;
            }
        }
        // This one's, and any a cleanup cut short left.
        for entry in std::fs::read_dir(&parent)?.flatten() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(prefix))
            {
                let _ = crate::evict::delete_tree(
                    &parent.join(entry.file_name().to_string_lossy().as_ref()),
                );
            }
        }
        Ok(())
    }

    /// Move the store's copy of `path` to `to`, which must not exist: the
    /// store then holds no copy of it, since a workspace does. Under the
    /// lock. False when the store has none.
    fn take(&self, path: &Utf8Path, to: &Utf8Path) -> Result<bool, String> {
        let from = self.dir.join(path);
        if !is_cache(&from) {
            return Ok(false);
        }
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("{parent} could not be made ({error})"))?;
        }
        std::fs::rename(&from, to)
            .map_err(|error| format!("it could not be moved out of the cache store ({error})"))?;
        // The directories it sat in go too, up to the store's own, or a
        // later copy of one of them would find a directory in its way.
        let mut parent = from.parent();
        while let Some(dir) = parent.filter(|dir| *dir != self.dir && dir.starts_with(&self.dir)) {
            if std::fs::remove_dir(dir).is_err() {
                break;
            }
            parent = dir.parent();
        }
        Ok(true)
    }
}

/// What happened to one cache.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CacheChange {
    /// Its path in the workspace.
    pub path: Utf8PathBuf,
    #[serde(flatten)]
    pub what: CacheWhat,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum CacheWhat {
    /// Deleted with the workspace, for `why`: another workspace has one,
    /// the store already has one, or the store could not take it.
    Dropped { why: String },
    /// Moved into the project's cache store: it was the last copy.
    Stored,
    /// Put into a new workspace from `from`: cloned from another
    /// workspace's, or moved out of the cache store.
    Seeded {
        from: Utf8PathBuf,
        how: Seeding,
        /// Cargo build units left out of a clone: its last [`RECENT`] of
        /// builds did not use them.
        #[serde(skip_serializing_if = "is_zero")]
        left_out: usize,
    },
    /// Missing, and not put there from `from`, for `why`.
    #[serde(rename = "not seeded")]
    NotSeeded { from: Utf8PathBuf, why: String },
}

/// How a cache came into a workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Seeding {
    /// Cloned copy-on-write from another workspace's.
    Cloned,
    /// Moved out of the project's cache store, which keeps no copy of it.
    Moved,
}

impl std::fmt::Display for CacheChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let path = &self.path;
        match &self.what {
            CacheWhat::Dropped { why } => {
                write!(
                    f,
                    "`{path}` has a CACHEDIR.TAG; dropped as a build cache ({why})"
                )
            }
            CacheWhat::Stored => write!(
                f,
                "`{path}` has a CACHEDIR.TAG; moved to the project's cache store as a build \
                 cache (no other workspace has one)"
            ),
            CacheWhat::Seeded {
                from,
                how: Seeding::Cloned,
                left_out: 0,
            } => write!(f, "build cache `{path}` cloned from {from}"),
            CacheWhat::Seeded {
                from,
                how: Seeding::Cloned,
                left_out,
            } => write!(
                f,
                "build cache `{path}` cloned from {from}, without the {left_out} Cargo build \
                 units its last {} days of builds did not use",
                RECENT.as_secs() / 86_400
            ),
            CacheWhat::Seeded {
                from,
                how: Seeding::Moved,
                ..
            } => write!(f, "build cache `{path}` moved back from {from}"),
            CacheWhat::NotSeeded { from, why } => {
                write!(f, "build cache `{path}` not put here from {from}: {why}")
            }
        }
    }
}

/// Fill the caches `workspace` lacks: each cache path that a workspace of
/// `siblings` or the cache store `store` has, that is missing in
/// `workspace`, that `workspace`'s Git ignores, that `rules` allows, and
/// that is not a venv. The store's copy is moved in, so the store never
/// keeps one a workspace has; otherwise the most recently modified
/// sibling's is cloned beside the workspace and renamed into place. Runs
/// before anything is started in the workspace, so nothing there sees a
/// half-made cache.
pub fn seed(
    workspace: &Utf8Path,
    siblings: &[Utf8PathBuf],
    store: &CacheStore,
    rules: &NotCaches<'_>,
) -> Vec<CacheChange> {
    use rayon::prelude::*;
    // (the sibling, its copy, the path): a sibling's tagged directories,
    // found without Git; whether one holds work is asked only of the copy
    // chosen.
    let found: Vec<(&Utf8PathBuf, Utf8PathBuf, Utf8PathBuf)> = siblings
        .par_iter()
        .filter(|sibling| *sibling != workspace)
        .flat_map(|sibling| {
            near_top(sibling, rules)
                .into_iter()
                .map(|path| (sibling, sibling.join(&path), path))
                .collect::<Vec<_>>()
        })
        .collect();
    let stored: BTreeSet<Utf8PathBuf> = in_store(&store.dir)
        .into_iter()
        .filter(|path| rules.allows(path))
        .collect();
    let wanted = |path: &Utf8Path| std::fs::symlink_metadata(workspace.join(path)).is_err();
    let candidates: BTreeSet<&Utf8Path> = found
        .iter()
        .map(|(_, _, path)| path.as_path())
        .chain(stored.iter().map(Utf8PathBuf::as_path))
        .filter(|path| wanted(path))
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }
    let mut newest: BTreeMap<Utf8PathBuf, (&Utf8PathBuf, Utf8PathBuf, SystemTime)> =
        BTreeMap::new();
    for (sibling, source, path) in &found {
        if !seedable(source) {
            continue;
        }
        let modified = last_modified(source);
        if newest.get(path).is_none_or(|(_, _, seen)| modified > *seen) {
            newest.insert(path.clone(), (sibling, source.clone(), modified));
        }
    }
    let answer = ignored_in(workspace, candidates.clone());
    let mut changes: Vec<CacheChange> = answer
        .failed
        .iter()
        .map(|(path, why)| CacheChange {
            path: path.clone(),
            what: CacheWhat::NotSeeded {
                from: newest
                    .get(path)
                    .map_or_else(|| store.dir.join(path), |(_, from, _)| from.clone()),
                why: format!("Git could not say whether it is ignored here: {why}"),
            },
        })
        .collect();
    for path in candidates
        .into_iter()
        .filter(|path| answer.ignored.contains(*path))
    {
        let target = workspace.join(path);
        if stored.contains(path) {
            let taken = match store.lock() {
                Ok(_lock) if wanted(path) => store.take(path, &target),
                Ok(_) => Ok(false),
                Err(error) => Err(format!(
                    "the cache store's lock could not be taken ({error})"
                )),
            };
            match taken {
                Ok(true) => {
                    changes.push(CacheChange {
                        path: path.to_path_buf(),
                        what: CacheWhat::Seeded {
                            from: store.dir.join(path),
                            how: Seeding::Moved,
                            left_out: 0,
                        },
                    });
                    continue;
                }
                // Another spawn took it first: a sibling's, if any, still
                // may be cloned.
                Ok(false) => {}
                Err(why) => {
                    changes.push(CacheChange {
                        path: path.to_path_buf(),
                        what: CacheWhat::NotSeeded {
                            from: store.dir.join(path),
                            why,
                        },
                    });
                    continue;
                }
            }
        }
        let Some((sibling, from, _)) = newest.get(path) else {
            continue;
        };
        // Not a cache where it is, but someone's directory with a tag: a
        // file in it is tracked, or untracked and not ignored.
        if !wanted(path) || !holding_work(sibling, &[path.to_path_buf()]).is_empty() {
            continue;
        }
        // The clone is made in a directory of newgit's own beside the
        // workspace, marked so cleanup knows newgit made it.
        let staging = workspace.parent().unwrap_or(workspace).join(format!(
            ".{}.seeding",
            workspace.file_name().unwrap_or("workspace")
        ));
        let clone = staging.join("clone");
        let seeded = (|| -> Result<usize, String> {
            if std::fs::symlink_metadata(&staging).is_ok() {
                if !staging.join(SEEDING_MARKER).is_file() {
                    return Err(format!(
                        "{staging} is in the way, and newgit did not make it"
                    ));
                }
                crate::evict::delete_tree(&staging)
                    .map_err(|error| format!("{staging} could not be cleared ({error})"))?;
            }
            std::fs::create_dir(&staging)
                .and_then(|()| std::fs::write(staging.join(SEEDING_MARKER), path.as_str()))
                .map_err(|error| format!("{staging} could not be made ({error})"))?;
            let left_out = clone_cache(from, &clone)?;
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("{parent} could not be made ({error})"))?;
            }
            std::fs::rename(&clone, &target).map_err(|error| {
                format!("the clone could not be moved into place at {target} ({error})")
            })?;
            Ok(left_out)
        })();
        if staging.join(SEEDING_MARKER).is_file() {
            let _ = crate::evict::delete_tree(&staging);
        }
        let what = match seeded {
            Ok(left_out) => CacheWhat::Seeded {
                from: from.clone(),
                how: Seeding::Cloned,
                left_out,
            },
            Err(why) => CacheWhat::NotSeeded {
                from: from.clone(),
                why,
            },
        };
        changes.push(CacheChange {
            path: path.to_path_buf(),
            what,
        });
    }
    changes
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_signed_tag_without_a_repository_marks_a_cache() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(temp.path()).expect("utf8");
        let tag = "Signature: 8a477f597d28d172789f06886806bc55\n# a cache\n";
        for dir in ["a", "b", "c/src/pkg"] {
            std::fs::create_dir_all(root.join(dir)).expect("mkdir");
        }
        std::fs::write(root.join("a").join(TAG), tag).expect("write");
        std::fs::write(root.join("b").join(TAG), "Signature: nope\n").expect("write");
        std::fs::write(root.join("c").join(TAG), tag).expect("write");
        std::fs::create_dir(root.join("c/src/pkg/.git")).expect("mkdir");
        assert!(is_cache(&root.join("a")));
        assert!(!is_cache(&root.join("b")));
        assert!(!is_cache(&root.join("c")), "a clone inside is work");
        assert!(!is_cache(&root.join("d")));
    }
}
