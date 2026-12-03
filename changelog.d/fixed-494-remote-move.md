- `newgit remote add --url <other>` on a linked project moves it to that
  remote, `--project <you>/<name>` creates the project when it is not there
  yet, and the old remote's Git config is cleaned up
  ([#494](https://github.com/Spheroman/newgit/issues/494)).

  Moving this repo from newgit.dev to a local `newgit serve` failed with
  `not logged in to https://newgit.dev`: creating the project merged the
  project root into `main` through the remote `[remote]` still named, the
  old one. It now merges on this machine, reads nothing from the old remote,
  and needs a login to the new one only. `owner/name` always meant "join",
  so the default (the key `[remote]` already names) answered `404: no
  project` on the new remote; your own is created, as a bare name is. The
  project root's `origin` and credential helper move to the new remote and
  the old host's helper leaves `.git/config`. Instances registered on the
  old remote register on the new one at their next checkpoint, instead of
  sending the old remote's token to the new one. The old remote's
  checkpoints and per-user trackers stay there, and `remote add` says so:
  copying them needs the old remote, and a whole remote's move is a
  server-side copy.
