//! `smartfansctl tuning`.

#![expect(
    clippy::let_underscore_must_use,
    reason = "writing to a String cannot fail"
)]

use std::fmt::Write as _;

use smartfans::tuning::{Finding, SelfTuner, TuningReport};

/// Render the report for people.
pub fn render(report: &TuningReport) -> String {
    let mut out = String::new();
    for group in &report.groups {
        let finding = match group.advice.finding {
            Finding::WellTuned => "well tuned",
            Finding::Restless => "restless",
            Finding::CouldBeQuieter => "could be quieter",
            Finding::NotEnoughAirflow => "not enough airflow",
            Finding::NotEnoughData => "not enough data yet",
            Finding::OnlyObserving => "only observing",
        };
        let _ = writeln!(out, "{}: {finding}", group.id);
        let _ = writeln!(out, "  {}", group.advice.reason);
        if let Some(change) = &group.advice.change {
            let _ = writeln!(out, "  {change}");
        }
    }
    let _ = writeln!(
        out,
        "\nFans            per hour: moves  turns   average  at floor  at ceiling"
    );
    for group in &report.groups {
        for (window, signals) in [("1 h", &group.hour), ("24 h", &group.day)] {
            let _ = writeln!(
                out,
                "  {:<16} {window:>4} {:>6.0} {:>6.0} {:>7.0} % {:>7.0} % {:>9.0} %",
                group.id.0,
                signals.movements,
                signals.reversals,
                signals.duty * 100.0,
                signals.at_floor * 100.0,
                signals.at_ceiling * 100.0,
            );
        }
    }
    let _ = writeln!(
        out,
        "\nTemperatures          average  highest  past target  past ceiling"
    );
    for sensor in &report.sensors {
        for (window, signals) in [("1 h", &sensor.hour), ("24 h", &sensor.day)] {
            let _ = writeln!(
                out,
                "  {:<14} {window:>4} {:>5.0} °C {:>5.0} °C {:>10.0} % {:>11.0} %",
                sensor.name,
                signals.average,
                signals.highest,
                signals.past_target * 100.0,
                signals.past_ceiling * 100.0,
            );
        }
    }
    let _ = writeln!(out, "\nSelf-tuner (only a comparison; the curves decide)");
    for group in &report.groups {
        let found = match &group.self_tuner {
            SelfTuner::Waiting { reason } => {
                let _ = writeln!(out, "  {}: {reason}", group.id);
                continue;
            }
            SelfTuner::Compared(found) => found,
        };
        let _ = writeln!(out, "  {:<16} curves   self-tuner", group.id.0);
        for (what, curves, tuner) in [
            ("average duty", found.curves.duty, found.tuner.duty),
            ("at floor", found.curves.at_floor, found.tuner.at_floor),
        ] {
            let (curves, tuner) = (curves * 100.0, tuner * 100.0);
            let _ = writeln!(out, "    {what:<13} {curves:>5.0} %   {tuner:>8.0} %");
        }
        for (what, curves, tuner) in [
            ("moves per h", found.curves.movements, found.tuner.movements),
            ("turns per h", found.curves.reversals, found.tuner.reversals),
        ] {
            let _ = writeln!(out, "    {what:<13} {curves:>5.0}     {tuner:>8.0}");
        }
        for part in &found.highest {
            let _ = writeln!(
                out,
                "    {:<13} {:>5.0} °C  {:>8.0} °C at most",
                part.sensor, part.curves, part.tuner,
            );
        }
    }
    for group in &report.groups {
        let Some(found) = &group.calibration else {
            continue;
        };
        let _ = writeln!(
            out,
            "\nCalibration of {}, from {:.0} % to {:.0} %",
            group.id,
            found.low * 100.0,
            found.high * 100.0,
        );
        for effect in &found.effects {
            if effect.is_measurable() {
                let _ = writeln!(
                    out,
                    "  {:<14} {:>5.1} °C cooler (± {:.1})",
                    effect.sensor, effect.cooler, effect.uncertainty,
                );
            } else {
                let _ = writeln!(out, "  {:<14} no measurable effect", effect.sensor);
            }
        }
        for note in &group.notes {
            let _ = writeln!(out, "  {note}");
        }
    }
    out
}
