# smartfans

Smart fan controller/automation — adjusts fan speeds based on sensors and configurable rules.

## Packages

- **tracing** + **tracing-subscriber** -- structured logging for daemon/service diagnostics
- **thiserror** -- ergonomic custom error types for fan control and sensor errors
- **tokio** -- async runtime for concurrent sensor polling and fan speed control
- **eyre** + **color-eyre** -- application-level error reporting with context and backtraces

## Quality

Validate changes:

```bash
just test           # correctness
just format-check   # formatting
just lint           # lint
just coverage       # coverage (minimum 80%)
```

All `pub` items need doc comments. Use `thiserror` for domain errors — do not use `Box<dyn Error>` or `anyhow` (project uses `eyre` for app-level error handling). All fallible return types should be `Result<T, E>` with a concrete error type. Avoid `unwrap()` and `expect()` outside of tests.

## Code Style

- Break all logic into their own abstraction (e.g. use structs/traits, modules, packages) so everything is individually testable and verified.
- Use `tracing` primitives for debugging and instrumentation throughout.
- Isolate the non-testable code (e.g., code that directly reaches live operating system APIs) so the scope of manual QA is minimized.
