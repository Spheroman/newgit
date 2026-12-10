//! Build caches: ignored directories that hold a `CACHEDIR.TAG`
//! (<https://bford.info/cachedir/>), which Cargo writes into `target/`.
//! The tag says only "don't back this up": the directory is rebuilt by the
//! tool that wrote it. So newgit drops one as it drops declared
//! `disposable` output, keeping the project's last copy in its cache store,
//! and fills a new workspace's from the freshest copy it can clone.
//!
//! Not every tagged directory may be copied to another path: a Python venv
//! (uv tags `.venv`) has its own absolute path in its scripts, so one with
//! a `pyvenv.cfg` is never seeded. And a tagged directory with a Git
//! repository near its top (`pip install -e git+…` clones into
//! `.venv/src/`) holds work, so it is not a cache at all.

use std::time::SystemTime;

use camino::{Utf8Path, Utf8PathBuf};

/// The file that marks a cache directory.
pub const TAG: &str = "CACHEDIR.TAG";

/// What a valid tag starts with, byte for byte.
const SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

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
    tagged && !holds_git(dir)
}

/// A `.git`, file or directory, in `dir` or its children or grandchildren.
fn holds_git(dir: &Utf8Path) -> bool {
    let mut level = vec![dir.as_std_path().to_path_buf()];
    for depth in 0..3 {
        let mut next = Vec::new();
        for parent in &level {
            if std::fs::symlink_metadata(parent.join(".git")).is_ok() {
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

/// Whether a cache may be cloned to another path: not a Python venv.
pub(crate) fn seedable(dir: &Utf8Path) -> bool {
    std::fs::symlink_metadata(dir.join("pyvenv.cfg")).is_err()
}

/// The caches among `entries`, the ignored entries of `workspace` as
/// [`crate::evict::ignored_entries`] lists them: each ignored directory that
/// is one, and otherwise each of its direct subdirectories that is one
/// (`.next/cache` in an ignored `.next`). Nothing is walked deeper.
pub fn find(workspace: &Utf8Path, entries: &[(Utf8PathBuf, bool)]) -> Vec<Utf8PathBuf> {
    let mut out = Vec::new();
    for (path, dir) in entries {
        if !dir {
            continue;
        }
        if is_cache(&workspace.join(path)) {
            out.push(path.clone());
            continue;
        }
        for child in std::fs::read_dir(workspace.join(path))
            .into_iter()
            .flatten()
            .flatten()
        {
            if let Some(name) = child.file_name().to_str() {
                let relative = path.join(name);
                if is_cache(&workspace.join(&relative)) {
                    out.push(relative);
                }
            }
        }
    }
    out.sort();
    out
}

/// The caches in the project's cache store `store`, by their workspace
/// path: walked only as deep as it takes to reach one.
pub fn in_store(store: &Utf8Path) -> Vec<Utf8PathBuf> {
    let mut out = Vec::new();
    let mut pending = vec![Utf8PathBuf::new()];
    while let Some(relative) = pending.pop() {
        for child in std::fs::read_dir(store.join(&relative))
            .into_iter()
            .flatten()
            .flatten()
        {
            let Some(name) = child.file_name().to_str().map(ToOwned::to_owned) else {
                continue;
            };
            let path = relative.join(&name);
            if is_cache(&store.join(&path)) {
                out.push(path);
            } else if child.file_type().is_ok_and(|kind| kind.is_dir())
                && path.components().count() < 4
            {
                pending.push(path);
            }
        }
    }
    out.sort();
    out
}

/// The caches among the directories in `root`'s top two levels (`target`,
/// `web/.next`), by path in `root`: their names listed and each checked for
/// a tag, which costs a directory read per top-level directory and no Git.
/// Nothing under `skip` (trees resources build) or `.git` is looked at.
fn near_top(root: &Utf8Path, skip: &[Utf8PathBuf]) -> Vec<Utf8PathBuf> {
    let dirs = |relative: &Utf8Path| -> Vec<Utf8PathBuf> {
        std::fs::read_dir(root.join(relative))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|child| child.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter_map(|child| child.file_name().to_str().map(|name| relative.join(name)))
            .filter(|path| path != ".git" && !skip.iter().any(|tree| path.starts_with(tree)))
            .collect()
    };
    let mut out = Vec::new();
    for top in dirs(Utf8Path::new("")) {
        if is_cache(&root.join(&top)) {
            out.push(top);
            continue;
        }
        out.extend(
            dirs(&top)
                .into_iter()
                .filter(|path| is_cache(&root.join(path))),
        );
    }
    out
}

/// Which of `paths` `workspace`'s Git ignores, asked once: a cache is seeded
/// only where it is ignored, never where `git add -A` would take it.
fn ignored_in(
    workspace: &Utf8Path,
    paths: std::collections::BTreeSet<&Utf8Path>,
) -> std::collections::BTreeSet<Utf8PathBuf> {
    use std::io::Write as _;
    if paths.is_empty() {
        return Default::default();
    }
    let child = std::process::Command::new("git")
        .args(["-C", workspace.as_str(), "check-ignore", "-z", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return Default::default();
    };
    // A path is asked as its tag file, so a rule like `target/` (a
    // directory) matches before the directory exists.
    let input: Vec<u8> = paths
        .iter()
        .flat_map(|path| format!("{}\0", path.join(TAG)).into_bytes())
        .collect();
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&input);
    }
    let Ok(output) = child.wait_with_output() else {
        return Default::default();
    };
    String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter_map(|line| line.strip_suffix(&format!("/{TAG}")))
        .map(Utf8PathBuf::from)
        .collect()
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
/// copy-on-write, or fail: never a full copy, which is the disk this
/// saves. One `clonefile(2)` on macOS (`cp -c` would fall back to
/// copying); elsewhere `cp --reflink=always` on the tag alone first, so a
/// filesystem that cannot clone is found without walking the tree.
pub fn clone_tree(source: &Utf8Path, destination: &Utf8Path) -> std::io::Result<()> {
    let into = destination.parent().unwrap_or(Utf8Path::new("."));
    if !crate::source::same_device(source, into).map_err(std::io::Error::other)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "on another volume, which a clone cannot cross",
        ));
    }
    if cfg!(target_os = "macos") {
        return crate::source::clone_dir(source, destination);
    }
    let probe = Utf8PathBuf::from(format!("{destination}.probe"));
    let probed = crate::installs::cp_reflink(&source.join(TAG), &probe, false);
    let _ = std::fs::remove_file(&probe);
    probed.map_err(std::io::Error::other)?;
    crate::installs::cp_reflink(source, destination, true).map_err(std::io::Error::other)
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
    /// Deleted with the workspace: another workspace holds this path's.
    Dropped,
    /// Moved into the project's cache store: it was the last copy.
    Stored,
    /// Cloned into a new workspace from `from`.
    Seeded { from: Utf8PathBuf },
    /// Missing, and not cloned from `from`, for `why`.
    #[serde(rename = "not seeded")]
    NotSeeded { from: Utf8PathBuf, why: String },
}

impl std::fmt::Display for CacheChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let path = &self.path;
        match &self.what {
            CacheWhat::Dropped => write!(f, "build cache `{path}` dropped (its build refills it)"),
            CacheWhat::Stored => write!(
                f,
                "build cache `{path}` moved to the project's cache store (no other workspace \
                 has it)"
            ),
            CacheWhat::Seeded { from } => write!(f, "build cache `{path}` cloned from {from}"),
            CacheWhat::NotSeeded { from, why } => {
                write!(f, "build cache `{path}` not cloned from {from}: {why}")
            }
        }
    }
}

/// Fill the caches `workspace` lacks: for each cache path a workspace of
/// `siblings` or the cache store `store` has, that is missing in
/// `workspace` and that `workspace`'s Git ignores, and that is not a venv,
/// clone the most recently modified copy beside the workspace and rename
/// it into place. Runs before anything is started in the workspace, so
/// nothing there sees a half-made cache. Nothing goes under `skip`, the
/// trees resources build (a `.vitest-cache` in `node_modules`), which
/// their own install fills.
pub fn seed(
    workspace: &Utf8Path,
    siblings: &[Utf8PathBuf],
    store: &Utf8Path,
    skip: &[Utf8PathBuf],
) -> Vec<CacheChange> {
    use rayon::prelude::*;
    let found: Vec<(Utf8PathBuf, Utf8PathBuf)> = siblings
        .par_iter()
        .filter(|sibling| *sibling != workspace)
        .flat_map(|sibling| {
            near_top(sibling, skip)
                .into_iter()
                .map(|path| (sibling.join(&path), path))
                .collect::<Vec<_>>()
        })
        .chain(
            in_store(store)
                .into_par_iter()
                .map(|path| (store.join(&path), path)),
        )
        .collect();
    let ignored = ignored_in(
        workspace,
        found.iter().map(|(_, path)| path.as_path()).collect(),
    );
    let mut newest: std::collections::BTreeMap<Utf8PathBuf, (Utf8PathBuf, SystemTime)> =
        std::collections::BTreeMap::new();
    for (source, path) in found {
        if !ignored.contains(&path)
            || !seedable(&source)
            || skip.iter().any(|tree| path.starts_with(tree))
        {
            continue;
        }
        let modified = last_modified(&source);
        if newest.get(&path).is_none_or(|(_, seen)| modified > *seen) {
            newest.insert(path, (source, modified));
        }
    }
    let mut changes = Vec::new();
    for (path, (from, _)) in newest {
        let target = workspace.join(&path);
        if std::fs::symlink_metadata(&target).is_ok() {
            continue;
        }
        let staging = workspace.parent().unwrap_or(workspace).join(format!(
            ".{}.seeding",
            workspace.file_name().unwrap_or("workspace")
        ));
        let _ = crate::evict::delete_tree(&staging);
        let cloned = clone_tree(&from, &staging).and_then(|()| {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(&staging, &target)
        });
        let what = match cloned {
            Ok(()) => CacheWhat::Seeded { from },
            Err(error) => {
                let _ = crate::evict::delete_tree(&staging);
                CacheWhat::NotSeeded {
                    from,
                    why: format!("no copy-on-write clone here ({error}), and never a full copy"),
                }
            }
        };
        changes.push(CacheChange { path, what });
    }
    changes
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
