Handed workers and reviewers the canonical test temp directory instead of the
run-scratch symlink, and added a per-project **Test temp** placement in
Settings → Projects: RAM stays the default, and Scratch drive keeps a run's
test temp on the configured scratch volume through Barge for suites that do not
fit or run in RAM. Because roles bind Unix sockets inside their temp, a
canonical RAM root over the 70-byte socket budget is released and the run takes
the scratch-drive root instead, with the reason logged; a resumed run keeps the
placement it recorded.
