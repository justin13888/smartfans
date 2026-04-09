format:
    cargo fmt

format-check:
    cargo fmt --check

lint:
    cargo clippy -- -D warnings

lint-fix:
    cargo clippy --fix --allow-dirty --allow-staged

test:
    cargo test

coverage:
    cargo llvm-cov --fail-under-lines 80
