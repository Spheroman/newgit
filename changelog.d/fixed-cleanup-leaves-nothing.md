- `newgit cleanup` after the last instance is removed leaves the
  workspace root empty. The source template was kept forever; it is now
  collected like the sparse templates once no instance uses it, and the
  next `spawn` makes it again. Template locks moved from beside the
  templates to `.newgit/local/`, and are never unlinked; cleanup deletes
  the ones the old layout left in the workspace root.
