- A Cargo `target/` cloned into a new workspace leaves out the build units
  its last week of builds did not use, so it no longer grows with every
  branch, feature set, and toolchain that ever built in it. Units are
  Cargo's own, kept or left out whole, and every dependency of a unit in
  use is kept however old it is, so what is kept still builds; what is
  left out is built again when needed. `spawn` says how many it left out,
  and `--json` gives the count as `left_out` on a seeded cache.

  A copy of this repository's target that had grown to 510,000 files
  cloned in 4.4 to 5.8 seconds at every spawn; pruned once, the spawns
  after it take 0.8.
