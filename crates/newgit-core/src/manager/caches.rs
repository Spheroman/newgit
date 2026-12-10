//! Build caches across a project's workspaces ([`crate::caches`]): filled
//! when a workspace is made, and the last copy kept when one goes.

use super::*;
use crate::caches::{CacheChange, CacheWhat};

impl BranchManager {
    /// Clone into `branch`'s new workspace the caches it lacks, from the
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
        let produced: Vec<Utf8PathBuf> = self
            .resources
            .iter()
            .flat_map(|definition| definition.identity_produces().iter().cloned())
            .collect();
        crate::caches::seed(
            &branch.workspace_path,
            &siblings,
            &self.store.cache_store(),
            &produced,
        )
    }

    /// The caches `paths` of `branch`, now under `root` (its workspace, or
    /// where an eviction moved it), as they go: each one no other workspace
    /// of the project holds is moved into the cache store, over an older
    /// copy there, so the project never throws away its last one. The rest
    /// are left to be deleted with `root`.
    pub(super) fn put_away_caches(
        &self,
        branch: &BranchInstance,
        root: &Utf8Path,
        paths: &[Utf8PathBuf],
    ) -> Vec<CacheChange> {
        if paths.is_empty() {
            return Vec::new();
        }
        let others: Vec<Utf8PathBuf> = self
            .store
            .load_branches()
            .unwrap_or_default()
            .into_iter()
            .filter(|other| other.slug != branch.slug)
            .map(|other| other.workspace_path)
            .collect();
        let store = self.store.cache_store();
        paths
            .iter()
            .map(|path| {
                let held = others
                    .iter()
                    .any(|other| crate::caches::is_cache(&other.join(path)));
                let from = root.join(path);
                let stored = !held
                    && crate::caches::seedable(&from)
                    && (|| {
                        let to = store.join(path);
                        crate::evict::delete_tree(&to)?;
                        if let Some(parent) = to.parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        std::fs::rename(&from, &to)
                    })()
                    .is_ok();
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
}
