// Link against the pinned libghostty-vt build in vendor/ (downloaded here the
// first time, checked against its SHA-256) and put its DLL next to the
// executable.
use std::path::{Path, PathBuf};

// The official Windows build. The checksum matches
// https://release.files.ghostty.org/libghostty-vt/1.0.2/SHA256SUMS (which
// is minisign-signed with the Ghostty release key
// RWQlAjJC23149WL2sEpT/l0QKy7hMIFhYdQOFy0Z7z7PbneUgvlsnYcV).
const VT_VERSION: &str = "1.0.2";
const VT_SHA256: &str = "f16ec4c167631e7feb24b9793d1f4b8e9b922e959c900dee984b111bb94a8fa8";

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let name = format!("ghostty-vt-{VT_VERSION}-x86_64-windows-gnu");
    let vendor = root.join("vendor");
    let vt = vendor.join(&name);
    let dll = vt.join("bin").join("ghostty-vt.dll");
    if !dll.exists() {
        fetch_vt(&vendor, &name);
    }
    println!("cargo:rustc-link-search=native={}", vt.join("lib").display());
    println!("cargo:rerun-if-changed={}", dll.display());

    // The exe goes in target/<profile>; OUT_DIR is somewhere below it (the
    // nesting depends on the Cargo version).
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let profile = std::env::var("PROFILE").unwrap();
    let profile_dir = out.ancestors().find(|p| p.file_name().is_some_and(|n| n == profile.as_str())).expect("profile dir").to_path_buf();
    std::fs::copy(&dll, profile_dir.join("ghostty-vt.dll")).expect("copy ghostty-vt.dll");

    resources(&root, &out);
    shaders(&root, &out);
}

// Downloads libghostty-vt's zip into vendor/, checks it against VT_SHA256
// and unpacks it to vendor/<name>. Windows' own curl.exe and tar.exe
// (System32, since Windows 10 1803), not whichever comes first on PATH: Git
// Bash's tar can't read a zip. It's unpacked beside and moved into place
// last, so an interrupted build leaves no half folder behind.
fn fetch_vt(vendor: &Path, name: &str) {
    use sha2::{Digest, Sha256};
    let system32 = PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())).join("System32");
    let url = format!("https://release.files.ghostty.org/libghostty-vt/{VT_VERSION}/{name}.zip");
    // (Not a cargo:warning: cargo would repeat it on every build after.)
    eprintln!("downloading libghostty-vt {VT_VERSION} from {url}");
    std::fs::create_dir_all(vendor).expect("create vendor/");
    let tag = std::process::id();
    let zip = vendor.join(format!("{name}.{tag}.zip"));
    let unpack = vendor.join(format!(".unpack-{tag}"));
    let run = |what: &str, cmd: &mut std::process::Command| {
        let ok = cmd.status().is_ok_and(|s| s.success());
        if !ok {
            let _ = std::fs::remove_file(&zip);
            let _ = std::fs::remove_dir_all(&unpack);
            panic!("{what} failed: {cmd:?}");
        }
    };
    run("downloading libghostty-vt", std::process::Command::new(system32.join("curl.exe")).args(["-fsSL", "--retry", "3", "-o"]).arg(&zip).arg(&url));
    let bytes = std::fs::read(&zip).expect("read the downloaded zip");
    let actual: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if actual != VT_SHA256 {
        let _ = std::fs::remove_file(&zip);
        panic!("libghostty-vt checksum mismatch for {url}: expected {VT_SHA256}, got {actual}");
    }
    std::fs::create_dir_all(&unpack).expect("create the unpack folder");
    run("unpacking libghostty-vt", std::process::Command::new(system32.join("tar.exe")).arg("-xf").arg(&zip).arg("-C").arg(&unpack));
    let dest = vendor.join(name);
    if dest.exists() {
        std::fs::remove_dir_all(&dest).expect("remove an incomplete libghostty-vt folder");
    }
    std::fs::rename(unpack.join(name), &dest).expect("move libghostty-vt into vendor/");
    let _ = std::fs::remove_dir_all(&unpack);
    let _ = std::fs::remove_file(&zip);
}

// The GPU renderer's shaders (src/gpu/grid.hlsl), compiled with the Windows
// SDK's fxc.exe into OUT_DIR as grid_vs.cso and grid_ps.cso. Without fxc.exe
// the files are left empty and the app compiles the shader when it starts
// (D3DCompile, a few ms).
fn shaders(root: &std::path::Path, out: &std::path::Path) {
    let src = root.join("src").join("gpu").join("grid.hlsl");
    println!("cargo:rerun-if-changed={}", src.display());
    let fxc = sdk_tool("fxc.exe");
    for (entry, target, file) in [("vs", "vs_5_0", "grid_vs.cso"), ("ps", "ps_5_0", "grid_ps.cso")] {
        let dest = out.join(file);
        let ok = fxc.as_ref().is_some_and(|fxc| {
            std::process::Command::new(fxc)
                .args(["/nologo", "/O3", "/T", target, "/E", entry, "/Fo"])
                .arg(&dest)
                .arg(&src)
                .stdout(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        });
        if !ok {
            println!("cargo:warning=fxc.exe (Windows SDK) not found or failed: the GPU shader is compiled at startup instead");
            std::fs::write(&dest, []).expect("write empty shader");
        }
    }
}

// The icon (assets/icon.ico, drawn from assets/icon.svg; the old Electron
// app's) and a version block, compiled with the Windows SDK's rc.exe and
// linked into the exe: Explorer, shortcuts and the taskbar show it. Without
// rc.exe the build goes on without them.
fn resources(root: &std::path::Path, out: &std::path::Path) {
    let icon = root.join("assets").join("icon.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    println!("cargo:rerun-if-env-changed=RC");
    let Some(rc) = find_rc() else {
        println!("cargo:warning=rc.exe (Windows SDK) not found: building without the icon");
        return;
    };
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let mut parts: Vec<u32> = version.split('.').map(|p| p.parse().unwrap_or(0)).collect();
    parts.resize(4, 0);
    let numeric = parts.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(",");
    let script = format!(
        r#"1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {numeric}
PRODUCTVERSION {numeric}
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "FileDescription", "svanterm3000"
      VALUE "ProductName", "svanterm3000"
      VALUE "FileVersion", "{version}"
      VALUE "ProductVersion", "{version}"
      VALUE "OriginalFilename", "svanterm3000.exe"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
        icon = icon.display().to_string().replace('\\', "/"),
    );
    let rc_file = out.join("svanterm.rc");
    let res_file = out.join("svanterm.res");
    std::fs::write(&rc_file, script).expect("write svanterm.rc");
    let status = std::process::Command::new(&rc)
        .args(["/nologo", "/fo"])
        .arg(&res_file)
        .arg(&rc_file)
        .status()
        .expect("run rc.exe");
    assert!(status.success(), "rc.exe failed on {}", rc_file.display());
    println!("cargo:rustc-link-arg-bins={}", res_file.display());
}

// $RC, or the newest x64 rc.exe in the Windows 10/11 SDK.
fn find_rc() -> Option<PathBuf> {
    if let Ok(rc) = std::env::var("RC") {
        return Some(PathBuf::from(rc));
    }
    sdk_tool("rc.exe")
}

// A tool from the newest Windows SDK's x64 bin folder.
fn sdk_tool(name: &str) -> Option<PathBuf> {
    let bin = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<PathBuf> = std::fs::read_dir(&bin).ok()?.filter_map(|e| e.ok()).map(|e| e.path().join("x64").join(name)).filter(|p| p.exists()).collect();
    versions.sort();
    versions.pop()
}
