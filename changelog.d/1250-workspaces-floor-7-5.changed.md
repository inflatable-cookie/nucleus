A workspace creation whose data home cannot be observed no longer refuses on that alone: the live-data-home check falls back to comparing paths, so volume admission is skipped where it used to fail.
