//! A linked project moving to another remote (#494): `newgit remote add
//! --url <other>`. The move carries what this machine has — the project
//! root's history, published to the new remote as a first publication — and
//! reads nothing from the old remote. What only the old remote has stays
//! there. What this machine remembers of the old remote (instances
//! registered there, their tokens, Git's credential config for its host) is
//! forgotten, so nothing is sent there again by accident.

use super::{BranchManager, newgit_program, sh_quote};
use crate::error::Result;
use crate::source::GitSource;

/// What [`BranchManager::moved_from`] did, for `remote add` to say.
#[derive(Debug, Default)]
pub struct MovedFrom {
    /// Instances that were registered on the old remote. Each registers on
    /// the new one at its next checkpoint.
    pub instances: Vec<String>,
    /// Whether the project root's `.git/config` lost the old host's
    /// credential helper.
    pub credentials_removed: bool,
    /// What could not be done, instance by instance; the move stands.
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

    /// Run once `[remote]` names the new remote, and after
    /// [`Self::route_project_root`] has pointed `origin` at it: forget the
    /// remote at `old_url`.
    ///
    /// - The project root's credential config for the old host goes, when
    ///   it is a different host (a section someone wrote by hand stays).
    /// - Every instance registered there is registered nowhere now: its
    ///   record's binding and its workspace token go, its workspace's
    ///   `origin` fetches the new endpoint (through the login, until its own
    ///   token comes) and its credential config follows. Its next checkpoint
    ///   registers it on the new remote, which is the retry every instance
    ///   whose registration failed already takes.
    pub fn moved_from(&self, old_url: &str) -> Result<MovedFrom> {
        let mut moved = MovedFrom::default();
        let Some(link) = &self.remote else {
            return Ok(moved);
        };
        let host = |url: &str| {
            url.split("://")
                .nth(1)
                .and_then(|rest| rest.split('/').next())
                .map(str::to_owned)
        };
        let other_host = host(old_url) != host(&link.url);
        let endpoint = format!("{}/{}.git", link.url.trim_end_matches('/'), link.project);
        let helper = format!("!{} credential", sh_quote(&newgit_program()));
        if other_host {
            moved.credentials_removed = GitSource::workspace_forget_credential_helper(
                &self.store.paths().project_root,
                old_url,
            )?;
        }
        for found in self.store.load_branches()? {
            if found.remote.is_none() {
                continue;
            }
            let forgot = || -> Result<()> {
                let (_lock, mut branch) = self.locked_branch(&found.name)?;
                if branch.remote.is_none() {
                    return Ok(());
                }
                let token = crate::remote::workspace_token_path(&branch.workspace_path);
                match std::fs::remove_file(&token) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(source) => return Err(crate::error::NewgitError::io(&token, source)),
                }
                branch.remote = None;
                branch.updated_at = chrono::Utc::now();
                self.store.save_branch_record(&branch)?;
                // An evicted workspace has no Git config to fix; `start`
                // routes it when it comes back.
                if branch.workspace_path.join(".git").is_dir() {
                    if other_host {
                        GitSource::workspace_forget_credential_helper(
                            &branch.workspace_path,
                            old_url,
                        )?;
                    }
                    self.ensure_workspace_push(&branch)?;
                    GitSource::workspace_use_credential_helper(
                        &branch.workspace_path,
                        &[&endpoint],
                        &helper,
                    )?;
                }
                Ok(())
            };
            match forgot() {
                Ok(()) => moved.instances.push(found.name.clone()),
                Err(error) => moved.warnings.push(format!(
                    "`{}` was not moved off {old_url}: {error}",
                    found.name
                )),
            }
        }
        Ok(moved)
    }
}
