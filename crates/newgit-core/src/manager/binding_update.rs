//! The one-time update of binding records to the format that names their
//! remote (#494). A binding now records the URL it was registered under
//! (`RemoteBinding::url`), and a workspace token the remote that minted it
//! (`.git/newgit/token-url`). Nothing at runtime trusts either without it:
//! a binding with no URL is on no remote, and a token that names no remote
//! is never sent.
//!
//! The first time a newer newgit opens a store, each instance's binding is
//! brought to that format, on this machine alone, sending nothing anywhere:
//!
//! - A binding with no URL whose endpoint is exactly `<url>/<project>.git`
//!   for `[remote]`'s URL and project (every binding on newgit.dev) records
//!   that URL. Its workspace token, and the copy an eviction saved, are
//!   stamped with it first.
//! - Any other binding with no URL (behind a proxy, or with `[remote]`
//!   naming something else now) is cleared: its tokens go first, then the
//!   binding, kept in `moved_off`. The instance registers again at its next
//!   checkpoint and asks to `adopt` the instance of its name, which a
//!   remote hands back only to its owner, as it was registered.
//! - A token that names no remote beside a binding that records its URL,
//!   or beside no binding, is deleted: nothing says whose it is.
//!
//! Each step is safe to repeat, so an update cut short is finished by the
//! next command. It is recorded as done (`.newgit/local/updates/
//! remote-urls`) only once every instance was updated; one that could not
//! be (an unreadable record) is said on stderr, stays on no remote, and is
//! tried again by the next command.

use camino::{Utf8Path, Utf8PathBuf};

use super::BranchManager;
use crate::branch::{BranchInstance, RemoteBinding};
use crate::error::{NewgitError, Result};
use crate::lock::InstanceLock;

/// Whether `left`, a binding kept in `moved_off`, is one the update cleared
/// for `project`: it records no URL, so the instance of its name asks to be
/// taken back wherever it registers next ([`BranchManager::register_remote`]).
pub(super) fn cleared_for(left: &RemoteBinding, project: &str) -> bool {
    left.url.is_none() && left.project == project
}

/// What the update did to one instance.
enum Updated {
    /// The binding records `[remote]`'s URL now.
    Stamped,
    /// The binding, to this endpoint, was cleared.
    Cleared(String),
    /// Nothing to update.
    Already,
    /// Another command holds the instance: tried again by the next one.
    Busy,
}

impl BranchManager {
    /// Where the update records that it ran.
    fn binding_update_done(&self) -> Utf8PathBuf {
        self.store.paths().local.join("updates/remote-urls")
    }

    /// Run the update if this store has not had it. Never fails a command:
    /// what it could not do is said, and stays on no remote.
    pub(super) fn update_bindings(&self) {
        let done = self.binding_update_done();
        if done.exists() {
            return;
        }
        let linked = self
            .config
            .remote
            .as_ref()
            .zip(self.config.remote_project())
            .map(|(section, project)| {
                (
                    section.url.trim_end_matches('/').to_owned(),
                    project.to_owned(),
                )
            });
        let records = match crate::store::read_dir_sorted(&self.store.paths().branches) {
            Ok(records) => records,
            Err(error) => {
                eprintln!("newgit: could not update instances' remote bindings: {error}");
                return;
            }
        };
        let mut stamped = Vec::new();
        let mut cleared = Vec::new();
        let mut failed = Vec::new();
        let mut busy = false;
        for path in records
            .iter()
            .filter(|path| path.extension() == Some("toml"))
        {
            let Some(slug) = path.file_stem() else {
                continue;
            };
            match self.update_binding(slug, path, linked.as_ref()) {
                Ok((name, Updated::Stamped)) => stamped.push(format!("`{name}`")),
                Ok((name, Updated::Cleared(endpoint))) => {
                    cleared.push(format!("`{name}` (was {endpoint})"));
                }
                Ok((_, Updated::Already)) => {}
                Ok((_, Updated::Busy)) => busy = true,
                Err(error) => failed.push(format!("`{slug}`: {error}")),
            }
        }
        if !stamped.is_empty() {
            eprintln!(
                "newgit: updated {} to record the remote {} registered on ({}); nothing \
                 else changes for {}",
                stamped.join(", "),
                if stamped.len() == 1 {
                    "it is"
                } else {
                    "they are"
                },
                linked.as_ref().map_or("", |(url, _)| url.as_str()),
                if stamped.len() == 1 { "it" } else { "them" },
            );
        }
        if !cleared.is_empty() {
            eprintln!(
                "newgit: cleared the remote binding of {}: newgit cannot tell which remote it is \
                 on. Each registers again at its next checkpoint, taking back the instance of \
                 its name where the remote allows it (newgit serve does, for its owner; \
                 newgit.dev does not, so respawn it there)",
                cleared.join(", "),
            );
        }
        if !failed.is_empty() {
            eprintln!(
                "newgit: could not update the remote binding of {}; until it is, nothing of it \
                 is sent to any remote. The next newgit command tries again",
                failed.join("; "),
            );
        }
        if failed.is_empty() && !busy {
            let _ = crate::materializer::create_dir_all(
                done.parent().expect("the record is under local/"),
            )
            .and_then(|()| {
                std::fs::write(&done, "").map_err(|source| NewgitError::io(&done, source))
            });
        }
    }

    /// The update for the instance whose record is `path`, under its lock:
    /// its name, and what was done.
    fn update_binding(
        &self,
        slug: &str,
        path: &Utf8Path,
        linked: Option<&(String, String)>,
    ) -> Result<(String, Updated)> {
        let Some(_lock) = InstanceLock::try_acquire(&self.store.locks_dir(), slug)? else {
            return Ok((slug.to_owned(), Updated::Busy));
        };
        let mut branch: BranchInstance = crate::store::read_toml_at(path)?;
        let workspace = branch.workspace_path.clone();
        let saved = self.evict_state_dir(&branch);
        let Some(bound) = branch.remote.clone().filter(|bound| bound.url.is_none()) else {
            // Recorded already, or bound nowhere: only a token that names no
            // remote is left to deal with, and nothing says whose it is.
            forget_unstamped(&workspace, &saved)?;
            return Ok((branch.name, Updated::Already));
        };
        let exact = linked.filter(|(url, project)| {
            bound.project == *project && bound.endpoint == format!("{url}/{project}.git")
        });
        if let Some((url, _)) = exact {
            // Tokens first, then the binding: cut short in between, the next
            // run finds the binding still to update and the tokens done.
            stamp(&workspace.join(".git/newgit"), url)?;
            stamp(&saved, url)?;
            crate::evict::kill_point("binding-update-stamped");
            branch.remote = Some(RemoteBinding {
                url: Some(url.clone()),
                ..bound
            });
            branch.updated_at = chrono::Utc::now();
            self.store.save_branch_record(&branch)?;
            return Ok((branch.name, Updated::Stamped));
        }
        // Tokens first, then the binding, as a move does.
        crate::remote::remove_workspace_token(&workspace)?;
        for file in ["token", "token-url"] {
            remove_if_there(&saved.join(file))?;
        }
        crate::evict::kill_point("binding-update-tokens-gone");
        let endpoint = bound.endpoint.clone();
        branch.remote = None;
        if !branch.moved_off.contains(&bound) {
            branch.moved_off.push(bound);
        }
        branch.updated_at = chrono::Utc::now();
        self.store.save_branch_record(&branch)?;
        Ok((branch.name, Updated::Cleared(endpoint)))
    }
}

/// Stamp the token in `dir` (`token`, beside it `token-url`) as minted by
/// `url`, if it names no remote yet.
fn stamp(dir: &Utf8Path, url: &str) -> Result<()> {
    if dir.join("token").is_file() && !dir.join("token-url").exists() {
        crate::remote::write_private(&dir.join("token-url"), url)?;
    }
    Ok(())
}

/// Delete the workspace's token, and the copy an eviction saved, where it
/// names no remote.
fn forget_unstamped(workspace: &Utf8Path, saved: &Utf8Path) -> Result<()> {
    if crate::remote::workspace_token_url(workspace)?.is_none() {
        crate::remote::remove_workspace_token(workspace)?;
    }
    if !saved.join("token-url").exists() {
        remove_if_there(&saved.join("token"))?;
    }
    Ok(())
}

fn remove_if_there(path: &Utf8Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(NewgitError::io(path, source)),
    }
}
