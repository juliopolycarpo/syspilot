//! Gives the executable its version resource.

fn main() {
    syspilot_resource::embed("SysPilot sensor reader", "syspilot-sensors", None);
}
