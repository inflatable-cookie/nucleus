Cancelled and done tasks no longer stay stuck on a child thread that T3 never
bound to a worktree. Nucleus now stops, archives and cleans up after such a
child when it is the one the task's own launch recorded.
