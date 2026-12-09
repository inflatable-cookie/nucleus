Fixed revoked runs whose checkout or run scratch directory is already absent
from staying stuck in a stopping wait forever. The local process census now
verifies absent custody paths against their canonical user-owned ancestor and
checks live process working directories (including deleted working directories),
settling custody across cancelled and externally merged tasks when no process
matches and keeping the wait while a process still occupies the deleted path.
Repeated unchanged pass error logs are now deduplicated per state change.
