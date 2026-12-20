//! What the signals mean, and what to change.

use serde::{Deserialize, Serialize};

use crate::ipc::{DaemonState, GroupState};

use super::{GroupCalibration, GroupSignals, SensorTuning};

/// Minutes to watch before saying anything.
const ENOUGH_MINUTES: f32 = 60.0;
/// Reversals per hour that people find restless. A load that comes and goes
/// causes two each time.
const RESTLESS: f32 = 12.0;
/// Share of time past a sensor's ceiling that is too much.
const TOO_HOT: f32 = 0.01;
/// How far below its ceiling a part must always stay, in degrees Celsius, before
/// its fans count as faster than needed.
const COOL: f32 = 8.0;
/// Least distance to keep between target and ceiling. Any steeper and small
/// changes in temperature move the fans a lot.
const GENTLE: f32 = 10.0;

/// Least effect worth speeding fans up for, in degrees Celsius.
const WORTHWHILE: f32 = 2.0;

/// The conclusion about a fan group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Finding {
    /// Nothing to improve.
    WellTuned,
    /// The fans keep speeding up and slowing down.
    Restless,
    /// The parts stay cooler than they need to be.
    CouldBeQuieter,
    /// The parts get too hot with the fans at their fastest.
    NotEnoughAirflow,
    /// It has not been watched for long enough.
    NotEnoughData,
    /// The daemon does not control the fans, so only their steadiness can be
    /// judged.
    OnlyObserving,
}

impl Finding {
    /// The conclusion in a few words.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::WellTuned => "well tuned",
            Self::Restless => "restless",
            Self::CouldBeQuieter => "could be quieter",
            Self::NotEnoughAirflow => "not enough airflow",
            Self::NotEnoughData => "not enough data yet",
            Self::OnlyObserving => "only observing",
        }
    }
}

/// The conclusion about a fan group, with its reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Advice {
    /// The conclusion.
    pub finding: Finding,
    /// What it is based on.
    pub reason: String,
    /// Which setting to change, and how. `None` if none would help.
    pub change: Option<String>,
}

/// Judge a group by what it did over a day.
pub(super) fn judge(
    state: &DaemonState,
    group: &GroupState,
    day: &GroupSignals,
    sensors: &[SensorTuning],
) -> Advice {
    let advice = |finding, reason: String, change: Option<String>| Advice {
        finding,
        reason,
        change,
    };
    if day.minutes < ENOUGH_MINUTES {
        let left = (ENOUGH_MINUTES - day.minutes).ceil();
        let reason = format!("Watched for {:.0} min; {left:.0} more to go", day.minutes);
        return advice(Finding::NotEnoughData, reason, None);
    }
    // What it cools, with what was measured.
    let cooled: Vec<_> = group
        .cools
        .iter()
        .filter_map(|edge| {
            let sensor = state.sensors.iter().find(|s| s.name == edge.sensor)?;
            let measured = sensors.iter().find(|s| s.name == edge.sensor)?;
            Some((sensor, &measured.day))
        })
        .collect();

    let hottest = cooled
        .iter()
        .max_by(|a, b| a.1.past_ceiling.total_cmp(&b.1.past_ceiling));
    if let Some((sensor, measured)) = hottest
        && measured.past_ceiling > TOO_HOT
        && !state.observing
    {
        let reason = format!(
            "{} was past {:.0} °C for {:.0} % of the time, where the fans can do no more",
            sensor.name,
            sensor.ceiling,
            measured.past_ceiling * 100.0,
        );
        let change = if group.ceiling < 1.0 {
            format!("Raise the ceiling of {}", group.id)
        } else {
            "No setting helps: clean the filters and heatsink, or add fans".to_owned()
        };
        return advice(Finding::NotEnoughAirflow, reason, Some(change));
    }

    let rate = format!("It changed direction {:.0} times an hour", day.reversals);
    let follows = day.follows.first().map(|(sensor, _)| sensor.as_str());
    if day.reversals > RESTLESS {
        let change = follows.map_or_else(
            || format!("Raise dwell_secs of {}", group.id),
            |sensor| {
                format!(
                    "Double average_secs of {sensor}, then dwell_secs of {}",
                    group.id
                )
            },
        );
        return advice(Finding::Restless, rate, Some(change));
    }
    if state.observing {
        return advice(Finding::OnlyObserving, rate, None);
    }

    // The sensor that kept the fans above their floor, if it was never warm.
    let followed = cooled
        .iter()
        .find(|(sensor, _)| Some(sensor.name.as_str()) == follows);
    if let Some((sensor, measured)) = followed
        && day.at_floor < 0.8
        && measured.highest < sensor.ceiling - COOL
        && sensor.target + 5.0 <= sensor.ceiling - GENTLE
    {
        let reason = format!(
            "{} never got past {:.0} °C, {:.0} °C below its limit",
            sensor.name,
            measured.highest,
            sensor.limit - measured.highest,
        );
        let change = format!(
            "Raise target_c of {} to {:.0}",
            sensor.name,
            sensor.target + 5.0
        );
        return advice(Finding::CouldBeQuieter, reason, Some(change));
    }
    advice(
        Finding::WellTuned,
        format!("{rate}, and nothing got too hot"),
        None,
    )
}

/// What a calibration says about the configuration.
pub(super) fn notes(group: &GroupState, measured: &GroupCalibration) -> Vec<String> {
    let id = &group.id;
    let mut notes = Vec::new();
    if let (Some(low), Some(high)) = (measured.low_rpm, measured.high_rpm)
        && high <= low + low / 10
    {
        notes.push(format!(
            "{id} did not speed up ({low} RPM at the low duty, {high} at the high one), so its \
             header may ignore smartfans"
        ));
    }
    for effect in &measured.effects {
        let cools = group.cools.iter().any(|edge| edge.sensor == effect.sensor);
        match (cools, effect.is_measurable()) {
            (true, false) => notes.push(format!(
                "{id} has no measurable effect on {}. If that stays so under load, remove it from \
                 its cools",
                effect.sensor,
            )),
            // A small effect is not worth any noise.
            (false, true) if effect.cooler >= WORTHWHILE => notes.push(format!(
                "{id} also cools {}, by {:.0} °C. Consider adding it to its cools",
                effect.sensor, effect.cooler,
            )),
            _ => {}
        }
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::sample_state;
    use crate::tuning::{Effect, SensorSignals};

    /// Judge the sample's first group, which follows a CPU with target 70,
    /// ceiling 87 and limit 95.
    fn find(
        adjust: impl FnOnce(&mut DaemonState, &mut GroupSignals, &mut SensorSignals),
    ) -> Advice {
        let mut state = sample_state();
        let mut day = GroupSignals {
            minutes: 600.0,
            reversals: 4.0,
            at_floor: 0.5,
            follows: vec![("cpu".to_owned(), 0.5)],
            ..GroupSignals::default()
        };
        let mut cpu = SensorSignals {
            minutes: 600.0,
            highest: 82.0,
            ..SensorSignals::default()
        };
        adjust(&mut state, &mut day, &mut cpu);
        let cpu = SensorTuning {
            name: "cpu".to_owned(),
            hour: cpu.clone(),
            day: cpu,
        };
        judge(&state, &state.groups[0], &day, &[cpu])
    }

    #[test]
    fn each_finding_names_the_setting_to_change() {
        assert_eq!(find(|_, _, _| ()).finding, Finding::WellTuned);

        let advice = find(|_, day, _| day.minutes = 5.0);
        assert_eq!(advice.finding, Finding::NotEnoughData);

        let advice = find(|_, day, _| day.reversals = 44.0);
        assert_eq!(advice.finding, Finding::Restless);
        assert!(
            advice
                .change
                .expect("change")
                .contains("average_secs of cpu")
        );

        let advice = find(|_, _, cpu| cpu.highest = 75.0);
        assert_eq!(advice.finding, Finding::CouldBeQuieter);
        assert_eq!(
            advice.change.as_deref(),
            Some("Raise target_c of cpu to 75")
        );

        let hot = |_: &mut DaemonState, _: &mut GroupSignals, cpu: &mut SensorSignals| {
            cpu.past_ceiling = 0.05;
        };
        let advice = find(hot);
        assert_eq!(advice.finding, Finding::NotEnoughAirflow);
        assert!(advice.change.expect("change").contains("No setting helps"));
    }

    #[test]
    fn it_stops_asking_for_quiet_before_the_curve_gets_steep() {
        let advice = find(|state, _, cpu| {
            state.sensors[0].target = 75.0;
            cpu.highest = 70.0;
        });
        assert_eq!(advice.finding, Finding::WellTuned);
    }

    #[test]
    fn a_calibration_corrects_the_list_of_what_is_cooled() {
        let effect = |sensor: &str, cooler| Effect {
            sensor: sensor.to_owned(),
            cooler,
            uncertainty: 0.5,
            lag_secs: None,
        };
        let state = sample_state();
        let measured = GroupCalibration {
            id: state.groups[0].id.clone(),
            at_ms: 0,
            low: 0.25,
            high: 0.75,
            low_rpm: Some(900),
            high_rpm: Some(910),
            effects: vec![effect("cpu", 6.0), effect("gpu", 4.0), effect("disk", 0.1)],
        };
        let notes = notes(&state.groups[0], &measured);
        assert_eq!(notes.len(), 3, "{notes:?}");
        assert!(notes[0].contains("did not speed up"));
        assert!(notes[1].contains("also cools gpu, by 4 °C"));
        assert!(notes[2].contains("no measurable effect on disk"));
    }

    #[test]
    fn observing_says_nothing_about_cooling() {
        let advice = find(|state, _, cpu| {
            state.observing = true;
            cpu.past_ceiling = 0.5;
        });
        assert_eq!(advice.finding, Finding::OnlyObserving);
    }
}
