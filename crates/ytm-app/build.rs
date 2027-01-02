//! Embeds the Windows icon, version resource and application manifest in the
//! `ytm-app` executable when cross-compiling with llvm-mingw. The manifest is
//! PerMonitorV2/long-path/asInvoker and the icon/version resources are inspected by
//! `scripts/windows-package.py`.

use std::path::PathBuf;
use std::process::Command;

fn version_numbers(version: &str) -> [u32; 4] {
    let mut parts = [0u32; 4];
    for (slot, piece) in version.split(['.', '-', '+']).take(4).enumerate() {
        parts[slot] = piece.parse().unwrap_or(0);
    }
    parts
}

fn main() {
    println!("cargo:rerun-if-changed=../../packaging/windows/vyro.manifest");
    println!("cargo:rerun-if-changed=../../assets/icons/vyro.ico");
    println!("cargo:rerun-if-env-changed=WINDRES");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let repo_root = manifest_dir.parent().and_then(|p| p.parent()).expect("repo root");
    let manifest = repo_root.join("packaging/windows/vyro.manifest");
    let icon = repo_root.join("assets/icons/vyro.ico");
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let version = std::env::var("CARGO_PKG_VERSION").expect("package version");
    let [a, b, c, d] = version_numbers(&version);
    let rc_path = out.join("vyro.rc");
    let obj_path = out.join("vyro-resource.o");
    let rc = format!(
        "1 24 \"{}\"\n1 ICON \"{}\"\n1 VERSIONINFO\n\
         FILEVERSION {a},{b},{c},{d}\nPRODUCTVERSION {a},{b},{c},{d}\n\
         FILEFLAGSMASK 0x3fL\nFILEFLAGS 0x0L\nFILEOS 0x40004L\nFILETYPE 0x1L\nFILESUBTYPE 0x0L\n\
         BEGIN\n  BLOCK \"StringFileInfo\"\n  BEGIN\n    BLOCK \"040904b0\"\n    BEGIN\n\
         VALUE \"CompanyName\", \"Vyro contributors\"\n\
         VALUE \"FileDescription\", \"Vyro\"\n\
         VALUE \"FileVersion\", \"{version}\"\n\
         VALUE \"InternalName\", \"vyro\"\n\
         VALUE \"OriginalFilename\", \"vyro.exe\"\n\
         VALUE \"ProductName\", \"Vyro\"\n\
         VALUE \"ProductVersion\", \"{version}\"\n\
         END\n  END\n  BLOCK \"VarFileInfo\"\n  BEGIN\n\
         VALUE \"Translation\", 0x409, 1200\n  END\nEND\n",
        manifest.display(),
        icon.display(),
    );
    std::fs::write(&rc_path, rc).expect("write resource script");
    let windres = std::env::var("WINDRES").unwrap_or_else(|_| "x86_64-w64-mingw32-windres".into());
    let status = Command::new(&windres)
        .args(["-i"])
        .arg(&rc_path)
        .args(["-o"])
        .arg(&obj_path)
        .args(["-O", "coff"])
        .status()
        .unwrap_or_else(|error| panic!("failed to run {windres}: {error}"));
    assert!(status.success(), "{windres} failed with {status}");
    println!("cargo:rustc-link-arg-bins={}", obj_path.display());
}
