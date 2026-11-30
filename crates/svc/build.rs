//! Gives the executable its version resource.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    syspilot_resource::embed("SysPilot service", "syspilot-svc", None);
}
