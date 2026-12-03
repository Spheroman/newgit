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
    /// - Every instance not bound to this remote (judged by
    ///   [`crate::branch::RemoteBinding::is_on`], never by `endpoint`) loses
    ///   its token, the workspace's and the evicted copy, first: a token is
    ///   kept only beside a binding to this remote, and only if this remote
    ///   minted it. One from before newgit recorded who minted it is
    ///   stamped this remote's only there, where the binding vouches for it.
    /// - Then Git's config: its workspace's `origin` fetches `endpoint`, and
    ///   its credential config (and the evicted copy of it) names only this
    ///   remote's host.
    /// - Last its binding, kept in [`BranchInstance::moved_off`] so moving
    ///   back takes the same instance back. Its next checkpoint registers it
    ///   here, which is the retry every instance whose registration failed
    ///   already takes.
    ///
    /// So a step that fails (a `config.lock` held) leaves the binding,
    /// which is what makes running `remote add` again finish it, and never
    /// a token anything would send: by then it is gone.
    pub fn forget_other_remotes(&self, endpoint: &str) -> Result<Relinked> {
        let mut relinked = Relinked::default();
        let Some(link) = &self.remote else {
            return Ok(relinked);
        };
        let helper = format!("!{} credential", sh_quote(&newgit_program()));
        let own: Vec<String> = link.own_urls(None);
        let own: Vec<&str> = own.iter().map(String::as_str).collect();
        relinked.credentials_removed = GitSource::workspace_forget_credential_helpers(
            &self.store.paths().project_root,
            &own,
            &helper,
        )?;
        for found in self.store.load_branches()? {
            match self.forget_for(&found.name, endpoint, &helper) {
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
    fn forget_for(&self, name: &str, endpoint: &str, helper: &str) -> Result<Option<String>> {
        let Some(link) = &self.remote else {
            return Ok(None);
        };
        let url = link.url.as_str();
        let (_lock, mut branch) = self.locked_branch(name)?;
        let here = branch
            .remote
            .as_ref()
            .is_some_and(|remote| link.holds(remote));
        // Every URL this remote named for this instance: Git's config for
        // their hosts stays, whatever proxy stands between them.
        let own = link.own_urls(branch.remote.as_ref());
        let own: Vec<&str> = own.iter().map(String::as_str).collect();
        let stale = branch.remote.is_some() && !here;
        let workspace = branch.workspace_path.clone();
        let evicted = self.evict_state_dir(&branch);
        let minted_here =
            |minted_by: &str| minted_by.trim().trim_end_matches('/') == url.trim_end_matches('/');

        // Tokens first. An instance bound nowhere has none to keep either:
        // registration wrote one and saving the binding failed, and whose
        // it is nothing says.
        let saved_token = evicted.join("token");
        let saved_url = evicted.join("token-url");
        match std::fs::read_to_string(&saved_url) {
            Ok(minted_by) if here && minted_here(&minted_by) => {}
            Err(error) if here && error.kind() == std::io::ErrorKind::NotFound => {
                if saved_token.is_file() {
                    crate::remote::write_private(&saved_url, url.trim_end_matches('/'))?;
                }
            }
            _ => {
                for path in [&saved_token, &saved_url] {
                    remove_if_there(path)?;
                }
            }
        }
        match crate::remote::workspace_token_url(&workspace)? {
            Some(minted_by) if here && minted_here(&minted_by) => {}
            None if here => {
                if let Some(token) = crate::remote::workspace_token(&workspace)? {
                    crate::remote::write_workspace_token(&workspace, url, &token)?;
                }
            }
            _ => crate::remote::remove_workspace_token(&workspace)?,
        }

        // Git's config next: a workspace whose config cannot be changed (a
        // `config.lock` held) keeps its binding, for the next run.
        if workspace.join(".git").is_dir() {
            GitSource::workspace_forget_credential_helpers(&workspace, &own, helper)?;
            if stale {
                let unbound = BranchInstance {
                    remote: None,
                    ..branch.clone()
                };
                // `origin` fetches the store's, `<url>/<project>.git`, until
                // the instance registers; the endpoint the remote reported
                // is where it goes then.
                self.ensure_workspace_push(&unbound)?;
                GitSource::workspace_use_credential_helper(
                    &workspace,
                    &[&link.endpoint(), endpoint],
                    helper,
                )?;
            }
        }
        GitSource::config_file_forget_credential_helpers(&evicted.join("config"), &own, helper)?;

        if !stale {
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

fn remove_if_there(path: &camino::Utf8Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(crate::error::NewgitError::io(path, source)),
    }
}
