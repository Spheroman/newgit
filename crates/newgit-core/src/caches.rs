//! Build caches: ignored directories that hold a `CACHEDIR.TAG`
//! (<https://bford.info/cachedir/>), which Cargo writes into `target/` and
//! backup tools already skip. newgit treats one exactly as a path a
//! resource declares `disposable`: `stop --evict` and `remove` drop it, and
//! the tool that wrote it refills it. A new or restored workspace that lacks
//! one a sibling instance has gets a copy-on-write clone of the sibling's
//! newest ([`seed`]), so parallel instances share its disk instead of
//! building it again each.
//!
//! The tag is the tool's own promise that the directory is a cache it
//! checks before it trusts, which is why a clone from another branch is
//! safe here and is not for declared `disposable` output (a `dist/`).

use std::time::SystemTime;

use camino::{Utf8Path, Utf8PathBuf};

use crate::error::Result;

/// The file that marks a cache directory.
pub const TAG: &str = "CACHEDIR.TAG";

/// What a valid tag starts with, byte for byte.
const SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// Where an eviction that keeps caches (`keep_caches = true`) lists the
/// paths it left beside the marker, one per line, workspace-relative.
pub const KEPT_FILE: &str = ".newgit/local/kept-caches";

/// Whether `dir` is a real directory holding a valid `CACHEDIR.TAG`.
pub fn is_cache(dir: &Utf8Path) -> bool {
    use std::io::Read as _;
    if !std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return false;
    }
    let mut head = [0u8; SIGNATURE.len()];
    std::fs::File::open(dir.join(TAG))
        .and_then(|mut file| file.read_exact(&mut head))
        .is_ok_and(|()| head == SIGNATURE)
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
        let Ok(children) = std::fs::read_dir(workspace.join(path)) else {
            continue;
        };
        for child in children.flatten() {
            let Some(name) = child.file_name().to_str().map(ToOwned::to_owned) else {
                continue;
            };
            let relative = path.join(name);
            if is_cache(&workspace.join(&relative)) {
                out.push(relative);
            }
        }
    }
    out.sort();
    out
}

/// The caches in `workspace`: found as [`find`] does in a workspace, or
/// the ones an eviction kept (`kept-caches`) in what it left at the path.
pub fn in_workspace(workspace: &Utf8Path) -> Result<Vec<Utf8PathBuf>> {
    if std::fs::symlink_metadata(workspace.join(".git")).is_err() {
        return Ok(kept(workspace)
            .into_iter()
            .filter(|path| is_cache(&workspace.join(path)))
            .collect());
    }
    let entries = crate::evict::ignored_entries(workspace)?;
    Ok(find(workspace, &entries))
}

/// The paths an eviction with `keep_caches = true` left in `workspace`.
pub fn kept(workspace: &Utf8Path) -> Vec<Utf8PathBuf> {
    std::fs::read_to_string(workspace.join(KEPT_FILE))
        .map(|text| {
            text.lines()
                .filter(|line| !line.is_empty())
                .map(Utf8PathBuf::from)
                .collect()
        })
        .unwrap_or_default()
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
            let Ok(children) = std::fs::read_dir(parent) else {
                continue;
            };
            for child in children.flatten() {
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

/// Clone the tree `source` to `destination` (which must not exist) copy-on-
/// write, or fail: never a full copy, which is the disk this saves. One
/// `clonefile(2)` on macOS (`cp -c` falls back to copying when it cannot
/// clone); `cp -a --reflink=always` elsewhere, which refuses instead.
pub fn clone_tree(source: &Utf8Path, destination: &Utf8Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let device = |path: &Utf8Path| std::fs::metadata(path).map(|meta| meta.dev());
    let into = destination.parent().unwrap_or(Utf8Path::new("."));
    if device(source)? != device(into)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "on another volume, which a clone cannot cross",
        ));
    }
    clone_dir(source, destination)
}

#[cfg(target_os = "macos")]
fn clone_dir(source: &Utf8Path, destination: &Utf8Path) -> std::io::Result<()> {
    reflink_copy::reflink(source, destination)
}

#[cfg(not(target_os = "macos"))]
fn clone_dir(source: &Utf8Path, destination: &Utf8Path) -> std::io::Result<()> {
    let output = std::process::Command::new("cp")
        .args(["-a", "--reflink=always", "--"])
        .arg(source.as_str())
        .arg(destination.as_str())
        .output()?;
    if output.status.success() {
        return Ok(());
    }
    Err(std::io::Error::other(format!(
        "cp --reflink=always: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

/// Rename `from` to `to` only if nothing is at `to`: a build that made the
/// directory meanwhile keeps its own. `renameatx_np(RENAME_EXCL)` on macOS,
/// `renameat2(RENAME_NOREPLACE)` on Linux.
pub fn rename_new(from: &Utf8Path, to: &Utf8Path) -> std::io::Result<()> {
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        from.as_std_path(),
        rustix::fs::CWD,
        to.as_std_path(),
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(std::io::Error::from)
}

/// The name a clone is made under before it is moved into `workspace`:
/// beside the workspace, so on its volume and outside its Git, and with
/// this process's id, so `cleanup` can tell one whose process died.
fn staging_path(workspace: &Utf8Path, index: usize) -> Utf8PathBuf {
    let name = format!(
        ".{}.seeding-{}-{index}",
        workspace.file_name().unwrap_or("workspace"),
        std::process::id()
    );
    workspace
        .parent()
        .map_or_else(|| Utf8PathBuf::from(&name), |parent| parent.join(&name))
}

/// The process that made a clone named `name` under the workspace root
/// ([`staging_path`]), when `name` is one.
pub fn seeding_pid(name: &str) -> Option<i32> {
    let (_, rest) = name.strip_prefix('.')?.rsplit_once(".seeding-")?;
    let (pid, index) = rest.split_once('-')?;
    if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    pid.parse().ok()
}

/// Fill the caches `workspace` lacks from `siblings`, the other workspaces
/// of the project: for each cache path any of them has that is missing in
/// `workspace` and that `workspace`'s Git ignores, clone the copy modified
/// most recently beside the workspace, then move it in only if the path is
/// still free (a build that started meanwhile wins, and the clone is
/// deleted). Whatever runs in the workspace sees the whole cache or none.
/// What happened is returned, a line per cache, for the log; nothing here
/// is an error to the caller.
pub fn seed(workspace: &Utf8Path, siblings: &[Utf8PathBuf]) -> Vec<String> {
    let mut log = Vec::new();
    if std::fs::symlink_metadata(workspace.join(".git")).is_err() {
        return log;
    }
    let mut newest: std::collections::BTreeMap<Utf8PathBuf, (Utf8PathBuf, SystemTime)> =
        std::collections::BTreeMap::new();
    for sibling in siblings {
        if sibling == workspace || !sibling.is_dir() {
            continue;
        }
        let caches = match in_workspace(sibling) {
            Ok(caches) => caches,
            Err(error) => {
                log.push(format!("skipped {sibling}: {error}"));
                continue;
            }
        };
        for path in caches {
            let source = sibling.join(&path);
            let modified = last_modified(&source);
            if newest.get(&path).is_none_or(|(_, seen)| modified > *seen) {
                newest.insert(path, (source, modified));
            }
        }
    }
    for (index, (path, (source, _))) in newest.into_iter().enumerate() {
        let target = workspace.join(&path);
        if std::fs::symlink_metadata(&target).is_ok() {
            continue;
        }
        let tag = path.join(TAG);
        let ignored = std::process::Command::new("git")
            .args([
                "-C",
                workspace.as_str(),
                "check-ignore",
                "-q",
                "--",
                tag.as_str(),
            ])
            .status()
            .is_ok_and(|status| status.success());
        if !ignored {
            log.push(format!(
                "`{path}`: not ignored in this workspace, so not seeded from {source}"
            ));
            continue;
        }
        let staging = staging_path(workspace, index);
        let _ = crate::evict::delete_tree(&staging);
        let started = std::time::Instant::now();
        if let Err(error) = clone_tree(&source, &staging) {
            let _ = crate::evict::delete_tree(&staging);
            log.push(format!(
                "`{path}`: not seeded from {source}: a copy-on-write clone failed ({error}), \
                 and a full copy is never made; its build fills it"
            ));
            continue;
        }
        let moved = (|| {
            // The workspace may have been evicted or removed meanwhile.
            if std::fs::symlink_metadata(workspace.join(".git")).is_err() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "the workspace is gone",
                ));
            }
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            rename_new(&staging, &target)
        })();
        match moved {
            Ok(()) => log.push(format!(
                "`{path}`: cloned from {source} in {:.1}s",
                started.elapsed().as_secs_f64()
            )),
            Err(error) => {
                let _ = crate::evict::delete_tree(&staging);
                log.push(format!(
                    "`{path}`: cloned from {source}, then discarded: {}",
                    if error.kind() == std::io::ErrorKind::AlreadyExists {
                        "a build made it meanwhile".to_owned()
                    } else {
                        error.to_string()
                    }
                ));
            }
        }
    }
    log
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeding_names_carry_their_pid() {
        assert_eq!(seeding_pid(".t3-ab12.seeding-4242-0"), Some(4242));
        assert_eq!(seeding_pid(".a.b.seeding-7-12"), Some(7));
        assert_eq!(seeding_pid(".t3-ab12.restoring"), None);
        assert_eq!(seeding_pid(".t3-ab12.seeding-4242"), None);
        assert_eq!(seeding_pid("t3.seeding-1-0"), None);
    }

    #[test]
    fn only_a_signed_tag_marks_a_cache() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(temp.path()).expect("utf8");
        std::fs::create_dir(root.join("a")).expect("mkdir");
        std::fs::write(
            root.join("a").join(TAG),
            "Signature: 8a477f597d28d172789f06886806bc55\n# a cache\n",
        )
        .expect("write");
        std::fs::create_dir(root.join("b")).expect("mkdir");
        std::fs::write(root.join("b").join(TAG), "Signature: nope\n").expect("write");
        assert!(is_cache(&root.join("a")));
        assert!(!is_cache(&root.join("b")));
        assert!(!is_cache(&root.join("c")));
    }
}
