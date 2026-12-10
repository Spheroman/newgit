# newgit definition reference

Every key in a newgit definition file, what it accepts, and what it defaults
to. Printed by `newgit reference`, so it is on disk wherever the binary is.

`newgit reference` lists the sections; `newgit reference <name>` prints one
(`resource` brings its subsections with it); `newgit reference all` prints the
whole document.

An agent setting newgit up for someone: read `newgit reference agents` first.

The design narrative — why trackers and resources are the only two
primitives, what each one is for — lives in `docs/design/spec.md` at
<https://github.com/Spheroman/newgit>. This page is the lookup table.

Definitions are TOML. The name of a tracker or resource comes from its
filename, never from a key inside the file.

Every key below is the complete list for its table: a key newgit does not
recognize is an error naming the file, the key, and what was expected, never
a line quietly skipped. A misspelled `ownership` would otherwise decide what
`newgit remove` may delete, and a misspelled `git` would keep a tracker out
of Git — both by defaulting, silently.

```
.newgit/                 root's, except trackers/
  config.toml            project settings          committed
  trackers/<name>.toml   tracker definitions       committed; the `access` tracker
  resources/<name>.toml  resource definitions      committed
  scripts/<name>         scripts hooks call        committed
  pins/<name>            a mounted tracker's commit; in its parent's history only, never in a workspace
  branches/ checkpoints/ logs/ state/ local/   local, gitignored
  local/trackers.git     every tracker's history   local, gitignored
  installs/              built trees, shared       local, gitignored
```

---

## Agents — setting newgit up for someone

You are probably here because someone installed newgit and asked you to set
it up. Assume they know nothing about it beyond the name. They are relying on
you to find out what newgit can do for *their* project and to show them.

**`newgit init` is not the setup.** On its own it leaves the two built-in
trackers (`root` and `access`) and no resources. Every spawn then gets the
code and nothing else: no `.env.local`, no installed dependencies, no dev
server, no database. That is `git worktree` with extra steps, and anyone who
only sees that will reasonably decide newgit isn't worth keeping. A useful
setup gives every instance what the project needs to run. Spawn should give
them a branch they can run right away, and undo should put back the env and
data as well as the code.

### Look before you ask

Read the project before you propose anything. Most of what a setup needs is
already visible:

```sh
git status --short --ignored        # ignored files the project needs: tracker candidates
ls -a; cat package.json             # or pyproject.toml, Cargo.toml, Makefile, …
newgit resource templates           # what each template is for
```

| you find | it becomes |
| --- | --- |
| `.env`, `.env.local`, `.envrc`, `config/*.local.*`, a credentials file that is gitignored | a tracker outside Git: `audience = "user"` if each person has their own, `project-devs` if the team shares one |
| a lockfile (`pnpm-lock.yaml`, `package-lock.json`, `uv.lock`, `Cargo.lock`, …) | an install resource: `--template pnpm` for pnpm, `--template install` for anything else |
| a `dev` / `start` script, a server entry point | `--template process`: its own port, started for each instance |
| `supabase/` | `--template supabase`: its own stack and ports per instance, with snapshots on checkpoint |
| Postgres installed on the host (`brew services`, apt), no Docker | `newgit resource add database --template postgres`: a cluster of its own per instance, `DATABASE_URL` |
| a `compose.yaml` / `docker-compose.yml` with a database service | `newgit resource add database --template compose`: a Compose project per instance, `DATABASE_URL` |
| one shared host Postgres every instance must use, or a schema from migrations | `--template command-snapshot` or `command-snapshot-migrations`: a database per instance inside it |
| two env files for one thing (`.env.staging`, `.env.local-db`) | two trackers sharing a `role`, so each spawn picks one (`--use`) |
| an app or package in a monorepo that only some branches touch | a tracker in Git (`--git --path apps/x`), dropped from a spawn with `--drop` |
| local agent notes or settings (`CLAUDE.local.md`, scratch plans) | a `user` tracker, so the notes go with each branch and come back on undo |
| a hard-coded port in a committed config file | a `[[render]]` on that resource (`newgit reference render`) |
| a GitHub remote and `gh` in use | nothing to add. `git push` and `gh pr create` work from a workspace |

### Be creative

The table above is a starting point, not the whole menu. newgit is a new kind
of tool, and neither you nor the user will have habits for most of what it
can do. Don't stop at copying a setup you'd build with worktrees and a
`.env` file. **Shape the tools to the project, not the project to a
preconceived notion of what the tool can do.** Trackers, roles, priorities,
audiences, and resources combine freely. Look for where this project hurts
and build the setup around that. Some patterns:

- **A shared database by default, a branch database when you need one.** If
  the database stack is slow or expensive to spin up, giving every branch its
  own wastes most of that. Make two trackers that fill the `db` role. The
  default points every instance at one shared database. The other brings a
  per-branch stack, for schema changes, migrations, or tests that need
  isolation:

  ```toml
  # .newgit/trackers/shared-db.toml — what a spawn gets unless asked
  audience = "project-devs"
  role = "db"
  priority = 10
  paths = [".env.db"]              # points at the one shared database

  # .newgit/trackers/branch-db.toml — `--use branch-db`, or swap in later
  audience = "project-devs"
  role = "db"
  paths = [".env.db"]              # points at 127.0.0.1:54322
  resources = ["supabase"]         # a stack of its own, started only here
  ```

  Both trackers own `.env.db`, which is allowed because they share a role and
  are never bound together. The branch copy names a default port, and a
  `[[render]]` in the `supabase` resource replaces it with the instance's own
  (`{{ports.db}}`), so each branch's `.env.db` points at its own stack.

  A branch that turns out to need its own database runs `newgit tracker use
  branch-db`. That swaps the role over and starts the stack, with no respawn.
- **Live keys you only get when you ask.** Put test and live API keys in two
  trackers sharing a role, and give the live one a negative `priority`. Then
  no spawn, and so no unattended agent, binds live credentials unless someone
  passes `--use`.
- **A monorepo where each branch carries only what it touches.** Make each app
  a tracker in Git with a negative `priority`. A spawn checks out only the apps
  it binds. An install that builds `{{bound.paths}}` installs only those, and
  the install store keys on the binding, so branches working on the same app
  share one tree.
- **Agent notes that move with the branch.** A `user` tracker over
  `CLAUDE.local.md` or a `notes/` directory keeps an agent's plans and
  scratch work with its branch. They're checkpointed and undone with the
  code, and never show up in a diff.
- **Data you can rewind.** A database resource that snapshots on checkpoint
  makes `undo` restore the data along with the code. That makes it safe to
  let an agent run a destructive migration.
- **Anything with a handle.** The `external` template wraps whatever another
  system owns, like a preview deploy, a tunnel, or a cloud sandbox. Its URL
  becomes an export every other resource can read, and `remove` tears it down.
- **Different people, different views.** Audiences go down to `user:<login>`.
  The ops credentials one person holds can be a tracker only they ever
  receive, inside a project everyone else works on too.

Check each idea against the reference before you propose it, and run it
through *Prove it works* like everything else. If the project needs something
newgit can't express, say so plainly rather than bending the project to fit.
Proposing one of these is also the best way to show a new user why newgit is
worth keeping.

### Explain it, then ask

**We highly recommend explaining what newgit does before you ask the user
anything.** Someone who has never heard of a tracker can't tell you which
trackers they want. Asked cold, they will either guess or say "whatever you
think", and you lose the one input only they can give. Ask them before
they understand newgit and the questions read as busywork.

Start with what newgit is, in a few sentences. Each branch becomes an
*instance*: its own workspace with everything it needs to run. *Trackers*
hold the files Git shouldn't, like env files and local config. Each has its
own history, and by default is never committed. *Resources* are what each
branch has to rebuild or run, like installs, dev servers and databases. A
*checkpoint* saves all of it, and `undo` puts it all back. Use these words.
The user will see them in every command, so this is when to learn them.

Then tell them what you found and what each piece gets them. Keep it short.
For example:

> newgit gives each branch its own copy of the project, ready to run. Files
> Git shouldn't hold go in *trackers*, and the things each branch has to
> install or run are *resources*. For this project I'd set up:
> - a tracker for your `.env.local`, copied into every branch and versioned
>   but never committed, so a branch an agent broke can be undone env and
>   all;
> - `pnpm install`, built once per lockfile and shared, so a new branch
>   doesn't reinstall;
> - `pnpm dev` on its own port in each branch, so five can run side by side;
> - your Supabase database, one per branch, snapshotted on checkpoint.
>
> Should `.env.local` be per-person, or shared with your team? Do you also
> point at a staging database sometimes? I can make that a second env you
> pick at spawn time.

Only then **ask about trackers**, because those are the ones you can't
infer:

- Which ignored files does a branch need in order to run? You will have found
  some of them. Ask whether there are others, such as files that live outside
  the repository today and get copied in by hand.
- Who should see each one: just them (`user`), the team (`project-devs`), or
  everyone (`public`, which ships in exports)? Default to `user` for anything
  with credentials in it.
- Are there alternatives they switch between, like a local and a staging
  database or a test and a live API key? Those become trackers sharing a
  `role`.
- Is there anything they would want undo to bring back that Git doesn't
  hold?

If they don't care to choose, set up what you found with the safe defaults and
tell them what you picked.

### Build it

```sh
newgit init
newgit tracker create runtime-env --audience user
newgit tracker track runtime-env .env.local
newgit tracker capture runtime-env --from-store   # seed it from the file that's already there
newgit resource add deps --template pnpm
newgit resource add app --template process
```

**Edit `.newgit/` in the project root, never in a workspace.** newgit reads
every definition, and every `{{scripts}}` script, from the project root
where `newgit init` ran. A workspace holds a copy of `.newgit/` like any
other committed file, and an edit there changes nothing until it reaches
the project root.

`resource add` lists the lines that hold a template's placeholder (`EDIT
ME: …`, `EDIT_ME_PROJECT`); replace each, and `newgit resource check` fails
until you have. Then read the rest of every generated file in
`.newgit/resources/`, such as the dev command. A template's other defaults
are guesses, and a wrong guess shows up as a failed spawn later. `newgit
reference <section>` has every key. If a resource needs a `[[render]]`, run
`newgit render --check`.

Give every port the project's dev tools open a `[ports]` entry and pass it
to the tool explicitly: a `--port` flag, the env variable it reads, or a
`[[render]]` of its config. That includes a second port a tool picks for
itself, like `remix dev`'s, which otherwise scans for a free one and can
take a port newgit claimed for another instance (`newgit reference ports`).

Make sure an install resource declares `[identity] produces`, the directory
the install writes (`node_modules`, `.venv`). That is what lets later
instances with the same lockfile be cloned from the install store instead of
installing again. The `pnpm` template sets it; the `install` template leaves
it as `EDIT ME`, and an install without it is never shared.

What no template can guess for you:

- **Give every port explicitly.** A tool that picks its own ports (a
  live-reload or HMR socket, an inspector, a second server it starts) picks
  the same ones in every instance, or wanders off the one newgit allocated
  when that is busy. Give each a `[ports.<name>]` and hand it in: a flag
  (`--port $WEB_PORT`), a variable the tool reads, or a `[[render]]` into
  its config.
- **Build before you serve.** A dev server that needs a build or codegen
  step first does it in `prepare`, or before `exec` in its action (`npm run
  build && exec npm run start`).
- **`[ready]` says what "up" means**, and its `timeout_seconds` is a
  deadline: past it the resource is down and `spawn` exits 1. Without one,
  up is its port answering. Set the timeout to a real cold start.
- **An edit does not reach a live instance.** `newgit status` names each
  resource bound from an older definition, and the command that applies
  the new one.

Commit `.newgit/` the way `init` says to, on a branch if the project works
that way. A spawn reads definitions from the store, but teammates and CI only
see what is committed.

### Prove it works

Don't hand it over until a real spawn comes up:

```sh
newgit resource check             # nothing named is missing, no placeholder left, every program installed
newgit spawn newgit-try
newgit status newgit-try          # every resource ready; if not, it says why
newgit env newgit-try             # ports and exports, labeled by where they came from
newgit run newgit-try -- <the project's test or health check>
newgit checkpoint newgit-try --verify
newgit spawn newgit-try-2          # a second one, side by side
newgit ports --check              # every claimed port held by its own instance; declare any `warn`
newgit remove newgit-try-2
newgit remove newgit-try
```

Fix what fails and run it again. Every hook's run has its own log in
`.newgit/logs/<instance>/`; `spawn` prints that directory, and `status`
names the log of whatever failed. A setup that fails on its first spawn is
worse than not setting it up at all.

### Wire up the tools they already use

- **Claude Code:** `newgit claude-code install`. Then every `claude
  --worktree`, background session, and worktree-isolated subagent gets a full
  instance instead of a bare worktree.
- **T3 Code:** the `Spheroman/t3code` fork turns each thread into an instance
  and stops its resources when the thread is settled. Mention it if they use
  T3 Code.
- **A newgit remote** (`newgit login`, `newgit remote add`) lets checkpoints
  travel, so a teammate's or cloud agent's branch comes up locally with its
  uncommitted work. The hosted one, `https://newgit.dev`, takes any GitHub
  account, with up to 5 projects each. It pauses for everyone while the last
  week's bill is over its budget and reopens on its own, so don't promise it
  is always up. `newgit serve` runs a remote on their own machine instead
  (`newgit serve --help`). Offer one; don't link without asking.

### Show them

Finish with a demonstration rather than just a summary. Spawn two instances
side by side and show that they run on different ports at once. Checkpoint
one, break something in it, and `undo` it. Then leave them a short list of
the commands they will use every day: `spawn`, `status`, `checkpoint`,
`undo`, `remove`. Also say what you set up and what you chose not to.

### Guardrails

- Out of Git by default is the point. Never set `git = true` on a tracker
  that owns a credentials file, never give one a `public` audience, and never
  widen an audience without asking.
- Ask before anything that leaves the machine: `newgit remote add`, `members
  add`, `export --remote`.
- newgit does not rewrite history, so don't work around it by doing so
  yourself.
- Be honest about the limits. newgit needs git 2.38+ and a Unix-like OS.
  An install whose lockfile no other instance has built runs the package
  manager for real: npm and pip copy a full tree each time, while pnpm, uv,
  and bun mostly hardlink. Later instances with the same lockfile are cloned
  from the install store (`newgit reference installs`).

---

## Tracker — `.newgit/trackers/<name>.toml`

A named, versioned history of file content. Create with `newgit tracker
create`; hand-edit afterwards.

Two trackers always exist: `root` owns `.` — every path no more specific
tracker claims, `.newgit/` (resources, scripts, config) included — and its
history starts as the project's Git history; `access` is mounted at
`.newgit/trackers` with `paths = ["."]`, so it holds every tracker's
definition but a child's (see below), with `maintainers = "owner"`. A
tracker is *mounted* at a path inside its parent and claims paths relative
to its mount. Ownership nests, so `root` owning `.` and `runtime-env` owning
`.env.local` do not conflict:

The longest claim that reaches a path owns it. A claim reaches a path
under it unless a tracker mounted deeper holds the path and the claim is
`.`, or a directory around that mount, or the claiming tracker is in Git.
So only a tracker outside Git reaches into another's mount, with a claim
inside it: `paths = ["apps/t3code/.env"]` owns that file just as `mount =
"apps/t3code"`, `paths = [".env"]` would.

A claim starting with `!` takes its own tracker out of the running for what
it excludes; a path no reaching claim takes is owned by nothing, and a
commit changing it is refused when it leaves the machine. Two trackers
claiming the identical path is an error, except between role alternatives.
`newgit tracker list` marks a claim of a tracker in Git inside a deeper
mount, which owns nothing.

Every tracker has a history, and `git` says where it lives. By default
(`git = false`) a tracker is outside Git: its files are never committed, and
newgit captures them into the tracker's own history. That is where a `.env` belongs,
and also where content that is not sensitive but is not source either (agent
notes, db snapshots) goes. A tracker with `git = true` is committed with Git,
as ordinary source with its own history, stored relative to its own root —
`root`, `access`, and anything made with `newgit tracker create <name> --git
--path <path>`, which mounts a new tracker at that path in one commit: the
files move into it and the tracker that held them (usually root) *pins* its
first commit (`.newgit/pins/<name>`, a gitlink in that tracker's own
history). History before the carve stays where it was, so no commit id
changes. You commit to a tracker in Git with Git; `newgit tracker capture`
and `track` refuse it. `newgit tracker create <name> --git --mount <dir>
--from <repo> [--from-branch <branch>]` brings in another repository's
history instead: the branch (its `HEAD` by default) becomes the tracker's
`main` unchanged, ids and signatures intact, and one commit mounts it at
`<dir>`, an empty directory: one ordinary commit holding its files. Its
history stays in its own repository and never enters this project's, so
`git log` under the mount starts there. A `--from` path is relative to where you
run it. `newgit pull <tracker>...` moves its pin to its `follow` ref in one
commit, after taking what is new on an export target rooted at it and
merging its `upstream` (the outside project it forks), and
`newgit pull` alone does it for every tracker in Git mounted here, at any
depth, still one commit on the branch it runs on (a child's pin moves by a
commit in the tracker that mounts it first). No tracker's `main` moves until
`newgit merge`, and nothing else moves a pin on your behalf. `newgit clone` fetches only
the commits root pins of a mounted tracker, and its history the first time
something needs it, once; `newgit clone --full` fetches every history up
front. How sensitive a tracker's content is has nothing to do with this; that
is its `audience`.

A tracker carved inside the mount of another tracker in Git is that
tracker's *child*. `newgit tracker create repos --git --path
apps/t3code/.repos` defines it in `apps/t3code/.newgit/trackers/repos.toml`,
with its `mount` and `paths` relative to `t3code`, and `t3code`'s commits pin
it, so it goes wherever `t3code` goes. A child is bound only where its parent
is: dropping the parent drops it, and asking for it binds the parent too.
With the parent bound, its own `priority` decides, so `priority = -1` keeps a
large directory out of workspaces until someone asks for it. A tracker cannot
be carved around one that is already mounted.

Trackers are named by path, the way files are. A child's name is local to its
parent, so two parents can each have a `docs`. The child above is
`t3code/repos` from the top of the project and `repos` from inside
`apps/t3code`; `..` goes up, and a leading `/` starts from the top of the one
namespace: `/remote/<owner>/<project>/t3code/repos`, or
`/user/<project>/t3code/repos` for a project on no remote. Every command that
takes a tracker (`tracker use`, `drop`, `capture`, `log`, `pull`, `spawn
--use`, …) reads it from the directory it runs in, and never looks further
up, so a name means one thing wherever it is typed. `newgit tracker list`
shows the tree. A name may not contain `__` or start or end with `_`.

```toml
# .newgit/trackers/runtime-env.toml — outside Git: each user's own .env.local
audience = "user"
paths = [".env.local"]

# .newgit/trackers/staging-db.toml — one of two trackers filling a role
audience = "project-devs"
role = "db"
priority = 10
paths = [".env.db"]
resources = ["staging-tunnel"]
```

| key | type | required | default | meaning |
| --- | --- | --- | --- | --- |
| `audience` | string | yes | — | who may read it. `public`, `project-devs`, `user` (each user gets their own copy), or `user:<login>`. Only `public` ships in an `export --to` without an explicit `--include`. Where a tracker in Git ships to a remote is `export`'s to say, never its audience's. |
| `mount` | string | no | `.` | where the tracker's own root sits inside the parent that defines it (`apps/electron`). `.` is an overlay beside the parent's files. A tracker in Git may be mounted at `.newgit/trackers`, beside `access`, to govern the definitions it claims (see `maintainers`); no other mount may reach into `.git` or `.newgit`. A tracker outside Git may have a mount too; it is never pinned. |
| `follow` | string | no | `main` | the ref of the tracker's own history that `newgit pull <tracker>` (or `newgit pull`, for every one) brings in. Trackers outside Git ignore it. |
| `paths` | array of strings | no | `[]` | its claims, relative to the mount, normalized first (`./.env.local` is `.env.local`). `!` excludes (`[".", "!dist/"]`): an excluded path is owned by the longest other claim that reaches it, or by nothing. Must not be absolute, contain `..`, or reach into `.git` or `.newgit` in any case (`.GIT` too). `.` must be a tracker's only claim. May be empty for a tracker that only receives resource deposits (`into_tracker`) or only brings `resources`: such a tracker has nothing in the workspace, so `tracker drop` (and `tracker use` swapping it out of its role) skips the capture, and `tracker list` shows it after the ownership tree with what deposits into it and what it brings. |
| `git` | bool | no | `false` | `true` makes a tracker in Git: committed with Git rather than captured by newgit. The default keeps its files out of Git, so a new tracker fails closed. Written only when `true`. |
| `role` | string | no | — | the slot it fills: trackers sharing a role are alternatives (`dev-db`, `staging-db`) and may claim the same paths; an instance binds one of them. |
| `priority` | integer | no | `0` | which tracker of a role an instance binds by default (the highest), unless your own default says otherwise (`[projects.<project>.roles]` in `~/.newgit/config.toml`). Negative means only when asked for (`--use`), for a role-less tracker too. |
| `pinned` | boolean | no | `false` | whether the parent that mounts it holds it where it is on the remote: a change landing at it never rolls up into the parent, and moving the parent's pin is a change to the parent, its maintainers' to approve (rollback is a revert). For what must not move by itself: a private dependency, an environment. |
| `link` | string | no | — | where it lives when it lives in another project on the remote: `"<owner>/<project>"` for that project's root, `"<owner>/<project>/<path>"` for a tracker there. Its history, heads, repo, and policy (audience, maintainers, judged by membership there) are its home's; each root that links it pins its own commit, and a change merged from any of them reaches all of them. Only with `git = true`. Written by `newgit tracker link <name> <home> --mount <dir>`, which needs a linked project and read access to the home; `newgit merge main` publishes the link. |
| `from` | string | no | — | the tracker whose history this one started at: a *fork*. Written by `newgit tracker create <name> --from <tracker>`. Its audience is a ceiling: this tracker may be read by no one `from`'s audience does not include (the same audience, or a narrower one: `public` holds every audience, `project-devs` holds `user` and `user:<login>`). The ceiling stays if `from` is later dropped or changed. See *Forks*. |
| `requires` | array of strings | no | `[]` | trackers or roles it cannot do without: binding it binds them, and they cannot be dropped while it is bound. In a child's definition, a tracker is a path from its parent (`vendor` is a sibling, `../site` goes up). |
| `resources` | array of strings | no | `[]` | resources it brings: they bind only while it is bound. `newgit tracker use` binds and prepares them and starts their `autostart` action; `drop` stops them and releases their binding. |
| `export` | string, table, or array of those | no | — | where a tracker in Git ships through `newgit export --remote`: a URL it declares (`"github.com/acme/widget"`, or `{ url = …, branch = …, branches = …, name = … }`), the target rooted at it; `"inherit"`, wherever its parent ships; or a list of those. Left out, it never ships. `tracker create --git --path` writes `"inherit"`. A tracker outside Git may not have one. See *Export*. |
| `upstream` | string or table | no | — | the outside project a tracker in Git is a fork of, whose branch `newgit pull` merges into it: a URL (`"github.com/pingdotgg/t3code"`), or `{ url = …, branch = … }` (`branch` defaults to `main`). Its commits are read as this tracker's rooted view, as a rooted export target's are, so they are mapped into its own history (a commit already brought in through the export target is recognised). Plain `newgit pull` merges it after the export targets; a conflict is passed over and named, and `newgit pull <tracker> --upstream` leaves that merge in the workspace to resolve. Nothing is ever pushed to it. Not on root, nor on a tracker outside Git. |
| `maintainers` | string | no | its `audience` | who may merge changes to it on a remote: `owner` (the project's owner), `project-devs`, or `user:<login>`. Changing a tracker's definition is changing the tracker that owns its file in `.newgit/trackers/` — `access` unless a tracker in Git mounted beside it at `.newgit/trackers` claims the file — so governance layers: an `admin` tracker with `mount = ".newgit/trackers"` and `paths = ["web.toml"]` decides who changes `web`'s paths, audience, and maintainers. Governance only delegates downward: a claim on `<T>.toml` counts only when the claiming tracker's own definition is held by whoever holds `<T>.toml`, and no tracker may claim `access.toml` or its own definition (refused here; ignored by the remote). A child's definition is in its parent's own `.newgit/trackers/`, so the parent's maintainers govern it. |

The paths of a tracker outside Git stay out of Git: `newgit tracker track` adds them to
the store's `.gitignore`, and each workspace's Git is told to ignore them too,
so their content never lands in source history.

### Local secrets

A workspace is made from source, so a gitignored file in the project root —
`.env.local`, `.envrc`, `config/master.key` — is not in it unless a tracker
carries it, and whatever reads it fails later, far from the cause (#83).
This is what a tracker outside Git is for:

```sh
newgit tracker create local-env --audience user    # each user their own copy
newgit tracker track local-env .env.local config/master.key
newgit tracker capture local-env --from-store      # seed it from the root
newgit tracker pull local-env <instance>           # for one that exists
```

New instances get the files from then on. `spawn` names each file it left
behind, with these commands: one ignored in the project root, there, named
like a secret (`.env*`, `*.env`, `.envrc`, `*.key`, `*.pem`, `*.p12`,
`*.pfx`, `*.jks`, `*.keystore`, or `secret` or `credential` in the name),
and missing from the new workspace. `spawn --json` lists them under
`left_behind`. It is a name test and only ever a note: a wholly ignored
directory (`node_modules`, `target`) is something resources rebuild, and
other ignored files (logs, caches) are not mentioned.

### Forks

Trackers sharing a role are variants of one thing (`local-db`,
`staging-db`), and a fork is how a variant is added so the two share
history:

```
newgit tracker create staging-db --role db --from local-db
```

`staging-db` claims what `local-db` claims, at its mount, and fills its
role (`--role` names it when `local-db` has none yet, and both then fill
it). Its `main` is `local-db`'s very commit, so nothing is copied, and its
definition says `from = "local-db"`. It brings no resources and requires
nothing, since those are what make the variants differ, and its `priority`
is below `local-db`'s and negative, so new instances keep binding what they
did until someone asks for it (`--use staging-db`, `tracker use`). Its
audience defaults to `local-db`'s; the audience may be narrower,
never wider. Only a tracker outside Git can be forked yet: every instance
holds every tracker in Git, so two at one mount would collide. The upstream
must have something on its `main` (`tracker capture`, then `tracker merge`).

On `newgit serve`, a fork's repo is made on its first sync, starting at its
upstream's branches: a namespace in its upstream's store when their
audiences match, or, for a narrower one, in that audience's store, which
takes only what the upstream's `main` reaches.

The audience ceiling belongs to the fork's history, not to its `from` line,
so dropping or changing `from` doesn't lift it, and a fork is never
detached: to share something more widely, make a new tracker and capture
into it only what may be shared. This client refuses a fork that breaks the
ceiling at creation, in every command but `tracker list` and `tracker
remove` (which say what is wrong and fix it), and in any commit that changes
definitions, checked against its parents and against what this machine
recorded each fork started at. The upstream can't be removed while a fork
names it. `newgit serve` records the upstream when it makes the fork's
repo, and serves the fork with its upstream's audience whatever its
definition says; a fork whose ceiling can't be settled (its upstream not
defined, a cycle) isn't defined there. Against newgit.dev's Worker only this
client checks the ceiling.

`newgit tracker remove <name>` deletes the definition and reverses both of
those: the `.gitignore` block and each live workspace's ignore entries. It
refuses while any live instance still has the tracker bound (`newgit remove
<instance>` first) and refuses outright for `root` and the trackers in Git, whose
histories are Git's. Captured history in `.newgit/local/trackers.git` is left
in place — it becomes unreferenced, and `newgit cleanup` reclaims it once
nothing else (a checkpoint that captured it) still pins a rev.

### Encrypted trackers

A tracker outside Git syncs to the project's remote whenever there is one:
each checkpoint pushes what it captured, and `tracker merge` moves its `main`
there. One with an audience other than `public` is encrypted on this machine
before anything of it is sent; a `public` one is sent as plaintext. There is
no opt-out: content a server has to read (a page the remote serves) is
`public`. Each file is encrypted whole with [age](https://age-encryption.org)
and committed as an ordinary blob in the tracker's history; capture encrypts,
putting it in a workspace decrypts, and the workspace always holds plaintext
(written owner-only, `0600`).

- **Who it is encrypted to is computed, never read back:** the members its
  audience names, as the remote lists them now (`project-devs`: every member;
  `user`: you; `user:<login>`: that login), by the `ssh-ed25519` and `ssh-rsa`
  keys GitHub publishes at `https://github.com/<login>.keys`. Nothing else.
  Each encrypted rev records the list in its own tree at
  `.newgit/recipients`, for people to read; newgit never takes a recipient
  from it, from `main`, or from anything else the remote serves. Whether a
  rev is encrypted to the current set is read from each file's own age
  header, which names the current keys (by a public tag of each key; the
  header is not authenticated, so it identifies the keys, it does not prove
  them). A member with only `ecdsa` or security-key (`sk-*`) keys, or none,
  is left out and warned about; nobody with a key at all refuses the capture.
- **Said by fingerprint:** the first time a tracker is encrypted, whenever the
  set differs from the one this machine last used (on every command that
  captures or publishes), and on every `newgit members add`, `remove`, and
  `reencrypt`, newgit lists each login with its
  keys' `SHA256:` fingerprints (what `ssh-keygen -lf` prints), and says
  `CHANGED` with who was added and removed. Read it: the remote decides who
  is a member (below).
- **Current before anything is published:** a capture reads the member list
  from the remote (once per command), or, offline, what this machine last
  read (`.newgit/local/audience.json`, written only from the remote and
  GitHub). Before a checkpoint syncs and before `tracker merge` or a
  re-encryption publishes `main`, the list is read again, and every commit
  the remote does not have yet is checked against it, not only the last
  one. Those encrypted to anyone else are made again, encrypted to the
  members as they are now, on the last commit the remote has; the stale ones
  stay on this machine and are never sent. So a member removed on another
  machine never gets anything captured after their removal, nor anything
  captured before it that this machine had not sent yet (a capture while
  offline included). What the remote already held while they were a member,
  they keep. What this machine counts as on the remote is kept per remote
  URL and project, and forgotten by `newgit remote add` and `remote delete`,
  so a project linked again (elsewhere, or deleted and made again under the
  same name) gets every stale commit made again too. newgit never makes a
  merge commit in a tracker outside Git; an unsent one (made by hand in the
  store) is refused rather than sent.
- **`main` is never forced over.** Publishing `main` fetches the remote's
  first and refuses when it has changes the rev does not contain (merged
  elsewhere since this machine last saw it). `newgit tracker pull <tracker>
  --keep-mine` in the instance takes yours on top of theirs: it captures the
  instance's files, pulls `main`, puts those files back over it, and
  captures that, so the next `tracker merge` publishes it with theirs
  underneath. There is no content merge: "yours" is your whole version of
  the tracker's files. Every file you have REPLACES theirs, a file you
  deleted since the rev you started from (the newest rev your capture and
  theirs share) is deleted again even if they changed it, and files only
  they added stay. When the two share no rev, newgit cannot tell a file you
  deleted from one they added, so a file you deleted comes back from theirs;
  the command says so. If a step fails after the pull, the error names the
  rev that holds your version. A plain `newgit tracker pull
  <tracker>` takes theirs instead, replacing the instance's files of the
  tracker (yours stay at the rev the refusal names). `tracker pull`, and a
  spawn in a fresh `newgit clone`, fetch the remote's `main` first. A `main` that
  only re-encrypts the one this rev contains (what `members add` and `remove`
  publish) counts as contained. The push is leased, so a merge landing in
  between is not overwritten either.
- **Decrypting** uses the keys in `$NEWGIT_IDENTITY` (`:`-separated paths of
  SSH private keys or age identity files), then `~/.ssh/id_ed25519` and
  `~/.ssh/id_rsa`. A passphrase is asked once, on a terminal; without one a
  protected key is skipped. For agents, add a key without a passphrase to
  your GitHub account and point `$NEWGIT_IDENTITY` at it, so no agent meets
  a prompt. Instances on your machine decrypt with your key; identities for
  sandboxes and cloud agents are
  [#430](https://github.com/Spheroman/newgit/issues/430). This machine
  keeps the plaintext of what it encrypted or decrypted under
  `.newgit/local/tracker-plain/` (owner-only, never pushed), so it rarely
  needs a key; `newgit remove` drops what only the removed instance held.
- **Membership changes re-encrypt `main`:** `newgit members add` and
  `members remove` fetch each shared encrypted tracker's `main`, encrypt it
  to the members as they are now, and publish it. If any tracker could not
  be, the command fails and names which were and were not re-encrypted;
  `newgit members reencrypt` retries. Removing someone says loudly that they
  can still read every rev they could read before: rotate those secrets.
- **Keys come from GitHub**, or from `$NEWGIT_KEYS_URL` instead: an
  `https://` base or a `file://` directory of `<login>.keys`, never
  `http://`. A resource cannot export it, or any other `NEWGIT_` name.
- **A tracker that was plaintext** is encrypted on its next capture, as a new
  history with no parent, so pushing it carries none of the plaintext revs.
  Its first commit names the plaintext rev it replaces, and merging it may
  replace a plaintext `main` that rev contains: the one history replacement
  there is. Every send (checkpoint sync, `tracker merge`, a per-user `main`)
  checks every file the commits the remote does not have yet would carry
  and refuses anything that is not age ciphertext.
- **A definition that stops encrypting is not taken on its word, on a
  machine that has held the content.** Definitions
  (`.newgit/trackers/*.toml`) arrive through `access`, `newgit merge main`,
  and `pull`. This machine remembers every workspace path at which it has
  held encrypted content, captured encrypted here or decrypted into a
  workspace here (`.newgit/local/sealed-paths.json`; a file there that does
  not parse stops every capture and send that consults it, rather than
  being read as empty). The guard is keyed by path, not by tracker:
  whatever tracker claims such a path now, under
  whatever name (a definition renamed, deleted and replaced, or a narrower
  one claiming one of its files), a capture or send that would store its
  content unencrypted is refused as an error. That is a `public` tracker
  outside Git, or a commit pushed through Git (a definition turned `git =
  true`; the path stays ignored in existing workspaces, but a commit with
  it is refused at the push gate all the same). The refusal names the
  paths and prints the command that releases them on this machine:
  `newgit tracker allow-plaintext <path>...` (a directory releases every
  held file under it, and the command lists what it released). A path
  captured encrypted again is held back again. The guard knows paths, not
  content: the same content copied or moved to another path is not held
  back. Paths are compared ignoring case, so a
  claim spelled differently on a case-insensitive filesystem (macOS) is
  the same path. `newgit checkpoint` keeps the checkpoint on
  this machine and exits non-zero when its sync is refused for this or any
  other security reason (plaintext, a stale set of recipients, a merge
  commit); a remote it cannot reach is a warning, as before.
- **`user` is you:** a per-user tracker is encrypted to the login `newgit
  login` saved, and a remote that answers with another login is refused.

**What this guarantees, and what it does not:**

- The remote, and anyone who controls its deployment (on newgit.dev:
  Cloudflare, the account, its operators), cannot read what was encrypted
  before it acts. This holds against a remote that only stores and serves.
- A remote that acts can read what is captured afterwards. It decides
  membership, so it can add a login, whose GitHub keys then become
  recipients of the next capture or re-encryption; the only signal is the
  fingerprints newgit prints (`CHANGED`, `+ <login>`), so read them. On a
  machine encrypting a tracker for the first time there is no earlier set
  to compare with, and the listing is all there is.
- The remote also serves tracker definitions (through `access`), and a
  definition decides whether a path is encrypted at all. The guard above
  covers machines that have held the encrypted content, by path: a fresh
  clone that spawns with the encrypted `main` has (its spawn decrypts it),
  and is refused like any other. A machine that has never held the content
  has nothing to compare against, and captures what it has as the
  definition says. The guard is a confirmation step, not a boundary:
  anything that can run commands in the workspace, an agent included, can
  run `newgit tracker allow-plaintext` itself. A definition that names
  another audience (`user:<login>`) is not held back: it is a change of
  recipients, printed as one.
- GitHub accounts are the key authority: whoever controls `<login>`'s GitHub
  account decides which keys read that login's trackers.
- There is no integrity. Recipients' keys are public, so the remote can
  replace a file with content of its choosing that decrypts cleanly (a
  `.env` pointing at its own server), or serve an old rev. Signed tracker
  commits are [#431](https://github.com/Spheroman/newgit/issues/431).
- File names, sizes (roughly), link targets, commit messages, authors, and
  dates are visible to the remote. Only file contents are encrypted.
- Revs pushed before a tracker was encrypted stay on the remote in plaintext
  until its repo is deleted: rotate what they held.
- A teammate on a newgit older than this release sees ciphertext in their
  workspace, and a capture of theirs would push plaintext. Everyone sharing
  an encrypted tracker has to upgrade.
- Trackers in Git and `public` trackers are not encrypted. The first time
  a `public` tracker's history reaches the remote, newgit says so once.
- No key, no network: when a tracker cannot be encrypted (nobody in its
  audience has a key, or the remote is out of reach and this machine never
  read its audience), `checkpoint` and `undo` still work. It is captured
  unencrypted on this machine, the checkpoint's sync leaves it out with a
  warning saying why, and the first checkpoint that can encrypt it does so
  before sending it. What it committed is held as if it had been encrypted
  (as is anything a non-`public` tracker commits with no remote, a
  resource's deposit included), so turning the tracker `public` or
  committing the files with Git waits for `newgit tracker allow-plaintext`:
  private content is never made public without it. A deposit-only
  tracker's files are held under it, as `.newgit/deposits/<tracker>/<file>`
  (released with `newgit tracker allow-plaintext .newgit/deposits/<tracker>`),
  never as workspace paths. Someone spawning that
  checkpoint is told the author's checkpoint did not sync the tracker. A per-user
  tracker's `tracker merge` works offline too; a shared tracker's `tracker
  merge` and `tracker pull` need the remote. A remote that says you are
  someone other than your saved login is not waited out: the capture stays
  here, and the sync is refused.
- Every push of a non-`public` tracker's content is checked right before
  it goes, whatever led to it: unless every file the commits it would send
  introduce (everything the remote is not known to have) is an age file
  whose header names exactly the audience's keys, and every recipients
  record is exactly theirs, the whole push is refused and nothing is sent.
- No tracker may hold a file at `.newgit/recipients`, where an encrypted
  rev records its recipients, encrypted or not.

---

## Resource — `.newgit/resources/<name>.toml`

A lifecycle unit that re-establishes per-branch state that cannot travel as
file content. Start from `newgit resource add <name> --template <template>`
(`newgit resource templates` lists them; `newgit resource templates --show
<name>` prints one in full, including any companion resource or tracker it
creates alongside it, without instantiating anything).

`newgit resource check` first reads every definition for what it names
that is not there, and fails each one with its field and the fix, as in
``FAIL  db: [checkpoint] into_tracker — names `db-snapshots`, which is not
a tracker: create it with `newgit tracker create db-snapshots` ``:

- a template's placeholder still in a value, in any field: `EDIT ME: …`,
  `EDIT_ME_PROJECT`, `EDIT_ME_CLI`. `newgit resource add` lists the lines
  that hold one;
- `[checkpoint] into_tracker` naming no tracker, and a tracker's
  `resources` naming no resource;
- `{{ports.<name>}}` naming no port of this resource; `{{exports.<name>}}`
  naming nothing any resource exports, or, where it has no value (an action,
  `key_command`, `[ready]`; another resource's export in a hook), one that
  should be read as `$<name>` from the environment;
- `{{scripts}}/<path>` with no such file in the project root's
  `.newgit/scripts/`;
- `{{state_ref}}` or `{{snapshot.path}}` where they have no value, and a
  misspelled `{{branch.*}}`, `{{bound.*}}` or `{{snapshot.*}}` (see
  *Template variables*), all of which would run as the literal text;
- what the graph refuses: a `depends_on` naming neither a resource nor a
  tracker, a cycle, an environment variable claimed twice.

`newgit spawn` and `newgit status` name each of these, except the graph's,
which `spawn` refuses outright, as a problem of every instance that binds
the resource or tracker it is in, so the instance is not ready until it is
fixed. Already refused when a definition loads, so not repeated here: a
`[restore] action` naming no action, more than one `autostart`, a `hash`
checkpoint with no `[identity]`.

Then it looks for every program a definition's commands
start — each action, `[identity] key_command`, `[checkpoint]`, `[restore]`,
`[cleanup]`, and `[ready]` command — with no instance and nothing run
(#87). A `[restore]` calling `psql` on a machine with no Postgres client
otherwise fails only during the undo you are relying on. A command still
holding a placeholder is not looked into: the placeholder is its `FAIL`.

It reads each command as shell. `sh -n` (the shell that will run it, told
not to execute) must accept it, or that command is one `FAIL`. Then every
program the shell would run is looked up: in `if`/`elif`/`else`, loops,
`case` arms, `{ }`, subshells, pipelines, function bodies, `$(...)`, and
behind `exec`, `command`, `env`, `nohup`, `nice`, `timeout`, `xargs`,
`sh -c`, and `eval`. Case patterns, arithmetic, builtins (bash's too),
functions the command defines, assignments, redirections, and here-document
bodies are not programs and are not looked up. A bare name is looked for on
`PATH`. A path with a `/` is looked for from where the command runs: its
`workdir` (the project root stands in for the workspace; `key_command`
always runs at the root), then wherever a `cd` or `pushd` in it moved, and
it must be executable (`sh script.sh` and `. script.sh` need only the file).

Each program is one line:

- `ok` — found, and where.
- `FAIL` — it will not run: not on `PATH`, no such file, not executable, a
  directory, or the command does not parse. Exits 1.
- `skip` — not checked, and why, because only a running instance can know:
  a template or variable names it (`{{scripts}}/seed.sh`, `$TOOL`), a glob,
  a relative path after a `cd` newgit cannot follow (`cd "$DIR"`, a `cd`
  inside an `if`, a directory a step before it creates), a path Git ignores
  that is not there yet (`./node_modules/.bin/vite`; the install makes it),
  or a program the command checks for itself (`command -v X`, `type X`,
  `which X`, `[ -x ./bin/x ]`) and so has its own answer for. A skip is not
  a failure and does not change the exit code.

`--json` prints `{"definitions": [{"name", "field", "reason"}],
"programs": [{"resource", "hook", "program", "status", "found",
"reason"}]}`. Every entry in `definitions` is a failure; `name` (the
resource or tracker) and `field` are null for a problem with the graph as a
whole. In `programs`, `status` is `ok`, `fail`, or `skip`; `found` is the
path when `ok`; `reason` says why for the other two; `program` is null when
the finding is about the whole command.

`newgit resource remove <name>` deletes the definition. It refuses if another
resource still names it in `depends_on` — always, `--force` included, since
that would leave the graph pointing at nothing — and refuses if a live
instance still has it bound unless `--force` is given, in which case it drops
the binding from that instance's record and releases its ports (there is no
other ledger: a port is free the moment nothing claims it).

### Editing a definition under a live instance

Definitions are read from the project root's `.newgit/resources/`, not from
a workspace's copy: an edit made in a workspace takes effect once it
reaches the project root.

A live instance does not pick up an edit by itself. `newgit status` (and
`status --json`, under `problems`) names, one line per resource, each way a
binding differs from its definition and the commands that apply it (#85):

| what changed | `status` says | apply it with |
| --- | --- | --- |
| a port added, removed or renamed; an export added, removed, or resolving to a different value; a `[[render]]` added, removed or changed; `prepare`'s command or `workdir` | `` `web` was bound from an older …/web.toml: `` and each difference | `newgit resource rebind web <instance>`, with `newgit stop` before it and `newgit start` after when its process runs (a rebind refuses a running process) |
| the command of the running long-running action, or the action itself | `` `web.start` is running a command …/web.toml no longer gives `` | `newgit stop <instance> && newgit start <instance>` |
| a resource defined since the instance bound its resources | `` `web` is defined in … but not bound here `` | `newgit resource rebind web <instance>` |
| the definition file deleted by hand | `` `web` is bound here, but …/web.toml is gone ``, with its pid and ports | `newgit stop <instance>` if it runs (`stop` and `remove` stop it), then `newgit resource rebind web <instance>`, which releases the binding; its `[cleanup]` went with the file and cannot run, so use `newgit resource remove` to delete a definition instead |

An export or render is compared by resolving it again, so one that moved
because a dependency's export did is named too. Nothing is flagged for what
newgit reads each time it needs it: `[ready]`, `depends_on`, `[identity]
paths` and `key_command`, `ownership`, `reads`, `disposable`, and the
`[checkpoint]`, `[restore]` and `[cleanup]` hooks. A changed `[identity]
produces` shows as its tree missing. Not named: a process started with an
environment that has since changed (another resource's export, a port's
`env` name).

### Top level

| key | type | required | default | meaning |
| --- | --- | --- | --- | --- |
| `ownership` | string | yes | — | `branch`, `workspace`, `project`, `user`, or `external`. See *Ownership*. |
| `depends_on` | array of strings | no | `[]` | resource or tracker names whose *lifecycle* this one depends on. Orders `prepare` at spawn and cleanup hooks in reverse. A name that is neither is an error the graph reports. Needing another resource's *value* is not this — see *Data edges*. |
| `workdir` | string | no | workspace root | where every command this resource runs is spawned, relative to the workspace root (no `..`), except `[identity] key_command`, which always runs at the workspace root. Overridable per action — see `[actions.<name>]`. |
| `reads` | array of strings | no | unset | files and directories this resource's running process reads, workspace-relative (a directory covers everything in it). When `tracker use` or `drop` changes the bytes of a rendered file it covers, the process is restarted. See *Rendered files under a running process*. |
| `disposable` | array of strings | no | `[]` | ignored output this resource's tools refill on their own (`target`, `.next/cache`), which `newgit stop --evict` drops with the workspace instead of refusing. Nothing restores it. Same path rules as `[identity] produces`. See *Disposable build output*. |

`workdir` is applied as the spawned process's working directory, never as a
`cd` prefix on the command string — so it cannot silently change what `&&`
binds, and a command that fails to `cd` can no longer look like it ran.
It governs one thing: where a *command* runs. It does **not** touch content
paths — `[identity].paths`, `[checkpoint].paths`, and `[[render]].path` are
always resolved against the workspace root, `workdir` or no. Mixing two
roots in one file, where some keys mean "relative to workdir" and others
mean "relative to the workspace," is exactly the confusion this is trying to
avoid — content paths keep the one meaning they have always had.

`[checkpoint]`, `[restore]`, and `[cleanup]` are not actions and have no
override of their own; their commands always run in the resource-level
`workdir`. "Not an action" is a statement about `workdir` and about being
invocable by name — it is not a statement about the environment. They receive
the full command environment, same as an action; see *Command environment*.

A `workdir` that does not exist when the command runs fails naming the
resource, the action, and the resolved path, rather than a bare shell error.
This is checked right before each command runs, not when the resource is
bound — a `workdir` may legitimately be created by an earlier action (a
`prepare` that clones a submodule into it, say), so it would be wrong to
require it to exist up front.

### Disposable build output

Build output a tool fills lazily — Rust's `target/`, Next.js's
`.next/cache` — is often the largest thing in a workspace, and no
checkpoint holds it: it is ignored, and no tracker owns it.

A build cache needs no declaration: an ignored directory holding a
`CACHEDIR.TAG` (Cargo writes one into `target/`), at most three levels
down (`target`, `crates/foo/target`), goes with `stop --evict` and
`remove` on its own. The tag is the owner's own word that the directory
can be rebuilt, so a folder you tag yourself goes the same way, and the
output says the tag is why. When no other workspace of the project has
that path, it is moved into `.newgit/caches/` instead of deleted, so the
project's last copy survives; where the store already has one, it keeps
that one and this copy is dropped, saying why. A tagged directory is a
cache only if it holds no work: no tracked file, and no untracked file Git
does not ignore, whatever the rules say of its tag. newgit never deletes
a last copy: a workspace `cleanup` deletes, or a spawn that failed, has
its caches put away first. A cache is a
cache even where a resource also declares it `disposable`. `spawn` and
`start` fill a missing cache
before anything runs in the workspace: the copy in `.newgit/caches/` is
moved in, so the store never keeps a copy a workspace has; otherwise the
freshest copy in another workspace is cloned copy-on-write, and where the
filesystem cannot clone, nothing is copied. A path a tracker other than
`root` owns is that tracker's content, never a cache. A venv
(`pyvenv.cfg`) is never cloned, since its scripts name its own path, and
a tagged directory with a `.git` near its top holds work, so it is not a
cache. `cleanup --purge-archived` empties the store, and so does plain
`cleanup` once no instance is left.

Other ignored output makes `newgit stop --evict` refuse. Build output
with no tag that its tool refills is declared:

```toml
# .newgit/resources/build-output.toml
ownership = "workspace"
disposable = ["dist", ".next/cache"]
```

That is the whole resource: no actions, no `[identity]`, no hooks. An
eviction drops the ignored files under those paths with the workspace and
names them (`disposed` in `stop --evict --json`, and `status` while the
instance is evicted); the `start` after it leaves them for the build to
refill. `newgit remove` lists them as dropped, not lost. Nothing else reads it: `undo`, `tracker use`/`drop`, and `spawn`
never touch the tree. It covers only *ignored* files (anything else is in
the checkpoint anyway), and a file under it that a tracker outside Git owns
is kept. It applies to every instance as soon as it is written, except one
that dropped a tracker bringing it (`resources = ["build-output"]` in that
tracker).

Do not use `[identity] produces` for this: an install-shaped resource
empties a live `target/` from its `prepare` on an `undo` across its
identity, or fills the install store with gigabytes of build output.

### `[identity]`

| key | type | required | default | meaning |
| --- | --- | --- | --- | --- |
| `paths` | array of strings | yes if the section is present | — | the files whose content *is* this resource's identity (a lockfile, a manifest). Path-dependent state is recomputed from its identity, not copied. Workspace-relative, no `..`, and may not reach into `.git` or `.newgit`. |
| `produces` | array of strings | no | `[]` | the tree those inputs build — `node_modules` for an install. Same path rules as `paths`. |
| `key_command` | string | no | — | a command whose stdout is mixed into the identity key, for what `paths` cannot see. Rendered like an action `command` (see *Template variables*). |

Paths in both lists are workspace-relative with **no `.` or `..` components**
— one spelling per path, because every check here reads the first one.
`./.git` would otherwise lead with `.` and slip past the `.git` guard.

This is the single declaration of what the resource is derived from, and the
other two keys read it rather than repeating it:

- `[checkpoint] mode = "hash"` records the content hash of these paths. It has
  no `paths` of its own — two places stating the same fact is how they come to
  disagree.
- `[restore] mode = "recompute"` compares that hash against the workspace as it
  was before the undo, and **skips the rebuild when they match**. Same inputs,
  same tree; re-running would be an expensive no-op.

`paths` says what the resource is derived *from*. `produces` says what that
derivation yields, which is what lets the same tree be filled from a store
keyed on the inputs instead of rebuilt once per instance:

```toml
[identity]
paths       = ["package-lock.json", "package.json"]
produces    = ["node_modules"]
key_command = "node -v && uname -sm"

[actions.prepare]
command = "npm ci"
```

Paths are literal, here as everywhere in a definition — there is no globbing,
and a directory means everything under it. A monorepo that installs into
several places names each one.

Declaring `produces` is what puts a resource in the **install store**: at
spawn, an instance whose key already has a tree gets a copy-on-write clone of
it and the producing action does not run at all. See *Installs: use a
content-addressed store*.

`key_command` exists because the content hash of a lockfile describes what was
*asked for*, not what gets *built*. Install scripts bake in the platform and
the toolchain version, so two trees from one lockfile are not interchangeable
across an architecture or a Node bump. newgit does not guess at that list:
what a tree depends on beyond its lockfile is ecosystem knowledge the
definition has and newgit does not.

These are refused when you declare `produces`, all the same shape — a
declaration that could never key or fill an entry:

- **`produces` or `key_command` without `paths`.** A key over no content is
  the same key everywhere, so every instance would be handed an unrelated tree.
- **A `produces` that contains one of the `paths`**, or one that contains
  another. The first makes the key a function of the tree it keys; the second
  stores the same bytes twice.
- **Anything but a runnable `prepare` building it.** A spawn runs `prepare`
  and nothing else, so `prepare` is the only command an entry can stand in
  for: a `[restore] action` naming something else, a missing or command-less
  `prepare`, or a `long_running` one are all refused rather than left to
  silently never fill.
- **A `prepare` that declares `captures`.** Filling means the command does not
  run, so anything else it publishes would go missing with no warning
  anywhere. The tree has to be its whole output.

Installs are the usual reason for this section — see *Installs: use a
content-addressed store*.

### `[ports.<name>]`

One entry per port the resource needs. `<name>` is yours (`app`, `db`).

| key | type | required | default | meaning |
| --- | --- | --- | --- | --- |
| `start` | integer | yes | — | where allocation starts, and the port the first instance gets. The allocated port is the first of `start`, `start + 100`, `start + 200`, … that is neither promised to another instance nor claimed on 127.0.0.1, 0.0.0.0, ::1, or :: right now (checked with `SO_REUSEADDR` off, so a wildcard bind — e.g. a Docker-published container port — can't hide behind a loopback-only check; see #93). A family the OS doesn't support at all is skipped, not counted as free. This does not see a UDP-only listener on the same port number, and is a point-in-time check like any bind probe: nothing stops another process from claiming the port in the gap before it's actually used. |
| `env` | string | no | none | environment variable the port is published as to every command newgit runs — `newgit run`, actions, `key_command`, and the `[checkpoint]`, `[restore]` and `[cleanup]` hooks (e.g. `PORT`). |

A port is allocated when the resource binds, usually at `spawn` (at
`tracker use` for a resource a tracker brings), and recorded in the binding
record. It stays the same through `stop`, `start`, `tracker drop` and `use`,
and through `newgit resource rebind`, which allocates only a port declared
since. Removing the instance frees it. A port added to the definition after
an instance bound the resource is claimed by nothing for that instance until
a rebind: `newgit status` names it as a problem, with the rebind to run
(#85). Changing a port's `start` moves nothing: it only says where an
allocation begins.
Use it in templates as `{{ports.<name>}}`.

**Instances are 100 apart.** With `start = 3000`, the first instance gets
3000, the next 3100, then 3200, and a resource whose ports start at
consecutive numbers (Supabase's 54320–54327) keeps them together in each
instance: 54420–54427 for the second. Not 3000, 3001, 3002, because of what
happens next to a claim. A claim is a line in a binding record: nothing holds
the port until the instance's own server binds it, and only newgit respects
a claim. Many dev tools pick an extra port of their own by scanning up from
a default (`remix dev` takes the first free one in 3001–3100), and with
claims packed one apart, the first instance's tool takes the port claimed
for the second before the second's server is up. A hundred apart, the
ninety-nine ports above each claim belong to no other instance.

That narrows the problem; only declaring the port removes it. **A tool that
picks a port by itself must have every such port declared in `[ports]` and
passed to it explicitly** — a flag (`--port {{ports.hmr}}`), its env
variable, or a `[[render]]` of its config file. The scan still starts at
the bottom of its range, where the first instance's claim may sit unbound.
`newgit ports --check` lists, as `warn`, every port an instance's process
listens on that nothing claims: those are the ones to declare.

When a claimed port is held by a process that is not the instance's own,
`newgit status`, and the end of `spawn`, `start` and `rebind`, say whose it
is: its pid, command, working directory, and the instance that directory
belongs to. `newgit start` moves a held port of a resource that is not
running to a free one.

Unlike `[exports]`, order here does matter: `[ports]` is also a map, not a
sequence, but two ports whose ranges can reach each other (the normal case
for a tool with consecutive defaults) get different assignments depending on
which is allocated first. Ports within one resource are allocated in name
order, not declaration order — the same order `newgit resource list` and
spawn output already display them in, so what you see is what was used to
allocate. Do not rely on declaration order in the file; it is not read.

#### `newgit ports` / `newgit ports --check`

Bare `newgit ports` lists every instance's claimed ports straight off its
binding record — no probing, nothing to go stale, just the ledger newgit
already keeps.

`newgit ports --check` judges each of those claims by the process actually
listening on the port (`lsof -nP -iTCP -sTCP:LISTEN`), never by the claim
alone:

```
$ newgit ports --check
FAIL  3000 — `beta` app.app: held by pid 4242 (`node remix dev`) in /ws/alpha, a process of instance `alpha`
warn  3001: no instance claims it, and pid 4242 (`node remix dev`) in /ws/alpha, a process of instance `alpha` listens on it. …
ok    3100 — `alpha` app.app: held by its own process (pid 4242)
ok    3200 — `gamma` app.app: nothing listens on it

1 of 3 claimed port(s) failed.
```

A process belongs to an instance when it descends from a process newgit
supervises for it, works inside its workspace, or names its workspace in its
command line. An instance's name appearing in a command line is not enough.

| verdict | when |
| --- | --- |
| `ok` | every listener is the claiming instance's own process, or nothing listens and its resource's process is not running |
| `FAIL` | another instance's process holds it; or something no instance owns holds the port of a resource whose process newgit supervises; or that process is running and nothing listens yet |
| `?` | something no instance owns holds the port of a resource that runs no process newgit supervises. Docker Desktop fronts a container's published port with its own proxy, which nothing ties to an instance, so newgit cannot tell its own stack from a stranger. Not a failure |
| `warn` | no instance claims the port, but an instance's process listens on it: a tool that picked a port by itself (see *Instances are 100 apart* above). Not a failure, since a tool's internal worker on an OS-chosen port cannot be declared |

Every other listener on the machine (AirPlay on 5000, adb on 5037, an
editor's server) is not judged; it only matters once it sits on a claimed
port. It exits 1 on any `FAIL`. `--json` prints one document, `{"ok":
bool, "ports": [{port, verdict, instance, resource, name, holders: [{pid,
command, cwd, instance}], reason}]}`, with the same exit code; bare `ports
--json` prints `{"ports": [{instance, resource, name, port, parked}]}`.

If `lsof` is missing, or exits with anything other than its own "nothing
found" code, `--check` says it could not check and exits 1, rather than
reporting a clean pass.

### `[actions.<name>]`

| key | type | required | default | meaning |
| --- | --- | --- | --- | --- |
| `command` | string | yes, unless `signal` is set | — | shell command, run in the workspace (or `workdir`, below). |
| `workdir` | string | no | the resource's `workdir` | replaces — does not nest under — the resource-level `workdir` for this action only. Workspace-relative, no `..`. |
| `long_running` | bool | no | `false` | supervise it: `newgit action` returns once started, output goes to a log, and the process group is tracked. Requires `command`. |
| `autostart` | bool | no | `false` | start it at `newgit spawn`, once every `prepare` has run. Requires `long_running`; at most one action per resource. See below. |
| `signal` | string | no | `term` for a `stop` action | a signal name (`term`, `int`, `SIGKILL`; any case, `SIG` optional), checked when the stop runs. Makes an action signal-only. An action with `signal` and no `command` stops this resource's supervised process. The default applies to the literal name `stop` — see below, where that name is the one thing newgit reads. |
| `captures` | array of strings | no | `[]` | names to read out of the command's stdout and publish as this resource's exports. See *Captures*. |

**Actions are not lifecycle hooks.** Only `prepare` runs on its own — at
`spawn`, and again for a `recompute` restore — plus the one action a
resource marks `autostart`. Every other action is something you invoke:
`newgit action <resource>.<action> [instance]`. Add `--dry-run` to print the
rendered command and its directory without running it, or `--quiet` to keep
a one-shot command's output in its log only: it then says the exit code,
and on failure the command that ran and the log's last twenty lines.
`--quiet` moves output, not input: the command still reads what was piped
to `newgit action`, as it would without it. Hooks newgit runs on its own (a
spawn's `prepare`, a restore) get no input, since nobody is there to answer.

**A `long_running` action's stdin stays open.** It is a pipe that never
delivers data or end-of-file for as long as the process runs, as under a
process manager, so a watcher that exits when its stdin closes (`esbuild
--watch`, which says it "stopped automatically because stdin was closed")
keeps watching. The small `sh` newgit leaves waiting on the process holds
the pipe; once it is gone, what is left of the group reads end-of-file.
Nothing typed reaches it: `newgit action` returns once it has started.

**A failed hook keeps its evidence.** A spawn's `prepare` runs quietly and
its `FAILED` line shows the command that ran, every line of it, and the
log's last lines. Every run writes a log of its own, named in its own
report, so a retry never overwrites the log of the run before it: in the
project root's `.newgit/logs/<instance>/`, named
`<resource>.<action>-<UTC time>.log`
(`db.prepare-20261118T214413-005254000Z.log`; `<resource>.checkpoint-…`
and `.restore-…` for those hooks). `spawn` prints that directory, and
`status` names the log of the run behind a resource that failed, died, or
is not up. And
nothing newgit runs afterwards removes what the failed command left in the
workspace: `[cleanup]` runs only at `newgit remove`, and `start` and the
retry run nothing but what the definition says. A tool that cleans up after
itself on failure is another matter: `supabase start` stops every container
it started when one is unhealthy, so its log ends in empty `container
logs:` sections (#89). newgit cannot stop a command from tearing itself
down. Run its steps by hand in the instance's environment instead, `newgit
run <instance> -- sh`, with whatever flag the tool has for leaving things
up (`supabase start --ignore-health-check`, then `docker logs
<container>`).

**`autostart` starts a process at spawn.** Once every resource is bound and
prepared, `newgit spawn` starts each `autostart` action, dependencies
first, exactly as `newgit action` would. One that is not ready, is blocked,
or depends on a resource whose start failed is not started, and the spawn
says so and exits 1, as it does for a failed `prepare`; `spawn --json`
lists each attempt under `started`. A dependent starts once its
dependencies are up, not merely once their processes exist (#54): each
dependency has its `[ready] timeout_seconds` (five by default) to come up
(see `[ready]`), and one whose `autostart` action is not running is down.
A dependent whose dependency is down or still not up after that is not
started, and says which; it stays owed, so the next `newgit start` starts
it. `newgit action <resource>.<action>` of a long-running action by hand
refuses on the same terms, naming the dependency to start first.
After starting them, `spawn` waits for what is running to come up, for as
long as the longest `timeout_seconds` among the bound resources (five
seconds when none says). A process with no `[ready]` still not answering
after that is `starting`, not a failure: nobody said how long it takes, so
`spawn` exits 0, says so, and `spawn --json` lists it under `starting`;
`newgit status` shows `starting` until it is up. One whose `[ready]` still
fails is not up, and `spawn` exits 1 (see `[ready]`). Either way the line
names the log of the process's run, and `spawn` prints where the
instance's logs are (`logs:`, and `logs` in `spawn --json`).
`spawn --from-checkpoint` starts them after its restore, and `newgit
tracker use` starts those of the resources the tracker brings, which `drop`
stopped. Nothing else autostarts: `newgit start` brings back what `newgit
stop` stopped, any `autostart` action that died on its own, and any that
never started though its resource is ready (a spawn withheld it behind a
dependency that was not up; `status` shows it as `not started`, and the
instance as not ready). One that
died (it exited, crashed, or was killed, without newgit stopping it) shows
in `newgit status` as `exited(1)`, `killed(SIGKILL)` or `crashed`, not
`stopped`, and makes the instance not ready; its log ends with how it
ended (`[newgit] exited 1`).

**`stop` is the one name newgit reads for signals.** Names are otherwise
inert — `start` is pure convention, made real by `long_running` and not by
the name, and `suspend` / `resume` are covered below — but when newgit needs
to stop this resource's supervised process on its own (during `remove`,
`undo`, `newgit stop`, and `resource remove --force`) it signals, and it
looks up `[actions.stop] signal` to decide which signal to send, defaulting
to `term`. Precisely:

- An action named `stop` **with no `command`** is the signal-only case the
  `signal` default is written for. Its `signal` is what newgit sends, both
  when you invoke it and when newgit stops the resource itself.
- An action named `stop` **with a `command`** is an ordinary action. It is
  accepted, and invoking it runs the command like any other. But newgit's
  own stops always signal — they never run an action's command — so such an
  action is never reached that way, and the resource gets a bare `term`
  because no `signal` was set. If your teardown is a command rather than a
  signal (`docker compose stop`), it belongs in `[cleanup]`, which newgit
  does run, or under any other name you invoke yourself.
- Any other name is inert unless you invoke it. An action named `halt` with
  `signal = "term"` is a perfectly good signal-only action; it just is not
  what newgit looks up when it stops things by itself.

**`suspend` and `resume` are read by `newgit stop` and `newgit start`.**
`newgit stop [instance]` takes an instance's resources down without removing
anything, dependents first: it signals each supervised process (as above),
then runs `suspend`. `newgit start [instance]` brings back exactly what the
last stop took down, dependencies first: it runs `resume`, then starts the
long-running action again, along with any `autostart` action that died on
its own. A resource that was not running at the stop stays down, and one whose dependency did not come back is not started against it.
The workspace, trackers, port claims and installs are left alone, so the
instance comes back on the same ports with its rendered config still valid.

`newgit stop --evict` also frees the workspace's disk: it checkpoints the
instance and deletes the workspace, leaving its marker, and `newgit start`
brings it back from that checkpoint at the same path before starting
anything. File modes, empty directories, the local Git config, hooks,
notes, and other remotes' refs come back too. A `recompute` resource's
`[identity] produces` comes back from the install store; any other ignored
file that no tracker outside Git owns does not, so the eviction refuses and
lists it (a wholly ignored directory as one entry, with its file count)
unless `--discard-ignored` is given. It also refuses an initialized
submodule, a linked worktree, and a process with its working directory in
the workspace, the shell it was run from included: run it from outside.

A build cache and declared `disposable` output go without refusing (see
*Disposable build output*); `--discard-ignored` is the manual override
for anything else (#447).

A restore that fails or is cut short never deletes what is at the path:
it moves it aside, whole, to `.<name>.restore-failed` or
`.<name>.interrupted-restore` beside the workspace, says so the moment it
does, and `start`, `status`, `stop --evict`, and `cleanup` name each such
saved copy until `newgit cleanup --discard-saved <path>` deletes it. newgit
never deletes one on its own. A read-only directory in the workspace is
made writable to delete it.

Not kept, and named before anything is deleted: reflogs other than the
stash's, intent-to-add entries, assume-unchanged or skip-worktree flags
set by hand (the files' content is kept), setuid, setgid, and sticky bits,
and a value set by hand on a config key newgit sets itself
(`remote.origin.url`, `credential.*`, its export remotes). An untracked file's blob stays in
the store with the checkpoint, so evicting does not free that disk until a
restore brought the checkpoint back, a later eviction supersedes it, and
`newgit cleanup` collects it (#446); the store's own `git gc` then frees
the objects.

`suspend` / `resume` are for a resource that keeps running without a
process newgit supervises: a `prepare` that starts a Supabase stack, a
Compose project, a container, or a cloud machine that bills while it idles.
Each must have a `command`, cannot be `long_running`, and neither is
accepted without the other. `suspend` runs only for a resource that is
`ready` and whose ownership lets per-instance teardown touch it (see
*Ownership*), so stopping one instance never suspends something other
instances share. A failed `suspend` is reported and not recorded, and the
next `stop` tries again; a failed `resume` stays recorded, and the next
`start` tries again. Unlike `[cleanup]`, `suspend` must not destroy
anything: `resume` has to find the resource where `suspend` left it. Like
any action, either may declare `captures`, and a `resume` that hands out a
new URL publishes it that way.

`newgit tracker drop` (and a `tracker use` that switches a role) runs the
same pair for the resources the dropped tracker brought: it *parks* each,
stopping its process and running `suspend`, keeps its ports claimed, and
the next `use` hands them back and runs `resume`. A resource with no
`suspend` is parked by its `[cleanup]` instead, and `use` runs `prepare`
on the same ports. Either way the output names the hook that ran, and
`newgit remove` runs `[cleanup]` for a parked binding its drop did not
already clean up.

```toml
[actions.suspend]
command = "docker compose -p {{branch.slug}} stop"   # not `down`: that is cleanup

[actions.resume]
command = "docker compose -p {{branch.slug}} start"
```

### `[ready]`

What "up" means for this resource (#276), how long it takes, which is
what `spawn`, `newgit start` and `undo` wait for after starting it, what a
dependent's start waits for, and what `newgit status` shows as `starting`
until it holds.

| key | type | required | default | meaning |
| --- | --- | --- | --- | --- |
| `http` | string | no | — | up when a GET of this URL answers 200–399. Redirects are not followed. `http://` or `https://`; an `https://` certificate must be trusted by this machine's trust store (a local one, by `mkcert -install`). Rendered like an action `command`, so `{{ports.<name>}}` works. |
| `command` | string | no | — | up when this command exits 0. Rendered and run like an action, in the resource's `workdir`, with the command environment; each run has five seconds to finish. |
| `timeout_seconds` | integer | no | `5` | how long it takes to come up, 1 to 3600, counted from when its process started (or, with none, from its last `prepare`, `resume` or `restore`): waited for at the end of `spawn`, `start` and `undo` and before starting what depends on it, and after it, not up. |

At most one of `http` and `command`. With neither, a resource is up when
its running process answers on every port it claims, which is what newgit
checks with no `[ready]` at all; a `[ready]` holding only
`timeout_seconds` just changes how long that is waited for.

```toml
# A dev server that binds at once and serves 500s until it has compiled.
[ready]
http = "http://127.0.0.1:{{ports.web}}/"
timeout_seconds = 60
```

A resource newgit does not supervise — a `prepare` that leaves a Supabase
stack or a Compose project running — has no process to watch. With no
`[ready]` it is up once its `prepare` exits 0, so a stack that has since
gone down still reads `ready`. Its declared ports are not checked for
it: a port is a reservation, not a promise that something listens (the
`supabase` template claims the disabled pooler's and the mail server's,
which a default stack never opens). A `command` or `http` is how it says
what up is, and then it is checked like a process: by `status`, by the
end of `spawn`, `start` and `undo`, and before its dependents start. One that
`newgit stop` suspended is not checked until `start` resumes it.

```toml
# supabase.toml, as the template ships it. functions.toml depends_on =
# ["supabase"], and starts once this passes.
[ready]
http = "http://127.0.0.1:{{ports.api}}/auth/v1/health"   # Kong, then Auth; no API key
timeout_seconds = 120
```

`timeout_seconds` is a deadline where one was declared. A resource whose
definition has a `[ready]` (it said what up means and how long that
takes), or one with no process newgit supervises, is `starting` only
within `timeout_seconds`; after that it is not up, which is a problem:
`spawn`, `start` and `undo` exit 1 and `status` says `not ready`. With no process
to watch, still starting and gone down look the same, so past its own
estimate it is called down. A supervised process with no `[ready]` has no
deadline: it is `starting` for as long as it runs without answering.

Each says how the check failed (`GET http://127.0.0.1:5173/ answered 500`,
`` `supabase status` exited 1 ``); `spawn --json` puts it in `check`
beside `ports` while starting, and the not-up line in `problems`. For a
supervised process the line names the log of its run, and the not-up one
ends with that log's last lines: a server that crashed inside a wrapper
that stayed alive (`npm-run-all`, `concurrently`) is running, and only
its log says why. A not-up `https://` check against a certificate this
machine does not trust says so.

`status` runs each check again, every resource's at once; `newgit status
<instance>` runs only that instance's. Keep it cheap all the same: an
`http` check is one local request, while a `command` that asks a CLI
(`supabase status`) or the Docker daemon (`docker compose exec`) pays for
that on every `status`.

`spawn`, `newgit start` and `undo` wait for this, and end the same way:
`ready:`, `starting:` with what is still coming up, or `not ready:` with
each problem, and exit 1 when the instance is not ready. `undo` waits after
everything it restarted, so SQL run straight after it finds the database
up; `spawn --from-checkpoint` finishes with an undo and does the same, with
`starting` and `problems` in its `--json`.

### `[checkpoint]`

What this resource records when `newgit checkpoint` runs.

| key | type | required | default | meaning |
| --- | --- | --- | --- | --- |
| `mode` | string | yes | — | `none`, `hash`, `command`, or `external`. `hash` requires `[identity]`, whose paths it hashes. |
| `command` | string | required for `command` | — | emits the state. Its trimmed stdout is the state ref. |
| `into_tracker` | string | no | none | `command` only: deposit what the command wrote under `{{snapshot.path}}` into this tracker's lane, recording the state ref as `tracker:<name>@<rev>`. This is the one seam between resources and trackers. |
| `state_ref` | string | required for `external` | — | template for the opaque handle to record (usually `{{exports.<name>}}`). |

| mode | what a checkpoint stores | typical use |
| --- | --- | --- |
| `none` | nothing | a resource whose state is uninteresting |
| `hash` | content hash of `[identity] paths` | installs — the lockfile is the truth |
| `command` | the command's stdout, plus optionally a lane deposit | a database dump |
| `external` | a rendered handle | a cloud preview, a tunnel |

**A `command` checkpoint should produce the same bytes for the same state.**
The state ref is how `newgit checkpoint --verify` tells whether a restore
landed where it started, so a command that stamps each run differently makes
every verify fail. Common dump tools do this by default: `pg_dump` since
17.6 (and the matching back-branch releases) opens and closes every dump with
`\restrict <token>` / `\unrestrict <token>`, a fresh random token per run.
Pass `--restrict-key=<fixed>` to make it stable (`pg_dumpall` takes it too),
as the bundled Postgres templates do (their comments say what a fixed key gives up). `supabase db
dump` cannot pass it, and writes the pair as SQL comments (`-- \restrict
<token>`), so the `supabase` template swaps the token for a fixed one after
dumping. Anything else that stamps a run does the same: a timestamp in the
output, or `pg_dump --verbose`'s `-- Started on` / `-- Completed on`
comments. `--verify` names this case when it happens rather than blaming
`[restore]`; it does not paper over it.

### `[restore]`

What `newgit undo` does with that record.

| key | type | required | default | meaning |
| --- | --- | --- | --- | --- |
| `mode` | string | yes | — | `none`, `command`, or `recompute`. |
| `command` | string | required for `command` | — | re-establishes the state; `{{state_ref}}` is the checkpointed handle, or the path of a deposited snapshot. |
| `action` | string | no | `prepare` | `recompute` only: the action to re-run. Must exist. |

| mode | what an undo does | typical use |
| --- | --- | --- |
| `none` | nothing | state that does not need rewinding, or that another system owns (an undo does not rewind it) |
| `command` | runs `command` | restore a dump |
| `recompute` | re-runs an action, unless `[identity]` has not moved | reinstall from the restored lockfile |

**A checkpoint and a restore have to agree.** They are two halves of one
mechanism — one records a state ref, the other consumes it — so what cannot
mean anything is refused when the definition loads, not during the undo you
are relying on:

| this | is refused because |
| --- | --- |
| `{{state_ref}}` in a `[restore]` or `[cleanup]` command under `mode = "hash"` | a content hash identifies *inputs*. `restore-from hash:0fa284b468` is not a no-op, it is a wrong argument. Rebuild from those inputs with `recompute`, or drop the placeholder. |
| the same under `mode = "none"`, or with no `[checkpoint]` at all | nothing records a ref, so the placeholder can never resolve. |
| `external` + `recompute` | `recompute` does not ignore the handle, it re-runs `prepare` — which for an external resource mints a *second* instance and orphans the one the handle names. Use `command`, which receives it, or `none`. |

The first two rules are about the placeholder, not the mode: a restore command
that never asks for a state ref is an ordinary rebuild whatever the checkpoint
records, and it loads. So do pairings that are merely inert — a `command`
checkpoint with a `recompute` restore ignores the ref it recorded, but the
record still reads back in `newgit checkpoints`.

A `[restore]` command is also refused *at undo* if its `{{state_ref}}` has no
value in the checkpoint being restored, and the undo counts that resource as
not restored; a `[cleanup]` hook is refused *at teardown* the same way — see
`[cleanup]`. The load-time rules above cannot catch everything the runtime ones
do: a checkpoint record written under an older definition, or by a `command`
checkpoint that printed nothing, is not something reading the current file can
predict.

A checkpoint goes ahead without a resource that is not up and whose capture
fails, and names it on a `degraded:` line. An undo to it does not run that
resource's restore when it is a `command` reading what a `command` or
`external` checkpoint records, since there is no dump or handle to read: the
resource keeps its state and status. A process it was running is still
stopped with the others while content changes, and started again after its
dependencies; the undo then reports it as `not restored + restarted`. Any
other restore runs as usual and misses nothing it needs: a `recompute`
rebuilds from the restored source and ignores the ref.

A `recompute` restore skips when this resource's `[identity]` hash is the same
now as at the checkpoint and, for a resource that declares `[identity]
produces`, every `produces` path is still there and the undo did not move the
part of the binding its store key holds:
the tree was already built from those inputs, so the rebuild would change
nothing. That part counts because the install store keys a tree on it (see
*Installs: use a content-addressed store*); an undo that drops or brings back
a tracker in Git rebuilds such a tree, lockfile or no lockfile, while one that
only rebinds a tracker outside Git does not. It says so rather than passing
silently:

```
resource: deps recompute(prepare) skipped: identity unchanged ok
```

Identity describes the *inputs*, not the tree. Delete half of `node_modules`
without touching the lockfile and the hash still matches while the tree is
wrong — `newgit undo --force-recompute` rebuilds anyway.

**A resource that generates into another's tree** — `prisma generate` writing
`node_modules/.prisma` inside the `node_modules` that `deps` installs —
declares `depends_on` on it and names what it writes in its own `[identity]
produces`:

```toml
# .newgit/resources/prisma-client.toml
depends_on = ["deps"]

[identity]
paths    = ["prisma/schema.prisma"]
produces = ["node_modules/.prisma"]

[actions.prepare]
command = "npx prisma generate"

[checkpoint]
mode = "hash"

[restore]
mode = "recompute"
```

A tree rebuilt or refilled from its inputs holds nothing a dependent wrote
into it, so an undo that recomputes a resource recomputes every `recompute`
dependent after it, whatever their identity says, and says why:

```
resource: deps recompute(prepare) filled from install store 5d769aee3bb2 (copy-on-write) ok
resource: prisma-client recompute(prepare) after `deps` was recomputed ok
```

That is the `depends_on`. The `produces` is what lets the undo see the
generated output missing when only it went (someone deleted
`node_modules/.prisma`), and puts it in the install store, so a spawn whose
schema matches one already built is filled instead of generating again.

`newgit undo --only <resource>` restores one resource and leaves source,
tracker content, and every other resource untouched. That is not a snapshot
the instance was ever in, so it is reported as a partial restore and never as
"restored to <checkpoint>". It exists for iterating on a restore command,
where rewinding the whole workspace each cycle is the cost.

**What is running when `[restore]` runs.** An undo stops every process
newgit supervises for the instance before it moves any content (`--only`
stops only the resources it names), then restores resources dependencies
first:

- **Its own process is stopped.** Its ports stay claimed, so nothing else
  takes them. A restore that needs its own server — `psql` loading a dump
  into the Postgres this resource runs — starts one itself, around the
  load, on the instance's port, and stops it before it exits; the undo
  then starts the real one if it was running at checkpoint time. The
  `postgres` template does that, and does it safely: it builds a fresh
  cluster beside the live one, loads the dump into it under a temporary
  `pg_ctl start`, and swaps it in only once the load succeeded, so a
  failed restore leaves the database as it was.
- **What it depends on is back.** Each dependency has been restored, and
  started again if it was running at checkpoint time. A `command` or
  `recompute` restore waits for a dependency this undo started again to be
  up (its `[ready]`, or its ports answering), as a dependent's process does;
  one that was not running before the undo is not running for the restore
  either.
- **What depends on it is still stopped**, and is restored after it.

A restore command is not transactional. If one fails, `newgit undo` says the
undo was incomplete and names the resource, rather than reporting success,
and exits 1. That resource is left down: its process is not started again
over whatever the restore left half done, and `status` says `failed to
restore`, with the retry — repair it, then `newgit undo` again, not the
action that starts its process. Everything that depends on it is restored
but left down too (`not restarted`, `blocked(<it>)` in `status`), rather
than started against the wrong data and read as up. The recovery record
beside the checkpoint lists each, and the next undo that succeeds brings
them all back.

A restore command runs against whatever state its own reset left behind,
including rows a migration step already inserted — it is not a fresh
database unless the command made one.

**Restore is unproven until it has actually run.** `[checkpoint]` runs the
day it is written; `[restore]` runs the day it is needed. A `command` or
`recompute` restore that has never completed successfully on this branch
instance gets `— restore never exercised` on its `newgit checkpoint` line;
`none` runs nothing, so there is nothing to prove. A real
`undo` — not a `recompute` skip, which never touches the command — is what
clears it, and it stays cleared even if a later restore fails: the claim is
"has this ever completed", not "would it complete right now".

`newgit checkpoint --verify <instance>` proves it without waiting for a
real rollback: checkpoint, `undo` back to that checkpoint, checkpoint
again, and diff the two runs' resource state refs. Agreement is a stronger
claim than "the command exited 0" — a restore can exit clean and still
land on the wrong state, which `--verify` is what catches.

A mismatch has two opposite fixes, and `--verify` says which one it saw.
It checkpoints the mismatched resource once more, straight after the
second checkpoint with nothing restored in between: if that reproduces the
second ref, the checkpoint reproduces itself back to back, so `[restore]`
most likely landed on a different state; if it does not, `[checkpoint]` is
not deterministic and this run could not judge the restore at all. A restore that failed outright is named as such
without the extra run. Either way the verify still fails — this is evidence
for whoever fixes it, never a reason to call a mismatch verified. The extra
checkpoint is paid only on a mismatch, and only for that resource.

When the refs are `into_tracker` deposits, it also shows what differs —
each file, its changed line counts, the first few changed lines (control
characters escaped) — and the `git diff --no-index` command over both
snapshot directories for the rest. Which two it compares depends on the
cause: `before` → `after` (what the restore changed) normally, but `after` →
`control` for an unstable checkpoint, since nothing was restored between
those two and every line that differs is the checkpoint's own noise:

```
resource: db MISMATCH  before: tracker:db-snapshots@a71acd9dcafa  after: tracker:db-snapshots@f5b2685a1347
          cause: [checkpoint] is not deterministic — checkpointed again with nothing restored in between, it gave tracker:db-snapshots@00f1294c80fb, not `after`. ...
          after → control (nothing was restored between these two):
          db.sql: -1 +1 lines (of 3300)
            -\restrict 4fQx9ZkTmB2vLr7HcWn0aYdE8sJpU3gNi6KoVbXt1RzA5yCeqM
            +\restrict Ty7Nw2cLpQ8vZk0RbJmX4hSaFe6UdG1oYi9KtrWnE3sDx5HjBu
          full diff: git diff --no-index .newgit/local/tracker-checkouts/db-snapshots/f5b2685a1347 .newgit/local/tracker-checkouts/db-snapshots/00f1294c80fb
```

The comparison stays bounded however large the dump: one `git diff
--numstat` for the counts, and one patch streamed only until the excerpt is
full. The control's own log is `<resource>.checkpoint-control-*.log`.

It is destructive (a real `undo`, stopping and restarting whatever the instance's
resources run) and prints what it is about to do before doing it; run it
against an instance you can afford to spend, not one you are mid-task on.

### `[cleanup]`

| key | type | required | default | meaning |
| --- | --- | --- | --- | --- |
| `command` | string | no | none | tears the concrete resource down. Runs at `newgit remove`, and at `newgit cleanup` for an instance whose workspace is gone (then from an empty directory, never the project root, so a relative path in it names nothing), dependents before dependencies — for resources a tracker drop parked too. A `tracker drop` runs it for a resource it parks that has no `suspend`. A `[cleanup]` section without one means there is nothing to do, and teardown says so. |

Three rules constrain it, all deliberately:

- **Ownership decides whether it runs at all.** A `project`- or `user`-owned
  resource is shared beyond the instance, so per-branch teardown skips its
  hook even when one is defined — and says it skipped it.
- **An unresolved `{{...}}` refuses.** Everywhere else a placeholder with no
  value renders verbatim so the mistake is visible. A destructive command is
  the exception: `delete {{state_ref}}` with no state ref is not run. A `hash`
  checkpoint counts as no state ref: it records the content hash of
  `[identity] paths`, which says whether the inputs moved and never names a
  concrete thing to tear down, so `{{state_ref}}` stays unresolved and the
  hook is refused rather than handed `hash:0fa284b468`.
- **A name with two values refuses.** Teardown is the way out of a resource
  graph that does not resolve, so it runs on one, and its hooks get the
  environment layered in whatever order the graph has. The exception is a
  name two declarations claim, when both reach the instance with different
  values, as when a port's `env` is renamed onto a name another of its
  resources sets: the hook would get whichever is layered last, so
  `newgit remove` and `newgit cleanup` refuse to tear the instance down,
  naming the collision. A collision that does not reach the instance, such
  as one with a resource added after the spawn, does not block it.

### `[exports]`

`NAME = "value"` pairs, rendered once at `spawn` and stored in the binding
record. They become environment variables for every command newgit runs in
this instance — `newgit run`, every resource's actions, and the
`[checkpoint]`, `[restore]` and `[cleanup]` hooks, which are not actions but
are commands — and are readable in later hooks as `{{exports.NAME}}`. The
environment is per instance, not per resource: one name has one owner (see
*Command environment*), so there is nothing to scope.

```toml
[exports]
APP_URL = "http://127.0.0.1:{{ports.app}}"
```

An export may compose a dependency's export, the same way a `[[render]]` can —
bindings happen in dependency order, so everything upstream is already
resolved:

```toml
depends_on = ["supabase"]

[exports]
SUPABASE_FUNCTIONS_URL = "{{exports.SUPABASE_API_URL}}/functions/v1"
```

It may compose its own siblings too, in any order. The table is a map, not a
sequence, so `HEALTH_URL` below is rendered before `BASE_URL` exists on the
first pass and resolved on the second — you never have to think about which
line comes first:

```toml
[exports]
BASE_URL   = "http://127.0.0.1:{{ports.app}}"
HEALTH_URL = "{{exports.BASE_URL}}/health"
```

Two exports that reference each other resolve to nothing and are reported
like any other placeholder that never resolved.

**Exports are bound before this resource's own `prepare` runs.** `spawn`
binds one resource at a time in dependency order, and within one resource the
order is: allocate `[ports]`, render `[exports]`, apply `[[render]]`, then
run `prepare`. So a `prepare` may consume its own resource's exports as
environment variables, and a dependency's exports were bound earlier still,
in the previous iteration. Both "at `spawn`", with no order stated between
them, is not enough to write a `prepare` against: a `prepare` that brings up a
Compose stack named by its own `{{branch.slug}}` export would otherwise have
to guess, and guessing wrong brings up the *shared* stack under the committed
default name — no error, correct-looking output, wrong cluster. Restating the
value inline in every hook to avoid the question is the duplication this
reference warns against elsewhere; you do not have to.

**An unresolved `{{...}}` refuses.** This is the third place that does, with
`[cleanup]` and `[[render]]`, and for the same reason: everywhere else a
placeholder with no value renders verbatim so the mistake is visible to
whoever typed it, but an export is rendered once, written to the binding
record, and handed to every later action and `newgit run` as an environment
variable. The mistake would surface in a different process, hours later, as a
malformed URL. The resource fails to bind and the value is not stored — an
absent variable is something downstream can detect; `http://127.0.0.1:{{ports.db.api}}`
is not.

It withholds *every* export of that resource, not just the bad one, and names
every export that failed rather than the first. A binding that publishes half
an environment is the same failure one variable further down: `newgit run` and
every dependent's actions read a binding's exports without asking what status
it holds.

There is no syntax for another resource's *ports*: `{{ports.<name>}}` is
scoped to the resource's own. Publish the value as an export and compose that.

Export names are global to the project and may only be claimed once — see
*Command environment*. Two resources that both want `APP_URL` must pick two
names; that is the same constraint the shell they end up in has.

### Data edges

`{{exports.<name>}}` in an `[exports]` value or a `[[render]]` replacement is
itself the declaration that you need another resource's value. newgit reads
the edge out of the template; you do not write it in `depends_on`:

```toml
# supabase.toml — no depends_on. The template already said it.
[[render]]
path = "packages/db/supabase/config.toml"
replace = [
  { find = 'additional_redirect_urls = ["exp://127.0.0.1:8081"]',
    with = 'additional_redirect_urls = ["{{exports.EXPO_URL}}"]' },
]
```

`web` exports `EXPO_URL`, so `web` binds before `supabase` and the value is
there when the file renders. `newgit resource list` prints what was inferred,
since an edge nobody wrote down still has to be legible:

```
Reads exports from (inferred from `{{exports.*}}`):
  supabase reads web (EXPO_URL)
  these order binding only — they say nothing about teardown
```

**A data edge orders binding and nothing else.** It does not claim that
`supabase` needs `web` running, started, or ever used, and teardown ignores
it completely — `[cleanup]` hooks reverse the `depends_on` graph alone. That
separation is the point: needing one string out of a resource used to require
declaring a lifecycle dependency that did not exist, which then quietly
reversed into teardown order.

Two rules follow from reading the edge rather than being told it:

- A name no resource exports is not an edge. It is a template that will not
  resolve, and `[exports]` and `[[render]]` already refuse it at bind time
  with a better message than a graph error could give.
- A resource referring to *its own* exports is the sibling case above, not an
  edge to itself.

`[cleanup]` and `[checkpoint]` may use `{{exports.*}}` too, but they read a
binding record that is already complete, so they create no edge — there is
nothing left to order.

A cycle through data edges alone (`A = "{{exports.B}}"` in one resource,
`B = "{{exports.A}}"` in another) is a real cycle and is reported like any
other: the two cannot be bound in either order.

**A data edge does not block.** If the resource owning an export fails to
`prepare`, its readers are not held back the way a `depends_on` dependent is
— and they do not need to be, because of what a static `[exports]` value can
be made of: ports, branch vars, `{{workspace}}`, `{{scripts}}`, and other
exports. None of those depend on `prepare` succeeding. A port is allocated to
the instance whether or not the process ever came up, so the value is
correct, not stale.

Anything that genuinely depends on `prepare` has to arrive through
`captures`, and a capture that never arrived leaves `{{exports.<name>}}`
unresolved — which `[exports]` and `[[render]]` already refuse, stopping the
reader without any blocking rule. Blocking on a data edge would instead
withhold a correct render because an unrelated process failed to start, which
is the over-claiming this section exists to remove.

Resources export runtime values — ports, URLs, handles. Trackers do not
export anything; they own file content.

### `[[render]]`

Substitutes this instance's values into a file the project commits — for the
common case where a tool reads its port from a config file rather than argv.
Repeatable: one `[[render]]` per file.

| key | type | required | default | meaning |
| --- | --- | --- | --- | --- |
| `path` | string | yes | — | workspace-relative path to the file: no `..`, and not under `.newgit`. Must be tracked by Git or owned by a tracker: a render substitutes into committed content, so there has to be some. The exception is a file inside this resource's own `[identity] produces` — see *Rendering into a built tree*. Several resources may render one path, each with its own rules — see *Several resources, one file*. |
| `replace` | array of tables | yes | — | the substitutions, below. At least one. |

| key | type | required | default | meaning |
| --- | --- | --- | --- | --- |
| `find` | string | yes | — | **a literal string, never a regex.** May span lines; may not be empty. |
| `with` | string | yes | — | what to put there; rendered with the variables below. |
| `count` | integer | no | `1` | how many times `find` is expected to occur, at least 1. Refused on a render into a built tree. |

```toml
[[render]]
path = "supabase/config.toml"
replace = [
  { find = 'project_id = "faretable"', with = 'project_id = "faretable-{{branch.slug}}"' },
  { find = "port = 54321",             with = "port = {{ports.api}}" },
]
```

**There is no template file.** `port = 54321` is not a placeholder — it is
your project's working default, so a clone without newgit still starts on it.
newgit substitutes into the committed content and writes the result into one
workspace.

Four rules carry the rest:

- **A `find` must occur exactly `count` times, or the render refuses**, naming
  the file and the string. That is also the drift detector: when the default
  changes upstream, you hear about it at `spawn` instead of getting a file
  that quietly went unrendered. Where a value is genuinely repeated, declare
  `count = 2` rather than reaching for an "all" flag — a declared number keeps
  failing when the file changes from two occurrences to three. Where two
  sections share a default, make `find` multi-line.

  A `find` that occurs 0 times often means the file has no line for that
  setting at all, such as a `supabase/config.toml` without `[inbucket]`. The
  tool then uses its own built-in default, and every instance shares it. The
  error says so. Add the line to the committed file so there is one to
  rewrite; deleting the rule makes the bind pass and leaves the collision.
- **Replacements are simultaneous.** Every `find` is located in the committed
  content and the whole batch applies at once, so a replacement's output is
  never a match target and reordering `replace` cannot change the result. Two
  rules claiming overlapping text are refused.
- **Committed content is the input, never the working file** — `HEAD`, or the
  bound lane rev for a tracker-owned path. So a render is idempotent: `undo`,
  `tracker pull`, and `tracker checkout` re-render off the binding record, and
  values never compound.
- **Your values stay in this workspace.** A rendered source path is marked
  `--skip-worktree`, so it never shows in `git status` and `git add -A` cannot
  commit it; `newgit export` and a checkpoint's uncommitted-state capture take
  it from `HEAD`; and for a tracker-owned path `newgit tracker capture`
  reverses the substitution, so a key you add to `.env.local` reaches the lane
  and your port does not. Only the spans the render wrote are reversed: a
  line you typed that happens to hold the same text as your port is kept as
  typed. Where newgit cannot tell which occurrence it wrote (you duplicated
  the rendered line), or the result would no longer render (you typed the
  committed default somewhere else too), `tracker capture` refuses and names
  the lines, and so does `tracker drop`, leaving the file in place.

The cost, on a source path: **hand edits to a rendered file do not survive the
workspace.** newgit does not restate that every spawn — it recomputes what the
render should produce and compares, at `checkpoint` and before each re-render,
naming the file and how many lines are about to go. Silence means there is
nothing to lose. To change a rendered file for real, change it in the store
repo.

#### Several resources, one file

A file often needs values from several resources — an app's `.env.local`
wants its own port and the database's URL. Declare each rule on the resource
the value comes from, all naming the same `path`:

```toml
# .newgit/resources/db.toml
[[render]]
path = "apps/web/.env.local"
replace = [{ find = "DATABASE_URL=postgres://127.0.0.1:54322/app", with = "DATABASE_URL=postgres://127.0.0.1:{{ports.db}}/app" }]

# .newgit/resources/web.toml
[[render]]
path = "apps/web/.env.local"
replace = [{ find = "PORT=3000", with = "PORT={{ports.web}}" }]
```

The file is one simultaneous batch over every resource's rules, exactly as
if they were declared together: every `find` is located in the committed
content and every count checked there, so the result does not depend on
which resource bound first. Capture reverses all of them; `tracker drop`
that unbinds or parks one resource reverses only its values. When the
committed file changes so that one resource's `find` no longer matches,
that resource's render fails and says so; the others still render theirs.

Each piece of text still has one owner. Two resources whose `find`s are
identical, or one inside the other, are refused at load; finds that overlap
only in the file's content are refused when it renders. The error names
both resources and both strings. If one resource needs the other's value
inside the text it owns, have the other export it and use
`{{exports.NAME}}`.

#### Rendered files under a running process

A process reads its config when it starts. When `newgit tracker use` or `drop`
changes the bytes of a rendered file — binding a tracker's `db` writes its port
into `apps/admin/.env.local` — every process that was already running is
checked against the resource's `reads`:

| `reads` | the process |
| --- | --- |
| covers a changed file | is restarted (stopped with its `stop` signal, started again with its `autostart` action, else its first long-running one), and listed under `restarted:` |
| set, but covers none | is left alone, and not mentioned |
| unset | is left running, with a warning naming it and the command that restarts it |

```toml
reads = ["apps/admin"]   # next dev, run from apps/admin, reads apps/admin/.env.local
```

`reads = []` says the process reads no rendered file. A change that leaves
every rendered file's bytes as they were says nothing. `undo` stops every
process before it moves content and restarts what was running at checkpoint
time, so it does not need `reads`.

#### Rendering into a built tree

Some installs write the workspace's own absolute path into their output —
pnpm records every workspace project's path in
`node_modules/.pnpm-workspace-state-v1.json`. A tree like that is never shared
by the install store (see *What it costs, and what it cannot do*), unless a
render says which file names the workspace:

```toml
[[render]]
path = "node_modules/.pnpm-workspace-state-v1.json"
replace = [{ find = "/__newgit_workspace__", with = "{{workspace}}" }]
```

A render whose `path` is inside the same resource's `[identity] produces`
treats the file *as the tool wrote it* as already rendered, for the instance
that built it. There is no committed content to read, so the stored tree takes
its place:

- **Storing reverses it.** Every occurrence of the building instance's
  `{{workspace}}` becomes `find` in the stored copy, and that copy is then
  scanned like the rest of the tree: a spelling of the path the render does
  not cover still keeps the tree out of the store. `find` is any string that
  does not otherwise occur in the file.
- **Filling renders it forwards.** Every `find` becomes this instance's
  value. After a real install there is nothing to do — the tool already
  wrote the right path.
- **`count` is refused.** The occurrences are the ones the build wrote, one
  per workspace project here, and the number moves whenever a project is
  added; a declared count would only break the fill. Drift is the scan's
  job: a build that starts writing the path somewhere else is declined, and
  one that stops writing it is reported on the store line.
- **`render --check` skips it**: the file is not in the working tree until
  an install builds it.

`{{workspace}}` is the path as newgit spells it. A tool that records the
*canonical* path instead (`/private/var/...` where the workspace is
`/var/...`) is not matched, and the scan declines that tree.

**Adopting a `[[render]]` means committing the default it substitutes into
before anything can test it.** The rule above — committed content is the
input — means a `find` you just typed does not exist in the content newgit
would render until you commit it. `newgit render --check` is the fix: it
resolves every `[[render]]` against the working tree instead, with no
instance, no spawn, and no commit, and reports per file which `find` matched
and which did not:

```
$ newgit render --check
ok    supabase: `packages/db/supabase/config.toml` — `port = 54321` (1)
FAIL  supabase: `packages/db/supabase/config.toml` — `port = 54324` expected 1, found 0
```

A failing check exits non-zero, so it also runs as a drift detector in CI: a
default the upstream tool changed fails the build there instead of the next
`spawn`. It never writes or substitutes anything — `with` is not even
resolved, since a `find` that fails to match fails whether or not there is a
port to put in its place yet.

---

## Ownership

Who owns the concrete instance, and what teardown may touch. Operational, not
a security label.

| value | means | per-branch cleanup runs its hook? |
| --- | --- | --- |
| `branch` | one per branch instance, kept outside the workspace (a database named after the branch in a shared server) | yes |
| `workspace` | one per workspace, kept in the tree (`node_modules`, a Postgres data directory in the workspace) | yes |
| `project` | shared by every instance of this project | no |
| `user` | shared beyond this project (a pnpm store) | no |
| `external` | another system owns it; newgit holds a handle | yes — exactly the `[cleanup] command`, nothing else |

`workspace` is also how `newgit remove` knows a resource's state goes with
the workspace. When its capture fails (a dump of a server that is not
running), the removal refuses and deletes nothing, unless `--force`; for any
other ownership the state is left where it is, its `[cleanup]` not run, and
named under `left`. So a resource whose data directory is in the tree says
`workspace`, whatever else it is.

---

## Installs: use a content-addressed store

Every branch instance gets its own dependency tree. That is not newgit being
wasteful: two branches with different lockfiles must not share one, or one
branch's install silently rewrites the other's. It is why installs are
resources with `[identity]` rather than trackers — the lockfile is the truth,
and the tree is derived from it.

But two instances at the **same** lockfile are not two derivations. They are
one tree, built twice. Declare what your install produces and newgit builds it
once:

```toml
[identity]
paths       = ["package-lock.json", "package.json"]
produces    = ["node_modules"]
key_command = "node -v && uname -sm"

[actions.prepare]
command = "npm ci"
```

The first instance of a given key installs normally and its tree is published
to `.newgit/installs/`. Every later instance of that key is filled from it and
**does not run the install at all**:

```
  resource:  `deps` prepare: ok
             install store: stored as 1264badb0621 (copy-on-write)

  resource:  `deps` prepare: not needed
             install store: filled from 1264badb0621 (copy-on-write)
```

Nothing about the hard rule changes: a different lockfile is a different key
is a different tree. The store only ever hands an instance a tree built from
inputs that hash the same as its own.

### What it costs, and what it cannot do

**Copies are copy-on-write, not hardlinks.** This matters more than it looks.
A `node_modules` is not read-only after install — native builds write into it
(`.cxx` caches, compiled artifacts), and under hardlinks one instance's
Android build would rewrite every other instance's tree. Under copy-on-write
that write forks and nobody notices. Where the filesystem cannot clone (APFS
and btrfs/XFS can; many cannot) newgit takes a **full copy** and says so on
the line. Same behaviour everywhere, worse performance — and on such a
filesystem an entry costs a whole tree on disk rather than almost nothing.

**A tree that names its own workspace is never shared.** Some postinstall
scripts bake their absolute location into a file. Copy-on-write cannot fix
that — the wrong path is already in the content before anyone writes to it —
so newgit scans a tree before publishing it and declines the ones that are not
relocatable, naming the file:

```
  install store: not stored — the built tree names its own workspace in
  `.../node_modules/sharp/config.json`, so it cannot be shared (key 3ec46aa385bb). If a tool
  writes the path into that one state file, a `[[render]]` on it ... If it is generated code ...
```

That resource just keeps installing per instance, exactly as it did before.
Nothing fails. Which way out depends on what wrote the path:

- **One state file a tool writes** (pnpm's workspace state, for one): it
  only records the path as data, so a `[[render]]` on it lets the store
  rewrite it per instance; see *Rendering into a built tree*. The `pnpm`
  template declares that one.
- **A generated directory** (a database client, protobuf stubs): the path
  is all through the generated code. Move the step that generates it out of
  the install and into a resource of its own, keyed on its own input; see
  *Generated code*.

### Generated code

An install whose postinstall generates code (`prisma generate` writing
`node_modules/.prisma`, a GraphQL or protobuf client) mixes two
derivations: the packages, from the lockfile, and the generated client,
from a schema. The client usually names its workspace, so the store
declines the whole tree, and a schema change cannot rebuild the client
without reinstalling. Make them two resources. With Prisma:

```toml
# .newgit/resources/deps.toml — the install, with generation skipped
ownership = "workspace"

[identity]
paths = ["package.json", "package-lock.json"]
produces = ["node_modules"]
key_command = "node -v && uname -sm"

[actions.prepare]
command = "PRISMA_SKIP_POSTINSTALL_GENERATE=1 npm ci"

[checkpoint]
mode = "hash"

[restore]
mode = "recompute"
action = "prepare"

# .newgit/resources/prisma-client.toml — the client, from the schema
ownership = "workspace"
depends_on = ["deps"]

[identity]
paths = ["prisma/schema.prisma"]
produces = ["node_modules/.prisma"]

[actions.prepare]
command = "npx prisma generate"

[checkpoint]
mode = "hash"

[restore]
mode = "recompute"
action = "prepare"
```

`deps` is now relocatable and shared through the store. `prisma-client`
is keyed on the schema alone: shared too when its output is relocatable,
regenerated per instance (in seconds) when it names the workspace. An
`undo` across a schema change regenerates it; one across a lockfile change
rebuilds `node_modules` without it, and `status` then names
`node_modules/.prisma` as missing with the command that regenerates it.
Any generator fits the same shape: skip it in the install, and give it a
resource whose `[identity] paths` are its inputs and whose `produces` is
its output.

**`key_command` is not optional in practice.** A lockfile hash describes what
was asked for, not what gets built: install scripts compile against the local
platform and toolchain. Point it at whatever actually varies — `node -v &&
uname -sm` is the usual answer for JS.

**The definition file is part of the key.** The command that builds a tree is
as much an input as the lockfile it reads, so editing `npm ci` to `npm ci
--omit=dev` moves the key and the next instance rebuilds. The cost is that
*any* edit to the file moves it — a comment, an unrelated port — orphaning the
entries built before it. That is the right way to be wrong: a stale entry
costs one reinstall and `newgit cleanup` reclaims it.

**So is what of the binding can reach the install.** A shared lockfile lists
every member, bound or not, and its install builds the ones it can see: found
on disk, where the files of a dropped tracker in Git are not checked out (an
unfiltered `npm ci` links a workspace member only when it is there), or named
by `{{bound.paths}}`. So two things are in the key:

- **Which paths are checked out**, in every resource's key: the paths the
  instance's dropped trackers in Git leave out. Nothing is left out when no
  tracker in Git is dropped.
- **What `{{bound.trackers}}` and `{{bound.paths}}` render to**, only when
  the install can be told: its own commands, `key_command`, exports or
  `[[render]]`s name one, or any resource's export or `[[render]]` does
  (every command's environment carries every bound resource's exports, and a
  render writes into a file the install can read).

The store never fills an instance that drops a member with the tree built for
one that binds it. And the rest of the binding stays out: binding a tracker
outside Git, or one that owns no paths (a branch database, say), or creating or
renaming a tracker the instance binds, leaves an install that is not told the
names at the key it had, so instances that differ only in that share one
tree. The files of a tracker outside Git are projected into the workspace but are not
in the key; an install that reads one (an `.npmrc` it owns, say) names it in
`[identity] paths`, whose content is hashed like the lockfile's.

A live instance whose key moves needs a new tree: `newgit tracker use` and
`drop` rebuild every bound install that holds a tree and whose key the change
moved, filled from the store when that binding was built before, else by
running its `prepare` again, and say so. An install the change cannot reach
is left alone and not listed:

```
Bound `b` in `x`
  deps for the new binding: rebuilt, install store: filled from 3ec46aa385bb (copy-on-write)
```

Running processes are left as they are, as under `newgit action deps.prepare`. The binding has changed by
the time an install rebuilds, so a rebuild that fails does not fail the
command. It leaves the resource `failed`, and what depends on it is not
rebuilt but left `pending` behind it, each with its retry:

```
Bound `b` in `x`
  deps for the new binding: rebuild failed; see .newgit/logs/x/deps.prepare-….log, then `newgit action deps.prepare`
  dev for the new binding: not rebuilt, waiting on deps; then `newgit action dev.prepare`
```

When newgit cannot run the action at all (its `workdir` left the working tree
with the tracker, say), the line gives that error in place of the log.

**An undo is filled from it too.** The rebuild a `recompute` restore triggers
is the expensive one — a full reinstall in the middle of an operation someone
is waiting on. Undo restores source first, so by the time the resource is
restored the workspace holds the checkpoint's lockfile, and anything the store
has under that key *is* the tree the rebuild would produce:

```
resource: deps recompute(prepare) filled from install store 3ec46aa385bb (copy-on-write) ok
```

The existing tree is moved aside rather than deleted, and discarded only once
the clone has landed: a copy that fails partway through leaves the instance
with the stale tree it started with, never with none.

`newgit undo --force-recompute` bypasses all of it. That flag means "do not
trust that the identity describes the tree" — usually because the tree is
damaged in a way the lockfile cannot show — and a cache keyed on that identity
is under exactly the same suspicion, so the flag **drops the entry** and the
rebuild republishes it. That is the way out if an entry is ever wrong.

**The store is a cache, and `newgit cleanup` prunes it.** An entry survives as
long as some live instance's identity still keys to it; the trees of lockfiles
everyone has moved past are dropped, along with anything a killed `newgit
spawn` left half-copied. Nothing in the store is data — dropping an entry costs
a reinstall.

Pruning is per resource. An instance whose key cannot be computed withholds
that resource's entries and says so, rather than disabling the sweep for the
whole project. `newgit cleanup --dry-run` will not run a `key_command` at all
— a dry run observes, and spawning a user-supplied shell is acting — so
resources that need one are reported as unevaluated instead of guessed at.

**Produced trees are kept out of source.** A workspace's Git is told to ignore
every declared `produces` path (`.git/info/exclude`, per clone), the same way
tracker-owned paths are. Without it, a project with no `node_modules` rule of
its own would have its whole install swept into source history by the `git add
-A` a checkpoint runs. The rules are written at spawn and re-synced at
checkpoint, so an instance that predates the declaration is covered too.

**It is not a security boundary and not a sandbox.** An install script that
writes outside its own tree is doing that on every instance anyway.

### Your package manager still matters

What a *miss* costs is set by your package manager, not by newgit:

| tool | per-instance cost | why |
| --- | --- | --- |
| pnpm | directory entries | hardlinks packages from one global store |
| Yarn PnP | ~nothing | no install tree at all |
| uv, bun | directory entries | hardlink from a shared cache |
| Cargo | a `target/` each | the registry is shared; build output is not |
| npm, Yarn classic | a **full copy** each | the cache holds tarballs, so `npm ci` re-expands every time |
| pip into a venv | a **full copy** each | same shape |

The install store flattens most of this — ten instances of one lockfile is
one tree under any of them — but it only helps on a hit. Ten instances of ten
*different* lockfiles still pays ten installs, and there the package manager
is the whole story. If you are adopting newgit and have the choice, it is
still worth making here.

Two more things matter when you wire an install up:

- Give the shared store its own resource with **`ownership = "user"`**, and
  have the install `depends_on` it. Like `project`, `user` is never torn
  down at `remove` or at `cleanup`, and `user` is the right one here because
  that store is shared with every other project on the machine. The `pnpm`
  template ships this pair already.
- Point the install's **`[identity] paths`** at the lockfile *and* the
  manifest, so a `recompute` restore reinstalls exactly what the checkpoint
  described.

If you cannot switch package managers, nothing breaks — it costs disk on a
miss. Run fewer concurrent instances, and let `newgit cleanup` reclaim both
the trees of instances whose workspaces are gone and the store entries nothing
keys to any more.

`newgit resource templates --show pnpm` is the worked example above, wired
for pnpm specifically. For anything else — npm, uv, Cargo, or a package
manager not listed here — start from `newgit resource templates --show
install` instead: the same shape with no shared package store beside it,
and its lockfile, `produces`, and install command marked `EDIT ME` rather
than guessed wrong.

---

## Template variables

Every command and export value is rendered before it runs. An unknown or
out-of-scope variable is left in the text verbatim — visible rather than
silently empty — except in `[cleanup]`, `[[render]]`, and `[exports]`, which
refuse instead. All three write something durable: a destructive command, a
file that would otherwise gain committed-looking text nobody wrote, and an
environment variable handed to every later process.

| variable | is |
| --- | --- |
| `{{branch.name}}` | the instance name as you typed it (at most 40 characters: the slug lands in container names, Supabase project ids, and hostnames) |
| `{{branch.slug}}` | its filesystem-safe form, and the workspace directory name |
| `{{workspace}}` | absolute path to the workspace |
| `{{scripts}}` | absolute path to `.newgit/scripts/` in the store — use `{{scripts}}/<name>` so a hook's script is read from the store, like the definition calling it |
| `{{ports.<name>}}` | an allocated port |
| `{{exports.<name>}}` | a rendered export: in `[exports]` and `[[render]]`, any bound so far; in hooks, this resource's own |
| `{{snapshot.path}}` | directory to write checkpoint output into |
| `{{state_ref}}` | the handle the last checkpoint recorded, or the path of the snapshot it deposited. A `hash` checkpoint records neither, so it has no value |
| `{{bound.trackers}}` | the trackers the instance binds, space-separated — every selectable tracker it has not dropped (`root` and `access` are always bound and not listed) |
| `{{bound.paths}}` | the paths those trackers own, trackers in Git only, space-separated — what a shared install should build |

Scope — which of them have a value where:

| rendered in | branch/workspace/scripts | `bound.*` | `ports.*` | `exports.*` | `snapshot.path` | `state_ref` |
| --- | --- | --- | --- | --- | --- | --- |
| `[exports]` values | yes | yes | yes | yes | — | — |
| `[[render]]` `with` | yes | yes | yes | yes | — | — |
| action `command` | yes | yes | yes | — | — | — |
| `[identity] key_command` | yes | yes | yes | — | — | — |
| `[checkpoint] command` | yes | yes | yes | yes | yes | — |
| `[checkpoint] state_ref` | yes | yes | yes | yes | — | — |
| `[restore] command` | yes | yes | yes | yes | — | yes |
| `[cleanup] command` | yes | yes | yes | yes | — | yes |

A `key_command` is rendered exactly like an action `command`. Naming
`{{bound.*}}` in it puts what it renders to in the key (see *Installs: use a
content-addressed store*), as naming it in `prepare` does; mostly it lets the
command pass the binding to whatever it inspects, as in `git hash-object
{{bound.paths}}`. Keep per-instance values —
`{{workspace}}`, `{{branch.*}}`, `{{ports.*}}` — out of what it prints. Every
instance would key differently, and the shared store would never hit.

Action commands do not get `{{exports.*}}`: exports reach them as environment
variables, which is what a command already knows how to read. A `[[render]]`
does get them, because a file is not a process — nothing hands it an
environment. It sees what a command in this instance would see: its own ports,
plus every export bound so far in dependency order, which is what lets one
resource's config file carry another's URL.

---

## Captures

An action with `captures` publishes values its command printed as this
resource's exports — how a resource that mints an external handle (a preview
id, a tunnel URL) hands it to everything downstream. The `external` template
(`newgit resource templates --show external`) is built around this: its
`prepare` action captures `<NAME>_ID` and `<NAME>_URL`, named after the
resource, from a provisioning command's JSON output.

Two stdout shapes are accepted, because they are what real commands already
emit:

- stdout whose first non-whitespace character is `{` is parsed as a **flat
  JSON object**; scalars are stringified, containers are skipped;
- anything else is read as **`KEY=VALUE` lines**.

Only declared names are taken. **When `captures` is set, stdout belongs to
newgit** — send progress output to stderr, or a chatty CLI's noise is
interleaved with the values and they will not parse. A declared name the
command never emitted is a warning, not an error.

The log keeps stdout and stderr apart, under `[newgit] stdout, read for
captures:` and `[newgit] stderr:`. Since none of a captured run's output
reaches the terminal, a failure is told from its log, `--quiet` or not: the
command that ran and the end of its stderr. Only stderr: stdout holds the
captured values, a database URL with its password among them, which a run
that succeeded would never have printed either. The log has them.

---

## Command environment

Every command newgit runs sees:

1. each resource's rendered `[exports]`, in dependency order;
2. `[ports.<name>] env` variables;
3. `NEWGIT_BRANCH` and `NEWGIT_WORKSPACE`.

"Every command" means every command, not just actions. `[checkpoint]`,
`[restore]`, and `[cleanup]` are not actions — they have no `workdir`
override of their own and you cannot invoke them by name — but they are
commands, and they get the same environment an action gets:

| rendered in | `[exports]` | port `env` | `NEWGIT_*` |
| --- | --- | --- | --- |
| `newgit run` | yes | yes | yes |
| action `command` | yes | yes | yes |
| `[identity] key_command` | yes | yes | yes |
| `[checkpoint] command` | yes | yes | yes |
| `[restore] command` | yes | yes | yes |
| `[cleanup] command` | yes | yes | yes |

This is worth stating rather than leaving to inference, because the hook it
matters most for is the one you least want to guess at. A `[restore]` that
resets a database picks *which* database from the port newgit allocated; if
it did not receive that variable it would fall back to whatever its committed
default names — usually the developer's shared local database — and destroy
the wrong state, quietly and plausibly. Every variable a `[restore]` needs is
there.

`newgit env [instance]` prints it, one `export NAME=value` line per variable
with the declaration it came from, so a destructive hook's inputs can be read
instead of discovered by running it:

```
export DATABASE_URL=postgres://...:5434/feat-x # db [exports]
export DB_PORT=5434                            # db [ports.pg]
export DB_TOKEN=tok_123                        # db [actions.mint] captures
export NEWGIT_BRANCH=feature/x                 # newgit
export NEWGIT_WORKSPACE=/Users/.../feature-x   # newgit
```

It is the same assembly the hooks use, not a reconstruction of it, and it is
valid shell: `eval "$(newgit env)"` sets and exports every variable, so the
programs that shell starts see them as a hook would. A name a shell cannot
assign (`NEXT-PUBLIC-URL`) is listed commented out rather than dropped:
newgit sets it for the hook's `sh`, but whether the programs that `sh`
starts see it depends on the shell (bash passes it on, dash drops it), so
use names a shell can assign. One case it cannot show in advance: during an
`undo`, a `recompute` restore that captures a new value hands it to the
`[restore]` hooks after it in the same undo. Lines are sorted by name.
Values are not redacted, only single-quoted where the shell needs it: a
credential a resource exports appears in plain text, exactly as a hook
receives it. What it leaves out is the environment of whoever runs newgit,
which every command inherits underneath these variables. The command itself
— the other half of "what is this about to do" — is `newgit action
<resource>.<action> --dry-run`.

Note that this is the opposite shape to `{{...}}` substitution, where scope
genuinely differs per site (see *Template variables*). The environment does
not vary: there is one environment, and every command gets all of it.

Trackers contribute no environment; they place files. Loading `.env`-style
files is command-run policy, not a tracker feature. A `[[render]]` gets no
environment either — it writes a file, and nothing hands a file an
environment; it reads the same values through `{{...}}` instead.

**A name has exactly one owner.** Three things declare an environment
variable — an `[exports]` key, an action's `captures` entry, and a port's
`env` — and the same name appearing in two of them is a graph problem,
reported by `newgit resource list` and `newgit render --check`, and refused
by `spawn`, `run`, `env`, `action`, `start`, `checkpoint`, `undo`, `merge`,
and `resource rebind`, like a missing dependency or a cycle:

```
environment variable `EXPO_URL` is declared more than once (`metro` [exports],
`supabase` [exports]); a name may have only one owner — rename all but one,
and compose it elsewhere with `{{exports.EXPO_URL}}`
```

There is no shadowing rule to learn because there is nothing to shadow. The
one deliberate overlap is a `captures` entry naming its *own* resource's
`[exports]` key: the export holds the value the definition can state up
front, and the action overwrites it with the one that did not exist until it
ran. The owner is the same resource either way.

Every name starting with `NEWGIT_` is reserved, so a resource declaring one
is reported too. newgit sets `NEWGIT_BRANCH` and `NEWGIT_WORKSPACE` for every
command it runs, and `NEWGIT_LOCKED` for a hook run under an instance's lock:
a declaration of one could never reach the process. Others it obeys, such as
`NEWGIT_KEYS_URL` and `NEWGIT_IDENTITY` (see *Encrypted trackers*): an export
of one would change whose keys a `newgit` run inside `newgit run` encrypts
to.

Every command that changes an instance (`spawn`, `action`, `stop`, `start`,
`checkpoint`, `undo`, `merge`, every `tracker` command that changes an
instance, `resource rebind`, `resource remove --force`, a push from its
workspace, `remove`, `cleanup`) holds that
instance's lock, `.newgit/local/locks/<slug>.lock`, from start to finish,
so two of them on one instance run one after the other rather than over
each other; the second says it is waiting. A hook it runs gets
`NEWGIT_LOCKED`, a comma-separated list of `<slug>:<token>`, one entry per
lock held by that command or by one it was itself started from. A `newgit`
started from such a hook that would need one of those locks — a
`[checkpoint] command` running `newgit checkpoint` on its own instance, or
on another instance whose hook comes back to this one — refuses at once and
says so, instead of waiting for its own ancestor forever. The token is
written into the lock file when the lock is taken and cleared when it is
let go, so a process that outlives the command which started it (a dev
server) carries a token that matches nothing, and waits like any other
command. Not caught: two independent commands whose hooks each run
`newgit` on the other's instance; both wait until one is interrupted.
`newgit run` holds no lock and does not set it.

A lock file is left in place when its lock is let go, and `cleanup` deletes
those of instances with no record. Records are written to a temporary file
beside them and renamed into place; a command killed between the two can
leave a `.<random>.tmp` file there, which nothing reads and which is safe
to delete.

This is why the starter templates do not ship conventional names like `PORT`
or `DATABASE_URL`. Two services in one project cannot both publish `PORT`,
so `newgit resource add web --template process` writes `WEB_PORT` and
`WEB_URL`, naming them after the resource. Rename them if you have one
service and your tool insists on `PORT` — the generated file says so.

The database templates (`postgres`, `compose`, `command-snapshot`,
`command-snapshot-migrations`) get the conventional name by the same
rule rather than by an exception: they export `<NAME>_URL`, and their
first line says to add them as `database`, which makes it `DATABASE_URL`
(and the port `DATABASE_PORT`), the variable most frameworks already
read. `compose` also exports `COMPOSE_PROJECT_NAME`, a name Compose itself
reads, so every `docker compose` run through `newgit run` reaches the
instance's own stack; a project has one Compose project, so it has one
resource from that template.

---

## Export — `export` in a tracker's definition

Somewhere `newgit export --remote <name>` pushes: an ordinary Git
repository, usually a GitHub mirror, that receives the trackers' `main`s
composed into one history. Real authors, dates, and messages, so the result
is an ordinary repository that `git clone`, `gh`, and GitHub's UI read like
any other. Where a tracker ships is its own definition's to say, with
`export`; definitions live in `access`, so widening where something ships
takes an owner's merge.

```toml
# .newgit/trackers/root.toml — the project's mirror
export = { url = "github.com/acme/widget", branches = true }

# .newgit/trackers/web.toml — carved out of root, so it ships inside root's
# mirror (`newgit tracker create web --git --path apps/web` writes this)
export = "inherit"

# .newgit/trackers/lib.toml — inside the mirror, and on its own
export = ["inherit", "github.com/acme/lib"]

# .newgit/trackers/runtime-env.toml — no `export`: it never ships
```

An entry is one of:

- **`"inherit"`**: wherever the parent ships — one place, several, or none.
  The parent is the tracker that defines this one: root, for what
  `.newgit/trackers/` holds; `t3code`, for what `t3code`'s own
  `.newgit/trackers/` holds. Root has no parent, so it cannot inherit.
- **A URL**, or **a table** with `url` and these keys, declaring a target
  rooted at this tracker:

| key | type | required | default | meaning |
| --- | --- | --- | --- | --- |
| `url` | string | yes | — | where to push. `<host>/<path>` (`github.com/acme/widget`) means `https://<host>/<path>.git`; anything else (an `https://` or `git@` URL, a path) is used as written. A bare `acme/widget` is refused, since it could be a directory. Pushed with plain `git push`, so your own Git credentials apply (`gh auth setup-git` sets them up for GitHub). |
| `branch` | string | no | `main` | the branch the export is pushed to. |
| `branches` | bool | no | `false` | also export each instance's branch when its workspace pushes work in a tracker the target ships, so a pull request can be opened against the target (see below). |
| `name` | string | no | the repository's name | the target's name: `--remote` takes it, and it is the target's remote in each workspace, so it may not be `origin`. `github.com/acme/widget` is `widget`. |

What ships fails closed. A target ships the tracker declaring it and every
tracker below it that inherits its export, all the way up; nothing else. A
target root declares is the project's own view, so `export` on root alone
mirrors the project's code and its `.newgit/` (config, resources, scripts)
without `.newgit/trackers/`, and `export = "inherit"` on `access` mirrors the
definitions too. A target declared by any other tracker is rooted at it (see
*Rooted at a tracker*). Its options (`branch`, `branches`, `name`) live
where its URL is declared: a tracker that inherits shares that one target,
so it has none of its own, and two targets declared by one tracker show the
same trackers. One repository is one target, so declaring a URL twice is
refused; ship inside it with `"inherit"`.

A path owned by a tracker that does not ship stays out of every exported
commit, with its pin and its history, and a commit that only moved its pin
is not exported at all. A tracker that inherits a target whose declaring
tracker's audience is wider than its own (and it is not `public`) refuses
the export, naming it, rather than send it past its audience; `tracker
create --git --path` writes no `export` for such a tracker, and says so. A
commit the target does not have yet that adds a path a tracker outside Git
owns, such as a `.env` committed before it was tracked and never exported,
refuses the whole export before anything is pushed, and says the way out.
What the target already has (asked of it at each push, never remembered)
is published, so it is not judged again.

The export is composed from each tracker's `main`: on a newgit remote, the
remote's; otherwise this project's. Work committed in the project root
reaches `main` with `newgit merge main`, and the export says when it is
leaving such work behind. Composing is deterministic. Exporting again
fast-forwards the target, and while every tracker that ever touched a commit
ships, its id is the original's. Dropping a tracker from the set (or a
target that already has history of its own) rebuilds commits under new ids,
and the push is refused until `--force` replaces the branch. `--dry-run`
composes and checks but pushes nothing.

A pull request merged on the target, or anything else pushed straight to
its branch, comes back before the push. When the target's branch is ahead
of the export, the project root's branch fast-forwards to it and merges into
`main`, as `git pull` then `newgit merge main` there would, and the export
pushes what results. That works while the target's commits are the
project's: the project root has no commits of its own, and the target ships
every tracker those commits touch. Otherwise the export refuses and says how
to bring them in by hand. `--dry-run` says how many commits would come in;
`--force` replaces the branch instead.

`newgit pull --remote <target>` brings them in explicitly, and also when the
export could not: commits that came from here are recognised (by id, by the
note on each exported commit, or by a canonical id), and the rest come into
the project root as ordinary work, with the files of every tracker the
target withholds put back as their parent had them. A commit that touches a
withheld tracker's mount, or adds a file a tracker outside Git owns, is
refused. `newgit merge main` publishes what came in.

A target rewritten since this machine last exported to it (force-pushed, a
secret purged there) is not merged with what the tracker has, as `git
pull` would: that keeps the removed commits for the next export to push
again. Plain `pull --remote` refuses instead, and so does every push to the
target that would carry one of them: `main`'s export (`--dry-run` and the
one a push makes too), an instance's branch, and a tag. Each says how many
commits the rewrite removed and names `newgit pull --remote <target>
--force`; a rewind (the commit dropped, nothing added) counts, and so does
a branch deleted there, which only `--force --republish` makes again. A
tag pushed with `main` is not pushed to a target `main`'s export was
refused on. `export --remote --force` replaces
the branch (leased on the commit it checked), but refuses first when that
would put back commits the rewrite removed, naming how many, unless
`--republish` is given. The check stands on this machine's record of what
it pushed there: with no record, or a record older than another machine's
export ([#473](https://github.com/Spheroman/newgit/issues/473)), a rewrite
cannot be told from a target behind or with history of its own, so it is
not refused; a refused push then names `pull --remote <target> --force
--dry-run` before `pull --remote` or `--force`.
`newgit pull --remote <target> --force` follows the rewrite, for a target
rooted at a tracker: the tracker's line is reset to the target's, as `git
reset --hard` would, and the project root's pin moves to it; `newgit merge
main` publishes it, replacing the old line on the remote. It lists every
commit only the old line had, and each instance that still holds one, and
this machine then refuses to carry them onward from the tracker's line: a
merge, a send to the remote (a checkpoint's sync too), or a push to an
export target that lacks them. It refuses while the project root has work
of its own on the old line, which moving its pin would discard. A later
reset onto a line holding commits an earlier one dropped says so and stops
refusing them. Plain `pull --remote` from a second target that still has
a dropped commit is refused too. An instance with nothing of its own on
the old line follows on `newgit pull`. Not undone: the project's own history, whose older
commits still pin the old line (so the remote's copy of it, its Git
endpoint, `newgit clone`, and project tags still have them, and a target of
the project's view that never had that history is refused), and copies
others already fetched. `--dry-run` says all of it and moves nothing; it
writes only the target's fetched branch and each instance's workspace as a
pull reads it.

On a linked project the same thing happens on the remote when the target's
repository has the webhook (`docs/design/remote.md`, *The GitHub webhook*; on
`newgit serve`, `docs/design/serve.md`, decision 11, which also exports),
and the project root takes it with `git pull`: its `origin` is the remote's
Git endpoint, set by `newgit remote add` and, for a project linked earlier,
the next time newgit syncs the project root.

`git push` works there too, from any directory of the project root: pushing
its branch does what `newgit merge main` and then `newgit export --remote
<target>` do by hand, for each target whose view of `main` moved since the
last export, each getting only its own trackers. So one push with changes in
root and under a mount updates a mirror and a rooted target together. A
refused merge fails the push, with its own message, and nothing is exported.
A merge that landed stays: if an export then fails, the push fails, saying
which `newgit export --remote <target>` to rerun, and `git push` again retries
it. A push does not pull, so a target that is ahead fails with the `newgit
pull --remote` to run. Any other branch is refused: spawn an instance.

A tag pushed with it (`git push origin main v1.0`) is made on the remote,
then on the target root declares, at its view of the commit. A target
declared by any other tracker gets no tags: it is that tracker's own
history, with versions of its own, and a tag never moves. A tag pushed from
a workspace is refused: tag from the project root once the work is on
`main`.

### Rooted at a tracker

```toml
# .newgit/trackers/t3code.toml
export = { url = "github.com/Spheroman/t3code", branch = "newgit", branches = true }

# t3code's own .newgit/trackers/repos.toml: ships inside t3code's
export = "inherit"
```

The export is the tracker's own `main`, composed rooted at it, so its files
sit at the top. While it mounts no tracker in Git, that is its history as it
is: a tracker imported with `newgit tracker create t3code --git --mount
apps/t3code --from <url>` exports as a no-op fast-forward of where it came
from, and commits made here go out as the tracker commits they were split
into. A tracker it mounts ships with it when that tracker inherits its
export; one that does not is left out. A tracker mounted inside it but
defined elsewhere could never inherit its export, so the export is refused,
naming it, rather than lose its files. With `branches = true` each
instance's branch of the tracker is pushed, and `gh` resolves to the target
when the instance's work touched that tracker.

A pull request merged there comes back with `newgit pull --remote <target>`:
the tracker's `main` fast-forwards to it (or really merges it, when `main`
moved here too), then its pin in the project root moves, in one commit on
top, whatever the new commits' dates. Plain `newgit pull` (and `newgit
pull <tracker>`) takes it too, anywhere, as the first step of updating that
tracker, one more fetch per tracker with a rooted target: the pin moves on
the branch it ran on, and the tracker's `main` only when that merges. A
target that can't be reached, conflicts, or adds a file of a tracker
outside Git leaves that tracker and the trackers below it where they were,
and the rest still move. A pin holding commits of this instance's own is
listed as diverged and does not take its target either, until `newgit
merge` lands that work. An export finding the target ahead says to pull
rather than pulling by itself, or, after a plain pull in the project root,
to `newgit merge main`.

The merge is newgit's (`newgit <newgit@localhost>`, as is an endpoint's
`Merge main from github`), dated as the parent committed last, and never
signed, so two instances pulling the same two diverged tips make the same
commit and merging both lands one merge. Unsigned, it is rejected by an
export target that requires signed commits: an export carrying it fails
there ([#443](https://github.com/Spheroman/newgit/issues/443)).

A force-pushed target is not merged with the line the tracker already has:
plain `pull --remote` refuses, since merging keeps the commits the
force-push removed for the next export to push again, and names `newgit
pull --remote <target> --force`, which resets the tracker's line to the
target's (above). Reverting the change in an instance and merging it keeps
it out of the tip only.

### Pull requests from a workspace: `branches = true`

On a newgit remote a workspace's `origin` is the newgit endpoint, which `gh`
cannot map to a GitHub repository. A target with `branches = true` fills
that gap:

- **A push from a workspace exports the instance's branch** to the
  target as it sees it (the same trackers as its `main`) when the work
  changed a tracker the target ships, after the push
  itself has succeeded. A failure there is a warning in the push's output,
  not a failed push; `newgit export <instance> --remote <target>` exports
  the branch again as last pushed. A force-push follows a force-push, over
  what newgit last pushed there only (below).
- **The branch there is the target's `main` plus the instance's own
  commits**, whichever of the two was exported first. One whose commits were
  built on a copy of what the target's `main` holds (exported by a newgit
  from before that held) is replaced at its next push, and the push says so.
  Only while the target holds exactly what newgit last pushed there, by
  newgit's own record in the project repo (never the workspace's
  `refs/remotes/<target>/<branch>`, which a `git fetch` rewrites): a commit
  someone else pushed there is not thrown away, and the export is refused
  instead. Refused too when there is no record (the refusal says so: look at
  the branch there before forcing), or when the target's trackers changed
  since. A force-push from the workspace replaces the branch over that
  record too, and is refused without one. A branch deleted there is pushed
  again. `newgit export <instance> --remote <target> --force` is the one way
  to replace the branch whatever it holds.
- **On a newgit remote, the target is a remote in every workspace**, named
  after it, and `gh` resolves (`gh-resolved = base`) the target the
  instance's work belongs to: the one that ships a tracker the work touched.
  `refs/remotes/<target>/<branch>` is set to the commit the target really
  holds. A non-interactive `gh pr create` finds the branch only when that ref
  is `HEAD`. That is true when the target ships every tracker the branch's
  history touches, and then the push says `gh pr create` works as is.
  Otherwise the commits there are rebuilt without the withheld trackers, and
  the push says to run `gh pr create --head <branch>`.
- **Work that belongs to several targets goes to each, and `gh` resolves
  none of them.** Only the targets that ship a tracker the work touched get
  the branch. When more than one does, the push names the command to run for
  each: `gh pr create -R <repo> --head <branch>`, `<repo>` being the
  target's `url` (`gh` takes `github.com/<owner>/<repo>` as it is). Before any work, and when no target ships a tracker the
  work touched, no target takes the branch (it would be the target's `main`
  again, and a pull request of it empty), and `gh` resolves the target only
  if it is the sole one. A dropped tracker whose branch is something root's
  `main`, or the instance's base, already pins (a nested one through its
  parent's pin) is not work; one changed and then dropped (`tracker
  drop` keeps the history) still is. A target that already holds the branch
  from an earlier push gets it again however the work changed, while what is
  there is not inside the branch about to go there, so a reset and
  force-push takes the discarded work off it too; the push then says it is
  no place for a pull request. Once it is inside (merged, or a branch of
  nothing), it is left as it is.
- **Pushing to the target's remote directly is refused**, naming `git push
  origin`: it would skip the checkpoint and could carry trackers the target
  withholds.

Without a newgit remote, a workspace's `origin` is already the real
repository; `branches = true` still exports a pushed branch as above, but
adds no remote.

---

## Project — `.newgit/config.toml`

Written by `newgit init`.

| key | type | required | default | meaning |
| --- | --- | --- | --- | --- |
| `project.name` | string | yes | the repository directory name | used in the default workspace root. |
| `project.source` | string | yes | detected | `git`, or `jj` for a jj repository colocated with Git. newgit drives source through Git either way, and refuses a jj repository with no `.git`. |
| `workspace.root` | string | no | `~/.newgit/workspaces/<name>-<hash>/` | where workspaces are materialized. `~` expands. Omitted from the generated file so a committed config never bakes in one user's absolute paths. |
| `remote.url` | string | yes, in `[remote]` | — | the newgit remote, e.g. `https://newgit.dev`. Must be `https://`, except `http://localhost` and `http://127.0.0.1` for a local `wrangler dev`. Written by `newgit remote add`. |
| `remote.project` | string | yes, to link | — | the project on the remote, `<owner>/<name>`. Without it the project is not linked: newgit acts as if there were no `[remote]`. Written by `newgit remote add`. |

A committed `[remote]` travels with the repository, so `newgit init` in a
clone of a project's mirror asks that remote what to do. Logged in and a
member, it joins: root's history and pinned snapshots are fetched, the
composed `main` checked out, and `origin` pointed at the remote, as `newgit
clone` leaves things. Uncommitted changes, or commits `main` does not contain,
stop it before anything moves, unless they are on the clone's own `origin`:
that is the mirror ahead of the project, which it joins anyway and reports.
Not logged in, it stops and says to run `newgit login`. Anyone else gets a
local copy marked not linked, which `newgit remote show` says. It acts as a
project with no remote: `newgit merge` stays local, `git push` goes to
`origin`, and `newgit export --remote` refuses. `newgit init` joins it once
they are a member.

Your own settings live in `~/.newgit/config.toml`, which newgit never
writes. The one it reads is your default tracker per role, which beats the
role's `priority` when you spawn. `<project>` is the `[project] name`:

```toml
[projects.<project>.roles]
db = "staging-db"
```
