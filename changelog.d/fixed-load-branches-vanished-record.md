- A command no longer fails because another instance was removed while it
  ran. Commands that read every instance's record (`stop --evict`, for
  one) failed with "No such file or directory" when a concurrent `remove`
  archived a record between the listing and the read; the removed instance
  is now left out instead.
