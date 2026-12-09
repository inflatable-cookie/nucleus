Runway edits honour the milestone barrier, and one damaged task no longer stalls reconciliation:

- Replacing a runway through `lane.put` now starts Milestone QA when it completes the last member lane, as the runway commands already did.
- An unreadable task no longer stops runway or milestone reconciliation, or the task list. The lane notice names the unreadable task, and an unreadable Milestone QA task is logged while other milestones proceed.
