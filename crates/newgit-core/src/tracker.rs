use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{NewgitError, Result};
use crate::export_target::{
    ExportEntry, Upstream, export_value, parse_export, parse_upstream, upstream_value,
};

/// A named, versioned lane of file content. Parsed from
/// `.newgit/trackers/<name>.toml`; the name comes from the filename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackerDefinition {
    pub name: String,
    pub audience: String,
    /// Workspace-relative paths this tracker claims, as [`normalize_path`]
    /// spells them: its claims (`paths` in the file, relative to its mount)
    /// joined onto its mount. May be empty for lanes that only receive
    /// deposits (e.g. `db-snapshots`). `.` means everything no more specific
    /// tracker owns — the `root` tracker.
    pub paths: Vec<Utf8PathBuf>,
    /// Where its own root sits in the workspace (`mount`, default `.`). A
    /// tracker in Git stores its files relative to it, so `apps/t3code/x.ts`
    /// is `x.ts` in t3code's history.
    pub mount: Utf8PathBuf,
    /// The ref `newgit pull <tracker>` brings in (`follow`, default `main`).
    pub follow: String,
    /// Its claims as the file writes them, relative to the mount, `!`
    /// exclusions included: what [`Self::to_file`] writes back.
    pub claims: Vec<String>,
    /// Workspace-relative paths its claims exclude (`!node_modules/`): owned
    /// by the longest other claim that reaches them, or by nothing.
    pub exclusions: Vec<Utf8PathBuf>,
    /// Whether its content is committed to Git (and split into the tracker's
    /// own history). False unless a definition says otherwise: the content
    /// is then kept out of Git entirely — excluded in every workspace, never
    /// committed, captured by newgit from the files — which fails closed,
    /// like export's audience filter.
    pub git: bool,
    /// Who may merge changes to it: an audience (`project-devs`,
    /// `user:<login>`) or `owner`, the project's owner. `None` means its
    /// audience — anyone who may read it may change it. Changing a tracker's
    /// *definition* is changing whichever tracker owns its file, so layers of
    /// governance are trackers owning other trackers' definitions.
    pub maintainers: Option<String>,
    /// The slot it fills: trackers sharing a role are alternatives (`dev-db`,
    /// `staging-db`), and an instance binds one of them.
    pub role: Option<String>,
    /// Which tracker an instance binds by default: the highest in its role,
    /// unless a person's own default says otherwise. Negative means only when
    /// asked for (`--use`), for a role-less tracker too.
    pub priority: i32,
    /// Whether its parent holds it where it is (`pinned = true`): a change
    /// landing at it never rolls up into the parent, and moving the
    /// parent's pin is a change to the parent, its maintainers' to approve.
    /// For what must not move by itself: a private dependency, `/env/prod`.
    pub pinned: bool,
    /// Where this tracker lives, when not here (`link = "spheroman/jack-env"`):
    /// one tracker bound into several roots, a second mount being a symlink.
    /// Its history, heads, and repo are its home's; each root that links it
    /// pins its own commit of it, and its home's definition says who may read
    /// and change it.
    pub link: Option<String>,
    /// The tracker whose history this one started at (`from = "local-db"`,
    /// written by `newgit tracker create --from`): a fork, so the two share
    /// history and can merge. Its audience is a ceiling: a fork is never
    /// readable by anyone its upstream is not ([`fork_problems`]).
    pub from: Option<String>,
    /// Trackers or roles it cannot do without: binding it binds them, and
    /// they cannot be dropped while it is bound.
    pub requires: Vec<String>,
    /// Resources it brings: they bind only while it is bound.
    pub resources: Vec<String>,
    /// Where it ships (`export`): targets it declares, rooted at it, and
    /// `"inherit"`, its parent's. Empty means it never ships, which fails
    /// closed. Only a tracker in Git has one.
    pub export: Vec<ExportEntry>,
    /// The outside project it is a fork of (`upstream`, #489), whose branch
    /// `newgit pull` merges into it. Only a tracker in Git, other than
    /// root, has one.
    pub upstream: Option<Upstream>,
    /// Paths inside this tracker's own that it does not own (another
    /// tracker does, or nothing does), so they are not this tracker's to
    /// capture, restore, or clear. Something inside one may be its own
    /// again: [`Self::owns`] decides. Computed from the full set of
    /// definitions ([`resolve_ownership`]); not part of the definition file.
    pub excluded: Vec<Utf8PathBuf>,
    /// What [`owner_of`] decides inside this tracker's claims, as the paths
    /// where the answer can change (every claim, exclusion, and mount of
    /// every definition) and whether this tracker owns each: a path is
    /// decided by the longest of them holding it. Computed by
    /// [`resolve_ownership`]; empty until then.
    pub ownership: Vec<(Utf8PathBuf, bool)>,
    /// The tracker in Git that defines this one in its own
    /// `.newgit/trackers/`, so its own commits pin it and it goes wherever
    /// that tracker goes. `None`: root's, defined in `access`.
    pub parent: Option<String>,
    /// `sha256:<hex12>` of the definition file contents.
    pub definition_rev: String,
}

/// The tracker owning everything no other tracker claims.
pub const ROOT_TRACKER: &str = "root";

/// What joins a tracker's id to its parent's: `t3code__repos` is the child
/// `repos` of `t3code`. An id is what refs, records, and remote repos hold; a
/// slash would land inside the parent's own ref space and is no part of a
/// remote repo's name. People see paths ([`tracker_path`]). Reserved, so no
/// one tracker's name can look like two.
pub const ID_SEPARATOR: &str = "__";

/// The id of `parent`'s child `name`, which is the name a pin and a definition
/// file have in `parent`'s own tree. Root's children are their own ids.
pub fn child_id(parent: &str, name: &str) -> String {
    if parent == ROOT_TRACKER {
        name.to_owned()
    } else {
        format!("{parent}{ID_SEPARATOR}{name}")
    }
}

/// The name `id` has in its parent's tree.
pub fn leaf_name(id: &str) -> &str {
    id.rsplit(ID_SEPARATOR).next().unwrap_or(id)
}

/// Whether `name` can be part of an id: no `__`, which joins an id's parts, and
/// no `_` at either end, which would run into the join (`a_` + `b` and `a` +
/// `_b` would both be `a___b`).
pub fn name_fits_id(name: &str) -> bool {
    !name.contains(ID_SEPARATOR) && !name.starts_with('_') && !name.ends_with('_')
}

/// The most an id can hold: a remote repo's name gives it one part of 63.
pub const MAX_ID_LEN: usize = 63;

/// The tracker's path from the top of its project: `t3code/repos`.
pub fn tracker_path(id: &str) -> String {
    id.replace(ID_SEPARATOR, "/")
}

/// The tracker carrying `.newgit/trackers/`: which tracker owns which paths
/// and who may read each. Its own tracker, mounted at `.newgit/trackers`, so
/// that only the project's owner changes it, while anyone who merges may
/// change resources and scripts.
pub const ACCESS_TRACKER: &str = "access";

/// Where `access` is mounted: the definitions.
pub const DEFINITIONS_DIR: &str = ".newgit/trackers";

/// On-disk shape (everything but the filename-derived name).
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrackerDefinitionFile {
    audience: String,
    /// Every definition committed before it was deleted says `storage`
    /// (`local` or `remote`). A tracker outside Git now always syncs when
    /// the project has a remote, and one in Git travels with Git, so the
    /// key decides nothing. History is not rewritten, and compose and split
    /// read definitions out of it, so the key is still accepted there and
    /// dropped; nothing writes it.
    #[serde(default, rename = "storage", skip_serializing)]
    _storage: Option<serde::de::IgnoredAny>,
    /// Every definition committed before it was deleted says
    /// `merge_with_source`, which nothing ever read. History is not
    /// rewritten, and compose and split read definitions out of it, so the
    /// key is still accepted there and dropped; nothing writes it.
    #[serde(default, rename = "merge_with_source", skip_serializing)]
    _merge_with_source: Option<serde::de::IgnoredAny>,
    #[serde(default, skip_serializing_if = "is_default_mount")]
    mount: Option<Utf8PathBuf>,
    #[serde(default, skip_serializing_if = "is_default_follow")]
    follow: Option<String>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    git: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    maintainers: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    priority: i32,
    #[serde(default, skip_serializing_if = "is_false")]
    pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    requires: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    resources: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    export: Option<toml::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    upstream: Option<toml::Value>,
}

fn is_zero(value: &i32) -> bool {
    *value == 0
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_default_mount(mount: &Option<Utf8PathBuf>) -> bool {
    mount
        .as_ref()
        .is_none_or(|mount| normalize_path(mount).as_str() == ".")
}

fn is_default_follow(follow: &Option<String>) -> bool {
    follow.as_deref().is_none_or(|follow| follow == "main")
}

/// Claims as written (`apps/web`, `!dist/`) laid onto `mount`: the paths
/// claimed, and the paths excluded, both workspace-relative.
fn place_claims(mount: &Utf8Path, claims: &[String]) -> (Vec<Utf8PathBuf>, Vec<Utf8PathBuf>) {
    let mut paths = Vec::new();
    let mut exclusions = Vec::new();
    for claim in claims {
        let (excluded, claim) = match claim.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, claim.as_str()),
        };
        let relative = normalize_path(Utf8Path::new(claim.trim_end_matches('/')));
        let placed = if mount.as_str() == "." {
            relative
        } else if relative.as_str() == "." {
            mount.to_path_buf()
        } else if relative.is_absolute() || relative.components().any(|c| c.as_str() == "..") {
            // Left as written, for validation to refuse.
            relative
        } else {
            mount.join(relative)
        };
        if excluded {
            exclusions.push(placed);
        } else {
            paths.push(placed);
        }
    }
    (paths, exclusions)
}

impl TrackerDefinition {
    pub fn new(name: &str, audience: String, paths: Vec<Utf8PathBuf>) -> Result<Self> {
        let paths: Vec<Utf8PathBuf> = paths.iter().map(|path| normalize_path(path)).collect();
        let mut definition = Self {
            name: name.to_owned(),
            audience,
            claims: paths.iter().map(ToString::to_string).collect(),
            paths,
            mount: Utf8PathBuf::from("."),
            follow: "main".to_owned(),
            exclusions: Vec::new(),
            git: false,
            maintainers: None,
            role: None,
            priority: 0,
            pinned: false,
            link: None,
            from: None,
            requires: Vec::new(),
            resources: Vec::new(),
            export: Vec::new(),
            upstream: None,
            excluded: Vec::new(),
            ownership: Vec::new(),
            parent: None,
            definition_rev: String::new(),
        };
        definition.validate()?;
        definition.definition_rev = definition.compute_definition_rev()?;
        Ok(definition)
    }

    /// A tracker in Git as `newgit tracker create --git --path <mount>`
    /// writes it: mounted at `mount`, claiming everything under it, committed,
    /// merged with the work that changes it. Checked as one from the start,
    /// since a tracker in Git may own what one outside Git may not: another
    /// tracker's definition.
    pub fn in_git(name: &str, audience: String, mount: &Utf8Path) -> Result<Self> {
        let mount = normalize_path(mount);
        let mut definition = Self {
            name: name.to_owned(),
            audience,
            paths: vec![mount.clone()],
            mount,
            follow: "main".to_owned(),
            claims: vec![".".to_owned()],
            exclusions: Vec::new(),
            git: true,
            maintainers: None,
            role: None,
            priority: 0,
            pinned: false,
            link: None,
            from: None,
            requires: Vec::new(),
            resources: Vec::new(),
            export: Vec::new(),
            upstream: None,
            excluded: Vec::new(),
            ownership: Vec::new(),
            parent: None,
            definition_rev: String::new(),
        };
        definition.validate()?;
        definition.definition_rev = definition.compute_definition_rev()?;
        Ok(definition)
    }

    /// Move a definition read from `parent`'s own `.newgit/trackers/`, whose
    /// paths are relative to `parent`, to where `parent` is mounted at `at`.
    pub fn nest_under(&mut self, parent: &str, at: &Utf8Path) {
        let place = |path: &Utf8PathBuf| {
            if path.as_str() == "." {
                at.to_path_buf()
            } else {
                normalize_path(&at.join(path))
            }
        };
        self.paths = self.paths.iter().map(place).collect();
        self.exclusions = self.exclusions.iter().map(place).collect();
        self.mount = place(&self.mount);
        self.name = child_id(parent, &self.name);
        self.parent = Some(parent.to_owned());
    }

    pub fn from_file(name: &str, path: &Utf8Path) -> Result<Self> {
        let contents =
            std::fs::read_to_string(path).map_err(|source| NewgitError::io(path, source))?;
        Self::from_text(name, path, &contents)
    }

    /// A definition from its file's text; `path` names it in errors.
    pub fn from_text(name: &str, path: &Utf8Path, contents: &str) -> Result<Self> {
        let file: TrackerDefinitionFile =
            toml::from_str(contents).map_err(|source| NewgitError::TomlRead {
                path: path.to_path_buf(),
                source,
            })?;

        let digest = Sha256::digest(contents.as_bytes());
        let hex: String = digest[..6]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();

        let mount = file
            .mount
            .as_deref()
            .map_or_else(|| Utf8PathBuf::from("."), normalize_path);
        let (paths, exclusions) = place_claims(&mount, &file.paths);
        let export = match &file.export {
            None => Vec::new(),
            Some(value) => {
                parse_export(value).map_err(|reason| NewgitError::InvalidDefinition {
                    kind: "tracker",
                    name: name.to_owned(),
                    reason,
                })?
            }
        };
        let upstream =
            match &file.upstream {
                None => None,
                Some(value) => Some(parse_upstream(value).map_err(|reason| {
                    NewgitError::InvalidDefinition {
                        kind: "tracker",
                        name: name.to_owned(),
                        reason,
                    }
                })?),
            };
        let definition = Self {
            name: name.to_owned(),
            audience: file.audience,
            paths,
            mount,
            follow: file.follow.unwrap_or_else(|| "main".to_owned()),
            claims: file.paths,
            exclusions,
            git: file.git,
            maintainers: file.maintainers,
            role: file.role,
            priority: file.priority,
            pinned: file.pinned,
            link: file.link,
            from: file.from,
            requires: file.requires,
            resources: file.resources,
            export,
            upstream,
            excluded: Vec::new(),
            ownership: Vec::new(),
            parent: None,
            definition_rev: format!("sha256:{hex}"),
        };
        definition.validate()?;
        Ok(definition)
    }

    fn validate(&self) -> Result<()> {
        if !self.export.is_empty() && !self.git {
            return Err(self.invalid(
                "`export` ships it through Git, and a tracker outside Git never leaves this \
                 machine through Git: drop `export`, or make it `git = true`"
                    .to_owned(),
            ));
        }
        if self.upstream.is_some() && !self.git {
            return Err(self.invalid(
                "`upstream` merges an outside project's Git history into it, and a tracker \
                 outside Git has none: drop `upstream`, or make it `git = true`"
                    .to_owned(),
            ));
        }
        if self.upstream.is_some() && self.name == ROOT_TRACKER {
            return Err(self.invalid(
                "`upstream` merges an outside project into a mounted tracker, and root is \
                 the project's own Git: `git pull <url> <branch>` in a workspace merges one \
                 into it"
                    .to_owned(),
            ));
        }
        if let Some(link) = &self.link {
            let parts: Vec<&str> = link.split('/').collect();
            if !self.git || parts.len() < 2 || parts.iter().any(|part| part.is_empty()) {
                return Err(self.invalid(format!(
                    "`link = \"{link}\"` must name a tracker in Git by its home, \
                     `<owner>/<project>` or `<owner>/<project>/<path>`, and this tracker must be `git = true`"
                )));
            }
        }
        if let Some(from) = &self.from
            && (from == &self.name || from.is_empty())
        {
            return Err(self.invalid(format!(
                "`from = \"{from}\"` names the tracker whose history this one started at, \
                 which must be another tracker"
            )));
        }
        if let Some(maintainers) = &self.maintainers {
            let ok = matches!(maintainers.as_str(), "owner" | "project-devs")
                || (maintainers.starts_with("user:") && maintainers.len() > "user:".len());
            if !ok {
                return Err(self.invalid(format!(
                    "maintainers `{maintainers}` must be `owner`, `project-devs`, or `user:<login>`"
                )));
            }
        }
        let audience_ok = matches!(self.audience.as_str(), "public" | "project-devs" | "user")
            || self.audience.starts_with("user:");
        if !audience_ok {
            return Err(self.invalid(format!(
                "audience `{}` is not `public`, `project-devs`, `user`, or `user:<name>`",
                self.audience
            )));
        }

        if self.owns_everything() && self.paths.len() > 1 {
            return Err(self.invalid(
                "`.` owns everything not claimed elsewhere, so it must be the only path".to_owned(),
            ));
        }
        // `.newgit` holds the project's own definitions: the root tracker
        // carries them, and `access` the tracker definitions among them.
        // Anyone else claiming part of it would split the definitions across
        // trackers.
        let is_access =
            self.name == ACCESS_TRACKER && self.paths == [Utf8PathBuf::from(DEFINITIONS_DIR)];
        if self.follow.is_empty() || self.follow.starts_with('-') || self.follow.contains("..") {
            return Err(self.invalid(format!("follow `{}` is not a ref name", self.follow)));
        }

        // Every path here is already normalized, so `./.git` meets the
        // checks as `.git`.
        for path in
            self.paths
                .iter()
                .chain(&self.exclusions)
                .chain(std::iter::once(&self.mount).filter(|mount| {
                    // A tracker in Git may sit beside `access`, claiming the
                    // definitions it governs.
                    mount.as_str() != "." && !(self.git && mount.as_str() == DEFINITIONS_DIR)
                }))
        {
            if path.as_str() == "." || is_access {
                continue;
            }
            if let Some(problem) = not_relative(path) {
                return Err(self.invalid(problem));
            }
            // Except a tracker's definition: whoever may change the tracker
            // owning `web.toml` decides who may read `web`, so governance
            // layers by owning definitions (docs/design/trackers.md, "Who may
            // change what"). Only a tracker in Git may: one outside Git would
            // keep the definition out of Git.
            if is_definition_file(path) {
                // Governance only delegates downward (#228): `access`'s
                // definition is always its own, and no tracker may govern
                // itself. The remote ignores such a claim; refusing it here
                // keeps the local view from reading a definition the remote
                // never would.
                let file = path.file_stem().unwrap_or_default();
                if file == ACCESS_TRACKER || file == self.name {
                    return Err(self.invalid(format!(
                        "path `{path}` is {} definition, which no tracker may own but `access`",
                        if file == self.name {
                            "this tracker's own".to_owned()
                        } else {
                            "`access`'s".to_owned()
                        }
                    )));
                }
                if self.carved() {
                    continue;
                }
                return Err(self.invalid(format!(
                    "path `{path}` is a tracker definition, which only a tracker in Git may own"
                )));
            }
            // Regardless of case: a case-insensitive file system opens `.GIT`
            // as `.git`, and Git refuses it everywhere.
            let first = path
                .components()
                .next()
                .map(|c| c.as_str().to_owned())
                .unwrap_or_default();
            if [".git", ".newgit"]
                .iter()
                .any(|reserved| first.eq_ignore_ascii_case(reserved))
            {
                return Err(self.invalid(format!("path `{path}` may not reach into `{first}`")));
            }
        }
        Ok(())
    }

    /// This definition with `export` set to `entries`.
    pub fn with_export(&self, entries: Vec<ExportEntry>) -> Result<Self> {
        let mut updated = self.clone();
        updated.export = entries;
        updated.validate()?;
        updated.definition_rev = updated.compute_definition_rev()?;
        Ok(updated)
    }

    /// A fork of this tracker, as `newgit tracker create <name> --from
    /// <this>` writes it: the same claims at the same mount, filling `role`,
    /// and `from` naming this one. It brings no resources and requires
    /// nothing: those are what make members of a role differ. Bound only
    /// when asked for (`priority` below this one's, and negative), so making
    /// a fork never changes what anything binds by default.
    pub fn fork_as(&self, name: &str, audience: String, role: String) -> Result<Self> {
        let mut fork = self.clone();
        fork.name = name.to_owned();
        fork.audience = audience;
        fork.maintainers = None;
        fork.role = Some(role);
        fork.priority = self.priority.min(0) - 1;
        fork.pinned = false;
        fork.link = None;
        fork.from = Some(self.name.clone());
        fork.requires = Vec::new();
        fork.resources = Vec::new();
        fork.export = Vec::new();
        fork.upstream = None;
        fork.excluded = Vec::new();
        fork.ownership = Vec::new();
        fork.parent = None;
        fork.validate()?;
        fork.definition_rev = fork.compute_definition_rev()?;
        Ok(fork)
    }

    /// This definition filling `role`.
    pub fn with_role(&self, role: &str) -> Result<Self> {
        let mut updated = self.clone();
        updated.role = Some(role.to_owned());
        updated.validate()?;
        updated.definition_rev = updated.compute_definition_rev()?;
        Ok(updated)
    }

    pub fn with_added_paths(&self, paths: &[Utf8PathBuf]) -> Result<Self> {
        let mut updated = self.clone();
        for path in paths {
            let path = normalize_path(path);
            if !updated.paths.contains(&path) {
                updated.paths.push(path.clone());
                updated.claims.push(path.to_string());
            }
        }
        updated.paths.sort();
        updated.claims.sort();
        updated.validate()?;
        updated.definition_rev = updated.compute_definition_rev()?;
        Ok(updated)
    }

    pub fn to_file(&self) -> TrackerDefinitionFile {
        TrackerDefinitionFile {
            audience: self.audience.clone(),
            _storage: None,
            _merge_with_source: None,
            mount: (self.mount.as_str() != ".").then(|| self.mount.clone()),
            follow: (self.follow != "main").then(|| self.follow.clone()),
            paths: self.claims.clone(),
            git: self.git,
            maintainers: self.maintainers.clone(),
            role: self.role.clone(),
            priority: self.priority,
            pinned: self.pinned,
            link: self.link.clone(),
            from: self.from.clone(),
            requires: self.requires.clone(),
            resources: self.resources.clone(),
            export: export_value(&self.export),
            upstream: self.upstream.as_ref().map(upstream_value),
        }
    }

    /// The root tracker as `newgit init` writes it: owns `.`, committed, read
    /// by the project's developers. Its history is the project's own Git
    /// history.
    pub fn root() -> Self {
        let mut definition = Self {
            name: ROOT_TRACKER.to_owned(),
            audience: "project-devs".to_owned(),
            paths: vec![Utf8PathBuf::from(".")],
            mount: Utf8PathBuf::from("."),
            follow: "main".to_owned(),
            claims: vec![".".to_owned()],
            exclusions: Vec::new(),
            git: true,
            maintainers: None,
            role: None,
            priority: 0,
            pinned: false,
            link: None,
            from: None,
            requires: Vec::new(),
            resources: Vec::new(),
            export: Vec::new(),
            upstream: None,
            excluded: Vec::new(),
            ownership: Vec::new(),
            parent: None,
            definition_rev: String::new(),
        };
        definition.definition_rev = definition
            .compute_definition_rev()
            .expect("the root definition serializes");
        definition
    }

    /// The access tracker as `newgit init` writes it: mounted at
    /// `.newgit/trackers/`, every tracker's paths and audience, at its own
    /// root. Its own tracker so the remote can make changing it the owner's
    /// alone.
    pub fn access() -> Self {
        let mut definition = Self {
            name: ACCESS_TRACKER.to_owned(),
            audience: "project-devs".to_owned(),
            paths: vec![Utf8PathBuf::from(DEFINITIONS_DIR)],
            mount: Utf8PathBuf::from(DEFINITIONS_DIR),
            follow: "main".to_owned(),
            claims: vec![".".to_owned()],
            exclusions: Vec::new(),
            git: true,
            maintainers: Some("owner".to_owned()),
            role: None,
            priority: 0,
            pinned: false,
            link: None,
            from: None,
            requires: Vec::new(),
            resources: Vec::new(),
            export: Vec::new(),
            upstream: None,
            excluded: Vec::new(),
            ownership: Vec::new(),
            parent: None,
            definition_rev: String::new(),
        };
        definition.definition_rev = definition
            .compute_definition_rev()
            .expect("the access definition serializes");
        definition
    }

    /// Whether its content is encrypted to its audience before it leaves
    /// this machine (#338): outside Git, and not `public`. A tracker outside
    /// Git always syncs when the project has a remote, so this is every one
    /// but a `public` one. There is no opt-out: content a server has to read
    /// is `public`. A tracker in Git stays plaintext (Git composes it on the
    /// server).
    pub fn encrypted_to_audience(&self) -> bool {
        !self.git && self.audience != "public"
    }

    /// Committed content with its own history, composed into workspaces
    /// rather than captured from files — every tracker in Git but root.
    pub fn carved(&self) -> bool {
        self.git && !self.owns_everything()
    }

    /// Owns `.`: everything no more specific tracker claims.
    pub fn owns_everything(&self) -> bool {
        self.paths.iter().any(|path| path.as_str() == ".")
    }

    /// Whether `relative` is this tracker's: what [`owner_of`] decides over
    /// the definitions [`resolve_ownership`] settled (this tracker, or a
    /// role alternative of it with the same claim). Before that, judged by
    /// its own claims alone.
    pub fn owns(&self, relative: &Utf8Path) -> bool {
        if self.ownership.is_empty() {
            return !owners_of(std::slice::from_ref(self), relative).is_empty();
        }
        self.ownership
            .iter()
            .filter(|(prefix, _)| under(relative, prefix))
            .max_by_key(|(prefix, _)| prefix_length(prefix))
            .is_some_and(|(_, owned)| *owned)
    }

    /// Mounted somewhere other than the workspace's root.
    pub fn mounted(&self) -> bool {
        self.mount.as_str() != "."
    }

    fn compute_definition_rev(&self) -> Result<String> {
        let contents =
            toml::to_string_pretty(&self.to_file()).map_err(|source| NewgitError::TomlWrite {
                label: format!("tracker `{}`", self.name),
                source,
            })?;
        let digest = Sha256::digest(contents.as_bytes());
        let hex: String = digest[..6]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(format!("sha256:{hex}"))
    }

    fn invalid(&self, reason: String) -> NewgitError {
        NewgitError::InvalidDefinition {
            kind: "tracker",
            name: self.name.clone(),
            reason,
        }
    }
}

/// Whether `contents` at `relative` (from the project root) is a definition
/// exactly as `newgit init` writes it by default: `root`'s or `access`'s, and
/// nobody's edit. Joining a project may replace such a file, which a copy
/// that could not join wrote for itself. A `storage` line is not counted:
/// newgit 0.11.0 and earlier wrote one, and it decides nothing now.
pub fn is_default_definition(relative: &Utf8Path, contents: &str) -> bool {
    let contents: String = contents
        .split_inclusive('\n')
        .filter(|line| !line.trim_start().starts_with("storage ="))
        .collect();
    [TrackerDefinition::root(), TrackerDefinition::access()]
        .iter()
        .any(|definition| {
            relative == Utf8Path::new(DEFINITIONS_DIR).join(format!("{}.toml", definition.name))
                && toml::to_string_pretty(&definition.to_file()).is_ok_and(|text| text == contents)
        })
}

/// Why `path`, normalized ([`normalize_path`]), is not workspace-relative:
/// absolute, empty, or reaching out with `..`. Every claim, exclusion, and
/// mount of a definition is held to it when the definition is loaded.
pub fn not_relative(path: &Utf8Path) -> Option<String> {
    (path.is_absolute()
        || path.as_str().is_empty()
        || path.components().any(|c| c.as_str() == ".."))
    .then(|| format!("path `{path}` must be workspace-relative"))
}

/// Why a definition's `mount`, as its file writes it, is refused when the
/// definition is loaded, or `None` when it is accepted: normalized
/// ([`normalize_path`], so `./a/` and `a//b` are `a` and `a/b`), it is `.`
/// or workspace-relative ([`not_relative`]). `newgit serve` holds a
/// definition landing on `main` to the same rule, with the same message
/// ([`crate::error::NewgitError::InvalidDefinition`]), so the two never
/// disagree about where a tracker sits.
pub fn mount_problem(written: &str) -> Option<String> {
    let mount = normalize_path(Utf8Path::new(written));
    if mount.as_str() == "." {
        return None;
    }
    not_relative(&mount)
}

/// A tracker path by its components alone, so `./.git`, `.git/` and `.git`
/// are one path: checked, compared, and written to `.gitignore` as one. `./`
/// is `.`. A path that is not workspace-relative (absolute, or with `..`) is
/// returned as written, for validation to refuse.
pub fn normalize_path(path: &Utf8Path) -> Utf8PathBuf {
    let mut normal = Utf8PathBuf::new();
    for component in path.components() {
        match component {
            Utf8Component::CurDir => {}
            Utf8Component::Normal(part) => normal.push(part),
            Utf8Component::ParentDir | Utf8Component::RootDir | Utf8Component::Prefix(_) => {
                return path.to_path_buf();
            }
        }
    }
    if normal.as_str().is_empty() && !path.as_str().is_empty() {
        return Utf8PathBuf::from(".");
    }
    normal
}

/// Whether `path` is a tracker's definition: a `.toml` file directly in
/// `.newgit/trackers/`, the files newgit reads definitions from.
fn is_definition_file(path: &Utf8Path) -> bool {
    let mut components = path.components().map(|component| component.as_str());
    components.next() == Some(".newgit")
        && components.next() == Some("trackers")
        && components
            .next()
            .is_some_and(|file| Utf8Path::new(file).extension() == Some("toml"))
        && components.next().is_none()
}

fn mount_depth(mount: &Utf8Path) -> usize {
    if mount.as_str() == "." {
        0
    } else {
        mount.components().count()
    }
}

impl TrackerDefinition {
    /// How specifically this tracker's own claims take `path`: the length of
    /// its longest claim covering it, or `None` when none does or one of its
    /// exclusions takes it out.
    pub fn claim_on(&self, path: &Utf8Path) -> Option<usize> {
        if self
            .exclusions
            .iter()
            .any(|excluded| path.starts_with(excluded))
        {
            return None;
        }
        self.paths
            .iter()
            .filter(|claim| claim.as_str() == "." || path.starts_with(claim))
            .map(|claim| {
                if claim.as_str() == "." {
                    0
                } else {
                    claim.as_str().len()
                }
            })
            .max()
    }
}

/// Whether `path` is `prefix` or under it, by whole components: `.` holds
/// everything.
fn under(path: &Utf8Path, prefix: &Utf8Path) -> bool {
    prefix.as_str() == "." || path.starts_with(prefix)
}

/// How specific a claim is: its length, `.` counting 0.
fn prefix_length(prefix: &Utf8Path) -> usize {
    if prefix.as_str() == "." {
        0
    } else {
        prefix.as_str().len()
    }
}

/// The tracker mounted deeper than `definition`, around `path`, that keeps
/// `definition`'s claim `claim` from reaching it (docs/design/trackers.md,
/// *Ownership*, rule 1): a deeper mount takes its whole mount from a claim
/// of `.` or of a directory around it, and from every claim of a tracker
/// in Git. Only a tracker outside Git reaches into a deeper mount, with a
/// claim inside it.
fn blocked_by<'a>(
    definitions: &'a [TrackerDefinition],
    definition: &TrackerDefinition,
    claim: &Utf8Path,
    path: &Utf8Path,
) -> Option<&'a TrackerDefinition> {
    let depth = mount_depth(&definition.mount);
    definitions.iter().find(|other| {
        other.mounted()
            && mount_depth(&other.mount) > depth
            && path.starts_with(&other.mount)
            && (definition.git || claim.as_str() == "." || other.mount.starts_with(claim))
    })
}

/// Every tracker that owns `path` among `definitions`: the one rule
/// (docs/design/trackers.md, *Ownership*) that the commit gate, split's
/// check, export, import, pull, and the workspace ([`TrackerDefinition::owns`])
/// all decide by.
///
/// A claim of a tracker whose mount holds `path`, covering `path`, and not
/// taken out by that tracker's own `!` exclusions, *reaches* it unless a
/// tracker mounted deeper holds `path` and the claim is `.`, or a directory
/// around that mount, or the tracker is in Git ([`blocked_by`]). The longest
/// reaching claim wins. Two trackers tie only on the very same claim, which
/// only role alternatives may make: both are returned, since a workspace
/// binds one. Empty: nothing owns `path`.
pub fn owners_of<'a>(
    definitions: &'a [TrackerDefinition],
    path: &Utf8Path,
) -> Vec<&'a TrackerDefinition> {
    let claims: Vec<(usize, &TrackerDefinition)> = definitions
        .iter()
        .filter(|definition| under(path, &definition.mount))
        .filter(|definition| {
            !definition
                .exclusions
                .iter()
                .any(|excluded| path.starts_with(excluded))
        })
        .filter_map(|definition| {
            definition
                .paths
                .iter()
                .filter(|claim| under(path, claim))
                .filter(|claim| blocked_by(definitions, definition, claim, path).is_none())
                .map(|claim| prefix_length(claim))
                .max()
                .map(|length| (length, definition))
        })
        .collect();
    let Some(best) = claims.iter().map(|(length, _)| *length).max() else {
        return Vec::new();
    };
    claims
        .into_iter()
        .filter(|(length, _)| *length == best)
        .map(|(_, definition)| definition)
        .collect()
}

/// The owner of `path` among `definitions` ([`owners_of`]). Of role
/// alternatives tied on one claim, one outside Git is named first, so a
/// gate asking "is this a file of a tracker outside Git?" refuses it
/// whichever one a workspace binds; then the deeper mount, then the lesser
/// name.
pub fn owner_of<'a>(
    definitions: &'a [TrackerDefinition],
    path: &Utf8Path,
) -> Option<&'a TrackerDefinition> {
    owners_of(definitions, path).into_iter().max_by(|a, b| {
        b.git
            .cmp(&a.git)
            .then_with(|| mount_depth(&a.mount).cmp(&mount_depth(&b.mount)))
            .then_with(|| b.name.cmp(&a.name))
    })
}

/// `definition`'s claims that reach nothing: a claim of a tracker in Git
/// inside a deeper mount, with the tracker mounted there. Such a claim
/// owns nothing ([`owners_of`]); `tracker list` says so.
pub fn unreached_claims<'a>(
    definitions: &'a [TrackerDefinition],
    definition: &'a TrackerDefinition,
) -> Vec<(&'a Utf8Path, &'a TrackerDefinition)> {
    if !definition.git {
        return Vec::new();
    }
    definition
        .paths
        .iter()
        .filter(|claim| claim.as_str() != ".")
        .filter_map(|claim| {
            blocked_by(definitions, definition, claim, claim).map(|mount| (claim.as_path(), mount))
        })
        .collect()
}

/// Whether a fork with audience `fork` is readable by no one its upstream's
/// audience `upstream` does not include: the same audience, or one inside
/// it. `public` holds every audience, and `project-devs` holds `user` (each
/// member their own) and `user:<login>` (the remote serves those to members
/// only). Any other two are not ordered, and are not within each other.
pub fn audience_within(fork: &str, upstream: &str) -> bool {
    fork == upstream
        || upstream == "public"
        || (upstream == "project-devs" && (fork == "user" || fork.starts_with("user:")))
}

/// A fork relation a definition may no longer state but that still binds
/// it: `fork` was a fork of `upstream` (in a parent commit's definitions, or
/// by this machine's record of it), and `audience` is what `upstream`'s was
/// then, when known. Dropping or changing `from` does not take the
/// upstream's history out of the fork's, so the ceiling stays.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct EarlierFork {
    pub fork: String,
    pub upstream: String,
    pub audience: Option<String>,
}

/// Every fork relation `definitions` state, as [`EarlierFork`]s for the
/// definitions that come after them.
pub fn forks_in(definitions: &[TrackerDefinition]) -> Vec<EarlierFork> {
    definitions
        .iter()
        .filter_map(|fork| {
            let upstream = fork.from.clone()?;
            let audience = definitions
                .iter()
                .find(|other| other.name == upstream)
                .map(|other| other.audience.clone());
            Some(EarlierFork {
                fork: fork.name.clone(),
                upstream,
                audience,
            })
        })
        .collect()
}

/// What is wrong with each fork in `definitions`, as `(tracker, why)`, each
/// `why` saying what to type: an upstream (`from`) that is not defined, an
/// audience wider than an upstream's, forks of each other in a cycle, or a
/// fork whose `from` was dropped or changed since `earlier` while its
/// audience is wider than the upstream it was a fork of. Everything the
/// upstream held when the fork was made is in the fork's history, so a fork
/// readable by more people discloses it, whatever its definition says now.
pub fn fork_problems(
    definitions: &[TrackerDefinition],
    earlier: &[EarlierFork],
) -> Vec<(String, String)> {
    let mut problems: Vec<(String, String)> = Vec::new();
    let find = |name: &str| definitions.iter().find(|other| other.name == name);
    let remove = |name: &str| format!("`newgit tracker remove {}`", tracker_path(name));
    for fork in definitions {
        let name = tracker_path(&fork.name);
        if let Some(from) = &fork.from {
            let up = tracker_path(from);
            // Follow `from` up: a chain that comes back to this fork never
            // reaches a history of its own.
            let mut at = from.clone();
            let mut cycle = false;
            for _ in 0..=definitions.len() {
                if at == fork.name {
                    cycle = true;
                    break;
                }
                match find(&at).and_then(|next| next.from.clone()) {
                    Some(next) => at = next,
                    None => break,
                }
            }
            if cycle {
                problems.push((
                    fork.name.clone(),
                    format!(
                        "it is a fork of `{up}` (`from`), and following `from` comes back to \
                         `{name}`: a fork starts at another tracker's history, so two can't be \
                         forks of each other. Fix `from` in `{name}`'s definition, or {}",
                        remove(&fork.name)
                    ),
                ));
                continue;
            }
            match find(from) {
                None => problems.push((
                    fork.name.clone(),
                    format!(
                        "it is a fork of `{up}` (`from`), which is not defined, and `{up}`'s \
                         audience is the ceiling on `{name}`'s. Restore `{up}`'s definition \
                         (`git checkout -- .newgit/trackers/{up}.toml` if it was deleted), or {}",
                        remove(&fork.name)
                    ),
                )),
                Some(upstream) if !audience_within(&fork.audience, &upstream.audience) => {
                    problems.push((
                        fork.name.clone(),
                        format!(
                            "its audience `{}` is wider than `{up}`'s `{}`, and it is a fork of \
                             `{up}` (`from`): its history holds `{up}`'s, so it may be read by \
                             no one `{up}` is not. Set `audience = \"{}\"` (or a narrower one) \
                             in `{name}`'s definition, or {}",
                            fork.audience,
                            upstream.audience,
                            upstream.audience,
                            remove(&fork.name)
                        ),
                    ));
                }
                Some(_) => {}
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for was in earlier.iter().filter(|was| was.fork == fork.name) {
            if fork.from.as_deref() == Some(was.upstream.as_str())
                || !seen.insert(was.upstream.clone())
            {
                continue;
            }
            let up = tracker_path(&was.upstream);
            let ceiling = find(&was.upstream)
                .map(|upstream| upstream.audience.clone())
                .or_else(|| was.audience.clone());
            let now = match &fork.from {
                Some(from) => format!("now says `from = \"{}\"`", tracker_path(from)),
                None => "no longer says `from`".to_owned(),
            };
            let why = match ceiling {
                Some(ceiling) if audience_within(&fork.audience, &ceiling) => continue,
                Some(ceiling) => format!(
                    "it was a fork of `{up}` and its definition {now}, but its history still \
                     holds `{up}`'s, so its audience can't be wider than `{up}`'s `{ceiling}`, \
                     and `{}` is. Put back `from = \"{up}\"` with an audience of `{ceiling}` or \
                     narrower. A fork is never detached: to share something more widely, make a \
                     new tracker (`newgit tracker create <name>`) and capture into it only what \
                     may be shared",
                    fork.audience
                ),
                None => format!(
                    "it was a fork of `{up}` and its definition {now}, but its history still \
                     holds `{up}`'s, and `{up}` is not defined, so its ceiling can't be checked. \
                     Restore `{up}`'s definition and put back `from = \"{up}\"`, or {}",
                    remove(&fork.name)
                ),
            };
            problems.push((fork.name.clone(), why));
        }
    }
    problems
}

/// [`fork_problems`], refusing the first.
pub fn check_forks(definitions: &[TrackerDefinition], earlier: &[EarlierFork]) -> Result<()> {
    match fork_problems(definitions, earlier).into_iter().next() {
        None => Ok(()),
        Some((name, reason)) => Err(NewgitError::InvalidDefinition {
            kind: "tracker",
            name: tracker_path(&name),
            reason,
        }),
    }
}

/// Settle who owns what across every tracker. A path's owner is decided by
/// [`owners_of`], so trackers may nest — `apps` can hold `apps/electron`
/// for another tracker — but no two may claim the identical path (role
/// alternatives aside), and only one may own `.`. Fills in each
/// definition's `ownership`, which [`TrackerDefinition::owns`] reads, and
/// `excluded` (paths inside its own it does not own). Forks are checked apart
/// ([`fork_problems`]): a fork that needs fixing must not stop the commands
/// that fix it.
pub fn resolve_ownership(definitions: &mut [TrackerDefinition]) -> Result<()> {
    let roots: Vec<&str> = definitions
        .iter()
        .filter(|definition| definition.owns_everything())
        .map(|definition| definition.name.as_str())
        .collect();
    if roots.len() > 1 {
        return Err(NewgitError::TrackerPathConflict {
            left: roots[0].to_owned(),
            right: roots[1].to_owned(),
            path: Utf8PathBuf::from("."),
        });
    }
    for (index, left) in definitions.iter().enumerate() {
        for right in &definitions[index + 1..] {
            // Trackers sharing a role are alternatives — an instance binds
            // one of them — so they may claim the very same paths.
            if left.role.is_some() && left.role == right.role {
                continue;
            }
            for path in &left.paths {
                if right.paths.contains(path) {
                    return Err(NewgitError::TrackerPathConflict {
                        left: left.name.clone(),
                        right: right.name.clone(),
                        path: path.clone(),
                    });
                }
            }
        }
    }
    // Every path where `owners_of` can change its answer: the decision
    // for any path is the decision for the longest of these holding it, so
    // deciding each one once is deciding every path.
    let mut decisive: Vec<Utf8PathBuf> = std::iter::once(Utf8PathBuf::from("."))
        .chain(definitions.iter().flat_map(|definition| {
            definition
                .paths
                .iter()
                .chain(&definition.exclusions)
                .cloned()
                .chain(definition.mounted().then(|| definition.mount.clone()))
        }))
        .collect();
    decisive.sort();
    decisive.dedup();
    let settled: Vec<Vec<(Utf8PathBuf, bool)>> = definitions
        .iter()
        .map(|definition| {
            decisive
                .iter()
                .filter(|prefix| definition.paths.iter().any(|claim| under(prefix, claim)))
                .map(|prefix| {
                    let owned = owners_of(definitions, prefix)
                        .iter()
                        .any(|owner| std::ptr::eq(*owner, definition));
                    (prefix.clone(), owned)
                })
                .collect()
        })
        .collect();
    for (definition, ownership) in definitions.iter_mut().zip(settled) {
        definition.excluded = ownership
            .iter()
            .filter(|(_, owned)| !owned)
            .map(|(prefix, _)| prefix.clone())
            .collect();
        definition.ownership = ownership;
    }
    Ok(())
}

/// Whether a symlink at `link` (relative to `root`) whose target is written
/// `target` stays inside `root`, judged from the text alone: the target is
/// relative and its `..`s never climb above `root`. This is what a stored
/// link means on any machine, which is why checkout judges a lane's links
/// by it; capture additionally resolves the link on disk
/// ([`link_resolves_inside`]).
pub fn link_target_inside(link: &Utf8Path, target: &Utf8Path) -> bool {
    if target.as_str().is_empty() {
        return false;
    }
    let mut depth: Vec<&str> = link
        .parent()
        .into_iter()
        .flat_map(|parent| parent.components())
        .filter_map(|component| match component {
            Utf8Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect();
    for component in target.components() {
        match component {
            Utf8Component::CurDir => {}
            Utf8Component::Normal(part) => depth.push(part),
            Utf8Component::ParentDir => {
                if depth.pop().is_none() {
                    return false;
                }
            }
            Utf8Component::RootDir | Utf8Component::Prefix(_) => return false,
        }
    }
    true
}

/// Whether the symlink at `root/link` resolves inside `root` on disk, as
/// well as by its text: a relative target can still leave through another
/// link along the way. A dangling link is judged by its text alone.
pub fn link_resolves_inside(root: &Utf8Path, link: &Utf8Path, target: &Utf8Path) -> bool {
    if !link_target_inside(link, target) {
        return false;
    }
    match (
        std::fs::canonicalize(root.join(link)),
        std::fs::canonicalize(root),
    ) {
        (Ok(resolved), Ok(root)) => resolved.starts_with(root),
        _ => true,
    }
}

/// The first directory along `relative` (excluding `relative` itself) that
/// is a symlink, with its target. Anything found "under" such a directory is
/// really wherever the link leads, so a walk must not go through it.
pub fn symlinked_parent(
    root: &Utf8Path,
    relative: &Utf8Path,
) -> Option<(Utf8PathBuf, Utf8PathBuf)> {
    let mut prefix = Utf8PathBuf::new();
    let parent = relative.parent()?;
    for component in parent.components() {
        prefix.push(component);
        let absolute = root.join(&prefix);
        let metadata = std::fs::symlink_metadata(&absolute).ok()?;
        if metadata.is_symlink() {
            let target = std::fs::read_link(&absolute)
                .ok()
                .and_then(|target| Utf8PathBuf::from_path_buf(target).ok())
                .unwrap_or_else(|| Utf8PathBuf::from("?"));
            return Some((prefix, target));
        }
        if !metadata.is_dir() {
            return None;
        }
    }
    None
}

/// Files a tracker owns inside a workspace, as (relative, absolute) pairs,
/// sorted by relative path. Missing paths are simply absent.
///
/// A symlink is listed as itself — the absolute path is the link, never what
/// it points at — and a symlink to a directory is not descended into, as
/// Git does. Callers that read content check [`std::fs::symlink_metadata`]
/// and must not follow it. A tracked path under a symlinked directory is
/// refused ([`NewgitError::SymlinkedParent`]).
pub fn collect_owned_files(
    workspace: &Utf8Path,
    definition: &TrackerDefinition,
) -> Result<Vec<(Utf8PathBuf, Utf8PathBuf)>> {
    let mut files = collect_files(workspace, &definition.paths)?;
    files.retain(|(relative, _)| definition.owns(relative));
    Ok(files)
}

/// Files under the given root-relative paths, as (relative, absolute) pairs,
/// sorted by relative path. Missing paths are simply absent.
pub fn collect_files(
    root: &Utf8Path,
    paths: &[Utf8PathBuf],
) -> Result<Vec<(Utf8PathBuf, Utf8PathBuf)>> {
    let mut files = Vec::new();
    for relative in paths {
        if let Some((link, target)) = symlinked_parent(root, relative) {
            return Err(NewgitError::SymlinkedParent {
                path: relative.clone(),
                link,
                target,
            });
        }
        walk(root, relative, &mut files)?;
    }
    files.sort();
    Ok(files)
}

/// Every file under `root`, as (root-relative, absolute) pairs, sorted.
pub fn collect_all_files(root: &Utf8Path) -> Result<Vec<(Utf8PathBuf, Utf8PathBuf)>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(root).map_err(|source| NewgitError::io(root, source))? {
        let entry = entry.map_err(|source| NewgitError::io(root, source))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(NewgitError::NonUtf8Path(entry.path().display().to_string()));
        };
        walk(root, Utf8Path::new(name), &mut files)?;
    }
    files.sort();
    Ok(files)
}

fn walk(
    workspace: &Utf8Path,
    relative: &Utf8Path,
    files: &mut Vec<(Utf8PathBuf, Utf8PathBuf)>,
) -> Result<()> {
    let absolute = workspace.join(relative);
    // `symlink_metadata`, never `metadata`: a link is listed as itself and
    // never descended into, so nothing outside the root is ever walked.
    let Ok(metadata) = std::fs::symlink_metadata(&absolute) else {
        return Ok(());
    };
    if metadata.is_file() || metadata.is_symlink() {
        files.push((relative.to_path_buf(), absolute));
        return Ok(());
    }
    if !metadata.is_dir() {
        return Ok(());
    }
    for entry in
        std::fs::read_dir(&absolute).map_err(|source| NewgitError::io(&absolute, source))?
    {
        let entry = entry.map_err(|source| NewgitError::io(&absolute, source))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(NewgitError::NonUtf8Path(entry.path().display().to_string()));
        };
        walk(workspace, &relative.join(name), files)?;
    }
    Ok(())
}

/// Content-addressed revision of a set of files: `hex12` over sorted
/// (path, length, bytes). Identical content dedupes to the same rev.
pub fn content_rev(files: &[(Utf8PathBuf, Utf8PathBuf)]) -> Result<String> {
    let mut hasher = Sha256::new();
    for (relative, absolute) in files {
        // A link is its target's text, as Git stores it: hashing what it
        // points at would read outside the workspace.
        let is_link = std::fs::symlink_metadata(absolute).is_ok_and(|meta| meta.is_symlink());
        let bytes = if is_link {
            let target =
                std::fs::read_link(absolute).map_err(|source| NewgitError::io(absolute, source))?;
            let mut bytes = b"\0symlink\0".to_vec();
            bytes.extend_from_slice(target.as_os_str().as_encoded_bytes());
            bytes
        } else {
            std::fs::read(absolute).map_err(|source| NewgitError::io(absolute, source))?
        };
        hasher.update(relative.as_str().as_bytes());
        hasher.update([0]);
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    let digest = hasher.finalize();
    Ok(digest[..6]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use camino::Utf8PathBuf;

    use super::*;

    fn definition(name: &str, paths: &[&str]) -> TrackerDefinition {
        TrackerDefinition {
            name: name.to_owned(),
            audience: "project-devs".to_owned(),
            paths: paths.iter().map(Utf8PathBuf::from).collect(),
            mount: Utf8PathBuf::from("."),
            follow: "main".to_owned(),
            claims: paths.iter().map(|path| (*path).to_owned()).collect(),
            exclusions: Vec::new(),
            git: false,
            maintainers: None,
            role: None,
            priority: 0,
            pinned: false,
            link: None,
            from: None,
            requires: Vec::new(),
            resources: Vec::new(),
            export: Vec::new(),
            upstream: None,
            excluded: Vec::new(),
            ownership: Vec::new(),
            parent: None,
            definition_rev: "sha256:000000000000".to_owned(),
        }
    }

    #[test]
    fn the_most_specific_owner_wins_and_identical_claims_conflict() {
        let mut defs = [
            definition("a", &["src/generated"]),
            definition("b", &["src/generated/sdk"]),
            TrackerDefinition::root(),
        ];
        resolve_ownership(&mut defs).expect("nesting is allowed");
        assert_eq!(
            defs[0].excluded,
            vec![Utf8PathBuf::from("src/generated/sdk")]
        );
        assert!(defs[1].excluded.is_empty());
        assert_eq!(
            defs[2].excluded,
            vec![
                Utf8PathBuf::from("src/generated"),
                Utf8PathBuf::from("src/generated/sdk")
            ]
        );
        assert!(defs[0].owns(Utf8Path::new("src/generated/types.ts")));
        assert!(!defs[0].owns(Utf8Path::new("src/generated/sdk/client.ts")));
        assert!(defs[2].owns(Utf8Path::new("README.md")));
        assert!(!defs[2].owns(Utf8Path::new("src/generated/types.ts")));

        let mut clash = [
            definition("a", &[".env.local"]),
            definition("b", &[".env.local"]),
        ];
        assert!(matches!(
            resolve_ownership(&mut clash),
            Err(NewgitError::TrackerPathConflict { .. })
        ));
    }

    #[test]
    fn access_is_mounted_at_the_definitions_and_root_owns_the_rest() {
        let access = TrackerDefinition::access();
        assert!(access.carved() && access.mounted());
        assert_eq!(access.paths, vec![Utf8PathBuf::from(".newgit/trackers")]);
        assert!(!TrackerDefinition::root().carved() && TrackerDefinition::root().git);
        // Nobody else may own `.newgit`: the root tracker holds it.
        let error = TrackerDefinition::new(
            "sneaky",
            "project-devs".to_owned(),
            vec![Utf8PathBuf::from(".newgit")],
        )
        .expect_err("`.newgit` is the root tracker's");
        assert!(error.to_string().contains("may not reach into"), "{error}");
    }

    #[test]
    fn claims_are_relative_to_the_mount_and_can_exclude() {
        let path = Utf8Path::new(".newgit/trackers/t3code.toml");
        let definition = TrackerDefinition::from_text(
            "t3code",
            path,
            "audience = \"public\"\ngit = true\nmount = \"apps/t3code\"\nfollow = \"newgit\"\npaths = [\".\", \"!node_modules/\"]\n",
        )
        .expect("a mounted definition");
        assert_eq!(definition.mount, Utf8PathBuf::from("apps/t3code"));
        assert_eq!(definition.follow, "newgit");
        assert_eq!(definition.paths, vec![Utf8PathBuf::from("apps/t3code")]);
        assert_eq!(
            definition.exclusions,
            vec![Utf8PathBuf::from("apps/t3code/node_modules")]
        );
        assert!(definition.owns(Utf8Path::new("apps/t3code/src/x.ts")));
        assert!(!definition.owns(Utf8Path::new("apps/t3code/node_modules/react/index.js")));
        // What it writes back is what it read.
        let text = toml::to_string_pretty(&definition.to_file()).expect("serializes");
        assert!(text.contains("mount = \"apps/t3code\""), "{text}");
        assert!(text.contains("\"!node_modules/\""), "{text}");

        let outside = TrackerDefinition::from_text(
            "env",
            path,
            "audience = \"user\"\nmount = \"apps\"\npaths = [\".env\"]\n",
        )
        .expect("a tracker outside Git is mounted too, and never pinned");
        assert_eq!(outside.paths, vec![Utf8PathBuf::from("apps/.env")]);
    }

    #[test]
    fn invalid_definition_error_names_tracker() {
        let error = TrackerDefinition::new(
            "runtime-env",
            "project-devs".to_owned(),
            vec![Utf8PathBuf::from("../.env")],
        )
        .expect_err("a tracker path outside the workspace is invalid");

        assert_eq!(
            error.to_string(),
            "tracker `runtime-env` is invalid: path `../.env` must be workspace-relative"
        );
    }

    /// Every definition in history before it was deleted carries
    /// `merge_with_source`, and compose reads definitions out of history.
    #[test]
    fn a_definition_from_history_with_merge_with_source_still_loads() {
        let definition = TrackerDefinition::from_text(
            "env",
            Utf8Path::new(".newgit/trackers/env.toml"),
            "audience = \"user\"\nmerge_with_source = true\npaths = [\".env\"]\n",
        )
        .expect("loads");
        let written = toml::to_string_pretty(&definition.to_file()).expect("serializes");
        assert!(!written.contains("merge_with_source"), "{written}");
    }

    /// A misspelled key that has a default would otherwise be dropped, and
    /// the tracker would quietly act on the default instead.
    #[test]
    fn a_misspelled_key_is_rejected_rather_than_ignored() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(temp.path().join("env.toml")).expect("utf8 path");
        std::fs::write(
            &path,
            r#"audience = "project-devs"
merge_with_sauce = true
"#,
        )
        .expect("write definition");

        let error = TrackerDefinition::from_file("env", &path)
            .expect_err("a key newgit does not understand is an error");
        let message = error.to_string() + &format!("{error:?}");
        assert!(message.contains("merge_with_sauce"), "names the bad key");
        assert!(message.contains("audience"), "names the valid keys");
    }
}
