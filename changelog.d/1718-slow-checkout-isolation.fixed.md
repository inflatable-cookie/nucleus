- A slow checkout allocation or inspection no longer holds up planner
  verification, task admission or other tasks. The scheduler now advances up to
  four tasks at once, one at a time per task, and rechecks slot, workspace and
  project limits when slow work finishes.
