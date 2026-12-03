//! What the service says about the fans.
//!
//! Three things make the status: what the board allows (the worker's probe),
//! what the profile asks (its curves) and what the controller is doing (the
//! worker's frames). [`merge`] joins them; [`Watch`] decides when a change is
//! worth telling clients about.

use syspilot_proto::message::{FanAvailability, FanChannelStatus, FanPhase, FanRuntime, FanStatus};
use syspilot_proto::profile::{FanCurve, Profile};

/// The curves the controller is to follow: the enabled ones, in place.
/// Compare with these and copy ([`enabled_curves`]) only when they differ.
pub fn enabled(profile: &Profile) -> impl Iterator<Item = &FanCurve> + Clone {
    profile.fans.iter().filter(|curve| curve.enabled)
}

/// A copy of [`enabled`], for a plan that is handed over.
pub fn enabled_curves(profile: &Profile) -> Vec<FanCurve> {
    enabled(profile).cloned().collect()
}

/// Joins the board's `layout`, the profile's `curves` and the controller's
/// `runtime` into the status clients see.
///
/// `fan_control` is whether this service accepts curves. A worker that was
/// built with fan control while the service was not never gets a plan, so
/// "controllable" would be a promise nobody keeps; it reads as not in the
/// build.
pub fn merge(
    layout: &FanStatus,
    curves: &[FanCurve],
    runtime: &[FanRuntime],
    fan_control: bool,
) -> FanStatus {
    let availability = match &layout.availability {
        FanAvailability::Controllable if !fan_control => FanAvailability::NotInBuild,
        other => other.clone(),
    };
    let controllable = availability == FanAvailability::Controllable;
    // Only a controllable board has a controller whose word counts.
    let runtime = if controllable { runtime } else { &[] };
    let curve_of = |channel: &str| curves.iter().find(|curve| curve.channel == channel);
    let runtime_of = |channel: &str| runtime.iter().find(|entry| entry.channel == channel);

    let fill = |mut status: FanChannelStatus| {
        if let Some(curve) = curve_of(&status.channel) {
            status.curve = curve.points.clone();
            status.sources = curve.sources.clone();
            status.active = controllable && curve.enabled;
        }
        if let Some(entry) = runtime_of(&status.channel) {
            status.phase = entry.phase;
            status.target_duty_pct = entry.target_duty_pct;
            status.problem = entry.problem.clone();
        }
        status
    };

    let mut channels: Vec<FanChannelStatus> = layout.channels.iter().cloned().map(fill).collect();
    // A curve on a channel the entry does not list, and a channel the
    // controller reports that the entry does not explain (a stored record of
    // a crashed predecessor, kept untouched), are shown with what the
    // controller said about them, so the mistake has a place to appear. A
    // board with no channels has nowhere to put them.
    if !layout.channels.is_empty() {
        let unlisted = curves
            .iter()
            .map(|curve| &curve.channel)
            .chain(runtime.iter().map(|entry| &entry.channel));
        for key in unlisted {
            if channels.iter().any(|known| known.channel == *key) {
                continue;
            }
            channels.push(fill(FanChannelStatus {
                channel: key.clone(),
                label: key.clone(),
                phase: FanPhase::Bios,
                ..FanChannelStatus::default()
            }));
        }
    }
    FanStatus { availability, board: layout.board.clone(), channels }
}

/// Remembers what clients were last told about the controller and says
/// whether a new report changes anything they show.
///
/// The target duty is compared in steps of five points: a curve follows the
/// temperature by the degree, and a status event for every percent would
/// wake every client for nothing a person can read.
#[derive(Debug, Default)]
pub struct Watch {
    told: Vec<(String, FanPhase, Option<u8>, Option<String>)>,
}

/// Width of the steps in which a changing target counts as a change.
const TARGET_STEP: u8 = 5;

impl Watch {
    /// Takes `runtime` as the new report. `true` when it differs from the
    /// last one in a channel, its phase, its problem or its rounded target.
    pub fn changed(&mut self, runtime: &[FanRuntime]) -> bool {
        let step = |entry: &FanRuntime| entry.target_duty_pct.map(|duty| duty / TARGET_STEP);
        // Compared in place: this runs on every sample, and almost always
        // finds the same report, which must not cost a copy of its strings.
        let same = self.told.len() == runtime.len()
            && self.told.iter().zip(runtime).all(|((channel, phase, target, problem), entry)| {
                *channel == entry.channel
                    && *phase == entry.phase
                    && *target == step(entry)
                    && *problem == entry.problem
            });
        if same {
            return false;
        }
        self.told = runtime
            .iter()
            .map(|entry| (entry.channel.clone(), entry.phase, step(entry), entry.problem.clone()))
            .collect();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syspilot_proto::profile::CurvePoint;

    fn channel(pwm: u8, label: &str) -> FanChannelStatus {
        FanChannelStatus {
            channel: format!("board.pwm{pwm}"),
            label: label.into(),
            tach_sensor: Some(format!("board.fan{pwm}")),
            min_duty_pct: 20,
            ..FanChannelStatus::default()
        }
    }

    fn layout(availability: FanAvailability) -> FanStatus {
        FanStatus {
            availability,
            board: "ACME B550".into(),
            channels: vec![channel(1, "CPU fan"), channel(2, "Case fan")],
        }
    }

    fn curve(pwm: u8, enabled: bool) -> FanCurve {
        FanCurve {
            channel: format!("board.pwm{pwm}"),
            enabled,
            sources: vec!["cpu.package.temp".into()],
            points: vec![CurvePoint(30, 20), CurvePoint(80, 100)],
            hysteresis_c: 2,
            min_duty_pct: 0,
            ramp_pct_per_sec: 10,
        }
    }

    fn running(pwm: u8, phase: FanPhase, target: Option<u8>) -> FanRuntime {
        FanRuntime {
            channel: format!("board.pwm{pwm}"),
            phase,
            target_duty_pct: target,
            problem: None,
        }
    }

    #[test]
    fn a_controllable_board_shows_curve_state_and_target_per_channel() {
        let status = merge(
            &layout(FanAvailability::Controllable),
            &[curve(1, true)],
            &[running(1, FanPhase::Manual, Some(55))],
            true,
        );
        assert_eq!(status.availability, FanAvailability::Controllable);
        assert_eq!(status.board, "ACME B550");
        let cpu = &status.channels[0];
        assert_eq!(cpu.curve.len(), 2);
        assert_eq!(cpu.sources, ["cpu.package.temp"]);
        assert!(cpu.active);
        assert_eq!((cpu.phase, cpu.target_duty_pct), (FanPhase::Manual, Some(55)));
        let case = &status.channels[1];
        assert!(!case.active && case.curve.is_empty(), "no curve for the second channel");
        assert_eq!((case.phase, case.target_duty_pct), (FanPhase::Bios, None));
    }

    #[test]
    fn a_disabled_curve_is_shown_and_not_active() {
        let status = merge(&layout(FanAvailability::Controllable), &[curve(1, false)], &[], true);
        assert!(!status.channels[0].active);
        assert_eq!(status.channels[0].curve.len(), 2, "the curve is still drawn");
    }

    #[test]
    fn a_read_only_board_keeps_its_reason_and_ignores_any_controller_report() {
        let reason = "the board's entry hasn't been validated".to_owned();
        let read_only = FanAvailability::ReadOnly { reason };
        let status = merge(
            &layout(read_only.clone()),
            &[curve(1, true)],
            &[running(1, FanPhase::Manual, Some(80))],
            true,
        );
        assert_eq!(status.availability, read_only);
        let cpu = &status.channels[0];
        assert!(!cpu.active, "a read-only board follows nothing");
        assert_eq!((cpu.phase, cpu.target_duty_pct), (FanPhase::Bios, None));
        assert_eq!(cpu.curve.len(), 2, "the curve is still shown");
    }

    #[test]
    fn a_service_without_the_feature_never_calls_a_board_controllable() {
        let status = merge(&layout(FanAvailability::Controllable), &[], &[], false);
        assert_eq!(status.availability, FanAvailability::NotInBuild);
        assert!(status.channels.iter().all(|channel| !channel.active));
    }

    #[test]
    fn a_curve_on_a_channel_the_entry_lacks_appears_with_the_controllers_problem() {
        let missing = FanRuntime {
            problem: Some("(fan curve): expected a channel of the board's entry".into()),
            ..running(9, FanPhase::Bios, None)
        };
        let status =
            merge(&layout(FanAvailability::Controllable), &[curve(9, true)], &[missing], true);
        assert_eq!(status.channels.len(), 3);
        let extra = &status.channels[2];
        assert_eq!(extra.channel, "board.pwm9");
        assert_eq!(
            extra.problem.as_deref(),
            Some("(fan curve): expected a channel of the board's entry"),
            "(curve on a channel the entry lacks): expected the controller's problem verbatim"
        );
    }

    /// What the session reports for a stored record the board's entry cannot
    /// explain: the record's own id, not a `board.pwmN` key, and no curve.
    fn kept_record(id: &str) -> FanRuntime {
        FanRuntime {
            channel: id.into(),
            phase: FanPhase::Blocked,
            target_duty_pct: None,
            problem: Some(format!(
                "(fan recovery): expected a stored original of a channel of the board's entry | \
                 received: {id}; the record is kept"
            )),
        }
    }

    #[test]
    fn a_stored_record_the_board_does_not_explain_reaches_the_status_with_its_problem() {
        let status = merge(
            &layout(FanAvailability::Controllable),
            &[curve(1, true)],
            &[running(1, FanPhase::Manual, Some(55)), kept_record("pwm7")],
            true,
        );
        assert_eq!(status.channels.len(), 3, "the two channels of the entry and the record");
        let record = &status.channels[2];
        assert_eq!(
            (record.channel.as_str(), record.phase),
            ("pwm7", FanPhase::Blocked),
            "(unexplained record): expected it listed as blocked | received: {record:?}"
        );
        assert_eq!(
            record.problem,
            kept_record("pwm7").problem,
            "(unexplained record): expected the problem text verbatim"
        );
        assert!(!record.active && record.curve.is_empty(), "no curve is ever followed for it");
        assert_eq!(
            status.channels[0].phase,
            FanPhase::Manual,
            "the entry's channels are unchanged"
        );
    }

    #[test]
    fn a_curve_and_a_report_for_the_same_unlisted_channel_make_one_row() {
        let both = FanRuntime {
            problem: Some("(fan curve): expected a channel of the board's entry".into()),
            ..running(9, FanPhase::Bios, None)
        };
        let status =
            merge(&layout(FanAvailability::Controllable), &[curve(9, true)], &[both], true);
        let rows = status.channels.iter().filter(|row| row.channel == "board.pwm9").count();
        assert_eq!(rows, 1, "(unlisted channel): expected one row | received {rows}");
    }

    #[test]
    fn a_board_that_is_not_controllable_shows_no_row_for_a_report() {
        let reason = FanAvailability::ReadOnly { reason: "not validated".into() };
        let status = merge(&layout(reason), &[], &[kept_record("pwm7")], true);
        assert_eq!(status.channels.len(), 2, "only the entry's channels: {:?}", status.channels);
    }

    #[test]
    fn a_board_without_channels_has_nowhere_to_show_a_curve() {
        let none = FanStatus { channels: Vec::new(), ..layout(FanAvailability::Controllable) };
        let status = merge(&none, &[curve(1, true)], &[], true);
        assert!(status.channels.is_empty());
    }

    #[test]
    fn only_enabled_curves_go_to_the_controller() {
        let profile = Profile { fans: vec![curve(1, true), curve(2, false)], ..Profile::default() };
        let enabled = enabled_curves(&profile);
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].channel, "board.pwm1");
        assert!(
            super::enabled(&profile).eq(enabled.iter()),
            "(enabled): expected the same curves in place as copied"
        );
    }

    #[test]
    fn the_watch_reports_phase_and_problem_changes_and_rounded_target_steps_only() {
        let mut watch = Watch::default();
        assert!(!watch.changed(&[]), "nothing reported, nothing changed");
        assert!(watch.changed(&[running(1, FanPhase::Bios, None)]), "the first report");
        assert!(!watch.changed(&[running(1, FanPhase::Bios, None)]));

        assert!(watch.changed(&[running(1, FanPhase::Manual, Some(40))]), "phase");
        assert!(!watch.changed(&[running(1, FanPhase::Manual, Some(41))]), "within a step");
        assert!(!watch.changed(&[running(1, FanPhase::Manual, Some(44))]), "within a step");
        assert!(watch.changed(&[running(1, FanPhase::Manual, Some(45))]), "a new step");

        let failing = FanRuntime {
            problem: Some("sensor lost".into()),
            ..running(1, FanPhase::FailSafe, Some(100))
        };
        assert!(watch.changed(std::slice::from_ref(&failing)), "fail-safe with its problem");
        let cleared = FanRuntime { problem: None, ..failing };
        assert!(watch.changed(&[cleared]), "the problem went away");
        assert!(watch.changed(&[]), "the controller stopped reporting");
    }

    #[test]
    fn the_watch_reports_a_channel_that_appears_goes_or_is_another() {
        let mut watch = Watch::default();
        let first = running(1, FanPhase::Manual, Some(40));
        let second = running(2, FanPhase::Manual, Some(40));
        assert!(watch.changed(std::slice::from_ref(&first)), "the first report");
        assert!(watch.changed(&[first.clone(), second.clone()]), "a channel appeared");
        assert!(!watch.changed(&[first.clone(), second.clone()]), "the same two again");
        assert!(watch.changed(&[second.clone(), first.clone()]), "the same channels, other order");
        assert!(watch.changed(&[running(3, FanPhase::Manual, Some(40)), first]), "another channel");
        assert!(watch.changed(&[second]), "a channel went");
    }
}
