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
  add` moves instances too. Its Git config is fixed first and its tokens
  (an evicted copy included) and binding go last, so a failure leaves it
  bound for the next run, and `remote add` exits non-zero saying so. A
  workspace token now records the remote that minted it and is never sent
  to another, and `newgit credential` answers only the linked remote's
  host, so a helper left behind for the old host gets nothing (nor does an
  Artifacts URL on the Worker's own host, which nothing of newgit's used). Only the
  entries newgit wrote leave `.git/config`. Moving back takes the same
  instance back: `newgit serve` lets its owner `adopt` it with a new token
  and revokes the old ones, where it used to answer `409`. The old remote's
  checkpoints and per-user trackers stay there, and `remote add` says so:
  copying them needs the old remote, and a whole remote's move is a
  server-side copy.
