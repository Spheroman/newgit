- `git push`, `newgit merge` and `spawn --from-checkpoint` make their
  round trips to the remote at once instead of one after another.

  Every Git fetch or push to newgit.dev is a fresh connection, about five
  round trips before the remote does any work, and these did up to ten
  fetches and four pushes in a row: each tracker's branches, each fork,
  each tracker outside Git. Now the fetches for a list go together (six at
  a time), each into refs of its own, moved into place in one transaction
  once all have come, so a failure in one still names that tracker's fetch
  and moves no ref; a checkpoint asks for every write password in one
  request and pushes every fork and tracker at once; and a spawn from a
  checkpoint asks the read passwords of its trackers in Git in one request,
  and of its trackers outside Git in one more, where it asked one per
  tracker. At 40 ms to the remote, that is about 1.4 s less for a push,
  1.2 s for a merge and 0.5 s for a spawn from a checkpoint.
