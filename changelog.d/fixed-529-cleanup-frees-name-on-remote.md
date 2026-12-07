- `newgit cleanup` takes an instance whose workspace was deleted by hand
  off the remote too, as `remove` does, so spawning the name again
  registers it there
  ([#529](https://github.com/Spheroman/newgit/issues/529)).

  Workspaces are disposable, so `rm -rf` and then `cleanup` is a normal
  way to finish an instance. `cleanup` freed the name here but left the
  instance registered on the remote, with its forks and token, so the
  next `spawn` of the name was refused there (`409: instance … already
  exists`) and none of its checkpoints reached the remote. Now `cleanup`
  removes it and forgets its forks. When the remote can't be reached it
  still finishes locally, says what it left there, and the next `spawn`
  of the name takes it off before registering. It never deletes work the
  remote holds that no checkpoint, branch, or tag here does: that
  instance is left as it is, with how to bring the work here. `cleanup`
  and `remove` take an instance off the remote it is registered on and
  no other: when `[remote]` names a different one, an instance of that
  name there is left alone.
