- `newgit tracker migrate`, and everything that still read the layout from
  before mounts, are gone, along with config and code nothing read.

  The migration ran, here and on newgit.dev, so a `project` tracker or an
  unmounted `access` can no longer exist; checking for one on every spawn,
  merge, and pull was cost with no case left to catch. A project whose
  `.newgit/trackers/root.toml` or `access.toml` is missing is now refused
  with a pointer to `newgit init`, which writes them again, instead of
  having them made up in memory. `[restore] mode = "external"` behaved
  exactly like `none`, so it is `none` now (the `external` template says
  so); a definition still naming it fails to load and needs that one word
  changed. `[workspace] materializer` was reserved and never read, and a
  binding record's `status` only ever said `active`: both are gone.

  `merge_with_source` and `tracker create --merge-with-source` are gone
  too: nothing ever read the key, and `newgit merge` merges every tracker
  the instance changed. newgit no longer writes it, and every definition in
  this repository has it removed. A definition that still says it loads
  and the key is dropped, because every commit made before now carries it
  and compose and split read definitions out of history.
