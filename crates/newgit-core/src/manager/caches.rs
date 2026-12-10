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
        if paths.is_empty() {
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
            .filter(|other| other != root)
            .collect();
        paths
            .iter()
            .map(|path| {
                let held = workspaces
                    .iter()
                    .any(|other| crate::caches::is_cache(&other.join(path)));
                let from = root.join(path);
                let stored =
                    !held && crate::caches::seedable(&from) && store.put(path, &from).is_ok();
                CacheChange {
                    path: path.clone(),
                    what: if stored {
                        CacheWhat::Stored
                    } else {
                        CacheWhat::Dropped
                    },
                }
            })
            .collect()
    }

    /// The caches in `root`, a workspace moved aside and about to be
    /// deleted (an eviction or a remove a crash cut short), put away as
    /// [`Self::put_away_caches`] does. Found again, since what the
    /// interrupted command found is gone with it.
    pub(super) fn recover_caches(&self, root: &Utf8Path) -> Vec<CacheChange> {
        let found = self
            .with_not_caches(|rules| crate::caches::find(root, rules))
            .unwrap_or_default();
        self.put_away_caches(root, &found)
    }
}
