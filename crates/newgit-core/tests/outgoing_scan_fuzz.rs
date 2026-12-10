//! The outgoing walk against random histories (from the review of #499):
//! histories built with plumbing, whose paths are made to look like the
//! walk's own framing (`\x01`, NULs' neighbours, newlines, commit ids), are
//! judged by `scan_outgoing` (`-m`, with the record of passed walks) and
//! `find_outside_git_unpublished` (`-c`), against an oracle that never reads
//! `git log`: the trees are known, since this test made them. Every head the
//! record keeps is checked to have nothing offending behind it. A third of
//! the repos set `log.diffMerges=off`, which the walk must not heed.
//!
//! A few seconds by default; `FUZZ_SEEDS`, `FUZZ_START` and `FUZZ_COMMITS`
//! run more.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::process::{Command, Stdio};

use camino::{Utf8Path, Utf8PathBuf};
use newgit_core::compose;
use newgit_core::tracker::{Storage, TrackerDefinition};
use newgit_core::tracker_repo::HeldSealed;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

fn git_bytes(dir: &Utf8Path, args: &[&str], env: &[(&str, &str)], stdin: Option<&[u8]>) -> Vec<u8> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(dir.as_str())
        .args(["-c", "commit.gpgSign=false"])
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@e")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@e")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().expect("git runs");
    if let Some(stdin) = stdin {
        child
            .stdin
            .take()
            .expect("fuzz")
            .write_all(stdin)
            .expect("fuzz");
    } else {
        drop(child.stdin.take());
    }
    let output = child.wait_with_output().expect("fuzz");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git(dir: &Utf8Path, args: &[&str]) -> String {
    String::from_utf8_lossy(&git_bytes(dir, args, &[], None))
        .trim()
        .to_owned()
}

type Tree = BTreeMap<Vec<u8>, (u32, String)>;

struct Made {
    id: String,
    parents: Vec<usize>,
    tree: Tree,
}

fn definitions() -> Vec<TrackerDefinition> {
    let mut env = TrackerDefinition::new(
        "env",
        "user".to_owned(),
        Storage::Local,
        vec![Utf8PathBuf::from(".env"), Utf8PathBuf::from("secrets")],
    )
    .expect("definition");
    env.git = false;
    vec![TrackerDefinition::root(), env]
}

fn secret(path: &[u8]) -> bool {
    path == b".env" || path.starts_with(b"secrets/")
}

/// Paths of `tree` an `-m` walk lists for a commit with `parents`: those
/// that differ from some parent (or, for a root, all of them).
fn listed_m(tree: &Tree, parents: &[&Tree]) -> BTreeSet<Vec<u8>> {
    let empty = Tree::new();
    let parents: Vec<&Tree> = if parents.is_empty() {
        vec![&empty]
    } else {
        parents.to_vec()
    };
    tree.iter()
        .filter(|(path, entry)| {
            parents
                .iter()
                .any(|parent| parent.get(*path) != Some(entry))
        })
        .map(|(path, _)| path.clone())
        .collect()
}

/// As `-c` lists: those that differ from every parent.
fn listed_c(tree: &Tree, parents: &[&Tree]) -> BTreeSet<Vec<u8>> {
    let empty = Tree::new();
    let parents: Vec<&Tree> = if parents.is_empty() {
        vec![&empty]
    } else {
        parents.to_vec()
    };
    tree.iter()
        .filter(|(path, entry)| {
            parents
                .iter()
                .all(|parent| parent.get(*path) != Some(entry))
        })
        .map(|(path, _)| path.clone())
        .collect()
}

fn ancestors(made: &[Made], tips: &[usize]) -> BTreeSet<usize> {
    let mut seen = BTreeSet::new();
    let mut stack = tips.to_vec();
    while let Some(next) = stack.pop() {
        if seen.insert(next) {
            stack.extend(&made[next].parents);
        }
    }
    seen
}

fn conflicts(tree: &Tree, path: &[u8]) -> bool {
    tree.keys().any(|other| {
        other != path
            && ((other.len() > path.len() && other.starts_with(path) && other[path.len()] == b'/')
                || (path.len() > other.len()
                    && path.starts_with(other)
                    && path[other.len()] == b'/'))
    })
}

fn tricky(rng: &mut Rng, ids: &[String]) -> Vec<u8> {
    let hex = |rng: &mut Rng| -> String {
        if !ids.is_empty() && rng.chance(70) {
            ids[rng.below(ids.len())].clone()
        } else {
            format!("{:040x}", rng.next() as u128 * 0x1_0000_0001)
        }
    };
    let a = hex(rng);
    let b = hex(rng);
    let name: Vec<u8> = match rng.below(26) {
        0 => format!("\u{1}{a}").into_bytes(),
        1 => a.into_bytes(),
        2 => format!("{a} {b}").into_bytes(),
        3 => format!("{a} ").into_bytes(),
        4 => format!("\n{a}").into_bytes(),
        5 => format!("\n{a} {b}").into_bytes(),
        6 => b"\n".to_vec(),
        7 => b"\n\n".to_vec(),
        8 => b" ".to_vec(),
        9 => b"\x01".to_vec(),
        10 => b"a\nb".to_vec(),
        11 => format!("{a}\n").into_bytes(),
        12 => b"\xff\xfe".to_vec(),
        13 => b"\xe2\x80".to_vec(),
        14 => format!("\n\n{a} {b}").into_bytes(),
        15 => format!("{a}{a}").as_bytes()[..64].to_vec(),
        16 => b"--not".to_vec(),
        17 => format!("\n\u{1}{a} {b}").into_bytes(),
        18 => b"\r".to_vec(),
        19 => format!("x\n\n{a} {b}").into_bytes(),
        20 => b"\xc0".to_vec(),
        21 => format!("{a} {b} {a}").into_bytes(),
        22 => format!("\n{a} ").into_bytes(),
        23 => b"\t".to_vec(),
        24 => format!("{a}\n{b}").into_bytes(),
        _ => format!("f{}", rng.below(6)).into_bytes(),
    };
    name
}

fn path(rng: &mut Rng, ids: &[String], secret_percent: u64) -> Vec<u8> {
    let name = tricky(rng, ids);
    if rng.chance(secret_percent) {
        if rng.chance(20) {
            return b".env".to_vec();
        }
        let mut path = b"secrets/".to_vec();
        if rng.chance(30) {
            path.extend(tricky(rng, ids));
            path.push(b'/');
        }
        path.extend(name);
        return path;
    }
    match rng.below(4) {
        0 => name,
        1 => [b"dir/".as_slice(), &name].concat(),
        2 => {
            let mut path = tricky(rng, ids);
            path.push(b'/');
            path.extend(name);
            path
        }
        // Looks like the secret, and is not.
        _ => [b"secrets ".as_slice(), &name].concat(),
    }
}

fn make_commit(repo: &Utf8Path, tree: &Tree, parents: &[&str], n: usize) -> String {
    let index = repo.join(format!(".git/fuzz-index-{n}"));
    let mut input = Vec::new();
    for (path, (mode, object)) in tree {
        input.extend(format!("{mode:o} {object}\t").into_bytes());
        input.extend(path);
        input.push(0);
    }
    let env = [("GIT_INDEX_FILE", index.as_str())];
    git_bytes(
        repo,
        &["update-index", "-z", "--add", "--index-info"],
        &env,
        Some(&input),
    );
    let tree_id = String::from_utf8(git_bytes(repo, &["write-tree"], &env, None))
        .expect("fuzz")
        .trim()
        .to_owned();
    let _ = std::fs::remove_file(&index);
    let mut args = vec![
        "commit-tree".to_owned(),
        tree_id,
        "-m".to_owned(),
        format!("c{n}"),
    ];
    for parent in parents {
        args.extend(["-p".to_owned(), (*parent).to_owned()]);
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    git(repo, &args)
}

fn run_one(seed: u64, commits: usize) -> (usize, usize, usize) {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let dir = std::env::temp_dir().join(format!("newgit-scan-fuzz-{}-{seed}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("fuzz");
    let repo = Utf8PathBuf::from_path_buf(dir.canonicalize().expect("fuzz")).expect("fuzz");
    git(&repo, &["init", "-q", "-b", "main"]);
    // What a developer's index would refuse, a pushed history can hold.
    git(&repo, &["config", "core.protectHFS", "false"]);
    git(&repo, &["config", "core.protectNTFS", "false"]);
    let all = definitions();
    if rng.chance(33) {
        git(&repo, &["config", "log.diffMerges", "off"]);
    }
    let blobs: Vec<String> = (0..5)
        .map(|n| {
            String::from_utf8(git_bytes(
                &repo,
                &["hash-object", "-w", "--stdin"],
                &[],
                Some(format!("blob {n}\n").as_bytes()),
            ))
            .expect("fuzz")
            .trim()
            .to_owned()
        })
        .collect();
    let secret_percent = [0, 2, 6, 15][rng.below(4)];
    let mut made: Vec<Made> = Vec::new();
    let (mut passes, mut refusals, mut narrowed) = (0, 0, 0);
    // One fixed excluded commit per repo, chosen once there is history.
    let mut excluded: Option<usize> = None;
    for n in 0..commits {
        let ids: Vec<String> = made.iter().map(|commit| commit.id.clone()).collect();
        let parents: Vec<usize> = if made.is_empty() || rng.chance(4) {
            Vec::new()
        } else {
            let count = match rng.below(10) {
                0..=5 => 1,
                6..=8 => 2,
                _ => 3,
            };
            let mut chosen = Vec::new();
            for _ in 0..count {
                // Lean to recent commits, so histories grow long.
                let pick = if rng.chance(70) {
                    made.len() - 1 - rng.below(made.len().min(4))
                } else {
                    rng.below(made.len())
                };
                if !chosen.contains(&pick) {
                    chosen.push(pick);
                }
            }
            chosen
        };
        let mut tree: Tree = parents
            .first()
            .map(|parent| made[*parent].tree.clone())
            .unwrap_or_default();
        // A merge takes what its other parents have, where it can.
        for parent in parents.iter().skip(1) {
            for (path, entry) in &made[*parent].tree {
                if !tree.contains_key(path) && !conflicts(&tree, path) && rng.chance(85) {
                    tree.insert(path.clone(), entry.clone());
                }
            }
        }
        let changes = if parents.len() > 1 {
            rng.below(3)
        } else {
            1 + rng.below(4)
        };
        for _ in 0..changes {
            match rng.below(10) {
                0 | 1 if !tree.is_empty() => {
                    let key = tree
                        .keys()
                        .nth(rng.below(tree.len()))
                        .expect("fuzz")
                        .clone();
                    tree.remove(&key);
                }
                2 | 3 if !tree.is_empty() => {
                    let key = tree
                        .keys()
                        .nth(rng.below(tree.len()))
                        .expect("fuzz")
                        .clone();
                    let entry = tree.get_mut(&key).expect("fuzz");
                    if entry.0 == 0o160000 {
                        entry.1 = format!("{:040x}", rng.next());
                    } else if rng.chance(20) {
                        entry.0 = if entry.0 == 0o100644 {
                            0o100755
                        } else {
                            0o100644
                        };
                    } else {
                        entry.1 = blobs[rng.below(blobs.len())].clone();
                    }
                }
                _ => {
                    let path = path(&mut rng, &ids, secret_percent);
                    if path.split(|byte| *byte == b'/').any(|part| {
                        part.is_empty() || part == b"." || part == b".." || part == b".git"
                    }) || conflicts(&tree, &path)
                    {
                        continue;
                    }
                    let entry = if rng.chance(8) {
                        (0o160000, format!("{:040x}", rng.next() | 1))
                    } else if rng.chance(8) {
                        (0o120000, blobs[rng.below(blobs.len())].clone())
                    } else {
                        (0o100644, blobs[rng.below(blobs.len())].clone())
                    };
                    tree.insert(path, entry);
                }
            }
        }
        if tree.is_empty() {
            tree.insert(b"keep".to_vec(), (0o100644, blobs[0].clone()));
        }
        let parent_ids: Vec<&str> = parents.iter().map(|p| made[*p].id.as_str()).collect();
        let id = make_commit(&repo, &tree, &parent_ids, n);
        made.push(Made { id, parents, tree });
        if excluded.is_none() && made.len() == 4 && rng.chance(50) {
            excluded = Some(rng.below(made.len()));
        }
        if !rng.chance(60) {
            continue;
        }

        // A scan of one or two tips, less the fixed excluded commit.
        let mut tips = vec![if rng.chance(60) {
            made.len() - 1
        } else {
            rng.below(made.len())
        }];
        if rng.chance(25) {
            tips.push(rng.below(made.len()));
        }
        let left_out = excluded
            .map(|commit| ancestors(&made, &[commit]))
            .unwrap_or_default();
        let walked: BTreeSet<usize> = ancestors(&made, &tips)
            .difference(&left_out)
            .copied()
            .collect();
        let offending = |listed: fn(&Tree, &[&Tree]) -> BTreeSet<Vec<u8>>| -> BTreeMap<String, BTreeSet<String>> {
            walked
                .iter()
                .filter_map(|commit| {
                    let parents: Vec<&Tree> =
                        made[*commit].parents.iter().map(|p| &made[*p].tree).collect();
                    let paths: BTreeSet<String> = listed(&made[*commit].tree, &parents)
                        .into_iter()
                        .filter(|path| secret(path))
                        .map(|path| String::from_utf8_lossy(&path).into_owned())
                        .collect();
                    (!paths.is_empty()).then(|| (made[*commit].id.clone(), paths))
                })
                .collect()
        };
        let mut rev_list: Vec<&str> = tips.iter().map(|tip| made[*tip].id.as_str()).collect();
        rev_list.push("--not");
        if let Some(excluded) = excluded {
            rev_list.push(made[excluded].id.as_str());
        }

        let expected = offending(listed_m);
        let before = std::fs::read_to_string(repo.join(".git/newgit-scanned")).unwrap_or_default();
        let found =
            compose::scan_outgoing(&repo, &rev_list, &[], &all, &HeldSealed::default(), None)
                .unwrap_or_else(|error| panic!("seed {seed} commit {n}: -m scan errored: {error}"));
        match &found.outside_git {
            None => {
                assert!(
                    expected.is_empty(),
                    "seed {seed} commit {n}: -m scan PASSED, but {expected:?} offend (record before: {before:?})"
                );
                passes += 1;
                if !before.is_empty() {
                    narrowed += 1;
                }
            }
            Some((commit, path, owner)) => {
                assert_eq!(owner, "env");
                assert!(
                    expected
                        .get(commit)
                        .is_some_and(|paths| paths.contains(path)),
                    "seed {seed} commit {n}: -m scan refused {commit} {path:?}, which the oracle does not: {expected:?}"
                );
                refusals += 1;
            }
        }
        // Every recorded head: nothing behind it (less what is left out)
        // offends.
        let record = std::fs::read_to_string(repo.join(".git/newgit-scanned")).unwrap_or_default();
        for line in record.lines() {
            let head = line.split_once(' ').expect("key and head").1;
            let index = made
                .iter()
                .position(|commit| commit.id == head)
                .unwrap_or_else(|| panic!("seed {seed}: recorded head {head} is no commit made"));
            for commit in ancestors(&made, &[index]).difference(&left_out) {
                let parents: Vec<&Tree> = made[*commit]
                    .parents
                    .iter()
                    .map(|p| &made[*p].tree)
                    .collect();
                assert!(
                    !listed_m(&made[*commit].tree, &parents)
                        .iter()
                        .any(|path| secret(path)),
                    "seed {seed} commit {n}: recorded head {head} has offending {} behind it",
                    made[*commit].id
                );
            }
        }

        let expected = offending(listed_c);
        let found = compose::find_outside_git_unpublished(&repo, &rev_list, &all, None)
            .unwrap_or_else(|error| panic!("seed {seed} commit {n}: -c scan errored: {error}"));
        match &found {
            None => assert!(
                expected.is_empty(),
                "seed {seed} commit {n}: -c scan PASSED, but {expected:?} offend"
            ),
            Some((commit, path, _)) => assert!(
                expected
                    .get(commit)
                    .is_some_and(|paths| paths.contains(path)),
                "seed {seed} commit {n}: -c scan refused {commit} {path:?}, which the oracle does not: {expected:?}"
            ),
        }
    }
    let _ = std::fs::remove_dir_all(&repo);
    (passes, refusals, narrowed)
}

#[test]
fn fuzz_the_outgoing_walk_against_known_trees() {
    let seeds: u64 = std::env::var("FUZZ_SEEDS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(8);
    let commits: usize = std::env::var("FUZZ_COMMITS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(16);
    let start: u64 = std::env::var("FUZZ_START")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(1);
    let (mut passes, mut refusals, mut narrowed) = (0, 0, 0);
    for seed in start..start + seeds {
        let (p, r, w) = run_one(seed, commits);
        passes += p;
        refusals += r;
        narrowed += w;
    }
    eprintln!("fuzz: {passes} passes ({narrowed} with a record to narrow by), {refusals} refusals");
    assert!(passes > 0 && refusals > 0 && narrowed > 0);
}
