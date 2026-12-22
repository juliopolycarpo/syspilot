//! The version resource of the executables, written and read back.
//!
//! Without one, Windows names an executable after its file: the taskbar
//! button, Task Manager and the Services console show `syspilot-svc.exe`, and
//! Explorer's Details tab has no product or version. Every executable's build
//! script calls `embed` with its own description; its test calls
//! [`assert_version_resource`] on the built file. One script, `assets/version.rc`,
//! serves all of them.
//!
//! Executables use this crate as a build dependency with the `write` feature,
//! which adds `embed` and the `embed-resource` dependency it calls, and in
//! their tests as a development dependency without it: none links it into the
//! program, and a test build compiles no resource compiler glue.

mod read;
// Without the feature only the tests of this crate build it.
#[cfg(any(feature = "write", test))]
mod write;

pub use read::{assert_version_resource, resource_string, version_string};
#[cfg(feature = "write")]
pub use write::embed;
