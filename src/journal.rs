//! Journal de plantage (`journal.txt`, à côté des réglages) : ouvertures, fermetures et erreurs internes.
//! Une erreur sur le fil de la fenêtre arrête le programme sans que Windows en garde la moindre trace.
//! Rien n'est écrit tant que tout va bien, et rien n'est envoyé : le fichier reste sur le PC.
//! Une ouverture sans fermeture ni erreur avant la suivante : le programme a été arrêté de force.

use std::fmt::Display;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

const FILE: &str = "journal.txt";
/// Au-delà, on ne garde que la fin.
const MAX: usize = 64 * 1024;
/// Une erreur qui revient à chaque tour du robot ne remplit pas le disque.
const MAX_ERRORS: u32 = 20;

static PATH: OnceLock<PathBuf> = OnceLock::new();

/// À l'ouverture : note le démarrage, puis chaque erreur interne.
pub fn start(dir: &Path) {
    let path = dir.join(FILE);
    shorten(&path);
    let _ = PATH.set(path);
    note(format_args!("ouvert, version {}", crate::update::VERSION));
    let usual = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        static ERRORS: AtomicU32 = AtomicU32::new(0);
        if ERRORS.fetch_add(1, Ordering::Relaxed) < MAX_ERRORS {
            let thread = std::thread::current();
            note(format_args!("ERREUR (fil {}) {info}", thread.name().unwrap_or("sans nom")));
        }
        usual(info);
    }));
}

/// Ajoute une ligne. Sans effet avant `start` (installation, guetteur, tests).
pub fn note(text: impl Display) {
    if let Some(path) = PATH.get() {
        add(path, &text.to_string());
    }
}

fn add(path: &Path, text: &str) {
    let line = format!("{} [{}] {}\r\n", now(), std::process::id(), text.replace('\n', " "));
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
}

fn shorten(path: &Path) {
    let Ok(old) = std::fs::read(path) else { return };
    if old.len() > MAX {
        let end = &old[old.len() - MAX / 2..];
        // À partir d'une ligne entière.
        let from = end.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1);
        let _ = std::fs::write(path, &end[from..]);
    }
}

fn now() -> String {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: GetLocalTime remplit simplement la structure qu'on lui passe.
    let mut t: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut t) };
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn une_ligne_par_note_et_le_fichier_reste_petit() {
        let path = std::env::temp_dir().join(format!("afk-pick-journal-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&path);
        add(&path, "première\nsuite");
        add(&path, "deuxième");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.lines().next().unwrap().ends_with("première suite"));

        std::fs::write(&path, "une ligne assez banale\r\n".repeat(5000)).unwrap();
        add(&path, "la dernière");
        shorten(&path);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.len() <= MAX / 2 && text.starts_with("une ligne"));
        assert!(text.trim_end().ends_with("la dernière"));
        let _ = std::fs::remove_file(&path);
    }
}
