//! A linked project moving to another remote (#494): `newgit remote add
//! --url <other>`. The move carries what this machine has — the project
//! root's history, published to the new remote as a first publication — and
//! reads nothing from the old remote. What only the old remote has stays
//! there.
//!
//! What this machine remembers of any other remote (instances registered
//! there, their tokens, Git's credential config for its host) is forgotten,
//! so no remote's credentials are ever sent to another. That is judged from
//! each instance's binding, never from what `[remote]` said before, so an
//! interrupted move, or a `remote delete` followed by `remote add`, is
//! finished by running `remote add` again.

use super::{BranchManager, newgit_program, sh_quote};
use crate::branch::BranchInstance;
use crate::error::Result;
use crate::source::GitSource;

/// What [`BranchManager::forget_other_remotes`] did, for `remote add` to
/// say.
#[derive(Debug, Default)]
pub struct Relinked {
    /// Instances that were registered on another remote, each with that
    /// remote's endpoint. Each registers on this one at its next
    /// checkpoint.
    pub instances: Vec<(String, String)>,
    /// The hosts whose credential helper the project root's `.git/config`
    /// lost.
    pub credentials_removed: Vec<String>,
    /// What could not be done, instance by instance. Each such instance is
    /// still bound where it was, so running `remote add` again finishes it.
    pub warnings: Vec<String>,
}

impl BranchManager {
    /// This manager as though the project were not linked: for creating it
    /// on a remote it is not linked to yet, which must neither read from
    /// nor write to the one `[remote]` still names. Its merge of the project
    /// root into `main` is then the local one an unlinked project makes.
    #[must_use]
    pub fn without_remote(mut self) -> Self {
        self.remote = None;
        self
    }

    /// Run once `[remote]` names the remote the project is linked to, and
    /// after [`Self::route_project_root`] has pointed `origin` at its
    /// `endpoint` (as that remote names it): forget every other remote.
    ///
    /// - The project root's `.git/config` loses newgit's credential helper
    ///   for every other host (anything written there by hand stays).
    /// - Every instance bound anywhere but `endpoint` is bound nowhere now.
    ///   In this order, so a step that fails leaves the binding for the
    ///   next run, and never a token or helper beside a remote it was not
    ///   minted for: its workspace's `origin` fetches `endpoint` and Git's
    ///   credential config names only this remote's host; its saved
    ///   (evicted) Git config loses the other hosts too; its token goes,
    ///   the workspace's and the evicted copy; and last its binding, which
    ///   is kept in [`BranchInstance::moved_off`] so moving back takes the
    ///   same instance back. Its next checkpoint registers it here, which is
    ///   the retry every instance whose registration failed already takes.
    /// - Any instance's token another remote minted goes, bound or not.
    pub fn forget_other_remotes(&self, endpoint: &str) -> Result<Relinked> {
        let mut relinked = Relinked::default();
        let Some(link) = &self.remote else {
            return Ok(relinked);
        };
        let helper = format!("!{} credential", sh_quote(&newgit_program()));
        relinked.credentials_removed = GitSource::workspace_forget_credential_helpers(
            &self.store.paths().project_root,
            Some(&link.url),
            &helper,
        )?;
        for found in self.store.load_branches()? {
            match self.forget_for(&found.name, &link.url, &link.project, endpoint, &helper) {
                Ok(Some(old)) => relinked.instances.push((found.name.clone(), old)),
                Ok(None) => {}
                Err(error) => relinked.warnings.push(format!(
                    "`{}` is still bound to {}: {error}",
                    found.name,
                    found
                        .remote
                        .as_ref()
                        .map_or("another remote", |remote| remote.endpoint.as_str())
                )),
            }
        }
        Ok(relinked)
    }

    /// [`Self::forget_other_remotes`] for one instance: the endpoint it was
    /// bound to, when that was another remote's.
    fn forget_for(
        &self,
        name: &str,
        url: &str,
        project: &str,
        endpoint: &str,
        helper: &str,
    ) -> Result<Option<String>> {
        let (_lock, mut branch) = self.locked_branch(name)?;
        let stale = branch
            .remote
            .as_ref()
            .is_some_and(|remote| remote.project != project || remote.endpoint != endpoint);
        let workspace = branch.workspace_path.clone();
        // Git's config first: a workspace whose config cannot be changed (a
        // `config.lock` held) keeps everything, binding included.
        if workspace.join(".git").is_dir() {
            GitSource::workspace_forget_credential_helpers(&workspace, Some(url), helper)?;
            if stale {
                let unbound = BranchInstance {
                    remote: None,
                    ..branch.clone()
                };
                self.ensure_workspace_push(&unbound)?;
                GitSource::workspace_use_credential_helper(&workspace, &[endpoint], helper)?;
            }
        }
        // An evicted workspace's saved config and token come back at
        // `start`: neither may name another remote by then.
        let evicted = self.evict_state_dir(&branch);
        GitSource::config_file_forget_credential_helpers(
            &evicted.join("config"),
            Some(url),
            helper,
        )?;
        let saved_elsewhere = std::fs::read_to_string(evicted.join("token-url"))
            .is_ok_and(|minted_by| minted_by.trim().trim_end_matches('/') != url);
        if stale || saved_elsewhere {
            for path in [evicted.join("token"), evicted.join("token-url")] {
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(source) => return Err(crate::error::NewgitError::io(&path, source)),
                }
            }
        }
        let minted_elsewhere = crate::remote::workspace_token_url(&workspace)?
            .is_some_and(|minted_by| minted_by.trim_end_matches('/') != url);
        if stale || minted_elsewhere {
            crate::remote::remove_workspace_token(&workspace)?;
        }
        if !stale {
            // A token from before newgit recorded who minted it, on an
            // instance bound here: this remote's, and now it says so, so a
            // later move can never take it for another remote's.
            if let (Some(token), None) = (
                crate::remote::workspace_token(&workspace)?,
                crate::remote::workspace_token_url(&workspace)?,
            ) {
                crate::remote::write_workspace_token(&workspace, url, &token)?;
            }
            return Ok(None);
        }
        let Some(old) = branch.remote.take() else {
            return Ok(None);
        };
        if !branch.moved_off.contains(&old) {
            branch.moved_off.push(old.clone());
        }
        branch.updated_at = chrono::Utc::now();
        self.store.save_branch_record(&branch)?;
        Ok(Some(old.endpoint))
    }
}
