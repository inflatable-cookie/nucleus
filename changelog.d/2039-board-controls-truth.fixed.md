Board controls report what they do:

- A T3 Code outage no longer disables Pause and Stop. The header says "T3 Code unavailable" instead of "Connecting to the queue backend…".
- The paused pill reads "Paused", or "Draining · N active" while tasks are running. It no longer shows "0 active · 0 unconfirmed".
- Dispatch hold is unavailable while orchestration is paused or stopped, and an attempt is refused with a message instead of being ignored.
- Hold, Done, Accept report and Return to work each keep their own typed reason.
