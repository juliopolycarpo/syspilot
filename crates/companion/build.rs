//! Embeds the manifest that selects Common Controls 6, without which the
//! task dialog does not exist, and gives the executable the app's icon
//! and a version resource naming it for the taskbar.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets");
    println!("cargo:rerun-if-changed=../ui/assets/syspilot.ico");

    let manifest = std::path::absolute("assets/companion.manifest")
        .expect("(manifest): expected assets/companion.manifest to have an absolute path");
    // The companion runs from a folder of its own, which Windows searches
    // before System32 for a library that is not on its fixed list of system
    // libraries (`dwmapi.dll`, `d2d1.dll` and `dwrite.dll` are not). 0x800 is
    // LOAD_LIBRARY_SEARCH_SYSTEM32: its static imports load from there only.
    println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}", manifest.display());

    // The version resource's numbers and text, from the package version.
    let numbers = format!(
        "VERSION_NUMBERS={},{},{},0",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH")
    );
    let text = format!("VERSION_TEXT=\"{}\"", env!("CARGO_PKG_VERSION"));
    embed_resource::compile("assets/companion.rc", [numbers, text]).manifest_required().expect(
        "(icon resource): expected assets/companion.rc to compile with the Windows SDK's rc.exe",
    );
}
