- `newgit serve` keeps each view of `main` a webhook pull or an export
  needs between runs, and composes only what is new since the last
  ([#440](https://github.com/Spheroman/newgit/issues/440)).

  A pull composed `main` twice from scratch (as its target sees it, and
  whole), and an export of a target that withholds something composed
  its view once more: O(history) each, so a one-line change on t3code's
  mirror took 5–8 s to land. The compositions are now kept in the store
  of the tracker the view is rooted at (`refs/newgit/views/…`, never
  served, only for sets that store's readers may already read), and a
  warm one-line pull lands in about 1.5 s. The first pull or export
  after upgrading composes the whole history once.
  `NEWGIT_SERVE_KEPT_VIEWS=off` composes every view per run, as before.
