Board UI tests now mount the queue surface through one shared fixture helper that passes the same Rust invalidator and task transport as the web app, instead of omitting them or passing no-op stubs.
