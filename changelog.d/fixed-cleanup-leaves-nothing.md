- `newgit cleanup` after the last instance is removed leaves nothing under
  the workspace root: the source template and its lock went unclaimed but
  were kept forever, and the root stayed. A template is now collected like
  any other once no instance uses it, and the next `spawn` makes it again.
