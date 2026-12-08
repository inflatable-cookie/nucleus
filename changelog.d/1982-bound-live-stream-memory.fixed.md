The board's live event stream no longer retains a little memory for every frame
it reads. A long-lived stream now cancels its reader when an attempt ends,
instead of settling abort once per chunk, so a board left open for hours keeps a
steady footprint.
