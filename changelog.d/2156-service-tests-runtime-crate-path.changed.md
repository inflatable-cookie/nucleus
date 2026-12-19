The `nucleus-service` tests now read the crate path at run time instead of embedding the worktree path at compile time, so a fresh worktree can reuse cached builds.
