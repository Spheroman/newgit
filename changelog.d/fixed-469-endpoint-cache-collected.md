- `newgit serve`'s garbage collection now empties the per-fetch
  composer's cache (`<data>/endpoint/<owner>/<project>/`)
  ([#469](https://github.com/Spheroman/newgit/issues/469)).

  Every view composed for a reader who reads more than its store's
  audience left a whole copy of its history there, plus refs in the
  composer's store that kept every earlier composition alive, and nothing
  ever removed them, so the directory grew with every landing. All of it
  is a cache the next fetch makes again from the project's stores, to the
  same ids, so each pass removes it, holding the compose lock, and keeps
  only a view a fetch is being served from at that moment. A deleted
  project's cache goes the same way. The first such fetch after a pass
  composes from scratch; `GET /v1/serve/status` counts the caches
  emptied (`gc.last.endpoints`) and the views kept (`views_serving`).
