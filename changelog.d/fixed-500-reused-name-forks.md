- An instance spawned under a name that was used before and removed makes
  its forks on the remote again, so its first checkpoint and push reach the
  remote ([#500](https://github.com/Spheroman/newgit/issues/500)).

  `remove` deletes the instance's forks on the remote, but this machine
  kept its record of where they were, by name. The new instance took that
  record for its own and sent to a fork that no longer existed: `404: …
  does not exist yet`. The record now names the instance it was made for,
  and `remove` deletes it. A record an earlier version left behind names
  no instance, so the remote is asked again, once.
