//! Gives the executable its version resource.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    syspilot_resource::embed("SysPilot sensor reader", "syspilot-sensors", None);
}
