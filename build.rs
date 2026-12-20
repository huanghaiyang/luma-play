//! Embed the Windows application icon (RT_GROUP_ICON) into LumaPlay.exe.
//!
//! Uses the Windows SDK resource compiler (`rc.exe`) directly so no extra crate or
//! network access is needed. If the SDK is unavailable the build continues without an
//! embedded executable icon; the egui window icon still comes from `assets/icon-256.png`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn find_rc(target_arch: &str) -> Option<PathBuf> {
    if let Ok(rc) = std::env::var("RC") {
        let p = PathBuf::from(rc);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(out) = Command::new("where").arg("rc.exe").output() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(line) = text.lines().map(str::trim).find(|l| !l.is_empty()) {
                let p = PathBuf::from(line);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let arch = match target_arch {
        "aarch64" => "arm64",
        "x86" => "x86",
        _ => "x64",
    };
    let mut candidates: Vec<(u64, PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(kits) {
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let version = dir
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.split('.').next())
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or(0);
            let rc = dir.join(arch).join("rc.exe");
            if rc.is_file() {
                candidates.push((version, rc));
            }
        }
    }
    candidates.sort_by_key(|(v, _)| *v);
    candidates.pop().map(|(_, p)| p)
}

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_else(|_| "x86_64".into());
    let Some(rc) = find_rc(&arch) else {
        println!("cargo:warning=rc.exe not found; executable icon will not be embedded");
        return;
    };
    let res = out_dir.join("lumaplay-icon.res");
    let status = Command::new(&rc)
        .current_dir(manifest.join("assets"))
        .arg("/nologo")
        .arg("/fo")
        .arg(&res)
        .arg("app.rc")
        .status();
    match status {
        Ok(s) if s.success() && res.is_file() => {
            println!("cargo:rustc-link-arg-bins={}", res.display());
        }
        Ok(s) => println!("cargo:warning=rc.exe exited with {s}; executable icon will not be embedded"),
        Err(e) => println!("cargo:warning=failed to run rc.exe ({e}); executable icon will not be embedded"),
    }
}