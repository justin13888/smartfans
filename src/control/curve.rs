//! Response curves: how fan speed scales between a sensor's target and
//! ceiling temperatures.

use serde::{Deserialize, Serialize};

use crate::types::Celsius;

/// One breakpoint of a [`ResponseCurve::Piecewise`] curve.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PiecewisePoint {
    /// Temperature of the breakpoint, in degrees Celsius.
    pub temp_c: f32,
    /// Duty cycle at the breakpoint, as a fraction in `[0.0, 1.0]`.
    pub duty_fraction: f32,
}

/// Describes how fan speed scales between a sensor's target and ceiling
/// temperatures.
///
/// [`evaluate`](ResponseCurve::evaluate) maps a temperature to a *raw duty
/// fraction* in `[0.0, 1.0]`; the controller scales that fraction into a fan
/// group's `[floor, ceiling]` PWM band.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum ResponseCurve {
    /// Linear ramp: `0.0` at the target, `1.0` at the ceiling.
    #[default]
    Linear,

    /// Quadratic (convex) ramp: slower at first, steeper near the ceiling —
    /// keeps fans quieter through the mid-range.
    Quadratic,

    /// Piecewise-linear ramp through user-specified breakpoints.
    ///
    /// Points must be sorted by `temp_c` ascending; the curve is clamped to
    /// the endpoint duty fractions outside the points' temperature range.
    Piecewise {
        /// The breakpoints, sorted by `temp_c` ascending.
        points: Vec<PiecewisePoint>,
    },
}

impl ResponseCurve {
    /// Evaluate the curve at `temp`, returning a raw duty fraction in
    /// `[0.0, 1.0]`.
    ///
    /// - `temp <= target_c` → `0.0` (the fan sits at its floor).
    /// - `temp >= ceiling_c` → `1.0` (the fan reaches its ceiling).
    /// - In between, the value is interpolated according to the curve type.
    #[must_use]
    pub fn evaluate(&self, temp: Celsius, target_c: Celsius, ceiling_c: Celsius) -> f32 {
        let temp = temp.0;
        let target = target_c.0;
        let ceiling = ceiling_c.0;

        if temp <= target {
            return 0.0;
        }
        if temp >= ceiling {
            return 1.0;
        }
        // Reaching here guarantees `target < temp < ceiling`, so the linear
        // fraction below never divides by zero.
        match self {
            Self::Linear => linear_fraction(temp, target, ceiling),
            Self::Quadratic => {
                let fraction = linear_fraction(temp, target, ceiling);
                fraction * fraction
            }
            Self::Piecewise { points } => interpolate_piecewise(points, temp).clamp(0.0, 1.0),
        }
    }
}

/// The position of `temp` within `(target, ceiling)` as a fraction in `(0, 1)`.
fn linear_fraction(temp: f32, target: f32, ceiling: f32) -> f32 {
    (temp - target) / (ceiling - target)
}

/// Linearly interpolate a duty fraction from sorted `(temp, duty)` breakpoints.
///
/// Temperatures outside the points' range clamp to the nearest endpoint's
/// duty fraction.
fn interpolate_piecewise(points: &[PiecewisePoint], temp: f32) -> f32 {
    match points {
        [] => 0.0,
        [only] => only.duty_fraction,
        [first, .., last] => {
            if temp <= first.temp_c {
                return first.duty_fraction;
            }
            if temp >= last.temp_c {
                return last.duty_fraction;
            }
            for pair in points.windows(2) {
                let (lo, hi) = (&pair[0], &pair[1]);
                if temp >= lo.temp_c && temp <= hi.temp_c {
                    let span = hi.temp_c - lo.temp_c;
                    if span <= 0.0 {
                        return lo.duty_fraction;
                    }
                    let fraction = (temp - lo.temp_c) / span;
                    return lo.duty_fraction + fraction * (hi.duty_fraction - lo.duty_fraction);
                }
            }
            // Unreachable for sorted points, but never panic.
            last.duty_fraction
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const TARGET: Celsius = Celsius(70.0);
    const CEILING: Celsius = Celsius(90.0);

    #[test]
    fn linear_curve_endpoints_and_midpoint() {
        let curve = ResponseCurve::Linear;
        assert_eq!(curve.evaluate(Celsius(60.0), TARGET, CEILING), 0.0);
        assert_eq!(curve.evaluate(Celsius(70.0), TARGET, CEILING), 0.0);
        assert_eq!(curve.evaluate(Celsius(90.0), TARGET, CEILING), 1.0);
        assert_eq!(curve.evaluate(Celsius(100.0), TARGET, CEILING), 1.0);
        assert!((curve.evaluate(Celsius(80.0), TARGET, CEILING) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn quadratic_is_convex_below_linear() {
        let linear = ResponseCurve::Linear;
        let quadratic = ResponseCurve::Quadratic;
        let mid = Celsius(80.0);
        let lin = linear.evaluate(mid, TARGET, CEILING);
        let quad = quadratic.evaluate(mid, TARGET, CEILING);
        assert!(quad < lin, "quadratic {quad} should be below linear {lin}");
        assert!((quad - 0.25).abs() < 1e-6);
    }

    #[test]
    fn piecewise_interpolates_between_breakpoints() {
        let curve = ResponseCurve::Piecewise {
            points: vec![
                PiecewisePoint {
                    temp_c: 70.0,
                    duty_fraction: 0.0,
                },
                PiecewisePoint {
                    temp_c: 80.0,
                    duty_fraction: 0.3,
                },
                PiecewisePoint {
                    temp_c: 90.0,
                    duty_fraction: 1.0,
                },
            ],
        };
        // Midway between (80, 0.3) and (90, 1.0).
        let value = curve.evaluate(Celsius(85.0), TARGET, CEILING);
        assert!((value - 0.65).abs() < 1e-6, "got {value}");
    }

    #[test]
    fn piecewise_clamps_to_target_and_ceiling() {
        let curve = ResponseCurve::Piecewise {
            points: vec![
                PiecewisePoint {
                    temp_c: 75.0,
                    duty_fraction: 0.2,
                },
                PiecewisePoint {
                    temp_c: 85.0,
                    duty_fraction: 0.9,
                },
            ],
        };
        assert_eq!(curve.evaluate(Celsius(65.0), TARGET, CEILING), 0.0);
        assert_eq!(curve.evaluate(Celsius(95.0), TARGET, CEILING), 1.0);
    }

    #[test]
    fn degenerate_target_ceiling_does_not_panic() {
        let curve = ResponseCurve::Linear;
        // ceiling below target — invalid config, but evaluate must be safe.
        let value = curve.evaluate(Celsius(60.0), Celsius(80.0), Celsius(50.0));
        assert!((0.0..=1.0).contains(&value));
    }

    #[test]
    fn curve_round_trips_through_json() {
        let curve = ResponseCurve::Piecewise {
            points: vec![
                PiecewisePoint {
                    temp_c: 70.0,
                    duty_fraction: 0.0,
                },
                PiecewisePoint {
                    temp_c: 95.0,
                    duty_fraction: 1.0,
                },
            ],
        };
        let json = serde_json::to_string(&curve).expect("serialize");
        let back: ResponseCurve = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(curve, back);
    }

    proptest! {
        #[test]
        fn evaluate_output_is_always_in_unit_range(
            temp in -50.0_f32..150.0,
            target in 0.0_f32..100.0,
            ceiling in 0.0_f32..150.0,
        ) {
            for curve in [ResponseCurve::Linear, ResponseCurve::Quadratic] {
                let value = curve.evaluate(
                    Celsius(temp),
                    Celsius(target),
                    Celsius(ceiling),
                );
                prop_assert!((0.0..=1.0).contains(&value));
            }
        }

        #[test]
        fn linear_curve_is_monotone_in_temperature(
            t1 in 0.0_f32..120.0,
            delta in 0.0_f32..40.0,
        ) {
            let curve = ResponseCurve::Linear;
            let lower = curve.evaluate(Celsius(t1), TARGET, CEILING);
            let higher = curve.evaluate(Celsius(t1 + delta), TARGET, CEILING);
            prop_assert!(higher >= lower);
        }

        #[test]
        fn quadratic_never_exceeds_linear(temp in 0.0_f32..120.0) {
            let lin = ResponseCurve::Linear.evaluate(Celsius(temp), TARGET, CEILING);
            let quad =
                ResponseCurve::Quadratic.evaluate(Celsius(temp), TARGET, CEILING);
            prop_assert!(quad <= lin + 1e-6);
        }
    }
}
