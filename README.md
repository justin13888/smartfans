# smartfans

Smart fan controller/automation — adjusts fan speeds based on sensors and configurable rules.

## Prerequisites

- [Rust (rustup)](https://rustup.rs) -- language runtime and toolchain
- [just](https://github.com/casey/just) -- command runner
- [Lefthook](https://github.com/evilmartians/lefthook) -- git hooks manager
- [cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov) -- code coverage tool

## Quick Start

```bash
cargo build
cargo run
```

## Development

| Command          | Description             |
| ---------------- | ----------------------- |
| `cargo build`    | Build the project       |
| `cargo run`      | Run the application     |
| `just test`      | Run tests               |
| `just format`    | Format code             |
| `just lint-fix`  | Lint and auto-fix       |
| `just coverage`  | Run coverage (min 80%)  |

## Tech Stack

- **Runtime:** Rust (stable)
- **Formatter:** rustfmt
- **Linter:** Clippy
- **Key Dependencies:** tracing, tracing-subscriber, thiserror, tokio, eyre, color-eyre

## Git Hooks

This project uses Lefthook. Pre-commit hooks auto-fix formatting and linting on staged files. Pre-push hooks run format checks, lint checks, tests, and coverage.

## CI/CD

GitHub Actions runs format checks, linting, tests, and coverage on pushes to `master` and pull requests.

## Code Coverage

This project uses [`cargo-llvm-cov`](https://github.com/taiki-e/cargo-llvm-cov) for LLVM-based code coverage. CI enforces a minimum of 80% line coverage.

```bash
just coverage
```

## License

AGPL-3.0 -- see [LICENSE](LICENSE) for details.
