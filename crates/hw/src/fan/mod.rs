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
pub mod layout;
#[cfg(feature = "fan-control")]
pub mod nct677x;
#[cfg(feature = "fan-control")]
pub mod session;
#[cfg(feature = "fan-control")]
pub mod store;
