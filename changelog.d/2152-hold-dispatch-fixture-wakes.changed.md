The service hold-dispatch fixture now wakes its task when the fake host
publishes a new shell snapshot, the change the real host announces as a thread
hint, so the hold, question and release passes run in seconds instead of
waiting out the scheduler's host-recheck delays.
