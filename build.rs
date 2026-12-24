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
    println!("cargo:rerun-if-changed=assets/logo.svg");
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
    // Fusionne les fonctions/tables identiques (COMDAT folding) et supprime les sections inutilisées.
    println!("cargo:rustc-link-arg-bins=/OPT:REF");
    println!("cargo:rustc-link-arg-bins=/OPT:ICF=5");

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

/// Minification sûre (HTML, CSS et JS) puis compression gzip niveau 9 dans OUT_DIR.
fn compress_html(src: &str, dst: &Path) {
    let raw = std::fs::read_to_string(src).expect("lecture html");
    let min = minify_html(&raw);
    let mut enc = GzEncoder::new(Vec::new(), Compression::best());
    enc.write_all(min.as_bytes()).expect("gzip write");
    let gz = enc.finish().expect("gzip finish");
    std::fs::write(dst, gz).expect("ecriture html.gz");
}

fn minify_css(css: &str) -> String {
    // 1. Supprime tous les commentaires /* ... */ (hors chaînes entre guillemets).
    let bytes = css.as_bytes();
    let mut no_comm = String::with_capacity(css.len());
    let mut i = 0;
    let mut quote: u8 = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            let ch = css[i..].chars().next().unwrap();
            no_comm.push(ch);
            if b == b'\\' && i + 1 < bytes.len() {
                i += 1;
                let ch2 = css[i..].chars().next().unwrap();
                no_comm.push(ch2);
                i += ch2.len_utf8();
                continue;
            }
            if b == quote {
                quote = 0;
            }
            i += ch.len_utf8();
        } else if b == b'"' || b == b'\'' {
            quote = b;
            no_comm.push(b as char);
            i += 1;
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            let ch = css[i..].chars().next().unwrap();
            no_comm.push(ch);
            i += ch.len_utf8();
        }
    }
    // 2. Réduit les espaces inutiles autour des ponctuations CSS sans casser calc() ni les sélecteurs.
    let mut out = String::with_capacity(no_comm.len());
    let nb = no_comm.as_bytes();
    let mut i = 0;
    quote = 0;
    let mut pending_space = false;
    while i < nb.len() {
        let b = nb[i];
        if quote != 0 {
            let ch = no_comm[i..].chars().next().unwrap();
            out.push(ch);
            if b == b'\\' && i + 1 < nb.len() {
                i += 1;
                let ch2 = no_comm[i..].chars().next().unwrap();
                out.push(ch2);
                i += ch2.len_utf8();
                continue;
            }
            if b == quote {
                quote = 0;
            }
            i += ch.len_utf8();
            continue;
        }
        if b.is_ascii_whitespace() {
            pending_space = !out.is_empty();
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            if pending_space && !matches!(out.as_bytes().last(), Some(b'{' | b'}' | b';' | b':' | b',' | b'(')) {
                out.push(' ');
            }
            pending_space = false;
            quote = b;
            out.push(b as char);
            i += 1;
            continue;
        }
        // Supprime le ';' juste avant '}'.
        if b == b'}' && out.ends_with(';') {
            out.pop();
        }
        if pending_space {
            let prev = out.as_bytes().last().copied().unwrap_or(0);
            // Garde l'espace avant '(' (ex. `and (`) et autour de '+'/'-' (ex. `calc(100% - 50px)`).
            let drop_space = matches!(b, b'{' | b'}' | b';' | b':' | b',' | b'>' | b'~' | b')')
                || matches!(prev, b'{' | b'}' | b';' | b':' | b',' | b'>' | b'~' | b'(');
            if !drop_space {
                out.push(' ');
            }
            pending_space = false;
        }
        let ch = no_comm[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Supprime les commentaires JS pleine ligne et de fin de ligne hors chaînes/littéraux/regex.
fn strip_js_line_comment(line: &str) -> &str {
    let b = line.as_bytes();
    let mut i = 0;
    let mut quote: u8 = 0;
    let mut in_regex = false;
    let mut in_class = false;
    while i < b.len() {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        if in_regex {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == b'[' {
                in_class = true;
            } else if c == b']' {
                in_class = false;
            } else if c == b'/' && !in_class {
                in_regex = false;
            }
            i += 1;
            continue;
        }
        if c == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
            return line[..i].trim_end();
        }
        if matches!(c, b'"' | b'\'' | b'`') {
            quote = c;
            i += 1;
            continue;
        }
        // Détection conservatrice d'un littéral regex : `/` précédé d'un opérateur/délimiteur.
        if c == b'/' {
            let prev = line[..i].trim_end().as_bytes().last().copied().unwrap_or(b'(');
            if matches!(prev, b'(' | b'=' | b',' | b':' | b'?' | b'!' | b'&' | b'|' | b'[' | b'{' | b';' | b'\n') {
                in_regex = true;
                i += 1;
                continue;
            }
        }
        i += 1;
    }
    line
}

fn minify_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while !rest.is_empty() {
        let next_style = rest.find("<style");
        let next_script = rest.find("<script");
        let pick_style = match (next_style, next_script) {
            (Some(st), Some(sc)) => st < sc,
            (Some(_), None) => true,
            _ => false,
        };
        if pick_style {
            let st = next_style.unwrap();
            minify_html_fragment(&rest[..st], &mut out);
            let after = &rest[st..];
            let open_end = after.find('>').expect("style tag") + 1;
            out.push_str(&after[..open_end]);
            let body = &after[open_end..];
            let close = body.find("</style>").expect("style close");
            out.push_str(&minify_css(&body[..close]));
            out.push_str("</style>");
            rest = &body[close + "</style>".len()..];
        } else if let Some(sc) = next_script {
            minify_html_fragment(&rest[..sc], &mut out);
            let after = &rest[sc..];
            let open_end = after.find('>').expect("script tag") + 1;
            out.push_str(&after[..open_end]);
            let body = &after[open_end..];
            let close = body.find("</script>").expect("script close");
            for raw in body[..close].lines() {
                let t = raw.trim();
                if t.is_empty() || t.starts_with("//") {
                    continue;
                }
                let cleaned = strip_js_line_comment(t);
                if !cleaned.is_empty() {
                    out.push_str(cleaned);
                    out.push('\n');
                }
            }
            out.push_str("</script>");
            rest = &body[close + "</script>".len()..];
        } else {
            minify_html_fragment(rest, &mut out);
            break;
        }
    }
    out
}

fn minify_html_fragment(frag: &str, out: &mut String) {
    let mut rest = frag;
    while let Some(c0) = rest.find("<!--") {
        append_trimmed_lines(&rest[..c0], out);
        if let Some(c1) = rest[c0 + 4..].find("-->") {
            rest = &rest[c0 + 4 + c1 + 3..];
        } else {
            return;
        }
    }
    append_trimmed_lines(rest, out);
}

fn append_trimmed_lines(s: &str, out: &mut String) {
    for raw in s.lines() {
        let t = raw.trim();
        if !t.is_empty() {
            out.push_str(t);
            out.push('\n');
        }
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
