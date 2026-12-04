- The remote no longer reads a file named like a commit header as one when it
  asks whether a tracker's history changed more than pins
  ([#503](https://github.com/Spheroman/newgit/issues/503)).

  A merge's anchor, and so which moved trackers skip their maintainer check
  because they sit above it, rests on that question. It read `git log -z`
  output with each commit marked by a `\x01`, which a path may start with, so
  a file named `\x01<id> <id>` in a history that added it and removed it again
  passed for a header, and the commit's other paths went unread. The client
  closed the same hole in its outgoing walks in #499; both now read through
  one parser (`compose::parse_log`): commits marked by two empty fields,
  which no path is, ids checked as full commit ids, and output of any other
  shape answered "cannot say" (counted as touched) rather than guessed at. A
  rename into `.newgit/pins/` no longer hides the file it left.
