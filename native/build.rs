// Link against the pinned libghostty-vt build in vendor/ (fetched and
// checksum-verified by scripts/fetch-ghostty-vt.ps1) and put its DLL next to
// the executable.
use std::path::PathBuf;

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let vt = root.join("vendor").join("ghostty-vt-1.0.2-x86_64-windows-gnu");
    let dll = vt.join("bin").join("ghostty-vt.dll");
    if !dll.exists() {
        panic!(
            "libghostty-vt is missing: run `pwsh native/scripts/fetch-ghostty-vt.ps1` first (expected {})",
            dll.display()
        );
    }
    println!("cargo:rustc-link-search=native={}", vt.join("lib").display());
    println!("cargo:rerun-if-changed={}", dll.display());

    // The exe goes in target/<profile>; OUT_DIR is somewhere below it (the
    // nesting depends on the Cargo version).
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let profile = std::env::var("PROFILE").unwrap();
    let profile_dir = out.ancestors().find(|p| p.file_name().is_some_and(|n| n == profile.as_str())).expect("profile dir").to_path_buf();
    std::fs::copy(&dll, profile_dir.join("ghostty-vt.dll")).expect("copy ghostty-vt.dll");
}
