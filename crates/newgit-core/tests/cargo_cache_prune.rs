//! A Cargo target cloned into a new workspace leaves out, whole, the build
//! units its last week of builds did not use, and what it keeps still
//! builds.

use std::process::Command;
use std::time::{Duration, SystemTime};

use camino::{Utf8Path, Utf8PathBuf};
use newgit_core::caches::{self, CacheStore, CacheWhat, NotCaches, RECENT, Seeding};

const CARGO_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
# This file is a cache directory tag created by cargo.\n";

fn temp() -> (tempfile::TempDir, Utf8PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path =
        Utf8PathBuf::from_path_buf(dir.path().canonicalize().expect("canonical")).expect("utf8");
    (dir, path)
}

fn write(path: &Utf8Path, content: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, content).expect("write");
}

fn clones(root: &Utf8Path) -> bool {
    write(&root.join("probe/CACHEDIR.TAG"), CARGO_TAG);
    let ok = caches::clone_cache(&root.join("probe"), &root.join("probe-clone")).is_ok();
    let _ = std::fs::remove_dir_all(root.join("probe-clone"));
    ok
}

fn month_ago() -> SystemTime {
    SystemTime::now() - Duration::from_secs(30 * 24 * 60 * 60)
}

/// Set `path`'s times, and those of everything under it, to `when`.
fn age(path: &Utf8Path, when: SystemTime) {
    let meta = std::fs::symlink_metadata(path).expect("stat");
    if meta.is_symlink() {
        return;
    }
    if meta.is_dir() {
        for entry in path.read_dir_utf8().expect("read dir") {
            age(entry.expect("entry").path(), when);
        }
    }
    let times = std::fs::FileTimes::new()
        .set_accessed(when)
        .set_modified(when);
    std::fs::File::open(path)
        .expect("open")
        .set_times(times)
        .expect("set times");
}

fn names(dir: &Utf8Path) -> Vec<String> {
    let mut names: Vec<String> = dir
        .read_dir_utf8()
        .map(|read| read.flatten().map(|e| e.file_name().to_owned()).collect())
        .unwrap_or_default();
    names.sort();
    names
}

#[test]
fn units_are_kept_or_left_out_whole() {
    let (_guard, root) = temp();
    if !clones(&root) {
        return;
    }
    let target = root.join("target");
    let fresh = "0123456789abcdef";
    let stale = "fedcba9876543210";
    let needed = "1111111111111111";
    let orphan = "00000000ffffffff";
    write(&target.join("CACHEDIR.TAG"), CARGO_TAG);
    write(&target.join(".rustc_info.json"), "{}");
    let debug = target.join("debug");
    for hash in [fresh, stale] {
        write(&debug.join(format!("deps/liba-{hash}.rlib")), "rlib");
        write(&debug.join(format!("deps/a-{hash}.d")), "d");
        write(&debug.join(format!("build/a-{hash}/out/gen.rs")), "gen");
        write(&debug.join(format!("deps/app-{hash}.dSYM/Contents/x")), "x");
    }
    // `a-<fresh>` depends on `c-<needed>`, whose fingerprint is 1; the
    // stale `a` on nothing.
    write(
        &debug.join(format!(".fingerprint/a-{fresh}/lib-a")),
        "aaaaaaaaaaaaaaaa",
    );
    write(
        &debug.join(format!(".fingerprint/a-{fresh}/lib-a.json")),
        r#"{"deps":[[7,"c",false,1]]}"#,
    );
    write(
        &debug.join(format!(".fingerprint/a-{stale}/lib-a")),
        "bbbbbbbbbbbbbbbb",
    );
    write(
        &debug.join(format!(".fingerprint/a-{stale}/lib-a.json")),
        r#"{"deps":[]}"#,
    );
    write(
        &debug.join(format!(".fingerprint/c-{needed}/lib-c")),
        "0100000000000000",
    );
    write(
        &debug.join(format!(".fingerprint/c-{needed}/lib-c.json")),
        r#"{"deps":[]}"#,
    );
    write(&debug.join(format!("deps/libc-{needed}.rlib")), "rlib");
    write(&debug.join(format!("deps/liborphan-{orphan}.rlib")), "rlib");
    for (dir, session) in [("a-1abc2def3ghi4", "s-new"), ("a-9zzz8yyy7xxx6", "s-old")] {
        let dir = debug.join("incremental").join(dir);
        write(&dir.join(session).join("dep-graph.bin"), "g");
        write(&dir.join(format!("{session}.lock")), "");
    }
    write(&debug.join("liba.rlib"), "uplifted");
    write(&debug.join(".cargo-lock"), "");
    write(&target.join("doc/index.html"), "doc");
    // Everything but `a-<fresh>` and one incremental directory was written
    // a month before the target's newest write.
    age(&target, month_ago());
    for path in [
        format!(".fingerprint/a-{fresh}"),
        "incremental/a-1abc2def3ghi4/s-new.lock".to_owned(),
    ] {
        age(&debug.join(path), SystemTime::now());
    }
    let clone = root.join("clone");
    let left_out = caches::clone_cache(&target, &clone).expect("cloned");
    let debug2 = clone.join("debug");

    assert_eq!(
        left_out, 3,
        "the stale unit, the orphan, an incremental dir"
    );
    assert_eq!(
        names(&debug2.join(".fingerprint")),
        [format!("a-{fresh}"), format!("c-{needed}")]
    );
    assert_eq!(names(&debug2.join("build")), [format!("a-{fresh}")]);
    assert_eq!(
        names(&debug2.join("deps")),
        [
            format!("a-{fresh}.d"),
            format!("app-{fresh}.dSYM"),
            format!("liba-{fresh}.rlib"),
            format!("libc-{needed}.rlib"),
        ],
        "a dependency of a unit in use is kept, however old"
    );
    assert_eq!(
        std::fs::read_to_string(debug2.join(format!("build/a-{fresh}/out/gen.rs"))).expect("kept"),
        "gen",
        "a kept unit is kept whole, however old its files"
    );
    assert!(
        debug2
            .join(format!("deps/app-{fresh}.dSYM/Contents/x"))
            .is_file()
    );
    assert_eq!(names(&debug2.join("incremental")), ["a-1abc2def3ghi4"]);
    for kept in ["liba.rlib", ".cargo-lock"] {
        assert!(debug2.join(kept).is_file(), "{kept}");
    }
    for kept in ["CACHEDIR.TAG", ".rustc_info.json", "doc/index.html"] {
        assert!(clone.join(kept).is_file(), "{kept}");
    }
    assert!(caches::is_cache(&clone));
    assert_eq!(
        names(&target.join("debug/.fingerprint")).len(),
        3,
        "source untouched"
    );
}

#[test]
fn a_target_idle_for_a_month_keeps_its_last_week() {
    let (_guard, root) = temp();
    if !clones(&root) {
        return;
    }
    let target = root.join("target");
    write(&target.join("CACHEDIR.TAG"), CARGO_TAG);
    let unit = target.join("debug/.fingerprint/a-0123456789abcdef");
    write(&unit.join("lib-a"), "aaaaaaaaaaaaaaaa");
    write(&unit.join("lib-a.json"), r#"{"deps":[]}"#);
    write(
        &target.join("debug/deps/liba-0123456789abcdef.rlib"),
        "rlib",
    );
    age(&target, month_ago());
    assert_eq!(caches::clone_cache(&target, &root.join("clone")), Ok(0));
    assert!(
        root.join("clone/debug/deps/liba-0123456789abcdef.rlib")
            .is_file()
    );
}

#[test]
fn a_cache_not_from_cargo_or_unreadable_is_cloned_whole() {
    let (_guard, root) = temp();
    if !clones(&root) {
        return;
    }
    let lay_out = |dir: &Utf8Path, tag: &str, json: &str| {
        write(&dir.join("CACHEDIR.TAG"), tag);
        for (hash, when) in [
            ("0123456789abcdef", SystemTime::now()),
            ("fedcba9876543210", month_ago()),
        ] {
            let unit = dir.join(format!("debug/.fingerprint/a-{hash}"));
            write(&unit.join("lib-a"), "aaaaaaaaaaaaaaaa");
            write(&unit.join("lib-a.json"), json);
            age(&unit, when);
        }
    };
    let other = root.join("other");
    lay_out(
        &other,
        "Signature: 8a477f597d28d172789f06886806bc55\n",
        r#"{"deps":[]}"#,
    );
    assert_eq!(
        caches::clone_cache(&other, &root.join("other-clone")),
        Ok(0)
    );
    assert_eq!(names(&root.join("other-clone/debug/.fingerprint")).len(), 2);

    let unreadable = root.join("unreadable");
    lay_out(
        &unreadable,
        CARGO_TAG,
        r#"{"deps": "a format from a later Cargo"}"#,
    );
    assert_eq!(
        caches::clone_cache(&unreadable, &root.join("unreadable-clone")),
        Ok(0)
    );
    assert_eq!(
        names(&root.join("unreadable-clone/debug/.fingerprint")).len(),
        2
    );

    let readable = root.join("readable");
    lay_out(&readable, CARGO_TAG, r#"{"deps":[]}"#);
    assert_eq!(
        caches::clone_cache(&readable, &root.join("readable-clone")),
        Ok(1)
    );
}

fn git_repo(dir: &Utf8Path) {
    std::fs::create_dir_all(dir).expect("mkdir");
    let ok = Command::new("git")
        .args(["init", "-q", dir.as_str()])
        .status()
        .expect("git")
        .success();
    assert!(ok);
    write(&dir.join(".gitignore"), "target/\n");
}

fn package(dir: &Utf8Path, name: &str, deps: &[&str]) {
    let deps: String = deps
        .iter()
        .map(|dep| format!("{dep} = {{ path = \"../{dep}\" }}\n"))
        .collect();
    write(
        &dir.join(name).join("Cargo.toml"),
        &format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\n{deps}"
        ),
    );
}

/// A workspace: `app` uses `dep`, whose build script writes the
/// `OUT_DIR/gen.rs` its lib includes, only when what it would write
/// differs, as code generators do so as not to set off rebuilds; `dep`
/// uses `base`; and `app` uses `old` only when `with_old`.
fn project(dir: &Utf8Path, with_old: bool) {
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\", \"dep\", \"base\", \"old\"]\nresolver = \"2\"\n",
    );
    package(
        dir,
        "app",
        if with_old { &["dep", "old"] } else { &["dep"] },
    );
    write(
        &dir.join("app/src/main.rs"),
        "fn main() { println!(\"{}\", dep::value()); }\n",
    );
    package(dir, "dep", &["base"]);
    write(
        &dir.join("dep/build.rs"),
        "fn main() {\n\
         println!(\"cargo:rerun-if-changed=build.rs\");\n\
         let path = format!(\"{}/gen.rs\", std::env::var(\"OUT_DIR\").unwrap());\n\
         let want = \"pub fn generated() -> u32 { 41 }\";\n\
         if std::fs::read_to_string(&path).ok().as_deref() != Some(want) {\n\
         std::fs::write(&path, want).unwrap();\n\
         }\n\
         }\n",
    );
    write(
        &dir.join("dep/src/lib.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n\
         pub fn value() -> u32 { generated() + base::one() }\n",
    );
    package(dir, "base", &[]);
    write(&dir.join("base/src/lib.rs"), "pub fn one() -> u32 { 1 }\n");
    package(dir, "old", &[]);
    write(&dir.join("old/src/lib.rs"), "pub fn old() {}\n");
}

/// Date the sources of [`project`] two months back, so a target built a
/// month ago is fresh for them.
fn age_sources(dir: &Utf8Path) {
    let two_months_ago = SystemTime::now() - Duration::from_secs(60 * 24 * 60 * 60);
    for path in ["Cargo.toml", "app", "dep", "base", "old"] {
        age(&dir.join(path), two_months_ago);
    }
}

fn try_cargo_build(dir: &Utf8Path) -> std::process::Output {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    Command::new(cargo)
        .args(["build", "--offline", "--quiet"])
        .current_dir(dir)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .output()
        .expect("cargo")
}

fn cargo_build(dir: &Utf8Path) {
    let output = try_cargo_build(dir);
    assert!(
        output.status.success(),
        "cargo build in {dir}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Copy `from` to `to` with its files' times, leaving out every file not
/// written since `since`: pruning by file age.
fn copy_written_since(from: &Utf8Path, to: &Utf8Path, since: SystemTime) {
    std::fs::create_dir_all(to).expect("mkdir");
    for entry in from.read_dir_utf8().expect("read dir") {
        let entry = entry.expect("entry");
        let (path, into) = (entry.path(), to.join(entry.file_name()));
        let meta = std::fs::symlink_metadata(path).expect("stat");
        if meta.is_dir() {
            copy_written_since(path, &into, since);
        } else if meta.is_file() && modified(path) >= since {
            std::fs::copy(path, &into).expect("copy");
            let times = std::fs::FileTimes::new().set_modified(modified(path));
            std::fs::File::options()
                .write(true)
                .open(&into)
                .and_then(|file| file.set_times(times))
                .expect("set times");
        }
    }
}

const DEP_EDITED: &str = "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n\
                          pub fn value() -> u32 { generated() + base::one() + 1 }\n";

/// The one rlib in `dir` whose name starts with `prefix`.
fn the_one(dir: &Utf8Path, prefix: &str) -> Utf8PathBuf {
    let found: Vec<String> = names(dir)
        .into_iter()
        .filter(|name| name.starts_with(prefix) && name.ends_with(".rlib"))
        .collect();
    assert_eq!(found.len(), 1, "{prefix} in {dir}: {found:?}");
    dir.join(&found[0])
}

fn modified(path: &Utf8Path) -> SystemTime {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .expect("mtime")
}

/// Keeping files written in the last week would keep `dep`'s build-script
/// fingerprint, which ran again, and leave out the `out/gen.rs` it did not
/// need to write again: and the next compile of `dep` would fail. Kept by
/// unit, with what the units in use depend on, it builds.
#[test]
fn a_pruned_target_builds_where_one_pruned_by_file_age_would_not() {
    let (_guard, root) = temp();
    if !clones(&root) {
        return;
    }
    let old = root.join("old");
    git_repo(&old);
    project(&old, true);
    cargo_build(&old);
    // A month on, `old` is no longer used and `dep`'s build script runs
    // again, finding its `gen.rs` as it would write it.
    project(&old, false);
    age_sources(&old);
    age(&old.join("target"), month_ago());
    write(
        &old.join("dep/build.rs"),
        &std::fs::read_to_string(old.join("dep/build.rs")).expect("read"),
    );
    cargo_build(&old);

    let debug = old.join("target/debug");
    let since = SystemTime::now() - RECENT;
    let generated: Vec<Utf8PathBuf> = names(&debug.join("build"))
        .into_iter()
        .map(|name| debug.join("build").join(name).join("out/gen.rs"))
        .filter(|path| path.is_file())
        .collect();
    assert_eq!(generated.len(), 1, "{generated:?}");
    let run_unit = generated[0]
        .parent()
        .and_then(Utf8Path::parent)
        .expect("unit");
    let run_fingerprint = debug
        .join(".fingerprint")
        .join(run_unit.file_name().expect("name"));
    assert!(
        modified(&generated[0]) < since,
        "gen.rs was not written again"
    );
    assert!(
        modified(&run_fingerprint.join("run-build-script-build-script-build")) >= since,
        "the build script ran again"
    );
    let base = the_one(&debug.join("deps"), "libbase-");
    assert!(modified(&base) < since, "base was not built again");

    let fresh = root.join("fresh");
    git_repo(&fresh);
    project(&fresh, false);
    age_sources(&fresh);
    let store = CacheStore::new(root.join("store"), root.join("caches.lock"));
    let changes = caches::seed(
        &fresh,
        std::slice::from_ref(&old),
        &store,
        &NotCaches::default(),
    );
    assert_eq!(changes.len(), 1, "{changes:?}");
    let CacheWhat::Seeded {
        how: Seeding::Cloned,
        left_out,
        ..
    } = changes[0].what
    else {
        panic!("{changes:?}");
    };
    assert!(left_out > 0, "`old` is left out: {changes:?}");
    assert!(
        changes[0]
            .to_string()
            .contains("its last 7 days of builds did not use"),
        "{}",
        changes[0]
    );
    let deps = fresh.join("target/debug/deps");
    assert!(
        !names(&deps).iter().any(|name| name.starts_with("libold-")),
        "{:?}",
        names(&deps)
    );
    let base = the_one(&deps, "libbase-");
    let base_built = modified(&base);
    assert!(
        fresh
            .join("target/debug/build")
            .join(run_unit.file_name().expect("name"))
            .join("out/gen.rs")
            .is_file()
    );

    // `dep` compiles again, from the `out/gen.rs` its unit kept, and
    // `base`, a month old but used, is not built again.
    write(&fresh.join("dep/src/lib.rs"), DEP_EDITED);
    cargo_build(&fresh);
    assert_eq!(modified(&base), base_built, "base was reused");
    // And `old`, used again, is built again.
    project(&fresh, true);
    cargo_build(&fresh);

    // The same target pruned by file age does not build.
    let naive = root.join("naive");
    git_repo(&naive);
    project(&naive, false);
    age_sources(&naive);
    copy_written_since(&old.join("target"), &naive.join("target"), since);
    write(&naive.join("dep/src/lib.rs"), DEP_EDITED);
    let broken = try_cargo_build(&naive);
    assert!(!broken.status.success(), "pruned by age, it built");
    assert!(
        String::from_utf8_lossy(&broken.stderr).contains("gen.rs"),
        "{}",
        String::from_utf8_lossy(&broken.stderr)
    );
}
