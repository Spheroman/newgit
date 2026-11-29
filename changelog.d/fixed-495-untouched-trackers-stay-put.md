- A `git push` exports an instance's branch only to the `branches = true`
  targets that ship something its work changed, and suggests a pull request
  only there; `spawn --from-checkpoint` fetches no tracker it already has
  and keeps its restore's safety checkpoint local
  ([#495](https://github.com/Spheroman/newgit/issues/495)).

  An instance that dropped t3code exported a branch identical to t3code's
  `main` to the t3code mirror on its first push, told the agent to open a
  pull request of it (an empty one), then fetched the mirror's whole history
  (281,000 objects) back into the workspace: 6.8–18 s per push. A dropped
  tracker's branch sits wherever the instance's base pinned it, which can be
  ahead of this machine's `main` of it, and that read as work. Dropped
  trackers are never work now, nor is a branch the remote's `main` already
  holds, and a branch whose commits are the workspace's own is recorded
  with a ref move instead of a fetch. Spawning from a checkpoint fetched
  every tracker in its list, dropped ones included, and pushed the pins of
  every bound tracker (`site`, `agent-notes`) to the remote for a safety
  checkpoint of an instance nobody had touched; neither happens now.
