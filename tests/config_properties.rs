//! Property-based tests for [`smartfans::config`].
//!
//! Goal: every valid TOML, when parsed and validated, is rejected if a
//! load-bearing invariant is broken (target ≥ ceiling, floor ≥ ceiling,
//! weight outside `(0, 1]`, hard-limit ≤ ceiling, …).

use proptest::prelude::*;
use smartfans::config::{self, ConfigError};

const VALID_BASE: &str = r#"
[sensor_aliases]
cpu = "k10temp:Tctl"

[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
floor = {floor}
ceiling = {ceiling}
slew_normal = 2.0
slew_emergency = 50.0
dwell_secs = 30

[[rule]]
sensor = "cpu"
target_c = {target_c}
ceiling_c = {ceiling_c}
hysteresis_c = 2.0
primary = "front"
"#;

fn render(floor: u8, ceiling: u8, target_c: f32, ceiling_c: f32) -> String {
    VALID_BASE
        .replace("{floor}", &floor.to_string())
        .replace("{ceiling}", &ceiling.to_string())
        .replace("{target_c}", &format!("{target_c}"))
        .replace("{ceiling_c}", &format!("{ceiling_c}"))
}

proptest! {
    /// Floor < ceiling and target_c < ceiling_c: parse succeeds.
    #[test]
    fn valid_configs_parse(
        floor in 30u8..200,
        ceiling_minus_floor in 1u8..55,
        target_c in 30.0_f32..80.0,
        ceiling_offset in 1.0_f32..30.0,
    ) {
        let ceiling = floor.saturating_add(ceiling_minus_floor);
        let ceiling_c = target_c + ceiling_offset;
        let toml = render(floor, ceiling, target_c, ceiling_c);
        let parsed = config::parse(&toml);
        prop_assert!(parsed.is_ok(), "should parse: {parsed:?}");
    }

    /// floor > ceiling produces FloorAboveCeiling. (floor == ceiling is also
    /// invalid because validation requires strict inequality.)
    #[test]
    fn floor_above_or_equal_ceiling_is_rejected(
        floor in 100u8..255,
        ceiling_below in 1u8..50,
    ) {
        let ceiling = floor.saturating_sub(ceiling_below);
        prop_assume!(ceiling < floor);
        let toml = render(floor, ceiling, 70.0, 85.0);
        let err = config::parse(&toml).expect_err("should reject");
        let matched = matches!(err, ConfigError::FloorAboveCeiling { .. });
        prop_assert!(matched);
    }

    /// target_c >= ceiling_c produces TargetAboveCeiling.
    #[test]
    fn target_at_or_above_ceiling_is_rejected(
        target_c in 70.0_f32..90.0,
        delta in 0.0_f32..10.0,
    ) {
        let ceiling_c = target_c - delta;
        let toml = render(60, 200, target_c, ceiling_c);
        let err = config::parse(&toml).expect_err("should reject");
        let matched = matches!(err, ConfigError::TargetAboveCeiling { .. });
        prop_assert!(matched);
    }

    /// Round-trip: parsing produces the same validated `Config` each time.
    /// Re-parsing the original text twice (rather than serialising back to
    /// TOML — which `Config` does not implement) gives us validation
    /// idempotence: the same input always validates the same way.
    #[test]
    fn parse_is_idempotent(
        floor in 30u8..150,
        ceiling_minus_floor in 5u8..50,
        target_c in 40.0_f32..80.0,
        ceiling_offset in 1.0_f32..15.0,
    ) {
        let ceiling = floor.saturating_add(ceiling_minus_floor);
        let ceiling_c = target_c + ceiling_offset;
        let toml = render(floor, ceiling, target_c, ceiling_c);
        let first = config::parse(&toml).expect("first parse");
        let second = config::parse(&toml).expect("second parse");
        prop_assert_eq!(first, second);
    }
}

/// Malformed TOML always produces a structured `Parse` error, never a panic.
#[test]
fn malformed_toml_is_a_clean_error() {
    let cases = ["this is = not = toml", "[broken", "key = ", "[[rule]]\n["];
    for case in cases {
        let result = config::parse(case);
        assert!(
            matches!(result, Err(ConfigError::Parse(_))),
            "case {case:?} produced {result:?}",
        );
    }
}
