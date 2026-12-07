Handed workers and reviewers the canonical test temp directory instead of the
run-scratch symlink, and added a per-project **Test temp** placement in
Settings → Projects: RAM stays the default, and Scratch drive keeps a run's
test temp on the configured scratch volume for suites that do not fit or run in
RAM. A resumed run keeps the placement it recorded.
