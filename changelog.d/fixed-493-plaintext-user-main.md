- A per-user tracker whose `main` was merged in plaintext (before 0.11.0
  encrypted trackers, or while no remote was linked) no longer stops every
  checkpoint and push
  ([#493](https://github.com/Spheroman/newgit/issues/493)).

  A per-user `main` rides every checkpoint's sync, and no capture moves it,
  so the refusal's advice to capture again looped forever; only `newgit
  tracker merge` got out. The checkpoint now encrypts that `main` itself,
  as it already encrypts a rev made for a stale audience: the same content
  in a new encrypted history in its place, with one line on stderr naming
  the tracker and the plaintext rev, which stays on this machine and is
  never sent. If it cannot be encrypted (GitHub's keys unreachable), the
  refusal now names the rev as the tracker's `main` and says `newgit
  tracker merge <tracker>`.
