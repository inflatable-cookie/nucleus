`AGENTS.md` now asks for each Rust selector once across every affected crate
(`effigy engine:clippy -p A -p B`) on this host, instead of one run per crate
split between local and remote machines. Crates share one target directory, so
their common dependencies build once. A named `linux-x86_64` run stays for
changes that touch Linux-specific code.
