//! Garbage collection on `newgit serve` (#434; docs/design/serve.md,
//! *Garbage collection*).
//!
//! One background thread runs a pass [`grace`] after the server starts
//! (or [`every`], if that is sooner), so a server restarted more often than
//! [`every`] still collects, and then every [`every`]: the landing log
//! first, then each project's home in turn.
//!
//! - **The landing log** (`<data>/landing.git`) is collected holding the
//!   leader's seat ([`crate::landing::Log::collect`]), so no batch is
//!   written meanwhile, and nothing in it is ever dropped: its
//!   entries are what "state at stamp T" reads.
//! - **A home**: first every merge's landing
//!   (`landing/<login>/<namespace>.git`) with no ref left in it and not
//!   opened lately ([`grace`]) is removed, under that landing's own lock
//!   alone. A merge writes into its landing only by opening it, which makes
//!   one removed again, whole. Then each store, one at a time, holding the
//!   home's root ([`crate::landing::Log::hold`]), so no landing there moves,
//!   copies, or places anything meanwhile, and its compose lock, so no
//!   stored rooted history is being extended into it (that writer skips
//!   objects a store already has, so an old object it reuses would not be
//!   fresh). Both are let go of between stores: a landing there, or a fetch
//!   of a rooted view, waits for one store's `git gc`, never for the whole
//!   home's. The store is collected with `git gc`, which keeps everything
//!   any ref in it reaches (every namespace: trackers, forks, stored rooted
//!   histories), and with `gc.recentObjectsHook` naming what the landings
//!   left still reach through it: a landing borrows its store's objects
//!   (its alternates), and its commits' history may be there only. A
//!   landing with a ref that borrows from no store of the home refuses the
//!   home's collection. A ref's earlier values (its reflog) are kept for
//!   [`grace`], then dropped. Objects nothing reaches go once they are older
//!   than [`grace`]: a push, a fork's start, or a merge writes objects
//!   before a ref names them, outside the root's lock, and Git keeps fresh
//!   ones for exactly that.
//! - **Every home on disk**, not only those with a `projects` row: a
//!   directory under `homes/` that is no project's (one deleted whose
//!   directory stayed, or one an interrupted migration left) is collected
//!   like any home and named in `GET /v1/serve/status`, never removed. What
//!   is in it may be all that is left of something, and only an operator
//!   can say it is not (#470).
//! - **The endpoint's cache** (`<data>/endpoint/<owner>/<project>/`, the
//!   per-fetch composer's stores and the views it composed) is emptied,
//!   not collected: every one of it is made again from the home's stores
//!   by the next fetch that needs it, and a per-fetch composition walks the
//!   whole history whatever is cached. Emptied holding the project's
//!   compose lock, so no composition is half-way through it, and keeping
//!   each view a fetch is being served from (#469).
//!
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};

use crate::App;
use crate::db;
use crate::error::{ApiResult, HttpError};
use crate::names::parse_project_key;
use crate::repos;

/// How often a pass runs: `NEWGIT_SERVE_GC_EVERY_SECONDS`, six hours by
/// default; `0` runs none.
pub fn every() -> Option<Duration> {
    let seconds = std::env::var("NEWGIT_SERVE_GC_EVERY_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(6 * 60 * 60);
    (seconds > 0).then(|| Duration::from_secs(seconds))
}

/// How long anything written is kept whatever reaches it, and how long a
/// merge's landing opened stays: `NEWGIT_SERVE_GC_GRACE_SECONDS`, an hour
/// by default. Longer than any push, upload, or extension takes to name
/// what it wrote.
pub fn grace() -> Duration {
    Duration::from_secs(
        std::env::var("NEWGIT_SERVE_GC_GRACE_SECONDS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(60 * 60),
    )
}

/// What one pass did, as `GET /v1/serve/status` says it.
#[derive(Debug, Clone, Default)]
pub struct Pass {
    pub started: String,
    pub finished: String,
    /// Stores collected, across every home.
    pub stores: usize,
    /// Merges' landings removed.
    pub landings_removed: usize,
    /// Projects whose endpoint cache was emptied.
    pub endpoints: usize,
    /// Views in those caches kept because a fetch was being served from
    /// them: emptied at the next pass.
    pub views_serving: usize,
    /// Homes on disk with no `projects` row: collected like any other, and
    /// never removed, so an operator can see them and decide.
    pub orphaned: Vec<String>,
    /// What failed, by home (`landing.git` for the log, `endpoint/<home>`
    /// for an endpoint cache), and why: tried again at the next pass.
    pub failed: BTreeMap<String, String>,
}

/// The collector's record: the last pass, and how many have run.
#[derive(Default)]
pub struct Maintenance {
    last: Mutex<Option<Pass>>,
    pub passes: std::sync::atomic::AtomicU64,
}

impl Maintenance {
    pub fn last(&self) -> Option<Pass> {
        self.last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// What collecting one home did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Collected {
    pub stores: usize,
    pub landings_removed: usize,
    /// Each store whose kept mirror views could not be swept before it was
    /// collected, and why: every one there was removed instead, and the
    /// collection went on.
    pub unswept: Vec<String>,
}

/// What emptying one project's endpoint cache did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Emptied {
    /// Stores, views, and leftovers removed.
    pub removed: usize,
    /// Views kept because a fetch is being served from them.
    pub serving: usize,
}

/// The views of the endpoint's cache a fetch is being served from right
/// now, each counted while its `git upload-pack` runs. A view is taken
/// holding its project's compose lock (`git_http::endpoint`), and the
/// cache is emptied holding it too, so none starts being served while a
/// pass empties its cache.
#[derive(Default, Clone)]
pub struct Serving(Arc<Mutex<HashMap<Utf8PathBuf, usize>>>);

/// A view being served: counted until this is dropped.
pub struct Served {
    serving: Serving,
    view: Utf8PathBuf,
}

impl Serving {
    /// Count `view` as served until what this returns is dropped.
    pub fn start(&self, view: &Utf8Path) -> Served {
        *self.lock().entry(view.to_owned()).or_default() += 1;
        Served {
            serving: self.clone(),
            view: view.to_owned(),
        }
    }

    pub fn has(&self, view: &Utf8Path) -> bool {
        self.lock().contains_key(view)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Utf8PathBuf, usize>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        let mut serving = self.serving.lock();
        if let Some(count) = serving.get_mut(&self.view) {
            *count -= 1;
            if *count == 0 {
                serving.remove(&self.view);
            }
        }
    }
}

/// Start the background thread, unless [`every`] says none: its first pass
/// [`grace`] from now (or [`every`], if sooner), then one every [`every`].
pub fn start(app: &std::sync::Arc<App>) {
    let Some(every) = every() else {
        return;
    };
    let app = app.clone();
    let _ = std::thread::Builder::new()
        .name("maintenance".to_owned())
        .spawn(move || {
            // Not at once: what a merge began before a restart may still be
            // sent within the grace.
            std::thread::sleep(grace().min(every));
            loop {
                run(&app);
                std::thread::sleep(every);
            }
        });
}

/// One pass: the landing log, then every home (each with a `projects`
/// row, and each on disk without one), then every endpoint cache. A home
/// or a cache that fails is said and left for the next pass; the rest go
/// on.
pub fn run(app: &App) -> Pass {
    let mut pass = Pass {
        started: db::now_iso(),
        ..Pass::default()
    };
    if let Err(error) = app.log.collect() {
        eprintln!(
            "newgit serve: collecting the landing log: {}",
            error.cause()
        );
        pass.failed
            .insert("landing.git".to_owned(), error.cause().to_owned());
    }
    let data = &app.config.data;
    // Disk first, then the rows: a project made meanwhile has its row by
    // the time its directory is read here.
    let on_disk = homes_under(&data.join("homes"));
    let rows: BTreeSet<String> = db::project_keys(&app.db.lock())
        .unwrap_or_default()
        .into_iter()
        .collect();
    for home in rows.union(&on_disk) {
        if !rows.contains(home) {
            pass.orphaned.push(home.clone());
        }
        match collect_home(app, home) {
            Ok(collected) => {
                pass.stores += collected.stores;
                pass.landings_removed += collected.landings_removed;
                if !collected.unswept.is_empty() {
                    pass.failed
                        .insert(home.clone(), collected.unswept.join("; "));
                }
            }
            Err(error) => {
                eprintln!(
                    "newgit serve: collecting {home}: {} (tried again at the next pass)",
                    error.cause()
                );
                pass.failed.insert(home.clone(), error.cause().to_owned());
            }
        }
    }
    // A home is listed as no project's only if it still is: one made while
    // this pass ran has its row now, and one removed while it ran is gone.
    if !pass.orphaned.is_empty() {
        let db = app.db.lock();
        pass.orphaned.retain(|home| {
            db::project(&db, home).is_ok_and(|found| found.is_none())
                && data.join("homes").join(home).is_dir()
        });
    }
    for orphan in &pass.orphaned {
        eprintln!(
            "newgit serve: {orphan} is on disk under homes/ but is no project's: \
             collected, and left for an operator to remove"
        );
    }
    for home in homes_under(&data.join("endpoint")) {
        match collect_endpoint(app, &home) {
            Ok(emptied) => {
                pass.endpoints += usize::from(emptied.removed > 0);
                pass.views_serving += emptied.serving;
            }
            Err(error) => {
                eprintln!(
                    "newgit serve: emptying the endpoint cache of {home}: {} \
                     (tried again at the next pass)",
                    error.cause()
                );
                pass.failed
                    .insert(format!("endpoint/{home}"), error.cause().to_owned());
            }
        }
    }
    pass.finished = db::now_iso();
    *app.maintenance
        .last
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(pass.clone());
    app.maintenance
        .passes
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    pass
}

/// Every `<owner>/<project>` directory under `dir` where the server keeps a
/// project's (a project's key, as [`parse_project_key`] spells it), whether
/// or not one has a row.
fn homes_under(dir: &Utf8Path) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let Ok(owners) = dir.read_dir_utf8() else {
        return found;
    };
    for owner in owners.flatten() {
        if !owner.path().is_dir() {
            continue;
        }
        let Ok(projects) = owner.path().read_dir_utf8() else {
            continue;
        };
        for project in projects.flatten() {
            let key = format!("{}/{}", owner.file_name(), project.file_name());
            if project.path().is_dir() && parse_project_key(&key).is_some_and(|id| id.key() == key)
            {
                found.insert(key);
            }
        }
    }
    found
}

/// Empty `home`'s endpoint cache (`<data>/endpoint/<owner>/<project>/`):
/// its stores (`trackers.git`, `snapshots.git`, `compose.git`), every view
/// no fetch is being served from, and anything a stopped composition left.
/// All of it is made again from the home's stores by the next fetch that
/// needs it: to the same ids while every pin in root's history is still in
/// its tracker's store, and without a pin collected since (a purged
/// tracker's) otherwise (serve.md, decision 12). Each entry is renamed
/// aside holding the project's compose lock, which every composition into
/// the cache holds, and which a fetch takes its view under ([`Serving`]);
/// what was set aside is removed after letting go of it, so fetches of the
/// project (rooted ones too) wait for renames, not for deleting a cache's
/// loose objects. A removal that stops part way leaves only `.gone-`
/// names, which nothing composes from and the next pass removes. Never
/// called from an async task.
pub fn collect_endpoint(app: &App, home: &str) -> ApiResult<Emptied> {
    let Some(id) = parse_project_key(home) else {
        return Err(HttpError::internal(format!("`{home}` is not a home")));
    };
    let dir = app
        .config
        .data
        .join("endpoint")
        .join(&id.owner)
        .join(&id.name);
    let compose = app.compose_lock(&id.key());
    let mut emptied = Emptied::default();
    let views = dir.join("views");
    let aside = {
        let _composing = compose.blocking_lock();
        // For the test that fetches while a cache is emptied.
        app.log.wait_while("hold-endpoint-collect");
        let mut aside = Vec::new();
        for entry in entries(&dir) {
            if entry != views {
                aside.extend(set_aside(&entry)?);
                emptied.removed += 1;
            }
        }
        for entry in entries(&views) {
            if app.serving.has(&entry) {
                emptied.serving += 1;
            } else {
                aside.extend(set_aside(&entry)?);
                emptied.removed += 1;
            }
        }
        aside
    };
    for gone in &aside {
        std::fs::remove_dir_all(gone)?;
    }
    // Left empty, the directories go too: a deleted project's never come
    // back. Under the lock again, so one a composition has just made is
    // never removed from under it; whatever is in them stays.
    let _composing = compose.blocking_lock();
    let _ = std::fs::remove_dir(&views);
    let _ = std::fs::remove_dir(&dir);
    Ok(emptied)
}

fn entries(dir: &Utf8Path) -> Vec<Utf8PathBuf> {
    let Ok(read) = dir.read_dir_utf8() else {
        return Vec::new();
    };
    let mut found: Vec<Utf8PathBuf> = read
        .flatten()
        .map(|entry| entry.path().to_owned())
        .collect();
    found.sort();
    found
}

/// Set `path` aside to be removed: a directory renamed out of the way
/// (`.<name>.gone-…`, unless it is one already) and its new path, for the
/// caller to remove; a file removed now.
fn set_aside(path: &Utf8Path) -> ApiResult<Option<Utf8PathBuf>> {
    let name = path.file_name().unwrap_or("entry");
    if !path.is_dir() {
        std::fs::remove_file(path)?;
        return Ok(None);
    }
    if name.starts_with('.') && name.contains(".gone-") {
        return Ok(Some(path.to_owned()));
    }
    let gone = path.with_file_name(format!(".{name}.gone-{}", crate::tokens::random_hex(6)));
    std::fs::rename(path, &gone)?;
    Ok(Some(gone))
}

/// Collect `home`: its merges' landings nothing waits in removed, then
/// each of its stores, one at a time, holding its root and its compose lock
/// while that store is collected and no longer. Never called with the db
/// lock held, nor from an async task.
pub fn collect_home(app: &App, home: &str) -> ApiResult<Collected> {
    collect_home_within(app, home, grace())
}

/// [`collect_home`], keeping what was written within `grace` (and landings
/// opened within it) whatever reaches it.
pub fn collect_home_within(app: &App, home: &str, grace: Duration) -> ApiResult<Collected> {
    let Some(id) = parse_project_key(home) else {
        return Err(HttpError::internal(format!("`{home}` is not a home")));
    };
    let dir = id.dir(&app.config.data);
    let mut collected = Collected::default();
    // No lock but each landing's own: one with a ref in it is never
    // removed, and one opened again is made again, whole.
    for landing in landings(&dir.join("landing")) {
        if repos::remove_landing_if_idle(&landing, grace)? {
            collected.landings_removed += 1;
        }
    }
    let compose = app.compose_lock(home);
    for store in bare_repos(&dir.join("stores")) {
        let _hold = app
            .log
            .hold(app, [home.to_owned()].into(), "garbage collection")?;
        let _composing = compose.blocking_lock();
        // For the test that lands while a home is collected.
        app.log.wait_while("hold-home-collect");
        // Before anything is collected, every kept mirror view here that
        // `main` would not write now goes (`mirror::views::sweep`), whatever
        // the mirror configuration: under the hold, no pin moves meanwhile.
        // One that cannot be judged goes too, a panic judging it included:
        // the collection, and the homes after it, go on, and the pass says
        // so (`/v1/serve/status`).
        let swept = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::mirror::views::sweep_home(app, home, Some(&store))
        }));
        let unswept = match swept {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error.cause().to_owned()),
            Err(panic) => {
                let removed = crate::mirror::views::remove_all(&dir, Some(&store));
                Some(format!(
                    "it panicked: {}{}",
                    crate::mirror::panic_text(&*panic),
                    match removed {
                        Ok(()) => String::new(),
                        Err(error) => format!(", and removing them failed: {}", error.cause()),
                    }
                ))
            }
        };
        if let Some(why) = unswept {
            let said = format!(
                "sweeping the kept mirror views of {store}: {why} (every one there removed)"
            );
            eprintln!("newgit serve: {home}: {said}");
            collected.unswept.push(said);
        }
        // Read under the hold: a tracker's move, which points its landings
        // at its new store, is a landing.
        let borrowers = borrowers(&dir, &store)?;
        collect_store(&dir, &store, &borrowers, grace)?;
        collected.stores += 1;
    }
    Ok(collected)
}

/// The merges' landings in `home` that borrow the objects of `store` (their
/// alternates name its objects directory), compared as canonical paths. A
/// landing with a ref in it that borrows from no store of `home` refuses
/// the collection: what it reaches through its store is not known, and
/// collecting could drop it.
fn borrowers(home: &Utf8Path, store: &Utf8Path) -> ApiResult<Vec<Utf8PathBuf>> {
    let objects = canonical(&store.join("objects"))
        .ok_or_else(|| HttpError::internal(format!("{store} has no objects directory")))?;
    let stores: Vec<Utf8PathBuf> = bare_repos(&home.join("stores"))
        .iter()
        .filter_map(|store| canonical(&store.join("objects")))
        .collect();
    let mut found = Vec::new();
    for landing in landings(&home.join("landing")) {
        let borrowed = borrowed(&landing).and_then(|path| canonical(&path));
        if borrowed.as_ref() == Some(&objects) {
            found.push(landing);
        } else if borrowed.is_none_or(|path| !stores.contains(&path)) && has_refs(&landing)? {
            return Err(HttpError::internal(format!(
                "the landing {landing} borrows from no store here, so none is collected"
            )));
        }
    }
    Ok(found)
}

fn canonical(path: &Utf8Path) -> Option<Utf8PathBuf> {
    path.canonicalize_utf8().ok()
}

fn has_refs(landing: &Utf8Path) -> ApiResult<bool> {
    Ok(!landing_tips(landing)?.is_empty())
}

/// `git gc` in the store at `store`, keeping what `borrowers` (merges'
/// landings whose alternates are this store) still reach through it, and
/// dropping what nothing reaches once it is older than `grace`. A ref's
/// earlier values (its reflog) are kept for `grace` too, and no longer: a
/// commit a force push left behind goes with everything else nothing
/// reaches.
fn collect_store(
    home: &Utf8Path,
    store: &Utf8Path,
    borrowers: &[Utf8PathBuf],
    grace: Duration,
) -> ApiResult<()> {
    let mut keep = String::new();
    for landing in borrowers {
        keep.push_str(&reached_through(landing)?);
    }
    // Never `--prune=now`: Git takes that to mean `repack -a`, which drops
    // every packed object no ref reaches and asks no hook. Any other expiry
    // writes a cruft pack, which keeps what the hook names.
    let expiry = format!("{}.seconds.ago", grace.as_secs());
    let prune = format!("--prune={expiry}");
    let mut command = repos::git_command(store);
    command.args([
        "-c",
        &format!("gc.reflogExpire={expiry}"),
        "-c",
        &format!("gc.reflogExpireUnreachable={expiry}"),
    ]);
    // Written beside the stores, never in one, and removed after.
    let keep_file = home.join(format!(".gc-keep-{}", crate::tokens::random_hex(6)));
    if !keep.is_empty() {
        std::fs::write(&keep_file, &keep)?;
        command
            .args(["-c", "gc.recentObjectsHook=cat \"$NEWGIT_GC_KEEP\""])
            .env("NEWGIT_GC_KEEP", keep_file.as_str());
    }
    let output = command
        .args(["gc", "--quiet", &prune])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .output();
    let _ = std::fs::remove_file(&keep_file);
    let output = output?;
    if !output.status.success() {
        return Err(HttpError::internal(format!(
            "git gc in {store}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

/// The commits the landing at `landing` holds for merges
/// (`refs/newgit/landing/*`).
fn landing_tips(landing: &Utf8Path) -> ApiResult<Vec<String>> {
    let output = repos::git(
        landing,
        &[
            "for-each-ref",
            "--format=%(objectname)",
            "refs/newgit/landing/",
        ],
    )?;
    if !output.status.success() {
        return Err(HttpError::internal(format!(
            "reading the refs of {landing}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect())
}

/// Every object the landing at `landing` reaches that its store's branches
/// (its alternate refs) do not, one id a line: the merge's own objects,
/// which are in the landing, and any of the store's that only it still
/// reaches. One missing already (a ref left on a commit whose history went)
/// is passed over, so what is there is still kept and the store is still
/// collected.
fn reached_through(landing: &Utf8Path) -> ApiResult<String> {
    let tips = landing_tips(landing)?;
    if tips.is_empty() {
        return Ok(String::new());
    }
    let mut args = vec!["rev-list", "--objects", "--missing=allow-any"];
    args.extend(tips.iter().map(String::as_str));
    args.extend(["--not", "--alternate-refs"]);
    let output = repos::git(landing, &args)?;
    if !output.status.success() {
        return Err(HttpError::internal(format!(
            "what {landing} reaches cannot be read, so its store is not collected: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let mut ids = String::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some(id) = line.split_whitespace().next() {
            ids.push_str(id);
            ids.push('\n');
        }
    }
    Ok(ids)
}

/// The objects directory the landing at `dir` borrows, as its alternates
/// name it (a relative one is relative to its own objects directory, as Git
/// reads it).
fn borrowed(dir: &Utf8Path) -> Option<Utf8PathBuf> {
    let text = std::fs::read_to_string(dir.join("objects/info/alternates")).ok()?;
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| dir.join("objects").join(line))
}

/// Every merge's landing under `dir` (`<login>/<namespace>.git`).
fn landings(dir: &Utf8Path) -> Vec<Utf8PathBuf> {
    bare_repos(dir)
}

/// Every bare repository under `dir`, at any depth, skipping ones being
/// removed (`.<name>.gone-…`).
fn bare_repos(dir: &Utf8Path) -> Vec<Utf8PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_owned()];
    while let Some(dir) = stack.pop() {
        if repos::store_exists(&dir) {
            found.push(dir);
            continue;
        }
        let Ok(entries) = dir.read_dir_utf8() else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.path().is_dir() && !entry.file_name().starts_with('.') {
                stack.push(entry.path().to_owned());
            }
        }
    }
    found.sort();
    found
}
