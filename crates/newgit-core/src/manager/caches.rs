//! Seeding a workspace's build caches from the project's other workspaces
//! ([`crate::caches`]), which `spawn` and `start` leave running in the
//! background.

use super::*;

impl BranchManager {
    /// Clone into `instance`'s workspace, copy-on-write, each build cache
    /// (an ignored directory holding a `CACHEDIR.TAG`) another instance of
    /// the project has and it lacks, from the copy modified most recently.
    /// Never a full copy, and never over what is there: see
    /// [`crate::caches::seed`]. What happened comes back a line per cache,
    /// for [`Self::seed_caches_log`]. An evicted instance gets nothing.
    pub fn seed_caches(&self, instance: &str) -> Result<Vec<String>> {
        let branch = self.store.find_branch(instance)?;
        if branch.evicted.is_some() {
            return Ok(Vec::new());
        }
        let siblings: Vec<Utf8PathBuf> = self
            .store
            .load_branches()?
            .into_iter()
            .filter(|other| other.slug != branch.slug)
            .map(|other| other.workspace_path)
            .collect();
        let at = Utc::now().format("%Y-%m-%dT%H:%M:%SZ");
        Ok(crate::caches::seed(&branch.workspace_path, &siblings)
            .into_iter()
            .map(|line| format!("{at} {}: {line}", branch.name))
            .collect())
    }

    /// Where `seed_caches` for `branch` is logged.
    pub fn seed_caches_log(&self, branch: &BranchInstance) -> Utf8PathBuf {
        self.store
            .paths()
            .logs
            .join(&branch.slug)
            .join("caches.log")
    }
}
