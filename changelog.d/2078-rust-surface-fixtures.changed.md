Board UI tests now mount the queue surface through one shared fixture helper that
passes the real Rust invalidator, as the web app does, plus a controlled task
transport (the web app itself relies on the default transport in useRustTasks),
instead of omitting them or passing no-op stubs.
