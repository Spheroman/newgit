- Build caches need no configuration. An ignored directory holding a
  `CACHEDIR.TAG` (Cargo's `target/`) is dropped by `stop --evict` and
  `remove` as declared `disposable` output is, and named as a cache. A
  workspace `spawn` or `start` makes that lacks one another instance has
  gets a copy-on-write clone of the newest, in the background, so the
  first build is incremental and costs almost no disk; where the
  filesystem cannot clone, nothing is copied. `keep_caches = true` in
  `~/.newgit/config.toml` keeps caches through an eviction instead.

  On one machine, 14 Rust workspaces held 121.5 GiB of `target/` and
  filled the disk. In `--json`, a cache's `disposed` entry has `resource`
  and `files` null, and an eviction reports `kept`.
