Split the CLI subcommand enums and boxed large engine argument structs so unoptimized parser and test runs fit comfortably inside the 2 MiB default thread stack without raising `RUST_MIN_STACK`.
