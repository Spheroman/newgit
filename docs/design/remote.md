# The newgit remote

*Where attempts go when they leave the machine they were made on: a Worker
on Cloudflare, with Artifacts holding the history and Sandboxes for previews.*

---

## Purpose

v1 is local. Every branch instance, tracker, and checkpoint lives in one
machine's `.newgit/`. The remote is what lets an attempt travel.

Agents are cheap enough that the working loop is: send an agent off, ignore
it until it hands back work, then merge it or throw it away and retry with a
better prompt. So **attempts have to be cheap to start, cheap to throw away,
and fast to review** — and an attempt is more than its diff. It is source
*plus* the environment it ran in: env files, a database, installed
dependencies, running services.

> **Spawn any attempt anywhere and it comes up running.** A checkpoint made by
> an agent — in the cloud or on someone's laptop — can be spawned on your
> machine, or opened as a live preview from a link, with its database and
> *your* keys. Review several side by side, merge one, and tear the rest down
> completely.

Trackers and `spawn --from-checkpoint` are the core. The remote is how
checkpoints and tracker content travel; previews are how a human tries an
attempt without spawning it.

**Agents run newgit; humans get a window.** Every operation is a CLI
command, and the goal is machine-readable output (`--json`) on every one;
today `spawn`, `whoami`, `remote add|show|delete`, `members list`, `stop`,
and `start` have it, and `status`, `merge`, `checkpoint`, `clone`, `login`,
and `logout`, among others, do not ([#165] proposes one `--json`
contract). The web UI is a window for humans and never the only way to do
anything.

---

## Status (2026-10-28)

> **2026-11-09:** [`newgit serve`](serve.md) answers this same API as one
> binary, with repos on local disk and state in SQLite, and is several times
> faster. What follows is the Worker, which still runs newgit.dev. Since
> #414 `serve` also has the GitHub webhook and exports to mirrors itself,
> differently in two ways said below (*The GitHub webhook*): whose work a
> mirror's commit is is read from its content, and the export is the
> server's own job, not the client's (serve.md, decision 11).

Deployed at `newgit.dev`: the Worker (`remote/`, TypeScript), its Durable
Objects, the Git endpoint's container, and Artifacts.
`.github/workflows/deploy-remote.yml` deploys it after CI passes on
`main`, or by hand from the Actions tab. newgit itself is developed on it:
this repository is `spheroman/newgit` on newgit.dev, and GitHub's
`Spheroman/newgit` is its export target, declared by `export` in root's
definition (`.newgit/trackers/root.toml`).

**Built, and run live:**

- `git push` in a linked project root: `newgit merge main`, then an export
  to each target whose trackers changed ([trackers.md](trackers.md),
  *Settled while building (2026-11-05)*).
- A GitHub webhook that lands what is merged on a mirror on `main`
  (*The GitHub webhook*).
- Tags: `git push origin <tag>` in a linked project root, or a tag made on
  a mirror, names a root commit on `main`; the Git endpoint serves it as
  `refs/tags/<name>` for each reader ([trackers.md](trackers.md), *A tag is
  a frozen list*).
- GitHub login (device flow), project members, and a recorded,
  individually revocable token for every login, agent, and instance.
- Open to any GitHub account (`ALLOWED_LOGINS = "*"`, since 2026-11-02),
  with guardrails: at most `PROJECTS_PER_LOGIN` projects per login,
  `BLOCKED_LOGINS` shut out, and `ADMIN_LOGINS` able to delete any project.
- A spend kill switch: an hourly cron pauses the remote for everyone but
  its admins while the last 7 days' bill is over `SPEND_LIMIT_WEEKLY_USD`.
- `newgit remote add`: a project as `<owner>/<name>`, one Artifacts repo per
  tracker in Git, seeded with its history; branch `main`. `--project
  <you>/<name>` creates it as a bare name would, and `remote add --url
  <other>` on a linked project moves it (*Moving a project between
  remotes*). `newgit remote show [--json]` names the project and its members.
- `newgit members add|remove <login>` (the owner, from a login) and
  `members list [--json]`.
- `spawn` (starts root's fork in the background, nothing else), checkpoint
  and `git push` (split into trackers; only changed trackers are forked), `newgit merge` (every tracker on the
  branch moves together, or none does).
- The Git endpoint: `git clone https://newgit.dev/<owner>/<name>.git` with
  plain Git, each reader's view composed from the trackers they may read,
  with canonical-id notes on rebuilt commits.
- `newgit clone`: root's whole history and the commits it pins, with each
  mounted tracker's history on demand (`--full` fetches them all), and
  `spawn --from-checkpoint` with the spawner's own per-user trackers.
- Private instances (`spawn --private`), hidden from everyone until merged.
- `newgit remote delete <owner>/<name>`: the owner deletes the project —
  every token pinned to it revoked first, then every repo under its prefix,
  then its record — so the name can be linked again from scratch.
- The site: the landing page at `/` and the wiki under `/docs`, read from
  trackers at their trunk and named by `SITE` in `wrangler.jsonc`
  (`remote/src/site.ts`). The look is newgit.dev's `site`, a `project-devs`
  tracker outside Git: `remote/site/index.html` is the landing page and
  `remote/site/page.html` the template every wiki page is poured into, so
  neither is ever committed and naming them in the config is what publishes
  them. The words are root's Markdown in `docs/wiki/`, open source and
  reviewed with the code: `<page>.md` is `/docs/<page>`, `README.md` is
  `/docs`, and `_sidebar.md` is the sidebar. Links are written file to file
  for GitHub, so the directory reads the same there; the Worker turns ones
  between pages into `/docs/…` and the rest into GitHub links. A merged pull
  request reaches root's `main` here through the webhook, and the wiki with
  it. Nothing else in either tracker is served. A change goes live with `newgit tracker merge site`, within
  a minute (the edge caches it), with no deploy. A shared tracker outside Git
  stored on the remote (`storage = "remote"`) has its `main` there as the
  repo's branch `main`, as a tracker in Git does, and the site reads it.
  `newgit tracker merge` pushes it before moving `main` here, and fails
  whole if the push does, so merging such a tracker needs a login and the
  network. A checkpoint's sync carries only pins and instance branches
  (`refs/trackers/<tracker>/…`), so a tracker never merged serves nothing
  and `/` redirects to the GitHub repository. Nothing reads that `main`
  back into another machine yet: `tracker pull` there still takes its own.
- GitHub export (0.6.0): `newgit export --remote <NAME>` pushes the
  trackers' `main`s, history and all, to the target a tracker's `export`
  declares, with every tracker that inherits it (`export = "inherit"`);
  `--dry-run` composes and checks without
  pushing, and `--force` replaces the target branch. When the target is
  ahead with the project's own commits (a pull request merged on GitHub),
  the export brings them in first instead of refusing. A target with
  `branches = true` also receives an instance's branch on each workspace
  push whose work changed a tracker it ships, so `git push` then `gh pr
  create` opens a real pull request on a newgit remote. Definitions:
  [definitions.md](../../crates/newgit/reference/definitions.md), *Export*.

**Not built yet** (more in *What's Next*):

- Overlap reporting between live instances.
- Previews, environment snapshots, and CI on push.
- The web UI.
- Forge features: reviews, issues, checks, releases. Pull requests (`newgit
  pr create|checkout|list`) are on `newgit serve` only ([serve.md](serve.md),
  decision 8).
- CLI commands for things the API already does: by-hand agent tokens
  (create, list, revoke), and creating branches or changing the default one.
- Resources that depend on a role. (Merge stacking by tracker, `merge
  --only`, was dropped on 2026-11-04: with root's history as the view's
  shape, a partial merge would be a cherry-pick with new ids. See
  [trackers.md](trackers.md), *`--only` is dropped*.)

---

## What Cloudflare gives us

Facts from the docs (2026-10), because the design leans on each one.

### Artifacts

- **Repos are cheap and programmatic.** Create, fork, import, delete from a
  Worker binding, the REST API, or Wrangler. The docs recommend one repo per
  agent, session, or task.
- **Each repo is a plain Git smart-HTTP remote**:
  `https://<account>.artifacts.cloudflare.net/git/<namespace>/<repo>.git`.
  Clone/fetch over protocol v1/v2; push over v1. No `filter`, so no partial
  clone.
- **Auth is a repo-scoped token**, `read` or `write`, with a TTL. **No branch-
  or path-level permissions exist.**
- **The Worker binding reads, it does not write.** No ref-update, commit, or
  merge API. Writes are `git push`, from a real Git client or isomorphic-git
  in a Worker.
- **A Worker's binding is pinned to one namespace** in its Wrangler config.
- **Events:** per-repo `pushed` (via Queues event subscriptions, REST API
  only); account-level create/fork/delete.
- **Limits:** 1 GB per repo, 32 MB per blob, 2,000 requests per 10 s per
  namespace (control plane) and per repo (Git). Names: letters, digits, `.`,
  `_`, `-`.
- **Billing** started 2026-10-14.

### Sandboxes and Containers

- A **Sandbox** is a Linux container driven by a Durable Object. A Worker
  forwards HTTP and WebSocket requests to a port in it, so **the Worker sits
  in front of every preview request** — it is the auth layer by construction.
- **Container snapshots** (public beta) save the container's whole writable
  filesystem — not memory, not running processes. Immutable, up to 20 GB,
  retained 30 days from creation or last restore. **Tied to the image version
  they were taken from.** The pricing page lists no snapshot charge; cost is
  the time a container runs.
- **Previews on their own hostnames** need a domain on the account (wildcard
  DNS + a Worker route). Without one, previews are served under a path, which
  breaks apps that use absolute URLs.
- `@cloudflare/ci` runs CI steps in sandboxes and caches a snapshot of the
  install step keyed by the lockfile.

---

## The Shape

```
 anywhere newgit runs                          Cloudflare
 (laptop, cloud agent's sandbox, CI)           ─────────────────────────────────────────────
 newgit CLI ── HTTPS + newgit token ─────────► Worker  (API; later the web UI and previews)
   remote add / spawn / checkpoint /             │
   merge / clone / spawn --from-checkpoint       ├─► ProjectDO (Durable Object, SQLite)
                                                 │     members, branches (root's ref + index),
 workspace                                       │     instances, forks, checkpoints
   git push ─► outbox ─► checkpoint ─┐           │
   git credential helper ── tokens ──┼──────────►├─► UserDO: each user's recorded tokens
                                     │           │
                                     └─ push ───►├─► Artifacts (one namespace, project-prefixed)
                                                 │     <o>.<p>.t.<tracker>          a tracker
                                                 │     <o>.<p>.t.<tracker>.<login>  per-user tracker
 git clone / git pull ──────────────────────────►│     <o>.<p>.i.<inst>.<tracker>   an instance's fork
   https://newgit.dev/<owner>/<name>.git         │
                                                 └─► Endpoint container (one per project):
                                                       composes each reader's view, serves
                                                       it with `git upload-pack`
```

- **Artifacts** holds every byte of history. It is the only content store.
- **ProjectDO** holds everything *about* history: members, branches,
  instances, which trackers each instance has forked, and checkpoints (its
  tables are in `remote/src/project.ts`). One per project, so concurrent
  writes are serialized. Binding records stay local, in each machine's
  `.newgit/`; a checkpoint records what its instance had bound.
- **The Worker** is the only thing that mints Artifacts tokens, and (once
  previews exist) the only way into a preview. That makes it the place
  audience becomes enforcement.

> **Decision (loud): one Artifacts namespace for all projects, repo names
> prefixed with the project.** A Worker's binding names one namespace in its
> config. Rate limits are per namespace; sharding is a later concern.

---

## Repo Topology

> **Decision (loud): one repo per tracker, and an instance forks only the
> trackers it changes.** A project is `<owner>/<name>`, like GitHub. On the
> remote, Artifacts tokens are repo-scoped, so a permission boundary *must*
> be a repo boundary, and a tracker is the unit audience is declared on
> ([trackers.md](trackers.md), *On the remote*).
>
> [#201] proposes dropping projects as a structure: trackers all the way
> down, rooted at the user, with an instance rooted at whichever tracker it
> spawns at. This topology assumes projects until that is decided.

- `<owner>.<name>.t.<tracker>` — the history of a tracker in Git: one Git branch per
  newgit branch (`main`), the entry in that branch's list. Readable by the
  tracker's audience; written only when it is seeded and by `newgit merge`.
  Also the content of a shared tracker outside Git.
- `<owner>.<name>.t.<tracker>.<login>` — one user's per-user tracker outside Git.
- `<owner>.<name>.i.<instance>.<tracker>` — an instance's fork of one tracker
  in Git, made the first time the instance changes it (*Forks*); its branch is
  `refs/heads/<instance>` and each checkpoint's commit
  `refs/newgit/checkpoints/<id>`. Written only by that instance. Deleted by
  `newgit remove`. A private instance's forks (`newgit spawn --private`) are
  readable only by its owner, and its record and checkpoints are hidden
  from everyone else until its work is merged.
- **Branches** are lists, one commit per tracker in Git. Each tracker's
  head lives in its own Durable Object, named by its path
  (`TrackerDO`, docs/design/anchoring.md, *Step 8*). The project's object
  keeps which trackers a branch has. A landing moves one tracker by
  compare-and-swap, or several in two phases.
- **The Git endpoint**, `https://newgit.dev/<owner>/<name>.git` (or
  `/<owner>/<name>/<path>.git` for a view rooted at the tracker at that path), is what
  `git clone`, `git pull`, and a workspace's `origin` fetch: each branch
  composed, in the project's container, from the trackers the caller may
  read (*The Git endpoint* in [trackers.md](trackers.md#on-the-remote);
  [measured](remote-measurements.md#a-git-endpoint-in-a-container-2026-10-05)).

Real properties, not simulations:

- **An agent cannot move a branch.** Merging is a person's decision; agent
  and instance tokens are refused.
- **An agent cannot read a tracker outside its audience.** The Worker will not
  mint the token, and the endpoint composes nothing it may not read.
- **An agent cannot damage another instance.** Different repos, different
  tokens.

Not provided, and the docs must say so:

- Isolation *within* a machine: agents under one OS user share the credential
  helper. Sandboxes give per-agent identity.
- Hunk-level privacy. Trackers are path-granular.
- Carving does not hide the past: the earlier versions of a narrower tracker in
  Git stay readable in root's history ([trackers.md](trackers.md), *On the
  remote*).

---

## Identity And Tokens

1. **newgit token** — who you are, to the Worker. Signed by the Worker and
   **recorded** in a Durable Object per user (`UserDO`); a token is good only
   while its record says so, so any one token can be revoked without logging
   anyone else out.
2. **Artifacts repo token** — what one repo lets you do, for minutes. Minted
   by the Worker on demand, never stored.

Identity is the GitHub login (`newgit login`, GitHub's device flow, like
`gh`), so `audience = "user:jack"` means GitHub user `jack`. Membership
(`project-devs`) is a list in ProjectDO: `newgit members add <login>`,
which only the project's owner may run, and only from their login (an
agent's or instance's token is refused). The creator is the first member
and cannot be removed.

This list is also who an encrypted tracker is encrypted to (#338): clients
encrypt to the members it names, by the keys GitHub publishes for them. So
the remote is the membership authority for encryption too. It cannot read
encrypted content, but it could add a login whose keys would then become
recipients of the next capture, which is why clients print every recipient
by key fingerprint whenever the set changes. It also serves the tracker
definitions (through `access`), and a definition decides whether a path is
encrypted at all: one turned `public`, or into a tracker in Git, or a new
`public` tracker over an encrypted path, would have the next capture stored
in plaintext. Clients hold that back only where they can tell: a machine
that has held a path's encrypted content refuses to capture or send it
unencrypted until `newgit tracker allow-plaintext <path>` is run there (a
confirmation, which an agent in the workspace can give too, not a
boundary; it knows paths, so the same content copied or moved to another
path is not held back), and a machine that never held it has nothing to
compare against.

**Who may use it (decided).** Who may use a remote at all is the Worker's
`ALLOWED_LOGINS` secret: GitHub logins separated by commas or whitespace, or
`*` for anyone. Unset admits no one, so a deployment that forgot it is
closed, not open to every GitHub account. It is checked at login and on
every request after, so taking a login off the list shuts out the tokens it
already holds, its agents' and instances' included, and the Git endpoint
with them. Repo passwords already minted for it still work at Artifacts
until they expire (≤ 15 min). Changing it is `wrangler secret put
ALLOWED_LOGINS`; no deploy is needed. Being on the list grants nothing in
any project: membership still decides that, and adding a member who is not
on the list gives them nothing until they are.

newgit.dev runs with `*`, so three more secrets, in the same format and
changed the same way, keep an open remote affordable and cleanable:

- `BLOCKED_LOGINS`: shut out even under `*`, checked on every request, so
  it cuts off an abuser's tokens as removing them from the list would.
- `PROJECTS_PER_LOGIN`: how many projects one login may own (unset is 5).
  Counted in that login's UserDO when a project is created and released
  when it is deleted; projects made before the count existed are not in it.
- `ADMIN_LOGINS`: the operators. They are not capped, and may delete any
  project, member or not, which is the only takedown there is.

Nothing caps instances, forks, or storage within a project yet; the cap on
projects bounds the number of Git endpoint containers and repos per login,
not their size.

**The spend kill switch (decided).** Cloudflare has no hard spending cap,
only a budget alert that emails. So the remote keeps its own: an hourly cron
(`src/budget.ts`) reads the account's bill from the Billable Usage API,
sums `ContractedCost` (what is billed beyond the plan's included usage, not
the $5 plan itself) over today and the 6 days before it, and while that is
over `SPEND_LIMIT_WEEKLY_USD` (unset is $10) the remote is *paused*: every
request from anyone not in `ADMIN_LOGINS` is a 503 that says how much was
spent against what budget. A rolling window means it reopens on its own as
the expensive days age out; raising the budget reopens it at the next check.
The state lives in one `BudgetDO`, and each isolate caches it for 30 s.

- It needs `BILLING_TOKEN`, an API token with *Account → Billing → Read*;
  without one the switch is off. A failed read changes nothing.
- It lags. Cloudflare processes usage daily, so the switch trips about a day
  after the line is crossed, and storage already held keeps costing while
  paused. It bounds a runaway, it does not stop at the cent.
- The API selects rows by billing period and returns nothing for a range
  that starts after the period does, so the request reaches back 46 days
  and the window is applied to the rows.

**Every workspace gets its own token, automatically** (decided). Nobody
creates tokens by hand in the normal flow:

- **`spawn` mints it.** Registering an instance with the remote returns a
  token pinned to that project and instance; the CLI keeps it inside the
  workspace's `.git/` (never committed, never pushed), with the URL of the
  remote that minted it beside it (`.git/newgit/token-url`), and the
  credential helper uses it for anything run in that workspace. It is only
  ever sent to that remote, and only while the instance's own binding says
  it is registered there: otherwise newgit acts as the login instead, or
  refuses (*Moving a project between remotes*).
- **It writes its own instance and nothing else:** its fork, its
  checkpoints, its head. Acting as its owner, it reads trunk and uses the
  owner's per-user trackers. It cannot touch another instance (even the same
  owner's), create or remove instances, mint tokens, or manage members.
- **It renews itself** while the instance exists: renewal returns a fresh
  token and revokes the old one, so a long-running agent never hits expiry
  and a copy stolen earlier dies at the next renewal.
- **`newgit remove` revokes it** with the fork.

This is what a sandbox, a cloud agent, or a handed-off workspace carries
*instead of* its owner's login. On the owner's own laptop, agents under the
same OS user can still read the login file (see *Repo Topology*); the
instance token matters wherever a workspace leaves the machine.

| | Login | Instance (automatic) | Agent (by hand) |
|---|---|---|---|
| Created by | `newgit login` | `spawn` | `POST /v1/tokens` (no CLI command yet) |
| Lifetime | 30 days | 7 days, renewed while the instance lives | 7 days by default, at most 30 |
| Writes | everything the user may | its own instance | everything its owner may: in one project if pinned (`project`), else in every project of the owner's |
| Creates tokens, projects, members, instances | yes | **no** | tokens/projects/members **no**; instances yes |
| Revoked by | the user | `newgit remove`, the owner, itself | the owner, itself |

A by-hand agent token is the escape hatch for an agent not tied to one
instance (an orchestrator in CI). Its `project` is optional: a token minted
without one reaches every project its owner may, so pin it unless the agent
really spans projects. Records name the agent either way (`agent` on
instances and checkpoints). Tokens are listed with `GET /v1/tokens` and
revoked with `DELETE /v1/tokens/<id>`; there is no CLI for minting,
listing, or revoking them yet (*What's Next*).

**Revocation is immediate, Git included.** A revoked newgit token is refused
on its next request, and every repo password it was handed is revoked at
Artifacts in the same step (each minted password is recorded against the
token that asked for it). Artifacts refuses a revoked password on the very
next Git request (verified live). The one exception is renewal: the replaced
token's repo passwords are left to expire (≤ 15 min), because renewal is
routine and cancelling them could break a push in flight.

### The credential helper

`spawn` configures a remote workspace's Git to ask newgit for passwords,
for the endpoint's host only (an empty `helper` entry first clears helpers
configured elsewhere, so a global keychain never caches a token):

```
credential.https://newgit.dev.helper =
credential.https://newgit.dev.helper = !newgit credential
credential.https://newgit.dev.useHttpPath = true
```

Git calls `newgit credential get`, and for the endpoint
(`<owner>/<name>.git`) the password is the newgit token itself: the
workspace's own inside a workspace, the login outside one. Nothing else in a workspace talks to
Artifacts with plain Git.

It answers only the remote the project is linked to now, at a protocol
and host that remote named: its URL's (the project root's `origin`), and,
inside a workspace, the endpoint's it gave that instance, while the
instance is registered there. Behind a TLS proxy, or with serve's `--url`
set to another name than clients use, those are different hosts, and each
is this remote's. Nothing
is answered for any other: a helper Git still has for another host (left
behind by a move that did not finish) gets no password, so no remote's
credentials reach another. Inside the workspace of a registered instance
the answer is that instance's own token or nothing, never the login, which
can do far more; an instance registered nowhere yet (one just moved here)
acts as the login until its next checkpoint registers it.

newgit's own Artifacts traffic (seeding, checkpoint pushes, merges,
`clone`, `spawn --from-checkpoint`) does not go through the helper. For
each repo it asks the Worker for a password (`POST
/v1/projects/<o>/<p>/credentials`, naming the repo, or several as `repos`
for one answer each in a single request, and `read` or `write`); the
Worker checks the rules and mints a 15-minute one, and
newgit hands it to that one `git` command as an `http.extraHeader`, in the
environment so it never shows in the process list, with the helper
cleared so nothing caches it. `newgit credential` can still answer for a
repo URL on the remote's own host (asking for write, settling for read) if
someone points Git at it by hand; that needs `useHttpPath`, or Git omits the
repo path. (An Artifacts URL on the Worker is another host, so it is no
longer answered.)

The rules come from the trackers' definitions, which the Worker reads from
each holder's `main` (`access`'s, or the tracker whose tree holds a nested
definition), all of a round's files at once. It keeps what it read, in
memory, under the commit each holder's `main` was at, and reuses it only
while every one is still there. So a changed definition is read on the very
next request: exact, not a time to live.

Who the Worker mints a password for:

| Repo | read | write |
|---|---|---|
| `<o>.<p>.t.<tracker in Git>` | its audience | nobody (seeding; `newgit merge`) |
| `<o>.<p>.t.<tracker outside Git>` | its audience | its audience |
| `<o>.<p>.t.<tracker>.<login>` | `<login>` | `<login>` |
| `<o>.<p>.i.<inst>.<tracker>` | the tracker's audience | the instance owner |

---

## The Push Path

A push from a workspace goes to newgit's outbox, which checkpoints the
instance. On a newgit remote the checkpoint's sync *is* the push: the
instance's work is split into its trackers, every commit it sends checked
for files a tracker outside Git owns (secrets among them), and each changed tracker's branch and the checkpoint's
commit pushed to the instance's fork of it — forked then, the first time.
The push succeeds exactly when that reached the remote. Nothing is forwarded
as one history; the endpoint composes views, and `newgit merge` moves
branches.

### Forks

> **Decision (loud): the remote copies a fork itself; Artifacts' `fork` is
> not used.** Artifacts' fork of Spheroman/t3code (365 MiB, 8,164 commits)
> never finished: it said `FORK_IN_PROGRESS` for over two and a half hours
> ([#144]). Git does finish, with the fetch that steps and retries and the
> push that steps past Artifacts' 64 MiB per-push limit, and the Git
> endpoint's container already runs Git.

`POST /v1/projects/:o/:n/instances/:instance/trackers/:tracker/fork`:

1. A **complete** fork is returned as it is (`200 {instance, tracker, repo,
   remote}`): the instance's work may be on it.
2. Otherwise the route creates the fork as an empty repo, mints a read
   password for the tracker's repo and a write password for the fork (130
   minutes: as long as a copy may run, and a little more), and asks the
   endpoint to copy. The container runs `newgit endpoint-copy`: fetch every
   branch of the tracker into its store, push each into the fork. The copy
   runs in the background, keyed by the fork, like a merge's checks; the
   route answers `202 {"forking": true}` with `Retry-After: 5` until it is
   done, and the client asks again. Then `200`, as in 1.
   **Root's fork is started when the instance is made** (`POST
   /instances`, in the background): nearly every instance changes root,
   and the copy takes seconds, so the first checkpoint finds it made or
   under way rather than starting it.
3. **Whether a fork is complete is recorded in the project's Durable
   Object** (the `forks` table's `complete` column), not in the fork. The
   object already lists each instance's forks, a row there is what the fork
   route, the credentials route, and `newgit remove` read, and the Worker can
   write it in the same step it answers 200; a marker ref would need Git to
   read and a push to write. A fork recorded before the copy finished is
   not handed out: the credentials route says it does not exist yet, and the
   next ask copies again into the same repo. The copy is idempotent — the
   fetch takes only what the store lacks, the push only what the fork lacks
   — so a copy that died part way is finished, not started over.
4. A failed copy answers `502` with Git's error as the container gave it;
   Artifacts refusing a step answers `502` with its code and message.
5. **A fork left stuck by Artifacts' fork**, which this route used before
   and which says `FORK_IN_PROGRESS` forever, is deleted and made empty
   again. A refused delete is answered `502` with Artifacts' error, not
   retried.

Every fork takes this one path, small trackers included. So a small fork
now costs a container wake (about a second from the endpoint's snapshot,
*Measurements*), a fetch and a push of the tracker, and at least one
5-second poll — against 5–22 s for Artifacts' fork of hono (41 MB). The
copy also keeps the tracker's history in the endpoint's store, so a merge's
checks on it afterwards fetch nothing new.

A tracker outside Git the remote has no definition for yet is left out of the
sync instead of failing it, with a warning that names it and quotes why.
That is a new tracker: the remote reads its audience from its definition on
`access`'s `main`, and the push that carries the definition is the one
being checkpointed. The remote answers 404 for it, not 403, because it is
an absence a later checkpoint can fill; a 403 (not a member, not in the
audience) still fails the sync. The record that goes up leaves the tracker
out too, so it never names a rev the remote does not have, and the first
checkpoint after the definition lands brings it. The local record keeps
it, so `undo` on this machine still restores it.

Round trips nothing orders go at once (`crate::concurrent`, six at a
time). Every Git fetch or push is a fresh connection to the remote, about
five round trips before the remote does any work, so one after another
they were most of a push over the internet. A sync checks everything it
would send first (plaintext, stale audiences, dropped commits), then asks
for every fork it needs at once, then every write password in one
`credentials` request (fifty repos a request at most, as the remote takes),
forks' and trackers' outside Git together, then pushes all of them at once;
the checkpoint record goes up last, only after every push landed. Fetching
each tracker's branches for a list (a merge's base, `main` for composing)
goes the same way: each fetch writes its refs under
`refs/newgit/fetching/<pid>-<time>/`, never another fetch's, and when all
have come one transaction of updates alone moves them where they belong,
all or none. Deleting the stages is a second, best-effort transaction:
deletes take `packed-refs.lock`, which a fetch never needed, so a `gc`
holding it leaves them for the next such fetch, which sweeps the stages of
any newgit no longer running. A fetch that fails moves nothing, and its
error is the one that fetch alone gives, a ref in the way included.
`spawn --from-checkpoint` asks the read passwords of every tracker in Git
in one request and fetches them at once; once that source has come, the
trackers outside Git get theirs in one more request and are fetched at
once too, so a spawn that fails never touched this machine's own tracker
refs. What still waits on something stays in order: a fork before its
push, every push before the record, and snapshot fetches, which rewrite the
repo's `shallow` file, one at a time under their lock.

Export targets with `branches = true` ride the same push: the instance's
branch is exported to each target that ships a tracker its work touched,
and to each that holds the branch from an earlier push with commits the
branch no longer has (so a reset reaches it), and to no other (a target it changed nothing of would get a branch of
its `main` again, #495), and
on a newgit remote the target is a workspace remote, the one `gh` resolves
when the work belongs to it alone, so `gh pr create` opens a pull request
there. Work that spans several targets goes to each, `gh` resolves none, and
the push names `gh pr create -R <repo> --head <branch>` for each. The workspace's `refs/remotes/<target>/` holds the commit the target
really has; when the target withholds a tracker the branch touches, those
commits differ, and the push says to use `gh pr create --head <branch>`. A
push straight to the target's own remote is refused, since it would carry
trackers the target withholds.

> **Decision:** in remote mode, newgit's remote is the project's remote;
> GitHub is an export ([trackers.md](trackers.md), *Build order* step 6).
> Keeping GitHub primary puts trunk outside enforced audience.

---

## Spawn From A Checkpoint

```
newgit spawn review-a3 --from-checkpoint fix-login/ckpt_017 [--json]
```

The checkpoint is named `<instance>/<checkpoint>`, the id `newgit
checkpoints` shows where it was made, in the project the current directory
is linked to. It cannot be combined with `--from` or `--private`.

1. **Record:** read the checkpoint from ProjectDO — the list of tracker
   commits it froze, the tracker outside Git revs it bound, its resource states.
2. **Source:** fetch the commit of each tracker in Git from the author's fork of it
   (or the tracker's own repo, where the instance never forked it), compose
   them into the workspace's history, and clone the workspace from the
   store as v1 does. The commit id is the author's. A tracker whose commits
   are here already (one the author did not change) is not fetched; reading
   it is still asked of the remote.
3. **Trackers:** resolve each tracker outside Git for *this* user (below), fetch
   the resolved revs from the tracker repos, project them into the
   workspace.
4. **Resources:** run this machine's `prepare`/`restore` from the same
   definitions. A database restores from the deposit the checkpoint recorded
   (a `db-snapshots` rev). Dependencies install, or clone copy-on-write from
   the install store when the identity matches. Ports are allocated here and
   rendered in.

The undo that finishes the spawn takes its safety checkpoint as every undo
does, of an instance nobody has touched yet, and keeps it on this machine:
syncing it would push every tracker the instance binds for nothing.

The result is a running copy of the attempt, on this machine, with this
user's keys, uncommitted work included. `merge` and `remove` work on it like
any instance.

What travels and what does not:

- **Travels:** source, tracker content the viewer may read, and resource
  *deposits* (they are tracker content).
- **Rebuilt from definitions:** everything resources own locally — installs,
  processes, ports.
- **Handed over, not recreated:** `external` resources (a cloud preview the
  author created) come across as the author's handle; ownership decides what
  this instance's cleanup may touch.
- **Requires** the author to have run newgit and checkpointed to the remote.
  A cloud agent that only pushes a branch gives you source, nothing else.

### Resolving trackers for someone else's checkpoint

| Tracker audience | What the spawner gets |
|---|---|
| `user` (each person has their own) | **the spawner's own** `main` for that tracker |
| `project-devs`, `public` | the checkpoint's exact rev, if the spawner is in the audience |
| `user:<login>` (one named person) | refused unless the spawner is that person — loudly, naming the tracker |

So pulling a teammate's or an agent's attempt runs **their code with your
keys**, and you never receive theirs. Equal content is an equal tree, so
"same content" is a string comparison: if your `runtime-env` content equals
the agent's, the revs are equal.

### Trackers and env keys

No second file. The tracker owns the file (`runtime-env` owns `.env.local`,
holding keys); a resource renders instance values (ports, URLs) into that
same file with `[[render]]`; capture reverses the render so the tracker
holds canonical values. Every spawn, on any machine, renders its own values
back in. Resource exports (`DATABASE_URL`) reach commands through `newgit
run`. Trackers never export env.

---

## Merge

`newgit merge [instance] [--into main]` (the instance is inferred inside a
workspace) runs on the merger's machine. The merge commit is made in the
merger's view, each tracker's files merged by `git merge-tree` (a conflict
moves nothing and names each file's tracker), and split like any other
commit, so a merger's signed merge comes back as itself
([trackers.md](trackers.md), *Checkpoints, merges, and pull*). `newgit merge
main` merges the project root instead, which is how trackers made after
`remote add` reach the remote. On the remote it begins with the index it was
based on and the index it will make. Nothing is locked: another merge may
begin beside it, and whichever lands second finds the list moved and merges
again. The Worker has
the Git endpoint's container (which runs Git) say how each child's pin moves
along that child's history: forward along its `main` needs only root's
maintainers; back, sideways, or off `main` needs the child's, who get a
write password for it. A merge into `main` moves that child's `main` to
catch up; a merge into another branch keeps the child's commit on the
child's branch of that name and moves no child's `main`. Root always needs
its own. Before the new
index is written, the container checks root's pushed commit pins exactly
that, and the merge may finish only with the index it began with.

**Where it lands.** At the finish, once the merge's commits are there to
read, the remote works out the merge's anchor
(docs/design/anchoring.md): the lowest tracker covering every one whose own
files the merge changed. A tracker whose commit moved only pins is not
touched. Only the anchor and the trackers inside it are compared with the
base and land; the trackers above roll up to it afterwards, written by the
Worker (`remote/src/rollup.ts`). So two merges at different anchors do not
wait on each other, and approval is the touched trackers' maintainers', not
root's. The client sends each commit it lands before `begin`: `POST
/v1/projects/<o>/<p>/objects/<tracker>/<commit>`, a thin pack of what the
tracker's repo lacks (judged by what was fetched from it), which the Worker
streams into the repo's receive-pack with the commit's landing ref and a
password of its own that lives a minute. Only a person may send one, for a
tracker in Git they may read, up to 90 MiB. `begin` with `uploaded: true`
then reads the commits, works out the anchor, asks the right maintainers,
answers `writes` (the trackers whose refs the merge may ask to move), and
mints no write password: the Worker moves every ref. A pack too large, or a
remote from before uploads, takes the old way: `begin` hands passwords, and
asks as for a landing at root since it cannot read the commits. A finish
that finds the merge touching more than `begin` saw is refused.

A parent records every change of a child as a commit. A sweep from
`ProjectDO`'s alarm, within the hour of a landing or an upload, rolls up
what nobody has read and clears the landing refs merges leave
(`remote/src/sweep.ts`). A merge's uploads are sent at once, one thread each. `begin` compares the base only for the trackers the merge
moves; root is the finish's to compare. A pin that only follows its tracker's own `main` is the parent's
choice, so its parent's maintainers are asked for that, as root's were
before. A tracker above the anchor counts as touched if any commit the merge adds
to its history changes more than pins, each against its first parent, not
only if the merge's end does: a root file edited and edited back is root's
to approve. The change's own commit in a parent (a client's merge
commit, with the instance's own commits behind it) is kept as the parent's
history when its first parent was really the parent's head and its tree is
that head's with the pin moved; what else it brings passed that check. Kept,
the parent's history descends from the merger's, so their next merge is not
three-way against an old base (seen live when roll-ups wrote their own
commits instead). Otherwise the roll-up writes its own commit. Anything read rolls up first, so a reader never sees a list root's
commit does not pin; a roll-up that fails is served as root's last commit,
marked `behind`. `begin` answers with the `anchor`, and `newgit merge` says
where it landed when that is below root.

Objects first: the client pushes each commit, with passwords minted for that
merge, to a landing ref in its tracker's repo
(`refs/newgit/landing/<commit>`), which nothing reads. The finish is the
merge's one commit point: the branch's list in the project's Durable Object
moves by compare-and-swap on the heads the merge moves, root's always among
them. Only then do the repos' branches follow, after the answer (the merger
does not wait on them), moved by the Worker itself
with a ref-only push (Git's smart HTTP, an empty pack, each update leased on
the value it must hold; `remote/src/refs.ts`): root's branch to root's head
*now*, so two landings following in either order leave it right, and each
child branch the merge asked to move (a child's `main` catching up on a
merge into `main`, or the child's branch of the same name on another).
What cannot follow (a child's `main` moved meanwhile) is logged, and the
landing stands. A commit on root's branch that no list ever named is kept at
`refs/newgit/stray/<commit>` and the branch still follows: the list is the
truth. A finish that ran and was never heard is finished again and says it
landed.

Both checks are answered in the Worker first, from Artifacts' own reads
(`readCommit`, `readTree`; `remote/src/walk.ts`), with no container. An
index is each tracker commit's pins, which always sit at
`.newgit/pins/<name>`, so it is three tree reads per commit. Where a pin
moves is a walk back along every parent from the new pin, which stops below
the old pin's date (less a day, for wrong clocks), as Git's own walk does.
Only a commit the Worker cannot read, or a walk past 200 commits, goes to
the container as below. Artifacts' binding cannot write and has no
`merge-base`, but these checks need neither.

In the container, the begin's ancestry check (`newgit endpoint-ancestry`) fetches every tracker
it looks at, whole, into the container's store, and the first time a large
history is there that takes many minutes (Spheroman/t3code, 365 MiB: about
five minutes in one fetch, over forty when Artifacts drops it and stepping
takes over). The finish's index check (`newgit endpoint-index`) needs root's
history and one commit's pins (*Fetching what a view needs*). Both run in the
background.
The endpoint's Durable Object keys each check by its kind and its plan
without credentials. The first request starts it. Each request waits for it
up to 20 seconds (a request may run as long as its caller stays connected),
so a check that ends by then is answered by the request that asked. Past
that, the request is answered `202 {"checking": true}` with
`Retry-After: 10`; the first
one after gets Git's answer, or the 502 with Git's error, and the answer is
forgotten. An answer nobody collects is dropped after five minutes, and a
check running past 45 minutes counts as failed. The Worker asks with a
credential-free peek first and mints read passwords (for the check's
length, not the usual fifteen minutes) only for a check it starts, so
polling mints nothing. Those passwords go only to the container, never to
the merger, and are recorded against the merger's token like any other, so
revoking it revokes them. The client asks again every ten seconds while it gets
202, says so once a minute, and gives up after an hour; every request is
short. Nothing is held while it does: the merge is remembered for seventy
minutes (past the client's hour, and for a finish asked again after it
lands, which follows again), and its passwords for ten, enough to push. The checks are held in the object's
memory and in `waitUntil`; the polls are what keep the object alive. An
object evicted mid-check forgets it, and the next request starts it again,
against a store that keeps what the first fetched.

#### Joining from a GitHub clone

Most people meet a project on GitHub, and its mirror carries
`.newgit/config.toml` with `[remote]` in it. So `newgit init` in a repository
whose committed config names a remote project asks the remote what to do,
because adopting it as a project of its own would look linked and be a
different history.

- **Not logged in:** it stops before changing anything and says to run
  `newgit login`, then `newgit init` again.
- **A member:** it joins in place, ending where `newgit clone` ends: root's
  whole history, pinned snapshots, the composed default branch checked out,
  `origin` on the endpoint. It runs the clone's own code in a scratch
  repository inside `.git`, then moves the result in, so a refusal or a failed
  fetch leaves nothing behind. The repository's other branches are kept.
- **Work is never lost.** Uncommitted changes (untracked files included), a
  shallow clone, an adopted copy's instances, or commits the composed default
  branch does not contain stop it first, naming them. "Contains" is
  `pull_view`'s recognition, not ancestry, because a mirror withholding a
  tracker has other ids than the view: each export target is composed so its
  commits carry notes, and a commit counts when its id, a note, or a
  `Newgit-Split` trailer ties it to root's history. So does a path the view
  would write over an ignored or untracked file that differs.
- **The mirror being ahead is not local work.** A commit reachable from the
  clone's own `refs/remotes/origin/<branch>` is safe on the mirror: a pull
  request merged there and not landed yet. It joins anyway and says how many,
  and that the webhook lands them or a member runs `newgit pull --remote
  <target>`. `init` does not land them.
- **Not a member, or no such project (403, 404):** it adopts locally as it
  always did, says this copy is not linked, and writes
  `.newgit/local/unlinked`. While that file is there the copy is a project
  with no remote: `newgit merge` stays on this machine, because there is no
  remote for it to move, and `git push` goes to `origin`, so someone's own fork
  works. `newgit remote show` says NOT LINKED, and `remote add` and `members`
  refuse. `newgit export --remote` refuses too: a local adoption's root is the
  mirror's own history, so a forced export would rewrite the mirror's ids.
  Running `newgit init` again joins once that person is a member.
- **Anything else from the remote** (a 5xx, no network) is not an answer, so
  it stops with nothing changed rather than adopt.
- **Already joined,** `newgit init` does nothing and says so. A project is
  joined when its store holds root and `origin` is the endpoint, which a copy
  adopted by a build older than this is not, so that copy joins too.

#### Fetching what a view needs

A view needs root's history, which is its shape, and a child's files at each
commit that history pins, never the child's history. Each deploy starts the
container from a fresh image, and every merge to `main` deploys, so a view
waiting for whole histories cost the first request after every deploy
minutes. So `endpoint-compose` fetches what it needs and no more, and the
container keeps three repositories under `/work`, and a fourth for a fork's
copy:

- **`trackers.git`** holds whole histories: root's, and any tracker a check
  or a pull fetched. Every question about ancestry is asked here.
- **`snapshots.git`** is shallow on purpose: pinned commits, each fetched
  `--depth=1` by id into `refs/snapshots/<tracker>/<commit>`. It never goes
  through `fetch_refs`, which deepens any store it finds shallow. Root is
  never here: its `shallow` file would end root's history at any commit root
  shares with a child.
- **`compose.git`** reads both through alternates and holds what composing
  writes. It never fetches: Git takes an alternate's refs for complete
  history, so a store that fetches must not have a shallow alternate. That is
  why `trackers.git` has none, and why a wrong "not forward" cannot come of
  this: a merge's check never meets a shallow commit.
- **`copies.git`** holds what a fork's copy fetches. A copy Artifacts drops
  comes in bands, shallow until the last one, and in `trackers.git` that
  would hand a merge's check a shallow history. It costs that tracker's
  history twice on disk: a copy of t3code in `copies.git`, and t3code again
  in `trackers.git` if a check needed it.

The ref is the proof a commit is that tracker's. A shallow fetch asks the
remote even for a commit the store already holds, and the remote refuses an
id it lacks, so one tracker's commit cannot pass as another's. A refusal does
not prove the repo lacks a commit, though: a remote may hold it and only serve
what a branch names. So a pin refused by id is settled by fetching that
tracker whole into `trackers.git`, and left out only if no branch reaches it
there either. A pin a repo really lacks therefore costs the first request on
a fresh container that tracker's whole history, once. Any other failure fails
the request rather than cache a view missing a child. One tracker's pins come
in one fetch, halved only when the remote dropped or refused it, so what they
share comes once. Only a branch whose view is not composed yet walks root's
history for pins.

What each costs on a fresh container:

| | Waits | Fetches |
|---|---|---|
| `git fetch`, first | that request | root's whole history, then one shallow fetch per tracker, and a whole tracker whose pin was refused |
| `git fetch`, next, branch unchanged | nothing | nothing |
| index check | background | root's new commits, and the one commit's pins |
| ancestry check, and a copy | background | that tracker's whole history, as it always did: 5 minutes for t3code, over 40 if stepped |

A cold `git fetch` is bounded by root's size plus its pins. For a project whose
large history is a mount, that is about 32 seconds and 113 MB for one pin
(measured from a laptop against the real t3code repo) and, unmeasured, more
for several. Where root itself is the large history, it is what it was:
that request waits for all of it. A request with no response started is cut
off at five minutes (`Network connection lost`, measured twice at 5:07), and a
cold compose of newgit with t3code took longer than that. So `info/refs` sends
its headers at once and its body when the view is ready, and a failure is an
`ERR` line, which Git prints as a `remote error`. The compose carries on if the
client leaves, and the plan's read passwords last an hour.

`newgit clone` works the same way: root whole and each pin `--depth=1`, with
a tracker's history fetched the first time something needs it, or all of it
up front with `--full`. The client's store differs from the three here, and
[trackers.md](trackers.md), *Snapshots*, says why and lists what asks for
history.

A fetch the remote drops (Artifacts fails some whole fetches with an HTTP
500, `expected 'packfile'`) is tried whole twice more, a few seconds apart,
before newgit fetches in bands: the tips at `--depth=2048`, then
`--deepen=2048` (growing to 8192) until nothing is shallow, halving a band
the remote still drops. Each band costs the remote about a minute however
small it is, so the bands are wide. One stepped fetch runs in a store at a
time, since two deepening at once fail with `shallow file has changed since
we read it`; the second waits, then carries on only if the store still needs
it. Git itself rewrites `shallow` too: the `git repack` its auto-maintenance
detaches after a fetch prunes it. So the bands skip auto-maintenance, and a
fetch that meets another Git rewriting `shallow` (that error, or
`shallow.lock` taken) waits and fetches again.

Who may move a tracker is its definition's `maintainers` (`owner`,
`project-devs`, or `user:<login>`; it defaults to the audience). A
definition is itself a file, `.newgit/trackers/<name>.toml`, owned by
`access`, which only the project's owner maintains, so changing who may read
or merge anything is an owner's merge. Governance layers the same way: a
tracker that claims some definitions governs them, resolved on the Worker
from each holder's `main` (`access`'s, or the governing tracker's) before
any credential is minted, whichever branch is in question, so a branch
cannot widen its own audience or maintainers by editing its copy of a
definition. So a tracker created in a merge is not known to the remote
until that merge lands its definition on `main`: until then it has no
policy to read, and the merge admits it by its seeded repo and by whoever
governs its definition file. A merge moves only the trackers the merger's
instance binds; a dropped tracker stays where the branch had it.

**Known hole ([#228]):** nothing checks a *new* claim on a definition file
against that file's current holder, so a tracker handed one definition can
claim `access`'s, and with it every definition in the project, and lock the
owner out. The fix is a check in `loadDefinitions` (and the same rule in the
CLI) that lets delegation only go downward.

**Overlap reporting** *(not built)*: on each push, ProjectDO compares the
paths the instance touched with every other live instance's and reports
overlaps in `newgit status --json` and the web UI. `status` has no `--json`
yet, so that comes first. Pull requests, reviews, checks, and the rest of a
forge are the open *Forge parity with gh* milestone ([#160]–[#181]); their
pages in the browser are the *Web frontend* milestone ([#182]–[#200]).

Undo stays as it is in v1, local only.

---

## Moving a project between remotes

`newgit remote add --url <other>` on a project linked to another remote moves
it there ([#494]): to `newgit serve` from newgit.dev, to a dev remote and
back. `[remote]` names the remote the project is linked to, not the one it is
going to, so the move is careful not to act through it:

- **It reads nothing from the old remote** and changes nothing there. A login
  to the new one is all it needs. Creating the project there publishes the
  project root's history, merged into `main` on this machine as an unlinked
  project's first publication is, never through the old remote's `main`.
- **`<owner>/<name>` that does not exist yet is created when the owner is
  you,** as a bare name is. So the default, the key `[remote]` already names,
  makes the same project on the new remote. Someone else's is refused,
  saying which `--project` would make yours.
- **`origin` and Git's credential config follow.** The project root's
  `origin` is the new endpoint, and newgit's credential helper for every
  other host leaves `.git/config`, in the repository's own config only:
  exactly what newgit wrote. That is its helper, the one empty entry right
  before it, and `useHttpPath` where newgit recorded setting it
  (`newgit.credentialUseHttpPath = <host>`, written when it set one that
  was not there). The other helpers are written back in their order, so a
  helper or empty entry written by hand stays, and so does a `useHttpPath`
  that was there first. One newgit set before it recorded that stays too:
  newgit cannot tell it from a person's, and with no helper beside it, it
  asks nothing of anyone. The rewrite is all or nothing, as Git writes its
  config: the edits go to a copy, which replaces the file through
  `config.lock` (refused while another Git holds it) only if the file is
  still what was read. A step that fails part way leaves the file as it
  was, so a helper written by hand is never lost. Every host the linked
  remote named (as `newgit credential` answers them) keeps its config.
- **Which remote a binding is on is the URL it was made under.** A binding
  records the remote's URL as `[remote]` named it at registration
  (`url`), beside the endpoint the remote reported. The endpoint is not the
  test: behind a TLS proxy, or with `localhost` for `127.0.0.1`, a remote
  names its endpoints otherwise than its URL. A binding that records no
  URL is on no remote (*Bindings from before URLs* below).
- **Instances bound anywhere else are registered nowhere.** Judged from each
  instance's binding, never from what `[remote]` said before, so running
  `remote add` again finishes a move that was interrupted, and `remote
  delete` followed by `remote add --url <other>` moves the instances too.
  The order is what makes it safe to stop anywhere. The tokens go first
  (the workspace's and the evicted copy), since nothing can be sent once
  they are gone. Git's config is next: the workspace's `origin` fetches the
  new endpoint, its credential config names only the new host, and an
  evicted workspace's saved Git config loses the other hosts. The binding
  goes last, kept as `moved_off` in the record, because the binding is what
  lets running `remote add` again finish the move. The next checkpoint
  registers the instance on the new remote, the same retry an instance whose
  registration failed takes. An instance that could not be moved (its
  `.git/config` locked) is named, and `remote add` exits non-zero saying to
  run it again.
- **A token is sent only while two things say it may be.** Every read of a
  workspace token (`RemoteLink`, `newgit credential`, checkpoint sync)
  checks the instance's own binding record: it must be on the remote
  `[remote]` names. The token must also have been minted there. Each one has
  that remote's URL beside it (`.git/newgit/token-url`). Otherwise nothing
  is sent: `newgit credential` and other reads act as the login, and a
  checkpoint refuses to sync, saying the instance is registered on another
  remote and to run `newgit remote add` to move it. So `[remote]` changing
  with no `remote add` on this machine sends nothing to the remote it names
  now. That covers a teammate's commit, an edit by hand, or a `checkout` or
  `undo` restoring an older config. `newgit credential` also answers only
  the linked remote's protocols and hosts. The token is read only after
  the binding and who minted it say it may be sent, and both are read
  again after it: registration elsewhere writes who minted the token, then
  the token, then the binding, so a token read in the middle of that is
  never taken for the one the checks were about.
- **A token that names no remote is never sent, and never stamped.** The
  `remote add` sweep removes it, as it removes a token beside a binding to
  another remote or to none (registration wrote the token and saving the
  binding failed). An eviction keeps a token only with the remote that
  minted it, and `start` gives it back only while the binding is on the
  linked remote and that remote minted it. `start` also strips newgit's
  helper for every other host from the config it replays.
- **Moving back takes the instance back.** The old remote still has the
  instance (the move never changed it), so registering the same name there
  again would be refused (`409`). An instance whose record says it was
  registered there (`moved_off`, matched by the URL it was registered
  under, so a proxy in front of serve does not stop it) asks to `adopt` it
  instead: serve hands its owner the instance as it was (the same login,
  agent, and privacy) with a new token and revokes the tokens minted for
  it before; anyone else, or the name alone, is still refused. An instance
  bound to the linked remote without a token of its own (a move back over
  a move cut short, which took the token and left the binding) asks to
  `adopt` itself too, for a token scoped to it, rather than going on as
  the login. The Worker does not know `adopt` and
  still refuses, so on newgit.dev a moved-back instance does not sync until
  it is respawned; nothing new is built on the Worker, which 0.12.0
  deletes.
- **It says what it moved, and what it left.**

### Bindings from before URLs

Before this, a binding recorded only the endpoint, and a workspace token
nothing of who minted it. Nothing at runtime falls back to guessing from
those: there is no reading of which remote a binding is on from its
endpoint, and no trusting a token beside a binding that vouches for it.
Instead, the first time a newer newgit opens a store (any command), it
brings each instance's binding to the current format once, on this machine
alone, sending nothing to any remote:

- **A binding whose endpoint is exactly `<url>/<project>.git`** for the
  project's `[remote]` records that URL. Its workspace token, and the copy
  an eviction saved (`.newgit/state/<slug>/evicted/token`), are stamped
  with it first. This is every instance on newgit.dev: it goes on syncing
  with nothing to do.
- **Any other binding with no URL is cleared,** behind a proxy included,
  since nothing on this machine says which remote it is on. Its tokens go
  first (the evicted copy too), then the binding, which is kept in
  `moved_off` with no URL. Its next checkpoint registers it again and asks
  to `adopt` the instance of its name in that project: serve hands it back
  only to its owner, as it was registered, with a new token, revoking the
  old ones. The Worker does not know `adopt` and refuses the name, so on
  newgit.dev a cleared instance is respawned (`spawn --from-checkpoint`
  brings its work); the checkpoint says so.
- **A token that names no remote beside a binding that records its URL,
  or beside none,** is deleted: nothing says whose it is.

It says on stderr, once, which instances it updated and which it cleared.
Each step is safe to repeat (tokens before bindings, as a move does), and
it is recorded as done (`.newgit/local/updates/remote-urls`) only after
every instance was updated, so one cut short, or an instance another
command held, is finished by the next command. A record it cannot read is
named, stays on no remote, and is tried again each time.

> **Decision (loud, 2026-12-02): the old remote's checkpoints and per-user
> trackers stay where they are.** The move carries what this machine has;
> what only the old remote has (its checkpoints, instances and forks,
> branches other than `main`, every member's per-user trackers, any of its
> `main` not pulled here) stays on it, and `remote add` says so. Copying it
> would need a login to the old remote, which the move must not need, and a
> client can only copy what it may read: another member's per-user tracker
> and private instance are not, so a client-side copy would be partial
> without saying where. Nothing is lost by not copying: the old remote is
> untouched, and `remote add --url <old>` moves back (on `newgit serve`,
> instances included). A whole remote's move,
> every project with everyone's state, is a server-side copy: for
> newgit.dev, the cutover's ([#463] step 5).

## The GitHub webhook

> On `newgit serve` (serve.md, decision 11) the same event lands through
> the server's own merge, with a secret per project from `--github`; whose
> withheld work a commit carries is read from the commits themselves (each
> instance holding such work composed as the target sees it), not from the
> branch GitHub names, which refused three good pulls on newgit.dev (#451).
> What follows is the Worker.

A pull request merged on a mirror lands in `main` on newgit.dev by itself.
GitHub pushes an event to `POST /v1/webhooks/github?project=<owner>/<name>`,
and the rest is `newgit pull --remote <target>` for the target root
declares, run on the remote ([trackers.md](trackers.md), *Git and GitHub*).

**What is checked, in order.** `X-Hub-Signature-256` is HMAC-SHA256 of the
raw body under `GITHUB_WEBHOOK_SECRET`, compared in constant time; unsigned
or mis-signed is 401, and with no secret configured everything is 503.
`ping` is 200, and any event but `push` is 200 and ignored. The URL names
the project; one of its tracker definitions on `main` must declare an
`export` to the repo the event came from, or it is 403, so one repo's event
cannot move a project that does not say it mirrors there. That declaration
is the target: one repository is one target, so the URL needs no
`&target=` (one left from before is not read). The trackers it ships are the
declaring one and those inheriting its export, as the client decides. A
target declared by another tracker than root (rooted at it), another branch,
and a deleted branch are 200 and ignored. Whoever pushed (GitHub's `pusher.name`, which is
their newgit login) must be a member who may merge root; what they do not
maintain, and what the target withholds, gets no write password and may not
change. A private mirror is 422: the endpoint fetches mirrors without
credentials.

**What happens.** The event is queued on the project and answered 202.
Only `ProjectDO`'s alarm moves the queue on, a second later and then every
15 seconds, which is also what keeps the endpoint awake: unlike a merge
check, nobody else is asking. The alarm sets its next one before it does
any work, and nothing it runs can stop it: a step that throws (a deploy
resetting the object under it, Artifacts down during the sweep) is logged,
said on the pull at the queue's head, and the queue moves on 15 seconds
later. It used to set the next alarm last, so such a throw left a queued
pull with nothing to move it, and Cloudflare retries a failed alarm only a
few times: the event had its 202 and never landed, until a redelivery
queued it again and so set an alarm
([#353](https://github.com/Spheroman/newgit/issues/353)). Reading the
project's state (what `newgit status` asks) also sets one when pulls are
queued and none is set, and says the queue was stalled. First `newgit endpoint-pull` looks, with read
passwords and no lock: it fetches the mirror's branch, confirms the event's
commit is on it, composes `main` as the target sees it, and walks what the
mirror has beyond that. If that is nothing, the event was our own export or
a redelivery, and it ends there. Otherwise the pull notes `main`'s index as
its base and the container does the same again and lands it, as a merge
does, by `the GitHub webhook`; nothing is locked, so a merge meanwhile
waits for nothing. The commits come in with the withheld trackers' files put back
and split, so their pins carry over; if `main` moved meanwhile, a merge made
in the view, dated by the mirror's commit so a retry makes the same one.
The container pushes every commit to its landing ref and says which child
`main`s catch up; the Worker lands the list by compare-and-swap and the
branches follow, as for a merge. If a merge landed first, the
compare-and-swap fails and the pull starts again from `main` as it is now.
Every commit comes out the same on a second run, so a run that stopped
finishes with what it pushed.

**The same refusals as a pull.** A file a tracker outside Git owns, a commit
touching a withheld tracker's mount, a conflict with `main`, a tracker the
pusher does not maintain: refused, logged, nothing moved.

**Work the mirror never saw.** A branch exported for a pull request leaves
out what the target withholds, so an instance's edit under `apps/t3code` is
on its fork and not on the mirror. Landing the merged pull request would keep
the rest of that commit and leave the edit out without a word, so it is
refused, saying both ways on: `newgit merge <instance>` and redeliver the
event, to land it with that work, or `newgit pull --remote <target>` from the
project root, to land only what the mirror has, the edit staying on the
instance's fork. A mirror's
branch is named for its instance, but a push to `main` does not say which
branch it merged. Once a look has found work to land, and only if some
instance holds withheld work at all, every commit the pull would bring in
beyond `main` is checked: the look says which they are, with their parents
and subjects. That is the walk from `main` to the pushed commit, not the
event's payload, because a commit refused once stays on the mirror and the
next push there carries it; asking only about what that event pushed let it
land unasked ([#399](https://github.com/Spheroman/newgit/issues/399)). The
subject of a GitHub merge commit says its branch, for itself and for the
commits it merged; a squash, which is how most pull requests merge, has no
such subject, so `GET /repos/{owner}/{repo}/commits/{sha}/pulls` does, for
each commit no such merge accounts for, and each pull request's `head.ref`
names an instance. Only
those instances are checked, so an unrelated squash lands while another
instance holds such work. A pull request listed there counts whether or not
it is marked merged yet, because the event can beat the mark. One from a fork
does not. GitHub's list can lag the push that told us, and believing an empty
one too soon would land a squash without the withheld work of the instance it
came from. So while some instance holds such work, a commit with no pull
request listed waits: the pull stays queued, holding no lock, and GitHub is
asked again every 30 seconds for two minutes. Only then does it count as a
direct push, which has no instance, and land.

Only an instance GitHub names counts, never one that merely holds such
work. If GitHub cannot answer (a rate limit, a 5xx, a 404 for a commit it
has not indexed yet, no connection), nobody is named and nothing is
refused: the pull stays queued, holding no lock and spending no attempt,
and GitHub is asked again 30 seconds later, then a minute, doubling to
every ten minutes. `newgit status` says the pull is asking GitHub and why
it could not. If GitHub has not answered within the pull's two hours, it
gives up saying so, and that redelivering the event or `newgit pull
--remote <target>` from the project root brings it in. It used to count
every instance with such work, and on 2026-11-09, with api.github.com out of
reach for half an hour, that refused two merges that could lose nothing,
naming an instance whose branch was not on GitHub yet
([#392](https://github.com/Spheroman/newgit/issues/392)). A walk with more
than 20 commits no merge commit accounts for cannot be asked about, so it
gives up at once, naming nobody, and says to pull by hand. Nothing remembers
a refusal: once `newgit merge <instance>` has put the work on `main`, the
instance has nothing to lose, and the next pull lands. Those calls are unauthenticated, 60 an
hour across whatever shares the Worker's address.
The instance's pins come from its last checkpoint, and only the forks it made
of withheld trackers are looked at; the container asks whether each pin is on
that tracker's `main`, so an instance merely behind `main`, or already merged,
does not count. A fork no checkpoint describes counts as work. After `newgit
merge <instance>` the redelivered event recognises the instance's commits and
brings in only the mirror's merge, which keeps the edit: a merge takes a
withheld tracker's files from whichever parent is ahead.

**When it fails.** A failure (GitHub or Artifacts down, the container gone,
`Network connection lost` from the endpoint) is logged and tried again, up
to ten times, waiting 15 seconds after the first and twice as long after
each, up to ten minutes: about three quarters of an hour, so an outage or a
deploy is over before it gives up. The queue waits with it, in order. If
root's ref is not what `main`'s index names, or the index moved under the
pull, it starts over from what `main` is now rather than retrying a base
that cannot work. A wait, on the container, on GitHub, or on any of that,
gives up after two hours. A pull that gives up is dropped, loudly, and
always says so where `newgit status` reads it, with why and what to do:
redeliver the event from GitHub's *Recent Deliveries*, or `newgit pull
--remote <target>` from the project root. (One that waited two hours
without a failed attempt used to be dropped without a word.) Every way a
pull ends is kept there, the last ten: `landed`, `nothing` (its commit was
on `main` already), `refused`, `gave up`. `newgit status` says each pull
refused or given up since its target's last that landed or found nothing,
so trouble stays said until the mirror's commits are on `main`, however
they got there. While a pull waits, it says what on: looking at the mirror,
asking GitHub, landing, or behind another, and when a failed one is tried
again. Everything is in the Worker's logs under `webhook`. GitHub's own
page shows only the 202.

**What it trusts.** GitHub, to say who pushed what: the signature proves an
event came from someone holding the secret, and the payload is taken at its
word. There is one secret per remote, so setting up a webhook is an
operator's act; a repo's owner cannot do it alone. Landing on `main` skips
`newgit merge`'s own checks of pin moves, because no pin moves but by the
split itself, and it skips no maintainers' check. It does not re-verify
GitHub's signatures on commits, and a branch's protection rules are GitHub's
to enforce: anyone GitHub lets onto that branch, who is also a member here,
can land work on `main`. What lands is exactly what is on the mirror's
branch at the event's commit.

**A pull request's commits** come in as new root commits, not as the
instance's own: those are in the instance's forks, which the pull does not
read. The instance's work is already on `main` then, so merging it finds
nothing to do but a merge commit.

**Tags.** A tag pushed to the mirror (a GitHub release makes one) is
queued like a pull, behind any pull ahead of it, so a pull request merged
and then tagged there is on `main` by the time its tag is looked for. The
container fetches the tag, composes `main` as the target sees it, and finds
the tagged commit in that history: the note composing leaves on it names
its root commit. It lands nothing. The Worker then makes the tag as a push
from the project root would, as whoever pushed it there, who must be able
to merge into root. Our own export of a tag comes back as an event and
finds it made; a tag that would move, or a commit not on `main`, is
refused and logged. A tag deleted on the mirror is ignored: tags never
move, and deleting one is the remote's to do.

**Only `main`.** The webhook lands on `main`, not the project's
`defaultBranch`, because an export composes `main` and the container moves
that ref: the rest of the path would have to follow first.

**Setting one up**, in the repo's *Settings → Webhooks*:

- Payload URL:
  `https://newgit.dev/v1/webhooks/github?project=<owner>/<name>`
- Content type: `application/json`
- Secret: the value of `GITHUB_WEBHOOK_SECRET`, set with `wrangler secret put
  GITHUB_WEBHOOK_SECRET`
- Events: *Just the push event*

## Local Tracker Repos

Each tracker's history lives in a bare repo at `.newgit/local/trackers.git`,
separate from the project repo (secrets must never reach a `git push
--mirror` or the object store a local clone hardlinks into each workspace),
under `refs/trackers/<tracker>/`: `main`, `instances/<instance>`, and
`pins/<rev>` keeping what bindings and checkpoints name. Captures are real
commits with parents, authors, and messages; equal content is an equal
tree on any machine. Cleanup drops unrooted pins and runs
`gc --prune=now`. The full model is in [trackers.md](trackers.md).

A checkpoint syncs a tracker by pushing its pin and the instance's branch
(and, for a per-user tracker, its `main`) to that tracker's repo. A push
sends only objects reachable from the refs pushed, so no other tracker's
content can ride along. A per-user `main` holding plaintext (merged while
no remote was linked, or before encryption) is encrypted by the checkpoint
before it is sent, as a new history in its place; the plaintext rev stays on
this machine, unsent ([#493]). That checkpoint is the only way a per-user
tracker's `main` reaches the remote today: `tracker capture --from-store`
and `tracker merge` move it locally only, and a tracker no instance binds
cannot be pushed at all ([#224]).

---

## Previews *(designed, not built)*

A human clicks **Open preview** on a checkpoint in the web UI (or an agent
would run `newgit preview fix-login/ckpt_017 --json`, the same
`<instance>/<checkpoint>` form as `spawn --from-checkpoint`; no `preview`
command exists yet) and gets a link to the running app. The spikes behind
this design are in [remote-measurements.md](remote-measurements.md).

A preview is one end of reviewing a change: everything runs in the sandbox.
The general case, where some of a change runs on the reviewer's machine, is
below.

### Reviewing a change: each tracker runs here or there *(decided, planned)*

A reviewer wants to try a change against their own environment — their
data, their env, the roles they normally bind — with only what the change
touched swapped in. So a review is decided per tracker the change touched:
does it run **here** (on the reviewer's machine) or **there** (in the
preview sandbox)? This settles [#229] ("preview = role replaced by container
remote?"): what a preview replaces is not a role but where a tracker's
resources run.

- **The branch is a trial merge.** The review's branch is your `main` with
  the change merged in, as `newgit merge` does it: one merge commit, so
  trackers the change did not touch stay at `main`'s pins. Since `--only`
  was dropped, a trial merge takes every tracker the change touched; a
  change that should be tried apart goes in its own instance.
- **Clients run here.** A tracker whose resources are local processes the
  reviewer drives (an Electron app, a CLI, a mobile build) can only be tried
  on the reviewer's machine: an Electron-only change is a local trial merge
  and nothing more, against your usual backend.
- **Services can run there.** A tracker whose resources export URLs (a
  database, an API, a web server) can be *placed* in the preview: the
  tracker is bound at the change's commit as usual, but its resources run in
  the sandbox, and their exports (`SUPABASE_URL`, `DATABASE_URL`) render into
  the reviewer's files as the preview's addresses, the way ports render
  today. The role, its `requires`, and binding are untouched; only placement
  changes. A placed resource is in effect `external`: another system owns
  it.
- **A web-only change needs nothing here:** open the preview.

So a change touching `supabase` and `electron` runs `supabase` in the
preview and `electron` locally, pointed at it — something like `newgit spawn
review --from <instance> --remote supabase` (the command shape is not
settled). The reviewer also sees the data the author's agent actually
produced, not a fresh database, because the preview's database is shared
(*One sandbox per distinct environment*).

**Networking.** HTTP to a placed resource goes through the Worker, with the
same per-request auth as any preview request. Raw TCP (a direct Postgres
connection) needs newgit to run a local forwarder tunnelled through the
Worker, so the rendered `DATABASE_URL` is a `127.0.0.1` port newgit carries,
like `cloudflared access tcp`.

**Missing before any of this works:** `merge --into` a throwaway branch and
`spawn --from` a newgit branch rather than a Git revision; resource
placement and the TCP forwarder; and previews themselves.

### One sandbox per distinct environment

1. Resolve the viewer's trackers for the checkpoint (same rules as spawn).
2. If a running preview of that checkpoint has **exactly the same resolved
   tracker revs**, open it. Otherwise start a new sandbox for this viewer.

Most attempts are looked at by one person, so most previews are one sandbox.
A shared preview shares its database; the UI says how many people are on it.
A preview's environment identity is simply the set of tracker commits it
composes.

### Where a preview starts from

| Checkpoint taken... | Preview starts from |
|---|---|
| in a Cloudflare sandbox (cloud agent) | **that checkpoint's container snapshot** |
| on a laptop, then pushed | **the CI run's preview-ready snapshot** of that push |
| anywhere, with no usable snapshot | the **environment snapshot** for its resource versions, then the checkpoint applied |

Then: restore the snapshot, project the viewer's per-user trackers, re-render
ports, start the resources' long-running actions (processes are never in a
snapshot), and serve.

**Checkpoint snapshots.** When newgit checkpoints inside a sandbox:
run resource checkpoint hooks (the database becomes consistent — a dump into
its tracker), pause the resources, **remove the files of every tracker
narrower than the project** (per-user and `user:<login>` trackers), snapshot,
record the snapshot id on the checkpoint, put the files back, resume.
Snapshotting takes tens of seconds, so it runs in the background after the
checkpoint record is written, and the id is attached when it lands.

**CI snapshots.** CI on Cloudflare runs on a push, in a sandbox on newgit's
base image: restore the environment snapshot → fetch the pushed checkpoint
with **project-audience trackers only** (CI is not a person) → `prepare`
resources → **snapshot (preview-ready)** → tests, lint, review agent. Tests
run after the snapshot so they cannot dirty it, and CI-only secrets are
present only after it. CI on GitHub Actions cannot produce these (a snapshot
restores only onto its own image); those projects fall back to the
environment snapshot.

**Snapshots are incremental:** one taken from a restored sandbox stores only
its delta (9 s and 35 MB, against 41 s and 995 MB for the first:
[round 2](remote-measurements.md#round-2-custom-images-docker-and-captured-builds)).
So layer them — environment snapshot, then CI's or the checkpoint's on top
— and each layer costs only what changed.

**Builds are captured, not rebuilt on preview.** A production build is a
path-dependent resource keyed on source rev, lockfile, and build-time env; CI
builds it before its snapshot step, and a preview serves it directly (5.7 s to
first page in the spike, against 10–20 s for a dev compile).

**Environment snapshots.** Keyed on `hash(every resource's definition_rev +
every identity hash)`. Built in a sandbox: install the host tools the
templates declare, run `prepare` for path-dependent resources, snapshot. A
source-only change reuses it; editing a resource or bumping a lockfile
rebuilds it. Also the fallback whenever a base-image update orphans older
snapshots.

### Honest limits

- **Removing tracker files is not removing secrets.** A file *derived* from a
  secret — a build cache with an inlined public env var, a log that printed a
  key, rows in a database — survives. newgit removes what trackers own. Say
  so in the docs; most frameworks inline only explicitly-public variables.
- **A running app has one environment.** "Preview as me" means a sandbox
  started for me. The UI labels a preview with whose environment it runs.
- **Docker-based resources** need `/proc/sys` remounted read-write before
  `dockerd` starts
  ([round 3](remote-measurements.md#round-3-making-docker-and-supabase-work)).
  With that, Supabase runs in a preview.

### Auth

**Hostnames (decided).** Everything lives on `newgit.dev`, a domain used for
nothing else — no real app's cookies can reach agent-written preview code.

- `newgit.dev` — the web UI and the API (`/v1/…`), from one Worker.
- `<id>.newgit.dev` — one preview each. One level deep, because the free
  certificate covers `*.newgit.dev` only. Ids are random (`pv-…`) and can
  never equal a reserved name (`www`, `api`, `app`).

Previews and the UI are the *same site* to a browser, so preview code could
send requests to the UI with the user's cookies or plant a domain-wide
cookie. **Web sign-in is planned in [#185]:** GitHub's OAuth web flow
producing a recorded token like any other login, held in an `HttpOnly;
Secure; SameSite=Lax` session cookie, and a **CSRF token on every mutating
request**. `SameSite=Lax` alone does not help here, because a preview *is*
same-site, so the CSRF token is what stops a preview from acting as its
viewer. This section first proposed two more rules, which #185 does not
mention yet and which are still proposed on top of it:
**every newgit cookie is `__Host-` prefixed** (host-only; no subdomain can
set or overwrite it, which a CSRF token does not prevent), and **a
state-changing request must carry a matching `Origin`** (a cheap second
check). A preview gets its viewer through a redirect to `newgit.dev`, which
returns a short-lived signed ticket; the preview host then sets its own
`__Host-` session cookie.

**URLs the app hands to the browser** (`SUPABASE_URL`, a site URL, a base
path) must point at the preview, not `127.0.0.1`. That is a render, like
ports: a preview exports `{{preview.url}}` and per-port public URLs, and the
same `[[render]]` find/replace that writes ports writes those. Render fixes
configured URLs; it cannot fix absolute paths hard-coded in app code (`fetch
("/api")`, `<a href="/">`), which is why own-hostname previews (with a
domain) remain the robust answer and path-based previews the fallback.

Every preview request passes through the Worker before it reaches the
container, so the Worker checks the viewer's newgit session and project
membership on each request — no tunnel, no separate proxy. With a preview
domain, each preview gets its own hostname (its own origin, so one preview's
code cannot read another's cookies or storage).

---

## Web UI *(designed, not built)*

Served by the Worker. Every action is also a CLI command. Tracked as the
*Web frontend* milestone ([#182]–[#200]); the views below are [#190]
(project and checkpoint), [#196] (audience), and [#200] (**Open preview**).

- **Project view:** live instances and checkpoints, by owner (human or
  agent), with overlap warnings.
- **Checkpoint view:** the diff, the trackers it bound (with *whose* content
  a preview would use), **Open preview**, and "spawn locally" (the command to
  copy).
- **Audience view:** every tracker and who may read it.

---

## What's Next

Revised 2026-12-02. newgit.dev moves from the Worker to
[`newgit serve`](serve.md) in 0.12.0, and the Worker, `remote/`, and
[anchoring.md](anchoring.md) are deleted with it. Nothing new is built on
the Worker: every item below is built on `serve`, and the issues it names
were rewritten for `serve` on 2026-12-02. The milestones on GitHub hold the
detail. Each piece lands alone and keeps the suite green.

1. **Move newgit.dev to `serve` (0.12.0):** host it ([#463]), serve Git
   from a host Cloudflare doesn't proxy ([#462]), make purges stick
   ([#474], [#501], [#473]), cut over, and delete the Worker. The rename
   to nougat ([#464]) lands last, alone.
2. **Local first (0.13.0, 0.14.0):** command shims ([#510]–[#512]) and
   branch hostnames through a local reverse proxy ([#513]–[#515]); see
   *Not yet* in [spec.md](spec.md). They come before the forge because
   every agent session feels them.
3. **CLI gaps** over API that already exists: `newgit token create|list|
   revoke` (`POST`/`GET /v1/tokens`, `DELETE /v1/tokens/<id>`), and `newgit
   branch create` / `branch default`. `--json` on the commands that lack it,
   `status` first, under one contract ([#165]).
4. **Known holes:** a per-user tracker's `main` reaching the remote only
   through a checkpoint ([#224]); the push outbox never garbage-collected
   ([#107]). Overlap reporting in `newgit status --json`.
5. **Identities for sandboxes and cloud agents** that decrypt encrypted
   trackers ([#430]). Previews and cloud agents both need it.
6. **Previews:** the base image and environment snapshots keyed on resource
   versions; preview orchestration (resolve trackers, share-or-start,
   restore, project per-user trackers, start resources, serve with auth) and
   `newgit preview --json`; checkpoint snapshots inside sandboxes; CI on
   push with the preview-ready snapshot step. Reviews that place a change's
   services in the preview and run its clients locally, through a trial
   merge (*Reviewing a change*, [#229]). Where sandboxes run once
   Cloudflare's are gone is open. A preview's address follows the local
   hostnames of 0.14.0.
7. **Forge parity with `gh`** ([#160]–[#181]): `pr create` and `pr
   checkout` are done (#408). Still to come: latency budgets, `newgit api`,
   `pr list|view|diff|review|merge`, checks on checkpoints, an event
   stream, issues, labels, forks, search, an inbox, and releases. Alongside
   it, a published benchmark of the remote under agent-shaped load
   ([#148]).
8. **The web UI** ([#182]–[#200]), served by `serve` itself: sign-in
   ([#185]), the project, checkpoint, and audience views, and the forge's
   pages. **Open preview** ([#200]) waits for previews, so it works on day
   one.
9. **Beyond one owner:** orgs, with group owners, group audiences, and
   membership as a tracker ([#227]); and whether projects survive at all
   ([#201]).

*Done since the last revision:* the export follow-ups ([#139]–[#142]) and
the t3code milestone ([#144]), including merging a tracker's outside
upstream (#489); a definition claim that could lock the owner out ([#228]).

---

## Decisions

Resolved loudly; each is reversible.

1. **The core is `spawn --from-checkpoint` plus trackers;** previews are the
   human window onto it.
2. **CLI-first:** every operation is a command, and the web UI never has an
   action the CLI lacks. `--json` on every command is the goal, not yet the
   fact ([#165]).
3. **Repo per tracker (per user for `user` trackers) + a fork per instance
   per changed tracker;** one Artifacts namespace, project-prefixed names.
4. **Spawning someone else's checkpoint uses your own per-user tracker
   content,** never theirs.
5. **One preview sandbox per distinct resolved environment,** shared when the
   resolved tracker revs match.
6. **Previews start from the best snapshot available:** the checkpoint's own,
   then CI's, then the environment snapshot for its resource versions.
7. **The Worker is the preview auth layer;** every request passes through it.
8. **Worker in TypeScript; CLI stays Rust.**
9. **ProjectDO is the source of truth** for members, branches, instances,
   and checkpoints when a remote is configured. Binding records stay local.
10. **Artifacts is the project remote** in remote mode; GitHub is an export
    (`newgit export --remote`), and what is merged there comes back through
    newgit (*The GitHub webhook*), never by fetching GitHub.
11. **Identity is GitHub login**, via device flow. **Agents act as their
    owner.**
12. **Tracker history is Git** (`refs/trackers/<tracker>/*`), in a tracker repo
    separate from the store.
13. **A review decides each touched tracker's placement:** a trial merge of
    the change onto `main`, with clients run locally and services
    optionally run in the preview, their exports rendered locally. A preview
    replaces where a tracker's resources run, never a role ([#229]).
14. **Moving a project to another remote carries what this machine has,**
    never what only the old remote has (*Moving a project between
    remotes*).

## Open Questions

- **Running cost.** Artifacts billing started 2026-10-14. One person's use
  fits almost entirely in what the $5 Workers Paid plan includes; the one
  cost that grows with projects is the endpoint container. It runs on the
  default `lite` instance (1/16 vCPU, 256 MiB): about $1.70 a month per
  project even if it never sleeps, and roughly $27 on `standard-1`. It
  sleeps after 10 minutes without a request (`IDLE_MS` in
  `src/endpoint.ts`), so a project nobody is fetching costs nothing; the
  price of sleeping is a cold start, which restores from a snapshot. Worth
  watching on the dashboard once other people use it.
- **Wildcard DNS for `newgit.dev`** has to be added (a proxied `*` record)
  before own-hostname previews; the Wrangler OAuth token cannot read or
  write DNS. Jack adds it, or a token scoped to DNS edit on that zone.
- **Cold restores** of multi-GB snapshots, and placement we do not control:
  show progress, do not promise a warm start (*Measurements*).
- **If `/proc/sys` stops being remountable,** fall back to userspace
  networking (rootless Docker or Podman with `slirp4netns`/`pasta`), which
  never writes kernel sysctls.
- **Snapshot pricing** is unlisted while snapshots are in beta.
- **Fork latency:** the first checkpoint that changes a large tracker waits
  on its copy (*Forks*): minutes for t3code.
- **The 1 GB repo cap** for large `db-snapshots` trackers.
- **Merges inside an instance's work are flattened** when it is split into
  trackers ([trackers.md](trackers.md), *Build order* step 5).
- **Networks that filter `newgit.dev`** reset TLS; explain it, and consider
  a fallback host ([#130]).

Known gaps, tracked: [#224] (per-user `main` reaches the remote only
through a checkpoint), [#107] (the push outbox is never garbage-collected),
[#130] (TLS resets), [#228] (a definition claim can lock the owner out).

---

## A dev remote

A remote of its own for trying a change before it merges: wrangler.jsonc's
`env.dev`, deployed as `newgit-dev` on workers.dev
(`https://newgit-dev.jackwen04.workers.dev`). It has its own Artifacts
namespace (`newgit-dev`), Durable Objects, and container, and shares nothing
with newgit.dev. Merging to `main` deploys prod after CI (about twenty
minutes), so probing prod to find out whether a change works costs that per
try; the dev remote costs about a minute.

- `remote/scripts/dev.sh` deploys the working tree. It reuses prod's newest
  container image (pinned by digest, which Wrangler requires of a managed
  image), so a Worker-only change needs no Docker; `--build` builds the
  container too, where Docker is.
- `remote/scripts/dev-login.sh` logs in without a browser. The dev remote
  answers `POST /v1/dev/login` for a caller holding its `DEV_LOGIN_SECRET`,
  and only where its config sets `DEV_REMOTE = "1"`, which only `env.dev`
  does. newgit.dev has no such route: GitHub's device flow is the only way
  in there. The token is a login token like any other, and `ALLOWED_LOGINS`
  still decides who may use it. The secrets are in `~/.newgit/dev-remote.env`
  on the machine that made it.
- A project there is made with `newgit remote add --url
  https://newgit-dev.jackwen04.workers.dev`.

## Measurements

The spikes behind this design (2026-10-04 and 05) and the first live run
are kept in full, dated, in
[remote-measurements.md](remote-measurements.md). The numbers the design
leans on:

| What | Measured | So |
|---|---|---|
| Artifacts fork (hono, 41 MB) | 5–22 s; never finished on t3code (365 MiB) | fork only the trackers an instance changes, and copy them with Git (*Forks*) |
| Artifacts full clone (hono) | 9–38 s, against 1.8 s from GitHub | clone from the local store |
| Merge in a Worker (isomorphic-git) | fails on full history (memory) | merges run on the merger's machine |
| Sandbox boot, fresh / from a snapshot | 0.2–0.3 s / ~0.6 s (one 13.6 s outlier) | starting is cheap; building the environment is not |
| Environment from nothing (Postgres + Next.js) | 215 s | what every snapshot saves |
| Snapshot, first / on top of a restore | 41 s for 995 MB / 9 s for 35 MB | snapshots are incremental: layer them |
| First page, captured production build | 5.7 s, against 10–20 s for a dev compile | capture builds in the snapshot |
| Supabase restored, containers stopped not removed | database 4.9 s, API 13.3 s | Docker works once `/proc/sys` is remounted |
| Multi-GB snapshot, cold / warm restore | 70–100 s / 5 s | warm it; show progress |
| Endpoint clone (6,173 commits), warm / restored from snapshot | 1.3–1.8 s / 1.75–2.3 s | a project's endpoint can sleep when idle |
| Live on newgit.dev: `spawn` / checkpoint with forks / `merge` / `spawn --from-checkpoint` | 0.8 s / 10.4 s / 6.4 s / 8.4 s | the same commit id comes back out |

[#107]: https://github.com/Spheroman/newgit/issues/107
[#130]: https://github.com/Spheroman/newgit/issues/130
[#139]: https://github.com/Spheroman/newgit/issues/139
[#140]: https://github.com/Spheroman/newgit/issues/140
[#141]: https://github.com/Spheroman/newgit/issues/141
[#142]: https://github.com/Spheroman/newgit/issues/142
[#144]: https://github.com/Spheroman/newgit/issues/144
[#148]: https://github.com/Spheroman/newgit/issues/148
[#160]: https://github.com/Spheroman/newgit/issues/160
[#165]: https://github.com/Spheroman/newgit/issues/165
[#181]: https://github.com/Spheroman/newgit/issues/181
[#182]: https://github.com/Spheroman/newgit/issues/182
[#185]: https://github.com/Spheroman/newgit/issues/185
[#190]: https://github.com/Spheroman/newgit/issues/190
[#196]: https://github.com/Spheroman/newgit/issues/196
[#200]: https://github.com/Spheroman/newgit/issues/200
[#201]: https://github.com/Spheroman/newgit/issues/201
[#224]: https://github.com/Spheroman/newgit/issues/224
[#227]: https://github.com/Spheroman/newgit/issues/227
[#228]: https://github.com/Spheroman/newgit/issues/228
[#229]: https://github.com/Spheroman/newgit/issues/229
[#430]: https://github.com/Spheroman/newgit/issues/430
[#462]: https://github.com/Spheroman/newgit/issues/462
[#463]: https://github.com/Spheroman/newgit/issues/463
[#464]: https://github.com/Spheroman/newgit/issues/464
[#473]: https://github.com/Spheroman/newgit/issues/473
[#474]: https://github.com/Spheroman/newgit/issues/474
[#493]: https://github.com/Spheroman/newgit/issues/493
[#494]: https://github.com/Spheroman/newgit/issues/494
[#501]: https://github.com/Spheroman/newgit/issues/501
[#510]: https://github.com/Spheroman/newgit/issues/510
[#511]: https://github.com/Spheroman/newgit/issues/511
[#512]: https://github.com/Spheroman/newgit/issues/512
[#513]: https://github.com/Spheroman/newgit/issues/513
[#514]: https://github.com/Spheroman/newgit/issues/514
[#515]: https://github.com/Spheroman/newgit/issues/515
