- `newgit remote add --url <other>` on a linked project moves it to that
  remote, `--project <you>/<name>` creates the project when it is not there
  yet, and no remote's credentials are ever sent to another
  ([#494](https://github.com/Spheroman/newgit/issues/494)).

  Moving this repo from newgit.dev to a local `newgit serve` failed with
  `not logged in to https://newgit.dev`: creating the project merged the
  project root into `main` through the remote `[remote]` still named, the
  old one. It now merges on this machine, reads nothing from the old remote,
  and needs a login to the new one only. `owner/name` always meant "join",
  so the default (the key `[remote]` already names) answered `404: no
  project` on the new remote; your own is created, as a bare name is.

  Every instance bound to another remote is unbound, judged from its
  binding rather than from what `[remote]` said before, so running `remote
  add` again finishes an interrupted move and `remote delete` then `remote
  add` moves instances too. Its tokens (an evicted copy included) go
  first, its Git config next, and its binding last, so a failure leaves
  nothing that could be sent and the binding for the next run, and `remote
  add` exits non-zero saying so. A binding records the URL it was made
  under, which is what says which remote it is on: behind a proxy the
  endpoint a remote reports need not match.

  A workspace token is sent only while the instance's own binding is on
  the remote `[remote]` names and that remote minted the token (its URL is
  now kept beside it). Otherwise `newgit credential` acts as the login and
  a checkpoint refuses to sync, saying to run `newgit remote add`, so
  `[remote]` changing with no `remote add` here (a teammate's commit, an
  edit, a `checkout`) sends nothing. A token that names no remote is never
  sent or stamped, and `start` restores an evicted token on the same
  terms. `newgit credential` answers only the linked remote, at the hosts
  it named (its URL, and the endpoint it gave the instance, which behind a
  proxy is another host), so a helper left behind for the old host gets
  nothing (nor does an Artifacts URL on the Worker's own host, which
  nothing of newgit's used). Inside a registered instance's workspace it
  answers that instance's token or nothing, never the login. An instance
  bound to the linked remote with no token (a move back over a move cut
  short) takes itself back for a new token at its next checkpoint.

  Only what newgit wrote leaves `.git/config`: its helper, the one empty
  entry before it, and `useHttpPath` where newgit recorded setting it,
  all at once through `config.lock`, so a failure part way never loses a
  helper written by hand. A `useHttpPath` newgit set before this release
  stays, since newgit cannot tell it from one a person set. Moving back takes the same instance back:
  `newgit serve` lets its owner `adopt` it with a new token and revokes the
  old ones, where it used to answer `409`. The old remote's checkpoints and
  per-user trackers stay there, and `remote add` says so: copying them
  needs the old remote, and a whole remote's move is a server-side copy.

  Upgrading: binding records change format. A binding now records the
  remote's URL (`url` under `[remote]` in `.newgit/branches/<slug>.toml`),
  and a workspace token the remote that minted it
  (`.git/newgit/token-url`); without them newgit sends nothing. The first
  command after upgrading updates every instance once, on this machine,
  sending nothing, and says on stderr which it updated and which it
  cleared. A binding whose endpoint is exactly `<url>/<project>.git` for
  the project's `[remote]` (every instance on newgit.dev) is updated, its
  token and any evicted copy stamped, and syncs as before. Any other
  (behind a proxy, or `[remote]` naming another remote now) is cleared and
  its tokens deleted: its next checkpoint registers it again, taking back
  the instance of its name. `newgit serve` hands it back to its owner; the
  Worker (newgit.dev) does not, so respawn a cleared instance there
  (`newgit spawn <name> --from-checkpoint <instance>/<id>` brings its
  work). Going back to an older newgit afterwards is not supported: a
  record it rewrites loses its `url` and is on no remote, until `newgit
  remote add` re-registers it.
