use std::collections::{BTreeMap, BTreeSet};

use camino::{Utf8Path, Utf8PathBuf};

use crate::config::SourceSubstrate;
use crate::error::{NewgitError, Result};

/// Shell-out driver for the source tracker. Everything goes through Git's
/// public interface — never into `.git` directly — so it works identically
/// against a clone or, later, a projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSource {
    root: Utf8PathBuf,
}

impl GitSource {
    pub fn open(root: &Utf8Path, substrate: SourceSubstrate) -> Result<Self> {
        if root.join(".git").exists() {
            return Ok(Self {
                root: root.to_path_buf(),
            });
        }
        match substrate {
            SourceSubstrate::Jj => Err(NewgitError::Unsupported(format!(
                "{root} is a jj repository without a colocated .git; v1 drives source through \
                 Git — recreate it with `jj git init --colocate`"
            ))),
            SourceSubstrate::Git => Err(NewgitError::NotAGitRepo(root.to_path_buf())),
        }
    }

    pub fn root(&self) -> &Utf8Path {
        &self.root
    }

    /// Whether the store repo's gitignore rules cover `path` (which need not
    /// exist yet) — used to enforce the tracker-path invariant.
    pub fn is_ignored(&self, path: &str) -> Result<bool> {
        let args = ["-C", self.root.as_str(), "check-ignore", "-q", "--", path];
        let output = crate::git::command()
            .args(args)
            .output()
            .map_err(|source| spawn_error(&args, &source))?;
        Ok(output.status.success())
    }

    /// Which of `paths` the store repo ignores: one `git check-ignore` for
    /// all of them, rather than one each.
    pub fn ignored_among<'p>(&self, paths: &[&'p str]) -> Result<BTreeSet<&'p str>> {
        if paths.is_empty() {
            return Ok(BTreeSet::new());
        }
        // `-z` is only accepted with `--stdin`: the paths go in NUL-separated
        // and come back the same way, each as it was given.
        use std::io::Write as _;
        let args = ["-C", self.root.as_str(), "check-ignore", "-z", "--stdin"];
        let mut child = crate::git::command()
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|source| spawn_error(&args, &source))?;
        let input: Vec<u8> = paths
            .iter()
            .flat_map(|path| path.bytes().chain([0]))
            .collect();
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(&input)
            .map_err(|source| spawn_error(&args, &source))?;
        let output = child
            .wait_with_output()
            .map_err(|source| spawn_error(&args, &source))?;
        // 1 is "none of them": only 0 and 1 are answers.
        if !matches!(output.status.code(), Some(0 | 1)) {
            return Err(NewgitError::SourceCommand {
                command: format!("git {}", args.join(" ")),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        let listed = String::from_utf8_lossy(&output.stdout);
        let listed: BTreeSet<&str> = listed.split('\0').collect();
        Ok(paths
            .iter()
            .copied()
            .filter(|path| listed.contains(path))
            .collect())
    }

    /// Which of `paths` the store repo tracks, itself or anything under it —
    /// a tracker path that is also in Git history is dual-tracked,
    /// deliberately or not. One `git ls-files` for all of them.
    pub fn tracked_among<'p>(&self, paths: &[&'p str]) -> Result<BTreeSet<&'p str>> {
        if paths.is_empty() {
            return Ok(BTreeSet::new());
        }
        let mut args = vec!["ls-files", "-z", "--"];
        args.extend_from_slice(paths);
        let listed = self.git(&args)?;
        let files: Vec<&str> = listed.split('\0').filter(|file| !file.is_empty()).collect();
        Ok(paths
            .iter()
            .copied()
            .filter(|path| {
                let path = path.trim_end_matches('/');
                files.iter().any(|file| {
                    file.strip_prefix(path)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
                })
            })
            .collect())
    }

    pub fn branch_exists(&self, name: &str) -> Result<bool> {
        let args = [
            "-C",
            self.root.as_str(),
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{name}"),
        ];
        let output = crate::git::command()
            .args(args)
            .output()
            .map_err(|source| spawn_error(&args, &source))?;
        Ok(output.status.success())
    }

    pub fn create_branch(&self, name: &str, base: &str) -> Result<()> {
        self.git(&["branch", "--", name, base]).map(|_| ())
    }

    /// The branch name `revision` names, when it names one at all: the
    /// literal name if `revision` already is an existing local branch, or
    /// whatever `HEAD` currently points at when `revision` is `"HEAD"`.
    /// `None` for a bare SHA, a tag, or a detached `HEAD` — those name a
    /// fixed point, not a moving line `status` could later compare a base
    /// against.
    pub fn resolve_branch_name(&self, revision: &str) -> Result<Option<String>> {
        if revision == "HEAD" {
            let args = [
                "-C",
                self.root.as_str(),
                "symbolic-ref",
                "--short",
                "-q",
                "HEAD",
            ];
            let output = crate::git::command()
                .args(args)
                .output()
                .map_err(|source| spawn_error(&args, &source))?;
            return Ok(output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned()));
        }
        if self.branch_exists(revision)? {
            return Ok(Some(revision.to_owned()));
        }
        Ok(None)
    }

    /// How many commits `range`'s right side has that its left side lacks —
    /// `status`'s "base has moved N commits" count. Computed fresh on every
    /// call against the store repo's own refs; it is never cached, so the
    /// number is exactly as current as the store's last fetch of upstream
    /// and never silently stale.
    pub fn commit_count(&self, range: &str) -> Result<u32> {
        let count = self.git(&["rev-list", "--count", range])?;
        count.parse().map_err(|_| {
            NewgitError::Unsupported(format!(
                "unexpected output from `git rev-list --count {range}`: {count}"
            ))
        })
    }

    pub fn rev_parse(&self, revision: &str) -> Result<String> {
        self.git(&["rev-parse", "--verify", &format!("{revision}^{{commit}}")])
            .map_err(|error| {
                if revision == "HEAD" {
                    NewgitError::Unsupported(
                        "the store repository has no commits yet; make an initial commit before \
                         spawning"
                            .to_owned(),
                    )
                } else {
                    error
                }
            })
    }

    /// Materialize `branch` as a full standalone clone at `destination`.
    /// A local-path clone hardlinks objects; never `--shared`/`--reference`.
    ///
    /// With `sparse`, the patterns are set before anything is checked out,
    /// so what they leave out is never written.
    pub fn clone_to(&self, branch: &str, destination: &Utf8Path, sparse: &[String]) -> Result<()> {
        if sparse.is_empty() {
            return run_git(&[
                "clone",
                "--quiet",
                "--branch",
                branch,
                "--",
                self.root.as_str(),
                destination.as_str(),
            ])
            .map(|_| ());
        }
        run_git(&[
            "clone",
            "--quiet",
            "--no-checkout",
            "--branch",
            branch,
            "--",
            self.root.as_str(),
            destination.as_str(),
        ])?;
        // `--force`: without it a file that cannot be written is an error on
        // stderr and exit 0, and the workspace would silently lack it.
        let checked_out = set_sparse(destination, sparse).and_then(|()| {
            run_git(&[
                "-C",
                destination.as_str(),
                "checkout",
                "--quiet",
                "--force",
                branch,
            ])
        });
        if checked_out.is_err() {
            let _ = std::fs::remove_dir_all(destination);
        }
        checked_out.map(|_| ())
    }

    /// Materialize `branch` at `destination` by cloning `template`, a
    /// checkout of the store kept for this, with one `clonefile(2)`.
    ///
    /// `clone_to` spends ~2.3s of its ~2.5s on T3 Code (28.6k files)
    /// checking files out. Cloning a checkout that already exists takes
    /// 0.25s; the rest is keeping Git from re-hashing every file on the
    /// first `git status`, which it otherwise would because a clone has new
    /// inodes and ctimes. So the workspace gets `core.checkStat=minimal` and
    /// `core.trustctime=false`: Git then compares a file's size and
    /// whole-second mtime only, both of which a clone keeps. That misses an
    /// edit only when it keeps the size and the mtime's second as well. An
    /// edit made now has a later mtime than anything Git recorded, and Git
    /// re-hashes entries written in the same second as its index. A copy
    /// that keeps its source's mtime (`cp -p`, `rsync -a`) carries that
    /// file's own second, not the one recorded here. What is left is setting
    /// the mtime to the recorded second on purpose (`touch -r`), which the
    /// default settings would catch through the ctime. Checkpoints are not
    /// affected either way: they build their tree in an index of their own,
    /// with no stat data to trust, and hash every file (#235).
    ///
    /// The template sits beside the workspaces, so it is on their volume,
    /// and outside the project, where tools that crawl it would find a
    /// second copy of the source. It has no local branches: each workspace
    /// gets only its own, with the upstream `clone --branch` would have
    /// set. One lock covers bringing it to `rev` and cloning it, so two
    /// spawns never clone it mid-checkout.
    ///
    /// An error leaves nothing at `destination` and the caller falls back
    /// to `clone_to`. A template a Git command failed on is deleted and
    /// rebuilt by the next spawn.
    ///
    /// `sparse` is what `template` is checked out with, which the workspace
    /// inherits (see [`crate::materializer::template_for`]).
    ///
    /// `carry` is store refs whose history the workspace will want next to
    /// its own, such as an export target's branch. The template fetches
    /// them, which costs only what is new since the last spawn, so their
    /// objects reach the workspace in the same `clonefile` as the rest.
    /// The refs themselves are deleted from the workspace: they are the
    /// template's, and whoever wants that history names it there. Fetched
    /// into the workspace instead, t3code's exported history was 236,000
    /// objects packed again for each spawn, 17s of a 21s spawn and 400 MB
    /// of a workspace `.git` no clone shared.
    pub fn clone_via_template(
        &self,
        template: &Utf8Path,
        branch: &str,
        rev: &str,
        destination: &Utf8Path,
        sparse: &[String],
        carry: &[String],
    ) -> Result<()> {
        if let (Some(from), Some(to)) = (template.parent(), destination.parent())
            && !same_device(from, to)?
        {
            return Err(NewgitError::Unsupported(format!(
                "{template} and {destination} are on different volumes, which clonefile cannot \
                 cross"
            )));
        }
        let lock_path = crate::materializer::template_lock(self.root(), template);
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| NewgitError::io(parent, source))?;
        }
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(|source| NewgitError::io(&lock_path, source))?;
        lock.lock()
            .map_err(|source| NewgitError::io(&lock_path, source))?;
        crate::git::reads::lock_taken();

        if let Err(error) = self.prepare_template(template, rev, sparse, carry) {
            let _ = std::fs::remove_dir_all(template);
            return Err(error);
        }
        if let Err(source) = clone_dir(template, destination) {
            let _ = std::fs::remove_dir_all(destination);
            return Err(NewgitError::io(destination, source));
        }
        drop(lock);

        let configured = (|| {
            let git = |args: &[&str]| {
                let mut full = vec!["-C", destination.as_str()];
                full.extend_from_slice(args);
                run_git(&full).map(|_| ())
            };
            // The template's reflog is its own string of checkouts, not
            // this branch's history, and its FETCH_HEAD and ORIG_HEAD are
            // from its own fetches and checkouts.
            let logs = destination.join(".git/logs");
            if logs.exists() {
                std::fs::remove_dir_all(&logs).map_err(|source| NewgitError::io(&logs, source))?;
            }
            for name in ["FETCH_HEAD", "ORIG_HEAD"] {
                let path = destination.join(".git").join(name);
                if path.exists() {
                    std::fs::remove_file(&path).map_err(|source| NewgitError::io(&path, source))?;
                }
            }
            // The carried refs: their objects stay, for the workspace's
            // own fetch of them to find.
            let carried = run_git(&[
                "-C",
                destination.as_str(),
                "for-each-ref",
                "--format=delete %(refname)",
                TEMPLATE_CARRY_NAMESPACE,
            ])?;
            if !carried.trim().is_empty() {
                let mut input = carried.trim().to_owned();
                input.push('\n');
                run_git_stdin(
                    &["-C", destination.as_str(), "update-ref", "--stdin"],
                    input.as_bytes(),
                )?;
            }
            let head = format!("refs/heads/{branch}");
            let message = format!("clone: from {}", self.root);
            git(&["update-ref", "-m", &message, &head, rev])?;
            git(&["symbolic-ref", "-m", &message, "HEAD", &head])?;
            git(&["config", &format!("branch.{branch}.remote"), "origin"])?;
            git(&["config", &format!("branch.{branch}.merge"), &head])?;
            git(&["config", "core.checkStat", "minimal"])?;
            git(&["config", "core.trustctime", "false"])
        })();
        if configured.is_err() {
            let _ = std::fs::remove_dir_all(destination);
        }
        configured
    }

    /// Bring the template to `rev`, cloning it from the store first if it
    /// does not exist yet.
    fn prepare_template(
        &self,
        template: &Utf8Path,
        rev: &str,
        sparse: &[String],
        carry: &[String],
    ) -> Result<()> {
        let git = |args: &[&str]| {
            let mut full = vec!["-C", template.as_str()];
            full.extend_from_slice(args);
            run_git(&full)
        };
        let fresh = !template.join(".git").is_dir();
        if !fresh {
            // A refspec fetch, so the remote-tracking refs a workspace
            // inherits match what a fresh clone would have.
            git(&["fetch", "--quiet", "--prune", "--tags", "origin"])?;
        } else {
            if template.exists() {
                std::fs::remove_dir_all(template)
                    .map_err(|source| NewgitError::io(template, source))?;
            }
            run_git(&[
                "clone",
                "--quiet",
                "--no-checkout",
                "--",
                self.root.as_str(),
                template.as_str(),
            ])?;
            set_sparse(template, sparse)?;
        }
        if !carry.is_empty() {
            let mut args = vec![
                "fetch".to_owned(),
                "--quiet".to_owned(),
                "--no-tags".to_owned(),
                "--no-write-fetch-head".to_owned(),
                "origin".to_owned(),
            ];
            args.extend(
                carry
                    .iter()
                    .map(|name| format!("+{name}:{TEMPLATE_CARRY_NAMESPACE}/{name}")),
            );
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            git(&args)?;
        }
        git(&["checkout", "--quiet", "--force", "--detach", rev])?;
        if fresh {
            settle_index(template)?;
        }
        let heads = git(&["for-each-ref", "--format=%(refname)", "refs/heads"])?;
        for head in heads.lines().map(str::trim).filter(|head| !head.is_empty()) {
            git(&["update-ref", "-d", head])?;
            if let Some(name) = head.strip_prefix("refs/heads/") {
                // Absent when the branch never had an upstream.
                let _ = git(&["config", "--remove-section", &format!("branch.{name}")]);
            }
        }
        Ok(())
    }

    /// Fetch a ref from another repository (typically a workspace clone)
    /// into the store. Fetch, never push: the store pulls commits in when a
    /// checkpoint blesses them, and workspaces stay passive. (A workspace's
    /// own `git push` never lands here: it goes to the publish outbox,
    /// whose hook checkpoints through this same fetch.)
    ///
    /// `--no-tags`: by default a fetch also copies every tag pointing into
    /// what it fetched, so a checkpoint would import the workspace's tags
    /// into the store as a side effect — and a push of that tag, later,
    /// would then be refused because the store already has it.
    pub fn fetch_ref(&self, from: &Utf8Path, remote_ref: &str, local_ref: &str) -> Result<()> {
        let mut args = vec!["fetch", "--quiet", "--no-write-fetch-head"];
        args.extend(crate::local_refs::LOCAL_FETCH_FLAGS);
        let refspec = format!("+{remote_ref}:{local_ref}");
        args.extend(["--", from.as_str(), &refspec]);
        self.git(&args).map(|_| ())
    }

    /// Whether the store holds `commit` and everything it reaches, so a ref
    /// to it needs no fetch ([`crate::local_refs::holds_complete`]).
    /// Whether every object `tip` reaches is in the store, checked object
    /// by object past what refs other than `own` reach (those Git already
    /// holds whole).
    pub fn holds_whole(&self, tip: &str, own: &str) -> bool {
        let exclude = format!("--exclude={own}");
        self.git(&[
            "rev-list",
            "--objects",
            "--missing=print",
            tip,
            "--not",
            &exclude,
            "--all",
        ])
        .is_ok_and(|listed| !listed.lines().any(|line| line.starts_with('?')))
    }

    pub fn holds_complete(&self, commit: &str) -> bool {
        crate::local_refs::git_dir_of(&self.root)
            .is_some_and(|git_dir| crate::local_refs::holds_complete(&git_dir, &[commit]))
    }

    pub fn update_ref(&self, name: &str, rev: &str) -> Result<()> {
        self.git(&["update-ref", name, rev]).map(|_| ())
    }

    /// Every `(ref, commit)` set in one transaction.
    pub fn update_refs(&self, updates: &[(String, String)]) -> Result<()> {
        crate::local_refs::update_refs(&["-C", self.root.as_str()], updates)
    }

    /// Every ref under a namespace, e.g. `refs/newgit/checkpoints/<slug>`.
    pub fn refs_under(&self, prefix: &str) -> Result<Vec<String>> {
        let listing = self.git(&["for-each-ref", "--format=%(refname)", prefix])?;
        Ok(listing
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToOwned::to_owned)
            .collect())
    }

    pub fn delete_ref(&self, name: &str) -> Result<()> {
        self.git(&["update-ref", "-d", name]).map(|_| ())
    }

    /// Each of `names` (full ref names) that exists, with the commit it
    /// names: one `for-each-ref` for all of them, where [`Self::ref_rev`]
    /// is one `rev-parse` each. A ref that names something other than a
    /// commit, or a tag of one, is left out.
    pub fn ref_revs(&self, names: &[String]) -> Result<BTreeMap<String, String>> {
        if names.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut args = vec![
            "for-each-ref",
            "--format=%(objectname) %(objecttype) %(*objectname) %(*objecttype) %(refname)",
        ];
        args.extend(names.iter().map(String::as_str));
        let listing = self.git(&args)?;
        let wanted: BTreeSet<&str> = names.iter().map(String::as_str).collect();
        let mut found = BTreeMap::new();
        for line in listing.lines() {
            let mut fields = line.splitn(5, ' ');
            let (Some(oid), Some(kind), Some(peeled), Some(peeled_kind), Some(name)) = (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
            ) else {
                continue;
            };
            if !wanted.contains(name) {
                continue;
            }
            let commit = match (kind, peeled_kind) {
                ("commit", _) => oid,
                ("tag", "commit") => peeled,
                _ => continue,
            };
            found.insert(name.to_owned(), commit.to_owned());
        }
        Ok(found)
    }

    /// Resolve a ref to a commit, when it exists.
    pub fn ref_rev(&self, name: &str) -> Option<String> {
        self.git(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{name}^{{commit}}"),
        ])
        .ok()
        .filter(|rev| !rev.is_empty())
    }

    /// The best common ancestor of `a` and `b`.
    pub fn merge_base(&self, a: &str, b: &str) -> Result<String> {
        self.git(&["merge-base", a, b])
    }

    /// Whether `tip` changes anything `base` does not hold, leaving out the
    /// paths under `exclude`: what a tracker's own files did, its pins aside.
    pub fn changes_outside(&self, base: &str, tip: &str, exclude: &str) -> Result<bool> {
        let exclude = format!(":(exclude){exclude}");
        let names = self.git(&["diff", "--name-only", base, tip, "--", ".", &exclude])?;
        Ok(!names.trim().is_empty())
    }

    pub fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        let args = [
            "-C",
            self.root.as_str(),
            "merge-base",
            "--is-ancestor",
            ancestor,
            descendant,
        ];
        let output = crate::git::command()
            .args(args)
            .output()
            .map_err(|source| spawn_error(&args, &source))?;
        Ok(output.status.success())
    }

    /// The URL Git would use for `remote` in the store — `insteadOf` and,
    /// with `push`, `pushurl` applied — or `None` when there is no such
    /// remote. Effective rather than as written, because it is used from
    /// repositories that do not share the store's config.
    pub fn remote_url(&self, remote: &str, push: bool) -> Result<Option<String>> {
        let mut args = vec!["-C", self.root.as_str(), "remote", "get-url"];
        if push {
            args.push("--push");
        }
        args.extend(["--", remote]);
        let output = crate::git::command()
            .args(&args)
            .output()
            .map_err(|source| spawn_error(&args, &source))?;
        Ok(output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .filter(|url| !url.is_empty()))
    }

    /// The store's object directory, absolute — for a repository that
    /// borrows its objects as an alternate.
    pub fn objects_dir(&self) -> Result<Utf8PathBuf> {
        self.git(&[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ])
        .map(Utf8PathBuf::from)
    }

    /// Create the outbox a workspace's pushes land in, if it is missing: a
    /// bare repository borrowing the store's objects, so neither bringing it
    /// up to date nor receiving a push copies history the store already
    /// has.
    ///
    /// Made beside its path and renamed into place: the first spawns in a
    /// project, run at once (subagents launched together), each find it
    /// missing, and two `git init`s into one directory fail on each other's
    /// lock files. The rename lets one of them win and the rest find it made.
    pub fn ensure_outbox(&self, outbox: &Utf8Path) -> Result<()> {
        if !outbox.join("HEAD").is_file() {
            let parent = outbox.parent().unwrap_or(Utf8Path::new("."));
            crate::materializer::create_dir_all(parent)?;
            let staging = parent.join(format!(
                ".{}.{}",
                outbox.file_name().unwrap_or("outbox"),
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&staging);
            run_git(&["init", "--quiet", "--bare", "--", staging.as_str()])?;
            if let Err(error) = std::fs::rename(&staging, outbox) {
                let _ = std::fs::remove_dir_all(&staging);
                if !outbox.join("HEAD").is_file() {
                    return Err(NewgitError::io(outbox, error));
                }
            }
        }
        let alternates = outbox.join("objects/info/alternates");
        let objects = format!("{}\n", self.objects_dir()?);
        if std::fs::read_to_string(&alternates).ok().as_deref() != Some(objects.as_str()) {
            std::fs::write(&alternates, objects)
                .map_err(|error| NewgitError::io(&alternates, error))?;
            // A `cat-file` started before read the old list once.
            crate::git::reads::wrote_outside_git(outbox.as_str());
        }
        Ok(())
    }

    /// Make the outbox's branches and tags exactly what `url` has now.
    pub fn sync_outbox(outbox: &Utf8Path, url: &str, auth: Option<&str>) -> Result<()> {
        // The outbox borrows the project repo's objects. Git would send that
        // repo's refs as `have`s, and a snapshot among them is not the
        // complete history a `have` promises: the remote would leave out
        // what the outbox lacks.
        run_git_env(
            &[
                "-C",
                outbox.as_str(),
                "-c",
                "core.alternateRefsCommand=true",
                "fetch",
                "--quiet",
                "--prune",
                "--no-write-fetch-head",
                "--",
                url,
                "+refs/heads/*:refs/heads/*",
                "+refs/tags/*:refs/tags/*",
            ],
            &auth_env(auth),
        )
        .map(|_| ())
    }

    /// Forward a push the outbox is in the middle of receiving to `url`.
    ///
    /// Every update goes as a force guarded by a lease on the value the
    /// outbox advertised — which was the real remote's own value, fetched
    /// moments before. The pushing Git already made its fast-forward (or
    /// `--force-with-lease`) decision against that value, so this is the
    /// same push it would have made to the real remote directly, and a
    /// remote that moved in between still rejects it.
    ///
    /// `admitting` is the quarantine directory Git holds a push's objects in
    /// until the `pre-receive` hook accepts it; they are not in the outbox
    /// yet, so the forwarded push reads it as an alternate. Output is
    /// inherited rather than captured: from inside a hook it reaches the
    /// pusher as `remote:` lines, which is where the real remote's
    /// acceptance or rejection belongs.
    pub fn forward_push(
        outbox: &Utf8Path,
        url: &str,
        auth: Option<&str>,
        updates: &[RefUpdate],
        admitting: Option<&Utf8Path>,
    ) -> Result<()> {
        let mut args: Vec<String> = ["-C", outbox.as_str(), "push"]
            .map(ToOwned::to_owned)
            .to_vec();
        let mut refspecs = Vec::new();
        for update in updates {
            let expected = update.old.as_deref().unwrap_or("");
            args.push(format!("--force-with-lease={}:{expected}", update.name));
            refspecs.push(match &update.new {
                Some(new) => format!("+{new}:{}", update.name),
                None => format!(":{}", update.name),
            });
        }
        args.extend(["--".to_owned(), url.to_owned()]);
        args.extend(refspecs);

        let status = crate::git::command()
            .args(&args)
            .envs(admitting.map(|dir| ("GIT_ALTERNATE_OBJECT_DIRECTORIES", dir.as_str())))
            .envs(auth_env(auth))
            .status()
            .map_err(|source| {
                spawn_error(
                    &args.iter().map(String::as_str).collect::<Vec<_>>(),
                    &source,
                )
            })?;
        if status.success() {
            Ok(())
        } else {
            Err(NewgitError::SourceCommand {
                command: format!("git {}", args.join(" ")),
                stderr: format!("{url} did not accept the push (its output is above)"),
            })
        }
    }

    /// The workspace's `remote.*` configuration, each key with its values.
    /// Read once, so [`Self::set_remote_config`] writes only what differs:
    /// every push routes the same remotes again (#325).
    pub fn remote_config(workspace: &Utf8Path) -> BTreeMap<String, Vec<String>> {
        let listing = run_git(&[
            "-C",
            workspace.as_str(),
            "config",
            "-z",
            "--get-regexp",
            "^remote\\.",
        ])
        .unwrap_or_default();
        let mut config: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for entry in listing.split('\0').filter(|entry| !entry.is_empty()) {
            let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
            config
                .entry(key.to_owned())
                .or_default()
                .push(value.to_owned());
        }
        config
    }

    /// `git config <key> <value>` in `workspace`, unless `known` (what
    /// [`Self::remote_config`] read) has exactly that already.
    pub fn set_remote_config(
        workspace: &Utf8Path,
        known: &BTreeMap<String, Vec<String>>,
        key: &str,
        value: &str,
    ) -> Result<()> {
        if known
            .get(key)
            .is_some_and(|values| values.len() == 1 && values[0] == value)
        {
            return Ok(());
        }
        run_git(&["-C", workspace.as_str(), "config", key, value]).map(drop)
    }

    /// Point a workspace's `origin` at the real remote for everything but
    /// pushing, and send its pushes to `outbox` through `receive_pack` —
    /// the command Git runs on the receiving side. `fetch_url` is `None`
    /// when the store has no remote to point at, and `origin` then stays
    /// the store. Per-clone config, so nothing lands in the repository.
    pub fn workspace_route_origin(
        workspace: &Utf8Path,
        fetch_url: Option<&str>,
        outbox: &Utf8Path,
        receive_pack: &str,
    ) -> Result<()> {
        let known = Self::remote_config(workspace);
        let config =
            |key: &str, value: &str| Self::set_remote_config(workspace, &known, key, value);
        if let Some(url) = fetch_url {
            config("remote.origin.url", url)?;
        }
        config("remote.origin.pushurl", outbox.as_str())?;
        config("remote.origin.receivepack", receive_pack)
    }

    /// Have Git ask `helper` for passwords to these remotes. Only http(s)
    /// URLs get it — a local path needs no password. `useHttpPath` is what
    /// makes Git pass the repo path, which says which repo to mint for.
    pub fn workspace_use_credential_helper(
        workspace: &Utf8Path,
        urls: &[&str],
        helper: &str,
    ) -> Result<()> {
        let mut hosts: Vec<String> = urls.iter().filter_map(|url| credential_host(url)).collect();
        hosts.sort();
        hosts.dedup();
        for host in hosts {
            let config = |key: &str, value: &str| {
                run_git(&[
                    "-C",
                    workspace.as_str(),
                    "config",
                    &format!("credential.{host}.{key}"),
                    value,
                ])
                .map(|_| ())
            };
            // An empty entry first clears helpers configured elsewhere (a
            // global osxkeychain would otherwise cache minted passwords).
            run_git(&[
                "-C",
                workspace.as_str(),
                "config",
                "--replace-all",
                &format!("credential.{host}.helper"),
                "",
            ])?;
            run_git(&[
                "-C",
                workspace.as_str(),
                "config",
                "--add",
                &format!("credential.{host}.helper"),
                helper,
            ])?;
            // Whether `useHttpPath` was there before newgit, so undoing this
            // removes it only if newgit wrote it: recorded as
            // `newgit.credentialUseHttpPath = <host>`, in the same file.
            let set_before = run_git(&[
                "-C",
                workspace.as_str(),
                "config",
                "--local",
                "--get",
                &format!("credential.{host}.useHttpPath"),
            ])
            .is_ok();
            config("useHttpPath", "true")?;
            if !set_before {
                run_git(&[
                    "-C",
                    workspace.as_str(),
                    "config",
                    "--local",
                    "--fixed-value",
                    "--replace-all",
                    WROTE_USE_HTTP_PATH,
                    &host,
                    &host,
                ])?;
            }
        }
        Ok(())
    }

    /// Undo [`Self::workspace_use_credential_helper`] for every host but
    /// those of `keep` (every host, given none), in the workspace's own
    /// `.git/config`: so Git never asks newgit for a password to a remote
    /// this workspace is not linked to. The hosts it was undone for.
    pub fn workspace_forget_credential_helpers(
        workspace: &Utf8Path,
        keep: &[&str],
        helper: &str,
    ) -> Result<Vec<String>> {
        let file = run_git(&[
            "-C",
            workspace.as_str(),
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "config",
        ])?;
        let file = Utf8PathBuf::from(file.trim());
        if !file.is_file() {
            return Ok(Vec::new());
        }
        forget_credential_helpers(&file, keep, helper)
    }

    /// [`Self::workspace_forget_credential_helpers`] for a saved copy of a
    /// workspace's `.git/config` (an evicted workspace's).
    pub fn config_file_forget_credential_helpers(
        file: &Utf8Path,
        keep: &[&str],
        helper: &str,
    ) -> Result<Vec<String>> {
        if !file.is_file() {
            return Ok(Vec::new());
        }
        forget_credential_helpers(file, keep, helper)
    }

    /// Live HEAD of a workspace clone, short form.
    pub fn workspace_short_head(workspace: &Utf8Path) -> Result<String> {
        run_git(&["-C", workspace.as_str(), "rev-parse", "--short", "HEAD"])
    }

    /// Live HEAD of a workspace clone, full form.
    pub fn workspace_head(workspace: &Utf8Path) -> Result<String> {
        run_git(&["-C", workspace.as_str(), "rev-parse", "HEAD"])
    }

    /// The branch a workspace clone has checked out, or `None` when its HEAD
    /// is detached (a `git checkout <rev>`, or mid-rebase).
    pub fn workspace_branch(workspace: &Utf8Path) -> Result<Option<String>> {
        let head = run_git(&[
            "-C",
            workspace.as_str(),
            "rev-parse",
            "--symbolic-full-name",
            "HEAD",
        ])?;
        Ok(head.strip_prefix("refs/heads/").map(ToOwned::to_owned))
    }

    /// A branch's tip in a workspace clone, `None` when it has no such branch.
    pub fn workspace_branch_rev(workspace: &Utf8Path, branch: &str) -> Option<String> {
        run_git(&[
            "-C",
            workspace.as_str(),
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}^{{commit}}"),
        ])
        .ok()
        .filter(|rev| !rev.is_empty())
    }

    /// Point a workspace's HEAD at `rev` — on `branch`, moved there, or
    /// detached when `branch` is `None` — without touching the index or the
    /// worktree. [`Self::workspace_restore_to`] brings those along after.
    pub fn workspace_point_head(
        workspace: &Utf8Path,
        branch: Option<&str>,
        rev: &str,
    ) -> Result<()> {
        let ws = workspace.as_str();
        match branch {
            Some(branch) => {
                let name = format!("refs/heads/{branch}");
                run_git(&["-C", ws, "update-ref", &name, rev])?;
                run_git(&["-C", ws, "symbolic-ref", "HEAD", &name])?;
            }
            None => {
                run_git(&["-C", ws, "update-ref", "--no-deref", "HEAD", rev])?;
            }
        }
        Ok(())
    }

    /// Committed content of one path in a workspace clone: the blob at HEAD,
    /// not what is on disk. `None` when HEAD has no such path.
    ///
    /// This is what a render substitutes into — see [`crate::render::apply`].
    /// Read raw, never through [`run_git`]: that trims, which is right for a
    /// rev and silently destructive for file content — it would drop the
    /// file's trailing newline on every render.
    pub fn workspace_show_head(workspace: &Utf8Path, path: &Utf8Path) -> Result<Option<String>> {
        let args = ["-C", workspace.as_str(), "show", &format!("HEAD:{path}")];
        let output = crate::git::command()
            .args(args)
            .output()
            .map_err(|source| spawn_error(&args, &source))?;
        // `git show` fails the same way for "no such path at HEAD" as for a
        // broken repo; the caller has already established the latter is not
        // the case, and treats absence as "nothing committed to render from".
        if !output.status.success() {
            return Ok(None);
        }
        // Strict rather than lossy: rendering into a file newgit cannot read
        // as text would write back mojibake where the project's bytes were.
        match String::from_utf8(output.stdout) {
            Ok(contents) => Ok(Some(contents)),
            Err(_) => Err(NewgitError::Unsupported(format!(
                "`{path}` is not valid UTF-8 at HEAD; a render substitutes text"
            ))),
        }
    }

    /// Mark paths `--skip-worktree` in a workspace clone, so this instance's
    /// rendered values never show as a modification and cannot be committed
    /// by an agent running `git add -A`.
    ///
    /// The counterpart of `.git/info/exclude` for tracker paths: newgit does
    /// not control the Git an agent runs, so what must not be committable has
    /// to be made so by construction. v1's stand-in for the projection a v2
    /// materializer does properly.
    pub fn workspace_skip_worktree(workspace: &Utf8Path, paths: &[Utf8PathBuf]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut args: Vec<&str> = vec![
            "-C",
            workspace.as_str(),
            "update-index",
            "--skip-worktree",
            "--",
        ];
        args.extend(paths.iter().map(|path| path.as_str()));
        run_git(&args).map(|_| ())
    }

    /// The paths among `paths` that a workspace clone's index holds. A record
    /// of what was rendered can outlive a file's place there (a commit that
    /// deletes it), and [`Self::workspace_skip_worktree`] marks none of a
    /// list that names one path the index does not hold.
    pub fn workspace_indexed(
        workspace: &Utf8Path,
        paths: &[Utf8PathBuf],
    ) -> Result<Vec<Utf8PathBuf>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let pathspecs: Vec<String> = paths
            .iter()
            .map(|path| format!(":(literal){path}"))
            .collect();
        let mut args = vec!["-C", workspace.as_str(), "ls-files", "-z", "--"];
        args.extend(pathspecs.iter().map(String::as_str));
        let listing = run_git(&args)?;
        let indexed: BTreeSet<&str> = listing.split('\0').collect();
        Ok(paths
            .iter()
            .filter(|path| indexed.contains(path.as_str()))
            .cloned()
            .collect())
    }

    /// Snapshot uncommitted and untracked (non-ignored) workspace state as a
    /// dangling commit on top of HEAD, without touching HEAD, the real
    /// index, or the worktree. Returns `None` when the worktree is clean.
    ///
    /// Mechanics: a throwaway `GIT_INDEX_FILE` holding HEAD (see
    /// [`Self::seed_scratch_index`]), `git add -A` into it, `git write-tree`,
    /// and `git commit-tree` — all public interface, nothing reaches into
    /// `.git` internals.
    ///
    /// `rendered` paths are marked skip-worktree *in the throwaway index*.
    /// The real index carries that bit already, but the seeded index has it
    /// cleared, so without this `git add -A` would sweep the instance's
    /// rendered ports into the checkpoint — the one place skip-worktree does
    /// not protect on its own.
    ///
    /// In a sparse checkout, Git clears that bit from every file it finds on
    /// disk as it reads an index, unless `sparse.expectFilesOutsideOfPatterns`
    /// is set. The workspace sets it (`BranchManager::apply_sparse`); this
    /// sets it again for each `git add -A`, so the marks hold here even in a
    /// workspace that does not yet.
    ///
    /// `left_out` is what the binding leaves out of the working tree, and
    /// `put_back` the bound paths nested in it (see
    /// `BranchManager::sparse_paths`). What is under the one and not the
    /// other is out of the instance's scope, and the snapshot leaves it out.
    pub fn workspace_dirty_commit(
        workspace: &Utf8Path,
        message: &str,
        rendered: &[Utf8PathBuf],
        left_out: &[&Utf8Path],
        put_back: &[&Utf8Path],
    ) -> Result<Option<String>> {
        let scratch = tempfile::tempdir().map_err(|source| NewgitError::io(workspace, source))?;
        let index = scratch.path().join("index");
        let Some(index) = index.to_str() else {
            return Err(NewgitError::NonUtf8Path(index.display().to_string()));
        };
        let env = [("GIT_INDEX_FILE".to_owned(), index.to_owned())];

        let ws = workspace.as_str();
        if Self::seed_scratch_index(workspace, Utf8Path::new(index), &env).is_err() {
            // Slower, not wrong: every file is hashed again.
            let _ = std::fs::remove_file(index);
            run_git_env(&["-C", ws, "read-tree", "HEAD"], &env)?;
        }
        if !rendered.is_empty() {
            let mut args: Vec<&str> = vec!["-C", ws, "update-index", "--skip-worktree", "--"];
            args.extend(rendered.iter().map(|path| path.as_str()));
            run_git_env(&args, &env)?;
        }
        let add_all = [
            "-C",
            ws,
            "-c",
            "sparse.expectFilesOutsideOfPatterns=true",
            "add",
            "-A",
        ];
        // Named rather than left to the sparse checkout, outside which `git
        // add -A` skips an edited file without a word and fails on a new one.
        let excluded: Vec<String> = left_out
            .iter()
            .map(|path| format!(":(exclude,literal){path}"))
            .collect();
        let mut add = add_all.to_vec();
        add.extend(["--", "."]);
        add.extend(excluded.iter().map(String::as_str));
        run_git_env(&add, &env)?;
        // That took a bound tracker nested in a dropped one out too, though
        // it is back in the working tree. `git add` refuses a path that
        // matches nothing, so one with nothing on disk or at HEAD — nothing
        // to snapshot — is not named. It also refuses one that matches only
        // skip-worktree files, as a nested tracker with nothing but a
        // rendered file does, unless given `--sparse`; a marked file stays
        // skipped all the same.
        let nested: Vec<String> = put_back
            .iter()
            .filter(|path| {
                workspace.join(path).symlink_metadata().is_ok()
                    || run_git(&["-C", ws, "cat-file", "-e", &format!("HEAD:{path}")]).is_ok()
            })
            .map(|path| format!(":(literal){path}"))
            .collect();
        if !nested.is_empty() {
            let mut add = add_all.to_vec();
            add.extend(["--sparse", "--"]);
            add.extend(nested.iter().map(String::as_str));
            run_git_env(&add, &env)?;
        }
        let tree = run_git_env(&["-C", ws, "write-tree"], &env)?;

        let head_tree = run_git(&["-C", ws, "rev-parse", "HEAD^{tree}"])?;
        if tree == head_tree {
            return Ok(None);
        }

        // A synthetic commit needs an identity even where none is configured.
        let ident = [
            ("GIT_AUTHOR_NAME".to_owned(), "newgit".to_owned()),
            ("GIT_AUTHOR_EMAIL".to_owned(), "newgit@localhost".to_owned()),
            ("GIT_COMMITTER_NAME".to_owned(), "newgit".to_owned()),
            (
                "GIT_COMMITTER_EMAIL".to_owned(),
                "newgit@localhost".to_owned(),
            ),
        ];
        run_git_env(
            &["-C", ws, "commit-tree", &tree, "-p", "HEAD", "-m", message],
            &ident,
        )
        .map(Some)
    }

    /// Put HEAD in the throwaway index `index`, keeping what the workspace's
    /// real index knows about the files on disk. `git read-tree HEAD` alone
    /// makes an index with no stat data, so the `git add -A` after it reads
    /// and hashes every tracked file, which on a 30,000-file project is
    /// seconds on every checkpoint. Copying the real index keeps that data:
    /// only files that actually changed are hashed.
    ///
    /// What the snapshot means must not change, so nothing of the real index
    /// but its stat data survives:
    /// - `read-tree --reset` puts HEAD's entries in, dropping what is staged,
    ///   conflict stages and intent-to-add entries included; `-m` refuses
    ///   those. An entry the same as HEAD's keeps its stat data.
    /// - `--no-sparse-checkout` keeps the sparse patterns from being applied.
    /// - skip-worktree and assume-unchanged bits are cleared, or an edit to a
    ///   file carrying one would not be seen. The rendered paths are marked
    ///   again by the caller.
    /// - The copy keeps the original's mtime. Git trusts an entry only if it
    ///   is older than its index file, which is how it notices a file edited
    ///   in the second the index was written; a copy dated now would
    ///   vouch for that file and the snapshot would miss the edit.
    fn seed_scratch_index(
        workspace: &Utf8Path,
        index: &Utf8Path,
        env: &[(String, String)],
    ) -> Result<()> {
        let ws = workspace.as_str();
        let real = run_git(&[
            "-C",
            ws,
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "index",
        ])?;
        let io = |source| NewgitError::io(index, source);
        std::fs::copy(&real, index).map_err(io)?;
        let modified = std::fs::metadata(&real)
            .and_then(|real| real.modified())
            .map_err(io)?;
        std::fs::File::options()
            .write(true)
            .open(index)
            .and_then(|copy| copy.set_modified(modified))
            .map_err(io)?;
        run_git_env(
            &[
                "-C",
                ws,
                "read-tree",
                "--reset",
                "--no-sparse-checkout",
                "HEAD",
            ],
            env,
        )?;
        let listed = run_git_env(&["-C", ws, "ls-files", "-z", "-v"], env)?;
        let marked: String = listed
            .split('\0')
            .filter_map(|entry| entry.split_once(' '))
            .filter(|(tag, _)| *tag != "H")
            .flat_map(|(_, path)| [path, "\0"])
            .collect();
        if marked.is_empty() {
            return Ok(());
        }
        // One flag a run: given both, `update-index` applies the first it
        // checks to each path and ignores the other.
        for flag in ["--no-skip-worktree", "--no-assume-unchanged"] {
            run_git_input_env(
                &["-C", ws, "update-index", flag, "-z", "--stdin"],
                &marked,
                env,
            )?;
        }
        Ok(())
    }

    /// What `git status` reports under `paths` and outside `except` in a
    /// workspace clone: changed tracked files, and untracked (non-ignored)
    /// ones, a directory with nothing tracked in it as one entry.
    ///
    /// Read as Git reads it without `sparse.expectFilesOutsideOfPatterns`,
    /// which the workspace sets (`BranchManager::apply_sparse`): with it, a
    /// file the sparse checkout leaves out keeps its skip-worktree bit when
    /// something writes it again, and `git status` does not report it.
    /// `--no-optional-locks` keeps the bits that read clears, rendered files'
    /// among them, from being written back to the index.
    pub fn workspace_changes(
        workspace: &Utf8Path,
        paths: &[&Utf8Path],
        except: &[&Utf8Path],
    ) -> Result<Vec<Utf8PathBuf>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let pathspecs: Vec<String> = paths
            .iter()
            .map(|path| format!(":(literal){path}"))
            .chain(
                except
                    .iter()
                    .map(|path| format!(":(exclude,literal){path}")),
            )
            .collect();
        let mut args = vec![
            "-C",
            workspace.as_str(),
            "--no-optional-locks",
            "-c",
            "sparse.expectFilesOutsideOfPatterns=false",
            "status",
            "--porcelain=v2",
            "-z",
            "--no-renames",
            "--untracked-files=normal",
            "--",
        ];
        args.extend(pathspecs.iter().map(String::as_str));
        // Every v2 entry starts with its kind, so the trim in `run_git` never
        // reaches a path, and without renames the path is the last field.
        Ok(run_git(&args)?
            .split('\0')
            .filter_map(|entry| match entry.split_once(' ') {
                Some(("1", fields)) => fields.splitn(8, ' ').nth(7),
                Some(("u", fields)) => fields.splitn(10, ' ').nth(9),
                Some(("?", path)) => Some(path),
                _ => None,
            })
            .map(Utf8PathBuf::from)
            .collect())
    }

    pub fn workspace_update_ref(workspace: &Utf8Path, name: &str, rev: &str) -> Result<()> {
        run_git(&["-C", workspace.as_str(), "update-ref", name, rev]).map(|_| ())
    }

    pub fn workspace_delete_ref(workspace: &Utf8Path, name: &str) -> Result<()> {
        run_git(&["-C", workspace.as_str(), "update-ref", "-d", name]).map(|_| ())
    }

    /// Fetch a store ref into a workspace clone (undo may need objects the
    /// workspace has since discarded). Usually it has them all — it made
    /// them — and then there is nothing to fetch.
    pub fn workspace_fetch_ref(
        workspace: &Utf8Path,
        from: &Utf8Path,
        remote_ref: &str,
    ) -> Result<()> {
        let held = run_git(&[
            "-C",
            from.as_str(),
            "rev-parse",
            "--verify",
            "--quiet",
            remote_ref,
        ])
        .ok()
        .zip(crate::local_refs::git_dir_of(workspace))
        .is_some_and(|(commit, git_dir)| crate::local_refs::holds_complete(&git_dir, &[&commit]));
        if held {
            return Ok(());
        }
        let mut args = vec![
            "-C",
            workspace.as_str(),
            "fetch",
            "--quiet",
            "--no-write-fetch-head",
        ];
        args.extend(crate::local_refs::LOCAL_FETCH_FLAGS);
        args.extend(["--", from.as_str(), remote_ref]);
        run_git(&args).map(|_| ())
    }

    /// Put a workspace back to a checkpointed source state: HEAD hard-reset
    /// to `head_rev`, untracked (non-ignored) files removed, then — when the
    /// checkpoint carried uncommitted state — that state reapplied to the
    /// worktree as uncommitted changes again, deletions included. Ignored
    /// files (tracker paths, node_modules) are deliberately left alone;
    /// trackers and resources own their restoration.
    ///
    /// `left_out` and `put_back` are the paths a sparse checkout leaves out of
    /// the working tree and puts back inside them. The uncommitted state is
    /// reapplied everywhere but under `left_out` outside `put_back`, where
    /// paths keep what the reset gives them: skip-worktree and off disk, when
    /// the workspace's sparse checkout leaves them out.
    pub fn workspace_restore_to(
        workspace: &Utf8Path,
        head_rev: &str,
        dirty_rev: Option<&str>,
        left_out: &[&Utf8Path],
        put_back: &[&Utf8Path],
    ) -> Result<()> {
        let ws = workspace.as_str();
        run_git(&["-C", ws, "reset", "--quiet", "--hard", head_rev])?;
        run_git(&["-C", ws, "clean", "-fdq"])?;
        if let Some(dirty) = dirty_rev {
            // Checking a tree out writes each path where it differs from the
            // index, sparse or not, and clears the skip-worktree bit of each
            // path it writes: a dropped tracker's files would come back as
            // ordinary tracked files (#225). So under `left_out`, outside
            // `put_back`, the tree checked out has what the reset above left
            // in the index, and the checkout leaves those paths alone.
            let tree =
                Self::snapshot_within_sparse(workspace, head_rev, dirty, left_out, put_back)?;
            // `--no-overlay`, so a tracked path the snapshot lacks is removed:
            // it was deleted when the checkpoint was taken, and the reset
            // above has just brought it back. The default overlay mode only
            // writes the paths the snapshot has — and fails outright when it
            // has none, as after deleting every tracked file. Removal reaches
            // only index entries that are not skip-worktree, so ignored
            // files, rendered files and sparse paths are left alone.
            run_git(&[
                "-C",
                ws,
                "checkout",
                "--quiet",
                "--no-overlay",
                &tree,
                "--",
                ".",
            ])?;
            // That checkout removes and writes path by path in index order,
            // so on a case-insensitive file system a removal can take a file
            // written just before it. A checkpoint made where case matters —
            // `spawn --from-checkpoint` brings those in — can rename
            // `readme.md` to `README.md`: one file here, written under the
            // new name and then removed under the old. Write back whatever
            // the snapshot has that the disk now lacks; `--deleted` skips
            // skip-worktree entries, so sparse paths stay out.
            let missing = run_git(&["-C", ws, "ls-files", "--deleted", "-z"])?;
            let missing: Vec<&str> = missing
                .split('\0')
                .filter(|path| !path.is_empty())
                .collect();
            if !missing.is_empty() {
                let mut args = vec!["-C", ws, "checkout-index", "--quiet", "--"];
                args.extend(missing);
                run_git(&args)?;
            }
            // Mixed reset: index back to head_rev, so the dirty snapshot
            // shows as uncommitted modifications, deletions and untracked
            // files — exactly how it looked when the checkpoint was taken.
            run_git(&["-C", ws, "reset", "--quiet", head_rev])?;
        }
        Ok(())
    }

    /// The tree to reapply `dirty` from: `dirty`'s own, with `left_out` as
    /// `head_rev` has it and the `put_back` paths inside it as `dirty` has
    /// them. Built in a throwaway index, as `workspace_dirty_commit` builds
    /// the snapshot: nothing in the working tree is written to make it.
    fn snapshot_within_sparse(
        workspace: &Utf8Path,
        head_rev: &str,
        dirty: &str,
        left_out: &[&Utf8Path],
        put_back: &[&Utf8Path],
    ) -> Result<String> {
        if left_out.is_empty() {
            return Ok(dirty.to_owned());
        }
        let scratch = tempfile::tempdir().map_err(|source| NewgitError::io(workspace, source))?;
        let index = scratch.path().join("index");
        let Some(index) = index.to_str() else {
            return Err(NewgitError::NonUtf8Path(index.display().to_string()));
        };
        let env = [("GIT_INDEX_FILE".to_owned(), index.to_owned())];

        let ws = workspace.as_str();
        run_git_env(&["-C", ws, "read-tree", dirty], &env)?;
        for (rev, paths) in [(head_rev, left_out), (dirty, put_back)] {
            if paths.is_empty() {
                continue;
            }
            // `--no-refresh`: this index has no stat data, so the refresh a
            // mixed reset ends with would hash every tracked file, for a
            // tree that never looks at the working tree.
            let mut args = vec!["-C", ws, "reset", "--quiet", "--no-refresh", rev, "--"];
            args.extend(paths.iter().map(|path| path.as_str()));
            run_git_env(&args, &env)?;
        }
        run_git_env(&["-C", ws, "write-tree"], &env)
    }

    /// Every path the workspace's Git tracks, workspace-relative. This is
    /// what "the source content of this branch" means for export: tracked
    /// files as they stand on disk, so uncommitted edits are included and
    /// ignored junk never is.
    pub fn workspace_tracked_files(workspace: &Utf8Path) -> Result<Vec<Utf8PathBuf>> {
        let listing = run_git(&["-C", workspace.as_str(), "ls-files", "-z"])?;
        Ok(listing
            .split('\0')
            .filter(|entry| !entry.is_empty())
            .map(Utf8PathBuf::from)
            .collect())
    }

    /// Turn a directory of already-placed files into an ordinary Git
    /// repository with one commit on `branch`. Returns the commit.
    ///
    /// One commit, never a history rewrite: exporting the workspace's Git
    /// history would carry every file any past commit contained, which is
    /// exactly the content the audience filter just excluded.
    ///
    /// `--force`, because the directory holds exactly the export plan and
    /// nothing else — the plan *is* the filter, and `.gitignore` must not
    /// apply a second one. Without it, every tracker path is dropped by
    /// construction: `tracker track` is what gitignored it, and that
    /// `.gitignore` ships with the source tree. A path the plan said ships
    /// would land on disk and not in the repository, and `git status` would
    /// hide that it had.
    pub fn init_export_repo(destination: &Utf8Path, branch: &str, message: &str) -> Result<String> {
        let dest = destination.as_str();
        run_git(&["init", "--quiet", "-b", branch, "--", dest])?;
        run_git(&["-C", dest, "add", "--all", "--force"])?;
        run_git_env(
            &["-C", dest, "commit", "--quiet", "-m", message],
            &export_identity(destination),
        )?;
        run_git(&["-C", dest, "rev-parse", "HEAD"])
    }

    /// Every branch, tag, and remote-tracking ref in the store whose history
    /// contains `rev` — "does this commit exist anywhere but here". Symbolic
    /// `refs/remotes/<remote>/HEAD` aliases are left out; they only repeat
    /// the branch they point at.
    pub fn refs_containing(&self, rev: &str) -> Result<Vec<String>> {
        refs_containing_in(
            &self.root,
            rev,
            &["refs/heads", "refs/remotes", "refs/tags"],
        )
    }

    /// Where `branch` is checked out in the store — its main worktree or any
    /// linked one — if anywhere. Deleting a branch out from under a worktree
    /// leaves that worktree on an unborn branch, which is why `git branch -D`
    /// refuses it too.
    pub fn checked_out_at(&self, branch: &str) -> Result<Option<Utf8PathBuf>> {
        let listing = self.git(&["worktree", "list", "--porcelain"])?;
        let wanted = format!("branch refs/heads/{branch}");
        let mut current: Option<&str> = None;
        for line in listing.lines() {
            if let Some(path) = line.strip_prefix("worktree ") {
                current = Some(path);
            } else if line == wanted {
                return Ok(current.map(Utf8PathBuf::from));
            }
        }
        Ok(None)
    }

    /// Delete `refs/heads/<name>`, only if it still points at `expected`.
    pub fn delete_branch(&self, name: &str, expected: &str) -> Result<()> {
        self.git(&["update-ref", "-d", &format!("refs/heads/{name}"), expected])
            .map(|_| ())
    }

    /// Files committed in an export that its own `.gitignore` still
    /// matches. Git tracks them regardless, but a new file beside one — in a
    /// shipped tracker directory, say — would be ignored by the next
    /// `git add`, so the CLI names them rather than leave that to be found.
    pub fn export_ignored_but_committed(destination: &Utf8Path) -> Result<Vec<Utf8PathBuf>> {
        let listing = run_git(&[
            "-C",
            destination.as_str(),
            "ls-files",
            "-z",
            "--cached",
            "--ignored",
            "--exclude-standard",
        ])?;
        Ok(listing
            .split('\0')
            .filter(|entry| !entry.is_empty())
            .map(Utf8PathBuf::from)
            .collect())
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        let mut full: Vec<&str> = vec!["-C", self.root.as_str()];
        full.extend_from_slice(args);
        run_git(&full)
    }
}

/// Walk upward looking for a source repo root. `.jj` wins over `.git` at the
/// same level (a colocated repo is still a jj repo).
pub fn find_repo_root(start: &Utf8Path) -> Option<(Utf8PathBuf, SourceSubstrate)> {
    let mut dir = Some(start);
    while let Some(current) = dir {
        if current.join(".jj").is_dir() {
            return Some((current.to_path_buf(), SourceSubstrate::Jj));
        }
        if current.join(".git").exists() {
            return Some((current.to_path_buf(), SourceSubstrate::Git));
        }
        dir = current.parent();
    }
    None
}

/// One ref a push is updating, as a `pre-receive` hook reads it: `None` for
/// the all-zeros id Git uses for "did not exist" (`old`) or "delete" (`new`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefUpdate {
    pub old: Option<String>,
    pub new: Option<String>,
    pub name: String,
}

impl RefUpdate {
    /// Parse one `<old> <new> <ref>` line of `pre-receive` input.
    pub fn parse(line: &str) -> Option<Self> {
        let mut fields = line.split_whitespace();
        let (old, new, name) = (fields.next()?, fields.next()?, fields.next()?);
        let id = |value: &str| (!value.bytes().all(|byte| byte == b'0')).then(|| value.to_owned());
        Some(Self {
            old: id(old),
            new: id(new),
            name: name.to_owned(),
        })
    }
}

impl GitSource {
    /// `git <location> push <url> <refspecs>`, authenticated with `auth` (an
    /// `Authorization` header). `location` is `-C <repo>` or `--git-dir=…`.
    ///
    /// A push the remote refuses for its size, or drops, goes in steps: each
    /// refspec's commit is staged as [`Self::push_leased`] stages one, then
    /// the same push again.
    pub fn push_refs(
        location: &[&str],
        url: &str,
        refspecs: &[String],
        auth: Option<&str>,
    ) -> Result<()> {
        let error = match Self::push_once(location, url, refspecs, auth) {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        let Some((size, limit)) =
            too_large(&error).or_else(|| dropped(&error).then_some((128.0, 64.0)))
        else {
            return Err(error);
        };
        let staged = refspecs
            .iter()
            .filter_map(|refspec| {
                let source = refspec.trim_start_matches('+').split(':').next()?;
                (!source.is_empty()).then_some(source)
            })
            .try_for_each(|source| {
                Self::push_in_steps(location, url, source, None, auth, size, limit)
            });
        let result = staged.and_then(|()| Self::push_once(location, url, refspecs, auth));
        let _ = Self::push_once(
            location,
            url,
            &[format!(":{STAGING_REF}"), format!(":{FILES_REF}")],
            auth,
        );
        result
    }

    /// One `git push`, as it is: what the stepping is made of.
    fn push_once(
        location: &[&str],
        url: &str,
        refspecs: &[String],
        auth: Option<&str>,
    ) -> Result<()> {
        let mut args: Vec<&str> = location.to_vec();
        args.extend(["push", "--quiet", "--", url]);
        args.extend(refspecs.iter().map(String::as_str));
        run_git_env(&args, &auth_env(auth)).map(|_| ())
    }

    /// Push `commit` to `branch` at `url`, moving it only if it is still
    /// `expected` (or creating it, with `None`) — or if it is `commit`
    /// already, which a retry finds.
    pub fn push_leased(
        location: &[&str],
        url: &str,
        commit: &str,
        branch: &str,
        expected: Option<&str>,
        auth: Option<&str>,
    ) -> Result<()> {
        let refspec = format!("{commit}:{branch}");
        let attempt = |lease: &str| {
            let lease = format!("--force-with-lease={branch}:{lease}");
            let mut args: Vec<&str> = location.to_vec();
            args.extend([
                "push",
                "--quiet",
                lease.as_str(),
                "--",
                url,
                refspec.as_str(),
            ]);
            run_git_env(&args, &auth_env(auth)).map(|_| ())
        };
        match attempt(expected.unwrap_or("")) {
            Ok(()) => Ok(()),
            Err(error) => {
                // Refused for its size, or dropped by the remote partway:
                // either way, smaller pushes. A drop says no size, so start
                // as if it were twice Artifacts' limit.
                let Some((size, limit)) =
                    too_large(&error).or_else(|| dropped(&error).then_some((128.0, 64.0)))
                else {
                    return attempt(commit).map_err(|_| error);
                };
                // Too big for one push (Artifacts takes 64 MiB at a time): send
                // the history in steps first, then the same leased push, which
                // now has nothing left to send but the last step.
                let staged =
                    Self::push_in_steps(location, url, commit, expected, auth, size, limit);
                let result = staged.and_then(|()| {
                    attempt(expected.unwrap_or(""))
                        .or_else(|error| attempt(commit).map_err(|_| error))
                });
                let _ = Self::push_once(
                    location,
                    url,
                    &[format!(":{STAGING_REF}"), format!(":{FILES_REF}")],
                    auth,
                );
                result
            }
        }
    }

    /// Send each file over [`LARGE_FILE`] that `commit` brings beyond `since`
    /// to `url` in a push of its own, on [`FILES_REF`]: a commit made only to
    /// carry it, so the remote holds the file before `commit` is pushed.
    /// Artifacts takes a large file alone that it will not take among a
    /// commit's other changes. Git sends the file again with `commit`, since
    /// only that unrelated history reaches it on the remote, but a file the
    /// remote already holds costs it nothing to take.
    fn push_large_files(
        location: &[&str],
        url: &str,
        commit: &str,
        since: Option<&str>,
        auth: Option<&str>,
    ) -> Result<()> {
        let git = |args: &[&str], input: Option<&str>| -> Result<String> {
            let mut full: Vec<&str> = location.to_vec();
            full.extend_from_slice(args);
            match input {
                None => run_git_env(&full, &[]),
                Some(input) => run_git_input(&full, input),
            }
        };
        let mut args = vec!["rev-list", "--objects", commit];
        if let Some(since) = since {
            args.extend(["--not", since]);
        }
        let objects = git(&args, None)?;
        let ids: String = objects
            .lines()
            .filter_map(|line| line.split(' ').next())
            .map(|id| format!("{id}\n"))
            .collect();
        let sizes = git(
            &[
                "cat-file",
                "--batch-check=%(objecttype) %(objectsize) %(objectname)",
            ],
            Some(&ids),
        )?;
        let large: Vec<&str> = sizes
            .lines()
            .filter_map(|line| {
                let mut parts = line.split(' ');
                let (kind, size, id) = (parts.next()?, parts.next()?, parts.next()?);
                (kind == "blob" && size.parse::<u64>().ok()? > LARGE_FILE).then_some(id)
            })
            .collect();
        let env = [
            ("GIT_AUTHOR_NAME", "newgit"),
            ("GIT_AUTHOR_EMAIL", "newgit@localhost"),
            ("GIT_AUTHOR_DATE", "@0 +0000"),
            ("GIT_COMMITTER_NAME", "newgit"),
            ("GIT_COMMITTER_EMAIL", "newgit@localhost"),
            ("GIT_COMMITTER_DATE", "@0 +0000"),
        ]
        .map(|(key, value)| (key.to_owned(), value.to_owned()));
        let mut parent: Option<String> = None;
        for blob in large {
            let tree = git(&["mktree"], Some(&format!("100644 blob {blob}\tfile\n")))?;
            let mut args: Vec<&str> = location.to_vec();
            args.extend([
                "-c",
                "commit.gpgSign=false",
                "commit-tree",
                &tree,
                "-m",
                "newgit: a large file, sent ahead",
            ]);
            if let Some(parent) = &parent {
                args.extend(["-p", parent]);
            }
            let carrier = run_git_env(&args, &env)?;
            Self::push_once(location, url, &[format!("+{carrier}:{FILES_REF}")], auth)?;
            parent = Some(carrier);
        }
        Ok(())
    }

    /// Send `commit`'s history to `url` in steps along its first-parent line,
    /// each on [`STAGING_REF`], so that no one push is over the remote's
    /// limit. The steps start from the reported `size` against `limit` and
    /// halve whenever the remote still refuses one. `commit` itself is staged
    /// too, so the caller's own push, leased as it always is, has nothing
    /// left to send.
    fn push_in_steps(
        location: &[&str],
        url: &str,
        commit: &str,
        base: Option<&str>,
        auth: Option<&str>,
        size: f64,
        limit: f64,
    ) -> Result<()> {
        let bases: Vec<&str> = base.filter(|base| !base.is_empty()).into_iter().collect();
        Self::stage_line(
            location,
            url,
            commit,
            &bases,
            auth,
            size,
            limit,
            STAGING_REF,
        )
    }

    /// One first-parent line of [`Self::push_in_steps`], staged on `staging`,
    /// leaving out what `bases` reach (the remote holds that). A merge is one
    /// step on this line however much its other parents bring: a fork's
    /// "merge upstream" carries a thousand commits. So a merge still refused
    /// on its own has those parents' lines staged first, each on a ref of
    /// its own so the remote keeps advertising both sides, and then goes
    /// through as just itself.
    #[allow(clippy::too_many_arguments)]
    fn stage_line(
        location: &[&str],
        url: &str,
        commit: &str,
        bases: &[&str],
        auth: Option<&str>,
        size: f64,
        limit: f64,
        staging: &str,
    ) -> Result<()> {
        let mut args: Vec<&str> = location.to_vec();
        args.extend(["rev-list", "--first-parent", "--reverse", commit]);
        if !bases.is_empty() {
            args.push("--not");
            args.extend(bases);
        }
        let chain: Vec<String> = run_git_env(&args, &[])?
            .lines()
            .map(ToOwned::to_owned)
            .collect();
        // Aim well under the limit: the steps are by commit count, and
        // commits are not all the same size.
        let pieces = ((size / (limit / 3.0)).ceil() as usize).max(2);
        let start = (chain.len() / pieces).max(1);
        let mut step = start;
        let mut pushed = 0;
        let mut split_files = false;
        let mut split_merge = false;
        // A one-commit step the remote drops is tried again a few times: a
        // drop can be the remote's, not the step's, and giving up throws the
        // whole copy away.
        let mut retries = 0;
        while pushed < chain.len() {
            let upto = (pushed + step).min(chain.len());
            let target = &chain[upto - 1];
            let refspec = format!("+{target}:{staging}");
            match Self::push_once(location, url, &[refspec], auth) {
                // Grow back after a step got through: one hard commit should
                // not leave every commit after it a push of its own.
                Ok(()) => {
                    pushed = upto;
                    split_files = false;
                    split_merge = false;
                    retries = 0;
                    step = (step * 2).min(start);
                }
                // One merge the remote will not take: stage what its other
                // parents bring first, then it again.
                Err(error)
                    if step == 1
                        && !split_merge
                        && (too_large(&error).is_some() || dropped(&error)) =>
                {
                    let parents = Self::other_parents(location, target)?;
                    if parents.is_empty() {
                        if dropped(&error) && !split_files {
                            let since = pushed
                                .checked_sub(1)
                                .map(|index| chain[index].as_str())
                                .or(bases.first().copied());
                            Self::push_large_files(location, url, target, since, auth)?;
                            split_files = true;
                            continue;
                        }
                        if dropped(&error) && retries < DROPPED_RETRIES {
                            retries += 1;
                            continue;
                        }
                        return Err(error);
                    }
                    // What the remote holds now: this line so far, or what
                    // the line started from.
                    let held: Vec<&str> = match pushed.checked_sub(1) {
                        Some(index) => vec![chain[index].as_str()],
                        None => bases.to_vec(),
                    };
                    let nested = format!("{staging}-merge");
                    let staged = parents.iter().try_for_each(|parent| {
                        Self::stage_line(location, url, parent, &held, auth, size, limit, &nested)
                    });
                    // Pushed again below, the merge sends only itself: the
                    // nested ref keeps its parents advertised until then.
                    staged?;
                    let retry =
                        Self::push_once(location, url, &[format!("+{target}:{staging}")], auth);
                    let _ = Self::push_once(location, url, &[format!(":{nested}")], auth);
                    match retry {
                        Ok(()) => {
                            pushed = upto;
                            step = (step * 2).min(start);
                        }
                        Err(error) => {
                            // Itself too big even so: its large files next.
                            split_merge = true;
                            if dropped(&error) && !split_files {
                                let since = pushed
                                    .checked_sub(1)
                                    .map(|index| chain[index].as_str())
                                    .or(bases.first().copied());
                                Self::push_large_files(location, url, target, since, auth)?;
                                split_files = true;
                            } else {
                                return Err(error);
                            }
                        }
                    }
                }
                // One commit the remote still will not take: send its large
                // files first, one push each, then the commit again.
                Err(error) if step == 1 && !split_files && dropped(&error) => {
                    let since = pushed
                        .checked_sub(1)
                        .map(|index| chain[index].as_str())
                        .or(bases.first().copied());
                    Self::push_large_files(location, url, target, since, auth)?;
                    split_files = true;
                }
                // A step can also be too much for the remote's front end,
                // which drops it (an HTTP 500, a hung-up connection) before
                // Git's own limit answers: smaller steps get through.
                Err(error) if (too_large(&error).is_some() || dropped(&error)) && step > 1 => {
                    step /= 2;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// `commit`'s parents after the first: what a merge brings in.
    fn other_parents(location: &[&str], commit: &str) -> Result<Vec<String>> {
        let mut args: Vec<&str> = location.to_vec();
        let spec = format!("{commit}^@");
        args.extend(["rev-parse", spec.as_str()]);
        Ok(run_git_env(&args, &[])?
            .lines()
            .skip(1)
            .map(ToOwned::to_owned)
            .collect())
    }

    /// The commit `reference` names in the repository at `url`, or `None`
    /// when it has no such ref: what a lease should be on.
    pub fn remote_ref(url: &str, reference: &str, auth: Option<&str>) -> Result<Option<String>> {
        let out = run_git_env(&["ls-remote", "--", url, reference], &auth_env(auth))?;
        Ok(out
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .find(|(_, name)| *name == reference)
            .map(|(commit, _)| commit.to_owned()))
    }

    /// `git <location> fetch <url> <refspecs>`, authenticated like [`Self::push_refs`].
    pub fn fetch_refs(
        location: &[&str],
        url: &str,
        refspecs: &[String],
        auth: Option<&str>,
    ) -> Result<()> {
        Self::fetch_refs_with(location, url, refspecs, auth, &[])
    }

    /// Which of `references` the repository at `url` has, and at what
    /// commit: [`Self::remote_ref`] for several refs in one round trip.
    pub fn remote_refs(
        url: &str,
        references: &[&str],
        auth: Option<&str>,
    ) -> Result<BTreeMap<String, String>> {
        let mut args = vec!["ls-remote", "--", url];
        args.extend(references);
        let out = run_git_env(&args, &auth_env(auth))?;
        Ok(out
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter(|(_, name)| references.contains(name))
            .map(|(commit, name)| (name.to_owned(), commit.to_owned()))
            .collect())
    }

    /// Every one of `fetches` into the repository `location` names, at once
    /// ([`crate::concurrent`]), with their refs moved together: in one
    /// transaction once every fetch has come, or, when one fails, not at
    /// all. Its error is returned (the first, in `fetches`' order) as that
    /// fetch alone would have said it.
    pub fn fetch_together(location: &[&str], fetches: &[Fetch]) -> Result<()> {
        Self::fetch_planned(location, fetches, |fetch| Ok(Some(fetch.clone())))
    }

    /// [`Self::fetch_together`], each fetch first worked out from its job by
    /// `plan` — which may itself ask the remote, as part of the same
    /// concurrent work — or none, by `Ok(None)`.
    ///
    /// Each fetch writes its refs under a namespace of its own, so no two
    /// Git processes ever take the same ref's lock, and the refs that
    /// matter are written by one `update-ref --stdin` afterwards. Objects
    /// need no such care: Git puts each loose object and pack in place by
    /// renaming a file written aside, so fetches into one repository never
    /// meet there. Left where they would go: a refspec with no `+` (its
    /// fast-forward check is Git's, against the ref itself), one with no
    /// destination, and one into the snapshot refs, which the shallow
    /// bookkeeping in [`Self::fetch_refs_with`] reads by name.
    pub fn fetch_planned<T: Sync>(
        location: &[&str],
        jobs: &[T],
        plan: impl Fn(&T) -> Result<Option<Fetch>> + Sync,
    ) -> Result<()> {
        // One fetch has nothing to wait for: its refs go where they belong.
        if let [job] = jobs {
            return match plan(job)? {
                Some(fetch) => {
                    Self::fetch_refs(location, &fetch.url, &fetch.refspecs, fetch.auth.as_deref())
                }
                None => Ok(()),
            };
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let base = format!("{FETCHING_REFS}{}-{nanos}", std::process::id());
        let staged: Vec<Result<Option<Fetched>>> = crate::concurrent::each(
            &jobs.iter().enumerate().collect::<Vec<_>>(),
            |(index, job)| {
                let Some(fetch) = plan(job)? else {
                    return Ok(None);
                };
                let stage = format!("{base}/{index}");
                let moves: Vec<Staged> = fetch
                    .refspecs
                    .iter()
                    .enumerate()
                    .map(|(position, refspec)| Staged::of(refspec, &format!("{stage}/{position}")))
                    .collect();
                let refspecs: Vec<String> =
                    moves.iter().map(|staged| staged.refspec.clone()).collect();
                match Self::fetch_refs(location, &fetch.url, &refspecs, fetch.auth.as_deref()) {
                    Ok(()) => Ok(Some((fetch.url, moves))),
                    Err(error) => Err(Staged::unstage(error, &moves)),
                }
            },
        );
        let mut fetched = Vec::new();
        let mut failed = None;
        for result in staged {
            match result {
                Ok(Some(job)) => fetched.push(job),
                Ok(None) => {}
                Err(error) => {
                    failed.get_or_insert(error);
                }
            }
        }
        if failed.is_none()
            && fetched
                .iter()
                .flat_map(|(_, moves)| moves)
                .all(|staged| staged.moves.is_none())
        {
            return Ok(());
        }
        // Every stage there is: this fetch's, and any another newgit left
        // when it died part way.
        let mut list = location.to_vec();
        list.extend([
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            FETCHING_REFS,
        ]);
        let listing = match run_git_env(&list, &[]) {
            Ok(listing) => listing,
            Err(error) => return Err(failed.unwrap_or(error)),
        };
        let staged_refs: Vec<(&str, &str)> = listing
            .lines()
            .filter_map(|line| line.split_once(' '))
            .collect();
        let ours = format!("{base}/");
        let moved = match failed {
            Some(error) => Err(error),
            None => Self::move_fetched(location, &fetched, &staged_refs, &ours),
        };
        // Then the stages go, on their own: a delete takes `packed-refs.lock`,
        // which a fetch never needs, so its failing (a `gc` holding the lock)
        // leaves them for the next fetch to sweep, and never fails this one.
        let mut sweep = String::new();
        for (commit, staged_ref) in &staged_refs {
            if staged_ref.starts_with(&ours) || stage_abandoned(staged_ref) {
                sweep.push_str(&format!("delete {staged_ref} {commit}\n"));
            }
        }
        if !sweep.is_empty() {
            let mut delete = location.to_vec();
            delete.extend(["update-ref", "--stdin"]);
            let _ = run_git_stdin(&delete, sweep.as_bytes());
        }
        moved
    }

    /// Move each of `fetched`'s refs from its stage (`staged`, all of them
    /// as listed; this fetch's start with `ours`) to where it belongs, in
    /// one transaction of updates alone, so all move or none do. When it
    /// fails (a ref in the way: the remote replaced `foo` by `foo/bar`), the
    /// error is the fetch's whose refs could not move, as that fetch on its
    /// own would have failed.
    fn move_fetched(
        location: &[&str],
        fetched: &[Fetched],
        staged: &[(&str, &str)],
        ours: &str,
    ) -> Result<()> {
        let updates = |moves: &[Staged]| {
            let mut transaction = String::new();
            for (commit, staged_ref) in staged.iter().filter(|(_, name)| name.starts_with(ours)) {
                if let Some(destination) = moves.iter().find_map(|staged| staged.back(staged_ref)) {
                    transaction.push_str(&format!("update {destination} {commit}\n"));
                }
            }
            transaction
        };
        let mut update = location.to_vec();
        update.extend(["update-ref", "--stdin"]);
        let every: Vec<Staged> = fetched
            .iter()
            .flat_map(|(_, moves)| moves.iter().cloned())
            .collect();
        let transaction = updates(&every);
        if transaction.is_empty() {
            return Ok(());
        }
        let Err(error) = run_git_stdin(&update, transaction.as_bytes()) else {
            return Ok(());
        };
        // Which fetch's refs are in the way: each asked alone, prepared and
        // aborted, so nothing is written.
        for (url, moves) in fetched {
            let alone = updates(moves);
            if alone.is_empty() {
                continue;
            }
            let check = format!("start\n{alone}prepare\nabort\n");
            if let Err(NewgitError::SourceCommand { stderr, .. }) =
                run_git_stdin(&update, check.as_bytes())
            {
                let given: Vec<&str> = moves.iter().map(|staged| staged.given.as_str()).collect();
                return Err(Staged::unstage(
                    NewgitError::SourceCommand {
                        command: format!(
                            "git {} fetch -- {url} {}",
                            location.join(" "),
                            given.join(" ")
                        ),
                        stderr,
                    },
                    moves,
                ));
            }
        }
        Err(error)
    }

    /// [`Self::fetch_refs`], with `flags` passed to `git fetch`.
    pub(crate) fn fetch_refs_with(
        location: &[&str],
        url: &str,
        refspecs: &[String],
        auth: Option<&str>,
        flags: &[&str],
    ) -> Result<()> {
        let fetch = |extra: &[&str]| {
            let mut args: Vec<&str> = location.to_vec();
            args.extend(["fetch", "--quiet", "--no-write-fetch-head"]);
            args.extend(flags);
            args.extend(extra);
            args.extend(["--", url]);
            args.extend(refspecs.iter().map(String::as_str));
            run_fetch(&args, &auth_env(auth))
        };
        // Snapshots are shallow on purpose (`crate::snapshots`): deepening
        // them here is how a snapshot clone would end up fetching every
        // history on its next ordinary fetch.
        let left_shallow = crate::snapshots::left_shallow;
        // A whole fetch is by far the fastest way to get a large history
        // (t3code's 365 MiB: five minutes whole, against half an hour in
        // bands), and a dropped one often comes through on a second try. So
        // a dropped fetch is tried whole again, twice, before stepping.
        //
        // A store left shallow by a stepped fetch that stopped part way
        // carries on deepening, even when this fetch went through whole.
        //
        // In a store already shallow, this fetch deepens it, and Git's
        // auto-maintenance, which it detaches afterwards, rewrites `shallow`
        // in the background under whatever comes next: the likeliest place
        // for the collision `--no-auto-maintenance` below avoids (#432). A
        // fetch that deepens takes the stepped-fetch lock, as each band
        // does, so it waits out another stepped fetch, or a `gc`, rather
        // than meet its `shallow.lock`.
        let before = crate::snapshots::shallow_commits(location)?;
        let shallow = left_shallow(location)?;
        // A fetch that left `shallow` as it was, and wrote no snapshot ref,
        // leaves the answer as it was too: asked again, it would be the
        // same `for-each-ref` over the same refs.
        let writes_snapshots = refspecs
            .iter()
            .any(|refspec| writes_under(refspec, crate::snapshots::SNAPSHOT_REFS));
        let left_after = || -> Result<bool> {
            if !writes_snapshots && crate::snapshots::shallow_commits(location)? == before {
                return Ok(shallow);
            }
            left_shallow(location)
        };
        let mut held = if shallow {
            Some(steps_lock(location, None)?)
        } else {
            None
        };
        let opening: &[&str] = if shallow {
            &["--no-auto-maintenance"]
        } else {
            &[]
        };
        let mut tries = WHOLE_FETCH_BACKOFF.iter();
        let mut started = loop {
            match fetch(opening) {
                Ok(()) if !left_after()? => return Ok(()),
                Ok(()) => break true,
                Err(error) if dropped(&error) => match tries.next() {
                    Some(wait) => std::thread::sleep(*wait),
                    None => break false,
                },
                Err(error) => return Err(error),
            }
        };
        // The remote still dropped it: a history too big for it to send at
        // once (Artifacts fails a 365 MiB fetch with an HTTP 500). Fetch the
        // tips first, then deepen band by band until nothing is shallow:
        // each fetch brings only the next band. A band the remote still
        // drops is halved; one that comes grows the next. The bands start
        // wide, because each costs the remote about a minute to compute
        // whatever its size.
        //
        // One stepped fetch in a store at a time: two deepening at once fail
        // with `shallow file has changed since we read it`. Released when
        // dropped, or when the process dies. Whoever held it may have
        // finished the job. A whole fetch into a store that is not shallow
        // needs no lock: Git reads and rewrites `shallow` only for a fetch
        // that deepens.
        //
        // Each band skips Git's auto-maintenance: its repack rewrites
        // `shallow` in the background, under the next band. The next
        // ordinary fetch into the store runs it.
        let _lock = match held.take() {
            Some(lock) => lock,
            None => steps_lock(location, None)?,
        };
        if started && !left_shallow(location)? {
            return Ok(());
        }
        let mut depth: u32 = FIRST_BAND;
        loop {
            let flag = if started {
                format!("--deepen={depth}")
            } else {
                format!("--depth={depth}")
            };
            match fetch(&[&flag, "--no-auto-maintenance"]) {
                Ok(()) => {
                    started = true;
                    if !left_shallow(location)? {
                        return Ok(());
                    }
                    depth = (depth * 2).min(4 * FIRST_BAND);
                }
                Err(error) if dropped(&error) && depth > 1 => depth /= 2,
                Err(error) => return Err(error),
            }
        }
    }

    /// Fetch exactly `commits` from `url`, each one commit deep, each to
    /// `<prefix><commit>`, and return those the remote refused.
    ///
    /// The store this fetches into stays shallow on purpose, so it must
    /// never see [`Self::fetch_refs`], which takes a shallow store for a
    /// stepped fetch that stopped part way and deepens it to the end.
    ///
    /// `--depth` also makes Git ask the remote even for a commit the store
    /// holds already, where a plain fetch would see the object and ask
    /// nothing. So a ref under `prefix` proves `url` has the commit, however
    /// many other repos' commits share the store.
    ///
    /// A refusal does not prove the repo lacks a commit: a remote may hold it
    /// and only serve what a branch names. Only a whole fetch can tell.
    ///
    /// They come in one fetch, so what the commits share comes once. A
    /// fetch the remote dropped or refused is halved, down to one commit,
    /// which is what finds the commit it refused. Anything else (a password
    /// it will not take, a repo that is not there) is the same for every
    /// commit, so it is returned at once.
    pub fn fetch_snapshots(
        location: &[&str],
        url: &str,
        prefix: &str,
        commits: &[String],
        auth: Option<&str>,
    ) -> Result<Vec<String>> {
        let mut absent = Vec::new();
        for batch in commits.chunks(SNAPSHOT_BATCH) {
            Self::fetch_snapshot_batch(location, url, prefix, batch, auth, &mut absent)?;
        }
        Ok(absent)
    }

    fn fetch_snapshot_batch(
        location: &[&str],
        url: &str,
        prefix: &str,
        commits: &[String],
        auth: Option<&str>,
        absent: &mut Vec<String>,
    ) -> Result<()> {
        let refspecs: Vec<String> = commits
            .iter()
            .map(|commit| format!("+{commit}:{prefix}{commit}"))
            .collect();
        let fetch = || {
            let mut args: Vec<&str> = location.to_vec();
            args.extend([
                "fetch",
                "--quiet",
                "--no-write-fetch-head",
                "--no-tags",
                "--depth=1",
                "--",
                url,
            ]);
            args.extend(refspecs.iter().map(String::as_str));
            run_fetch(&args, &auth_env(auth))
        };
        if let [commit] = commits {
            let mut tries = WHOLE_FETCH_BACKOFF.iter();
            loop {
                match fetch() {
                    Ok(()) => return Ok(()),
                    Err(error) if not_there(&error) => {
                        absent.push(commit.clone());
                        return Ok(());
                    }
                    Err(error) if dropped(&error) => match tries.next() {
                        Some(wait) => std::thread::sleep(*wait),
                        None => return Err(error),
                    },
                    Err(error) => return Err(error),
                }
            }
        }
        match fetch() {
            Ok(()) => Ok(()),
            Err(error) if dropped(&error) || not_there(&error) => {
                let (left, right) = commits.split_at(commits.len() / 2);
                Self::fetch_snapshot_batch(location, url, prefix, left, auth, absent)?;
                Self::fetch_snapshot_batch(location, url, prefix, right, auth, absent)
            }
            Err(error) => Err(error),
        }
    }
}

/// Who a commit newgit makes on nobody's behalf says made it: the merge of
/// a pull with an export target, or an endpoint's `Merge main from github`.
pub const NEWGIT_NAME: &str = "newgit";
pub const NEWGIT_EMAIL: &str = "newgit@localhost";

/// Environment setting Git `config` for one command, after whatever
/// `GIT_CONFIG_COUNT` entries the caller's environment already sets, so
/// those still apply.
pub fn config_env(config: &[(&str, &str)]) -> Vec<(String, String)> {
    config_env_after(std::env::var("GIT_CONFIG_COUNT").ok().as_deref(), config)
}

/// [`config_env`] after `count`, the caller's `GIT_CONFIG_COUNT`.
fn config_env_after(count: Option<&str>, config: &[(&str, &str)]) -> Vec<(String, String)> {
    let first: usize = count
        .and_then(|count| count.trim().parse().ok())
        .unwrap_or(0);
    let mut env = vec![(
        "GIT_CONFIG_COUNT".to_owned(),
        (first + config.len()).to_string(),
    )];
    for (index, (key, value)) in config.iter().enumerate() {
        env.push((
            format!("GIT_CONFIG_KEY_{}", first + index),
            (*key).to_owned(),
        ));
        env.push((
            format!("GIT_CONFIG_VALUE_{}", first + index),
            (*value).to_owned(),
        ));
    }
    env
}

/// Git config for one command, carrying an `Authorization` header. Passed in
/// the environment rather than as `-c` so the password never appears in the
/// process list; the credential helper is cleared so nothing caches it.
pub fn auth_env(auth: Option<&str>) -> Vec<(String, String)> {
    let Some(header) = auth else {
        return Vec::new();
    };
    config_env(&[("http.extraHeader", header), ("credential.helper", "")])
}

/// Where [`GitSource::workspace_use_credential_helper`] records each host
/// whose `useHttpPath` it set where none was: so undoing it removes only
/// that, never one a person set.
const WROTE_USE_HTTP_PATH: &str = "newgit.credentialUseHttpPath";

/// Remove exactly what [`GitSource::workspace_use_credential_helper`]
/// wrote from each `credential.<host>` section whose host is none of
/// `keep`'s and that holds `helper`: `helper` itself, the one empty entry
/// right before it (Git's "forget the helpers before this one"), and
/// `useHttpPath` where newgit recorded writing it. Every other entry stays,
/// in its order: a helper written by hand, an empty entry anywhere else, a
/// `useHttpPath` that was there first, and one from before newgit recorded
/// that (it cannot tell, so it leaves it; with no helper beside it, it asks
/// nothing of anyone).
///
/// All or nothing, as Git writes its config: the edits are made to a copy,
/// and the copy replaces `file` through `<file>.lock`, taken as Git takes
/// it, only if `file` is still what was read. So nothing written by hand is
/// ever lost to a step that failed part way, and a `config.lock` another
/// Git holds leaves `file` as it was.
fn forget_credential_helpers(file: &Utf8Path, keep: &[&str], helper: &str) -> Result<Vec<String>> {
    let keep: Vec<String> = keep.iter().filter_map(|url| credential_host(url)).collect();
    let original = std::fs::read(file).map_err(|source| NewgitError::io(file, source))?;
    let git_config = |path: &Utf8Path, rest: &[&str]| {
        let mut args = vec!["config", "--file", path.as_str()];
        args.extend_from_slice(rest);
        run_git(&args)
    };
    // Nothing matching is an error (status 1): nothing to undo.
    let listed =
        git_config(file, &["-z", "--get-regexp", r"^credential\..+\.helper$"]).unwrap_or_default();
    let mut hosts: Vec<String> = Vec::new();
    for entry in listed.split('\0').filter(|entry| !entry.is_empty()) {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
        let Some(host) = key
            .strip_prefix("credential.")
            .and_then(|rest| rest.strip_suffix(".helper"))
        else {
            continue;
        };
        if value == helper
            && !keep.iter().any(|kept| kept == host)
            && !hosts.iter().any(|known| known == host)
        {
            hosts.push(host.to_owned());
        }
    }
    if hosts.is_empty() {
        return Ok(hosts);
    }

    static EDITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let copy = Utf8PathBuf::from(format!(
        "{file}.newgit-{}-{}",
        std::process::id(),
        EDITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::write(&copy, &original).map_err(|source| NewgitError::io(&copy, source))?;
    let edited = (|| -> Result<()> {
        let wrote_use_http_path =
            git_config(&copy, &["--get-all", WROTE_USE_HTTP_PATH]).unwrap_or_default();
        for host in &hosts {
            let key = format!("credential.{host}.helper");
            // Git keeps the helpers as a list read in order, so the list is
            // written back as it was, less newgit's entries.
            let helpers = git_config(&copy, &["-z", "--get-all", &key]).unwrap_or_default();
            let helpers: Vec<&str> = helpers.split_terminator('\0').collect();
            let mut kept: Vec<&str> = Vec::new();
            let mut previous_kept = false;
            for value in helpers {
                if value == helper {
                    if previous_kept && kept.last() == Some(&"") {
                        kept.pop();
                    }
                    previous_kept = false;
                    continue;
                }
                kept.push(value);
                previous_kept = true;
            }
            git_config(&copy, &["--unset-all", &key])?;
            for value in kept {
                git_config(&copy, &["--add", &key, value])?;
            }
            if wrote_use_http_path.lines().any(|wrote| wrote == host) {
                // Absent (status 5) is fine: someone removed it already.
                let _ = git_config(
                    &copy,
                    &[
                        "--fixed-value",
                        "--unset-all",
                        &format!("credential.{host}.useHttpPath"),
                        "true",
                    ],
                );
                git_config(
                    &copy,
                    &["--fixed-value", "--unset-all", WROTE_USE_HTTP_PATH, host],
                )?;
            }
        }
        replace_config(file, &original, &copy)
    })();
    let _ = std::fs::remove_file(&copy);
    edited.map(|()| hosts)
}

/// Make `file` hold what `edited` holds, as Git replaces a config file:
/// through `<file>.lock`, created only if no one holds it, and renamed over
/// `file` in one step. Refused if `file` is no longer `original`: someone
/// changed it since it was read, and their change is not newgit's to undo.
fn replace_config(file: &Utf8Path, original: &[u8], edited: &Utf8Path) -> Result<()> {
    use std::io::Write as _;
    let lock = Utf8PathBuf::from(format!("{file}.lock"));
    let mut held = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
    {
        Ok(held) => held,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(NewgitError::Unsupported(format!(
                "{file} is being changed by something else ({lock} exists); if no Git is \
                 running there, remove {lock}"
            )));
        }
        Err(source) => return Err(NewgitError::io(&lock, source)),
    };
    let written = (|| -> Result<()> {
        if std::fs::read(file).map_err(|source| NewgitError::io(file, source))? != original {
            return Err(NewgitError::Unsupported(format!(
                "{file} changed while newgit was editing it; run this again"
            )));
        }
        let contents = std::fs::read(edited).map_err(|source| NewgitError::io(edited, source))?;
        held.write_all(&contents)
            .and_then(|()| held.sync_all())
            .map_err(|source| NewgitError::io(&lock, source))?;
        let permissions = std::fs::metadata(file)
            .map_err(|source| NewgitError::io(file, source))?
            .permissions();
        std::fs::set_permissions(&lock, permissions)
            .map_err(|source| NewgitError::io(&lock, source))?;
        std::fs::rename(&lock, file).map_err(|source| NewgitError::io(file, source))
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&lock);
    }
    written
}

/// The `scheme://host[:port]` Git keys credential config on, for an http(s)
/// URL; `None` for anything else (a local path needs no password).
pub fn credential_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let scheme = &url[..url.len() - rest.len()];
    Some(format!("{scheme}{}", rest.split('/').next()?))
}

fn run_git(args: &[&str]) -> Result<String> {
    run_git_env(args, &[])
}

/// The refs under `namespaces` in `repo` whose history contains `rev`.
pub fn refs_containing_in(repo: &Utf8Path, rev: &str, namespaces: &[&str]) -> Result<Vec<String>> {
    let mut args = vec![
        "-C",
        repo.as_str(),
        "for-each-ref",
        "--format=%(refname)",
        "--contains",
        rev,
    ];
    args.extend_from_slice(namespaces);
    Ok(run_git(&args)?
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .filter(|name| !(name.starts_with("refs/remotes/") && name.ends_with("/HEAD")))
        .map(ToOwned::to_owned)
        .collect())
}

/// The user's own Git identity when they have one, so an exported repo looks
/// like their work; a newgit identity only where Git would otherwise refuse
/// to commit at all.
fn export_identity(destination: &Utf8Path) -> Vec<(String, String)> {
    if run_git(&["-C", destination.as_str(), "var", "GIT_COMMITTER_IDENT"]).is_ok() {
        return Vec::new();
    }
    ["AUTHOR", "COMMITTER"]
        .iter()
        .flat_map(|role| {
            [
                (format!("GIT_{role}_NAME"), "newgit".to_owned()),
                (format!("GIT_{role}_EMAIL"), "newgit@localhost".to_owned()),
            ]
        })
        .collect()
}

/// How long a dropped whole fetch waits before each of its retries.
const WHOLE_FETCH_BACKOFF: [std::time::Duration; 2] = [
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(3),
];

/// The commits a stepped fetch asks for first, and deepens by.
const FIRST_BAND: u32 = 2048;

/// The most commits one snapshot fetch asks for: what fits a command line.
const SNAPSHOT_BATCH: usize = 256;

/// Where a push too big for the remote is staged step by step, deleted
/// once the real push lands.
const STAGING_REF: &str = "refs/heads/newgit-staging";

/// Where a source template keeps the refs it carries for workspaces (see
/// [`GitSource::clone_via_template`]), each under its store name.
const TEMPLATE_CARRY_NAMESPACE: &str = "refs/newgit-template";

/// How many times one commit the remote keeps dropping is pushed again, after
/// its large files went ahead, before the push gives up.
const DROPPED_RETRIES: usize = 3;

/// One fetch of [`GitSource::fetch_together`]: `git fetch <url> <refspecs>`,
/// authenticated with `auth` (an `Authorization` header).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetch {
    pub url: String,
    pub refspecs: Vec<String>,
    pub auth: Option<String>,
}

/// Where [`GitSource::fetch_planned`] has each fetch write its refs, under
/// a name of the process's own, until all of them move at once.
pub const FETCHING_REFS: &str = "refs/newgit/fetching/";

/// Whether `staged`, a ref under [`FETCHING_REFS`], is a stage whose
/// newgit is gone: its process died before it swept it.
fn stage_abandoned(staged: &str) -> bool {
    let Some(pid) = staged
        .strip_prefix(FETCHING_REFS)
        .and_then(|rest| rest.split_once('-'))
        .and_then(|(pid, _)| pid.parse::<i32>().ok())
    else {
        return false;
    };
    pid != std::process::id() as i32
        && matches!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
            Err(nix::errno::Errno::ESRCH)
        )
}

/// A fetch of [`GitSource::fetch_planned`] that came: its URL, and its
/// refspecs as staged.
type Fetched = (String, Vec<Staged>);

/// A refspec of [`GitSource::fetch_planned`], and where it really goes.
#[derive(Debug, Clone)]
struct Staged {
    /// What is fetched: into the stage, or (left alone) as given.
    refspec: String,
    given: String,
    /// The stage's ref, or its prefix for a pattern; the destination given.
    moves: Option<(String, String)>,
}

impl Staged {
    fn of(refspec: &str, stage: &str) -> Self {
        let left = || Self {
            refspec: refspec.to_owned(),
            given: refspec.to_owned(),
            moves: None,
        };
        let Some(body) = refspec.strip_prefix('+') else {
            return left();
        };
        let Some((source, destination)) = body.split_once(':') else {
            return left();
        };
        if destination.is_empty() || writes_under(refspec, crate::snapshots::SNAPSHOT_REFS) {
            return left();
        }
        let into = if destination.contains('*') {
            format!("{stage}/*")
        } else {
            stage.to_owned()
        };
        Self {
            refspec: format!("+{source}:{into}"),
            given: refspec.to_owned(),
            moves: Some((stage.to_owned(), destination.to_owned())),
        }
    }

    /// Where `staged`, a ref this wrote, really goes.
    fn back(&self, staged: &str) -> Option<String> {
        let (stage, destination) = self.moves.as_ref()?;
        if !destination.contains('*') {
            return (staged == stage).then(|| destination.clone());
        }
        let matched = staged.strip_prefix(stage.as_str())?.strip_prefix('/')?;
        Some(destination.replacen('*', matched, 1))
    }

    /// `error`, saying the refspecs it was given rather than their stages.
    fn unstage(error: NewgitError, moves: &[Self]) -> NewgitError {
        match error {
            NewgitError::SourceCommand { command, stderr } => {
                // Longest first: stage `…/1` is the start of stage `…/10`.
                let mut moves: Vec<&Self> = moves.iter().collect();
                moves.sort_by_key(|staged| {
                    std::cmp::Reverse(staged.moves.as_ref().map_or(0, |(stage, _)| stage.len()))
                });
                let mut said = command;
                for staged in &moves {
                    said = said.replace(&staged.refspec, &staged.given);
                }
                let mut stderr = stderr;
                for staged in &moves {
                    if let Some((stage, destination)) = &staged.moves {
                        stderr = stderr.replace(stage.as_str(), destination.trim_end_matches("/*"));
                    }
                }
                NewgitError::SourceCommand {
                    command: said,
                    stderr,
                }
            }
            other => other,
        }
    }
}

/// Whether fetching `refspec` may write a ref under `prefix`.
fn writes_under(refspec: &str, prefix: &str) -> bool {
    let Some((_, destination)) = refspec.split_once(':') else {
        return false;
    };
    match destination.split_once('*') {
        Some((fixed, _)) => fixed.starts_with(prefix) || prefix.starts_with(fixed),
        None => destination.starts_with(prefix),
    }
}

/// Where large files are sent ahead of the commit that brings them.
const FILES_REF: &str = "refs/heads/newgit-staging-files";

/// A file this big is sent on its own when a commit carrying it is refused.
const LARGE_FILE: u64 = 4 * 1024 * 1024;

/// Whether the remote dropped a push or a fetch partway (an HTTP 500, a
/// hung-up connection, a pack it never finished), as Artifacts does with a
/// push it will not take or a history too big to send at once.
fn dropped(error: &NewgitError) -> bool {
    let NewgitError::SourceCommand { stderr, .. } = error else {
        return false;
    };
    [
        "HTTP 500",
        // Git over HTTP says it this way: `fatal: unable to access '…': The
        // requested URL returned error: 500`, with `remote: Internal Server
        // Error` before it. Artifacts answers a push it drops so.
        "returned error: 50",
        "Internal Server Error",
        "unexpected disconnect",
        "remote end hung up",
        "receive_pack_failed",
        "expected 'packfile'",
        "early EOF",
        "bad pack header",
    ]
    .iter()
    .any(|sign| stderr.contains(sign))
}

/// `git <args>`, a fetch, run again when it collided with another Git in
/// the same repository, which is only ever a moment's work: fetching is
/// idempotent.
///
/// - `cannot lock ref`: another newgit in the same store (two merges at
///   once, from one project root) moving the same tracking ref.
/// - `shallow file has changed since we read it`, or `shallow.lock` taken:
///   another Git rewriting the store's `shallow` file while this fetch
///   deepens it. Another stepped fetch waits on [`steps_lock`], but Git's
///   own auto-maintenance does not: the `git repack` it detaches after
///   every fetch rewrites `shallow` in a shallow repository. That can take a
///   while in a large store, so these wait longer, up to about ten seconds.
pub(crate) fn run_fetch(args: &[&str], env: &[(String, String)]) -> Result<()> {
    let mut attempt: u32 = 0;
    loop {
        match run_git_env(args, env) {
            Err(NewgitError::SourceCommand { ref stderr, .. })
                if attempt < 10
                    && (stderr.contains("cannot lock ref") || shallow_moved(stderr)) =>
            {
                let base = if shallow_moved(stderr) {
                    50u64 << attempt.min(5)
                } else {
                    20
                };
                attempt += 1;
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.subsec_nanos())
                    .unwrap_or_default();
                std::thread::sleep(std::time::Duration::from_millis(
                    base + u64::from(nanos % 80),
                ));
            }
            other => return other.map(|_| ()),
        }
    }
}

/// Whether Git failed because another Git was rewriting the repository's
/// `shallow` file: in Git's words when it finds the file changed under it,
/// or when it finds the file's lock taken.
fn shallow_moved(stderr: &str) -> bool {
    stderr.contains("shallow file has changed since we read it")
        || stderr.contains("shallow.lock': File exists")
}

/// The lock on stepped fetches into the repository at `location`.
///
/// `waiting`, when given, is said once on stderr if another holds it, before
/// this waits for it.
pub(crate) fn steps_lock(location: &[&str], waiting: Option<&str>) -> Result<std::fs::File> {
    let mut args = location.to_vec();
    args.extend([
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "newgit-steps.lock",
    ]);
    let path = run_git_env(&args, &[])?;
    let path = Utf8Path::new(path.trim());
    let lock = std::fs::File::create(path).map_err(|source| NewgitError::io(path, source))?;
    match lock.try_lock() {
        Ok(()) => {
            crate::git::reads::lock_taken();
            return Ok(lock);
        }
        Err(std::fs::TryLockError::WouldBlock) => {
            if let Some(waiting) = waiting {
                eprintln!("{waiting}");
            }
        }
        Err(std::fs::TryLockError::Error(source)) => return Err(NewgitError::io(path, source)),
    }
    lock.lock()
        .map_err(|source| NewgitError::io(path, source))?;
    crate::git::reads::lock_taken();
    Ok(lock)
}

/// Whether a push may have failed because it came from a shallow repository:
/// the remote objecting to its `shallow` lines, in Git's words or as a request
/// it would not take. A credential or a lease that failed is neither. A 500 is
/// here because it is what a push that is dropped ends as once smaller pushes
/// have failed too, and by then there is nothing left to try.
pub fn refused_shallow(error: &NewgitError) -> bool {
    let NewgitError::SourceCommand { stderr, .. } = error else {
        return false;
    };
    [
        "shallow",
        "protocol error",
        "bad line length",
        "HTTP 400",
        "HTTP 415",
        "HTTP 422",
        "HTTP 500",
        "HTTP 501",
    ]
    .iter()
    .any(|sign| stderr.contains(sign))
}

/// Whether the remote refused to serve a commit by id: it has none, or will
/// not say. Anything else is a failure, not an answer: a pin left out of a
/// view stays out of it for as long as the view is cached.
fn not_there(error: &NewgitError) -> bool {
    let NewgitError::SourceCommand { stderr, .. } = error else {
        return false;
    };
    [
        "not our ref",
        "couldn't find remote ref",
        "unadvertised object",
    ]
    .iter()
    .any(|sign| stderr.contains(sign))
}

/// When the remote refused a push for its size, the size and the limit in
/// MiB, as Artifacts reports them (`push is 364.7 MiB, limit is 64.0 MiB`).
/// Either unknown is taken as twice the limit, and 64 MiB.
fn too_large(error: &NewgitError) -> Option<(f64, f64)> {
    let NewgitError::SourceCommand { stderr, .. } = error else {
        return None;
    };
    let at = stderr.find("request_too_large")?;
    let rest = &stderr[at..];
    let number = |after: &str| -> Option<f64> {
        rest.split(after)
            .nth(1)?
            .split(" MiB")
            .next()?
            .trim()
            .parse()
            .ok()
    };
    let limit = number("limit is ").unwrap_or(64.0);
    let size = number("push is ").unwrap_or(limit * 2.0);
    Some((size, limit))
}

/// `git <args>` with `input` on its stdin; its stdout, trimmed.
fn run_git_input(args: &[&str], input: &str) -> Result<String> {
    run_git_input_env(args, input, &[])
}

/// [`run_git_input`], with `env` set for it.
fn run_git_input_env(args: &[&str], input: &str, env: &[(String, String)]) -> Result<String> {
    use std::io::Write as _;
    let mut child = crate::git::command()
        .args(args)
        .envs(env.iter().map(|(key, value)| (key, value)))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|source| spawn_error(args, &source))?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let writing = std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input.as_bytes()));
        let output = child.wait_with_output();
        (writer.join(), output)
    });
    let output = writing.1.map_err(|source| spawn_error(args, &source))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        Err(NewgitError::SourceCommand {
            command: format!("git {}", args.join(" ")),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

/// A real merge of two commits in `repo`, by `git merge-tree`: the merge
/// commit, made with `env` (who, and when, for a merge nobody's Git config
/// signs for it), or the files that conflict.
pub fn merge_commits(
    repo: &Utf8Path,
    ours: &str,
    theirs: &str,
    message: &str,
    env: &[(String, String)],
) -> Result<std::result::Result<String, Vec<String>>> {
    let output = crate::git::command()
        .arg("-C")
        .arg(repo.as_str())
        .args([
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            // NUL-separated, so a conflicted name comes back as it is called
            // rather than as Git quotes it (`"r\303\251sum\303\251"`).
            "-z",
            ours,
            theirs,
        ])
        .output()
        .map_err(|source| NewgitError::io(repo, source))?;
    let mut fields = output
        .stdout
        .split(|&byte| byte == 0)
        .filter(|field| !field.is_empty())
        .map(|field| String::from_utf8_lossy(field).into_owned());
    let tree = fields.next().unwrap_or_default();
    match output.status.code() {
        Some(0) => {}
        Some(1) => {
            let mut files: Vec<String> = fields.collect();
            files.dedup();
            return Ok(Err(files));
        }
        _ => {
            return Err(NewgitError::SourceCommand {
                command: format!("git merge-tree --write-tree {ours} {theirs}"),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
    }
    let commit = run_git_env(
        &[
            "-C",
            repo.as_str(),
            "commit-tree",
            &tree,
            "-p",
            ours,
            "-p",
            theirs,
            "-m",
            message,
        ],
        env,
    )?;
    Ok(Ok(commit.trim().to_owned()))
}

pub fn run_git_env(args: &[&str], env: &[(String, String)]) -> Result<String> {
    crate::git::note_maintenance(args);
    let output = crate::git::command()
        .args(args)
        .envs(env.iter().map(|(key, value)| (key, value)))
        .output()
        .map_err(|source| spawn_error(args, &source))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        Err(NewgitError::SourceCommand {
            command: format!("git {}", args.join(" ")),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

/// `git <args>` with `input` on its standard input; its output, trimmed.
pub fn run_git_stdin(args: &[&str], input: &[u8]) -> Result<String> {
    use std::io::Write as _;
    let mut child = crate::git::command()
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|source| spawn_error(args, &source))?;
    {
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin
            .write_all(input)
            .map_err(|source| spawn_error(args, &source))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|source| spawn_error(args, &source))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        Err(NewgitError::SourceCommand {
            command: format!("git {}", args.join(" ")),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

/// Make a fresh checkout's index trust every file it records.
///
/// Git cannot tell a file written in the same second as its index from one
/// edited just after, so it records those entries as unverified and hashes
/// them again on its next look. A full checkout writes thousands of files in
/// its last second; on T3 Code that cost every workspace cloned from a new
/// template ~2s on its first `git status`. Refreshing once the clock has
/// moved past the index's second hashes them now, once, and records them
/// as clean. A later checkout of the template only rewrites the files that
/// changed, so this is only worth doing when it is created.
fn settle_index(repo: &Utf8Path) -> Result<()> {
    let index = repo.join(".git/index");
    let written = std::fs::metadata(&index)
        .and_then(|meta| meta.modified())
        .map_err(|source| NewgitError::io(&index, source))?;
    let second = |time: std::time::SystemTime| {
        time.duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0)
    };
    while second(std::time::SystemTime::now()) <= second(written) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    run_git(&["-C", repo.as_str(), "update-index", "-q", "--refresh"]).map(|_| ())
}

/// Set `repo`'s sparse-checkout patterns, before anything is checked out.
fn set_sparse(repo: &Utf8Path, patterns: &[String]) -> Result<()> {
    if patterns.is_empty() {
        return Ok(());
    }
    let mut args = vec!["-C", repo.as_str(), "sparse-checkout", "set", "--no-cone"];
    args.extend(patterns.iter().map(String::as_str));
    run_git(&args).map(|_| ())
}

/// Whether two existing directories are on the same filesystem.
pub(crate) fn same_device(a: &Utf8Path, b: &Utf8Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let device = |path: &Utf8Path| {
        std::fs::metadata(path)
            .map(|meta| meta.dev())
            .map_err(|source| NewgitError::io(path, source))
    };
    Ok(device(a)? == device(b)?)
}

/// Clone a whole directory tree in one call: `clonefile(2)` on macOS.
#[cfg(target_os = "macos")]
pub(crate) fn clone_dir(source: &Utf8Path, destination: &Utf8Path) -> std::io::Result<()> {
    reflink_copy::reflink(source, destination)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn clone_dir(_source: &Utf8Path, _destination: &Utf8Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

fn spawn_error(args: &[&str], source: &std::io::Error) -> NewgitError {
    NewgitError::SourceCommand {
        command: format!("git {}", args.join(" ")),
        stderr: source.to_string(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn config_env_extends_the_callers_git_config_count() {
        let pairs = |env: Vec<(String, String)>| {
            env.into_iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            pairs(super::config_env_after(
                None,
                &[("commit.gpgSign", "false")]
            )),
            [
                "GIT_CONFIG_COUNT=1",
                "GIT_CONFIG_KEY_0=commit.gpgSign",
                "GIT_CONFIG_VALUE_0=false"
            ]
        );
        assert_eq!(
            pairs(super::config_env_after(
                Some("2"),
                &[("commit.gpgSign", "false")]
            )),
            [
                "GIT_CONFIG_COUNT=3",
                "GIT_CONFIG_KEY_2=commit.gpgSign",
                "GIT_CONFIG_VALUE_2=false"
            ]
        );
    }

    use super::RefUpdate;

    fn git_failed(stderr: &str) -> crate::NewgitError {
        crate::NewgitError::SourceCommand {
            command: "git push".to_owned(),
            stderr: stderr.to_owned(),
        }
    }

    /// What Git printed when Artifacts dropped a step of the `t3code` copy,
    /// 43 minutes in: a drop, so a smaller step, not the end of the copy.
    #[test]
    fn a_500_over_http_is_a_drop() {
        assert!(super::dropped(&git_failed(
            "remote: Internal Server Error\nfatal: unable to access \
             'https://example.artifacts.cloudflare.net/git/x.git/': The requested URL \
             returned error: 500"
        )));
        assert!(super::dropped(&git_failed(
            "fatal: unable to access 'https://x/': The requested URL returned error: 503"
        )));
        assert!(!super::dropped(&git_failed(
            "fatal: unable to access 'https://x/': The requested URL returned error: 403"
        )));
    }

    #[test]
    fn ref_update_reads_zero_ids_as_absent() {
        let zeros = "0".repeat(40);
        let created = RefUpdate::parse(&format!("{zeros} abc refs/heads/x")).expect("parses");
        assert_eq!((created.old, created.new.as_deref()), (None, Some("abc")));
        let deleted = RefUpdate::parse(&format!("abc {zeros} refs/heads/x")).expect("parses");
        assert_eq!((deleted.old.as_deref(), deleted.new), (Some("abc"), None));
    }

    #[test]
    fn a_staged_refspec_goes_back_where_it_was_given() {
        let stage = "refs/newgit/fetching/1-2/0/1";
        let pattern = super::Staged::of("+refs/heads/*:refs/newgit/remote/root/*", stage);
        assert_eq!(pattern.refspec, format!("+refs/heads/*:{stage}/*"));
        assert_eq!(
            pattern.back(&format!("{stage}/main")).as_deref(),
            Some("refs/newgit/remote/root/main")
        );
        assert_eq!(pattern.back("refs/newgit/fetching/1-2/0/10/main"), None);
        let exact = super::Staged::of("+refs/heads/main:refs/x/main", stage);
        assert_eq!(exact.back(stage).as_deref(), Some("refs/x/main"));
        // Left as given: Git's own check for a fast-forward, no destination,
        // and the snapshots the shallow bookkeeping reads by name.
        for given in [
            "refs/heads/main:refs/x/main",
            "+refs/heads/main",
            "+abc:refs/newgit/snapshots/root/abc",
        ] {
            let left = super::Staged::of(given, stage);
            assert_eq!((left.refspec.as_str(), left.moves.is_none()), (given, true));
        }
    }

    #[test]
    fn a_staged_fetch_fails_saying_what_it_was_given() {
        let one = super::Staged::of("+refs/heads/a:refs/x/a", "refs/newgit/fetching/1-2/0/1");
        let ten = super::Staged::of("+refs/heads/a:refs/x/b", "refs/newgit/fetching/1-2/0/10");
        let error = crate::NewgitError::SourceCommand {
            command: format!("git fetch -- url {} {}", one.refspec, ten.refspec),
            stderr: "cannot lock ref 'refs/newgit/fetching/1-2/0/10'".to_owned(),
        };
        match super::Staged::unstage(error, &[one, ten]) {
            crate::NewgitError::SourceCommand { command, stderr } => {
                assert_eq!(
                    command,
                    "git fetch -- url +refs/heads/a:refs/x/a +refs/heads/a:refs/x/b"
                );
                assert_eq!(stderr, "cannot lock ref 'refs/x/b'");
            }
            other => panic!("{other:?}"),
        }
    }
}
