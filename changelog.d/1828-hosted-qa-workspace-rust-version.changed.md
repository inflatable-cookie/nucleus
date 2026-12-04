Hosted Nucleus QA now reads the Rust version from the workspace manifest and
uses it for dependency fetching and project checks, while keeping the pinned
bootstrap toolchain for installing CLI tools.
