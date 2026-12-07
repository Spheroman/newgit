- `newgit merge` no longer prints "landed at `x`; the trackers above it roll
  up to it", and a webhook pull on `newgit serve` that has to merge is titled
  after what it merged
  ([#496](https://github.com/Spheroman/newgit/issues/496)).

  The roll-up line described the Worker's anchoring: a merge that changed one
  mounted tracker landed there and the trackers above it caught up later. On
  `newgit serve` a landing is one transaction and nothing rolls up afterwards,
  so the line was wrong, and it only ever described a model that goes away at
  the cutover; it is gone rather than hidden behind a check for which server
  answered. The merge's per-tracker lines already say where it landed. A
  webhook pull's merge commits were titled ``Merge `spheroman` into main``,
  naming whoever pushed to GitHub, which is the commit's author and not what
  was merged. They now read ``Merge `github` (Spheroman/newgit main @
  b68e0a9c) into main``: the target, the mirror's repo and branch, and the
  commit. A merge a member makes themselves keeps ``Merge `<login>` into
  <branch>``.
