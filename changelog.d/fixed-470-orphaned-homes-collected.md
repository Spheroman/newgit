- `newgit serve`'s garbage collection now visits every home on disk, not
  only those with a `projects` row, and names the ones with none
  ([#470](https://github.com/Spheroman/newgit/issues/470)).

  A home left by a deleted project whose directory stayed, or by an
  interrupted migration, was never collected and never reported. It is
  now collected like any other home (what nothing reaches, idle merge
  landings, and its kept mirror views go) but never removed, since a pass
  cannot tell a leftover from the last copy of something. Each is listed
  in `GET /v1/serve/status` (`gc.last.orphaned`) and the server's log at
  every pass, for an operator to remove by hand.
