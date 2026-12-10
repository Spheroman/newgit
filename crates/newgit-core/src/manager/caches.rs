//! Build caches across a project's workspaces ([`crate::caches`]): filled
//! when a workspace is made, and the last copy kept when one goes.

use super::*;
use crate::caches::{CacheChange, CacheStore, CacheWhat, NotCaches};

impl BranchManager {
    /// The project's cache store, and the lock in `.newgit/local/` that
    /// every change to it is made under.
    pub(super) fn cache_store(&self) -> CacheStore {
        CacheStore::new(
            self.store.cache_store(),
            self.store
                .paths()
                .project_root
                .join(".newgit/local/caches.lock"),
        )
    }

    /// Run `with` on what is never a cache in this project: the trees
    /// resources build, and every tracker's content but `root`'s.
    pub(super) fn with_not_caches<T>(&self, with: impl FnOnce(&NotCaches<'_>) -> T) -> T {
        let built: Vec<Utf8PathBuf> = self
            .resources
            .iter()
            .flat_map(|definition| definition.identity_produces().iter().cloned())
            .collect();
        let trackers = self.all_definitions();
        with(&NotCaches {
            built: &built,
            trackers: &trackers,
        })
    }

    /// Put into `branch`'s new workspace the caches it lacks, from the
    /// project's other workspaces and its cache store. Before anything is
    /// started there.
    pub(super) fn seed_caches(&self, branch: &BranchInstance) -> Vec<CacheChange> {
        let siblings: Vec<Utf8PathBuf> = self
            .store
            .load_branches()
            .unwrap_or_default()
            .into_iter()
            .filter(|other| other.slug != branch.slug && other.evicted.is_none())
            .map(|other| other.workspace_path)
            .collect();
        self.with_not_caches(|rules| {
            crate::caches::seed(
                &branch.workspace_path,
                &siblings,
                &self.cache_store(),
                rules,
            )
        })
    }

    /// The caches `paths` of a workspace that has already been moved aside
    /// to `root`, as they go: under the cache store's lock, each one no
    /// workspace of the project holds is moved into the store, so the
    /// project never throws away its last copy. The rest are left to be
    /// deleted with `root`. Deciding only once this copy is out of its
    /// workspace's path, and under the lock, is what keeps two at once
    /// (two removes, an eviction and a remove) from each counting on the
    /// other's.
    pub(super) fn put_away_caches(
        &self,
        root: &Utf8Path,
        paths: &[Utf8PathBuf],
    ) -> Vec<CacheChange> {
        let items: Vec<(Utf8PathBuf, Utf8PathBuf)> = paths
            .iter()
            .map(|path| (path.clone(), root.join(path)))
            .collect();
        self.put_away(root, &items)
    }

    /// [`Self::put_away_caches`] for caches given as (path in a workspace,
    /// where the copy is now), all from under `root`.
    pub(super) fn put_away(
        &self,
        root: &Utf8Path,
        items: &[(Utf8PathBuf, Utf8PathBuf)],
    ) -> Vec<CacheChange> {
        if items.is_empty() {
            return Vec::new();
        }
        let store = self.cache_store();
        // Without the lock the decision is the same, only open to a race.
        let _lock = store.lock().ok();
        let workspaces: Vec<Utf8PathBuf> = self
            .store
            .load_branches()
            .unwrap_or_default()
            .into_iter()
            .map(|other| other.workspace_path)
            // `root` is a workspace's own path when an interrupted
            // `start` left its copy there ([`Self::recover_caches`]).
            .filter(|other| other != root)
            .collect();
        items
            .iter()
            .map(|(path, from)| {
                let held = workspaces
                    .iter()
                    .any(|other| crate::caches::is_cache(&other.join(path)));
                let put = if held {
                    Err(crate::caches::HELD_ELSEWHERE.to_owned())
                } else if !crate::caches::seedable(from) {
                    Err("a venv names its own path, so it is never stored".to_owned())
                } else {
                    store.put(path, from)
                };
                CacheChange {
                    path: path.clone(),
                    what: match put {
                        Ok(()) => CacheWhat::Stored,
                        Err(why) => CacheWhat::Dropped { why },
                    },
                }
            })
            .collect()
    }

    /// The caches of `root`, which is about to be saved aside, put away
    /// ([`Self::recover_caches`]); and those dropped because another copy is
    /// kept deleted from it, so the saved copy holds only what is the
    /// user's.
    pub(super) fn recover_caches_before_saving(&self, root: &Utf8Path) -> Vec<CacheChange> {
        let changes = self.recover_caches(root);
        for change in &changes {
            if let CacheWhat::Dropped { why } = &change.what
                && (why == crate::caches::HELD_ELSEWHERE || why == crate::caches::ALREADY_STORED)
            {
                let _ = crate::evict::delete_tree(&root.join(&change.path));
            }
        }
        changes
    }

    /// The clone a seeding cut short left in `dir` (`.<workspace>.seeding`,
    /// marked), put away as a last copy would be, before `dir` is deleted.
    pub(super) fn recover_seeding_clone(&self, dir: &Utf8Path) {
        let Ok(path) = std::fs::read_to_string(dir.join(crate::caches::SEEDING_MARKER)) else {
            return;
        };
        let path = Utf8PathBuf::from(path.trim());
        let clone = dir.join("clone");
        if path.as_str().is_empty() || path.is_absolute() || !crate::caches::is_cache(&clone) {
            return;
        }
        self.put_away(dir, &[(path, clone)]);
    }

    /// The caches in `root`, put away as [`Self::put_away_caches`] does,
    /// before `root` is deleted or saved aside: a workspace an eviction or
    /// a remove moved aside and was cut short before deleting, or one an
    /// interrupted or failed `start` left at its path, with the store's
    /// copy moved in. Found again, since what the command that was cut
    /// short found is gone with it.
    pub(super) fn recover_caches(&self, root: &Utf8Path) -> Vec<CacheChange> {
        let found = self.with_not_caches(|rules| crate::caches::find(root, rules));
        self.put_away_caches(root, &found)
    }
}
