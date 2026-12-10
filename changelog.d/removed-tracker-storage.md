- The tracker key `storage`, `tracker create --storage`, and the STORAGE
  column in `tracker list` are gone. A tracker outside Git now always syncs
  when the project has a remote: encrypted to its audience, or as plaintext
  if the audience is `public`.

  For a tracker in Git the key never decided anything, because its content
  travels with Git pushes. For one outside Git, `local` meant a teammate
  spawning your checkpoint got nothing for that tracker, and the one
  remaining reason to choose it (the content never leaving the machine) is
  covered by encrypting to the audience. So the rule is the same for every
  tracker. On upgrade, a tracker that said `storage = "local"` in a project
  with a remote starts syncing at its next checkpoint, encrypted unless it
  is `public`. Creating one no longer needs a remote: without one it stays
  on this machine until a remote is added. A definition that still says
  `storage` loads and the key is dropped, because every commit made before
  now carries it and compose and split read definitions out of history.

  This repository's own `.newgit/trackers/*.toml` still say `storage` for
  now: newgit 0.11.0 requires the key, so removing it before everyone runs
  a newgit that ignores it would leave older clients unable to read the
  definitions (or push this branch). A follow-up removes it from those
  seven files once the installed newgit is built from a `main` with this
  change.
