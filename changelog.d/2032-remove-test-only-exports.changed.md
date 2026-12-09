Removed dead test-only exports and modules across `shared/` and `client/`, and unexported internal helpers, schemas and constants that only tests imported so tests exercise the live callers directly.
