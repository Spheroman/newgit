//! Keeping derived state out of backups (#471).
//!
//! A workspace is a clone plus an installed tree that `spawn` rebuilds in
//! seconds, and the install store holds nothing that a rebuild can't
//! reproduce. On disk a clone costs almost nothing, but a backup copies
//! every byte. So on macOS the directories newgit owns as derived state are
//! marked excluded from Time Machine, the way cargo marks `target/`.
//!
//! The mark is the extended attribute that `tmutil addexclusion` (without
//! `-p`) writes. Excluding a directory excludes everything under it, and the
//! mark moves with the directory. So the default workspace root, which is
//! newgit's own, is marked once for every workspace under it. A configured
//! `[workspace] root` might hold the user's own work and is never marked;
//! each workspace and source template newgit creates under it is instead.
//! Setting it directly costs one syscall where `tmutil` would cost a
//! process.
//!
//! What a workspace holds that hasn't been captured yet is not in a backup
//! either; checkpoints live in the store under the project root, which is.

use camino::Utf8Path;

/// The attribute `tmutil addexclusion` sets, and Time Machine reads.
#[cfg(target_os = "macos")]
const EXCLUDE_ATTRIBUTE: &str = "com.apple.metadata:com_apple_backup_excludeItem";

/// Its value, byte for byte as `tmutil` writes it: a binary property list
/// holding the string `com.apple.backupd`.
#[cfg(target_os = "macos")]
const EXCLUDE_VALUE: &[u8] = b"bplist00_\x10\x11com.apple.backupd\x08\
\x00\x00\x00\x00\x00\x00\x01\x01\
\x00\x00\x00\x00\x00\x00\x00\x01\
\x00\x00\x00\x00\x00\x00\x00\x00\
\x00\x00\x00\x00\x00\x00\x00\x1c";

/// Mark `dir` excluded from Time Machine, if it exists and isn't marked
/// already. Best effort: a backup that includes a workspace wastes space,
/// it isn't wrong, so no failure here is worth failing a command over.
///
/// An existing mark is left as it is, so an exclusion someone set by hand
/// (with `-p`, or any other value) is never rewritten.
#[cfg(target_os = "macos")]
pub fn exclude_from_backup(dir: &Utf8Path) {
    use rustix::fs::{XattrFlags, setxattr};
    // `CREATE` fails with `EEXIST` when the mark is already there: that's
    // the common case after the first spawn, and it is one syscall.
    let _ = setxattr(
        dir.as_str(),
        EXCLUDE_ATTRIBUTE,
        EXCLUDE_VALUE,
        XattrFlags::CREATE,
    );
}

/// Nothing to do: Time Machine is macOS only.
#[cfg(not(target_os = "macos"))]
pub fn exclude_from_backup(_dir: &Utf8Path) {}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use camino::Utf8PathBuf;

    fn mark(dir: &Utf8Path) -> Option<Vec<u8>> {
        let mut buffer = vec![0_u8; 256];
        let len = rustix::fs::getxattr(dir.as_str(), EXCLUDE_ATTRIBUTE, &mut buffer[..]).ok()?;
        buffer.truncate(len);
        Some(buffer)
    }

    #[test]
    fn marks_a_directory_as_tmutil_would() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = Utf8PathBuf::from_path_buf(temp.path().join("workspaces")).expect("utf8");
        std::fs::create_dir(&dir).expect("mkdir");

        exclude_from_backup(&dir);

        assert_eq!(mark(&dir).as_deref(), Some(EXCLUDE_VALUE));
    }

    #[test]
    fn writes_the_same_mark_as_tmutil() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = Utf8PathBuf::from_path_buf(temp.path().to_path_buf()).expect("utf8");
        let added = std::process::Command::new("tmutil")
            .args(["addexclusion", dir.as_str()])
            .output();
        // A runner without Time Machine's tool has nothing to compare to.
        if !added.is_ok_and(|output| output.status.success()) {
            return;
        }

        assert_eq!(mark(&dir).as_deref(), Some(EXCLUDE_VALUE));
    }

    #[test]
    fn leaves_an_existing_mark_alone() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = Utf8PathBuf::from_path_buf(temp.path().to_path_buf()).expect("utf8");
        rustix::fs::setxattr(
            dir.as_str(),
            EXCLUDE_ATTRIBUTE,
            b"set by hand",
            rustix::fs::XattrFlags::empty(),
        )
        .expect("setxattr");

        exclude_from_backup(&dir);

        assert_eq!(mark(&dir).as_deref(), Some(&b"set by hand"[..]));
    }

    #[test]
    fn a_missing_directory_is_not_an_error() {
        let temp = tempfile::tempdir().expect("tempdir");
        let missing = Utf8PathBuf::from_path_buf(temp.path().join("gone")).expect("utf8");

        exclude_from_backup(&missing);

        assert!(!missing.exists());
    }
}
