//! Gives the executable its version resource.

fn main() {
    syspilot_resource::embed("SysPilot updater", "syspilot-update", None);
}
