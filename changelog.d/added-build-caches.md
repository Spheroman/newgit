- Build caches need no configuration. An ignored directory holding a
  `CACHEDIR.TAG` (Cargo's `target/`) goes with `stop --evict` and
  `remove` as declared `disposable` output does; the project's last copy
  moves into `.newgit/caches/` instead of being deleted. `spawn` and
  `start` clone each missing cache, copy-on-write, from the freshest copy
  in another workspace or that store, before anything runs in the
  workspace; where the filesystem cannot clone, nothing is copied. A venv
  is never cloned, and a tagged directory holding a Git repository is not
  a cache. `--json` reports them in a new `caches` list.

  On one machine, 14 Rust workspaces held 121.5 GiB of `target/` and
  filled the disk.
