- The tracker key `storage`, `tracker create --storage`, and the STORAGE
  column in `tracker list` are gone. A tracker outside Git now always syncs
  when the project has a remote: encrypted to its audience, or as plaintext
  if the audience is `public`.

  For a tracker in Git the key never decided anything, because its content
  travels with Git pushes. For one outside Git, `local` meant a teammate
  spawning your checkpoint got nothing for that tracker, and the one
  remaining reason to choose it (the content never leaving the machine) is
  covered by encrypting to the audience. So the rule is the same for every
  tracker. Creating one no longer needs a remote: without one it stays on
  this machine until a remote is added, and `tracker create` and `tracker
  list` say so.

  What this means on upgrade, in a project with a remote, for a tracker
  that said `storage = "local"`:

  - It starts syncing at its next checkpoint, encrypted unless it is
    `public`. A `public` one sends its whole history, unencrypted, and
    says so once when it does.
  - `newgit tracker merge` and `newgit tracker pull` of a shared one (any
    audience but `user`) now use the network: a merge publishes its `main`
    to the remote first and fails whole if it cannot, and a pull brings the
    remote's `main` first.
  - A database template's `db-snapshots` tracker is one of these, so its
    dumps upload, encrypted, on every checkpoint that changes them.

  None of this makes `checkpoint` or `undo` need the network. When a
  tracker cannot be encrypted (nobody in its audience has a key, or the
  remote cannot be reached and this machine never read who its audience
  is), it is captured unencrypted on this machine, as with no remote, and
  the checkpoint's sync leaves it out with a warning saying why. The first
  checkpoint that can encrypt it does, then sends it. What it committed
  is held as if it had been encrypted, and so is anything a non-`public`
  tracker commits in a project with no remote, a resource's deposit
  included: turning the tracker `public`, or committing the files with
  Git, waits for `newgit tracker allow-plaintext`, so private content is
  never made public without it. A deposit-only tracker's files are held
  under it, as `.newgit/deposits/<tracker>/<file>`, never as workspace
  paths; `newgit tracker allow-plaintext .newgit/deposits/<tracker>`
  releases them. Spawning such a checkpoint elsewhere says the author's
  checkpoint did not sync that tracker.

  If you used `storage = "local"` for a private tracker before this
  release, run `newgit tracker allow-plaintext` deliberately before ever
  making it public; its old captures are not held.

  Whatever leads to a push of a non-`public` tracker's content, one check
  right before it lists every commit the push would send and refuses the
  whole push unless every file they introduce is an age file whose header
  names exactly the audience's keys, and every recipients record is
  exactly the record of those keys. No tracker may hold a file at
  `.newgit/recipients`, encrypted or not.

  A per-user tracker's `tracker merge` works offline too. The one exception is a remote that
  names someone other than your saved login: the capture still stays on
  this machine, but the sync is refused (the checkpoint exits 1), as
  before, rather than waited out.

  A definition that still says `storage` loads and the key is dropped,
  because every commit made before now carries it and compose and split
  read definitions out of history. This repository's own
  `.newgit/trackers/*.toml` still say `storage` for now: newgit 0.11.0
  requires the key, so removing it before everyone runs a newgit that
  ignores it would leave older clients unable to read the definitions (or
  push this branch). A follow-up removes it from those seven files once the
  installed newgit is built from a `main` with this change.
