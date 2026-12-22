//! SysPilot IPC protocol.
//!
//! Everything the service and its clients must agree on lives here:
//!
//! - [`product`]: the product name and the OS object names derived from it.
//! - [`action`], [`catalog`], [`profile`]: the configuration model.
//! - [`power`]: power plans and the settings of the Power page.
//! - [`mmagent`]: memory management (`MMAgent`) settings.
//! - [`region`]: the time zone, the clock, languages and keyboards.
//! - [`invalid`]: the error the validation of all of these returns.
//! - [`message`]: requests, responses and events.
//! - [`frame`]: length-prefixed `postcard` framing.
//! - [`sensor`]: sensor metadata and the shared-memory layout.
//! - [`client`]: the pipe client.
//! - [`win`]: the Win32 plumbing underneath.
//! - [`worker`]: what the service and its sensor worker exchange.
//! - [`update`]: what the service and its updater exchange.
//! - [`tuning`]: hardware tuning, and what the service and its tuner exchange.
//!
//! The wire format is described in `docs/protocol.md`.

#![warn(missing_docs)]

pub mod action;
pub mod catalog;
pub mod client;
pub mod frame;
mod hex;
pub mod invalid;
pub mod message;
pub mod mmagent;
pub mod power;
pub mod process;
pub mod process_policy;
pub mod product;
pub mod profile;
pub mod region;
pub mod sensor;
#[cfg(test)]
mod test_pipe;
pub mod time;
pub mod tuning;
pub mod update;
pub mod win;
pub mod worker;

pub use client::{Client, ClientError, EventStream};
pub use product::{APP_PREFERENCES_FILE, Instance, PRODUCT_NAME, PROTOCOL_VERSION};
