- `newgit cleanup` collects the source template once no instance uses it,
  as it already did sparse templates; it was kept forever. The next
  `spawn` makes it again. Its lock file stays, never unlinked.
