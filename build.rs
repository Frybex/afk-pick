//! Met l'icône et les propriétés d'AFK Pick dans le .exe et compresse ui.html / setup.html à la compilation
//! (zéro dépendance de décompression dans le binaire : WebView2 et les navigateurs décodent gzip nativement).

use flate2::Compression;
use flate2::write::GzEncoder;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/afk-pick.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=LICENSE");
    println!("cargo:rerun-if-env-changed=RC");
    println!("cargo:rerun-if-changed=ui.html");
    println!("cargo:rerun-if-changed=setup.html");
    // Outils de mesure gardés hors du dépôt : ajoutés aux tests seulement s'ils sont sur ce PC.
    println!("cargo:rerun-if-changed=bench/bench.rs");
    println!("cargo:rustc-check-cfg=cfg(local_bench)");
    if Path::new("bench/bench.rs").exists() {
        println!("cargo:rustc-cfg=local_bench");
    }

    // Les DLL de Windows viennent de System32, jamais du dossier du .exe : une fausse DLL posée dans
    // « Téléchargements » n'est pas chargée (LOAD_LIBRARY_SEARCH_SYSTEM32).
    println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    compress_html("ui.html", &out_dir.join("ui.html.gz"));
    compress_html("setup.html", &out_dir.join("setup.html.gz"));

    // Sans ces propriétés, le .exe ne peut pas être publié : une erreur arrête la compilation.
    let rc = find_rc().expect("rc.exe introuvable : installe le Windows SDK, ou donne son chemin dans la variable RC");
    std::fs::write(out_dir.join("version.h"), version_header()).expect("écriture de version.h");
    let out = out_dir.join("afk-pick.res");
    let run = Command::new(&rc)
        .args(["/nologo", "/i"])
        .arg(&out_dir)
        .arg("/fo")
        .arg(&out)
        .arg("assets/afk-pick.rc")
        .output()
        .unwrap_or_else(|e| panic!("{} ne se lance pas : {e}", rc.display()));
    if !run.status.success() {
        panic!("rc.exe a échoué ({}) :\n{}{}", run.status, String::from_utf8_lossy(&run.stdout), String::from_utf8_lossy(&run.stderr));
    }
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

/// La version de Cargo.toml et la ligne de copyright de LICENSE, pour assets/afk-pick.rc.
fn version_header() -> String {
    let var = |name: &str| std::env::var(name).unwrap();
    let license = std::fs::read_to_string("LICENSE").expect("lecture de LICENSE");
    let copyright = license.lines().map(str::trim).find(|l| l.starts_with("Copyright (c) ")).expect("pas de copyright dans LICENSE");
    assert!(copyright.is_ascii() && !copyright.contains(['"', '\\']), "copyright illisible par rc.exe : {copyright}");
    format!(
        "#define AFK_VERSION \"{}\"\n#define AFK_VERSION_NUM {},{},{},0\n#define AFK_COPYRIGHT \"{copyright}\"\n",
        var("CARGO_PKG_VERSION"),
        var("CARGO_PKG_VERSION_MAJOR"),
        var("CARGO_PKG_VERSION_MINOR"),
        var("CARGO_PKG_VERSION_PATCH"),
    )
}

/// Minification conservatrice (supprime les commentaires HTML/CSS/JS pleine ligne et l'indentation)
/// puis compression gzip niveau 9 dans OUT_DIR.
fn compress_html(src: &str, dst: &Path) {
    let raw = std::fs::read_to_string(src).expect("lecture html");
    let min = minify_html(&raw);
    let mut enc = GzEncoder::new(Vec::new(), Compression::best());
    enc.write_all(min.as_bytes()).expect("gzip write");
    let gz = enc.finish().expect("gzip finish");
    std::fs::write(dst, gz).expect("ecriture html.gz");
}

fn minify_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_style = false;
    let mut in_script = false;
    let mut in_block_comment = false;

    for raw_line in s.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("<style") {
            in_style = true;
        } else if line.starts_with("</style>") {
            in_style = false;
        } else if line.starts_with("<script") {
            in_script = true;
        } else if line.starts_with("</script>") {
            in_script = false;
        }

        if in_style {
            let mut stripped = String::with_capacity(line.len());
            let bytes = line.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if in_block_comment {
                    if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        in_block_comment = false;
                        i += 2;
                    } else {
                        i += 1;
                    }
                } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    in_block_comment = true;
                    i += 2;
                } else {
                    let ch = line[i..].chars().next().unwrap();
                    stripped.push(ch);
                    i += ch.len_utf8();
                }
            }
            let t = stripped.trim();
            if !t.is_empty() {
                out.push_str(t);
                out.push('\n');
            }
            continue;
        }

        if in_script {
            // Supprime uniquement les lignes de commentaires JS pures (ne touche jamais aux littéraux).
            if line.starts_with("//") {
                continue;
            }
            out.push_str(line);
            out.push('\n');
            continue;
        }

        // HTML hors style/script : enlève les commentaires mono-ligne.
        if line.starts_with("<!--") && line.ends_with("-->") {
            continue;
        }
        // Collapse indentation uniquement.
        line = line.trim();
        out.push_str(line);
        out.push('\n');
    }
    out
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
