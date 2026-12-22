//! Fan control: the curve engine, the board catalog and, only with the
//! `fan-control` cargo feature, the code that writes to a fan controller.
//!
//! - [`curve`]: temperature to duty. Pure, always compiled.
//! - [`board`]: which boards SysPilot may control and with which limits.
//!   Always compiled; it only describes, and a board stays read-only until a
//!   human has validated its entry.
//! - [`layout`]: what the board, the chip, the driver and the build allow,
//!   with the reason in words when nothing may be written. Always compiled.
//! - `failsafe` (feature `fan-control`): the channel trait and the controller
//!   that saves the BIOS mode, restores it and drives the fans to 100 % when
//!   a sensor fails.
//! - `nct677x` (feature `fan-control`): the channel on an NCT6776F or
//!   NCT6779D, over the `SuperIo` fan write. Tested on the replay bus only.
//! - `session` (feature `fan-control`): the profile's curves on the channels
//!   of one validated board, run by the controller, with the state the status
//!   view shows.
//! - `store` (feature `fan-control`): the file that keeps the BIOS registers
//!   across a crash, and drops a record of an earlier boot.
//! - `boot` (feature `fan-control`): which cold start of the kernel a record was
//!   saved in. Fast Startup and hibernation keep it.
//! - `fake` (feature `fan-control`): the store and the detected chip the tests
//!   of a session use.
//!
//! Every rule a curve, a catalog, a controller or a session breaks is a
//! [`FanRuleError`].
//!
//! Decision 12 keeps version 1 from writing to hardware. Everything that can
//! write a fan register is behind the `fan-control` feature, which is off by
//! default and in release builds; without it none of that code exists.

pub mod board;
#[cfg(feature = "fan-control")]
pub mod boot;
pub mod curve;
#[cfg(feature = "fan-control")]
pub mod failsafe;
#[cfg(feature = "fan-control")]
pub mod fake;
pub mod layout;
#[cfg(feature = "fan-control")]
pub mod nct677x;
#[cfg(feature = "fan-control")]
pub mod session;
#[cfg(feature = "fan-control")]
pub mod store;

/// A rule of fan control that a curve, a setting, the board catalog or a
/// configuration breaks, with the offending value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanRuleError {
    what: &'static str,
    expected: String,
    received: String,
}

impl FanRuleError {
    fn new(what: &'static str, expected: impl Into<String>, received: impl Into<String>) -> Self {
        Self { what, expected: expected.into(), received: received.into() }
    }
}

impl std::fmt::Display for FanRuleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "({}): expected {} | received: {}", self.what, self.expected, self.received)
    }
}

impl std::error::Error for FanRuleError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rule_error_names_what_was_expected_and_received() {
        assert_eq!(
            FanRuleError::new("fan curve", "at least 2 points", "1").to_string(),
            "(fan curve): expected at least 2 points | received: 1"
        );
    }
}
