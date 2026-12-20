//! Fuzz-style robustness checks: every input parses to a structured error or
//! a valid value, never a panic. Runs on stable Rust under `proptest` so the
//! sweep is part of `just test` rather than a separate `cargo-fuzz` workflow.

#![expect(
    clippy::let_underscore_must_use,
    reason = "only the absence of a panic is tested"
)]

use proptest::prelude::*;
use smartfans::config;
use smartfans::ipc::{Request, Response};

proptest! {
    /// Arbitrary text never panics the config parser. Any input is either a
    /// valid `Config` or a structured `ConfigError`.
    #[test]
    fn config_parser_never_panics(input in any::<String>()) {
        let _ = config::parse(&input);
    }

    /// Arbitrary text that *looks* like TOML (a key=value followed by garbage)
    /// also never panics, exercising the partial-parse paths.
    #[test]
    fn config_parser_partial_toml_is_handled(
        prefix in "[a-z]{1,8} = [a-z0-9 \"]{0,40}\n",
        garbage in any::<String>(),
    ) {
        let _ = config::parse(&format!("{prefix}{garbage}"));
    }

    /// Arbitrary byte streams either decode to a typed `Request` or produce a
    /// `serde_json` error — never a panic.
    #[test]
    fn ipc_request_decode_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..1024)) {
        let _: Result<Request, _> = serde_json::from_slice(&bytes);
    }

    /// Same for `Response`.
    #[test]
    fn ipc_response_decode_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..1024)) {
        let _: Result<Response, _> = serde_json::from_slice(&bytes);
    }

    /// JSON that's well-formed UTF-8 but not a Request structure decodes to an
    /// error, never a panic.
    #[test]
    fn ipc_request_decode_arbitrary_strings(input in any::<String>()) {
        let _: Result<Request, _> = serde_json::from_str(&input);
    }
}
