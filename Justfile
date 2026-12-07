format:
    cargo fmt

format-check:
    cargo fmt --check

lint:
    cargo clippy --all-targets -- -D warnings

lint-fix:
    cargo clippy --fix --all-targets --allow-dirty --allow-staged

test:
    cargo test

coverage:
    cargo llvm-cov --fail-under-lines 80

bench:
    cargo bench
