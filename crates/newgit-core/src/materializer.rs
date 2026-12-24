use std::collections::BTreeSet;

use camino::{Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::branch::BranchInstance;
use crate::error::{NewgitError, Result};
use crate::source::GitSource;

/// The materializer contract: a workspace presents a full, real, verifiable
/// Git repo at the binding record's revision. Nothing outside this boundary
/// may care how that presentation is produced — this implementation clones;
/// a future one may project.
pub trait Materializer {
    fn materialize(&self, source: &GitSource, branch: &BranchInstance) -> Result<()>;
    fn remove(&self, branch: &BranchInstance) -> Result<()>;
}

/// The checkout workspaces are cloned from on macOS, under the workspace
/// root. A slug never starts with a dot, so it cannot name an instance.
pub const SOURCE_TEMPLATE_DIR: &str = ".source-template";

/// The file whose lock covers bringing `template` up to date and cloning
/// it: in the project's `.newgit/local/` (`project_root`), not beside the
/// template, so a workspace root with no instance left is empty. It is
/// never unlinked: a spawn waiting on it would hold a lock no later spawn
/// sees.
pub fn template_lock(project_root: &Utf8Path, template: &Utf8Path) -> Utf8PathBuf {
    project_root.join(".newgit/local").join(format!(
        "{}.lock",
        template.file_name().unwrap_or(SOURCE_TEMPLATE_DIR)
    ))
}

/// What a sparse template's directory name starts with.
pub const SPARSE_TEMPLATE_PREFIX: &str = ".source-template-";

/// Whether `name`, under the workspace root, is a template's: the full
/// one or a sparse one.
pub fn is_template_name(name: &str) -> bool {
    name == SOURCE_TEMPLATE_DIR || name.starts_with(SPARSE_TEMPLATE_PREFIX)
}

/// The template for workspaces with sparse patterns `sparse`, beside the full
/// one at `template`: `template` itself when they leave nothing out. One per
/// binding, since cloning a template is one call and leaving 29,000 files out
/// of a full copy afterwards is one unlink each.
pub fn template_for(template: &Utf8Path, sparse: &[String]) -> Utf8PathBuf {
    if sparse.is_empty() {
        return template.to_path_buf();
    }
    let digest = Sha256::digest(sparse.join("\n").as_bytes());
    let key: String = digest[..6]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let name = format!("{SPARSE_TEMPLATE_PREFIX}{key}");
    template
        .parent()
        .map_or_else(|| name.clone().into(), |parent| parent.join(&name))
}

#[derive(Debug, Clone, Default)]
pub struct RealDirMaterializer {
    /// The checkout to clone workspaces from (see
    /// [`GitSource::clone_via_template`]). `None` clones from the store.
    pub source_template: Option<Utf8PathBuf>,
    /// Whether the workspace root is newgit's own (the default root), so
    /// that keeping it out of backups keeps nothing else out. A configured
    /// `[workspace] root` might be shared with the user's own work: under
    /// one, only what newgit creates is marked (see [`crate::backup`]).
    pub root_is_newgits: bool,
}

impl RealDirMaterializer {
    /// [`Materializer::materialize`], saying why the template was not used
    /// when there is one and the workspace was `git clone`d instead. The
    /// fallback gives the same workspace, only slower, so it is a warning
    /// rather than an error; but a template that fails on every spawn costs
    /// its own rebuild on top of the clone, and should not do that silently.
    ///
    /// `sparse` is the binding's sparse-checkout patterns: what they leave
    /// out is never written. `carry` is store refs whose objects the
    /// workspace should start with (see [`GitSource::clone_via_template`]).
    pub fn materialize_reporting(
        &self,
        source: &GitSource,
        branch: &BranchInstance,
        sparse: &[String],
        carry: &[String],
    ) -> Result<Option<String>> {
        if branch.workspace_path.exists() {
            return Err(NewgitError::WorkspaceExists(branch.workspace_path.clone()));
        }
        if let Some(parent) = branch.workspace_path.parent() {
            create_dir_all(parent)?;
            // The default root: marking it covers every workspace and the
            // source templates under it, and backfills a root that predates
            // the mark.
            if self.root_is_newgits {
                crate::backup::exclude_from_backup(parent);
            }
        }
        let Some(template) = &self.source_template else {
            source.clone_to(&branch.source_ref, &branch.workspace_path, sparse)?;
            crate::backup::exclude_from_backup(&branch.workspace_path);
            write_workspace_marker(source.root(), branch)?;
            return Ok(None);
        };
        // The template is only a faster way to the same clone: whatever
        // keeps it from working, `clone_to` still does.
        let template = template_for(template, sparse);
        let fallback = source
            .clone_via_template(
                &template,
                &branch.source_ref,
                &branch.source_rev,
                &branch.workspace_path,
                sparse,
                carry,
            )
            .err()
            .map(|error| error.to_string());
        if fallback.is_some() {
            source.clone_to(&branch.source_ref, &branch.workspace_path, sparse)?;
        }
        // Each one, so a configured root holds nothing unmarked that newgit
        // made. Under the default root these are already covered.
        crate::backup::exclude_from_backup(&template);
        crate::backup::exclude_from_backup(&branch.workspace_path);
        write_workspace_marker(source.root(), branch)?;
        Ok(fallback)
    }
}

impl Materializer for RealDirMaterializer {
    fn materialize(&self, source: &GitSource, branch: &BranchInstance) -> Result<()> {
        self.materialize_reporting(source, branch, &[], &[])
            .map(|_| ())
    }

    fn remove(&self, branch: &BranchInstance) -> Result<()> {
        if branch.workspace_path.exists() {
            std::fs::remove_dir_all(&branch.workspace_path)
                .map_err(|source| NewgitError::io(branch.workspace_path.clone(), source))?;
        }
        Ok(())
    }
}

/// Whether `workspace` holds nothing but its marker — what `newgit stop
/// --evict` leaves at an instance's path — so restoring over it loses
/// nothing. Anything else there was written after the eviction, by someone.
pub fn is_evicted_stub(workspace: &Utf8Path) -> bool {
    let only = |dir: &Utf8Path, allowed: &[&str]| -> bool {
        std::fs::read_dir(dir).is_ok_and(|entries| {
            entries.into_iter().all(|entry| {
                entry.is_ok_and(|entry| {
                    entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| allowed.contains(&name))
                })
            })
        })
    };
    only(workspace, &[".newgit"])
        && only(&workspace.join(".newgit"), &["local"])
        && only(
            &workspace.join(".newgit/local"),
            &["instance.toml", ".gitignore"],
        )
}

/// Gitignored marker inside a workspace pointing back at the store, so
/// newgit commands run from inside a workspace find the real metadata and
/// know which instance they are standing in.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceMarker {
    pub branch: String,
    pub store_root: Utf8PathBuf,
}

pub fn workspace_marker_path(workspace: &Utf8Path) -> Utf8PathBuf {
    workspace.join(".newgit/local/instance.toml")
}

/// Keep tracker-owned paths out of the workspace clone's Git by writing them
/// to `.git/info/exclude`.
///
/// `newgit tracker track` appends to the store's `.gitignore`, but that edit
/// is uncommitted until the user commits it — so a clone would not inherit
/// the rule, and a lane's content would sit in the workspace as ordinary
/// untracked files that `git add -A` sweeps into source history. Audience
/// only keeps content out of Git *by construction* if the construction
/// reaches every workspace.
///
/// `info/exclude` rather than the workspace's `.gitignore`: the latter is
/// tracked content owned by source, and newgit does not rewrite the user's
/// committed files. This is Git's own per-clone local-ignore mechanism, and
/// there is no plumbing command that writes it.
pub fn exclude_tracker_paths(workspace: &Utf8Path, paths: &[Utf8PathBuf]) -> Result<()> {
    exclude_paths(
        workspace,
        "tracker-owned paths — trackers outside Git own this content",
        paths,
    )
}

/// The same, for the trees resources build (`[identity] produces`).
///
/// Derived content is not source, and a produced tree is the largest thing
/// in a workspace by orders of magnitude. Without this, an instance whose
/// project has no `node_modules` rule of its own would have its whole
/// install swept into source history by the `git add -A` a checkpoint runs —
/// and unlike a tracker lane, nothing else keeps it out.
pub fn exclude_produced_paths(workspace: &Utf8Path, paths: &[Utf8PathBuf]) -> Result<()> {
    exclude_paths(
        workspace,
        "resource-produced trees — derived from an identity, never source",
        paths,
    )
}

/// Idempotent: paths already excluded are skipped, and nothing is written
/// when they all are. Callers re-run this to re-sync a workspace that
/// predates a definition change, and an append-always version would grow the
/// file a block at a time on every checkpoint.
fn exclude_paths(workspace: &Utf8Path, note: &str, paths: &[Utf8PathBuf]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let exclude = workspace.join(".git/info/exclude");
    if let Some(parent) = exclude.parent() {
        create_dir_all(parent)?;
    }
    let mut contents = std::fs::read_to_string(&exclude).unwrap_or_default();
    let existing: BTreeSet<&str> = contents.lines().map(str::trim).collect();
    let wanted: Vec<String> = paths
        .iter()
        .map(|path| format!("/{path}"))
        .filter(|pattern| !existing.contains(pattern.as_str()))
        .collect();
    if wanted.is_empty() {
        return Ok(());
    }
    // New paths join the block under this note when there is one, at its
    // end; a second header for the same note only says the file was
    // written twice.
    let header = format!("# newgit: {note}");
    let mut lines: Vec<String> = contents.lines().map(ToOwned::to_owned).collect();
    if let Some(start) = lines.iter().position(|line| line.trim() == header) {
        let end = lines[start + 1..]
            .iter()
            .position(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
            .map_or(lines.len(), |offset| start + 1 + offset);
        lines.splice(end..end, wanted);
        contents = lines.join("\n");
        contents.push('\n');
    } else {
        if !contents.is_empty() && !contents.ends_with('\n') {
            contents.push('\n');
        }
        contents.push_str(&format!("\n{header}\n"));
        for pattern in wanted {
            contents.push_str(&format!("{pattern}\n"));
        }
    }
    std::fs::write(&exclude, contents).map_err(|source| NewgitError::io(exclude, source))
}

/// Reverse [`exclude_tracker_paths`] for one workspace: drop this tracker's
/// paths from `.git/info/exclude`, leaving every other tracker's lines (and
/// the shared header comment) alone. Returns whether anything changed, so a
/// caller iterating many workspaces can report only the ones it touched.
pub fn unexclude_tracker_paths(workspace: &Utf8Path, paths: &[Utf8PathBuf]) -> Result<bool> {
    if paths.is_empty() {
        return Ok(false);
    }
    let exclude = workspace.join(".git/info/exclude");
    let Ok(contents) = std::fs::read_to_string(&exclude) else {
        return Ok(false);
    };
    let wanted: Vec<String> = paths.iter().map(|path| format!("/{path}")).collect();

    let mut changed = false;
    let kept: Vec<&str> = contents
        .lines()
        .filter(|line| {
            let drop = wanted.iter().any(|pattern| pattern == line);
            changed |= drop;
            !drop
        })
        .collect();
    if !changed {
        return Ok(false);
    }

    let mut updated = kept.join("\n");
    if !updated.is_empty() {
        updated.push('\n');
    }
    std::fs::write(&exclude, updated).map_err(|source| NewgitError::io(exclude, source))?;
    Ok(true)
}

pub fn write_workspace_marker(store_root: &Utf8Path, branch: &BranchInstance) -> Result<()> {
    let marker = WorkspaceMarker {
        branch: branch.name.clone(),
        store_root: store_root.to_path_buf(),
    };
    let path = workspace_marker_path(&branch.workspace_path);
    if let Some(parent) = path.parent() {
        create_dir_all(parent)?;
        // Self-ignoring: the marker must never show up in `git status` or be
        // committable, even when the project has no committed .newgit rules.
        let gitignore = parent.join(".gitignore");
        std::fs::write(&gitignore, "*\n").map_err(|source| NewgitError::io(gitignore, source))?;
    }
    let contents = toml::to_string_pretty(&marker).map_err(|source| NewgitError::TomlWrite {
        label: "workspace marker".to_owned(),
        source,
    })?;
    std::fs::write(&path, contents).map_err(|source| NewgitError::io(path, source))
}

pub fn create_dir_all(path: &Utf8Path) -> Result<()> {
    std::fs::create_dir_all(path).map_err(|source| NewgitError::io(path.to_path_buf(), source))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unexclude_removes_only_the_named_trackers_lines() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = Utf8PathBuf::from_path_buf(temp.path().to_path_buf()).expect("utf8");
        let env = Utf8PathBuf::from(".env.local");
        let secret = Utf8PathBuf::from("secrets/token");
        exclude_tracker_paths(&workspace, &[env.clone(), secret.clone()]).expect("exclude");

        let changed =
            unexclude_tracker_paths(&workspace, std::slice::from_ref(&env)).expect("unexclude");
        assert!(changed);

        let contents =
            std::fs::read_to_string(workspace.join(".git/info/exclude")).expect("read exclude");
        assert!(
            !contents.contains("/.env.local"),
            "the removed tracker's path must be gone"
        );
        assert!(
            contents.contains("/secrets/token"),
            "another tracker's path in the same shared block must survive"
        );

        // Nothing left to remove the second time.
        assert!(!unexclude_tracker_paths(&workspace, &[env]).expect("unexclude again"));
    }

    #[test]
    fn unexclude_is_a_no_op_when_there_is_no_exclude_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = Utf8PathBuf::from_path_buf(temp.path().to_path_buf()).expect("utf8");
        let changed = unexclude_tracker_paths(&workspace, &[Utf8PathBuf::from(".env")])
            .expect("no exclude file yet");
        assert!(!changed);
    }
}
