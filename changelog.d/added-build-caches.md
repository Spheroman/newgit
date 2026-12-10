- Build caches need no configuration. An ignored directory holding a
  `CACHEDIR.TAG` (Cargo's `target/`) goes with `stop --evict` and
  `remove` as declared `disposable` output does; the project's last copy
  moves into `.newgit/caches/` instead of being deleted. `spawn` and
  `start` clone each missing cache, copy-on-write, from the freshest copy
  in another workspace, before anything runs in the workspace, or move
  the stored copy back in; where the filesystem cannot clone, nothing is
  copied. A venv is never cloned, a tagged directory holding a Git
  repository is not a cache, and neither is a path a tracker other than
  `root` owns or a tagged directory holding a tracked file or one Git
  does not ignore. A cache
  also declared `disposable` is still a cache. Each dropped cache says
  why. `--json` reports them in a new `caches` list on `spawn`,
  `spawn --from-checkpoint`, `start`, `stop` and `remove`.

  On one machine, 14 Rust workspaces held 121.5 GiB of `target/` and
  filled the disk.
