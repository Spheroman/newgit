//! A Cargo `target/` cloned into a new workspace without the build units
//! its last week of builds did not use, so a project's target does not
//! grow with every branch, feature set, and toolchain that ever built in
//! it.
//!
//! The unit of keeping is Cargo's own: everything a unit wrote carries its
//! 16-hex metadata hash (`.fingerprint/<name>-<hash>/`,
//! `build/<name>-<hash>/`, `deps/lib<name>-<hash>.rlib`, …), and a unit is
//! kept or left out whole. Never file by file: Cargo reads a build script's
//! fingerprint on every build but its `out/` only when the crate compiles,
//! so a filter by file age keeps the fingerprint, drops `out/gen.rs`, and
//! the next compile of that crate fails with "couldn't find file". A unit
//! that is missing whole is one Cargo has never built, and builds again.
//!
//! Which units a build used is read from Cargo's own graph, not from when
//! files were read (APFS records only the first read after a write): a unit
//! Cargo wrote in the week up to the target's newest write is in use, and
//! so is every unit its fingerprint names as a dependency, however long
//! ago that was built. A target nobody has built in for a month keeps its
//! last week, not nothing. Where a fingerprint cannot be read, nothing in
//! that target is left out.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime};

use camino::{Utf8Path, Utf8PathBuf};

/// How far back from a target's newest write a unit counts as built
/// recently.
pub const RECENT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// A profile's subdirectories whose entries are named by unit hash.
const BY_HASH: [&str; 3] = ["build", "deps", "examples"];

/// The units of `target` to leave out of a clone of it, if it is a Cargo
/// target with any; `None` when it should be cloned whole.
pub(super) fn plan(target: &Utf8Path) -> Option<Plan> {
    let tag = std::fs::read_to_string(target.join(super::TAG)).ok()?;
    if !tag.contains("created by cargo") {
        return None;
    }
    let mut plan = Plan::default();
    for dir in profiles(target) {
        let profile = Profile::read(&dir)?;
        plan.left_out += profile.left_out;
        if profile.left_out > 0 {
            plan.profiles.push(profile);
        }
    }
    (plan.left_out > 0).then_some(plan)
}

/// What to leave out of a Cargo target, by profile directory
/// (`target/debug`, `target/<triple>/release`).
#[derive(Debug, Default)]
pub(super) struct Plan {
    profiles: Vec<Profile>,
    /// How many units are left out, `incremental/` directories counted.
    pub left_out: usize,
}

#[derive(Debug)]
struct Profile {
    dir: Utf8PathBuf,
    /// Hashes of the units in use.
    kept: BTreeSet<String>,
    /// `incremental/` directories to leave out, by name.
    stale_incremental: BTreeSet<String>,
    left_out: usize,
}

/// A unit as its `.fingerprint/<name>-<hash>/` tells it.
#[derive(Default)]
struct Unit {
    written: Option<SystemTime>,
    /// Its fingerprint JSON files, read only once it is found to be in use.
    jsons: Vec<Utf8PathBuf>,
}

impl Profile {
    /// `dir`'s units and which are in use; `None` when a fingerprint cannot
    /// be read, so which units are used cannot be told.
    fn read(dir: &Utf8Path) -> Option<Self> {
        let mut units: BTreeMap<String, Unit> = BTreeMap::new();
        // Each fingerprint, as the hash file beside its JSON holds it, and
        // the units that have it.
        let mut by_fingerprint: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (name, path) in entries(&dir.join(".fingerprint")) {
            let Some(hash) = unit_hash(&name) else {
                continue;
            };
            let unit = units.entry(hash.to_owned()).or_default();
            unit.written = newest_write(&path);
            for (file, file_path) in entries(&path) {
                let Some(kind) = file.strip_suffix(".json") else {
                    continue;
                };
                unit.jsons.push(file_path);
                let own = std::fs::read_to_string(path.join(kind)).ok()?;
                by_fingerprint
                    .entry(own.trim().to_owned())
                    .or_default()
                    .push(hash.to_owned());
            }
        }
        let newest = units.values().filter_map(|unit| unit.written).max()?;
        let since = newest.checked_sub(RECENT)?;
        let mut kept = BTreeSet::new();
        let mut next: Vec<&str> = units
            .iter()
            .filter(|(_, unit)| unit.written.is_some_and(|written| written >= since))
            .map(|(hash, _)| hash.as_str())
            .collect();
        while let Some(hash) = next.pop() {
            if !kept.insert(hash.to_owned()) {
                continue;
            }
            for json in units.get(hash).map_or(&[][..], |unit| &unit.jsons) {
                for dep in fingerprint_deps(json)? {
                    next.extend(
                        by_fingerprint
                            .get(&dep)
                            .into_iter()
                            .flatten()
                            .map(String::as_str),
                    );
                }
            }
        }
        // Every unit, by hash. One with no fingerprint is never fresh to
        // Cargo: what is left of a unit whose fingerprint went.
        let mut all: BTreeSet<String> = units.into_keys().collect();
        for sub in BY_HASH {
            for (name, _) in entries(&dir.join(sub)) {
                if let Some(hash) = file_hash(&name) {
                    all.insert(hash.to_owned());
                }
            }
        }
        // Rustc's own state, by crate rather than by unit: partial or
        // missing, it only means more is compiled again.
        let stale_incremental: BTreeSet<String> = entries(&dir.join("incremental"))
            .into_iter()
            .filter(|(_, path)| newest_write(path).is_none_or(|written| written < since))
            .map(|(name, _)| name)
            .collect();
        Some(Self {
            dir: dir.to_path_buf(),
            left_out: all.len() - kept.len() + stale_incremental.len(),
            kept,
            stale_incremental,
        })
    }
}

/// The fingerprints of the units the fingerprint JSON at `path` depends
/// on: its `deps`, each ending in the dependency's fingerprint, which the
/// dependency's hash file holds as the hex of the number's little-endian
/// bytes.
fn fingerprint_deps(path: &Utf8Path) -> Option<Vec<String>> {
    #[derive(serde::Deserialize)]
    struct Fingerprint {
        deps: Vec<Vec<serde_json::Value>>,
    }
    let text = std::fs::read_to_string(path).ok()?;
    let fingerprint: Fingerprint = serde_json::from_str(&text).ok()?;
    fingerprint
        .deps
        .iter()
        .map(|dep| {
            let number = dep.last()?.as_u64()?;
            Some(
                number
                    .to_le_bytes()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect(),
            )
        })
        .collect()
}

impl Plan {
    /// Whether `path`, in a clone's source, is part of a unit to leave out.
    fn leaves_out(&self, path: &Utf8Path) -> bool {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return false;
        };
        let (Some(profile_dir), Some(sub)) = (parent.parent(), parent.file_name()) else {
            return false;
        };
        let Some(profile) = self.profiles.iter().find(|p| p.dir == profile_dir) else {
            return false;
        };
        match sub {
            ".fingerprint" => unit_hash(name).is_some_and(|hash| !profile.kept.contains(hash)),
            "incremental" => profile.stale_incremental.contains(name),
            _ if BY_HASH.contains(&sub) => {
                file_hash(name).is_some_and(|hash| !profile.kept.contains(hash))
            }
            _ => false,
        }
    }

    /// Whether `dir` is one this plan goes into, rather than cloning whole.
    fn goes_into(&self, dir: &Utf8Path) -> bool {
        self.profiles.iter().any(|profile| {
            profile.dir.starts_with(dir)
                || [".fingerprint", "incremental"]
                    .iter()
                    .chain(BY_HASH.iter())
                    .any(|sub| profile.dir.join(sub) == dir)
        })
    }
}

/// Clone `source`, a Cargo target, to `destination`, leaving out what
/// `plan` says: each kept entry of a directory the plan goes into is
/// cloned on its own, and every other entry whole.
pub(super) fn clone_pruned(
    source: &Utf8Path,
    destination: &Utf8Path,
    plan: &Plan,
) -> std::io::Result<()> {
    std::fs::create_dir(destination)?;
    std::fs::set_permissions(destination, std::fs::metadata(source)?.permissions())?;
    let mut whole = Vec::new();
    for entry in source.read_dir_utf8()? {
        let entry = entry?;
        let path = entry.path();
        if plan.leaves_out(path) {
            continue;
        }
        if entry.file_type()?.is_dir() && plan.goes_into(path) {
            clone_pruned(path, &destination.join(entry.file_name()), plan)?;
        } else {
            whole.push(path.to_path_buf());
        }
    }
    clone_each(&whole, destination)
}

/// Clone each of `paths` copy-on-write into `into`, under its own name.
#[cfg(target_os = "macos")]
fn clone_each(paths: &[Utf8PathBuf], into: &Utf8Path) -> std::io::Result<()> {
    for path in paths {
        let name = path.file_name().unwrap_or(path.as_str());
        crate::source::clone_dir(path, &into.join(name))?;
    }
    Ok(())
}

/// Clone each of `paths` copy-on-write into `into`, under its own name:
/// `cp -a --reflink=always`, a few hundred at a time.
#[cfg(not(target_os = "macos"))]
fn clone_each(paths: &[Utf8PathBuf], into: &Utf8Path) -> std::io::Result<()> {
    for chunk in paths.chunks(500) {
        let output = std::process::Command::new("cp")
            .args(["-a", "--reflink=always"])
            .args(chunk.iter().map(|path| path.as_str()))
            .arg(format!("{into}/"))
            .output()?;
        if !output.status.success() {
            return Err(std::io::Error::other(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ));
        }
    }
    Ok(())
}

/// The profile directories of `target`: those holding a `.fingerprint`,
/// one or two levels down (`debug`, `x86_64-unknown-linux-gnu/release`).
fn profiles(target: &Utf8Path) -> Vec<Utf8PathBuf> {
    let mut found = Vec::new();
    for (_, dir) in entries(target) {
        if dir.join(".fingerprint").is_dir() {
            found.push(dir);
            continue;
        }
        for (_, inner) in entries(&dir) {
            if inner.join(".fingerprint").is_dir() {
                found.push(inner);
            }
        }
    }
    found
}

/// The entries of `dir`, by name; none for a missing one. Names that are
/// not UTF-8 are skipped, which only ever keeps them. Symlinks are listed,
/// never followed.
fn entries(dir: &Utf8Path) -> Vec<(String, Utf8PathBuf)> {
    let Ok(read) = dir.read_dir_utf8() else {
        return Vec::new();
    };
    read.flatten()
        .map(|entry| (entry.file_name().to_owned(), entry.path().to_path_buf()))
        .collect()
}

/// When a file directly in `dir` was last written. Files only: a cloned
/// directory's times are those of the clone.
fn newest_write(dir: &Utf8Path) -> Option<SystemTime> {
    entries(dir)
        .into_iter()
        .filter_map(|(_, path)| {
            let meta = std::fs::symlink_metadata(&path).ok()?;
            (!meta.is_dir()).then(|| meta.modified().ok()).flatten()
        })
        .max()
}

/// The hash of a unit's directory name, `<name>-<hash>`.
fn unit_hash(name: &str) -> Option<&str> {
    let (_, hash) = name.rsplit_once('-')?;
    is_hash(hash).then_some(hash)
}

/// The hash a unit wrote into a file's name: the first `-<hash>` that ends
/// the name or is followed by a `.` (`libdep-<hash>.rlib`,
/// `app-<hash>.app.1a2b-cgu.0.rcgu.o`; `build-script-build` has none).
fn file_hash(name: &str) -> Option<&str> {
    name.match_indices('-').find_map(|(at, _)| {
        let hash = name.get(at + 1..at + 17)?;
        let after = &name[at + 17..];
        (is_hash(hash) && (after.is_empty() || after.starts_with('.'))).then_some(hash)
    })
}

fn is_hash(text: &str) -> bool {
    text.len() == 16 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_come_from_cargo_names() {
        assert_eq!(
            unit_hash("newgit-core-0123456789abcdef"),
            Some("0123456789abcdef")
        );
        assert_eq!(unit_hash("serde-0123"), None);
        let hash = Some("0123456789abcdef");
        assert_eq!(file_hash("libserde_json-0123456789abcdef.rlib"), hash);
        assert_eq!(file_hash("app-0123456789abcdef"), hash);
        assert_eq!(file_hash("app-0123456789abcdef.dSYM"), hash);
        assert_eq!(
            file_hash("app-0123456789abcdef.app.4f2a1b9c0d3e5f67-cgu.0.rcgu.o"),
            hash
        );
        assert_eq!(file_hash("dep-0123456789abcdef"), hash, "a build/ dir");
        assert_eq!(file_hash("build-script-build"), None);
        assert_eq!(file_hash("libdep.rlib"), None);
        assert_eq!(file_hash("app-0123456789abcdefg"), None);
    }

    #[test]
    fn a_dependency_is_named_as_its_hash_file_holds_its_fingerprint() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = Utf8Path::from_path(temp.path())
            .expect("utf8")
            .join("test-lib-a.json");
        // A dependency entry from a real Cargo fingerprint, and what the
        // hash file of the unit it names (`.fingerprint/nix-…/lib-nix`)
        // holds.
        std::fs::write(
            &path,
            r#"{"rustc":1,"deps":[[1277609476228370460,"nix",false,12487708909436467431]]}"#,
        )
        .expect("write");
        assert_eq!(
            fingerprint_deps(&path),
            Some(vec!["e7f8702517414dad".to_owned()])
        );
        std::fs::write(&path, r#"{"deps":[[1,"nix",false,"not a number"]]}"#).expect("write");
        assert_eq!(
            fingerprint_deps(&path),
            None,
            "unreadable: nothing left out"
        );
    }
}
