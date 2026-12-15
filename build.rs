//! Met l'icône d'AFK Pick dans le .exe (explorateur, barre des tâches, icône près de l'horloge).

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/afk-pick.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    let Some(rc) = find_rc() else {
        println!("cargo:warning=rc.exe introuvable (Windows SDK) : le .exe n'aura pas d'icône");
        return;
    };
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("afk-pick.res");
    let ok = Command::new(rc)
        .args(["/nologo", "/fo"])
        .arg(&out)
        .arg("assets/afk-pick.rc")
        .status()
        .is_ok_and(|s| s.success());
    if ok {
        println!("cargo:rustc-link-arg-bins={}", out.display());
    } else {
        println!("cargo:warning=rc.exe a échoué : le .exe n'aura pas d'icône");
    }
}

/// rc.exe du Windows SDK le plus récent (ou celui donné par la variable RC).
fn find_rc() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RC") {
        return Some(p.into());
    }
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" };
    let bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<PathBuf> = std::fs::read_dir(bin).ok()?.flatten().map(|e| e.path()).collect();
    versions.sort();
    versions.into_iter().rev().map(|v| v.join(arch).join("rc.exe")).find(|p| p.exists())
}
