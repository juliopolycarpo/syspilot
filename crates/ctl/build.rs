fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    syspilot_resource::embed("SysPilot command-line client", "syspilot-ctl", None);
}
