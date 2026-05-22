//! Integration test: load every fixture under `tests/fixtures/config/`.
//!
//! Valid fixtures must load successfully; invalid fixtures must be rejected,
//! and when an `.expected_error` companion file exists the produced error must
//! contain its (trimmed) text.

use std::fs;
use std::path::PathBuf;

use smartfans::config;

/// Absolute path to the config-fixtures directory.
fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/config")
}

/// Every `.toml` file directly inside `dir`, sorted for determinism.
fn toml_files(dir: &PathBuf) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
        .collect();
    files.sort();
    files
}

#[test]
fn every_valid_fixture_loads() {
    let files = toml_files(&fixtures_dir().join("valid"));
    assert!(files.len() >= 2, "expected at least 2 valid fixtures");
    for path in files {
        config::load(&path)
            .unwrap_or_else(|err| panic!("valid fixture {} failed to load: {err}", path.display()));
    }
}

#[test]
fn every_invalid_fixture_is_rejected() {
    let files = toml_files(&fixtures_dir().join("invalid"));
    assert!(files.len() >= 3, "expected at least 3 invalid fixtures");
    for path in files {
        let err = config::load(&path).expect_err(&format!(
            "invalid fixture {} unexpectedly loaded",
            path.display(),
        ));

        let expected_path = path.with_extension("expected_error");
        if let Ok(expected) = fs::read_to_string(&expected_path) {
            let expected = expected.trim();
            assert!(
                err.to_string().contains(expected),
                "fixture {}: error {:?} does not contain expected {:?}",
                path.display(),
                err.to_string(),
                expected,
            );
        }
    }
}
